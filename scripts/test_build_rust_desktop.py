"""Exercise the packaging entry point without invoking a native build."""
import io
import subprocess
import sys
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest.mock import patch

import build_rust_desktop as desktop


class DesktopBuildTests(unittest.TestCase):
    def test_bundle_warns_on_outdated_daemon_archives_and_continues_building(self):
        verifier = Path(__file__).resolve().with_name('verify_proxyd.py')
        failed = subprocess.CompletedProcess(
            [sys.executable, str(verifier)],
            1,
            stdout='',
            stderr='Outdated proxyd archive for x86_64-unknown-linux-musl. Rebuild with scripts/build_proxyd_prebuilt.sh\n',
        )
        stderr = io.StringIO()
        with (
            patch.object(sys, 'platform', 'darwin'),
            patch.object(sys, 'argv', ['build_rust_desktop.py']),
            patch.object(desktop, 'platform_module') as platform,
            patch.object(desktop, 'check_ui') as check_ui,
            patch.object(desktop.subprocess, 'run', return_value=failed) as run,
            redirect_stderr(stderr),
        ):
            desktop.main()
            run.assert_called_once_with(
                [sys.executable, str(verifier)],
                cwd=desktop.ROOT,
                capture_output=True,
                text=True,
            )
            check_ui.assert_called_once()
            platform.return_value.build.assert_called_once()
        self.assertIn('warning: Outdated proxyd archive for x86_64-unknown-linux-musl.', stderr.getvalue())

    def test_bundle_prints_no_warning_when_daemon_archives_verify(self):
        verifier = Path(__file__).resolve().with_name('verify_proxyd.py')
        ok = subprocess.CompletedProcess([sys.executable, str(verifier)], 0, stdout='', stderr='')
        stderr = io.StringIO()
        with (
            patch.object(sys, 'platform', 'darwin'),
            patch.object(sys, 'argv', ['build_rust_desktop.py']),
            patch.object(desktop, 'platform_module') as platform,
            patch.object(desktop, 'check_ui') as check_ui,
            patch.object(desktop.subprocess, 'run', return_value=ok),
            redirect_stderr(stderr),
        ):
            desktop.main()
            check_ui.assert_called_once()
            platform.return_value.build.assert_called_once()
        self.assertEqual(stderr.getvalue(), '')


if __name__ == '__main__':
    unittest.main()
