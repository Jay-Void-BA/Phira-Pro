#!/usr/bin/env python3
"""Keep the APK signature fingerprint in `ApkSignatureVerifier.java` in sync with the signing keystore.

This fork keeps the upstream APK signature check (the app exits when the APK is not signed by the
expected certificate) and signs with its own key, so the SHA-256 fingerprint compiled into
`ApkSignatureVerifier.java` must be the one CI signs with. Doing that by hand breaks whenever the
keystore is rotated or an upstream merge brings a different fingerprint back, and the result is an
APK that kills itself on launch.

Sync the constant from the keystore (rewrites the source, or only compares with `--check`):

    python3 scripts/sync_apk_signature.py --keystore release.p12 --alias phira \
        --storepass-env PHIRA_PRO_KEYSTORE_PASSWORD

Verify a built APK against the constant in the source (read-only):

    python3 scripts/sync_apk_signature.py --apk app-release.apk \
        --apksigner "$ANDROID_HOME/build-tools/35.0.0/apksigner"

The exit status is 0 only when the fingerprint matches. Every failure (a missing or duplicated
constant, an unreadable keystore, a `keytool` or `apksigner` failure, an APK with more than one
signer) exits 1 with a message on stderr instead of silently producing an unusable APK.

`keytool` reads the keystore password from the environment variable named by `--storepass-env`; the
password never appears on the command line or in the output.
"""

import argparse
import base64
import hashlib
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

DEFAULT_JAVA = Path("phira-android/app/src/main/java/org/flos/phirapro/ApkSignatureVerifier.java")
HEX64 = r"[0-9A-Fa-f]{64}"
_CERTIFICATE = re.compile(r"-----BEGIN CERTIFICATE-----(.*?)-----END CERTIFICATE-----", re.DOTALL)
_CONSTANT = re.compile(r"(\bOFFICIAL_CERT_SHA256\s*=\s*\")(" + HEX64 + r")(\")")
_DIGEST_LINE = re.compile(r"certificate SHA-256 digest:\s*([0-9A-Fa-f:]+)")


def fingerprint_from_pem(text):
    """Return the lowercase SHA-256 hex digest of the DER certificate in `text`."""
    match = _CERTIFICATE.search(text)
    if match is None:
        raise ValueError("no PEM certificate found")
    try:
        der = base64.b64decode("".join(match.group(1).split()), validate=True)
    except ValueError as error:
        raise ValueError(f"invalid PEM certificate: {error}") from error
    return hashlib.sha256(der).hexdigest()


def current_fingerprint(source):
    """Return the lowercase fingerprint in the `OFFICIAL_CERT_SHA256` constant of `source`."""
    matches = _CONSTANT.findall(source)
    if len(matches) != 1:
        raise ValueError(f"expected exactly one OFFICIAL_CERT_SHA256 constant, found {len(matches)}")
    return matches[0][1].lower()


def replace_fingerprint(source, fingerprint):
    """Return `(source with the constant set to fingerprint, whether it changed)`."""
    if re.fullmatch(HEX64, fingerprint) is None:
        raise ValueError(f"not a SHA-256 hex digest: {fingerprint}")
    if len(_CONSTANT.findall(source)) != 1:
        raise ValueError("expected exactly one OFFICIAL_CERT_SHA256 constant")
    updated = _CONSTANT.sub(lambda match: match.group(1) + fingerprint.lower() + match.group(3), source, count=1)
    return updated, updated != source


def parse_apksigner_digests(text):
    """Return the lowercase SHA-256 certificate digests in `apksigner verify --print-certs` output."""
    digests = []
    for raw in _DIGEST_LINE.findall(text):
        digest = raw.replace(":", "").lower()
        if re.fullmatch(r"[0-9a-f]{64}", digest) is None:
            raise ValueError(f"unrecognized SHA-256 digest: {raw}")
        digests.append(digest)
    return digests


def resolve_keytool(command):
    """Return an executable `keytool`, preferring `command` on PATH and then `$JAVA_HOME/bin`."""
    found = shutil.which(command)
    if found is not None:
        return found
    java_home = os.environ.get("JAVA_HOME")
    if java_home:
        candidate = Path(java_home) / "bin" / ("keytool.exe" if os.name == "nt" else "keytool")
        if candidate.is_file():
            return str(candidate)
    raise ValueError(f"keytool not found: {command}")


def keystore_fingerprint(keytool, keystore, alias, storepass_env):
    """Return the SHA-256 fingerprint of the certificate `alias` in `keystore`."""
    if not os.environ.get(storepass_env):
        raise ValueError(f"environment variable {storepass_env} is not set")
    result = subprocess.run(
        [keytool, "-exportcert", "-rfc", "-alias", alias, "-keystore", str(keystore),
         "-storepass:env", storepass_env],
        capture_output=True, text=True, check=False,
    )
    if result.returncode != 0:
        raise ValueError(f"keytool failed with exit code {result.returncode}: {result.stderr.strip()}")
    return fingerprint_from_pem(result.stdout)


def apk_digests(apksigner, apk):
    """Return the SHA-256 certificate digests of the signers of `apk`."""
    result = subprocess.run([str(apksigner), "verify", "--print-certs", str(apk)],
                            capture_output=True, text=True, check=False)
    if result.returncode != 0:
        raise ValueError(f"apksigner failed with exit code {result.returncode}: {result.stderr.strip()}")
    return parse_apksigner_digests(result.stdout)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--java", default=str(DEFAULT_JAVA),
                        help="ApkSignatureVerifier.java to read or rewrite (default: %(default)s)")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--keystore", help="signing keystore to read the certificate from")
    mode.add_argument("--apk", help="built APK to verify against the constant in the source")
    parser.add_argument("--alias", help="keystore alias of the signing certificate (required with --keystore)")
    parser.add_argument("--storepass-env", help="environment variable holding the keystore password (required with --keystore)")
    parser.add_argument("--keytool", default="keytool", help="keytool executable or name on PATH (default: %(default)s)")
    parser.add_argument("--apksigner", help="apksigner executable or name on PATH (required with --apk)")
    parser.add_argument("--check", action="store_true",
                        help="with --keystore: compare only and fail on a mismatch instead of rewriting the source")
    args = parser.parse_args(argv)

    try:
        path = Path(args.java)
        source = path.read_text(encoding="utf-8")
        if args.keystore is not None:
            for name, value in (("--alias", args.alias), ("--storepass-env", args.storepass_env)):
                if not value:
                    print(f"sync_apk_signature: {name} is required with --keystore", file=sys.stderr)
                    return 1
            fingerprint = keystore_fingerprint(resolve_keytool(args.keytool), args.keystore, args.alias, args.storepass_env)
            current = current_fingerprint(source)
            if current == fingerprint:
                print(f"APK signature fingerprint already matches the keystore: {fingerprint}")
                return 0
            if args.check:
                print(f"sync_apk_signature: fingerprint mismatch: {path} has {current}, the keystore has {fingerprint}",
                      file=sys.stderr)
                return 1
            updated, _ = replace_fingerprint(source, fingerprint)
            with path.open("w", encoding="utf-8", newline="") as handle:
                handle.write(updated)
            print(f"APK signature fingerprint updated in {path}: {current} -> {fingerprint}")
            return 0

        if not args.apksigner:
            print("sync_apk_signature: --apksigner is required with --apk", file=sys.stderr)
            return 1
        current = current_fingerprint(source)
        digests = apk_digests(args.apksigner, args.apk)
        if len(digests) != 1:
            print(f"sync_apk_signature: expected exactly one APK signer, found {len(digests)}", file=sys.stderr)
            return 1
        if digests[0] != current:
            print(f"sync_apk_signature: fingerprint mismatch: {args.apk} is signed by {digests[0]}, "
                  f"{path} expects {current}", file=sys.stderr)
            return 1
        print(f"APK signature fingerprint matches {path}: {current}")
        return 0
    except (OSError, ValueError) as error:
        print(f"sync_apk_signature: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
