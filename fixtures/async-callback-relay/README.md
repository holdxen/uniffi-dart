# async-callback-relay (Phase 4)

A legacy `callback_interface` with a sync (`bytes`) and an async (`delayed`) method,
invoked from long-lived Rust threads through the callback dispatcher. This is the
case uniffi 0.33 supports for async (`export(foreign)` traits cannot have async
methods).

Run:

```sh
python3 probe/run.py
```

Both cases pass:

- `async-background`: Rust spawns a thread, `block_on(delayed(7))`; Dart returns
  107.
- `sync-background`: Rust spawns a thread, calls `bytes([9])`; Dart returns 1.

This fixture caught a real bug: the Rust future is dropped on the worker thread,
and the generated `free` callback was isolate-local (`Pointer.fromFunction`),
which crashed in `ForeignFutureDroppedCallbackStruct::drop`. Generating it from
`NativeCallable.listener` makes the drop notification cross-thread safe. The
`outReturn` pointer staying on the caller's stack is fine because the dispatcher
synchronises the handoff.
