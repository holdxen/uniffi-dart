#!/usr/bin/env python3
"""Build and run the Phase 1 async callback bridge prototype."""
import argparse
import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--dart", default="dart")
parser.add_argument("--case", default=None, help="run a single case")
args = parser.parse_args()

fixture = Path(__file__).resolve().parents[1]
target = fixture / "target"
env = dict(os.environ)

print("build:", flush=True)
subprocess.run(["cargo", "build"], cwd=fixture, check=True, env=env)

suffix = ".dll" if os.name == "nt" else (".dylib" if platform.system() == "Darwin" else ".so")
prefix = "" if os.name == "nt" else "lib"
library = target / "debug" / (prefix + "async_callback_probe" + suffix)
if not library.exists():
    sys.exit(f"library not found: {library}")

package = target / "dart_probe"
if package.exists():
    shutil.rmtree(package)
package.mkdir(parents=True)
for name in ("pubspec.yaml", "main.dart"):
    shutil.copyfile(fixture / "probe" / name, package / name)

print("pub get:", flush=True)
subprocess.run([args.dart, "pub", "get", "--offline"], cwd=package, check=True, env=env)

cases = [args.case] if args.case else [
    "worker-sync",
    "worker-async",
    "owner-direct",
    "error",
    "parallel",
    "timeout",
    "retained",
    "stale",
    "reentrant",
    "stalled",
    "deadlock-shape",
    "stress",
]

failed = False
for case in cases:
    print(f"case {case}:", flush=True)
    result = subprocess.run(
        [args.dart, "run", "main.dart", str(library), case],
        cwd=package,
        capture_output=True,
        text=True,
        timeout=180,
    )
    sys.stdout.write(result.stdout)
    if result.returncode != 0 or f"PASS {case}" not in result.stdout:
        sys.stderr.write(result.stderr)
        print(f"FAIL {case}", file=sys.stderr)
        failed = True

if failed:
    sys.exit(1)
print("all prototype cases passed")
