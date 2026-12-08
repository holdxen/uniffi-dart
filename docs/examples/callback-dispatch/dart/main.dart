// Dart side of the callback-dispatch example.
//
// Generate the bindings first (see ../run.py). The import below is the generated
// component file, which sits next to this script in the generated package.

import 'dart:io';

import 'greeter_example.dart';

class MyGreeter implements Greeter {
  @override
  String greet(String name) => 'Hello, $name!';

  @override
  Future<String> greetAsync(String name) async {
    await Future<void>.delayed(const Duration(milliseconds: 5));
    return 'Hello async, $name!';
  }
}

Future<void> main() async {
  // Hand a Dart implementation to Rust.
  register(greeter: MyGreeter());

  // Rust starts a long-lived thread that calls greet() and greetAsync().
  startBackground();

  // Between calls, Dart keeps its event loop running so the dispatcher can carry
  // callbacks back to this isolate.
  final deadline = DateTime.now().add(const Duration(seconds: 5));
  while (result() == 0) {
    if (DateTime.now().isAfter(deadline)) {
      throw StateError('timed out waiting for the background result');
    }
    await Future<void>.delayed(const Duration(milliseconds: 10));
  }

  print('background result = ${result()}');
  print('PASS callback-dispatch example');
  exit(0);
}
