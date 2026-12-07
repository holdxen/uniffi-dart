# Async callback bridge — implementation plan

Companion to [`async-callback-bridge.md`](./async-callback-bridge.md). That file
defines *what* to build; this file defines *in what order* and *how each step is
proven*. No code is part of this plan yet; it is a sequencing document.

Guiding principle: **prove the mechanism by hand before teaching the generator to
emit it.** Every generator change lands only after the corresponding hand-written
case passes.

## Phase 0 — Freeze the contract

Everything downstream depends on these being fixed, because changing them later
invalidates generated prototypes and the ABI hash.

- [ ] Confirm the three symbols and their exact C signatures:
      `uniffi_async_callback_set_waker(void (*)(void))`,
      `uniffi_async_callback_poll() -> RustBuffer`,
      `uniffi_async_callback_complete(u64, i32, RustBuffer)`.
- [ ] Confirm the `Request` byte layout (call_id, handle, method_index,
      status_flags, payload_len, payload).
- [ ] Decide payload codec: **reuse uniffi's per-method serialization** (recommended,
      keeps `FfiConverter*` usable on both sides) vs a custom format.
- [ ] Decide method dispatch: `method_index` with a generated table (recommended)
      vs a name hash.
- [ ] Decide sync-waiter timeout policy: fixed default vs per-call override
      (default suggestion: fixed 5s, configurable).
- [ ] Confirm the v1 isolate contract: **one owning isolate per process per
      component.**
- [ ] Investigate the uniffi 0.33 vtable ABI for `async` callback methods
      (signature of the vtable field, `UniffiForeignFuture` usage) — this gates
      Phase 4 and may force an ABI tweak.

Exit criteria: design doc's "Open questions" resolved or explicitly deferred;
ABI recorded in the design doc as frozen.

## Phase 1 — Hand-written minimal prototype (no generator changes)

Build a standalone fixture in the shape of `fixtures/callback-thread-relay`, but
with the three properties the existing dispatcher cannot handle.

Scope:

- [ ] Rust trait with **one sync method and one async method**.
- [ ] An ordinary Rust `struct` object in the same component (proves the object
      restriction is gone).
- [ ] A long-lived Rust thread (timer/loop) that invokes the trait repeatedly;
      not driven by a Dart call.
- [ ] Hand-written bridge in the fixture: request queue, pending map, waker,
      `poll`, `complete`.
- [ ] Hand-written Dart pump: `NativeCallable.listener` waker + `drain` +
      `dispatch` + `complete`.

Out of scope here: generation, packaging as two native assets, ABI hash.

Verification (manual, via a probe script modeled on
`fixtures/callback-thread-relay/probe/run_generated.py`):

- [ ] sync method invoked from the long-lived Rust thread returns the correct
      value; process does not abort.
- [ ] async method invoked from the same thread resolves; value matches.
- [ ] An error thrown by either method arrives on the Rust side as a non-success
      status.
- [ ] The isolate stays alive across many invocations.

Exit criteria: all four pass, with the bridge code that later phases will
generate.

## Phase 2 — Harden the prototype

Prove the edges before automating them.

- [ ] Concurrent workers (N threads) invoking callbacks: no lost or duplicated
      completions.
- [ ] Retained callback between native calls: still callable.
- [ ] Stale handle after the Dart object is released: `complete` with error, not a
      crash.
- [ ] Isolate teardown while Rust holds callbacks: pending waiters time out; no
      permanent hang.
- [ ] Reentrancy: a sync method that calls back into Rust; confirm the documented
      limits instead of deadlocking silently.
- [ ] The section-2 deadlock shape (Dart sync FFI -> Rust worker -> sync Dart
      callback) is **reproduced** and confirmed to deadlock, so the limitation is
      documented from evidence, not assumption. The async variant of the same
      shape must pass.

Exit criteria: the design doc's validation matrix (section 11) is green, except
entries explicitly marked unsupported-for-sync.

## Phase 3 — Generator integration: sync path first

Land the smallest generator change that reproduces the prototype, sync only.

- [ ] Add opt-in config `async_callback_dispatch = true`, mutually exclusive with
      the existing `callback_dispatch` (do not silently mix vtables).
- [ ] Generate a companion crate (reuse `dispatch::write_native` scaffolding) that
      hosts the queue, pending map, waker, `poll`, `complete`, and **proxy vtables**
      whose field bodies enqueue + block instead of calling Dart directly.
- [ ] Generate the Dart side: waker registration, pump, handle registry, request
      encode / response decode for sync methods.
- [ ] Relax `dispatch::validate` for this mode: allow ordinary `struct` objects
      (their FFI path does not cross the callback bridge).
- [ ] ABI hash covers the new symbols.

Verification:

- [ ] `cargo check --workspace` clean.
- [ ] Existing 41 tests still pass (no regression to the current dispatcher).
- [ ] A generated fixture reproduces Phase 1's sync cases.

Exit criteria: sync trait methods work end-to-end from generated code, and the
existing synchronous dispatcher is untouched.

## Phase 4 — Generator integration: async path

The highest-risk phase; the Rust-side future lifetime is the main hazard.

- [ ] Proxy for an `async` method enqueues and returns an `UniffiForeignFuture`
      backed by a pending entry; `complete` resolves it through the existing
      future machinery in `src/gen/types.rs`.
- [ ] Free/cancel path: dropping the future frees the pending entry without leaking
      the queue slot.
- [ ] Dart pump handles async methods with `.then(complete)` / `onError(complete)`
      and never blocks `drain`.
- [ ] Guard `drain` against reentrancy (`bool _draining`).

Verification:

- [ ] Phase 1's async cases reproduce from generated code.
- [ ] Concurrency test: async and sync methods interleaved from multiple threads.
- [ ] No leak: pending map and queue empty after the run.

Exit criteria: mixed sync+async trait, generated, passes the full matrix.

## Phase 5 — Packaging, lifecycle, docs

- [ ] Native Assets: register the companion as a second code asset
      (`uniffi:<name>_dispatch`) beside the original; document the hook.
- [ ] ABI-hash mismatch between bindings and companion throws `StateError` at init.
- [ ] `closeAsyncCallbackBridge()`: stop accepting work, drain, confirm zero live
      handles, release waker/listener/registry. Idempotent.
- [ ] Update `docs/async-callback-bridge.md` from "draft" to implemented, with the
      frozen ABI and the deadlock limitation called out.
- [ ] Update README version table and CHANGELOG.

## Phase 6 — Regression and release

- [ ] Full `cargo nextest run --workspace` green, new fixtures included in
      workspace tests (not only a manual probe).
- [ ] `cargo fmt --all -- --check` clean.
- [ ] Version bump: additive opt-in feature -> `0.5.0+v0.33.0` (confirm at the time).
- [ ] Note in CHANGELOG that async callback dispatch is experimental and carries
      the single-owner-isolate contract.

## Risks and mitigations

| Risk | Impact | Mitigation |
| --- | --- | --- |
| Async future lifetime / leak | memory growth, double-free | Phase 4 free-path tests; pending map accounting after each run |
| Reentrant deadlock | hangs in production | document the shape; reproduce in Phase 2; keep locks out of the invoke path |
| vtable mixing between modes | process-wide corruption | separate flag, reject mixing at validate time |
| 32-bit targets | wrong ABI | exclude as the existing dispatcher does until validated |
| Multi-isolate misuse | stale pointers, abort | v1 single-owner contract, loud docs and init-time guard |

## Rollback

- Phases 1–2 are throwaway fixtures; deleting them leaves the tree unchanged.
- Phase 3+ is behind an opt-in flag; turning the flag off restores current
  behaviour exactly. The existing `callback_dispatch` code path is not modified.
- Nothing is pushed to a branch until Phase 6 validation passes.

## Decisions frozen before Phase 1

Settled so Phase 1 can start without re-litigating them. Each can be reopened
only through an explicit ABI change.

1. **Sync-waiter timeout: fixed default 5s, configurable.** 5s covers normal
   callbacks without letting a deadlock or a lost completion hang forever. Exposed
   as a generation/runtime option; per-call override is out of v1 scope.
2. **Payload codec: reuse uniffi's per-method serialization.** Arguments and
   results travel as `RustBuffer` encoded by the existing `FfiConverter*` on both
   sides. No custom wire format.
3. **Method dispatch key: `method_index`.** A generation-time table fixes the
   order. Reordering trait methods changes the ABI hash, so a stale companion
   fails loudly at init instead of mis-dispatching.
4. **Isolates: single owner per process per component in v1.** Multi-owner is a
   v2 item; it needs endpoint-partitioned handles and routing.
5. **Call rate: assume bounded, low-to-moderate.** The design targets
   event-driven callers (timers, network, device events), on the order of a few
   hundred calls per second at most. The request queue gets a hard upper bound
   (suggest 10,000 entries); exceeding it is a hard error, never unbounded growth.
   Unbounded high-frequency callers are out of v1 scope.

Phase 0 is therefore closed; Phase 1 may start.
