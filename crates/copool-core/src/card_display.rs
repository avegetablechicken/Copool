//! Shared card display rules for GUI, widgets, and CLI: which usage windows
//! each pool shows, credit formatting, reset inventory (expiry deduction and
//! grant breakdown), and provider grouping.
use crate::models::{
    AccountSummary, CardCreditSummary, CardDisplaySummary, CardResetInventory, CreditSnapshot,
    ResetGrant, ResetKind, UsageSnapshot, UsageWindow,
};
use crate::Pool;

/// A usage window slot shown on a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    FiveHour,
    OneWeek,
    OneMonth,
    FableOneWeek,
    ThirdPartyFiveHour,
    ThirdPartyOneWeek,
}

/// A usage window to display, paired with its kind.
#[derive(Debug, Clone, Copy)]
pub struct CardWindow<'a> {
    pub kind: WindowKind,
    pub window: &'a UsageWindow,
}

/// Returns the usage windows a card of `pool` displays, in display order:
/// 5h and week (week alone for Grok), 30-day month for Codex/Grok when
/// reported, Claude's weekly Fable window, and Antigravity's third-party
/// Claude windows.
pub fn card_windows(pool: Pool, usage: &UsageSnapshot) -> Vec<CardWindow<'_>> {
    let mut out = Vec::new();
    if pool != Pool::Grok {
        if let Some(window) = &usage.five_hour {
            out.push(CardWindow {
                kind: WindowKind::FiveHour,
                window,
            });
        }
    }
    if let Some(window) = &usage.one_week {
        out.push(CardWindow {
            kind: WindowKind::OneWeek,
            window,
        });
    }
    if matches!(pool, Pool::Codex | Pool::Grok) {
        if let Some(window) = &usage.one_month {
            out.push(CardWindow {
                kind: WindowKind::OneMonth,
                window,
            });
        }
    }
    if pool == Pool::Claude {
        if let Some(window) = &usage.fable_one_week {
            out.push(CardWindow {
                kind: WindowKind::FableOneWeek,
                window,
            });
        }
    }
    if pool == Pool::Antigravity {
        if let Some(window) = &usage.third_party_five_hour {
            out.push(CardWindow {
                kind: WindowKind::ThirdPartyFiveHour,
                window,
            });
        }
        if let Some(window) = &usage.third_party_one_week {
            out.push(CardWindow {
                kind: WindowKind::ThirdPartyOneWeek,
                window,
            });
        }
    }
    out
}

/// Formatted credit display for a card footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreditDisplay {
    Claude {
        spent: String,
        balance: Option<String>,
    },
    Unlimited,
    Balance(String),
}

/// A numeric credit balance in whole credits; positive values too small to
/// round to 1 keep up to 2 decimals or `<0.01`, matching the GUI's `wholeCredits`.
pub fn whole_credits(raw: &str) -> String {
    let Ok(amount) = raw.parse::<f64>() else {
        return raw.to_owned();
    };
    if !amount.is_finite() {
        return raw.to_owned();
    }
    let whole = amount.round();
    if whole != 0.0 || amount <= 0.0 {
        format!("{whole:.0}")
    } else if amount < 0.01 {
        "<0.01".into()
    } else {
        let rounded = (amount * 100.0).round() / 100.0;
        format!("{rounded}")
    }
}

/// Derives the credit display for `pool` from `credits`, matching GUI rules.
pub fn credit_display(pool: Pool, credits: &CreditSnapshot) -> Option<CreditDisplay> {
    if pool == Pool::Claude {
        let used_dollars = credits.used_dollars.filter(|v| v.is_finite())?;
        let spent = credits
            .used
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("${used_dollars:.2}"));
        let balance = credits
            .balance
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Some(CreditDisplay::Claude { spent, balance })
    } else if credits.unlimited {
        Some(CreditDisplay::Unlimited)
    } else {
        let balance = credits
            .balance
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        Some(CreditDisplay::Balance(whole_credits(balance)))
    }
}

/// Active reset inventory for Codex / Claude cards, matching the GUI's
/// `resetInventory`.
#[derive(Debug, Clone)]
pub struct ResetInventory {
    pub count: Option<i64>,
    pub grants: Vec<ResetGrant>,
    pub warning: bool,
    pub fable: bool,
}

/// Computes remaining reset inventory at `now` (Unix seconds), deducting
/// expired grants/vouchers. Returns `None` for pools that do not bank resets.
pub fn reset_inventory(pool: Pool, usage: &UsageSnapshot, now: i64) -> Option<ResetInventory> {
    if !matches!(pool, Pool::Codex | Pool::Claude) {
        return None;
    }
    let grants: Vec<ResetGrant> = usage
        .reset_grants
        .iter()
        .filter(|g| g.count > 0 && g.expires_at.is_none_or(|at| at > now))
        .cloned()
        .collect();
    let has_inventory = !usage.reset_grants.is_empty();
    let mut count = if has_inventory {
        Some(grants.iter().map(|g| g.count).sum())
    } else {
        usage.remaining_reset_count
    };
    if !has_inventory {
        if let Some(c) = count.as_mut() {
            if *c >= 0 && usage.resets_last_confirmed_at.is_some() {
                let expired = usage.reset_expiries.iter().filter(|&&at| at <= now).count() as i64;
                *c = (*c - expired).max(0);
            }
        }
    }
    let count = count.filter(|&c| c >= 0);
    let warning = grants.iter().any(|g| g.kind != ResetKind::Full);
    let fable = grants.iter().any(|g| g.kind == ResetKind::Fable);
    Some(ResetInventory {
        count,
        grants,
        warning,
        fable,
    })
}

/// The provider configuration key a card belongs to (`sub2api:<provider>` for
/// every unofficial provider kind), or `None` for a pool's own account.
pub fn provider_key(account: &AccountSummary) -> Option<&str> {
    account
        .refresh
        .as_ref()?
        .key
        .strip_prefix("sub2api:")
        .filter(|_| account.provider_kind.is_some())
}

/// Ordered usage window keys for a card's own view, matching GUI row layout
/// (including empty placeholder slots when a pool expects them, and replacing
/// an empty weekly slot with a reported monthly window for Codex / Grok).
pub fn own_window_keys(pool: Pool, usage: Option<&UsageSnapshot>) -> Vec<String> {
    let session = pool != Pool::Grok;
    let has = |w: Option<&UsageWindow>| w.is_some_and(|w| w.used_percent.is_finite());
    let has_five = usage.is_some_and(|u| has(u.five_hour.as_ref()));
    let has_week = usage.is_some_and(|u| has(u.one_week.as_ref()));
    let has_month = usage.is_some_and(|u| has(u.one_month.as_ref()));
    let has_fable = usage.is_some_and(|u| has(u.fable_one_week.as_ref()));

    let mut shown: Vec<String> = if session {
        vec!["fiveHour".into(), "oneWeek".into()]
    } else {
        vec!["oneWeek".into()]
    };
    if matches!(pool, Pool::Codex | Pool::Grok) && has_month {
        if !has_week {
            shown = if session && has_five {
                vec!["fiveHour".into(), "oneMonth".into()]
            } else {
                vec!["oneMonth".into()]
            };
        } else {
            shown.push("oneMonth".into());
        }
    }
    if pool == Pool::Claude && has_fable {
        shown.push("fableOneWeek".into());
    }
    shown
}

/// Derives the shared `CardDisplaySummary` attached to each `AccountSummary`
/// by `Application::accounts`, consumed by GUI, widgets, and CLI.
pub fn summary(pool: Pool, account: &AccountSummary, now: i64) -> CardDisplaySummary {
    let usage = account.usage.as_ref();
    let credits = usage
        .and_then(|u| u.credits.as_ref())
        .and_then(|c| credit_display(pool, c))
        .map(|display| match display {
            CreditDisplay::Claude { spent, balance } => {
                CardCreditSummary::Claude { spent, balance }
            }
            CreditDisplay::Unlimited => CardCreditSummary::Unlimited,
            CreditDisplay::Balance(value) => CardCreditSummary::Balance { value },
        });
    let resets = if matches!(pool, Pool::Codex | Pool::Claude) {
        let inv = usage
            .and_then(|u| reset_inventory(pool, u, now))
            .unwrap_or(ResetInventory {
                count: None,
                grants: Vec::new(),
                warning: false,
                fable: false,
            });
        Some(CardResetInventory {
            count: inv.count,
            grants: inv.grants,
            warning: inv.warning,
            fable: inv.fable,
        })
    } else {
        None
    };
    CardDisplaySummary {
        own_windows: own_window_keys(pool, usage),
        credits,
        resets,
        provider_key: provider_key(account).map(str::to_owned),
    }
}

/// The card a switch targets among `cards`: the first available one, else the
/// first card.
pub fn switch_target<'a>(cards: &[&'a AccountSummary]) -> Option<&'a AccountSummary> {
    cards
        .iter()
        .copied()
        .find(|a| a.available)
        .or_else(|| cards.first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_credits_matches_gui_rounding() {
        assert_eq!(whole_credits("12.4"), "12");
        assert_eq!(whole_credits("12.6"), "13");
        assert_eq!(whole_credits("0.005"), "<0.01");
        assert_eq!(whole_credits("0.25"), "0.25");
        assert_eq!(whole_credits("0"), "0");
        assert_eq!(whole_credits("$10.00"), "$10.00");
    }

    #[test]
    fn reset_inventory_filters_expired_and_flags_non_full_grants() {
        let usage: UsageSnapshot = serde_json::from_value(serde_json::json!({
            "fetchedAt": 1000,
            "planType": "max_20x",
            "fiveHour": null,
            "oneWeek": null,
            "resetGrants": [
                { "count": 1, "kind": "full", "expiresAt": 5000 },
                { "count": 2, "kind": "fable", "expiresAt": 6000 },
                { "count": 3, "kind": "full", "expiresAt": 500 }
            ]
        }))
        .unwrap();
        let inv = reset_inventory(Pool::Claude, &usage, 1000).unwrap();
        assert_eq!(inv.count, Some(3));
        assert!(inv.warning);
        assert!(inv.fable);
        assert!(reset_inventory(Pool::Antigravity, &usage, 1000).is_none());
    }

    #[test]
    fn own_window_keys_matches_gui_rules() {
        let win = || UsageWindow {
            used_percent: 25.0,
            window_seconds: 18000,
            reset_at: Some(2000),
            clock_offset_seconds: None,
        };
        let mut claude: UsageSnapshot = serde_json::from_value(serde_json::json!({
            "fetchedAt": 1000,
            "planType": "max_20x",
            "fiveHour": null,
            "oneWeek": null
        }))
        .unwrap();
        claude.fable_one_week = Some(win());
        assert_eq!(
            own_window_keys(Pool::Claude, Some(&claude)),
            vec!["fiveHour", "oneWeek", "fableOneWeek"]
        );

        let mut codex_free: UsageSnapshot = serde_json::from_value(serde_json::json!({
            "fetchedAt": 1000,
            "planType": "free",
            "fiveHour": null,
            "oneWeek": null
        }))
        .unwrap();
        codex_free.one_month = Some(win());
        assert_eq!(
            own_window_keys(Pool::Codex, Some(&codex_free)),
            vec!["oneMonth"]
        );
        assert_eq!(own_window_keys(Pool::Grok, None), vec!["oneWeek"]);
    }
}
