# 0019. A worker's store into another thread's container is handed to that thread

## Status

Accepted. Amends [ADR 0016](0016-scope-owned-memory.md) for tasks; mechanics in
[`memory.md`](../memory.md) § Hand-offs.

## Context

Scope ownership is thread-local (ADR 0016): a frame frees what it owns when it
exits. A task shares what it captures by reference (ADR 0013), so a worker can store
a value into a container the spawner's frame owns, and that container outlives the
task. The worker cannot make the spawner's frame own the value, so the runtime pinned
everything the store reached as *foreign* on the worker: it was never freed, and a
long-running server leaked every value its tasks stored. (An unowned inline literal
was not even pinned: what it held was freed with the worker's loop iteration while
the spawner still read it. That is fixed independently of this decision.)

## Decision

1. A worker's store into a container owned by another thread is **handed to the owning
   thread**: no frame of the worker frees or re-adopts what it reached (it is marked
   foreign there until the task body is done), the container's pin entry keeps it alive,
   and the owner adopts it into the container's frame the next time it leaves a scope
   (`scope_exit`, before the frame frees anything). It is then freed with that frame.
2. The owning thread is recorded when the task pins its captures (`pin_for_task`), only
   for handles a frame of the pinning thread owns. A container with no recorded owner
   keeps the old behavior (pinned foreign, leaked).
3. Pending hand-offs live in the same table, under the same lock, as the pins. A store
   into a container whose owner already released it, and a hand-off still pending when
   the owner releases it, are pinned as orphans and freed with the container by the last
   unpin.
4. The drain check is one thread-local atomic load per `scope_exit`; the global lock is
   taken only when a hand-off is waiting.

## Consequences

- What a task stores into a shared container now has the lifetime a store made on the
  owner's own thread would get: it is freed with the container's frame, no longer leaked
  for the life of the process. A server whose table lives in its top-level frame still
  holds those values until that frame ends, and values a task overwrote stay held while
  the table's pins last.
- Values are adopted at the owner's next `scope_exit`, not immediately: until then the
  container's pins hold them. An owner thread that exits with hand-offs pending leaks
  them.
- Other cross-thread paths (task return values, allocations made on a worker and used
  elsewhere) are unchanged: the scope state is still thread-local.
- Rejected: a shared owner table behind a lock. It is simpler, but takes a lock on
  every register, release and store, and undoes the scope-bookkeeping speedup.
