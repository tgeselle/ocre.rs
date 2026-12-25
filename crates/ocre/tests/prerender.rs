use std::path::PathBuf;

use super::*;
use crate::seo::{LlmsTxt, Sitemap, SitemapUrl};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ocre-prerender-test-{name}-{}-{}",
        std::process::id(),
        crate::token::public_id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn maps_clean_urls_and_exact_files() {
    assert_eq!(page_file("/").unwrap(), "index.html");
    assert_eq!(page_file("/about").unwrap(), "about.html");
    assert_eq!(page_file("/blog/welcome").unwrap(), "blog/welcome.html");
    assert_eq!(page_file("/blog/").unwrap(), "blog/index.html");
    assert_eq!(page_file("/404.html").unwrap(), "404.html");
    assert_eq!(page_file("/legacy.htm").unwrap(), "legacy.htm");
    assert_eq!(exact_file("/sitemap.xml").unwrap(), "sitemap.xml");
    assert_eq!(exact_file("blog/post.md").unwrap(), "blog/post.md");

    for bad in ["about", "", "/a/../b", "/a/./b", "/a//b", "/a\\b", "/a?x=1", "/a#top", "/a\0b"] {
        assert!(page_file(bad).is_err(), "expected error for page_file({bad:?})");
    }
    for bad in ["", "/", "/dir/", "../secret", "a/./b", "a\\b", "a?x=1"] {
        assert!(exact_file(bad).is_err(), "expected error for exact_file({bad:?})");
    }
}

#[test]
fn writes_unchanged_and_prunes_stale_files_with_manifest() {
    let root = scratch("manifest");
    let out = root.join("public");
    let manifest = root.join(".ocre/prerender.json");

    // Hand-authored asset must never be deleted.
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("robots.txt"), "User-agent: *\n").unwrap();

    let mut sitemap = Sitemap::new();
    sitemap.add(SitemapUrl { loc: "https://example.com/".into(), lastmod: None, alternates: vec![] });
    let llms = LlmsTxt::new("Demo", "Demo site.");

    let mut site = Site::new(&out).manifest(&manifest);
    site.page("/", "<h1>Home</h1>").unwrap();
    site.page("/blog/old", "<h1>Old</h1>").unwrap();
    site.file("/feed.xml", "<rss/>").unwrap();
    site.sitemap(&sitemap).unwrap();
    site.llms_txt(&llms).unwrap();
    let first = site.finish().unwrap();
    assert_eq!(first, Summary { written: 5, unchanged: 0, removed: 0 });
    assert_eq!(fs::read_to_string(out.join("index.html")).unwrap(), "<h1>Home</h1>");
    assert_eq!(fs::read_to_string(out.join("blog/old.html")).unwrap(), "<h1>Old</h1>");
    assert!(out.join("sitemap.xml").is_file());
    assert!(out.join("llms.txt").is_file());
    assert!(manifest.is_file());

    // Second run: unchanged home, updated feed, removed blog/old (prunes empty blog/ dir).
    let mut site = Site::new(&out).manifest(&manifest);
    site.page("/", "<h1>Home</h1>").unwrap();
    site.file("/feed.xml", "<rss version=\"2.0\"/>").unwrap();
    let second = site.finish().unwrap();
    assert_eq!(second, Summary { written: 1, unchanged: 1, removed: 3 });
    assert!(!out.join("blog/old.html").exists());
    assert!(!out.join("blog").exists(), "empty parent dir pruned");
    assert!(out.join("robots.txt").is_file(), "hand-authored asset kept");

    // Non-empty parent dir stops pruning cleanly.
    fs::create_dir_all(out.join("docs")).unwrap();
    fs::write(out.join("docs/manual.txt"), "keep").unwrap();
    let mut site = Site::new(&out).manifest(&manifest);
    site.page("/docs/intro", "<h1>Intro</h1>").unwrap();
    site.finish().unwrap();
    let site = Site::new(&out).manifest(&manifest);
    site.finish().unwrap();
    assert!(out.join("docs/manual.txt").is_file());
    assert!(!out.join("docs/intro.html").exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn env_lookup_and_error_paths() {
    let default = Site::from_lookup(&|_| None);
    assert_eq!(default.root, PathBuf::from(DEFAULT_DIR));
    assert_eq!(default.manifest, Some(PathBuf::from(DEFAULT_MANIFEST)));
    let _ = Site::from_env();

    let custom = Site::from_lookup(&|name| match name {
        DIR_ENV => Some("dist".into()),
        MANIFEST_ENV => Some(String::new()),
        _ => None,
    });
    assert_eq!(custom.root, PathBuf::from("dist"));
    assert_eq!(custom.manifest, None);

    let custom_manifest = Site::from_lookup(&|name| (name == MANIFEST_ENV).then(|| "custom.json".into()));
    assert_eq!(custom_manifest.manifest, Some(PathBuf::from("custom.json")));

    // Corrupt manifest is reported clearly.
    let root = scratch("errors");
    let bad_manifest = root.join("bad.json");
    fs::write(&bad_manifest, "{not json").unwrap();
    let err = Site::new(root.join("public")).manifest(&bad_manifest).finish().unwrap_err();
    assert!(err.to_string().contains("cannot parse prerender manifest"), "{err}");

    // Manifest pointing to a directory fails read.
    let dir_manifest = root.join("dir_manifest");
    fs::create_dir_all(&dir_manifest).unwrap();
    assert!(Site::new(root.join("public")).manifest(&dir_manifest).finish().is_err());

    // Target path obstructed by an existing file fails directory creation.
    let file_as_dir = root.join("not-a-dir");
    fs::write(&file_as_dir, "x").unwrap();
    let mut site = Site::new(&file_as_dir);
    site.page("/sub/page", "hi").unwrap();
    assert!(site.finish().is_err());

    // Writing over an existing directory fails write.
    let out = root.join("public");
    fs::create_dir_all(out.join("index.html")).unwrap();
    let mut site = Site::new(&out);
    site.page("/", "hi").unwrap();
    assert!(site.finish().is_err());

    // Manifest with an entry that is no longer on disk skips removal cleanly;
    // manifest parent that is a file fails manifest write.
    let missing_entry_manifest = root.join("missing_entry.json");
    fs::write(&missing_entry_manifest, "[\"gone.html\", \"../ignored.html\"]").unwrap();
    let summary = Site::new(root.join("clean")).manifest(&missing_entry_manifest).finish().unwrap();
    assert_eq!(summary, Summary { written: 0, unchanged: 0, removed: 0 });

    let blocked_manifest = file_as_dir.join("m.json");
    assert!(Site::new(root.join("clean")).manifest(&blocked_manifest).finish().is_err());

    // Without parent (relative bare filename) in manifest does not panic on empty parent.
    assert!(Site::new(root.join("clean")).manifest(&dir_manifest).finish().is_err());

    // Removing a path that is a directory (not a file) is skipped; prune stops at root.
    prune_empty_parents(Some(&root), &root);
    prune_empty_parents(None, &root);
    ensure_parent(Path::new("bare.json")).unwrap();

    // Failing to remove a stale file in a read-only directory reports an error.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro_root = root.join("ro_public");
        let locked_dir = ro_root.join("locked");
        fs::create_dir_all(&locked_dir).unwrap();
        fs::write(locked_dir.join("old.html"), "stale").unwrap();
        let ro_manifest = root.join("ro_manifest.json");
        fs::write(&ro_manifest, "[\"locked/old.html\"]").unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let err = Site::new(&ro_root).manifest(&ro_manifest).finish().unwrap_err();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(err.to_string().contains("could not remove"), "{err}");
    }

    let _ = fs::remove_dir_all(&root);
}

#[cfg(feature = "html")]
#[test]
fn renders_askama_templates() {
    use askama::Template;

    #[derive(Template)]
    #[template(source = "<h1>{{ title }}</h1>", ext = "html")]
    struct Page<'a> {
        title: &'a str,
    }

    let root = scratch("template");
    let out = root.join("public");
    let mut site = Site::new(&out);
    site.template("/hello", &Page { title: "World" }).unwrap();
    let summary = site.finish().unwrap();
    assert_eq!(summary.written, 1);
    assert_eq!(fs::read_to_string(out.join("hello.html")).unwrap(), "<h1>World</h1>");
    let _ = fs::remove_dir_all(&root);
}
