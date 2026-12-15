//! The Claude pool behind its API proxy: which logins and providers the
//! engine routes to, how it renews a login, and Claude Code following the
//! account the proxy chose. Routing itself is the engine's, as for Codex.
use super::{
    claude_provider, holds_tokens, official_base, parse_settings, provider_config, put_settings,
    read_settings, render_settings, settings_are_official, without_login_replacement,
    KeychainAccess, Official, Result, API_ROOT,
};
use crate::{
    application::Application,
    claude_api::text,
    models::{Pool, StoredAccount},
    pool_login::claude::plan,
    proxy_service::{new_proxy_storage_context, ProxyStorageContext},
};
use serde_json::{json, Value};
use std::sync::Arc;

/// Sentinel provider ID recorded in `store.settings_provider` while Claude Code
/// is configured to use Copool's local API proxy.
pub(super) const LOCAL_PROXY_PROVIDER_ID: &str = "__copool_local_proxy__";

/// A Sub2api provider's route in the proxy, beside its cards.
fn provider_route(id: &str) -> String {
    format!("claude-sub2api-provider:{id}")
}

impl Application {
    pub(crate) fn claude_proxy_storage(&self) -> ProxyStorageContext {
        let mut storage = new_proxy_storage_context(
            self.paths.data_dir.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        storage.pool = Pool::Claude;
        storage.key_file = "claude-api-proxy.key";
        // The pool keeps its own logins, renews them and refreshes usage.
        storage.read_store = false;
        storage.refresh_usage = false;
        storage.prefer_local_selection = true;
        storage.upstream_base_url = Some(self.claude_proxy_upstream());
        let paths = self.paths.clone();
        storage.account_proxy = Some(Arc::new(move || {
            let settings = crate::repository::load_settings(&paths.data_dir.join("settings.json"))?;
            Ok(settings
                .extra
                .get("accountProxyUrl")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned())
        }));
        let Some(app) = self.shared() else {
            // Not shared: no pool to route to.
            storage.provider_candidates = Some(Arc::new(|| Ok(Vec::new())));
            return storage;
        };
        let weak = Arc::downgrade(&app);
        let pool = weak.clone();
        storage.provider_candidates = Some(Arc::new(move || {
            pool.upgrade()
                .ok_or("Copool is closing")?
                .claude_proxy_candidates()
        }));
        let renew = weak.clone();
        storage.renew_candidate = Some(Arc::new(move |id, rejected| {
            let renew = renew.clone();
            Box::pin(async move {
                renew
                    .upgrade()
                    .ok_or("Copool is closing")?
                    .claude_renew_login(&id, &rejected)
                    .await
            })
        }));
        storage.on_selected = Some(Arc::new(move |id, auth| {
            let weak = weak.clone();
            Box::pin(async move {
                match weak.upgrade() {
                    Some(app) => app.claude_follow_proxy(&id, &auth).await,
                    None => Ok(()),
                }
            })
        }));
        storage
    }
    /// Where the proxy sends Claude's requests: where Claude Code sends its
    /// own, unless that is this proxy, which would send them to itself.
    fn claude_proxy_upstream(&self) -> String {
        let base = self.claude_messages_base();
        let port = self.proxy_port(Pool::Claude).unwrap_or_default();
        let own = reqwest::Url::parse(&base).is_ok_and(|url| {
            matches!(
                url.host_str(),
                Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
            ) && url.port_or_known_default() == Some(port)
        });
        if own {
            API_ROOT.into()
        } else {
            base
        }
    }
    /// The pool's logins and providers as the engine's accounts. A login
    /// whose tokens cannot be read, or that waits for a manual refresh, is
    /// left out, as the Codex proxy leaves out such accounts.
    pub(crate) fn claude_proxy_candidates(&self) -> Result<Vec<StoredAccount>> {
        let store = self.claude_load()?;
        let location = self.claude_location();
        let official = settings_are_official(&location);
        let mut candidates = Vec::new();
        for account in store.accounts.iter().filter(|a| holds_tokens(a)) {
            let current = official && store.current_account_id.as_deref() == Some(&account.id);
            let mut stored: StoredAccount = serde_json::from_value(json!({
                "id": account.id,
                "label": account.label,
                "email": text(&account.own.account["emailAddress"]),
                "accountId": text(&account.own.account["accountUuid"]).unwrap_or_default(),
                "planType": plan(&account.document),
                "authJson": {"claudeAiOauth": account.document},
                "proxyUrl": account.proxy_url,
                "addedAt": account.added_at,
                "updatedAt": account.updated_at,
                "usage": account.usage,
                "usageError": account.usage_error,
            }))
            .map_err(|e| e.to_string())?;
            if let Some(renewal) = account.renewal {
                stored.set_renewal(renewal);
            }
            if account.first_request_pending {
                stored
                    .extra
                    .insert(crate::models::FIRST_REQUEST_PENDING.into(), true.into());
            }
            if current {
                stored.extra.insert("copoolCurrent".into(), true.into());
            }
            candidates.push(stored);
        }
        // Each provider is one route, as in the Codex proxy, with its gateway
        // and the key of its settings file.
        let applied = store.settings_provider.as_deref().filter(|_| !official);
        for provider in store
            .providers
            .iter()
            .filter(|p| !p.imported_account_ids.is_empty())
        {
            // The key of the settings file its switch merges, or an
            // address's own, the one its variable holds in the user's
            // environment, sent as a bearer token.
            let exported = (provider.mode == "address")
                .then(|| self.claude_exported(super::sub2api::key_variable(provider)))
                .flatten()
                .filter(|key| !key.trim().is_empty());
            let Ok(own) = super::sub2api::own_settings(&location, provider, exported.as_deref())
            else {
                continue;
            };
            let (base_url, key, header) = if let Some(source) = own {
                let Some(key) = text(&source.document["env"][source.auth_key]) else {
                    continue;
                };
                let header = if source.auth_key == "ANTHROPIC_API_KEY" {
                    "x-api-key"
                } else {
                    "authorization"
                };
                (source.base_url, key, header)
            } else {
                let Some(key) = exported else {
                    continue;
                };
                (provider.base_url.clone(), key, "authorization")
            };
            // A provider none of whose cards Sub2api still serves is no route,
            // as in the Antigravity proxy.
            let Some(representative) = provider
                .cached_accounts
                .iter()
                .filter(|a| {
                    provider.imported_account_ids.contains(&a.id)
                        && a.status.eq_ignore_ascii_case("active")
                })
                .max_by(|a, b| {
                    crate::ranking::remaining_score(Pool::Claude, &a.summary(String::new()))
                        .total_cmp(&crate::ranking::remaining_score(
                            Pool::Claude,
                            &b.summary(String::new()),
                        ))
                })
            else {
                continue;
            };
            let route = provider_route(&provider.id);
            candidates.push(
                serde_json::from_value(json!({
                    "id": route,
                    "label": provider.name,
                    "accountId": route,
                    "authJson": {"copoolProvider": {
                        "id": provider.id,
                        "baseUrl": super::sub2api::gateway(&base_url),
                        "apiKey": key,
                        "authHeader": header,
                        "allowInsecureTLS": provider.allow_insecure_tls,
                        "preferred": applied == Some(provider.id.as_str()),
                    }},
                    "proxyUrl": provider.proxy_url.trim(),
                    "addedAt": representative.id,
                    "updatedAt": 0,
                    "usage": representative.usage,
                }))
                .map_err(|e| e.to_string())?,
            );
        }
        Ok(candidates)
    }
    /// Renews a login the upstream refused (its access token `rejected`),
    /// through the pool, which keeps Claude Code's login in step; returns
    /// the login now kept.
    pub(crate) async fn claude_renew_login(&self, id: &str, rejected: &str) -> Result<Value> {
        let mut renewed = false;
        let result = self
            .claude_refresh_login(id, Some(&mut renewed), Some(rejected))
            .await;
        let account = self
            .claude_load()?
            .accounts
            .into_iter()
            .find(|a| a.id == id)
            .ok_or("Account not found")?;
        // Claude Code's newer login, adopted meanwhile, serves as well.
        if !renewed {
            result?;
        }
        Ok(json!({"claudeAiOauth": account.document}))
    }
    /// As the Codex proxy: unless the local proxy only hosts the API, the
    /// account it chose becomes the one Claude Code uses.
    async fn claude_follow_proxy(&self, id: &str, auth: &Value) -> Result<()> {
        if self.preferences()?.host_api_only || self.claude_local_proxy_active() {
            self.publish();
            return Ok(());
        }
        let store = self.claude_store_file()?;
        let official = settings_are_official(&self.claude_location());
        let target = match auth.pointer("/copoolProvider/id").and_then(Value::as_str) {
            Some(provider) => {
                if !official && store.settings_provider.as_deref() == Some(provider) {
                    return Ok(());
                }
                // A provider is switched to through any of its cards.
                let Some(card) = store
                    .providers
                    .iter()
                    .find(|p| p.id == provider)
                    .and_then(|p| {
                        p.cached_accounts
                            .iter()
                            .find(|a| a.status.eq_ignore_ascii_case("active"))
                            .map(|a| crate::provider_accounts::card_id(Pool::Claude, &p.id, a.id))
                    })
                else {
                    return Ok(());
                };
                card
            }
            None => {
                if official && store.current_account_id.as_deref() == Some(id) {
                    return Ok(());
                }
                id.to_owned()
            }
        };
        self.claude_switch_account(&target, KeychainAccess::Background)
            .await
            .map(|_| ())
    }
    /// The pool's official logins for a remote server's daemon, which
    /// renews them as allowed; Sub2api providers stay with the app, as the
    /// Codex servers' do, and a login not yet released by a manual refresh
    /// with it, as the Antigravity servers' do.
    pub(crate) fn claude_remote_payload(&self) -> Result<Vec<u8>> {
        let mut accounts: Vec<StoredAccount> = self
            .claude_proxy_candidates()?
            .into_iter()
            .filter(|a| a.auth_json.get("copoolProvider").is_none() && !a.awaiting_first_request())
            .collect();
        for account in &mut accounts {
            account.extra.remove("copoolCurrent");
        }
        if accounts.is_empty() {
            return Err("No usable accounts for remote deployment".into());
        }
        let store = crate::models::AccountsStore {
            accounts,
            ..Default::default()
        };
        serde_json::to_vec_pretty(&store).map_err(|e| e.to_string())
    }
    /// Takes the logins a server's daemon renewed since they were uploaded:
    /// a later generation of a login replaces the pool's.
    pub(crate) async fn claude_adopt_remote_logins(&self, remote: &Value) -> Result<()> {
        let _lock = self.claude.logins.store.lock().await;
        let mut store = self.claude_load()?;
        let mut changed = false;
        for found in remote["accounts"].as_array().into_iter().flatten() {
            let oauth = crate::pool_login::claude::oauth(&found["authJson"]);
            if let Some(account) = store.accounts.iter_mut().find(|a| {
                found["id"].as_str() == Some(a.id.as_str())
                    && crate::pool_login::claude::newer_login(oauth, &a.document)
            }) {
                changed |= super::adopt(account, oauth);
            }
        }
        if changed {
            self.claude_save(&store)?;
        }
        Ok(())
    }
    /// Whether Claude Code's settings are currently pointed at Copool's local API proxy.
    pub(crate) fn claude_local_proxy_active(&self) -> bool {
        let location = self.claude_location();
        self.claude_load()
            .is_ok_and(|store| claude_provider(&store, &location) == Some(LOCAL_PROXY_PROVIDER_ID))
    }
    /// Configures Claude Code (`settings.json`) to route through Copool's local API proxy,
    /// recording the official settings so switching back restores them.
    pub(crate) async fn claude_activate_local_proxy(
        &self,
        base_url: &str,
        api_key: &str,
    ) -> Result<()> {
        let base_url = base_url.trim().trim_end_matches('/');
        let api_key = api_key.trim();
        if base_url.is_empty() || api_key.is_empty() {
            return Err("Proxy URL or API key missing".into());
        }
        let _op = self.claude.logins.operations.lock().await;
        let location = self.claude_location();
        let _lock = self.claude.logins.store.lock().await;
        let mut store = self.claude_load()?;
        let settings = read_settings(&location)?;
        let current = parse_settings(settings.as_deref())?;
        let recorded = self.claude_official_settings()?;
        let base = match &recorded {
            Some(official) => official_base(official, &current, settings.as_deref())?,
            None if provider_config::overrides(&current).is_empty() => settings.clone(),
            None => {
                let stripped = without_login_replacement(current);
                Some(render_settings(&stripped, settings.as_deref())?)
            }
        };
        let mut merged = parse_settings(base.as_deref())?;
        provider_config::merge(
            &mut merged,
            &json!({
                "env": {
                    "ANTHROPIC_BASE_URL": base_url,
                    "ANTHROPIC_AUTH_TOKEN": api_key,
                }
            }),
        );
        let merged = render_settings(&merged, settings.as_deref())?;
        self.claude_record_official(&Official {
            settings: base,
            applied: Some(merged.clone()),
        })?;
        let undo = || {
            let _ = put_settings(&location, settings.as_deref());
            let _ = match &recorded {
                Some(previous) => self.claude_record_official(previous),
                None => {
                    std::fs::remove_file(self.claude_official_path()).map_err(|e| e.to_string())
                }
            };
        };
        if let Err(error) = put_settings(&location, Some(&merged)) {
            undo();
            return Err(error);
        }
        store.settings_provider = Some(LOCAL_PROXY_PROVIDER_ID.into());
        if let Err(error) = self.claude_save(&store) {
            undo();
            return Err(error);
        }
        self.publish();
        Ok(())
    }
    /// Restores Claude Code off Copool's local API proxy back to its official settings.
    pub(crate) async fn claude_deactivate_local_proxy(&self) -> Result<()> {
        self.claude_leave_provider(LOCAL_PROXY_PROVIDER_ID).await
    }
}
