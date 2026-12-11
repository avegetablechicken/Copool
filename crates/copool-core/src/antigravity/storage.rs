//! Which of its two places agy takes its login from: the item in the
//! system's credential store, or `TOKEN_FILE` beside its settings.
//!
//! On Linux agy decides it once per run (agy 1.5.29, its
//! `compositeTokenStorage`), from its own environment:
//! - the file alone when `AGY_CLI_FORCE_FILE_TOKEN_STORAGE` is `true`, when
//!   its environment has no usable keyring (an SSH session, no D-Bus session
//!   bus, a container, WSL), or when it recorded a keyring timeout within
//!   the last hour (`cache/antigravity-keyring-unavailable` beside its
//!   settings);
//! - otherwise the item first. Holding a login, the item's is used, whatever
//!   the file holds; the file's only when the item holds none, cannot be
//!   read, holds nothing agy could use, or does not answer within five
//!   seconds.
//!
//! Copool decides it the same way from its own environment, as agy started
//! from it would.
use std::path::Path;
use std::time::Duration;

/// Where agy takes its login from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Storage {
    /// macOS and Windows: the later login of the item and the file.
    Later,
    /// Linux, where agy keeps to its file: why.
    File(&'static str),
    /// Linux otherwise: the item, and the file when the item holds no login
    /// agy could use.
    ItemFirst,
}

/// How long agy waits for the item before it takes the file: five seconds
/// (shortened for tests).
pub(crate) const ITEM_LIMIT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(5)
};
/// How long a recorded keyring timeout keeps agy on its file.
const MARKER_LIFETIME: Duration = Duration::from_secs(60 * 60);
const FORCE_FILE: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";
/// The marker agy leaves after a keyring timeout, beside its settings.
const MARKER: &str = "cache/antigravity-keyring-unavailable";

/// Where agy, started from this process, takes its login from; `dir` holds
/// its settings.
pub(crate) fn current(dir: &Path) -> Storage {
    #[cfg(target_os = "linux")]
    return decide(&System, dir);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        Storage::Later
    }
}

/// What agy's decision reads of its environment; tests use a fake.
pub(crate) trait Environment {
    /// The variable, as Go's `os.Getenv` gives it: empty when unset.
    fn var(&self, name: &str) -> String;
    fn read(&self, path: &Path) -> Option<String>;
    fn exists(&self, path: &Path) -> bool;
    fn is_socket(&self, path: &Path) -> bool;
    /// How long ago the file was last modified; zero when in the future.
    fn age(&self, path: &Path) -> Option<Duration>;
    fn uid(&self) -> u32;
}

/// agy's decision on Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn decide(env: &dyn Environment, dir: &Path) -> Storage {
    if env.var(FORCE_FILE).trim().eq_ignore_ascii_case("true") {
        return Storage::File(FORCE_FILE);
    }
    if let Some(reason) = without_keyring(env) {
        return Storage::File(reason);
    }
    if env
        .age(&dir.join(MARKER))
        .is_some_and(|age| age < MARKER_LIFETIME)
    {
        return Storage::File("a recent keyring timeout");
    }
    Storage::ItemFirst
}

/// Why agy finds no usable keyring here, if it does not.
fn without_keyring(env: &dyn Environment) -> Option<&'static str> {
    let set = |name: &str| !env.var(name).is_empty();
    let container = env.exists(Path::new("/.dockerenv"))
        || env.read(Path::new("/proc/1/cgroup")).is_some_and(|groups| {
            ["docker", "containerd", "kubepods"]
                .iter()
                .any(|name| groups.contains(name))
        });
    if container {
        return Some("a container");
    }
    let bus = env.var("DBUS_SESSION_BUS_ADDRESS");
    if matches!(bus.as_str(), "" | "none:" | "disabled:") {
        let runtime = env.var("XDG_RUNTIME_DIR");
        let socket = if runtime.is_empty() {
            format!("/run/user/{}/bus", env.uid()).into()
        } else {
            Path::new(&runtime).join("bus")
        };
        if !env.is_socket(&socket) {
            return Some("no D-Bus session bus");
        }
    }
    if ["SSH_TTY", "SSH_CLIENT", "SSH_CONNECTION"]
        .into_iter()
        .any(set)
    {
        return Some("an SSH session");
    }
    let wsl = set("WSL_DISTRO_NAME")
        || set("WSL_INTEROP")
        || env
            .read(Path::new("/proc/sys/kernel/osrelease"))
            .is_some_and(|release| {
                let release = release.to_lowercase();
                release.contains("microsoft") || release.contains("wsl")
            });
    wsl.then_some("WSL")
}

/// This process's environment.
#[cfg(target_os = "linux")]
struct System;
#[cfg(target_os = "linux")]
impl Environment for System {
    fn var(&self, name: &str) -> String {
        std::env::var(name).unwrap_or_default()
    }
    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn exists(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok()
    }
    fn is_socket(&self, path: &Path) -> bool {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
    }
    fn age(&self, path: &Path) -> Option<Duration> {
        let modified = std::fs::metadata(path).ok()?.modified().ok()?;
        Some(modified.elapsed().unwrap_or_default())
    }
    fn uid(&self) -> u32 {
        // SAFETY: getuid has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    /// An environment in memory: a desktop session with its bus, unless
    /// told otherwise.
    pub(crate) struct Fake {
        pub(crate) vars: HashMap<&'static str, &'static str>,
        pub(crate) files: HashMap<PathBuf, String>,
        pub(crate) sockets: Vec<PathBuf>,
        pub(crate) ages: HashMap<PathBuf, Duration>,
    }
    impl Default for Fake {
        fn default() -> Self {
            Self {
                vars: HashMap::from([("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus")]),
                files: HashMap::new(),
                sockets: vec![],
                ages: HashMap::new(),
            }
        }
    }
    impl Environment for Fake {
        fn var(&self, name: &str) -> String {
            self.vars.get(name).copied().unwrap_or_default().to_owned()
        }
        fn read(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn exists(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }
        fn is_socket(&self, path: &Path) -> bool {
            self.sockets.iter().any(|socket| socket == path)
        }
        fn age(&self, path: &Path) -> Option<Duration> {
            self.ages.get(path).copied()
        }
        fn uid(&self) -> u32 {
            1000
        }
    }
    fn dir() -> &'static Path {
        Path::new("/home/u/.gemini/antigravity-cli")
    }

    #[test]
    fn a_desktop_session_takes_the_item_first() {
        assert_eq!(decide(&Fake::default(), dir()), Storage::ItemFirst);
    }

    #[test]
    fn agy_keeps_to_its_file_where_it_finds_no_usable_keyring() {
        let with = |name, value| {
            let mut env = Fake::default();
            env.vars.insert(name, value);
            decide(&env, dir())
        };
        for name in ["SSH_TTY", "SSH_CLIENT", "SSH_CONNECTION"] {
            assert_eq!(
                with(name, "10.0.0.2 5000 22"),
                Storage::File("an SSH session")
            );
        }
        for name in ["WSL_DISTRO_NAME", "WSL_INTEROP"] {
            assert_eq!(with(name, "Ubuntu"), Storage::File("WSL"));
        }
        // Set to anything but true, it is not forced.
        assert_eq!(with(FORCE_FILE, " TRUE "), Storage::File(FORCE_FILE));
        assert_eq!(with(FORCE_FILE, "1"), Storage::ItemFirst);

        let mut env = Fake::default();
        env.files.insert("/.dockerenv".into(), String::new());
        assert_eq!(decide(&env, dir()), Storage::File("a container"));
        let mut env = Fake::default();
        env.files.insert(
            "/proc/1/cgroup".into(),
            "0::/kubepods/besteffort/pod1".into(),
        );
        assert_eq!(decide(&env, dir()), Storage::File("a container"));
        env.files
            .insert("/proc/1/cgroup".into(), "0::/init.scope".into());
        assert_eq!(decide(&env, dir()), Storage::ItemFirst);
        let mut env = Fake::default();
        env.files.insert(
            "/proc/sys/kernel/osrelease".into(),
            "5.15.153.1-Microsoft-standard-WSL2".into(),
        );
        assert_eq!(decide(&env, dir()), Storage::File("WSL"));
    }

    #[test]
    fn without_a_bus_address_the_default_bus_decides() {
        for address in ["", "none:", "disabled:"] {
            let mut env = Fake::default();
            env.vars.insert("DBUS_SESSION_BUS_ADDRESS", address);
            assert_eq!(decide(&env, dir()), Storage::File("no D-Bus session bus"));
            env.sockets.push("/run/user/1000/bus".into());
            assert_eq!(decide(&env, dir()), Storage::ItemFirst);
            env.vars.insert("XDG_RUNTIME_DIR", "/tmp/runtime");
            assert_eq!(decide(&env, dir()), Storage::File("no D-Bus session bus"));
            env.sockets.push("/tmp/runtime/bus".into());
            assert_eq!(decide(&env, dir()), Storage::ItemFirst);
        }
    }

    #[test]
    fn a_keyring_timeout_keeps_agy_on_its_file_for_an_hour() {
        let marker = dir().join(MARKER);
        let mut env = Fake::default();
        env.ages.insert(marker.clone(), Duration::from_secs(3599));
        assert_eq!(
            decide(&env, dir()),
            Storage::File("a recent keyring timeout")
        );
        env.ages.insert(marker, MARKER_LIFETIME);
        assert_eq!(decide(&env, dir()), Storage::ItemFirst);
    }
}
