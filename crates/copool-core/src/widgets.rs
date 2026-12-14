//! Portable widget snapshot format. WidgetKit presentation/reload is a host adapter.
use crate::{
    application::AccountOrder,
    models::{AccountSummary, PlanTags, UsageWindow},
    persistence::write_json,
    plan_tags,
    pool::Pool,
    ranking::{in_card_order, remaining_score, sort_for_display},
};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// The tag naming a card's pool.
fn pool_label(pool: Pool) -> &'static str {
    match pool {
        Pool::Codex => "CODEX",
        Pool::Claude => "CLAUDE",
        Pool::Antigravity => "ANTIGRAVITY",
        Pool::Grok => "GROK",
    }
}
/// A widget the app publishes; each has its own WidgetKit kind and snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Widget {
    Codex,
    Claude,
    Antigravity,
    Grok,
    /// Every pool.
    All,
}
impl Widget {
    pub const ALL: [Self; 5] = [
        Self::Codex,
        Self::Claude,
        Self::Antigravity,
        Self::Grok,
        Self::All,
    ];
    pub fn kind(self) -> &'static str {
        match self {
            Self::Codex => "CopoolCodexAccountsWidget",
            Self::Claude => "CopoolClaudeAccountsWidget",
            Self::Antigravity => "CopoolAntigravityAccountsWidget",
            Self::Grok => "CopoolGrokAccountsWidget",
            Self::All => "CopoolAccountsWidget",
        }
    }
    /// The snapshot's name in the data directory and the app group container.
    pub fn filename(self) -> &'static str {
        match self {
            Self::Codex => "codex-accounts-widget-snapshot.json",
            Self::Claude => "claude-accounts-widget-snapshot.json",
            Self::Antigravity => "antigravity-accounts-widget-snapshot.json",
            Self::Grok => "grok-accounts-widget-snapshot.json",
            Self::All => "accounts-widget-snapshot.json",
        }
    }
    /// The pools the widget shows, in their order.
    pub fn pools(self) -> &'static [Pool] {
        match self {
            Self::Codex => &[Pool::Codex],
            Self::Claude => &[Pool::Claude],
            Self::Antigravity => &[Pool::Antigravity],
            Self::Grok => &[Pool::Grok],
            Self::All => &Pool::ALL,
        }
    }
    /// The widget's snapshot from the accounts of its pools, in the order
    /// of their cards; a pool not given has none.
    pub fn build(
        self,
        pools: &[(Pool, &[AccountSummary])],
        order: &AccountOrder,
        mode: &str,
        offset_seconds: Option<i32>,
        now: i64,
    ) -> Snapshot {
        let accounts = |pool: Pool| {
            pools
                .iter()
                .find(|(p, _)| *p == pool)
                .map(|(_, accounts)| *accounts)
                .unwrap_or_default()
        };
        match self {
            Self::All => {
                let pools: Vec<_> = Pool::ALL.iter().map(|&p| (p, accounts(p))).collect();
                build_all(&pools, order, mode, offset_seconds, now)
            }
            single => {
                let pool = single.pools()[0];
                build(
                    pool,
                    accounts(pool),
                    order.of(pool),
                    mode,
                    offset_seconds,
                    now,
                )
            }
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSnapshot {
    pub title: String,
    /// Whether the window has usage; one without shows no data.
    pub available: bool,
    pub progress_fraction: f64,
    pub used_text: String,
    pub remaining_text: String,
    pub reset_text: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardSnapshot {
    pub id: String,
    /// The tag naming the card's pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_label: Option<String>,
    pub plan_label: String,
    /// The plan's tier color, as the app's plan tag (`plan_tags`).
    #[serde(default)]
    pub plan_accent: String,
    pub workspace_label: Option<String>,
    pub account_label: String,
    pub five_hour: WindowSnapshot,
    pub one_week: WindowSnapshot,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub generated_at: i64,
    pub usage_progress_display_mode: String,
    pub current_card: Option<CardSnapshot>,
    pub secondary_card: Option<CardSnapshot>,
    pub rows: Vec<CardSnapshot>,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            generated_at: 0,
            usage_progress_display_mode: "used".into(),
            current_card: None,
            secondary_card: None,
            rows: vec![],
        }
    }
}
fn normalized_mode(mode: &str) -> &str {
    if mode == "remaining" {
        "remaining"
    } else {
        "used"
    }
}
/// The offset a reset is rendered in: the caller's when the host resolved one,
/// otherwise the local one in effect at the reset instant, so the zone of a
/// reset still ahead cannot be taken from the offset at build time.
fn zone_offset(offset: Option<i32>, date: DateTime<chrono::Utc>) -> FixedOffset {
    let seconds = offset.unwrap_or_else(|| {
        date.with_timezone(&chrono::Local)
            .offset()
            .local_minus_utc()
    });
    FixedOffset::east_opt(seconds).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap())
}
/// As the app's usage rows: a window without usage (e.g. no five-hour limit)
/// shows no data, neither used nor remaining, and no reset.
fn window(title: &str, window: Option<&UsageWindow>, offset: Option<i32>) -> WindowSnapshot {
    let Some(window) = window.filter(|w| w.used_percent.is_finite()) else {
        return WindowSnapshot {
            title: title.into(),
            available: false,
            progress_fraction: 0.,
            used_text: "--".into(),
            remaining_text: "--".into(),
            reset_text: "--".into(),
        };
    };
    let used = window.used_percent.clamp(0., 100.);
    let reset = window
        .reset_at
        .and_then(|stamp| DateTime::from_timestamp(stamp, 0))
        .map(|date| {
            date.with_timezone(&zone_offset(offset, date))
                .format("%y/%-m/%-d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "--".into());
    let used_display = used.floor();
    WindowSnapshot {
        title: title.into(),
        available: true,
        progress_fraction: used / 100.,
        used_text: format!("{}%", used_display),
        remaining_text: format!("{}%", 100. - used_display),
        reset_text: reset,
    }
}
fn card(pool: Pool, account: &AccountSummary, offset: Option<i32>, now: i64) -> CardSnapshot {
    let name = match pool {
        Pool::Codex => account.email.as_deref().unwrap_or(&account.account_id),
        _ => account.email.as_deref().unwrap_or(&account.label),
    };
    // The app's plan and workspace tags; a card without a plan tag has an
    // empty label, which the widget draws no tag for.
    let PlanTags { tag, workspace } = plan_tags::of(pool, account, now);
    let (plan_label, plan_accent) = tag.map_or((String::new(), "teal"), |t| (t.label, t.accent));
    let label = name.trim().split('@').next().unwrap_or_default().to_owned();
    let (long_title, long_window) = match (
        account.usage.as_ref().and_then(|u| u.one_week.as_ref()),
        account.usage.as_ref().and_then(|u| u.one_month.as_ref()),
    ) {
        // Codex Free, and a Grok allowance lasting a month.
        (None, Some(month)) if matches!(pool, Pool::Codex | Pool::Grok) => ("1m", Some(month)),
        (week, _) => ("1w", week),
    };
    CardSnapshot {
        id: account.id.clone(),
        pool_label: Some(pool_label(pool).into()),
        plan_label,
        plan_accent: plan_accent.into(),
        workspace_label: workspace,
        account_label: label,
        five_hour: window(
            "5h",
            account.usage.as_ref().and_then(|u| u.five_hour.as_ref()),
            offset,
        ),
        one_week: window(long_title, long_window, offset),
    }
}
/// The first card is the current one, the next the secondary; the large
/// widget lists up to four after the current.
fn snapshot(cards: Vec<CardSnapshot>, mode: &str, now: i64) -> Snapshot {
    let mut cards = cards.into_iter();
    let Some(current) = cards.next() else {
        return Snapshot::default();
    };
    let rows: Vec<_> = cards.take(4).collect();
    Snapshot {
        generated_at: now,
        usage_progress_display_mode: normalized_mode(mode).into(),
        current_card: Some(current),
        secondary_card: rows.first().cloned(),
        rows,
    }
}
/// A pool's cards in the account page's order: ranked as the pool lists
/// them, then as they were dragged into (`order`, the pool's saved keys).
fn in_page_order(pool: Pool, accounts: &[AccountSummary], order: &[String]) -> Vec<AccountSummary> {
    let mut accounts = accounts.to_vec();
    sort_for_display(pool, &mut accounts);
    in_card_order(accounts, order)
}
pub fn build(
    pool: Pool,
    accounts: &[AccountSummary],
    order: &[String],
    mode: &str,
    offset_seconds: Option<i32>,
    now: i64,
) -> Snapshot {
    let cards = in_page_order(pool, accounts, order)
        .iter()
        .map(|a| card(pool, a, offset_seconds, now))
        .collect();
    snapshot(cards, mode, now)
}
/// Every pool: each pool's first card in its page's order (its current
/// account) leads, in the pools' order, then the other cards by remaining
/// quota, which has no order across pools to follow; cards with the same
/// keep their pool's and page's order.
pub fn build_all(
    pools: &[(Pool, &[AccountSummary])],
    order: &AccountOrder,
    mode: &str,
    offset_seconds: Option<i32>,
    now: i64,
) -> Snapshot {
    let mut leading = vec![];
    let mut others = vec![];
    for &(pool, accounts) in pools {
        let mut accounts = in_page_order(pool, accounts, order.of(pool))
            .into_iter()
            .map(|a| (pool, a));
        leading.extend(accounts.next());
        others.extend(accounts);
    }
    // Entry plans of every pool count alike (`Pool::plan_weight`).
    others.sort_by(|(p, a), (q, b)| remaining_score(*q, b).total_cmp(&remaining_score(*p, a)));
    let cards = leading
        .into_iter()
        .chain(others)
        .map(|(pool, a)| card(pool, &a, offset_seconds, now))
        .collect();
    snapshot(cards, mode, now)
}
pub fn load(path: &Path) -> Snapshot {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}
pub fn save(path: &Path, snapshot: &Snapshot) -> Result<(), String> {
    write_json(path, snapshot)
}
pub fn load_display_mode(path: &Path) -> String {
    let value = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<String>(&bytes).ok())
        .unwrap_or_default();
    normalized_mode(&value).into()
}
pub fn save_display_mode(path: &Path, mode: &str) -> Result<(), String> {
    write_json(path, &normalized_mode(mode))
}
pub fn write(
    widget: Widget,
    path: &Path,
    snapshot: &Snapshot,
    reload: impl FnOnce(&str),
) -> Result<(), String> {
    save(path, snapshot)?;
    reload(widget.kind());
    Ok(())
}
