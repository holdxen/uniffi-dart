# async-callback-relay (Phase 4 evidence)

This fixture reproduces the limitation that blocks async callback dispatch. It is
**expected to crash**, so it is not wired into the workspace test suite.

What happens:

- A legacy `callback_interface` with a sync (`bytes`) and an async (`delayed`)
  method is invoked from a long-lived Rust thread.
- uniffi's async callback passes `outReturn: *mut UniffiForeignFuture` pointing at
  the **calling thread's stack**.
- The existing dispatcher forwards the whole call (including that pointer) to the
  owning isolate, which writes through it from another thread — undefined
  behaviour. The observed failure is a crash in
  `ForeignFutureDroppedCallbackStruct::drop` during `foreign_async_call`.

Reproduce:

```sh
python3 probe/run.py --case async-background
```

A working async path needs a dedicated proxy that keeps the foreign-future
bookkeeping on the Rust side (pending entry keyed by `call_id`) and lets Dart
`complete` it, instead of forwarding `outReturn`. The sync method in the same
fixture works; only async needs the new path.
