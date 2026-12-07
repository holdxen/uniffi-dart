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

## Phase 1 — Hand-written minimal prototype (no generator changes) — DONE

Built `fixtures/async-callback-probe/`: a standalone cdylib + Dart runner with no
uniffi and no generator changes, to prove the mechanism in isolation.

Scope actually delivered:

- [x] A Dart callback object with **one sync method and one async method**,
      simulated behind a handle. The real uniffi `foreign` trait lands in Phase 3.
- [x] A long-lived Rust worker thread invoking the callback repeatedly, not
      driven by a Dart call.
- [x] Hand-written bridge: bounded request queue (reject when full), pending map,
      waker, `poll`, `complete`, sync `Condvar` wait, async future wait.
- [x] Inline path: `Dart_CurrentIsolate() == owner_isolate` plus an in-owner
      thread-local; direct call to the isolate-local pointer on the owner thread.
- [x] Hand-written Dart pump: `NativeCallable.listener` waker + `drain` +
      `dispatch` + `complete`.

Deferred to Phase 3: the real uniffi `foreign` trait and an ordinary `struct`
object in the same component. Both need the generator change; the prototype
deliberately proves the bridge first.

Verification (all passing on macOS arm64, Dart 3.13.5, Rust 1.100.0):

- [x] `worker-sync`: 20 sync calls from the long-lived Rust thread return correct
      values; process does not abort.
- [x] `worker-async`: 20 async calls resolve.
- [x] `owner-direct`: a call on the owning isolate takes the inline path
      (`direct_hits >= 1`) and returns synchronously.
- [x] `error`: a throwing Dart method reaches Rust as a non-success status.
- [x] `parallel`: 8 threads x 10 calls complete with no lost completions.
- [x] `timeout`: forcing the bridge while the isolate is blocked returns a
      timeout instead of hanging.

Run with: `python3 fixtures/async-callback-probe/probe/run.py`.

Exit criteria met for the mechanism. Phase 2 hardens the edges; Phase 3 starts the
generator integration.

## Phase 2 — Harden the prototype — DONE

Prove the edges before automating them.

- [x] Concurrent workers: `parallel` (8 x 10) and `stress` (16 x 20 = 320) complete
      with no lost or duplicated completions.
- [x] Retained callback between native calls: `retained` runs two batches against
      the same Dart object.
- [x] Stale handle: `stale` removes the Dart object from the registry; Rust gets a
      non-success status (2) per call instead of a crash.
- [x] Stalled consumer: `stalled` pauses the Dart pump; in-flight waiters time out
      and the process stays alive after resuming. A real isolate kill is not
      reproduced in this single-isolate prototype; it is approximated by "the pump
      does not drain".
- [x] Reentrancy: `reentrant` has a sync method re-enter Rust; the nested invoke
      stays inline and both calls are counted as direct (`direct_hits >= 2`).
- [x] Deadlock shape: `deadlock-shape` reproduces "Dart sync FFI -> Rust worker ->
      sync Dart callback"; with a 300 ms timeout it returns `Err(4)` instead of
      hanging. This is the evidence behind the "sync methods on a Dart-driven call
      chain are unsupported" limitation. The async variant is Phase 4 work because
      it needs the uniffi future path.

All twelve cases pass on macOS arm64, Dart 3.13.5, Rust 1.100.0.

Exit criteria met for the mechanism. The real uniffi trait and object still wait
for Phase 3.

## Phase 3 — Generator integration: sync path first — DONE (reuse, not rewrite)

Investigation changed the plan. The existing synchronous dispatcher already pumps
worker jobs from the listener (`uniffi_dispatch_drain` -> `Endpoint::pump`), so it
already supports **long-lived background threads calling Dart synchronously** —
the `retained` probe case proves it. Rewriting the bridge was unnecessary for the
sync path.

The real blockers were two bugs:

1. **Config shape**: the probe wrote `[bindings.dart] ...`, the pre-0.33 flat
   format. uniffi 0.33 silently ignores it (it only warns) and expects
   `[defaults.bindings.dart]`. So `callback_dispatch = true` never took effect and
   the bindings used plain `Pointer.fromFunction`, which aborts when Rust calls
   from a worker thread. This is very likely the user-facing root cause.
2. **Object rejection**: `validate` rejected any ordinary object outright.

Changes:

- [x] `dispatch::validate` no longer rejects ordinary `struct` objects. Their
      Dart -> Rust calls are proxied to a worker, but never cross the callback
      vtable, so routing is unaffected.
- [x] New unit test `accepts_ordinary_objects_alongside_callbacks`.
- [x] Probe config corrected to `[defaults.bindings.dart]`.
- [x] Added a real `Accumulator` object and an `object` probe case.
- [x] `#[allow(deprecated)]` on the companion's `next_id` so clippy passes on
      newer toolchains while keeping MSRV 1.85.

Verification (macOS arm64, Dart 3.13.5, Rust 1.100):

- [x] `cargo test -p uniffi-dart --lib gen::dispatch` green (4 tests).
- [x] Full probe green: 16 cases (incl. `object`, `retained`, `isolates`) plus 3
      fault-injection controls, all as expected.

Still deferred to Phase 4: `async` trait methods. `validate` still rejects them;
they need the future path.

Exit criteria met for sync: generated code handles long-lived sync callbacks and
coexists with ordinary objects.

## Phase 4 — Async support — DONE

Root cause and fix:

- uniffi's async callback passes `outReturn: *mut ForeignFutureDroppedCallbackStruct`
  pointing at the calling thread's stack, and Dart writes a `free` callback into
  it. The generated `free` used `Pointer.fromFunction` (isolate-local), so when
  Rust dropped the future on a worker thread it invoked an isolate-local pointer
  and crashed in `ForeignFutureDroppedCallbackStruct::drop`.
- Fix: generate `uniffiForeignFutureFreePointer` from `NativeCallable.listener`
  instead. It is cross-thread safe, so the drop notification is posted to the
  owning isolate rather than invoked inline.
- `outReturn` staying on the caller's stack is fine: `dispatch` synchronises the
  handoff (`tx.send`/`rx.recv` provides happens-before), so there is no data race.
- `dispatch::validate` now allows async callback interfaces. Async Rust
  *functions* (`iter_callables().is_async`) are still rejected.

Verification:

- [x] `fixtures/async-callback-relay/` probe: `async-background` and
      `sync-background` both pass (long-lived Rust thread, mixed sync + async
      callback interface).
- [x] Full suite green (42 tests).

Remaining limitation: async Rust functions are still out of scope; only async
callbacks are supported.

## Phase 5 — Packaging, lifecycle, docs — DONE (inherited from the dispatcher)

Because the async path reuses the existing synchronous dispatcher's companion
instead of a new bridge, the packaging and lifecycle machinery already exists and
is covered by the probes:

- [x] Two native assets (original + `<name>_dispatch`) registered by the probe's
      `hook/build.dart`; `fixtures/async-callback-relay/probe/run.py` uses the same
      pattern.
- [x] ABI hash: `_uniffiExpectedDispatchAbiHash` covers callback vtable fields,
      including async method fields; a stale companion throws `StateError` at init.
- [x] Close: `closeCallbackDispatcher()` drains and releases; unchanged for async.
- [x] Docs: `docs/callback-dispatch.md` documents async support and the
      `callback_interface` requirement.
- [x] README version table and CHANGELOG updated.

Note: `docs/async-callback-bridge.md` remains a design draft for a *separate*
bridge; the implemented async support is the reuse path above.

## Phase 6 — Regression and release — DONE (pending push)

- [x] Full suite green: 42/42. Run with `--test-threads 2` after
      `cargo build --workspace --all-features`; full parallelism races on build and
      `pub get` and times out.
- [x] `cargo fmt --all -- --check` clean.
- [x] No version bump: 0.4.0 is unreleased, so async support is folded into the
      existing 0.4.0 entry.
- [x] CHANGELOG records async support and its `callback_interface` requirement.
- [ ] Push to `holdxen/uniffi-dart` (fast-forward).

`fixtures/async-callback-relay` and `fixtures/async-trait-check` are standalone
crates, not workspace tests; their probes are run manually.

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
