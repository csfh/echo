# Memory reclamation

How Echo reclaims managed heap. This is the implementer map for the product law
in [ADR 0016](adr/0016-scope-owned-memory.md).

| | |
|--|--|
| **Status** | **Law locked**; **graph promote landed** (region evacuation + epoch); slice 2 free/exit; public `/docs/memory` |
| **Owners** | Semantics (lifetime facts) · MIR (`inject_lifetime`) · `echo_runtime` (`scope_*` graph promote) · codegen (emit ops only) |
| **Related** | [ADR 0016](adr/0016-scope-owned-memory.md), [`semantics.md`](semantics.md) § Managed heap lifetime, [`mir.md`](mir.md) § Scope ownership ops, [`runtime-abi.md`](runtime-abi.md) § Memory reclamation · www `/docs/memory` |

## Garbage collection

**Echo does not use tracing garbage collection** as the user-facing or primary
reclamation model. There is no Boehm-style or JVM-style concurrent collector,
no mark-and-sweep heap walk, and no cycle detector as the product story.

Classic tracing GC and pure reference counting were considered and rejected for
the primary design (ADR 0016). The preference is **predictable reclamation tied
to language structure**: when control leaves a scope, still-owned managed values
are disposed on that edge—deterministically, not when a collector later runs.

| Approach | Role in Echo |
|----------|----------------|
| **Tracing GC** | **Out** as the product model |
| **Pure refcounting** | **Out** as the user-facing model |
| **Scope-owned dispose** | **In** — every managed allocation has an owning scope; leave-scope edges **release** |
| Runtime RC-like internals | Allowed only where the MIR contract requires shared ownership; never the story users reason about |

Do not treat “add Boehm/JVM GC” as the default plan without reversing ADR 0016.

## Product law

**Every managed allocation is assigned an owning lexical or dynamic scope.**

Semantic lifetime analysis lowers scope transitions into explicit MIR operations.
**Every control-flow edge leaving a scope deterministically disposes of values
still owned by that scope.**

| Term | Meaning |
|------|---------|
| **Owning scope** | Lexical block, function frame, or other locked dynamic scope that **owns** a managed allocation |
| **Promotion** | **Graph evacuation**: root + every reachable alloc still owned by the source frame moves to dest |
| **Demotion** | Ownership moves into a nested/shorter scope when analysis proves a shorter life (optional optimize) |
| **Release** | Deterministic dispose of still-owned values on **every** CFG edge that leaves the scope |

## Graph promotion (region evacuation)

**Law:** when a managed value escapes its owning scope **S** into destination **T**,
every reachable managed allocation whose **current owner is S** is transferred to
**T**. Allocations owned by any other frame (including longer-lived shared roots)
stay put.

```text
promote_graph(root, T):
  S = owner(root)          # source dynamic frame
  if no S: rehome root → T only; return
  epoch++
  queue ← [root]  # unique via header.promotion_epoch == epoch
  while queue:
    h ← pop
    if owner(h) != S: continue
    rehome h → T
    for each managed child of h (list elems / struct fields):
      if not yet marked this epoch: enqueue
```

| Kind | Children walked |
|------|-----------------|
| list | live heap elems |
| struct | live heap field values |
| string / bytes / float / range / fn / locator | none (leaves) |

**Not GC:** no whole-heap mark, no cycle collector — only rehome owner==S.
**Cycles:** epoch mark ⇒ each object processed at most once per promote.
**Cost:** size of the escaping subgraph.

**ABI:** `echo_runtime_scope_promote` / `echo_runtime_scope_promote_graph` (same
semantics). See [`runtime-abi.md`](runtime-abi.md).

### Intuition

```text
{                       ← enter scope S
  $ xs = [1, 2, 3]      ← register allocation → owned by S
  …
}                       ← exit S → release still-owned values (including xs if not promoted)
```

If a value must outlive `S` (return, store into outer struct/list, …), analysis
**promotes** ownership to an enclosing scope before exit. Unpromoted owners are
released when their scope ends—including on `return`, `break`, `continue`, and
error-shaped early exits once those edges are fully wired.

## Layer ownership

| Layer | Responsibility |
|-------|----------------|
| **Semantics** | Lifetime / ownership facts; which allocations bind to which scopes; diagnostics for illegal escapes |
| **MIR** | Explicit promote / demote / release ops on scope transitions; CFG edges must not drop ownership silently |
| **Runtime** | Implement release/promote/demote for heap kinds ([ADR 0004](adr/0004-rust-runtime-owns-executable-semantics.md)) |
| **Codegen** | Emit the MIR ops; **no inventing a free policy** |

Escape analysis for **scalar box elision** (MIR today) is **orthogonal**: that is
ABI packing (native vs boxed), not ownership for dispose.

Value-vs-ref pass rules ([`semantics.md`](semantics.md) § Value vs reference) are
also orthogonal: ref types may share storage, but **ownership for dispose** is
scope-based.

## Pipeline (slice 2)

```text
structured MIR + checker types and lexical regions (TypeTable)
  → inject_lifetime   # outward promote + leave-scope exits
  → CFG → SSA → …
codegen
  → echo_runtime_scope_*   # registries; immediate free on exit
```

### Static regions and dynamic ownership

A `RegionId` identifies a lexical region within one checked source. Within
an activation, an ancestor outlives its descendants. Lexical containment alone
cannot prove that relation across a function or task boundary. Task capture
parameters borrow the original handles for the task's lifetime. On the
spawner's side the capture is a read of the parent's own place: a binding
scoped to a loop iteration keeps its iteration frame, and the runtime's task
pins keep it alive while a task that outlives the iteration still runs
(`echo26/run/task/020*`).

The checker records where a value must survive. MIR maps a checked place
(region and definition) to the frame active at its introduction. This keeps
separate loop iterations, recursive calls and scopes introduced while
lowering effects distinct. A binding's lexical lifetime is a lower bound on
the lifetime of its contents. Aliases may already have an older owner.
[MIR alias summaries](mir.md#call-and-container-aliases) track possible
returns and stores through function values, struct fields and list elements.
These facts guide scalar box elision. They cannot identify the dynamic
frame that owns a particular allocation. The runtime checks actual owners,
including stores through borrowed containers and transfers between workers.
No inward move follows from a shorter alias.

### MIR ops

| Op | Role |
|----|------|
| `ScopeEnter { id }` | Push dynamic ownership frame |
| `ScopeExit { id }` | Pop frame; release every still-owned handle |
| `ScopeRegister { value }` | Record a fresh allocation as owned by the current frame |
| `ScopePromote { value, target }` | **Graph** promote root → target (children with owner==source follow). **Outward only:** a no-op when the current owner is older than the target frame, or is a foreign (task-captured) value |
| `ScopeDisown { value }` | **Return transfer:** the callee-owned part of `value`'s graph moves to the caller's frame; allocations the caller already owns are not walked (`^ .` is O(1)) |
| `ScopeRelease { value }` | Logical release of one value |

`id` is a per-function compile-time id; the same id may re-enter across nested
calls (each push is a distinct dynamic frame). See [`mir.md`](mir.md).

### Runtime ABI

| Symbol | Role |
|--------|------|
| `echo_runtime_scope_enter` | Push ownership frame |
| `echo_runtime_scope_exit` | Pop frame; release still-owned values |
| `echo_runtime_scope_register` | Own handle in current frame |
| `echo_runtime_scope_promote` | Transfer ownership outward to the target scope (never inward; never claims a foreign value) |
| `echo_runtime_scope_disown` | Return transfer to the caller's frame (bounded by the function boundary, scope id 0); falls back to dropping ownership of the whole graph when there is no caller frame |
| `echo_runtime_scope_release` | Logical release one value |
| `echo_runtime_scope_enqueue_release` | Logical release + enqueue for deferred free |
| `echo_runtime_scope_drain_deferred` | Physical free of the deferred batch |

Full signatures: [`runtime-abi.md`](runtime-abi.md) § Memory reclamation.

## Status (honest)

| | |
|--|--|
| **Law** | Locked — scope-owned dispose is the product reclamation model |
| **Slice 1** | Registries + MIR inject + leave-scope exits (foundation) |
| **Slice 2 (landed)** | Precise promote targets; demotion helpers; owning_scope facts (later removed: nothing read them); **immediate physical free** |
| **Graph promote (landed)** | Runtime region evacuation + header epoch; nest/cycle/shared unit tests; e26 `run/lifetime/010`–`012` |
| **Physical free today** | **Immediate** on `scope_exit` / `scope_release`; `enqueue_release` + `drain_deferred` for short-batch points |
| **Definition and region types** | Checked slots, captures, lexical outlives queries and transfer destinations feed MIR. Dynamic graph ownership stays in the runtime. |
| **Alias summaries** | MIR joins direct and indirect callees and tracks container stores and loads. The runtime enforces outward transfers. Demotion remains disabled. |
| **Gap framing** | Incomplete reclaim is a **gap** for unfinished edges only — not a competing GC design |

Product model remains **scope-owned dispose** — still **not** tracing GC.

## Slice 2 (landed) — what shipped

| Package | Implementation |
|---------|----------------|
| **2a–2f** | Slice 2: inject promote targets, leave-scope exits, owning_scope facts, demote helpers, immediate free, e26 001–009 |
| **Graph promote** | Runtime queue+epoch; `scope_promote` = graph; crate tests nest/cycle/shared/**deterministic twice**; e26 010–012; docs + www Memory |


## Features that allocate

Anything that creates managed heap (lists, strings, structs, bytes, …) must
eventually thread ownership through promote/demote/release in the same vertical
style as other language features ([ADR 0009](adr/0009-full-vertical-slices.md)).
New heap kinds without scope registration are incomplete work.

## Where facts live

| Kind of fact | Location |
|--------------|----------|
| Sticky decision | [ADR 0016](adr/0016-scope-owned-memory.md) |
| Language-facing lifetime law | [`semantics.md`](semantics.md) § Managed heap lifetime |
| MIR ops and inject pass | [`mir.md`](mir.md) |
| Runtime symbols | [`runtime-abi.md`](runtime-abi.md) |
| Vocabulary | [`glossary.md`](glossary.md) — *scope-owned memory*, *promotion / demotion / release* |
| Design/impl checklist row | [`roadmap.md`](roadmap.md) § Memory reclamation |
| This map | `docs/memory.md` |

### Return transfer, store barrier, adoption, pins

Rules that keep ownership cost proportional to the allocations that actually
change owner, not to the size of the graph they live in, and keep values alive
while anything can still reach them (`crates/echo_runtime/src/scope.rs`).

- **Bounded return.** Every function body (and top-level code) is scope id `0`;
  nested blocks use ids >= 1. `echo_runtime_scope_disown` finds the innermost
  frame with id `0` (the returning function), and rehomes the returned value
  plus every reachable allocation owned by that frame or a nested block above
  it to the frame below (the caller). It stops at any allocation owned further
  down, so `^ .` or returning a parameter costs one lookup. With no frame below
  the boundary it falls back to dropping ownership of the whole graph.
- **Store barrier.** `list_push`, `list_set` and `struct_set` make the container
  claim what it stores: everything reachable from the stored value that is
  shorter-lived than the container moves to the container's frame. Allocations
  owned by a newer frame are rehomed, and allocations nobody owns (an inline
  literal such as the `entry { key: key, ... }` struct `hash_table.put` pushes
  into a bucket, or a value a native built) are adopted. The walk stops at
  allocations the container's frame or an older one already owns. A value a
  callee allocates and pushes into a receiver the caller owns therefore outlives
  the callee's frame, and so does a key a loop iteration created and stored
  inside such an entry. A value stored into a foreign (task-captured) container
  is handed to the thread that owns the container ([Hand-offs](#hand-offs)); when
  no owner is recorded it is pinned instead: everything reachable from it that a
  frame of the worker owns is marked foreign, so it outlives every frame of the
  worker and is leaked rather than freed. Either way the walk covers an unowned
  inline literal (`rows[] = [key, tag]`) and what it holds from *any* of the
  worker's frames: the literal has no owner to carry the walk, but the `key` it
  references is freed with the iteration that built it unless the walk reaches it
  (e26 `run/task/016`). An unowned container is skipped; registering it later
  adopts what it holds.
- **Adoption on register.** `echo_runtime_scope_register(root)` also owns every
  *unowned* managed allocation reachable from `root` (stopping at anything that
  already has an owner). Nested literals (`bag { items: [] }`) and natives that
  build graphs (json, http headers) allocate inner values nobody registers; the
  store barrier and the bounded return can only protect containers that have an
  owner. Natives that build nested values may still register them directly
  (`list_new_empty_lists` does).
- **Outward-only promote.** Promotion extends a lifetime outward. A promote whose
  target frame is younger than the value's current owner is a no-op. This
  matters because the MIR promotes names nested in a literal to the literal's
  scope id: `$ wrap = [g]` in a callee promotes parameter `g` to scope id `0`,
  which is also the caller's id, and the runtime resolves an id to the
  *innermost* frame with it, the callee's own. Moving `g` there freed the
  caller's value at the callee's exit. Demotion (an inward promote) is therefore
  never performed at runtime: values stay with their older owner.
- **Task pins (spawner side).** Tasks share their captures by reference and
  outlive the call that spawned them. `new_task` pins the arguments and the whole
  graph reachable from them in a global pin-count table (`pin_for_task`, a walk
  with its own visited set), and `physical_free` — the one place anything is
  freed — turns a release of a pinned handle into an *orphan*; the last
  `unpin_task`, run by the worker when the body is done (also after a panic),
  frees orphans. This covers functions that return the task handle and per-iteration
  spawns that are never joined in the spawning frame (`http.serve`).
- **Task results from captures.** A body may return what it captured
  (`() [s] { ^ s }`). If the frame that owned `s` already let go, the body's
  last unpin would free it before the joiner reads it. So when the body
  finishes, `hold_result` takes one more pin on every pinned handle the result
  reaches, before the body's own pins go; the first join drops them with
  `release_result`, which hands an orphan to the joiner instead of freeing it
  (unowned there, like other task results). It also stops being an orphan, so
  a sibling task that captured the same value and finishes later does not free
  it with its last unpin either. A task that is never joined drops its holds
  when its handle is freed, and the orphans are freed then (e26 `run/task/021`,
  `run/task/022`).
- **Late stores into a pinned container.** A task reads its captures after the spawn
  returns, so a value the spawner stores into a pinned container *later* is reachable
  from the task without having been pinned at spawn time, and the frame that owns it
  can end first. The store barrier therefore also calls `pin_late(container, value)`:
  if a task holds `container`, the value and what it reaches are pinned too, and the
  pins hang off the container's own pin entry. The last `unpin_task` of the container
  releases them (cascading). A value overwritten or removed from the container later
  stays held until then: a bounded hold, not a leak. The walk skips the container
  itself, so a value that points back at it does not make two pins keep each other
  alive; a longer cycle among late-pinned values is leaked rather than freed. With no
  task running the cost is one atomic load; otherwise one table lookup per store, and
  a graph walk only into a pinned container (`store_cost_with_tasks`, an ignored test
  in `scope.rs`, single-threaded: no measurable change without a task or into an
  unpinned container, about +0.5 µs for a store into a container a task holds; while
  any task is alive every store on every thread takes the global pin-table lock, and
  contention under `http.serve` is unmeasured). Consequence for a
  long-running task (a server that holds a shared table for its whole life): what is
  stored into that table stays held until the task ends, including values later
  overwritten.
- **Foreign pins for tasks (worker side).** A task body runs on a worker whose
  scope state knows nothing about the spawner's values. `run_task_inner` pins the
  captured arguments and everything reachable from them as *foreign* for the run:
  no frame of the worker adopts, moves or frees them (a walk with its own visited
  set, so it never writes the spawner's headers).
- **Hand-offs.** [ADR 0019](adr/0019-cross-thread-store-handoff.md). A worker's store
  into a container another thread owns is not leaked: `pin_for_task` records the
  thread that owns each handle it pins, and `store_barrier` (via `pin_late`, which
  already pins the stored graph on the container's entry) queues a `HandOff` for that
  thread and sets its flag. What is handed is `handed_graph`: the allocations of the
  stored graph that a frame of the worker owns or nobody owns, stopping at ones already
  foreign (another thread's frames own those: they are never queued or orphaned). On
  the worker they are marked foreign and remembered (`hand_over`), so no frame frees
  them and a later `scope_register` cannot adopt them back; `release_handed` clears the
  marks when the task body is done, before its last unpin (nothing is freed earlier,
  because the container's pins hold them). The owner drains at the start of `scope_exit`
  (`drain_handoffs`): the graph is claimed into the container's frame
  (`claim_for_container`) and released with it, so it is freed with that frame, the
  same lifetime a store made on the owner's own thread gets. A server whose table lives
  in its top-level frame therefore still holds what its tasks stored until that frame
  ends. Pending hand-offs live in the pin table under its lock: a store into a container
  whose owner already released it is pinned as an orphan straight away, and
  `pinned_orphan` converts the hand-offs still waiting for a container into orphans, so
  they are freed by the last unpin. A container with no recorded owner (no frame of the
  pinning thread owned it) falls back to `pin_graph_foreign`: leaked, as before. A
  container released through `scope_release` after its last unpin but before a drain
  leaves a stale hand-off; a recycled address could then adopt that value into an
  unrelated frame (known, not fixed). The drain check is one thread-local atomic load
  per `scope_exit` (the full allocation life measures 62 ns before and 64-68 ns after,
  `alloc_cost_breakdown`).
- **Graph epochs are global and atomic.** Walks mark `HeapHeader::promotion_epoch`
  to avoid revisiting nodes. A walk on one thread can cross values another thread
  also walks, so epochs come from one global counter and the mark is one atomic
  swap.

The invariant these rely on: **every live managed allocation reachable from an
owned one is itself owned (by that frame or an older one), or is pinned
foreign.** Breaking it is a use-after-free: an unowned container used to hide a
key owned by a loop iteration, so the key was freed while the map still pointed
at it.

`dead` tombstones mark a handle that is logically released and **waiting for a deferred
free**. They are recorded only when a free is deferred and dropped when the deferred free
runs; an immediate free (every scope exit) records none, because the memory is gone before
anything can reuse the address. A tombstone that does outlive its free (a recycled address)
is cleared where an object is registered, adopted or claimed, and an object is skipped only
when it is really pending (tombstone **and** in the deferred list).

**Cost of an allocation's life** (release build, `alloc_cost_breakdown`, an ignored test in
`scope.rs`): malloc ~5 ns, registry insert + remove ~27 ns, empty scope enter/exit ~8 ns,
whole life through `scope_register` and `scope_exit` ~60 ns. What keeps it low: a release
leaves only its owner's frame (the `owner` map names it) instead of scrubbing every open
frame; an exiting frame is drained in place; leaves (strings, bytes, floats) skip adoption;
`note_heap_alloc` seeds the per-thread verified cache so the first probe skips the lock; and
the tombstone hash operations only happen when a free is deferred.

### Temporaries

A value built where it is only read (a call or prim argument, an operator
operand, a branch condition) is owned by the frame that evaluates it. Before,
nothing registered it, so no frame freed it: `str.len("abc")`,
`bytes.index_of(buf, CRLF, p)` (a `#` constant folds to a literal at each use),
`s == "GET"`, `g(1.5)` and `g([1, 2])` each leaked one allocation per
evaluation. `own_temporaries` (`crates/echo_mir/src/temps.rs`, after
representation analysis) gives such a value its own temp and a
`ScopeRegister` just before the op, so it is freed with that frame. A callee
that keeps it is covered like any owned value: the store barrier moves what a
container stores, the bounded return hands a returned value to the caller,
and task pins hold captures. e26 `run/lifetime/021` runs those paths (a
callee that stores, returns or spawns a task over its temporary argument); the
MIR tests in `temps.rs` show the registration itself.

- **What moves:** string, bytes and locator literals and interpolations; lists,
  structs and ranges built from constants, scalar names and literals; a float
  box (`__box`) read once as an argument. A list or struct over a name's heap
  value (`g([s])`) stays unowned: registering it adopts every unowned value it
  holds, so `s` would be freed with this frame while its holder still reads it. Construction has no effect, so moving it
  ahead of the op's other sub-expressions changes nothing. An interpolation
  formats what it names, so one that formats anything but a scalar, string,
  bytes or locator stays in place after a call in the same op.
- **Stores:** `~ xs[] = [same(s)]` registers the fresh value before promoting
  it to `xs`'s frame, as a bind does, so what the value's frame owns (`s`, or a
  literal argument `same` handed back) moves with it. An unowned root used to
  move alone and leave `s` to be freed with the block.
- **Unowned containers:** a temp is registered as one (`ScopeRegister { temp:
  true }`, runtime `echo_runtime_scope_register_temp`), and so is what that
  registration adopts. A callee may store it into a container no frame owns, an
  argument list built around a call or a bound name, or a task's result
  (`keep(xs, "--flag")` where `keep` pushes into `xs`). No frame can claim the
  temp there, so the store barrier hands it back to no owner, as it was before
  temps were registered, instead of letting this frame free it under the
  container. A temp a store moved to another frame stops being one (e26
  `run/lifetime/022`).
- **What does not:** function values (a native may keep one past the call), and
  floats codegen boxes implicitly (outside a `BoxValue`, such as a float inside
  a nested call's arguments): those still have no owner.
- **Loop conditions:** a `*` condition that builds a value in place (a literal,
  list, struct, range or interpolation anywhere inside it) is tested at the top
  of the body, inside the iteration's scope (`inject_lifetime` runs `* c { … }`
  as `* { ? c { } | { < } … }`), so what it builds is freed every iteration. In
  the loop header it ran in the loop's outer frame and piled up until the loop
  ended (1M iterations of `* i < n && str.len("abcdef") > 2`: 105 MB before,
  4 MB now). A condition that only calls (`* i < list.len(xs)`) stays in the
  header, where a scope would cost every iteration an enter and exit; a heap
  value such a call returns still piles up until the loop ends.

Measured on mentat (`-O2`, release runtime). Growth per request on one
pipelined connection: PING 650 B → 0, GET 1150 B → 0, SET 1400 B → 127 B (the
rest is the overwrite gap below). Its `tests/bench_client.py` run peaked at
659 MB and now peaks at 93 MB, and pipelined throughput rose 50-60% (PING
120k → 186k ops/s, GET 67k → 104k) because freeing costs less than growing the
heap.

**Names and scopes (lifetime pass).** A block owns the names it introduces; leaving the
block forgets them (`Ctx::close_scope`). Two sibling blocks may therefore each bind the same
name afresh. Before this, the first block's entry stayed in the owner table, the second
block's `$ x = …` looked like a reassignment of an outer variable, and its value was
promoted into the first block's scope, which had already exited
("promote to non-open scope"). e26 `lifetime/018`, MIR tests `sibling_blocks_*`.

**Known gaps (follow-ups, not yet fixed):**

- **A block-local container adopts an unowned value.** Registering a container
  owns every unowned value it reaches. A task's result (`- s = job`) and an
  argument built around a call (`f([make()])`) have no owner, so `$ tmp = [s]`
  inside a block frees `s` at the block's end while an outer name still reads it.
  The task result and the impure argument need owners.

- **Overwritten values stay held until their owner exits.** `~ acc = new` inside a
  loop promotes the new value to `acc`'s frame and leaves the old one owned there,
  so a long loop that reassigns an outer binding grows by one value per iteration
  (1M iterations of `~ acc = bytes.cat(x, x)`: 158 MB). A value replaced in a
  container (`m.put(k, v)` on an existing key; 1M puts to one key: 157 MB) is
  held the same way until the container's frame ends. Freeing the old value at
  the overwrite is unsound while another name may alias it (`$ y = acc`);
  fixing this needs ownership to read alias facts, or counts.

- Interleaved walks on different threads over the same shared graph can still
  re-visit a node (each walk's mark may be overwritten by the other's epoch); this
  costs work, never correctness.
- Allocations made on another thread are unowned from this thread's point of
  view (the scope state is thread-local). A worker's *stores* into a captured
  container are handled ([Hand-offs](#hand-offs)); task return values and other
  cross-thread paths are not. An owner thread that exits with hand-offs pending
  leaks them.

### Handles and the registry (values are untyped `i64`)

An integer and a heap handle share one representation, and many natives take
"any value" (print, formatting, equality, hashing, reflection) or a wrong-typed
one. Reading an unverified `i64` as an address crashes the process on any 8-aligned
integer of 4096 or more (`10000`, `1000000`, `1 << 40`), so the runtime keeps an
exact **registry** of every handle it has handed out and dereferences nothing else
(`crates/echo_runtime/src/lib.rs`).

- **Two kinds of handle, two creation functions.** `heap_to_handle` creates a
  scope-managed heap value (live set); `resource_to_handle` creates a resource
  (TLS, unix sockets, child processes, pipes) that scope does not own or free but
  reflection, formatting and equality still recognise as a value of its kind.
  Nothing else calls `Box::into_raw`. Every registered handle starts with a
  `HeapHeader`.
- **`header_at` is the only door.** It returns the header only for a registered
  handle with the right magic; every probe of an untyped value (`string_as_str`,
  `bytes_as_slice`, `list_as_slice`, `struct_fields`, the reflection helpers, ...)
  goes through it. `checked_ref` / `checked_mut` add the kind check and are the
  only way a native turns a handle into a typed reference.
- **Cost.** A per-thread cache of recently verified handles, validated by a global
  free generation, keeps the check cheap (a thread's own frees clear only the freed
  handle's slot; frees by other threads invalidate every cache). Every free bumps the
  generation under the registry lock *before* removing the handle.
- **Freeing.** `free_handle::<T>` frees the box and drops it from the live set
  together; a freed address that stayed "live" would be read later.
- **Limits.** The registry tells a handle from an integer, not an integer from a
  float: a raw `f64` bit pattern equal to a live handle's address is
  indistinguishable from that handle (float coercions accept both forms).
  Resource boxes are never freed (they leak until process exit).
- **Pinned by** `hostile_values.rs` (every pure native, every hostile value),
  e26 `string/019`, `map/004`-`005`, and the cache and kind-name tests in `lib.rs`.
