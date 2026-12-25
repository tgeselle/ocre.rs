//! Code that calls the Workers JavaScript runtime. It only runs inside
//! workerd, so it is exercised by the end-to-end tests
//! (`crates/ocre-cli/tests/system/e2e.rs`) rather than by native unit tests.

pub(crate) mod alerts;
pub(crate) mod cache;
#[cfg(target_arch = "wasm32")]
mod crypto;
mod ctx;
mod d1;
pub(crate) mod errors;
#[cfg(feature = "graphql")]
mod graphql;
pub(crate) mod http;
pub(crate) mod jobs;
pub(crate) mod jwt;
pub(crate) mod mail;
pub(crate) mod oauth;
#[cfg(feature = "push")]
pub(crate) mod push;
mod query;
#[cfg(feature = "realtime")]
pub(crate) mod realtime;
pub(crate) mod resumable;
pub(crate) mod s3;
pub(crate) mod secrets;
pub(crate) mod security;
pub(crate) mod seo;
pub(crate) mod storage;
pub(crate) mod webhooks;

#[cfg(target_arch = "wasm32")]
pub(crate) use crypto::{pbkdf2_sha256, unix_millis};
pub use ctx::Ctx;
pub use d1::Db;
#[cfg(feature = "graphql")]
pub use graphql::routes as graphql_routes;

use axum::{Router, body::Body, extract::MatchedPath, http::Method, middleware};
use tower_service::Service;
use worker::{Env, HttpRequest, web_sys};

use crate::{Result, protect, session};

/// Options for [`serve_with`]: customize session cookie naming and pass the Worker execution context.
///
/// Build with [`ServeOptions::new`] and chain setters; adding new options in
/// `1.x` is backwards-compatible.
///
/// # Examples
///
/// ```no_run
/// use axum::{Router, routing::get};
/// use ocre::{Ctx, ServeOptions};
///
/// #[worker::event(fetch)]
/// async fn fetch(
///     req: worker::HttpRequest,
///     env: worker::Env,
///     ctx: worker::Context,
/// ) -> worker::Result<worker::web_sys::Response> {
///     let options = ServeOptions::new().session_cookie("sid").execution_context(ctx);
///     ocre::serve_with(Router::<Ctx>::new().route("/up", get(|| async { "OK" })), req, env, options).await
/// }
/// # fn main() {}
/// ```
#[derive(Default)]
#[non_exhaustive]
pub struct ServeOptions {
    session_cookie: Option<String>,
    execution_context: Option<worker::Context>,
}

impl ServeOptions {
    /// Default options: session cookie from the [`SESSION_COOKIE_VAR`](crate::SESSION_COOKIE_VAR)
    /// Worker variable (defaulting to [`SESSION_COOKIE`](crate::SESSION_COOKIE)) and synchronous
    /// flushing of error reports and events.
    ///
    /// # Examples
    ///
    /// ```
    /// let _options = ocre::ServeOptions::new();
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the session cookie name (taking precedence over the `SESSION_COOKIE` Worker variable).
    ///
    /// # Examples
    ///
    /// ```
    /// let _options = ocre::ServeOptions::new().session_cookie("sid");
    /// ```
    #[must_use]
    pub fn session_cookie(mut self, name: impl Into<String>) -> Self {
        self.session_cookie = Some(name.into());
        self
    }

    /// Hands the Worker's [`worker::Context`] to [`serve_with`] so error reports
    /// and structured events flush in `ctx.wait_until(...)` after the response
    /// goes out instead of delaying the client.
    #[must_use]
    pub fn execution_context(mut self, ctx: worker::Context) -> Self {
        self.execution_context = Some(ctx);
        self
    }
}

/// The app's public origin (`APP_URL`), without a trailing `/`, e.g. `https://example.com`.
///
/// Reads the [`APP_URL`](crate::mail::APP_URL) Worker variable (no binding call).
/// Use it for sitemaps, `robots.txt`, `llms.txt`, OAuth callbacks and edge cache keys.
///
/// # Errors
///
/// [`Error::Internal`](crate::Error::Internal) (500) when `APP_URL` is unset or
/// not an `http(s)` URL, naming the fix.
///
/// # Examples
///
/// ```no_run
/// use axum::extract::State;
/// use ocre::{Ctx, Result};
///
/// async fn canonical(State(ctx): State<Ctx>) -> Result<String> {
///     Ok(format!("{}/about", ocre::app_url(&ctx)?))
/// }
/// # let _ = canonical;
/// ```
pub fn app_url(ctx: &Ctx) -> Result<String> {
    Ok(url(ctx, "/")?.trim_end_matches('/').to_owned())
}

/// An absolute URL for `path` on the app's public address (`APP_URL`), e.g. `https://example.com/posts/1`.
///
/// A `path` that is already absolute is returned as is. Reads the
/// [`APP_URL`](crate::mail::APP_URL) Worker variable (no binding call).
/// [`mail::url`](crate::mail::url) calls this.
///
/// # Errors
///
/// [`Error::Internal`](crate::Error::Internal) (500) when `APP_URL` is unset or
/// not an `http(s)` URL, naming the fix.
///
/// # Examples
///
/// ```no_run
/// use axum::extract::State;
/// use ocre::{Ctx, Result};
///
/// async fn link(State(ctx): State<Ctx>) -> Result<String> {
///     ocre::url(&ctx, "/posts/1")
/// }
/// # let _ = link;
/// ```
pub fn url(ctx: &Ctx, path: &str) -> Result<String> {
    let base = ctx.env().var(crate::mail::APP_URL).ok().map(|value| value.to_string());
    crate::mail::absolute_url(base, path)
}

/// Runs one request through the application router: the Worker `fetch` entry point.
///
/// Builds a [`Ctx`] from `env`, gives it to `routes` as axum state, and wraps
/// the router with the middleware every Ocre app runs (outermost first):
///
/// 1. Security headers on every response (`X-Content-Type-Options: nosniff`,
///    `X-Frame-Options: SAMEORIGIN`, `Referrer-Policy`, HSTS on HTTPS...); a
///    handler's own value wins.
/// 2. Host authorization: when the [`ALLOWED_HOSTS`](crate::ALLOWED_HOSTS)
///    Worker variable is set, other hosts get `403 Forbidden`.
/// 3. CORS for the origins listed in the [`ALLOWED_ORIGINS`](crate::ALLOWED_ORIGINS)
///    Worker variable (no CORS layer when it is empty).
/// 4. Cross-origin request protection (CSRF) without tokens: unsafe requests a
///    browser sends from another site (`Sec-Fetch-Site`, or `Origin` against
///    `Host`) get `403 Forbidden`.
/// 5. The encrypted cookie [`Session`](crate::Session), keyed from the
///    [`SECRET_KEY_BASE`](crate::SECRET_KEY_BASE) secret (and, during a
///    rotation, [`SECRET_KEY_BASE_PREVIOUS`](crate::SECRET_KEY_BASE_PREVIOUS)).
///
/// A missing or short `SECRET_KEY_BASE` does not fail every request: only
/// handlers that touch the session get [`Error::Internal`](crate::Error::Internal),
/// naming the fix (`ocre secret`, `.dev.vars`).
///
/// The request also carries the [`Ctx`] as an extension, so the app's own
/// middleware (`axum::middleware::from_fn`) can reach the bindings with an
/// `Extension(ctx): Extension<Ctx>` argument, as handlers do with `State`.
///
/// Files from [`storage::serve`](crate::storage::serve) go out as R2's own
/// stream, so the Worker spends no CPU copying them and `Content-Length` is
/// kept.
///
/// Around the router, `serve` picks the request id ([`RequestId`](crate::RequestId))
/// and tags [`Ctx::log`] with it, the method and the path; answers with an
/// `X-Request-Id` header; reports an [`Error::Internal`](crate::Error::Internal)
/// response through [`Ctx::errors`] (logged as `[ocre] <message>`, then
/// sent to the [`errors`](crate::errors) subscribers); and logs
/// `GET /posts 200 in 40 ms (db: 3 queries, 12 ms)` at `debug`. Debug
/// builds (`ocre dev`) also add a `Server-Timing` header (D1 time and
/// total, in the browser's Network panel) and show the development error
/// page: a 500 page with the internal message, the request's details
/// (secrets filtered) and the D1 statements it ran, or `error.detail` in a
/// JSON error; and they mount [`DEV_STORAGE_PATH`](crate::storage::DEV_STORAGE_PATH),
/// the route presigned storage URLs point to in development. Release
/// builds (`ocre deploy`) never show internal details.
///
/// # Errors
///
/// Returns a [`worker::Error`] only when the response cannot be converted to a
/// JavaScript `Response`. Handler errors are responses (an HTML page or JSON),
/// not `Err`.
///
/// # Free plan
///
/// One call per Worker request (100,000 a day); the middleware itself reads no
/// D1 rows and no KV keys: sessions live in the cookie.
///
/// # Examples
///
/// `src/lib.rs` of a generated app:
///
/// ```no_run
/// use axum::{Router, routing::get};
/// use ocre::Ctx;
///
/// fn routes() -> Router<Ctx> {
///     Router::new().route("/up", get(|| async { "OK" }))
/// }
///
/// #[worker::event(fetch)]
/// async fn fetch(
///     req: worker::HttpRequest,
///     env: worker::Env,
///     _ctx: worker::Context,
/// ) -> worker::Result<worker::web_sys::Response> {
///     ocre::serve(routes(), req, env).await
/// }
/// # fn main() {}
/// ```
pub async fn serve(routes: Router<Ctx>, req: HttpRequest, env: Env) -> worker::Result<web_sys::Response> {
    serve_with(routes, req, env, ServeOptions::new()).await
}

/// Like [`serve`], with [`ServeOptions`] for custom session cookie names, `wait_until` flushing and future `1.x` options.
///
/// When [`ServeOptions::execution_context`] is set, pending error reports and
/// structured events are delivered via `ctx.wait_until(...)` so outbound
/// reporting calls do not add latency to the HTTP response.
pub async fn serve_with(
    routes: Router<Ctx>,
    req: HttpRequest,
    env: Env,
    options: ServeOptions,
) -> worker::Result<web_sys::Response> {
    let var = |name: &str| env.var(name).ok().map(|var| var.to_string());
    let secret = |name: &str| env.secret(name).ok().map(|secret| secret.to_string());
    let dev = cfg!(debug_assertions);
    let cookie_override = options.session_cookie.or_else(|| var(session::SESSION_COOKIE_VAR));
    let config = protect::Config {
        keys: session::cached_keys(secret(session::SECRET_KEY_BASE), secret(session::SECRET_KEY_BASE_PREVIOUS)),
        session_cookie: session::cookie_name(cookie_override.as_deref()),
        allowed_origins: protect::parse_origins(var(protect::ALLOWED_ORIGINS)),
        allowed_hosts: protect::parse_hosts(var(protect::ALLOWED_HOSTS)),
        dev,
    };
    let replicas = crate::replicas::enabled(var(crate::replicas::REPLICAS_VAR).as_deref());
    let started = crate::clock::now_millis();
    let is_head = *req.method() == Method::HEAD;
    let request_id = crate::request::request_id(req.headers());
    let details = crate::errors::RequestDetails::new(&request_id, req.method().as_str(), req.uri(), req.headers(), dev);
    let ctx = Ctx::new(env).with_log(details.logger());
    if replicas {
        ctx.memo().start_replicas(req.method(), req.headers());
    }
    let mut req = req;
    req.extensions_mut().insert(ctx.clone());
    req.extensions_mut().insert(crate::RequestId(request_id));
    // Debug builds: presigned storage URLs point to this route on the local bucket.
    let routes = if dev { routes.merge(s3::dev_routes()) } else { routes };
    let routes = routes.route_layer(middleware::from_fn(capture_route));
    let mut app = protect::wrap(routes.with_state(ctx.clone()), config);
    let response = app.call(req).await?;
    let total_ms = crate::clock::now_millis() - started;
    let mut response = crate::errors::finish(response, &details, ctx.errors(), ctx.timings(), total_ms, dev).await;
    if let Some(execution) = options.execution_context {
        let flush_ctx = ctx.clone();
        execution.wait_until(async move {
            errors::flush(&flush_ctx).await;
        });
    } else {
        errors::flush(&ctx).await;
    }
    // After a write, the visitor's next requests resume from its bookmark.
    for (binding, bookmark) in ctx.memo().bookmarks() {
        if let Some(cookie) = crate::replicas::bookmark_cookie(&binding, &bookmark) {
            response.headers_mut().append(axum::http::header::SET_COOKIE, cookie);
        }
    }
    if is_head {
        let _ = response.extensions_mut().remove::<storage::R2Stream>();
        *response.body_mut() = Body::empty();
        return worker::response_to_wasm(response);
    }
    match response.extensions_mut().remove::<storage::R2Stream>() {
        Some(stream) => storage::into_js_response(response, stream),
        None => worker::response_to_wasm(response),
    }
}

async fn capture_route(req: axum::extract::Request, next: middleware::Next) -> axum::response::Response {
    let route = req.extensions().get::<MatchedPath>().map(|matched| format!("{} {}", req.method(), matched.as_str()));
    let mut response = next.run(req).await;
    if let Some(route) = route {
        response.extensions_mut().insert(crate::errors::MatchedRoute(route));
    }
    response
}

/// Waits `duration` without using CPU (JavaScript's `setTimeout`): pacing for [`sse`](crate::sse) streams and polling.
///
/// On Workers, time spent waiting is not CPU time: the free plan's 10 ms
/// per request only counts the work between waits. An HTTP request may wait
/// as long as its client stays connected; a queue or scheduled invocation
/// is limited to 15 minutes of wall time. The returned future is `Send`, so
/// it can be awaited in handlers and in [`sse::stream`](crate::sse::stream)
/// steps. Only runs on Workers (natively it panics, like every binding).
///
/// # Examples
///
/// ```no_run
/// use std::time::Duration;
///
/// async fn slow() -> &'static str {
///     ocre::sleep(Duration::from_millis(500)).await;
///     "done"
/// }
/// # let _ = slow;
/// ```
pub fn sleep(duration: std::time::Duration) -> impl Future<Output = ()> + Send {
    worker::send::SendFuture::new(worker::Delay::from(duration))
}
