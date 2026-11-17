//! Class test: no native may crash on an integer that merely *looks* like a pointer.
//!
//! Values are untyped `i64`: a plain integer and a heap handle share one
//! representation, and many natives accept "any value" (printing, formatting,
//! equality, hashing, reflection) or a wrong-typed one. A native that treats an
//! unverified `i64` as an address crashes the process on `4096`, `10000`, `1 << 40`
//! (any 8-aligned integer of 4096 or more). This feeds every pure native that takes
//! handle arguments a set of hostile values in every argument position; any crash
//! aborts the test binary.
#![allow(unused_unsafe, unused_variables, clippy::let_unit_value)]

use crate::echo_runtime_list_new;

type Call = fn(i64, i64, i64);

/// Pure natives that take only `i64` arguments (generated from the runtime's exports;
/// constructors and size-taking natives are left out: a hostile size is not a pointer).
fn natives() -> Vec<(&'static str, usize, Call)> {
    vec![
        ("fn_code", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_fn_code(a) };
        }),
        ("fn_shape", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_fn_shape(a) };
        }),
        ("print_i64", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_print_i64(a) };
        }),
        ("eprint", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_eprint(a) };
        }),
        ("str_from_int", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_from_int(a) };
        }),
        ("str_from_debug", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_from_debug(a) };
        }),
        ("str_from_float", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_from_float(a) };
        }),
        ("str_from_bytes", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_from_bytes(a) };
        }),
        ("str_from_duration", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_from_duration(a) };
        }),
        ("str_from_locator", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_from_locator(a) };
        }),
        ("str_len", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_len(a) };
        }),
        ("bytes_len", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_bytes_len(a) };
        }),
        ("bytes_from_i64", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_bytes_from_i64(a) };
        }),
        ("reflect_kind", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_reflect_kind(a) };
        }),
        ("reflect_kind_name", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_reflect_kind_name(a) };
        }),
        ("reflect_key_bytes", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_reflect_key_bytes(a) };
        }),
        ("hash_key", 3, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_hash_key(a, b, c) };
        }),
        ("bytes_get", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_bytes_get(a, b) };
        }),
        ("bytes_slice", 3, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_bytes_slice(a, b, c) };
        }),
        ("bytes_index_of", 3, |a, b, c| {
            let _ = crate::echo_runtime_bytes_index_of(a, b, c);
        }),
        ("bytes_cat", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_bytes_cat(a, b) };
        }),
        ("bytes_from_str", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_bytes_from_str(a) };
        }),
        ("bytes_from_value", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_bytes_from_value(a) };
        }),
        ("str_get", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_get(a, b) };
        }),
        ("str_cat", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_cat(a, b) };
        }),
        ("str_slice", 3, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_slice(a, b, c) };
        }),
        ("str_contains", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_contains(a, b) };
        }),
        ("str_starts_with", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_starts_with(a, b) };
        }),
        ("str_ends_with", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_str_ends_with(a, b) };
        }),
        ("locator_from_string", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_locator_from_string(a) };
        }),
        ("locator_class", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_locator_class(a) };
        }),
        ("float_to_f64", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_float_to_f64(a) };
        }),
        ("eq", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_eq(a, b) };
        }),
        ("ne", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_ne(a, b) };
        }),
        ("eq_id", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_eq_id(a, b) };
        }),
        ("ne_id", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_ne_id(a, b) };
        }),
        ("string_builder_push_value", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_string_builder_push_value(a, b) };
        }),
        ("string_builder_finish", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_string_builder_finish(a) };
        }),
        ("list_push", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_list_push(a, b) };
        }),
        ("list_reserve", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_list_reserve(a, b) };
        }),
        ("list_len", 1, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_list_len(a) };
        }),
        ("list_get", 2, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_list_get(a, b) };
        }),
        ("list_set", 3, |a, b, c| {
            let _ = unsafe { crate::echo_runtime_list_set(a, b, c) };
        }),
        ("math_abs_i", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_math_abs_i(a) };
        }),
        ("json_parse", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_json_parse(a) };
        }),
        ("json_stringify", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_json_stringify(a) };
        }),
        ("sha256", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_sha256(a) };
        }),
        ("str_to_lower", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_str_to_lower(a) };
        }),
        ("str_to_upper", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_str_to_upper(a) };
        }),
        ("str_trim", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_str_trim(a) };
        }),
        ("str_split", 2, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_str_split(a, b) };
        }),
        ("str_replace", 3, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_str_replace(a, b, c) };
        }),
        ("hex_encode", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_hex_encode(a) };
        }),
        ("hex_decode", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_hex_decode(a) };
        }),
        ("base64_encode", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_base64_encode(a) };
        }),
        ("utf8_valid", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_utf8_valid(a) };
        }),
        ("utf8_decode", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_utf8_decode(a) };
        }),
        ("base64_decode", 1, |a, b, c| {
            let _ = unsafe { crate::std_ext::echo_runtime_base64_decode(a) };
        }),
        ("url_parse", 1, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_url_parse(a) };
        }),
        ("parse_i64", 1, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_parse_i64(a) };
        }),
        ("parse_f64", 1, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_parse_f64(a) };
        }),
        ("time_format", 2, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_time_format(a, b) };
        }),
        ("time_parse", 2, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_time_parse(a, b) };
        }),
        ("gzip_compress", 1, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_gzip_compress(a) };
        }),
        ("gzip_decompress", 1, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_gzip_decompress(a) };
        }),
        ("zip_pack", 2, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_zip_pack(a, b) };
        }),
        ("zip_unpack_first", 1, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_zip_unpack_first(a) };
        }),
        ("hmac_sha256", 2, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_hmac_sha256(a, b) };
        }),
        ("sha512", 1, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_sha512(a) };
        }),
        ("aes_gcm_encrypt", 3, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_aes_gcm_encrypt(a, b, c) };
        }),
        ("aes_gcm_decrypt", 3, |a, b, c| {
            let _ = unsafe { crate::std_more::echo_runtime_aes_gcm_decrypt(a, b, c) };
        }),
    ]
}

/// Address of a handle that is no longer registered.
///
/// The box is leaked on purpose: a freed address could be handed out again to
/// another test running in parallel, and the natives under test would then mutate
/// or free *its* live data. Unregistered and never reused, it still exercises the
/// "registered once, not any more" case.
fn stale_handle() -> i64 {
    let h = echo_runtime_list_new();
    crate::note_heap_free(h);
    h
}

fn hostile_values() -> Vec<i64> {
    vec![
        4096,
        4104,
        8192,
        10_000,
        65_536,
        1_000_000,
        1 << 40,
        1 << 62,
        i64::MIN,
        i64::MAX,
        -8,
        -4096,
        0x3FF0_0000_0000_0000, // bit pattern of 1.0
        stale_handle(),
    ]
}

#[test]
fn no_native_dereferences_an_integer_that_looks_like_a_pointer() {
    let natives = natives();
    assert!(
        natives.len() >= 60,
        "native table shrank: {}",
        natives.len()
    );
    for h in hostile_values() {
        for (name, arity, f) in &natives {
            // Hostile in every position at once, and in each single position.
            f(h, h, h);
            for pos in 0..*arity {
                let mut args = [0i64; 3];
                args[pos] = h;
                f(args[0], args[1], args[2]);
                let mut args = [1i64; 3];
                args[pos] = h;
                f(args[0], args[1], args[2]);
            }
            let _ = name;
        }
    }
}
