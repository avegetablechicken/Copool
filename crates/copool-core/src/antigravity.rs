//! Antigravity account pool (Google AI Pro): the logins Copool keeps, the
//! one Antigravity uses (`login`), the quota of each (`api`) and switching.
//! As in the Codex pool, the logins are kept in the pool's file in Copool's
//! data directory, with the pool's Sub2api providers (`sub2api`), whose
//! cards put agy on the Gemini API. The local proxy serves agy in that mode.
use crate::{
    application::{Application, SwitchExecution},
    login_store::{Account, Asked, LoginPool, Logins, EXPIRY_MARGIN},
    models::{AccountSummary, Renewal, RENEWAL_OFF},
    pool::{Edit, Hello, Pool, PoolOps, Response},
    utils::now_unix_seconds,
    vault::KeychainAccess,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

mod api;
pub(crate) mod cliproxyapi;
mod login;
mod proxy;
#[cfg(any(target_os = "macos", test))]
mod security;
mod storage;
mod sub2api;
pub(crate) use sub2api::{sub2api_hello, ProviderAdapter};

pub(crate) use api::{sign_in_url, sub2api_usage, ultra_by_id, Network};

// Environment variables as agy would have them; with `now`, as agy started
// from a terminal opened now would, all from one shell, after Copool
// changed what it loads.
use crate::env_bridge::Environment;

/// A Google sign-in's login document, from its code.
pub(crate) async fn sign_in(code: &str, verifier: &str, redirect: &str) -> Result<Value> {
    pool_login::antigravity::signed_in(
        &api::exchange(code, verifier, redirect).await?,
        now_unix_seconds(),
    )
}
use crate::pool_login::{self, antigravity::Document, Identity};
use login::LiveStore;
use storage::Storage;

type Result<T> = std::result::Result<T, String>;

pub(crate) const LOGIN_NOT_FOUND: &str = "error.antigravity.login_not_found";
pub(crate) const CREDENTIALS_INVALID: &str = "error.antigravity.credentials_invalid";
pub(crate) const SIGN_IN_EXPIRED: &str = "error.antigravity.sign_in_expired";
/// A card of a login no refresh has named yet.
const UNNAMED: &str = "Antigravity";

/// The Antigravity pool's place in the application.
pub(crate) struct State {
    network: std::sync::RwLock<Arc<dyn Network>>,
    live: std::sync::RwLock<Arc<dyn LiveStore>>,
    /// agy's settings, whose `modelProvider` a provider's card sets; the
    /// `.env` with its key and gateway is two levels up, as `~/.gemini/.env`
    /// is.
    settings: std::sync::RwLock<PathBuf>,
    /// Where agy takes its login from, when not decided as agy would from
    /// this process's environment (`storage::current`).
    storage: std::sync::RwLock<Option<Storage>>,
    /// agy's environment, which a provider's card checks its key and
    /// gateway in.
    environment: std::sync::RwLock<Environment>,
    /// The startup file of the user's shell that a provider's card has load
    /// the `.env` when it does not: none for a shell Copool cannot write.
    shell_rc: std::sync::RwLock<Option<PathBuf>>,
    /// Until when background reads leave the item alone, after one it did
    /// not answer in time (`storage::ITEM_QUIET`).
    item_quiet_until: std::sync::Mutex<Option<std::time::Instant>>,
    pub(crate) logins: crate::login_store::Locks,
}
impl Default for State {
    fn default() -> Self {
        Self {
            network: std::sync::RwLock::new(Arc::new(api::Http)),
            // Tests never reach the user's own login, settings or shell.
            #[cfg(not(test))]
            live: std::sync::RwLock::new(login::system_store()),
            #[cfg(test)]
            live: std::sync::RwLock::new(Arc::new(tests::Live::default())),
            #[cfg(not(test))]
            settings: std::sync::RwLock::new(settings_path()),
            #[cfg(test)]
            settings: std::sync::RwLock::new(
                std::env::temp_dir()
                    .join(format!("copool-test-agy-{}", uuid::Uuid::new_v4()))
                    .join("antigravity-cli/settings.json"),
            ),
            // Tests choose agy's storage themselves.
            #[cfg(not(test))]
            storage: Default::default(),
            #[cfg(test)]
            storage: std::sync::RwLock::new(Some(Storage::Later)),
            #[cfg(not(test))]
            environment: std::sync::RwLock::new(Arc::new(|names: &[&str], now: bool| {
                use crate::proxy_integration::{environment_key, new_shell_keys, Shell};
                if now {
                    new_shell_keys(names, Shell::Interactive)
                } else {
                    let lookup = |name: &&str| environment_key(name, Shell::Interactive);
                    names.iter().map(lookup).collect()
                }
            })),
            #[cfg(test)]
            environment: std::sync::RwLock::new(Arc::new(|names: &[&str], _: bool| {
                vec![None; names.len()]
            })),
            #[cfg(not(test))]
            shell_rc: std::sync::RwLock::new(sub2api::BRIDGE.shell_rc()),
            #[cfg(test)]
            shell_rc: Default::default(),
            item_quiet_until: Default::default(),
            logins: Default::default(),
        }
    }
}
/// agy's global settings: `COPOOL_ANTIGRAVITY_SETTINGS_FILE` for a smoke
/// test, else `~/.gemini/antigravity-cli/settings.json`. A smoke test's
/// `.env` is two levels above its settings too.
#[cfg(not(test))]
fn settings_path() -> PathBuf {
    std::env::var_os("COPOOL_ANTIGRAVITY_SETTINGS_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".gemini/antigravity-cli/settings.json")))
        .unwrap_or_default()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Store {
    accounts: Vec<Stored>,
    /// The account whose login Antigravity was last seen to use.
    current_account_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    providers: Vec<sub2api::Provider>,
    /// The provider agy's settings were last pointed at.
    #[serde(skip_serializing_if = "Option::is_none")]
    settings_provider: Option<String>,
    /// What a provider replaced in agy's settings, until an account's
    /// switch returns it.
    #[serde(skip_serializing_if = "Option::is_none")]
    settings_record: Option<sub2api::SettingsRecord>,
}
/// What the pool adds to its accounts.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Own {
    /// Google's id of the account, once a refresh asked for it.
    #[serde(default)]
    google_id: Option<String>,
    /// Whether the item wraps the document as go-keyring does.
    #[serde(default)]
    wrapped: bool,
    /// The Cloud Code project of its messages, as last reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
}
type Stored = Account<Own>;

/// The Antigravity pool's facts for its store. The Live login comes from
/// agy's credential store or token file, as determined by `storage`.
struct AntigravityLogins<'a>(&'a Application);
impl LoginPool for AntigravityLogins<'_> {
    type Own = Own;
    type Store = Store;
    type Login = Document;
    type Renewed = Renewed;
    const FILE: &'static str = "antigravity-accounts.json";
    const NAME: &'static str = "Antigravity";
    const UNNAMED: &'static str = UNNAMED;
    const SIGN_IN_EXPIRED: &'static str = SIGN_IN_EXPIRED;
    const LIVE_UNREADABLE: &'static str =
        "Cannot read the Antigravity login; allow access before renewing the account it uses";

    fn app(&self) -> &Application {
        self.0
    }
    fn locks(&self) -> &crate::login_store::Locks {
        &self.0.antigravity.logins
    }
    fn accounts(store: &Store) -> &Vec<Stored> {
        &store.accounts
    }
    fn accounts_mut(store: &mut Store) -> &mut Vec<Stored> {
        &mut store.accounts
    }
    fn current(store: &mut Store) -> &mut Option<String> {
        &mut store.current_account_id
    }
    async fn read_live(&self, access: KeychainAccess) -> Result<Option<Document>> {
        self.0.antigravity_read_live(access).await
    }
    /// Write the file first, restoring it if a required item write fails.
    async fn write_live(&self, login: &Document, access: KeychainAccess) -> Result<()> {
        self.0.antigravity_write_live(login, access).await
    }
    /// agy may use a different login over SSH. Renew each matching copy
    /// in its own form, even when the other store is unavailable. Each copy
    /// is read again just before it is written and left alone once it no
    /// longer holds what was renewed, as when agy switched meanwhile.
    /// Succeeds once a copy took the renewal, logging what another could not;
    /// fails only when none took it and one could not be read or written.
    async fn write_renewal(
        &self,
        update: impl Fn(&mut Document) -> bool + Send + Sync,
    ) -> Result<()> {
        let storage = self.0.antigravity_storage();
        let item = self
            .0
            .antigravity_read_item(storage, KeychainAccess::Background)
            .await;
        // Whether each copy took the renewal.
        let file = (|| {
            let Some(mut file) = self.0.antigravity_token_file_login()? else {
                return Ok(false);
            };
            let read = file.clone();
            if !update(&mut file) || self.0.antigravity_token_file_login()?.as_ref() != Some(&read)
            {
                return Ok(false);
            }
            self.0.antigravity_save_token_file(&file)?;
            Ok(true)
        })();
        let item = async {
            let Some(mut item) = item? else {
                return Ok(false);
            };
            let read = item.clone();
            if !update(&mut item)
                || self
                    .0
                    .antigravity_read_item(storage, KeychainAccess::Background)
                    .await?
                    .as_ref()
                    != Some(&read)
            {
                return Ok(false);
            }
            self.0
                .antigravity_live()
                .write(
                    pool_login::antigravity::encode(&item),
                    KeychainAccess::Background,
                )
                .await?;
            Ok::<_, String>(true)
        }
        .await;
        let copies = [("agy's login file", file), (login::ITEM, item)];
        let errors: Vec<String> = copies
            .iter()
            .filter_map(|(copy, result)| result.as_ref().err().map(|e| format!("{copy}: {e}")))
            .collect();
        if copies.iter().any(|(_, result)| result == &Ok(true)) {
            for error in &errors {
                log::warn!(
                    "Antigravity's renewal was written to one copy of its login, not {error}"
                );
            }
            return Ok(());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    fn document(login: &Document) -> &Value {
        &login.value
    }
    fn document_mut(login: &mut Document) -> &mut Value {
        &mut login.value
    }
    fn login_of(account: &Stored) -> Document {
        Document {
            value: account.document.clone(),
            wrapped: account.own.wrapped,
        }
    }
    fn keep(account: &mut Stored, login: Document) {
        account.document = login.value;
        account.own.wrapped = login.wrapped;
    }
    fn access_token(document: &Value) -> Option<String> {
        pool_login::antigravity::access_token(document)
    }
    fn refresh_token(document: &Value) -> Option<String> {
        pool_login::antigravity::refresh_token(document)
    }
    fn expiry(document: &Value) -> Option<i64> {
        pool_login::antigravity::expiry(document)
    }
    fn email(document: &Value) -> Option<String> {
        pool_login::antigravity::email(document)
    }
    /// One refresh token: the document names no account of its own.
    fn same_login(a: &Value, b: &Value) -> bool {
        pool_login::antigravity::same_login(a, b)
    }
    /// Its login, or one of the same Google account's email: Google may
    /// have rotated the refresh token.
    fn same_account(account: &Stored, login: &Document) -> bool {
        let document = Self::document(login);
        let email = pool_login::antigravity::email(document);
        Self::same_login(&account.document, document) || email.is_some() && account.email == email
    }
    fn account_id(account: &Stored) -> String {
        account.own.google_id.clone().unwrap_or_default()
    }
    async fn renew(&self, document: &mut Value, proxy: &str) -> Result<Renewed> {
        renew(&*self.0.antigravity_network(), document, proxy).await
    }
    fn apply(renewed: &Renewed, document: &mut Value) {
        renewed.apply(document);
    }
}

/// The pool's own parts, which `pool.rs` reaches it through.
pub(crate) fn ops(app: &Application) -> Box<dyn PoolOps + '_> {
    Box::new(AntigravityLogins(app))
}
impl PoolOps for AntigravityLogins<'_> {
    fn cards(&self) -> Response<'_, Vec<AccountSummary>> {
        Box::pin(self.0.antigravity_accounts())
    }
    fn usage_cards(&self) -> Response<'_, Vec<AccountSummary>> {
        // Without the login agy uses, which is in the Keychain on macOS.
        Box::pin(async move { self.0.antigravity_usage_cards() })
    }
    fn provider_in_use(&self) -> Option<String> {
        self.0.antigravity_provider_in_use()
    }
    fn leave_provider<'a>(&'a self, id: &'a str) -> Response<'a, ()> {
        Box::pin(self.0.antigravity_leave_provider(id))
    }
    fn local_proxy_config_active(&self) -> bool {
        self.0.antigravity_local_proxy_active()
    }
    fn activate_local_proxy<'a>(&'a self, base_url: &'a str, api_key: &'a str) -> Response<'a, ()> {
        Box::pin(self.0.antigravity_activate_local_proxy(base_url, api_key))
    }
    fn deactivate_local_proxy(&self) -> Response<'_, ()> {
        Box::pin(self.0.antigravity_deactivate_local_proxy())
    }
    fn import_current(&self) -> Response<'_, usize> {
        Box::pin(self.0.antigravity_import_current())
    }
    fn import_json<'a>(&'a self, content: &'a str) -> Response<'a, usize> {
        Box::pin(self.0.antigravity_import_json(content))
    }
    fn import_sign_in<'a>(&'a self, document: Value, _: Option<&'a str>) -> Response<'a, usize> {
        Box::pin(self.0.antigravity_import_login(document))
    }
    fn delete<'a>(&'a self, id: &'a str) -> Response<'a, ()> {
        Box::pin(async move { self.0.antigravity_logins().delete(id, |_, _| {}).await })
    }
    fn edit<'a>(&'a self, edit: Edit<'a>) -> Response<'a, ()> {
        Box::pin(async move { self.0.antigravity_logins().edit(edit).await })
    }
    fn switch<'a>(&'a self, id: &'a str, access: KeychainAccess) -> Response<'a, SwitchExecution> {
        Box::pin(self.0.antigravity_switch_account(id, access))
    }
    fn login_failed<'a>(&'a self, id: &'a str) -> Response<'a, bool> {
        Box::pin(async move { self.0.antigravity_logins().login_failed(id) })
    }
    fn refresh<'a>(&'a self, id: &'a str, renew_now: Option<&'a mut bool>) -> Response<'a, ()> {
        Box::pin(self.0.antigravity_refresh(id, renew_now))
    }
    fn hello<'a>(&'a self, id: &'a str, third_party: Option<bool>) -> Response<'a, Hello> {
        Box::pin(self.0.antigravity_hello(id, third_party))
    }
}

/// Folds a card just named into the pool's card of the same Google account:
/// its newer login and usage stay, as does the selection.
fn merge_identified(store: &mut Store, id: &str) {
    let Some(index) = store.accounts.iter().position(|a| a.id == id) else {
        return;
    };
    let Some(key) = store.accounts[index].own.google_id.clone() else {
        return;
    };
    let Some(other) = store
        .accounts
        .iter()
        .position(|a| a.id != id && a.own.google_id.as_deref() == Some(key.as_str()))
    else {
        return;
    };
    let merged = store.accounts.remove(index);
    let other = if other > index { other - 1 } else { other };
    let existing = &mut store.accounts[other];
    existing.document = merged.document;
    existing.own.wrapped = merged.own.wrapped;
    existing.usage = merged.usage;
    existing.usage_error = merged.usage_error;
    existing.plan = merged.plan.or(existing.plan.take());
    existing.own.project = merged.own.project.or(existing.own.project.take());
    existing.updated_at = merged.updated_at;
    if existing.proxy_url.is_empty() {
        existing.proxy_url = merged.proxy_url;
    }
    existing.first_request_pending = false;
    if store.current_account_id.as_deref() == Some(id) {
        store.current_account_id = Some(existing.id.clone());
    }
}
/// The documents of an import: a login as Antigravity's item holds it, a
/// list of them, or `{"accounts": [...]}`; each a document, its item text,
/// or a card with its `document`. None when any is not a login.
fn parse_import(content: &str) -> Option<Vec<Document>> {
    let value: Value = serde_json::from_str(content.trim().trim_start_matches('\u{feff}')).ok()?;
    let entries = match value {
        Value::Array(entries) => entries,
        Value::Object(ref object) if object.get("accounts").is_some_and(Value::is_array) => {
            object["accounts"].as_array().cloned().unwrap_or_default()
        }
        other => vec![other],
    };
    if entries.is_empty() {
        return None;
    }
    entries
        .into_iter()
        .map(|entry| match entry {
            Value::String(text) => pool_login::antigravity::decode(text.as_bytes()),
            Value::Object(ref object) if object.get("document").is_some_and(Value::is_object) => {
                let value = object["document"].clone();
                pool_login::antigravity::refresh_token(&value)?;
                Some(Document {
                    value,
                    wrapped: object
                        .get("wrapped")
                        .and_then(Value::as_bool)
                        .unwrap_or(cfg!(target_os = "macos")),
                })
            }
            value => {
                pool_login::antigravity::refresh_token(&value)?;
                Some(Document {
                    value,
                    wrapped: cfg!(target_os = "macos"),
                })
            }
        })
        .collect()
}

use crate::antigravity_cloud::{status_error, usage_with_assist, Failure, Renewed};
/// A usage request's answer, as the store reads it.
fn asked<T>(answer: std::result::Result<T, Failure>) -> Asked<T> {
    match answer {
        Ok(answer) => Asked::Answered(answer),
        Err(Failure::Expired) => Asked::Refused,
        Err(Failure::Denied(error) | Failure::Other(error)) => Asked::Failed(error),
    }
}
impl Renewed {
    fn apply(&self, document: &mut Value) {
        pool_login::antigravity::apply_renewal(
            document,
            &self.access,
            self.expires_at,
            self.lifetime,
            self.refresh.as_deref(),
        );
    }
}
/// Renews the document's access token; an error when Google refuses.
async fn renew(network: &dyn Network, document: &mut Value, proxy: &str) -> Result<Renewed> {
    let refresh = pool_login::antigravity::refresh_token(document).ok_or(SIGN_IN_EXPIRED)?;
    let renewed = crate::antigravity_cloud::renew_token(network, &refresh, proxy).await?;
    renewed.apply(document);
    Ok(renewed)
}

impl Application {
    fn antigravity_logins(&self) -> Logins<AntigravityLogins<'_>> {
        Logins(AntigravityLogins(self))
    }
    fn antigravity_load(&self) -> Result<Store> {
        self.antigravity_logins().load()
    }
    fn antigravity_save(&self, store: &Store) -> Result<()> {
        self.antigravity_logins().save(store)
    }
    fn antigravity_network(&self) -> Arc<dyn Network> {
        self.antigravity.network.read().unwrap().clone()
    }
    #[cfg(test)]
    pub(crate) fn set_antigravity_network(&self, network: Arc<dyn Network>) {
        *self.antigravity.network.write().unwrap() = network;
    }
    fn antigravity_live(&self) -> Arc<dyn LiveStore> {
        self.antigravity.live.read().unwrap().clone()
    }
    #[cfg(test)]
    fn set_antigravity_live(&self, live: Arc<dyn LiveStore>) {
        *self.antigravity.live.write().unwrap() = live;
    }
    fn antigravity_settings_path(&self) -> PathBuf {
        self.antigravity.settings.read().unwrap().clone()
    }
    #[cfg(test)]
    fn set_antigravity_settings(&self, path: PathBuf) {
        *self.antigravity.settings.write().unwrap() = path;
    }
    /// Where agy started from this desktop session looks for its login.
    fn antigravity_storage(&self) -> Storage {
        let selected = *self.antigravity.storage.read().unwrap();
        let storage = match selected {
            Some(storage) => storage,
            None => storage::current(),
        };
        storage.with_timeout_marker(&self.antigravity_settings_path())
    }
    #[cfg(test)]
    fn set_antigravity_storage(&self, storage: Storage) {
        *self.antigravity.storage.write().unwrap() = Some(storage);
    }
    #[cfg(test)]
    fn set_antigravity_environment(&self, environment: Environment) {
        *self.antigravity.environment.write().unwrap() = environment;
    }
    fn antigravity_shell_rc(&self) -> Option<PathBuf> {
        self.antigravity.shell_rc.read().unwrap().clone()
    }
    #[cfg(test)]
    fn set_antigravity_shell_rc(&self, rc: PathBuf) {
        *self.antigravity.shell_rc.write().unwrap() = Some(rc);
    }
    /// Antigravity's login, from where agy takes it (`storage`): none when
    /// absent; an error when it cannot be read or is no login.
    /// Where the item comes first, the file is taken when the item holds no
    /// login agy could use, as agy does; when the item cannot be read in the
    /// background (locked, not answering, failing), which login agy would
    /// take is not known, so none is followed: the item may well hold
    /// another login than the file.
    async fn antigravity_read_live(&self, access: KeychainAccess) -> Result<Option<Document>> {
        self.antigravity_read_live_as(access, false).await
    }
    /// As `antigravity_read_live`; with `invalid_file_is_none`, a login file
    /// that can be read but holds no login counts as none, for a switch you
    /// asked for to replace (keeping its bytes as it does). Following and
    /// renewing never ask this: for them, the login stays unreadable.
    async fn antigravity_read_live_as(
        &self,
        access: KeychainAccess,
        invalid_file_is_none: bool,
    ) -> Result<Option<Document>> {
        let storage = self.antigravity_storage();
        let item = self.antigravity_read_item(storage, access).await;
        if storage != Storage::Later {
            match &item {
                Ok(Some(_)) => return item,
                Err(error)
                    if access == KeychainAccess::Background && error != CREDENTIALS_INVALID =>
                {
                    return item
                }
                _ => {}
            }
            let file = match self.antigravity_token_file_login() {
                Err(error) if invalid_file_is_none && self.antigravity_token_file_invalid() => {
                    log::warn!("{error}; the switch replaces it");
                    None
                }
                file => file?,
            };
            return match file {
                Some(file) => Ok(Some(file)),
                None => item,
            };
        }
        // Windows follows the later login. An unusable optional
        // file leaves the item alone. Keep the item's encoding on renewal.
        match (item, self.antigravity_token_file_login().ok().flatten()) {
            (Ok(Some(item)), Some(mut file)) => {
                if <AntigravityLogins as LoginPool>::newer(&file.value, &item.value) {
                    file.wrapped = item.wrapped;
                    Ok(Some(file))
                } else {
                    Ok(Some(item))
                }
            }
            (_, Some(file)) => Ok(Some(file)),
            (item, None) => item,
        }
    }
    /// The item, where agy reads it. A background read on Linux gives up
    /// after agy's five seconds and then leaves the item alone for a while
    /// (`storage::ITEM_QUIET`), so rounds do not each wait on it; an explicit
    /// action waits for it, unlock prompt and all. Neither records agy's
    /// keyring timeout: that changes where agy itself keeps its login.
    async fn antigravity_read_item(
        &self,
        storage: Storage,
        access: KeychainAccess,
    ) -> Result<Option<Document>> {
        if let Storage::File(_) = storage {
            // The item is not asked: agy does not use it here.
            return Ok(None);
        }
        let quiet = &self.antigravity.item_quiet_until;
        let limited = storage == Storage::ItemFirst && access == KeychainAccess::Background;
        if limited
            && quiet
                .lock()
                .unwrap()
                .is_some_and(|until| std::time::Instant::now() < until)
        {
            return Err(format!("{} did not answer in time lately", login::ITEM));
        }
        let live = self.antigravity_live();
        let read = live.read(access);
        let read = if limited {
            tokio::time::timeout(storage::ITEM_LIMIT, read)
                .await
                .unwrap_or_else(|_| {
                    *quiet.lock().unwrap() = Some(std::time::Instant::now() + storage::ITEM_QUIET);
                    Err(format!("{} did not answer in time", login::ITEM))
                })
        } else {
            read.await
        };
        if read.is_ok() {
            *quiet.lock().unwrap() = None;
        }
        match read {
            Ok(None) => Ok(None),
            Ok(Some(bytes)) => pool_login::antigravity::decode(&bytes)
                .map(Some)
                .ok_or(CREDENTIALS_INVALID.to_owned()),
            Err(error) => Err(error),
        }
    }
    /// agy's login file, beside its settings: what it reads instead of the
    /// item over SSH (on macOS, while the Keychain is locked; on Linux, see
    /// `storage`).
    fn antigravity_token_file(&self) -> PathBuf {
        self.antigravity_settings_path()
            .with_file_name(login::TOKEN_FILE)
    }
    /// A missing file is no login. A selected file that cannot be read or
    /// decoded must not silently become a successful import of another login.
    fn antigravity_token_file_login(&self) -> Result<Option<Document>> {
        let path = self.antigravity_token_file();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "Could not read Antigravity login file {}: {error}",
                    path.display()
                ))
            }
        };
        let mut document = pool_login::antigravity::decode(&bytes).ok_or_else(|| {
            format!(
                "Invalid Antigravity login file {}: expected JSON with a refresh token",
                path.display()
            )
        })?;
        document.wrapped = cfg!(target_os = "macos");
        Ok(Some(document))
    }
    /// Whether agy's login file can be read but holds no login.
    fn antigravity_token_file_invalid(&self) -> bool {
        std::fs::read(self.antigravity_token_file())
            .is_ok_and(|bytes| pool_login::antigravity::decode(&bytes).is_none())
    }
    /// Whether agy's login file, holding `previous`, may be replaced: always
    /// when it holds a login. When it holds none, only by a switch you asked
    /// for (`Interactive`), and only once a copy of it is kept beside it, so
    /// nothing unreadable is lost; Copool's own switches leave it as it is.
    fn antigravity_may_replace_token_file(
        &self,
        previous: &[u8],
        access: KeychainAccess,
    ) -> Result<bool> {
        if pool_login::antigravity::decode(previous).is_some() {
            return Ok(true);
        }
        if access == KeychainAccess::Background {
            log::warn!("agy's login file holds no login; it is left for a switch you ask for");
            return Ok(false);
        }
        use std::io::Write;
        let path = self.antigravity_token_file();
        let failed =
            |e: std::io::Error| format!("Could not keep a copy of agy's invalid login file: {e}");
        // Never over an earlier copy, however soon after it.
        let now = now_unix_seconds();
        let mut opened = None;
        for n in 0..1000 {
            let suffix = if n == 0 {
                String::new()
            } else {
                format!("-{n}")
            };
            let kept = path.with_file_name(format!("{}.invalid-{now}{suffix}", login::TOKEN_FILE));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            // The file may well hold tokens: only its owner reads the copy.
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            match options.open(&kept) {
                Ok(file) => {
                    opened = Some((kept, file));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(failed(e)),
            }
        }
        let (kept, mut file) =
            opened.ok_or("Could not keep a copy of agy's invalid login file: no free name")?;
        file.write_all(previous).map_err(failed)?;
        log::warn!(
            "agy's login file held no login; a copy is kept at {}",
            kept.display()
        );
        Ok(true)
    }
    fn antigravity_save_token_file(&self, login: &Document) -> Result<()> {
        crate::persistence::write_json(&self.antigravity_token_file(), &login.value)
            .map_err(|e| format!("Could not write agy's login file: {e}"))
    }
    /// Only a switch replaces a login. Restore the file if the required
    /// credential store write fails.
    async fn antigravity_write_live(&self, login: &Document, access: KeychainAccess) -> Result<()> {
        if let Storage::File(_) = self.antigravity_storage() {
            if let Ok(previous) = std::fs::read(self.antigravity_token_file()) {
                if !self.antigravity_may_replace_token_file(&previous, access)? {
                    return Err(format!(
                        "{}: agy's login file holds no login",
                        login::TOKEN_FILE
                    ));
                }
            }
            return self.antigravity_save_token_file(login);
        }
        let previous = self.antigravity_write_token_file(login, access)?;
        let written = self
            .antigravity_live()
            .write(pool_login::antigravity::encode(login), access)
            .await;
        if written.is_err() {
            if let Some(previous) = previous {
                self.antigravity_restore_token_file(previous);
            }
        }
        written
    }
    /// Gives agy's login file the login, as agy writes it there: where agy
    /// keeps one, else once agy has run here (on macOS, where agy keeps its
    /// login in the Keychain over SSH too, only where it keeps one).
    /// Returns what the file held, when it was written.
    fn antigravity_write_token_file(
        &self,
        login: &Document,
        access: KeychainAccess,
    ) -> Result<Option<Option<Vec<u8>>>> {
        let path = self.antigravity_token_file();
        // A file that cannot be read could not be put back either: it is
        // left as it is, and the item takes the login all the same, as agy
        // could not read the file either.
        let previous = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                log::warn!("agy's login file could not be read, so is left as it is: {e}");
                return Ok(None);
            }
        };
        let agy_ran = path.parent().is_some_and(std::path::Path::is_dir);
        if previous.is_none() && (cfg!(target_os = "macos") || !agy_ran) {
            return Ok(None);
        }
        // One holding no login is left as one that cannot be read is, unless
        // a switch you asked for replaces it.
        if let Some(previous) = &previous {
            if !self.antigravity_may_replace_token_file(previous, access)? {
                return Ok(None);
            }
        }
        self.antigravity_save_token_file(login)?;
        Ok(Some(previous))
    }
    fn antigravity_restore_token_file(&self, previous: Option<Vec<u8>>) {
        let path = self.antigravity_token_file();
        let restored = match previous {
            Some(bytes) => (|| {
                use std::io::Write;
                let parent = path.parent().ok_or("Invalid file path")?;
                let mut file =
                    tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
                file.write_all(&bytes).map_err(|e| e.to_string())?;
                file.persist(&path).map_err(|e| e.to_string())?;
                Ok::<(), String>(())
            })(),
            None => std::fs::remove_file(&path).map_err(|e| e.to_string()),
        };
        if let Err(error) = restored {
            log::warn!("agy's login file was not put back: {error}");
        }
    }
    /// The pool, following the login Antigravity uses.
    async fn antigravity_accounts(&self) -> Result<Vec<AccountSummary>> {
        let store = self.antigravity_logins().followed().await?;
        let api = sub2api::api_key_mode(&self.antigravity_settings_path());
        let provider = self.antigravity_provider(&store);
        let mut summaries: Vec<_> = store
            .accounts
            .iter()
            .map(|a| {
                let current = !api
                    && provider.is_none()
                    && store.current_account_id.as_deref() == Some(a.id.as_str());
                Logins::<AntigravityLogins>::summary(a, current)
            })
            .chain(self.provider_cards(Pool::Antigravity, provider)?)
            .collect();
        crate::ranking::sort_for_display(Pool::Antigravity, &mut summaries);
        Ok(summaries)
    }
    /// The pool's cards as stored, without reading agy's login, which is in
    /// the Keychain on macOS.
    fn antigravity_usage_cards(&self) -> Result<Vec<AccountSummary>> {
        let store = self.antigravity_load()?;
        Ok(store
            .accounts
            .iter()
            .map(|a| Logins::<AntigravityLogins>::summary(a, false))
            .chain(self.provider_cards(Pool::Antigravity, None)?)
            .collect())
    }
    /// The provider agy uses: the local proxy when Copool's `.env` block sets
    /// `CLOUD_CODE_URL` (off Gemini API mode), or on the Gemini API, the
    /// Sub2api/CLIProxyAPI provider last applied; else none, its login.
    fn antigravity_provider<'a>(&self, store: &'a Store) -> Option<&'a str> {
        let path = self.antigravity_settings_path();
        let api = sub2api::api_key_mode(&path);
        match store.settings_provider.as_deref() {
            Some(proxy::LOCAL_PROXY_PROVIDER_ID)
                if !api && sub2api::has_local_proxy_block(&path) =>
            {
                Some(proxy::LOCAL_PROXY_PROVIDER_ID)
            }
            Some(id) if id != proxy::LOCAL_PROXY_PROVIDER_ID && api => Some(id),
            _ => None,
        }
    }
    /// The provider agy uses now, if any.
    fn antigravity_provider_in_use(&self) -> Option<String> {
        let store = self.antigravity_load().ok()?;
        self.antigravity_provider(&store).map(str::to_owned)
    }
    /// Imports the login Antigravity uses.
    async fn antigravity_import_current(&self) -> Result<usize> {
        let fresh = self
            .antigravity_logins()
            .import_live(KeychainAccess::Interactive, LOGIN_NOT_FOUND)
            .await?;
        if let Some(id) = fresh {
            let _ = self.antigravity_refresh(&id, None).await;
        }
        Ok(1)
    }
    /// Stores a browser sign-in's login without switching to it.
    async fn antigravity_import_login(&self, document: Value) -> Result<usize> {
        pool_login::antigravity::refresh_token(&document).ok_or(CREDENTIALS_INVALID)?;
        self.antigravity_import(
            vec![Document {
                value: document,
                wrapped: cfg!(target_os = "macos"),
            }],
            crate::login_store::Origin::SignIn,
        )
        .await
    }
    /// Imports exported logins without switching to them; the whole
    /// document is checked before any is stored.
    async fn antigravity_import_json(&self, content: &str) -> Result<usize> {
        self.antigravity_import(
            parse_import(content).ok_or(CREDENTIALS_INVALID)?,
            crate::login_store::Origin::Export,
        )
        .await
    }
    async fn antigravity_import(
        &self,
        documents: Vec<Document>,
        origin: crate::login_store::Origin,
    ) -> Result<usize> {
        let count = documents.len();
        for id in self.antigravity_logins().import(documents, origin).await? {
            let _ = self.antigravity_refresh(&id, None).await;
        }
        Ok(count)
    }
    /// Gives Antigravity this account's login, off the Gemini API a
    /// provider put it on, or a Sub2api card's provider. A login there that
    /// the pool does not hold is kept in `antigravity-before-switch.json`
    /// first; a failed step is rolled back.
    async fn antigravity_switch_account(
        &self,
        id: &str,
        access: KeychainAccess,
    ) -> Result<SwitchExecution> {
        let _op = self.antigravity.logins.operations.lock().await;
        if crate::provider_accounts::is_card(Pool::Antigravity, id) {
            return self.antigravity_switch_sub2api(id).await;
        }
        // An item that cannot be read would not take the write either. A
        // switch you ask for replaces a login file agy cannot use either,
        // once the target is known and a copy of the file is kept; one that
        // cannot be read at all is left, and the switch with it.
        let live = self
            .antigravity_read_live_as(access, access == KeychainAccess::Interactive)
            .await?;
        // agy keeps to the Gemini API while its settings say so.
        let path = self.antigravity_settings_path();
        let target = self
            .antigravity_logins()
            .switch(
                id,
                live,
                access,
                "antigravity-before-switch.json",
                |store| sub2api::leave_api_key(&path, store),
                |left| sub2api::restore_settings(&path, left),
                |store| {
                    store.settings_record = None;
                    store.settings_provider = None;
                },
            )
            .await?;
        let turn = self.switch_turn(Pool::Antigravity).await;
        drop(_op);
        let identity = Identity {
            email: target.email,
            account_id: target.own.google_id,
            ..Identity::default()
        };
        let credential = pool_login::antigravity::credential(&target.document, &identity);
        self.after_switch(turn, Pool::Antigravity, Some(credential))
            .await
    }
    /// Refreshes an account's usage, renewing its access token as its
    /// renewal allows; with `renew_now`, only renews it, whatever the choice,
    /// and reports that it did. The plan is asked along, and the account's
    /// name until it is known.
    async fn antigravity_refresh(&self, id: &str, renew_now: Option<&mut bool>) -> Result<()> {
        self.antigravity_refresh_login(id, renew_now, None).await
    }
    async fn antigravity_refresh_after_rejection(&self, id: &str, rejected: &str) -> Result<()> {
        self.antigravity_refresh_login(id, None, Some(rejected))
            .await
    }
    async fn antigravity_refresh_login(
        &self,
        id: &str,
        renew_now: Option<&mut bool>,
        rejected: Option<&str>,
    ) -> Result<()> {
        let forced = renew_now.is_some() || rejected.is_some();
        let _activity = (!forced).then(|| self.begin_refresh(id));
        let logins = self.antigravity_logins();
        let _op = self.antigravity.logins.operations.lock().await;
        let begun = logins.begin(id).await?;
        let account = &begun.account;
        if account.first_request_pending {
            return Ok(());
        }
        if let Some(rejected) = rejected {
            if pool_login::antigravity::access_token(&account.document).as_deref() != Some(rejected)
            {
                return Ok(());
            }
            if Renewal::of(account.renewal) == Renewal::Never {
                return Err(RENEWAL_OFF.into());
            }
        }
        let network = self.antigravity_network();
        let network = &*network;
        let proxy = self.account_proxy(&account.proxy_url)?;
        let now = now_unix_seconds();
        let asking = proxy.as_str();
        let quota_project = account.own.project.as_deref();
        let used = logins
            .use_token(&begun, forced, &proxy, now, |document| async move {
                let token = pool_login::antigravity::access_token(&document).unwrap_or_default();
                asked(usage_with_assist(network, &token, quota_project, asking, now).await)
            })
            .await;
        // Only the successful token's reply belongs to this refresh.
        let (quota, assist) = match &used.outcome {
            Ok(Some((usage, assist))) => (Ok(Some(usage.clone())), assist.as_ref()),
            Ok(None) => (Ok(None), None),
            Err(error) => (Err(error.clone()), None),
        };
        let identity = if matches!(quota, Ok(Some(_))) && account.own.google_id.is_none() {
            let token = pool_login::antigravity::access_token(&used.document).unwrap_or_default();
            network
                .identity(&token, &proxy)
                .await
                .ok()
                .filter(|(status, _)| (200..300).contains(status))
                .map(|(_, body)| body)
        } else {
            None
        };
        logins
            .record(&begun, &used, |store, index| {
                let stored = &mut store.accounts[index];
                if let Some(body) = identity {
                    let email = body["email"].as_str().map(str::to_owned);
                    stored.own.google_id = body["id"]
                        .as_str()
                        .map(str::to_owned)
                        .or(stored.own.google_id.take());
                    if let Some(email) = email {
                        stored.label = email.clone();
                        stored.email = Some(email);
                    }
                }
                if let Some(plan) = assist.and_then(api::plan) {
                    stored.plan = Some(plan);
                }
                if let Some(project) = assist.and_then(api::project) {
                    stored.own.project = Some(project);
                }
                let kept = stored.usage.as_ref().and_then(|u| u.credits.clone());
                Logins::<AntigravityLogins>::record_usage(stored, &quota, now);
                if let (Ok(Some(_)), Some(usage)) = (&quota, stored.usage.as_mut()) {
                    usage.credits = assist.map(api::credits).unwrap_or(kept);
                }
                merge_identified(store, id);
            })
            .await?;
        if let Some(reported) = renew_now {
            // A renewal the tool made meanwhile serves as one.
            *reported = used.renewed || used.adopted;
        }
        used.outcome.map(|_| ())
    }
    /// Says hi with an account through its proxy, without switching to it,
    /// as `cloud_hello` does.
    async fn antigravity_hello(&self, id: &str, third_party_only: Option<bool>) -> Result<Hello> {
        let account = self
            .antigravity_load()?
            .accounts
            .into_iter()
            .find(|a| a.id == id)
            .ok_or("Account not found")?;
        let Some(token) = pool_login::antigravity::access_token(&account.document).filter(|_| {
            pool_login::antigravity::expiry(&account.document)
                .is_none_or(|e| e > now_unix_seconds() + EXPIRY_MARGIN)
        }) else {
            return Ok(Hello::Expired(SIGN_IN_EXPIRED.into()));
        };
        let proxy = self.account_proxy(&account.proxy_url)?;
        cloud_hello(
            &*self.antigravity_network(),
            &token,
            &proxy,
            account.own.project.clone(),
            account.usage.as_ref(),
            third_party_only,
        )
        .await
    }
}

/// The models of a hi (`hello_models`): one for each pool whose five-hour
/// window is idle, Gemini's when none is; or with `only`, that pool's alone
/// (Gemini's, or with `Some(true)` the third party's), idle or not. Every
/// Antigravity card's hi asks these, whoever sends it.
pub(crate) fn hello_targets(
    (gemini, third_party): (Option<String>, Option<String>),
    usage: Option<&crate::models::UsageSnapshot>,
    only: Option<bool>,
    now: i64,
) -> Result<Vec<String>> {
    // Idle and not weekly-exhausted: no reset to come and weekly quota not full,
    // as the cached usage reads; all without usage yet.
    let available = |five: Option<&crate::models::UsageWindow>,
                     week: Option<&crate::models::UsageWindow>| {
        usage.is_none()
            || (five.is_some_and(|w| w.reset_at.is_none_or(|r| r <= now))
                && !week.is_some_and(|w| crate::greetings::window_exhausted(w, now)))
    };
    let offered = (gemini.is_some(), third_party.is_some());
    let targets: Vec<String> = match only {
        Some(true) => third_party.into_iter().collect(),
        Some(false) => gemini.into_iter().collect(),
        None => {
            let mut targets: Vec<String> = [
                (
                    gemini.clone(),
                    available(
                        usage.and_then(|u| u.five_hour.as_ref()),
                        usage.and_then(|u| u.one_week.as_ref()),
                    ),
                ),
                (
                    third_party,
                    available(
                        usage.and_then(|u| u.third_party_five_hour.as_ref()),
                        usage.and_then(|u| u.third_party_one_week.as_ref()),
                    ),
                ),
            ]
            .into_iter()
            .filter_map(|(model, ok)| model.filter(|_| ok))
            .collect();
            if targets.is_empty() {
                targets.extend(gemini);
            }
            targets
        }
    };
    if targets.is_empty() {
        return Err(no_hello_model(only, offered, usage).into());
    }
    Ok(targets)
}

/// Why `hello_targets` has no model: the pool asked (`only`; Gemini's when
/// a card's hi falls back to it, both when neither is `offered`) and what
/// its weekly window has left, as the usage reads, since Antigravity stops
/// offering a pool's agent models as its weekly quota runs out.
fn no_hello_model(
    only: Option<bool>,
    (gemini, third_party): (bool, bool),
    usage: Option<&crate::models::UsageSnapshot>,
) -> String {
    let left = |name: &str, third: bool| {
        let week = usage.and_then(|u| match third {
            false => u.one_week.as_ref(),
            true => u.third_party_one_week.as_ref(),
        })?;
        let left = format!("{:.1}", (100.0 - week.used_percent).clamp(0.0, 100.0));
        let left = left.strip_suffix(".0").unwrap_or(&left).to_owned();
        Some(format!("{name}'s weekly quota has {left}% left"))
    };
    let (names, weeks): (&str, Vec<String>) = match only {
        Some(true) => ("Claude", left("Claude", true).into_iter().collect()),
        None if !gemini && !third_party => (
            "Gemini or Claude",
            [left("Gemini", false), left("Claude", true)]
                .into_iter()
                .flatten()
                .collect(),
        ),
        _ => ("Gemini", left("Gemini", false).into_iter().collect()),
    };
    let message = format!("Antigravity lists no {names} model to say hi to");
    match weeks.is_empty() {
        true => message,
        false => format!("{message} ({})", weeks.join(", ")),
    }
}

/// Says hi with a Cloud Code token, one short message to each of
/// `hello_targets`' models, which starts its window: the account's project
/// (`project` when known, else `loadCodeAssist`'s) and models
/// (`fetchAvailableModels`) asked first. The pool's own accounts and a
/// CLIProxyAPI credential's relay say it alike.
pub(crate) async fn cloud_hello(
    network: &dyn Network,
    token: &str,
    proxy: &str,
    project: Option<String>,
    usage: Option<&crate::models::UsageSnapshot>,
    only: Option<bool>,
) -> Result<Hello> {
    let desktop_agent = api::agent();
    let cli_agent = crate::proxy_service::antigravity::cli_agent().await;
    // Gemini agent models are gated on the CLI client, for both discovery
    // and generation. Project discovery still requires the desktop client.
    let call = |path: &'static str, body: Value| {
        let agent = if path == api::LOAD_CODE_ASSIST_PATH {
            &desktop_agent
        } else {
            &cli_agent
        };
        network.cloud(path, token, body, agent, proxy)
    };
    let answer = |what: &str, (status, body): api::Reply| match status {
        200..=299 => Ok(Some(body)),
        _ if crate::antigravity_cloud::unauthenticated(status, &body) => Ok(None),
        _ => Err(status_error(what, status, &body)),
    };
    let project = match project {
        Some(project) => project,
        None => {
            let Some(body) = answer(
                "Antigravity project request",
                call(api::LOAD_CODE_ASSIST_PATH, api::empty()).await?,
            )?
            else {
                return Ok(Hello::Expired(SIGN_IN_EXPIRED.into()));
            };
            api::project(&body).ok_or("Antigravity reported no project")?
        }
    };
    let Some(models) = answer(
        "Antigravity models request",
        call(api::FETCH_MODELS_PATH, api::empty()).await?,
    )?
    else {
        return Ok(Hello::Expired(SIGN_IN_EXPIRED.into()));
    };
    let targets = hello_targets(api::hello_models(&models), usage, only, now_unix_seconds())?;
    // Each window's is sent though another's fails, the first failure the
    // hi's; a refused token stops it, to be renewed.
    let mut failure = None;
    for model in targets {
        let reply = call(api::GENERATE_PATH, api::hello(&project, &model)).await;
        match reply.and_then(|reply| answer("Antigravity message request", reply)) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(Hello::Expired(SIGN_IN_EXPIRED.into())),
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    failure.map_or(Ok(Hello::Said), Err)
}

#[cfg(test)]
mod tests;
