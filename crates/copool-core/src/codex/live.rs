//! Where Codex keeps the login it uses, as `cli_auth_credentials_store` in
//! its `config.toml` tells it: `file`, the default, in `auth.json`;
//! `keyring` in the system's credential store, as service `Codex Auth` and
//! account `cli|` and the first 16 hex digits of the SHA-256 of the home's
//! canonical path; `auto` there, else in `auth.json`; `ephemeral` only in
//! Codex's own memory, which Copool cannot reach. As Codex does, a login
//! saved to the credential store removes `auth.json`, which `auto` would
//! read instead should the store fail. Codex's encrypted
//! `secret_auth_storage` (its default on Windows) is not supported.
//!
//! On macOS the item is reached directly (`crate::claude::keychain`): a
//! background read fails instead of asking, and an update keeps the item's
//! access settings. Elsewhere it is the `keyring` entry Codex itself uses.
use crate::{persistence::write_json, vault::KeychainAccess};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};
use toml_edit::{DocumentMut, Item};

type Result<T> = std::result::Result<T, String>;

const SERVICE: &str = "Codex Auth";
/// The item, as errors name it.
const ITEM: &str = "Codex's login in the system credential store";
const EPHEMERAL: &str =
    "Codex keeps its login only in its own memory (cli_auth_credentials_store = \"ephemeral\")";
const SECRET_STORAGE: &str =
    "Codex's encrypted credential storage (features.secret_auth_storage) is not supported";

/// Codex's `cli_auth_credentials_store`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    File,
    Keyring,
    Auto,
    Ephemeral,
}
/// Where a login was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    File,
    Keyring,
}
struct Settings {
    mode: Mode,
    /// Codex's encrypted secrets file in place of the keyring entry.
    secret_auth_storage: bool,
}
fn settings(config: &Path) -> Result<Settings> {
    let text = match fs::read_to_string(config) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("Cannot read Codex's config.toml: {e}")),
    };
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|_| "Cannot parse Codex's config.toml".to_owned())?;
    let mode = match doc.get("cli_auth_credentials_store") {
        None => Mode::File,
        Some(item) => match item.as_str() {
            Some("file") => Mode::File,
            Some("keyring") => Mode::Keyring,
            Some("auto") => Mode::Auto,
            Some("ephemeral") => Mode::Ephemeral,
            _ => return Err("Unknown cli_auth_credentials_store in Codex's config.toml".into()),
        },
    };
    let secret_auth_storage = doc
        .get("features")
        .and_then(|features| features.get("secret_auth_storage"))
        .and_then(Item::as_bool)
        .unwrap_or(cfg!(windows));
    Ok(Settings {
        mode,
        secret_auth_storage,
    })
}

/// Codex's keyring account for its home: a digest of its canonical path.
fn keyring_account(home: &Path) -> String {
    use sha2::{Digest, Sha256};
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let digest = Sha256::digest(home.to_string_lossy().as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("cli|{hex}")
}

/// Codex's login for the home of `auth.json`, wherever its configuration
/// keeps it.
pub(crate) struct Live {
    file: PathBuf,
}
impl Live {
    /// The login of the Codex home holding this `auth.json`.
    pub(crate) fn new(file: &Path) -> Self {
        Self { file: file.into() }
    }
    fn home(&self) -> &Path {
        self.file.parent().unwrap_or(Path::new("."))
    }
    fn settings(&self) -> Result<Settings> {
        settings(&self.file.with_file_name("config.toml"))
    }
    fn account(&self) -> String {
        keyring_account(self.home())
    }
    /// The login Codex uses: none when there is none; an error when it
    /// cannot be read.
    pub(crate) async fn read(&self, access: KeychainAccess) -> Result<Option<Value>> {
        Ok(self.find(access).await?.map(|(_, login)| login))
    }
    async fn find(&self, access: KeychainAccess) -> Result<Option<(Source, Value)>> {
        let settings = self.settings()?;
        let file = || Ok(self.read_file()?.map(|login| (Source::File, login)));
        let keyring = || async {
            if settings.secret_auth_storage {
                return Err(SECRET_STORAGE.to_owned());
            }
            Ok(read_keyring(&self.account(), access)
                .await?
                .map(|login| (Source::Keyring, login)))
        };
        match settings.mode {
            Mode::File => file(),
            Mode::Keyring => keyring().await,
            // As in Codex, the file serves when the store has no login or
            // fails; a store that fails with no file is unreadable.
            Mode::Auto => match keyring().await {
                Ok(Some(found)) => Ok(Some(found)),
                Ok(None) => file(),
                Err(error) => match file() {
                    Ok(Some(found)) => Ok(Some(found)),
                    _ => Err(error),
                },
            },
            Mode::Ephemeral => Err(EPHEMERAL.into()),
        }
    }
    fn read_file(&self) -> Result<Option<Value>> {
        match fs::read(&self.file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| format!("Invalid Codex auth: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    /// Gives Codex the login `next` makes of the one it uses (none when
    /// there is none or it cannot be read), where Codex reads it: with
    /// `auto`, where its login was found, or where Codex would save one.
    pub(crate) async fn replace(
        &self,
        access: KeychainAccess,
        next: impl FnOnce(Option<&Value>) -> Result<Value>,
    ) -> Result<()> {
        let settings = self.settings()?;
        let found = self.find(access).await;
        let login = next(found.as_ref().ok().and_then(Option::as_ref).map(|(_, l)| l))?;
        let to_keyring = match settings.mode {
            Mode::File => false,
            Mode::Keyring => true,
            Mode::Auto => !matches!(found, Ok(Some((Source::File, _)))),
            Mode::Ephemeral => return Err(EPHEMERAL.into()),
        };
        if !to_keyring {
            return write_json(&self.file, &login);
        }
        let saved = if settings.secret_auth_storage {
            Err(SECRET_STORAGE.to_owned())
        } else {
            write_keyring(&self.account(), &login, access).await
        };
        match saved {
            Ok(()) => {
                // Codex removes the file its store replaces.
                if let Err(e) = fs::remove_file(&self.file) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        log::warn!("Cannot remove Codex's auth.json beside its keyring login: {e}");
                    }
                }
                Ok(())
            }
            // Codex, finding no login, saves to the file when its store fails.
            Err(_) if settings.mode == Mode::Auto && matches!(found, Ok(None)) => {
                write_json(&self.file, &login)
            }
            Err(error) => Err(error),
        }
    }
}

async fn read_keyring(account: &str, access: KeychainAccess) -> Result<Option<Value>> {
    let account = account.to_owned();
    let text = tokio::task::spawn_blocking(move || system::read(&account, access))
        .await
        .map_err(|e| e.to_string())??;
    text.map(|text| serde_json::from_str(&text).map_err(|_| format!("{ITEM} is not a Codex login")))
        .transpose()
}
async fn write_keyring(account: &str, login: &Value, access: KeychainAccess) -> Result<()> {
    let (account, text) = (account.to_owned(), login.to_string());
    tokio::task::spawn_blocking(move || system::write(&account, &text, access))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(all(target_os = "macos", not(test)))]
mod system {
    use super::*;
    use crate::claude::keychain;
    pub(super) fn read(account: &str, access: KeychainAccess) -> Result<Option<String>> {
        keychain::read_item(SERVICE, account, access, ITEM)?
            .map(|bytes| String::from_utf8(bytes).map_err(|_| format!("{ITEM} is not text")))
            .transpose()
    }
    pub(super) fn write(account: &str, text: &str, access: KeychainAccess) -> Result<()> {
        keychain::write_item(SERVICE, account, SERVICE, text.as_bytes(), access, ITEM)
    }
}

/// The `keyring` entry Codex itself uses, on a plain thread: keyring's
/// Linux backend runs its own `block_on`, which panics on a Tokio thread.
#[cfg(all(any(target_os = "linux", target_os = "windows"), not(test)))]
mod system {
    use super::*;
    fn with_entry<T: Send + 'static>(
        account: &str,
        call: impl FnOnce(keyring::Entry) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let account = account.to_owned();
        std::thread::spawn(move || {
            call(keyring::Entry::new(SERVICE, &account).map_err(|e| e.to_string())?)
        })
        .join()
        .map_err(|_| "The system keyring failed".to_string())?
    }
    pub(super) fn read(account: &str, _: KeychainAccess) -> Result<Option<String>> {
        with_entry(account, |entry| match entry.get_password() {
            Ok(text) => Ok(Some(text)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(format!("Access to {ITEM} failed: {e}")),
        })
    }
    pub(super) fn write(account: &str, text: &str, _: KeychainAccess) -> Result<()> {
        let text = text.to_owned();
        with_entry(account, move |entry| {
            entry
                .set_password(&text)
                .map_err(|e| format!("Could not write {ITEM}: {e}"))
        })
    }
}

#[cfg(all(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    not(test)
))]
mod system {
    use super::*;
    pub(super) fn read(_: &str, _: KeychainAccess) -> Result<Option<String>> {
        Err(format!("{ITEM} is not supported on this platform"))
    }
    pub(super) fn write(_: &str, _: &str, _: KeychainAccess) -> Result<()> {
        Err(format!("{ITEM} is not supported on this platform"))
    }
}

/// The credential store in memory, by keyring account: an entry, or the
/// error its access fails with.
#[cfg(test)]
pub(crate) mod system {
    use super::*;
    use std::{collections::HashMap, sync::LazyLock, sync::Mutex};

    type Entry = std::result::Result<String, String>;
    static ENTRIES: LazyLock<Mutex<HashMap<String, Entry>>> = LazyLock::new(Default::default);

    /// Sets the home's entry; none removes it.
    pub(crate) fn set(home: &Path, entry: Option<Entry>) {
        let account = keyring_account(home);
        let mut entries = ENTRIES.lock().unwrap();
        match entry {
            Some(entry) => entries.insert(account, entry),
            None => entries.remove(&account),
        };
    }
    pub(crate) fn get(home: &Path) -> Option<Entry> {
        ENTRIES.lock().unwrap().get(&keyring_account(home)).cloned()
    }
    pub(super) fn read(account: &str, _: KeychainAccess) -> Result<Option<String>> {
        ENTRIES.lock().unwrap().get(account).cloned().transpose()
    }
    pub(super) fn write(account: &str, text: &str, _: KeychainAccess) -> Result<()> {
        let mut entries = ENTRIES.lock().unwrap();
        if let Some(Err(error)) = entries.get(account) {
            return Err(error.clone());
        }
        entries.insert(account.to_owned(), Ok(text.to_owned()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Home {
        dir: tempfile::TempDir,
    }
    impl Home {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }
        fn path(&self) -> &Path {
            self.dir.path()
        }
        fn live(&self) -> Live {
            Live::new(&self.path().join("auth.json"))
        }
        fn config(&self, text: &str) {
            fs::write(self.path().join("config.toml"), text).unwrap();
        }
        fn store(&self, mode: &str) {
            self.config(&format!(
                "model = \"x\"\ncli_auth_credentials_store = \"{mode}\"\n[features]\nsecret_auth_storage = false\n"
            ));
        }
        fn file(&self, token: &str) {
            write_json(&self.path().join("auth.json"), &login(token)).unwrap();
        }
        fn file_token(&self) -> Option<String> {
            let bytes = fs::read(self.path().join("auth.json")).ok()?;
            token(&serde_json::from_slice(&bytes).unwrap())
        }
        fn keyring(&self, token: Option<&str>) {
            system::set(self.path(), token.map(|t| Ok(login(t).to_string())));
        }
        fn keyring_fails(&self) {
            system::set(self.path(), Some(Err("denied".into())));
        }
        fn keyring_token(&self) -> Option<String> {
            token(&serde_json::from_str(&system::get(self.path())?.ok()?).unwrap())
        }
        async fn read(&self) -> Result<Option<String>> {
            Ok(self
                .live()
                .read(KeychainAccess::Background)
                .await?
                .as_ref()
                .and_then(token))
        }
        async fn replace(&self, token: &str) -> Result<()> {
            let next = login(token);
            self.live()
                .replace(KeychainAccess::Interactive, |_| Ok(next))
                .await
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            system::set(self.path(), None);
        }
    }
    fn login(token: &str) -> Value {
        json!({"tokens": {"access_token": token}})
    }
    fn token(login: &Value) -> Option<String> {
        login["tokens"]["access_token"].as_str().map(str::to_owned)
    }

    #[tokio::test]
    async fn reads_follow_the_configured_store() {
        let home = Home::new();
        home.file("file");
        home.keyring(Some("keyring"));
        // No config.toml, or the default store: only auth.json counts.
        assert_eq!(home.read().await, Ok(Some("file".into())));
        home.store("file");
        assert_eq!(home.read().await, Ok(Some("file".into())));
        home.store("keyring");
        assert_eq!(home.read().await, Ok(Some("keyring".into())));
        home.store("auto");
        assert_eq!(home.read().await, Ok(Some("keyring".into())));
        home.store("ephemeral");
        assert!(home.read().await.is_err());
        home.store("unknown");
        assert!(home.read().await.is_err());
        home.config("cli_auth_credentials_store = [");
        assert!(home.read().await.is_err());
        // The keyring mode never reads the file.
        home.store("keyring");
        home.keyring(None);
        assert_eq!(home.read().await, Ok(None));
        home.keyring_fails();
        assert!(home.read().await.is_err());
    }

    #[tokio::test]
    async fn auto_reads_the_file_when_the_store_has_no_login_or_fails() {
        let home = Home::new();
        home.store("auto");
        home.file("file");
        assert_eq!(home.read().await, Ok(Some("file".into())));
        home.keyring_fails();
        assert_eq!(home.read().await, Ok(Some("file".into())));
        // With no file, the store's failure is the answer.
        fs::remove_file(home.path().join("auth.json")).unwrap();
        assert!(home.read().await.is_err());
        home.keyring(None);
        assert_eq!(home.read().await, Ok(None));
    }

    #[tokio::test]
    async fn encrypted_secret_storage_is_unsupported() {
        let home = Home::new();
        home.file("file");
        home.keyring(Some("keyring"));
        home.config(
            "cli_auth_credentials_store = \"keyring\"\n[features]\nsecret_auth_storage = true\n",
        );
        assert!(home.read().await.is_err());
        assert!(home.replace("next").await.is_err());
        assert_eq!(home.keyring_token().as_deref(), Some("keyring"));
        home.config(
            "cli_auth_credentials_store = \"auto\"\n[features]\nsecret_auth_storage = true\n",
        );
        assert_eq!(home.read().await, Ok(Some("file".into())));
        // Its default is Windows', on every store.
        home.config("[features]\nother = true\n");
        assert_eq!(
            settings(&home.path().join("config.toml"))
                .unwrap()
                .secret_auth_storage,
            cfg!(windows)
        );
    }

    #[tokio::test]
    async fn writes_go_where_codex_reads_and_a_keyring_login_replaces_the_file() {
        let home = Home::new();
        home.file("file");
        home.replace("written").await.unwrap();
        assert_eq!(home.file_token().as_deref(), Some("written"));
        assert_eq!(home.keyring_token(), None);

        home.store("keyring");
        home.replace("keyring").await.unwrap();
        assert_eq!(home.keyring_token().as_deref(), Some("keyring"));
        assert!(!home.path().join("auth.json").exists());
        assert_eq!(home.read().await, Ok(Some("keyring".into())));
        // A store that fails is the write's error; nothing else is touched.
        home.file("file");
        home.keyring_fails();
        assert!(home.replace("next").await.is_err());
        assert_eq!(home.file_token().as_deref(), Some("file"));

        home.store("ephemeral");
        assert!(home.replace("next").await.is_err());
    }

    #[tokio::test]
    async fn auto_writes_where_the_login_is_or_where_codex_would_save_one() {
        let home = Home::new();
        home.store("auto");
        // Codex's login is in the file while the store has none.
        home.file("file");
        home.replace("to-file").await.unwrap();
        assert_eq!(home.file_token().as_deref(), Some("to-file"));
        assert_eq!(home.keyring_token(), None);
        // In the store: there, and the file goes.
        home.keyring(Some("keyring"));
        home.replace("to-keyring").await.unwrap();
        assert_eq!(home.keyring_token().as_deref(), Some("to-keyring"));
        assert!(!home.path().join("auth.json").exists());
        // No login anywhere: the store, as Codex saves.
        home.keyring(None);
        home.replace("new").await.unwrap();
        assert_eq!(home.keyring_token().as_deref(), Some("new"));
        // An unreadable store with no file is not written around.
        home.keyring_fails();
        assert!(home.replace("next").await.is_err());
        assert!(!home.path().join("auth.json").exists());
    }

    #[tokio::test]
    async fn the_next_login_is_made_from_the_one_codex_uses() {
        let home = Home::new();
        home.store("keyring");
        home.keyring(Some("current"));
        let mut seen = None;
        home.live()
            .replace(KeychainAccess::Background, |current| {
                seen = current.and_then(token);
                Ok(login("next"))
            })
            .await
            .unwrap();
        assert_eq!(seen.as_deref(), Some("current"));
        assert_eq!(home.keyring_token().as_deref(), Some("next"));
    }

    #[test]
    fn the_keyring_account_is_codexs() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        use sha2::{Digest, Sha256};
        let hex: String = Sha256::digest(canonical.to_string_lossy().as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(keyring_account(dir.path()), format!("cli|{}", &hex[..16]));
    }
}
