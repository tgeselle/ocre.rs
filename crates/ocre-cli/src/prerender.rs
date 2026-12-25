//! `ocre prerender`: runs the app's native `src/bin/prerender.rs` binary to
//! write static HTML, `sitemap.xml`, `llms.txt` and other files into the
//! assets directory (`public/`) so Workers Static Assets serves them with 0
//! Worker requests and 0 ms CPU on the free plan.

use std::{
    path::Path,
    process::{Command, Stdio},
};

use crate::{
    CliResult, config,
    output::{CliError, Report},
    project::Project,
};

/// Path of the pre-render binary, relative to the app root.
pub const BIN: &str = "src/bin/prerender.rs";

/// Default manifest file tracking generated files outside `public/`.
pub const MANIFEST: &str = ".ocre/prerender.json";

/// Whether the app has a pre-render binary (`src/bin/prerender.rs`).
pub fn exists(root: &Path) -> bool {
    root.join(BIN).is_file()
}

/// `ocre prerender`: runs `src/bin/prerender.rs`.
pub fn command(json: bool) -> CliResult {
    let project = Project::find()?;
    if !exists(&project.root) {
        return Err(CliError::new(format!("{BIN} not found in this app"))
            .hint("run `ocre g prerender` to scaffold src/bin/prerender.rs"));
    }
    let dir = run_binary(&project, json)?;
    Ok(Report { ran: vec![format!("prerendered static pages into {dir}/")], ..Report::new("prerender") })
}

/// Runs `src/bin/prerender.rs` when present (`ocre dev`, `ocre deploy`, `ocre test --e2e`).
pub fn run_if_present(project: &Project, json: bool) -> Result<Option<String>, CliError> {
    if !exists(&project.root) {
        return Ok(None);
    }
    let dir = run_binary(project, json)?;
    Ok(Some(format!("prerendered static pages into {dir}/")))
}

fn run_binary(project: &Project, json: bool) -> Result<String, CliError> {
    let dir = config::assets_directory(&project.root).unwrap_or("public".to_owned());
    let stdout = if json { Stdio::from(std::io::stderr()) } else { Stdio::inherit() };
    let status = Command::new("cargo")
        .args(["run", "--quiet", "--bin", "prerender"])
        .current_dir(&project.root)
        .env("OCRE_PRERENDER_DIR", &dir)
        .env("OCRE_PRERENDER_MANIFEST", MANIFEST)
        .stdin(Stdio::null())
        .stdout(stdout)
        .status()
        .map_err(|err| {
            CliError::new(format!("could not run cargo: {err}")).hint("install Rust with rustup: https://rustup.rs")
        })?;
    if !status.success() {
        return Err(CliError::new(format!("`cargo run --bin prerender` failed ({status})"))
            .hint("fix the error in src/bin/prerender.rs and run `ocre prerender` again"));
    }
    Ok(dir)
}
