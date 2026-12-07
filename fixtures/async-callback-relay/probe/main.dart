// Phase 4 probe: a legacy callback_interface with a sync and an async method,
// invoked from long-lived Rust threads through the callback dispatcher.

import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'async_callback_relay.dart';

void check(bool value, String message) {
  if (!value) throw StateError(message);
}

class MySink implements AsyncSink {
  @override
  Future<int> delayed(int value) async {
    await Future<void>.delayed(const Duration(milliseconds: 10));
    return value + 100;
  }

  @override
  int bytes(Uint8List value) => value.length;
}

Future<void> waitFor(bool Function() condition, int timeoutMs) async {
  final deadline = DateTime.now().add(Duration(milliseconds: timeoutMs));
  while (!condition()) {
    check(DateTime.now().isBefore(deadline), 'timed out waiting');
    await Future<void>.delayed(const Duration(milliseconds: 2));
  }
}

Future<void> main(List<String> args) async {
  final mode = args.single;
  final sink = MySink();
  switch (mode) {
    case 'async-background':
      check(saveSink(sink: sink), 'save failed');
      fireAsyncBackground();
      await waitFor(() => relayAsyncResult() != 0, 5000);
      check(relayAsyncResult() == 107, 'async result ${relayAsyncResult()}');
    case 'sync-background':
      check(saveSink(sink: sink), 'save failed');
      fireSyncBackground();
      await waitFor(() => relaySyncResult() != 0, 5000);
      check(relaySyncResult() == 1, 'sync result ${relaySyncResult()}');
    default:
      throw ArgumentError(mode);
  }
  print('PASS $mode');
  exit(0);
}
