//! Persistent, per-account greetings. Timers belong to the service, not the webview.
use crate::{persistence::write_json, provider_registry::Kind, AccountSummary, Application, Pool};
use chrono::{DateTime, Local, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

type Result<T> = std::result::Result<T, String>;
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GreetingSchedule {
    pub auto: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_end: Option<String>,
    pub times: Vec<String>,
    pub last_error: Option<String>,
    /// The IANA zone its times and range are wall-clock times of: the
    /// system's when they were set. Without one, the system's now.
    #[serde(skip_serializing_if = "Option::is_none")]
    time_zone: Option<String>,
    last_auto: Option<i64>,
    retry_after: i64,
    last_times: BTreeMap<String, String>,
}
type Schedules = BTreeMap<String, GreetingSchedule>;
fn key(pool: Pool, id: &str) -> String {
    format!("{}:{id}", pool.name())
}
fn parse_hhmm(time: &str, allow_24: bool) -> Result<u16> {
    if allow_24 && time == "24:00" {
        return Ok(1440);
    }
    let b = time.as_bytes();
    if b.len() != 5
        || b[2] != b':'
        || ![b[0], b[1], b[3], b[4]].iter().all(u8::is_ascii_digit)
        || &time[..2] > "23"
        || &time[3..] > "59"
    {
        return Err("Invalid greeting time; use HH:MM".into());
    }
    let hours = ((b[0] - b'0') * 10 + (b[1] - b'0')) as u16;
    let minutes = ((b[3] - b'0') * 10 + (b[4] - b'0')) as u16;
    Ok(hours * 60 + minutes)
}
fn format_hhmm(minutes: u16) -> String {
    let m = minutes % 1440;
    format!("{:02}:{:02}", m / 60, m % 60)
}
/// The system's IANA time zone, when it names one.
fn system_zone() -> Option<String> {
    iana_time_zone::get_timezone()
        .ok()
        .filter(|zone| zone.parse::<Tz>().is_ok())
}
/// The date and HH:MM of a moment on a zone's wall clock.
fn wall<Z: TimeZone>(at: DateTime<Z>) -> (String, String)
where
    Z::Offset: std::fmt::Display,
{
    (
        at.format("%Y-%m-%d").to_string(),
        at.format("%H:%M").to_string(),
    )
}
/// A zone's HH:MM today (24:00 its next midnight) on `to`'s wall clock; in
/// a gap the clocks skipped, the moment they skipped to.
fn convert_hhmm<Z: TimeZone>(time: &str, from: Tz, to: &Z, now: DateTime<Utc>) -> Option<String>
where
    Z::Offset: std::fmt::Display,
{
    let minutes = i64::from(parse_hhmm(time, true).ok()?);
    let midnight = now.with_timezone(&from).date_naive().and_hms_opt(0, 0, 0)?;
    let naive = midnight + chrono::Duration::minutes(minutes);
    let at = from.from_local_datetime(&naive).earliest().or_else(|| {
        from.from_local_datetime(&(naive + chrono::Duration::hours(1)))
            .earliest()
    })?;
    Some(wall(at.with_timezone(to)).1)
}
fn normalize_times(times: &mut Vec<String>) -> Result<()> {
    if times.len() > 48 {
        return Err("At most 48 greeting times are allowed".into());
    }
    for time in times.iter() {
        parse_hhmm(time, false)?;
    }
    times.sort();
    times.dedup();
    Ok(())
}
fn normalize_auto_range(
    start: Option<String>,
    end: Option<String>,
) -> Result<(Option<String>, Option<String>)> {
    match (start, end) {
        (None, None) => Ok((None, None)),
        (Some(start), Some(end)) => {
            let sm = parse_hhmm(&start, true)? % 1440;
            let em = parse_hhmm(&end, true)? % 1440;
            if sm == em {
                Ok((None, None))
            } else {
                Ok((Some(format_hhmm(sm)), Some(format_hhmm(em))))
            }
        }
        _ => Err("Invalid auto greeting range; provide both start and end".into()),
    }
}
/// A card that may say hi: any Claude, Antigravity or Codex card, except a
/// Codex Sub2api provider's; never a deleted one.
fn eligible(account: &AccountSummary, pool: Pool) -> bool {
    !account.awaiting_first_request
        && account.display_status != "deleted"
        && match pool {
            Pool::Claude | Pool::Antigravity => true,
            // Grok has no window to start.
            Pool::Grok => false,
            // Sub2api's test starts no Codex window; a CLIProxyAPI
            // credential's hi does, as the pool's own accounts' does.
            Pool::Codex => account.provider_kind.as_deref() != Some(Kind::Sub2api.name()),
        }
}
impl GreetingSchedule {
    /// The zone its times are of; none for the system's.
    fn zone(&self) -> Option<Tz> {
        self.time_zone.as_deref()?.parse().ok()
    }
    /// The date and HH:MM of `now` on the wall clock its times are of.
    fn clock(&self, now: DateTime<Utc>) -> (String, String) {
        match self.zone() {
            Some(zone) => wall(now.with_timezone(&zone)),
            None => wall(now.with_timezone(&Local)),
        }
    }
    /// The schedule as the system's clock reads it: its times and range moved
    /// to the system's zone, should it no longer be the one they were set in.
    fn on_system_clock(mut self, now: DateTime<Utc>) -> Self {
        let Some(zone) = self.zone() else {
            return self;
        };
        if system_zone().as_deref() == Some(zone.name()) {
            return self;
        }
        let convert = |time: &str| convert_hhmm(time, zone, &Local, now);
        self.times = self.times.iter().filter_map(|t| convert(t)).collect();
        self.times.sort();
        self.times.dedup();
        if let (Some(start), Some(end)) = (&self.auto_start, &self.auto_end) {
            (self.auto_start, self.auto_end) = match (convert(start), convert(end)) {
                (Some(start), Some(end)) if start != end => (Some(start), Some(end)),
                _ => (None, None),
            };
        }
        self.time_zone = None;
        self
    }
    fn due(
        &self,
        pool: Pool,
        account: &AccountSummary,
        now: i64,
        day: &str,
        time: &str,
    ) -> (Option<i64>, bool) {
        let Some(usage) = &account.usage else {
            return (None, false);
        };
        // The earliest of the card's start-on-use windows whose quota is not
        // full and that is idle now. An Antigravity or Codex window without a
        // reset reports none until a hi starts it, never the reset it last
        // had: it is idle as of the usage read that showed it so. A hi
        // already said since that read waits for a newer one, so the same
        // reading is not greeted over and over while refreshes fail. An
        // Antigravity pool reporting no five-hour window has none a hi could
        // start (`hello_targets` leaves it out), nor has a Codex card
        // reporting no window it starts, so neither is ever idle.
        let antigravity = pool == Pool::Antigravity;
        let idle = if matches!(pool, Pool::Antigravity | Pool::Codex) {
            usage.fetched_at
        } else {
            0
        };
        let Some(reset) = greeting_pools(pool, usage, now)
            .into_iter()
            .filter(|(window, exhausted)| !exhausted && (window.is_some() || !antigravity))
            .filter_map(|(window, _)| {
                let offset = window.and_then(|w| w.clock_offset_seconds).unwrap_or(0);
                let reset = window.and_then(|w| w.reset_at).unwrap_or(idle);
                (reset <= now.saturating_add(offset)).then_some(reset)
            })
            .min()
        else {
            return (None, false);
        };
        let auto = (self.auto
            && self.in_auto_range(time)
            && self.last_auto.is_none_or(|last| reset > last)
            && now >= self.retry_after)
            .then_some(reset);
        // Keep saved daily times dormant while the editor hides them
        // (card-view.js's hasSessionWindow). Auto can still start longer windows.
        let has_session =
            usage.five_hour.is_some() || (antigravity && usage.third_party_five_hour.is_some());
        (auto, has_session && self.timed_pending(day, time))
    }
    /// Whether `time` (HH:MM on its clock) falls within the configured
    /// auto-greet range.
    /// An unset range, or one where start equals end, allows auto greetings all day.
    /// When start is after end, the range wraps across midnight.
    fn in_auto_range(&self, time: &str) -> bool {
        let (Some(start), Some(end)) = (self.auto_start.as_deref(), self.auto_end.as_deref())
        else {
            return true;
        };
        let (Ok(start), Ok(end), Ok(now)) = (
            parse_hhmm(start, true),
            parse_hhmm(end, true),
            parse_hhmm(time, false),
        ) else {
            return true;
        };
        let (start, end) = (start % 1440, end % 1440);
        if start == end {
            true
        } else if start < end {
            now >= start && now < end
        } else {
            now >= start || now < end
        }
    }
    /// One of its daily times is now and has yet to be said today.
    fn timed_pending(&self, day: &str, time: &str) -> bool {
        self.times
            .iter()
            .any(|t| t == time && self.last_times.get(t).is_none_or(|d| d != day))
    }
}
/// Whether a usage window is full and has not reached its reset yet.
pub(crate) fn window_exhausted(window: &crate::models::UsageWindow, now: i64) -> bool {
    if window.used_percent < 100.0 {
        return false;
    }
    let offset = window.clock_offset_seconds.unwrap_or(0);
    window
        .reset_at
        .is_none_or(|reset| reset > now.saturating_add(offset))
}
/// Each window a greeting can start on this card, paired with whether the
/// pool's quota is already full and has not reset yet.
/// For Codex, any window (five-hour, weekly, or monthly) starts on first use,
/// and counts when known to be unstarted (`0%` with no reset) or showing a
/// reset. One used without a reset tells nothing, and a card reporting no
/// such window has none.
fn greeting_pools<'a>(
    pool: Pool,
    usage: &'a crate::models::UsageSnapshot,
    now: i64,
) -> Vec<(Option<&'a crate::models::UsageWindow>, bool)> {
    if pool == Pool::Codex {
        let exhausted = [&usage.five_hour, &usage.one_week, &usage.one_month]
            .into_iter()
            .flatten()
            .any(|w| window_exhausted(w, now));
        return codex_windows(usage).map(|w| (Some(w), exhausted)).collect();
    }
    let primary_exhausted = usage
        .one_week
        .as_ref()
        .is_some_and(|w| window_exhausted(w, now))
        || usage
            .one_month
            .as_ref()
            .is_some_and(|w| window_exhausted(w, now));
    let mut pools = vec![(usage.five_hour.as_ref(), primary_exhausted)];
    if let Some(five) = usage.third_party_five_hour.as_ref() {
        let exhausted = usage
            .third_party_one_week
            .as_ref()
            .is_some_and(|w| window_exhausted(w, now));
        pools.push((Some(five), exhausted));
    }
    pools
}
/// The Codex windows a hi starts (see `greeting_pools`).
fn codex_windows(
    usage: &crate::models::UsageSnapshot,
) -> impl Iterator<Item = &crate::models::UsageWindow> {
    [&usage.five_hour, &usage.one_week, &usage.one_month]
        .into_iter()
        .flatten()
        .filter(|w| w.reset_at.is_some() || w.used_percent == 0.0)
}
/// Whether every start-on-use window of the card shows a reset to come: the hi
/// started them.
fn windows_started(pool: Pool, account: &AccountSummary, now: i64) -> bool {
    let active = |w: Option<&crate::models::UsageWindow>| {
        w.is_some_and(|w| {
            let offset = w.clock_offset_seconds.unwrap_or(0);
            w.reset_at.is_some_and(|r| r > now.saturating_add(offset))
        })
    };
    account.usage.as_ref().is_some_and(|u| match pool {
        // A card reporting no window a hi starts shows none started.
        Pool::Codex => {
            let mut windows = codex_windows(u).peekable();
            windows.peek().is_some() && windows.all(|w| active(Some(w)))
        }
        _ => std::iter::once(u.five_hour.as_ref())
            .chain(u.third_party_five_hour.as_ref().map(Some))
            .all(active),
    })
}
/// Whether the card's usage shows started what a hi with `third_party`
/// starts, as the panel's `helloState` tells after a hi: with it, as the
/// card's model switch chose, its third-party pool's five-hour window, or
/// without, its own alone; otherwise every window a hi starts
/// (`windows_started`).
pub fn hello_started(
    pool: Pool,
    account: &AccountSummary,
    third_party: Option<bool>,
    now: i64,
) -> bool {
    let active = |w: Option<&crate::models::UsageWindow>| {
        w.is_some_and(|w| {
            let offset = w.clock_offset_seconds.unwrap_or(0);
            w.reset_at.is_some_and(|r| r > now.saturating_add(offset))
        })
    };
    match (third_party, account.usage.as_ref()) {
        (_, None) => false,
        (Some(true), Some(usage)) => active(usage.third_party_five_hour.as_ref()),
        (Some(false), Some(usage)) => active(usage.five_hour.as_ref()),
        (None, Some(_)) => windows_started(pool, account, now),
    }
}
/// How often a pool's cards are read for automatic greetings. Reading them
/// may read Claude Code's login and configuration, so not every second.
const AUTO_CHECK: std::time::Duration = std::time::Duration::from_secs(15);
/// What a pool's schedules may have due now, each on its own clock: a daily
/// time, and whether any greets automatically.
fn pending(schedules: &Schedules, pool: Pool, now: DateTime<Utc>) -> (bool, bool) {
    let prefix = key(pool, "");
    let mut ours = schedules
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .map(|(_, schedule)| (schedule, schedule.clock(now)));
    let timed = ours
        .clone()
        .any(|(s, (day, time))| s.timed_pending(&day, &time));
    (
        timed,
        ours.any(|(s, (_, time))| s.auto && s.in_auto_range(&time)),
    )
}
pub(crate) struct GreetingGuard<'a> {
    app: &'a Application,
    key: String,
}
impl Drop for GreetingGuard<'_> {
    fn drop(&mut self) {
        self.app
            .greetings_inflight
            .lock()
            .unwrap()
            .remove(&self.key);
    }
}
/// Seconds after a greeting's reply at which its usage is refreshed until the
/// windows show started, matching the panel (`SAY_HI_LOOKS`, plus at once).
pub const GREETING_LOOKS: [u64; 5] = [0, 10, 30, 90, 180];

/// Result of waiting for a greeting's usage windows to appear.
#[derive(Debug, Clone)]
pub enum GreetingWait {
    Started(Box<AccountSummary>),
    NotStarted,
    Cancelled,
}

impl Application {
    /// Interactive greeting shared by GUI and CLI: authorizes the pool,
    /// releases a newly imported account, sends the greeting, and (when `wait`
    /// is true) waits for the started usage windows via [`Self::wait_for_greeting`].
    #[allow(clippy::too_many_arguments)]
    pub async fn greet_card(
        &self,
        pool: Pool,
        id: &str,
        third_party: Option<bool>,
        wait: bool,
        on_sent: impl FnOnce(),
        on_waiting: impl FnOnce(),
        on_refresh_error: impl FnMut(String),
        cancel: Option<&mut tokio::sync::watch::Receiver<bool>>,
    ) -> Result<GreetingWait> {
        let _ = self.authorize(pool).await;
        self.release_new_accounts(pool, Some(id)).await?;
        self.say_hi_to(pool, id, third_party).await?;
        on_sent();
        if !wait {
            return Ok(GreetingWait::NotStarted);
        }
        if let Some(card) = self
            .accounts(pool)
            .await?
            .into_iter()
            .find(|a| a.id == id)
            .filter(|card| hello_started(pool, card, third_party, Utc::now().timestamp()))
        {
            return Ok(GreetingWait::Started(Box::new(card)));
        }
        on_waiting();
        self.wait_for_greeting(pool, id, third_party, false, on_refresh_error, cancel)
            .await
    }

    /// Waits for a card's usage to reflect a greeting's started windows,
    /// marking `hi:received:<id>` so an open panel shows the waiting state,
    /// checking every second for concurrent refreshes, and refreshing at
    /// [`GREETING_LOOKS`]. `background` uses `refresh_usage` (no Keychain
    /// prompts); interactive callers use `refresh_now`.
    pub async fn wait_for_greeting(
        &self,
        pool: Pool,
        id: &str,
        third_party: Option<bool>,
        background: bool,
        mut on_refresh_error: impl FnMut(String),
        mut cancel: Option<&mut tokio::sync::watch::Receiver<bool>>,
    ) -> Result<GreetingWait> {
        let _hi_waiting = self.begin_hi_received(id);
        let replied = tokio::time::Instant::now();
        async fn wait_cancelled(cancel: &mut Option<&mut tokio::sync::watch::Receiver<bool>>) {
            match cancel {
                Some(rx) => {
                    while !*rx.borrow_and_update() {
                        if rx.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                }
                None => std::future::pending::<()>().await,
            }
        }
        let check_started = || async {
            let accounts = self.accounts(pool).await?;
            let now = Utc::now().timestamp();
            let Some(card) = accounts.into_iter().find(|a| a.id == id) else {
                return Err("Account not found".to_owned());
            };
            if hello_started(pool, &card, third_party, now) {
                Ok(Some(card))
            } else {
                Ok(None)
            }
        };
        // A greeting whose reply already reported the started window (e.g.
        // Claude's `/v1/messages` rate-limit headers) needs no usage poll.
        if let Some(card) = check_started().await? {
            return Ok(GreetingWait::Started(Box::new(card)));
        }
        for at in GREETING_LOOKS {
            let due = replied + std::time::Duration::from_secs(at);
            while tokio::time::Instant::now() < due {
                if let Some(card) = check_started().await? {
                    return Ok(GreetingWait::Started(Box::new(card)));
                }
                let step =
                    (tokio::time::Instant::now() + std::time::Duration::from_secs(1)).min(due);
                tokio::select! {
                    _ = tokio::time::sleep_until(step) => {}
                    _ = wait_cancelled(&mut cancel) => return Ok(GreetingWait::Cancelled),
                }
            }
            let refreshed = tokio::select! {
                refreshed = async {
                    if background {
                        self.refresh_usage(pool, id).await
                    } else {
                        self.refresh_now(pool, Some(id)).await
                    }
                } => refreshed,
                _ = wait_cancelled(&mut cancel) => return Ok(GreetingWait::Cancelled),
            };
            if let Err(error) = refreshed {
                on_refresh_error(error);
            }
            if let Some(card) = check_started().await? {
                return Ok(GreetingWait::Started(Box::new(card)));
            }
        }
        Ok(GreetingWait::NotStarted)
    }
    pub(crate) fn begin_greeting(&self, pool: Pool, id: &str) -> Result<GreetingGuard<'_>> {
        let key = key(pool, id);
        if !self.greetings_inflight.lock().unwrap().insert(key.clone()) {
            return Err("A greeting is already in progress for this account".into());
        }
        Ok(GreetingGuard { app: self, key })
    }
    fn load_greetings(&self) -> Result<Schedules> {
        match std::fs::read(self.paths.data_dir.join("greetings.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
            Err(e) => Err(e.to_string()),
        }
    }
    fn save_greetings(&self, schedules: &Schedules) -> Result<()> {
        write_json(&self.paths.data_dir.join("greetings.json"), schedules)
    }
    pub async fn greeting_schedule(&self, pool: Pool, id: &str) -> Result<GreetingSchedule> {
        let _lock = self.operations.lock().await;
        Ok(self
            .load_greetings()?
            .remove(&key(pool, id))
            .unwrap_or_default()
            .on_system_clock(Utc::now()))
    }
    pub async fn set_greeting_schedule(
        &self,
        pool: Pool,
        id: &str,
        auto: bool,
        mut times: Vec<String>,
        auto_start: Option<String>,
        auto_end: Option<String>,
    ) -> Result<()> {
        normalize_times(&mut times)?;
        let (auto_start, auto_end) = normalize_auto_range(auto_start, auto_end)?;
        let accounts = self.accounts(pool).await?;
        if !accounts.iter().any(|a| a.id == id && eligible(a, pool)) {
            return Err("Account is not eligible for scheduled greetings; refresh it first".into());
        }
        let _lock = self.operations.lock().await;
        let mut all = self.load_greetings()?;
        let schedule = all.entry(key(pool, id)).or_default();
        schedule.auto = auto;
        schedule.auto_start = auto_start;
        schedule.auto_end = auto_end;
        // Times set on the system's clock, of the zone it is in.
        schedule.times = times;
        schedule.time_zone = system_zone();
        self.save_greetings(&all)
    }
    pub(crate) async fn background_greetings(self: Arc<Self>) {
        let mut tasks = tokio::task::JoinSet::new();
        let mut running = std::collections::BTreeSet::new();
        let mut auto_checked: [Option<std::time::Instant>; Pool::ALL.len()] = Default::default();
        let mut timed_minute: [Option<String>; Pool::ALL.len()] = Default::default();
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    if let Ok(key) = result { running.remove(&key); }
                }
                _ = interval.tick() => {
                    let enabled = {
                        let _lock = self.operations.lock().await;
                        self.load_greetings().unwrap_or_default()
                    };
                    for pool in Pool::ALL {
                        // Cards are read as soon as a daily time arrives, and
                        // otherwise every `AUTO_CHECK` while auto or a skipped
                        // daily time is pending.
                        let clock = Utc::now();
                        let minute = clock.format("%H:%M").to_string();
                        let (timed, auto) = pending(&enabled, pool, clock);
                        let checked = &mut auto_checked[pool as usize];
                        let fresh_timed = timed && timed_minute[pool as usize].as_deref() != Some(minute.as_str());
                        let periodic = (auto || timed) && checked.is_none_or(|at| at.elapsed() >= AUTO_CHECK);
                        if !fresh_timed && !periodic { continue; }
                        if fresh_timed { timed_minute[pool as usize] = Some(minute); }
                        *checked = Some(std::time::Instant::now());
                        let accounts = self.accounts(pool).await;
                        let Ok(accounts) = accounts else { continue };
                        let now = Utc::now();
                        let _lock = self.operations.lock().await;
                        let Ok(mut all) = self.load_greetings() else { continue };
                        for account in accounts.iter().filter(|a| eligible(a, pool)) {
                            let key = key(pool, &account.id);
                            if running.contains(&key) { continue; }
                            let Some(schedule) = all.get_mut(&key) else { continue };
                            let (day, time) = schedule.clock(now);
                            let (auto, timed) = schedule.due(pool, account, now.timestamp(), &day, &time);
                            if auto.is_none() && !timed { continue; }
                            // Persist the claim before sending: restarts cannot replay a daily time.
                            schedule.retry_after = now.timestamp() + 300;
                            if timed { schedule.last_times.insert(time.clone(), day.clone()); }
                            if self.save_greetings(&all).is_err() { continue; }
                            running.insert(key.clone());
                            let app = self.clone();
                            let id = account.id.clone();
                            tasks.spawn(async move {
                                // The deadline stops waiting for the greeting, never the
                                // greeting itself: one cancelled after its token was renewed
                                // could lose the renewal.
                                let greeting = tokio::spawn({
                                    let (app, id) = (app.clone(), id.clone());
                                    async move { app.say_hi(pool, &id).await }
                                });
                                let result = match tokio::time::timeout(std::time::Duration::from_secs(120), greeting).await {
                                    Ok(Ok(result)) => result,
                                    Ok(Err(error)) => Err(error.to_string()),
                                    Err(_) => Err("Scheduled greeting timed out".into()),
                                };
                                {
                                    let _lock = app.operations.lock().await;
                                    if let Ok(mut all) = app.load_greetings() {
                                        if let Some(schedule) = all.get_mut(&key) {
                                            schedule.last_error = result.clone().err();
                                            if result.is_ok() && auto.is_some() { schedule.last_auto = auto; }
                                            let _ = app.save_greetings(&all);
                                        }
                                    }
                                }
                                // Usage can lag a greeting by minutes. Refresh without sending another hi.
                                if result.is_ok() {
                                    tokio::spawn(async move {
                                        let _ = app
                                            .wait_for_greeting(
                                                pool,
                                                &id,
                                                None,
                                                true,
                                                |_| {},
                                                None,
                                            )
                                            .await;
                                    });
                                }
                                key
                            });
                        }
                    }
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn time_validation_and_deduplication() {
        let mut times = vec!["23:59".into(), "08:00".into(), "08:00".into()];
        normalize_times(&mut times).unwrap();
        assert_eq!(times, ["08:00", "23:59"]);
        for bad in ["24:00", "12:60", "8:00", "aa:bb", "😀x"] {
            assert!(normalize_times(&mut vec![bad.into()]).is_err());
        }
    }
    #[test]
    fn a_hi_shows_started_by_the_windows_it_starts() {
        let stored: crate::models::StoredAccount = serde_json::from_value(serde_json::json!({
            "id":"test", "label":"test", "accountId":"test", "addedAt":0, "updatedAt":0, "authJson":{}
        })).unwrap();
        let mut account = stored.to_summary(None);
        let mut set = |usage: serde_json::Value| {
            account.usage = Some(serde_json::from_value(usage).unwrap());
            account.clone()
        };
        let active = serde_json::json!({"usedPercent": 2, "windowSeconds": 18000, "resetAt": 500});
        let idle = serde_json::json!({"usedPercent": 0, "windowSeconds": 18000});
        // Antigravity: both pools' windows, or the one the model switch chose.
        let gemini_only = set(serde_json::json!({
            "fiveHour": active, "thirdPartyFiveHour": idle, "fetchedAt": 100
        }));
        assert!(!hello_started(Pool::Antigravity, &gemini_only, None, 100));
        assert!(hello_started(
            Pool::Antigravity,
            &gemini_only,
            Some(false),
            100
        ));
        assert!(!hello_started(
            Pool::Antigravity,
            &gemini_only,
            Some(true),
            100
        ));
        // Past its reset, a window shows idle again.
        assert!(!hello_started(
            Pool::Antigravity,
            &gemini_only,
            Some(false),
            600
        ));
        // Codex: every start-on-use window it reports, a weekly one too.
        let weekly_idle = set(serde_json::json!({
            "fiveHour": active, "oneWeek": idle, "fetchedAt": 100
        }));
        assert!(!hello_started(Pool::Codex, &weekly_idle, None, 100));
        let both = set(serde_json::json!({
            "fiveHour": active, "oneWeek": active, "fetchedAt": 100
        }));
        assert!(hello_started(Pool::Codex, &both, None, 100));
        // No usage yet: nothing shows started.
        account.usage = None;
        assert!(!hello_started(Pool::Claude, &account, None, 100));
    }
    #[test]
    fn antigravity_greets_whenever_a_five_hour_window_is_idle() {
        let stored: crate::models::StoredAccount = serde_json::from_value(serde_json::json!({
            "id":"test", "label":"test", "accountId":"test", "addedAt":0, "updatedAt":0, "authJson":{}
        })).unwrap();
        let mut account = stored.to_summary(None);
        let usage = |gemini: serde_json::Value, claude: serde_json::Value| {
            serde_json::from_value(serde_json::json!({
                "fiveHour": gemini, "thirdPartyFiveHour": claude, "fetchedAt": 100
            }))
            .unwrap()
        };
        let active = serde_json::json!({"usedPercent": 2, "windowSeconds": 18000, "resetAt": 500});
        let idle = serde_json::json!({"usedPercent": 0, "windowSeconds": 18000});
        let mut s = GreetingSchedule {
            auto: true,
            ..Default::default()
        };
        // Both started: nothing is due before the earliest reset.
        account.usage = Some(usage(active.clone(), active.clone()));
        assert_eq!(
            s.due(Pool::Antigravity, &account, 100, "d", "t"),
            (None, false)
        );
        // Claude's window idle while Gemini's runs: due now.
        account.usage = Some(usage(active.clone(), idle.clone()));
        assert_eq!(
            s.due(Pool::Antigravity, &account, 100, "d", "t"),
            (Some(100), false)
        );
        // Greeted on that reading: the same reading is not greeted again,
        // however long refreshes fail.
        s.last_auto = Some(100);
        s.retry_after = 400;
        for now in [300, 400, 700, 1000] {
            assert_eq!(
                s.due(Pool::Antigravity, &account, now, "d", "t"),
                (None, false)
            );
        }
        // Idle again on a later reading: due again, once retries allow.
        account.usage.as_mut().unwrap().fetched_at = 350;
        assert_eq!(
            s.due(Pool::Antigravity, &account, 360, "d", "t"),
            (None, false)
        );
        assert_eq!(
            s.due(Pool::Antigravity, &account, 400, "d", "t"),
            (Some(350), false)
        );
        // A pool reporting no five-hour window has none a hi could start: it
        // is never idle, nor due over and over.
        account.usage = Some(usage(serde_json::Value::Null, active.clone()));
        assert_eq!(
            s.due(Pool::Antigravity, &account, 400, "d", "t"),
            (None, false)
        );
        account.usage = Some(usage(serde_json::Value::Null, idle.clone()));
        account.usage.as_mut().unwrap().fetched_at = 400;
        assert_eq!(
            s.due(Pool::Antigravity, &account, 400, "d", "t"),
            (Some(400), false)
        );
        // A Claude card's idle window keeps its own rule.
        account.usage = Some(usage(idle.clone(), serde_json::Value::Null));
        s.last_auto = Some(0);
        assert_eq!(s.due(Pool::Claude, &account, 400, "d", "t"), (None, false));
        // Started windows of both pools.
        assert!(windows_started(
            Pool::Antigravity,
            &AccountSummary {
                usage: Some(usage(active.clone(), active.clone())),
                ..account.clone()
            },
            100
        ));
        assert!(!windows_started(
            Pool::Antigravity,
            &AccountSummary {
                usage: Some(usage(active, idle)),
                ..account.clone()
            },
            100
        ));
    }
    #[test]
    fn codex_greets_any_plan_and_weekly_or_monthly_only_windows() {
        let stored: crate::models::StoredAccount = serde_json::from_value(serde_json::json!({
            "id":"test", "label":"test", "accountId":"test", "addedAt":0, "updatedAt":0, "authJson":{}
        }))
        .unwrap();
        let mut account = stored.to_summary(None);
        for plan in ["plus", "pro", "prolite", "team", "free"] {
            account.plan_type = Some(plan.into());
            account.provider_kind = None;
            assert!(eligible(&account, Pool::Codex), "{plan}");
            account.provider_kind = Some(Kind::CliProxyApi.name().into());
            assert!(eligible(&account, Pool::Codex), "cliproxyapi {plan}");
            account.provider_kind = Some(Kind::Sub2api.name().into());
            assert!(!eligible(&account, Pool::Codex), "sub2api {plan}");
        }
        account.provider_kind = None;
        account.plan_type = Some("pro".into());

        let mut s = GreetingSchedule {
            auto: true,
            times: vec!["08:00".into()],
            ..Default::default()
        };
        // Weekly-only Pro before any usage: only Auto is due, even at a saved daily time.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "pro",
                "oneWeek": {"usedPercent": 0, "windowSeconds": 604800},
                "fetchedAt": 100
            }))
            .unwrap(),
        );
        assert_eq!(
            s.due(Pool::Codex, &account, 100, "2026-12-13", "08:00"),
            (Some(100), false)
        );
        assert!(!windows_started(Pool::Codex, &account, 100));

        // After greeting locks the weekly reset in the future: started, not due.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "pro",
                "oneWeek": {"usedPercent": 0, "windowSeconds": 604800, "resetAt": 604900},
                "fetchedAt": 102
            }))
            .unwrap(),
        );
        assert_eq!(
            s.due(Pool::Codex, &account, 102, "2026-12-13", "08:00"),
            (None, false)
        );
        assert!(windows_started(Pool::Codex, &account, 102));

        // Exhausted weekly window before its reset is skipped.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "pro",
                "oneWeek": {"usedPercent": 100, "windowSeconds": 604800, "resetAt": 604900},
                "fetchedAt": 200
            }))
            .unwrap(),
        );
        assert_eq!(
            s.due(Pool::Codex, &account, 200, "2026-12-13", "08:00"),
            (None, false)
        );

        // Next week: even if a refresh cleared the new rolling reset to None,
        // auto-greet fires again once past retry_after.
        s.last_auto = Some(100);
        s.retry_after = 400;
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "pro",
                "oneWeek": {"usedPercent": 0, "windowSeconds": 604800},
                "fetchedAt": 605000
            }))
            .unwrap(),
        );
        assert_eq!(
            s.due(Pool::Codex, &account, 605000, "2026-12-20", "08:00"),
            (Some(605000), false)
        );

        // Cached past weekly reset also triggers, using the expired reset timestamp.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "pro",
                "oneWeek": {"usedPercent": 40, "windowSeconds": 604800, "resetAt": 604900},
                "fetchedAt": 604800
            }))
            .unwrap(),
        );
        assert_eq!(
            s.due(Pool::Codex, &account, 605000, "2026-12-20", "08:00"),
            (Some(604900), false)
        );

        // A card reporting no window a hi starts (credits only), or a weekly
        // window used without a reset, has nothing to greet, ever.
        s.last_auto = None;
        s.retry_after = 0;
        for usage in [
            serde_json::json!({"planType": "team", "fetchedAt": 605000}),
            serde_json::json!({"planType": "pro", "fetchedAt": 605000,
                "oneWeek": {"usedPercent": 25, "windowSeconds": 604800}}),
            serde_json::json!({"planType": "plus", "fetchedAt": 605000,
                "fiveHour": {"usedPercent": 25, "windowSeconds": 18000}}),
        ] {
            account.usage = Some(serde_json::from_value(usage).unwrap());
            for now in [605000, 605300, 605600] {
                assert_eq!(
                    s.due(Pool::Codex, &account, now, "2026-12-20", "07:00"),
                    (None, false)
                );
            }
            assert!(!windows_started(Pool::Codex, &account, 605000));
        }
        // A five-hour window used without a reset is not greeted on each
        // refresh that only renews the reading, after a greeting succeeded.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "plus",
                "fiveHour": {"usedPercent": 25, "windowSeconds": 18000},
                "fetchedAt": 100
            }))
            .unwrap(),
        );
        s.last_auto = Some(100);
        for now in [100, 400, 700] {
            account.usage.as_mut().unwrap().fetched_at = now;
            s.retry_after = now;
            assert_eq!(
                s.due(Pool::Codex, &account, now, "2026-12-20", "07:00"),
                (None, false)
            );
        }
        s.last_auto = None;
        s.retry_after = 0;
        // Greeted on an idle reading: not again on that same reading.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "pro",
                "oneWeek": {"usedPercent": 0, "windowSeconds": 604800},
                "fetchedAt": 605000
            }))
            .unwrap(),
        );
        s.last_auto = Some(605000);
        s.retry_after = 605300;
        for now in [605300, 605600, 605900] {
            assert_eq!(
                s.due(Pool::Codex, &account, now, "2026-12-20", "07:00"),
                (None, false)
            );
        }
        // Weekly started, monthly unstarted with no five-hour window: the
        // monthly window is still greeted.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "pro",
                "oneWeek": {"usedPercent": 30, "windowSeconds": 604800, "resetAt": 900000},
                "oneMonth": {"usedPercent": 0, "windowSeconds": 2592000},
                "fetchedAt": 605900
            }))
            .unwrap(),
        );
        assert_eq!(
            s.due(Pool::Codex, &account, 605900, "2026-12-20", "07:00"),
            (Some(605900), false)
        );
        assert!(!windows_started(Pool::Codex, &account, 605900));
        s.last_auto = Some(100);
        s.retry_after = 400;

        // Monthly-only Codex Free account: only Auto can start the month.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "free",
                "oneMonth": {"usedPercent": 0, "windowSeconds": 2592000},
                "fetchedAt": 700
            }))
            .unwrap(),
        );
        assert_eq!(
            s.due(Pool::Codex, &account, 700, "2026-12-20", "08:00"),
            (Some(700), false)
        );
        assert!(!windows_started(Pool::Codex, &account, 700));
        account
            .usage
            .as_mut()
            .unwrap()
            .one_month
            .as_mut()
            .unwrap()
            .reset_at = Some(2592700);
        assert_eq!(
            s.due(Pool::Codex, &account, 700, "2026-12-20", "08:00"),
            (None, false)
        );
        assert!(windows_started(Pool::Codex, &account, 700));

        // Account with active 5h and unstarted 1w still greets to start 1w;
        // used 1w without resetAt does not falsely trigger.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "planType": "plus",
                "fiveHour": {"usedPercent": 10, "windowSeconds": 18000, "resetAt": 18700},
                "oneWeek": {"usedPercent": 0, "windowSeconds": 604800},
                "fetchedAt": 700
            }))
            .unwrap(),
        );
        assert_eq!(
            s.due(Pool::Codex, &account, 700, "2026-12-20", "08:00"),
            (Some(700), true)
        );
        assert!(!windows_started(Pool::Codex, &account, 700));
        account
            .usage
            .as_mut()
            .unwrap()
            .one_week
            .as_mut()
            .unwrap()
            .used_percent = 25.0;
        assert_eq!(
            s.due(Pool::Codex, &account, 700, "2026-12-20", "08:00"),
            (None, false)
        );
        assert!(windows_started(Pool::Codex, &account, 700));
    }
    #[test]
    fn saved_daily_times_wait_for_a_session_and_resume_without_catching_up() {
        let stored: crate::models::StoredAccount = serde_json::from_value(serde_json::json!({
            "id":"test", "label":"test", "accountId":"test", "addedAt":0, "updatedAt":0, "authJson":{}
        }))
        .unwrap();
        let mut account = stored.to_summary(None);
        // A schedule saved before the editor hid daily times. Auto is off.
        let schedule: GreetingSchedule = serde_json::from_value(serde_json::json!({
            "auto": false, "times": ["08:00", "12:00"]
        }))
        .unwrap();
        let due = |pool, account: &AccountSummary, time| {
            schedule.due(pool, account, 100, "2026-12-14", time)
        };
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "oneWeek": {"usedPercent": 0, "windowSeconds": 604800},
                "fetchedAt": 100
            }))
            .unwrap(),
        );
        for pool in [Pool::Codex, Pool::Claude, Pool::Antigravity] {
            assert_eq!(due(pool, &account, "08:00"), (None, false));
        }

        // The next reading restores a Session. Only the next daily time fires.
        let session = serde_json::from_value(serde_json::json!({
            "usedPercent": 0, "windowSeconds": 18000
        }))
        .unwrap();
        account.usage.as_mut().unwrap().five_hour = Some(session);
        assert_eq!(due(Pool::Codex, &account, "08:01"), (None, false));
        assert_eq!(due(Pool::Codex, &account, "12:00"), (None, true));

        // Antigravity may report just the third-party model's Session.
        let usage = account.usage.as_mut().unwrap();
        usage.third_party_five_hour = usage.five_hour.take();
        assert_eq!(due(Pool::Antigravity, &account, "12:00"), (None, true));
        assert_eq!(schedule.times, ["08:00", "12:00"]);
    }
    #[test]
    fn auto_waits_for_reset_and_daily_times_are_not_replayed() {
        let stored: crate::models::StoredAccount = serde_json::from_value(serde_json::json!({
            "id":"test", "label":"test", "accountId":"test", "addedAt":0, "updatedAt":0, "authJson":{}
        })).unwrap();
        let mut account = stored.to_summary(None);
        let mut s = GreetingSchedule {
            auto: true,
            times: vec!["08:00".into()],
            ..Default::default()
        };
        assert_eq!(
            s.due(Pool::Codex, &account, 100, "2026-01-01", "07:00"),
            (None, false)
        );
        account.usage = Some(
            serde_json::from_value(
                serde_json::json!({"fiveHour":{"usedPercent":0, "windowSeconds":18000, "resetAt":101}, "fetchedAt":0}),
            )
            .unwrap(),
        );
        // Five-hour window is still active (resetAt = 101 > now = 100): neither auto nor daily fires.
        assert_eq!(
            s.due(Pool::Codex, &account, 100, "2026-01-01", "08:00"),
            (None, false)
        );
        // Once the five-hour window resets (now = 101 >= resetAt = 101), both auto and daily can fire.
        assert_eq!(
            s.due(Pool::Codex, &account, 101, "2026-01-01", "08:00"),
            (Some(101), true)
        );
        account
            .usage
            .as_mut()
            .unwrap()
            .five_hour
            .as_mut()
            .unwrap()
            .clock_offset_seconds = Some(10);
        assert_eq!(
            s.due(Pool::Codex, &account, 91, "2026-01-01", "07:00"),
            (Some(101), false)
        );
        account
            .usage
            .as_mut()
            .unwrap()
            .five_hour
            .as_mut()
            .unwrap()
            .clock_offset_seconds = None;
        s.last_auto = Some(101);
        s.last_times.insert("08:00".into(), "2026-01-01".into());
        assert_eq!(
            s.due(Pool::Codex, &account, 102, "2026-01-01", "08:00"),
            (None, false)
        );
        assert_eq!(
            s.due(Pool::Codex, &account, 102, "2026-01-02", "08:00"),
            (None, true)
        );
        s.last_auto = None;
        s.retry_after = 200;
        assert_eq!(
            s.due(Pool::Codex, &account, 102, "2026-01-01", "08:00"),
            (None, false)
        );
    }
    #[test]
    fn skips_greetings_while_weekly_or_monthly_quota_is_full() {
        let stored: crate::models::StoredAccount = serde_json::from_value(serde_json::json!({
            "id":"test", "label":"test", "accountId":"test", "addedAt":0, "updatedAt":0, "authJson":{}
        }))
        .unwrap();
        let mut account = stored.to_summary(None);
        let schedule = GreetingSchedule {
            auto: true,
            times: vec!["07:00".into()],
            ..Default::default()
        };

        // Weekly quota at 100% and not yet reset: skips both auto and timed.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "fiveHour": {"usedPercent": 0, "windowSeconds": 18000, "resetAt": 100},
                "oneWeek": {"usedPercent": 100, "windowSeconds": 604800, "resetAt": 500},
                "fetchedAt": 0
            }))
            .unwrap(),
        );
        assert_eq!(
            schedule.due(Pool::Claude, &account, 200, "2026-12-03", "07:00"),
            (None, false)
        );
        // Once the weekly reset passes (or server clock offset crosses it), greetings resume.
        assert_eq!(
            schedule.due(Pool::Claude, &account, 500, "2026-12-03", "07:00"),
            (Some(100), true)
        );
        account
            .usage
            .as_mut()
            .unwrap()
            .one_week
            .as_mut()
            .unwrap()
            .clock_offset_seconds = Some(20);
        assert_eq!(
            schedule.due(Pool::Claude, &account, 480, "2026-12-03", "07:00"),
            (Some(100), true)
        );
        // Full weekly quota without a reset timestamp also skips.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "fiveHour": {"usedPercent": 0, "windowSeconds": 18000, "resetAt": 100},
                "oneWeek": {"usedPercent": 100, "windowSeconds": 604800},
                "fetchedAt": 0
            }))
            .unwrap(),
        );
        assert_eq!(
            schedule.due(Pool::Claude, &account, 200, "2026-12-03", "07:00"),
            (None, false)
        );

        // Monthly quota at 100% and not yet reset: skips both auto and timed, resumes at reset.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "fiveHour": {"usedPercent": 0, "windowSeconds": 18000, "resetAt": 100},
                "oneMonth": {"usedPercent": 100, "windowSeconds": 2592000, "resetAt": 900},
                "fetchedAt": 0
            }))
            .unwrap(),
        );
        assert_eq!(
            schedule.due(Pool::Codex, &account, 200, "2026-12-03", "07:00"),
            (None, false)
        );
        assert_eq!(
            schedule.due(Pool::Codex, &account, 900, "2026-12-03", "07:00"),
            (Some(100), true)
        );

        // Antigravity: primary weekly full while third-party pool still has weekly quota.
        let active = serde_json::json!({"usedPercent": 2, "windowSeconds": 18000, "resetAt": 500});
        let idle = serde_json::json!({"usedPercent": 0, "windowSeconds": 18000});
        let full_week =
            serde_json::json!({"usedPercent": 100, "windowSeconds": 604800, "resetAt": 900});
        let ok_week =
            serde_json::json!({"usedPercent": 40, "windowSeconds": 604800, "resetAt": 900});
        // Primary idle + full weekly, third-party active + ok weekly: no idle pool with remaining weekly quota.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "fiveHour": idle,
                "oneWeek": full_week,
                "thirdPartyFiveHour": active,
                "thirdPartyOneWeek": ok_week,
                "fetchedAt": 0
            }))
            .unwrap(),
        );
        assert_eq!(
            schedule.due(Pool::Antigravity, &account, 200, "2026-12-03", "07:00"),
            (None, false)
        );
        // Third-party idle + ok weekly: auto fires for third-party.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "fiveHour": active,
                "oneWeek": full_week,
                "thirdPartyFiveHour": idle,
                "thirdPartyOneWeek": ok_week,
                "fetchedAt": 200
            }))
            .unwrap(),
        );
        assert_eq!(
            schedule.due(Pool::Antigravity, &account, 200, "2026-12-03", "07:00"),
            (Some(200), true)
        );
        // Both pools weekly full: skips both auto and timed.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "fiveHour": idle,
                "oneWeek": full_week,
                "thirdPartyFiveHour": idle,
                "thirdPartyOneWeek": full_week,
                "fetchedAt": 0
            }))
            .unwrap(),
        );
        assert_eq!(
            schedule.due(Pool::Antigravity, &account, 200, "2026-12-03", "07:00"),
            (None, false)
        );
    }
    #[test]
    fn cards_are_read_only_for_a_pending_time_or_automatic_greetings() {
        let at = |time: &str| {
            DateTime::parse_from_rfc3339(&format!("{time}:00Z"))
                .unwrap()
                .with_timezone(&Utc)
        };
        let utc = Some("UTC".to_owned());
        let mut schedules = Schedules::new();
        assert_eq!(
            pending(&schedules, Pool::Codex, at("2026-01-01T08:00")),
            (false, false)
        );
        schedules.insert(
            key(Pool::Claude, "a"),
            GreetingSchedule {
                times: vec!["08:00".into()],
                time_zone: utc.clone(),
                ..Default::default()
            },
        );
        schedules.insert(
            key(Pool::Codex, "b"),
            GreetingSchedule {
                auto: true,
                time_zone: utc.clone(),
                ..Default::default()
            },
        );
        // Each pool by its own schedules.
        assert_eq!(
            pending(&schedules, Pool::Claude, at("2026-01-01T08:00")),
            (true, false)
        );
        assert_eq!(
            pending(&schedules, Pool::Claude, at("2026-01-01T08:01")),
            (false, false)
        );
        assert_eq!(
            pending(&schedules, Pool::Codex, at("2026-01-01T08:00")),
            (false, true)
        );
        // A time said today is not pending again until tomorrow.
        let claude = schedules.get_mut(&key(Pool::Claude, "a")).unwrap();
        claude
            .last_times
            .insert("08:00".into(), "2026-01-01".into());
        assert_eq!(
            pending(&schedules, Pool::Claude, at("2026-01-01T08:00")),
            (false, false)
        );
        assert_eq!(
            pending(&schedules, Pool::Claude, at("2026-01-02T08:00")),
            (true, false)
        );
    }
    /// Its times are wall-clock times of the zone they were set in, summer
    /// and winter alike, whatever zone the system is in.
    #[test]
    fn times_follow_the_wall_clock_of_their_zone_across_daylight_saving() {
        let at = |time: &str| {
            DateTime::parse_from_rfc3339(time)
                .unwrap()
                .with_timezone(&Utc)
        };
        let schedule = GreetingSchedule {
            times: vec!["08:00".into()],
            time_zone: Some("America/New_York".into()),
            ..Default::default()
        };
        // 08:00 in New York is 13:00 UTC in winter, 12:00 in summer.
        assert_eq!(
            schedule.clock(at("2026-01-15T13:00:00Z")),
            ("2026-01-15".into(), "08:00".into())
        );
        assert_eq!(
            schedule.clock(at("2026-07-15T12:00:00Z")),
            ("2026-07-15".into(), "08:00".into())
        );
        // An unknown zone is read on the system's clock, as none is.
        let unknown = GreetingSchedule {
            time_zone: Some("Nowhere/Else".into()),
            ..Default::default()
        };
        let now = at("2026-07-15T12:00:00Z");
        assert_eq!(unknown.clock(now), wall(now.with_timezone(&Local)));
        // Shown on another zone's clock as of the day: Shanghai keeps no
        // daylight saving time, so New York's 08:00 moves there.
        let new_york: Tz = "America/New_York".parse().unwrap();
        let shanghai: Tz = "Asia/Shanghai".parse().unwrap();
        let shown = |time: &str, now: &str| convert_hhmm(time, new_york, &shanghai, at(now));
        assert_eq!(
            shown("08:00", "2026-01-15T00:00:00Z").as_deref(),
            Some("21:00")
        );
        assert_eq!(
            shown("08:00", "2026-07-15T00:00:00Z").as_deref(),
            Some("20:00")
        );
        assert_eq!(
            shown("24:00", "2026-07-15T00:00:00Z").as_deref(),
            Some("12:00")
        );
        // A time the clocks skipped is the moment they skipped to.
        let utc: Tz = "UTC".parse().unwrap();
        assert_eq!(
            convert_hhmm("02:30", new_york, &utc, at("2026-03-08T12:00:00Z")).as_deref(),
            Some("07:30")
        );
    }
    /// A schedule saved before its zone was kept still loads, read on the
    /// system's clock.
    #[test]
    fn a_schedule_without_a_zone_loads_on_the_system_clock() {
        let schedules: Schedules = serde_json::from_value(serde_json::json!({
            "codex:a": {"auto": true, "times": ["08:00"], "utc": true, "retryAfter": 0}
        }))
        .unwrap();
        let schedule = &schedules["codex:a"];
        assert_eq!(schedule.time_zone, None);
        let now = Utc::now();
        assert_eq!(schedule.clock(now), wall(now.with_timezone(&Local)));
        assert_eq!(schedule.clone().on_system_clock(now).times, ["08:00"]);
    }
    struct NoSecrets;
    impl crate::credentials::SecretStore for NoSecrets {
        fn get(&self, _: &str) -> Result<Option<String>> {
            Ok(None)
        }
        fn set(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }
    #[tokio::test]
    async fn schedules_survive_restart_and_concurrent_greetings_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::Paths {
            data_dir: dir.path().join("data"),
            codex_auth: dir.path().join("codex/auth.json"),
        };
        let app = Application::open_with_secrets(paths.clone(), Arc::new(NoSecrets)).unwrap();
        write_json(
            &app.paths.data_dir.join(crate::codex::FILE),
            &serde_json::json!({"accounts":[{
                "id":"a", "label":"test", "workspaceId":"a", "plan":"pro",
                "addedAt":0, "updatedAt":0, "document":{}
            }]}),
        )
        .unwrap();
        app.set_greeting_schedule(
            Pool::Codex,
            "a",
            true,
            vec!["09:00".into(), "08:00".into()],
            Some("22:00".into()),
            Some("08:00".into()),
        )
        .await
        .unwrap();
        let guard = app.begin_greeting(Pool::Codex, "a").unwrap();
        assert!(app.begin_greeting(Pool::Codex, "a").is_err());
        assert!(app.begin_greeting(Pool::Claude, "a").is_ok());
        drop(guard);
        assert!(app.begin_greeting(Pool::Codex, "a").is_ok());
        drop(app);
        let app = Application::open_with_secrets(paths, Arc::new(NoSecrets)).unwrap();
        let schedule = app.greeting_schedule(Pool::Codex, "a").await.unwrap();
        assert!(schedule.auto);
        assert_eq!(schedule.auto_start.as_deref(), Some("22:00"));
        assert_eq!(schedule.auto_end.as_deref(), Some("08:00"));
        assert_eq!(schedule.times, ["08:00", "09:00"]);
        assert!(!app.greeting_schedule(Pool::Claude, "a").await.unwrap().auto);
        app.set_greeting_schedule(Pool::Codex, "a", false, vec![], None, None)
            .await
            .unwrap();
        let cleared = app.greeting_schedule(Pool::Codex, "a").await.unwrap();
        assert!(!cleared.auto);
        assert_eq!(cleared.auto_start, None);
        assert_eq!(cleared.auto_end, None);
    }
    #[test]
    fn auto_range_filters_daytime_overnight_and_full_day() {
        assert_eq!(normalize_auto_range(None, None).unwrap(), (None, None));
        assert_eq!(
            normalize_auto_range(Some("00:00".into()), Some("24:00".into())).unwrap(),
            (None, None)
        );
        assert_eq!(
            normalize_auto_range(Some("08:00".into()), Some("08:00".into())).unwrap(),
            (None, None)
        );
        assert_eq!(
            normalize_auto_range(Some("22:00".into()), Some("24:00".into())).unwrap(),
            (Some("22:00".into()), Some("00:00".into()))
        );
        assert!(normalize_auto_range(Some("08:00".into()), None).is_err());
        assert!(normalize_auto_range(None, Some("22:00".into())).is_err());
        assert!(normalize_auto_range(Some("25:00".into()), Some("08:00".into())).is_err());

        let stored: crate::models::StoredAccount = serde_json::from_value(serde_json::json!({
            "id":"test", "label":"test", "accountId":"test", "addedAt":0, "updatedAt":0, "authJson":{}
        }))
        .unwrap();
        let mut account = stored.to_summary(None);
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "fiveHour":{"usedPercent":0, "windowSeconds":18000, "resetAt":100}, "fetchedAt":0
            }))
            .unwrap(),
        );

        // Daytime range: 08:00..22:00 UTC.
        let daytime = GreetingSchedule {
            auto: true,
            auto_start: Some("08:00".into()),
            auto_end: Some("22:00".into()),
            times: vec!["07:00".into()],
            ..Default::default()
        };
        assert_eq!(
            daytime.due(Pool::Codex, &account, 100, "2026-01-01", "07:59"),
            (None, false)
        );
        assert_eq!(
            daytime.due(Pool::Codex, &account, 100, "2026-01-01", "08:00"),
            (Some(100), false)
        );
        assert_eq!(
            daytime.due(Pool::Codex, &account, 100, "2026-01-01", "21:59"),
            (Some(100), false)
        );
        assert_eq!(
            daytime.due(Pool::Codex, &account, 100, "2026-01-01", "22:00"),
            (None, false)
        );
        // Daily greet is unaffected by auto range.
        assert_eq!(
            daytime.due(Pool::Codex, &account, 100, "2026-01-01", "07:00"),
            (None, true)
        );

        // Overnight range crossing midnight: 22:00..08:00 UTC.
        let overnight = GreetingSchedule {
            auto: true,
            auto_start: Some("22:00".into()),
            auto_end: Some("08:00".into()),
            time_zone: Some("UTC".into()),
            ..Default::default()
        };
        assert_eq!(
            overnight.due(Pool::Codex, &account, 100, "2026-01-01", "21:59"),
            (None, false)
        );
        assert_eq!(
            overnight.due(Pool::Codex, &account, 100, "2026-01-01", "22:00"),
            (Some(100), false)
        );
        assert_eq!(
            overnight.due(Pool::Codex, &account, 100, "2026-01-01", "23:59"),
            (Some(100), false)
        );
        assert_eq!(
            overnight.due(Pool::Codex, &account, 100, "2026-01-01", "00:00"),
            (Some(100), false)
        );
        assert_eq!(
            overnight.due(Pool::Codex, &account, 100, "2026-01-01", "07:59"),
            (Some(100), false)
        );
        assert_eq!(
            overnight.due(Pool::Codex, &account, 100, "2026-01-01", "08:00"),
            (None, false)
        );

        // pending() also skips auto checks outside the active range.
        let at = |time: &str| {
            DateTime::parse_from_rfc3339(&format!("{time}:00Z"))
                .unwrap()
                .with_timezone(&Utc)
        };
        let mut schedules = Schedules::new();
        schedules.insert(key(Pool::Codex, "a"), overnight);
        assert_eq!(
            pending(&schedules, Pool::Codex, at("2026-01-01T12:00")),
            (false, false)
        );
        assert_eq!(
            pending(&schedules, Pool::Codex, at("2026-01-01T23:00")),
            (false, true)
        );
        assert_eq!(
            pending(&schedules, Pool::Codex, at("2026-01-01T02:00")),
            (false, true)
        );
    }
    #[test]
    fn daily_greet_skips_when_five_hour_window_is_active() {
        let stored: crate::models::StoredAccount = serde_json::from_value(serde_json::json!({
            "id":"test", "label":"test", "accountId":"test", "addedAt":0, "updatedAt":0, "authJson":{}
        }))
        .unwrap();
        let mut account = stored.to_summary(None);
        let schedule = GreetingSchedule {
            auto: false,
            times: vec!["06:00".into(), "07:00".into()],
            ..Default::default()
        };

        // Without usage, daily greet does not fire.
        assert_eq!(
            schedule.due(Pool::Claude, &account, 1_000, "2026-12-04", "06:00"),
            (None, false)
        );

        // At 06:00 with idle 5h window: fires.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "fiveHour": {"usedPercent": 0, "windowSeconds": 18000},
                "fetchedAt": 1_000
            }))
            .unwrap(),
        );
        assert_eq!(
            schedule.due(Pool::Claude, &account, 1_000, "2026-12-04", "06:00"),
            (None, true)
        );

        // At 07:00, the 5h window started at 06:00 is still active (resets at 11:00): skips.
        account.usage = Some(
            serde_json::from_value(serde_json::json!({
                "fiveHour": {"usedPercent": 2, "windowSeconds": 18000, "resetAt": 19_000},
                "fetchedAt": 4_600
            }))
            .unwrap(),
        );
        assert_eq!(
            schedule.due(Pool::Claude, &account, 4_600, "2026-12-04", "07:00"),
            (None, false)
        );
    }
}
