//! Locate `libecho_runtime` for AOT clang link.
//!
//! Policy: [`docs/llvm.md`](../../../docs/llvm.md) — in each search root
//! (install dir or cargo profile + `deps/`), take the newest matching
//! archive. Do not compare the archive to `xo`'s mtime: Cargo writes `xo`
//! after the staticlib, and a later `xo`-only rebuild must still link.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Length of a build id as `build.rs` writes it (16 hex digits).
const BUILD_ID_LEN: usize = 16;

/// The build ids stamped into a runtime archive (`echo_runtime::build_marker`).
///
/// Reads `reader` in blocks, carrying the tail across block boundaries so a marker
/// split between two reads is still found. A sound archive has exactly one.
fn stamped_build_ids(mut reader: impl Read) -> std::io::Result<Vec<String>> {
    const BLOCK: usize = 4 << 20;
    let prefix = echo_runtime::BUILD_MARKER_PREFIX.as_bytes();
    let finder = memchr::memmem::Finder::new(prefix);
    // A marker is `prefix` + id + `;`; keep enough of the tail to see one split.
    let carry = prefix.len() + BUILD_ID_LEN + 1;
    let mut buf = vec![0u8; BLOCK + carry];
    let mut filled = 0;
    let mut ids: Vec<String> = Vec::new();
    loop {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            return Ok(ids);
        }
        filled += n;
        for at in finder.find_iter(&buf[..filled]) {
            let rest = &buf[at + prefix.len()..filled];
            if let Some(end) = rest.iter().take(BUILD_ID_LEN + 1).position(|&b| b == b';') {
                let id = String::from_utf8_lossy(&rest[..end]).into_owned();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        if filled > carry {
            buf.copy_within(filled - carry..filled, 0);
            filled = carry;
        }
    }
}

/// Refuse a runtime archive that was not built from the runtime sources this `xo`
/// was compiled with.
///
/// The archive's symbols can all be present while its behavior is old (a runtime
/// fix in `echo_runtime` that nobody rebuilt into `libecho_runtime.a`); linking it
/// would silently run the old code. `ECHO_RUNTIME_LIB` is checked the same way.
pub(crate) fn verify_runtime_archive(archive: &Path) -> Result<(), String> {
    let file = std::fs::File::open(archive)
        .map_err(|e| format!("open runtime archive {}: {e}", archive.display()))?;
    let ids = stamped_build_ids(file)
        .map_err(|e| format!("read runtime archive {}: {e}", archive.display()))?;
    check_stamped_ids(&ids, echo_runtime::BUILD_ID, archive)
}

fn check_stamped_ids(ids: &[String], expected: &str, archive: &Path) -> Result<(), String> {
    if ids.iter().any(|id| id == expected) {
        return Ok(());
    }
    let found = if ids.is_empty() {
        "no build id (built before build ids existed?)".to_string()
    } else {
        format!("build id {}", ids.join(", "))
    };
    Err(format!(
        "{} was built from different runtime sources than this xo: it has {found}, this xo \
         expects {expected}. Rebuild it (`cargo build -p echo_runtime`), or point \
         ECHO_RUNTIME_LIB at a matching libecho_runtime.a.",
        archive.display()
    ))
}

/// Resolve the staticlib used by [`crate::link_aot`].
///
/// `ECHO_RUNTIME_LIB` wins when set (explicit override).
pub fn find_runtime_staticlib() -> Result<PathBuf, String> {
    find_runtime_staticlib_for(crate::LinkMode::Dynamic)
}

/// Prefer a musl archive when linking a scratch/static image.
pub fn find_runtime_staticlib_for(mode: crate::LinkMode) -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("ECHO_RUNTIME_LIB") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!("ECHO_RUNTIME_LIB not a file: {}", path.display()));
    }

    let exe = std::env::current_exe().ok();
    let mut roots = Vec::new();
    if mode == crate::LinkMode::Static {
        if let Ok(cwd) = std::env::current_dir() {
            roots.push(cwd.join("target/x86_64-unknown-linux-musl/debug"));
            roots.push(cwd.join("target/x86_64-unknown-linux-musl/release"));
        }
        if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
            let root = PathBuf::from(manifest_dir);
            roots.push(root.join("../../target/x86_64-unknown-linux-musl/debug"));
            roots.push(root.join("../../target/x86_64-unknown-linux-musl/release"));
        }
    }
    if let Some(exe) = exe.as_ref() {
        if let Some(profile) = infer_profile_dir(exe) {
            roots.push(profile);
        }
    }
    if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
        let root = PathBuf::from(manifest_dir);
        roots.push(root.join("../../target/debug"));
        roots.push(root.join("../../target/release"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.join("target/debug"));
        roots.push(cwd.join("target/release"));
    }

    let mut tried = Vec::new();
    for profile in &roots {
        tried.push(profile.clone());
        if let Some(p) = pick_runtime_in_profile(profile) {
            return Ok(p);
        }
    }

    Err(format!(
        "could not find libecho_runtime.a (set ECHO_RUNTIME_LIB or `cargo build -p echo_runtime`). tried: {}",
        tried
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

#[must_use]
pub(crate) fn is_runtime_archive_name(name: &str) -> bool {
    (name.starts_with("libecho_runtime") && name.ends_with(".a"))
        || (name.starts_with("echo_runtime") && name.ends_with(".lib"))
}

#[must_use]
pub(crate) fn infer_profile_dir(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?.to_path_buf();
    if dir.file_name().and_then(|s| s.to_str()) == Some("deps") {
        return dir.parent().map(Path::to_path_buf);
    }
    Some(dir)
}

#[must_use]
pub(crate) fn collect_runtime_archives(profile_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in [profile_dir.to_path_buf(), profile_dir.join("deps")] {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_runtime_archive_name)
            {
                out.push(p);
            }
        }
    }
    out
}

#[must_use]
pub(crate) fn newest_archive(paths: &[PathBuf]) -> Option<PathBuf> {
    paths
        .iter()
        .max_by_key(|p| mtime(p).unwrap_or(SystemTime::UNIX_EPOCH))
        .cloned()
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn pick_runtime_in_profile(profile_dir: &Path) -> Option<PathBuf> {
    let found = collect_runtime_archives(profile_dir);
    let lib = newest_archive(&found)?;
    Some(lib.canonicalize().unwrap_or(lib))
}

/// Extra text when clang cannot resolve `echo_runtime_*`.
#[must_use]
pub fn missing_runtime_symbol_hint(clang_stderr: &str) -> Option<&'static str> {
    if clang_stderr.contains("echo_runtime_")
        && (clang_stderr.contains("undefined reference")
            || clang_stderr.contains("unresolved external")
            || clang_stderr.contains("ld: symbol(s) not found"))
    {
        Some(
            "Runtime archive is missing a symbol this `xo` needs. Rebuild it (`cargo build -p echo_runtime`) or set ECHO_RUNTIME_LIB to a current libecho_runtime.a.",
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::time::{Duration, SystemTime};

    fn marker_for(id: &str) -> Vec<u8> {
        format!("{}{id};", echo_runtime::BUILD_MARKER_PREFIX).into_bytes()
    }

    #[test]
    fn stamped_id_is_found_in_the_middle_of_an_archive() {
        let mut bytes = vec![7u8; 1000];
        bytes.extend(marker_for("0123456789abcdef"));
        bytes.extend(vec![9u8; 1000]);
        let ids = stamped_build_ids(&bytes[..]).unwrap();
        assert_eq!(ids, vec!["0123456789abcdef".to_string()]);
    }

    /// A marker that straddles two reads is still found (the reader hands out tiny
    /// chunks), and one seen in two overlapping blocks is reported once.
    #[test]
    fn stamped_id_split_across_reads_is_found_once() {
        struct Drip<'a>(&'a [u8]);
        impl Read for Drip<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(out.len()).min(5);
                out[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let mut bytes = vec![1u8; 33];
        bytes.extend(marker_for("fedcba9876543210"));
        bytes.extend(vec![2u8; 77]);
        let ids = stamped_build_ids(Drip(&bytes)).unwrap();
        assert_eq!(ids, vec!["fedcba9876543210".to_string()]);
    }

    #[test]
    fn archive_without_a_marker_has_no_ids() {
        assert!(
            stamped_build_ids(&b"just some object code"[..])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn matching_id_passes_and_a_stale_or_unstamped_archive_is_refused() {
        let path = Path::new("target/debug/libecho_runtime.a");
        let mine = echo_runtime::BUILD_ID;
        assert!(check_stamped_ids(&[mine.to_string()], mine, path).is_ok());
        let stale = check_stamped_ids(&["0000000000000000".to_string()], mine, path)
            .expect_err("a different id must be refused");
        assert!(
            stale.contains("0000000000000000") && stale.contains(mine),
            "{stale}"
        );
        assert!(stale.contains("cargo build -p echo_runtime"), "{stale}");
        let none = check_stamped_ids(&[], mine, path).expect_err("no id must be refused");
        assert!(none.contains("no build id"), "{none}");
    }

    /// `verify_runtime_archive` reads the file: a stamp from these sources links, a
    /// stamp from other sources (or none) is refused before clang runs.
    #[test]
    fn verify_runtime_archive_checks_the_file_it_is_given() {
        let dir = temp_dir();
        let write = |name: &str, tail: Vec<u8>| {
            let path = dir.join(name);
            let mut bytes = vec![3u8; 5000];
            bytes.extend(tail);
            bytes.extend(vec![4u8; 5000]);
            fs::write(&path, bytes).unwrap();
            path
        };
        let good = write("good.a", echo_runtime::build_marker().into_bytes());
        let stale = write("stale.a", marker_for("0000000000000000"));
        let bare = write("bare.a", Vec::new());
        assert!(verify_runtime_archive(&good).is_ok());
        let err = verify_runtime_archive(&stale).unwrap_err();
        assert!(
            err.contains("stale.a") && err.contains("0000000000000000"),
            "{err}"
        );
        assert!(
            verify_runtime_archive(&bare)
                .unwrap_err()
                .contains("no build id")
        );
        assert!(verify_runtime_archive(&dir.join("missing.a")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// What the check adds to one link (`cargo test -p echo_codegen verify_runtime_archive_cost
    /// -- --ignored --nocapture`): one pass over the archive `cargo build -p echo_runtime` made.
    #[test]
    #[ignore]
    fn verify_runtime_archive_cost() {
        let path = find_runtime_staticlib().expect("build echo_runtime first");
        let len = fs::metadata(&path).unwrap().len();
        let t = std::time::Instant::now();
        let r = verify_runtime_archive(&path);
        println!(
            "{}: {} MiB in {:?} -> {:?}",
            path.display(),
            len >> 20,
            t.elapsed(),
            r
        );
    }

    fn temp_dir() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "echo-rtlib-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(p.join("deps")).unwrap();
        p
    }

    fn touch(path: &Path, age: Duration) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        File::create(path).unwrap();
        let t = SystemTime::now() - age;
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn name_filter_accepts_hashed_a_not_rlib() {
        assert!(is_runtime_archive_name("libecho_runtime.a"));
        assert!(is_runtime_archive_name("libecho_runtime-abc123.a"));
        assert!(is_runtime_archive_name("echo_runtime.lib"));
        assert!(!is_runtime_archive_name("libecho_runtime.rlib"));
        assert!(!is_runtime_archive_name("libecho_runtime.d"));
    }

    #[test]
    fn infer_profile_from_deps_test_binary() {
        let p = PathBuf::from("/tmp/target/debug/deps/echo_codegen-deadbeef");
        assert_eq!(
            infer_profile_dir(&p).as_deref(),
            Some(Path::new("/tmp/target/debug"))
        );
        let p = PathBuf::from("/tmp/target/debug/xo");
        assert_eq!(
            infer_profile_dir(&p).as_deref(),
            Some(Path::new("/tmp/target/debug"))
        );
    }

    #[test]
    fn newest_hashed_wins_over_stale_unhashed() {
        let dir = temp_dir();
        touch(&dir.join("libecho_runtime.a"), Duration::from_secs(3600));
        let hashed = dir.join("deps").join("libecho_runtime-newer.a");
        touch(&hashed, Duration::from_secs(1));
        let got = newest_archive(&collect_runtime_archives(&dir)).unwrap();
        assert_eq!(got, hashed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_layout_picks_sibling_archive() {
        let dir = std::env::temp_dir().join(format!(
            "echo-rtlib-install-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        touch(&dir.join("libecho_runtime.a"), Duration::from_secs(3600));
        touch(&dir.join("xo"), Duration::from_secs(1));
        let got = pick_runtime_in_profile(&dir).unwrap();
        assert!(got.ends_with("libecho_runtime.a"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hint_on_undefined_runtime_symbol() {
        let err = "ld: /tmp/x.o: undefined reference to `echo_runtime_locator_class'";
        assert!(missing_runtime_symbol_hint(err).is_some());
        assert!(missing_runtime_symbol_hint("clang: unused argument").is_none());
    }
}
