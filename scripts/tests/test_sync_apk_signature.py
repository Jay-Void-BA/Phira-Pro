import base64
import contextlib
import hashlib
import io
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import sync_apk_signature

FIXTURES = Path(__file__).resolve().parent / "fixtures"
# SHA-256 of the DER certificate in fixtures/signing-cert.pem (a throwaway self-signed test certificate).
FIXTURE_DIGEST = "8f8776464d1b8d9fa07e889c53f032f9c4306cd75bd04d3d37dd8ec742633368"
KEYTOOL = shutil.which("keytool")
if KEYTOOL is None and os.environ.get("JAVA_HOME"):
    candidate = Path(os.environ["JAVA_HOME"]) / "bin" / ("keytool.exe" if os.name == "nt" else "keytool")
    if candidate.is_file():
        KEYTOOL = str(candidate)
STOREPASS_ENV = "PHIRA_PRO_TEST_STOREPASS"


def java_source(fingerprint, newline="\n"):
    """A stand-in for the verifier: the real constant plus an unrelated 64-hex constant that must not change."""
    lines = [
        "package org.flos.phirapro;",
        "",
        "final class ApkSignatureVerifier {",
        "    private static final String OFFICIAL_CERT_SHA256 =",
        f'            "{fingerprint}";',
        "",
        "    // Another 64-hex constant that is not the fingerprint.",
        f'    private static final String OTHER = "{"ef" * 32}";',
        "}",
        "",
    ]
    return newline.join(lines)


def der_of(pem_text):
    body = pem_text.split("-----BEGIN CERTIFICATE-----", 1)[1].split("-----END CERTIFICATE-----", 1)[0]
    return base64.b64decode("".join(body.split()))


def apksigner_output(digests):
    lines = []
    for number, digest in enumerate(digests, 1):
        lines += [
            f"Signer #{number} certificate DN: CN=Phira Pro, O=Phira",
            f"Signer #{number} certificate SHA-256 digest: {digest}",
            f"Signer #{number} certificate SHA-1 digest: {'ab' * 20}",
            f"Signer #{number} certificate MD5 digest: {'cd' * 16}",
        ]
    lines.append(f"Number of signers: {len(digests)}")
    return lines


def fake_apksigner(lines, exit_code=0):
    """Stand in for the apksigner process: record the command line and answer with its output."""
    calls = []

    def run(command, **kwargs):
        calls.append(command)
        return subprocess.CompletedProcess(command, exit_code, "\n".join(lines), "")

    return run, calls


def run_main(*arguments):
    stdout, stderr = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
        code = sync_apk_signature.main([str(argument) for argument in arguments])
    return code, stdout.getvalue(), stderr.getvalue()


class FingerprintTests(unittest.TestCase):
    def test_pem_digest_is_sha256_of_the_der_certificate(self):
        text = (FIXTURES / "signing-cert.pem").read_text(encoding="utf-8")
        self.assertEqual(sync_apk_signature.fingerprint_from_pem(text), hashlib.sha256(der_of(text)).hexdigest())
        self.assertEqual(hashlib.sha256(der_of(text)).hexdigest(), FIXTURE_DIGEST)

    def test_input_without_a_certificate_is_rejected(self):
        with self.assertRaises(ValueError):
            sync_apk_signature.fingerprint_from_pem("keytool said something else\n")

    def test_current_fingerprint_reads_the_constant_case_insensitively(self):
        self.assertEqual(sync_apk_signature.current_fingerprint(java_source("AB" * 32)), "ab" * 32)

    def test_current_fingerprint_requires_exactly_one_constant(self):
        doubled = java_source("ab" * 32) + java_source("cd" * 32)
        for source in (java_source("ab" * 32).replace("OFFICIAL_CERT_SHA256", "SOMETHING_ELSE"), doubled):
            with self.assertRaises(ValueError):
                sync_apk_signature.current_fingerprint(source)

    def test_current_fingerprint_ignores_a_longer_identifier_ending_in_the_name(self):
        source = java_source("ab" * 32).replace("OFFICIAL_CERT_SHA256", "BACKUP_OFFICIAL_CERT_SHA256")
        with self.assertRaises(ValueError):
            sync_apk_signature.current_fingerprint(source)
        with self.assertRaises(ValueError):
            sync_apk_signature.replace_fingerprint(source, "cd" * 32)

    def test_replace_changes_only_the_constant(self):
        source = java_source("ab" * 32)
        updated, changed = sync_apk_signature.replace_fingerprint(source, "CD" * 32)
        self.assertTrue(changed)
        self.assertEqual(updated, java_source("cd" * 32))

    def test_replace_reports_no_change_when_already_in_sync(self):
        source = java_source("ab" * 32)
        updated, changed = sync_apk_signature.replace_fingerprint(source, "AB" * 32)
        self.assertFalse(changed)
        self.assertEqual(updated, source)

    def test_replace_keeps_crlf_line_endings(self):
        source = java_source("ab" * 32, newline="\r\n")
        updated, _ = sync_apk_signature.replace_fingerprint(source, "cd" * 32)
        self.assertEqual(updated, java_source("cd" * 32, newline="\r\n"))

    def test_replace_requires_exactly_one_constant(self):
        with self.assertRaises(ValueError):
            sync_apk_signature.replace_fingerprint("class X {}\n", "ab" * 32)

    def test_parse_apksigner_digests_normalizes_case_and_order(self):
        self.assertEqual(sync_apk_signature.parse_apksigner_digests("\n".join(apksigner_output(["AB" * 32]))), ["ab" * 32])
        self.assertEqual(
            sync_apk_signature.parse_apksigner_digests("\n".join(apksigner_output(["ab" * 32, "cd" * 32]))),
            ["ab" * 32, "cd" * 32],
        )

    def test_parse_apksigner_digests_ignores_other_digests(self):
        text = "Signer #1 certificate SHA-1 digest: " + "ab" * 20 + "\nNumber of signers: 1\n"
        self.assertEqual(sync_apk_signature.parse_apksigner_digests(text), [])


@unittest.skipUnless(KEYTOOL, "keytool is not available")
class KeystoreSyncTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        self.java = self.directory / "ApkSignatureVerifier.java"
        self.java.write_text(java_source("0" * 64), encoding="utf-8")
        self.keystore = self.directory / "keystore.p12"
        self.alias = "phira-pro-test"
        os.environ[STOREPASS_ENV] = "changeit"
        self.addCleanup(os.environ.pop, STOREPASS_ENV, None)
        subprocess.run(
            [KEYTOOL, "-genkeypair", "-alias", self.alias, "-keyalg", "RSA", "-keysize", "2048", "-validity", "1",
             "-dname", "CN=sync-apk-signature-test", "-keystore", str(self.keystore), "-storetype", "PKCS12",
             "-storepass:env", STOREPASS_ENV],
            check=True, capture_output=True, text=True,
        )
        exported = subprocess.run(
            [KEYTOOL, "-exportcert", "-rfc", "-alias", self.alias, "-keystore", str(self.keystore),
             "-storetype", "PKCS12", "-storepass:env", STOREPASS_ENV],
            check=True, capture_output=True, text=True,
        )
        self.expected = hashlib.sha256(der_of(exported.stdout)).hexdigest()

    def test_main_rewrites_the_constant_from_the_keystore(self):
        code, stdout, _ = run_main("--java", self.java, "--keystore", self.keystore, "--alias", self.alias,
                                   "--storepass-env", STOREPASS_ENV)
        self.assertEqual(code, 0, stdout)
        self.assertEqual(self.java.read_text(encoding="utf-8"), java_source(self.expected))

    def test_main_leaves_a_matching_file_untouched(self):
        self.java.write_text(java_source(self.expected), encoding="utf-8")
        before = self.java.read_bytes()
        code, _, _ = run_main("--java", self.java, "--keystore", self.keystore, "--alias", self.alias,
                              "--storepass-env", STOREPASS_ENV)
        self.assertEqual(code, 0)
        self.assertEqual(self.java.read_bytes(), before)

    def test_check_accepts_a_matching_constant(self):
        self.java.write_text(java_source(self.expected), encoding="utf-8")
        code, _, _ = run_main("--java", self.java, "--keystore", self.keystore, "--alias", self.alias,
                              "--storepass-env", STOREPASS_ENV, "--check")
        self.assertEqual(code, 0)

    def test_check_rejects_a_mismatched_constant_without_writing(self):
        before = self.java.read_bytes()
        code, _, stderr = run_main("--java", self.java, "--keystore", self.keystore, "--alias", self.alias,
                                   "--storepass-env", STOREPASS_ENV, "--check")
        self.assertEqual(code, 1)
        self.assertIn(self.expected, stderr)
        self.assertEqual(self.java.read_bytes(), before)

    def test_missing_password_environment_variable_is_rejected(self):
        del os.environ[STOREPASS_ENV]
        code, _, stderr = run_main("--java", self.java, "--keystore", self.keystore, "--alias", self.alias,
                                   "--storepass-env", STOREPASS_ENV)
        self.assertEqual(code, 1)
        self.assertIn(STOREPASS_ENV, stderr)

    def test_unknown_alias_is_rejected(self):
        code, _, _ = run_main("--java", self.java, "--keystore", self.keystore, "--alias", "absent",
                              "--storepass-env", STOREPASS_ENV)
        self.assertEqual(code, 1)


class ApkVerifyTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        self.java = self.directory / "ApkSignatureVerifier.java"
        self.java.write_text(java_source("ab" * 32), encoding="utf-8")
        self.apk = self.directory / "app-release.apk"
        self.apk.write_bytes(b"not a real apk")

    def verify(self, digests, exit_code=0):
        run, calls = fake_apksigner(apksigner_output(digests), exit_code)
        with patch.object(sync_apk_signature.subprocess, "run", run):
            code, _, stderr = run_main("--java", self.java, "--apk", self.apk, "--apksigner", "apksigner")
        return code, stderr, calls[-1] if calls else []

    def test_matching_apk_passes(self):
        self.assertEqual(self.verify(["ab" * 32])[0], 0)

    def test_uppercase_digest_from_apksigner_passes(self):
        self.assertEqual(self.verify(["AB" * 32])[0], 0)

    def test_colon_separated_digest_from_apksigner_passes(self):
        digest = ":".join(["ab"] * 32)
        self.assertEqual(self.verify([digest])[0], 0)

    def test_mismatched_apk_fails(self):
        code, stderr, _ = self.verify(["cd" * 32])
        self.assertEqual(code, 1)
        self.assertIn("cd" * 32, stderr)

    def test_more_than_one_signer_fails(self):
        self.assertEqual(self.verify(["ab" * 32, "cd" * 32])[0], 1)

    def test_apksigner_failure_fails(self):
        self.assertEqual(self.verify(["ab" * 32], exit_code=1)[0], 1)

    def test_apksigner_is_asked_to_verify_and_print_certificates(self):
        _, _, command = self.verify(["ab" * 32])
        self.assertEqual(command, ["apksigner", "verify", "--print-certs", str(self.apk)])

    def test_verification_does_not_modify_the_source(self):
        before = self.java.read_bytes()
        self.verify(["cd" * 32])
        self.assertEqual(self.java.read_bytes(), before)

    def test_apk_mode_requires_apksigner(self):
        code, _, _ = run_main("--java", self.java, "--apk", self.apk)
        self.assertEqual(code, 1)

    def test_keystore_and_apk_modes_are_mutually_exclusive(self):
        with self.assertRaises(SystemExit):
            run_main("--java", self.java, "--apk", self.apk, "--keystore", self.directory / "keystore.p12")


if __name__ == "__main__":
    unittest.main()
