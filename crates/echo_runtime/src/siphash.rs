//! SipHash-2-4 (Aumasson & Bernstein), streaming, no allocation.
//!
//! Backs `runtime.hash_key` (`std/collections/hash_table`): the hash of a map/set
//! key without building the key bytes first. The pure-Echo `std/crypto/hash/sip`
//! stays the proof load and the test oracle; both must agree bit for bit.

use crate::{KIND_BYTES, KIND_STRING, bytes_as_slice, is_handle, reflect_kind_code, string_as_str};

const C0: u64 = 0x736f_6d65_7073_6575;
const C1: u64 = 0x646f_7261_6e64_6f6d;
const C2: u64 = 0x6c79_6765_6e65_7261;
const C3: u64 = 0x7465_6462_7974_6573;

/// Incremental SipHash-2-4 state. `write` may be called any number of times; the
/// result equals hashing the concatenation of everything written.
pub(crate) struct Sip24 {
    v0: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    /// Bytes of the current partial 8-byte block, little endian.
    tail: u64,
    ntail: usize,
    len: usize,
}

impl Sip24 {
    pub(crate) fn new(k0: u64, k1: u64) -> Self {
        Self {
            v0: C0 ^ k0,
            v1: C1 ^ k1,
            v2: C2 ^ k0,
            v3: C3 ^ k1,
            tail: 0,
            ntail: 0,
            len: 0,
        }
    }

    #[inline]
    fn round(&mut self) {
        self.v0 = self.v0.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(13);
        self.v1 ^= self.v0;
        self.v0 = self.v0.rotate_left(32);
        self.v2 = self.v2.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(16);
        self.v3 ^= self.v2;
        self.v0 = self.v0.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(21);
        self.v3 ^= self.v0;
        self.v2 = self.v2.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(17);
        self.v1 ^= self.v2;
        self.v2 = self.v2.rotate_left(32);
    }

    #[inline]
    fn compress(&mut self, m: u64) {
        self.v3 ^= m;
        self.round();
        self.round();
        self.v0 ^= m;
    }

    pub(crate) fn write(&mut self, mut bytes: &[u8]) {
        self.len += bytes.len();
        if self.ntail != 0 {
            let take = (8 - self.ntail).min(bytes.len());
            for (i, &b) in bytes[..take].iter().enumerate() {
                self.tail |= u64::from(b) << (8 * (self.ntail + i));
            }
            self.ntail += take;
            bytes = &bytes[take..];
            if self.ntail < 8 {
                return;
            }
            let m = self.tail;
            self.compress(m);
            self.tail = 0;
            self.ntail = 0;
        }
        while bytes.len() >= 8 {
            let m = u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
            self.compress(m);
            bytes = &bytes[8..];
        }
        for (i, &b) in bytes.iter().enumerate() {
            self.tail |= u64::from(b) << (8 * i);
        }
        self.ntail = bytes.len();
    }

    pub(crate) fn finish(mut self) -> u64 {
        let b = ((self.len as u64 & 0xff) << 56) | self.tail;
        self.v3 ^= b;
        self.round();
        self.round();
        self.v0 ^= b;
        self.v2 ^= 0xff;
        for _ in 0..4 {
            self.round();
        }
        self.v0 ^ self.v1 ^ self.v2 ^ self.v3
    }
}

/// SipHash-2-4 of the kind-tagged key bytes of `v` (the bytes
/// `echo_runtime_reflect_key_bytes(v)` would return), without allocating them.
///
/// Layout (keep in sync with `echo_runtime_reflect_key_bytes`):
/// string `[KIND_STRING] || utf-8`, bytes `[KIND_BYTES] || payload`, anything else
/// `[kind] || le8(bits)` (ints and identity-hashed heap values).
pub(crate) fn hash_key_material(k0: u64, k1: u64, v: i64) -> u64 {
    let mut h = Sip24::new(k0, k1);
    // Integers that look like pointers must never be dereferenced (`is_handle`).
    let handle = is_handle(v);
    if let Some(s) = handle.then(|| string_as_str(v)).flatten() {
        h.write(&[KIND_STRING as u8]);
        h.write(s.as_bytes());
    } else if let Some(b) = handle.then(|| bytes_as_slice(v)).flatten() {
        h.write(&[KIND_BYTES as u8]);
        h.write(b);
    } else {
        h.write(&[reflect_kind_code(v) as u8]);
        h.write(&v.to_le_bytes());
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bytes_to_handle, echo_runtime_list_new, echo_runtime_reflect_key_bytes, string_to_handle,
    };

    const K0: u64 = 0x0706_0504_0302_0100;
    const K1: u64 = 0x0f0e_0d0c_0b0a_0908;

    fn sip(bytes: &[u8]) -> u64 {
        let mut h = Sip24::new(K0, K1);
        h.write(bytes);
        h.finish()
    }

    // Reference vectors (also asserted by the pure-Echo std/crypto/hash/sip suite).
    #[test]
    fn reference_vectors() {
        let msg: Vec<u8> = (0u8..15).collect();
        assert_eq!(sip(&[]), 0x726f_db47_dd0e_0e31);
        assert_eq!(sip(&msg[..1]), 0x74f8_39c5_93dc_67fd);
        assert_eq!(sip(&msg[..8]), 0x93f5_f579_9a93_2462);
        assert_eq!(sip(&msg[..15]), 0xa129_ca61_49be_45e5);
    }

    #[test]
    fn split_writes_equal_one_write() {
        let msg: Vec<u8> = (0u8..61).collect();
        let whole = sip(&msg);
        for cut in 0..=msg.len() {
            let mut h = Sip24::new(K0, K1);
            h.write(&msg[..cut]);
            h.write(&msg[cut..]);
            assert_eq!(h.finish(), whole, "split at {cut}");
        }
        let mut h = Sip24::new(K0, K1);
        for b in &msg {
            h.write(std::slice::from_ref(b));
        }
        assert_eq!(h.finish(), whole, "byte at a time");
    }

    fn key_bytes_of(v: i64) -> Vec<u8> {
        let h = echo_runtime_reflect_key_bytes(v);
        bytes_as_slice(h).expect("key bytes handle").to_vec()
    }

    /// The native hashes exactly the bytes `reflect_key_bytes` builds.
    #[test]
    fn hash_key_equals_sip_over_reflect_key_bytes() {
        let mut keys: Vec<i64> = vec![0, 1, 7, 255, -5, 123_456_789_012, i64::MIN, i64::MAX];
        for s in ["", "a", "hello", "a key longer than one siphash block"] {
            keys.push(string_to_handle(s.to_string()));
        }
        for b in [
            &b""[..],
            b"abc",
            b"exactly8",
            b"a longer bytes key spanning blocks",
        ] {
            keys.push(bytes_to_handle(b.to_vec()));
        }
        keys.push(echo_runtime_list_new()); // other heap kind: identity bits
        for (k0, k1) in [(K0, K1), (0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00)] {
            for &v in &keys {
                let mut h = Sip24::new(k0, k1);
                h.write(&key_bytes_of(v));
                assert_eq!(hash_key_material(k0, k1, v), h.finish(), "key {v:#x}");
            }
        }
    }
}
