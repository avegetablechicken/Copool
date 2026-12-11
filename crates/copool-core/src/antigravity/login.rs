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

/// Checking a lock is silent. Only an explicit action may poll an unlock
/// request, which can open a Secret Service prompt.
#[cfg(any(target_os = "linux", test))]
async fn linux_unlock<E: std::fmt::Display>(
    access: KeychainAccess,
    locked: std::result::Result<bool, E>,
    unlock: impl std::future::Future<Output = std::result::Result<(), E>>,
) -> Result<()> {
    if !locked.map_err(|e| e.to_string())? {
        return Ok(());
    }
    if access == KeychainAccess::Background {
        return Err("Secret Service is locked".into());
    }
    unlock.await.map_err(|e| e.to_string())
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::antigravity::storage::ITEM_LIMIT;
    use secret_service::{Collection, EncryptionType, Item, SecretService};
    use std::collections::HashMap;

    const CONTENT_TYPE: &str = "text/plain; charset=utf-8";

    fn attributes() -> HashMap<&'static str, &'static str> {
        HashMap::from([("service", SERVICE), ("username", ACCOUNT)])
    }

    /// go-keyring searches login, using the default alias only if that
    /// collection is absent. A failed enumeration cannot establish that.
    async fn collection<'a>(
        session: &'a SecretService<'_>,
        access: KeychainAccess,
    ) -> Result<Collection<'a>> {
        let collections = session
            .get_all_collections()
            .await
            .map_err(|e| e.to_string())?;
        let collection = match collections
            .into_iter()
            .find(|c| c.collection_path.as_str() == "/org/freedesktop/secrets/collection/login")
        {
            Some(found) => found,
            None => session
                .get_default_collection()
                .await
                .map_err(|e| e.to_string())?,
        };
        linux_unlock(access, collection.is_locked().await, collection.unlock()).await?;
        Ok(collection)
    }

    async fn first_item<'a>(
        collection: &'a Collection<'_>,
        access: KeychainAccess,
    ) -> Result<Option<Item<'a>>> {
        let items = collection
            .search_items(attributes())
            .await
            .map_err(|e| e.to_string())?;
        let Some(item) = items.into_iter().next() else {
            return Ok(None);
        };
        linux_unlock(access, item.is_locked().await, item.unlock()).await?;
        Ok(Some(item))
    }

    // Keep the D-Bus futures in the caller's task so the five-second read
    // timeout drops the pending request without leaving a worker behind.
    async fn read(access: KeychainAccess) -> Result<Option<Vec<u8>>> {
        let session = SecretService::connect(EncryptionType::Plain)
            .await
            .map_err(|e| e.to_string())?;
        let collection = collection(&session, access).await?;
        let Some(item) = first_item(&collection, access).await? else {
            return Ok(None);
        };
        item.get_secret().await.map(Some).map_err(|e| e.to_string())
    }

    async fn write(bytes: &[u8], access: KeychainAccess) -> Result<()> {
        let session = SecretService::connect(EncryptionType::Plain)
            .await
            .map_err(|e| e.to_string())?;
        let collection = collection(&session, access).await?;
        if let Some(item) = first_item(&collection, access).await? {
            return item
                .set_secret(bytes, CONTENT_TYPE)
                .await
                .map_err(|e| e.to_string());
        }
        // CreateItem may prompt even on an unlocked collection.
        if access == KeychainAccess::Background {
            return Err("Cannot create a Secret Service item in the background".into());
        }
        collection
            .create_item(
                "Password for 'antigravity' on 'gemini'",
                attributes(),
                bytes,
                true,
                CONTENT_TYPE,
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    impl LiveStore for SystemStore {
        fn read(&self, access: KeychainAccess) -> crate::pool::Response<'_, Option<Vec<u8>>> {
            Box::pin(async move {
                read(access)
                    .await
                    .map_err(|e| format!("{ITEM} access failed: {e}"))
            })
        }

        fn write(&self, bytes: Vec<u8>, access: KeychainAccess) -> crate::pool::Response<'_, ()> {
            Box::pin(async move {
                let request = write(&bytes, access);
                match access {
                    KeychainAccess::Interactive => request.await,
                    KeychainAccess::Background => {
                        tokio::time::timeout(ITEM_LIMIT, request)
                            .await
                            .map_err(|_| format!("{ITEM} did not answer in time"))?
                    }
                }
                .map_err(|e| format!("Could not write {ITEM}: {e}"))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeychainAccess::{Background, Interactive};

    #[tokio::test]
    async fn only_an_interactive_request_can_unlock_a_locked_collection_or_item() {
        let calls = std::cell::Cell::new(0);
        let unlock = || async {
            calls.set(calls.get() + 1);
            Ok::<_, &str>(())
        };
        for access in [Background, Interactive] {
            linux_unlock(access, Ok(false), unlock()).await.unwrap();
            assert_eq!(
                linux_unlock(access, Err("unavailable"), unlock())
                    .await
                    .unwrap_err(),
                "unavailable"
            );
        }
        assert!(linux_unlock(Background, Ok(true), unlock()).await.is_err());
        assert_eq!(calls.get(), 0);
        linux_unlock(Interactive, Ok(true), unlock()).await.unwrap();
        assert_eq!(calls.get(), 1);
    }

    #[tokio::test]
    async fn timing_out_drops_the_pending_unlock() {
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        let pending = linux_unlock(Interactive, Ok(true), receiver);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), pending)
                .await
                .is_err()
        );
        assert!(sender.is_closed());
    }
}
