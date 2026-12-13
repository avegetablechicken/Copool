use super::http_fixture::serve;
use crate::usage::*;
use crate::Pool;
use axum::http::StatusCode;
use std::sync::Arc;

#[tokio::test]
async fn redirected_usage_connection_failure_is_reported_and_keeps_previous_usage() {
    use axum::http::{HeaderMap, HeaderValue};
    use serde_json::json;
    let (_dir, app) = super::fixture();
    // Reserve an ephemeral port, then close it to simulate an unavailable relay.
    let unavailable = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let destination = format!("http://{}", unavailable.local_addr().unwrap());
    drop(unavailable);
    let target = destination.clone();
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let state = failing.clone();
    let server = super::http_fixture::serve_headers(move |r| {
        if state.load(std::sync::atomic::Ordering::SeqCst) {
            let mut headers = HeaderMap::new();
            headers.insert("location", HeaderValue::from_str(&format!("{target}{}", r.path)).unwrap());
            (StatusCode::TEMPORARY_REDIRECT, headers, String::new())
        } else {
            (StatusCode::OK, HeaderMap::new(), json!({"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":25,"limit_window_seconds":18000}}}).to_string())
        }
    }).await;
    std::fs::create_dir_all(app.codex_config_path().parent().unwrap()).unwrap();
    std::fs::write(
        app.codex_config_path(),
        format!("chatgpt_base_url = {:?}\n", server.base),
    )
    .unwrap();
    let mut account = super::stored("relay-account", "fixture-user", "fixture-workspace");
    let previous = json!({"fetchedAt":1,"fiveHour":{"usedPercent":10,"windowSeconds":18000}});
    account["usage"] = previous;
    super::save_fixture(&app, json!({"accounts":[account]}));
    let error = app
        .refresh_usage(Pool::Codex, "relay-account")
        .await
        .unwrap_err();
    assert!(error.contains(&server.base), "{error}");
    // The connection's failure, in the HTTP client's words: the system's
    // own ("Connection refused") are in the system's language on Windows.
    assert!(error.contains("tcp connect error"), "{error}");
    let cards = app.accounts(Pool::Codex).await.unwrap();
    assert_eq!(cards[0].usage_error.as_deref(), Some(error.as_str()));
    assert_eq!(cards[0].usage.as_ref().unwrap().fetched_at, 1);
    assert_eq!(
        cards[0]
            .usage
            .as_ref()
            .unwrap()
            .five_hour
            .as_ref()
            .unwrap()
            .used_percent,
        10.
    );
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    app.refresh_usage(Pool::Codex, "relay-account")
        .await
        .unwrap();
    let cards = app.accounts(Pool::Codex).await.unwrap();
    assert!(cards[0].usage_error.is_none());
    assert_eq!(
        cards[0]
            .usage
            .as_ref()
            .unwrap()
            .five_hour
            .as_ref()
            .unwrap()
            .used_percent,
        25.
    );
}

#[test]
fn account_usage_endpoints_are_official() {
    // Without a chatgpt_base_url the endpoints are the official ones; the
    // configured value is read from ~/.codex, so the test passes it in.
    assert_eq!(
        usage_urls(&chatgpt_base_origin(None)),
        vec![
            "https://chatgpt.com/backend-api/wham/usage",
            "https://chatgpt.com/wham/usage",
            "https://chatgpt.com/api/codex/usage",
        ]
    );
}

#[test]
fn configured_chatgpt_base_url_does_not_fall_back_to_official_endpoints() {
    for scheme in ["http", "https"] {
        for host in ["127.0.0.1", "localhost", "[::1]", "relay.example.test"] {
            let origin = format!("{scheme}://{host}:8787");
            assert_eq!(
                usage_urls(&chatgpt_base_origin(Some(&format!(
                    "{origin}/backend-api/"
                )))),
                vec![
                    format!("{origin}/backend-api/wham/usage"),
                    format!("{origin}/api/codex/usage"),
                ]
            );
        }
    }
}

#[test]
fn only_the_top_level_chatgpt_base_url_is_the_setting() {
    let config = "model = \"gpt-5\"\nchatgpt_base_url = 'http://127.0.0.1:8787/backend-api' # relay\n[profiles.work]\nchatgpt_base_url = \"https://work.invalid\"\n";
    assert_eq!(
        chatgpt_base_url_in(config).as_deref(),
        Some("http://127.0.0.1:8787/backend-api")
    );
    assert_eq!(
        chatgpt_base_url_in("[profiles.work]\nchatgpt_base_url = \"https://work.invalid\"\n"),
        None
    );
    assert_eq!(
        chatgpt_base_url_in("chatgpt_base_url_extra = \"x\"\n"),
        None
    );
}

/// Usage, workspaces and the proxy follow the Codex configuration Copool
/// uses (CODEX_HOME or COPOOL_CODEX_AUTH_FILE), not ~/.codex.
#[test]
fn every_codex_request_reads_the_configuration_copool_uses() {
    let dir = tempfile::tempdir().unwrap();
    let app = crate::Application::open(crate::Paths {
        data_dir: dir.path().join("data"),
        codex_auth: dir.path().join("codex/auth.json"),
    })
    .unwrap();
    let config = dir.path().join("codex/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        "chatgpt_base_url = \"https://127.0.0.1:8787/backend-api/\"\n[profiles.work]\nchatgpt_base_url = \"https://work.invalid\"\n",
    )
    .unwrap();
    let configured = "https://127.0.0.1:8787/backend-api";
    let network = crate::codex::api::Network {
        codex_config: config.clone(),
    };
    assert_eq!(network.origin(), configured);
    assert_eq!(
        app.proxy_storage(Pool::Codex).upstream_base_url.as_deref(),
        Some(configured)
    );
    // Without a setting both use the official origin, never ~/.codex.
    std::fs::write(&config, "model = \"gpt-5\"\n").unwrap();
    assert_eq!(network.origin(), "https://chatgpt.com");
    assert_eq!(
        app.proxy_storage(Pool::Codex).upstream_base_url.as_deref(),
        Some("https://chatgpt.com")
    );
}

#[tokio::test]
async fn codex_usage_fallback_uses_original_headers_and_official_reset_path() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    let server = serve(move |r| {
        seen.lock().unwrap().push(r.path.clone());
        assert_eq!(r.headers["authorization"], "Bearer fixture-account-token");
        assert_eq!(r.headers["chatgpt-account-id"], "fixture-account");
        assert_eq!(r.headers["accept"], "application/json");
        if r.path == "/api/codex/usage" {
            assert_eq!(r.headers["user-agent"], "codex-tools-swift/0.1");
            (StatusCode::OK, r#"{"plan_type":"plus"}"#.into())
        } else if r.path == "/backend-api/wham/rate-limit-reset-credits" {
            assert_eq!(r.headers["openai-beta"], "codex-1");
            assert_eq!(r.headers["originator"], "Codex Desktop");
            (StatusCode::OK, r#"{"available_count":4}"#.into())
        } else {
            (StatusCode::NOT_FOUND, "{}".into())
        }
    })
    .await;
    let usage = fetch_usage_from_urls(
        &background_client("").unwrap(),
        &[format!("{}/api/codex/usage", server.base)],
        "fixture-account-token",
        "fixture-account",
    )
    .await
    .unwrap();
    assert_eq!(usage.remaining_reset_count, Some(4));
    assert_eq!(
        *requests.lock().unwrap(),
        vec![
            "/api/codex/usage",
            "/backend-api/wham/rate-limit-reset-credits"
        ]
    );
}

type Window = Option<(f64, i64, Option<i64>)>;

/// Five-hour and weekly windows, as `(used percent, duration, reset)`.
fn windows(body: serde_json::Value) -> (Window, Window) {
    let usage = parse_payload(body, 0).unwrap();
    let view = |w: Option<crate::models::UsageWindow>| {
        w.map(|w| (w.used_percent, w.window_seconds, w.reset_at))
    };
    (view(usage.five_hour), view(usage.one_week))
}

#[test]
fn usage_windows_are_classified_by_duration() {
    let five =
        serde_json::json!({"used_percent": 10, "limit_window_seconds": 18000, "reset_at": 100});
    let week =
        serde_json::json!({"used_percent": 20, "limit_window_seconds": 604800, "reset_at": 200});
    let expected = (
        Some((10., 18000, Some(100))),
        Some((20., 604800, Some(200))),
    );
    assert_eq!(
        windows(
            serde_json::json!({"rate_limit": {"primary_window": five, "secondary_window": week}})
        ),
        expected
    );
    // The slots do not decide a window of known duration.
    assert_eq!(
        windows(
            serde_json::json!({"rate_limit": {"primary_window": week, "secondary_window": five}})
        ),
        expected
    );
}

#[test]
fn a_sole_weekly_limit_leaves_the_five_hour_window_empty() {
    assert_eq!(
        windows(serde_json::json!({"rate_limit": {
            "primary_window": {"used_percent": 38, "limit_window_seconds": 604800, "reset_at": 300},
            "secondary_window": null
        }})),
        (None, Some((38., 604800, Some(300))))
    );
}

#[test]
fn codex_spark_limits_do_not_stand_in_for_the_account_windows() {
    assert_eq!(
        windows(serde_json::json!({
            "rate_limit": {"primary_window": {"used_percent": 38, "limit_window_seconds": 604800, "reset_at": 300}},
            "additional_rate_limits": [{
                "limit_name": "GPT-5.3-Codex-Spark",
                "rate_limit": {"primary_window": {"used_percent": 0, "limit_window_seconds": 18000, "reset_at": 400}}
            }]
        })),
        (None, Some((38., 604800, Some(300))))
    );
}

#[test]
fn free_plan_monthly_window_is_classified_and_other_durations_are_ignored() {
    let usage = parse_payload(
        serde_json::json!({"plan_type": "free", "rate_limit": {
            "primary_window": {"used_percent": 40, "limit_window_seconds": 2592000, "reset_at": 600},
            "secondary_window": {"used_percent": 30, "limit_window_seconds": 86400, "reset_at": 700}
        }}),
        0,
    )
    .unwrap();
    assert!(usage.five_hour.is_none());
    assert!(usage.one_week.is_none());
    let month = usage.one_month.as_ref().unwrap();
    assert_eq!(
        (month.used_percent, month.window_seconds, month.reset_at),
        (40., 2592000, Some(600))
    );
    assert_eq!(usage.five_hour_remaining(), Some(100.));
}

#[test]
fn stored_windows_migrate_monthly_and_drop_other_durations() {
    let window = |window_seconds| crate::models::UsageWindow {
        clock_offset_seconds: None,
        used_percent: 63.,
        window_seconds,
        reset_at: Some(1),
    };
    let stored = |five, week| {
        crate::models::UsageSnapshot {
            remaining_reset_count: None,
            resets_last_confirmed_at: None,
            reset_expiries: Vec::new(),
            reset_grants: Vec::new(),
            fetched_at: 0,
            plan_type: None,
            five_hour: Some(window(five)),
            one_week: Some(window(week)),
            one_month: None,
            credits: None,
            third_party_five_hour: None,
            third_party_one_week: None,
            fable_one_week: None,
        }
        .with_matching_windows()
    };
    let shown = |u: crate::models::UsageSnapshot| {
        (
            u.five_hour.is_some(),
            u.one_week.is_some(),
            u.one_month.is_some(),
        )
    };
    // Earlier versions copied the weekly window into the five-hour slot, or
    // a free plan's 30-day window into either.
    assert_eq!(shown(stored(604800, 604800)), (false, true, false));
    assert_eq!(shown(stored(2592000, 2592000)), (false, false, true));
    assert_eq!(shown(stored(86400, 86400)), (false, false, false));
    assert_eq!(shown(stored(18000, 604800)), (true, true, false));
    assert_eq!(shown(stored(0, 0)), (true, true, false));
}

#[test]
fn windows_without_a_duration_keep_their_slots() {
    assert_eq!(
        windows(serde_json::json!({"rate_limit": {
            "primary_window": {"used_percent": 11, "reset_at": 500},
            "secondary_window": {"used_percent": 22}
        }})),
        (Some((11., 0, Some(500))), Some((22., 0, None)))
    );
}

#[test]
fn a_missing_five_hour_window_counts_as_no_five_hour_limit() {
    let usage = |five: Option<f64>, week: Option<f64>| crate::models::UsageSnapshot {
        remaining_reset_count: None,
        resets_last_confirmed_at: None,
        reset_expiries: Vec::new(),
        reset_grants: Vec::new(),
        fetched_at: 0,
        plan_type: None,
        five_hour: five.map(|used_percent| crate::models::UsageWindow {
            clock_offset_seconds: None,
            used_percent,
            window_seconds: 18000,
            reset_at: None,
        }),
        one_week: week.map(|used_percent| crate::models::UsageWindow {
            clock_offset_seconds: None,
            used_percent,
            window_seconds: 604800,
            reset_at: None,
        }),
        one_month: None,
        credits: None,
        third_party_five_hour: None,
        third_party_one_week: None,
        fable_one_week: None,
    };
    assert_eq!(usage(Some(60.), Some(20.)).five_hour_remaining(), Some(40.));
    assert_eq!(usage(None, Some(20.)).five_hour_remaining(), Some(100.));
    assert_eq!(usage(None, None).five_hour_remaining(), None);
}

#[tokio::test]
async fn empty_plus_window_is_confirmed_once_on_the_same_endpoint() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for mode in ["idle", "active", "used", "failed", "malformed", "not-empty"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let first_reset = crate::utils::now_unix_seconds() + 18000;
        let server = serve(move |r| {
            if r.path != "/backend-api/wham/usage" {
                return (StatusCode::NOT_FOUND, "{}".into());
            }
            let n = count.fetch_add(1, Ordering::SeqCst);
            assert_eq!(r.headers["authorization"], "Bearer fixture-token");
            assert_eq!(r.headers["chatgpt-account-id"], "fixture-account");
            if n > 0 {
                assert_eq!(r.headers["cache-control"], "no-cache");
                if mode == "failed" {
                    return (StatusCode::TOO_MANY_REQUESTS, "{}".into());
                }
                if mode == "malformed" {
                    return (StatusCode::OK, "not json".into());
                }
            }
            let reset = if mode == "idle" || mode == "used" {
                crate::utils::now_unix_seconds() + 18000
            } else {
                first_reset
            };
            let used = if mode == "not-empty" || (mode == "used" && n > 0) { 1 } else { 0 };
            (StatusCode::OK, serde_json::json!({
                "plan_type": "plus",
                "rate_limit": {"primary_window": {
                    "used_percent": used, "limit_window_seconds": 18000, "reset_at": reset
                }, "secondary_window": {
                    "used_percent": 12, "limit_window_seconds": 604800, "reset_at": first_reset + 604800
                }}
            }).to_string())
        }).await;
        let snapshot = fetch_usage_from_urls(
            &background_client("").unwrap(),
            &[format!("{}/backend-api/wham/usage", server.base)],
            "fixture-token",
            "fixture-account",
        )
        .await
        .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            if mode == "not-empty" { 1 } else { 2 },
            "{mode}"
        );
        let window = snapshot.five_hour.unwrap();
        assert_eq!(window.reset_at.is_none(), mode == "idle", "{mode}");
        assert_eq!(
            window.used_percent,
            if mode == "used" || mode == "not-empty" {
                1.0
            } else {
                0.0
            }
        );
        assert_eq!(
            snapshot.one_week.unwrap().reset_at,
            Some(first_reset + 604800)
        );
    }
}

#[tokio::test]
async fn explicit_codex_greeting_sends_without_usage_preflight_or_reset_shortcut() {
    use serde_json::json;
    for (plan, succeeds) in [("plus", true), ("pro", true), ("pro", false)] {
        let (_dir, app) = super::fixture();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let server = serve(move |r| {
            seen.lock().unwrap().push((r.method.clone(), r.path.clone()));
            assert_eq!(r.headers["chatgpt-account-id"], "greeting-workspace");
            if r.path == "/backend-api/codex/models" {
                let models = json!({"models": [{"slug": "gpt-5.6-luna", "supported_in_api": true}]});
                return (StatusCode::OK, models.to_string());
            }
            assert_eq!(r.path, "/backend-api/codex/responses", "no usage preflight");
            let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            assert_eq!(body["input"][0]["content"][0]["text"], "Hi");
            if succeeds {
                (StatusCode::OK, "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n".into())
            } else {
                (StatusCode::TOO_MANY_REQUESTS, "rate limited".into())
            }
        }).await;
        std::fs::create_dir_all(app.codex_config_path().parent().unwrap()).unwrap();
        std::fs::write(
            app.codex_config_path(),
            format!("chatgpt_base_url = {:?}\n", server.base),
        )
        .unwrap();
        let mut account = super::stored("greeting", "fixture-user", "greeting-workspace");
        account["plan"] = json!(plan);
        // Even a future cached reset must not silently turn a click into success.
        account["usage"] = if plan == "pro" {
            json!({"fetchedAt": 1, "planType": "pro", "oneWeek": {
                "usedPercent": 0, "windowSeconds": 604800,
                "resetAt": crate::utils::now_unix_seconds() + 604800
            }})
        } else {
            json!({"fetchedAt": 1, "planType": "plus", "fiveHour": {
                "usedPercent": 0, "windowSeconds": 18000,
                "resetAt": crate::utils::now_unix_seconds() + 18000
            }})
        };
        super::save_fixture(&app, json!({"accounts": [account]}));
        let result = app.say_hi(Pool::Codex, "greeting").await;
        assert_eq!(result.is_ok(), succeeds, "{result:?}");
        assert_eq!(
            *requests.lock().unwrap(),
            vec![
                ("GET".into(), "/backend-api/codex/models".into()),
                ("POST".into(), "/backend-api/codex/responses".into())
            ]
        );
        assert!(app.refresh_activity().is_empty());
    }
}

#[tokio::test]
async fn malformed_usage_json_keeps_previous_quota_and_recovers() {
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_dir, app) = super::fixture();
    let failing = Arc::new(AtomicBool::new(true));
    let state = failing.clone();
    let server = serve(move |_| {
        (StatusCode::OK, if state.load(Ordering::SeqCst) {
            "{\"private\":\"synthetic-body-secret\",BAD}".into()
        } else {
            json!({"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":25,"limit_window_seconds":18000}}}).to_string()
        })
    }).await;
    std::fs::create_dir_all(app.codex_config_path().parent().unwrap()).unwrap();
    std::fs::write(
        app.codex_config_path(),
        format!("chatgpt_base_url = {:?}\n", server.base),
    )
    .unwrap();
    let mut account = super::stored("body-failure", "fixture-user", "fixture-workspace");
    account["usage"] = json!({"fetchedAt":1,"fiveHour":{"usedPercent":10,"windowSeconds":18000}});
    super::save_fixture(&app, json!({"accounts":[account]}));
    let error = app
        .refresh_usage(Pool::Codex, "body-failure")
        .await
        .unwrap_err();
    assert!(error.contains("invalid JSON response"), "{error}");
    assert!(!error.contains("synthetic-body-secret"));
    let card = app.accounts(Pool::Codex).await.unwrap().remove(0);
    assert_eq!(card.usage_error.as_deref(), Some(error.as_str()));
    assert_eq!(card.usage.unwrap().five_hour.unwrap().used_percent, 10.0);
    failing.store(false, Ordering::SeqCst);
    app.refresh_usage(Pool::Codex, "body-failure")
        .await
        .unwrap();
    let card = app.accounts(Pool::Codex).await.unwrap().remove(0);
    assert!(card.usage_error.is_none());
    assert_eq!(card.usage.unwrap().five_hour.unwrap().used_percent, 25.0);
}

#[tokio::test]
async fn codex_credit_grants_fetch_per_amount_expiries_and_drop_spent_or_expired() {
    use crate::models::{CreditGrant, CreditSnapshot};
    use crate::usage::{
        apply_credit_balance, needs_credit_balance_details, parse_payload, remaining_balance_url,
    };
    use serde_json::json;

    // URL derivation matches every usage endpoint layout and rejects invalid account IDs.
    assert_eq!(
        remaining_balance_url("https://chatgpt.com/backend-api/wham/usage", "acct-1").as_deref(),
        Some("https://chatgpt.com/backend-api/accounts/acct-1/remaining_balance")
    );
    assert_eq!(
        remaining_balance_url("https://proxy.example/wham/usage", "acct_2.a").as_deref(),
        Some("https://proxy.example/accounts/acct_2.a/remaining_balance")
    );
    assert_eq!(
        remaining_balance_url("https://chatgpt.com/api/codex/usage", "acct-1").as_deref(),
        Some("https://chatgpt.com/backend-api/accounts/acct-1/remaining_balance")
    );
    assert_eq!(
        remaining_balance_url("http://127.0.0.1:9999/usage", "acct-1").as_deref(),
        Some("http://127.0.0.1:9999/accounts/acct-1/remaining_balance")
    );
    for bad in ["", "   ", ".", "..", "a/b", "a?b", "a#b", "../etc"] {
        assert_eq!(
            remaining_balance_url("https://chatgpt.com/backend-api/wham/usage", bad),
            None,
            "rejected {bad:?}"
        );
    }

    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    let server = serve(move |r| {
        seen.lock().unwrap().push(r.path.clone());
        assert_eq!(r.headers["authorization"], "Bearer test-token");
        assert_eq!(r.headers["accept"], "application/json");
        if r.path == "/backend-api/wham/usage" {
            (
                StatusCode::OK,
                json!({
                    "plan_type": "pro",
                    "credits": {
                        "has_credits": true,
                        "unlimited": false,
                        "balance": "260.9493799584"
                    }
                })
                .to_string(),
            )
        } else if r.path == "/backend-api/accounts/acct-42/remaining_balance" {
            assert_eq!(r.headers["chatgpt-account-id"], "acct-42");
            assert_eq!(r.headers["user-agent"], "codex-tools-swift/0.1");
            (
                StatusCode::OK,
                json!({
                    "balance": "260.9493799584",
                    "expiring_balance_details": [
                        {
                            "amount_granted": "253",
                            "amount_remaining": "253",
                            "expiry_date": "2099-09-14T13:24:30.491108Z",
                            "grant_type": "auto_recharge_credit"
                        },
                        {
                            "amount_granted": "252",
                            "amount_remaining": "7.9493799584",
                            "expiry_date": "2099-09-14T13:03:10.148959Z",
                            "grant_type": "auto_recharge_credit"
                        },
                        {
                            "amount_granted": "100",
                            "amount_remaining": "0",
                            "expiry_date": "2099-10-01T00:00:00Z"
                        },
                        {
                            "amount_granted": "100",
                            "amount_remaining": "50",
                            "expiry_date": "2020-01-01T00:00:00Z"
                        },
                        {
                            "amount_granted": "10",
                            "amount_remaining": 10,
                            "expiry_date": null
                        }
                    ]
                })
                .to_string(),
            )
        } else {
            (StatusCode::NOT_FOUND, "{}".into())
        }
    })
    .await;

    let usage = fetch_usage_from_urls(
        &background_client("").unwrap(),
        &[format!("{}/backend-api/wham/usage", server.base)],
        "test-token",
        "acct-42",
    )
    .await
    .unwrap();
    let credits = usage.credits.as_ref().unwrap();
    let t1 = chrono::DateTime::parse_from_rfc3339("2099-09-14T13:03:10.148959Z")
        .unwrap()
        .timestamp();
    let t2 = chrono::DateTime::parse_from_rfc3339("2099-09-14T13:24:30.491108Z")
        .unwrap()
        .timestamp();
    assert_eq!(credits.balance.as_deref(), Some("260.9493799584"));
    assert_eq!(credits.expiries, vec![t1, t2]);
    assert_eq!(
        credits.grants,
        vec![
            CreditGrant {
                amount: "7.9493799584".into(),
                expires_at: Some(t1),
            },
            CreditGrant {
                amount: "253".into(),
                expires_at: Some(t2),
            },
            CreditGrant {
                amount: "10".into(),
                expires_at: None,
            },
        ]
    );
    assert_eq!(
        *requests.lock().unwrap(),
        vec![
            "/backend-api/wham/usage",
            "/backend-api/wham/rate-limit-reset-credits",
            "/backend-api/accounts/acct-42/remaining_balance",
        ]
    );

    // JSON round-trip preserves camelCase grants and older snapshots decode without them.
    let encoded = serde_json::to_value(&usage).unwrap();
    assert_eq!(encoded["credits"]["grants"][0]["amount"], "7.9493799584");
    assert_eq!(encoded["credits"]["grants"][0]["expiresAt"], t1);
    assert!(encoded["credits"]["grants"][2].get("expiresAt").is_none());
    let decoded: crate::models::UsageSnapshot = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded.credits.unwrap().grants, credits.grants);
    let legacy: CreditSnapshot =
        serde_json::from_value(json!({"hasCredits": true, "unlimited": false, "balance": "5"}))
            .unwrap();
    assert!(legacy.grants.is_empty());

    // Workspace balance fallback (balance omitted in /wham/usage) and payload account_id fallback.
    let ws_server = serve(move |r| {
        if r.path == "/backend-api/wham/usage" {
            (
                StatusCode::OK,
                json!({
                    "account_id": "ws-99",
                    "plan_type": "team",
                    "credits": {"has_credits": true, "unlimited": false, "balance": null}
                })
                .to_string(),
            )
        } else if r.path == "/backend-api/accounts/ws-99/remaining_balance" {
            assert_eq!(r.headers["chatgpt-account-id"], "ws-99");
            (
                StatusCode::OK,
                json!({
                    "balance": "500",
                    "expiring_balance_details": [
                        {"amount_remaining": "500", "expiry_date": 4_100_000_000_000_i64}
                    ]
                })
                .to_string(),
            )
        } else {
            (StatusCode::NOT_FOUND, "{}".into())
        }
    })
    .await;
    let ws_usage = fetch_usage_from_urls(
        &background_client("").unwrap(),
        &[format!("{}/backend-api/wham/usage", ws_server.base)],
        "test-token",
        "",
    )
    .await
    .unwrap();
    let ws_credits = ws_usage.credits.unwrap();
    assert_eq!(ws_credits.balance.as_deref(), Some("500"));
    assert_eq!(ws_credits.expiries, vec![4_100_000_000]);
    assert_eq!(
        ws_credits.grants,
        vec![CreditGrant {
            amount: "500".into(),
            expires_at: Some(4_100_000_000),
        }]
    );

    // An account ID that is not text asks for no balance, and fails no usage.
    for account_id in [json!(42), json!({"id": "ws"}), json!(null)] {
        let usage = parse_payload(
            json!({"account_id": account_id, "plan_type": "plus",
                "rate_limit": {"primary_window": {"used_percent": 77, "limit_window_seconds": 18000}}}),
            100,
        )
        .unwrap();
        assert_eq!(usage.five_hour.unwrap().used_percent, 77.0);
    }

    // Zero, unlimited, or absent credits skip remaining_balance; non-2xx or bad JSON is non-fatal.
    for payload in [
        json!({"plan_type": "plus"}),
        json!({"plan_type": "plus", "credits": {"has_credits": false, "unlimited": false, "balance": "0"}}),
        json!({"plan_type": "pro", "credits": {"has_credits": true, "unlimited": true, "balance": "999"}}),
    ] {
        assert!(!needs_credit_balance_details(
            &parse_payload(payload, 100).unwrap()
        ));
    }
    let mut snapshot = parse_payload(
        json!({"plan_type": "plus", "credits": {"has_credits": true, "unlimited": false, "balance": "20"}}),
        100,
    )
    .unwrap();
    apply_credit_balance(&mut snapshot, &json!("not-an-object"), 100);
    assert!(snapshot.credits.as_ref().unwrap().grants.is_empty());

    // An expiry beyond the dates shown is unknown; spent and expired entries
    // ahead of the cap do not push out a live grant.
    let mut details: Vec<_> = (0..128)
        .map(|i| {
            if i % 2 == 0 {
                json!({"amount_remaining": "0", "expiry_date": 4_100_000_000_i64})
            } else {
                json!({"amount_remaining": "5", "expiry_date": 50})
            }
        })
        .collect();
    details.push(json!({"amount_remaining": "50", "expiry_date": 4_100_000_000_i64}));
    details.push(json!({"amount_remaining": "7", "expiry_date": 1_900_000_000_000_000_000_i64}));
    apply_credit_balance(
        &mut snapshot,
        &json!({"expiring_balance_details": details}),
        100,
    );
    let credits = snapshot.credits.as_ref().unwrap();
    assert_eq!(
        credits.grants,
        vec![
            CreditGrant {
                amount: "50".into(),
                expires_at: Some(4_100_000_000),
            },
            CreditGrant {
                amount: "7".into(),
                expires_at: None,
            },
        ]
    );
    assert_eq!(credits.expiries, vec![4_100_000_000]);

    // Generic CreditSnapshot::set_grants works for any pool's currency/unit labels and deduplicates expiries.
    let mut generic = CreditSnapshot {
        expiries: Vec::new(),
        grants: Vec::new(),
        has_credits: true,
        unlimited: false,
        balance: Some("$20.00".into()),
        used_dollars: None,
        used: None,
    };
    generic.set_grants(vec![
        CreditGrant {
            amount: "$15.00".into(),
            expires_at: None,
        },
        CreditGrant {
            amount: "$3.00".into(),
            expires_at: Some(2000),
        },
        CreditGrant {
            amount: "$2.00".into(),
            expires_at: Some(2000),
        },
    ]);
    assert_eq!(generic.expiries, vec![2000]);
    assert_eq!(
        generic.grants,
        vec![
            CreditGrant {
                amount: "$2.00".into(),
                expires_at: Some(2000),
            },
            CreditGrant {
                amount: "$3.00".into(),
                expires_at: Some(2000),
            },
            CreditGrant {
                amount: "$15.00".into(),
                expires_at: None,
            },
        ]
    );
}
