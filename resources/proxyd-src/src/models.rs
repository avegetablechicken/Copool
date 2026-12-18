use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// `StoredAccount.extra` key of `awaiting_first_request`.
pub(crate) const FIRST_REQUEST_PENDING: &str = "firstRequestPending";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AccountsStore {
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, Value>,
    #[serde(default = "default_store_version")]
    pub(crate) version: u8,
    #[serde(default)]
    pub(crate) accounts: Vec<StoredAccount>,
    #[serde(default)]
    #[serde(rename = "currentSelection")]
    pub(crate) current_selection: Option<CurrentAccountSelection>,
    #[serde(default)]
    pub(crate) settings: AppSettings,
}

fn default_store_version() -> u8 {
    1
}

impl Default for AccountsStore {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            version: default_store_version(),
            accounts: Vec::new(),
            current_selection: None,
            settings: AppSettings::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredAccount {
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, Value>,
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) email: Option<String>,
    pub(crate) account_id: String,
    pub(crate) plan_type: Option<String>,
    pub(crate) auth_json: Value,
    pub(crate) added_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) usage: Option<UsageSnapshot>,
    pub(crate) usage_error: Option<String>,
    #[serde(default)]
    pub(crate) principal_id: Option<String>,
    #[serde(default, rename = "proxyURL", alias = "proxyUrl")]
    pub(crate) proxy_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CurrentAccountSelection {
    #[serde(rename = "cardId")]
    pub(crate) account_id: String,
    pub(crate) selected_at: i64,
    #[serde(rename = "sourceDeviceID", alias = "sourceDeviceId")]
    pub(crate) source_device_id: String,
    #[serde(default)]
    pub(crate) account_key: Option<String>,
}

/// A token expiry a card can show: after 1970 and by 9999-12-31. Anything
/// else is malformed, e.g. milliseconds taken for seconds.
pub(crate) fn displayed_expiry(at: i64) -> Option<i64> {
    (1..=253_402_300_799).contains(&at).then_some(at)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSummary {
    pub display_status: String,
    pub workspace_status: String,
    pub source_tag: Option<String>,
    pub team_name: Option<String>,
    pub available: bool,
    pub proxy_url: String,
    pub id: String,
    pub label: String,
    pub email: Option<String>,
    pub account_id: String,
    pub plan_type: Option<String>,
    pub added_at: i64,
    pub updated_at: i64,
    pub usage: Option<UsageSnapshot>,
    pub usage_error: Option<String>,
    pub is_current: bool,
    /// A newly imported account Copool has not contacted upstream yet.
    #[serde(default)]
    pub awaiting_first_request: bool,
    /// When the access token expires (Unix seconds); a later usage refresh
    /// renews it. None without a readable expiry.
    pub token_expires_at: Option<i64>,
    /// Whether the Claude pool renews the account's tokens, as in effect:
    /// "never" or "always". None for other accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renewal: Option<String>,
    /// When the background refresh next asks for the account's usage (Unix
    /// seconds), should its interval stay as it is. None for an account it
    /// leaves to manual refreshes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_refresh_at: Option<i64>,
    /// The Sub2api version of an Antigravity card's provider when it is too
    /// old to report weekly usage; the card's weekly rows then say why they
    /// have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outdated_sub2api_version: Option<String>,
    /// The kind of unofficial provider whose account the card shows
    /// ("sub2api" or "cliproxyapi"); none for the pool's own accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_kind: Option<String>,
    /// The card's plan and workspace tags, as `Application::accounts` lists
    /// it (`plan_tags`); none before.
    #[serde(flatten)]
    pub tags: PlanTags,
    /// How the background refresh treats the card, as `Application::accounts`
    /// lists it (`refresh_plan`); none before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh: Option<CardRefreshSummary>,
    /// Shared card display derivation populated by `Application::accounts`
    /// (`card_display`), consumed by GUI, widgets, and CLI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<CardDisplaySummary>,
}

/// Shared card display derivation populated by `Application::accounts`
/// (`card_display`), consumed by GUI, widgets, and CLI so pool window rules,
/// credit formatting, and reset inventory stay in one place.
#[allow(dead_code)] // listed by the desktop core only
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardDisplaySummary {
    /// Ordered usage window keys for the card's own view (`"fiveHour"`,
    /// `"oneWeek"`, `"oneMonth"`, `"fableOneWeek"`), matching GUI row order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub own_windows: Vec<String>,
    /// Pre-formatted credit summary for the card footer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits: Option<CardCreditSummary>,
    /// Active reset inventory for Codex / Claude cards (`None` for pools that
    /// do not bank resets).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets: Option<CardResetInventory>,
    /// Provider configuration key (`sub2api:<key>` without prefix), or `None`
    /// for the pool's own accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_key: Option<String>,
}

/// Pre-formatted credit summary for a card footer.
#[allow(dead_code)] // listed by the desktop core only
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CardCreditSummary {
    Claude {
        spent: String,
        balance: Option<String>,
    },
    Unlimited,
    Balance {
        value: String,
    },
}

/// Active reset inventory for Codex / Claude cards.
#[allow(dead_code)] // listed by the desktop core only
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardResetInventory {
    pub count: Option<i64>,
    pub grants: Vec<ResetGrant>,
    pub warning: bool,
    pub fable: bool,
}

/// How the background refresh treats a card: the key its own refresh
/// switches are saved under (its id, or `sub2api:<provider>` for a Sub2api
/// provider's cards, which refresh together), and its usual interval in
/// seconds.
#[allow(dead_code)] // listed by the desktop core only
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CardRefreshSummary {
    pub key: String,
    pub seconds: u64,
}

/// How a card names its plan: the plan tag, none until the plan is known,
/// and the workspace tag beside it.
#[allow(dead_code)] // listed by the desktop core only
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PlanTags {
    #[serde(rename = "planTag", skip_serializing_if = "Option::is_none")]
    pub tag: Option<PlanTag>,
    #[serde(rename = "workspaceTag", skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// A plan tag: its label ("PRO 20X") and its tier color ("orange").
#[allow(dead_code)] // listed by the desktop core only
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanTag {
    pub label: String,
    pub accent: &'static str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSnapshot {
    #[serde(default)]
    pub remaining_reset_count: Option<i64>,
    /// Set when the reset inventory came from an earlier usage response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_last_confirmed_at: Option<i64>,
    /// When each remaining reset expires (Unix seconds), earliest first; only
    /// those whose expiry upstream reports.
    #[serde(default)]
    pub reset_expiries: Vec<i64>,
    /// Claude grant inventory; absent in older snapshots and other providers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reset_grants: Vec<ResetGrant>,
    pub fetched_at: i64,
    pub plan_type: Option<String>,
    pub five_hour: Option<UsageWindow>,
    pub one_week: Option<UsageWindow>,
    /// Codex Free's 30-day monthly window (`limit_window_seconds == 2592000`);
    /// absent on plans without a monthly window and in other pools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_month: Option<UsageWindow>,
    pub credits: Option<CreditSnapshot>,
    /// Antigravity's pool of third-party models (Claude), beside the Gemini
    /// windows above; absent elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub third_party_five_hour: Option<UsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub third_party_one_week: Option<UsageWindow>,
    /// Claude's weekly Fable window (`weekly_scoped` Fable /
    /// `seven_day_overage_included`); absent on accounts without Fable quota
    /// and in other pools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fable_one_week: Option<UsageWindow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetGrant {
    pub count: i64,
    pub kind: ResetKind,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResetKind {
    Full,
    Fable,
    Partial,
    #[serde(other)]
    Unknown,
}

impl UsageSnapshot {
    /// Snapshots stored by earlier versions may hold another window (weekly,
    /// or a free plan's 30 days) in a slot; move any 30-day window into
    /// `one_month` and keep only matching or undated windows in each slot.
    pub(crate) fn with_matching_windows(mut self) -> Self {
        let keep = |w: &UsageWindow, seconds| w.window_seconds == seconds || w.window_seconds <= 0;
        if self.one_month.is_none() {
            self.one_month = [&self.one_week, &self.five_hour]
                .into_iter()
                .flatten()
                .find(|w| w.window_seconds == 30 * 24 * 60 * 60)
                .cloned();
        }
        self.five_hour = self.five_hour.filter(|w| keep(w, 5 * 60 * 60));
        self.one_week = self.one_week.filter(|w| keep(w, 7 * 24 * 60 * 60));
        self.one_month = self.one_month.filter(|w| keep(w, 30 * 24 * 60 * 60));
        self
    }

    /// Percent left in the five-hour window. With a weekly or monthly window
    /// but none of five hours, the account has no five-hour limit, so none of
    /// it is used.
    pub fn five_hour_remaining(&self) -> Option<f64> {
        match (&self.five_hour, &self.one_week, &self.one_month) {
            (Some(window), _, _) => Some((100.0 - window.used_percent).clamp(0.0, 100.0)),
            (None, Some(_), _) | (None, None, Some(_)) => Some(100.0),
            (None, None, None) => None,
        }
    }
    /// How much an account of `pool` on `plan` (the plan this usage reports,
    /// else the login's) has left, as Copool and its proxies rank accounts:
    /// 70% of what is left of its week (its month, for Codex Free) and 30%
    /// of its five hours, each from 0 to 100, weighed by its plan
    /// ([`Pool::plan_weight`]).
    pub fn remaining_score(&self, pool: Pool, plan: Option<&str>) -> f64 {
        let long = self
            .one_week
            .as_ref()
            .or(self.one_month.as_ref())
            .map_or(0.0, |w| (100.0 - w.used_percent).clamp(0.0, 100.0));
        let left = 0.7 * long + 0.3 * self.five_hour_remaining().unwrap_or(0.0);
        let plan = self
            .plan_type
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .or(plan);
        left * pool.plan_weight(plan)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    /// Server UTC minus local UTC when the usage response arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_offset_seconds: Option<i64>,
    pub used_percent: f64,
    pub window_seconds: i64,
    pub reset_at: Option<i64>,
}

/// One active lot of remaining credits and when it expires, if upstream reports
/// per-lot expiry. Shared across pools whose credits expire in separate grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditGrant {
    pub amount: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditSnapshot {
    /// Expiry dates explicitly reported for the remaining credit balance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expiries: Vec<i64>,
    /// Per-grant breakdown of remaining credits and their expiry dates,
    /// earliest first (undated grants last).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<CreditGrant>,
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
    /// Claude's spending, in the major unit of its currency (dollars for
    /// USD). Absent on balance-only readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_dollars: Option<f64>,
    /// That spending as shown, in its currency (`€12.34`). Absent on
    /// balance-only readings and on readings saved before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<String>,
}

impl CreditSnapshot {
    /// Stores per-grant credit expiries in deterministic order (earliest expiry
    /// first, undated grants last) and keeps `expiries` synchronized with the
    /// sorted unique expiry timestamps reported by those grants.
    pub(crate) fn set_grants(&mut self, mut grants: Vec<CreditGrant>) {
        grants.sort_by(|a, b| {
            a.expires_at
                .unwrap_or(i64::MAX)
                .cmp(&b.expires_at.unwrap_or(i64::MAX))
                .then_with(|| a.amount.cmp(&b.amount))
        });
        let mut expiries: Vec<i64> = grants.iter().filter_map(|grant| grant.expires_at).collect();
        expiries.sort_unstable();
        expiries.dedup();
        self.expiries = expiries;
        self.grants = grants;
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SwitchAccountResult {
    pub(crate) account_id: String,
    pub(crate) launched_app_path: Option<String>,
    pub(crate) used_fallback_cli: bool,
    pub(crate) opencode_synced: bool,
    pub(crate) opencode_sync_error: Option<String>,
    pub(crate) restarted_editor_apps: Vec<EditorAppId>,
    pub(crate) editor_restart_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CurrentAuthStatus {
    pub(crate) available: bool,
    pub(crate) account_id: Option<String>,
    pub(crate) email: Option<String>,
    pub(crate) plan_type: Option<String>,
    pub(crate) auth_mode: Option<String>,
    pub(crate) last_refresh: Option<String>,
    pub(crate) file_modified_at: Option<i64>,
    pub(crate) fingerprint: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ExtractedAuth {
    pub(crate) principal_id: Option<String>,
    pub(crate) team_name: Option<String>,
    pub(crate) account_id: String,
    pub(crate) access_token: String,
    pub(crate) email: Option<String>,
    pub(crate) plan_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AuthJsonImportInput {
    pub(crate) source: String,
    pub(crate) content: String,
    pub(crate) label: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportAccountFailure {
    pub(crate) source: String,
    pub(crate) error: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportAccountsResult {
    pub(crate) total_count: usize,
    pub(crate) imported_count: usize,
    pub(crate) updated_count: usize,
    pub(crate) failures: Vec<ImportAccountFailure>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiProxyStatus {
    pub running: bool,
    pub port: Option<u16>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub active_account_id: Option<String>,
    pub active_account_label: Option<String>,
    pub last_error: Option<String>,
    /// Accounts the proxy can route to now, cooling-down ones excluded, as
    /// Swift's ApiProxyStatus.availableAccounts; -1 when they cannot be read.
    #[serde(default)]
    pub available_accounts: i64,
    /// Whether the pool's local tool is currently configured to use this proxy.
    #[serde(default)]
    pub config_active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RemoteAuthMode {
    KeyContent,
    KeyFile,
    KeyPath,
    Password,
}

impl Default for RemoteAuthMode {
    fn default() -> Self {
        Self::KeyPath
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteServerConfig {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) host: String,
    pub(crate) ssh_port: u16,
    pub(crate) ssh_user: String,
    #[serde(default)]
    pub(crate) auth_mode: RemoteAuthMode,
    #[serde(default)]
    pub(crate) identity_file: Option<String>,
    #[serde(default)]
    pub(crate) private_key: Option<String>,
    #[serde(default)]
    pub(crate) password: Option<String>,
    pub(crate) remote_dir: String,
    pub(crate) listen_port: u16,
    /// The pool whose accounts the server's daemon serves.
    #[serde(default)]
    pub(crate) pool: Pool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteProxyStatus {
    pub(crate) installed: bool,
    pub(crate) service_installed: bool,
    pub(crate) running: bool,
    pub(crate) enabled: bool,
    pub(crate) service_name: String,
    pub(crate) pid: Option<u32>,
    pub(crate) base_url: String,
    pub(crate) api_key: Option<String>,
    pub(crate) last_error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeployRemoteProxyInput {
    pub(crate) server: RemoteServerConfig,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CloudflaredTunnelMode {
    Quick,
    Named,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudflaredStatus {
    pub(crate) installed: bool,
    pub(crate) binary_path: Option<String>,
    pub(crate) running: bool,
    pub(crate) tunnel_mode: Option<CloudflaredTunnelMode>,
    pub(crate) public_url: Option<String>,
    pub(crate) custom_hostname: Option<String>,
    pub(crate) use_http2: bool,
    pub(crate) last_error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NamedCloudflaredTunnelInput {
    pub(crate) api_token: String,
    pub(crate) account_id: String,
    pub(crate) zone_id: String,
    pub(crate) hostname: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StartCloudflaredTunnelInput {
    pub(crate) api_proxy_port: u16,
    pub(crate) use_http2: bool,
    pub(crate) mode: CloudflaredTunnelMode,
    pub(crate) named: Option<NamedCloudflaredTunnelInput>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TrayUsageDisplayMode {
    Used,
    Hidden,
    #[default]
    Remaining,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub(crate) enum EditorAppId {
    Vscode,
    VscodeInsiders,
    Cursor,
    Antigravity,
    Kiro,
    Trae,
    Qoder,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub(crate) enum AppLocale {
    #[default]
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en-US")]
    EnUs,
    #[serde(rename = "ja-JP")]
    JaJp,
    #[serde(rename = "ko-KR")]
    KoKr,
    #[serde(rename = "ru-RU")]
    RuRu,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstalledEditorApp {
    pub(crate) id: EditorAppId,
    pub(crate) label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct AppSettings {
    pub(crate) launch_at_startup: bool,
    pub(crate) tray_usage_display_mode: TrayUsageDisplayMode,
    pub(crate) launch_codex_after_switch: bool,
    pub(crate) sync_opencode_openai_auth: bool,
    pub(crate) restart_editors_on_switch: bool,
    pub(crate) restart_editor_targets: Vec<EditorAppId>,
    pub(crate) auto_start_api_proxy: bool,
    pub(crate) remote_servers: Vec<RemoteServerConfig>,
    pub(crate) api_proxy_api_key: Option<String>,
    pub(crate) locale: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            launch_at_startup: false,
            tray_usage_display_mode: TrayUsageDisplayMode::Remaining,
            launch_codex_after_switch: true,
            sync_opencode_openai_auth: false,
            restart_editors_on_switch: false,
            restart_editor_targets: Vec::new(),
            auto_start_api_proxy: false,
            remote_servers: Vec::new(),
            api_proxy_api_key: None,
            locale: "en".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AppSettingsPatch {
    pub(crate) launch_at_startup: Option<bool>,
    pub(crate) tray_usage_display_mode: Option<TrayUsageDisplayMode>,
    pub(crate) launch_codex_after_switch: Option<bool>,
    pub(crate) sync_opencode_openai_auth: Option<bool>,
    pub(crate) restart_editors_on_switch: Option<bool>,
    pub(crate) restart_editor_targets: Option<Vec<EditorAppId>>,
    pub(crate) auto_start_api_proxy: Option<bool>,
    pub(crate) remote_servers: Option<Vec<RemoteServerConfig>>,
    pub(crate) locale: Option<AppLocale>,
}

/// An account pool and its client-specific API proxy.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Pool {
    #[default]
    Codex,
    Claude,
    Antigravity,
    /// Grok Build's logins (SuperGrok); the pool has no API proxy.
    Grok,
}
impl Pool {
    #[allow(dead_code)]
    pub const ALL: [Self; 4] = [Self::Codex, Self::Claude, Self::Antigravity, Self::Grok];
    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
            Self::Grok => "grok",
        }
    }
    /// The path of a proxy's base URL, as its clients take it: OpenAI
    /// clients name the `/v1` root, Claude Code (`ANTHROPIC_BASE_URL`) the
    /// `/anthropic` one and adds `/v1/messages` itself.
    pub fn base_path(self) -> &'static str {
        match self {
            Self::Codex => "/v1",
            Self::Antigravity => "/antigravity",
            Self::Claude => "/anthropic",
            Self::Grok => "/grok",
        }
    }
    /// How much what is left of a plan counts when accounts are ranked
    /// (`UsageSnapshot::remaining_score`), the entry subscription counting
    /// once: Free, whose whole allowance is small, 0.3; the plans of $100 to
    /// $300 1.5 (5x) and 2 (20x); Codex's Pro 50x 2.5; any other plan, or
    /// none known, once. Larger plans count only a little more, so they are
    /// preferred while they have much left, not used until they are spent.
    pub fn plan_weight(self, plan: Option<&str>) -> f64 {
        const FREE: f64 = 0.3;
        const ENTRY: f64 = 1.0;
        const TIMES_5: f64 = 1.5;
        const TIMES_20: f64 = 2.0;
        const TIMES_50: f64 = 2.5;
        let Some(plan) = plan else {
            return ENTRY;
        };
        // "MAX_20X", " Ultra  5x " and "SuperGrok Heavy" read alike.
        let plan = plan
            .to_ascii_lowercase()
            .replace(['_', '-'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if plan.split(' ').any(|word| word == "free") {
            return FREE;
        }
        match self {
            Self::Codex => match plan.as_str() {
                "prolite" => TIMES_5,
                "pro" => TIMES_20,
                "promax" => TIMES_50,
                _ => ENTRY,
            },
            Self::Claude => {
                let name = plan.strip_prefix("claude ").unwrap_or(&plan);
                match name {
                    "ultra" | "max 20x" => TIMES_20,
                    _ if name == "max" || name.starts_with("max ") => TIMES_5,
                    _ => ENTRY,
                }
            }
            Self::Antigravity => match plan.as_str() {
                "ultra 5x" | "ultra lite" => TIMES_5,
                _ if plan.starts_with("ultra") => TIMES_20,
                _ => ENTRY,
            },
            Self::Grok => match plan.replace(' ', "").as_str() {
                "supergrokheavy" => TIMES_20,
                "supergrokplus" | "super" | "ultra" => TIMES_5,
                _ => ENTRY,
            },
        }
    }
}
/// Whether Copool renews an account's tokens, in any pool. Without a
/// choice it always does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Renewal {
    /// An earlier build's "once", which showed as auto renewal off, reads
    /// as never.
    #[serde(alias = "once")]
    Never,
    Always,
}
impl Renewal {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "never" | "once" => Ok(Self::Never),
            "always" => Ok(Self::Always),
            _ => Err(format!("Unknown token renewal: {value}")),
        }
    }
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Always => "always",
        }
    }
    /// The choice in effect: without one, always.
    pub(crate) fn of(choice: Option<Self>) -> Self {
        choice.unwrap_or(Self::Always)
    }
}
pub(crate) const RENEWAL_OFF: &str = "Token renewal is off for this account";
impl StoredAccount {
    pub(crate) fn renewal(&self) -> Renewal {
        Renewal::of(
            self.extra
                .get("renewal")
                .and_then(Value::as_str)
                .and_then(|chosen| Renewal::parse(chosen).ok()),
        )
    }
    pub(crate) fn set_renewal(&mut self, renewal: Renewal) {
        self.extra.insert("renewal".into(), renewal.as_str().into());
    }
    pub(crate) fn renews(&self) -> bool {
        self.renewal() != Renewal::Never
    }
    /// Newly imported and not yet released by a manual refresh: no request
    /// goes upstream for it until then.
    pub(crate) fn awaiting_first_request(&self) -> bool {
        self.extra
            .get(FIRST_REQUEST_PENDING)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
    pub(crate) fn is_available(&self) -> bool {
        self.extra.get("workspaceStatus").and_then(Value::as_str) != Some("deactivated")
            && self
                .extra
                .get("displayStatus")
                .and_then(Value::as_str)
                .map_or(true, |s| s == "list")
    }

    pub(crate) fn to_summary(&self, current_account_id: Option<&str>) -> AccountSummary {
        AccountSummary {
            display_status: self
                .extra
                .get("displayStatus")
                .and_then(Value::as_str)
                .unwrap_or("list")
                .into(),
            workspace_status: self
                .extra
                .get("workspaceStatus")
                .and_then(Value::as_str)
                .unwrap_or("active")
                .into(),
            source_tag: None,
            team_name: self
                .extra
                .get("teamName")
                .and_then(Value::as_str)
                .map(str::to_owned),
            available: self.is_available(),
            proxy_url: self.proxy_url.clone(),
            id: self.id.clone(),
            label: self.label.clone(),
            email: self.email.clone(),
            account_id: self.account_id.clone(),
            plan_type: self.plan_type.clone(),
            added_at: self.added_at,
            updated_at: self.updated_at,
            usage: self.usage.clone().map(UsageSnapshot::with_matching_windows),
            usage_error: self.usage_error.clone(),
            awaiting_first_request: self.awaiting_first_request(),
            token_expires_at: crate::pool_login::codex::access_token_expiry(&self.auth_json)
                .and_then(displayed_expiry),
            renewal: None,
            next_refresh_at: None,
            outdated_sub2api_version: None,
            provider_kind: None,
            tags: PlanTags::default(),
            refresh: None,
            display: None,
            is_current: current_account_id
                .map(|id| id == self.account_id)
                .unwrap_or(false),
        }
    }
}

impl AccountsStore {
    pub(crate) fn account_summaries(&self) -> Vec<AccountSummary> {
        let current = self.extra.get("currentAccountId").and_then(Value::as_str);
        self.accounts
            .iter()
            .map(|a| {
                let mut summary = a.to_summary(None);
                summary.is_current = current == Some(a.id.as_str());
                summary
            })
            .collect()
    }
}

impl AccountSummary {
    pub fn normalized_plan_label(&self) -> String {
        let raw = self
            .usage
            .as_ref()
            .and_then(|u| u.plan_type.as_ref())
            .filter(|s| !s.trim().is_empty())
            .or(self.plan_type.as_ref())
            .map(|s| s.trim().to_uppercase())
            .unwrap_or_default();
        if ["PRO", "PLUS", "FREE", "BUSINESS", "ENTERPRISE"].contains(&raw.as_str()) {
            raw
        } else {
            "TEAM".into()
        }
    }
}
