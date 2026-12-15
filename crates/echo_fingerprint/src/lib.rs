//! Cache keys for compiler phases. See `docs/incremental.md`.
//!
//! Every phase key includes [`compiler_build_id`], so a rebuilt compiler never
//! reuses another build's artifacts; nothing needs a hand-bumped version.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

/// Stable crate identity for workspace linkage checks.
pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

/// Identity of the running compiler build: the executable's path, size and
/// modification time.
///
/// Hand-bumped component versions missed real changes: after a MIR fix,
/// `xo run` kept serving IR from the previous compiler (a program printed
/// `tick` twice after the fix that makes it print once). Keying every phase on
/// the executable itself makes any rebuild a fresh cache generation; old
/// generations are what `xo cache gc` removes.
///
/// When the executable cannot be read (no `/proc`, or the binary was replaced
/// after this process started, as with a long-running `xo lsp` during
/// `cargo build`), the id is unique to this process, so an unidentified
/// compiler never shares artifacts with another one.
#[must_use]
pub fn compiler_build_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let exe = std::env::current_exe().ok();
        let meta = exe.as_ref().and_then(|p| std::fs::metadata(p).ok());
        match (exe, meta) {
            (Some(path), Some(meta)) => {
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                let mut h = Sha256::new();
                h.update(path.to_string_lossy().as_bytes());
                h.update(meta.len().to_le_bytes());
                h.update(modified.to_le_bytes());
                hex16(&h.finalize())
            }
            _ => unidentified_build_id(),
        }
    })
}

/// Process-unique id for a compiler whose executable cannot be identified.
fn unidentified_build_id() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut h = Sha256::new();
    h.update(std::process::id().to_le_bytes());
    h.update(started.to_le_bytes());
    h.update(seq.to_le_bytes());
    format!("unknown-{}", hex16(&h.finalize()))
}

fn hex16(bytes: &[u8]) -> String {
    bytes.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// On-disk cache format version (layout / key encoding).
pub const CACHE_FORMAT_VERSION: u32 = 2; // phase blobs live under compiler-stamp dirs

/// Pipeline phases that store cacheable artifacts (each has its own directory).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArtifactPhase {
    Lex,
    Parse,
    /// Project facts (`echo_index`).
    Index,
    /// Semantics over the import graph (`echo_resolver` + `echo_semantics`).
    Check,
    /// HIR + MIR lower.
    Lower,
    Codegen,
}

impl ArtifactPhase {
    pub const ALL: [Self; 6] = [
        Self::Lex,
        Self::Parse,
        Self::Index,
        Self::Check,
        Self::Lower,
        Self::Codegen,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Lex => "lex",
            Self::Parse => "parse",
            Self::Index => "index",
            Self::Check => "check",
            Self::Lower => "lower",
            Self::Codegen => "codegen",
        }
    }
}

/// Stable hex digest over ordered `(name, value)` pairs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Fingerprint {
    digest: String,
}

impl Fingerprint {
    #[must_use]
    pub fn new(parts: &[(&str, &str)]) -> Self {
        let mut hasher = Sha256::new();
        for (name, value) in parts {
            hasher.update((name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update((value.len() as u64).to_le_bytes());
            hasher.update(value.as_bytes());
        }
        Self {
            digest: hex_lower(&hasher.finalize()),
        }
    }

    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        Self {
            digest: hex_lower(&hasher.finalize()),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.digest
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.digest)
    }
}

/// A phase plus the fingerprint of its inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseFingerprint {
    pub phase: ArtifactPhase,
    pub fingerprint: Fingerprint,
}

/// Fingerprint for a phase: the cache format, the phase, this compiler build,
/// and the caller's inputs (source hash, target, …).
#[must_use]
pub fn phase_fingerprint(phase: ArtifactPhase, extra_inputs: &[(&str, &str)]) -> PhaseFingerprint {
    let format = CACHE_FORMAT_VERSION.to_string();
    let mut parts = vec![
        ("cache_format", format.as_str()),
        ("phase", phase.name()),
        ("compiler_build", compiler_build_id()),
    ];
    parts.extend_from_slice(extra_inputs);
    PhaseFingerprint {
        phase,
        fingerprint: Fingerprint::new(&parts),
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_build_id_names_this_executable() {
        let id = compiler_build_id();
        assert_eq!(id.len(), 16, "{id}");
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        assert_eq!(id, compiler_build_id(), "stable within one process");
    }

    #[test]
    fn unidentified_compilers_never_share_a_build_id() {
        let a = unidentified_build_id();
        let b = unidentified_build_id();
        assert!(a.starts_with("unknown-"), "{a}");
        assert_ne!(a, "unknown");
        assert_ne!(a, b, "each unidentified compiler gets its own generation");
    }

    #[test]
    fn phase_fingerprint_tracks_phase_and_inputs() {
        let a = phase_fingerprint(ArtifactPhase::Parse, &[("source", "abc")]);
        let b = phase_fingerprint(ArtifactPhase::Parse, &[("source", "abc")]);
        assert_eq!(a.fingerprint, b.fingerprint);
        let c = phase_fingerprint(ArtifactPhase::Parse, &[("source", "abd")]);
        assert_ne!(a.fingerprint, c.fingerprint);
        let d = phase_fingerprint(ArtifactPhase::Codegen, &[("source", "abc")]);
        assert_ne!(a.fingerprint, d.fingerprint);
    }

    #[test]
    fn fingerprint_from_bytes() {
        let f = Fingerprint::from_bytes(b"hello");
        assert_eq!(f.as_str().len(), 64);
    }
}
