//! Which of its two places agy takes its login from: the item in the
//! system's credential store, or `TOKEN_FILE` beside its settings.
//!
//! On Linux agy decides it once per run (agy 1.5.29, its
//! `compositeTokenStorage`), from its environment:
//! - the file alone when `AGY_CLI_FORCE_FILE_TOKEN_STORAGE` is `1` or `true`, when
//!   the host/session has no usable keyring (no D-Bus session bus, a container,
//!   WSL), or when agy recorded a keyring timeout within the last hour
//!   (`cache/antigravity-keyring-unavailable` beside its settings);
//! - otherwise the item first. Holding a login, the item's is used, whatever
//!   the file holds; the file's only when the item holds none, cannot be
//!   read, holds nothing agy could use, or does not answer within five
//!   seconds.
//!
//! Copool itself is a desktop application, so incoming `SSH_*` variables
//! inherited from a shell that launched or restarted Copool never put it into
//! file-only mode (neither on Linux nor on macOS): on Linux `ItemFirst` writes
//! both the Secret Service item and the token file, serving desktop and SSH
//! runs of agy alike; on macOS the Keychain stays primary unless file storage
//! is explicitly forced.
use std::path::Path;
use std::time::Duration;

/// Where agy takes its login from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Storage {
    /// Windows: the later login of the item and the file.
    Later,
    /// macOS: prefer the Keychain, falling back to the file.
    Keychain,
    /// Where agy keeps to its file: why.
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
/// How long Copool leaves the item alone in the background after it did not
/// answer there in time (shortened for tests). agy's own marker is agy's to
/// write: Copool only reads it.
pub(crate) const ITEM_QUIET: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(5 * 60)
};
/// How long a recorded keyring timeout keeps agy on its file.
const MARKER_LIFETIME: Duration = Duration::from_secs(60 * 60);
const FORCE_FILE: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";
/// The marker agy leaves after a keyring timeout, beside its settings.
const MARKER: &str = "cache/antigravity-keyring-unavailable";

/// The storage policy before checking for a recent timeout.
pub(crate) fn current() -> Storage {
    #[cfg(target_os = "linux")]
    return decide(&System);
    #[cfg(target_os = "macos")]
    return macos(&std::env::var(FORCE_FILE).unwrap_or_default());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    Storage::Later
}

impl Storage {
    /// A recent timeout changes both reads and writes on Linux.
    pub(super) fn with_timeout_marker(self, settings: &Path) -> Self {
        if self == Self::ItemFirst
            && std::fs::metadata(settings.with_file_name(MARKER))
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().unwrap_or_default() < MARKER_LIFETIME)
        {
            return Self::File("a recent keyring timeout");
        }
        self
    }
}

#[cfg(test)]
pub(super) fn remember_timeout(settings: &Path) {
    // As agy leaves it: agy uses the modification time and ignores the
    // marker's contents.
    crate::persistence::write_json(&settings.with_file_name(MARKER), &true).unwrap();
}

/// What agy's decision reads of its environment; tests use a fake.
pub(crate) trait Environment {
    /// The variable, as Go's `os.Getenv` gives it: empty when unset.
    fn var(&self, name: &str) -> String;
    fn read(&self, path: &Path) -> Option<String>;
    fn exists(&self, path: &Path) -> bool;
    fn is_socket(&self, path: &Path) -> bool;
    fn uid(&self) -> u32;
}

fn forced_file(value: &str) -> bool {
    let value = value.trim();
    value == "1" || value.eq_ignore_ascii_case("true")
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn macos(force: &str) -> Storage {
    if forced_file(force) {
        Storage::File(FORCE_FILE)
    } else {
        Storage::Keychain
    }
}

/// agy's decision on Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn decide(env: &dyn Environment) -> Storage {
    if forced_file(&env.var(FORCE_FILE)) {
        return Storage::File(FORCE_FILE);
    }
    if let Some(reason) = without_keyring(env) {
        return Storage::File(reason);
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
    }
    impl Default for Fake {
        fn default() -> Self {
            Self {
                vars: HashMap::from([("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus")]),
                files: HashMap::new(),
                sockets: vec![],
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
        fn uid(&self) -> u32 {
            1000
        }
    }

    #[test]
    fn a_desktop_session_takes_the_item_first() {
        assert_eq!(decide(&Fake::default()), Storage::ItemFirst);
    }

    #[test]
    fn ssh_env_vars_do_not_put_desktop_copool_in_file_only_mode() {
        for name in ["SSH_TTY", "SSH_CLIENT", "SSH_CONNECTION"] {
            let mut env = Fake::default();
            env.vars.insert(name, "10.0.0.2 5000 22");
            assert_eq!(decide(&env), Storage::ItemFirst);
        }
    }

    #[test]
    fn macos_uses_keychain_unless_file_storage_is_forced() {
        for value in ["", "0", "false", "yes"] {
            assert_eq!(macos(value), Storage::Keychain);
        }
        for value in ["1", "true", " TRUE "] {
            assert_eq!(macos(value), Storage::File(FORCE_FILE));
        }
    }

    #[test]
    fn agy_keeps_to_its_file_where_it_finds_no_usable_keyring() {
        let with = |name, value| {
            let mut env = Fake::default();
            env.vars.insert(name, value);
            decide(&env)
        };
        for name in ["WSL_DISTRO_NAME", "WSL_INTEROP"] {
            assert_eq!(with(name, "Ubuntu"), Storage::File("WSL"));
        }
        for value in ["1", "true", " TRUE "] {
            assert_eq!(with(FORCE_FILE, value), Storage::File(FORCE_FILE));
        }
        for value in ["", "0", "false", "yes"] {
            assert_eq!(with(FORCE_FILE, value), Storage::ItemFirst);
        }

        let mut env = Fake::default();
        env.files.insert("/.dockerenv".into(), String::new());
        assert_eq!(decide(&env), Storage::File("a container"));
        let mut env = Fake::default();
        env.files.insert(
            "/proc/1/cgroup".into(),
            "0::/kubepods/besteffort/pod1".into(),
        );
        assert_eq!(decide(&env), Storage::File("a container"));
        env.files
            .insert("/proc/1/cgroup".into(), "0::/init.scope".into());
        assert_eq!(decide(&env), Storage::ItemFirst);
        let mut env = Fake::default();
        env.files.insert(
            "/proc/sys/kernel/osrelease".into(),
            "5.15.153.1-Microsoft-standard-WSL2".into(),
        );
        assert_eq!(decide(&env), Storage::File("WSL"));
    }

    #[test]
    fn without_a_bus_address_the_default_bus_decides() {
        for address in ["", "none:", "disabled:"] {
            let mut env = Fake::default();
            env.vars.insert("DBUS_SESSION_BUS_ADDRESS", address);
            assert_eq!(decide(&env), Storage::File("no D-Bus session bus"));
            env.sockets.push("/run/user/1000/bus".into());
            assert_eq!(decide(&env), Storage::ItemFirst);
            env.vars.insert("XDG_RUNTIME_DIR", "/tmp/runtime");
            assert_eq!(decide(&env), Storage::File("no D-Bus session bus"));
            env.sockets.push("/tmp/runtime/bus".into());
            assert_eq!(decide(&env), Storage::ItemFirst);
        }
    }

    #[test]
    fn a_keyring_timeout_keeps_agy_on_its_file_for_an_hour() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let storage = decide(&Fake::default());
        assert_eq!(storage.with_timeout_marker(&settings), Storage::ItemFirst);
        remember_timeout(&settings);
        assert_eq!(
            storage.with_timeout_marker(&settings),
            Storage::File("a recent keyring timeout")
        );
        assert_eq!(
            Storage::Later.with_timeout_marker(&settings),
            Storage::Later
        );
        assert_eq!(
            Storage::Keychain.with_timeout_marker(&settings),
            Storage::Keychain
        );
        let marker = std::fs::File::options()
            .write(true)
            .open(dir.path().join(MARKER))
            .unwrap();
        marker
            .set_modified(std::time::SystemTime::now() - MARKER_LIFETIME)
            .unwrap();
        assert_eq!(storage.with_timeout_marker(&settings), Storage::ItemFirst);
    }
}
