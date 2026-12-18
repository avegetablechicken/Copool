use super::*;
use args::{parse, ImportSource, ProxyAction, SwitchTarget};
use commands::{entries, find_card, find_entry};
use copool_core::AccountSummary;
use std::collections::HashMap;
use std::path::PathBuf;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn os(line: &str) -> Vec<OsString> {
    line.split_whitespace().map(OsString::from).collect()
}

#[test]
fn only_its_commands_take_over_from_the_app() {
    assert!(is_command(&os("switch codex alice")));
    assert!(is_command(&os("--help")));
    assert!(!is_command(&os("")));
    assert!(!is_command(&os("-psn_0_12345")));
    assert!(!is_command(&os("--minimized")));
}

#[test]
fn reads_each_command() {
    assert_eq!(parse(&[]), Ok(Command::Help));
    assert_eq!(
        parse(&words("accounts agy --json")),
        Ok(Command::Accounts {
            pool: Pool::Antigravity,
            refresh: false,
            json: true
        })
    );
    assert_eq!(
        parse(&words("login codex --workspace=ws-1 --no-browser")),
        Ok(Command::Login {
            pool: Pool::Codex,
            workspace: Some("ws-1".into()),
            browser: false
        })
    );
    assert_eq!(
        parse(&words("login claude")),
        Ok(Command::Login {
            pool: Pool::Claude,
            workspace: None,
            browser: true
        })
    );
    assert_eq!(
        parse(&words("import grok --current")),
        Ok(Command::Import {
            pool: Pool::Grok,
            source: ImportSource::Current
        })
    );
    assert_eq!(
        parse(&words("import claude -")),
        Ok(Command::Import {
            pool: Pool::Claude,
            source: ImportSource::Stdin
        })
    );
    assert_eq!(
        parse(&words("import codex -- --odd.json")),
        Ok(Command::Import {
            pool: Pool::Codex,
            source: ImportSource::File(PathBuf::from("--odd.json"))
        })
    );
    assert_eq!(
        parse(&words("switch Claude alice@example.com")),
        Ok(Command::Switch {
            pool: Pool::Claude,
            target: SwitchTarget::Account("alice@example.com".into()),
            json: false
        })
    );
    assert_eq!(
        parse(&words("switch codex --smart --json")),
        Ok(Command::Switch {
            pool: Pool::Codex,
            target: SwitchTarget::Smart,
            json: true
        })
    );
    assert_eq!(
        parse(&words("proxy antigravity --port 8790")),
        Ok(Command::Proxy {
            pool: Pool::Antigravity,
            port: Some(8790),
            action: ProxyAction::Start
        })
    );
    assert_eq!(
        parse(&words("proxy claude --stop")),
        Ok(Command::Proxy {
            pool: Pool::Claude,
            port: None,
            action: ProxyAction::Stop
        })
    );
    assert_eq!(
        parse(&words("proxy agy --activate --port 8790")),
        Ok(Command::Proxy {
            pool: Pool::Antigravity,
            port: Some(8790),
            action: ProxyAction::Activate
        })
    );
    assert_eq!(
        parse(&words("proxy claude --deactivate")),
        Ok(Command::Proxy {
            pool: Pool::Claude,
            port: None,
            action: ProxyAction::Deactivate
        })
    );
    assert_eq!(
        parse(&words("proxy codex --status")),
        Ok(Command::Proxy {
            pool: Pool::Codex,
            port: None,
            action: ProxyAction::Status
        })
    );
}

#[test]
fn refuses_what_it_cannot_do() {
    for line in [
        "accounts",
        "accounts bard",
        "accounts codex extra",
        "accounts codex --bogus",
        "login claude --workspace ws-1",
        "login codex --workspace",
        "import codex",
        "import codex --current a.json",
        "import codex a.json b.json",
        "switch codex",
        "switch codex alice --smart",
        "switch codex --json --json alice",
        "proxy grok",
        "proxy codex --port 0",
        "proxy codex --port http",
        "proxy codex --stop --status",
        "proxy codex --stop --port 9000",
        "proxy codex --activate --deactivate",
        "proxy codex --deactivate --port 9000",
        "proxy grok --activate",
        "refresh codex a b",
        "renew codex",
        "renew codex a b",
        "greet codex",
        "greet grok alice",
        "greet antigravity alice --own --third-party",
        "completion",
        "completion bash",
        "completion zsh zsh",
        "frobnicate",
    ] {
        assert!(parse(&words(line)).is_err(), "{line}");
    }
}

#[test]
fn completes_every_command_and_option_it_takes() {
    assert_eq!(parse(&words("completion zsh")), Ok(Command::Completion));
    assert!(is_command(&os("completion zsh")));
    let script = zsh_completion();
    assert!(script.starts_with("#compdef copool copool-desktop\n"));
    assert!(!script.contains('\r'));
    for command in COMMANDS.iter().filter(|word| !word.starts_with('-')) {
        assert!(
            script.contains(&format!("'{command}:"))
                || script.contains(&format!("\"{command}:"))
                || script.contains(&format!("({command}|"))
                || script.contains(&format!("|{command})")),
            "{command}"
        );
    }
    let options = args::HELP
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .filter(|word| word.starts_with("--") && word.len() > 2);
    for option in options {
        assert!(
            script.contains(&format!("{option}[")) || script.contains(&format!("{option}=[")),
            "{option}"
        );
    }
}

pub(super) fn account(id: &str, label: &str, email: Option<&str>) -> AccountSummary {
    AccountSummary {
        display_status: String::new(),
        workspace_status: String::new(),
        source_tag: None,
        team_name: None,
        available: true,
        proxy_url: String::new(),
        id: id.into(),
        label: label.into(),
        email: email.map(str::to_owned),
        account_id: id.into(),
        plan_type: None,
        added_at: 0,
        updated_at: 0,
        usage: None,
        usage_error: None,
        is_current: false,
        awaiting_first_request: false,
        token_expires_at: None,
        renewal: None,
        next_refresh_at: None,
        outdated_sub2api_version: None,
        provider_kind: None,
        tags: Default::default(),
        refresh: None,
        display: None,
    }
}

#[test]
fn finds_the_one_account_a_query_names() {
    let accounts = vec![
        account("codex-a1", "Alice", Some("alice@example.com")),
        account("codex-a2", "Work", Some("bob@example.com")),
        account("codex-b1", "Work", Some("carol@example.com")),
    ];
    let entries = entries(&accounts, &HashMap::new());
    let id = |query: &str| find_entry(&entries, query).map(|e| e.target().id.clone());
    assert_eq!(id("codex-a2"), Ok("codex-a2".into()));
    assert_eq!(id("ALICE@example.com"), Ok("codex-a1".into()));
    assert_eq!(id("alice"), Ok("codex-a1".into()));
    assert_eq!(id("codex-b"), Ok("codex-b1".into()));
    assert!(id("work").unwrap_err().contains("several"));
    assert!(id("codex-a").unwrap_err().contains("several"));
    assert_eq!(id("carol"), Ok("codex-b1".into()));
    assert!(id("example.com").unwrap_err().contains("several"));
    assert!(id("dave").unwrap_err().contains("No account"));
    assert!(id(" ").is_err());
}

#[test]
fn lists_accounts_with_their_usage() {
    let mut current = account("claude-1", "Alice", Some("alice@example.com"));
    current.is_current = true;
    current.usage = Some(
        serde_json::from_value(serde_json::json!({
            "fetchedAt": 0, "planType": null,
            "fiveHour": { "usedPercent": 25.0, "windowSeconds": 18000, "resetAt": 1_000 + 7_500 },
            "oneWeek": null,
        }))
        .unwrap(),
    );
    let mut waiting = account("claude-2", "bob@example.com", Some("bob@example.com"));
    waiting.awaiting_first_request = true;
    let accounts = [current, waiting];
    let text = render::accounts(
        Pool::Claude,
        &entries(&accounts, &HashMap::new()),
        true,
        1_000,
    );
    assert_eq!(
        text,
        "* Alice <alice@example.com>\n    5h 75% left, resets in 2h 5m\n  \
         bob@example.com\n    waiting for a first refresh (`copool accounts claude --refresh`)\n"
    );
    assert!(!text.contains("id:"), "{text}");
    assert!(render::accounts(Pool::Grok, &[], true, 0).contains("copool login grok"));
}

/// A card of the unofficial provider `provider`, whose upstream account
/// `email` is.
fn provider_card(provider: &str, number: i64, email: &str) -> AccountSummary {
    let mut card = account(&format!("sub2api-{provider}-{number}"), email, Some(email));
    card.provider_kind = Some("sub2api".into());
    card.refresh = Some(copool_core::CardRefreshSummary {
        key: format!("sub2api:{provider}"),
        seconds: 300,
    });
    card
}

#[test]
fn a_provider_is_listed_and_switched_to_by_its_configuration() {
    let mut first = provider_card("gw", 1, "upstream-a@example.com");
    first.available = false;
    let mut second = provider_card("gw", 2, "upstream-b@example.com");
    second.is_current = true;
    let accounts = vec![
        account("own-1", "Alice", Some("alice@example.com")),
        first,
        second,
        provider_card("other", 7, "upstream-c@example.com"),
    ];
    let names = HashMap::from([("gw".to_owned(), "Team Gateway".to_owned())]);
    let entries = entries(&accounts, &names);
    assert_eq!(
        entries.iter().map(|e| e.title()).collect::<Vec<_>>(),
        ["Alice <alice@example.com>", "Team Gateway", "other"]
    );
    // A switch to the provider takes its first available card.
    let target = |query: &str| find_entry(&entries, query).map(|e| e.target().id.clone());
    assert_eq!(target("team gateway"), Ok("sub2api-gw-2".into()));
    assert_eq!(target("gw"), Ok("sub2api-gw-2".into()));
    assert_eq!(target("sub2api-gw-1"), Ok("sub2api-gw-2".into()));
    // Upstream accounts are not what a switch names.
    assert!(target("upstream-a").is_err());
    let text = render::accounts(Pool::Codex, &entries, true, 0);
    assert!(
        text.contains(
            "* Team Gateway  [Sub2api, 2 accounts]\n    #1 unavailable\n    #2 no usage yet\n"
        ),
        "{text}"
    );
    assert!(!text.contains("id:"), "{text}");
    assert!(!text.contains("upstream-"), "{text}");
}

#[test]
fn reads_refresh_renew_and_greet() {
    assert_eq!(
        parse(&words("refresh codex")),
        Ok(Command::Refresh {
            pool: Pool::Codex,
            account: None,
            json: false
        })
    );
    assert_eq!(
        parse(&words("refresh claude alice --json")),
        Ok(Command::Refresh {
            pool: Pool::Claude,
            account: Some("alice".into()),
            json: true
        })
    );
    assert_eq!(
        parse(&words("renew agy alice")),
        Ok(Command::Renew {
            pool: Pool::Antigravity,
            account: "alice".into()
        })
    );
    assert_eq!(
        parse(&words("greet antigravity alice --third-party --no-wait")),
        Ok(Command::Greet {
            pool: Pool::Antigravity,
            account: "alice".into(),
            third_party: Some(true),
            wait: false
        })
    );
    assert_eq!(
        parse(&words("greet codex alice")),
        Ok(Command::Greet {
            pool: Pool::Codex,
            account: "alice".into(),
            third_party: None,
            wait: true
        })
    );
    assert!(matches!(
        parse(&words("greet claude alice --own")),
        Ok(Command::Greet {
            third_party: Some(false),
            ..
        })
    ));
}

#[test]
fn a_greeting_names_one_card() {
    let accounts = vec![
        account("own-1", "Alice", Some("alice@example.com")),
        provider_card("gw", 1, "upstream-a@example.com"),
        provider_card("gw", 2, "upstream-b@example.com"),
        provider_card("solo", 5, "upstream-c@example.com"),
    ];
    let names = HashMap::from([("gw".to_owned(), "Team Gateway".to_owned())]);
    let entries = entries(&accounts, &names);
    let card = |query: &str| find_card(&entries, query).map(|(_, card)| card.id.clone());
    assert_eq!(card("alice"), Ok("own-1".into()));
    // A provider's account by its number as listed, or its card's id.
    assert_eq!(card("Team Gateway#2"), Ok("sub2api-gw-2".into()));
    assert_eq!(card("gw#1"), Ok("sub2api-gw-1".into()));
    assert_eq!(card("sub2api-gw-2"), Ok("sub2api-gw-2".into()));
    // A provider with one account names it.
    assert_eq!(card("solo"), Ok("sub2api-solo-5".into()));
    // With more, the provider alone names none, nor does a number it lacks.
    let several = card("Team Gateway").unwrap_err();
    assert!(
        several.contains("\"Team Gateway#1\" to \"Team Gateway#2\""),
        "{several}"
    );
    assert!(card("gw#3").unwrap_err().contains("no account #3"));
    assert!(card("gw#0").is_err());
    // A number names only a provider's account.
    assert!(card("alice#1").is_err());
}

#[test]
fn a_switch_says_alike_what_the_tool_now_uses() {
    use copool_core::{platform::SyncAgent, AgentSyncOutcome, SwitchExecution};
    let mut gateway = provider_card("gw", 1, "upstream-a@example.com");
    gateway.is_current = true;
    let accounts = vec![account("own-1", "", Some("alice@example.com")), gateway];
    let names = HashMap::from([("gw".to_owned(), "Team Gateway".to_owned())]);
    let entries = entries(&accounts, &names);
    let synced = |agent| AgentSyncOutcome { agent, error: None };
    let to_account = SwitchExecution {
        agent_sync: vec![
            synced(SyncAgent::Opencode),
            AgentSyncOutcome {
                agent: SyncAgent::Pi,
                error: Some("disk full".into()),
            },
            synced(SyncAgent::Omp),
        ],
        ..SwitchExecution::default()
    };
    assert_eq!(
        render::switched(Pool::Codex, Some(&entries[0]), &to_account),
        (
            vec![
                "Switched the Codex pool to the account alice@example.com.".to_owned(),
                "Synced the login to OpenCode and omp.".to_owned(),
            ],
            vec!["Could not sync the login to Pi: disk full".to_owned()],
        )
    );
    let to_provider = SwitchExecution {
        provider: Some("Team Gateway".into()),
        ..SwitchExecution::default()
    };
    assert_eq!(
        render::switched(Pool::Codex, Some(&entries[1]), &to_provider).0,
        ["Switched the Codex pool to the provider Team Gateway (Sub2api)."]
    );
    assert_eq!(
        render::switched(Pool::Claude, Some(&entries[1]), &to_provider).0,
        ["Switched the Claude Code pool to the provider Team Gateway (Sub2api); restart Claude Code to use it."]
    );
    assert_eq!(
        render::switched(Pool::Antigravity, Some(&entries[0]), &SwitchExecution::default()).0,
        ["Switched the Antigravity pool to the account alice@example.com; restart Antigravity to use it."]
    );
}

#[test]
fn names_errors_as_the_app_does() {
    assert_eq!(
        render::error("error.oauth.request_cancelled"),
        "Sign-in was cancelled"
    );
    assert_eq!(render::error("error.no.such.key"), "error.no.such.key");
    assert_eq!(render::error("Account not found"), "Account not found");
}

#[test]
fn reads_an_import_where_it_is_given() {
    let dir = std::env::temp_dir().join(format!("copool-cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("logins.json");
    std::fs::write(&file, "{\"a\":1}").unwrap();
    let import = |source| Command::Import {
        pool: Pool::Codex,
        source,
    };
    assert_eq!(
        args::resolve(import(ImportSource::File(file.clone()))),
        Ok(import(ImportSource::Json("{\"a\":1}".into())))
    );
    assert_eq!(
        args::resolve(import(ImportSource::Current)),
        Ok(import(ImportSource::Current))
    );
    assert!(args::resolve(import(ImportSource::File(dir.clone()))).is_err());
    assert!(args::resolve(import(ImportSource::File(dir.join("missing.json")))).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_command_survives_forwarding() {
    for line in [
        "accounts codex --refresh",
        "login codex --workspace ws-1",
        "switch claude --smart --json",
        "switch grok alice",
        "proxy antigravity --port 8790",
        "proxy codex --stop",
        "proxy claude --activate",
        "proxy codex --deactivate",
        "import codex --current",
    ] {
        let command = parse(&words(line)).unwrap();
        assert_eq!(clone(&command), command, "{line}");
    }
}

#[test]
fn a_data_directory_too_deep_for_a_socket_listens_elsewhere() {
    let short = std::path::Path::new("/Users/someone/Library/Application Support/CopoolRust");
    assert_eq!(ipc::socket(short), short.join("cli.sock"));
    let deep = std::path::PathBuf::from(format!("/tmp/{}", "d".repeat(120)));
    let elsewhere = ipc::socket(&deep);
    assert!(elsewhere.as_os_str().len() < 104, "{elsewhere:?}");
    assert!(!elsewhere.starts_with(&deep));
    assert_eq!(elsewhere, ipc::socket(&deep));
    assert_ne!(elsewhere, ipc::socket(&deep.join("other")));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn forwarded_commands_run_in_the_process_holding_the_data_directory() {
    struct NoSecrets;
    impl copool_core::credentials::SecretStore for NoSecrets {
        fn get(&self, _: &str) -> std::result::Result<Option<String>, String> {
            Ok(None)
        }
        fn set(&self, _: &str, _: &str) -> std::result::Result<(), String> {
            Ok(())
        }
        fn remove(&self, _: &str) -> std::result::Result<(), String> {
            Ok(())
        }
    }
    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<(Pool, bool)>>);
    impl Host for Recorder {
        fn changed(&self, pool: Pool, accounts: bool) {
            self.0.lock().unwrap().push((pool, accounts));
        }
    }
    let dir = std::env::temp_dir().join(format!("copool-ipc-{}", std::process::id()));
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    // A former holder's socket file is replaced.
    std::fs::write(ipc::socket(&data_dir), "").unwrap();
    let paths = copool_core::Paths {
        data_dir: data_dir.clone(),
        codex_auth: dir.join("codex").join("auth.json"),
    };
    let app = Application::open_with_secrets(paths, Arc::new(NoSecrets))
        .unwrap()
        .into_shared();
    let host = Arc::new(Recorder::default());
    let serving = tokio::spawn(serve(app.clone(), host.clone()));
    let command = |line: &str| parse(&words(line)).unwrap();
    let mut code = None;
    for _ in 0..200 {
        code = ipc::forward(&data_dir, command("accounts codex")).await;
        if code.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(code, Some(0));
    assert_eq!(
        ipc::forward(&data_dir, command("switch codex nobody")).await,
        Some(1)
    );
    assert_eq!(
        ipc::forward(&data_dir, command("proxy codex --status")).await,
        Some(0)
    );
    let import = Command::Import {
        pool: Pool::Codex,
        source: ImportSource::Json("not json".into()),
    };
    assert_eq!(ipc::forward(&data_dir, import).await, Some(1));
    // Only mutating commands notify the host; read-only `accounts` and
    // `proxy --status` do not.
    assert_eq!(host.0.lock().unwrap().as_slice(), &[(Pool::Codex, false)]);
    // Nothing holds another directory: the command line opens it itself.
    assert_eq!(
        ipc::forward(&dir.join("elsewhere"), command("accounts codex")).await,
        None
    );
    serving.abort();
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn accounts_render_shows_when_usage_was_updated() {
    let mut card = account("acc-1", "alice@example.com", Some("alice@example.com"));
    card.usage = Some(
        serde_json::from_value(serde_json::json!({
            "fetchedAt": 1_000,
            "planType": null,
            "fiveHour": { "usedPercent": 20.0, "windowSeconds": 18_000, "resetAt": 4_600 },
            "oneWeek": null,
        }))
        .unwrap(),
    );
    let names = HashMap::new();
    let cards = [card];
    let list = entries(&cards, &names);
    let just_now = render::accounts(Pool::Codex, &list, true, 1_005);
    assert!(
        just_now.contains("5h 80% left, resets in 59m (updated just now)"),
        "{just_now}"
    );
    let later = render::accounts(Pool::Codex, &list, true, 1_180);
    assert!(later.contains("(updated 3m ago)"), "{later}");
}

#[test]
fn accounts_render_matches_gui_fable_monthly_third_party_credits_and_resets() {
    let mut claude = account("claude-1", "alice@example.com", Some("alice@example.com"));
    claude.usage = Some(
        serde_json::from_value(serde_json::json!({
            "fetchedAt": 1_000,
            "planType": "max_20x",
            "fiveHour": { "usedPercent": 10.0, "windowSeconds": 18_000, "resetAt": 4_600 },
            "oneWeek": { "usedPercent": 20.0, "windowSeconds": 604_800, "resetAt": 90_000 },
            "fableOneWeek": { "usedPercent": 35.0, "windowSeconds": 604_800, "resetAt": 90_000 },
            "credits": { "hasCredits": true, "unlimited": false, "balance": "$40.00", "usedDollars": 10.0, "used": "$10.00" },
            "resetGrants": [
                { "count": 1, "kind": "full", "expiresAt": 50_000 },
                { "count": 2, "kind": "fable", "expiresAt": 60_000 },
                { "count": 1, "kind": "full", "expiresAt": 500 }
            ]
        }))
        .unwrap(),
    );
    let cards = [claude];
    let list = entries(&cards, &HashMap::new());
    let remaining_text = render::accounts(Pool::Claude, &list, true, 1_005);
    assert!(
        remaining_text.contains("Fable 65% left"),
        "{remaining_text}"
    );
    assert!(
        remaining_text.contains("credits: $40.00 left · resets: 3 (1 full, 2 fable)"),
        "{remaining_text}"
    );
    let used_text = render::accounts(Pool::Claude, &list, false, 1_005);
    assert!(used_text.contains("Fable 35% used"), "{used_text}");
    assert!(used_text.contains("credits: $10.00 used"), "{used_text}");

    let mut codex = account("codex-1", "free@example.com", Some("free@example.com"));
    codex.usage = Some(
        serde_json::from_value(serde_json::json!({
            "fetchedAt": 1_000,
            "planType": "free",
            "oneMonth": { "usedPercent": 25.0, "windowSeconds": 2_592_000, "resetAt": 90_000 },
            "credits": { "hasCredits": true, "unlimited": false, "balance": "12.4" },
            "remainingResetCount": 2
        }))
        .unwrap(),
    );
    let codex_cards = [codex];
    let codex_text = render::accounts(
        Pool::Codex,
        &entries(&codex_cards, &HashMap::new()),
        true,
        1_005,
    );
    assert!(codex_text.contains("month 75% left"), "{codex_text}");
    assert!(
        codex_text.contains("credits: 12 · resets: 2"),
        "{codex_text}"
    );

    let mut agy = account("agy-1", "dev@example.com", Some("dev@example.com"));
    agy.usage = Some(
        serde_json::from_value(serde_json::json!({
            "fetchedAt": 1_000,
            "planType": "pro",
            "fiveHour": { "usedPercent": 15.0, "windowSeconds": 18_000, "resetAt": 4_600 },
            "thirdPartyFiveHour": { "usedPercent": 40.0, "windowSeconds": 18_000, "resetAt": 4_600 }
        }))
        .unwrap(),
    );
    let agy_cards = [agy];
    let agy_text = render::accounts(
        Pool::Antigravity,
        &entries(&agy_cards, &HashMap::new()),
        true,
        1_005,
    );
    assert!(
        agy_text.contains("5h 85% left, resets in 59m · Claude: 5h 60% left, resets in 59m"),
        "{agy_text}"
    );
}
