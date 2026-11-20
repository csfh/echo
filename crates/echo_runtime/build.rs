//! Source-derived identity of this runtime build.
//!
//! Hashes `src/**` and `Cargo.toml` into `ECHO_RUNTIME_BUILD_ID` (see
//! `echo_runtime::BUILD_ID`). `xo` compares it with the id stamped into the
//! `libecho_runtime.a` it is about to link, and keys its linked-binary cache on it,
//! so a runtime change can neither link a stale archive nor reuse a binary built
//! against one. Policy: `docs/incremental.md` § Runtime build id.
//!
//! FNV-1a (64-bit) on purpose: the id is compared across builds and toolchains, so
//! it must not depend on `std`'s `DefaultHasher`, whose algorithm is unspecified.

use std::fs;
use std::path::{Path, PathBuf};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn feed(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let src = manifest.join("src");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=src");

    let mut files = Vec::new();
    collect(&src, &mut files);
    files.push(manifest.join("Cargo.toml"));
    files.sort();

    let mut hash = FNV_OFFSET;
    for file in &files {
        let rel = file.strip_prefix(&manifest).unwrap_or(file);
        // Forward slashes: the same tree must hash the same on every host.
        let name = rel.to_string_lossy().replace('\\', "/");
        let bytes = fs::read(file).unwrap_or_default();
        feed(&mut hash, name.as_bytes());
        feed(&mut hash, &(bytes.len() as u64).to_le_bytes());
        feed(&mut hash, &bytes);
    }
    println!("cargo:rustc-env=ECHO_RUNTIME_BUILD_ID={hash:016x}");
}
