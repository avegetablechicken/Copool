//! The login Antigravity uses: one item of the system's credential store,
//! service `gemini` and account `antigravity`, as `agy` keeps it through
//! go-keyring. It holds an OAuth token as JSON (`{"token": {"access_token",
//! "refresh_token", "expiry", …}}`), on macOS wrapped as
//! `go-keyring-base64:`, and on macOS reached only through `/usr/bin/security`
//! (see `super::security`). A switch writes another account's document there,
//! in the same form; a renewal of the login it holds updates its tokens in
//! place, and nothing else. agy also keeps `TOKEN_FILE` beside its
//! settings. The pool follows agy's storage order on Linux and prefers
//! the Keychain on macOS unless file storage is forced (`super::storage`).
//! Windows follows the later login. The login document is read and written
//! by `crate::pool_login::antigravity`.
use crate::vault::KeychainAccess;

type Result<T> = std::result::Result<T, String>;

pub(crate) const SERVICE: &str = "gemini";
pub(crate) const ACCOUNT: &str = "antigravity";
/// agy's login file beside its settings, which it uses instead of the item
/// over SSH: the same document, unwrapped.
pub(crate) const TOKEN_FILE: &str = "antigravity-oauth-token";
/// The item, as errors name it.
pub(super) const ITEM: &str = "the Antigravity login (Keychain item gemini/antigravity)";

/// Where Antigravity's login item is kept; tests use memory.
pub(crate) trait LiveStore: Send + Sync {
    fn read(&self, access: KeychainAccess) -> crate::pool::Response<'_, Option<Vec<u8>>>;
    fn write(&self, bytes: Vec<u8>, access: KeychainAccess) -> crate::pool::Response<'_, ()>;
}

/// The item in the system's credential store: on macOS through
/// `/usr/bin/security`, as agy reaches it.
#[cfg(all(target_os = "macos", not(test)))]
pub(crate) fn system_store() -> std::sync::Arc<dyn LiveStore> {
    std::sync::Arc::new(super::security::Keychain::default())
}
#[cfg(all(not(target_os = "macos"), not(test)))]
pub(crate) fn system_store() -> std::sync::Arc<dyn LiveStore> {
    std::sync::Arc::new(SystemStore)
}
/// go-keyring's entry, through the system's keyring API.
#[cfg(not(target_os = "macos"))]
pub(crate) struct SystemStore;
/// go-keyring's Windows credential `gemini:antigravity`.
#[cfg(target_os = "windows")]
fn with_entry<T: Send + 'static>(
    call: impl FnOnce(keyring::Entry) -> Result<T> + Send + 'static,
) -> Result<T> {
    let entry = || {
        let entry =
            keyring::Entry::new_with_target(&format!("{SERVICE}:{ACCOUNT}"), SERVICE, ACCOUNT);
        entry.map_err(|e| e.to_string())
    };
    // Keep native credential calls off the asynchronous worker.
    std::thread::spawn(move || call(entry()?))
        .join()
        .map_err(|_| "The system keyring failed".to_string())?
}
#[cfg(target_os = "windows")]
impl LiveStore for SystemStore {
    fn read(&self, _: KeychainAccess) -> crate::pool::Response<'_, Option<Vec<u8>>> {
        Box::pin(async {
            tokio::task::spawn_blocking(|| {
                with_entry(|entry| match entry.get_secret() {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(keyring::Error::NoEntry) => Ok(None),
                    Err(e) => Err(format!("{ITEM} access failed: {e}")),
                })
            })
            .await
            .map_err(|e| e.to_string())?
        })
    }
    fn write(&self, bytes: Vec<u8>, _: KeychainAccess) -> crate::pool::Response<'_, ()> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                with_entry(move |entry| {
                    entry
                        .set_secret(&bytes)
                        .map_err(|e| format!("Could not write {ITEM}: {e}"))
                })
            })
            .await
            .map_err(|e| e.to_string())?
        })
    }
}

/// go-keyring searches the login collection (or the default alias if it
/// does not exist) using only service/username. keyring-rs's target=default
/// lookup and legacy fallback do not have the same collection semantics.
#[cfg(target_os = "linux")]
fn with_linux_collection<T: Send + 'static>(
    call: impl FnOnce(
            secret_service::blocking::Collection<'_>,
        ) -> std::result::Result<T, secret_service::Error>
        + Send
        + 'static,
) -> Result<T> {
    // zbus's blocking interface must not nest its runtime in a Tokio
    // worker, including spawn_blocking's runtime context.
    std::thread::spawn(move || {
        use secret_service::{blocking::SecretService, EncryptionType};
        let session = SecretService::connect(EncryptionType::Plain).map_err(|e| e.to_string())?;
        let collection = session.get_all_collections().ok().and_then(|collections| {
            collections
                .into_iter()
                .find(|c| c.collection_path.as_str() == "/org/freedesktop/secrets/collection/login")
        });
        let collection = match collection {
            Some(collection) => collection,
            None => session
                .get_default_collection()
                .map_err(|e| e.to_string())?,
        };
        collection.unlock().map_err(|e| e.to_string())?;
        call(collection).map_err(|e| e.to_string())
    })
    .join()
    .map_err(|_| "The system keyring failed".to_string())?
}

#[cfg(target_os = "linux")]
impl LiveStore for SystemStore {
    fn read(&self, _: KeychainAccess) -> crate::pool::Response<'_, Option<Vec<u8>>> {
        Box::pin(async {
            tokio::task::spawn_blocking(|| {
                with_linux_collection(|collection| {
                    let items = collection.search_items(std::collections::HashMap::from([
                        ("service", SERVICE),
                        ("username", ACCOUNT),
                    ]))?;
                    let Some(item) = items.first() else {
                        return Ok(None);
                    };
                    item.unlock()?;
                    item.get_secret().map(Some)
                })
                .map_err(|e| format!("{ITEM} access failed: {e}"))
            })
            .await
            .map_err(|e| e.to_string())?
        })
    }

    fn write(&self, bytes: Vec<u8>, _: KeychainAccess) -> crate::pool::Response<'_, ()> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                with_linux_collection(move |collection| {
                    collection.create_item(
                        "Password for 'antigravity' on 'gemini'",
                        std::collections::HashMap::from([
                            ("service", SERVICE),
                            ("username", ACCOUNT),
                        ]),
                        &bytes,
                        true,
                        "text/plain; charset=utf-8",
                    )?;
                    Ok(())
                })
                .map_err(|e| format!("Could not write {ITEM}: {e}"))
            })
            .await
            .map_err(|e| e.to_string())?
        })
    }
}
