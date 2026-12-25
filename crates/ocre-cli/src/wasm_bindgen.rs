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
    pin_with(command, root, cache_root(), target(), release_url);
}

fn pin_with(
    command: &mut Command,
    root: &Path,
    cache: Option<PathBuf>,
    target: Option<&str>,
    url_for: fn(&str, &str) -> String,
) {
    let Some(version) = std::fs::read_to_string(root.join("Cargo.lock")).ok().and_then(|lock| locked_version(&lock))
    else {
        return;
    };
    let (Some(cache), Some(target)) = (cache, target) else { return };
    match install(&cache, &version, target, &url_for(&version, target)) {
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
    #[cfg(target_os = "macos")]
    let base = var("HOME")?.join("Library/Caches");
    #[cfg(windows)]
    let base = var("LOCALAPPDATA")?;
    #[cfg(not(any(target_os = "macos", windows)))]
    let base = var("XDG_CACHE_HOME").or_else(|| Some(var("HOME")?.join(".cache")))?;
    Some(base.join("ocre").join("wasm-bindgen"))
}

/// The release archive's target for this machine, as worker-build picks it.
fn target() -> Option<&'static str> {
    target_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn target_for(os: &str, arch: &str) -> Option<&'static str> {
    Some(match (os, arch) {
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
            place_dir(&staging, &home, &cli)
        });
    let _ = std::fs::remove_dir_all(&staging);
    placed.map(|()| cli)
}

/// Moves `staging` into `home`; if another build won the race and `cli` is already there, succeeds.
fn place_dir(staging: &Path, home: &Path, cli: &Path) -> io::Result<()> {
    match std::fs::rename(staging, home) {
        Err(_) if cli.is_file() => Ok(()),
        moved => moved,
    }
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

        // Serve a real archive over local HTTP to cover download + unpack + rename.
        let serve = |bytes: Vec<u8>| -> String {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&bytes);
            });
            format!("http://127.0.0.1:{port}/archive.tar.gz")
        };

        let archive_bytes = std::fs::read(&old).unwrap();
        let downloaded = install(&cache, "0.2.132", "test", &serve(archive_bytes)).unwrap();
        assert_eq!(std::fs::read_to_string(&downloaded).unwrap(), "cli 0.2.129");

        // Lost race: staging rename fails against an existing home containing cli -> Ok.
        let race_staging = cache.join(".race-staging");
        std::fs::create_dir_all(&race_staging).unwrap();
        place_dir(&race_staging, first.parent().unwrap(), &first).unwrap();
        let _ = std::fs::remove_dir_all(&race_staging);

        // Archive missing the expected binary fails cleanly.
        let empty_top = dir.join("wasm-bindgen-empty-test");
        std::fs::create_dir_all(&empty_top).unwrap();
        std::fs::write(empty_top.join("README.md"), "no bin").unwrap();
        let empty_tar = dir.join("empty.tar.gz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&empty_tar)
                .arg("-C")
                .arg(&dir)
                .arg("wasm-bindgen-empty-test")
                .status()
                .unwrap()
                .success()
        );
        assert!(install(&cache, "0.2.133", "test", &serve(std::fs::read(&empty_tar).unwrap())).is_err());

        // Corrupt archive makes tar fail.
        assert!(install(&cache, "0.2.134", "test", &serve(b"not a gzip".to_vec())).is_err());

        // Helpers and `pin` / `pin_with` paths.
        assert!(cache_root().is_some());
        assert!(target().is_some());
        assert_eq!(target_for("macos", "aarch64"), Some("aarch64-apple-darwin"));
        assert_eq!(target_for("macos", "x86_64"), Some("x86_64-apple-darwin"));
        assert_eq!(target_for("linux", "aarch64"), Some("aarch64-unknown-linux-musl"));
        assert_eq!(target_for("linux", "x86_64"), Some("x86_64-unknown-linux-musl"));
        assert_eq!(target_for("windows", "x86_64"), Some("x86_64-pc-windows-msvc"));
        assert_eq!(target_for("plan9", "riscv64"), None);
        assert!(release_url("0.2.129", "aarch64-apple-darwin").ends_with("0.2.129-aarch64-apple-darwin.tar.gz"));

        let mut cmd = Command::new("true");
        pin(&mut cmd, &dir); // no Cargo.lock -> early return
        let app = dir.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("Cargo.lock"), "[[package]]\nname = \"wasm-bindgen\"\nversion = \"0.2.129\"\n")
            .unwrap();
        pin_with(&mut cmd, &app, None, Some("test"), release_url);
        pin_with(&mut cmd, &app, Some(cache.clone()), Some("test"), release_url);
        let env_set = cmd.get_envs().any(|(k, v)| k == VARIABLE && v == Some(first.as_os_str()));
        assert!(env_set, "pin_with sets WASM_BINDGEN_BIN to the cached CLI");

        // Error during install falls back to stderr without panicking.
        std::fs::write(app.join("Cargo.lock"), "[[package]]\nname = \"wasm-bindgen\"\nversion = \"0.2.999\"\n")
            .unwrap();
        let mut cmd2 = Command::new("true");
        fn fail_url(_: &str, _: &str) -> String {
            "http://127.0.0.1:1/fail".to_owned()
        }
        pin_with(&mut cmd2, &app, Some(cache.clone()), Some("test"), fail_url);
        assert_eq!(cmd2.get_envs().count(), 0);

        // When VARIABLE is already set, pin() returns immediately.
        let mut cmd3 = Command::new("true");
        // SAFETY: single-threaded check of env var override, restored immediately.
        unsafe { std::env::set_var(VARIABLE, "/custom/wasm-bindgen") };
        pin(&mut cmd3, &app);
        unsafe { std::env::remove_var(VARIABLE) };
        assert_eq!(cmd3.get_envs().count(), 0);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
