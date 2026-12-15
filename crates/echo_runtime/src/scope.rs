//! Scope-owned memory registries (ADR 0016).
//!
//! Every managed heap handle is registered to exactly one owning scope.
//! **Graph promotion** (region evacuation): escape of a root rehomes every
//! reachable allocation still owned by the root's source frame. No tracing GC.
//!
//! Two rules keep the cost proportional to what moves, not to graph size:
//! **bounded return** ([`echo_runtime_scope_disown`]: hand the callee-owned part
//! of a returned graph to the caller, stop at caller-owned allocations) and the
//! **store barrier** ([`store_barrier`]: a value stored into an older frame's
//! container moves to that frame), plus **adoption** (registering a root also owns
//! its unowned descendants) so both rules can see every container. Promotion is
//! **outward only**, and task captures are pinned as **foreign** for the run of
//! the task body ([`pin_foreign_graphs`]). See `docs/memory.md`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::ThreadId;

use crate::{
    HEAP_MAGIC, KIND_BYTES, KIND_FLOAT, KIND_FN, KIND_LIST, KIND_LOCATOR, KIND_RANGE, KIND_STRING,
    KIND_STRUCT, header_at, list_elems, struct_fields,
};

/// Hasher for heap-handle keys. Handles are distinct 8-byte-aligned addresses, so
/// one multiplicative mix is enough; std's SipHash made every ownership lookup
/// (register, store barrier, return transfer, exit) several times slower.
#[derive(Default)]
pub(crate) struct HandleHasher(u64);

impl Hasher for HandleHasher {
    fn finish(&self) -> u64 {
        // Fold the well-mixed high bits down: handles are 8-byte aligned, so the
        // product's low bits stay zero and hashbrown indexes by the low bits.
        self.0 ^ (self.0 >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_i64(&mut self, n: i64) {
        self.0 = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

pub(crate) type HandleBuild = BuildHasherDefault<HandleHasher>;
type HandleMap<V> = HashMap<i64, V, HandleBuild>;
type HandleSet = HashSet<i64, HandleBuild>;

/// Logical tombstone: handle may still be in memory until deferred free runs.
#[derive(Default)]
struct ScopeState {
    /// Stack of open scopes (top = innermost).
    stack: Vec<ScopeFrame>,
    /// handle → stack index of the owning frame (exactly one owner when live).
    /// Indices are invalidated on pop; exit path frees via the popped frame set.
    owner: HandleMap<usize>,
    /// Logically released; physical free may be deferred.
    dead: HandleSet,
    /// Deferred physical frees (event-loop batching).
    deferred: Vec<i64>,
    /// Allocations this thread's task bodies handed to another thread ([`HandOff`]):
    /// marked [`FOREIGN_OWNER`] so no frame here adopts or frees them, and cleared
    /// when the task that handed them is done ([`release_handed`]).
    handed: Vec<i64>,
    /// Allocations a frame owns only as a compiler temporary
    /// ([`echo_runtime_scope_register_temp`]): what such a registration adopted
    /// is marked too. Stored into a container nobody owns, they go back to
    /// unowned ([`disown_temps`]) instead of being freed under it.
    temps: HandleSet,
}

struct ScopeFrame {
    id: u32,
    owned: HandleSet,
}

thread_local! {
    static STATE: RefCell<ScopeState> = RefCell::new(ScopeState::default());
}

/// Enter a scope (push). Compile-time `id`s are per-function; the same id may
/// re-enter across nested calls (each push is a distinct dynamic frame).
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_enter(id: i64) {
    let id = id as u32;
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        st.stack.push(ScopeFrame {
            id,
            owned: HandleSet::default(),
        });
    });
}

/// Register `handle` as owned by the **current** (innermost) scope.
/// No-op for 0 / non-heap immediates.
/// If already owned, leave ownership unchanged (alias-safe; no double free).
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_register(handle: i64) {
    if handle == 0 || !is_managed_handle(handle) {
        return;
    }
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        // Address reuse after free: drop tombstone and re-home as a new live object.
        clear_tombstone(&mut st, handle);
        if st.owner.contains_key(&handle) {
            // Already owned (alias or re-register) — keep single owner.
            return;
        }
        let Some(idx) = st.stack.len().checked_sub(1) else {
            // No open scope: process root — leave unregistered (slice-1 safety).
            return;
        };
        st.stack[idx].owned.insert(handle);
        st.owner.insert(handle, idx);
        if !st.temps.is_empty() {
            st.temps.remove(&handle); // a recycled address
        }
        adopt_unowned_descendants(&mut st, handle, idx, false);
    });
}

/// Register a temporary the compiler built for one operation (a literal call
/// argument, `temps::own_temporaries` in echo_mir), as
/// [`echo_runtime_scope_register`] does, and mark it and what it adopts as a
/// temporary. A callee may store it into a container no frame owns (an argument
/// list built around a call, a task's result); the store barrier then hands the
/// marked graph back to no owner, the state it had before temporaries were
/// registered, instead of letting this frame free it under the container.
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_register_temp(handle: i64) {
    if handle == 0 || !is_managed_handle(handle) {
        return;
    }
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        clear_tombstone(&mut st, handle);
        if st.owner.contains_key(&handle) {
            return;
        }
        let Some(idx) = st.stack.len().checked_sub(1) else {
            return;
        };
        st.stack[idx].owned.insert(handle);
        st.owner.insert(handle, idx);
        st.temps.insert(handle);
        adopt_unowned_descendants(&mut st, handle, idx, true);
    });
}

/// A marked temporary was stored into a container no frame owns: release the
/// marked part of its graph from this thread's frames, unowned again. Unmarked
/// values it reaches (bound by a frame) keep their owner.
fn disown_temps(st: &mut ScopeState, root: i64) {
    let mut queue = VecDeque::from([root]);
    while let Some(h) = queue.pop_front() {
        if !st.temps.remove(&h) {
            continue;
        }
        if let Some(idx) = st.owner.remove(&h)
            && let Some(frame) = st.stack.get_mut(idx)
        {
            frame.owned.remove(&h);
        }
        queue.extend(child_candidates(h));
    }
}

/// True only for an allocation that was logically released and is still waiting
/// for its deferred physical free. A tombstone alone does not mean that: `dead`
/// keeps a handle after the memory is freed, so a fresh allocation on a recycled
/// address inherits a stale one. Claiming code treats such a handle as live (and
/// clears the stale tombstone); it skips only real pending frees.
/// Forget a stale tombstone for `handle` (a fresh life of a recycled address).
#[inline]
fn clear_tombstone(st: &mut ScopeState, handle: i64) {
    if !st.dead.is_empty() {
        st.dead.remove(&handle);
    }
}

fn pending_free(st: &ScopeState, handle: i64) -> bool {
    st.dead.contains(&handle) && st.deferred.contains(&handle)
}

/// Own every unowned managed allocation reachable from `root` in frame `idx`.
///
/// Nested literals (`bag { items: [] }`) and natives that build graphs (json,
/// http headers) allocate inner values that nobody registers: only the outer
/// value reaches `scope_register`. Without an owner the store barrier and the
/// bounded return cannot see those inner containers, so a callee's local stored
/// into one would be freed at the callee's exit while still reachable. The walk
/// stops at allocations that already have an owner, so it only visits what it
/// adopts (plus the immediate scalars of those nodes).
fn adopt_unowned_descendants(st: &mut ScopeState, root: i64, idx: usize, temp: bool) {
    // Leaves (strings, bytes, floats, ...) are the common case and have nothing to adopt: skip
    // the epoch, the header mark and the queue (which allocates on its first push).
    let mut root_children = child_candidates(root);
    if root_children.is_empty() {
        return;
    }
    let epoch = next_epoch();
    let mut queue = VecDeque::new();
    mark_epoch(root, epoch);
    queue.push_back(root);
    while let Some(h) = queue.pop_front() {
        let children = if h == root {
            std::mem::take(&mut root_children)
        } else {
            child_candidates(h)
        };
        for child in children {
            if st.owner.contains_key(&child) || pending_free(st, child) {
                continue;
            }
            if !is_managed_handle(child) || !mark_epoch(child, epoch) {
                continue;
            }
            clear_tombstone(st, child);
            st.stack[idx].owned.insert(child);
            st.owner.insert(child, idx);
            if temp {
                st.temps.insert(child);
            }
            queue.push_back(child);
        }
    }
}

/// Values stored in `handle`'s list elements / struct fields that could be heap
/// handles. Handles are `Box` pointers of 8-byte-aligned types, so a value that is
/// misaligned or below the first page cannot be one: skipping those is exact, and
/// spares the live-set lock for most integers.
fn child_candidates(handle: i64) -> Vec<i64> {
    let Some(h) = (unsafe { header_at(handle) }) else {
        return Vec::new();
    };
    let plausible = |v: &i64| *v >= 4096 && *v & 7 == 0;
    match unsafe { (*h).kind } {
        KIND_LIST => list_elems(handle)
            .unwrap_or_default()
            .into_iter()
            .filter(plausible)
            .collect(),
        KIND_STRUCT => struct_fields(handle)
            .unwrap_or_default()
            .into_iter()
            .map(|(_, v)| v)
            .filter(plausible)
            .collect(),
        _ => Vec::new(),
    }
}

/// Move ownership of `handle` **and its managed graph** to open scope `target_id`.
///
/// **Graph promotion (region evacuation):** source = current owner of `handle`.
/// Every reachable managed allocation still owned by that source frame is
/// rehomed to `target_id`. Allocations owned by other frames (e.g. longer-lived
/// shared roots) are left unchanged. Cycles are safe via header promotion epoch.
///
/// When the same compile-time id is nested (re-entrant calls), promotion targets
/// the **innermost** open frame with that id.
///
/// Unowned root: rehome root only to target (no walk).
///
/// **Outward only:** if the root's owner is already older than the target frame,
/// or is a foreign (task-captured) value, this is a no-op. A function id can name
/// the caller's frame and the callee's at once (`$ wrap = [g]` promotes `g` to
/// scope id 0), and the innermost match is the callee's: moving a caller-owned
/// value there would free it when the callee exits.
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_promote(handle: i64, target_id: i64) {
    echo_runtime_scope_promote_graph(handle, target_id);
}

/// Explicit graph promote (same semantics as [`echo_runtime_scope_promote`]).
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_promote_graph(handle: i64, target_id: i64) {
    if handle == 0 || !is_managed_handle(handle) {
        return;
    }
    let target_id = target_id as u32;
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        clear_tombstone(&mut st, handle);
        let Some(target_idx) = st.stack.iter().rposition(|f| f.id == target_id) else {
            eprintln!("echo: promote to non-open scope {target_id}");
            std::process::exit(1);
        };

        let Some(&source_idx) = st.owner.get(&handle) else {
            // Unowned root: rehome root only; do not invent a source for children.
            rehome(&mut st, handle, target_idx);
            return;
        };
        if source_idx == target_idx {
            return;
        }
        if source_idx == FOREIGN_OWNER {
            // Another thread's value (a task capture): never claimed by a frame here.
            return;
        }
        if source_idx < target_idx {
            // Promotion extends a lifetime outward. The owner is already older than
            // the target frame, so there is nothing to extend; moving the value
            // inward would free it when the shorter-lived frame exits. This happens
            // for real: a callee wrapping its parameter (`$ wrap = [g]`) promotes
            // `g` to scope id 0, which is also the caller's id, and the runtime
            // resolves that id to the callee's own (innermost) frame.
            return;
        }
        if source_idx >= st.stack.len() {
            rehome(&mut st, handle, target_idx);
            return;
        }

        promote_owned_graph(&mut st, handle, source_idx, target_idx);
    });
}

/// Rehome `handle` and every reachable managed allocation still owned by frame
/// `source_idx` to frame `target_idx`. Allocations owned by other frames are left
/// alone (and not walked past), so the cost follows the nodes that actually move.
fn promote_owned_graph(st: &mut ScopeState, handle: i64, source_idx: usize, target_idx: usize) {
    // New promotion epoch (never 0 after first promote).
    let epoch = next_epoch();

    let mut queue = VecDeque::new();
    if mark_epoch(handle, epoch) {
        queue.push_back(handle);
    }

    while let Some(h) = queue.pop_front() {
        // Only evacuate allocations still owned by the source frame.
        match st.owner.get(&h).copied() {
            Some(idx) if idx == source_idx => {}
            _ => continue,
        }
        rehome(st, h, target_idx);
        for child in managed_children(h) {
            if mark_epoch(child, epoch) {
                queue.push_back(child);
            }
        }
    }
}

/// Rehome a single handle to `target_idx` (must be valid stack index).
fn rehome(st: &mut ScopeState, handle: i64, target_idx: usize) {
    if let Some(&src_idx) = st.owner.get(&handle) {
        if src_idx == target_idx {
            return;
        }
        if !st.temps.is_empty() {
            st.temps.remove(&handle); // moved on: no longer one op's temporary
        }
        if src_idx < st.stack.len() {
            st.stack[src_idx].owned.remove(&handle);
        }
    } else {
        for f in st.stack.iter_mut() {
            f.owned.remove(&handle);
        }
    }
    if target_idx == FOREIGN_OWNER {
        st.owner.insert(handle, FOREIGN_OWNER);
    } else if target_idx < st.stack.len() {
        st.stack[target_idx].owned.insert(handle);
        st.owner.insert(handle, target_idx);
    }
}

/// Source of graph-walk epochs, **global**: a walk on one thread can cross handles
/// that another thread's walk also visits (a task capture reachable from both the
/// spawner and the worker), so two walks must never share an epoch number.
static EPOCH: AtomicU32 = AtomicU32::new(0);

/// A fresh epoch for one graph walk (never 0, which means "never visited").
fn next_epoch() -> u32 {
    loop {
        let e = EPOCH.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if e != 0 {
            return e;
        }
    }
}

/// Mark header `promotion_epoch`; returns true if newly marked for this epoch.
///
/// The header field is shared between threads, so the mark is one atomic swap.
fn mark_epoch(handle: i64, epoch: u32) -> bool {
    let Some(h) = (unsafe { header_at(handle) }) else {
        return false;
    };
    // Safety: live heap header; `AtomicU32` has the layout of the `u32` field.
    let cell = unsafe { AtomicU32::from_ptr(std::ptr::addr_of!((*h).promotion_epoch) as *mut u32) };
    cell.swap(epoch, Ordering::Relaxed) != epoch
}

/// Managed children of a heap value (list elems / struct fields that are live heap).
fn managed_children(handle: i64) -> Vec<i64> {
    let Some(h) = (unsafe { header_at(handle) }) else {
        return Vec::new();
    };
    let kind = unsafe { (*h).kind };
    match kind {
        KIND_LIST => list_elems(handle)
            .unwrap_or_default()
            .into_iter()
            .filter(|&e| is_managed_handle(e))
            .collect(),
        KIND_STRUCT => struct_fields(handle)
            .unwrap_or_default()
            .into_iter()
            .map(|(_, v)| v)
            .filter(|&e| is_managed_handle(e))
            .collect(),
        KIND_STRING | KIND_BYTES | KIND_FLOAT | KIND_LOCATOR | KIND_RANGE | KIND_FN | _ => {
            Vec::new()
        }
    }
}

/// Owner index meaning "owned by another thread / by nobody here": never freed by
/// any frame of this thread, never moved, never adopted. Task bodies pin the
/// values they capture this way (see [`pin_foreign_graphs`]).
const FOREIGN_OWNER: usize = usize::MAX;

/// Scope id of every function body (and of top-level code): `lifetime::ROOT_SCOPE`.
/// Nested block scopes use ids >= 1, so the innermost frame with this id is the
/// frame of the function currently returning.
const FUNCTION_SCOPE_ID: u32 = 0;

/// A function returns `handle`: hand its callee-owned part to the caller.
///
/// **Bounded return:** the returned value and every reachable allocation owned by
/// the returning function's frames (the function frame and any nested block
/// frames above it) are rehomed to the caller's innermost frame, so the caller's
/// scope exit frees them. The walk stops at any allocation owned by a frame below
/// the function boundary: the callee never owned those, so returning the receiver
/// (`^ .`) or a parameter costs one lookup, not a walk over the whole graph.
///
/// Values stored into caller-owned containers were already rehomed by the
/// [`store_barrier`], so a caller-owned container never points at a callee-owned
/// value. Unowned allocations are left alone.
///
/// Fallback (no frame below the function boundary, e.g. a task body or the
/// program's entry code): the old **graph disown**, which strips ownership of the
/// whole reachable graph so nothing is freed under the returned value.
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_disown(handle: i64) {
    if handle == 0 {
        return;
    }
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        if !is_managed_handle(handle) {
            // Bare integers / non-heap: no-op (scalar return temps).
            return;
        }
        match st.stack.iter().rposition(|f| f.id == FUNCTION_SCOPE_ID) {
            Some(boundary) if boundary > 0 => return_to_caller(&mut st, handle, boundary),
            _ => strip_graph(&mut st, handle),
        }
    });
}

/// Rehome the callee-owned part of the graph under `handle` (owner frame index
/// >= `boundary`) into the caller's innermost frame (`boundary - 1`).
fn return_to_caller(st: &mut ScopeState, handle: i64, boundary: usize) {
    let caller = boundary - 1;
    let epoch = next_epoch();

    let mut queue = VecDeque::new();
    if mark_epoch(handle, epoch) {
        queue.push_back(handle);
    }
    while let Some(h) = queue.pop_front() {
        match st.owner.get(&h).copied() {
            Some(idx) if idx >= boundary && idx != FOREIGN_OWNER => {}
            // Owned below the boundary (caller's) or unowned: not ours to move.
            _ => continue,
        }
        rehome(st, h, caller);
        for child in managed_children(h) {
            if mark_epoch(child, epoch) {
                queue.push_back(child);
            }
        }
    }
}

/// Remove ownership of `handle` and every managed child reachable through list
/// elements / struct fields, without freeing (fallback for [`echo_runtime_scope_disown`]).
fn strip_graph(st: &mut ScopeState, handle: i64) {
    let mut queue = VecDeque::new();
    queue.push_back(handle);
    let mut seen = HandleSet::default();
    while let Some(h) = queue.pop_front() {
        if !seen.insert(h) {
            continue;
        }
        disown_one(st, h);
        for child in managed_children(h) {
            if is_managed_handle(child) {
                queue.push_back(child);
            }
        }
    }
}

/// Store barrier for `container[...] = value` / `push` / field set.
///
/// The container must not outlive anything it references. Everything reachable
/// from `value` that is **shorter-lived than the container** moves to the
/// container's frame: allocations owned by a newer frame are rehomed, and
/// allocations nobody owns (inline literals such as the `entry { key: key, .. }`
/// struct `hash_table.put` pushes, or values a native built) are adopted. The walk
/// stops at allocations the container's frame or an older one already owns.
///
/// A value a callee allocates and pushes into a receiver graph the caller owns
/// (a hash-table entry in a bucket) therefore survives the callee's frame exit,
/// and so does a key a loop iteration created and stored inside such an entry.
/// An unowned container is skipped: registering it later adopts what it holds
/// ([`adopt_unowned_descendants`]). Costs one owner lookup per stored integer.
pub(crate) fn store_barrier(container: i64, value: i64) {
    if container == 0 || value == 0 {
        return;
    }
    // Outside the scope-state borrow: the walk takes the handle registry lock.
    let mut handed = Vec::new();
    let hold = if PINNED_ANY.load(Ordering::Acquire) == 0 {
        Hold::NotHeld
    } else {
        let foreign = STATE.with(|c| match c.try_borrow() {
            Ok(st) if st.owner.get(&container) == Some(&FOREIGN_OWNER) => {
                handed = handed_graph(&st, value);
                true
            }
            _ => false,
        });
        pin_late(container, value, foreign.then_some(&handed[..]))
    };
    store_barrier_owners(container, value, hold, &handed);
}

/// What a store does to ownership on this thread; `hold` is what [`pin_late`] did.
fn store_barrier_owners(container: i64, value: i64, hold: Hold, handed: &[i64]) {
    STATE.with(|c| {
        // A native may run while scope state is borrowed (never expected); skip then.
        let Ok(mut st) = c.try_borrow_mut() else {
            return;
        };
        match st.owner.get(&value).copied() {
            Some(FOREIGN_OWNER) => {} // another thread's value: not ours to move
            Some(v_idx) => {
                // Owned value: it only needs to move if a newer frame owns it.
                let Some(&c_idx) = st.owner.get(&container) else {
                    // A temporary stored where no frame here can claim it.
                    if hold == Hold::NotHeld
                        && st.temps.contains(&value)
                        && is_managed_handle(container)
                    {
                        disown_temps(&mut st, value);
                    }
                    return;
                };
                if v_idx >= st.stack.len() {
                    return; // stale
                }
                if c_idx == FOREIGN_OWNER {
                    // The container outlives every frame of this thread.
                    hand_over(&mut st, value, hold, handed);
                } else if v_idx > c_idx {
                    claim_for_container(&mut st, value, c_idx);
                }
            }
            None => {
                // Unowned: a plain integer, or an inline literal / native result.
                if (value as u64) < 4096 || pending_free(&st, value) {
                    return;
                }
                let Some(&c_idx) = st.owner.get(&container) else {
                    return;
                };
                if !is_managed_handle(value) {
                    return;
                }
                if c_idx == FOREIGN_OWNER {
                    // An inline literal stored into a foreign container: nobody owns
                    // it, but what it holds may belong to a frame of this thread.
                    hand_over(&mut st, value, hold, handed);
                    return;
                }
                if c_idx >= st.stack.len() {
                    return;
                }
                claim_for_container(&mut st, value, c_idx);
            }
        }
    });
}

/// The allocations reachable from `root` that a frame of this thread owns or nobody
/// owns: what a store into another thread's container hands over. The walk stops at
/// allocations already foreign here (another thread's, or already handed).
fn handed_graph(st: &ScopeState, root: i64) -> Vec<i64> {
    let epoch = next_epoch();
    let mut out = Vec::new();
    let mut queue = VecDeque::new();
    if mark_epoch(root, epoch) {
        queue.push_back(root);
    }
    while let Some(h) = queue.pop_front() {
        if st.owner.get(&h) == Some(&FOREIGN_OWNER) {
            continue;
        }
        out.push(h);
        for child in managed_children(h) {
            if mark_epoch(child, epoch) {
                queue.push_back(child);
            }
        }
    }
    out
}

/// A container this thread does not own now references `root`. If its owning thread
/// will adopt the store (`Queued`, or `Orphaned`: pinned and freed by the last
/// unpin), the `handed` allocations are marked foreign here and remembered, so no
/// frame of this thread frees them or adopts them again (a later `scope_register`
/// would) until the task is done ([`release_handed`]); otherwise they keep the old
/// protection and leak ([`pin_graph_foreign`]).
fn hand_over(st: &mut ScopeState, root: i64, hold: Hold, handed: &[i64]) {
    match hold {
        Hold::Queued | Hold::Orphaned => {
            for &h in handed {
                rehome(st, h, FOREIGN_OWNER);
                st.handed.push(h);
            }
        }
        Hold::NotHeld | Hold::Held => pin_graph_foreign(st, root),
    }
}

/// Length of this thread's list of handed-over allocations: take it when a task body
/// starts, pass it to [`release_handed`] when the body is done.
#[cfg(any(feature = "host-io", test))]
pub(crate) fn handed_mark() -> usize {
    STATE.with(|c| c.borrow().handed.len())
}

/// Forget what the task body that started at `mark` handed to other threads: the
/// foreign marks go (they only guarded against adoption while the body ran, and nothing
/// is freed before the last unpin, which comes after this).
#[cfg(any(feature = "host-io", test))]
pub(crate) fn release_handed(mark: usize) {
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        let st = &mut *st;
        let from = mark.min(st.handed.len());
        for h in st.handed.drain(from..) {
            if st.owner.get(&h) == Some(&FOREIGN_OWNER) {
                st.owner.remove(&h);
            }
        }
    });
}

/// A container this thread does not own now references `root`: nothing reachable
/// from it may be freed by a frame of this thread. Every allocation a frame here owns
/// is marked [`FOREIGN_OWNER`] (leaked, never freed by a frame); unowned ones are left
/// alone, and the walk stops at ones already foreign.
///
/// Walks the whole graph, not one frame's part of it: a literal stored from an
/// iteration can hold a value an older frame owns, and that frame ending would free
/// it under the container just the same.
fn pin_graph_foreign(st: &mut ScopeState, root: i64) {
    let epoch = next_epoch();
    let mut queue = VecDeque::new();
    if mark_epoch(root, epoch) {
        queue.push_back(root);
    }
    while let Some(h) = queue.pop_front() {
        match st.owner.get(&h).copied() {
            Some(FOREIGN_OWNER) => continue,
            Some(_) => rehome(st, h, FOREIGN_OWNER),
            None => {}
        }
        for child in managed_children(h) {
            if mark_epoch(child, epoch) {
                queue.push_back(child);
            }
        }
    }
}

/// Move `root` and everything reachable from it that is unowned or owned by a
/// frame newer than `c_idx` into frame `c_idx`. Stops at allocations owned by
/// `c_idx` or an older frame, and at foreign ones.
fn claim_for_container(st: &mut ScopeState, root: i64, c_idx: usize) {
    let epoch = next_epoch();
    let mut queue = VecDeque::new();
    if mark_epoch(root, epoch) {
        queue.push_back(root);
    }
    while let Some(h) = queue.pop_front() {
        match st.owner.get(&h).copied() {
            Some(FOREIGN_OWNER) => continue,
            Some(idx) if idx <= c_idx => continue, // as long-lived as the container
            Some(_) => rehome(st, h, c_idx),
            None => {
                clear_tombstone(st, h); // stale tombstone from an earlier life of the address
                st.stack[c_idx].owned.insert(h);
                st.owner.insert(h, c_idx);
            }
        }
        for child in child_candidates(h) {
            if pending_free(st, child) || !mark_epoch_if_handle(st, child, epoch) {
                continue;
            }
            queue.push_back(child);
        }
    }
}

/// `child` is a live handle not yet visited in this walk: mark it and say so.
fn mark_epoch_if_handle(st: &ScopeState, child: i64, epoch: u32) -> bool {
    // Owned children are live by construction; only unowned ones need the live set.
    (st.owner.contains_key(&child) || is_managed_handle(child)) && mark_epoch(child, epoch)
}

/// A value some task holds: how many tasks, and whether its owner already let go.
#[derive(Default)]
struct Pin {
    count: u32,
    /// The owning frame released it while pinned; the last unpin frees it.
    orphan: bool,
    /// Handles pinned because they were stored into this one after a task took it
    /// ([`pin_late`]); each holds one pin that goes when this value's last pin does.
    attached: Vec<i64>,
    /// The thread whose frames own this handle (the spawner, when it pinned it): where
    /// a worker's stores into it are handed ([`HandOff`]). `None` when no frame of the
    /// pinning thread owned it, so a worker keeps leaking what it stores there.
    owner: Option<ThreadId>,
}

/// A value a worker stored into a container another thread owns, waiting for that
/// thread to adopt it into the container's frame (docs/adr/0019).
struct HandOff {
    container: i64,
    value: i64,
    /// `value` and everything reachable from it, all pinned on `container`'s entry.
    graph: Vec<i64>,
}

/// Every pin, and the hand-offs between threads.
///
/// One lock for both, so that "this container is an orphan" and "this hand-off is
/// pending" can never be observed out of step: a hand-off into an orphaned container
/// has no frame left to adopt it, and one pending when the container becomes an orphan
/// is converted in the same critical section.
#[derive(Default)]
struct PinTable {
    pins: HashMap<i64, Pin, HandleBuild>,
    /// Hand-offs per owning thread, drained by that thread at `scope_exit`.
    mail: HashMap<ThreadId, Vec<HandOff>>,
    /// One flag per thread that owns pinned containers: set while `mail` has an entry
    /// for it, so `scope_exit` pays one thread-local load and never takes this lock.
    flags: HashMap<ThreadId, Arc<AtomicBool>>,
}

impl Deref for PinTable {
    type Target = HashMap<i64, Pin, HandleBuild>;
    fn deref(&self) -> &Self::Target {
        &self.pins
    }
}

impl DerefMut for PinTable {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.pins
    }
}

thread_local! {
    /// This thread's "hand-offs are waiting" flag (shared with [`PinTable::flags`]).
    static MY_MAIL: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
}

/// Handles pinned for the lifetime of the tasks they were passed to.
///
/// Global, not per thread: the pin is taken on the spawner's thread and dropped on
/// the worker's. Lock order: this table first, then the handle registry. Never take
/// it while holding a borrow of `STATE` that something below could re-enter, except
/// from [`physical_free`] and [`drain_handoffs`], which already run under one.
static PINNED: LazyLock<Mutex<PinTable>> = LazyLock::new(|| Mutex::new(PinTable::default()));

/// Number of pinned handles: lets the common release path skip the table.
static PINNED_ANY: AtomicUsize = AtomicUsize::new(0);

fn pinned() -> std::sync::MutexGuard<'static, PinTable> {
    PINNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Mark `handle` orphaned if a task holds it; true means "do not free now".
///
/// Hand-offs still waiting for `handle` have no frame left to adopt them once it is
/// an orphan, so what they carry becomes orphan too: freed with the container, by
/// the last unpin.
fn pinned_orphan(handle: i64) -> bool {
    if PINNED_ANY.load(Ordering::Acquire) == 0 {
        return false;
    }
    let mut table = pinned();
    let Some(pin) = table.get_mut(&handle) else {
        return false;
    };
    pin.orphan = true;
    if let Some(thread) = pin.owner {
        let waiting = match table.mail.get_mut(&thread) {
            Some(list) => {
                let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(list)
                    .into_iter()
                    .partition(|h| h.container == handle);
                *list = rest;
                mine
            }
            None => Vec::new(),
        };
        for hand in waiting {
            for node in hand.graph {
                if let Some(pin) = table.get_mut(&node) {
                    pin.orphan = true;
                }
            }
        }
    }
    true
}

/// This thread's hand-offs, adopted into the frames that own their containers.
///
/// Runs first in `scope_exit`, before the exiting frame frees anything, so what a
/// worker stored into one of its containers is released with it. A container this
/// thread no longer owns leaves its hand-offs where they are (leaked, as before).
fn drain_handoffs(st: &mut ScopeState) {
    let me = std::thread::current().id();
    let waiting = {
        let mut table = pinned();
        MY_MAIL.with(|flag| flag.store(false, Ordering::SeqCst));
        table.mail.remove(&me)
    };
    for hand in waiting.into_iter().flatten() {
        let Some(&c_idx) = st.owner.get(&hand.container) else {
            continue;
        };
        if c_idx == FOREIGN_OWNER || c_idx >= st.stack.len() || !crate::is_live_heap(hand.value) {
            continue;
        }
        claim_for_container(st, hand.value, c_idx);
    }
}

/// The handles among `handles` that a frame of this thread owns.
#[cfg(any(feature = "host-io", test))]
fn owned_by_this_thread(handles: &[i64]) -> HandleSet {
    STATE.with(|c| match c.try_borrow() {
        Ok(st) => handles
            .iter()
            .copied()
            .filter(|h| matches!(st.owner.get(h), Some(&idx) if idx != FOREIGN_OWNER))
            .collect(),
        Err(_) => HandleSet::default(),
    })
}

/// Keep `args` and everything reachable from them alive until the task that
/// received them has finished; returns the pinned handles for [`unpin_task`].
///
/// Tasks share their captures by reference and outlive the call that spawned them
/// (`http.serve` spawns a task per connection and moves on), so the spawner's frame
/// ending must not free what the task still reads. The whole reachable graph is
/// pinned, including values older frames own: any of those frames can end first.
/// A value stored into a pinned container *after* the spawn is pinned by the store
/// barrier ([`pin_late`]).
/// The walk uses its own visited set (no header writes) because it runs on the
/// spawner's thread over values another thread may be walking.
#[cfg(any(feature = "host-io", test))]
pub(crate) fn pin_for_task(args: &[i64]) -> Vec<i64> {
    let mut seen: HandleSet = HandleSet::default();
    let mut queue = VecDeque::new();
    for &a in args {
        if crate::is_live_heap(a) && seen.insert(a) {
            queue.push_back(a);
        }
    }
    let mut order = Vec::new();
    while let Some(h) = queue.pop_front() {
        order.push(h);
        for child in child_candidates(h) {
            if crate::is_live_heap(child) && seen.insert(child) {
                queue.push_back(child);
            }
        }
    }
    if !order.is_empty() {
        let me = std::thread::current().id();
        let mine = owned_by_this_thread(&order);
        let mut table = pinned();
        if !mine.is_empty() {
            table
                .flags
                .entry(me)
                .or_insert_with(|| MY_MAIL.with(Arc::clone));
        }
        for &h in &order {
            let fresh = !table.contains_key(&h);
            let pin = table.entry(h).or_default();
            pin.count += 1;
            if pin.owner.is_none() && mine.contains(&h) {
                pin.owner = Some(me);
            }
            if fresh {
                PINNED_ANY.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
    order
}

/// Drop the pins taken by [`pin_for_task`]; a value whose owner already let go of it
/// is freed by the last pin to go. Values stored into a pinned one late
/// ([`pin_late`]) go with it.
#[cfg(any(feature = "host-io", test))]
pub(crate) fn unpin_task(pins: &[i64]) {
    unpin(pins, &HandleSet::default());
}

/// Hold what a finished task's result reaches until the task is joined.
///
/// A body may return a value it captured (`() [s] { ^ s }`). The last unpin frees
/// a capture whose owning frame already let go, so the joiner would read freed
/// memory. Every pinned handle reachable from `result` gains one pin here, taken
/// before the body's own pins go; [`release_result`] drops them at the join.
#[cfg(any(feature = "host-io", test))]
pub(crate) fn hold_result(result: i64) -> Vec<i64> {
    if PINNED_ANY.load(Ordering::Acquire) == 0 || !crate::is_live_heap(result) {
        return Vec::new();
    }
    let mut seen: HandleSet = HandleSet::default();
    seen.insert(result);
    let mut queue = VecDeque::from([result]);
    let mut order = Vec::new();
    while let Some(h) = queue.pop_front() {
        order.push(h);
        for child in child_candidates(h) {
            if crate::is_live_heap(child) && seen.insert(child) {
                queue.push_back(child);
            }
        }
    }
    let mut table = pinned();
    order
        .into_iter()
        .filter(|h| table.get_mut(h).map(|pin| pin.count += 1).is_some())
        .collect()
}

/// Drop the pins [`hold_result`] took, at the join. A held value whose owner
/// already let go is no longer an orphan: the joiner has it now, unowned like any
/// value a task returns, so neither this unpin nor a later one by another task
/// that captured it frees it. Values stored into it late go as in [`unpin_task`].
#[cfg(any(feature = "host-io", test))]
pub(crate) fn release_result(held: &[i64]) {
    unpin(held, &held.iter().copied().collect());
}

/// Drop one pin per handle in `pins`; an orphan whose last pin goes is freed,
/// unless it is in `keep`.
#[cfg(any(feature = "host-io", test))]
fn unpin(pins: &[i64], keep: &HandleSet) {
    let mut to_free = Vec::new();
    {
        let mut table = pinned();
        let mut work: Vec<i64> = pins.to_vec();
        while let Some(h) = work.pop() {
            let Some(pin) = table.get_mut(&h) else {
                continue;
            };
            if keep.contains(&h) {
                // The joiner has it now: another task's last unpin must not free it.
                pin.orphan = false;
            }
            pin.count -= 1;
            if pin.count == 0 {
                let Some(gone) = table.remove(&h) else {
                    continue;
                };
                PINNED_ANY.fetch_sub(1, Ordering::AcqRel);
                work.extend(gone.attached);
                if gone.orphan && !keep.contains(&h) {
                    to_free.push(h);
                }
            }
        }
    }
    // Outside the table lock: freeing takes the handle registry lock.
    for h in to_free {
        free_now(h);
    }
}

/// What [`pin_late`] did with a store.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hold {
    /// No task holds the container: nothing was pinned.
    NotHeld,
    /// Pinned on the container's entry; the owner thread's own frames cover the rest.
    Held,
    /// A worker's store into a container another thread owns: pinned, and queued for
    /// that thread to adopt ([`HandOff`]).
    Queued,
    /// As `Queued`, but the container's owner already let go of it: what arrived is
    /// pinned as an orphan and freed with the container by the last unpin.
    Orphaned,
}

/// `value` was just stored into `container`: if a task holds `container`, hold
/// `value` and what it reaches for as long as the container is held.
///
/// The task reads the container after the spawn returns, so a value stored later
/// is reachable from the task without having been pinned at spawn time, and the
/// frame that owns it (or the one the store barrier moved it to) can end first.
/// The pins hang off the container's own [`Pin`], not off a task: the barrier does
/// not know which tasks hold the container, and the last of them to finish is the
/// one that lets go. A value overwritten or removed later stays held until then.
///
/// `handed` is `Some` when the container belongs to another thread (a worker storing
/// into a task capture): the allocations of the stored graph this thread owned or
/// nobody owned. Only those are handed to the owning thread when the pin recorded
/// one: queued for adoption into the container's frame, or, when that frame is
/// already gone, pinned as orphans. Allocations that were already foreign on this
/// thread belong to someone else's frames and are never queued or orphaned.
///
/// One check of [`PINNED_ANY`] when no task is running; otherwise one table lookup
/// per store, and a graph walk only into a pinned container. Lock order: the walk
/// (handle registry) happens before the table is taken, and the check and the
/// attach share one critical section, so a task that finishes in between leaves
/// nothing pinned.
fn pin_late(container: i64, value: i64, handed: Option<&[i64]>) -> Hold {
    if PINNED_ANY.load(Ordering::Acquire) == 0 || (value as u64) < 4096 {
        return Hold::NotHeld;
    }
    if !pinned().contains_key(&container) {
        return Hold::NotHeld;
    }
    let mut seen: HandleSet = HandleSet::default();
    // The container is held already, and holding it from its own attachment would
    // make the pins keep each other alive.
    seen.insert(container);
    let mut queue = VecDeque::new();
    if crate::is_live_heap(value) && seen.insert(value) {
        queue.push_back(value);
    }
    let mut order = Vec::new();
    while let Some(h) = queue.pop_front() {
        order.push(h);
        for child in child_candidates(h) {
            if crate::is_live_heap(child) && seen.insert(child) {
                queue.push_back(child);
            }
        }
    }
    if order.is_empty() {
        return Hold::NotHeld;
    }
    let mut table = pinned();
    if !table.contains_key(&container) {
        return Hold::NotHeld; // the last task let go meanwhile: nothing to hold for
    }
    for &h in &order {
        let pin = table.entry(h).or_insert_with(|| {
            PINNED_ANY.fetch_add(1, Ordering::AcqRel);
            Pin::default()
        });
        pin.count += 1;
    }
    let (orphan, owner) = match table.get(&container) {
        Some(pin) => (pin.orphan, pin.owner),
        None => (false, None),
    };
    let mut hold = Hold::Held;
    if let Some(handed) = handed.filter(|h| !h.is_empty()) {
        if orphan {
            for node in handed {
                if let Some(pin) = table.get_mut(node) {
                    pin.orphan = true;
                }
            }
            hold = Hold::Orphaned;
        } else if let Some(thread) = owner.filter(|t| table.flags.contains_key(t)) {
            table.mail.entry(thread).or_default().push(HandOff {
                container,
                value,
                graph: handed.to_vec(),
            });
            if let Some(flag) = table.flags.get(&thread) {
                flag.store(true, Ordering::SeqCst);
            }
            hold = Hold::Queued;
        }
    }
    if let Some(pin) = table.get_mut(&container) {
        pin.attached.extend(order);
    }
    hold
}

/// Pin `args` and everything reachable from them that this thread does not own as
/// [`FOREIGN_OWNER`]; returns the pinned handles for [`unpin_foreign`].
///
/// A task body runs on a worker thread whose scope state knows nothing about the
/// spawner's values, so adoption would otherwise claim a captured value into the
/// worker's frame and free it at task exit while the spawner still uses it.
/// Values this thread already owns (a task run inline on the spawning thread) are
/// left alone.
#[cfg(any(feature = "host-io", test))]
pub(crate) fn pin_foreign_graphs(args: &[i64]) -> Vec<i64> {
    let mut pinned = Vec::new();
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        // A local visited set: this walk crosses the spawner's objects, so it must not
        // write their headers.
        let mut seen: HandleSet = HandleSet::default();
        let mut queue = VecDeque::new();
        for &a in args {
            if a != 0 && !st.owner.contains_key(&a) && is_managed_handle(a) && seen.insert(a) {
                st.owner.insert(a, FOREIGN_OWNER);
                pinned.push(a);
                queue.push_back(a);
            }
        }
        while let Some(h) = queue.pop_front() {
            for child in child_candidates(h) {
                if st.owner.contains_key(&child) || !is_managed_handle(child) || !seen.insert(child)
                {
                    continue;
                }
                st.owner.insert(child, FOREIGN_OWNER);
                pinned.push(child);
                queue.push_back(child);
            }
        }
    });
    pinned
}

/// Drop the pins taken by [`pin_foreign_graphs`] (only those still foreign).
#[cfg(any(feature = "host-io", test))]
pub(crate) fn unpin_foreign(pinned: &[i64]) {
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        for h in pinned {
            if st.owner.get(h) == Some(&FOREIGN_OWNER) {
                st.owner.remove(h);
            }
        }
    });
}

fn disown_one(st: &mut ScopeState, handle: i64) {
    if let Some(idx) = st.owner.remove(&handle) {
        if idx < st.stack.len() {
            st.stack[idx].owned.remove(&handle);
        }
    } else {
        for f in st.stack.iter_mut() {
            f.owned.remove(&handle);
        }
    }
}

/// Logical release of one value (immediate lightweight free when possible).
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_release(handle: i64) {
    if handle == 0 {
        return;
    }
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        logical_release(&mut st, handle, /*defer_heavy*/ false);
    });
}

/// Enqueue physical destruction (batch drain later).
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_enqueue_release(handle: i64) {
    if handle == 0 {
        return;
    }
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        logical_release(&mut st, handle, /*defer_heavy*/ true);
    });
}

/// Exit scope `id` (must be the current top). Releases every still-owned value.
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_exit(id: i64) {
    let id = id as u32;
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        // Before the frame frees anything: what a worker stored into one of its
        // containers is adopted now and released with it.
        if MY_MAIL.with(|flag| flag.load(Ordering::Relaxed)) {
            drain_handoffs(&mut st);
        }
        let Some(frame) = st.stack.pop() else {
            eprintln!("echo: scope_exit with empty stack");
            std::process::exit(1);
        };
        if frame.id != id {
            eprintln!(
                "echo: scope_exit id mismatch: expected {}, got {id}",
                frame.id
            );
            std::process::exit(1);
        }
        // The frame is already popped, so its set can be drained in place (no copy).
        for h in frame.owned {
            if !st.temps.is_empty() {
                st.temps.remove(&h);
            }
            logical_release(&mut st, h, /*defer_heavy*/ false);
        }
    });
}

/// Drain deferred physical frees (call from event-loop idle points).
#[unsafe(no_mangle)]
pub extern "C" fn echo_runtime_scope_drain_deferred() {
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        let batch = std::mem::take(&mut st.deferred);
        for h in batch {
            physical_free(h);
            // Freed: the tombstone's job (marking a pending free) is over.
            st.dead.remove(&h);
        }
    });
}

fn logical_release(st: &mut ScopeState, handle: i64, defer_heavy: bool) {
    if handle == 0 {
        return;
    }
    // Already logically released and waiting for its deferred free: ignore (alias-safe).
    // `dead` holds only such handles (see below), so on the immediate-free path it is almost
    // always empty and this costs one length check.
    if !st.dead.is_empty() && st.dead.contains(&handle) {
        return;
    }
    // Leave the owner's frame only (the owner map says which one). A handle with no owner is
    // scrubbed from every open frame: `disown_one` keeps that defensive fallback.
    disown_one(st, handle);
    // Slice-2: immediate physical free on scope exit / release. Enqueue only when
    // callers request batching (`enqueue_release` / defer_heavy). Promote/exit
    // coverage is precise enough that process-lived deferral is no longer the
    // steady state for values whose ownership ended.
    if defer_heavy {
        // The tombstone exists to tell a deferred free that is still pending from a recycled
        // address. An immediate free needs none (the memory is gone before anything can
        // reuse it), and the tombstone hash operations were a fixed cost on every release.
        st.dead.insert(handle);
        st.deferred.push(handle);
    } else {
        physical_free(handle);
    }
}

fn is_managed_handle(handle: i64) -> bool {
    // Prefer the live-set: never probe wild integers (ui64 digests, etc.) as
    // pointers — that segfaults in header_at.
    if crate::is_live_heap(handle) {
        return true;
    }
    false
}

/// Physical free of a logically released handle, unless a task still holds it.
///
/// Every free funnels through here. A handle pinned by a running task (see
/// [`pin_for_task`]) is not freed: it is marked orphaned, and the last
/// [`unpin_task`] frees it.
fn physical_free(handle: i64) {
    if pinned_orphan(handle) {
        return;
    }
    free_now(handle);
}

/// Physical free by kind. Safe only after logical release.
/// Test-only log of physical frees. A freed address is recycled by whatever another
/// test allocates next, so `is_live_heap` cannot say "this was freed" reliably while
/// tests run in parallel; "freed after sequence number N" can.
#[cfg(test)]
mod free_log {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{LazyLock, Mutex};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    static FREES: LazyLock<Mutex<HashMap<i64, u64>>> = LazyLock::new(Default::default);

    pub(super) fn record(handle: i64) {
        let n = SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        FREES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(handle, n);
    }

    /// Take right after allocating the handle you will ask about.
    pub(super) fn seq() -> u64 {
        SEQ.load(Ordering::SeqCst)
    }

    pub(super) fn freed_since(handle: i64, born: u64) -> bool {
        FREES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&handle)
            .is_some_and(|&n| n > born)
    }
}

fn free_now(handle: i64) {
    if handle == 0 {
        return;
    }
    if !crate::is_live_heap(handle) {
        return;
    }
    let Some(h) = (unsafe { header_at(handle) }) else {
        crate::note_heap_free(handle);
        return;
    };
    let kind = unsafe { (*h).kind };
    // Reconstruct Box and drop.
    match kind {
        KIND_LIST => {
            let _ = unsafe { Box::from_raw(handle as *mut crate::EchoList) };
        }
        KIND_STRING => {
            let _ = unsafe { Box::from_raw(handle as *mut crate::EchoString) };
        }
        KIND_STRUCT => {
            let _ = unsafe { Box::from_raw(handle as *mut crate::EchoStruct) };
        }
        KIND_FLOAT => {
            let _ = unsafe { Box::from_raw(handle as *mut crate::EchoFloat) };
        }
        KIND_BYTES => {
            let _ = unsafe { Box::from_raw(handle as *mut crate::EchoBytes) };
        }
        KIND_LOCATOR => {
            let _ = unsafe { Box::from_raw(handle as *mut crate::EchoLocator) };
        }
        KIND_RANGE => {
            let _ = unsafe { Box::from_raw(handle as *mut crate::EchoRange) };
        }
        KIND_FN => {
            let _ = unsafe { Box::from_raw(handle as *mut crate::EchoFn) };
        }
        // TLS listener / stream (kinds defined in `tls` module).
        #[cfg(feature = "host-io")]
        20 | 21 => unsafe {
            crate::tls::free_tls_object(handle as *mut u8, kind);
        },
        #[cfg(feature = "host-io")]
        crate::net::KIND_TCP_LISTENER
        | crate::net::KIND_TCP_STREAM
        | crate::net::KIND_UDP_SOCKET => {
            crate::net::free_net_object(handle, kind);
        }
        #[cfg(feature = "host-io")]
        crate::task::KIND_TASK => {
            crate::task::free_task_object(handle);
        }
        #[cfg(feature = "host-io")]
        crate::fs::KIND_FS_FILE => {
            crate::fs::free_file_object(handle);
        }
        _ => {
            return;
        }
    }
    crate::note_heap_free(handle);
    #[cfg(test)]
    free_log::record(handle);
    let _ = HEAP_MAGIC; // keep magic used
}

/// Test helper: number of open scopes.
#[cfg(test)]
pub fn test_open_scope_count() -> usize {
    STATE.with(|c| c.borrow().stack.len())
}

/// Test helper: whether handle is owned.
#[cfg(test)]
pub fn test_is_owned(handle: i64) -> bool {
    STATE.with(|c| c.borrow().owner.contains_key(&handle))
}

/// Test helper: some frame of this thread owns `handle` (not merely marked foreign).
#[cfg(test)]
pub fn test_is_frame_owned(handle: i64) -> bool {
    STATE.with(|c| matches!(c.borrow().owner.get(&handle), Some(&idx) if idx != FOREIGN_OWNER))
}

/// Test helper: compile-time scope id of the frame that owns `handle`, if any.
#[cfg(test)]
pub fn test_owner_scope_id(handle: i64) -> Option<u32> {
    STATE.with(|c| {
        let st = c.borrow();
        st.owner
            .get(&handle)
            .and_then(|&idx| st.stack.get(idx).map(|f| f.id))
    })
}

/// Test helper: clear all scope state (tests only).
#[cfg(test)]
pub fn test_reset() {
    {
        let mut table = pinned();
        table.mail.remove(&std::thread::current().id());
        MY_MAIL.with(|flag| flag.store(false, Ordering::SeqCst));
    }
    STATE.with(|c| {
        let mut st = c.borrow_mut();
        // Free remaining without process exit.
        let owned: Vec<i64> = st.owner.keys().copied().collect();
        for h in owned {
            if st.dead.insert(h) {
                physical_free(h);
            }
        }
        st.stack.clear();
        st.owner.clear();
        st.dead.clear();
        st.temps.clear();
        let def = std::mem::take(&mut st.deferred);
        for h in def {
            physical_free(h);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::echo_runtime_list_new;

    #[test]
    fn enter_register_exit_releases() {
        test_reset();
        echo_runtime_scope_enter(1);
        let h = echo_runtime_list_new();
        echo_runtime_scope_register(h);
        assert!(test_is_owned(h));
        echo_runtime_scope_exit(1);
        assert!(!test_is_owned(h));
        assert_eq!(test_open_scope_count(), 0);
        test_reset();
    }

    #[test]
    fn promote_moves_owner() {
        test_reset();
        echo_runtime_scope_enter(1); // outer
        echo_runtime_scope_enter(2); // inner
        let h = echo_runtime_list_new();
        echo_runtime_scope_register(h);
        echo_runtime_scope_promote(h, 1);
        echo_runtime_scope_exit(2); // must not free h
        assert!(test_is_owned(h));
        echo_runtime_scope_exit(1);
        assert!(!test_is_owned(h));
        test_reset();
    }

    #[test]
    fn reentrant_root_scope_ids() {
        test_reset();
        echo_runtime_scope_enter(0);
        let outer = echo_runtime_list_new();
        echo_runtime_scope_register(outer);
        echo_runtime_scope_enter(0); // nested call frame, same compile-time id
        let inner = echo_runtime_list_new();
        echo_runtime_scope_register(inner);
        echo_runtime_scope_exit(0); // frees inner only
        assert!(!test_is_owned(inner));
        assert!(test_is_owned(outer));
        echo_runtime_scope_exit(0);
        assert!(!test_is_owned(outer));
        test_reset();
    }

    #[test]
    fn double_release_is_idempotent() {
        test_reset();
        echo_runtime_scope_enter(1);
        let h = echo_runtime_list_new();
        echo_runtime_scope_register(h);
        echo_runtime_scope_release(h);
        echo_runtime_scope_release(h); // no crash
        echo_runtime_scope_exit(1);
        test_reset();
    }

    #[test]
    fn disown_graph_keeps_nested_child_live_across_exit() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(1);
        let child = echo_runtime_list_new();
        echo_runtime_scope_register(child);
        let holder = echo_runtime_list_new();
        unsafe {
            echo_runtime_list_push(holder, child);
        }
        echo_runtime_scope_register(holder);
        // Return nest: disown holder must also drop ownership of child.
        echo_runtime_scope_disown(holder);
        assert!(!test_is_owned(holder));
        assert!(
            !test_is_owned(child),
            "child must leave ownership with graph disown"
        );
        echo_runtime_scope_exit(1);
        // Handles must still be readable (not physically freed).
        assert_eq!(unsafe { crate::echo_runtime_list_len(holder) }, 1);
        assert_eq!(unsafe { crate::echo_runtime_list_get(holder, 0) }, child);
        assert_eq!(unsafe { crate::echo_runtime_list_len(child) }, 0);
        // Manual free for test cleanup (not scope-owned).
        physical_free(child);
        physical_free(holder);
        test_reset();
    }

    // Function bodies (and top-level code) all use scope id 0 (`ROOT_SCOPE`), so a
    // call is `enter(0)` nested inside the caller's own `enter(0)`.

    /// `^ .` inside a method returns a receiver the **caller** owns. The callee
    /// never owned it, so returning it must not strip the caller's ownership of the
    /// receiver graph; otherwise the caller's scope exit never frees it (leak).
    #[test]
    fn return_of_caller_owned_graph_keeps_caller_ownership() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0); // caller frame
        let child = echo_runtime_list_new();
        echo_runtime_scope_register(child);
        let holder = echo_runtime_list_new();
        unsafe {
            echo_runtime_list_push(holder, child);
        }
        echo_runtime_scope_register(holder);

        echo_runtime_scope_enter(0); // callee frame (the method body)
        echo_runtime_scope_disown(holder); // `^ .`
        echo_runtime_scope_exit(0);

        assert!(
            test_is_owned(holder),
            "returning the receiver must not strip the caller's ownership"
        );
        assert!(
            test_is_owned(child),
            "returning the receiver must not strip ownership of its children"
        );
        assert!(crate::is_live_heap(holder) && crate::is_live_heap(child));

        echo_runtime_scope_exit(0);
        assert!(
            !crate::is_live_heap(holder) && !crate::is_live_heap(child),
            "caller scope exit must free the receiver graph (no leak)"
        );
        test_reset();
    }

    /// Store barrier: the callee allocates `child` (owned by the callee frame) and
    /// pushes it into `holder`, which the caller owns (e.g. `hash_table.put`
    /// pushing a fresh entry into a bucket of the receiver). The callee frame exit
    /// must not free `child` while `holder` still points at it.
    #[test]
    fn store_into_caller_owned_container_rehomes_value_to_container_owner() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0); // caller frame
        let holder = echo_runtime_list_new();
        echo_runtime_scope_register(holder);

        echo_runtime_scope_enter(0); // callee frame
        let child = echo_runtime_list_new();
        echo_runtime_scope_register(child);
        unsafe {
            echo_runtime_list_push(holder, child);
        }
        echo_runtime_scope_disown(holder); // `^ .`
        echo_runtime_scope_exit(0);

        assert!(
            crate::is_live_heap(child),
            "callee exit must not free a value stored into a caller-owned container"
        );
        assert!(
            test_is_owned(child),
            "child must now be owned by the caller"
        );
        assert_eq!(unsafe { crate::echo_runtime_list_get(holder, 0) }, child);

        echo_runtime_scope_exit(0);
        assert!(
            !crate::is_live_heap(holder) && !crate::is_live_heap(child),
            "caller scope exit must free both"
        );
        test_reset();
    }

    /// Fresh return (`make()` building a graph): the whole callee-owned graph moves
    /// to the caller's frame and is freed with it, not left unowned forever.
    #[test]
    fn return_of_fresh_graph_transfers_whole_graph_to_caller() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0); // caller frame

        echo_runtime_scope_enter(0); // callee frame
        let child = echo_runtime_list_new();
        echo_runtime_scope_register(child);
        let holder = echo_runtime_list_new();
        echo_runtime_scope_register(holder);
        unsafe {
            echo_runtime_list_push(holder, child);
        }
        echo_runtime_scope_disown(holder); // `^ holder`
        echo_runtime_scope_exit(0);

        assert!(crate::is_live_heap(holder) && crate::is_live_heap(child));
        assert!(test_is_owned(holder), "holder must be owned by the caller");
        assert!(test_is_owned(child), "child must be owned by the caller");

        echo_runtime_scope_exit(0);
        assert!(
            !crate::is_live_heap(holder) && !crate::is_live_heap(child),
            "caller scope exit must free the returned graph (no leak)"
        );
        test_reset();
    }

    /// Registering a root also owns its unowned descendants (nested literals such
    /// as `bag { items: [] }` allocate the inner list inline, and only the outer
    /// value is registered). Otherwise the inner container has no owner and the
    /// store barrier cannot protect what is stored into it.
    #[test]
    fn register_adopts_unowned_descendants_into_the_roots_frame() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let inner = echo_runtime_list_new(); // inline nested allocation: never registered
        let outer = echo_runtime_list_new();
        unsafe {
            echo_runtime_list_push(outer, inner);
        }
        echo_runtime_scope_register(outer);
        assert!(test_is_owned(outer));
        assert!(
            test_is_owned(inner),
            "unowned child must be adopted with its root"
        );
        echo_runtime_scope_exit(0);
        assert!(
            !crate::is_live_heap(outer) && !crate::is_live_heap(inner),
            "both freed with the frame"
        );
        test_reset();
    }

    /// Adoption stops at allocations another frame already owns.
    #[test]
    fn register_does_not_adopt_children_owned_by_another_frame() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0); // older frame
        let shared = echo_runtime_list_new();
        echo_runtime_scope_register(shared);
        echo_runtime_scope_enter(1); // newer frame
        let holder = echo_runtime_list_new();
        unsafe {
            echo_runtime_list_push(holder, shared);
        }
        echo_runtime_scope_register(holder);
        echo_runtime_scope_exit(1);
        assert!(
            crate::is_live_heap(shared) && test_is_owned(shared),
            "a child owned by an older frame must survive the newer frame's exit"
        );
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(shared));
        test_reset();
    }

    /// The failing real-world shape: a callee stores a local into a list that was
    /// built inline inside the caller's struct literal, then returns the receiver.
    #[test]
    fn callee_store_into_inline_nested_container_survives_return() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0); // caller
        let items = echo_runtime_list_new(); // `bag { items: [] }`: inline, unregistered
        let bag = echo_runtime_list_new();
        unsafe {
            echo_runtime_list_push(bag, items);
        }
        echo_runtime_scope_register(bag);

        echo_runtime_scope_enter(0); // callee: `$ v = [..]; ~ xs[] = v; ^ .`
        let v = echo_runtime_list_new();
        echo_runtime_scope_register(v);
        unsafe {
            echo_runtime_list_push(items, v);
        }
        echo_runtime_scope_disown(bag);
        echo_runtime_scope_exit(0);

        assert!(
            crate::is_live_heap(v),
            "value stored into the receiver graph must outlive the callee frame"
        );
        echo_runtime_scope_exit(0);
        assert!(
            !crate::is_live_heap(v) && !crate::is_live_heap(items) && !crate::is_live_heap(bag)
        );
        test_reset();
    }

    /// A task body runs on a worker whose scope state does not know the spawner's
    /// values. Values captured by the task are pinned as foreign for the run: the
    /// worker's frames must neither adopt nor free them.
    #[test]
    fn pinned_foreign_values_are_not_adopted_or_freed_by_the_worker_frame() {
        use crate::echo_runtime_list_push;
        test_reset();
        let captured = echo_runtime_list_new(); // owned by the spawner thread, unknown here
        let pinned = pin_foreign_graphs(&[captured]);
        assert_eq!(pinned, vec![captured]);

        echo_runtime_scope_enter(0); // worker task frame
        let wrap = echo_runtime_list_new();
        unsafe {
            echo_runtime_list_push(wrap, captured); // `$ wrap = [g]`
        }
        echo_runtime_scope_register(wrap); // adoption must skip `captured`
        echo_runtime_scope_exit(0);

        assert!(
            !crate::is_live_heap(wrap),
            "the worker's own value is freed"
        );
        assert!(
            crate::is_live_heap(captured),
            "the spawner's captured value must survive the worker frame"
        );
        unpin_foreign(&pinned);
        assert!(!test_is_owned(captured));
        physical_free(captured);
        test_reset();
    }

    /// A worker local stored into a captured (foreign) container outlives the
    /// worker frame, so it must not be freed with it.
    #[test]
    fn local_stored_into_foreign_container_is_not_freed_with_the_worker_frame() {
        use crate::echo_runtime_list_push;
        test_reset();
        let shared = echo_runtime_list_new();
        let pinned = pin_foreign_graphs(&[shared]);

        echo_runtime_scope_enter(0);
        let local = echo_runtime_list_new();
        echo_runtime_scope_register(local);
        unsafe {
            echo_runtime_list_push(shared, local);
        }
        echo_runtime_scope_exit(0);

        assert!(
            crate::is_live_heap(local),
            "a value stored into a foreign container must outlive the worker frame"
        );
        unpin_foreign(&pinned);
        physical_free(local);
        physical_free(shared);
        test_reset();
    }

    /// Promote extends a value's lifetime *outward*. A callee wrapping its
    /// parameter (`$ wrap = [g]`) promotes `g` to scope id 0, which is also the
    /// caller's id; the runtime resolves it to the callee's own frame, and moving
    /// `g` there would free the caller's value at the callee's exit.
    #[test]
    fn promote_never_moves_ownership_inward() {
        test_reset();
        echo_runtime_scope_enter(0); // caller frame
        let g = echo_runtime_list_new();
        echo_runtime_scope_register(g);

        echo_runtime_scope_enter(0); // callee frame (same compile-time id)
        echo_runtime_scope_promote(g, 0); // resolves to the callee's frame
        echo_runtime_scope_exit(0);

        assert!(
            crate::is_live_heap(g) && test_is_owned(g),
            "a value owned by the caller must stay owned by the caller"
        );
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(g));
        test_reset();
    }

    /// Promoting a foreign (pinned, other-thread) value must not claim it.
    #[test]
    fn promote_never_claims_a_foreign_value() {
        test_reset();
        let g = echo_runtime_list_new();
        let pinned = pin_foreign_graphs(&[g]);
        echo_runtime_scope_enter(0);
        echo_runtime_scope_promote(g, 0);
        echo_runtime_scope_exit(0);
        assert!(
            crate::is_live_heap(g),
            "the worker frame must not free the spawner's value"
        );
        unpin_foreign(&pinned);
        physical_free(g);
        test_reset();
    }

    /// `~ chain[] = entry { key: key, ... }`: the stored struct is an inline literal
    /// nobody owns, and its `key` was created by a shorter-lived frame (a loop
    /// iteration). An unowned value must not hide what it references: storing it
    /// into an owned container claims the whole stored graph for the container.
    #[test]
    fn storing_an_unowned_value_claims_it_and_its_newer_children() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0); // container's frame
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);

        echo_runtime_scope_enter(1); // loop iteration frame
        let key = echo_runtime_list_new(); // stands in for `str.from_int(i)`
        echo_runtime_scope_register(key);
        let entry = echo_runtime_list_new(); // inline literal: never registered
        unsafe {
            echo_runtime_list_push(entry, key);
            echo_runtime_list_push(container, entry);
        }
        echo_runtime_scope_exit(1);

        assert!(
            crate::is_live_heap(key),
            "a child of a stored value must outlive the frame that created it"
        );
        assert!(crate::is_live_heap(entry));
        assert!(test_is_owned(entry) && test_is_owned(key));

        echo_runtime_scope_exit(0);
        assert!(
            !crate::is_live_heap(container)
                && !crate::is_live_heap(entry)
                && !crate::is_live_heap(key),
            "everything stored is freed with the container's frame"
        );
        test_reset();
    }

    /// Frames between the container's and the value's own frame are shorter-lived
    /// than the container too: everything newer than the container moves.
    #[test]
    fn storing_claims_children_owned_by_intermediate_frames() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        echo_runtime_scope_enter(1);
        let mid = echo_runtime_list_new();
        echo_runtime_scope_register(mid); // owned by frame 1
        echo_runtime_scope_enter(2);
        let value = echo_runtime_list_new();
        echo_runtime_scope_register(value); // owned by frame 2
        unsafe {
            echo_runtime_list_push(value, mid);
            echo_runtime_list_push(container, value);
        }
        echo_runtime_scope_exit(2);
        echo_runtime_scope_exit(1);
        assert!(crate::is_live_heap(value) && crate::is_live_heap(mid));
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(value) && !crate::is_live_heap(mid));
        test_reset();
    }

    /// Tombstones outlive the physical free, so a fresh allocation on a recycled
    /// address inherits a stale one. That must not stop the store barrier or
    /// adoption from claiming it (only an object really pending a deferred free
    /// is skipped).
    #[test]
    fn stale_tombstone_does_not_stop_claiming_a_recycled_address() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let value = echo_runtime_list_new(); // inline literal, unowned
        STATE.with(|c| {
            c.borrow_mut().dead.insert(value); // stale tombstone from an earlier life
        });
        unsafe {
            echo_runtime_list_push(container, value);
        }
        assert!(
            test_is_owned(value),
            "a recycled address must still be claimed"
        );
        echo_runtime_scope_exit(0);
        assert!(
            !crate::is_live_heap(value),
            "and freed with the container's frame"
        );
        test_reset();
    }

    #[test]
    fn stale_tombstone_does_not_stop_adoption_on_register() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let child = echo_runtime_list_new();
        let outer = echo_runtime_list_new();
        unsafe {
            echo_runtime_list_push(outer, child);
        }
        STATE.with(|c| {
            c.borrow_mut().dead.insert(child);
        });
        echo_runtime_scope_register(outer);
        assert!(test_is_owned(child), "recycled child must be adopted");
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(child));
        test_reset();
    }

    /// An object really waiting for a deferred free is still skipped.
    #[test]
    fn object_pending_deferred_free_is_not_claimed() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let doomed = echo_runtime_list_new();
        echo_runtime_scope_register(doomed);
        echo_runtime_scope_enqueue_release(doomed); // logically dead, free deferred
        unsafe {
            echo_runtime_list_push(container, doomed);
        }
        assert!(
            !test_is_owned(doomed),
            "pending-free object must not be re-owned"
        );
        echo_runtime_scope_drain_deferred();
        echo_runtime_scope_exit(0);
        test_reset();
    }

    /// A value handed to a task must stay alive until the task is done, however the
    /// spawner's frames end: the spawning iteration or function returns while the
    /// task still reads what it was given.
    #[test]
    fn task_pins_keep_values_alive_past_the_spawners_frame() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let child = echo_runtime_list_new();
        echo_runtime_scope_register(child);
        let arg = echo_runtime_list_new();
        echo_runtime_scope_register(arg);
        unsafe {
            echo_runtime_list_push(arg, child);
        }
        let pins = pin_for_task(&[arg]);
        assert_eq!(
            pins.len(),
            2,
            "the argument and everything reachable from it"
        );

        echo_runtime_scope_exit(0); // the spawner's frame ends first
        assert!(
            crate::is_live_heap(arg),
            "pinned argument freed with its frame"
        );
        assert!(
            crate::is_live_heap(child),
            "pinned child freed with its frame"
        );

        unpin_task(&pins); // the task finishes
        assert!(
            !crate::is_live_heap(arg) && !crate::is_live_heap(child),
            "orphaned values are freed by the last unpin"
        );
        test_reset();
    }

    /// A task that returns its capture (`() [s] { ^ s }`) after the spawner's frame
    /// let go of it: the result outlives the body's pins and is handed to the joiner.
    #[test]
    fn a_task_result_from_its_captures_survives_the_last_unpin() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let child = echo_runtime_list_new();
        echo_runtime_scope_register(child);
        let arg = echo_runtime_list_new();
        echo_runtime_scope_register(arg);
        unsafe {
            echo_runtime_list_push(arg, child);
        }
        let other = echo_runtime_list_new();
        echo_runtime_scope_register(other);
        let born = free_log::seq();
        let pins = pin_for_task(&[arg, other]);
        echo_runtime_scope_exit(0); // the spawner's frame ends: all three are orphans

        let held = hold_result(arg); // the body returned its first capture
        assert_eq!(held.len(), 2, "the result and what it reaches");
        unpin_task(&pins); // the body is done
        assert!(
            !free_log::freed_since(arg, born) && !free_log::freed_since(child, born),
            "the result was freed before the join"
        );
        assert!(
            free_log::freed_since(other, born),
            "a capture the result does not reach is still freed"
        );
        release_result(&held); // the join
        assert!(
            !free_log::freed_since(arg, born) && !free_log::freed_since(child, born),
            "the joiner's result was freed"
        );
        assert!(crate::is_live_heap(arg) && crate::is_live_heap(child));
        free_now(arg);
        free_now(child);
        test_reset();
    }

    /// `keep(xs, "--flag")` with `xs` a list no frame owns: the temporary list
    /// (and the literal it adopted) the caller registered is handed back to no
    /// owner by the store, not freed when the caller's frame exits.
    #[test]
    fn a_temporary_stored_into_an_unowned_container_is_disowned() {
        use crate::echo_runtime_list_push;
        test_reset();
        let xs = echo_runtime_list_new(); // never registered
        echo_runtime_scope_enter(0);
        let part = echo_runtime_list_new(); // a literal part, unowned
        let temp = echo_runtime_list_new();
        unsafe {
            echo_runtime_list_push(temp, part);
        }
        echo_runtime_scope_register_temp(temp); // adopts `part`, marked too
        assert!(test_is_owned(temp) && test_is_owned(part));
        let born = free_log::seq();
        unsafe {
            echo_runtime_list_push(xs, temp);
        }
        echo_runtime_scope_exit(0);
        for h in [temp, part] {
            assert!(
                !free_log::freed_since(h, born) && crate::is_live_heap(h),
                "a temporary was freed under an unowned container"
            );
        }
        free_now(part);
        free_now(temp);
        free_now(xs);
        test_reset();
    }

    /// A plainly registered value keeps its owner when stored into an unowned
    /// container (a literal under construction that is registered later), and a
    /// temporary stored into an owned container is claimed, not disowned.
    #[test]
    fn only_temporaries_are_disowned_and_only_by_unowned_containers() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let owned_list = echo_runtime_list_new();
        echo_runtime_scope_register(owned_list);
        echo_runtime_scope_enter(1);
        let bound = echo_runtime_list_new();
        echo_runtime_scope_register(bound);
        let holder = echo_runtime_list_new(); // never registered
        let temp = echo_runtime_list_new();
        echo_runtime_scope_register_temp(temp);
        unsafe {
            echo_runtime_list_push(holder, bound);
            echo_runtime_list_push(owned_list, temp);
        }
        assert!(test_is_owned(bound), "a bound value lost its owner");
        echo_runtime_scope_exit(1);
        assert!(
            !crate::is_live_heap(bound),
            "the bound value's frame frees it"
        );
        assert!(
            crate::is_live_heap(temp) && test_is_owned(temp),
            "the claimed temporary lives with the container"
        );
        // The claim moved it on: a later unowned store does not disown it.
        unsafe {
            echo_runtime_list_push(holder, temp);
        }
        assert!(test_is_owned(temp));
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(temp));
        free_now(holder);
        test_reset();
    }

    /// Two tasks captured `s`; the first returns it and is joined while the second
    /// still runs. The second's last unpin must not free what the joiner now holds.
    #[test]
    fn a_joined_result_is_not_freed_by_another_tasks_unpin() {
        test_reset();
        echo_runtime_scope_enter(0);
        let s = echo_runtime_list_new();
        echo_runtime_scope_register(s);
        let born = free_log::seq();
        let first = pin_for_task(&[s]);
        let second = pin_for_task(&[s]);
        echo_runtime_scope_exit(0); // `s` is an orphan, held by both tasks

        let held = hold_result(s); // the first task returns it
        unpin_task(&first);
        release_result(&held); // joined; the second task still runs
        unpin_task(&second); // the second task finishes
        assert!(
            !free_log::freed_since(s, born),
            "another task's unpin freed the joined result"
        );
        free_now(s);
        test_reset();
    }

    /// A value the spawner stores into a captured container *after* the spawn is held
    /// for as long as the container is: here it is owned by a newer frame that ends
    /// while the task still reads the container.
    #[test]
    fn late_store_of_a_block_local_value_into_a_pinned_container_is_pinned() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let pins = pin_for_task(&[container]);

        echo_runtime_scope_enter(1);
        let late = echo_runtime_list_new();
        echo_runtime_scope_register(late);
        unsafe {
            echo_runtime_list_push(container, late);
        }
        echo_runtime_scope_exit(1);
        echo_runtime_scope_exit(0); // the spawner ends; the task is still running
        assert!(crate::is_live_heap(container), "pinned container freed");
        assert!(
            crate::is_live_heap(late),
            "late-stored value freed under the task"
        );

        unpin_task(&pins);
        assert!(
            !crate::is_live_heap(container) && !crate::is_live_heap(late),
            "the last unpin frees the container and what was stored into it"
        );
        test_reset();
    }

    /// An inline literal nobody owns is adopted by the container's frame; that frame
    /// ending must not free it under the task.
    #[test]
    fn late_store_of_an_unowned_value_into_a_pinned_container_is_pinned() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let pins = pin_for_task(&[container]);
        let late = echo_runtime_list_new(); // never registered
        unsafe {
            echo_runtime_list_push(container, late);
        }
        echo_runtime_scope_exit(0);
        assert!(
            crate::is_live_heap(late),
            "late-stored literal freed under the task"
        );

        unpin_task(&pins);
        assert!(!crate::is_live_heap(container) && !crate::is_live_heap(late));
        test_reset();
    }

    /// The stored value's owner is an *older* frame than the container's: it can end
    /// first just the same, so it is held too.
    #[test]
    fn late_store_of_an_older_frames_value_into_a_pinned_container_is_pinned() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let old = echo_runtime_list_new();
        echo_runtime_scope_register(old);
        echo_runtime_scope_enter(1);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let pins = pin_for_task(&[container]);
        unsafe {
            echo_runtime_list_push(container, old);
        }
        echo_runtime_scope_exit(1);
        echo_runtime_scope_exit(0);
        assert!(
            crate::is_live_heap(old),
            "older frame's value freed under the task"
        );

        unpin_task(&pins);
        assert!(!crate::is_live_heap(container) && !crate::is_live_heap(old));
        test_reset();
    }

    /// What was stored late is released with the container's pin, not before, and a
    /// container two tasks hold keeps it until both are done.
    #[test]
    fn late_pins_follow_the_containers_pins() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let first = pin_for_task(&[container]);
        let second = pin_for_task(&[container]);
        let late = echo_runtime_list_new();
        unsafe {
            echo_runtime_list_push(container, late);
        }
        echo_runtime_scope_exit(0);
        unpin_task(&first);
        assert!(crate::is_live_heap(late), "still held by the second task");
        unpin_task(&second);
        assert!(!crate::is_live_heap(container) && !crate::is_live_heap(late));
        test_reset();
    }

    /// A value stored into a late-stored value is held by the same pin: the cascade
    /// releases attachments of attachments.
    #[test]
    fn late_store_into_a_late_stored_value_is_pinned() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let pins = pin_for_task(&[container]);
        echo_runtime_scope_enter(1);
        let late = echo_runtime_list_new();
        echo_runtime_scope_register(late);
        unsafe {
            echo_runtime_list_push(container, late);
        }
        let later = echo_runtime_list_new();
        echo_runtime_scope_register(later);
        unsafe {
            echo_runtime_list_push(late, later);
        }
        echo_runtime_scope_exit(1);
        echo_runtime_scope_exit(0);
        assert!(crate::is_live_heap(late), "late value freed under the task");
        assert!(
            crate::is_live_heap(later),
            "its own late value freed under the task"
        );

        unpin_task(&pins);
        assert!(
            !crate::is_live_heap(container)
                && !crate::is_live_heap(late)
                && !crate::is_live_heap(later),
            "the last unpin frees all three"
        );
        test_reset();
    }

    /// A value that points back at the container must not make two pins keep each
    /// other alive.
    #[test]
    fn late_store_of_a_value_that_points_back_does_not_leak() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let pins = pin_for_task(&[container]);
        let late = echo_runtime_list_new();
        echo_runtime_scope_register(late);
        unsafe {
            echo_runtime_list_push(late, container); // late -> container
            echo_runtime_list_push(container, late); // container -> late
        }
        echo_runtime_scope_exit(0);
        assert!(crate::is_live_heap(container) && crate::is_live_heap(late));

        unpin_task(&pins);
        assert!(
            !crate::is_live_heap(container) && !crate::is_live_heap(late),
            "a cycle through the container was kept alive after its last unpin"
        );
        test_reset();
    }

    /// The task finishes before the spawner's frame: the late value is freed once,
    /// by its owner, not by the unpin.
    #[test]
    fn late_store_then_unpin_before_the_frame_ends_frees_once() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let pins = pin_for_task(&[container]);
        let late = echo_runtime_list_new();
        echo_runtime_scope_register(late);
        unsafe {
            echo_runtime_list_push(container, late);
        }
        unpin_task(&pins); // the task is done
        assert!(
            crate::is_live_heap(container) && crate::is_live_heap(late),
            "the unpin freed what its frame still owns"
        );
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(container) && !crate::is_live_heap(late));
        test_reset();
    }

    /// What a task body does to a container it captured: store an inline literal
    /// that holds a value the body built in a loop iteration. `before_finish` runs
    /// on the worker after the store and before the task is done; `owned` reports
    /// whether the worker still owns what it handed over.
    fn worker_store(
        container: i64,
        pins: &[i64],
        before_finish: impl FnOnce() + Send,
    ) -> (i64, i64, bool, u64) {
        std::thread::scope(|s| {
            s.spawn(|| {
                let foreign = pin_foreign_graphs(&[container]);
                let mark = handed_mark();
                echo_runtime_scope_enter(0);
                echo_runtime_scope_enter(1);
                let key = crate::bytes_to_handle(vec![1, 2, 3]);
                echo_runtime_scope_register(key);
                // An inline literal (`rows[] = [key, tag]`) is never registered.
                let literal = echo_runtime_list_new();
                let born = free_log::seq();
                unsafe {
                    crate::echo_runtime_list_push(literal, key);
                    crate::echo_runtime_list_push(container, literal);
                }
                echo_runtime_scope_exit(1);
                echo_runtime_scope_exit(0);
                let owned = test_is_frame_owned(key) || test_is_frame_owned(literal);
                before_finish();
                unpin_foreign(&foreign);
                release_handed(mark);
                unpin_task(pins);
                (literal, key, owned, born)
            })
            .join()
            .expect("worker")
        })
    }

    /// A worker's store into a captured container: the stored literal and what it
    /// holds are still alive once the task is done, because the spawner's container
    /// still references them.
    #[test]
    fn worker_store_into_a_captured_container_survives_the_task() {
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let pins = pin_for_task(&[container]);
        let (literal, key, _, _) = worker_store(container, &pins, || {});
        assert!(crate::is_live_heap(literal), "stored literal freed");
        assert!(crate::is_live_heap(key), "value inside the literal freed");
        echo_runtime_scope_exit(0);
        test_reset();
    }

    /// The worker hands what it stored to the thread that owns the container: it no
    /// longer owns it, and the owner's frame frees it with the container (no leak).
    #[test]
    fn worker_store_is_adopted_by_the_container_owner() {
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let c_born = free_log::seq();
        let pins = pin_for_task(&[container]);
        let (literal, key, worker_owns, born) = worker_store(container, &pins, || {});
        assert!(!worker_owns, "the worker kept ownership of what it stored");
        assert!(crate::is_live_heap(literal) && crate::is_live_heap(key));
        echo_runtime_scope_exit(0); // the owner drains its inbox, then frees its frame
        assert!(
            free_log::freed_since(container, c_born),
            "container not freed"
        );
        assert!(free_log::freed_since(literal, born), "literal leaked");
        assert!(free_log::freed_since(key, born), "key leaked");
        test_reset();
    }

    /// The owner's frame ends while the worker still runs and has not stored yet:
    /// the container is an orphan, so what arrives is freed by the last unpin.
    #[test]
    fn worker_store_into_an_orphaned_container_is_freed_by_the_last_unpin() {
        use std::sync::mpsc;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let c_born = free_log::seq();
        let pins = pin_for_task(&[container]);
        let (go, wait) = mpsc::channel::<()>();
        let pins_ref: &[i64] = &pins;
        let (literal, key, _, born) = std::thread::scope(|s| {
            let worker = s.spawn(move || {
                wait.recv().expect("go");
                worker_store(container, pins_ref, || {})
            });
            echo_runtime_scope_exit(0); // the owner is gone; the task still holds the container
            assert!(crate::is_live_heap(container), "pinned container freed");
            go.send(()).expect("send");
            worker.join().expect("worker")
        });
        assert!(
            free_log::freed_since(container, c_born),
            "orphaned container not freed"
        );
        assert!(
            free_log::freed_since(literal, born),
            "late literal not freed"
        );
        assert!(free_log::freed_since(key, born), "late key not freed");
        test_reset();
    }

    /// After handing a value over, the worker's own later code must not adopt it back:
    /// `$ mine = [key]` registers a list whose descendants are adopted into the
    /// worker's frame, and that frame ending would free `key` under the spawner's list.
    #[test]
    fn handed_values_are_not_adopted_back_by_the_worker() {
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let c_born = free_log::seq();
        let pins = pin_for_task(&[container]);
        let (literal, key, born) = std::thread::scope(|s| {
            s.spawn(|| {
                let foreign = pin_foreign_graphs(&[container]);
                let mark = handed_mark();
                echo_runtime_scope_enter(0);
                echo_runtime_scope_enter(1);
                let key = crate::bytes_to_handle(vec![9, 9]);
                echo_runtime_scope_register(key);
                let literal = echo_runtime_list_new();
                let born = free_log::seq();
                unsafe {
                    crate::echo_runtime_list_push(literal, key);
                    crate::echo_runtime_list_push(container, literal);
                }
                // The body goes on using what it built.
                let mine = echo_runtime_list_new();
                unsafe { crate::echo_runtime_list_push(mine, literal) };
                echo_runtime_scope_register(mine);
                assert!(
                    !test_is_frame_owned(literal) && !test_is_frame_owned(key),
                    "a later register adopted a handed value back"
                );
                echo_runtime_scope_exit(1);
                echo_runtime_scope_exit(0);
                unpin_foreign(&foreign);
                release_handed(mark);
                unpin_task(&pins);
                (literal, key, born)
            })
            .join()
            .expect("worker")
        });
        assert!(
            !free_log::freed_since(literal, born) && !free_log::freed_since(key, born),
            "the worker's frames freed what the spawner's container still holds"
        );
        echo_runtime_scope_exit(0);
        assert!(free_log::freed_since(container, c_born));
        assert!(free_log::freed_since(literal, born), "literal leaked");
        assert!(free_log::freed_since(key, born), "key leaked");
        test_reset();
    }

    /// An orphaned container does not make the worker's stores of someone else's value
    /// orphans: `g` belongs to a frame that is still open and must outlive the task.
    #[test]
    fn storing_a_live_frames_value_into_an_orphaned_container_does_not_orphan_it() {
        test_reset();
        echo_runtime_scope_enter(0);
        let g = echo_runtime_list_new();
        echo_runtime_scope_register(g);
        let g_born = free_log::seq();
        echo_runtime_scope_enter(1);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let pins = pin_for_task(&[container, g]);
        echo_runtime_scope_exit(1); // the container's frame ends; the task still holds it
        std::thread::scope(|s| {
            s.spawn(|| {
                let foreign = pin_foreign_graphs(&[container, g]);
                let mark = handed_mark();
                echo_runtime_scope_enter(0);
                unsafe { crate::echo_runtime_list_push(container, g) };
                echo_runtime_scope_exit(0);
                unpin_foreign(&foreign);
                release_handed(mark);
                unpin_task(&pins);
            })
            .join()
            .expect("worker");
        });
        assert!(
            !free_log::freed_since(g, g_born),
            "a value an open frame owns was freed by the last unpin"
        );
        echo_runtime_scope_exit(0);
        assert!(free_log::freed_since(g, g_born), "g leaked");
        test_reset();
    }

    /// A hand-off still waiting when the owner's frame ends is adopted into that frame,
    /// released with it, and freed once the task lets go.
    #[test]
    fn pending_handoff_is_released_with_the_owners_exit() {
        use std::sync::mpsc;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let c_born = free_log::seq();
        let pins = pin_for_task(&[container]);
        let (stored, stored_rx) = mpsc::channel::<()>();
        let (finish, finish_rx) = mpsc::channel::<()>();
        let pins_ref: &[i64] = &pins;
        let (literal, key, _, born) = std::thread::scope(|s| {
            let worker = s.spawn(move || {
                worker_store(container, pins_ref, move || {
                    stored.send(()).expect("stored");
                    finish_rx.recv().expect("finish");
                })
            });
            stored_rx.recv().expect("stored");
            echo_runtime_scope_exit(0); // adopts the pending store, then releases it
            finish.send(()).expect("finish");
            worker.join().expect("worker")
        });
        assert!(
            free_log::freed_since(container, c_born),
            "container not freed"
        );
        assert!(
            free_log::freed_since(literal, born),
            "pending literal leaked"
        );
        assert!(free_log::freed_since(key, born), "pending key leaked");
        test_reset();
    }

    /// Storing into an unpinned container pins nothing.
    #[test]
    fn store_into_an_unpinned_container_is_not_pinned() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        let container = echo_runtime_list_new();
        echo_runtime_scope_register(container);
        let other = pin_for_task(&[echo_runtime_list_new()]); // some task holds something else
        let late = echo_runtime_list_new();
        echo_runtime_scope_register(late);
        unsafe {
            echo_runtime_list_push(container, late);
        }
        echo_runtime_scope_exit(0);
        assert!(
            !crate::is_live_heap(late),
            "an unpinned container's store was held"
        );
        unpin_task(&other);
        test_reset();
    }

    /// Two tasks sharing a value: it survives until both are done.
    #[test]
    fn task_pins_are_counted() {
        test_reset();
        echo_runtime_scope_enter(0);
        let shared = echo_runtime_list_new();
        echo_runtime_scope_register(shared);
        let first = pin_for_task(&[shared]);
        let second = pin_for_task(&[shared]);
        echo_runtime_scope_exit(0);
        assert!(crate::is_live_heap(shared));
        unpin_task(&first);
        assert!(
            crate::is_live_heap(shared),
            "still pinned by the second task"
        );
        unpin_task(&second);
        assert!(!crate::is_live_heap(shared));
        test_reset();
    }

    /// A value that is released while NOT pinned is freed immediately, as before, and
    /// an unpinned-while-owned value is not freed by `unpin_task`.
    #[test]
    fn unpin_does_not_free_a_value_its_frame_still_owns() {
        test_reset();
        echo_runtime_scope_enter(0);
        let v = echo_runtime_list_new();
        echo_runtime_scope_register(v);
        let pins = pin_for_task(&[v]);
        unpin_task(&pins); // the task finished first
        assert!(
            crate::is_live_heap(v) && test_is_owned(v),
            "the owner's value must survive an unpin"
        );
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(v));
        test_reset();
    }

    /// Graph walks on different threads never share an epoch number.
    #[test]
    fn epochs_are_unique_across_threads() {
        let handles: Vec<_> = (0..4)
            .map(|_| std::thread::spawn(|| (0..500).map(|_| next_epoch()).collect::<Vec<_>>()))
            .collect();
        let mut all: Vec<u32> = handles
            .into_iter()
            .flat_map(|h| h.join().expect("thread"))
            .collect();
        let n = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), n, "an epoch number was handed out twice");
        assert!(!all.contains(&0), "0 means never visited");
    }

    /// The visit mark is one atomic swap: exactly one caller wins per epoch.
    #[test]
    fn mark_epoch_marks_once_per_epoch() {
        let h = echo_runtime_list_new();
        let e = next_epoch();
        assert!(mark_epoch(h, e));
        assert!(!mark_epoch(h, e));
        assert!(mark_epoch(h, next_epoch()));
        crate::free_handle::<crate::EchoList>(h);
    }

    /// `list_new_empty_lists` allocates the inner lists itself, so it must own them.
    #[test]
    fn new_empty_lists_children_are_owned_and_freed_with_the_frame() {
        test_reset();
        echo_runtime_scope_enter(0);
        let outer = crate::echo_runtime_list_new_empty_lists(5);
        echo_runtime_scope_register(outer);
        let children = crate::list_elems(outer).expect("outer is a list");
        assert_eq!(children.len(), 5);
        assert!(children.iter().all(|&c| test_is_owned(c)));
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(outer));
        assert!(
            children.iter().all(|&c| !crate::is_live_heap(c)),
            "inner lists must be freed with the frame"
        );
        test_reset();
    }

    #[test]
    fn exit_physically_frees_handle() {
        test_reset();
        echo_runtime_scope_enter(1);
        let h = echo_runtime_list_new();
        echo_runtime_scope_register(h);
        assert!(crate::is_live_heap(h));
        echo_runtime_scope_exit(1);
        assert!(!test_is_owned(h));
        assert!(
            !crate::is_live_heap(h),
            "scope exit must physically free (slice 2)"
        );
        assert_eq!(
            STATE.with(|c| c.borrow().deferred.len()),
            0,
            "exit path must not leave forever-deferred frees"
        );
        test_reset();
    }

    #[test]
    fn enqueue_then_drain_physically_frees() {
        test_reset();
        echo_runtime_scope_enter(1);
        let h = echo_runtime_list_new();
        echo_runtime_scope_register(h);
        echo_runtime_scope_enqueue_release(h);
        assert!(!test_is_owned(h));
        assert!(
            crate::is_live_heap(h),
            "enqueue defers physical free until drain"
        );
        echo_runtime_scope_drain_deferred();
        assert!(!crate::is_live_heap(h));
        echo_runtime_scope_exit(1);
        test_reset();
    }

    #[test]
    fn promote_survives_inner_exit_then_outer_frees() {
        test_reset();
        echo_runtime_scope_enter(1);
        echo_runtime_scope_enter(2);
        let h = echo_runtime_list_new();
        echo_runtime_scope_register(h);
        echo_runtime_scope_promote(h, 1);
        echo_runtime_scope_exit(2);
        assert!(test_is_owned(h));
        assert!(
            crate::is_live_heap(h),
            "promoted value must survive inner exit"
        );
        echo_runtime_scope_exit(1);
        assert!(!crate::is_live_heap(h));
        test_reset();
    }

    /// Deterministic graph promote: nest — both a and b leave inner; outer free kills both.
    #[test]
    fn graph_promote_nested_struct_child() {
        use crate::{echo_runtime_struct_new, struct_set_str};
        test_reset();
        echo_runtime_scope_enter(0); // outer T
        echo_runtime_scope_enter(1); // source S
        let b = echo_runtime_list_new();
        echo_runtime_scope_register(b);
        let a = echo_runtime_struct_new();
        echo_runtime_scope_register(a);
        struct_set_str(a, "child", b);
        assert_eq!(test_owner_scope_id(a), Some(1));
        assert_eq!(test_owner_scope_id(b), Some(1));

        echo_runtime_scope_promote_graph(a, 0);

        assert_eq!(test_owner_scope_id(a), Some(0), "root rehomed to outer");
        assert_eq!(
            test_owner_scope_id(b),
            Some(0),
            "child owned by S must follow graph promote"
        );
        assert!(crate::is_live_heap(a) && crate::is_live_heap(b));

        echo_runtime_scope_exit(1); // must not free a or b
        assert!(crate::is_live_heap(a));
        assert!(crate::is_live_heap(b));
        assert_eq!(test_owner_scope_id(a), Some(0));
        assert_eq!(test_owner_scope_id(b), Some(0));

        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(a));
        assert!(!crate::is_live_heap(b));
        test_reset();
    }

    /// Cycle a↔b both owned by S; promote terminates; both at T; exit S safe.
    #[test]
    fn graph_promote_cycle_terminates() {
        use crate::{echo_runtime_struct_new, struct_set_str};
        test_reset();
        echo_runtime_scope_enter(0);
        echo_runtime_scope_enter(1);
        let a = echo_runtime_struct_new();
        let b = echo_runtime_struct_new();
        echo_runtime_scope_register(a);
        echo_runtime_scope_register(b);
        struct_set_str(a, "to", b);
        struct_set_str(b, "to", a);
        echo_runtime_scope_promote_graph(a, 0);
        assert_eq!(test_owner_scope_id(a), Some(0));
        assert_eq!(test_owner_scope_id(b), Some(0));
        echo_runtime_scope_exit(1);
        assert!(crate::is_live_heap(a) && crate::is_live_heap(b));
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(a) && !crate::is_live_heap(b));
        test_reset();
    }

    /// Shared outer must not be stolen when promoting a child of S.
    #[test]
    fn graph_promote_leaves_longer_lived_shared() {
        use crate::{echo_runtime_struct_new, struct_set_str};
        test_reset();
        echo_runtime_scope_enter(0); // outer
        let shared = echo_runtime_list_new();
        echo_runtime_scope_register(shared);
        assert_eq!(test_owner_scope_id(shared), Some(0));

        echo_runtime_scope_enter(1); // S
        let a = echo_runtime_struct_new();
        echo_runtime_scope_register(a);
        struct_set_str(a, "parent", shared);
        echo_runtime_scope_promote_graph(a, 0);

        assert_eq!(test_owner_scope_id(a), Some(0));
        assert_eq!(
            test_owner_scope_id(shared),
            Some(0),
            "shared already outer — still outer (not double-owned)"
        );
        // shared was already at 0; promote must not free or re-register wrongly
        assert!(crate::is_live_heap(shared));

        echo_runtime_scope_exit(1);
        assert!(crate::is_live_heap(a));
        assert!(crate::is_live_heap(shared));
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(a));
        assert!(!crate::is_live_heap(shared));
        test_reset();
    }

    /// List nest: holder=[xs] graph promote from inner moves both.
    #[test]
    fn graph_promote_list_element() {
        use crate::echo_runtime_list_push;
        test_reset();
        echo_runtime_scope_enter(0);
        echo_runtime_scope_enter(1);
        let xs = echo_runtime_list_new();
        echo_runtime_scope_register(xs);
        unsafe {
            echo_runtime_list_push(xs, 7);
        }
        let holder = echo_runtime_list_new();
        echo_runtime_scope_register(holder);
        unsafe {
            echo_runtime_list_push(holder, xs);
        }
        echo_runtime_scope_promote_graph(holder, 0);
        assert_eq!(test_owner_scope_id(holder), Some(0));
        assert_eq!(test_owner_scope_id(xs), Some(0));
        echo_runtime_scope_exit(1);
        assert!(crate::is_live_heap(holder) && crate::is_live_heap(xs));
        echo_runtime_scope_exit(0);
        assert!(!crate::is_live_heap(holder) && !crate::is_live_heap(xs));
        test_reset();
    }

    /// Running the same promote sequence twice yields the same ownership outcomes.
    #[test]
    fn graph_promote_deterministic_twice() {
        use crate::{echo_runtime_struct_new, struct_set_str};
        fn once() -> (bool, bool, u32, u32) {
            test_reset();
            echo_runtime_scope_enter(0);
            echo_runtime_scope_enter(1);
            let b = echo_runtime_list_new();
            echo_runtime_scope_register(b);
            let a = echo_runtime_struct_new();
            echo_runtime_scope_register(a);
            struct_set_str(a, "child", b);
            echo_runtime_scope_promote_graph(a, 0);
            echo_runtime_scope_exit(1);
            let live_a = crate::is_live_heap(a);
            let live_b = crate::is_live_heap(b);
            let oa = test_owner_scope_id(a).unwrap_or(u32::MAX);
            let ob = test_owner_scope_id(b).unwrap_or(u32::MAX);
            echo_runtime_scope_exit(0);
            test_reset();
            (live_a, live_b, oa, ob)
        }
        let r1 = once();
        let r2 = once();
        assert_eq!(r1, r2, "graph promote outcomes must be deterministic");
        assert_eq!(r1, (true, true, 0, 0));
    }

    fn str_handle(text: &str) -> i64 {
        unsafe { crate::echo_runtime_string_from_utf8(text.as_ptr(), text.len()) }
    }

    #[test]
    fn exit_frees_task_tcp_udp_fs_handles() {
        test_reset();
        echo_runtime_scope_enter(1);

        let task = crate::task::test_alloc_task_handle();
        echo_runtime_scope_register(task);
        assert!(crate::is_live_heap(task));

        let addr = str_handle("127.0.0.1:0");
        let tcp = unsafe { crate::echo_runtime_tcp_listen(addr) };
        assert_ne!(tcp, 0, "tcp listen");
        echo_runtime_scope_register(tcp);

        let udp = unsafe { crate::echo_runtime_udp_bind(addr) };
        assert_ne!(udp, 0, "udp bind");
        echo_runtime_scope_register(udp);

        let tmp = std::env::temp_dir().join(format!(
            "echo_scope_fs_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = str_handle(tmp.to_str().unwrap());
        let file = crate::echo_runtime_fs_open_write(path);
        assert_ne!(file, 0, "fs open_write");
        echo_runtime_scope_register(file);

        echo_runtime_scope_exit(1);
        assert!(!crate::is_live_heap(task), "task handle must be freed");
        assert!(!crate::is_live_heap(tcp), "tcp listener must be freed");
        assert!(!crate::is_live_heap(udp), "udp socket must be freed");
        assert!(!crate::is_live_heap(file), "fs file must be freed");
        let _ = std::fs::remove_file(&tmp);
        test_reset();
    }

    /// Cost breakdown of one allocation's life (`cargo test --release -p echo_runtime
    /// alloc_cost_breakdown -- --ignored --nocapture`). Prints ns per operation.
    #[test]
    #[ignore]
    fn alloc_cost_breakdown() {
        use std::time::Instant;
        const N: u64 = 2_000_000;
        let time = |label: &str, f: &mut dyn FnMut()| {
            let t = Instant::now();
            for _ in 0..N {
                f();
            }
            let ns = t.elapsed().as_nanos() as f64 / N as f64;
            println!("{label:44} {ns:7.1} ns");
        };
        let src = vec![1u8, 2, 3, 4];
        time("Vec<u8> alloc+free (malloc floor)", &mut || {
            std::hint::black_box(src.clone());
        });
        time("bytes_to_handle + free_handle (registry only)", &mut || {
            let h = crate::bytes_to_handle(src.clone());
            crate::free_handle::<crate::EchoBytes>(h);
        });
        echo_runtime_scope_enter(1);
        time("scope enter + exit (empty frame)", &mut || {
            echo_runtime_scope_enter(2);
            echo_runtime_scope_exit(2);
        });
        time("full: enter + alloc + register + exit", &mut || {
            echo_runtime_scope_enter(2);
            let h = crate::bytes_to_handle(src.clone());
            echo_runtime_scope_register(h);
            echo_runtime_scope_exit(2);
        });
        time("is_handle on a live handle (cache hit)", &mut || {
            let h = crate::bytes_to_handle(src.clone());
            for _ in 0..1 {
                std::hint::black_box(crate::is_handle(h));
            }
            crate::free_handle::<crate::EchoBytes>(h);
        });
        echo_runtime_scope_exit(1);
    }

    /// What the late-pin check adds to a store (`cargo test --release -p echo_runtime
    /// store_cost_with_tasks -- --ignored --nocapture`): a store of a small registered
    /// list into a container, with no task running, with a task holding something
    /// else, and into a container a task holds.
    #[test]
    #[ignore]
    fn store_cost_with_tasks() {
        use crate::echo_runtime_list_push;
        use std::time::Instant;
        const N: u64 = 200_000;
        let run = |label: &str, container: i64| {
            let t = Instant::now();
            for _ in 0..N {
                echo_runtime_scope_enter(2);
                let v = echo_runtime_list_new();
                echo_runtime_scope_register(v);
                unsafe { echo_runtime_list_push(container, v) };
                echo_runtime_scope_exit(2);
            }
            let ns = t.elapsed().as_nanos() as f64 / N as f64;
            println!("{label:44} {ns:7.1} ns");
        };
        test_reset();
        echo_runtime_scope_enter(1);
        let free = echo_runtime_list_new();
        echo_runtime_scope_register(free);
        run("no task running", free);
        let elsewhere = echo_runtime_list_new();
        echo_runtime_scope_register(elsewhere);
        let other = pin_for_task(&[elsewhere]);
        run("a task holds something else", free);
        unpin_task(&other);
        let held = echo_runtime_list_new();
        echo_runtime_scope_register(held);
        let pins = pin_for_task(&[held]);
        run("store into a container a task holds", held);
        unpin_task(&pins);
        echo_runtime_scope_exit(1);
        test_reset();
    }
}
