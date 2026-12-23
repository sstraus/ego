#!/usr/bin/env python3
"""Run portable-path regression cases and the real source scan in one invocation."""
import contextlib
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

# A caller's exported GIT_DIR or GIT_WORK_TREE would send the fixture's git commands
# into the caller's repository (see test-check-changelog.py).
for name in subprocess.run(['git', 'rev-parse', '--local-env-vars'],
                           check=True, capture_output=True, text=True).stdout.split():
    os.environ.pop(name, None)


class ScannerEncodingTests(unittest.TestCase):
    # Catches owner-defaults #714-cad3: a re-exec guard must not hide a shipped private path.
    def test_reexec_guard_does_not_hide_hardcoded_private_path(self):
        checker = Path(__file__).with_name('check-portable-paths.py')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'scripts').mkdir()
            (root / 'scripts' / checker.name).write_bytes(checker.read_bytes())
            source = root / 'crates/example/src/lib.rs'
            source.parent.mkdir(parents=True)
            source.write_text('fn reexec() { if std::env::var_os("CHILD").is_none() { '
                              'let path = "/Users/private-owner/workspace"; } }\n')
            subprocess.run(['git', 'init', '-q'], cwd=root, check=True)
            subprocess.run(['git', 'add', 'crates'], cwd=root, check=True)
            result = subprocess.run([sys.executable, root / 'scripts' / checker.name],
                                    cwd=root, capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn('crates/example/src/lib.rs:1:', result.stdout)
            self.assertIn('/Users/private-owner/workspace', result.stdout)

    def test_tracked_fixture_rejects_personal_home_but_accepts_neutral_home(self):
        checker = Path(__file__).with_name('check-portable-paths.py')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scripts = root / 'scripts'
            scripts.mkdir()
            (scripts / checker.name).write_bytes(checker.read_bytes())
            fixtures = root / 'crates/example/tests/fixtures'
            fixtures.mkdir(parents=True)
            (fixtures / 'neutral.txt').write_text('/Users/fixture/workspace\n')
            (fixtures / 'capture.txt').write_text('/Users/actual-person/workspace\n')
            subprocess.run(['git', 'init', '-q'], cwd=root, check=True)
            subprocess.run(['git', 'add', 'crates'], cwd=root, check=True)
            result = subprocess.run([sys.executable, scripts / checker.name], cwd=root,
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn('crates/example/tests/fixtures/capture.txt:1:', result.stdout)
            self.assertNotIn('neutral.txt', result.stdout)

    # Catches: locale decoding crashes on UTF-8 source before paths are checked.
    def test_utf8_source_is_scanned_in_worktree_and_git_ref_under_cp1252(self):
        scanner_path = Path(__file__).with_name('check-portable-paths.py')
        spec = importlib.util.spec_from_file_location('portable_paths', scanner_path)
        scanner = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scanner)
        temporary_root = Path(__file__).resolve().parent.parent / '.tmp'
        temporary_root.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=temporary_root) as directory:
            root = Path(directory)
            (root / 'scripts').mkdir()
            (root / 'crates/fixture/src').mkdir(parents=True)
            source = root / 'crates/fixture/src/lib.rs'
            # U+0401 contains UTF-8 byte 0x81, which cp1252 cannot decode.
            source.write_text('fn label() { let text = "Ё"; let path = "/home/alice"; }\n', encoding='utf-8')
            for args in [
                ['init', '-q'], ['add', '.'],
                ['-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                 '-c', 'commit.gpgsign=false', 'commit', '-qm', 'UTF-8 fixture'],
            ]:
                subprocess.run(['git', *args], cwd=root, check=True, capture_output=True)
            scanner.__file__ = str(root / 'scripts/check-portable-paths.py')
            real_open = io.open

            def legacy_open(file, mode='r', buffering=-1, encoding=None, *args, **kwargs):
                if 'b' not in mode and encoding in (None, 'locale'):
                    encoding = 'cp1252'
                return real_open(file, mode, buffering, encoding, *args, **kwargs)

            real_check_output = subprocess.check_output

            def legacy_check_output(*args, **kwargs):
                if kwargs.get('text'):
                    kwargs.setdefault('encoding', 'cp1252')
                return real_check_output(*args, **kwargs)

            for options in [[], ['--git-ref', 'HEAD']]:
                with self.subTest(options=options):
                    output = io.StringIO()
                    with patch.object(sys, 'argv', ['scanner', *options]), \
                         patch('io.open', side_effect=legacy_open), \
                         patch('subprocess.check_output', side_effect=legacy_check_output), \
                         contextlib.redirect_stdout(output):
                        with self.assertRaises(SystemExit) as result:
                            scanner.main()
                    self.assertEqual(result.exception.code, 1)
                    self.assertIn('crates/fixture/src/lib.rs:1:', output.getvalue())
                    self.assertIn('/home/alice', output.getvalue())


if __name__ == '__main__':
    program = unittest.main(exit=False)
    if not program.result.wasSuccessful():
        sys.exit(1)
    scanner_path = Path(__file__).with_name('check-portable-paths.py')
    spec = importlib.util.spec_from_file_location('portable_paths_gate', scanner_path)
    scanner = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(scanner)
    with patch.object(sys, 'argv', [str(scanner_path), '--self-test']):
        scanner.main()
    with patch.object(sys, 'argv', [str(scanner_path)]):
        scanner.main()
