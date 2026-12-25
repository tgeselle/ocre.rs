//! `ocre generate prerender`: scaffolds `src/bin/prerender.rs` and `public/_headers`
//! for hybrid static (SSG) + dynamic (SSR/API) apps on the Workers free plan.

use super::Edits;
use crate::{CliResult, config, output::CliError, prerender::BIN, project::Project};

const PRERENDER_RS: &str = r##"//! Build-time static page generator. Run with `ocre prerender` (and
//! automatically by `ocre dev`, `ocre deploy`, and `ocre test --e2e`).
//!
//! Files written into `public/` are served by Cloudflare Workers Static Assets
//! before the Worker runs: 0 Worker requests and 0 ms CPU on the free plan.
//! Dynamic routes (`/api/*`, `/up`, authenticated pages) keep running in the
//! Worker alongside them.

use askama::Template;
use ocre::prerender::Site;

#[derive(Template)]
#[template(path = "home.html")]
struct HomeView;

#[derive(Template)]
#[template(
    source = r#"{% extends "layout.html" %}{% block title %}Not found{% endblock %}{% block content %}<h1>404</h1><p>Not found</p>{% endblock %}"#,
    ext = "html"
)]
struct NotFoundView;

fn main() -> ocre::Result<()> {
    let mut site = Site::from_env();
    site.template("/", &HomeView)?;
    site.template("/404.html", &NotFoundView)?;
    // Add more static pages, sitemaps or llms.txt here:
    // site.template("/about", &AboutView)?;
    // site.sitemap(&sitemap)?;
    // site.llms_txt(&llms)?;
    let summary = site.finish()?;
    println!(
        "prerendered: {} written, {} unchanged, {} removed",
        summary.written, summary.unchanged, summary.removed
    );
    Ok(())
}
"##;

const HEADERS: &str = r#"# Headers Cloudflare Workers Static Assets attaches to files in public/.
# Static files bypass the Worker (0 Worker requests, 0 ms CPU), so security
# headers for pre-rendered pages belong here.
/*
  X-Content-Type-Options: nosniff
  X-Frame-Options: SAMEORIGIN
  Referrer-Policy: strict-origin-when-cross-origin
  Permissions-Policy: camera=(), microphone=(), geolocation=(), payment=(), usb=()
  Strict-Transport-Security: max-age=63072000

# Fingerprinted assets under /assets/ can be cached forever by browsers and CDNs.
/assets/*
  Cache-Control: public, max-age=31536000, immutable
"#;

pub fn prerender(project: &Project) -> CliResult {
    if project.api_only {
        return Err(CliError::new("static pre-rendering is for HTML pages; this app is API-only")
            .hint("create a full-stack app (`ocre new <name> --no-db`) to pre-render HTML into public/"));
    }
    let mut edits = Edits::new(project);
    let assets = config::assets_directory(&project.root).unwrap_or("public".to_owned());
    edits.create(BIN, PRERENDER_RS.to_owned())?;
    let headers_path = format!("{assets}/_headers");
    if !edits.exists(&headers_path) {
        edits.create(&headers_path, HEADERS.to_owned())?;
    }
    if let Some(cargo) = edits.read("Cargo.toml")?
        && cargo.contains(r#"crate-type = ["cdylib"]"#)
    {
        edits.update("Cargo.toml", cargo.replace(r#"crate-type = ["cdylib"]"#, r#"crate-type = ["cdylib", "rlib"]"#));
    }
    let mut report = edits.apply("generate prerender")?;
    report.next = vec![
        "ocre prerender".to_owned(),
        format!(
            "for free static 404s alongside dynamic routes, set `assets: {{ htmlHandling: \"drop-trailing-slash\", notFoundHandling: \"404-page\", runWorkerFirst: [\"/api/*\", \"/up\"] }}` in {}",
            config::FILE
        ),
        "ocre dev".to_owned(),
    ];
    Ok(report)
}
