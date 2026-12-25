//! Sessions stored in an encrypted cookie, like Rails' default cookie store,
//! plus flash messages.
//!
//! The cookie is encrypted and authenticated with AES-256-GCM using a key
//! derived from the `SECRET_KEY_BASE` Worker secret, so clients can neither
//! read nor change it. Nothing is stored on the server: sessions cost no D1
//! rows and no KV operations. Browsers cap a cookie at 4 KB, so keep ids in
//! the session, not records.

use std::sync::{Arc, Mutex, MutexGuard};

use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, HeaderValue, header, request::Parts},
    response::{IntoResponse, Response},
};
use cookie::{Cookie, CookieJar, Key, SameSite};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::{Error, Result};

/// Rejection returned by Ocre's extractors ([`Session`], [`Flash`],
/// [`Cookies`](crate::Cookies), [`I18n`](crate::i18n::I18n), [`Page`](crate::Page),
/// `WebSocketUpgrade`).
///
/// Renders as an HTML error response when the `html` feature is enabled and as a
/// JSON [`ApiError`](crate::ApiError) otherwise, behind a single feature-invariant
/// type so enabling `html` is strictly additive. Converts into [`Error`] and
/// [`ApiError`](crate::ApiError) via `?`.
#[derive(Debug)]
pub struct Rejection(Error);

impl Rejection {
    /// Returns the underlying [`Error`].
    pub fn into_error(self) -> Error {
        self.0
    }
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Rejection {}

impl From<Error> for Rejection {
    fn from(err: Error) -> Self {
        Self(err)
    }
}

impl From<Rejection> for Error {
    fn from(rejection: Rejection) -> Self {
        rejection.0
    }
}

impl From<Rejection> for crate::ApiError {
    fn from(rejection: Rejection) -> Self {
        Self::from(rejection.0)
    }
}

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        #[cfg(feature = "html")]
        {
            self.0.into_response()
        }
        #[cfg(not(feature = "html"))]
        {
            crate::ApiError::from(self.0).into_response()
        }
    }
}

pub(crate) fn reject(err: Error) -> Rejection {
    Rejection(err)
}

/// Default name of the session cookie: `_ocre_session`.
///
/// Override it with the [`SESSION_COOKIE_VAR`] Worker variable (`SESSION_COOKIE`)
/// or [`ServeOptions::session_cookie`](crate::ServeOptions::session_cookie) when
/// you want a neutral cookie name (such as `sid` or `__Host-session`).
///
/// The cookie is `HttpOnly`, `SameSite=Lax`, `Path=/`, and `Secure` on HTTPS
/// requests.
///
/// # Examples
///
/// ```
/// assert_eq!(ocre::SESSION_COOKIE, "_ocre_session");
/// ```
pub const SESSION_COOKIE: &str = "_ocre_session";

/// Name of the Worker variable overriding the session cookie's name: `SESSION_COOKIE`.
///
/// Unset or empty keeps the default [`SESSION_COOKIE`] (`_ocre_session`). Set it
/// in `cloudflare.config.ts` (`SESSION_COOKIE: bindings.text("sid")`) or via
/// [`ServeOptions::session_cookie`](crate::ServeOptions::session_cookie) so
/// production responses carry no framework-specific cookie name.
///
/// # Examples
///
/// ```
/// assert_eq!(ocre::SESSION_COOKIE_VAR, "SESSION_COOKIE");
/// ```
pub const SESSION_COOKIE_VAR: &str = "SESSION_COOKIE";
/// Name of the Worker secret the session encryption key is derived from: `SECRET_KEY_BASE`.
///
/// It must be at least 64 characters. `ocre secret` generates one, `ocre new`
/// writes a local one to `.dev.vars`, and `ocre deploy` uploads the production
/// one. Without it, requests that read an existing session cookie or change
/// the session fail with [`Error::Internal`] naming this fix. [`jwt`](crate::jwt)
/// derives its signing key from the same secret.
///
/// # Examples
///
/// ```no_run
/// use axum::extract::State;
/// use ocre::{Ctx, Result, SECRET_KEY_BASE};
///
/// async fn secret_is_set(State(ctx): State<Ctx>) -> Result<String> {
///     Ok(ctx.env().secret(SECRET_KEY_BASE).is_ok().to_string())
/// }
/// # let _ = secret_is_set;
/// ```
pub const SECRET_KEY_BASE: &str = "SECRET_KEY_BASE";
/// Browsers drop cookies larger than this (name, value and attributes).
const MAX_COOKIE_BYTES: usize = 4096;
/// Session entry holding the flash messages for the next request.
const FLASH_KEY: &str = "_flash";
/// Session entry holding the Unix time (seconds) the session expires at.
const EXPIRES_AT_KEY: &str = "_expires_at";
/// Session entry set to `true` when the cookie outlives the browser session.
const PERSISTENT_KEY: &str = "_persistent";

/// Name of the Worker secret listing the previous `SECRET_KEY_BASE` values, during a rotation.
///
/// Comma-separated, newest first, each 64 characters or more. Session
/// cookies encrypted with one of them are still read, then re-encrypted with
/// the current `SECRET_KEY_BASE` on the same response; JWTs signed with one
/// still verify until they expire. Rails' `cookies_rotations`. Remove it once
/// the longest session you care about has been re-encrypted (or after your
/// JWT lifetime). Worker secrets cannot be read back: keep the value you
/// replace, and upload it as `SECRET_KEY_BASE_PREVIOUS` with the new
/// `SECRET_KEY_BASE` (`ocre secrets push SECRET_KEY_BASE_PREVIOUS SECRET_KEY_BASE --file .prod.vars`). Read once per
/// request; no binding call.
///
/// # Examples
///
/// ```
/// assert_eq!(ocre::SECRET_KEY_BASE_PREVIOUS, "SECRET_KEY_BASE_PREVIOUS");
/// ```
pub const SECRET_KEY_BASE_PREVIOUS: &str = "SECRET_KEY_BASE_PREVIOUS";

/// The session cookie keys: the current one encrypts, every one decrypts.
#[derive(Clone, Debug)]
pub(crate) struct Keys {
    pub current: Key,
    pub previous: Vec<Key>,
}

/// Derives the cookie encryption key from `SECRET_KEY_BASE` (tests).
#[cfg(test)]
pub(crate) fn key_from_secret(secret: Option<String>) -> std::result::Result<Keys, String> {
    keys_from_secrets(secret, None)
}

/// Derives the current key from `SECRET_KEY_BASE` and the previous ones from
/// `SECRET_KEY_BASE_PREVIOUS` (comma-separated).
pub(crate) fn keys_from_secrets(secret: Option<String>, previous: Option<String>) -> std::result::Result<Keys, String> {
    let current = Key::derive_from(checked_secret(secret)?.as_bytes());
    let previous = previous_secrets(previous)?.iter().map(|secret| Key::derive_from(secret.as_bytes())).collect();
    Ok(Keys { current, previous })
}

type KeyCache = Option<(Option<String>, Option<String>, std::result::Result<Keys, String>)>;

/// Isolate-level cache for derived cookie keys so HKDF only runs once per secret rotation.
static KEY_CACHE: Mutex<KeyCache> = Mutex::new(None);

/// Like [`keys_from_secrets`], reusing the derived keys across requests in the same Worker isolate.
pub(crate) fn cached_keys(secret: Option<String>, previous: Option<String>) -> std::result::Result<Keys, String> {
    let mut guard = KEY_CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((cached_secret, cached_prev, cached_keys)) = guard.as_ref()
        && *cached_secret == secret
        && *cached_prev == previous
    {
        return cached_keys.clone();
    }
    let derived = keys_from_secrets(secret.clone(), previous.clone());
    *guard = Some((secret, previous, derived.clone()));
    derived
}

/// Resolves the session cookie name from `SESSION_COOKIE` / `ServeOptions`.
/// Empty or `None` uses [`SESSION_COOKIE`]; non-token characters fail with a fix.
pub(crate) fn cookie_name(configured: Option<&str>) -> std::result::Result<String, String> {
    let Some(name) = configured.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(SESSION_COOKIE.to_owned());
    };
    let valid = name.bytes().all(|b| {
        b.is_ascii_graphic()
            && !matches!(
                b,
                b'(' | b')'
                    | b'<'
                    | b'>'
                    | b'@'
                    | b','
                    | b';'
                    | b':'
                    | b'\\'
                    | b'"'
                    | b'/'
                    | b'['
                    | b']'
                    | b'?'
                    | b'='
                    | b'{'
                    | b'}'
            )
    });
    if valid {
        Ok(name.to_owned())
    } else {
        Err(format!(
            "{SESSION_COOKIE_VAR} `{name}` is not a valid HTTP cookie name. Fix: use an ASCII token such as \"sid\" or \"__Host-session\""
        ))
    }
}

/// The values of `SECRET_KEY_BASE_PREVIOUS`, each checked like `SECRET_KEY_BASE`.
pub(crate) fn previous_secrets(previous: Option<String>) -> std::result::Result<Vec<String>, String> {
    let previous = previous.unwrap_or_default();
    let secrets = previous.split(',').map(str::trim).filter(|secret| !secret.is_empty());
    secrets
        .map(|secret| {
            checked_secret(Some(secret.to_owned())).map_err(|_| {
                format!(
                    "{SECRET_KEY_BASE_PREVIOUS} has a value shorter than 64 characters. Fix: list old \
                     SECRET_KEY_BASE values, comma-separated, newest first"
                )
            })
        })
        .collect()
}

/// `SECRET_KEY_BASE` when it is set and long enough, or an error naming the fix.
pub(crate) fn checked_secret(secret: Option<String>) -> std::result::Result<String, String> {
    let fix = "Fix: run `ocre secret`, put the value in .dev.vars as SECRET_KEY_BASE=... for `ocre dev` \
               (`ocre new` does this), and deploy with `ocre deploy`, which uploads it";
    match secret {
        None => Err(format!("the {SECRET_KEY_BASE} secret is not set. {fix}")),
        Some(secret) if secret.len() < 64 => Err(format!("{SECRET_KEY_BASE} is shorter than 64 characters. {fix}")),
        Some(secret) => Ok(secret),
    }
}

/// The current request's session, stored in an encrypted cookie, as an extractor.
///
/// Like Rails' default cookie store: values are serialized as JSON and the
/// cookie is encrypted and authenticated with AES-256-GCM using a key derived
/// from [`SECRET_KEY_BASE`], so clients can neither read nor change it. A
/// cookie that does not decrypt (tampered, or encrypted with a key that is
/// neither `SECRET_KEY_BASE` nor listed in [`SECRET_KEY_BASE_PREVIOUS`])
/// starts an empty session; one encrypted with a previous key is read and
/// re-encrypted with the current key. The cookie is decrypted on first use;
/// changes are sent back as one `Set-Cookie` header when the handler returns,
/// and only if something changed. Clones share the same session.
///
/// Browsers drop cookies over 4 KB: store ids, not records. A response whose
/// session cookie would be larger becomes a 500 (logged, naming that fix).
///
/// By default the cookie lasts until the browser session ends and the
/// session never expires on its own. [`expire_in`](Self::expire_in) sets an
/// expiry time stored inside the encrypted cookie (checked on every request,
/// so an old copy of the cookie cannot be replayed after it), and
/// [`remember_for`](Self::remember_for) also keeps the cookie across browser
/// restarts ("remember me"). Keys starting with `_` are reserved for Ocre.
///
/// Server-side session tracking (list and revoke a user's sessions) is
/// generated by `ocre g auth --db-sessions`, which stores a session id here
/// and the session row in D1.
///
/// Added by [`serve`](crate::serve). Outside `serve` the extractor rejects
/// with [`Error::Internal`]: as an HTML page with the `html` feature, as
/// [`ApiError`](crate::ApiError) JSON without it.
///
/// # Free plan
///
/// Nothing is stored on the server: sessions cost no D1 rows and no KV
/// operations, only a little CPU for AES-GCM.
///
/// # Examples
///
/// ```no_run
/// use axum::response::Redirect;
/// use ocre::{Result, Session};
///
/// async fn login(session: Session) -> Result<Redirect> {
///     session.insert("user_id", 42)?;
///     session.flash("notice", "Signed in.")?;
///     Ok(Redirect::to("/"))
/// }
///
/// async fn current_user_id(session: Session) -> Result<String> {
///     let id: Option<i64> = session.get("user_id")?;
///     Ok(id.map_or("guest".to_owned(), |id| id.to_string()))
/// }
/// # let _ = (login, current_user_id);
/// ```
#[derive(Clone)]
pub struct Session(Arc<Mutex<State>>);

struct State {
    keys: std::result::Result<Keys, String>,
    cookie_name: std::result::Result<String, String>,
    /// Encrypted cookie value from the request, decrypted on first use.
    cookie: Option<String>,
    loaded: bool,
    data: Map<String, Value>,
    /// Flash messages that arrived with this request.
    flash: Map<String, Value>,
    changed: bool,
    secure: bool,
}

impl State {
    fn key(&self) -> Result<&Key> {
        self.keys.as_ref().map(|keys| &keys.current).map_err(|err| Error::internal(err.clone()))
    }

    fn cookie_name(&self) -> Result<&str> {
        self.cookie_name.as_deref().map_err(|err| Error::internal(err.clone()))
    }

    /// The session data in `value`, and whether it was encrypted with a previous key.
    fn decrypt(&self, value: String) -> Result<(Option<Map<String, Value>>, bool)> {
        let keys = self.keys.as_ref().map_err(|err| Error::internal(err.clone()))?;
        let name = self.cookie_name()?.to_owned();
        let mut jar = CookieJar::new();
        jar.add_original(Cookie::new(name.clone(), value));
        for (index, key) in std::iter::once(&keys.current).chain(&keys.previous).enumerate() {
            if let Some(cookie) = jar.private(key).get(&name) {
                return Ok((serde_json::from_str(cookie.value()).ok(), index > 0));
            }
        }
        Ok((None, false))
    }
}

impl Session {
    /// Session for a request with these headers and the default [`SESSION_COOKIE`] name.
    #[cfg(test)]
    pub(crate) fn from_headers(headers: &HeaderMap, keys: std::result::Result<Keys, String>, secure: bool) -> Self {
        Self::from_headers_named(headers, keys, Ok(SESSION_COOKIE.to_owned()), secure)
    }

    /// Session for a request with these headers and configured cookie name.
    /// `secure` marks the cookie `Secure` (HTTPS requests).
    pub(crate) fn from_headers_named(
        headers: &HeaderMap,
        keys: std::result::Result<Keys, String>,
        cookie_name: std::result::Result<String, String>,
        secure: bool,
    ) -> Self {
        let cookie = cookie_name.as_deref().ok().and_then(|name| {
            headers
                .get_all(header::COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(Cookie::split_parse_encoded)
                .filter_map(std::result::Result::ok)
                .find(|cookie| cookie.name() == name)
                .map(|cookie| cookie.value().to_owned())
        });
        Self(Arc::new(Mutex::new(State {
            keys,
            cookie_name,
            cookie,
            loaded: false,
            data: Map::new(),
            flash: Map::new(),
            changed: false,
            secure,
        })))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock already fails the request.
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The state with the cookie decrypted. A cookie that does not decrypt
    /// (tampered, or encrypted with an unknown key) or that expired starts an
    /// empty session; one encrypted with a previous key is re-encrypted.
    fn loaded(&self) -> Result<MutexGuard<'_, State>> {
        let mut state = self.state();
        if !state.loaded {
            if let Some(value) = state.cookie.take() {
                let (data, rotated) = state.decrypt(value)?;
                state.data = data.unwrap_or_default();
                state.changed |= rotated;
            }
            let expires_at = state.data.get(EXPIRES_AT_KEY).and_then(Value::as_i64);
            if expires_at.is_some_and(|expires_at| expires_at <= crate::now()) {
                // Expired: the response deletes the cookie.
                state.data.clear();
                state.changed = true;
            }
            if let Some(Value::Object(flash)) = state.data.remove(FLASH_KEY) {
                state.flash = flash;
                state.changed = true;
            }
            state.loaded = true;
        }
        Ok(state)
    }

    /// The loaded state, marked as changed. Fails without a key or valid cookie name, before any change.
    fn writable(&self) -> Result<MutexGuard<'_, State>> {
        let mut state = self.loaded()?;
        state.cookie_name()?;
        state.key()?;
        state.changed = true;
        Ok(state)
    }

    /// Makes the session expire `seconds` from now; the cookie still ends with the browser session.
    ///
    /// The expiry time is stored inside the encrypted cookie and checked on
    /// every request, so a copied or replayed cookie stops working after it
    /// (Rails' "session expiry" countermeasure): the session then starts
    /// empty. Calling it again moves the expiry. [`clear`](Self::clear)
    /// removes it with everything else. Generated sign-in (`ocre g auth`)
    /// calls it or [`remember_for`](Self::remember_for).
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when [`SECRET_KEY_BASE`] is missing or shorter
    /// than 64 characters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ocre::{Result, Session};
    ///
    /// async fn sign_in(session: Session) -> Result<()> {
    ///     session.insert("user_id", 42)?;
    ///     session.expire_in(24 * 3600) // signed out after a day, even if the tab stays open
    /// }
    /// # let _ = sign_in;
    /// ```
    pub fn expire_in(&self, seconds: i64) -> Result<()> {
        self.set_expiry(seconds, false)
    }

    /// Keeps the session for `seconds`, across browser restarts ("remember me").
    ///
    /// Like [`expire_in`](Self::expire_in), plus a persistent cookie
    /// (`Max-Age` set to the time left), so closing the browser does not sign
    /// the user out. Every later `Set-Cookie` keeps the same end time.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when [`SECRET_KEY_BASE`] is missing or shorter
    /// than 64 characters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ocre::{Result, Session};
    ///
    /// async fn sign_in(session: Session, remember_me: bool) -> Result<()> {
    ///     session.insert("user_id", 42)?;
    ///     if remember_me { session.remember_for(30 * 24 * 3600) } else { session.expire_in(24 * 3600) }
    /// }
    /// # let _ = sign_in;
    /// ```
    pub fn remember_for(&self, seconds: i64) -> Result<()> {
        self.set_expiry(seconds, true)
    }

    fn set_expiry(&self, seconds: i64, persistent: bool) -> Result<()> {
        let mut state = self.writable()?;
        state.data.insert(EXPIRES_AT_KEY.to_owned(), Value::from(crate::now().saturating_add(seconds)));
        if persistent {
            state.data.insert(PERSISTENT_KEY.to_owned(), Value::Bool(true));
        } else {
            state.data.remove(PERSISTENT_KEY);
        }
        Ok(())
    }

    /// When the session expires, in Unix seconds, if [`expire_in`](Self::expire_in)
    /// or [`remember_for`](Self::remember_for) set it.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when the request carries a session cookie but
    /// [`SECRET_KEY_BASE`] is missing or shorter than 64 characters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ocre::{Result, Session};
    ///
    /// async fn expires(session: Session) -> Result<String> {
    ///     Ok(session.expires_at()?.map_or("with the browser".to_owned(), |at| format!("at {at}")))
    /// }
    /// # let _ = expires;
    /// ```
    pub fn expires_at(&self) -> Result<Option<i64>> {
        Ok(self.loaded()?.data.get(EXPIRES_AT_KEY).and_then(Value::as_i64))
    }

    /// Returns the value stored under `key`, or `None` if absent or not deserializable as `T`.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when the request carries a session cookie but
    /// [`SECRET_KEY_BASE`] is missing or shorter than 64 characters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ocre::{Error, Result, Session};
    ///
    /// async fn dashboard(session: Session) -> Result<String> {
    ///     let user_id: i64 = session.get("user_id")?.ok_or(Error::Unauthorized)?;
    ///     Ok(format!("user {user_id}"))
    /// }
    /// # let _ = dashboard;
    /// ```
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        Ok(self.loaded()?.data.get(key).and_then(|value| T::deserialize(value).ok()))
    }

    /// Stores `value` under `key`, replacing any previous value.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when `value` does not serialize to JSON, or when
    /// [`SECRET_KEY_BASE`] is missing or shorter than 64 characters (nothing is
    /// changed then).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ocre::{Result, Session};
    ///
    /// async fn set_theme(session: Session) -> Result<()> {
    ///     session.insert("theme", "dark")
    /// }
    /// # let _ = set_theme;
    /// ```
    pub fn insert(&self, key: &str, value: impl Serialize) -> Result<()> {
        self.insert_json(key, serde_json::to_value(value))
    }

    fn insert_json(&self, key: &str, value: serde_json::Result<Value>) -> Result<()> {
        let value =
            value.map_err(|err| Error::internal(format!("session value for `{key}` is not serializable: {err}")))?;
        self.writable()?.data.insert(key.to_owned(), value);
        Ok(())
    }

    /// Removes `key` and returns whether it was there.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when [`SECRET_KEY_BASE`] is missing or shorter than
    /// 64 characters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ocre::{Result, Session};
    ///
    /// async fn reset_theme(session: Session) -> Result<String> {
    ///     Ok(if session.remove("theme")? { "reset" } else { "already default" }.to_owned())
    /// }
    /// # let _ = reset_theme;
    /// ```
    pub fn remove(&self, key: &str) -> Result<bool> {
        Ok(self.writable()?.data.remove(key).is_some())
    }

    /// Empties the session (sign out); flash messages set during this request are kept.
    ///
    /// The response then deletes the cookie if nothing is left.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when [`SECRET_KEY_BASE`] is missing or shorter than
    /// 64 characters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use axum::response::Redirect;
    /// use ocre::{Result, Session};
    ///
    /// async fn logout(session: Session) -> Result<Redirect> {
    ///     session.clear()?;
    ///     session.flash("notice", "Signed out.")?;
    ///     Ok(Redirect::to("/"))
    /// }
    /// # let _ = logout;
    /// ```
    pub fn clear(&self) -> Result<()> {
        self.writable()?.data.retain(|key, _| key == FLASH_KEY);
        Ok(())
    }

    /// Stores `message` under `kind` to show on the next request, usually after a redirect.
    ///
    /// Kinds are free-form; generated code uses `notice` and `alert`. A second
    /// message of the same kind replaces the first. The next request reads it
    /// with [`Flash`] (or [`flashes`](Self::flashes)), after which it is gone.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when [`SECRET_KEY_BASE`] is missing or shorter than
    /// 64 characters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use axum::response::Redirect;
    /// use ocre::{Result, Session};
    ///
    /// async fn create(session: Session) -> Result<Redirect> {
    ///     session.flash("notice", "Post was successfully created.")?;
    ///     Ok(Redirect::to("/posts"))
    /// }
    /// # let _ = create;
    /// ```
    pub fn flash(&self, kind: &str, message: impl Into<String>) -> Result<()> {
        self.flash_message(kind, message.into())
    }

    fn flash_message(&self, kind: &str, message: String) -> Result<()> {
        let mut state = self.writable()?;
        let flash = state.data.entry(FLASH_KEY).or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(flash) = flash {
            flash.insert(kind.to_owned(), Value::String(message));
        }
        Ok(())
    }

    /// Returns the flash messages set by the previous request and removes them from the session.
    ///
    /// The [`Flash`] extractor calls it.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when the request carries a session cookie but
    /// [`SECRET_KEY_BASE`] is missing or shorter than 64 characters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ocre::{Result, Session};
    ///
    /// async fn index(session: Session) -> Result<String> {
    ///     Ok(session.flashes()?.notice().unwrap_or_default().to_owned())
    /// }
    /// # let _ = index;
    /// ```
    pub fn flashes(&self) -> Result<Flash> {
        let state = self.loaded()?;
        Ok(Flash(state.flash.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()))
    }

    /// Keeps `flash` for the next request too (Rails' `flash.keep`), e.g.
    /// when a page read the messages but redirects again before showing them.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] when [`SECRET_KEY_BASE`] is missing or shorter
    /// than 64 characters.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use axum::response::Redirect;
    /// use ocre::{Flash, Result, Session};
    ///
    /// async fn old_dashboard(session: Session, flash: Flash) -> Result<Redirect> {
    ///     session.keep_flash(&flash)?;
    ///     Ok(Redirect::to("/dashboard"))
    /// }
    /// # let _ = old_dashboard;
    /// ```
    pub fn keep_flash(&self, flash: &Flash) -> Result<()> {
        for (kind, message) in flash.iter() {
            self.flash_message(kind, message.to_owned())?;
        }
        Ok(())
    }

    /// `Set-Cookie` value when the session changed during the request.
    pub(crate) fn set_cookie(&self) -> Result<Option<HeaderValue>> {
        let state = self.state();
        if !state.changed {
            return Ok(None);
        }
        let (key, name, data) = (state.key()?, state.cookie_name()?.to_owned(), &state.data);
        let mut cookie = if data.is_empty() {
            // Not `make_removal`: it reads the clock, which panics on
            // wasm32-unknown-unknown. A past date and Max-Age=0 do the same.
            let mut cookie = Cookie::from(name);
            cookie.set_max_age(cookie::time::Duration::ZERO);
            cookie.set_expires(cookie::time::OffsetDateTime::UNIX_EPOCH);
            cookie
        } else {
            let json = serde_json::to_string(data).expect("JSON values serialize");
            let mut jar = CookieJar::new();
            jar.private_mut(key).add(Cookie::new(name.clone(), json));
            let mut cookie = jar.get(&name).expect("just added").clone();
            if data.get(PERSISTENT_KEY) == Some(&Value::Bool(true)) {
                let expires_at = data.get(EXPIRES_AT_KEY).and_then(Value::as_i64).unwrap_or(0);
                cookie.set_max_age(cookie::time::Duration::seconds(expires_at.saturating_sub(crate::now()).max(0)));
            }
            cookie
        };
        cookie.set_path("/");
        cookie.set_http_only(true);
        cookie.set_same_site(SameSite::Lax);
        cookie.set_secure(state.secure);
        let header = cookie.encoded().to_string();
        if header.len() > MAX_COOKIE_BYTES {
            return Err(Error::internal(format!(
                "the session cookie would be {} bytes; browsers drop cookies over {MAX_COOKIE_BYTES}. Fix: store ids in the session, not records",
                header.len()
            )));
        }
        Ok(Some(HeaderValue::from_str(&header).expect("encoded cookies are valid header values")))
    }
}

impl<S: Sync> FromRequestParts<S> for Session {
    type Rejection = Rejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> std::result::Result<Self, Rejection> {
        parts.extensions.get::<Session>().cloned().ok_or_else(|| {
            reject(Error::internal("no session on this request. Fix: serve the app with `ocre::serve`, which adds it"))
        })
    }
}

/// Flash messages set by the previous request, as an extractor.
///
/// Extracting them removes them from the session, so each message shows once
/// (Rails' `flash`). Rejects like [`Session`] when used outside
/// [`serve`](crate::serve) or when the secret is missing.
///
/// In templates: `{% if let Some(notice) = flash.notice() %}<p>{{ notice }}</p>{% endif %}`.
///
/// # Examples
///
/// ```no_run
/// use ocre::Flash;
///
/// async fn index(flash: Flash) -> String {
///     flash.iter().map(|(kind, message)| format!("{kind}: {message}\n")).collect()
/// }
/// # let _ = index;
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flash(Vec<(String, String)>);

impl Flash {
    /// The message of the given `kind`, if the previous request set one.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(ocre::Flash::default().get("warning"), None);
    /// ```
    pub fn get(&self, kind: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == kind).map(|(_, message)| message.as_str())
    }

    /// The `notice` message (success), same as `flash.get("notice")`.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(ocre::Flash::default().notice(), None);
    /// ```
    pub fn notice(&self) -> Option<&str> {
        self.get("notice")
    }

    /// The `alert` message (failure), same as `flash.get("alert")`.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(ocre::Flash::default().alert(), None);
    /// ```
    pub fn alert(&self) -> Option<&str> {
        self.get("alert")
    }

    /// Every `(kind, message)` pair.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(ocre::Flash::default().iter().count(), 0);
    /// ```
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(kind, message)| (kind.as_str(), message.as_str()))
    }

    /// Whether there is no message.
    ///
    /// # Examples
    ///
    /// ```
    /// assert!(ocre::Flash::default().is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// These messages plus `message` of `kind`, for this response only
    /// (Rails' `flash.now`): render a page with a message without
    /// storing it in the session, e.g. a form shown again with an alert.
    ///
    /// # Examples
    ///
    /// ```
    /// let flash = ocre::Flash::default().now("alert", "Check the highlighted fields.");
    /// assert_eq!(flash.alert(), Some("Check the highlighted fields."));
    /// assert_eq!(flash.clone().now("alert", "Again.").alert(), Some("Again."), "a kind has one message");
    /// ```
    #[must_use]
    pub fn now(self, kind: &str, message: impl Into<String>) -> Self {
        self.with_message(kind, message.into())
    }

    fn with_message(mut self, kind: &str, message: String) -> Self {
        match self.0.iter_mut().find(|(existing, _)| existing == kind) {
            Some(entry) => entry.1 = message,
            None => self.0.push((kind.to_owned(), message)),
        }
        self
    }
}

impl<S: Sync> FromRequestParts<S> for Flash {
    type Rejection = Rejection;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> std::result::Result<Self, Rejection> {
        Session::from_request_parts(parts, state).await?.flashes().map_err(reject)
    }
}

#[cfg(test)]
#[path = "../tests/session.rs"]
mod tests;
