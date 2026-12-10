#!/usr/bin/env python3
"""Keep the Phira Pro activation gate out of this fork.

Upstream ships a startup activation / device authorization gate (`phira/src/license*`).
This fork removed it. After merging upstream, run:

    python3 scripts/strip_activation_gate.py          # remove gate files, then verify
    python3 scripts/strip_activation_gate.py --check  # only verify (used by CI)

Removal is idempotent. Verification fails (exit 1) and lists every line that still
refers to the gate, so a new upstream hook is caught before it reaches a build.

A built artifact can be scanned too, which catches a gate that reached the binary
through a path the source scan does not model:

    python3 scripts/strip_activation_gate.py --artifact app-release.apk
    python3 scripts/strip_activation_gate.py --artifact phira-main
"""

import io
import re
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Files that exist only to implement the gate (paths relative to the repo root).
GATE_PATHS = [
    "phira/src/license.rs",
    "phira/src/license",
    "phira-android/app/src/main/java/org/flos/phirapro/LicenseDevice.java",
]
GATE_GLOBS = ["phira/locales/*/license.ftl"]

# Anything that would re-wire the gate into the app or the build. Each alternative covers a
# reintroduction form an upstream merge can plausibly use, not just the spelling upstream
# happens to use today: `mod license` at any visibility, an aliased `use`, a `#[path]` or
# `include!` that pulls the file in under another name, and the fluent template registration.
FORBIDDEN = re.compile(
    r"license::"
    r"|\bmod\s+license\b"
    r"|\buse\s+(?:crate|super|self)::license\b"
    r"|#\[path\s*=\s*\"[^\"]*license"
    r"|include(?:_str|_bytes)?!\s*\(\s*\"[^\"]*license"
    r"|tl_file!\s*\(\s*\"license\""
    r"|PHIRA_PRO_LICENSE"
    r"|\bLicenseDevice\b"
    r"|\blicenseDeviceSeed\b|\blicensePlatformId\b"
    r"|license-test-ca|license/production-key"
)
SCANNED_SUFFIXES = {
    ".rs", ".toml", ".gradle", ".java", ".yml", ".yaml", ".py", ".sh", ".kt", ".xml", ".pro",
    ".ftl", ".json", ".txt", ".properties", ".c", ".cc", ".cpp", ".h", ".hpp", ".kts", ".xcconfig",
}
SKIPPED_DIRS = {".git", "target", "build", "node_modules", "superpowers"}
# The guard's own tests spell out every forbidden form on purpose; scanning them would make the
# check fail on itself. Their fixtures are treated the same way, so both live under this directory.
SKIPPED_PATHS = {"scripts/tests"}
SELF = Path(__file__).resolve()

# Literals the removed gate leaves behind in a compiled artifact. Sources are stripped and
# obfuscated, so these are the runtime strings, URLs, file names and method names a
# reintroduced gate would still carry into `libphira.so`, `classes.dex` or `phira-main`.
# Ordinary licence notices ("MIT License", "Apache License 2.0") must not appear here.
ARTIFACT_MARKERS = [
    "pro-authorization.json",
    "/api/v1/license",
    "pro.phira.license",
    "device-key-v1",
    "license-device-v1",
    "LicenseDevice",
    "licenseDeviceSeed",
    "licensePlatformId",
    "license-test-ca.pem",
    "license/production-key.txt",
]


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
        relative = path.relative_to(ROOT).as_posix()
        if any(relative == skipped or relative.startswith(skipped + "/") for skipped in SKIPPED_PATHS):
            continue
        try:
            lines = path.read_text(encoding="utf-8").splitlines()
        except UnicodeDecodeError:
            continue
        for number, line in enumerate(lines, 1):
            if FORBIDDEN.search(line):
                problems.append(f"{relative}:{number}: {line.strip()}")
    for rel in GATE_PATHS:
        if (ROOT / rel).exists():
            problems.append(f"{rel}: gate file is still present")
    for pattern in GATE_GLOBS:
        problems.extend(f"{p.relative_to(ROOT).as_posix()}: gate file is still present" for p in ROOT.glob(pattern))
    return problems


def scan_bytes(member: str, data: bytes) -> list[str]:
    """Return one problem line per gate marker found in `data`, tagged with `member`."""
    return [f"{member}: artifact contains {marker!r}" for marker in ARTIFACT_MARKERS
            if marker.encode("utf-8") in data]


def scan_artifact(path: Path) -> list[str]:
    """Return the gate markers left in a built artifact, which may be a ZIP container or a bare binary."""
    if not path.is_file():
        return [f"{path}: artifact is missing"]
    if zipfile.is_zipfile(path):
        problems = []
        with zipfile.ZipFile(path) as archive:
            for info in archive.infolist():
                if info.is_dir():
                    continue
                with archive.open(info) as handle:
                    problems.extend(scan_bytes(f"{path.name}!{info.filename}", handle.read()))
        return problems
    return scan_bytes(path.name, path.read_bytes())


def main(argv: list[str] | None = None) -> int:
    arguments = sys.argv[1:] if argv is None else list(argv)
    if "--artifact" in arguments:
        index = arguments.index("--artifact")
        if index + 1 >= len(arguments):
            print("usage: strip_activation_gate.py --artifact PATH", file=sys.stderr)
            return 1
        artifact = Path(arguments[index + 1])
        problems = scan_artifact(artifact)
        if problems:
            print("\nActivation gate found in the built artifact:", file=sys.stderr)
            print("\n".join(problems), file=sys.stderr)
            return 1
        print(f"activation gate: absent from {artifact}")
        return 0
    if "--check" not in arguments:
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
