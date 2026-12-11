"""Exercise the packaging entry point without invoking a native build."""
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

import build_rust_desktop as desktop


class DesktopBuildTests(unittest.TestCase):
    def test_bundle_checks_the_daemon_archives_before_building(self):
        verifier = Path(__file__).resolve().with_name('verify_proxyd.py')
        with (
            patch.object(sys, 'platform', 'darwin'),
            patch.object(sys, 'argv', ['build_rust_desktop.py']),
            patch.object(desktop, 'platform_module') as platform,
            patch.object(desktop, 'check_ui'),
            patch.object(desktop, 'run', side_effect=SystemExit(1)) as run,
        ):
            with self.assertRaises(SystemExit):
                desktop.main()
            run.assert_called_once_with([sys.executable, verifier])
            platform.return_value.build.assert_not_called()


if __name__ == '__main__':
    unittest.main()
