import contextlib
import io
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import strip_activation_gate

GATE_MARKER = "pro-authorization.json"


def build_tree(root, files):
    for relative, content in files.items():
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


class TreeScanTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.original_root = strip_activation_gate.ROOT
        strip_activation_gate.ROOT = self.root
        self.addCleanup(setattr, strip_activation_gate, "ROOT", self.original_root)

    def test_clean_tree_has_no_leftovers(self):
        build_tree(self.root, {"phira/src/lib.rs": "fn main() {}\n"})
        self.assertEqual(strip_activation_gate.find_leftovers(), [])

    def test_gate_file_presence_is_reported(self):
        build_tree(self.root, {"phira/src/license.rs": "// nothing\n"})
        self.assertTrue(any("gate file is still present" in item for item in strip_activation_gate.find_leftovers()))

    def test_removal_deletes_gate_files_and_is_idempotent(self):
        build_tree(self.root, {"phira/src/license.rs": "// nothing\n", "phira/src/lib.rs": "fn main() {}\n"})
        strip_activation_gate.remove_gate_files()
        self.assertFalse((self.root / "phira/src/license.rs").exists())
        strip_activation_gate.remove_gate_files()  # second run must not raise
        self.assertEqual(strip_activation_gate.find_leftovers(), [])

    def test_qualified_module_declaration_is_caught(self):
        build_tree(self.root, {"phira/src/lib.rs": "pub(crate) mod license;\n"})
        self.assertTrue(strip_activation_gate.find_leftovers())

    def test_use_of_the_module_is_caught(self):
        build_tree(self.root, {"phira/src/lib.rs": "use crate::license::Gate;\n"})
        self.assertTrue(strip_activation_gate.find_leftovers())

    def test_path_attribute_to_a_gate_file_is_caught(self):
        build_tree(self.root, {"phira/src/lib.rs": '#[path = "license.rs"] mod gate;\n'})
        self.assertTrue(strip_activation_gate.find_leftovers())

    def test_locale_template_reference_is_caught(self):
        build_tree(self.root, {"phira/src/lib.rs": 'prpr_l10n::tl_file!("license" ttl crate::);\n'})
        self.assertTrue(strip_activation_gate.find_leftovers())

    def test_flat_locale_keys_are_scanned(self):
        build_tree(self.root, {"phira/locales/en-US/common.ftl": "license-bind = Bind\n"})
        self.assertEqual(strip_activation_gate.find_leftovers(), [])

    def test_check_runs_without_removing(self):
        build_tree(self.root, {"phira/src/license.rs": "// nothing\n"})
        stderr = io.StringIO()
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(stderr):
            code = strip_activation_gate.main(["--check"])
        self.assertEqual(code, 1)
        self.assertTrue((self.root / "phira/src/license.rs").exists())

    def test_the_guard_does_not_flag_its_own_tests(self):
        self.assertTrue(strip_activation_gate.SKIPPED_PATHS)
        relative = "scripts/tests/test_strip_activation_gate.py"
        self.assertTrue(any(relative.startswith(f"{skipped}/") for skipped in strip_activation_gate.SKIPPED_PATHS))


class ArtifactScanTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)

    def archive(self, name, members):
        path = self.directory / name
        with zipfile.ZipFile(path, "w") as output:
            for member, payload in members.items():
                output.writestr(member, payload)
        return path

    def scan(self, path):
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = strip_activation_gate.main(["--artifact", str(path)])
        return code, stdout.getvalue() + stderr.getvalue()

    def test_archive_without_markers_passes(self):
        path = self.archive("clean.apk", {"classes.dex": "nothing to see", "lib/libphira.so": "also nothing"})
        code, output = self.scan(path)
        self.assertEqual(code, 0, output)

    def test_archive_with_a_marker_fails_and_names_the_member(self):
        path = self.archive("dirty.apk", {"classes.dex": "nothing", "lib/libphira.so": GATE_MARKER + " here"})
        code, output = self.scan(path)
        self.assertEqual(code, 1)
        self.assertIn("lib/libphira.so", output)
        self.assertIn(GATE_MARKER, output)

    def test_flat_binary_with_a_marker_fails(self):
        binary = self.directory / "phira-main"
        binary.write_bytes(b"\x7fELF\x02\x01\x01\x00" + GATE_MARKER.encode() + b"\x00\x00")
        code, output = self.scan(binary)
        self.assertEqual(code, 1)
        self.assertIn(GATE_MARKER, output)

    def test_flat_binary_without_markers_passes(self):
        binary = self.directory / "phira-main"
        binary.write_bytes(b"\x7fELF\x02\x01\x01\x00" + b"unrelated\x00")
        self.assertEqual(self.scan(binary)[0], 0)

    def test_missing_artifact_fails(self):
        code, output = self.scan(self.directory / "absent.apk")
        self.assertEqual(code, 1)
        self.assertIn("absent.apk", output)

    def test_every_configured_marker_is_detected(self):
        for marker in strip_activation_gate.ARTIFACT_MARKERS:
            with self.subTest(marker=marker):
                path = self.archive("one.apk", {"classes.dex": f"...{marker}..."})
                self.assertEqual(self.scan(path)[0], 1)

    def test_markers_do_not_match_ordinary_license_notices(self):
        path = self.archive("notices.zip", {"THIRD-PARTY-NOTICES.md": "MIT License\nApache License 2.0\n"})
        self.assertEqual(self.scan(path)[0], 0)


if __name__ == "__main__":
    unittest.main()
