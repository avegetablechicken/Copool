#!/usr/bin/env python3
"""Restart Copool: stop the copies running from one place, then start it there again.

Only processes whose executable lies in that place are stopped, so a copy
installed elsewhere is left running (and, holding Copool's single instance,
would then keep the new start from staying up, which is reported).

  macOS     --app path/to/Copool.app
  Windows   --app path\\to\\Copool.exe, or the directory it is installed in
  Linux     --app path/to/copool-desktop, started through linux_build.py's
            command prefix; without --app, the installation linux_build.py
            names, if any

On Linux, `--install [BUILD]` first installs a build (by default the release
build of build_rust_desktop.py) as that installation, through linux_build.py's
`install` hook, and then restarts it; building never installs.

On Linux Copool starts in the desktop session of the copy it replaces: its
display, Xauthority and session bus are taken from that process, so a restart
from an SSH or tty shell starts it on the desktop. With no copy running, the
shell's own display is used; with none at all, nothing is stopped.

The processes are asked to quit (SIGTERM; taskkill without /F) and, if they
are still running after --timeout seconds, killed. Copool starts only after
they are gone, as its data directory admits one instance at a time.
"""
import argparse
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

MACOS = sys.platform == 'darwin'
WINDOWS = os.name == 'nt'
# What a GUI process on Linux needs of its desktop session.
SESSION = ('DISPLAY', 'WAYLAND_DISPLAY', 'XAUTHORITY', 'XDG_SESSION_TYPE', 'XDG_RUNTIME_DIR',
           'DBUS_SESSION_BUS_ADDRESS', 'XDG_CURRENT_DESKTOP', 'XDG_SESSION_DESKTOP', 'DESKTOP_SESSION')
# Incoming SSH shell session markers that must not leak into a desktop Copool
# process (SSH_AUTH_SOCK stays so remote server operations can use an agent).
SSH_SESSION = ('SSH_CLIENT', 'SSH_CONNECTION', 'SSH_TTY')


def target(app):
    """(where the executables to stop lie, the command that starts Copool)."""
    if app is None:
        if not MACOS and not WINDOWS:
            import linux_build
            installed = linux_build.installation()
            if installed:
                scope, command = installed
                return Path(scope).expanduser().resolve(), [str(part) for part in command]
        raise SystemExit('Name the copy to restart with --app.')
    app = Path(app).expanduser().resolve()
    if MACOS:
        if app.suffix != '.app' or not (app / 'Contents/MacOS').is_dir():
            raise SystemExit(f'Not an application bundle: {app}')
        return app / 'Contents/MacOS', ['open', str(app)]
    if WINDOWS:
        # An installation directory is the copy; an executable named on its
        # own is the copy by itself, as its directory may hold other programs.
        executable = app / 'Copool.exe' if app.is_dir() else app
        if not executable.is_file():
            raise SystemExit(f'No executable at {executable}')
        return app, [str(executable)]
    if not app.is_file() or not os.access(app, os.X_OK):
        raise SystemExit(f'Not an executable: {app}')
    import linux_build
    return app, [*map(str, linux_build.command_prefix()), str(app)]


def processes():
    """(pid, executable path) of the processes this user can see."""
    if WINDOWS:
        # PowerShell writes redirected output in the OEM code page unless told
        # otherwise, which Python would decode as another and garble paths.
        script = ('[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); '
                  'Get-CimInstance Win32_Process | Where-Object ExecutablePath | '
                  'ForEach-Object { "$($_.ProcessId)`t$($_.ExecutablePath)" }')
        # Its errors may still come in the OEM code page: they are only shown.
        output = subprocess.run(['powershell', '-NoProfile', '-Command', script],
                                capture_output=True, encoding='utf-8', errors='replace',
                                check=True).stdout
        rows = (line.split('\t', 1) for line in output.splitlines() if '\t' in line)
        return [(int(pid), path) for pid, path in rows]
    if MACOS:
        output = subprocess.run(['ps', '-axww', '-o', 'pid=,comm='],
                                capture_output=True, text=True, check=True).stdout
        rows = (line.strip().split(None, 1) for line in output.splitlines())
        return [(int(row[0]), row[1]) for row in rows if len(row) == 2]
    found = []
    for entry in Path('/proc').iterdir():
        if entry.name.isdigit():
            try:
                path = os.readlink(entry / 'exe')
            except OSError:
                continue
            # A binary replaced while it runs, as a rebuild does.
            found.append((int(entry.name), path[:-len(' (deleted)')] if path.endswith(' (deleted)') else path))
    return found


def running(scope):
    try:
        identity = scope.stat()
    except OSError:
        identity = None

    def inside(path):
        path = Path(path)
        if path == scope or scope in path.parents:
            return True
        # The same place by another name: a symlink (macOS's /tmp), a junction
        # or 8.3 name, another case on a case-insensitive volume.
        if identity is None or not path.is_absolute():
            return False
        for place in (path, *path.parents):
            try:
                if os.path.samestat(place.stat(), identity):
                    return True
            except OSError:
                continue
        return False
    return sorted(pid for pid, path in processes() if pid != os.getpid() and inside(path))


def stop(pids, force):
    for pid in pids:
        if WINDOWS:
            subprocess.run(['taskkill', *(['/F'] if force else []), '/PID', str(pid)], capture_output=True)
            continue
        try:
            os.kill(pid, signal.SIGKILL if force else signal.SIGTERM)
        except ProcessLookupError:
            pass


def plugin_scope(scope):
    """The bundle's PlugIns directory on macOS (e.g. WidgetKit extensions), if present."""
    if not MACOS:
        return None
    plugins = scope.parent / 'PlugIns'
    return plugins if plugins.is_dir() else None


def stop_plugins(plugins, pids, timeout):
    """Stop stale extension processes without blocking on freshly respawned ones."""
    if not pids:
        return
    stale = set(pids)
    stop(pids, force=False)
    deadline = time.monotonic() + timeout
    left = [pid for pid in running(plugins) if pid in stale]
    while left and time.monotonic() < deadline:
        time.sleep(0.2)
        left = [pid for pid in running(plugins) if pid in stale]
    if left:
        print(f'Plug-ins still running after {timeout:g}s, killing: {", ".join(map(str, left))}', flush=True)
        stop(left, force=True)
        deadline = time.monotonic() + 2
        while [pid for pid in running(plugins) if pid in stale] and time.monotonic() < deadline:
            time.sleep(0.2)


def wait(scope, until, timeout):
    """Waits until `until(pids)` holds for the processes in scope; returns them."""
    deadline = time.monotonic() + timeout
    while True:
        pids = running(scope)
        if until(pids) or time.monotonic() >= deadline:
            return pids
        time.sleep(0.2)


def _has_display(environment):
    return bool(environment.get('DISPLAY') or environment.get('WAYLAND_DISPLAY'))


def session_environment(pids):
    """The environment to start Copool in on Linux: this shell's, with the
    desktop session of a running copy in place of its own and without incoming
    SSH terminal variables. Refuses, before anything is stopped, when there is
    no display to start on."""
    for pid in pids:
        try:
            raw = Path(f'/proc/{pid}/environ').read_bytes()
        except OSError:
            continue
        theirs = dict(item.split('=', 1) for item in raw.decode(errors='replace').split('\0') if '=' in item)
        if _has_display(theirs):
            environment = {
                key: value for key, value in os.environ.items()
                if key not in SESSION and key not in SSH_SESSION
            }
            environment.update((key, theirs[key]) for key in SESSION if key in theirs)
            return environment
    if _has_display(os.environ):
        return {key: value for key, value in os.environ.items() if key not in SSH_SESSION}
    raise SystemExit('No display to start Copool on: neither a running Copool nor this shell has '
                     'DISPLAY or WAYLAND_DISPLAY. Run this from the desktop session, or set them.')


def install(build):
    """Installs a build through linux_build.py, after checking its libraries."""
    import linux_build
    binary = Path(build).expanduser().resolve()
    if not binary.is_file():
        raise SystemExit(f'No build at {binary}')
    linux_build.check_libraries(binary, linux_build.command_prefix())
    linux_build.install(binary)


def default_build():
    from build_common import output_dir
    if os.environ.get('CARGO_TARGET_DIR'):
        os.environ['CARGO_TARGET_DIR'] = str(Path(os.environ['CARGO_TARGET_DIR']).expanduser().resolve())
    return str(output_dir(argparse.Namespace(target=None, debug=False)) / 'copool-desktop')


def start(command, environment=None):
    print('+ ' + ' '.join(command), flush=True)
    quiet = dict(stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if MACOS:
        subprocess.run(command, check=True)
    elif WINDOWS:
        flags = subprocess.DETACHED_PROCESS | subprocess.CREATE_NEW_PROCESS_GROUP
        subprocess.Popen(command, creationflags=flags, close_fds=True, **quiet)
    else:
        subprocess.Popen(command, start_new_session=True, cwd=Path.home(), env=environment, **quiet)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--app', help='the copy to restart (see above)')
    parser.add_argument('--timeout', type=float, default=15, help='seconds to wait for each step (default 15)')
    parser.add_argument('--install', nargs='?', const='', metavar='BUILD',
                        help='Linux: first install BUILD (default: the release build) as the installation')
    parser.add_argument('--dry-run', action='store_true', help='show what would be stopped and started')
    args = parser.parse_args()
    if args.install is not None:
        if MACOS or WINDOWS:
            parser.error('--install installs a Linux build; on macOS and Windows install it yourself')
        if args.app:
            parser.error('--install restarts the installation; leave out --app')
        import linux_build
        if linux_build.installation() is None:
            parser.error('this machine installs no builds: linux_build.py names no installation')
        args.install = args.install or default_build()
    scope, command = target(args.app)
    pids = running(scope)
    plugins = plugin_scope(scope)
    plugin_pids = running(plugins) if plugins is not None else []
    print(f'Running from {scope}: {", ".join(map(str, pids)) or "none"}', flush=True)
    if plugins is not None:
        print(f'Running plug-ins from {plugins}: {", ".join(map(str, plugin_pids)) or "none"}', flush=True)
    environment = None if MACOS or WINDOWS else session_environment(pids)
    if environment is not None:
        shown = ', '.join(f'{key}={environment[key]}' for key in ('DISPLAY', 'WAYLAND_DISPLAY') if environment.get(key))
        print(f'Desktop session: {shown}', flush=True)
    if args.dry_run:
        if args.install is not None:
            print(f'Would install: {args.install}')
        print('Would start: ' + ' '.join(command))
        return
    if args.install is not None:
        install(args.install)
    if pids:
        stop(pids, force=False)
        left = wait(scope, lambda pids: not pids, args.timeout)
        if left:
            print(f'Still running after {args.timeout:g}s, killing: {", ".join(map(str, left))}', flush=True)
            stop(left, force=True)
            if wait(scope, lambda pids: not pids, 5):
                raise SystemExit('Copool did not stop; not starting another.')
    if plugins is not None and plugin_pids:
        stop_plugins(plugins, plugin_pids, min(args.timeout, 5))
    start(command, environment)
    started = wait(scope, bool, args.timeout)
    if not started:
        raise SystemExit(f'Copool is not running from {scope} after {args.timeout:g}s; '
                         'a copy running elsewhere may have kept it from starting.')
    # A start that hands over to another instance exits soon after.
    time.sleep(2)
    started = running(scope)
    if not started:
        raise SystemExit(f'Copool started from {scope} but exited; '
                         'a copy running elsewhere may hold its single instance.')
    print(f'Copool restarted from {scope}: {", ".join(map(str, started))}')


if __name__ == '__main__':
    main()
