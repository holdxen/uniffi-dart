// Phase 1 probe: request/response bridge driven from the owning isolate.
//
// Rust enqueues requests and wakes us through a NativeCallable.listener. We drain
// the queue, run the "trait" methods, and post results back with ab_complete.
// Calls already on this isolate use the isolate-local pointer directly (Rust
// decides), so this side only has to answer requests.

import 'dart:ffi';
import 'dart:io';

import 'package:ffi/ffi.dart';

// --- Wire types --------------------------------------------------------------

final class AbRequest extends Struct {
  @Uint64()
  external int callId;
  @Uint64()
  external int handle;
  @Uint32()
  external int method;
  @Uint32()
  external int flags;
  @Uint64()
  external int arg;
}

// --- The callback object the Rust side "calls" -------------------------------

class Sink {
  int bytesCalls = 0;

  /// Synchronous method: returns arg + 1, throws on 0, and re-enters Rust on 99.
  int bytes(int arg) {
    bytesCalls++;
    if (arg == 0) {
      throw StateError('zero is rejected');
    }
    if (arg == 99) {
      final status = calloc<Int32>();
      try {
        final inner = globalBridge!.reenter(1, 5, status);
        if (status.value != 0) {
          throw StateError('reenter failed: ${status.value}');
        }
        return inner + 1;
      } finally {
        calloc.free(status);
      }
    }
    return arg + 1;
  }

  /// Async method: returns arg + 2 after yielding, throws on 0.
  Future<int> checked(int arg) async {
    await Future<void>.delayed(const Duration(microseconds: 200));
    if (arg == 0) {
      throw StateError('zero is rejected');
    }
    return arg + 2;
  }
}

final Sink sink = Sink();
final Map<int, Sink> handles = {1: sink};
bool paused = false;
Bridge? globalBridge;

/// Isolate-local callback pointer (equivalent to Pointer.fromFunction). Legal
/// only on this isolate's thread; Rust must not call it from a worker.
int directCallback(int handle, int arg) => sink.bytes(arg);

// --- Native bindings ---------------------------------------------------------

typedef _CreateNative = Uint64 Function(
  Pointer<NativeFunction<Void Function()>> wake,
  Pointer<Void> api,
);
typedef _CreateDart = int Function(
  Pointer<NativeFunction<Void Function()>> wake,
  Pointer<Void> api,
);

typedef _SetDirectNative = Void Function(
  Pointer<NativeFunction<Uint64 Function(Uint64, Uint64)>> f,
);
typedef _SetDirectDart = void Function(
  Pointer<NativeFunction<Uint64 Function(Uint64, Uint64)>> f,
);

typedef _PollNative = Int32 Function(Pointer<AbRequest> out);
typedef _PollDart = int Function(Pointer<AbRequest> out);

typedef _CompleteNative = Void Function(Uint64 callId, Int32 status, Uint64 value);
typedef _CompleteDart = void Function(int callId, int status, int value);

typedef _OnOwnerNative = Uint64 Function(Uint64, Uint64, Pointer<Int32>);
typedef _OnOwnerDart = int Function(int, int, Pointer<Int32>);

typedef _DeadlockNative = Uint64 Function(Uint64, Pointer<Int32>);
typedef _DeadlockDart = int Function(int, Pointer<Int32>);

typedef _StartWorkerNative = Int32 Function(Uint32, Uint64, Uint64);
typedef _StartWorkerDart = int Function(int, int, int);

typedef _ParallelNative = Int32 Function(Uint64, Uint64);
typedef _ParallelDart = int Function(int, int);

typedef _U64Native = Uint64 Function();
typedef _U64Dart = int Function();

class Bridge {
  final DynamicLibrary lib;

  late final _CreateDart create = lib.lookupFunction<_CreateNative, _CreateDart>('ab_create');
  late final _SetDirectDart setDirect =
      lib.lookupFunction<_SetDirectNative, _SetDirectDart>('ab_set_direct');
  late final _PollDart poll = lib.lookupFunction<_PollNative, _PollDart>('ab_poll');
  late final _CompleteDart complete =
      lib.lookupFunction<_CompleteNative, _CompleteDart>('ab_complete');
  late final _OnOwnerDart callOnOwner =
      lib.lookupFunction<_OnOwnerNative, _OnOwnerDart>('ab_call_on_owner');
  late final _OnOwnerDart invokeForced =
      lib.lookupFunction<_OnOwnerNative, _OnOwnerDart>('ab_invoke_forced');
  late final _OnOwnerDart reenter =
      lib.lookupFunction<_OnOwnerNative, _OnOwnerDart>('ab_reenter');
  late final _DeadlockDart deadlockShape =
      lib.lookupFunction<_DeadlockNative, _DeadlockDart>('ab_deadlock_shape');
  late final _StartWorkerDart startWorker =
      lib.lookupFunction<_StartWorkerNative, _StartWorkerDart>('ab_start_worker');
  late final _ParallelDart startParallel =
      lib.lookupFunction<_ParallelNative, _ParallelDart>('ab_start_parallel');
  late final void Function() stopWorker =
      lib.lookupFunction<Void Function(), void Function()>('ab_stop_worker');
  late final void Function(int) setTimeoutMs =
      lib.lookupFunction<Void Function(Uint64), void Function(int)>('ab_set_timeout_ms');
  late final _U64Dart ok = lib.lookupFunction<_U64Native, _U64Dart>('ab_ok');
  late final _U64Dart err = lib.lookupFunction<_U64Native, _U64Dart>('ab_err');
  late final _U64Dart timeouts = lib.lookupFunction<_U64Native, _U64Dart>('ab_timeouts');
  late final _U64Dart directHits = lib.lookupFunction<_U64Native, _U64Dart>('ab_direct_hits');

  late final NativeCallable<Void Function()> _wake;
  late final Pointer<NativeFunction<Uint64 Function(Uint64, Uint64)>> _direct;

  Bridge(this.lib);

  bool start() {
    _wake = NativeCallable<Void Function()>.listener(drain);
    _direct = Pointer.fromFunction<Uint64 Function(Uint64, Uint64)>(directCallback, 0);
    final rc = create(_wake.nativeFunction, NativeApi.initializeApiDLData);
    if (rc != 1) {
      _wake.close();
      return false;
    }
    setDirect(_direct);
    globalBridge = this;
    return true;
  }

  void drain() {
    if (paused) return;
    final req = calloc<AbRequest>();
    try {
      while (poll(req) == 1) {
        dispatch(req.ref.callId, req.ref.handle, req.ref.method, req.ref.arg);
      }
    } finally {
      calloc.free(req);
    }
  }

  void dispatch(int callId, int handle, int method, int arg) {
    final target = handles[handle];
    if (target == null) {
      complete(callId, 2, 0); // stale handle
      return;
    }
    if (method == 0) {
      try {
        complete(callId, 0, target.bytes(arg));
      } catch (_) {
        complete(callId, 1, 0);
      }
    } else {
      target.checked(arg).then(
        (v) => complete(callId, 0, v),
        onError: (_) => complete(callId, 1, 0),
      );
    }
  }
}

Future<void> _waitFor(bool Function() condition, int timeoutMs) async {
  final deadline = DateTime.now().add(Duration(milliseconds: timeoutMs));
  while (!condition()) {
    if (DateTime.now().isAfter(deadline)) return;
    await Future<void>.delayed(const Duration(milliseconds: 2));
  }
}

Never _fail(String message) => throw StateError(message);

Future<void> main(List<String> args) async {
  final libPath = args[0];
  final caseName = args[1];
  final bridge = Bridge(DynamicLibrary.open(libPath));
  if (!bridge.start()) {
    _fail('ab_create failed: VM did not report isolate ownership');
  }

  switch (caseName) {
    case 'worker-sync':
      bridge.setTimeoutMs(5000);
      bridge.startWorker(0, 20, 5);
      await _waitFor(() => bridge.ok() >= 20, 10000);
      if (bridge.ok() < 20) _fail('sync worker: ok=${bridge.ok()}');
      if (bridge.err() != 0) _fail('sync worker: err=${bridge.err()}');
      bridge.stopWorker();

    case 'worker-async':
      bridge.setTimeoutMs(5000);
      bridge.startWorker(1, 20, 5);
      await _waitFor(() => bridge.ok() >= 20, 10000);
      if (bridge.ok() < 20) _fail('async worker: ok=${bridge.ok()}');
      if (bridge.err() != 0) _fail('async worker: err=${bridge.err()}');
      bridge.stopWorker();

    case 'owner-direct':
      final status = calloc<Int32>();
      try {
        final value = bridge.callOnOwner(1, 41, status);
        if (status.value != 0) _fail('owner-direct: status=${status.value}');
        if (value != 42) _fail('owner-direct: value=$value');
        if (bridge.directHits() < 1) _fail('owner-direct: inline path not taken');
      } finally {
        calloc.free(status);
      }

    case 'error':
      bridge.setTimeoutMs(5000);
      bridge.startWorker(0, 5, 0); // arg 0 makes the Dart method throw
      await _waitFor(() => bridge.err() >= 5, 10000);
      if (bridge.err() < 5) _fail('error: err=${bridge.err()}');
      bridge.stopWorker();

    case 'parallel':
      bridge.setTimeoutMs(5000);
      bridge.startParallel(8, 10);
      await _waitFor(() => bridge.ok() >= 80, 20000);
      if (bridge.ok() < 80) _fail('parallel: ok=${bridge.ok()}');
      if (bridge.err() != 0) _fail('parallel: err=${bridge.err()}');

    case 'timeout':
      bridge.setTimeoutMs(300);
      final status = calloc<Int32>();
      try {
        // Blocks this isolate, so nothing drains: Rust must time out, not hang.
        bridge.invokeForced(1, 41, status);
        if (status.value != 4) _fail('timeout: status=${status.value}');
        if (bridge.timeouts() < 1) _fail('timeout: not recorded');
      } finally {
        calloc.free(status);
      }

    case 'retained':
      bridge.setTimeoutMs(5000);
      bridge.startWorker(0, 5, 20);
      await _waitFor(() => bridge.ok() >= 5, 10000);
      if (bridge.ok() < 5) _fail('retained: first batch ok=${bridge.ok()}');
      bridge.stopWorker();
      bridge.startWorker(0, 5, 20);
      await _waitFor(() => bridge.ok() >= 10, 10000);
      if (bridge.ok() < 10) _fail('retained: second batch ok=${bridge.ok()}');
      bridge.stopWorker();

    case 'stale':
      bridge.setTimeoutMs(2000);
      handles.remove(1);
      try {
        bridge.startWorker(0, 5, 5);
        await _waitFor(() => bridge.err() >= 5, 10000);
        if (bridge.err() < 5) _fail('stale: err=${bridge.err()}');
      } finally {
        handles[1] = sink;
        bridge.stopWorker();
      }

    case 'reentrant':
      bridge.setTimeoutMs(5000);
      final status = calloc<Int32>();
      try {
        final value = bridge.callOnOwner(1, 99, status);
        if (status.value != 0) _fail('reentrant: status=${status.value}');
        if (value != 7) _fail('reentrant: value=$value');
        if (bridge.directHits() < 2) _fail('reentrant: inline count=${bridge.directHits()}');
      } finally {
        calloc.free(status);
      }

    case 'stalled':
      bridge.setTimeoutMs(300);
      paused = true;
      try {
        bridge.startWorker(0, 3, 10);
        await _waitFor(() => bridge.err() >= 3, 15000);
        if (bridge.err() < 3) _fail('stalled: err=${bridge.err()}');
      } finally {
        paused = false;
        bridge.stopWorker();
      }

    case 'deadlock-shape':
      bridge.setTimeoutMs(300);
      final status = calloc<Int32>();
      try {
        final value = bridge.deadlockShape(41, status);
        if (status.value != 4) _fail('deadlock-shape: status=${status.value}');
        if (value != 0) _fail('deadlock-shape: value=$value');
      } finally {
        calloc.free(status);
      }

    case 'stress':
      bridge.setTimeoutMs(5000);
      bridge.startParallel(16, 20);
      await _waitFor(() => bridge.ok() >= 320, 60000);
      if (bridge.ok() < 320) _fail('stress: ok=${bridge.ok()}');
      if (bridge.err() != 0) _fail('stress: err=${bridge.err()}');

    default:
      _fail('unknown case: $caseName');
  }

  print('PASS $caseName');
  exit(0);
}
