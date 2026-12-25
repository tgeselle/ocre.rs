//! Build-time pre-rendering of static pages and files into `public/` for Workers Static Assets.
//!
//! Files in `public/` are served by Cloudflare before the Worker runs: **0 Worker
//! requests and 0 ms of CPU**, unlimited on the free plan. Dynamic routes
//! (`/api/*`, `/up`, authenticated pages...) stay in the Worker alongside them.
//!
//! Write a native binary in `src/bin/prerender.rs` (scaffolded by `ocre g prerender`)
//! that uses [`Site::from_env`] to render askama templates, [`Sitemap`]
//! and [`LlmsTxt`] into `public/`. `ocre prerender`, `ocre dev`,
//! `ocre deploy` and `ocre test --e2e` run it automatically when present.
//!
//! Clean URLs map to files that Workers Static Assets serves without redirects
//! under its default `auto-trailing-slash` handling:
//!
//! | URL path | File written |
//! |---|---|
//! | `/` | `public/index.html` |
//! | `/about` | `public/about.html` |
//! | `/blog/welcome` | `public/blog/welcome.html` |
//! | `/blog/` | `public/blog/index.html` |
//! | `/404.html` | `public/404.html` |
//!
//! Previously generated files removed from a later run are deleted automatically
//! using a manifest kept outside `public/` (`.ocre/prerender.json`), while
//! hand-authored files (`public/robots.txt`, `public/_headers`, images) are
//! never touched.
//!
//! # Examples
//!
//! ```no_run
//! use ocre::prerender::Site;
//!
//! fn main() -> ocre::Result<()> {
//!     let mut site = Site::from_env();
//!     site.page("/", "<h1>Home</h1>")?;
//!     site.page("/about", "<h1>About</h1>")?;
//!     site.file("/robots.txt", "User-agent: *\nAllow: /\n")?;
//!     let summary = site.finish()?;
//!     println!("prerendered {} written, {} unchanged, {} removed", summary.written, summary.unchanged, summary.removed);
//!     Ok(())
//! }
//! ```

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use crate::{
    Error, Result,
    seo::{LlmsTxt, Sitemap},
};

/// Environment variable naming the output directory: `OCRE_PRERENDER_DIR` (default `public`).
pub const DIR_ENV: &str = "OCRE_PRERENDER_DIR";
/// Environment variable naming the manifest file: `OCRE_PRERENDER_MANIFEST` (default `.ocre/prerender.json`).
pub const MANIFEST_ENV: &str = "OCRE_PRERENDER_MANIFEST";
/// Default output directory when [`DIR_ENV`] is unset.
pub const DEFAULT_DIR: &str = "public";
/// Default manifest path when [`MANIFEST_ENV`] is unset.
pub const DEFAULT_MANIFEST: &str = ".ocre/prerender.json";

/// Counts reported by [`Site::finish`].
///
/// # Examples
///
/// ```
/// let summary = ocre::prerender::Summary::default();
/// assert_eq!((summary.written, summary.unchanged, summary.removed), (0, 0, 0));
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Summary {
    /// Files created or updated because their contents changed.
    pub written: usize,
    /// Files already up to date on disk and left untouched.
    pub unchanged: usize,
    /// Stale files from an earlier run removed because the new run did not emit them.
    pub removed: usize,
}

/// Collector of static pages and files to write into the assets directory.
///
/// Build one with [`Site::from_env`] in `src/bin/prerender.rs`, or
/// [`Site::new`] in tests, queue pages and files, and finish with
/// [`Site::finish`].
#[derive(Debug, Clone)]
pub struct Site {
    root: PathBuf,
    manifest: Option<PathBuf>,
    files: BTreeMap<String, Vec<u8>>,
}

impl Site {
    /// A site writing into `dir` without a stale-file manifest.
    ///
    /// Call [`manifest`](Self::manifest) to track and remove stale files across runs.
    ///
    /// # Examples
    ///
    /// ```
    /// let site = ocre::prerender::Site::new("public");
    /// # let _ = site;
    /// ```
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { root: dir.into(), manifest: None, files: BTreeMap::new() }
    }

    /// A site configured from [`DIR_ENV`] (default `public`) and [`MANIFEST_ENV`] (default `.ocre/prerender.json`).
    ///
    /// `ocre prerender`, `ocre dev` and `ocre deploy` set those variables to
    /// match `assetsDirectory` in `wrangler.config.ts`. Setting
    /// `OCRE_PRERENDER_MANIFEST` to an empty string turns manifest tracking off.
    ///
    /// # Examples
    ///
    /// ```
    /// let site = ocre::prerender::Site::from_env();
    /// # let _ = site;
    /// ```
    pub fn from_env() -> Self {
        Self::from_lookup(&|name| std::env::var(name).ok())
    }

    fn from_lookup(var: &dyn Fn(&str) -> Option<String>) -> Self {
        let dir = var(DIR_ENV).filter(|v| !v.trim().is_empty()).unwrap_or_else(|| DEFAULT_DIR.to_owned());
        let manifest = match var(MANIFEST_ENV) {
            Some(path) if path.trim().is_empty() => None,
            Some(path) => Some(PathBuf::from(path)),
            None => Some(PathBuf::from(DEFAULT_MANIFEST)),
        };
        Self { root: PathBuf::from(dir), manifest, files: BTreeMap::new() }
    }

    /// Sets the manifest file used to prune stale generated files across runs.
    ///
    /// Keep the manifest outside `public/` (e.g. `.ocre/prerender.json`) so it
    /// is never published as a static asset.
    ///
    /// # Examples
    ///
    /// ```
    /// let site = ocre::prerender::Site::new("public").manifest(".ocre/prerender.json");
    /// # let _ = site;
    /// ```
    #[must_use]
    pub fn manifest(mut self, path: impl Into<PathBuf>) -> Self {
        self.manifest = Some(path.into());
        self
    }

    /// Queues an HTML page for `url_path` (`/` -> `index.html`, `/about` -> `about.html`, `/blog/` -> `blog/index.html`).
    ///
    /// Paths already ending in `.html` or `.htm` (such as `/404.html`) are
    /// written under that exact name.
    ///
    /// # Errors
    ///
    /// [`Error::BadRequest`] when `url_path` does not start with `/` or
    /// contains invalid path segments (`..`, backslashes, `?`, `#`).
    ///
    /// # Examples
    ///
    /// ```
    /// let mut site = ocre::prerender::Site::new("public");
    /// site.page("/", "<h1>Home</h1>")?;
    /// site.page("/about", "<h1>About</h1>")?;
    /// # Ok::<(), ocre::Error>(())
    /// ```
    pub fn page(&mut self, url_path: &str, html: impl Into<String>) -> Result<&mut Self> {
        self.insert_page(url_path, html.into())
    }

    fn insert_page(&mut self, url_path: &str, html: String) -> Result<&mut Self> {
        let relative = page_file(url_path)?;
        self.files.insert(relative, html.into_bytes());
        Ok(self)
    }

    /// Renders an askama template and queues it for `url_path`, like [`page`](Self::page).
    ///
    /// # Errors
    ///
    /// [`Error::BadRequest`] for an invalid `url_path`, or [`Error::Internal`]
    /// if the template fails to render.
    ///
    /// # Examples
    ///
    /// ```
    /// use askama::Template;
    /// use ocre::prerender::Site;
    ///
    /// #[derive(Template)]
    /// #[template(source = "<h1>{{ title }}</h1>", ext = "html")]
    /// struct Page<'a> { title: &'a str }
    ///
    /// let mut site = Site::new("public");
    /// site.template("/", &Page { title: "Hello" })?;
    /// # Ok::<(), ocre::Error>(())
    /// ```
    #[cfg(feature = "html")]
    #[cfg_attr(docsrs, doc(cfg(feature = "html")))]
    pub fn template<T: askama::Template>(&mut self, url_path: &str, view: &T) -> Result<&mut Self> {
        let html = view.render()?;
        self.page(url_path, html)
    }

    /// Queues an exact file path relative to the assets directory (`/sitemap.xml`, `/robots.txt`, `/blog/post.md`).
    ///
    /// A leading `/` is optional.
    ///
    /// # Errors
    ///
    /// [`Error::BadRequest`] when `path` is empty, ends with `/`, or contains
    /// invalid segments (`..`, `.`, backslashes, `?`, `#`).
    ///
    /// # Examples
    ///
    /// ```
    /// let mut site = ocre::prerender::Site::new("public");
    /// site.file("/robots.txt", "User-agent: *\nAllow: /\n")?;
    /// # Ok::<(), ocre::Error>(())
    /// ```
    pub fn file(&mut self, path: &str, contents: impl AsRef<[u8]>) -> Result<&mut Self> {
        self.insert_file(path, contents.as_ref().to_vec())
    }

    fn insert_file(&mut self, path: &str, contents: Vec<u8>) -> Result<&mut Self> {
        let relative = exact_file(path)?;
        self.files.insert(relative, contents);
        Ok(self)
    }

    /// Queues `sitemap` as `/sitemap.xml`.
    ///
    /// # Errors
    ///
    /// Never fails in practice; returns [`Result`] for consistency with [`file`](Self::file).
    ///
    /// # Examples
    ///
    /// ```
    /// use ocre::{prerender::Site, seo::Sitemap};
    ///
    /// let mut site = Site::new("public");
    /// site.sitemap(&Sitemap::new())?;
    /// # Ok::<(), ocre::Error>(())
    /// ```
    pub fn sitemap(&mut self, sitemap: &Sitemap) -> Result<&mut Self> {
        self.file("/sitemap.xml", sitemap.to_xml())
    }

    /// Queues `llms` as `/llms.txt`.
    ///
    /// # Errors
    ///
    /// Never fails in practice; returns [`Result`] for consistency with [`file`](Self::file).
    ///
    /// # Examples
    ///
    /// ```
    /// use ocre::{prerender::Site, seo::LlmsTxt};
    ///
    /// let mut site = Site::new("public");
    /// site.llms_txt(&LlmsTxt::new("Demo", "A demo site."))?;
    /// # Ok::<(), ocre::Error>(())
    /// ```
    pub fn llms_txt(&mut self, llms: &LlmsTxt) -> Result<&mut Self> {
        self.file("/llms.txt", llms.to_string())
    }

    /// Writes changed files to disk and removes stale files recorded in the previous manifest.
    ///
    /// Files whose contents already match disk are left untouched so file
    /// modification times stay stable. Hand-authored files not listed in the
    /// manifest are never deleted.
    ///
    /// # Errors
    ///
    /// [`Error::Internal`] if a directory, file or manifest cannot be read or written.
    pub fn finish(self) -> Result<Summary> {
        let mut summary = Summary::default();
        for (relative, contents) in &self.files {
            let full = self.root.join(relative);
            if fs::read(&full).ok().as_deref() == Some(contents.as_slice()) {
                summary.unchanged += 1;
                continue;
            }
            ensure_parent(&full)?;
            write_bytes(&full, contents)?;
            summary.written += 1;
        }
        if let Some(manifest_path) = &self.manifest {
            let previous = read_manifest(manifest_path)?;
            for old in previous {
                if !self.files.contains_key(&old) && exact_file(&old).is_ok() {
                    let full = self.root.join(&old);
                    if full.is_file() {
                        fs::remove_file(&full).map_err(|err| io_error("remove", &full, err))?;
                        prune_empty_parents(full.parent(), &self.root);
                        summary.removed += 1;
                    }
                }
            }
            ensure_parent(manifest_path)?;
            let current: Vec<&str> = self.files.keys().map(String::as_str).collect();
            let json = serde_json::to_string_pretty(&current).expect("string list serializes");
            write_bytes(manifest_path, format!("{json}\n").as_bytes())?;
        }
        Ok(summary)
    }
}

fn write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes).map_err(|err| io_error("write", path, err))
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| io_error("create directory", parent, err))?;
    }
    Ok(())
}

/// Maps a URL path to its static HTML file relative to `public/`.
pub(crate) fn page_file(url_path: &str) -> Result<String> {
    if !url_path.starts_with('/') {
        return Err(Error::bad_request(format!("prerender page path `{url_path}` must start with `/`")));
    }
    if url_path == "/" {
        return Ok("index.html".to_owned());
    }
    let trailing = url_path.ends_with('/');
    let trimmed = url_path.trim_matches('/');
    let clean = check_segments(url_path, trimmed)?;
    if trailing {
        Ok(format!("{clean}/index.html"))
    } else if clean.ends_with(".html") || clean.ends_with(".htm") {
        Ok(clean)
    } else {
        Ok(format!("{clean}.html"))
    }
}

/// Validates and normalizes an exact file path relative to `public/`.
pub(crate) fn exact_file(path: &str) -> Result<String> {
    if path.ends_with('/') {
        return Err(Error::bad_request(format!("prerender file path `{path}` must name a file, not a directory")));
    }
    check_segments(path, path.trim_start_matches('/'))
}

fn check_segments(raw: &str, trimmed: &str) -> Result<String> {
    if trimmed.is_empty() || raw.contains(['\\', '\0', '?', '#']) {
        return Err(Error::bad_request(format!("invalid prerender path `{raw}`")));
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(Error::bad_request(format!("invalid prerender path `{raw}`")));
        }
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

fn read_manifest(path: &Path) -> Result<Vec<String>> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|err| Error::internal(format!("cannot parse prerender manifest {}: {err}", path.display()))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(io_error("read", path, err)),
    }
}

fn prune_empty_parents(mut dir: Option<&Path>, root: &Path) {
    while let Some(current) = dir {
        if current == root || !current.starts_with(root) {
            break;
        }
        if fs::remove_dir(current).is_err() {
            break;
        }
        dir = current.parent();
    }
}

fn io_error(action: &str, path: &Path, err: std::io::Error) -> Error {
    Error::internal(format!("prerender could not {action} {}: {err}", path.display()))
}

#[cfg(test)]
#[path = "../tests/prerender.rs"]
mod tests;
