# Callback dispatch example

A minimal, runnable example of calling a Dart-implemented trait from a long-lived
Rust background thread, including an `async` method.

Run it:

```sh
python3 docs/examples/callback-dispatch/run.py
```

Expected output:

```
background result = 35
PASS callback-dispatch example
```

## What it demonstrates

- A legacy `callback_interface` (`Greeter`) with one sync and one async method.
- Dart implements it and hands it to Rust.
- Rust spawns a long-lived thread that calls both methods, including `block_on`
  on the async one.
- No `Cannot invoke native callback outside an isolate` crash.

## 1. Rust side

`rust/src/lib.rs`:

```rust
#[uniffi::export(callback_interface)]
#[async_trait::async_trait]
pub trait Greeter: Send + Sync {
    fn greet(&self, name: String) -> String;
    async fn greet_async(&self, name: String) -> String;
}
```

Two rules:

- **Async needs `callback_interface`.** uniffi 0.33 does not support `async fn` in
  `#[uniffi::export(foreign)]` / `with_foreign` traits; it fails to compile.
- **Add `#[async_trait]`** so the trait stays dyn-compatible.

## 2. Generation config

With uniffi 0.33, `--config` is a *global* config. Flat per-language tables go
under `[defaults.bindings.dart]` (or `[crates.<name>.bindings.dart]`):

```toml
[defaults.bindings.dart]
package_name = "greeter_example"
cdylib_name = "greeter_example"
callback_dispatch = true
```

The old `[bindings.dart]` shape is silently ignored, which leaves
`callback_dispatch` off and reintroduces the cross-thread crash.

## 3. Build the companion

Generation emits `uniffi_dispatch/` next to the Dart bindings. Build it for the
same target as the main library:

```sh
cargo build --manifest-path <out>/uniffi_dispatch/Cargo.toml
```

## 4. Package two native assets

Register both the original library and the companion in your Native Assets hook:

```dart
output.assets.code.add(CodeAsset(
  package: input.packageName,
  name: 'uniffi:greeter_example',
  linkMode: DynamicLoadingBundled(),
  file: input.packageRoot.resolve('libgreeter_example.dylib'),
));
output.assets.code.add(CodeAsset(
  package: input.packageName,
  name: 'uniffi:greeter_example_dispatch',
  linkMode: DynamicLoadingBundled(),
  file: input.packageRoot.resolve('libgreeter_example_dispatch.dylib'),
));
```

Asset names are `<original>` and `<original>_dispatch`.

## 5. Dart side

```dart
class MyGreeter implements Greeter {
  @override
  String greet(String name) => 'Hello, $name!';

  @override
  Future<String> greetAsync(String name) async {
    await Future<void>.delayed(const Duration(milliseconds: 5));
    return 'Hello async, $name!';
  }
}

register(greeter: MyGreeter());
startBackground();
```

Keep the owning isolate's event loop running (`await Future.delayed(...)`, or a
Flutter app's normal frame loop) so the dispatcher can deliver callbacks back to
it.

## Gotchas

- **Do not use `Isolate.run`, `compute`, or hot restart** for an isolate that owns
  callbacks; killing it while Rust retains callbacks invalidates native pointers.
- **Close when done**:
  `while (!closeCallbackDispatcher()) { await Future.delayed(const Duration(milliseconds: 1)); }`
- **64-bit only**; Flutter Android must exclude `armeabi-v7a` for now.
- **One owning isolate per process per component.**
- Async Rust *functions* (Dart -> Rust async) are not covered by this mode; only
  async callbacks are.
