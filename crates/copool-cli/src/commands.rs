//! The commands, run on an open `Application`: in the command line's own
//! process, or in the process holding the data directory, for a command line
//! that forwarded them (`ipc`). Either way they write through `Io`.
use crate::args::{Command, ImportSource, ProxyAction, SwitchTarget};
use crate::render;
use copool_core::{AccountSummary, ApiProxyStatus, Application, Pool, SmartSwitchOutcome};
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::sync::{mpsc, watch};

pub(crate) type Result<T> = std::result::Result<T, String>;

/// A future a `Host` answers with.
pub type Answer<'a, T> = Pin<Box<dyn Future<Output = std::result::Result<T, String>> + Send + 'a>>;

/// The process that holds the data directory and runs forwarded commands:
/// the app, or a command line running a proxy. What it does beyond the
/// `Application` for a command is its own.
pub trait Host: Send + Sync + 'static {
    /// Stops a pool's proxy; the app also stops the pool's public tunnel.
    fn stop_proxy<'a>(&'a self, app: &'a Application, pool: Pool) -> Answer<'a, ApiProxyStatus> {
        Box::pin(app.stop_proxy(pool))
    }
    /// A forwarded command changed the pool: its accounts (an import or a
    /// sign-in) or what is in use (a switch, a proxy). The app shows it, and
    /// sends changed accounts to the pool's remote servers.
    fn changed(&self, _pool: Pool, _accounts: bool) {}
    /// A forwarded `renew` succeeded for this card; the app shows its done icon.
    fn renewed(&self, _pool: Pool, _id: &str) {}
}

/// Where a command's output goes.
pub(crate) trait Sink: Send + Sync {
    fn out(&self, text: String);
    fn err(&self, text: String);
}

/// The terminal the command line was started from.
pub(crate) struct Terminal;
impl Sink for Terminal {
    fn out(&self, text: String) {
        print!("{text}");
    }
    fn err(&self, text: String) {
        eprint!("{text}");
    }
}

/// A command's output, the lines typed in while it runs, and whether its
/// user gave up on it.
pub(crate) struct Io {
    sink: Arc<dyn Sink>,
    input: Option<mpsc::UnboundedReceiver<String>>,
    cancel: watch::Receiver<bool>,
}

impl Io {
    pub(crate) fn new(
        sink: Arc<dyn Sink>,
        input: mpsc::UnboundedReceiver<String>,
        cancel: watch::Receiver<bool>,
    ) -> Self {
        Self {
            sink,
            input: Some(input),
            cancel,
        }
    }
    /// The terminal; with `interactive`, its standard input's lines and
    /// Ctrl-C, which then cancels instead of ending the process.
    pub(crate) fn terminal(interactive: bool) -> Self {
        let (cancel_tx, cancel) = watch::channel(false);
        let input = if interactive {
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    let _ = cancel_tx.send(true);
                }
            });
            read_stdin()
        } else {
            // Never cancelled: `cancelled` waits on forever once the
            // sender is gone.
            drop(cancel_tx);
            mpsc::unbounded_channel().1
        };
        Self::new(Arc::new(Terminal), input, cancel)
    }
    pub(crate) fn out(&self, line: impl std::fmt::Display) {
        self.sink.out(format!("{line}\n"));
    }
    pub(crate) fn err(&self, line: impl std::fmt::Display) {
        self.sink.err(format!("{line}\n"));
    }
    fn write(&self, text: String) {
        self.sink.out(text);
    }
    /// Waits until the user gives up on the command.
    async fn cancelled(cancel: &mut watch::Receiver<bool>) {
        while !*cancel.borrow_and_update() {
            if cancel.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Standard input's lines, read on a thread of their own, which ending the
/// process stops.
pub(crate) fn read_stdin() -> mpsc::UnboundedReceiver<String> {
    let (sender, receiver) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    receiver
}

/// Where a command runs: in the command line's own process, which opened
/// the data directory itself, or in a host's for a forwarded command.
#[derive(Clone)]
pub(crate) enum Place {
    Own,
    Host(Arc<dyn Host>),
}

impl Place {
    fn changed(&self, pool: Pool, accounts: bool) {
        if let Place::Host(host) = self {
            host.changed(pool, accounts);
        }
    }
    fn renewed(&self, pool: Pool, id: &str) {
        if let Place::Host(host) = self {
            host.renewed(pool, id);
        }
    }
}

pub(crate) async fn execute(
    app: &Arc<Application>,
    command: Command,
    mut io: Io,
    place: Place,
) -> Result<()> {
    match command {
        Command::Help | Command::Version | Command::Completion => Ok(()),
        Command::Accounts {
            pool,
            refresh,
            json,
        } => accounts(app, &io, pool, refresh, json).await,
        Command::Login {
            pool,
            workspace,
            browser,
        } => {
            login(app, &mut io, pool, workspace, browser).await?;
            place.changed(pool, true);
            Ok(())
        }
        Command::Import { pool, source } => {
            import(app, &io, pool, source).await?;
            place.changed(pool, true);
            Ok(())
        }
        Command::Switch { pool, target, json } => {
            let result = switch(app, &io, pool, target, json).await;
            place.changed(pool, false);
            result
        }
        Command::Proxy { pool, port, action } => {
            let mutates = action != ProxyAction::Status;
            let result = proxy(app, io, pool, port, action, &place).await;
            if mutates {
                place.changed(pool, false);
            }
            result
        }
        Command::Refresh {
            pool,
            account,
            json,
        } => {
            let result = refresh(app, &io, pool, account, json).await;
            place.changed(pool, false);
            result
        }
        Command::Renew { pool, account } => {
            let result = renew(app, &io, pool, &account, &place).await;
            place.changed(pool, false);
            result
        }
        Command::Greet {
            pool,
            account,
            third_party,
            wait,
        } => {
            let result = greet(app, &io, pool, &account, third_party, wait).await;
            place.changed(pool, false);
            result
        }
    }
}

async fn accounts(
    app: &Arc<Application>,
    io: &Io,
    pool: Pool,
    refresh: bool,
    json: bool,
) -> Result<()> {
    if refresh {
        let target = render::pool_name(pool);
        io.err(format!("Refreshing {target}…"));
        let started = std::time::Instant::now();
        match app.refresh_now(pool, None).await {
            Ok(()) => io.err(format!(
                "Refreshed {target} in {:.1}s.",
                started.elapsed().as_secs_f64()
            )),
            Err(error) => io.err(format!("copool: refresh: {}", render::error(&error))),
        }
    }
    list(app, io, pool, None, json).await
}

/// Lists the pool's entries as `accounts` does, or only the one by `only`
/// (its id).
async fn list(
    app: &Arc<Application>,
    io: &Io,
    pool: Pool,
    only: Option<&str>,
    json: bool,
) -> Result<()> {
    let accounts = app.accounts(pool).await?;
    let names = provider_names(app, pool).await;
    let entries: Vec<Entry> = entries(&accounts, &names)
        .into_iter()
        .filter(|e| only.is_none_or(|id| e.id == id))
        .collect();
    if json {
        let cards: Vec<AccountSummary> = entries
            .iter()
            .flat_map(|e| e.cards.iter().map(|&card| card.clone()))
            .collect();
        io.out(
            serde_json::to_string_pretty(&listed_json(&cards, &names))
                .map_err(|e| e.to_string())?,
        );
        return Ok(());
    }
    io.write(render::accounts(
        pool,
        &entries,
        remaining(app),
        render::now(),
    ));
    Ok(())
}

/// Whether usage shows as what is left, as the app's setting has it.
fn remaining(app: &Application) -> bool {
    app.preferences()
        .map(|p| p.usage_display == "remaining")
        .unwrap_or(true)
}

/// Asks the usage of the whole pool, as the panel's refresh does, or of
/// one entry, a provider's accounts together, then lists what it asked.
async fn refresh(
    app: &Arc<Application>,
    io: &Io,
    pool: Pool,
    account: Option<String>,
    json: bool,
) -> Result<()> {
    let started = std::time::Instant::now();
    let (target, result, only) = match account {
        None => {
            let target = render::pool_name(pool).to_owned();
            io.err(format!("Refreshing {target}…"));
            (target, app.refresh_now(pool, None).await, None)
        }
        Some(query) => {
            let names = provider_names(app, pool).await;
            let accounts = app.accounts(pool).await?;
            let entries = entries(&accounts, &names);
            let entry = find_entry(&entries, &query)?;
            let target = entry.title();
            io.err(format!("Refreshing {target}…"));
            let result = match entry.provider {
                Some(_) => {
                    // Copool's Keychain item holds the providers' passwords.
                    let _ = app.authorize_keychain().await;
                    app.refresh_provider(pool, &entry.id, false).await.map(drop)
                }
                None => app.refresh_now(pool, Some(&entry.id)).await,
            };
            (target, result, Some(entry.id.clone()))
        }
    };
    let elapsed = format!("{:.1}s", started.elapsed().as_secs_f64());
    if result.is_ok() {
        io.err(format!("Refreshed {target} in {elapsed}."));
    } else {
        io.err(format!(
            "Finished refreshing {target} with errors in {elapsed}."
        ));
    }
    list(app, io, pool, only.as_deref(), json).await?;
    result
}

/// Renews an account's login now, as its card's renewal button does.
async fn renew(
    app: &Arc<Application>,
    io: &Io,
    pool: Pool,
    query: &str,
    place: &Place,
) -> Result<()> {
    let names = provider_names(app, pool).await;
    let accounts = app.accounts(pool).await?;
    let entries = entries(&accounts, &names);
    let entry = find_entry(&entries, query)?;
    let target = entry.title();
    let id = entry.target().id.clone();
    io.err(format!("Renewing {target}…"));
    let started = std::time::Instant::now();
    let _ = app.authorize(pool).await;
    // A provider's card: the core tells that it renews none.
    app.renew_now(pool, &id).await?;
    place.renewed(pool, &id);
    io.out(format!(
        "Renewed the login of {target} in {:.1}s.",
        started.elapsed().as_secs_f64()
    ));
    Ok(())
}

/// When a greeting's windows are looked for in its usage after the reply,
/// in seconds, as the panel looks (`SAY_HI_LOOKS`, and at once).
const GREETING_LOOKS: [u64; 5] = [0, 10, 30, 90, 180];

/// Says hi with a card, as its greeting button does, then, with `wait`,
/// refreshes its usage until that shows the windows started, as the panel
/// does; giving up on the command stops only the waiting.
async fn greet(
    app: &Arc<Application>,
    io: &Io,
    pool: Pool,
    query: &str,
    third_party: Option<bool>,
    wait: bool,
) -> Result<()> {
    let names = provider_names(app, pool).await;
    let (title, id) = {
        let accounts = app.accounts(pool).await?;
        let entries = entries(&accounts, &names);
        let (entry, card) = find_card(&entries, query)?;
        (card_title(entry, card), card.id.clone())
    };
    let _ = app.authorize(pool).await;
    app.release_new_accounts(pool, Some(&id)).await?;
    io.err(format!("Saying hi with {title}…"));
    app.say_hi_to(pool, &id, third_party).await?;
    io.out(format!("Said hi with {title}."));
    if !wait {
        return Ok(());
    }
    let _hi_waiting = app.begin_hi_received(&id);
    io.err("Waiting for its usage to show the windows started (up to 3 minutes)…");
    let replied = tokio::time::Instant::now();
    let mut cancel = io.cancel.clone();
    let check_started = || async {
        let accounts = app.accounts(pool).await?;
        let now = render::now();
        let Some(card) = accounts.iter().find(|a| a.id == id) else {
            return Err("Account not found".to_owned());
        };
        if copool_core::hello_started(pool, card, third_party, now) {
            return Ok(Some(match render::usage(pool, card, remaining(app), now) {
                Some(usage) => format!("Its usage shows them started: {usage}"),
                None => "Its usage shows them started.".into(),
            }));
        }
        Ok(None)
    };
    for at in GREETING_LOOKS {
        let due = replied + std::time::Duration::from_secs(at);
        // Check each second while waiting, as the panel does, so a concurrent
        // refresh confirming the window finishes right away.
        while tokio::time::Instant::now() < due {
            if let Some(message) = check_started().await? {
                io.out(message);
                return Ok(());
            }
            let step = (tokio::time::Instant::now() + std::time::Duration::from_secs(1)).min(due);
            tokio::select! {
                _ = tokio::time::sleep_until(step) => {}
                _ = Io::cancelled(&mut cancel) => return Ok(()),
            }
        }
        let refreshed = tokio::select! {
            refreshed = app.refresh_now(pool, Some(&id)) => refreshed,
            _ = Io::cancelled(&mut cancel) => return Ok(()),
        };
        if let Err(error) = refreshed {
            io.err(format!(
                "Could not refresh its usage: {}",
                render::error(&error)
            ));
        }
        if let Some(message) = check_started().await? {
            io.out(message);
            return Ok(());
        }
    }
    Err(format!("error.{}.say_hi_window_not_started", pool.name()))
}

/// A card as the command line names it: an account's own name, or its
/// provider's with its number as listed.
fn card_title(entry: &Entry, card: &AccountSummary) -> String {
    match entry.provider {
        Some(_) => {
            let number = entry
                .cards
                .iter()
                .position(|c| c.id == card.id)
                .unwrap_or(0)
                + 1;
            format!("{}#{number}", entry.title())
        }
        None => entry.title(),
    }
}

/// What the command line lists and switches to: one of the pool's own
/// accounts, or an unofficial provider (Sub2api, CLIProxyAPI) with all its
/// cards, named by its configuration, for switching to any of its cards
/// points the pool's tool at the provider, whichever upstream account
/// answers.
pub(crate) struct Entry<'a> {
    /// The account's id, or the provider's configuration id.
    pub(crate) id: String,
    /// The account's label, or the provider's configuration name.
    pub(crate) name: String,
    pub(crate) email: Option<String>,
    pub(crate) cards: Vec<&'a AccountSummary>,
    /// The provider's kind ("sub2api", "cliproxyapi"); none for an account.
    pub(crate) provider: Option<String>,
}

impl<'a> Entry<'a> {
    /// The card a switch takes: the account's, or the provider's first
    /// available one, as the panel's provider card switches.
    pub(crate) fn target(&self) -> &'a AccountSummary {
        self.cards
            .iter()
            .copied()
            .find(|a| a.available)
            .unwrap_or(self.cards[0])
    }
    pub(crate) fn is_current(&self) -> bool {
        self.cards.iter().any(|a| a.is_current)
    }
    /// The entry as the user knows it.
    pub(crate) fn title(&self) -> String {
        match &self.provider {
            Some(_) => self.name.clone(),
            None => render::name(self.cards[0]),
        }
    }
}

/// The configuration a provider's card belongs to, as the core names the
/// card's refresh key (`sub2api:<provider>`, every kind alike).
pub(crate) fn provider_key(account: &AccountSummary) -> Option<&str> {
    account
        .refresh
        .as_ref()?
        .key
        .strip_prefix("sub2api:")
        .filter(|_| account.provider_kind.is_some())
}

/// The pool's providers' configuration names, by id folded to lower case.
async fn provider_names(
    app: &Arc<Application>,
    pool: Pool,
) -> std::collections::HashMap<String, String> {
    let app = app.clone();
    // Resolving Claude settings may scan directories; off the runtime.
    let listed = tokio::task::spawn_blocking(move || app.providers(pool))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    listed
        .ok()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|p| {
            let id = p["id"].as_str()?.trim().to_lowercase();
            let name = p["name"]
                .as_str()
                .map(str::trim)
                .filter(|n| !n.is_empty())?;
            Some((id, name.to_owned()))
        })
        .collect()
}

/// The cards as entries, in the cards' order: each provider where its first
/// card is.
pub(crate) fn entries<'a>(
    accounts: &'a [AccountSummary],
    names: &std::collections::HashMap<String, String>,
) -> Vec<Entry<'a>> {
    let mut entries: Vec<Entry<'a>> = vec![];
    for account in accounts {
        let Some(key) = provider_key(account) else {
            entries.push(Entry {
                id: account.id.clone(),
                name: account.label.clone(),
                email: account.email.clone(),
                cards: vec![account],
                provider: None,
            });
            continue;
        };
        if let Some(entry) = entries
            .iter_mut()
            .find(|e| e.provider.is_some() && e.id.eq_ignore_ascii_case(key))
        {
            entry.cards.push(account);
            continue;
        }
        entries.push(Entry {
            id: key.to_owned(),
            name: names
                .get(&key.trim().to_lowercase())
                .cloned()
                .unwrap_or_else(|| key.to_owned()),
            email: None,
            cards: vec![account],
            provider: account.provider_kind.clone(),
        });
    }
    entries
}

/// The cards as `--json` lists them: each provider's card also names its
/// configuration (`providerId`, `providerName`).
fn listed_json(
    accounts: &[AccountSummary],
    names: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    accounts
        .iter()
        .map(|account| {
            let mut value = serde_json::to_value(account).unwrap_or_default();
            if let (Some(key), Some(object)) = (provider_key(account), value.as_object_mut()) {
                let name = names
                    .get(&key.trim().to_lowercase())
                    .cloned()
                    .unwrap_or_else(|| key.to_owned());
                object.insert("providerId".into(), key.into());
                object.insert("providerName".into(), name.into());
            }
            value
        })
        .collect()
}

/// A browser sign-in that adds an account to the pool, finished by the
/// browser's callback to this computer or by its address pasted in.
async fn login(
    app: &Application,
    io: &mut Io,
    pool: Pool,
    workspace: Option<String>,
    browser: bool,
) -> Result<()> {
    let login = copool_core::login::Login::begin(pool, workspace).await?;
    io.err(format!(
        "Sign in to add a {} account:\n\n  {}\n",
        render::pool_name(pool),
        login.url
    ));
    if browser {
        if let Err(error) = copool_core::platform::open_url(&login.url) {
            io.err(format!(
                "Could not open a browser ({error}); open the address above yourself."
            ));
        }
    }
    io.err(format!(
        "Waiting for the sign-in. If the browser runs on another computer, paste the\n\
         address it ends on (it starts with {}) here and press Enter.",
        login.redirect()
    ));
    let mut pasted = io
        .input
        .take()
        .unwrap_or_else(|| mpsc::unbounded_channel().1);
    let mut cancel = io.cancel.clone();
    let finishing = login.finish();
    tokio::pin!(finishing);
    let mut typing = true;
    let document = loop {
        tokio::select! {
            result = &mut finishing => break result?,
            line = pasted.recv(), if typing => match line {
                Some(line) if !line.trim().is_empty() => {
                    if let Err(error) = login.complete(&line).await {
                        io.err(error);
                    }
                }
                Some(_) => {}
                // No more input: only the browser's callback is left.
                None => typing = false,
            },
            _ = Io::cancelled(&mut cancel) => {
                login.cancel();
                return Err("error.oauth.request_cancelled".into());
            }
        }
    };
    let count = app
        .import_sign_in(pool, document, login.workspace())
        .await?;
    io.out(format!(
        "Added {} to the {} pool.",
        render::count(count, "account"),
        render::pool_name(pool)
    ));
    Ok(())
}

async fn import(app: &Application, io: &Io, pool: Pool, source: ImportSource) -> Result<()> {
    let count = match source {
        ImportSource::Current => app.import_current(pool).await?,
        ImportSource::Json(content) => app.import_json(pool, &content).await?,
        // Read where the command was given, before it runs (`args::resolve`).
        ImportSource::File(_) | ImportSource::Stdin => {
            return Err("The import's file was not read".into())
        }
    };
    io.out(format!(
        "Imported {} into the {} pool.",
        render::count(count, "account"),
        render::pool_name(pool)
    ));
    Ok(())
}

async fn switch(
    app: &Arc<Application>,
    io: &Io,
    pool: Pool,
    target: SwitchTarget,
    json: bool,
) -> Result<()> {
    let names = provider_names(app, pool).await;
    let execution = match target {
        SwitchTarget::Smart => match app.smart_switch(pool).await? {
            SmartSwitchOutcome::NoTarget => return Err("No account is available".into()),
            SmartSwitchOutcome::AlreadyBest => {
                let accounts = app.accounts(pool).await?;
                let current = entries(&accounts, &names)
                    .into_iter()
                    .find(|e| e.is_current())
                    .map(|e| e.title());
                if json {
                    io.out(serde_json::json!({ "switched": false, "label": current }));
                } else {
                    io.out(format!(
                        "Already on the account with the most quota left{}.",
                        current.map(|c| format!(": {c}")).unwrap_or_default()
                    ));
                }
                return Ok(());
            }
            SmartSwitchOutcome::Switched { execution, .. } => execution,
        },
        SwitchTarget::Account(query) => {
            let accounts = app.accounts(pool).await?;
            let entries = entries(&accounts, &names);
            let entry = find_entry(&entries, &query)?;
            app.switch_account(pool, &entry.target().id).await?
        }
    };
    // Named as listed now: an account by its label, a provider by its
    // configuration's name.
    let accounts = app.accounts(pool).await?;
    let entries = entries(&accounts, &names);
    let current = entries.iter().find(|e| e.is_current());
    if json {
        let label = current.map(|e| e.title()).unwrap_or_default();
        io.out(serde_json::json!({ "switched": true, "label": label, "execution": execution }));
    } else {
        let (out, err) = render::switched(pool, current, &execution);
        for line in out {
            io.out(line);
        }
        for line in err {
            io.err(line);
        }
    }
    Ok(())
}

/// The one entry a query names: by its id or one of its cards', then its
/// email or name, then the start of its id, then a part of its email or
/// name, each tried only when the one before names none.
pub(crate) fn find_entry<'e, 'a>(entries: &'e [Entry<'a>], query: &str) -> Result<&'e Entry<'a>> {
    let query = query.trim();
    if query.is_empty() {
        return Err("Name an account by its id, email or label".into());
    }
    let folded = query.to_lowercase();
    let email = |e: &Entry| e.email.as_deref().unwrap_or_default().to_lowercase();
    let rules: [&dyn Fn(&Entry) -> bool; 4] = [
        &|e| e.id == query || e.cards.iter().any(|a| a.id == query),
        &|e| email(e) == folded || e.name.to_lowercase() == folded,
        &|e| e.id.starts_with(query),
        &|e| email(e).contains(&folded) || e.name.to_lowercase().contains(&folded),
    ];
    let matches = rules
        .iter()
        .map(|rule| entries.iter().filter(|e| rule(e)).collect::<Vec<_>>())
        .find(|matches| !matches.is_empty())
        .unwrap_or_default();
    match matches.as_slice() {
        [entry] => Ok(entry),
        [] => Err(format!(
            "No account matches \"{query}\"; `copool accounts <pool>` lists them"
        )),
        several => Err(format!(
            "\"{query}\" matches several accounts; name one by its id:\n{}",
            several
                .iter()
                .map(|e| format!("  {}  {}", e.id, e.title()))
                .collect::<Vec<_>>()
                .join("\n")
        )),
    }
}

/// The one card a query names, for what one card does (a greeting): an
/// account, a card by its id, or a provider's account as `<provider>#<n>`,
/// numbered as listed; a provider alone names its only account.
pub(crate) fn find_card<'e, 'a>(
    entries: &'e [Entry<'a>],
    query: &str,
) -> Result<(&'e Entry<'a>, &'a AccountSummary)> {
    let query = query.trim();
    for entry in entries {
        if let Some(&card) = entry.cards.iter().find(|card| card.id == query) {
            return Ok((entry, card));
        }
    }
    let entry = match find_entry(entries, query) {
        Ok(entry) => entry,
        Err(error) => {
            let Some((provider, number)) = query
                .rsplit_once('#')
                .and_then(|(name, n)| Some((name, n.parse::<usize>().ok()?)))
            else {
                return Err(error);
            };
            let entry = find_entry(entries, provider)?;
            if entry.provider.is_none() {
                return Err(error);
            }
            return match number.checked_sub(1).and_then(|n| entry.cards.get(n)) {
                Some(&card) => Ok((entry, card)),
                None => Err(format!(
                    "{} has no account #{number}: it has {}",
                    entry.title(),
                    render::count(entry.cards.len(), "account")
                )),
            };
        }
    };
    match entry.cards.as_slice() {
        [card] => Ok((entry, card)),
        cards => Err(format!(
            "{} has {}: name one as \"{}#1\" to \"{}#{}\"",
            entry.title(),
            render::count(cards.len(), "account"),
            entry.title(),
            entry.title(),
            cards.len()
        )),
    }
}

/// Starts, stops or shows the pool's API proxy. Started in the command
/// line's own process, it runs there until interrupted; in a host, it runs
/// on there, and the command ends.
async fn proxy(
    app: &Arc<Application>,
    io: Io,
    pool: Pool,
    port: Option<u16>,
    action: ProxyAction,
    place: &Place,
) -> Result<()> {
    match action {
        ProxyAction::Status => {
            show_status(&io, pool, &app.proxy_status(pool).await?);
            return Ok(());
        }
        ProxyAction::Stop => {
            let status = match place {
                Place::Host(host) => host.stop_proxy(app, pool).await?,
                Place::Own => app.stop_proxy(pool).await?,
            };
            show_status(&io, pool, &status);
            return Ok(());
        }
        ProxyAction::Deactivate => {
            let status = app.deactivate_proxy_config(pool).await?;
            io.out(format!(
                "{} uses its own login again.",
                render::tool_name(pool)
            ));
            show_status(&io, pool, &status);
            return Ok(());
        }
        ProxyAction::Start | ProxyAction::Activate => {}
    }
    if let Some(port) = port {
        let mut preferences = app.preferences()?;
        match pool {
            Pool::Codex => preferences.proxy_port = port,
            Pool::Claude => preferences.claude_proxy_port = port,
            Pool::Antigravity => preferences.antigravity_proxy_port = port,
            Pool::Grok => {}
        }
        app.save_preferences(preferences).await?;
    }
    let mut status = app.start_proxy(pool).await?;
    if action == ProxyAction::Activate {
        status = app.activate_proxy_config(pool).await?;
        io.out(format!(
            "{} now sends its requests through the pool's proxy; \
             `copool proxy {} --deactivate` points it back at its own login.",
            render::tool_name(pool),
            pool.name()
        ));
    }
    show_status(&io, pool, &status);
    match place {
        Place::Host(_) => {
            io.out(format!(
                "It runs in Copool; `copool proxy {} --stop` stops it.",
                pool.name()
            ));
            Ok(())
        }
        Place::Own => {
            if status.config_active {
                io.err(format!(
                    "{} uses this proxy only while it runs here.",
                    render::tool_name(pool)
                ));
            }
            crate::foreground(app, io, pool).await
        }
    }
}

fn show_status(io: &Io, pool: Pool, status: &ApiProxyStatus) {
    if !status.running {
        io.out(format!("{} API proxy stopped.", render::pool_name(pool)));
        if status.config_active {
            io.err(format!(
                "{} still points at it; `copool proxy {} --deactivate` points it back at its own login.",
                render::tool_name(pool),
                pool.name()
            ));
        }
        if let Some(error) = &status.last_error {
            io.err(format!("Last error: {}", render::error(error)));
        }
        return;
    }
    let base_url = status.base_url.clone().unwrap_or_else(|| {
        format!(
            "http://127.0.0.1:{}{}",
            status.port.unwrap_or_default(),
            pool.base_path()
        )
    });
    io.out(format!("{} API proxy running.", render::pool_name(pool)));
    io.out(format!("  Base URL: {base_url}"));
    if let Some(key) = &status.api_key {
        io.out(format!("  API key:  {key}"));
    }
    if let Some(label) = &status.active_account_label {
        io.out(format!("  Account in use: {label}"));
    }
    io.out(format!(
        "  {} uses it: {}",
        render::tool_name(pool),
        if status.config_active { "yes" } else { "no" }
    ));
    if status.available_accounts >= 0 {
        io.out(format!(
            "  Accounts available: {}",
            status.available_accounts
        ));
    }
    for line in render::proxy_hint(pool, &base_url) {
        io.out(format!("  {line}"));
    }
}
