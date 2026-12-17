//! Direct SecItem access: background work fails instead of displaying UI.
use super::{parse_credentials, KeychainAccess, Result};
use core_foundation::{
    base::TCFType,
    data::CFData,
    dictionary::CFDictionary,
    string::{CFString, CFStringRef},
};
use security_framework::{
    base::Error,
    passwords::{self, PasswordOptions},
};
use security_framework_sys::{
    item::{kSecAttrAccount, kSecUseAuthenticationUI, kSecValueData},
    keychain_item::{SecItemDelete, SecItemUpdate},
};
use serde_json::Value;

#[link(name = "Security", kind = "framework")]
extern "C" {
    // Not exposed by security-framework-sys 2.x.
    static kSecUseAuthenticationUIFail: CFStringRef;
}

#[allow(deprecated)] // PasswordOptions has no authentication-UI setter.
fn options(service: &str, account: Option<&str>, access: KeychainAccess) -> PasswordOptions {
    let mut options = PasswordOptions::new_generic_password(service, account.unwrap_or_default());
    if account.is_none() {
        let key = unsafe { CFString::wrap_under_get_rule(kSecAttrAccount) };
        options.query.retain(|(name, _)| *name != key);
    }
    if access == KeychainAccess::Background {
        options.query.push(unsafe {
            (
                CFString::wrap_under_get_rule(kSecUseAuthenticationUI),
                CFString::wrap_under_get_rule(kSecUseAuthenticationUIFail).into_CFType(),
            )
        });
    }
    options
}

fn read_with(
    user: &str,
    mut query: impl FnMut(Option<&str>) -> std::result::Result<Vec<u8>, Error>,
) -> Result<Option<Value>> {
    let accounts = if user.is_empty() {
        vec![None]
    } else {
        vec![Some(user), None]
    };
    for account in accounts {
        match query(account) {
            Ok(bytes) => {
                return parse_credentials(&bytes)
                    .map(Some)
                    .ok_or_else(|| "Invalid Claude Code Keychain credentials".into())
            }
            Err(error) if error.code() == -25300 => continue, // Only absent items allow fallback.
            Err(error) => return Err(format!("Claude Code Keychain access failed: {error}")),
        }
    }
    Ok(None)
}

pub(super) async fn read(service: &str, access: KeychainAccess) -> Result<Option<Value>> {
    #[cfg(test)]
    if let Some(document) = testing::read(service) {
        return Ok(Some(document));
    }
    let service = service.to_owned();
    tokio::task::spawn_blocking(move || {
        let user = std::env::var("USER").unwrap_or_default();
        read_with(&user, |account| {
            passwords::generic_password(options(&service, account, access))
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The item a read would find: `user`'s, or else the one item of the service
/// under another account name. `Ok(false)` when there is none to update.
fn update_resolving(
    user: &str,
    mut update: impl FnMut(&str) -> Result<bool>,
    accounts: impl FnOnce() -> Result<Vec<String>>,
) -> Result<bool> {
    if update(user)? {
        return Ok(true);
    }
    match accounts()?.as_slice() {
        [] => Ok(false),
        [other] if other != user => update(other),
        [_] => Ok(false),
        _ => Err("Several Claude Code Keychain entries exist; keep only one".into()),
    }
}

/// The account names of the service's items; attributes need no access.
fn accounts(service: &str, access: KeychainAccess) -> Result<Vec<String>> {
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
    let found = ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(service)
        .load_attributes(true)
        .skip_authenticated_items(access == KeychainAccess::Background)
        .limit(Limit::All)
        .search();
    match found {
        Ok(items) => Ok(items
            .iter()
            .filter_map(|item| item.simplify_dict()?.remove("acct"))
            .collect()),
        Err(error) if error.code() == -25300 => Ok(vec![]),
        Err(error) => Err(format!("Claude Code Keychain access failed: {error}")),
    }
}

fn update(service: &str, user: &str, bytes: &[u8], access: KeychainAccess) -> Result<bool> {
    // Reads fall back to an item under another account name; write that one.
    update_resolving(
        user,
        |account| update_account(service, account, bytes, access),
        || accounts(service, access),
    )
}

// Update only value data: never replace the existing access/partition settings.
// Do not use set_generic_password here: its add-before-update path can disturb
// the ACL of a shared Claude Code item even when adding reports a duplicate.
#[allow(deprecated)]
fn update_account(
    service: &str,
    account: &str,
    bytes: &[u8],
    access: KeychainAccess,
) -> Result<bool> {
    update_item(
        service,
        account,
        bytes,
        access,
        "the Claude Code Keychain entry",
    )
}
#[allow(deprecated)]
fn update_item(
    service: &str,
    account: &str,
    bytes: &[u8],
    access: KeychainAccess,
    item: &str,
) -> Result<bool> {
    let query = options(service, Some(account), access);
    let query = CFDictionary::from_CFType_pairs(&query.query);
    let attributes = value_attributes(bytes);
    // SAFETY: Both owned dictionaries remain alive for the Security call.
    let status = unsafe {
        SecItemUpdate(
            query.as_concrete_TypeRef(),
            attributes.as_concrete_TypeRef(),
        )
    };
    match status {
        0 => Ok(true),
        -25300 => Ok(false),
        code => Err(format!(
            "Could not update {item}: {}",
            Error::from_code(code)
        )),
    }
}
/// An item of Copool's own. Copool creates it, so only Copool reads it
/// without asking; after a build changes Copool's signature, the user is asked
/// again, which background access never does.
pub(crate) fn read_private(
    service: &str,
    account: &str,
    access: KeychainAccess,
) -> Result<Option<Vec<u8>>> {
    read_item(service, account, access, "Copool's Keychain item")
}
pub(crate) fn write_private(
    service: &str,
    account: &str,
    label: &str,
    bytes: &[u8],
    access: KeychainAccess,
) -> Result<()> {
    write_item(
        service,
        account,
        label,
        bytes,
        access,
        "Copool's Keychain item",
    )
}
/// A generic password item, `item` as errors name it; none when absent. A
/// background read fails instead of asking.
pub(crate) fn read_item(
    service: &str,
    account: &str,
    access: KeychainAccess,
    item: &str,
) -> Result<Option<Vec<u8>>> {
    match passwords::generic_password(options(service, Some(account), access)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.code() == -25300 => Ok(None),
        Err(error) => Err(format!("Access to {item} failed: {error}")),
    }
}
/// Updates the item's value, keeping its access settings, or creates it
/// with this label when there is none.
pub(crate) fn write_item(
    service: &str,
    account: &str,
    label: &str,
    bytes: &[u8],
    access: KeychainAccess,
    item: &str,
) -> Result<()> {
    if update_item(service, account, bytes, access, item)? {
        return Ok(());
    }
    let mut created = options(service, Some(account), access);
    created.set_label(label);
    passwords::set_generic_password_options(bytes, created)
        .map_err(|error| format!("Could not create {item}: {error}"))
}
fn value_attributes(bytes: &[u8]) -> CFDictionary<CFString, core_foundation::base::CFType> {
    CFDictionary::from_CFType_pairs(&[(
        unsafe { CFString::wrap_under_get_rule(kSecValueData) },
        CFData::from_buffer(bytes).into_CFType(),
    )])
}

fn creation_command(
    service: &str,
    user: &str,
    bytes: &[u8],
    access: KeychainAccess,
) -> Result<String> {
    if access != KeychainAccess::Interactive {
        return Err("Import or switch the Claude login manually before automatic switching".into());
    }
    if user.is_empty()
        || [service, user]
            .iter()
            .any(|v| v.chars().any(|c| c.is_control() || c == '\"' || c == '\\'))
    {
        return Err("Unsupported Keychain service or account name".into());
    }
    // Deliberately omit -U: a concurrent creator must not have its item overwritten.
    let command = format!(
        "add-generic-password -a \"{user}\" -s \"{service}\" -X \"{}\"\n",
        super::hex(bytes)
    );
    // security's interactive parser has a bounded line buffer. Never fall back
    // to placing a large credential in process arguments.
    if command.len() > 4095 {
        return Err("Claude credentials are too large to create through the Keychain tool; sign in with Claude Code first".into());
    }
    Ok(command)
}

/// Removes `$USER`'s item, the one a write creates when there was none.
#[allow(deprecated)]
pub(super) async fn delete(service: &str, access: KeychainAccess) -> Result<()> {
    let service = service.to_owned();
    tokio::task::spawn_blocking(move || {
        let user = std::env::var("USER").unwrap_or_default();
        if user.is_empty() {
            return Err("The Keychain account name is unavailable".into());
        }
        let query = options(&service, Some(&user), access);
        let query = CFDictionary::from_CFType_pairs(&query.query);
        // SAFETY: The owned dictionary remains alive for the Security call.
        match unsafe { SecItemDelete(query.as_concrete_TypeRef()) } {
            0 | -25300 => Ok(()),
            code => Err(format!(
                "Could not remove the Claude Code Keychain entry: {}",
                Error::from_code(code)
            )),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(super) async fn write(service: &str, document: &Value, access: KeychainAccess) -> Result<()> {
    #[cfg(test)]
    if testing::write(service, document) {
        return Ok(());
    }
    let user = std::env::var("USER").unwrap_or_default();
    if user.is_empty() {
        return Err("The Keychain account name is unavailable".into());
    }
    let bytes = serde_json::to_vec(document).map_err(|e| e.to_string())?;
    let (owned_service, owned_user, owned_bytes) =
        (service.to_owned(), user.clone(), bytes.clone());
    let updated = tokio::task::spawn_blocking(move || {
        update(&owned_service, &owned_user, &owned_bytes, access)
    })
    .await
    .map_err(|e| e.to_string())??;
    if updated {
        return Ok(());
    }
    let command = creation_command(service, &user, &bytes, access)?;
    // A new shared item is created by the same system tool Claude Code uses.
    create_with_tool(&command, "Could not create the Claude Code Keychain entry").await
}

/// In-memory items for testing the Keychain/file write sequence without
/// accessing Security.framework. Each test owns a unique service; dropping
/// it removes the item, including after an assertion fails.
#[cfg(test)]
pub(super) mod testing {
    use super::*;
    use std::{collections::HashMap, sync::LazyLock, sync::Mutex};

    static ITEMS: LazyLock<Mutex<HashMap<String, Vec<Value>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(crate) struct Item(pub(crate) String);
    impl Item {
        pub(crate) fn new(document: Value) -> Self {
            let service = format!("copool-test-{}", uuid::Uuid::new_v4());
            ITEMS
                .lock()
                .unwrap()
                .insert(service.clone(), vec![document]);
            Self(service)
        }
        pub(crate) fn writes(&self) -> Vec<Value> {
            ITEMS.lock().unwrap()[&self.0][1..].to_vec()
        }
    }
    impl Drop for Item {
        fn drop(&mut self) {
            ITEMS.lock().unwrap().remove(&self.0);
        }
    }
    pub(super) fn read(service: &str) -> Option<Value> {
        ITEMS.lock().unwrap().get(service)?.last().cloned()
    }
    pub(super) fn write(service: &str, document: &Value) -> bool {
        let mut items = ITEMS.lock().unwrap();
        let Some(history) = items.get_mut(service) else {
            return false;
        };
        history.push(document.clone());
        true
    }
}

/// Creates an item through `security -i`, so that the system tool, which
/// the tools sharing these items read them with, is trusted with it.
/// Credentials travel only over stdin, never in argv or diagnostic messages.
async fn create_with_tool(command: &str, failure: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("/usr/bin/security")
        .arg("-i")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("Keychain input unavailable")?;
    stdin
        .write_all(command.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    drop(stdin);
    // Do not kill a request while the user is answering its authorization UI.
    let output = child.wait_with_output().await.map_err(|e| e.to_string())?;
    // Interactive security can exit successfully after a command failure.
    // Errors go to stderr (alongside its `security>` prompt); do not echo them.
    let errors = String::from_utf8_lossy(&output.stderr).replace("security>", "");
    if !output.status.success() || !errors.trim().is_empty() {
        return Err(failure.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The private item against the real Keychain, under a throwaway service
    /// removed afterwards.
    #[test]
    #[ignore = "creates and deletes an item in the login Keychain"]
    fn a_private_item_is_created_updated_and_read_in_the_keychain() {
        let service = format!("io.github.copool.rust.test-{}", std::process::id());
        let account = "accounts";
        let cleanup = || {
            let _ = passwords::delete_generic_password(&service, account);
        };
        cleanup();
        let result = std::panic::catch_unwind(|| {
            assert_eq!(
                read_private(&service, account, KeychainAccess::Background),
                Ok(None)
            );
            write_private(
                &service,
                account,
                "Copool test",
                b"first",
                KeychainAccess::Background,
            )
            .unwrap();
            assert_eq!(
                read_private(&service, account, KeychainAccess::Interactive),
                Ok(Some(b"first".to_vec()))
            );
            write_private(
                &service,
                account,
                "Copool test",
                b"second",
                KeychainAccess::Background,
            )
            .unwrap();
            assert_eq!(
                read_private(&service, account, KeychainAccess::Background),
                Ok(Some(b"second".to_vec()))
            );
        });
        cleanup();
        assert_eq!(
            read_private(&service, account, KeychainAccess::Background),
            Ok(None)
        );
        result.unwrap();
    }

    #[test]
    fn updates_cannot_replace_access_attributes() {
        let attributes = value_attributes(b"synthetic-secret");
        assert_eq!(attributes.len(), 1);
        let key = unsafe { CFString::wrap_under_get_rule(kSecValueData) };
        assert!(attributes.find(key).is_some());
    }

    #[test]
    fn creation_is_interactive_only_and_never_overwrites_an_item() {
        assert!(creation_command("test", "user", b"data", KeychainAccess::Background).is_err());
        let command = creation_command(
            "test",
            "user",
            b"synthetic-secret",
            KeychainAccess::Interactive,
        )
        .unwrap();
        assert!(!command.contains("-U"));
        assert!(!command.contains("synthetic-secret"));
        assert_eq!(command.lines().count(), 1);
        for invalid in ["", "bad\nname", "bad\"name", "bad\\name"] {
            assert!(
                creation_command("test", invalid, b"data", KeychainAccess::Interactive).is_err()
            );
        }
        assert!(creation_command("test", "user", &[0; 4096], KeychainAccess::Interactive).is_err());
    }

    #[test]
    #[allow(deprecated)]
    fn background_queries_explicitly_forbid_authorization_ui() {
        let key = unsafe { CFString::wrap_under_get_rule(kSecUseAuthenticationUI) };
        let fail =
            unsafe { CFString::wrap_under_get_rule(kSecUseAuthenticationUIFail).into_CFType() };
        for account in [Some("test-user"), None] {
            let background = options("test-service", account, KeychainAccess::Background);
            assert!(background
                .query
                .iter()
                .any(|(k, v)| *k == key && *v == fail));
            let interactive = options("test-service", account, KeychainAccess::Interactive);
            assert!(!interactive.query.iter().any(|(k, _)| *k == key));
        }
    }

    #[test]
    fn writes_go_to_the_item_a_read_falls_back_to() {
        let missing = |calls: &mut Vec<String>, account: &str| {
            calls.push(account.to_owned());
            Ok(account != "test-user")
        };
        let mut calls = vec![];
        let updated = update_resolving(
            "test-user",
            |a| missing(&mut calls, a),
            || Ok(vec!["other".into()]),
        );
        assert_eq!(
            (updated, calls),
            (Ok(true), vec!["test-user".into(), "other".into()])
        );
        assert_eq!(
            update_resolving("test-user", |_| Ok(false), || Ok(vec![])),
            Ok(false)
        );
        let several = || Ok(vec!["one".into(), "two".into()]);
        assert!(update_resolving("test-user", |_| Ok(false), several).is_err());
        let mut found = 0;
        assert_eq!(
            update_resolving(
                "test-user",
                |_| Ok(true),
                || {
                    found += 1;
                    Ok(vec![])
                }
            ),
            Ok(true)
        );
        assert_eq!(found, 0);
    }

    #[test]
    fn refusal_or_lock_does_not_retry_with_another_account() {
        for code in [-128, -25293, -25308, -25291] {
            let mut calls = 0;
            assert!(read_with("test-user", |_| {
                calls += 1;
                Err(Error::from_code(code))
            })
            .is_err());
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn missing_item_falls_back_and_empty_user_is_only_queried_once() {
        let mut calls = vec![];
        assert_eq!(
            read_with("test-user", |account| {
                calls.push(account.map(str::to_owned));
                Err(Error::from_code(-25300))
            }),
            Ok(None)
        );
        assert_eq!(calls, vec![Some("test-user".into()), None]);
        let mut count = 0;
        assert_eq!(
            read_with("", |_| {
                count += 1;
                Err(Error::from_code(-25300))
            }),
            Ok(None)
        );
        assert_eq!(count, 1);
    }
}
