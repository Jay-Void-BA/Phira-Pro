#!/usr/bin/env python3
"""Keep the Phira Pro activation gate out of this fork.

Upstream ships a startup activation / device authorization gate (`phira/src/license*`).
This fork removed it. After merging upstream, run:

    python3 scripts/strip_activation_gate.py          # remove gate files, then verify
    python3 scripts/strip_activation_gate.py --check  # only verify (used by CI)

Removal is idempotent. Verification fails (exit 1) and lists every line that still
refers to the gate, so a new upstream hook is caught before it reaches a build.
"""

import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Files that exist only to implement the gate (paths relative to the repo root).
GATE_PATHS = [
    "phira/src/license.rs",
    "phira/src/license",
    "phira-android/app/src/main/java/org/flos/phirapro/LicenseDevice.java",
]
GATE_GLOBS = ["phira/locales/*/license.ftl"]

# Anything that would re-wire the gate into the app or the build.
FORBIDDEN = re.compile(
    r"license::|^\s*mod license\b|PHIRA_PRO_LICENSE|LicenseDevice|licenseDeviceSeed"
    r"|licensePlatformId|license-test-ca|tl_file!\(\"license\"\)"
)
SCANNED_SUFFIXES = {".rs", ".toml", ".gradle", ".java", ".yml", ".yaml", ".py", ".sh", ".kt", ".xml", ".pro"}
SKIPPED_DIRS = {".git", "target", "build", "node_modules", "superpowers"}
SELF = Path(__file__).resolve()


def git(*args: str) -> None:
    subprocess.run(["git", *args], cwd=ROOT, check=False, capture_output=True)


def remove_gate_files() -> None:
    targets = [ROOT / p for p in GATE_PATHS]
    for pattern in GATE_GLOBS:
        targets.extend(ROOT.glob(pattern))
    for target in targets:
        if not target.exists():
            continue
        rel = target.relative_to(ROOT).as_posix()
        # `git rm` also settles modify/delete conflicts left by a merge.
        git("rm", "-rf", "--quiet", "--ignore-unmatch", "--", rel)
        if target.is_dir():
            shutil.rmtree(target, ignore_errors=True)
        else:
            target.unlink(missing_ok=True)
        print(f"removed {rel}")


def find_leftovers() -> list[str]:
    problems = []
    for path in ROOT.rglob("*"):
        if not path.is_file() or path.resolve() == SELF or path.suffix not in SCANNED_SUFFIXES:
            continue
        if SKIPPED_DIRS & set(path.relative_to(ROOT).parts):
            continue
        try:
            lines = path.read_text(encoding="utf-8").splitlines()
        except UnicodeDecodeError:
            continue
        for number, line in enumerate(lines, 1):
            if FORBIDDEN.search(line):
                problems.append(f"{path.relative_to(ROOT).as_posix()}:{number}: {line.strip()}")
    for rel in GATE_PATHS:
        if (ROOT / rel).exists():
            problems.append(f"{rel}: gate file is still present")
    for pattern in GATE_GLOBS:
        problems.extend(f"{p.relative_to(ROOT).as_posix()}: gate file is still present" for p in ROOT.glob(pattern))
    return problems


def main() -> int:
    if "--check" not in sys.argv[1:]:
        remove_gate_files()
    problems = find_leftovers()
    if problems:
        print("\nActivation gate references remain; remove them by hand:", file=sys.stderr)
        print("\n".join(problems), file=sys.stderr)
        return 1
    print("activation gate: absent")
    return 0


if __name__ == "__main__":
    sys.exit(main())
