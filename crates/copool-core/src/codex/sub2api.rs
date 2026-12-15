//! The Codex pool's Sub2api providers: kept in its account store, each
//! given by its API address and the variable holding its key, or named
//! after a `config.toml` provider whose gateway it serves; a switch to its
//! cards selects the `config.toml` provider it reuses, else one Copool
//! writes; and their move there from the settings.
use super::config::{self, Definition};
use crate::{
    application::Application,
    pool::Pool,
    provider_registry::{embeds_record, strip_suffix, upstream, Adapter, ProviderRecord, Route},
    sub2api,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

type Result<T> = std::result::Result<T, String>;

/// The mode of a provider given by its API address; any other, one named
/// after a `config.toml` provider.
const ADDRESS: &str = "address";
/// The variable an address's key is in, unless named.
const API_KEY: &str = "CODEX_SUB2API_API_KEY";
pub(crate) const API_KEY_MISSING: &str = "error.codex.sub2api_api_key_missing";
pub(crate) const API_KEY_VARIABLE_INVALID: &str = "error.codex.api_key_variable_invalid";
/// `config.toml` has a provider of the name Copool would write, at another
/// gateway: the user's own, never written over.
pub(crate) const PROVIDER_CONFLICT: &str = "error.codex.provider_conflict";
/// More than one `config.toml` provider is at the gateway, none of its name.
pub(crate) const PROVIDER_AMBIGUOUS: &str = "error.codex.provider_ambiguous";
const CONFIGURATION_INCOMPLETE: &str = "error.sub2api.configuration_incomplete";

/// A Codex provider: its record, and how Codex is sent to its gateway.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Provider {
    #[serde(flatten)]
    pub record: ProviderRecord,
    /// `"address"` for a provider given by its API address (`baseURL`, the
    /// root of its gateway) and the variable holding its key; none for one
    /// named after a `config.toml` provider, as saved before there was a
    /// choice.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mode: String,
}
embeds_record!(Provider);
impl From<ProviderRecord> for Provider {
    fn from(record: ProviderRecord) -> Self {
        Self {
            record,
            ..Default::default()
        }
    }
}
impl Provider {
    /// Whether the provider is its API address and key variable, as a
    /// CLIProxyAPI one, which every pool's form gives by its address, is.
    pub(crate) fn by_address(&self) -> bool {
        self.mode == ADDRESS || self.kind == crate::provider_registry::Kind::CliProxyApi
    }
}

/// Where Codex is sent for a provider: a `config.toml` provider it
/// reuses, or the one Copool writes for it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Target {
    Reused(Definition),
    Written(Definition),
}
impl Target {
    pub(crate) fn definition(&self) -> &Definition {
        match self {
            Target::Reused(d) | Target::Written(d) => d,
        }
    }
}
/// The `config.toml` provider Codex is sent to for a provider, among the
/// configuration's (`defs`). One named after it is the one it names; one
/// given by its address reuses the provider at its gateway sending the key
/// its variable holds (one of its name first, should there be more), else
/// is the one Copool writes under its name, which may not be the user's
/// own: the one Copool wrote (`written`), unchanged, is its own to write
/// over, as the provider's address or key variable changed. Never the
/// official one.
pub(crate) fn target(
    defs: &[Definition],
    written: Option<&Definition>,
    p: &Provider,
) -> Result<Target> {
    let named = |d: &Definition| !d.is_official() && d.id.eq_ignore_ascii_case(&p.name);
    if !p.by_address() {
        return defs
            .iter()
            .find(|d| named(d))
            .cloned()
            .map(Target::Reused)
            .ok_or_else(|| sub2api::PROVIDER_NOT_FOUND.into());
    }
    let address = &p.base_url;
    if address.is_empty() {
        return Err(CONFIGURATION_INCOMPLETE.into());
    }
    let variable = key_variable(p);
    let at_gateway: Vec<&Definition> = defs
        .iter()
        .filter(|d| {
            !d.is_official()
                && d.env_key.as_deref() == Some(variable)
                && d.base_url.as_deref().is_some_and(|url| {
                    crate::provider_registry::same_address(&strip_suffix(url, &["/v1"]), address)
                })
        })
        .collect();
    match at_gateway.as_slice() {
        [] if p.name.eq_ignore_ascii_case("openai")
            || defs
                .iter()
                .any(|d| named(d) && !written.is_some_and(|w| config::is_written(d, w))) =>
        {
            Err(PROVIDER_CONFLICT.into())
        }
        [] => Ok(Target::Written(Definition {
            id: p.name.clone(),
            base_url: Some(format!("{address}/v1")),
            wire_api: Some("responses".into()),
            env_key: Some(variable.into()),
            requires_openai_auth: None,
        })),
        [one] => Ok(Target::Reused((*one).clone())),
        many => many
            .iter()
            .find(|d| named(d))
            .map(|d| Target::Reused((*d).clone()))
            .ok_or_else(|| PROVIDER_AMBIGUOUS.into()),
    }
}
/// The variable holding an address's key.
fn key_variable(p: &Provider) -> &str {
    match p.api_key_variable.as_str() {
        "" => API_KEY,
        name => name,
    }
}

impl Application {
    pub fn codex_config_path(&self) -> std::path::PathBuf {
        self.paths.codex_auth.with_file_name("config.toml")
    }
    pub fn provider_definitions(&self) -> Vec<config::Definition> {
        config::definitions(&self.codex_config_path())
    }
    /// The `config.toml` provider Codex is sent to for a provider (`target`),
    /// given the configuration and the provider Copool wrote.
    pub(crate) fn codex_target(&self, p: &Provider) -> Result<Target> {
        let written = self.codex_load()?.written_provider;
        target(&self.provider_definitions(), written.as_ref(), p)
    }
    /// The id of the Codex provider Codex uses: the one whose `config.toml`
    /// provider (`target`) it selects, unless that is the official one; or
    /// whose provider Copool would write over the one it wrote, which Codex
    /// selects, once its address or key variable changed.
    pub(crate) fn codex_provider_in_use(&self) -> Result<Option<String>> {
        let selected = config::resolve_path(&self.codex_config_path());
        if selected.is_official() {
            return Ok(None);
        }
        let defs = self.provider_definitions();
        let written = self.codex_load()?.written_provider;
        // The registry's providers, as their cards are named: a CLIProxyAPI
        // record its server no longer lists is none of them.
        Ok(self
            .codex_listed_providers()?
            .into_iter()
            .find(|p| {
                target(&defs, written.as_ref(), p)
                    .is_ok_and(|t| t.definition().id.eq_ignore_ascii_case(&selected.id))
            })
            .map(|p| p.record.id))
    }
    /// The provider of this id, as its registry lists it.
    pub(crate) fn codex_provider(&self, id: &str) -> Result<Provider> {
        self.codex_listed_providers()?
            .into_iter()
            .find(|p| p.record.id == id)
            .ok_or_else(|| sub2api::PROVIDER_NOT_FOUND.into())
    }
    /// The pool's providers as its registry lists them.
    pub(crate) fn codex_listed_providers(&self) -> Result<Vec<Provider>> {
        serde_json::from_value(self.registry(Pool::Codex).providers()?).map_err(|e| e.to_string())
    }
    /// Checks that a provider Copool would write to `config.toml` has its API
    /// key variable exported, without holding `codex_config`. Returns the
    /// verified variable name when one was checked.
    pub(crate) async fn codex_verify_provider_key(&self, p: &Provider) -> Result<Option<String>> {
        let Target::Written(definition) = self.codex_target(p)? else {
            return Ok(None);
        };
        let env_key = definition.env_key.clone();
        self.verify_written_provider_key(definition).await?;
        Ok(env_key)
    }
    async fn verify_written_provider_key(&self, definition: Definition) -> Result<()> {
        // A variable nothing exports would leave Codex without a key.
        let paths = self.paths.clone();
        let key = tokio::task::spawn_blocking(move || {
            crate::proxy_integration::api_key(&definition, &paths)
        })
        .await
        .map_err(|e| e.to_string())?;
        if key.is_none_or(|key| key.trim().is_empty()) {
            return Err(API_KEY_MISSING.into());
        }
        Ok(())
    }
    /// Puts Codex on a provider, under `codex_config` the caller holds:
    /// `config.toml` selects the provider it reuses, else the one Copool
    /// writes once a new shell exports the variable holding its key; one
    /// Copool wrote for another provider is removed, as switching to an
    /// account removes it.
    pub(crate) async fn codex_select_provider(
        &self,
        p: &Provider,
        verified_key: Option<&str>,
    ) -> Result<()> {
        let path = self.codex_config_path();
        let written = self.codex_load()?.written_provider;
        let target = target(&self.provider_definitions(), written.as_ref(), p)?;
        if let Target::Written(definition) = &target {
            let already_verified =
                verified_key.is_some_and(|key| definition.env_key.as_deref() == Some(key));
            if !already_verified {
                self.verify_written_provider_key(definition.clone()).await?;
            }
        }
        let raw = config::read(&path)?;
        let selected = target.definition();
        let mut text = match &written {
            Some(w) if !w.id.eq_ignore_ascii_case(&selected.id) => config::without_table(&raw, w)?,
            _ => raw.clone(),
        };
        let now_written = match &target {
            Target::Written(definition) => {
                text = config::with_table(&text, definition)?;
                Some(definition.clone())
            }
            // The one Copool wrote is reused as long as it is unchanged.
            Target::Reused(d) => written.clone().filter(|w| w.id.eq_ignore_ascii_case(&d.id)),
        };
        config::write(&path, &config::updating(&text, &selected.id)?)?;
        let env_changes = if written.as_ref().is_some_and(|w| {
            w.id.eq_ignore_ascii_case(super::proxy::LOCAL_PROXY_PROVIDER_ID)
        }) {
            self.codex_clear_local_proxy_env().unwrap_or_default()
        } else {
            Default::default()
        };
        if now_written == written {
            return Ok(());
        }
        let recorded = self
            .codex_logins()
            .change(|store| {
                store.written_provider = now_written;
                Ok(())
            })
            .await;
        if let Err(error) = recorded {
            let _ = config::write(&path, &raw);
            env_changes.undo();
            return Err(error);
        }
        Ok(())
    }
    /// The configuration off its provider, onto the official one, without
    /// the provider Copool wrote (`written`): the text to write, if any
    /// change is to be made.
    pub(crate) fn codex_leaving_provider(
        &self,
        written: Option<&Definition>,
    ) -> Result<Option<String>> {
        let path = self.codex_config_path();
        let selected = config::resolve_path(&path);
        if selected.is_official() && written.is_none() {
            return Ok(None);
        }
        let raw = config::read(&path)?;
        let mut text = config::updating(&raw, "openai")?;
        if let Some(written) = written {
            text = config::without_table(&text, written)?;
        }
        Ok(Some(text))
    }
    /// Puts Codex back on its official provider, without the one Copool
    /// wrote, if it uses the provider of this id: as it goes, no switch
    /// would take Codex off it any more.
    pub(crate) async fn codex_leave_provider(&self, id: &str) -> Result<()> {
        let _cfg = self.codex_config.lock().await;
        if self.codex_provider_in_use()?.as_deref() != Some(id) {
            return Ok(());
        }
        let path = self.codex_config_path();
        let written = self.codex_load()?.written_provider;
        let Some(text) = self.codex_leaving_provider(written.as_ref())? else {
            return Ok(());
        };
        let raw = config::read(&path)?;
        config::write(&path, &text)?;
        if written.is_some() {
            let recorded = self
                .codex_logins()
                .change(|store| {
                    store.written_provider = None;
                    Ok(())
                })
                .await;
            if let Err(error) = recorded {
                let _ = config::write(&path, &raw);
                return Err(error);
            }
        }
        self.publish();
        Ok(())
    }
    /// Copies the Codex providers the settings kept (`sub2APIProvider`, their
    /// accounts in the account store's `cachedAccounts`) to the account
    /// store's `providers`, keyed by id like every pool's, once: their
    /// passwords to the keyring names of their ids, and the cards' refresh
    /// switches and place in the order to the new card keys. The old data
    /// stays as it was, for an earlier version to read
    /// (docs/adr/0001-keep-codex-provider-data-after-migration.md). Providers
    /// already in the account store, from a run that stopped before setting
    /// the mark, stay as they are.
    pub(crate) fn migrate_codex_providers(&self) -> Result<()> {
        let mut settings = self.configuration()?;
        if settings.extra.contains_key(CODEX_PROVIDERS_MIGRATED) {
            return Ok(());
        }
        let legacy = settings.sub2_api_provider.providers.clone();
        if !legacy.is_empty() {
            let records: Vec<Provider> = legacy
                .iter()
                .map(|p| migrated_codex_provider(p).into())
                .collect();
            let mut store = crate::codex::load(&self.paths)?;
            if store.providers.is_empty() {
                store.providers = records;
                crate::persistence::write_json(
                    &self.paths.data_dir.join(crate::codex::FILE),
                    &store,
                )?;
            }
        }
        let copied = legacy.iter().try_for_each(|p| {
            let key = crate::provider_accounts::password_secret(Pool::Codex, &p.id);
            if self.secrets.get(&key)?.is_none() {
                if let Some(password) = self.secrets.get(&p.id)? {
                    self.secrets.set(&key, &password)?;
                }
            }
            Ok::<_, String>(())
        });
        if let Err(error) = copied {
            // Copool still opens; the next start copies them.
            log::warn!("The Codex provider passwords were not copied: {error}");
            return Ok(());
        }
        let renamed = |key: &str| {
            let provider = key.strip_prefix("sub2api:")?;
            legacy
                .iter()
                .find(|p| p.provider_id.eq_ignore_ascii_case(provider))
                .map(|p| format!("sub2api:{}", p.id))
        };
        if let Some(cards) = settings
            .extra
            .get_mut("refresh")
            .and_then(|v| v.get_mut("cards"))
            .and_then(|v| v.get_mut("codex"))
            .and_then(Value::as_object_mut)
        {
            *cards = std::mem::take(cards)
                .into_iter()
                .map(|(key, value)| (renamed(&key).unwrap_or(key), value))
                .collect();
        }
        if let Some(order) = settings
            .extra
            .get_mut("accountOrder")
            .and_then(|v| v.get_mut("codex"))
            .and_then(Value::as_array_mut)
        {
            for entry in order {
                if let Some(key) = entry.as_str().and_then(renamed) {
                    *entry = key.into();
                }
            }
        }
        settings
            .extra
            .insert(CODEX_PROVIDERS_MIGRATED.into(), true.into());
        self.persist_configuration(&settings)
    }
}
/// Set in the settings once their Codex providers were copied to the account
/// store.
pub(crate) const CODEX_PROVIDERS_MIGRATED: &str = "codexProvidersMigrated";
/// The Codex pool's providers, as its account store keeps them.
pub(crate) fn codex_providers(paths: &crate::Paths) -> Result<Vec<Provider>> {
    Ok(crate::codex::load(paths)?.providers)
}
/// A Codex provider the settings kept, as the account store keeps it: named
/// after its `config.toml` provider, with its cached accounts.
fn migrated_codex_provider(p: &crate::settings::Provider) -> ProviderRecord {
    ProviderRecord {
        id: p.id.clone(),
        name: p.provider_id.clone(),
        admin_base_url: p.admin_base_url.clone(),
        username: p.username.clone(),
        proxy_url: p.proxy_url.clone(),
        allow_insecure_tls: p.allow_insecure_tls,
        imported_account_ids: p.imported_account_ids.clone(),
        cached_accounts: p
            .cached_accounts
            .iter()
            .filter_map(|raw| serde_json::from_value(raw.clone()).ok())
            .collect(),
        ..Default::default()
    }
}

/// The Codex pool's providers, for its Provider registry: kept in its
/// account store, each given by its address or named after a `config.toml`
/// provider, which a switch to its cards selects (`target`).
pub(crate) struct ProviderAdapter<'a>(pub(crate) &'a Application);
impl Adapter for ProviderAdapter<'_> {
    type Provider = Provider;
    const POOL: Pool = Pool::Codex;
    fn load_providers(&self) -> Result<Vec<Provider>> {
        codex_providers(&self.0.paths)
    }
    async fn edit_providers<T: Send>(
        &self,
        edit: impl FnOnce(&mut Vec<Provider>) -> Result<T> + Send,
    ) -> Result<T> {
        self.0
            .codex_logins()
            .change(|store| edit(&mut store.providers))
            .await
    }
    fn prepare(&self, draft: &mut Provider) -> Result<()> {
        if !draft.by_address() {
            // The gateway is the one `config.toml` names, read on every use.
            draft.mode.clear();
            draft.api_key_variable.clear();
            draft.base_url.clear();
            return Ok(());
        }
        // The root of the gateway, whichever of its addresses was typed.
        draft.base_url = strip_suffix(&draft.base_url, &["/v1"]);
        if draft.base_url.is_empty() {
            return Err(CONFIGURATION_INCOMPLETE.into());
        }
        draft.api_key_variable = crate::proxy_integration::key_variable_field(
            &draft.api_key_variable,
            Some(API_KEY),
            API_KEY_VARIABLE_INVALID,
        )?;
        Ok(())
    }
    fn route(&self, p: &Provider) -> Result<Route> {
        if p.by_address() {
            return Ok(Route {
                gateway: format!("{}/v1", p.base_url),
                sub2api: upstream(&p.base_url).to_owned(),
            });
        }
        // Without a gateway, only an admin API override reaches Sub2api.
        let gateway = match self.0.codex_target(p)?.definition().base_url.clone() {
            Some(gateway) => gateway,
            None if !p.admin_base_url.is_empty() => String::new(),
            None => return Err(sub2api::PROVIDER_NOT_FOUND.into()),
        };
        Ok(Route {
            sub2api: upstream(&gateway).to_owned(),
            gateway,
        })
    }
}
