//! The project cache bounds itself as `xo` writes it (`docs/incremental.md`
//! § Bounds): old compiler stamps go when a new build first writes, and a
//! phase over its byte budget drops its least recently used blobs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

fn temp_project(tag: &str) -> PathBuf {
    let t = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("xo-cache-bounds-{tag}-{t}"));
    fs::create_dir_all(root.join(".git")).unwrap(); // marks the project root
    root
}

/// `xo ir` caches the IR of `name` (a tiny program) under `root/.xo`.
fn ir(root: &Path, name: &str, body: &str, budget_mb: Option<&str>) {
    let file = root.join(name);
    fs::write(&file, body).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xo"));
    cmd.arg("ir").arg(&file).current_dir(root);
    match budget_mb {
        Some(mb) => cmd.env("XO_CACHE_MAX_MB", mb),
        None => cmd.env_remove("XO_CACHE_MAX_MB"),
    };
    let out = cmd.output().expect("run xo ir");
    assert!(
        out.status.success(),
        "xo ir failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn stamps(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(root.join(".xo/cache/codegen"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_new_compiler_build_drops_older_stamps_but_the_newest() {
    let root = temp_project("stamps");
    let codegen = root.join(".xo/cache/codegen");
    for (i, name) in ["old-a", "old-b", "old-c"].iter().enumerate() {
        let dir = codegen.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("blob.bin"), b"stale").unwrap();
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1000 * (i as u64 + 1));
        fs::File::open(&dir).unwrap().set_modified(at).unwrap();
    }
    ir(&root, "main.echo", "$ x = 1\n", None);
    let left = stamps(&root);
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(left.contains(&"old-c".to_string()), "{left:?}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_phase_over_its_budget_keeps_only_what_fits() {
    let root = temp_project("budget");
    ir(&root, "a.echo", "$ a = 1\n", Some("0"));
    ir(&root, "b.echo", "$ b = 2\n", Some("0"));
    let live = stamps(&root);
    assert_eq!(live.len(), 1, "{live:?}");
    let blobs = fs::read_dir(root.join(".xo/cache/codegen").join(&live[0]))
        .unwrap()
        .count();
    assert_eq!(blobs, 1, "a zero budget keeps only the blob just written");
    let _ = fs::remove_dir_all(&root);
}
