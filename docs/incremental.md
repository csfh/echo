# Incremental build (fingerprint · cache)

| | |
|--|--|
| **Status** | **v4** — parse + IR + **AOT binary** caches; **LSP document model** |
| **Owners** | `echo_fingerprint`, `echo_cache`, thin `xo cache` |
| **Related** | [`pipeline.md`](pipeline.md) §2, [`architecture.md`](architecture.md), ADR 0001 |

## Policy (locked)

1. **Orthogonal to language meaning.** Cache never redefines syntax, scopes, or
   runtime behavior. A hit must be bit-identical to a cold recompute of that phase.
2. **Phase-keyed.** Artifacts are addressed by **source inputs** + the
   **compiler build** for that phase (see `phase_fingerprint`).
3. **A rebuilt compiler never reuses artifacts.** `compiler_build_id` (the
   running executable's path, size and mtime) is in every key, so there is no
   version number to bump. (Until 2026-12-11 hand-bumped component versions
   were keyed instead, and a MIR fix kept serving the old IR; they were removed.)
   If the executable cannot be read (no `/proc`, or the binary was replaced
   after the process started), the id is unique to that process
   (`unknown-<hash>`), so an unidentified compiler never shares artifacts.
4. **No PHP / Composer.** Project metadata is Echo-only;
   package roots follow [`modules.md`](modules.md) / [`stdlib.md`](stdlib.md).
5. **Hosts stay thin.** `xo` and LSP call these crates; they do not reimplement
   invalidation rules.

## Layout (on disk)

Project cache root: **`{project}/.xo/`**

```text
.xo/
  cache/
    parse/<compiler-stamp>/ …
    codegen/<compiler-stamp>/ …     # IR text and AOT binaries
    …                               # one directory per ArtifactPhase
  index/          # reserved for project fact files
  tmp/            # atomic renames
```

`<compiler-stamp>` is `phase_fingerprint(phase, &[])` (format + phase +
compiler build). Source extras stay in the blob file name. `xo cache gc`
deletes other stamps, leftover files in a phase root (pre-v2 flat layout), and
`.xo/tmp` leftovers. `xo cache clean` still removes the whole `.xo` tree.

### Bounds

The store keeps itself bounded as it writes (`ArtifactStore::put`), so the
cache does not grow with every compiler rebuild (each build is a new stamp;
before this, 195 stale stamps had piled up to 600 GB in this repo):

- **Old stamps:** the first write of a new compiler build removes that phase's
  other stamps except the most recently written one (`KEPT_OLD_GENERATIONS`),
  so switching between a baseline and a candidate `xo` keeps both warm.
- **Size:** a phase's live stamp is capped at 4 GiB (`DEFAULT_PHASE_BUDGET`;
  `XO_CACHE_MAX_MB` overrides it). Over the cap, the least recently used blobs
  go first: modification time, which a hit refreshes. The blob just written
  stays even if it alone is over.

Another `xo` that loses a blob this way sees a cache miss and rebuilds. `xo
cache gc` still removes every other stamp at once.

CLI:

```bash
xo cache status [--path DIR]
xo cache doctor [--path DIR]
xo cache clean  [--path DIR]
xo cache gc     [--path DIR]   # DIR is the project root; a file walks to Cargo.toml / .git
```

## Phases and keys

`ArtifactPhase` names the cache directories: `lex`, `parse`, `index`, `check`,
`lower`, `codegen`. Only `parse` and `codegen` store blobs today. A key is
`phase_fingerprint(phase, extras)`: `CACHE_FORMAT_VERSION`, the phase name,
`compiler_build_id`, then the caller's extras (source hash, opt level, …).

## Crate API

- `echo_fingerprint`: `ArtifactPhase`, `Fingerprint`, `phase_fingerprint`,
  `compiler_build_id`.
- `echo_cache`: `CacheLayout::for_project` → `.xo`,
  `PhaseCacheKey::for_source(phase, bytes, extra)`,
  `ArtifactStore::put` / `get` / `contains` / `phase_counts` / `gc`
  (`put` keeps the cache within § Bounds),
  `project_root_for` (`Cargo.toml` / `.git` walk).

## Milestones

| Step | Goal |
|------|------|
| **v0** | Types, store, `xo cache status/clean/doctor` |
| **v1** | `xo check` cached semantic diagnostics — **removed 2026-12-11**: the check now hands its inferred types to MIR, so it always runs (≈50 ms on `examples/app/server.echo`) |
| **v2** | Per-file **parse AST** cache (bincode) during resolve; index facts re-extracted |
| **v3** | **LLVM IR** cache for `xo run` / `ir` / `build`; skips HIR/MIR/codegen on hit |
| **v4 (this)** | **AOT binary** cache; **LSP** document store + diagnostics over shared check; **`xo cache gc`** |

### Parse cache (v2)

- **`parse_with_cache`** (`echo_parser`): stores `Option<File>` + diagnostics under
  `.xo/cache/parse/`.
- Key: file bytes + path + the parse phase fingerprint.
- On hit: deserialize AST, **`remap_source_ids`** to the current `SourceMap` id;
  lexer tokens are **not** stored (empty `Lexed` — use plain `parse` for lex/ast
  tooling that needs tokens).
- **`resolve_entry_with_cache`** uses it for every on-disk module; stats:
  hits/misses/bypasses.
- Index (`extract`) still runs after parse (cheap; no separate blob yet).

### `xo check` (v2)

- Resolve and semantics **always** run; **parse** may hit per file. Semantics is
  not cached: its product is the type table that MIR lowering reads.
- Flags: `--no-cache`, `--cache-status` (prints parse stats).

### Codegen IR cache (v3)

- After a successful check, `compile_to_llvm_with` looks up `.xo/cache/codegen/`
  with the graph's sources + **`opt`** (`O0`…`Oz` via `OptLevel::as_str`); the
  phase fingerprint names the compiler build.
- **Hit:** reuse LLVM IR text; skip HIR lower, MIR lower, and `emit_llvm`.
- **Miss:** lower + emit at the selected opt level, then store via
  `encode_ir_artifact` (`ECHOIR01` header).
- Used by **`xo run`**, **`xo ir`**, **`xo build`** (same `-O` / `--opt-level`
  semantics; flags: `--no-cache`, `--cache-status` prints parse/**codegen**).
- Distinct opt levels never share an IR cache entry (including `O2` vs `Oz`).
- Project cache root is `{project_root}/.xo` where `project_root` is found by
  walking up from the entry for `Cargo.toml` / `.git` (else cwd). Files under
  `/tmp` may use a **different** `.xo` than the workspace — `xo cache clean`
  only cleans the root you pass / the entry’s project.

### Runtime build id

A linked binary embeds `libecho_runtime.a`, so a runtime change must never reuse a
binary or link an old archive. Nobody bumps a number for this:

- `crates/echo_runtime/build.rs` hashes `src/**` and `Cargo.toml` (FNV-1a, 64 bit)
  into `echo_runtime::BUILD_ID`, and the staticlib carries
  `echo-runtime-build-id:<id>;` (`ECHO_RUNTIME_BUILD_MARKER`).
- `xo` embeds the id of the runtime sources it was compiled with. The AOT binary
  key includes it (`runtime_build`), so any runtime source edit misses the cache.
- `link_aot_with` scans the archive for `echo_runtime::build_marker()` before
  calling clang (`runtime_lib::verify_runtime_archive`). A different id, or none,
  fails with `was built from different runtime sources than this xo` and the
  rebuild command. `ECHO_RUNTIME_LIB` is checked the same way.
- The JIT links the runtime rlib into `xo` itself and needs no check.
- `cargo build -p xo` refreshes an archive under `target/debug/deps/`, and the
  finder links the newest one; after a runtime change, `cargo build -p echo_runtime`
  also refreshes `target/debug/libecho_runtime.a`. `scripts/gate` always runs it.
- Only `echo_runtime`'s own sources are hashed; it has no workspace dependencies. A
  dependency added later (a workspace crate, or a `Cargo.lock` version bump) must be
  folded into `build.rs`, or the id will miss that change.

The symbol surface the IR targets is part of the compiler, so the compiler build
in every key covers it: a new or re-shaped `echo_runtime_*` symbol needs no bump.

### AOT binary cache (v4)

- After IR is available, `xo run` (AOT path) keys a native binary with
  `aot_binary_cache_key_with_opt(ir, opt)`: post-opt IR bytes + **opt** token +
  **runtime build id** + link mode under `.xo/cache/codegen/` (distinct blob name
  from IR text). Default run/build is
  **dynamic** link mode.
- Opt participates via IR content **and** the explicit token (if two levels
  emit identical text they still do not collide).
- **`xo build --static`** / **`--image`** keys with
  `aot_binary_cache_key_with(ir, opt, LinkMode::Static)` so a static ELF never
  reuses a dynamic blob (ADR 0018).
- **Hit:** write cached bytes to a temp path and exec (skip clang).
- **Miss:** `link_aot_with` (clang backend at the build's `-O` after in-process mid-end) then store.
  Before clang runs, the archive it found is checked against the runtime build id
  (below); a stale one is refused instead of linked.
- `--cache-status` prints `aot cache: hit|miss|bypass`.
- **`xo build -o`** uses the **same** AOT binary cache key and store as `xo run`
  (hit → write cached bytes to `-o`; miss → link, store, write `-o`), plus the
  link-mode token when `--static` / `--image` is set.

### LSP document model (v4)

- Crate `echo_lsp`: open-document store, UTF-16 positions, `analyze_path` via
  `check_entry_with_overlays` + the same `.xo` cache.
- Dirty buffers are **overlays** (do not invent a second typechecker).
- `xo lsp`: minimal stdio JSON-RPC — `initialize`, document sync,
  `publishDiagnostics`.

## Proof

```bash
cargo test -p echo_fingerprint -p echo_cache -p echo_codegen -p echo_lsp
cargo build -p xo
./target/debug/xo cache gc
./target/debug/xo cache clean
./target/debug/xo run examples/misc/hello.echo --cache-status
./target/debug/xo run examples/misc/hello.echo --cache-status   # ir + aot hits
```

## Historical note

The prior `echo-php-old` tree had large fingerprint/cache/build crates including
Composer and PHP surface. This design **reuses the phase + version + store
pattern only** (the version half was later removed), rewritten for keyword-free Echo and the current crate graph.
Do not copy PHP-era code into this repository.
