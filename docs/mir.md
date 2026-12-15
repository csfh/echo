# MIR

Mid-level, backend-neutral executable intermediate representation.

| | |
|--|--|
| **Status** | **Active** (codegen consumer; expands with execute verticals) |
| **Owners** | `echo_mir` |
| **Related** | `docs/hir.md`, `docs/llvm.md`, `docs/runtime-abi.md`, [`memory.md`](memory.md), ADR 0002, [ADR 0016](adr/0016-scope-owned-memory.md), `docs/incremental.md`, `docs/semantics.md` § Value vs reference |

## Value class (language pass semantics)

Distinct from storage [`MirRepr`](../crates/echo_mir/src/repr.rs).

Rich `p"…{name}…"` lowers to `MirExpr::LocatorInterp` (same `{name}` / `{.field}`
parts as `StringInterp`). Const-only names still bake to `LocatorLit`. Codegen
builds the string, then `echo_runtime_locator_from_string`.

Rich `b"…{name}…"` lowers to `MirExpr::BytesInterp`. Const-only names bake to
`BytesLit`. Codegen cats lit chunks (`bytes_from_ptr`) with
`echo_runtime_bytes_from_value` for live names so `\xHH` bytes stay raw.

| Class | Kinds | Pass |
|-------|--------|------|
| **RefValue** | struct, list | copy reference (share) |
| **StaticValue** | int/float/bool/string/bytes/… | copy value |

ABI handle packing for strings is still StaticValue in the language model.

## Ironclad goal

**MIR exposes language semantics and native representations so codegen can emit
hyper-optimizable LLVM IR.** Residual **generic** machine-independent
optimization is **LLVM’s** job (`default<On>`).

| Echo MIR owns | LLVM owns |
|---------------|-----------|
| CFG + SSA form | Sparse constant propagation |
| Representation analysis (native vs boxed) | GVN / CSE |
| Explicit box/unbox boundaries | LICM |
| Local simplify (redundant box/unbox, trivial copies) | Induction / loop opts |
| **Escape analysis** + **`NoEscape` scalar box elision** (runtime ABI) | General DCE and mid-end |
| **Scope-owned memory** (promote / release on scope-exit edges) — ADR 0016; **graph promote** + immediate free | N/A (language dispose is not LLVM free) |
| Language-shaped lowering (list get → runtime, …) | `default<O1>`…`default<O3>` (`default<O2>` + `minsize`/`optsize` for `-Oz`) |

**Do not** re-add MIR passes that only reimplement LLVM (constprop, GVN, LICM,
IV, BCE, …) unless IR/benchmarks prove an Echo/ABI barrier LLVM cannot see.
Escape / box elision is intentional MIR work: it needs Echo runtime
non-retaining call knowledge LLVM does not have.

## Pipeline (authority)

```text
structured MIR
  → inject_lifetime (ADR 0016: scope ops; ScopePromote = graph promote at runtime)
  → CFG
  → SSA
  → analyze_reprs
  → simplify_local
  → own_temporaries (register pure temporaries in borrowed positions)
  → escape::finish_program (whole-program aliases, escape classes, NoEscape box elision)
  → simplify_local
  → LLVM (verify ± default<On>)
```

### Intentional residual MIR passes

| Pass | Why it stays in MIR |
|------|---------------------|
| `inject_lifetime` | Explicit scope ownership ops before CFG; `ScopePromote` lowers to **graph** promote (ADR 0016) |
| `analyze_reprs` | Echo native vs boxed form for hyper-optimizable LLVM handoff |
| `simplify_local` | Cancel redundant box/unbox and trivial copies at representation boundaries |
| `own_temporaries` | A literal, pure list/struct or float box that is only an argument, operand or condition gets a temp and a `ScopeRegister { temp: true }` in the frame that evaluates it (`docs/memory.md` § Temporaries) |
| `escape::finish_program` | Combine call and container aliases with runtime ABI facts before scalar box elision |

Floats live in the universal `i64` slot as boxed handles. Lowering reads the
checker's `TypeTable`: a field read, index read or call the checker types as a
float is wrapped in `UnboxValue`. A float bound by a parameter, a `* v : xs`
item over `list[float]`, a match payload (`$ v` / `! e`) or a task join
(`- v = job` on `task[float]`) is rebound unboxed where it is bound. Arithmetic
then sees native `f64` operands.

### Call and container aliases

After every body has SSA form, `alias::program` computes which arguments a
function may retain and which it may return. For example, these calls have
different effects on the lifetime of `row`.

```echo
$ identity = (row) {
    ^ row
}

$ save = (rows, row) {
    ~ rows[] = row
    ^ row
}
```

Discarding `identity(row)` leaves `row` local. Discarding `save(rows, row)`
still stores it in the heap. Returning either result also lets `row` escape
the caller. The analysis applies the same rules through function values.

1. A worklist propagates possible function bodies and container allocation
   sites through copies, φ nodes, arguments, results, tagged payloads and
   container accesses. A body is identified by module path and symbol.
   Struct fields have separate slots per allocation site. All indices of a
   list share one slot, including appends and iterator loads.
2. A call adds edges for every feasible target. Unknown code may retain or
   return its arguments and modify reachable containers. Exposing a callback
   allows unknown inputs. Unresolved sources become opaque after known
   targets converge, so a loop backedge can supply the first known target.
3. Effects flow back to a fixed point. Each formal parameter summarizes
   retention and return separately. At a call, retention always applies to
   the actual argument. A returned alias also inherits uses of that call's
   result. Heap slots can cross calls, so a returned load conservatively
   raises the escape class of its possible stores.

Target sets merge across callers and repeated allocations at a single site.
Writes add possibilities even when they overwrite an earlier value. This can
prevent an optimization. Only `NoEscape` scalar boxes with pure payloads
qualify for substitution; no scope or ownership op reads the escape classes
yet. A required ABI box stays live. The single-CFG
`analyze_escapes` entry point treats missing callees as opaque.

### Scope ownership ops (MIR)

`BodyTypes` reads the checker's region-qualified occurrences and transfer
destinations. A source slot maps to its definition and region or a borrowed
parameter. `inject_lifetime` associates these places with open dynamic frames
and retains a fallback for generated temporaries without a declaration.
A loop may re-enter the same lexical region many times. Each exit retires the
frame mapping. The runtime store barrier handles aliases and foreign owners.

| Op | Role |
|----|------|
| `ScopeEnter { id }` | Push dynamic ownership frame (`id` is per-function compile-time id; re-entrant across calls) |
| `ScopeExit { id }` | Pop frame; release every still-owned handle |
| `ScopeRegister { value }` | Record fresh allocation as owned by current frame |
| `ScopePromote { value, target }` | Move ownership to an open ancestor frame |
| `ScopeDisown { value }` | Return transfer to the caller's frame (callee-owned part of the graph only) |
| `ScopeRelease { value }` | Logical release of one value |

Wrap function root + if/loop/for-in/match arms; register fresh allocs; promote on nested field/list/index/assign escape; exit scopes on return/break/continue edges. Names the checker types as int/bool get no ops, and a scope that can own nothing is dropped (see `docs/memory.md`). There is no demotion: inward moves are unsound under immediate free (UAF on aliases). Runtime registries: `echo_runtime_scope_*` (ABI v22+).

## Scope

Control flow, values, calls, and other executable structure prior to LLVM.
Targets LLVM only (ADR 0002) but does not embed LLVM types in the IR design.

## Facts (current)

- Entry: `lower_program(entry_path, modules) -> LoweredProgram`.
- Code objects: closed bodies from HIR `bodies` (symbol = linkage id) + method
  symbols + optional exported value getters (`__val_*`) + entry `__toplevel`.
- **LLVM link names** (`mangle_fn`): `m_<project_relative_path>_<name>` — path is
  relative to the nearest `Cargo.toml` / `.git` ancestor (e.g.
  `m_std_bytes_echo_len`), not the absolute host path. Outside a project root,
  only `parent/file` is used. Virtual `runtime` keeps
  `__echo_runtime_export_*`.
- `FnValue` names a closed body by module and symbol. `CallTarget::Indirect`
  calls a function handle. `CallTarget::Function` calls a known body directly.
  The handle carries a return shape and a host-specific code identity.
  LLVM uses a code pointer. The playground uses a one-based index into the
  current MIR program and checks the handle and index before dispatch.
  Both hosts reject a plain callback in a result or option match.
- Each `MirFn` carries SSA `cfg`, `reprs`, and `escapes` (per-name classes from the program analysis).
- **Return shapes:** plain / result / option from syntax (`^` / `!`), not user
  type names (`MirRetShape`).
- **Calls:** free, module export, `runtime.*` → `CallTarget::Runtime`, methods
  via type env (struct lit → local type → method table).
- **Heap values (handles as i64):** list lit/index, string lit/interp, struct
  lit / field get / field set.
- **Control:** if, while/infinite/for-in, break/continue, tagged match
  (result/option), **value match** (if/`==`/`||` chain for multi-expr arms;
  bool arms `|` / `_` at arm start).
- **For-in → index loop:** expands to `list_len` / `list_get` with a continue
  block that increments the index. When the body always returns (or otherwise
  never continues), that cont block is left unwired. SSA dominance / φ
  placement uses only blocks **reachable from entry** so a dead cont cannot
  poison the loop header (would freeze the index at 0 → infinite loop).
- Const `#` folding into `const_env` for getters and foldable exprs (lower-time,
  not a mid-end pass): int/float/bool/string/bytes/locator/duration/list/range/struct
  plus field/index on those values and omitted `%` defaults that `#`-fold.
- **List index:** CFG emits `ListGetChecked` → `echo_runtime_list_get` (soft OOB
  in runtime). No MIR bounds-check elimination (LLVM / runtime own that class).
- **Width tags:** full `MirRepr` int/uint/float grid (`i8`…`i64`, `ui8`…`ui64`,
  `f32`/`f64`) for tagged lits and same-width native arith. `MirExpr::Cast`
  is a real convert (trunc/zext/sext, sitofp/uitofp, fptosi/fptoui,
  fpext/fptrunc). Box edges widen to the heap ABI (`i64` / heap float).
  Call ABI stays boxed `i64`.
- **Bytes lits:** `MirExpr::BytesLit` → `MirRepr::BytesRef` (heap handle, parallel
  to `StringRef` but a distinct runtime kind).
- **Duration lits:** `MirExpr::ConstDuration(nanos)` → `MirRepr::Duration` (i64
  nanoseconds; `+`/`-` with other durations).
- **Locator lits:** `MirExpr::LocatorLit` → `MirRepr::LocatorRef` (heap handle,
  path/URI text; parallel to `BytesRef` / `StringRef`).

## Schema / cache

### Lifetime inject: single-eval returns

Managed `^ expr` paths bind a temp before `ScopeDisown` + scope exits so
`expr` (especially a `Call`) is **not** evaluated twice. Double-eval used to
show up as two `keys()` calls in LLVM for thin wrappers like `set.values`.

A MIR change needs no cache bump: every cache key names the compiler build
([`incremental.md`](incremental.md)).

## Multi-file methods (`%` / `@`)

- Each module’s HIR records methods defined in **that file**.
- `lower_program` unions them into a graph-wide table:
  `struct → method → (defining_module, mangled_name)`.
- `MethodCall` uses the **defining** module path in `CallTarget::Function`
  (not the call-site module). Duplicate members are rejected earlier by resolve
  merge (`res-struct-dup-member`).

### Receiver type, return types, and what a method call may fall back to

A method is resolved from the **checker's** type of the receiver
(`TypeTable`): `x.m()` calls `T.m` when the checker types `x` as `% T`. The
checker gets struct types from struct literals, typed imports, one struct
registry for the program, and call sites (see *Method typing vs runtime* in
`docs/semantics.md`). Nothing is keyed by variable name, so a top-level
`$ c = counter { … }` no longer types an unrelated parameter `c` (e26
`fn/022`).

When no method matches, `b.f(args)` may only mean *call the function stored in
field `f`*:

- receiver type **known** and it has no field `f` either: compile error
  `cg-method` (`` `T` has no method or function field `f` ``);
- receiver type **unknown** (a value from a call through a function value, say):
  indirect call through the field; if the field is missing or null the program
  **aborts** with `` `f` is not a method of this value and not a function field ``.
  A null function value never evaluates to `0`.

## Structural products (`{}`)

Anonymous `{ k: v, … }` lowers as HIR/MIR struct lit with empty type name
(`echo_runtime_struct_new`). Named tagged lits use `echo_runtime_struct_new_named`
so the heap carries a type tag for `|` `% Type` arms. Field get/set use string
field keys. Not a map; no methods table.

## Match

- **Value / range / `% type`:** lower to if/else (`==` / range membership /
  `MirExpr::StructTypeIs` → `echo_runtime_struct_type_is`).
- **Option/Result:** `MatchTagged` terminator (tag unpack + bind payload).

## Named-struct unions

A function that returns different `%` structs has a union type in the checker.
A `% Type` match arm narrows a name scrutinee (`| s { … }`) to that struct for the arm body, and
the arm's method calls dispatch on the narrowed type like any other receiver.
