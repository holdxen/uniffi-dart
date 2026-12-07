#!/usr/bin/env python3
"""Build and run the Phase 4 async callback_interface probe."""
import argparse
import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--dart", default="dart")
parser.add_argument("--case", default=None)
args = parser.parse_args()

fixture = Path(__file__).resolve().parents[1]
workspace = fixture.parents[1]
target = workspace / "target" / "async-callback-relay"
env = dict(os.environ, CARGO_TARGET_DIR=str(target))

print("build fixture:", flush=True)
subprocess.run(["cargo", "build"], cwd=fixture, check=True, env=env)

suffix = ".dll" if os.name == "nt" else (".dylib" if platform.system() == "Darwin" else ".so")
prefix = "" if os.name == "nt" else "lib"
library = target / "debug" / (prefix + "async_callback_relay" + suffix)

print("build generator:", flush=True)
subprocess.run(
    ["cargo", "build", "-p", "uniffi-dart", "--features", "binary"],
    cwd=workspace,
    check=True,
    env=env,
)
generator = target / "debug" / ("uniffi_bindgen_dart.exe" if os.name == "nt" else "uniffi_bindgen_dart")

package = target / "package"
if package.exists():
    shutil.rmtree(package)
package.mkdir(parents=True)
config = package / "uniffi.toml"
config.write_text(
    '[defaults.bindings.dart]\npackage_name = "async_relay"\n'
    'cdylib_name = "async_callback_relay"\ncallback_dispatch = true\n'
)

print("generate:", flush=True)
subprocess.run(
    [str(generator), str(library), "--out-dir", str(package), "--config", str(config), "--no-format"],
    check=True,
    env=env,
)

print("companion build:", flush=True)
subprocess.run(
    ["cargo", "build", "--manifest-path", str(package / "uniffi_dispatch" / "Cargo.toml")],
    check=True,
    env=env,
)
companion = target / "debug" / (prefix + "async_callback_relay_dart_dispatch" + suffix)

shutil.copyfile(library, package / library.name)
shutil.copyfile(companion, package / companion.name)
shutil.copyfile(fixture / "probe" / "main.dart", package / "probe.dart")
(package / "pubspec.yaml").write_text(
    "name: async_relay\nenvironment:\n  sdk: '>=3.10.0 <4.0.0'\n"
    "dependencies:\n  ffi: ^2.0.1\n  hooks: any\n  code_assets: any\n"
)
(package / "hook").mkdir(exist_ok=True)
(package / "hook" / "build.dart").write_text(
    """import 'package:hooks/hooks.dart';
import 'package:code_assets/code_assets.dart';
void main(List<String> args) async {
  await build(args, (input, output) async {
    for (final entry in <String, String>{
      'uniffi:async_callback_relay': '@LIBRARY@',
      'uniffi:async_callback_relay_dispatch': '@COMPANION@',
    }.entries) {
      output.assets.code.add(CodeAsset(package: input.packageName, name: entry.key,
        linkMode: DynamicLoadingBundled(), file: input.packageRoot.resolve(entry.value)));
    }
  });
}
""".replace("@LIBRARY@", library.name).replace("@COMPANION@", companion.name)
)

print("pub get:", flush=True)
subprocess.run([args.dart, "pub", "get", "--offline"], cwd=package, check=True, env=env)

cases = [args.case] if args.case else ["async-background", "sync-background"]
failed = False
for case in cases:
    print(f"case {case}:", flush=True)
    result = subprocess.run(
        [args.dart, "run", "probe.dart", case],
        cwd=package,
        capture_output=True,
        text=True,
        timeout=120,
    )
    sys.stdout.write(result.stdout)
    if result.returncode != 0 or f"PASS {case}" not in result.stdout:
        sys.stderr.write(result.stderr)
        print(f"FAIL {case}", file=sys.stderr)
        failed = True

if failed:
    sys.exit(1)
print("all async callback cases passed")
