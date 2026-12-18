"""Exercise restart_copool.py session environment handling without touching live processes."""
import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch

import restart_copool


class RestartSessionEnvironmentTests(unittest.TestCase):
    def test_adopts_desktop_session_and_strips_ssh_terminal_vars(self):
        desktop_environ = (
            b'DISPLAY=:1\0'
            b'DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\0'
            b'XDG_SESSION_TYPE=x11\0'
            b'SSH_CLIENT=10.0.0.1 1234 22\0'
            b'SSH_CONNECTION=10.0.0.1 1234 10.0.0.2 22\0'
            b'SSH_TTY=/dev/pts/9\0'
        )
        shell_env = {
            'PATH': '/usr/bin',
            'XDG_SESSION_TYPE': 'tty',
            'SSH_CLIENT': '127.0.0.1 38202 22',
            'SSH_CONNECTION': '127.0.0.1 38202 127.0.0.1 22',
            'SSH_TTY': '/dev/pts/1',
            'SSH_AUTH_SOCK': '/run/user/1000/keyring/ssh',
        }
        with (
            patch.dict(restart_copool.os.environ, shell_env, clear=True),
            patch.object(restart_copool.Path, 'read_bytes', return_value=desktop_environ),
        ):
            env = restart_copool.session_environment([12345])

        self.assertEqual(env['DISPLAY'], ':1')
        self.assertEqual(env['DBUS_SESSION_BUS_ADDRESS'], 'unix:path=/run/user/1000/bus')
        self.assertEqual(env['XDG_SESSION_TYPE'], 'x11')
        self.assertEqual(env['SSH_AUTH_SOCK'], '/run/user/1000/keyring/ssh')
        for key in ('SSH_CLIENT', 'SSH_CONNECTION', 'SSH_TTY'):
            self.assertNotIn(key, env)

    def test_uses_shell_display_without_leaking_ssh_terminal_vars(self):
        shell_env = {
            'DISPLAY': ':1',
            'SSH_CLIENT': '127.0.0.1 38202 22',
            'SSH_CONNECTION': '127.0.0.1 38202 127.0.0.1 22',
            'SSH_TTY': '/dev/pts/1',
            'SSH_AUTH_SOCK': '/tmp/agent.sock',
        }
        with patch.dict(restart_copool.os.environ, shell_env, clear=True):
            env = restart_copool.session_environment([])

        self.assertEqual(env['DISPLAY'], ':1')
        self.assertEqual(env['SSH_AUTH_SOCK'], '/tmp/agent.sock')
        for key in ('SSH_CLIENT', 'SSH_CONNECTION', 'SSH_TTY'):
            self.assertNotIn(key, env)

    def test_refuses_when_no_display_is_available(self):
        with patch.dict(restart_copool.os.environ, {'SSH_TTY': '/dev/pts/1'}, clear=True):
            with self.assertRaises(SystemExit):
                restart_copool.session_environment([])


class RestartMacOSPluginsTests(unittest.TestCase):
    def test_plugin_scope_finds_bundle_plugins_on_macos_only(self):
        with tempfile.TemporaryDirectory() as root:
            macos_dir = Path(root) / 'Copool.app' / 'Contents' / 'MacOS'
            plugins_dir = Path(root) / 'Copool.app' / 'Contents' / 'PlugIns'
            macos_dir.mkdir(parents=True)
            with patch.object(restart_copool, 'MACOS', True):
                self.assertIsNone(restart_copool.plugin_scope(macos_dir))
            plugins_dir.mkdir()
            with patch.object(restart_copool, 'MACOS', True):
                self.assertEqual(restart_copool.plugin_scope(macos_dir), plugins_dir)
            with patch.object(restart_copool, 'MACOS', False):
                self.assertIsNone(restart_copool.plugin_scope(macos_dir))

    def test_stop_plugins_ignores_freshly_respawned_extension_pids(self):
        plugins = Path('/Applications/Copool.app/Contents/PlugIns')
        with (
            patch.object(restart_copool, 'stop') as stop_mock,
            patch.object(restart_copool, 'running', return_value=[99999]),
            patch.object(restart_copool.time, 'sleep'),
        ):
            restart_copool.stop_plugins(plugins, [35705], timeout=1)

        stop_mock.assert_called_once_with([35705], force=False)

    def test_stop_plugins_forces_kill_when_stale_pid_persists(self):
        plugins = Path('/Applications/Copool.app/Contents/PlugIns')
        ticks = iter([0.0, 0.5, 1.5, 2.0, 5.0])
        with (
            patch.object(restart_copool, 'stop') as stop_mock,
            patch.object(restart_copool, 'running', side_effect=[[35705], [35705], []]),
            patch.object(restart_copool.time, 'monotonic', side_effect=lambda: next(ticks)),
            patch.object(restart_copool.time, 'sleep'),
        ):
            restart_copool.stop_plugins(plugins, [35705], timeout=1)

        self.assertEqual(
            stop_mock.call_args_list,
            [
                (([35705],), {'force': False}),
                (([35705],), {'force': True}),
            ],
        )


if __name__ == '__main__':
    unittest.main()
