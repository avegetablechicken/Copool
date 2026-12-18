//! What the command line prints: account lists, names and errors.
use crate::commands::Entry;
use copool_core::{AccountSummary, Pool, ResetKind, SwitchExecution, UsageWindow};
use std::fmt::Write;

/// The app's English strings, which name the errors the core reports by key.
const STRINGS: &str = include_str!("../../../resources/locales/en.lproj/Localizable.strings");

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

pub(crate) fn pool_name(pool: Pool) -> &'static str {
    match pool {
        Pool::Codex => "Codex",
        Pool::Claude => "Claude Code",
        Pool::Antigravity => "Antigravity",
        Pool::Grok => "Grok",
    }
}

/// The tool a pool's logins are for.
pub(crate) fn tool_name(pool: Pool) -> &'static str {
    match pool {
        Pool::Codex => "Codex",
        Pool::Claude => "Claude Code",
        Pool::Antigravity => "agy",
        Pool::Grok => "Grok Build",
    }
}

pub(crate) fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// An account as the user knows it: its label, and its email when the label
/// is something else.
pub(crate) fn name(account: &AccountSummary) -> String {
    match account.email.as_deref().filter(|e| !e.is_empty()) {
        Some(email) if !account.label.is_empty() && account.label != email => {
            format!("{} <{email}>", account.label)
        }
        Some(email) => email.to_owned(),
        None if account.label.is_empty() => account.id.clone(),
        None => account.label.clone(),
    }
}

/// An error as the app shows it: a string key the core reports is looked up
/// in the app's English strings.
pub(crate) fn error(error: &str) -> String {
    let key = error.trim();
    let is_key = key.starts_with("error.")
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    if !is_key {
        return error.to_owned();
    }
    lookup(key).unwrap_or_else(|| error.to_owned())
}

fn lookup(key: &str) -> Option<String> {
    STRINGS.lines().find_map(|line| {
        let rest = line.trim().strip_prefix('"')?.strip_prefix(key)?;
        let value = rest.strip_prefix('"')?.trim_start().strip_prefix('=')?;
        let value = value.trim().strip_suffix(';')?.trim();
        let value = value.strip_prefix('"')?.strip_suffix('"')?;
        Some(value.replace("\\\"", "\"").replace("\\n", "\n"))
    })
}

/// How long until `at`, as "2h 5m" or "3d 4h".
fn until(at: i64, now: i64) -> String {
    let seconds = (at - now).max(0);
    let (days, hours, minutes) = (
        seconds / 86_400,
        seconds % 86_400 / 3_600,
        seconds % 3_600 / 60,
    );
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

fn window(name: &str, window: &UsageWindow, remaining: bool, now: i64) -> String {
    let used = window.used_percent.clamp(0.0, 100.0);
    let mut text = if remaining {
        format!("{name} {:.0}% left", 100.0 - used)
    } else {
        format!("{name} {used:.0}% used")
    };
    if let Some(reset) = window.reset_at.filter(|at| *at > now) {
        let _ = write!(text, ", resets in {}", until(reset, now));
    }
    text
}

/// How long ago `at` was, as "just now", "25s ago", "3m ago", "2h ago" or "1d ago".
fn ago(at: i64, now: i64) -> Option<String> {
    if at <= 0 {
        return None;
    }
    let seconds = (now - at).max(0);
    Some(if seconds < 10 {
        "just now".into()
    } else if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3_600)
    } else {
        format!("{}d ago", seconds / 86_400)
    })
}

/// A card's usage windows, matching the GUI card: 5h and week (week alone for
/// Grok), 30-day month for Codex/Grok when reported, Claude's weekly Fable
/// window, and Antigravity's third-party Claude windows.
pub(crate) fn usage(
    pool: Pool,
    account: &AccountSummary,
    remaining: bool,
    now: i64,
) -> Option<String> {
    let snapshot = account.usage.as_ref()?;
    let mut windows = Vec::new();
    if pool != Pool::Grok {
        if let Some(w) = &snapshot.five_hour {
            windows.push(window("5h", w, remaining, now));
        }
    }
    if let Some(w) = &snapshot.one_week {
        windows.push(window("week", w, remaining, now));
    }
    if matches!(pool, Pool::Codex | Pool::Grok) {
        if let Some(w) = &snapshot.one_month {
            windows.push(window("month", w, remaining, now));
        }
    }
    if pool == Pool::Claude {
        if let Some(w) = &snapshot.fable_one_week {
            windows.push(window("Fable", w, remaining, now));
        }
    }
    if pool == Pool::Antigravity {
        let third_party: Vec<String> = [
            ("5h", &snapshot.third_party_five_hour),
            ("week", &snapshot.third_party_one_week),
        ]
        .into_iter()
        .filter_map(|(name, w)| w.as_ref().map(|w| window(name, w, remaining, now)))
        .collect();
        if !third_party.is_empty() {
            windows.push(format!("Claude: {}", third_party.join(" · ")));
        }
    }
    (!windows.is_empty()).then(|| windows.join(" · "))
}

/// A card's usage windows with how recently they were fetched.
fn usage_with_updated(
    pool: Pool,
    account: &AccountSummary,
    remaining: bool,
    now: i64,
) -> Option<String> {
    let mut text = usage(pool, account, remaining, now)?;
    if let Some(when) = account.usage.as_ref().and_then(|u| ago(u.fetched_at, now)) {
        let _ = write!(text, " (updated {when})");
    }
    Some(text)
}

/// A numeric credit balance in whole credits, matching the GUI's `wholeCredits`.
fn whole_credits(raw: &str) -> String {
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

/// Credits and remaining reset inventory, matching the GUI card footer.
fn extras(pool: Pool, account: &AccountSummary, remaining: bool, now: i64) -> Option<String> {
    let snapshot = account.usage.as_ref()?;
    let mut parts = Vec::new();
    if let Some(credits) = &snapshot.credits {
        if pool == Pool::Claude {
            if let Some(used_dollars) = credits.used_dollars.filter(|v| v.is_finite()) {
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
                    .filter(|s| !s.is_empty());
                match (remaining, balance) {
                    (true, Some(balance)) => parts.push(format!("credits: {balance} left")),
                    _ => parts.push(format!("credits: {spent} used")),
                }
            }
        } else if credits.unlimited {
            parts.push("credits: unlimited".into());
        } else if let Some(balance) = credits
            .balance
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("credits: {}", whole_credits(balance)));
        }
    }
    if matches!(pool, Pool::Codex | Pool::Claude) {
        let active_grants: Vec<_> = snapshot
            .reset_grants
            .iter()
            .filter(|g| g.count > 0 && g.expires_at.is_none_or(|at| at > now))
            .collect();
        let count = if !snapshot.reset_grants.is_empty() {
            Some(active_grants.iter().map(|g| g.count).sum::<i64>())
        } else {
            snapshot.remaining_reset_count.map(|mut count| {
                if count >= 0 && snapshot.resets_last_confirmed_at.is_some() {
                    let expired = snapshot
                        .reset_expiries
                        .iter()
                        .filter(|&&at| at <= now)
                        .count() as i64;
                    count = (count - expired).max(0);
                }
                count
            })
        };
        if let Some(count) = count.filter(|&c| c >= 0) {
            if active_grants.iter().any(|g| g.kind != ResetKind::Full) {
                let mut detail = Vec::new();
                for (kind, label) in [
                    (ResetKind::Full, "full"),
                    (ResetKind::Fable, "fable"),
                    (ResetKind::Partial, "partial"),
                    (ResetKind::Unknown, "other"),
                ] {
                    let sum: i64 = active_grants
                        .iter()
                        .filter(|g| g.kind == kind)
                        .map(|g| g.count)
                        .sum();
                    if sum > 0 {
                        detail.push(format!("{sum} {label}"));
                    }
                }
                parts.push(format!("resets: {count} ({})", detail.join(", ")));
            } else {
                parts.push(format!("resets: {count}"));
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// What keeps a card from showing usage, if anything.
fn problem(pool: Pool, account: &AccountSummary) -> Option<String> {
    if account.awaiting_first_request {
        Some(format!(
            "waiting for a first refresh (`copool accounts {} --refresh`)",
            pool.name()
        ))
    } else if let Some(problem) = &account.usage_error {
        Some(format!("usage: {}", error(problem)))
    } else if !account.available {
        Some("unavailable".into())
    } else {
        account
            .outdated_sub2api_version
            .as_ref()
            .map(|version| format!("weekly usage unavailable (Sub2api {version})"))
    }
}

/// The pool's entries, one block each, the one in use marked with `*`: an
/// account with its plan, id and usage; a provider by its configuration's
/// name and id, with each of its upstream accounts' usage, numbered rather
/// than named, for a switch takes the provider, not one of them.
pub(crate) fn accounts(pool: Pool, entries: &[Entry], remaining: bool, now: i64) -> String {
    let mut out = String::new();
    if entries.is_empty() {
        let _ = writeln!(
            out,
            "No {} accounts yet: `copool login {}` or `copool import {} --current` adds one.",
            pool_name(pool),
            pool.name(),
            pool.name()
        );
        return out;
    }
    for entry in entries {
        let marker = if entry.is_current() { '*' } else { ' ' };
        if let Some(kind) = &entry.provider {
            let _ = writeln!(
                out,
                "{marker} {}  [{}, {}]",
                entry.name,
                kind_label(kind),
                count(entry.cards.len(), "account")
            );
            let _ = writeln!(out, "    id: {}", entry.id);
            for (n, card) in entry.cards.iter().enumerate() {
                let mut line = vec![];
                if let Some(tag) = &card.tags.tag {
                    line.push(tag.label.clone());
                }
                line.extend(usage_with_updated(pool, card, remaining, now));
                line.extend(extras(pool, card, remaining, now));
                line.extend(problem(pool, card));
                if line.is_empty() {
                    line.push("no usage yet".into());
                }
                let _ = writeln!(out, "    #{} {}", n + 1, line.join("  "));
            }
            continue;
        }
        let account = entry.cards[0];
        let mut tags = vec![];
        if let Some(tag) = &account.tags.tag {
            tags.push(tag.label.clone());
        }
        if let Some(workspace) = &account.tags.workspace {
            tags.push(workspace.clone());
        }
        let _ = write!(out, "{marker} {}", name(account));
        if !tags.is_empty() {
            let _ = write!(out, "  [{}]", tags.join(", "));
        }
        out.push('\n');
        let _ = writeln!(out, "    id: {}", account.id);
        if let Some(usage) = usage_with_updated(pool, account, remaining, now) {
            let _ = writeln!(out, "    {usage}");
        }
        if let Some(extras) = extras(pool, account, remaining, now) {
            let _ = writeln!(out, "    {extras}");
        }
        if let Some(problem) = problem(pool, account) {
            let _ = writeln!(out, "    {problem}");
        }
    }
    out
}

/// When the pool's tool takes a switch, as the app's notice tells it; none
/// when it takes it at once.
fn switch_hint(pool: Pool, provider: bool) -> Option<&'static str> {
    match (pool, provider) {
        (Pool::Codex, _) => None,
        (Pool::Claude, _) => Some("restart Claude Code to use it"),
        (Pool::Antigravity, false) => Some("restart Antigravity to use it"),
        (Pool::Antigravity, true) => Some("start agy in a new terminal to use it"),
        (Pool::Grok, false) => Some("Grok Build uses it from its next request"),
        (Pool::Grok, true) => Some("start grok in a new terminal to use it"),
    }
}

/// A third-party agent as the app names it.
fn agent_name(agent: impl serde::Serialize) -> String {
    let id = serde_json::to_value(agent)
        .ok()
        .and_then(|id| id.as_str().map(str::to_owned))
        .unwrap_or_default();
    match id.as_str() {
        "opencode" => "OpenCode".into(),
        "pi" => "Pi".into(),
        _ => id,
    }
}

/// "a", "a and b", "a, b and c".
fn and_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// What a switch did, as the app's notice says it, for an account and a
/// provider alike: what the pool's tool now uses and when it takes it, then
/// what followed. `entry` is the one now current. Lines for standard output,
/// and for standard error.
pub(crate) fn switched(
    pool: Pool,
    entry: Option<&Entry>,
    execution: &SwitchExecution,
) -> (Vec<String>, Vec<String>) {
    let (what, provider) = match entry {
        Some(entry) => match &entry.provider {
            Some(kind) => (
                format!("the provider {} ({})", entry.title(), kind_label(kind)),
                true,
            ),
            None => (format!("the account {}", entry.title()), false),
        },
        None => match &execution.provider {
            Some(name) => (format!("the provider {name}"), true),
            None => ("another account".into(), false),
        },
    };
    let hint = switch_hint(pool, provider)
        .map(|hint| format!("; {hint}"))
        .unwrap_or_default();
    let mut out = vec![format!(
        "Switched the {} pool to {what}{hint}.",
        pool_name(pool)
    )];
    let mut err = vec![];
    for setting in &execution.login_overrides {
        err.push(format!(
            "Note: Claude Code's setting {setting} overrides the account's login."
        ));
    }
    let mut synced = vec![];
    for outcome in &execution.agent_sync {
        match &outcome.error {
            None => synced.push(agent_name(outcome.agent)),
            Some(problem) => err.push(format!(
                "Could not sync the login to {}: {}",
                agent_name(outcome.agent),
                error(problem)
            )),
        }
    }
    if !synced.is_empty() {
        out.push(format!("Synced the login to {}.", and_list(&synced)));
    }
    if !execution.restarted_editors.is_empty() {
        out.push(format!(
            "Restarted {}.",
            and_list(&execution.restarted_editors)
        ));
    }
    if let Some(problem) = &execution.editor_restart_error {
        err.push(format!("Could not restart editors: {}", error(problem)));
    }
    if let Some(problem) = &execution.launch_error {
        err.push(format!("Could not launch Codex: {}", error(problem)));
    }
    (out, err)
}

/// A provider kind as the panel tags its cards.
fn kind_label(kind: &str) -> String {
    match kind {
        "sub2api" => "Sub2api".into(),
        "cliproxyapi" => "CLIProxyAPI".into(),
        other => other.to_owned(),
    }
}

/// How the pool's tool is pointed at its proxy.
pub(crate) fn proxy_hint(pool: Pool, base_url: &str) -> Vec<String> {
    match pool {
        Pool::Codex => vec![format!(
            "OpenAI-compatible clients: base URL {base_url}, the API key above as the bearer token."
        )],
        Pool::Claude => vec![
            "Claude Code:".into(),
            format!("  ANTHROPIC_BASE_URL={base_url} ANTHROPIC_API_KEY=<API key> claude"),
        ],
        Pool::Antigravity => vec![
            "agy:".into(),
            format!(
                "  GOOGLE_GEMINI_BASE_URL={base_url} GEMINI_API_KEY=<API key> agy --settings '{{\"modelProvider\":\"gemini\"}}'"
            ),
        ],
        Pool::Grok => vec![],
    }
}
