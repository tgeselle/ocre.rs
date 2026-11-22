//! One wasm-bindgen CLI per version, kept by Ocre and handed to worker-build.
//!
//! worker-build downloads the CLI matching the app's `wasm-bindgen` crate
//! into a cache shared by the whole machine, and on a miss it first deletes
//! every other cached version. Two apps on different versions building at
//! the same time (two agents' worktrees, an app and its neighbour) therefore
//! delete each other's CLI in the middle of a build: "Error: Running the
//! wasm-bindgen CLI ... No such file or directory", and `ocre test --e2e`
//! reports that the test server did not get ready.
//!
//! [`pin`] gives the build the app's own version instead: Ocre keeps each
//! version in its own directory of its cache, never deleted for another, and
//! names it in `WASM_BINDGEN_BIN`, which worker-build takes before its cache.
//! Whatever goes wrong (no network, an unknown platform), the build goes on
//! with worker-build's cache as before.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// worker-build's variable: the wasm-bindgen CLI to use instead of its cache.
const VARIABLE: &str = "WASM_BINDGEN_BIN";

/// Points `command`'s build at Ocre's copy of the wasm-bindgen CLI the app
/// at `root` needs, downloading it the first time. A `WASM_BINDGEN_BIN`
/// already set is kept.
pub fn pin(command: &mut Command, root: &Path) {
    if std::env::var_os(VARIABLE).is_some() {
        return;
    }
    let Some(version) = std::fs::read_to_string(root.join("Cargo.lock")).ok().and_then(|lock| locked_version(&lock))
    else {
        return;
    };
    let (Some(cache), Some(target)) = (cache_root(), target()) else { return };
    match install(&cache, &version, target, &release_url(&version, target)) {
        Ok(cli) => {
            command.env(VARIABLE, cli);
        }
        Err(err) => eprintln!(
            "ocre: wasm-bindgen {version} not kept in {} ({err}): worker-build uses its shared cache",
            cache.display()
        ),
    }
}

/// The `wasm-bindgen` crate's version in a Cargo.lock.
fn locked_version(lock: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Lock {
        #[serde(default)]
        package: Vec<Package>,
    }
    #[derive(serde::Deserialize)]
    struct Package {
        name: String,
        version: String,
    }
    toml::from_str::<Lock>(lock).ok()?.package.into_iter().find(|p| p.name == "wasm-bindgen").map(|p| p.version)
}

/// Where Ocre keeps its copies: the user's cache directory.
fn cache_root() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(target_os = "macos") {
        var("HOME")?.join("Library/Caches")
    } else if cfg!(windows) {
        var("LOCALAPPDATA")?
    } else {
        var("XDG_CACHE_HOME").or_else(|| Some(var("HOME")?.join(".cache")))?
    };
    Some(base.join("ocre").join("wasm-bindgen"))
}

/// The release archive's target for this machine, as worker-build picks it.
fn target() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux" | "freebsd" | "netbsd" | "openbsd" | "android", "aarch64") => "aarch64-unknown-linux-musl",
        ("linux" | "freebsd" | "netbsd" | "openbsd", "x86_64") => "x86_64-unknown-linux-musl",
        ("windows", "x86_64" | "aarch64") => "x86_64-pc-windows-msvc",
        _ => return None,
    })
}

fn release_url(version: &str, target: &str) -> String {
    format!(
        "https://github.com/wasm-bindgen/wasm-bindgen/releases/download/{version}/wasm-bindgen-{version}-{target}.tar.gz"
    )
}

/// The CLI of `version` under `cache`, fetched from `url` when it is not
/// there yet. The archive is unpacked beside its final directory and moved
/// there in one rename, so a build never sees half a copy, and two builds
/// fetching at once both end with a whole one.
fn install(cache: &Path, version: &str, target: &str, url: &str) -> io::Result<PathBuf> {
    let home = cache.join(format!("{version}-{target}"));
    let cli = home.join(if cfg!(windows) { "wasm-bindgen.exe" } else { "wasm-bindgen" });
    if cli.is_file() {
        return Ok(cli);
    }
    std::fs::create_dir_all(cache)?;
    let staging = cache.join(format!(".{version}-{target}.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let placed = download(url, &staging.join("archive.tar.gz"))
        .and_then(|()| unpack(&staging.join("archive.tar.gz"), &staging))
        .and_then(|()| {
            let unpacked = staging.join(cli.file_name().unwrap_or_default());
            if !unpacked.is_file() {
                return Err(io::Error::other(format!("no {} in {url}", unpacked.display())));
            }
            std::fs::remove_file(staging.join("archive.tar.gz"))?;
            // Lost to another build that placed the same version meanwhile: its copy is as good.
            match std::fs::rename(&staging, &home) {
                Err(_) if cli.is_file() => Ok(()),
                moved => moved,
            }
        });
    let _ = std::fs::remove_dir_all(&staging);
    placed.map(|()| cli)
}

fn download(url: &str, to: &Path) -> io::Result<()> {
    let mut response = ureq::get(url).call().map_err(io::Error::other)?;
    let mut file = std::fs::File::create(to)?;
    io::copy(&mut response.body_mut().as_reader(), &mut file)?;
    Ok(())
}

/// Unpacks a release archive into `into`, without its top directory
/// (`wasm-bindgen-<version>-<target>/`), with the system's tar.
fn unpack(archive: &Path, into: &Path) -> io::Result<()> {
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .args(["--strip-components", "1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() { Ok(()) } else { Err(io::Error::other(format!("tar could not unpack {}", archive.display()))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_comes_from_the_wasm_bindgen_crate_of_the_lock() {
        let lock = "version = 4\n\n[[package]]\nname = \"wasm-bindgen-futures\"\nversion = \"0.4.79\"\n\n\
                    [[package]]\nname = \"wasm-bindgen\"\nversion = \"0.2.129\"\ndependencies = [\"cfg-if\"]\n";
        assert_eq!(locked_version(lock).as_deref(), Some("0.2.129"));
        assert_eq!(locked_version("version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n"), None);
        assert_eq!(locked_version("not a lock file ["), None);
    }

    /// A release archive as GitHub serves it: one top directory holding the CLI.
    fn archive(dir: &Path, version: &str) -> PathBuf {
        let top = format!("wasm-bindgen-{version}-test");
        std::fs::create_dir_all(dir.join(&top)).unwrap();
        std::fs::write(dir.join(&top).join("wasm-bindgen"), format!("cli {version}")).unwrap();
        let path = dir.join(format!("{top}.tar.gz"));
        let made = Command::new("tar").arg("-czf").arg(&path).arg("-C").arg(dir).arg(&top).status().unwrap();
        assert!(made.success());
        path
    }

    fn file_url(path: &Path) -> String {
        format!("file://{}", path.display())
    }

    #[test]
    #[cfg(unix)]
    fn each_version_keeps_its_own_copy_and_is_fetched_once() {
        let dir = std::env::temp_dir().join(format!("ocre-wasm-bindgen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = dir.join("cache");
        let (old, new) = (archive(&dir, "0.2.129"), archive(&dir, "0.2.130"));
        // What the fetch step does once the archive is on disk.
        let place = |version: &str, archive: &Path| {
            let home = cache.join(format!("{version}-test"));
            let staging = cache.join(format!(".{version}-test.staging"));
            std::fs::create_dir_all(&staging).unwrap();
            unpack(archive, &staging).unwrap();
            std::fs::rename(&staging, &home).unwrap();
            home.join("wasm-bindgen")
        };
        let first = place("0.2.129", &old);
        let second = place("0.2.130", &new);
        // The neighbour's version did not take the first one away.
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "cli 0.2.129");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "cli 0.2.130");
        // Already there: returned without a download (the URL leads nowhere).
        let again = install(&cache, "0.2.129", "test", &file_url(&dir.join("gone.tar.gz"))).unwrap();
        assert_eq!(again, first);
        // Missing and unreachable: an error, and no half copy left behind.
        assert!(install(&cache, "0.2.131", "test", "http://127.0.0.1:1/none.tar.gz").is_err());
        let left: Vec<String> =
            std::fs::read_dir(&cache).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(left.iter().all(|name| !name.starts_with('.') && !name.contains("0.2.131")), "{left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
