//! Standard-library and runtime-primitive package facts.
//!
//! Authority: `docs/stdlib.md`. The `/ runtime` package is virtual (no `.echo`
//! tree); exports map to `echo_runtime_*` via [`echo_codegen_abi`].

#![forbid(unsafe_code)]

use echo_codegen_abi::{
    RT_AES_GCM_DECRYPT, RT_AES_GCM_ENCRYPT, RT_BASE64_DECODE, RT_BASE64_ENCODE,
    RT_CRYPTO_RANDOM_BYTES, RT_CRYPTO_RANDOM_U64, RT_DNS_LOOKUP, RT_FS_CHMOD, RT_FS_CREATE_TEMP,
    RT_FS_SYMLINK, RT_FS_TEMP_DIR, RT_GIT_INDEX_PACK, RT_GIT_PACK_COUNT, RT_GIT_PACK_VALID,
    RT_GIT_RECEIVE_PACK_SPLIT, RT_GIT_UPLOAD_PACK_WANTS, RT_GZIP_COMPRESS, RT_GZIP_DECOMPRESS,
    RT_HEX_DECODE, RT_HEX_ENCODE, RT_HMAC_SHA256, RT_JSON_PARSE, RT_JSON_STRINGIFY,
    RT_LOCATOR_CLASS, RT_MATH_ABS_F, RT_MATH_ABS_I, RT_MATH_CEIL, RT_MATH_COS, RT_MATH_FLOOR,
    RT_MATH_POW, RT_MATH_SIN, RT_MATH_SQRT, RT_MATH_TAN, RT_NOW_MONO_MS, RT_OS_CHDIR, RT_OS_CWD,
    RT_OS_HOSTNAME, RT_OS_PID, RT_OS_PLATFORM, RT_PARSE_F64, RT_PARSE_I64, RT_PATH_CLEAN,
    RT_PATH_REL, RT_PROCESS_PIPE_CLOSE, RT_PROCESS_PIPE_READ, RT_PROCESS_PIPE_WRITE,
    RT_PROCESS_RUN_CAPTURE, RT_PROCESS_RUN_CWD, RT_PROCESS_SPAWN_PIPES, RT_PROCESS_WAIT,
    RT_RANDOM_FLOAT, RT_RANDOM_SEED, RT_RANDOM_U64, RT_SHA256, RT_SHA512, RT_STORE_CAS,
    RT_STORE_CAS_CREATE, RT_STORE_CLOSE, RT_STORE_GET, RT_STORE_GET_IF_NONE_MATCH,
    RT_STORE_GET_RANGE, RT_STORE_HEAD, RT_STORE_KEYS, RT_STORE_MEMORY_NEW, RT_STORE_PUT,
    RT_STORE_S3_NEW, RT_STR_REPLACE, RT_STR_SPLIT, RT_STR_TO_LOWER, RT_STR_TO_UPPER, RT_STR_TRIM,
    RT_TIME_FORMAT, RT_TIME_PARSE, RT_TLS_ACCEPT, RT_TLS_CLOSE, RT_TLS_CLOSE_LISTENER,
    RT_TLS_CONNECT, RT_TLS_LISTEN, RT_TLS_READ, RT_TLS_READ_ALL, RT_TLS_WRITE, RT_UNIX_ACCEPT,
    RT_UNIX_CLOSE, RT_UNIX_CONNECT, RT_UNIX_LISTEN, RT_UNIX_READ, RT_UNIX_WRITE, RT_URL_PARSE,
    RT_UTF8_DECODE, RT_UTF8_VALID, RT_ZIP_PACK, RT_ZIP_UNPACK_FIRST,
};

use std::path::{Path, PathBuf};

use echo_codegen_abi::{
    RT_BYTES_CAT, RT_BYTES_FROM_I64, RT_BYTES_FROM_STR, RT_BYTES_GET, RT_BYTES_INDEX_OF,
    RT_BYTES_LEN, RT_BYTES_SLICE, RT_EPRINT, RT_FLOAT_FROM_F64, RT_FLOAT_TO_F64, RT_FS_COPY,
    RT_FS_CREATE_DIR, RT_FS_CREATE_DIR_ALL, RT_FS_EXISTS, RT_FS_FILE_CLOSE, RT_FS_FILE_READ,
    RT_FS_FILE_SEEK, RT_FS_FILE_WRITE, RT_FS_IS_DIR, RT_FS_IS_FILE, RT_FS_JOIN, RT_FS_METADATA,
    RT_FS_OPEN_APPEND, RT_FS_OPEN_READ, RT_FS_OPEN_WRITE, RT_FS_READ, RT_FS_READ_DIR, RT_FS_REMOVE,
    RT_FS_REMOVE_DIR, RT_FS_RENAME, RT_FS_WRITE, RT_HASH_KEY, RT_HTTP_HEADERS_COMPLETE,
    RT_HTTP_PARSE_REQUEST, RT_HTTP_REQUEST_COMPLETE, RT_LIST_GET, RT_LIST_LEN,
    RT_LIST_NEW_EMPTY_LISTS, RT_LIST_RESERVE, RT_NOW_MS, RT_PRINT_I64, RT_PROCESS_ARGS,
    RT_PROCESS_ENV_GET, RT_PROCESS_ENV_HAS, RT_PROCESS_ENV_SET, RT_PROCESS_ENV_UNSET,
    RT_PROCESS_EXIT, RT_PROCESS_RUN, RT_REFLECT_KEY_BYTES, RT_REFLECT_KIND, RT_REFLECT_KIND_NAME,
    RT_SLEEP_MS, RT_STDIN_READ, RT_STR_CAT, RT_STR_CONTAINS, RT_STR_ENDS_WITH, RT_STR_FROM_BYTES,
    RT_STR_FROM_DEBUG, RT_STR_FROM_DURATION, RT_STR_FROM_FLOAT, RT_STR_FROM_INT,
    RT_STR_FROM_LOCATOR, RT_STR_GET, RT_STR_LEN, RT_STR_REPEAT, RT_STR_SLICE, RT_STR_STARTS_WITH,
    RT_TCP_ACCEPT, RT_TCP_CLOSE, RT_TCP_CONNECT, RT_TCP_LISTEN, RT_TCP_READ, RT_TCP_READ_ALL,
    RT_TCP_WRITE, RT_TEST_BENCH_REGISTER, RT_TEST_FAIL, RT_TEST_FINISH, RT_TEST_REGISTER,
    RT_UDP_BIND, RT_UDP_CLOSE, RT_UDP_RECV_FROM, RT_UDP_SEND_TO,
};

/// Stable crate identity for workspace linkage checks.
pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

/// Sentinel path for the privileged runtime-primitive package (not a real file).
pub const RUNTIME_MODULE_PATH: &str = "<echo:runtime>";

/// One export on the virtual `runtime` module.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeExport {
    pub name: &'static str,
    /// Native symbol (`echo_runtime_*`).
    pub native: &'static str,
}

/// Labels a runtime signature may use. `value` means unconstrained: any value,
/// a list, a record, a resource handle, a sentinel-or-payload return, or unit.
pub const RUNTIME_KIND_LABELS: &[&str] =
    &["i64", "f64", "bool", "string", "bytes", "duration", "value"];

/// Semantic signature of a runtime export: (parameter kinds, return kind).
///
/// Every ABI slot is an `i64`, so these labels record what the native does with
/// each argument, not its Rust type. Floats are boxed handles (`f64`), durations
/// are nanosecond ints (`duration`). A parameter is `string` or `bytes` only when
/// the native reads exactly that kind; natives that take either (or a locator) are
/// `value`. Resource handles (files, sockets, stores, processes) are boxed heap
/// values, so they are `value` too. A return is `value` when it is unit, a list
/// or record, a handle, or a payload whose failure sentinel `0` std compares
/// against. Language `bool` is never used: 0/1 natives return `i64` and std
/// compares them with ints.
#[must_use]
pub fn runtime_signature(name: &str) -> Option<(&'static [&'static str], &'static str)> {
    const V: &str = "value";
    const I: &str = "i64";
    const F: &str = "f64";
    const S: &str = "string";
    const B: &str = "bytes";
    const D: &str = "duration";
    let sig: (&'static [&'static str], &'static str) = match name {
        // --- io ---
        "print" | "eprint" => (&[V], V),
        "stdin_read" => (&[], V),
        // --- str conversions ---
        "str_from_int" => (&[I], S),
        "str_from_float" => (&[F], S),
        "str_from_bytes" => (&[B], S),
        "str_from_duration" => (&[D], S),
        "str_from_locator" => (&[V], S),
        "str_from_debug" => (&[V], S),
        // --- lengths / indexing ---
        "str_len" => (&[V], I),
        "bytes_len" => (&[B], I),
        "list_len" => (&[V], I),
        "list_get" => (&[V, I], V),
        "bytes_get" => (&[B, I], I),
        "bytes_from_i64" => (&[I], B),
        "bytes_slice" => (&[B, I, I], B),
        "bytes_index_of" => (&[B, B, I], I),
        "bytes_cat" => (&[B, B], B),
        "bytes_from_str" => (&[S], B),
        "str_get" => (&[S, I], I),
        // --- reflection / hashing ---
        "reflect_kind" => (&[V], I),
        "reflect_kind_name" => (&[V], S),
        "reflect_key_bytes" => (&[V], B),
        "hash_key" => (&[V, V, V], I),
        // --- strings ---
        "str_cat" => (&[V, V], S),
        "str_slice" => (&[V, I, I], S),
        "str_contains" | "str_starts_with" | "str_ends_with" => (&[V, V], I),
        "str_repeat" => (&[S, I], S),
        "str_to_lower" | "str_to_upper" | "str_trim" => (&[S], S),
        "str_split" => (&[S, S], V),
        "str_replace" => (&[S, S, S], S),
        // --- lists ---
        "list_reserve" => (&[V, I], V),
        "list_new_empty_lists" => (&[I], V),
        // --- float boxing (not callable as `runtime.*` in codegen today) ---
        "float_from_f64" | "float_to_f64" => (&[V], V),
        // --- http ---
        "http_parse_request" => (&[V], V),
        "http_headers_complete" | "http_request_complete" => (&[V], I),
        // --- tcp / udp ---
        "tcp_listen" | "tcp_connect" | "udp_bind" => (&[S], V),
        "tcp_accept" => (&[V], V),
        "tcp_read" | "tcp_read_all" => (&[V, I], B),
        "tcp_write" => (&[V, V], I),
        "tcp_close" | "udp_close" => (&[V], V),
        "udp_send_to" => (&[V, V, S], I),
        "udp_recv_from" => (&[V, I], V),
        // --- test suite ---
        "test_register" | "test_bench_register" => (&[S, V], V),
        "test_fail" => (&[S], V),
        "test_finish" => (&[], I),
        // --- time ---
        "now_ms" | "now_mono_ms" => (&[], I),
        "sleep_ms" => (&[I], V),
        "time_format" => (&[I, S], S),
        "time_parse" => (&[S, S], V),
        // --- process ---
        "process_args" => (&[], V),
        "process_env_has" => (&[S], I),
        "process_env_get" => (&[S], S),
        "process_env_set" => (&[S, S], V),
        "process_env_unset" => (&[S], V),
        "process_exit" => (&[I], V),
        "process_run" => (&[S, V], I),
        "process_run_capture" | "process_spawn_pipes" => (&[S, V], V),
        "process_run_cwd" => (&[S, V, S], V),
        "process_pipe_write" => (&[V, V], I),
        "process_pipe_read" => (&[V, I], V),
        "process_pipe_close" => (&[V], V),
        "process_wait" => (&[V], I),
        // --- fs (paths take string or locator; payloads take string or bytes) ---
        "fs_exists" | "fs_is_file" | "fs_is_dir" => (&[V], I),
        "fs_join" => (&[V, V], S),
        "fs_read" | "fs_read_dir" | "fs_metadata" => (&[V], V),
        "fs_write" | "fs_copy" | "fs_rename" => (&[V, V], I),
        "fs_remove" | "fs_create_dir" | "fs_create_dir_all" | "fs_remove_dir" => (&[V], I),
        "fs_open_read" | "fs_open_write" | "fs_open_append" => (&[V], V),
        "fs_file_read" => (&[V, I], V),
        "fs_file_write" => (&[V, V], I),
        "fs_file_seek" => (&[V, I], I),
        "fs_file_close" => (&[V], V),
        "fs_temp_dir" => (&[], S),
        "fs_create_temp" => (&[S], V),
        "fs_symlink" => (&[S, S], I),
        "fs_chmod" => (&[S, I], I),
        // --- math (floats are boxed handles) ---
        "math_sqrt" | "math_sin" | "math_cos" | "math_tan" | "math_floor" | "math_ceil"
        | "math_abs_f" => (&[F], F),
        "math_pow" => (&[F, F], F),
        "math_abs_i" => (&[I], I),
        // --- random ---
        "random_seed" => (&[I], V),
        "random_u64" | "crypto_random_u64" => (&[], I),
        "random_float" => (&[], F),
        "crypto_random_bytes" => (&[I], V),
        // --- os ---
        "os_pid" => (&[], I),
        "os_cwd" => (&[], V),
        "os_chdir" => (&[S], I),
        "os_hostname" | "os_platform" => (&[], S),
        // --- json / dns ---
        "json_parse" => (&[S], V),
        "json_stringify" => (&[V], V),
        "dns_lookup" => (&[S], V),
        // --- hashing / crypto / encoding / compression ---
        "sha256" | "sha512" => (&[V], V),
        "hmac_sha256" => (&[V, V], V),
        "aes_gcm_encrypt" | "aes_gcm_decrypt" => (&[V, V, V], V),
        "hex_encode" | "base64_encode" => (&[V], S),
        "hex_decode" | "base64_decode" => (&[S], V),
        "utf8_valid" => (&[V], I),
        "utf8_decode" => (&[V], V),
        "gzip_compress" | "gzip_decompress" | "zip_unpack_first" => (&[V], V),
        "zip_pack" => (&[S, V], V),
        // --- tls ---
        "tls_listen" => (&[S], V),
        "tls_accept" => (&[V, S, S], V),
        "tls_connect" => (&[S, I, S, S], V),
        "tls_read" => (&[V, I], V),
        "tls_read_all" => (&[V, I], B),
        "tls_write" => (&[V, V], I),
        "tls_close" | "tls_close_listener" => (&[V], V),
        // --- parse / url ---
        "parse_i64" | "parse_f64" | "url_parse" => (&[S], V),
        // --- paths ---
        "locator_class" => (&[V], I),
        "path_clean" => (&[S], S),
        "path_rel" => (&[S, S], V),
        // --- unix sockets ---
        "unix_listen" | "unix_connect" => (&[S], V),
        "unix_accept" => (&[V], V),
        "unix_read" => (&[V, I], V),
        "unix_write" => (&[V, V], I),
        "unix_close" => (&[V], V),
        // --- object store ---
        "store_memory_new" | "store_s3_new" => (&[], V),
        "store_close" | "store_keys" => (&[V], V),
        "store_get" | "store_head" => (&[V, V], V),
        "store_get_if_none_match" | "store_put" | "store_cas_create" => (&[V, V, V], V),
        "store_get_range" => (&[V, V, I, I], V),
        "store_cas" => (&[V, V, V, V], V),
        // --- git ---
        "git_pack_valid" | "git_pack_count" => (&[V], I),
        "git_index_pack" | "git_receive_pack_split" | "git_upload_pack_wants" => (&[V], V),
        _ => return None,
    };
    Some(sig)
}

/// Runtime package exports (extend as the ABI grows).
pub const RUNTIME_EXPORTS: &[RuntimeExport] = &[
    RuntimeExport {
        name: "print",
        native: RT_PRINT_I64,
    },
    RuntimeExport {
        name: "eprint",
        native: RT_EPRINT,
    },
    RuntimeExport {
        name: "stdin_read",
        native: RT_STDIN_READ,
    },
    RuntimeExport {
        name: "str_from_int",
        native: RT_STR_FROM_INT,
    },
    RuntimeExport {
        name: "str_from_float",
        native: RT_STR_FROM_FLOAT,
    },
    RuntimeExport {
        name: "str_from_bytes",
        native: RT_STR_FROM_BYTES,
    },
    RuntimeExport {
        name: "str_from_duration",
        native: RT_STR_FROM_DURATION,
    },
    RuntimeExport {
        name: "str_from_locator",
        native: RT_STR_FROM_LOCATOR,
    },
    RuntimeExport {
        name: "str_from_debug",
        native: RT_STR_FROM_DEBUG,
    },
    RuntimeExport {
        name: "str_len",
        native: RT_STR_LEN,
    },
    RuntimeExport {
        name: "bytes_len",
        native: RT_BYTES_LEN,
    },
    RuntimeExport {
        name: "list_len",
        native: RT_LIST_LEN,
    },
    RuntimeExport {
        name: "list_get",
        native: RT_LIST_GET,
    },
    RuntimeExport {
        name: "bytes_get",
        native: RT_BYTES_GET,
    },
    RuntimeExport {
        name: "bytes_from_i64",
        native: RT_BYTES_FROM_I64,
    },
    RuntimeExport {
        name: "bytes_slice",
        native: RT_BYTES_SLICE,
    },
    RuntimeExport {
        name: "bytes_index_of",
        native: RT_BYTES_INDEX_OF,
    },
    RuntimeExport {
        name: "bytes_cat",
        native: RT_BYTES_CAT,
    },
    RuntimeExport {
        name: "bytes_from_str",
        native: RT_BYTES_FROM_STR,
    },
    RuntimeExport {
        name: "str_get",
        native: RT_STR_GET,
    },
    RuntimeExport {
        name: "reflect_kind",
        native: RT_REFLECT_KIND,
    },
    RuntimeExport {
        name: "reflect_kind_name",
        native: RT_REFLECT_KIND_NAME,
    },
    RuntimeExport {
        name: "reflect_key_bytes",
        native: RT_REFLECT_KEY_BYTES,
    },
    RuntimeExport {
        name: "hash_key",
        native: RT_HASH_KEY,
    },
    RuntimeExport {
        name: "str_cat",
        native: RT_STR_CAT,
    },
    RuntimeExport {
        name: "str_slice",
        native: RT_STR_SLICE,
    },
    RuntimeExport {
        name: "str_contains",
        native: RT_STR_CONTAINS,
    },
    RuntimeExport {
        name: "str_starts_with",
        native: RT_STR_STARTS_WITH,
    },
    RuntimeExport {
        name: "str_ends_with",
        native: RT_STR_ENDS_WITH,
    },
    RuntimeExport {
        name: "str_repeat",
        native: RT_STR_REPEAT,
    },
    RuntimeExport {
        name: "list_reserve",
        native: RT_LIST_RESERVE,
    },
    RuntimeExport {
        name: "list_new_empty_lists",
        native: RT_LIST_NEW_EMPTY_LISTS,
    },
    RuntimeExport {
        name: "float_from_f64",
        native: RT_FLOAT_FROM_F64,
    },
    RuntimeExport {
        name: "float_to_f64",
        native: RT_FLOAT_TO_F64,
    },
    RuntimeExport {
        name: "http_parse_request",
        native: RT_HTTP_PARSE_REQUEST,
    },
    RuntimeExport {
        name: "http_headers_complete",
        native: RT_HTTP_HEADERS_COMPLETE,
    },
    RuntimeExport {
        name: "http_request_complete",
        native: RT_HTTP_REQUEST_COMPLETE,
    },
    RuntimeExport {
        name: "tcp_listen",
        native: RT_TCP_LISTEN,
    },
    RuntimeExport {
        name: "tcp_accept",
        native: RT_TCP_ACCEPT,
    },
    RuntimeExport {
        name: "tcp_connect",
        native: RT_TCP_CONNECT,
    },
    RuntimeExport {
        name: "tcp_read",
        native: RT_TCP_READ,
    },
    RuntimeExport {
        name: "tcp_read_all",
        native: RT_TCP_READ_ALL,
    },
    RuntimeExport {
        name: "tcp_write",
        native: RT_TCP_WRITE,
    },
    RuntimeExport {
        name: "tcp_close",
        native: RT_TCP_CLOSE,
    },
    RuntimeExport {
        name: "udp_bind",
        native: RT_UDP_BIND,
    },
    RuntimeExport {
        name: "udp_send_to",
        native: RT_UDP_SEND_TO,
    },
    RuntimeExport {
        name: "udp_recv_from",
        native: RT_UDP_RECV_FROM,
    },
    RuntimeExport {
        name: "udp_close",
        native: RT_UDP_CLOSE,
    },
    RuntimeExport {
        name: "test_register",
        native: RT_TEST_REGISTER,
    },
    RuntimeExport {
        name: "test_bench_register",
        native: RT_TEST_BENCH_REGISTER,
    },
    RuntimeExport {
        name: "test_fail",
        native: RT_TEST_FAIL,
    },
    RuntimeExport {
        name: "test_finish",
        native: RT_TEST_FINISH,
    },
    RuntimeExport {
        name: "now_ms",
        native: RT_NOW_MS,
    },
    RuntimeExport {
        name: "sleep_ms",
        native: RT_SLEEP_MS,
    },
    RuntimeExport {
        name: "process_args",
        native: RT_PROCESS_ARGS,
    },
    RuntimeExport {
        name: "process_env_has",
        native: RT_PROCESS_ENV_HAS,
    },
    RuntimeExport {
        name: "process_env_get",
        native: RT_PROCESS_ENV_GET,
    },
    RuntimeExport {
        name: "process_env_set",
        native: RT_PROCESS_ENV_SET,
    },
    RuntimeExport {
        name: "process_env_unset",
        native: RT_PROCESS_ENV_UNSET,
    },
    RuntimeExport {
        name: "process_exit",
        native: RT_PROCESS_EXIT,
    },
    RuntimeExport {
        name: "process_run",
        native: RT_PROCESS_RUN,
    },
    RuntimeExport {
        name: "fs_exists",
        native: RT_FS_EXISTS,
    },
    RuntimeExport {
        name: "fs_is_file",
        native: RT_FS_IS_FILE,
    },
    RuntimeExport {
        name: "fs_is_dir",
        native: RT_FS_IS_DIR,
    },
    RuntimeExport {
        name: "fs_join",
        native: RT_FS_JOIN,
    },
    RuntimeExport {
        name: "fs_read",
        native: RT_FS_READ,
    },
    RuntimeExport {
        name: "fs_write",
        native: RT_FS_WRITE,
    },
    RuntimeExport {
        name: "fs_remove",
        native: RT_FS_REMOVE,
    },
    RuntimeExport {
        name: "fs_create_dir",
        native: RT_FS_CREATE_DIR,
    },
    RuntimeExport {
        name: "fs_create_dir_all",
        native: RT_FS_CREATE_DIR_ALL,
    },
    RuntimeExport {
        name: "fs_read_dir",
        native: RT_FS_READ_DIR,
    },
    RuntimeExport {
        name: "fs_remove_dir",
        native: RT_FS_REMOVE_DIR,
    },
    RuntimeExport {
        name: "fs_copy",
        native: RT_FS_COPY,
    },
    RuntimeExport {
        name: "fs_rename",
        native: RT_FS_RENAME,
    },
    RuntimeExport {
        name: "fs_metadata",
        native: RT_FS_METADATA,
    },
    RuntimeExport {
        name: "fs_open_read",
        native: RT_FS_OPEN_READ,
    },
    RuntimeExport {
        name: "fs_open_write",
        native: RT_FS_OPEN_WRITE,
    },
    RuntimeExport {
        name: "fs_open_append",
        native: RT_FS_OPEN_APPEND,
    },
    RuntimeExport {
        name: "fs_file_read",
        native: RT_FS_FILE_READ,
    },
    RuntimeExport {
        name: "fs_file_write",
        native: RT_FS_FILE_WRITE,
    },
    RuntimeExport {
        name: "fs_file_seek",
        native: RT_FS_FILE_SEEK,
    },
    RuntimeExport {
        name: "fs_file_close",
        native: RT_FS_FILE_CLOSE,
    },
    RuntimeExport {
        name: "math_sqrt",
        native: RT_MATH_SQRT,
    },
    RuntimeExport {
        name: "math_sin",
        native: RT_MATH_SIN,
    },
    RuntimeExport {
        name: "math_cos",
        native: RT_MATH_COS,
    },
    RuntimeExport {
        name: "math_tan",
        native: RT_MATH_TAN,
    },
    RuntimeExport {
        name: "math_floor",
        native: RT_MATH_FLOOR,
    },
    RuntimeExport {
        name: "math_ceil",
        native: RT_MATH_CEIL,
    },
    RuntimeExport {
        name: "math_abs_f",
        native: RT_MATH_ABS_F,
    },
    RuntimeExport {
        name: "math_pow",
        native: RT_MATH_POW,
    },
    RuntimeExport {
        name: "math_abs_i",
        native: RT_MATH_ABS_I,
    },
    RuntimeExport {
        name: "random_seed",
        native: RT_RANDOM_SEED,
    },
    RuntimeExport {
        name: "random_u64",
        native: RT_RANDOM_U64,
    },
    RuntimeExport {
        name: "random_float",
        native: RT_RANDOM_FLOAT,
    },
    RuntimeExport {
        name: "crypto_random_bytes",
        native: RT_CRYPTO_RANDOM_BYTES,
    },
    RuntimeExport {
        name: "crypto_random_u64",
        native: RT_CRYPTO_RANDOM_U64,
    },
    RuntimeExport {
        name: "os_pid",
        native: RT_OS_PID,
    },
    RuntimeExport {
        name: "os_cwd",
        native: RT_OS_CWD,
    },
    RuntimeExport {
        name: "os_chdir",
        native: RT_OS_CHDIR,
    },
    RuntimeExport {
        name: "os_hostname",
        native: RT_OS_HOSTNAME,
    },
    RuntimeExport {
        name: "os_platform",
        native: RT_OS_PLATFORM,
    },
    RuntimeExport {
        name: "now_mono_ms",
        native: RT_NOW_MONO_MS,
    },
    RuntimeExport {
        name: "json_parse",
        native: RT_JSON_PARSE,
    },
    RuntimeExport {
        name: "json_stringify",
        native: RT_JSON_STRINGIFY,
    },
    RuntimeExport {
        name: "dns_lookup",
        native: RT_DNS_LOOKUP,
    },
    RuntimeExport {
        name: "sha256",
        native: RT_SHA256,
    },
    RuntimeExport {
        name: "process_run_capture",
        native: RT_PROCESS_RUN_CAPTURE,
    },
    RuntimeExport {
        name: "fs_temp_dir",
        native: RT_FS_TEMP_DIR,
    },
    RuntimeExport {
        name: "fs_create_temp",
        native: RT_FS_CREATE_TEMP,
    },
    RuntimeExport {
        name: "fs_symlink",
        native: RT_FS_SYMLINK,
    },
    RuntimeExport {
        name: "str_to_lower",
        native: RT_STR_TO_LOWER,
    },
    RuntimeExport {
        name: "str_to_upper",
        native: RT_STR_TO_UPPER,
    },
    RuntimeExport {
        name: "str_trim",
        native: RT_STR_TRIM,
    },
    RuntimeExport {
        name: "str_split",
        native: RT_STR_SPLIT,
    },
    RuntimeExport {
        name: "str_replace",
        native: RT_STR_REPLACE,
    },
    RuntimeExport {
        name: "hex_encode",
        native: RT_HEX_ENCODE,
    },
    RuntimeExport {
        name: "hex_decode",
        native: RT_HEX_DECODE,
    },
    RuntimeExport {
        name: "base64_encode",
        native: RT_BASE64_ENCODE,
    },
    RuntimeExport {
        name: "base64_decode",
        native: RT_BASE64_DECODE,
    },
    RuntimeExport {
        name: "utf8_valid",
        native: RT_UTF8_VALID,
    },
    RuntimeExport {
        name: "utf8_decode",
        native: RT_UTF8_DECODE,
    },
    RuntimeExport {
        name: "tls_listen",
        native: RT_TLS_LISTEN,
    },
    RuntimeExport {
        name: "tls_accept",
        native: RT_TLS_ACCEPT,
    },
    RuntimeExport {
        name: "tls_connect",
        native: RT_TLS_CONNECT,
    },
    RuntimeExport {
        name: "tls_read",
        native: RT_TLS_READ,
    },
    RuntimeExport {
        name: "tls_read_all",
        native: RT_TLS_READ_ALL,
    },
    RuntimeExport {
        name: "tls_write",
        native: RT_TLS_WRITE,
    },
    RuntimeExport {
        name: "tls_close",
        native: RT_TLS_CLOSE,
    },
    RuntimeExport {
        name: "tls_close_listener",
        native: RT_TLS_CLOSE_LISTENER,
    },
    RuntimeExport {
        name: "parse_i64",
        native: RT_PARSE_I64,
    },
    RuntimeExport {
        name: "parse_f64",
        native: RT_PARSE_F64,
    },
    RuntimeExport {
        name: "url_parse",
        native: RT_URL_PARSE,
    },
    RuntimeExport {
        name: "time_format",
        native: RT_TIME_FORMAT,
    },
    RuntimeExport {
        name: "time_parse",
        native: RT_TIME_PARSE,
    },
    RuntimeExport {
        name: "gzip_compress",
        native: RT_GZIP_COMPRESS,
    },
    RuntimeExport {
        name: "gzip_decompress",
        native: RT_GZIP_DECOMPRESS,
    },
    RuntimeExport {
        name: "zip_pack",
        native: RT_ZIP_PACK,
    },
    RuntimeExport {
        name: "zip_unpack_first",
        native: RT_ZIP_UNPACK_FIRST,
    },
    RuntimeExport {
        name: "hmac_sha256",
        native: RT_HMAC_SHA256,
    },
    RuntimeExport {
        name: "sha512",
        native: RT_SHA512,
    },
    RuntimeExport {
        name: "aes_gcm_encrypt",
        native: RT_AES_GCM_ENCRYPT,
    },
    RuntimeExport {
        name: "aes_gcm_decrypt",
        native: RT_AES_GCM_DECRYPT,
    },
    RuntimeExport {
        name: "fs_chmod",
        native: RT_FS_CHMOD,
    },
    RuntimeExport {
        name: "locator_class",
        native: RT_LOCATOR_CLASS,
    },
    RuntimeExport {
        name: "path_clean",
        native: RT_PATH_CLEAN,
    },
    RuntimeExport {
        name: "path_rel",
        native: RT_PATH_REL,
    },
    RuntimeExport {
        name: "process_run_cwd",
        native: RT_PROCESS_RUN_CWD,
    },
    RuntimeExport {
        name: "process_spawn_pipes",
        native: RT_PROCESS_SPAWN_PIPES,
    },
    RuntimeExport {
        name: "process_pipe_write",
        native: RT_PROCESS_PIPE_WRITE,
    },
    RuntimeExport {
        name: "process_pipe_read",
        native: RT_PROCESS_PIPE_READ,
    },
    RuntimeExport {
        name: "process_pipe_close",
        native: RT_PROCESS_PIPE_CLOSE,
    },
    RuntimeExport {
        name: "process_wait",
        native: RT_PROCESS_WAIT,
    },
    RuntimeExport {
        name: "unix_listen",
        native: RT_UNIX_LISTEN,
    },
    RuntimeExport {
        name: "unix_accept",
        native: RT_UNIX_ACCEPT,
    },
    RuntimeExport {
        name: "unix_connect",
        native: RT_UNIX_CONNECT,
    },
    RuntimeExport {
        name: "unix_read",
        native: RT_UNIX_READ,
    },
    RuntimeExport {
        name: "unix_write",
        native: RT_UNIX_WRITE,
    },
    RuntimeExport {
        name: "unix_close",
        native: RT_UNIX_CLOSE,
    },
    RuntimeExport {
        name: "store_memory_new",
        native: RT_STORE_MEMORY_NEW,
    },
    RuntimeExport {
        name: "store_s3_new",
        native: RT_STORE_S3_NEW,
    },
    RuntimeExport {
        name: "store_close",
        native: RT_STORE_CLOSE,
    },
    RuntimeExport {
        name: "store_get",
        native: RT_STORE_GET,
    },
    RuntimeExport {
        name: "store_get_if_none_match",
        native: RT_STORE_GET_IF_NONE_MATCH,
    },
    RuntimeExport {
        name: "store_get_range",
        native: RT_STORE_GET_RANGE,
    },
    RuntimeExport {
        name: "store_head",
        native: RT_STORE_HEAD,
    },
    RuntimeExport {
        name: "store_put",
        native: RT_STORE_PUT,
    },
    RuntimeExport {
        name: "store_cas",
        native: RT_STORE_CAS,
    },
    RuntimeExport {
        name: "store_cas_create",
        native: RT_STORE_CAS_CREATE,
    },
    RuntimeExport {
        name: "store_keys",
        native: RT_STORE_KEYS,
    },
    RuntimeExport {
        name: "git_pack_valid",
        native: RT_GIT_PACK_VALID,
    },
    RuntimeExport {
        name: "git_pack_count",
        native: RT_GIT_PACK_COUNT,
    },
    RuntimeExport {
        name: "git_index_pack",
        native: RT_GIT_INDEX_PACK,
    },
    RuntimeExport {
        name: "git_receive_pack_split",
        native: RT_GIT_RECEIVE_PACK_SPLIT,
    },
    RuntimeExport {
        name: "git_upload_pack_wants",
        native: RT_GIT_UPLOAD_PACK_WANTS,
    },
];

#[must_use]
pub fn is_runtime_module_path(path: &Path) -> bool {
    path.to_str() == Some(RUNTIME_MODULE_PATH)
}

#[must_use]
pub fn runtime_module_path() -> PathBuf {
    PathBuf::from(RUNTIME_MODULE_PATH)
}

#[must_use]
pub fn runtime_native_symbol(export: &str) -> Option<&'static str> {
    RUNTIME_EXPORTS
        .iter()
        .find(|e| e.name == export)
        .map(|e| e.native)
}

/// True if `file` is under a privileged `std/` directory for the given package roots.
///
/// Package roots are parents of `std/` (same as resolver `SearchPaths`).
/// Disk paths use canonicalize when the files exist. Logical paths (virtual
/// playground sources) match by path prefix so privilege does not depend on
/// a real filesystem.
#[must_use]
pub fn is_under_privileged_std(file: &Path, package_roots: &[PathBuf]) -> bool {
    if let Ok(file) = file.canonicalize() {
        for root in package_roots {
            let std_dir = root.join("std");
            if let Ok(std_canon) = std_dir.canonicalize() {
                if file.starts_with(&std_canon) {
                    return true;
                }
            }
        }
    }
    for root in package_roots {
        if file.starts_with(root.join("std")) {
            return true;
        }
    }
    false
}

/// Import path is exactly `/ runtime` (single name segment `runtime`).
#[must_use]
pub fn is_runtime_import_segments(segments: &[impl AsRef<str>]) -> bool {
    matches!(segments, [s] if s.as_ref() == "runtime")
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_codegen_abi::{
        RT_EPRINT, RT_LIST_LEN, RT_PRINT_I64, RT_STR_FROM_BYTES, RT_STR_FROM_DURATION,
        RT_STR_FROM_FLOAT, RT_STR_FROM_INT, RT_STR_FROM_LOCATOR, RT_STR_LEN,
    };

    #[test]
    fn runtime_print_and_str_maps() {
        assert_eq!(runtime_native_symbol("print"), Some(RT_PRINT_I64));
        assert_eq!(runtime_native_symbol("eprint"), Some(RT_EPRINT));
        assert_eq!(
            runtime_native_symbol("stdin_read"),
            Some(echo_codegen_abi::RT_STDIN_READ)
        );
        assert_eq!(runtime_native_symbol("str_from_int"), Some(RT_STR_FROM_INT));
        assert_eq!(
            runtime_native_symbol("str_from_float"),
            Some(RT_STR_FROM_FLOAT)
        );
        assert_eq!(
            runtime_native_symbol("str_from_bytes"),
            Some(RT_STR_FROM_BYTES)
        );
        assert_eq!(
            runtime_native_symbol("str_from_duration"),
            Some(RT_STR_FROM_DURATION)
        );
        assert_eq!(
            runtime_native_symbol("str_from_locator"),
            Some(RT_STR_FROM_LOCATOR)
        );
        assert_eq!(runtime_native_symbol("str_len"), Some(RT_STR_LEN));
        assert_eq!(runtime_native_symbol("list_len"), Some(RT_LIST_LEN));
        assert_eq!(runtime_native_symbol("nope"), None);
    }

    #[test]
    fn every_runtime_export_has_a_signature_in_the_vocabulary() {
        for export in RUNTIME_EXPORTS {
            let Some((params, ret)) = runtime_signature(export.name) else {
                panic!("runtime.{} has no signature", export.name);
            };
            for label in params.iter().chain(std::iter::once(&ret)) {
                assert!(
                    RUNTIME_KIND_LABELS.contains(label),
                    "runtime.{}: unknown kind label `{label}`",
                    export.name
                );
            }
        }
        assert_eq!(runtime_signature("nope"), None);
    }

    #[test]
    fn runtime_signature_spot_checks() {
        assert_eq!(
            runtime_signature("str_from_int"),
            Some((&["i64"][..], "string"))
        );
        assert_eq!(runtime_signature("math_sqrt"), Some((&["f64"][..], "f64")));
        assert_eq!(
            runtime_signature("str_from_debug").map(|(p, _)| p),
            Some(&["value"][..])
        );
    }

    #[test]
    fn runtime_path_sentinel() {
        assert!(is_runtime_module_path(&runtime_module_path()));
        assert!(!is_runtime_module_path(Path::new("/tmp/runtime.echo")));
    }

    #[test]
    fn privileged_std_logical_path_without_canonicalize() {
        let roots = [PathBuf::from("/echo")];
        assert!(is_under_privileged_std(
            Path::new("/echo/std/io.echo"),
            &roots
        ));
        assert!(is_under_privileged_std(
            Path::new("/echo/std/net/http.echo"),
            &roots
        ));
        assert!(!is_under_privileged_std(
            Path::new("/echo/playground.echo"),
            &roots
        ));
        assert!(!is_under_privileged_std(
            Path::new("/echo/stdio.echo"),
            &roots
        ));
    }
}
