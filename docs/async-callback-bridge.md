# Async callback bridge — design draft

Status: **draft, not implemented.** This document specifies a design for invoking
Dart-implemented traits from arbitrary Rust threads when the component mixes
synchronous and `async` trait methods, contains ordinary Rust object types, and
the Rust side keeps long-lived threads that call back at any time.

It is written to be implemented (or evaluated) independently of
[`callback-dispatch.md`](./callback-dispatch.md), which covers the narrower
opt-in synchronous dispatcher.

## 1. Problem

Generated Dart callbacks use `Pointer.fromFunction` (see
`src/gen/callback_interface.rs:450/482`), which is equivalent to Dart's
`NativeCallable.isolateLocal`. Such a callback may only execute on the OS thread
of the isolate that registered it, and only synchronously. When Rust invokes it
from a worker or a long-lived background thread, the Dart VM aborts with:

```
Cannot invoke native callback outside an isolate.
```

`async fn` trait methods do not escape this: the generated async entry point is
still a `void (...)` isolate-local function pointer (it starts an `async` body
internally and completes through a later native completion call). The crash
happens at the entry, before any `await` runs.

### Why the existing `callback_dispatch` does not fit

`src/gen/dispatch/mod.rs::validate` rejects, before generating anything:

| Requirement | `callback_dispatch` |
| --- | --- |
| Mix of sync and `async` trait methods | rejected (`synchronous ... only`) |
| Ordinary Rust `struct` object in the component | rejected (`Rust object lifetimes`) |
| Rust thread that calls back after the initiating call returns | unsupported by the synchronous queue-pump model |

## 2. Constraints (hard facts, not design choices)

1. **Only one cross-thread-safe Dart callback primitive exists:**
   `NativeCallable.listener`. Its callback runs on the target isolate's event
   loop, is asynchronous, returns `void`, and only takes primitive/pointer
   arguments (values are copied). It cannot synchronously return a value.
2. **A synchronous callback returning a value requires both:** execution on the
   owning isolate thread *and* the caller blocking until completion.
3. **Therefore any "Rust thread calls Dart and reads the result synchronously"
   path must block the Rust thread while the Dart isolate keeps running its event
   loop.** If the Dart isolate is itself blocked inside that same synchronous FFI
   call, the event loop cannot run, the callback never completes, and the call
   deadlocks. This is the central constraint and shapes the whole design.

Deadlock condition (must be documented prominently for users):

```
Dart (main isolate)
  -> synchronous FFI call into Rust
     -> Rust spawns a worker thread
        -> worker invokes a *synchronous* Dart trait method and waits for result
     -> Rust joins the worker                       <-- main isolate is blocked here
  <- FFI returns only after join
```

While the main isolate is blocked inside the FFI call, `NativeCallable.listener`
messages are queued but never dispatched. The worker waits forever.

Escapes from this condition:

- Make the Rust entry point `async` and `await` it from Dart, so the Dart isolate
  yields and its event loop runs. (Preferred.)
- Trigger synchronous trait callbacks only from Rust-owned threads that Dart is
  **not** waiting on (e.g. a long-lived timer or network loop). This is the
  user scenario in section 1 and is supported by this design.
- Run the initiating call on a separate Dart isolate that also owns the callback
  registration and pumps its own queue. This multiplies the isolate-lifetime
  problem and is out of scope for v1.

## 3. Goals and non-goals

### Goals

- Invoke Dart-implemented traits from any Rust thread, at any time, for both
  `fn` and `async fn` methods.
- Coexist with ordinary Rust object types in the same component.
- Never execute Dart user code off the owning isolate thread.
- Provide a clear, bounded failure mode (error status / timeout) instead of a
  process abort or a permanent hang.

### Non-goals (v1)

- Multiple owner isolates per component (single owner isolate per process is the
  v1 contract; see section 8).
- Cancellation propagation from Rust into a running Dart `async` method.
- Reentrant callbacks that call back into Rust while Rust holds a lock the
  completing path needs (documented as a lock-ordering hazard, not solved here).
- 32-bit targets (same caveat as the existing dispatcher until validated).

## 4. Architecture: request/response bridge

The Rust side stops calling the Dart function pointer directly. Instead it
serializes a *request*, enqueues it, and wakes the owning Dart isolate. The
isolate drains requests on its event loop, invokes the Dart implementation, and
posts a *response* back through a native completion function.

```
 Rust worker thread (any thread, long-lived)
   |
   | 1. enqueue(Request { call_id, handle, method_index, payload })
   | 2. call waker()  ── NativeCallable.listener ──► wakes owner isolate
   | 3. sync method:  block on Condvar(call_id)
   |    async method: return Future(resolve on completion)
   v
 Global request queue (Mutex<VecDeque<Request>>)
   ^
   | 4. poll()  (drains one Request, transferred as RustBuffer)
   |
 Dart owning isolate (event loop)
   |
   | 5. decode -> look up Dart object by handle -> invoke method
   |    sync: compute in place
   |    async: await
   | 6. complete(call_id, status, result_buffer)  ── native ──► Rust
   v
 Pending map (Mutex<HashMap<u64, Pending>>) -> resolves the waiting side
```

Design decisions:

- **Handle lookup instead of vtable dispatch.** Callback objects (trait
  implementations *and* ordinary object types) live in a handle registry keyed
  by `u64`. The request carries the handle, so there is no per-type vtable to
  proxy. This is what removes the "ordinary struct object" restriction of the
  existing dispatcher.
- **`NativeCallable.listener` only wakes; data flows through synchronous FFI.**
  The listener callback takes no arguments and only triggers `drain()`. Payloads
  move through `poll()` / `complete()` as `RustBuffer`, reusing the existing
  `RustBuffer` alloc/free scaffolding. This avoids listener argument marshalling
  limits and keeps the existing converters usable.
- **Two waiting modes.** Synchronous methods block the calling Rust thread on a
  `Condvar`; `async` methods resolve a future. Both are keyed by `call_id`.

### Inline fast path: calls already on the owning isolate

A call whose current thread is the owning isolate's thread **must not** enter the
queue. On that thread the original `Pointer.fromFunction` callback is legal to
invoke directly (isolate-local permits synchronous calls on the registering
isolate's thread). Routing it through the bridge would deadlock: the blocked
thread is the isolate's own event loop, so `complete` can never be dispatched.
The inline path is therefore a correctness requirement, not an optimisation.

Detection reuses the dispatcher's existing two-condition check
(`src/gen/dispatch/runtime.rs.txt::dispatch`):

- `Dart_CurrentIsolate() == endpoint.owner_isolate` — isolate identity, not OS
  thread id; or
- a thread-local marker recording that the current thread is already serving this
  endpoint, which keeps reentrant / nested calls on the inline path.

When either holds, call the original callback pointer directly:

```rust
if on_owner_context(&ep) {
    return (ep.original_bytes)(handle, value, out);   // original ABI, no bridge
}
```

Properties:

- Same ABI, same `RustBuffer` ownership, same `RustCallStatus` as the pre-bridge
  call. No marshalling, no queue, no listener.
- `async` methods also go inline: their entry point is a synchronous function
  that registers the foreign future and returns immediately, so inline means
  "call the entry, take the future, do not wait". The Dart `async` body keeps
  running on the event loop and completes through the reverse completion call.
- Never `block_on` the returned future on the owning isolate thread; that would
  stall the very event loop the future depends on.

Fallback: if `Dart_CurrentIsolate` is unavailable (no `Dart_InitializeApiDL`),
fail endpoint creation (the existing dispatcher already returns 0 and Dart
throws) rather than silently guessing, which would deadlock later.

| Current thread | Method kind | Path |
| --- | --- | --- |
| owning isolate | `fn` | inline direct call, synchronous result |
| owning isolate | `async fn` | inline entry call, future returned, no wait |
| other thread | `fn` | bridge: enqueue + wake + block on `complete` |
| other thread | `async fn` | bridge: wrap as future, resolve on `complete` |

## 5. ABI sketch (design only)

All symbols are `extern "C"`, exported by the generated companion or the main
library. Names are placeholders.

### 5.1 Rust -> Dart (called from Rust, executed by Dart isolate)

```c
// Waker registration: Dart passes NativeCallable.listener's nativeFunction.
// Safe to call from any thread.
void uniffi_async_callback_set_waker(void (*wake)(void));

// Drain one request. Returns an empty RustBuffer when the queue is empty.
// Ownership of the returned buffer transfers to Dart (uniffiFreeRustBuffer).
RustBuffer uniffi_async_callback_poll(void);
```

`Request` payload layout (serialized inside the RustBuffer, little-endian):

```
u64 call_id
u64 handle
u32 method_index
u32 status_flags        // reserved; 0 for v1
u32 payload_len
u8  payload[payload_len]   // args, existing uniffi serialization per method
```

### 5.2 Dart -> Rust (called from Dart isolate, executed on Rust side)

```c
// Deliver the result. result_buffer ownership transfers to Rust
// (RustBuffer::destroy on the Rust side).
void uniffi_async_callback_complete(u64 call_id, int32_t status, RustBuffer result);
```

`status`: `0` success, `1` user error (payload is the serialized error),
`2` unexpected / panic.

### 5.3 Waiting side (internal to Rust)

- `call_id` from a process-wide `AtomicU64`.
- `Pending { status: Option<i32>, result: Option<RustBuffer>, done: bool }`.
- Sync: `Condvar::wait_timeout(deadline)`; on wake, take result and free the
  pending entry.
- Async: a oneshot/`Waker` stored in `Pending`; `complete` resolves it.

## 6. Dart pump (pseudocode)

```dart
late final NativeCallable<Void Function()> _wake;

void _startAsyncCallbackBridge() {
  _wake = NativeCallable<Void Function()>.listener(_onWake);
  _wake.keepIsolateAlive = true;          // see lifetime, section 7
  uniffiAsyncCallbackSetWaker(_wake.nativeFunction);
}

void _onWake() => _drain();

void _drain() {
  while (true) {
    final buf = uniffiAsyncCallbackPoll();
    if (buf.length == 0) return;            // empty marker
    final req = _decodeRequest(buf);
    uniffiFreeRustBuffer(buf);
    _dispatch(req);                         // do not await; async methods self-complete
  }
}

void _dispatch(Request req) {
  final obj = _callbackHandles.get(req.handle);
  if (obj == null) {
    uniffiAsyncCallbackComplete(req.callId, 2, encodeString('stale handle'));
    return;
  }
  switch (req.methodIndex) {
    case 0: // fn method
      try {
        final r = obj.method0(...decode(req.payload));
        uniffiAsyncCallbackComplete(req.callId, 0, encode(r));
      } catch (e, st) {
        uniffiAsyncCallbackComplete(req.callId, 1, encodeError(e));
      }
    case 1: // async fn method
      obj.method1(...decode(req.payload))
         .then((r) => uniffiAsyncCallbackComplete(req.callId, 0, encode(r)),
               onError: (e, st) => uniffiAsyncCallbackComplete(req.callId, 1, encodeError(e)));
  }
}
```

Notes:

- A synchronous method body runs inline inside `_drain`, so it briefly blocks the
  pump loop (but not the isolate's ability to run other events once `_drain`
  returns). Long synchronous method bodies should be considered a latency source
  for other pending requests; document this.
- `_drain` must be re-entrancy-safe. If a synchronous method triggers a nested
  Rust call that wakes again, the nested `_onWake` must not recurse into a second
  `_drain` concurrently on the same isolate; guard with a `bool _draining`.
- Errors thrown by decode must still call `complete` for that `call_id`, otherwise
  the Rust waiting side hangs until timeout.

## 7. Lifetime and shutdown

- The owning isolate must be **the isolate that created the callback objects**
  and must stay alive and pumping until Rust has dropped every retained callback.
  Mark the listener `keepIsolateAlive = true` while any route exists, mirroring
  `src/gen/dispatch/dart.dart.txt`.
- Killing the isolate while Rust still holds a callback handle invalidates the
  route: pending requests must fail fast (timeout or explicit error), never block
  forever. Rust-side waiters use `wait_timeout` with a configurable deadline.
- Graceful shutdown protocol:
  1. Dart stops accepting new Dart->Rust work that can enqueue callbacks.
  2. Drain the queue until empty and no pending `call_id` remains.
  3. Rust confirms zero live callback handles.
  4. Dart sets `keepIsolateAlive = false`, closes the listener, frees the registry.
  Expose this as a `closeAsyncCallbackBridge()` returning `bool` (like
  `closeCallbackDispatcher`).
- Request buffers: Rust allocates, Dart frees after decode.
  Response buffers: Dart allocates, Rust frees after resolve.

## 8. Isolate model

v1 contract: **one owning isolate per process per component.** The existing
dispatcher already warns that UniFFI installs callback vtables process-wide; this
design instead uses per-isolate handle registries plus a process-wide route table
keyed by `(endpoint, handle)`, allowing multiple isolates to allocate local handle
`1` safely. Multi-owner support is a v2 item; document the single-owner contract
loudly.

## 9. Relationship to existing `callback_dispatch`

- Keep it a **separate opt-in flag** (e.g. `async_callback_dispatch = true`) so
  the existing synchronous dispatcher's behaviour and ABI hash are untouched.
- Shared ideas to reuse: waker registration, ABI hash validation between bindings
  and companion, argument-rollback on failed lowering, graceful close.
- Do **not** mix the two modes for the same component in one process (UniFFI
  installs callback vtables process-wide).

## 10. Failure modes and diagnostics

- Failing `set_waker` (null pointer) -> generation/init `StateError`.
- `complete` for an unknown `call_id` -> ignore and log (late completion after
  timeout).
- `poll` called by a non-owner isolate -> reject (endpoint check) to avoid
  stealing requests.
- Panic in a sync method -> `complete(call_id, 2, ...)`; never unwind across FFI.
- Request queue at its hard upper bound -> reject at `enqueue`, never drop
  silently: a `fn` method returns an error `RustCallStatus`, an `async` method
  resolves its future with an error. Rejection is immediate (no blocking wait), so
  a stalled or dead consumer cannot wedge a producer thread.

## 11. Validation plan (fixture matrix)

Reuse the shape of `fixtures/callback-thread-relay` but add async and object
coverage:

| Case | Expectation |
| --- | --- |
| sync trait method from long-lived Rust timer thread | returns value, no abort |
| async trait method from long-lived Rust thread | future resolves |
| mixed sync+async methods, same trait | both work |
| trait + ordinary `struct` object in one component | both usable |
| concurrent workers (N threads) invoking callbacks | no lost/duplicated completions |
| retained callback between native calls | still callable |
| nested callback (trait method re-enters Rust) | no deadlock (documented limits) |
| dart error from sync/async method | Rust receives error status |
| stale handle after isolate teardown | completes with error / times out, no hang |
| graceful close | drains, rejects late work, frees registry |

Deadlock regression test: the section 2 "Dart sync FFI -> Rust worker -> sync
Dart callback" shape must be **documented as unsupported for sync methods**, and
the async variant must pass.

## 12. Open questions

Settled (recorded as the plan's "Decisions frozen before Phase 1"):

- **Payload codec:** reuse uniffi's existing per-method serialization through
  `RustBuffer` and `FfiConverter*`. No custom format.
- **Method dispatch:** `method_index` against a generation-time table; reordering
  changes the ABI hash and fails at init.
- **Sync-waiter timeout:** fixed default 5s, configurable.
- **Isolate count:** single owner per process per component in v1.

Still open (does not block Phase 1):

- Whether `async` completion should also be cancellable when the Rust future is
  dropped.
- Whether to fold this into the existing dispatcher later (one companion library)
  or keep two libraries.
