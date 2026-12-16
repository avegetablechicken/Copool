use super::*;
use crate::antigravity_cloud::fetch_usage;
use crate::{pool::Response, Preferences};
use serde_json::json;
use std::fs;
use std::sync::Mutex;

/// Antigravity's login item in memory.
#[derive(Default)]
pub(crate) struct Live {
    bytes: Mutex<Option<Vec<u8>>>,
    /// How many times it was read, as `security` would be run.
    reads: Mutex<usize>,
    writes: Mutex<usize>,
    /// Writes are refused, as when the item needs authorization.
    refused: std::sync::atomic::AtomicBool,
    /// Writes take this long, as while the user is asked to allow them.
    write_delay_ms: std::sync::atomic::AtomicU64,
    /// Reads answer this late with what was there when asked, as a slow
    /// `security` does.
    read_delay_ms: std::sync::atomic::AtomicU64,
    read_failed: std::sync::atomic::AtomicBool,
}
impl LiveStore for Live {
    fn read(&self, _: KeychainAccess) -> Response<'_, Option<Vec<u8>>> {
        *self.reads.lock().unwrap() += 1;
        let bytes = self.bytes.lock().unwrap().clone();
        let failed = self.read_failed.load(std::sync::atomic::Ordering::Relaxed);
        let delay = self
            .read_delay_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            if failed {
                return Err("Keyring unavailable".into());
            }
            Ok(bytes)
        })
    }
    fn write(&self, bytes: Vec<u8>, _: KeychainAccess) -> Response<'_, ()> {
        if self.refused.load(std::sync::atomic::Ordering::Relaxed) {
            return Box::pin(async { Err("User interaction is not allowed.".into()) });
        }
        let delay = self
            .write_delay_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            *self.bytes.lock().unwrap() = Some(bytes);
            *self.writes.lock().unwrap() += 1;
            Ok(())
        })
    }
}
impl Live {
    fn sign_in(&self, document: &Value) {
        self.sign_in_as(document, true);
    }
    fn sign_in_as(&self, document: &Value, wrapped: bool) {
        *self.bytes.lock().unwrap() = Some(pool_login::antigravity::encode(&Document {
            value: document.clone(),
            wrapped,
        }));
    }
    fn writes(&self) -> usize {
        *self.writes.lock().unwrap()
    }
    fn document(&self) -> Document {
        pool_login::antigravity::decode(self.bytes.lock().unwrap().as_deref().unwrap()).unwrap()
    }
}

/// Google, answering by the access token: tokens starting with "expired"
/// are refused, and a renewal hands out "fresh-<refresh token>".
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<String>>,
    quota_bodies: Mutex<Vec<Value>>,
    /// The messages sent: project and model of each.
    messages: Mutex<Vec<(String, String)>>,
    /// Refresh tokens Google refuses.
    revoked: Mutex<Vec<String>>,
    /// A 403 reply for a specific Cloud Code method.
    denied: Mutex<Option<(&'static str, Value)>>,
    /// A model whose messages Cloud Code cannot answer now (503).
    unanswered: Mutex<Option<&'static str>>,
    /// Remaining fraction of the Gemini five-hour pool.
    remaining: Mutex<f64>,
    /// The Gemini weekly quota, when a test overrides the usual 90% left.
    weekly_remaining: Mutex<Option<f64>>,
    quota_reply: Mutex<Option<api::Reply>>,
    /// The summary reports only the third-party pool, the Gemini models
    /// their quota one by one, as for a client Cloud Code does not show the
    /// Gemini pool.
    per_model_gemini: std::sync::atomic::AtomicBool,
    /// `loadCodeAssist` fails, as a server error.
    assist_down: std::sync::atomic::AtomicBool,
    /// A quota summary without the project is refused with 403
    /// `SUBSCRIPTION_REQUIRED`, as Cloud Code refuses a new login's.
    requires_project: std::sync::atomic::AtomicBool,
    /// Renewals rotate the refresh token, as Google may.
    rotates: std::sync::atomic::AtomicBool,
    /// Logins another app gives Antigravity's item during the first call
    /// starting with each prefix.
    meanwhile: Mutex<Vec<(String, Arc<Live>, Value)>>,
}
impl Fake {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    /// Records a call, and what another app does to the item meanwhile.
    fn call(&self, call: String) {
        let mut meanwhile = self.meanwhile.lock().unwrap();
        if let Some(index) = meanwhile.iter().position(|(p, ..)| call.starts_with(p)) {
            let (_, live, document) = meanwhile.remove(index);
            live.sign_in(&document);
        }
        self.calls.lock().unwrap().push(call);
    }
    fn meanwhile(&self, prefix: &str, live: &Arc<Live>, document: Value) {
        self.meanwhile
            .lock()
            .unwrap()
            .push((prefix.into(), live.clone(), document));
    }
    fn renewals(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.starts_with("renew"))
            .count()
    }
}
impl Network for Fake {
    fn cloud<'a>(
        &'a self,
        path: &'a str,
        token: &'a str,
        body: Value,
        agent: &'a str,
        proxy: &'a str,
    ) -> Response<'a, api::Reply> {
        self.call(format!("{path} {token} {agent} {proxy}"));
        if path == api::QUOTA_SUMMARY_PATH {
            self.quota_bodies.lock().unwrap().push(body.clone());
            if let Some(reply) = self.quota_reply.lock().unwrap().clone() {
                return Box::pin(async move { Ok(reply) });
            }
            if self
                .requires_project
                .load(std::sync::atomic::Ordering::Relaxed)
                && body.get("project").is_none()
            {
                let error = json!({"error": {
                    "status": "PERMISSION_DENIED",
                    "message": "You do not have a valid license of this product. (#3501)",
                    "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "SUBSCRIPTION_REQUIRED"}]
                }});
                return Box::pin(async move { Ok((403, error)) });
            }
        }
        if let Some((_, error)) = self
            .denied
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(method, _)| *method == path)
        {
            let error = error.clone();
            return Box::pin(async move { Ok((403, error)) });
        }
        if path == api::GENERATE_PATH && body["model"].as_str() == *self.unanswered.lock().unwrap()
        {
            let error = json!({"error": {"status": "UNAVAILABLE"}});
            return Box::pin(async move { Ok((503, error)) });
        }
        if path == api::GENERATE_PATH && !token.starts_with("expired") {
            self.messages.lock().unwrap().push((
                body["project"].as_str().unwrap_or_default().into(),
                body["model"].as_str().unwrap_or_default().into(),
            ));
        }
        let remaining = *self.remaining.lock().unwrap();
        let weekly_remaining = self.weekly_remaining.lock().unwrap().unwrap_or(0.9);
        let per_model = self
            .per_model_gemini
            .load(std::sync::atomic::Ordering::Relaxed);
        let assist_down = self.assist_down.load(std::sync::atomic::Ordering::Relaxed);
        let agent = agent.to_owned();
        Box::pin(async move {
            let quota_client = agent == crate::proxy_service::antigravity::cli_agent().await;
            if token.starts_with("expired") {
                return Ok((401, json!({"error": {"message": "expired"}})));
            }
            Ok(match path {
                // As a Google AI Pro account's read without the Gemini pool.
                api::QUOTA_SUMMARY_PATH if per_model => (
                    200,
                    json!({"groups": [{"displayName": "Claude and GPT models", "buckets": [
                        {"bucketId": "3p-weekly", "window": "weekly", "resetTime": "2026-11-27T17:59:22Z", "remainingFraction": 1},
                        {"bucketId": "3p-5h", "window": "5h", "resetTime": "2026-11-20T22:59:22Z", "remainingFraction": 0.75}
                    ]}]}),
                ),
                api::FETCH_MODELS_PATH if per_model => (
                    200,
                    json!({"models": {
                        "tab_flash_lite_preview": {"model": "MODEL_PLACEHOLDER_M19", "quotaInfo": {"remainingFraction": 1}},
                        "gemini-3-flash": {"displayName": "Gemini 3 Flash", "model": "MODEL_PLACEHOLDER_M18",
                            "quotaInfo": {"remainingFraction": remaining, "resetTime": "2026-11-20T21:18:53Z"}},
                        "gemini-3.1-flash-lite": {"displayName": "Gemini 3.1 Flash Lite", "model": "MODEL_PLACEHOLDER_M50",
                            "quotaInfo": {"remainingFraction": 0.9793814, "resetTime": "2026-11-20T21:18:53Z"}},
                        "claude-opus-5-5-high": {"displayName": "Claude Opus 5.5 (High)", "model": "MODEL_PLACEHOLDER_M402",
                            "quotaInfo": {"remainingFraction": 0.1, "resetTime": "2026-11-20T22:59:41Z"}}
                    }}),
                ),
                // The desktop User-Agent omits Gemini even with a version;
                // the CLI's reports both windows (observed 2026-12-01).
                api::QUOTA_SUMMARY_PATH if !quota_client => (
                    200,
                    json!({"groups": [{"buckets": [
                        {"bucketId": "3p-5h", "remainingFraction": 0.5}
                    ]}]}),
                ),
                api::QUOTA_SUMMARY_PATH => (
                    200,
                    json!({"groups": [
                        {"displayName": "Gemini Models", "buckets": [
                            {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": weekly_remaining},
                            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": remaining, "resetTime": "2026-07-12T10:00:00Z"}
                        ]},
                        {"displayName": "Claude and GPT models", "buckets": [
                            {"bucketId": "3p-5h", "remainingFraction": 0.5}
                        ]}
                    ]}),
                ),
                api::LOAD_CODE_ASSIST_PATH if agent != api::agent() => (
                    200,
                    json!({"ineligibleTiers": [{"reasonCode": "UNSUPPORTED_CLIENT"}]}),
                ),
                api::LOAD_CODE_ASSIST_PATH if assist_down => (503, Value::Null),
                api::LOAD_CODE_ASSIST_PATH => (
                    200,
                    json!({"paidTier": {"name": "Google AI Pro", "availableCredits": [
                        {"creditType": "GOOGLE_ONE_AI", "creditAmount": "1000", "minimumCreditAmountForUsage": "50"}
                    ]}, "cloudaicompanionProject": "project-1"}),
                ),
                // The desktop catalog offers Claude agents but no Gemini
                // agents, even while the CLI quota has Gemini windows.
                api::FETCH_MODELS_PATH if !quota_client => (
                    200,
                    json!({"models": {
                        "gemini-3-flash": {"quotaInfo": {"remainingFraction": 1, "resetTime": "2026-12-01T11:56:08Z"}},
                        "claude-sonnet-5-5-low": {"quotaInfo": {"remainingFraction": 1, "resetTime": "2026-12-01T11:56:08Z"}}
                    }, "defaultAgentModelId": "claude-sonnet-5-5-low"}),
                ),
                api::FETCH_MODELS_PATH => (
                    200,
                    json!({"models": {
                        "gemini-3-flash": {"displayName": "Gemini 3 Flash", "quotaInfo": {"remainingFraction": 1, "resetTime": "2026-11-20T21:18:53Z"}},
                        "gemini-3.8-flash-low": {"displayName": "Gemini 3.8 Flash (Low)", "quotaInfo": {"remainingFraction": 1, "resetTime": "2026-11-20T21:18:53Z"}},
                        "claude-sonnet-5-5-low": {"displayName": "Claude Sonnet 5.5 (Low)", "quotaInfo": {"remainingFraction": 1, "resetTime": "2026-11-20T22:59:41Z"}},
                        "gpt-oss-120b-medium": {"displayName": "GPT-OSS 120B (Medium)", "quotaInfo": {"remainingFraction": 1, "resetTime": "2026-11-20T22:59:41Z"}}
                    }, "defaultAgentModelId": "gemini-3.8-flash-low", "commandModelIds": ["gemini-3-flash"]}),
                ),
                api::GENERATE_PATH if !quota_client => (
                    400,
                    json!({"error": {"status": "INVALID_ARGUMENT", "message": "Unsupported client"}}),
                ),
                api::GENERATE_PATH => (200, json!({"response": {"candidates": []}})),
                _ => (404, Value::Null),
            })
        })
    }
    fn renew<'a>(&'a self, refresh_token: &'a str, proxy: &'a str) -> Response<'a, api::Reply> {
        self.call(format!("renew {refresh_token} {proxy}"));
        let revoked = self
            .revoked
            .lock()
            .unwrap()
            .contains(&refresh_token.to_owned());
        let rotates = self.rotates.load(std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            Ok(if revoked {
                (400, json!({"error": "invalid_grant"}))
            } else {
                let mut body =
                    json!({"access_token": format!("fresh-{refresh_token}"), "expires_in": 3599});
                if rotates {
                    body["refresh_token"] = format!("rotated-{refresh_token}").into();
                }
                (200, body)
            })
        })
    }
    fn identity<'a>(&'a self, token: &'a str, _: &'a str) -> Response<'a, api::Reply> {
        self.calls.lock().unwrap().push(format!("identity {token}"));
        // The account is named by the refresh token the access token came from.
        let user = token
            .trim_start_matches("fresh-")
            .trim_start_matches("access-")
            .trim_start_matches("refresh-")
            .split('-')
            .next()
            .unwrap_or_default()
            .to_owned();
        Box::pin(async move {
            Ok((
                200,
                json!({"id": format!("id-{user}"), "email": format!("{user}@gmail.com")}),
            ))
        })
    }
}

/// A login of `user`: its refresh token `refresh-<user>`.
fn login_of(user: &str, access: &str, expires: i64) -> Value {
    json!({"token": {
        "access_token": access,
        "token_type": "Bearer",
        "refresh_token": format!("refresh-{user}"),
        "expiry": chrono::DateTime::from_timestamp(expires, 0).unwrap().to_rfc3339()
    }})
}
fn later() -> i64 {
    now_unix_seconds() + 3600
}

struct Harness {
    app: Application,
    live: Arc<Live>,
    fake: Arc<Fake>,
    _dir: tempfile::TempDir,
}
async fn harness(request_new_accounts: bool) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let item = crate::vault::Item::new(Arc::new(crate::vault::tests::Memory::default()));
    let app = Application::open_with_secrets(
        crate::Paths {
            data_dir: dir.path().join("data"),
            codex_auth: dir.path().join("codex/auth.json"),
        },
        Arc::new(crate::vault::ItemSecrets::new(item)),
    )
    .unwrap();
    let live = Arc::new(Live::default());
    app.set_antigravity_live(live.clone());
    let fake = Arc::new(Fake::default());
    *fake.remaining.lock().unwrap() = 0.75;
    app.set_antigravity_network(fake.clone());
    let preferences = Preferences {
        request_new_accounts,
        ..app.preferences().unwrap()
    };
    app.save_preferences(preferences).await.unwrap();
    Harness {
        app,
        live,
        fake,
        _dir: dir,
    }
}
/// The Antigravity pool as the store's suite drives it.
struct Fixture(Harness);
impl crate::login_store::suite::Fixture for Fixture {
    const POOL: Pool = Pool::Antigravity;
    const LIVE_UNREADABLE: &'static str = <AntigravityLogins as LoginPool>::LIVE_UNREADABLE;
    async fn open(request_new_accounts: bool) -> Self {
        Self(harness(request_new_accounts).await)
    }
    fn app(&self) -> &Application {
        &self.0.app
    }
    fn login(user: &str, access: &str, expires: i64) -> Value {
        login_of(user, access, expires)
    }
    fn with_refresh(login: &Value, refresh: &str) -> Value {
        let mut login = login.clone();
        login["token"]["refresh_token"] = refresh.into();
        login
    }
    fn without_expiry(login: &Value) -> Value {
        let mut login = login.clone();
        login["token"].as_object_mut().unwrap().remove("expiry");
        login
    }
    fn no_login() -> Value {
        json!({"token": {"access_token": "a"}})
    }
    fn access(document: &Value) -> Option<String> {
        pool_login::antigravity::access_token(document)
    }
    fn renewed(user: &str) -> String {
        format!("fresh-refresh-{user}")
    }
    fn sign_in(&self, login: &Value) {
        self.0.live.sign_in(login);
    }
    fn live(&self) -> Value {
        self.0.live.document().value
    }
    fn corrupt_live(&self) {
        *self.0.live.bytes.lock().unwrap() = Some(b"not a login".to_vec());
    }
    fn delay_live_reads(&self, ms: u64) {
        self.0
            .live
            .read_delay_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }
    fn meanwhile(&self, login: Value) {
        self.0.fake.meanwhile("renew", &self.0.live, login);
    }
    fn renewals(&self) -> usize {
        self.0.fake.renewals()
    }
    /// The account whose refresh token, renewed or not, is `user`'s.
    fn id_of(&self, user: &str) -> String {
        let refresh = format!("refresh-{user}");
        let store = self.0.app.antigravity_load().unwrap();
        store
            .accounts
            .into_iter()
            .find(|a| {
                pool_login::antigravity::refresh_token(&a.document)
                    .is_some_and(|r| r.ends_with(refresh.as_str()))
            })
            .unwrap()
            .id
    }
    fn stored(&self, id: &str) -> Value {
        stored_document(&self.0.app, id)
    }
    fn current(&self) -> Option<String> {
        self.0.app.antigravity_load().unwrap().current_account_id
    }
}
crate::login_store::login_store_suite!(super::Fixture);

/// agy signed in again to the same Google account: another refresh token,
/// the same email. Its card stays the one current and takes the login.
#[tokio::test]
async fn a_new_login_of_the_same_google_account_is_followed() {
    let h = harness(true).await;
    let named = |access: &str, refresh: &str, expires: i64| {
        let mut login = login_of("alice", access, expires);
        login["token"]["refresh_token"] = refresh.into();
        login["id_token_email"] = "alice@gmail.com".into();
        login
    };
    h.live
        .sign_in(&named("access-alice", "refresh-alice", later()));
    h.app.import_current(Pool::Antigravity).await.unwrap();
    let again = named("access-alice-again", "refresh-alice-again", later() + 60);
    h.live.sign_in(&again);
    let accounts = cards(&h.app).await;
    assert_eq!(accounts.len(), 1);
    assert!(accounts[0].is_current);
    assert_eq!(stored_document(&h.app, &accounts[0].id), again);
}

async fn cards(app: &Application) -> Vec<AccountSummary> {
    app.accounts(Pool::Antigravity).await.unwrap()
}

#[tokio::test]
async fn an_imported_login_waits_then_shows_its_quota_name_and_plan() {
    let h = harness(false).await;
    h.live.sign_in(&login_of("alice", "access-alice", later()));
    assert_eq!(h.app.import_current(Pool::Antigravity).await.unwrap(), 1);
    let card = cards(&h.app).await.remove(0);
    assert_eq!(card.label, UNNAMED);
    assert!(card.awaiting_first_request && card.is_current);
    assert!(h.fake.calls().is_empty());

    h.app
        .save_account_proxy(Pool::Antigravity, &card.id, "socks5://127.0.0.1:7")
        .await
        .unwrap();
    h.app
        .refresh_now(Pool::Antigravity, Some(&card.id))
        .await
        .unwrap();
    let card = cards(&h.app).await.remove(0);
    assert_eq!(card.label, "alice@gmail.com");
    assert_eq!(card.email.as_deref(), Some("alice@gmail.com"));
    assert_eq!(card.plan_type.as_deref(), Some("pro"));
    assert!(!card.awaiting_first_request && card.is_current);
    let usage = card.usage.unwrap();
    assert_eq!(usage.plan_type.as_deref(), Some("pro"));
    assert_eq!(usage.five_hour.unwrap().used_percent, 25.0);
    assert_eq!(usage.one_week.unwrap().used_percent, 10.0);
    assert_eq!(usage.third_party_five_hour.unwrap().used_percent, 50.0);
    assert!(usage.third_party_one_week.is_none());
    let credits = usage.credits.unwrap();
    assert_eq!(credits.balance.as_deref(), Some("1000"));
    assert!(credits.has_credits);
    // Every request goes through the account's proxy, as Antigravity's; a
    // login with no project yet learns it before its quota, as agy does.
    assert_eq!(
        h.fake.calls(),
        [
            format!(
                "{} access-alice {} socks5://127.0.0.1:7",
                api::LOAD_CODE_ASSIST_PATH,
                api::agent()
            ),
            format!(
                "{} access-alice {} socks5://127.0.0.1:7",
                api::QUOTA_SUMMARY_PATH,
                crate::proxy_service::antigravity::cli_agent().await
            ),
            "identity access-alice".into(),
        ]
    );
    // A refresh that renews nothing writes nothing to Antigravity's login.
    assert_eq!(h.live.writes(), 0);
}

#[tokio::test]
async fn a_failed_code_assist_keeps_the_last_credits() {
    use std::sync::atomic::Ordering::Relaxed;
    let h = harness(false).await;
    h.app
        .import_json(
            Pool::Antigravity,
            &login_of("alice", "access-alice", later()).to_string(),
        )
        .await
        .unwrap();
    let id = cards(&h.app).await.remove(0).id;
    let balance = || async {
        cards(&h.app)
            .await
            .remove(0)
            .usage
            .and_then(|u| u.credits)
            .and_then(|c| c.balance)
    };
    h.app
        .refresh_now(Pool::Antigravity, Some(&id))
        .await
        .unwrap();
    assert_eq!(balance().await.as_deref(), Some("1000"));
    // The quota refreshes; the credits it could not read stay.
    h.fake.assist_down.store(true, Relaxed);
    *h.fake.remaining.lock().unwrap() = 0.5;
    h.app
        .refresh_now(Pool::Antigravity, Some(&id))
        .await
        .unwrap();
    let card = cards(&h.app).await.remove(0);
    assert_eq!(card.usage.unwrap().five_hour.unwrap().used_percent, 50.0);
    assert_eq!(card.plan_type.as_deref(), Some("pro"));
    assert_eq!(balance().await.as_deref(), Some("1000"));
}

#[tokio::test]
async fn expired_or_refused_tokens_are_renewed_as_the_renewal_allows() {
    let h = harness(true).await;
    // Expired: renewed first.
    h.app
        .import_json(
            Pool::Antigravity,
            &login_of("alice", "access-alice", now_unix_seconds() - 10).to_string(),
        )
        .await
        .unwrap();
    let alice = cards(&h.app).await.remove(0);
    assert!(alice.usage_error.is_none());
    assert_eq!(h.fake.renewals(), 1);
    let store = h.app.antigravity_load().unwrap();
    let document = &store.accounts[0].document;
    assert_eq!(
        pool_login::antigravity::access_token(document).as_deref(),
        Some("fresh-refresh-alice")
    );
    assert!(pool_login::antigravity::expiry(document).unwrap() > now_unix_seconds() + 3000);

    // Refused though unexpired: renewed once, then asked again.
    h.app
        .import_json(
            Pool::Antigravity,
            &login_of("bob", "expired-bob", later()).to_string(),
        )
        .await
        .unwrap();
    let bob = cards(&h.app)
        .await
        .into_iter()
        .find(|c| c.email.as_deref() == Some("bob@gmail.com"))
        .unwrap();
    assert!(bob.usage.is_some() && bob.usage_error.is_none());
    assert_eq!(h.fake.renewals(), 2);

    // Renewal off: an expired account reports it and is not renewed.
    h.app
        .set_renewal(Pool::Antigravity, &bob.id, "never")
        .await
        .unwrap();
    {
        let _lock = h.app.antigravity.logins.store.lock().await;
        let mut store = h.app.antigravity_load().unwrap();
        let account = store.accounts.iter_mut().find(|a| a.id == bob.id).unwrap();
        account.document = login_of("bob", "access-bob", now_unix_seconds() - 1);
        h.app.antigravity_save(&store).unwrap();
    }
    let error = h
        .app
        .refresh_usage(Pool::Antigravity, &bob.id)
        .await
        .unwrap_err();
    assert_eq!(error, RENEWAL_OFF);
    assert_eq!(h.fake.renewals(), 2);
    // Renew now renews whatever the choice, which stays.
    h.app.renew_now(Pool::Antigravity, &bob.id).await.unwrap();
    assert_eq!(h.fake.renewals(), 3);
    let bob = cards(&h.app)
        .await
        .into_iter()
        .find(|c| c.id == bob.id)
        .unwrap();
    assert_eq!(bob.renewal.as_deref(), Some("never"));
    assert!(bob.usage_error.is_none());

    // A revoked login says the sign-in expired.
    h.fake.revoked.lock().unwrap().push("refresh-alice".into());
    {
        let _lock = h.app.antigravity.logins.store.lock().await;
        let mut store = h.app.antigravity_load().unwrap();
        let account = store
            .accounts
            .iter_mut()
            .find(|a| a.id == alice.id)
            .unwrap();
        account.document = login_of("alice", "expired-alice", later());
        account.renewal = None;
        h.app.antigravity_save(&store).unwrap();
    }
    let error = h
        .app
        .refresh_usage(Pool::Antigravity, &alice.id)
        .await
        .unwrap_err();
    assert_eq!(error, SIGN_IN_EXPIRED);
    let alice = cards(&h.app)
        .await
        .into_iter()
        .find(|c| c.id == alice.id)
        .unwrap();
    assert_eq!(alice.usage_error.as_deref(), Some(SIGN_IN_EXPIRED));
}

#[tokio::test]
async fn quota_permission_errors_reach_the_card_without_consuming_a_renewal() {
    let h = harness(true).await;
    h.live.sign_in(&login_of("alice", "access-alice", later()));
    h.app.import_current(Pool::Antigravity).await.unwrap();
    let card = cards(&h.app).await.remove(0);
    h.app
        .set_renewal(Pool::Antigravity, &card.id, "always")
        .await
        .unwrap();
    let body = json!({"error": {
        "status": "PERMISSION_DENIED",
        "message": "You do not have a valid license of this product. (#3501)",
        "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "SUBSCRIPTION_REQUIRED"}]
    }});
    let method = api::QUOTA_SUMMARY_PATH;
    h.fake
        .per_model_gemini
        .store(true, std::sync::atomic::Ordering::Relaxed);
    *h.fake.denied.lock().unwrap() = Some((method, body.clone()));
    let start = h.fake.calls().len();
    let error = h
        .app
        .refresh_usage(Pool::Antigravity, &card.id)
        .await
        .unwrap_err();
    assert!(error.starts_with("error.antigravity.quota_license_format"));
    assert!(error.contains("HTTP 403 PERMISSION_DENIED SUBSCRIPTION_REQUIRED"));
    assert!(error.contains("(#3501)"));
    let calls = h.fake.calls();
    assert!(calls[start..].last().unwrap().starts_with(method));
    assert_eq!(h.fake.renewals(), 0);
    let updated = cards(&h.app).await.remove(0);
    assert_eq!(updated.usage_error.as_deref(), Some(error.as_str()));
    assert_eq!(updated.renewal.as_deref(), Some("always"));
    assert!(updated.usage.is_some());
}

#[tokio::test]
async fn switching_writes_the_login_in_its_form_and_keeps_an_unknown_one() {
    let h = harness(true).await;
    for user in ["alice", "bob"] {
        h.app
            .import_json(
                Pool::Antigravity,
                &json!({"document": login_of(user, &format!("access-{user}"), later()), "wrapped": true})
                    .to_string(),
            )
            .await
            .unwrap();
    }
    // Antigravity uses a login the pool does not hold.
    let stranger = login_of("carol", "access-carol", later());
    h.live.sign_in(&stranger);
    let accounts = cards(&h.app).await;
    assert!(accounts.iter().all(|a| !a.is_current));
    let alice = accounts
        .iter()
        .find(|a| a.email.as_deref() == Some("alice@gmail.com"))
        .unwrap();
    // The cards are read while the login is written, as while the user is
    // asked to allow it.
    h.live
        .write_delay_ms
        .store(300, std::sync::atomic::Ordering::Relaxed);
    let (switched, read) =
        tokio::join!(h.app.switch_account(Pool::Antigravity, &alice.id), async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            tokio::time::timeout(std::time::Duration::from_millis(150), cards(&h.app))
                .await
                .is_ok()
        });
    switched.unwrap();
    assert!(read);
    h.live
        .write_delay_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let written = h.live.document();
    assert!(written.wrapped);
    assert_eq!(
        pool_login::antigravity::refresh_token(&written.value).as_deref(),
        Some("refresh-alice")
    );
    let backup: Value = serde_json::from_slice(
        &fs::read(h.app.paths.data_dir.join("antigravity-before-switch.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(backup, stranger);
    let accounts = cards(&h.app).await;
    assert!(accounts[0].is_current && accounts[0].id == alice.id);

    // Antigravity renews the login: the pool adopts the newer token.
    h.live
        .sign_in(&login_of("alice", "renewed-by-antigravity", later() + 60));
    cards(&h.app).await;
    let store = h.app.antigravity_load().unwrap();
    let stored = store.accounts.iter().find(|a| a.id == alice.id).unwrap();
    assert_eq!(
        pool_login::antigravity::access_token(&stored.document).as_deref(),
        Some("renewed-by-antigravity")
    );

    // Smart switch goes to the account with more quota left.
    *h.fake.remaining.lock().unwrap() = 0.0;
    h.app
        .refresh_usage(Pool::Antigravity, &alice.id)
        .await
        .unwrap();
    let outcome = h.app.smart_switch(Pool::Antigravity).await.unwrap();
    assert!(matches!(
        outcome,
        crate::SmartSwitchOutcome::Switched { .. }
    ));
    assert_eq!(
        pool_login::antigravity::refresh_token(&h.live.document().value).as_deref(),
        Some("refresh-bob")
    );
    // A pool login is not backed up again.
    assert_eq!(*h.live.writes.lock().unwrap(), 2);
}

/// The login agy's login file holds.
fn token_file(app: &Application) -> Option<Document> {
    pool_login::antigravity::decode(&fs::read(app.antigravity_token_file()).ok()?)
}

#[tokio::test]
async fn import_current_follows_agy_storage_mode_not_cross_account_expiry() {
    for storage in [
        Storage::ItemFirst,
        Storage::Keychain,
        Storage::File("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"),
    ] {
        let file_only = matches!(storage, Storage::File(_));
        for file_later in [false, true] {
            let h = harness(false).await;
            h.app
                .set_antigravity_settings(h._dir.path().join("agy/settings.json"));
            let mut old = login_of("alice", "access-alice", later());
            old["id_token_email"] = "alice@gmail.com".into();
            h.live.sign_in(&old);
            h.app.import_current(Pool::Antigravity).await.unwrap();
            let mut new = login_of(
                "bob",
                "access-bob",
                later() + if file_later { 600 } else { -600 },
            );
            new["id_token_email"] = "bob@gmail.com".into();
            let path = h.app.antigravity_token_file();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let bytes = new.to_string().into_bytes();
            fs::write(&path, &bytes).unwrap();
            h.app.set_antigravity_storage(storage);
            let reads = *h.live.reads.lock().unwrap();

            assert_eq!(h.app.import_current(Pool::Antigravity).await.unwrap(), 1);
            let store = h.app.antigravity_load().unwrap();
            let current = store
                .accounts
                .iter()
                .find(|a| Some(&a.id) == store.current_account_id.as_ref())
                .unwrap();
            assert_eq!(
                current.email.as_deref(),
                Some(if file_only {
                    "bob@gmail.com"
                } else {
                    "alice@gmail.com"
                })
            );
            assert_eq!(store.accounts.len(), if file_only { 2 } else { 1 });
            assert_eq!(
                *h.live.reads.lock().unwrap() - reads,
                usize::from(!file_only)
            );
            assert_eq!(fs::read(path).unwrap(), bytes);
            assert_eq!(h.live.writes(), 0);
            assert!(h.fake.calls().is_empty());
        }
    }
}

#[tokio::test]
async fn file_only_import_does_not_fall_back_to_another_keyring_account() {
    let h = harness(false).await;
    h.app
        .set_antigravity_settings(h._dir.path().join("agy/settings.json"));
    h.live.sign_in(&login_of("alice", "access-alice", later()));
    h.app
        .set_antigravity_storage(Storage::File("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));
    assert_eq!(
        h.app.import_current(Pool::Antigravity).await.unwrap_err(),
        LOGIN_NOT_FOUND
    );
    let path = h.app.antigravity_token_file();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"not json").unwrap();
    assert!(h
        .app
        .import_current(Pool::Antigravity)
        .await
        .unwrap_err()
        .contains("Invalid Antigravity login file"));
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(h
        .app
        .import_current(Pool::Antigravity)
        .await
        .unwrap_err()
        .contains("Could not read Antigravity login file"));
    assert_eq!(*h.live.reads.lock().unwrap(), 0);
    assert!(h.app.antigravity_load().unwrap().accounts.is_empty());
}

#[tokio::test]
async fn keyring_failure_or_absence_imports_the_file() {
    for storage in [Storage::ItemFirst, Storage::Keychain] {
        for state in ["absent", "failed", "invalid"] {
            let h = harness(false).await;
            h.app
                .set_antigravity_settings(h._dir.path().join("agy/settings.json"));
            h.app.set_antigravity_storage(storage);
            if state == "failed" {
                h.live
                    .read_failed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if state == "invalid" {
                *h.live.bytes.lock().unwrap() = Some(b"invalid".to_vec());
            }
            let path = h.app.antigravity_token_file();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let file = login_of("bob", "access-bob", later());
            fs::write(path, file.to_string()).unwrap();
            h.app.import_current(Pool::Antigravity).await.unwrap();
            assert_eq!(h.app.antigravity_load().unwrap().accounts[0].document, file);
        }
    }
}

#[tokio::test]
async fn macos_keychain_approval_can_take_longer_than_the_linux_timeout() {
    let h = harness(false).await;
    h.app
        .set_antigravity_settings(h._dir.path().join("agy/settings.json"));
    h.app.set_antigravity_storage(Storage::Keychain);
    let login = login_of("alice", "access-alice", later());
    h.live.sign_in(&login);
    h.live.read_delay_ms.store(
        storage::ITEM_LIMIT.as_millis() as u64 + 100,
        std::sync::atomic::Ordering::Relaxed,
    );
    let path = h.app.antigravity_token_file();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        login_of("bob", "access-bob", later() + 600).to_string(),
    )
    .unwrap();
    h.app.import_current(Pool::Antigravity).await.unwrap();
    assert_eq!(
        h.app.antigravity_load().unwrap().accounts[0].document,
        login
    );
    assert!(!path
        .with_file_name("cache/antigravity-keyring-unavailable")
        .exists());
}

#[tokio::test]
async fn an_explicit_import_waits_for_a_slow_keyring_and_leaves_agys_marker_alone() {
    let h = harness(false).await;
    h.app
        .set_antigravity_settings(h._dir.path().join("agy/settings.json"));
    let alice = login_of("alice", "access-alice", later());
    h.live.sign_in(&alice);
    h.app.set_antigravity_storage(Storage::ItemFirst);
    // As while the user answers an unlock prompt.
    h.live.read_delay_ms.store(
        storage::ITEM_LIMIT.as_millis() as u64 + 100,
        std::sync::atomic::Ordering::Relaxed,
    );
    let path = h.app.antigravity_token_file();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, login_of("bob", "access-bob", later()).to_string()).unwrap();
    h.app.import_current(Pool::Antigravity).await.unwrap();
    assert_eq!(
        h.app.antigravity_load().unwrap().accounts[0].document,
        alice
    );
    assert_eq!(h.app.antigravity_storage(), Storage::ItemFirst);
    assert!(!path
        .with_file_name("cache/antigravity-keyring-unavailable")
        .exists());
}

#[tokio::test]
async fn agys_login_file_takes_each_switch_and_its_later_logins_are_followed() {
    let h = harness(true).await;
    for user in ["alice", "bob"] {
        h.app
            .import_json(
                Pool::Antigravity,
                &json!({"document": login_of(user, &format!("access-{user}"), later()), "wrapped": true})
                    .to_string(),
            )
            .await
            .unwrap();
    }
    let id = |user: &str| {
        h.app
            .antigravity_load()
            .unwrap()
            .accounts
            .into_iter()
            .find(|a| a.email.as_deref() == Some(format!("{user}@gmail.com").as_str()))
            .unwrap()
            .id
    };
    h.live.sign_in(&login_of("alice", "access-alice", later()));
    // Before agy has run here, no file is made.
    h.app
        .switch_account(Pool::Antigravity, &id("bob"))
        .await
        .unwrap();
    assert!(token_file(&h.app).is_none());

    // Once agy has run, Linux and Windows create its login file. macOS
    // keeps using the Keychain unless agy already left a login file.
    fs::create_dir_all(h.app.antigravity_token_file().parent().unwrap()).unwrap();
    h.app
        .switch_account(Pool::Antigravity, &id("alice"))
        .await
        .unwrap();
    assert_eq!(
        h.app.antigravity_token_file().exists(),
        !cfg!(target_os = "macos")
    );
    if cfg!(target_os = "macos") {
        fs::write(
            h.app.antigravity_token_file(),
            stored_document(&h.app, &id("alice")).to_string(),
        )
        .unwrap();
    }

    // An existing file takes each switch on every platform.
    for user in ["bob", "alice"] {
        h.app
            .switch_account(Pool::Antigravity, &id(user))
            .await
            .unwrap();
        assert_eq!(
            pool_login::antigravity::refresh_token(&token_file(&h.app).unwrap().value).as_deref(),
            Some(format!("refresh-{user}").as_str())
        );
    }
    let file = token_file(&h.app).unwrap();
    assert!(!file.wrapped);
    assert_eq!(
        pool_login::antigravity::refresh_token(&file.value).as_deref(),
        Some("refresh-alice")
    );
    assert!(h.live.document().wrapped);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(h.app.antigravity_token_file())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Windows follows renewals and new logins in the more recent file.
    let write_file =
        |document: &Value| fs::write(h.app.antigravity_token_file(), document.to_string()).unwrap();
    write_file(&login_of("alice", "renewed-over-ssh", later() + 60));
    let shown = cards(&h.app).await;
    let alice = shown.iter().find(|a| a.id == id("alice")).unwrap();
    assert!(alice.is_current);
    assert_eq!(
        pool_login::antigravity::access_token(&stored_document(&h.app, &alice.id)).as_deref(),
        Some("renewed-over-ssh")
    );
    write_file(&login_of("bob", "bob-over-ssh", later() + 120));
    let current: Vec<_> = cards(&h.app)
        .await
        .into_iter()
        .filter(|a| a.is_current)
        .map(|a| a.id)
        .collect();
    assert_eq!(current, [id("bob")]);
    // Taken from the file, the login keeps the item's form.
    let bob = h.app.antigravity_load().unwrap().accounts;
    assert!(bob.iter().find(|a| a.id == id("bob")).unwrap().own.wrapped);

    // A renewal the item refuses stays in the file, the login agy reads,
    // though Google rotated its refresh token: the file must not go back to
    // the spent one.
    h.live
        .refused
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.fake
        .rotates
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.app
        .renew_now(Pool::Antigravity, &id("bob"))
        .await
        .unwrap();
    let file = token_file(&h.app).unwrap().value;
    assert_eq!(
        pool_login::antigravity::access_token(&file).as_deref(),
        Some("fresh-refresh-bob")
    );
    assert_eq!(
        pool_login::antigravity::refresh_token(&file).as_deref(),
        Some("rotated-refresh-bob")
    );
    h.fake
        .rotates
        .store(false, std::sync::atomic::Ordering::Relaxed);
    h.live
        .refused
        .store(false, std::sync::atomic::Ordering::Relaxed);

    // A login the item refuses leaves the file as it was.
    let before = fs::read(h.app.antigravity_token_file()).unwrap();
    h.live
        .refused
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(h
        .app
        .switch_account(Pool::Antigravity, &id("alice"))
        .await
        .is_err());
    assert_eq!(fs::read(h.app.antigravity_token_file()).unwrap(), before);
}

/// Imports alice's and bob's logins; their ids by user.
async fn alice_and_bob(h: &Harness) -> impl Fn(&str) -> String + '_ {
    for user in ["alice", "bob"] {
        h.app
            .import_json(
                Pool::Antigravity,
                &json!({"document": login_of(user, &format!("access-{user}"), later()), "wrapped": false})
                    .to_string(),
            )
            .await
            .unwrap();
    }
    |user: &str| {
        h.app
            .antigravity_load()
            .unwrap()
            .accounts
            .into_iter()
            .find(|a| a.email.as_deref() == Some(format!("{user}@gmail.com").as_str()))
            .unwrap()
            .id
    }
}
async fn current(h: &Harness) -> Vec<String> {
    cards(&h.app)
        .await
        .into_iter()
        .filter(|a| a.is_current)
        .map(|a| a.id)
        .collect()
}

#[tokio::test]
async fn on_linux_agy_takes_the_item_first_and_its_file_only_without_one() {
    let h = harness(true).await;
    h.app.set_antigravity_storage(Storage::ItemFirst);
    let id = alice_and_bob(&h).await;
    let write_file = |document: &Value| {
        let path = h.app.antigravity_token_file();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, document.to_string()).unwrap();
    };
    // The item's login, though the file holds a later one.
    h.live
        .sign_in_as(&login_of("alice", "access-alice", later()), false);
    write_file(&login_of("bob", "bob-in-file", later() + 600));
    assert_eq!(current(&h).await, [id("alice")]);

    // Without a login agy could use in the item, the file's.
    *h.live.bytes.lock().unwrap() = Some(b"not a login".to_vec());
    assert_eq!(current(&h).await, [id("bob")]);
    *h.live.bytes.lock().unwrap() = None;
    assert_eq!(current(&h).await, [id("bob")]);
    assert_eq!(
        pool_login::antigravity::access_token(&stored_document(&h.app, &id("bob"))).as_deref(),
        Some("bob-in-file")
    );
    // Neither holding one: none.
    fs::remove_file(h.app.antigravity_token_file()).unwrap();
    assert_eq!(
        h.app
            .antigravity_read_live(KeychainAccess::Background)
            .await
            .map(|login| login.is_none()),
        Ok(true)
    );

    // A switch writes the item, and the file that agy keeps.
    write_file(&login_of("bob", "bob-in-file", later()));
    h.app
        .switch_account(Pool::Antigravity, &id("alice"))
        .await
        .unwrap();
    for document in [h.live.document().value, token_file(&h.app).unwrap().value] {
        assert_eq!(
            pool_login::antigravity::refresh_token(&document).as_deref(),
            Some("refresh-alice")
        );
    }
}

#[tokio::test]
async fn on_linux_an_item_unreadable_in_the_background_keeps_the_current_login() {
    let h = harness(true).await;
    h.app.set_antigravity_storage(Storage::ItemFirst);
    let id = alice_and_bob(&h).await;
    h.live
        .sign_in_as(&login_of("alice", "access-alice", later()), false);
    assert_eq!(current(&h).await, [id("alice")]);
    let path = h.app.antigravity_token_file();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, login_of("bob", "bob-in-file", later()).to_string()).unwrap();
    let marker = path.with_file_name("cache/antigravity-keyring-unavailable");
    // Locked or failing: the file's Bob is not taken for the login agy uses.
    h.live
        .read_failed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(current(&h).await, [id("alice")]);
    h.live
        .read_failed
        .store(false, std::sync::atomic::Ordering::Relaxed);
    // Not answering in time: the same, and agy's marker is not written.
    let limit = storage::ITEM_LIMIT.as_millis() as u64;
    h.live
        .read_delay_ms
        .store(limit + 100, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(current(&h).await, [id("alice")]);
    assert!(!marker.exists());
    assert_eq!(h.app.antigravity_storage(), Storage::ItemFirst);
    // Background reads then leave the item alone for a while.
    h.live
        .read_delay_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let reads = *h.live.reads.lock().unwrap();
    assert_eq!(current(&h).await, [id("alice")]);
    assert_eq!(*h.live.reads.lock().unwrap(), reads);
    tokio::time::sleep(storage::ITEM_QUIET).await;
    h.live
        .sign_in_as(&login_of("bob", "bob-in-item", later()), false);
    assert_eq!(current(&h).await, [id("bob")]);

    // agy's own marker keeps agy, and so the pool, on the file.
    h.live
        .sign_in_as(&login_of("alice", "access-alice", later()), false);
    storage::remember_timeout(&h.app.antigravity_settings_path());
    assert!(matches!(h.app.antigravity_storage(), Storage::File(_)));
    assert_eq!(current(&h).await, [id("bob")]);
    h.app
        .switch_account(Pool::Antigravity, &id("alice"))
        .await
        .unwrap();
    assert_eq!(
        pool_login::antigravity::refresh_token(&token_file(&h.app).unwrap().value).as_deref(),
        Some("refresh-alice")
    );
    fs::write(&path, login_of("bob", "bob-in-file", later()).to_string()).unwrap();
    fs::File::options()
        .write(true)
        .open(marker)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3601))
        .unwrap();
    assert_eq!(current(&h).await, [id("alice")]);
}

/// The copies kept of agy's invalid login files, by their contents.
fn kept_invalid_files(app: &Application) -> Vec<Vec<u8>> {
    let path = app.antigravity_token_file();
    fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("antigravity-oauth-token.invalid-")
        })
        .map(|e| fs::read(e.path()).unwrap())
        .collect()
}

#[tokio::test]
async fn a_switch_replaces_a_login_file_holding_no_login_once_it_keeps_a_copy() {
    const BROKEN: &[u8] = b"{\"token\":";
    for storage in [
        Storage::File("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"),
        Storage::ItemFirst,
        Storage::Keychain,
    ] {
        let h = harness(true).await;
        h.app.set_antigravity_storage(storage);
        let id = alice_and_bob(&h).await;
        let path = h.app.antigravity_token_file();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let refresh =
            |live: Option<Document>| pool_login::antigravity::refresh_token(&live.unwrap().value);

        // No login in the item: following reports the file and keeps the card.
        *h.live.bytes.lock().unwrap() = None;
        fs::write(&path, BROKEN).unwrap();
        assert!(h
            .app
            .antigravity_read_live(KeychainAccess::Background)
            .await
            .is_err());
        // A switch to no account, or one the keyring refuses, leaves the
        // file where it is, and keeps no copy.
        assert!(h
            .app
            .switch_account(Pool::Antigravity, "no-such-account")
            .await
            .is_err());
        if storage != Storage::File("AGY_CLI_FORCE_FILE_TOKEN_STORAGE") {
            h.live
                .read_failed
                .store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(h
                .app
                .switch_account(Pool::Antigravity, &id("bob"))
                .await
                .is_err());
            h.live
                .read_failed
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        assert_eq!(fs::read(&path).unwrap(), BROKEN, "{storage:?}");
        assert!(kept_invalid_files(&h.app).is_empty(), "{storage:?}");
        // Nor does a switch Copool makes itself.
        assert!(h
            .app
            .antigravity_switch_account(&id("bob"), KeychainAccess::Background)
            .await
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), BROKEN, "{storage:?}");

        // A switch you ask for replaces it, a copy kept that only its owner
        // reads, as it may hold tokens.
        h.app
            .switch_account(Pool::Antigravity, &id("bob"))
            .await
            .unwrap();
        let live = h
            .app
            .antigravity_read_live(KeychainAccess::Background)
            .await;
        assert_eq!(refresh(live.unwrap()).as_deref(), Some("refresh-bob"));
        assert_eq!(kept_invalid_files(&h.app), [BROKEN], "{storage:?}");
        #[cfg(unix)]
        for entry in fs::read_dir(path.parent().unwrap()).unwrap() {
            use std::os::unix::fs::PermissionsExt;
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy().contains(".invalid-") {
                let mode = entry.metadata().unwrap().permissions().mode();
                assert_eq!(mode & 0o077, 0, "{storage:?}: {mode:o}");
            }
        }

        // The keyring holding a login, the broken file beside it is kept
        // too when replaced.
        if storage != Storage::File("AGY_CLI_FORCE_FILE_TOKEN_STORAGE") {
            fs::write(&path, b"not json").unwrap();
            h.app
                .switch_account(Pool::Antigravity, &id("alice"))
                .await
                .unwrap();
            assert_eq!(
                refresh(token_file(&h.app)).as_deref(),
                Some("refresh-alice")
            );
            // Within the same second as the first copy, which stays.
            let mut kept = kept_invalid_files(&h.app);
            kept.sort();
            assert_eq!(kept, [b"not json".to_vec(), BROKEN.to_vec()], "{storage:?}");
        }

        // A file that cannot be read is neither copied nor replaced: where
        // agy keeps to it, the switch fails; else the item takes the login.
        let _ = fs::remove_file(&path);
        fs::create_dir(&path).unwrap();
        let switched = h.app.switch_account(Pool::Antigravity, &id("bob")).await;
        assert_eq!(
            switched.is_err(),
            matches!(storage, Storage::File(_)),
            "{storage:?}"
        );
        assert!(path.is_dir());
    }
}

/// A switch Copool makes itself, with the item holding a login: the item
/// takes the new one, and a login file beside it holding none is left as it
/// is, with no copy made.
#[tokio::test]
async fn a_background_switch_leaves_a_login_file_holding_no_login_beside_a_valid_item() {
    const BROKEN: &[u8] = b"mock bytes";
    for storage in [Storage::ItemFirst, Storage::Keychain, Storage::Later] {
        let h = harness(true).await;
        h.app.set_antigravity_storage(storage);
        let id = alice_and_bob(&h).await;
        h.live
            .sign_in_as(&login_of("alice", "access-alice", later()), true);
        let path = h.app.antigravity_token_file();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, BROKEN).unwrap();
        h.app
            .antigravity_switch_account(&id("bob"), KeychainAccess::Background)
            .await
            .unwrap();
        assert_eq!(
            pool_login::antigravity::refresh_token(&h.live.document().value).as_deref(),
            Some("refresh-bob"),
            "{storage:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), BROKEN, "{storage:?}");
        assert!(kept_invalid_files(&h.app).is_empty(), "{storage:?}");
        // A switch you ask for then replaces it, a copy kept.
        h.app
            .switch_account(Pool::Antigravity, &id("alice"))
            .await
            .unwrap();
        assert_eq!(
            pool_login::antigravity::refresh_token(&token_file(&h.app).unwrap().value).as_deref(),
            Some("refresh-alice"),
            "{storage:?}"
        );
        assert_eq!(kept_invalid_files(&h.app), [BROKEN], "{storage:?}");
    }
    // Where agy keeps to its file, a background switch fails rather than
    // replace it (the file is the login it would follow).
    let h = harness(true).await;
    h.app
        .set_antigravity_storage(Storage::File("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));
    let id = alice_and_bob(&h).await;
    let path = h.app.antigravity_token_file();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, BROKEN).unwrap();
    assert!(h
        .app
        .antigravity_switch_account(&id("bob"), KeychainAccess::Background)
        .await
        .is_err());
    assert_eq!(fs::read(&path).unwrap(), BROKEN);
    assert!(kept_invalid_files(&h.app).is_empty());
}

#[tokio::test]
async fn where_agy_keeps_to_its_file_the_item_is_neither_read_nor_written() {
    let h = harness(true).await;
    h.app
        .set_antigravity_storage(Storage::File("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));
    let id = alice_and_bob(&h).await;
    h.live
        .sign_in_as(&login_of("alice", "access-alice", later()), false);
    let reads = *h.live.reads.lock().unwrap();
    // No file: no login, though the item holds one.
    assert_eq!(
        h.app
            .antigravity_read_live(KeychainAccess::Background)
            .await
            .map(|login| login.is_none()),
        Ok(true)
    );
    // A switch makes the file, agy's login here.
    h.app
        .switch_account(Pool::Antigravity, &id("bob"))
        .await
        .unwrap();
    let file = token_file(&h.app).unwrap();
    assert!(!file.wrapped);
    assert_eq!(
        pool_login::antigravity::refresh_token(&file.value).as_deref(),
        Some("refresh-bob")
    );
    assert_eq!(current(&h).await, [id("bob")]);
    // agy signs in to alice there; the earlier login in the item is not
    // what it uses.
    fs::write(
        h.app.antigravity_token_file(),
        login_of("alice", "alice-in-file", later() - 600).to_string(),
    )
    .unwrap();
    h.live
        .sign_in_as(&login_of("bob", "access-bob", later()), false);
    assert_eq!(current(&h).await, [id("alice")]);
    // A refused item does not matter here.
    h.live
        .refused
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.app
        .switch_account(Pool::Antigravity, &id("bob"))
        .await
        .unwrap();
    assert_eq!(
        pool_login::antigravity::refresh_token(&token_file(&h.app).unwrap().value).as_deref(),
        Some("refresh-bob")
    );
    assert_eq!(*h.live.reads.lock().unwrap(), reads);
    assert_eq!(h.live.writes(), 0);
}

#[tokio::test]
async fn an_unreadable_agy_login_file_is_left_and_the_item_still_switched() {
    let h = harness(true).await;
    for user in ["alice", "bob"] {
        h.app
            .import_json(
                Pool::Antigravity,
                &json!({"document": login_of(user, &format!("access-{user}"), later()), "wrapped": true})
                    .to_string(),
            )
            .await
            .unwrap();
    }
    h.live.sign_in(&login_of("alice", "access-alice", later()));
    // Where the file should be stands something that cannot be read as one.
    let path = h.app.antigravity_token_file();
    fs::create_dir_all(&path).unwrap();
    let bob = h
        .app
        .antigravity_load()
        .unwrap()
        .accounts
        .into_iter()
        .find(|a| a.email.as_deref() == Some("bob@gmail.com"))
        .unwrap()
        .id;
    h.app.switch_account(Pool::Antigravity, &bob).await.unwrap();
    assert_eq!(
        pool_login::antigravity::refresh_token(&h.live.document().value).as_deref(),
        Some("refresh-bob")
    );
    assert!(path.is_dir());
}

#[tokio::test]
async fn imports_are_checked_whole_and_folded_into_known_accounts() {
    let h = harness(false).await;
    let alice = login_of("alice", "access-alice", later());
    let invalid = json!([alice, {"token": {"access_token": "no-refresh"}}]).to_string();
    assert_eq!(
        h.app
            .import_json(Pool::Antigravity, &invalid)
            .await
            .unwrap_err(),
        CREDENTIALS_INVALID
    );
    assert!(cards(&h.app).await.is_empty());
    let wrapped = String::from_utf8(pool_login::antigravity::encode(&Document {
        value: login_of("bob", "access-bob", later()),
        wrapped: true,
    }))
    .unwrap();
    let document =
        json!({"accounts": [alice, wrapped, login_of("alice", "access-alice-2", later())]});
    assert_eq!(
        h.app
            .import_json(Pool::Antigravity, &document.to_string())
            .await
            .unwrap(),
        3
    );
    // The same refresh token is the same account.
    assert_eq!(cards(&h.app).await.len(), 2);
    assert!(h.fake.calls().is_empty());

    // Two logins of one Google account become one card once named.
    let again = login_of("alice-2", "access-alice-other", later());
    h.app
        .import_json(Pool::Antigravity, &again.to_string())
        .await
        .unwrap();
    assert_eq!(cards(&h.app).await.len(), 3);
    h.app.refresh_now(Pool::Antigravity, None).await.unwrap();
    let accounts = cards(&h.app).await;
    assert_eq!(accounts.len(), 2);
    let alice = accounts
        .iter()
        .find(|a| a.email.as_deref() == Some("alice@gmail.com"))
        .unwrap();
    assert!(alice.usage.is_some());
}

#[tokio::test]
async fn the_empty_pool_has_no_proxy_candidates_or_providers() {
    let h = harness(true).await;
    let proxy = h.app.proxy_status(Pool::Antigravity).await.unwrap();
    assert!(!proxy.running);
    assert_eq!(proxy.available_accounts, 0);
    assert!(h.app.start_proxy(Pool::Antigravity).await.is_err());
    assert_eq!(h.app.providers(Pool::Antigravity).unwrap(), json!([]));
    h.app
        .import_json(
            Pool::Antigravity,
            &login_of("alice", "access-alice", later()).to_string(),
        )
        .await
        .unwrap();
    let id = cards(&h.app).await[0].id.clone();
    // Other pools are unaffected by it.
    assert!(h.app.accounts(Pool::Claude).await.unwrap().is_empty());
    h.app.delete_account(Pool::Antigravity, &id).await.unwrap();
    assert!(cards(&h.app).await.is_empty());
}

#[tokio::test]
async fn quota_uses_the_cli_client_to_read_geminis_session_and_week_separately() {
    let fake = Fake::default();
    *fake.remaining.lock().unwrap() = 1.0;
    *fake.weekly_remaining.lock().unwrap() = Some(0.0036084666);
    // The same endpoint and token, with the desktop client, omit Gemini.
    let (_, body) = fake
        .cloud(
            api::QUOTA_SUMMARY_PATH,
            "access",
            json!({}),
            &api::agent(),
            "",
        )
        .await
        .unwrap();
    let desktop = crate::antigravity_cloud::quota_summary(&body, 1_796_094_000).unwrap();
    assert!(desktop.five_hour.is_none() && desktop.one_week.is_none());
    fake.calls.lock().unwrap().clear();

    let usage = fetch_usage(&fake, "access", None, "", 1_796_094_000)
        .await
        .unwrap_or_else(|_| panic!("quota request failed"));
    let session = usage.five_hour.unwrap();
    let weekly = usage.one_week.unwrap();
    assert_eq!(
        (session.used_percent, session.window_seconds),
        (0.0, 18_000)
    );
    assert_eq!(
        (weekly.used_percent, weekly.window_seconds),
        (99.6392, 604_800)
    );
    assert_eq!(usage.third_party_five_hour.unwrap().used_percent, 50.0);
    // No per-model fallback: the summary identifies both periods itself.
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].starts_with(api::QUOTA_SUMMARY_PATH));
}

#[tokio::test]
async fn unusable_quota_summaries_report_an_error_without_using_model_quota() {
    let h = harness(true).await;
    h.app
        .import_json(
            Pool::Antigravity,
            &login_of("alice", "access-alice", later()).to_string(),
        )
        .await
        .unwrap();
    let before = cards(&h.app).await.remove(0);
    let prior = serde_json::to_value(&before.usage).unwrap();
    for (status, body) in [
        (200, json!({})),
        (200, json!({"groups": []})),
        (
            200,
            json!({"groups": [{"buckets": [{"bucketId": "unknown", "remainingFraction": 0.01}]}]}),
        ),
        (503, json!({"error": {"message": "unavailable"}})),
    ] {
        *h.fake.quota_reply.lock().unwrap() = Some((status, body));
        h.fake.calls.lock().unwrap().clear();
        let error = h
            .app
            .refresh_usage(Pool::Antigravity, &before.id)
            .await
            .unwrap_err();
        if status == 200 {
            assert_eq!(error, "Antigravity reported no quota windows");
        } else {
            assert!(error.contains("HTTP 503"), "{error}");
        }
        let after = cards(&h.app).await.remove(0);
        assert_eq!(serde_json::to_value(&after.usage).unwrap(), prior);
        assert_eq!(after.usage_error.as_deref(), Some(error.as_str()));
        let calls = h.fake.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].starts_with(api::QUOTA_SUMMARY_PATH));
    }
}

#[tokio::test]
async fn missing_gemini_windows_are_not_filled_from_ambiguous_model_quota() {
    let h = harness(true).await;
    h.fake
        .per_model_gemini
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.app
        .import_json(
            Pool::Antigravity,
            &login_of("alice", "access-alice", later()).to_string(),
        )
        .await
        .unwrap();
    let card = cards(&h.app).await.remove(0);
    assert!(card.usage_error.is_none());
    let usage = card.usage.unwrap();
    // The model quota cannot distinguish a session from a week. Keep both
    // unknown, while retaining the explicitly reported Claude windows.
    assert!(usage.five_hour.is_none() && usage.one_week.is_none());
    assert!(!h
        .fake
        .calls()
        .iter()
        .any(|call| call.starts_with(api::FETCH_MODELS_PATH)));
    assert_eq!(usage.third_party_five_hour.unwrap().used_percent, 25.0);
    assert_eq!(usage.third_party_one_week.unwrap().used_percent, 0.0);
    assert_eq!(usage.plan_type.as_deref(), Some("pro"));
}

#[tokio::test]
async fn import_time_requests_take_the_shared_account_proxy() {
    let h = harness(true).await;
    let preferences = Preferences {
        account_proxy_url: "http://127.0.0.1:7890".into(),
        ..h.app.preferences().unwrap()
    };
    h.app.save_preferences(preferences).await.unwrap();
    h.live
        .sign_in(&login_of("alice", "access-alice", now_unix_seconds() - 10));
    h.app.import_current(Pool::Antigravity).await.unwrap();
    // The renewal and every quota request go through the shared proxy, which
    // the new account does not keep as its own.
    let calls = h.fake.calls();
    assert!(calls[0].starts_with("renew refresh-alice http://127.0.0.1:7890"));
    assert!(calls
        .iter()
        .filter(|c| c.starts_with("/v1internal"))
        .all(|c| c.ends_with(" http://127.0.0.1:7890")));
    let card = cards(&h.app).await.remove(0);
    assert!(card.usage.is_some() && card.proxy_url.is_empty());
}

#[tokio::test]
async fn a_browser_sign_in_joins_the_pool_without_switching() {
    let h = harness(false).await;
    let mut document = login_of("alice", "access-alice", later());
    document["auth_method"] = "consumer".into();
    document["id_token_email"] = "alice@gmail.com".into();
    assert_eq!(
        h.app
            .import_sign_in(Pool::Antigravity, document.clone(), None)
            .await
            .unwrap(),
        1
    );
    // Named by its ID token while it waits; nothing goes upstream.
    let card = cards(&h.app).await.remove(0);
    assert_eq!(card.label, "alice@gmail.com");
    assert!(card.awaiting_first_request && !card.is_current);
    assert!(h.fake.calls().is_empty());
    assert_eq!(*h.live.writes.lock().unwrap(), 0);
    // Kept as Antigravity keeps its login, for a later switch.
    h.app
        .switch_account(Pool::Antigravity, &card.id)
        .await
        .unwrap();
    let written = h.live.document();
    assert_eq!(written.value, document);
    assert_eq!(written.wrapped, cfg!(target_os = "macos"));
    // A sign-in without a refresh token is refused.
    let mut broken = document;
    broken["token"]
        .as_object_mut()
        .unwrap()
        .remove("refresh_token");
    assert!(h
        .app
        .import_sign_in(Pool::Antigravity, broken, None)
        .await
        .is_err());
}

// Whoever sends it, a card's hi asks the models of its idle windows, else
// Gemini's; its model switch asks one pool's, idle or not.
#[test]
fn a_hi_asks_the_models_of_its_idle_windows() {
    let models = || (Some("gemini".to_owned()), Some("claude".to_owned()));
    let window = |reset_at| {
        let mut window = crate::antigravity_cloud::window(0.5, None, 18_000, 100);
        window.reset_at = reset_at;
        window
    };
    let usage = |gemini, third| {
        let mut usage = crate::antigravity_cloud::snapshot(100);
        usage.five_hour = Some(window(gemini));
        usage.third_party_five_hour = Some(window(third));
        usage
    };
    let targets = |usage: Option<&crate::models::UsageSnapshot>, only| {
        hello_targets(models(), usage, only, 100).unwrap()
    };
    assert_eq!(targets(None, None), ["gemini", "claude"]);
    assert_eq!(targets(Some(&usage(None, Some(200))), None), ["gemini"]);
    assert_eq!(targets(Some(&usage(Some(200), Some(50))), None), ["claude"]);
    assert_eq!(
        targets(Some(&usage(Some(200), Some(200))), None),
        ["gemini"]
    );
    assert_eq!(
        targets(Some(&usage(Some(200), Some(200))), Some(true)),
        ["claude"]
    );
    assert_eq!(targets(Some(&usage(None, None)), Some(false)), ["gemini"]);
    assert!(hello_targets((None, Some("claude".into())), None, Some(false), 100).is_err());
    let mut rolling = usage(Some(200), Some(200));
    rolling.five_hour = Some(crate::antigravity_cloud::window(
        1.0,
        Some(18_100),
        18_000,
        100,
    ));
    rolling.third_party_five_hour = rolling.five_hour.clone();
    assert_eq!(targets(Some(&rolling), None), ["gemini", "claude"]);
    // Weekly-exhausted pool is skipped for unpinned greetings even if its 5h window is idle.
    let mut weekly_full = usage(None, None);
    weekly_full.one_week = Some(crate::models::UsageWindow {
        used_percent: 100.0,
        window_seconds: 604_800,
        reset_at: Some(500),
        clock_offset_seconds: None,
    });
    assert_eq!(targets(Some(&weekly_full), None), ["claude"]);
    // Explicit single-pool greet now still targets the requested pool.
    assert_eq!(targets(Some(&weekly_full), Some(false)), ["gemini"]);
}

#[tokio::test]
async fn quota_requests_include_the_known_project_like_the_cli() {
    let fake = Fake::default();
    assert!(fetch_usage(&fake, "access", Some("project-1"), "", 100)
        .await
        .is_ok());
    assert!(fetch_usage(&fake, "access", None, "", 100).await.is_ok());
    assert_eq!(
        *fake.quota_bodies.lock().unwrap(),
        [json!({"project": "project-1"}), json!({})]
    );
}

// A new login has no project yet, and Cloud Code refuses its quota summary
// without one; the refresh learns it first, as agy and OpenQuota do, keeps
// it, and later refreshes send it without asking again.
#[tokio::test]
async fn a_new_login_learns_its_project_before_asking_its_quota() {
    let h = harness(true).await;
    h.fake
        .requires_project
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.app
        .import_json(
            Pool::Antigravity,
            &login_of("alice", "access-alice", later()).to_string(),
        )
        .await
        .unwrap();
    let card = cards(&h.app).await.remove(0);
    assert!(card.usage_error.is_none(), "{:?}", card.usage_error);
    assert!(card.usage.unwrap().one_week.is_some());
    let calls = h.fake.calls();
    assert!(calls[0].starts_with(&format!(
        "{} access-alice {} ",
        api::LOAD_CODE_ASSIST_PATH,
        api::agent()
    )));
    assert!(calls[1].starts_with(api::QUOTA_SUMMARY_PATH));
    assert_eq!(
        *h.fake.quota_bodies.lock().unwrap(),
        [json!({"project": "project-1"})]
    );

    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with(api::LOAD_CODE_ASSIST_PATH))
            .count(),
        1
    );
    assert_eq!(
        h.app.antigravity_load().unwrap().accounts[0]
            .own
            .project
            .as_deref(),
        Some("project-1")
    );
    // If every subsequent assist call fails, the cached project still works.
    h.fake
        .assist_down
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // The project is kept: the next refresh sends it with no discovery first.
    h.fake.calls.lock().unwrap().clear();
    h.app
        .refresh_usage(Pool::Antigravity, &card.id)
        .await
        .unwrap();
    assert!(h.fake.calls()[0].starts_with(api::QUOTA_SUMMARY_PATH));
    assert_eq!(
        h.fake.quota_bodies.lock().unwrap().last(),
        Some(&json!({"project": "project-1"}))
    );
}

// A hi without a model says which pool's is missing and what its week has
// left, as Antigravity stops offering a pool's models as its quota runs out.
#[test]
fn a_hi_without_a_model_says_which_pool_lacks_one() {
    let mut usage = crate::antigravity_cloud::snapshot(100);
    usage.one_week = Some(crate::antigravity_cloud::window(0.0036, None, 604_800, 100));
    usage.third_party_one_week = Some(crate::antigravity_cloud::window(1.0, None, 604_800, 100));
    let error = |models: (Option<&str>, Option<&str>), usage, only| {
        let models = (models.0.map(str::to_owned), models.1.map(str::to_owned));
        hello_targets(models, usage, only, 100)
            .unwrap_err()
            .to_string()
    };
    assert_eq!(
        error((None, Some("claude")), Some(&usage), Some(false)),
        "Antigravity lists no Gemini model to say hi to (Gemini's weekly quota has 0.4% left)"
    );
    assert_eq!(
        error((Some("gemini"), None), Some(&usage), Some(true)),
        "Antigravity lists no Claude model to say hi to (Claude's weekly quota has 100% left)"
    );
    assert_eq!(
        error((None, None), Some(&usage), None),
        "Antigravity lists no Gemini or Claude model to say hi to \
         (Gemini's weekly quota has 0.4% left, Claude's weekly quota has 100% left)"
    );
    assert_eq!(
        error((None, None), None, Some(false)),
        "Antigravity lists no Gemini model to say hi to"
    );
}

#[tokio::test]
async fn a_hi_uses_cli_models_and_generation_but_desktop_project_discovery() {
    let fake = Fake::default();
    let result = cloud_hello(&fake, "access", "", None, None, Some(false))
        .await
        .unwrap();
    assert!(matches!(result, Hello::Said));
    assert_eq!(
        *fake.messages.lock().unwrap(),
        vec![("project-1".into(), "gemini-3.8-flash-low".into())]
    );
    let calls = fake.calls();
    assert_eq!(calls.len(), 3);
    for (call, path, agent) in [
        (&calls[0], api::LOAD_CODE_ASSIST_PATH, api::agent()),
        (
            &calls[1],
            api::FETCH_MODELS_PATH,
            crate::proxy_service::antigravity::cli_agent().await,
        ),
        (
            &calls[2],
            api::GENERATE_PATH,
            crate::proxy_service::antigravity::cli_agent().await,
        ),
    ] {
        assert_eq!(call, &format!("{path} access {agent} "));
    }
}

#[tokio::test]
async fn a_hi_starts_each_idle_five_hour_window() {
    let h = harness(true).await;
    h.app
        .import_json(
            Pool::Antigravity,
            &login_of("alice", "access-alice", later()).to_string(),
        )
        .await
        .unwrap();
    let id = cards(&h.app).await[0].id.clone();
    let set_usage = |gemini: Option<i64>, claude: Option<i64>| {
        let _lock =
            futures_util::FutureExt::now_or_never(h.app.antigravity.logins.store.lock()).unwrap();
        let mut store = h.app.antigravity_load().unwrap();
        let usage = store.accounts[0].usage.as_mut().unwrap();
        usage.five_hour.as_mut().unwrap().reset_at = gemini;
        usage.third_party_five_hour.as_mut().unwrap().reset_at = claude;
        h.app.antigravity_save(&store).unwrap();
    };
    let later_reset = now_unix_seconds() + 3600;
    // Gemini's window runs; Claude's is idle: one hi, to the cheapest
    // model of Claude's pool, in the project the refresh learned.
    set_usage(Some(later_reset), None);
    h.app.say_hi(Pool::Antigravity, &id).await.unwrap();
    assert_eq!(
        *h.fake.messages.lock().unwrap(),
        [("project-1".to_owned(), "gpt-oss-120b-medium".to_owned())]
    );
    // Both idle (one reset past): a hi to each pool.
    h.fake.messages.lock().unwrap().clear();
    set_usage(Some(now_unix_seconds() - 10), None);
    h.app.say_hi(Pool::Antigravity, &id).await.unwrap();
    let models: Vec<String> = h
        .fake
        .messages
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.1.clone())
        .collect();
    assert_eq!(models, ["gemini-3.8-flash-low", "gpt-oss-120b-medium"]);
    // One pool's model unable to answer, the other's hi is sent still, and
    // the hi says why it failed.
    h.fake.messages.lock().unwrap().clear();
    *h.fake.unanswered.lock().unwrap() = Some("gemini-3.8-flash-low");
    let error = h.app.say_hi(Pool::Antigravity, &id).await.unwrap_err();
    assert!(error.contains("HTTP 503"), "{error}");
    assert_eq!(
        *h.fake.messages.lock().unwrap(),
        [("project-1".to_owned(), "gpt-oss-120b-medium".to_owned())]
    );
    *h.fake.unanswered.lock().unwrap() = None;
    // Both running: Gemini's, as asked.
    h.fake.messages.lock().unwrap().clear();
    set_usage(Some(later_reset), Some(later_reset));
    h.app.say_hi(Pool::Antigravity, &id).await.unwrap();
    assert_eq!(h.fake.messages.lock().unwrap().len(), 1);
    assert_eq!(h.fake.messages.lock().unwrap()[0].1, "gemini-3.8-flash-low");
    // A refused token is renewed by a refresh, then the hi goes again.
    h.fake.messages.lock().unwrap().clear();
    {
        let _lock = h.app.antigravity.logins.store.lock().await;
        let mut store = h.app.antigravity_load().unwrap();
        store.accounts[0].document = login_of("alice", "expired-alice", later());
        h.app.antigravity_save(&store).unwrap();
    }
    let renewals = h.fake.renewals();
    h.app.say_hi(Pool::Antigravity, &id).await.unwrap();
    assert_eq!(h.fake.renewals(), renewals + 1);
    // The refresh read both windows idle (Gemini's reset past, Claude's
    // none): a hi to each, with the renewed token.
    let models: Vec<String> = h
        .fake
        .messages
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.1.clone())
        .collect();
    assert_eq!(models, ["gemini-3.8-flash-low", "gpt-oss-120b-medium"]);
    // The card's model switch chooses one pool alone, idle or not, and
    // which pools the card reports is read without agy's login, which is
    // in the Keychain on macOS.
    let reads = *h.live.reads.lock().unwrap();
    for (third_party, model) in [
        (true, "gpt-oss-120b-medium"),
        (false, "gemini-3.8-flash-low"),
    ] {
        for (gemini, claude) in [(None, None), (Some(later_reset), Some(later_reset))] {
            h.fake.messages.lock().unwrap().clear();
            set_usage(gemini, claude);
            h.app
                .say_hi_to(Pool::Antigravity, &id, Some(third_party))
                .await
                .unwrap();
            let models: Vec<String> = h
                .fake
                .messages
                .lock()
                .unwrap()
                .iter()
                .map(|m| m.1.clone())
                .collect();
            assert_eq!(models, [model]);
        }
    }
    assert_eq!(*h.live.reads.lock().unwrap(), reads);
    // A card reporting no third-party pool's usage has none to greet.
    {
        let _lock = h.app.antigravity.logins.store.lock().await;
        let mut store = h.app.antigravity_load().unwrap();
        let usage = store.accounts[0].usage.as_mut().unwrap();
        usage.third_party_five_hour = None;
        usage.third_party_one_week = None;
        h.app.antigravity_save(&store).unwrap();
    }
    h.fake.messages.lock().unwrap().clear();
    assert!(h
        .app
        .say_hi_to(Pool::Antigravity, &id, Some(true))
        .await
        .is_err());
    assert!(h.fake.messages.lock().unwrap().is_empty());
    // Nor does a card of another pool.
    assert!(h.app.say_hi_to(Pool::Codex, &id, Some(true)).await.is_err());
}

fn stored_document(app: &Application, id: &str) -> Value {
    let store = app.antigravity_load().unwrap();
    store
        .accounts
        .into_iter()
        .find(|a| a.id == id)
        .unwrap()
        .document
}

#[tokio::test]
async fn renewal_leaves_an_independent_file_or_item_alone() {
    for storage in [Storage::Keychain, Storage::ItemFirst, Storage::Later] {
        let h = harness(false).await;
        h.app
            .set_antigravity_settings(h._dir.path().join("agy/settings.json"));
        h.app.set_antigravity_storage(storage);
        let alice = login_of("alice", "access-alice", now_unix_seconds() - 10);
        h.live.sign_in(&alice);
        h.app.import_current(Pool::Antigravity).await.unwrap();
        let id = h.app.antigravity_load().unwrap().accounts[0].id.clone();
        let path = h.app.antigravity_token_file();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bob = login_of("bob", "access-bob", later() + 600);
        fs::write(&path, bob.to_string()).unwrap();
        h.app
            .refresh_now(Pool::Antigravity, Some(&id))
            .await
            .unwrap();
        assert_eq!(h.fake.renewals(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), bob.to_string());
        assert_eq!(
            h.live.document().value["token"]["access_token"],
            "fresh-refresh-alice"
        );

        // A file fallback must not overwrite an inaccessible item.
        h.live.sign_in(&bob);
        h.live
            .read_failed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let file = stored_document(&h.app, &id);
        fs::write(&path, file.to_string()).unwrap();
        h.fake
            .rotates
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let renewed = h.app.renew_now(Pool::Antigravity, &id).await;
        assert_eq!(h.live.document().value, bob);
        if storage == Storage::Later {
            // Windows follows the later login, the file's here.
            renewed.unwrap();
            assert_eq!(
                token_file(&h.app).unwrap().value["token"]["refresh_token"],
                "rotated-refresh-alice"
            );
        } else {
            // Where the item comes first, an unreadable one leaves the login
            // agy uses unknown: the account the file holds is not renewed.
            assert!(renewed.is_err(), "{storage:?}");
            assert_eq!(token_file(&h.app).unwrap().value, file);
        }
    }
}

#[tokio::test]
async fn a_renewal_leaves_a_login_agy_switched_to_while_it_was_read_alone() {
    for storage in [Storage::Keychain, Storage::ItemFirst, Storage::Later] {
        let h = harness(false).await;
        h.app
            .set_antigravity_settings(h._dir.path().join("agy/settings.json"));
        h.app.set_antigravity_storage(storage);
        h.live.sign_in(&login_of("alice", "access-alice", later()));
        h.app.import_current(Pool::Antigravity).await.unwrap();
        let id = h.app.antigravity_load().unwrap().accounts[0].id.clone();
        // Once renewed, Copool reads agy's login, slowly but in time, to
        // write the renewal back. Meanwhile agy switches to Bob.
        h.live.read_delay_ms.store(
            storage::ITEM_LIMIT.as_millis() as u64 / 2,
            std::sync::atomic::Ordering::Relaxed,
        );
        let switch = async {
            while h.fake.renewals() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            h.live.sign_in(&login_of("bob", "access-bob", later()));
            h.live
                .read_delay_ms
                .store(0, std::sync::atomic::Ordering::Relaxed);
        };
        let (renewed, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(h.app.renew_now(Pool::Antigravity, &id), switch)
        })
        .await
        .unwrap();
        renewed.unwrap();
        assert_eq!(
            stored_document(&h.app, &id)["token"]["access_token"],
            "fresh-refresh-alice"
        );
        assert_eq!(
            h.live.document().value["token"]["access_token"],
            "access-bob"
        );
        assert_eq!(h.live.writes(), 0);
    }
}

#[tokio::test]
async fn rotation_updates_matching_copies_in_their_own_form() {
    let h = harness(false).await;
    h.app
        .set_antigravity_settings(h._dir.path().join("agy/settings.json"));
    h.app.set_antigravity_storage(Storage::Keychain);
    let mut alice = login_of("alice", "access-alice", now_unix_seconds() - 10);
    h.live.sign_in(&alice);
    h.app.import_current(Pool::Antigravity).await.unwrap();
    let id = h.app.antigravity_load().unwrap().accounts[0].id.clone();
    let path = h.app.antigravity_token_file();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    alice["file_setting"] = true.into();
    fs::write(&path, alice.to_string()).unwrap();
    h.fake
        .rotates
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.app
        .refresh_now(Pool::Antigravity, Some(&id))
        .await
        .unwrap();
    let file = token_file(&h.app).unwrap();
    let item = h.live.document();
    assert_eq!(
        file.value["token"]["refresh_token"],
        "rotated-refresh-alice"
    );
    assert_eq!(file.value["token"], item.value["token"]);
    assert_eq!(file.value["file_setting"], true);
    assert!(item.value.get("file_setting").is_none());
    assert!(item.wrapped && !file.wrapped);
}

#[tokio::test]
async fn renewing_the_login_antigravity_uses_writes_it_back_in_its_form() {
    for wrapped in [true, false] {
        let h = harness(false).await;
        // Antigravity's login as agy keeps it, its access token expired.
        let mut item = login_of("alice", "access-alice", now_unix_seconds() - 10);
        item["token"]["expires_in"] = 3599.into();
        item["auth_method"] = "consumer".into();
        item["id_token_email"] = "alice@gmail.com".into();
        h.live.sign_in_as(&item, wrapped);
        h.app.import_current(Pool::Antigravity).await.unwrap();
        let id = cards(&h.app).await[0].id.clone();
        // A field of the item that Copool's copy lacks.
        item["agy_setting"] = json!({"kept": true});
        h.live.sign_in_as(&item, wrapped);

        h.app
            .refresh_now(Pool::Antigravity, Some(&id))
            .await
            .unwrap();
        assert_eq!(h.fake.renewals(), 1);
        assert_eq!(h.live.writes(), 1);
        let stored = stored_document(&h.app, &id);
        assert_eq!(
            pool_login::antigravity::access_token(&stored).as_deref(),
            Some("fresh-refresh-alice")
        );
        let written = h.live.document();
        assert_eq!(written.wrapped, wrapped);
        // The item's own keys, order and fields; only the tokens are new.
        let mut expected = item.clone();
        expected["token"]["access_token"] = "fresh-refresh-alice".into();
        expected["token"]["expiry"] = written.value["token"]["expiry"].clone();
        assert_eq!(written.value.to_string(), expected.to_string());
        assert!(written.value["token"]["expiry"].is_string());
        assert_eq!(
            pool_login::antigravity::expiry(&written.value),
            pool_login::antigravity::expiry(&stored)
        );
        assert!(pool_login::antigravity::expiry(&stored).unwrap() > now_unix_seconds() + 3000);
        let card = cards(&h.app).await.remove(0);
        assert!(card.is_current && card.usage.is_some() && card.usage_error.is_none());
    }
}

#[tokio::test]
async fn a_renewal_that_rotates_the_refresh_token_is_written_back_too() {
    let h = harness(false).await;
    h.live
        .sign_in(&login_of("alice", "access-alice", now_unix_seconds() - 10));
    h.app.import_current(Pool::Antigravity).await.unwrap();
    let id = cards(&h.app).await[0].id.clone();
    h.fake
        .rotates
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.app
        .refresh_now(Pool::Antigravity, Some(&id))
        .await
        .unwrap();
    assert_eq!(h.fake.renewals(), 1);
    // Antigravity's login gets the new refresh token, and stays the
    // card in use.
    assert_eq!(h.live.writes(), 1);
    let written = h.live.document().value;
    assert_eq!(
        pool_login::antigravity::refresh_token(&written).as_deref(),
        Some("rotated-refresh-alice")
    );
    assert_eq!(written, stored_document(&h.app, &id));
    assert!(cards(&h.app).await[0].is_current);
}

#[tokio::test]
async fn a_refused_write_back_does_not_fail_the_refresh() {
    let h = harness(true).await;
    let expired = login_of("alice", "access-alice", now_unix_seconds() - 10);
    h.live.sign_in(&expired);
    h.live
        .refused
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.app.import_current(Pool::Antigravity).await.unwrap();
    let card = cards(&h.app).await.remove(0);
    assert!(card.usage.is_some() && card.usage_error.is_none());
    assert_eq!(
        pool_login::antigravity::access_token(&stored_document(&h.app, &card.id)).as_deref(),
        Some("fresh-refresh-alice")
    );
    // Renew now succeeds too; Antigravity's login stays as it was.
    h.app.renew_now(Pool::Antigravity, &card.id).await.unwrap();
    assert_eq!(h.fake.renewals(), 2);
    assert_eq!(h.live.writes(), 0);
    assert_eq!(h.live.document().value, expired);
    let card = cards(&h.app).await.remove(0);
    assert!(card.usage_error.is_none());
}

#[test]
fn antigravitys_item_is_reached_only_through_the_security_tool() {
    // No in-process Keychain call for the item: its partition list would
    // become Copool's, and agy's next access would ask for approval.
    for (file, source) in [
        ("antigravity.rs", include_str!("../antigravity.rs")),
        ("login.rs", include_str!("login.rs")),
        ("security.rs", include_str!("security.rs")),
    ] {
        for call in [
            "claude::keychain",
            "security_framework",
            "SecItem",
            "SecKeychain",
            "passwords::",
        ] {
            assert!(!source.contains(call), "{file} uses {call}");
        }
    }
}

/// A Sub2api admin API with Antigravity accounts, recording request paths:
/// one in use, and a Gemini CLI account the pool must not show. It reports
/// `version`, and refuses to without one.
async fn sub2api_server(
    requests: Arc<Mutex<Vec<String>>>,
    version: Arc<Mutex<Option<&'static str>>>,
) -> String {
    sub2api_server_reporting(requests, version, Arc::default()).await
}
/// `sub2api_server`, its accounts' usage `usage` once set.
async fn sub2api_server_reporting(
    requests: Arc<Mutex<Vec<String>>>,
    version: Arc<Mutex<Option<&'static str>>>,
    usage: Arc<Mutex<Option<Value>>>,
) -> String {
    use axum::{extract::Request, response::IntoResponse, routing::any, Json, Router};
    let router = Router::new().fallback(any(move |request: Request| {
        let requests = requests.clone();
        let version = *version.lock().unwrap();
        let usage = usage.lock().unwrap().clone();
        async move {
            let uri = request.uri().path_and_query().unwrap().to_string();
            if !uri.starts_with("/api/v1/auth/login") {
                assert_eq!(
                    request.headers().get("authorization").unwrap(),
                    "Bearer admin"
                );
            }
            // A connection test, recorded with its model, as Sub2api answers it.
            if uri.ends_with("/test") {
                let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                requests
                    .lock()
                    .unwrap()
                    .push(format!("{uri} {}", body["model_id"].as_str().unwrap()));
                return "data: {\"type\":\"test_start\"}\n\ndata: {\"type\":\"test_complete\",\"success\":true}\n\n"
                    .into_response();
            }
            requests.lock().unwrap().push(uri.clone());
            let data = if uri.starts_with("/api/v1/auth/login") {
                json!({"access_token": "admin"})
            } else if uri == "/api/v1/admin/system/version" {
                match version {
                    Some(version) => json!({"version": version}),
                    None => {
                        return Json(json!({"code": 500, "message": "unavailable"}))
                            .into_response()
                    }
                }
            } else if uri.starts_with("/api/v1/admin/accounts?") {
                json!({"items": [
                    {"id": 7, "name": "relay-alias", "platform": "antigravity", "type": "oauth", "status": "active",
                     "extra": {"email": " "}, "credentials": {"email": "pro@gmail.com", "plan_type": "g1-pro-tier"}},
                    {"id": 8, "name": "cli@gmail.com", "platform": "gemini", "type": "oauth", "status": "active"}
                ], "pages": 1})
            } else if let Some(usage) = usage {
                usage
            } else {
                json!({"antigravity_quota_groups": [
                    {"key": "gemini", "windows": [
                        {"window": "5h", "utilization": 25, "resets_at": "2099-01-01T00:00:00Z"},
                        {"window": "weekly", "utilization": 10, "resets_at": "2099-01-05T00:00:00Z"}]},
                    {"key": "3p", "windows": [
                        {"window": "5h", "utilization": 50, "resets_at": "2099-01-01T00:00:00Z"}]}
                ], "antigravity_quota": {
                    "gemini-3-flash": {"utilization": 0, "reset_time": "2099-01-01T00:00:00Z"},
                    "gemini-3.1-pro-high": {"utilization": 25, "reset_time": "2099-01-01T00:00:00Z"},
                    "gemini-3.1-pro-low": {"utilization": 25, "reset_time": "2099-01-01T00:00:00Z"},
                    "claude-sonnet-4-6": {"utilization": 50, "reset_time": "2099-01-01T00:00:00Z"}
                }})
            };
            Json(json!({"code": 0, "data": data})).into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}")
}

// A Sub2api before 0.2.20 reports no weekly windows: its cards name its
// version, kept while Sub2api does not say, until an upgrade reports them.
#[tokio::test]
async fn a_card_of_a_sub2api_without_weekly_usage_names_its_version() {
    let h = harness(true).await;
    let version = Arc::new(Mutex::new(Some("0.1.177")));
    let base = sub2api_server(Arc::new(Mutex::new(Vec::new())), version.clone()).await;
    let saved = h
        .app
        .save_provider(
            Pool::Antigravity,
            json!({"name": "Relay", "baseURL": base,
                   "username": "admin@example.com", "password": "secret"}),
        )
        .await
        .unwrap();
    let id = saved["id"].as_str().unwrap().to_owned();
    let outdated = |accounts: Vec<AccountSummary>| {
        accounts
            .into_iter()
            .find(|a| crate::provider_accounts::is_card(Pool::Antigravity, &a.id))
            .unwrap()
            .outdated_sub2api_version
    };
    for (reported, shown, sync) in [
        (Some("0.1.177"), Some("0.1.177"), true),
        (None, Some("0.1.177"), false),
        (Some("v0.2.20"), None, false),
    ] {
        *version.lock().unwrap() = reported;
        h.app
            .refresh_provider(Pool::Antigravity, &id, sync)
            .await
            .unwrap();
        assert_eq!(
            outdated(cards(&h.app).await).as_deref(),
            shown,
            "{reported:?}"
        );
    }
}

fn read_json(path: &std::path::Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

// agy's settings, environment and the Sub2api server are all temporary: no
// real settings, shell, Keychain item or relay is used.
#[tokio::test]
async fn a_sub2api_card_puts_agy_on_the_gemini_api_and_an_account_takes_it_back() {
    let h = harness(true).await;
    let settings = h._dir.path().join("agy/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let original = "{\n  \"trustedWorkspaces\": [\n    \"/w\"\n  ]\n}\n";
    fs::write(&settings, original).unwrap();
    h.app.set_antigravity_settings(settings.clone());
    // Gemini's `.env` and the shell's startup file, beside agy's settings.
    let env = h._dir.path().join(".env");
    let env_original = "# mine\nexport GOOGLE_GEMINI_BASE_URL=\"https://old.invalid\"\n";
    fs::write(&env, env_original).unwrap();
    let rc = h._dir.path().join("zshrc");
    let rc_original = "alias ll='ls -l'";
    fs::write(&rc, rc_original).unwrap();
    h.app.set_antigravity_shell_rc(rc.clone());
    // A fake shell: its profile's exports, then the `.env` in order, which
    // its startup file loads itself ("loads"), once Copool has it ("not"),
    // or before another gateway is exported over it ("broken").
    type Exports = std::collections::BTreeMap<String, String>;
    let profile = Arc::new(Mutex::new(Exports::new()));
    let shell = Arc::new(Mutex::new("broken"));
    let (exports, mode) = (profile.clone(), shell.clone());
    let (env_file, rc_file) = (env.clone(), rc.clone());
    // The provider's address, edited while the shell is asked.
    let moved = Arc::new(Mutex::new(None::<String>));
    let (edit, store_file) = (
        moved.clone(),
        h.app.paths.data_dir.join("antigravity-accounts.json"),
    );
    h.app
        .set_antigravity_environment(Arc::new(move |names: &[&str], _now: bool| {
            if let Some(url) = edit.lock().unwrap().as_deref() {
                let mut store = read_json(&store_file);
                store["providers"][0]["baseURL"] = url.into();
                fs::write(&store_file, store.to_string()).unwrap();
            }
            let mut vars = exports.lock().unwrap().clone();
            let mode = *mode.lock().unwrap();
            let loads = mode != "not"
                || fs::read_to_string(&rc_file)
                    .unwrap_or_default()
                    .contains(&format!(". '{}'", env_file.display()));
            let text = fs::read_to_string(&env_file).unwrap_or_default();
            for line in text.lines().filter(|line| loads && !line.starts_with('#')) {
                let line = line.strip_prefix("export ").unwrap_or(line);
                let Some((name, value)) = line.split_once('=') else {
                    continue;
                };
                let value = match value.strip_prefix('\'') {
                    Some(literal) => literal.trim_end_matches('\'').to_owned(),
                    None => {
                        let value = value.trim_matches('"');
                        match value.strip_prefix("${").and_then(|v| v.strip_suffix('}')) {
                            Some(other) => vars.get(other).cloned().unwrap_or_default(),
                            None => value.to_owned(),
                        }
                    }
                };
                vars.insert(name.to_owned(), value);
            }
            if mode == "broken" {
                vars.insert(sub2api::BASE_URL.into(), "https://elsewhere.invalid".into());
            }
            names
                .iter()
                .map(|name| vars.get(*name).filter(|v| !v.is_empty()).cloned())
                .collect()
        }));
    let export = |name: &str, value: &str| {
        profile
            .lock()
            .unwrap()
            .insert(name.to_owned(), value.to_owned());
    };
    let requests = Arc::new(Mutex::new(Vec::new()));
    let reported = Arc::new(Mutex::new(None::<Value>));
    let base = sub2api_server_reporting(
        requests.clone(),
        Arc::new(Mutex::new(Some("0.2.24"))),
        reported.clone(),
    )
    .await;
    // The address agy's gateway names works as well as the root.
    let saved = h
        .app
        .save_provider(
            Pool::Antigravity,
            json!({"name": "Relay", "baseURL": format!("{base}/antigravity/"),
                   "username": "admin@example.com", "password": "secret"}),
        )
        .await
        .unwrap();
    assert_eq!(saved["baseURL"], base);
    assert!(saved.get("password").is_none());
    // agy's key is GEMINI_API_KEY's unless a variable is named; a key
    // itself is refused, never kept.
    assert_eq!(saved["apiKeyVariable"], sub2api::API_KEY);
    let id = saved["id"].as_str().unwrap().to_owned();
    let edit = |variable: &str, url: &str| {
        json!({"id": id, "name": "Relay", "baseURL": url,
               "username": "admin@example.com", "apiKeyVariable": variable})
    };
    assert_eq!(
        h.app
            .save_provider(Pool::Antigravity, edit("sk-relay", &base))
            .await
            .unwrap_err(),
        sub2api::API_KEY_VARIABLE_INVALID
    );
    assert_eq!(
        h.app.providers(Pool::Antigravity).unwrap()[0]["name"],
        "Relay"
    );
    assert_eq!(
        h.app
            .refresh_provider(Pool::Antigravity, &id, true)
            .await
            .unwrap(),
        1
    );
    assert!(requests
        .lock()
        .unwrap()
        .iter()
        .any(|uri| uri.contains("platform=antigravity")));

    // An account beside the provider's card, in use.
    h.app
        .import_json(
            Pool::Antigravity,
            &json!({"document": login_of("alice", "access-alice", later()), "wrapped": true})
                .to_string(),
        )
        .await
        .unwrap();
    let accounts = cards(&h.app).await;
    assert_eq!(accounts.len(), 2);
    let is_card = |a: &&AccountSummary| crate::provider_accounts::is_card(Pool::Antigravity, &a.id);
    let card = accounts.iter().find(is_card).unwrap().clone();
    let alice = accounts.iter().find(|a| !is_card(a)).unwrap().clone();
    assert_eq!(card.source_tag.as_deref(), Some("SUB2API"));
    assert_eq!(card.outdated_sub2api_version, None);
    assert_eq!(card.email.as_deref(), Some("pro@gmail.com"));
    assert_eq!(card.label, "pro@gmail.com");
    assert_eq!(card.plan_type.as_deref(), Some("pro"));
    let usage = card.usage.as_ref().unwrap();
    assert_eq!(usage.plan_type, card.plan_type);
    assert_eq!(usage.five_hour.as_ref().unwrap().used_percent, 25.0);
    assert_eq!(usage.one_week.as_ref().unwrap().used_percent, 10.0);
    assert_eq!(
        usage.third_party_five_hour.as_ref().unwrap().used_percent,
        50.0
    );
    assert!(!card.is_current);
    h.app
        .switch_account(Pool::Antigravity, &alice.id)
        .await
        .unwrap();
    // The account's switch had nothing to take back.
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    let writes = h.live.writes();

    // Without agy's key, with a blank one, or with a shell that has another
    // gateway even after loading the `.env` last, nothing changes.
    for (exported, error) in [
        (None, sub2api::API_KEY_MISSING),
        (Some("  "), sub2api::API_KEY_MISSING),
        (Some("sk-profile"), sub2api::ENV_NOT_LOADED),
    ] {
        if let Some(key) = exported {
            export(sub2api::API_KEY, key);
        }
        assert_eq!(
            h.app
                .switch_account(Pool::Antigravity, &card.id)
                .await
                .unwrap_err(),
            error
        );
        assert_eq!(fs::read_to_string(&settings).unwrap(), original);
        assert_eq!(fs::read_to_string(&env).unwrap(), env_original);
        assert_eq!(fs::read_to_string(&rc).unwrap(), rc_original);
    }
    // A shell that does not load the `.env` gets it loaded, last.
    *shell.lock().unwrap() = "not";
    let execution = h
        .app
        .switch_account(Pool::Antigravity, &card.id)
        .await
        .unwrap();
    assert_eq!(execution.provider.as_deref(), Some("Relay"));
    assert_eq!(
        read_json(&settings),
        json!({"trustedWorkspaces": ["/w"], "modelProvider": "gemini"})
    );
    // The user's own lines stay; Copool's block after them wins.
    let block = |key: &str, url: &str| {
        format!(
            "{env_original}\n# >>> Copool: agy's Sub2api provider (rewritten on each switch) >>>\n\
             {key}GOOGLE_GEMINI_BASE_URL='{url}/antigravity'\n# <<< Copool <<<\n"
        )
    };
    assert_eq!(fs::read_to_string(&env).unwrap(), block("", &base));
    let rc_loaded = fs::read_to_string(&rc).unwrap();
    assert!(
        rc_loaded.starts_with("alias ll='ls -l'\n\n# Copool:"),
        "{rc_loaded}"
    );
    // Once loaded, another switch adds nothing more.
    h.app
        .switch_account(Pool::Antigravity, &card.id)
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&rc).unwrap(), rc_loaded);
    // Through Coport, the address is Coport's with Sub2api's in its path,
    // as Coport routes an upstream URL; the admin API is still Sub2api's,
    // reached directly. Another variable's value is agy's key, once a shell
    // exports it.
    let coport = format!("http://127.0.0.1:8787/antigravity/{base}");
    let saved = h
        .app
        .save_provider(
            Pool::Antigravity,
            edit("RELAY_KEY", &format!("{coport}/antigravity/")),
        )
        .await
        .unwrap();
    assert_eq!(saved["baseURL"], coport);
    requests.lock().unwrap().clear();
    assert_eq!(
        h.app
            .refresh_provider(Pool::Antigravity, &id, true)
            .await
            .unwrap(),
        1
    );
    assert!(!requests.lock().unwrap().is_empty());
    assert_eq!(
        h.app
            .switch_account(Pool::Antigravity, &card.id)
            .await
            .unwrap_err(),
        sub2api::API_KEY_MISSING
    );
    assert_eq!(fs::read_to_string(&env).unwrap(), block("", &base));
    export("RELAY_KEY", "sk-relay");
    h.app
        .switch_account(Pool::Antigravity, &card.id)
        .await
        .unwrap();
    let applied = block("GEMINI_API_KEY=\"${RELAY_KEY}\"\n", &coport);
    assert_eq!(fs::read_to_string(&env).unwrap(), applied);
    // The login stays in the Keychain, for an account's switch.
    assert_eq!(h.live.writes(), writes);
    for account in cards(&h.app).await {
        assert_eq!(account.is_current, account.id == card.id, "{}", account.id);
    }
    // agy's own edits while on the provider stay.
    fs::write(
        &settings,
        "{\"trustedWorkspaces\":[\"/w\",\"/x\"],\"modelProvider\":\"gemini\"}",
    )
    .unwrap();

    // A Keychain that refuses the login leaves agy on the provider.
    h.live
        .refused
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(h
        .app
        .switch_account(Pool::Antigravity, &alice.id)
        .await
        .is_err());
    assert_eq!(read_json(&settings)["modelProvider"], "gemini");
    assert_eq!(fs::read_to_string(&env).unwrap(), applied);
    assert!(cards(&h.app)
        .await
        .iter()
        .any(|a| a.id == card.id && a.is_current));
    h.live
        .refused
        .store(false, std::sync::atomic::Ordering::Relaxed);

    h.app
        .switch_account(Pool::Antigravity, &alice.id)
        .await
        .unwrap();
    assert_eq!(
        read_json(&settings),
        json!({"trustedWorkspaces": ["/w", "/x"]})
    );
    // The user's `.env` is theirs again; the startup file keeps loading it.
    assert_eq!(fs::read_to_string(&env).unwrap(), env_original);
    assert_eq!(fs::read_to_string(&rc).unwrap(), rc_loaded);
    assert_eq!(
        pool_login::antigravity::refresh_token(&h.live.document().value).as_deref(),
        Some("refresh-alice")
    );
    for account in cards(&h.app).await {
        assert_eq!(account.is_current, account.id == alice.id, "{}", account.id);
    }
    let store = h.app.antigravity_load().unwrap();
    assert!(store.settings_provider.is_none() && store.settings_record.is_none());

    // Settings set to the Gemini API by hand show the login as not in use;
    // a provider's card is current only once applied.
    fs::write(&settings, "{\"modelProvider\":\"gemini\"}").unwrap();
    assert!(cards(&h.app).await.iter().all(|a| !a.is_current));
    // A provider's card says hi as an account's does, each model through
    // Sub2api's connection test: Gemini's while both windows run, the third
    // party's when its model switch asks.
    let tests = |requests: &Mutex<Vec<String>>| {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|uri| uri.contains("/test "))
            .cloned()
            .collect::<Vec<_>>()
    };
    h.app.say_hi(Pool::Antigravity, &card.id).await.unwrap();
    h.app
        .say_hi_to(Pool::Antigravity, &card.id, Some(true))
        .await
        .unwrap();
    assert_eq!(
        tests(&requests),
        [
            "/api/v1/admin/accounts/7/test gemini-3.1-pro-low",
            "/api/v1/admin/accounts/7/test claude-sonnet-4-6",
        ]
    );
    // The hi reads the account's usage anew: its third-party window idle
    // there since the card's last reading, its hi goes there alone.
    *reported.lock().unwrap() = Some(json!({
        "antigravity_quota_groups": [
            {"key": "gemini", "windows": [
                {"window": "5h", "utilization": 25, "resets_at": "2099-01-01T00:00:00Z"}]},
            {"key": "3p", "windows": [{"window": "5h", "utilization": 0, "resets_at": null}]}
        ],
        "antigravity_quota": {
            "gemini-3.1-pro-low": {"utilization": 25, "reset_time": "2099-01-01T00:00:00Z"},
            "claude-sonnet-4-6": {"utilization": 0, "reset_time": "2099-01-01T05:00:00Z"}
        }
    }));
    requests.lock().unwrap().clear();
    h.app.say_hi(Pool::Antigravity, &card.id).await.unwrap();
    assert_eq!(
        tests(&requests),
        ["/api/v1/admin/accounts/7/test claude-sonnet-4-6"]
    );
    // An account Sub2api cannot use says why, and is not tested.
    *reported.lock().unwrap() =
        Some(json!({"is_forbidden": true, "forbidden_reason": "Google refuses it"}));
    requests.lock().unwrap().clear();
    assert_eq!(
        h.app.say_hi(Pool::Antigravity, &card.id).await.unwrap_err(),
        "Google refuses it"
    );
    assert!(tests(&requests).is_empty());
    *reported.lock().unwrap() = None;

    // A provider edited during its switch leaves agy as it was.
    *moved.lock().unwrap() = Some("https://moved.invalid".into());
    assert_eq!(
        h.app
            .switch_account(Pool::Antigravity, &card.id)
            .await
            .unwrap_err(),
        "The Antigravity provider changed during the switch; switch again"
    );
    assert_eq!(read_json(&settings), json!({"modelProvider": "gemini"}));
    assert_eq!(fs::read_to_string(&env).unwrap(), env_original);
    assert!(h
        .app
        .antigravity_load()
        .unwrap()
        .settings_provider
        .is_none());
}

#[test]
fn sub2apis_antigravity_usage_requires_explicit_quota_windows() {
    let now = 1_000;
    let groups = sub2api_usage(
        &json!({"subscription_tier": "ULTRA", "subscription_tier_raw": "g1-ultra-lite-tier", "antigravity_quota_groups": [
            {"key": "gemini", "windows": [{"window": "5h", "utilization": 12.5, "resets_at": "2099-01-01T00:00:00Z"}]},
            {"key": "other", "windows": [{"window": "5h", "utilization": 99}]}
        ]}),
        now,
    )
    .unwrap();
    assert_eq!(groups.plan_type.as_deref(), Some("ultra 5x"));
    assert_eq!(groups.five_hour.as_ref().unwrap().used_percent, 12.5);
    assert!(groups.third_party_five_hour.is_none() && groups.one_week.is_none());
    // A reset alone does not say which period limits a model.
    let models = sub2api_usage(
        &json!({"subscription_tier": "UNKNOWN", "antigravity_quota": {
            "gemini-3-pro": {"utilization": 40, "reset_time": "2099-01-01T00:00:00Z"},
            "gemini-3-flash": {"utilization": 20, "reset_time": "2099-01-01T00:00:00Z"},
            "claude-sonnet": {"utilization": 70, "reset_time": "2099-01-01T00:00:00Z"}
        }}),
        now,
    )
    .unwrap_err();
    assert_eq!(
        models,
        "Sub2api reports no Antigravity quota windows for this account"
    );
    // An account Sub2api cannot use says why.
    for (body, error) in [
        (
            json!({"is_forbidden": true, "forbidden_reason": "verify"}),
            "verify",
        ),
        (
            json!({"needs_reauth": true}),
            "The account must sign in to Sub2api again",
        ),
        (
            json!({}),
            "Sub2api reports no Antigravity quota windows for this account",
        ),
    ] {
        assert_eq!(sub2api_usage(&body, now).unwrap_err(), error);
    }
}

#[tokio::test]
async fn agy_proxy_fails_over_and_unwraps_cloud_code_streams() {
    use crate::proxy_service::start_api_proxy_with_runtime;
    use axum::{
        extract::Request, http::StatusCode, response::IntoResponse, routing::post, Json, Router,
    };

    let h = harness(true).await;
    let app = h.app.into_shared();
    for name in ["alice", "bob"] {
        h.live
            .sign_in(&login_of(name, &format!("access-{name}"), later()));
        app.antigravity_import_current().await.unwrap();
    }
    let calls = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new().fallback(post({
        let calls = calls.clone();
        move |req: Request| {
            let calls = calls.clone();
            async move {
                let token = req.headers()["authorization"].to_str().unwrap().to_owned();
                assert!(req.headers().get("x-goog-api-key").is_none());
                assert_eq!(
                    req.headers()["user-agent"],
                    crate::proxy_service::antigravity::cli_agent().await
                );
                if req.uri().path() == api::FETCH_MODELS_PATH {
                    let bytes = axum::body::to_bytes(req.into_body(), 1024).await.unwrap();
                    assert_eq!(
                        serde_json::from_slice::<Value>(&bytes).unwrap()["project"],
                        "project-1"
                    );
                    // Neon is usable upstream with the CLI User-Agent; also test fallback when absent.
                    return Json(json!({"models":{
                        "gemini-3.1-pro-high": {},
                        "gemini-4-neon-high": {}
                    }}))
                    .into_response();
                }
                assert_eq!(
                    req.uri().path_and_query().unwrap().as_str(),
                    "/v1internal:streamGenerateContent?alt=sse"
                );
                let bytes = axum::body::to_bytes(req.into_body(), 4 * 1024 * 1024)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                calls.lock().unwrap().push(token.clone());
                if token == "Bearer access-bob" {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error":{"message":"rate limited"}})),
                    )
                        .into_response();
                }
                if token == "Bearer access-alice" {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error":{"message":"token expired"}})),
                    )
                        .into_response();
                }
                assert_eq!(body["project"], "project-1");
                assert_eq!(body["userAgent"], "antigravity");
                assert_eq!(body["requestType"], "agent");
                assert!(body["requestId"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("agent/")));
                let thinking = &body["request"]["generationConfig"]["thinkingConfig"];
                let expected = match thinking["thinkingLevel"].as_str() {
                    Some("HIGH") => "gemini-4-neon-high",
                    Some("EXTRA_HIGH") => "gemini-4-neon-xhigh",
                    _ => "gemini-3.1-pro-high",
                };
                assert_eq!(body["model"], expected);
                assert!(body["request"]["contents"].is_array());
                let frame = |text, finish| {
                    let mut candidate = json!({"content":{"role":"model","parts":[{"text":text}]}});
                    if finish {
                        candidate["finishReason"] = "STOP".into();
                    }
                    format!(
                        "data: {}\r\n\r\n",
                        json!({"response":{"candidates":[candidate]}})
                    )
                };
                (
                    [("content-type", "text/event-stream")],
                    frame("MOCK_", false).replace("\r\n", "\n") + &frame("OK", true),
                )
                    .into_response()
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut storage = app.proxy_storage(Pool::Antigravity);
    storage.upstream_base_url = Some(format!("http://{}", listener.local_addr().unwrap()));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let status = start_api_proxy_with_runtime(
        &storage,
        &app.state.antigravity_api_proxy,
        Some(0),
        "127.0.0.1",
    )
    .await
    .unwrap();
    let base = status.base_url.unwrap();
    let key = status.api_key.unwrap();
    let post = |key: &str| {
        reqwest::Client::new().post(format!("{base}/v1beta/models/gemini-3.1-pro-preview:streamGenerateContent?alt=sse"))
        .header("x-goog-api-key", key).json(&json!({"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"thinkingConfig":{"thinkingBudget":-1}}})).send()
    };
    assert_eq!(post("wrong").await.unwrap().status(), 401);
    assert!(calls.lock().unwrap().is_empty());
    let response = post(&key).await.unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    let parts: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(parts.len(), 2);
    assert_eq!(
        parts[0]["candidates"][0]["content"]["parts"][0]["text"],
        "MOCK_"
    );
    assert_eq!(parts[1]["candidates"][0]["finishReason"], "STOP");
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "Bearer access-bob",
            "Bearer access-alice",
            "Bearer fresh-refresh-alice"
        ]
    );
    assert!(!app.proxy_status(Pool::Codex).await.unwrap().running);
    let rotated = app.rotate_proxy_key(Pool::Antigravity).await.unwrap();
    assert_eq!(post(&key).await.unwrap().status(), 401);
    assert_eq!(
        post(rotated.api_key.as_deref().unwrap())
            .await
            .unwrap()
            .status(),
        200
    );
    let neon = reqwest::Client::new()
        .post(format!(
            "{base}/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse"
        ))
        .header("x-goog-api-key", rotated.api_key.as_deref().unwrap())
        .json(&json!({"contents":[{"parts":[{"text":"hi"}]}],
            "generationConfig":{"thinkingConfig":{"thinkingLevel":"HIGH"}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(neon.status(), 200);
    assert!(neon.text().await.unwrap().contains("MOCK_"));
    let neon_xhigh = reqwest::Client::new()
        .post(format!(
            "{base}/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse"
        ))
        .header("x-goog-api-key", rotated.api_key.as_deref().unwrap())
        .json(&json!({"contents":[{"parts":[{"text":"hi"}]}],
            "generationConfig":{"thinkingConfig":{"thinkingLevel":"EXTRA_HIGH"}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(neon_xhigh.status(), 200);
    assert!(neon_xhigh.text().await.unwrap().contains("MOCK_"));
    app.stop_proxy(Pool::Antigravity).await.unwrap();
}

#[tokio::test]
async fn agy_proxy_forwards_to_the_imported_gateway_with_its_own_key() {
    use axum::{http::HeaderMap, routing::post, Json, Router};
    let h = harness(true).await;
    let app = h.app.into_shared();
    app.set_antigravity_environment(Arc::new(|names, _| {
        names
            .iter()
            .map(|name| (*name == "RELAY_KEY").then(|| "upstream-key".to_owned()))
            .collect()
    }));
    let router = Router::new().route(
        "/antigravity/v1beta/models/gemini-4-neon:generateContent",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["x-goog-api-key"], "upstream-key");
            assert!(headers.get("authorization").is_none());
            assert_eq!(body["tools"], json!([{"functionDeclarations":[]}]));
            Json(json!({"candidates":[{"finishReason":"STOP"}]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut store = app.antigravity_load().unwrap();
    store.providers.push(serde_json::from_value(json!({
        "id":"relay", "name":"relay", "baseURL":base, "apiKeyVariable":"RELAY_KEY",
        "importedAccountIDs":[7], "cachedAccounts":[{"id":7,"name":"alice","accountType":"oauth","status":"active"}]
    })).unwrap());
    // A provider without its URL is left out, not every route.
    store.providers.push(serde_json::from_value(json!({
        "id":"unset", "name":"unset", "baseURL":"", "apiKeyVariable":"RELAY_KEY",
        "importedAccountIDs":[8], "cachedAccounts":[{"id":8,"name":"bob","accountType":"oauth","status":"active"}]
    })).unwrap());
    app.antigravity_save(&store).unwrap();
    let storage = app.proxy_storage(Pool::Antigravity);
    let status = crate::proxy_service::start_api_proxy_with_runtime(
        &storage,
        &app.state.antigravity_api_proxy,
        Some(0),
        "127.0.0.1",
    )
    .await
    .unwrap();
    let response = reqwest::Client::new()
        .post(format!(
            "{}/v1beta/models/gemini-4-neon:generateContent",
            status.base_url.unwrap()
        ))
        .header("x-goog-api-key", status.api_key.unwrap())
        .json(&json!({"tools":[{"functionDeclarations":[]}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["candidates"][0]["finishReason"],
        "STOP"
    );
    app.stop_proxy(Pool::Antigravity).await.unwrap();
}

#[tokio::test]
async fn a_remote_node_receives_only_released_logins_and_syncs_its_renewal() {
    let h = harness(true).await;
    let now = now_unix_seconds();
    h.app
        .antigravity_import_json(&login_of("alice", "access-alice", now + 600).to_string())
        .await
        .unwrap();
    let mut store = h.app.antigravity_load().unwrap();
    let id = store.accounts[0].id.clone();
    let mut pending = store.accounts[0].clone();
    pending.id = "pending".into();
    pending.first_request_pending = true;
    store.accounts.push(pending);
    let mut disabled = store.accounts[0].clone();
    disabled.id = "disabled-renewal".into();
    disabled.renewal = Some(Renewal::Never);
    store.accounts.push(disabled);
    h.app.antigravity_save(&store).unwrap();
    let payload = |bytes: Vec<u8>| serde_json::from_slice::<Value>(&bytes).unwrap();
    let mut node = payload(h.app.antigravity_remote_payload(None).await.unwrap());
    assert_eq!(node["accounts"].as_array().unwrap().len(), 2);
    assert!(node["accounts"][1]["authJson"]
        .get("refreshToken")
        .is_none());
    let row = &mut node["accounts"][0];
    assert_eq!(row["id"], id);
    assert_eq!(row["authJson"]["project"], "project-1");
    let mut renewed =
        crate::proxy_service::antigravity::renew_remote(&row["authJson"], "", &*h.fake)
            .await
            .unwrap();
    renewed["refreshToken"] = "rotated-on-node".into();
    row["authJson"] = renewed;
    // The node's renewal comes back, and goes up again with its token.
    let resynced = payload(h.app.antigravity_remote_payload(Some(&node)).await.unwrap());
    assert_eq!(
        resynced["accounts"][0]["authJson"]["refreshToken"],
        "rotated-on-node"
    );
    let mut stored = h.app.antigravity_load().unwrap();
    assert_eq!(
        pool_login::antigravity::refresh_token(&stored.accounts[0].document).as_deref(),
        Some("rotated-on-node")
    );
    // A delayed node snapshot cannot replace a new local sign-in.
    stored.accounts[0].document = login_of("alice", "new-login", now + 100);
    h.app.antigravity_save(&stored).unwrap();
    let kept = payload(h.app.antigravity_remote_payload(Some(&node)).await.unwrap());
    assert_eq!(kept["accounts"][0]["authJson"]["accessToken"], "new-login");
}

#[tokio::test]
async fn a_remote_node_reads_back_the_proxy_form_it_receives() {
    use pool_login::antigravity::proxy_form;
    let h = harness(true).await;
    let now = now_unix_seconds();
    h.app
        .antigravity_import_json(&login_of("alice", "access-alice", now + 600).to_string())
        .await
        .unwrap();
    let mut store = h.app.antigravity_load().unwrap();
    let mut kept = store.accounts[0].clone();
    kept.id = "never-renewed".into();
    kept.renewal = Some(Renewal::Never);
    store.accounts.push(kept);
    h.app.antigravity_save(&store).unwrap();
    let document = store.accounts[0].document.clone();
    let node: Value =
        serde_json::from_slice(&h.app.antigravity_remote_payload(None).await.unwrap()).unwrap();
    let auth = &node["accounts"][0]["authJson"];
    assert_eq!(
        proxy_form::access_token(auth).as_deref(),
        Some("access-alice")
    );
    assert_eq!(
        proxy_form::refresh_token(auth).as_deref(),
        Some("refresh-alice")
    );
    assert_eq!(proxy_form::project(auth), Some("project-1"));
    assert!(proxy_form::source_generation(auth).is_some_and(|g| g.len() == 64));
    // Seconds on the wire, the login's expiry in milliseconds read back.
    assert_eq!(proxy_form::expires_at(auth), Some(now + 600));
    assert_eq!(
        proxy_form::expiry_ms(auth),
        pool_login::antigravity::expiry_ms(&document)
    );
    assert_eq!(auth["expiresAt"], json!(now + 600));
    // A node that may not renew the login gets no refresh token to renew it with.
    let never = &node["accounts"][1]["authJson"];
    assert_eq!(proxy_form::refresh_token(never), None);
    assert_eq!(proxy_form::source_generation(never), None);
    assert_eq!(
        proxy_form::access_token(never).as_deref(),
        Some("access-alice")
    );
    // The node's renewal is read back as it wrote it.
    let renewed = crate::proxy_service::antigravity::renew_remote(auth, "", &*h.fake)
        .await
        .unwrap();
    let lifetime = proxy_form::lifetime(&renewed).unwrap();
    assert!(lifetime > 0);
    let at = proxy_form::expires_at(&renewed).unwrap();
    assert!((now + lifetime..=now_unix_seconds() + lifetime).contains(&at));
    assert_eq!(
        proxy_form::source_generation(&renewed),
        proxy_form::source_generation(auth)
    );
    let mut synced = node.clone();
    synced["accounts"][0]["authJson"] = renewed.clone();
    h.app
        .antigravity_remote_payload(Some(&synced))
        .await
        .unwrap();
    let stored = h.app.antigravity_load().unwrap();
    assert_eq!(
        pool_login::antigravity::access_token(&stored.accounts[0].document),
        proxy_form::access_token(&renewed)
    );
    assert_eq!(
        pool_login::antigravity::expiry(&stored.accounts[0].document),
        Some(at)
    );
}

#[tokio::test]
async fn the_proxy_names_a_login_by_its_own_google_id_else_the_stored_one() {
    let h = harness(true).await;
    for user in ["alice", "bob", "carol"] {
        h.app
            .antigravity_import_json(
                &login_of(user, &format!("access-{user}"), later()).to_string(),
            )
            .await
            .unwrap();
    }
    let mut store = h.app.antigravity_load().unwrap();
    let mut ids = std::collections::HashMap::new();
    for account in &mut store.accounts {
        let access = pool_login::antigravity::access_token(&account.document).unwrap();
        match access.as_str() {
            "access-alice" => {
                account.document["google_id"] = "google-login-alice".into();
                account.own.google_id = Some("google-stored-alice".into());
            }
            "access-bob" => account.own.google_id = Some("google-stored-bob".into()),
            _ => account.own.google_id = None,
        }
        ids.insert(access, account.id.clone());
    }
    h.app.antigravity_save(&store).unwrap();
    let expected = [
        ("access-alice", "google-login-alice".to_owned()),
        ("access-bob", "google-stored-bob".to_owned()),
        // Neither names the account: its card does.
        ("access-carol", ids["access-carol"].clone()),
    ];
    let candidates = h.app.antigravity_proxy_candidates().unwrap();
    let node: Value =
        serde_json::from_slice(&h.app.antigravity_remote_payload(None).await.unwrap()).unwrap();
    for (access, account_id) in expected {
        let id = &ids[access];
        let candidate = candidates.iter().find(|c| &c.id == id).unwrap();
        assert_eq!(candidate.account_id, account_id, "{access}");
        // A remote node's candidate is named the same.
        let row = node["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!(id))
            .unwrap();
        assert_eq!(row["accountId"], json!(account_id), "{access}");
    }
}

#[test]
fn a_card_folded_into_its_google_account_brings_its_project() {
    let card = |id: &str, project: Option<&str>| -> Stored {
        serde_json::from_value(json!({
            "id": id, "label": id, "googleId": "g-1", "document": login_of("alice", id, later()),
            "addedAt": 1, "updatedAt": 1, "project": project,
        }))
        .unwrap()
    };
    let mut store = Store {
        accounts: vec![card("old", None), card("new", Some("project-1"))],
        ..Default::default()
    };
    merge_identified(&mut store, "new");
    assert_eq!(store.accounts.len(), 1);
    assert_eq!(store.accounts[0].id, "old");
    assert_eq!(store.accounts[0].own.project.as_deref(), Some("project-1"));
}

#[tokio::test]
async fn switching_hands_the_login_and_identity_to_the_switch_effects() {
    let h = harness(false).await;
    h.live.sign_in(&login_of("alice", "access-alice", later()));
    h.app.import_current(Pool::Antigravity).await.unwrap();
    h.live.sign_in(&login_of("bob", "access-bob", later()));
    h.app.import_current(Pool::Antigravity).await.unwrap();
    let mut store = h.app.antigravity_load().unwrap();
    let alice_id = store
        .accounts
        .iter_mut()
        .find(|a| {
            pool_login::antigravity::access_token(&a.document).as_deref() == Some("access-alice")
        })
        .map(|a| {
            a.email = Some("alice@gmail.com".into());
            a.own.google_id = Some("google-sub-alice".into());
            a.id.clone()
        })
        .unwrap();
    h.app.antigravity_save(&store).unwrap();

    let seen = Arc::new(std::sync::Mutex::new(None));
    let observed = seen.clone();
    h.app
        .on_switch_effects(Arc::new(move |pool, _, credential| {
            let observed = observed.clone();
            Box::pin(async move {
                *observed.lock().unwrap() = Some((pool, credential));
                Ok(SwitchExecution::default())
            })
        }));

    h.app
        .switch_account(Pool::Antigravity, &alice_id)
        .await
        .unwrap();
    let (pool, credential) = seen.lock().unwrap().take().unwrap();
    assert_eq!(pool, Pool::Antigravity);
    let credential = credential.unwrap().unwrap();
    assert_eq!(credential.access, "access-alice");
    assert_eq!(credential.email.as_deref(), Some("alice@gmail.com"));
    assert_eq!(credential.account_id.as_deref(), Some("google-sub-alice"));

    // A login naming no account, of an account Copool knows nothing of,
    // hands over the error each agent to sync reports.
    let bob_id = store
        .accounts
        .iter()
        .find(|a| a.id != alice_id)
        .unwrap()
        .id
        .clone();
    h.app
        .switch_account(Pool::Antigravity, &bob_id)
        .await
        .unwrap();
    let (_, credential) = seen.lock().unwrap().take().unwrap();
    assert_eq!(
        credential.unwrap().unwrap_err(),
        "Missing Antigravity account identity"
    );
}

/// A provider agy is on that goes, its last card deleted or itself
/// removed, puts agy back on its login as an account's switch does: its
/// settings and Gemini's `.env` as they were.
#[tokio::test]
async fn a_provider_in_use_that_goes_puts_agy_back_on_its_login() {
    let h = harness(true).await;
    let settings = h._dir.path().join("agy/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let original = "{\n  \"modelProvider\": \"google\"\n}\n";
    fs::write(&settings, original).unwrap();
    h.app.set_antigravity_settings(settings.clone());
    let env = h._dir.path().join(".env");
    let env_original = "# mine\n";
    fs::write(&env, env_original).unwrap();
    h.app.set_antigravity_shell_rc(h._dir.path().join("zshrc"));
    let base = sub2api_server(Arc::default(), Arc::new(Mutex::new(Some("0.2.24")))).await;
    let gateway = format!("{base}/antigravity");
    h.app
        .set_antigravity_environment(Arc::new(move |names: &[&str], _now: bool| {
            names
                .iter()
                .map(|name| match *name {
                    sub2api::API_KEY => Some("relay-key".to_owned()),
                    sub2api::BASE_URL => Some(gateway.clone()),
                    _ => None,
                })
                .collect()
        }));
    let saved = h
        .app
        .save_provider(
            Pool::Antigravity,
            json!({"name": "Relay", "baseURL": base, "username": "admin@example.com", "password": "secret"}),
        )
        .await
        .unwrap();
    let id = saved["id"].as_str().unwrap().to_owned();
    let on_provider = || async {
        h.app
            .refresh_provider(Pool::Antigravity, &id, true)
            .await
            .unwrap();
        let card = cards(&h.app)
            .await
            .into_iter()
            .find(|c| crate::provider_accounts::is_card(Pool::Antigravity, &c.id))
            .unwrap();
        h.app
            .switch_account(Pool::Antigravity, &card.id)
            .await
            .unwrap();
        assert_ne!(fs::read_to_string(&settings).unwrap(), original);
        assert_eq!(
            h.app.ops(Pool::Antigravity).provider_in_use(),
            Some(id.clone())
        );
        card.id
    };
    let left = || {
        assert_eq!(fs::read_to_string(&settings).unwrap(), original);
        assert_eq!(fs::read_to_string(&env).unwrap(), env_original);
        assert_eq!(h.app.ops(Pool::Antigravity).provider_in_use(), None);
        let store = h.app.antigravity_load().unwrap();
        assert!(store.settings_record.is_none() && store.settings_provider.is_none());
    };
    // Its last card goes.
    let card = on_provider().await;
    h.app
        .delete_account(Pool::Antigravity, &card)
        .await
        .unwrap();
    left();
    // So does the provider itself.
    on_provider().await;
    h.app.remove_provider(Pool::Antigravity, &id).await.unwrap();
    left();
}

#[tokio::test]
async fn antigravity_local_proxy_config_activates_and_restores_settings_and_env() {
    let h = harness(true).await;
    let settings = h._dir.path().join("agy/settings.json");
    let env = h._dir.path().join(".env");
    let original = "{\n  \"theme\": \"dark\"\n}\n";
    let env_original = concat!(
        "AGY_LLM_GATEWAY_PROXY_URL=http://127.0.0.1:8787\n",
        "CLOUD_CODE_URL=http://127.0.0.1:8787/antigravity\n",
        "AICODE_ENDPOINT_URL=\"${CLOUD_CODE_URL}/https://aicode.googleapis.com\"\n",
        "USER_INFO_OVERRIDE_URL=\"${CLOUD_CODE_URL}/https://www.googleapis.com/oauth2/v2/userinfo\"\n",
    );
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, original).unwrap();
    fs::write(&env, env_original).unwrap();
    h.app.set_antigravity_settings(settings.clone());
    h.app.set_antigravity_shell_rc(h._dir.path().join("zshrc"));
    // Simulate a shell that loads `~/.gemini/.env` top-to-bottom.
    let env_for_shell = env.clone();
    h.app
        .set_antigravity_environment(Arc::new(move |names: &[&str], now: bool| {
            let mut vars = std::collections::BTreeMap::new();
            if now {
                if let Ok(text) = fs::read_to_string(&env_for_shell) {
                    for line in text.lines() {
                        let line = line.trim();
                        if line.starts_with('#') {
                            continue;
                        }
                        if let Some((k, v)) = line.split_once('=') {
                            let v = v.trim().trim_matches('\'');
                            vars.insert(k.trim().to_owned(), v.to_owned());
                        }
                    }
                }
            }
            names.iter().map(|n| vars.get(*n).cloned()).collect()
        }));

    assert!(!h.app.antigravity_local_proxy_active());
    h.app
        .antigravity_activate_local_proxy("http://127.0.0.1:8789/antigravity", "cpk_test_agy")
        .await
        .unwrap();
    assert!(h.app.antigravity_local_proxy_active());
    // Must stay off modelProvider=gemini so agy uses Cloud Code mode (loopback bypass).
    let applied: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert!(applied.get("modelProvider").is_none());
    assert_eq!(applied["theme"], "dark");
    let env_text = fs::read_to_string(&env).unwrap();
    assert!(env_text.contains("AGY_LLM_GATEWAY_PROXY_URL=http://127.0.0.1:8787"));
    assert!(env_text.contains("CLOUD_CODE_URL='http://127.0.0.1:8789/antigravity/k/cpk_test_agy'"));
    assert!(!env_text.contains("GEMINI_API_KEY="));
    assert!(!env_text.contains("GOOGLE_GEMINI_BASE_URL="));

    h.app.antigravity_deactivate_local_proxy().await.unwrap();
    assert!(!h.app.antigravity_local_proxy_active());
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    assert_eq!(fs::read_to_string(&env).unwrap(), env_original);

    // Activating from Gemini API mode (e.g. after Sub2api) removes modelProvider=gemini.
    fs::write(
        &settings,
        "{\n  \"theme\": \"dark\",\n  \"modelProvider\": \"gemini\"\n}\n",
    )
    .unwrap();
    h.app
        .antigravity_activate_local_proxy("http://127.0.0.1:8789/antigravity", "cpk_test_agy")
        .await
        .unwrap();
    assert!(h.app.antigravity_local_proxy_active());
    let applied: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert!(applied.get("modelProvider").is_none());
    h.app.antigravity_deactivate_local_proxy().await.unwrap();
    assert!(!h.app.antigravity_local_proxy_active());
}

#[tokio::test]
async fn antigravity_cloud_code_proxy_streams_fails_over_and_wraps_sub2api() {
    use axum::{
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    let h = harness(true).await;
    let app = h.app.into_shared();
    let now = now_unix_seconds();

    // Seed two official subscription accounts (alice and bob) and one Sub2api provider.
    app.antigravity_import_json(&login_of("alice", "access-alice", now + 3600).to_string())
        .await
        .unwrap();
    app.antigravity_import_json(&login_of("bob", "access-bob", now + 3600).to_string())
        .await
        .unwrap();

    let seen_calls = Arc::new(std::sync::Mutex::new(Vec::<(String, String, String)>::new()));
    let calls_cloud = Arc::clone(&seen_calls);
    let calls_sub2api = Arc::clone(&seen_calls);

    // Mock upstream: serves both Cloud Code (/:rpc) and Sub2api (/antigravity/v1beta/*).
    let router = Router::new()
        .route(
            "/:rpc",
            post({
                let calls = Arc::clone(&calls_cloud);
                move |axum::extract::Path(rpc): axum::extract::Path<String>,
                      headers: HeaderMap,
                      Json(body): Json<Value>| {
                    let calls = Arc::clone(&calls);
                    async move {
                        let auth = headers["authorization"].to_str().unwrap().to_owned();
                        if rpc == "v1internal:loadCodeAssist" {
                            calls.lock().unwrap().push((
                                "loadCodeAssist".into(),
                                auth,
                                body.to_string(),
                            ));
                            return Json(json!({
                                "cloudaicompanionProject": "proj-upstream",
                                "currentTier": {"id": "standard-tier"}
                            }))
                            .into_response();
                        }
                        if rpc == "v1internal:streamGenerateContent" {
                            let project = body["project"].as_str().unwrap_or("").to_owned();
                            calls.lock().unwrap().push((
                                "streamGenerateContent".into(),
                                auth.clone(),
                                project,
                            ));
                            // First account (alice) hits 429 quota exceeded -> trigger failover.
                            if auth == "Bearer access-alice" {
                                return (
                                    StatusCode::TOO_MANY_REQUESTS,
                                    Json(json!({"error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "quota"}})),
                                )
                                    .into_response();
                            }
                            // Second account (bob) succeeds with Cloud Code SSE envelope.
                            let sse = format!(
                                "data: {}\n\n",
                                json!({"response": {"candidates": [{"content": {"parts": [{"text": "from-bob"}]}, "finishReason": "STOP"}]}})
                            );
                            return (
                                StatusCode::OK,
                                [("content-type", "text/event-stream")],
                                sse,
                            )
                                .into_response();
                        }
                        StatusCode::NOT_FOUND.into_response()
                    }
                }
            }),
        )
        .route(
            "/antigravity/v1beta/models/:operation",
            post({
                let calls = Arc::clone(&calls_sub2api);
                move |axum::extract::Path(operation): axum::extract::Path<String>,
                      headers: HeaderMap,
                      Json(body): Json<Value>| {
                    let calls = Arc::clone(&calls);
                    async move {
                        assert_eq!(operation, "gemini-4-neon-medium:streamGenerateContent");
                        assert_eq!(headers["x-goog-api-key"], "sub2api-upstream-key");
                        assert!(headers.get("authorization").is_none());
                        calls.lock().unwrap().push((
                            "sub2api-stream".into(),
                            "x-goog-api-key".into(),
                            body["contents"][0]["parts"][0]["text"]
                                .as_str()
                                .unwrap_or("")
                                .to_owned(),
                        ));
                        let sse = format!(
                            "data: {}\n\n",
                            json!({"candidates": [{"content": {"parts": [{"text": "from-sub2api"}]}, "finishReason": "STOP"}]})
                        );
                        (
                            StatusCode::OK,
                            [("content-type", "text/event-stream")],
                            sse,
                        )
                            .into_response()
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    // Give alice higher remaining quota and mark her current so she is tried first.
    let mut store = app.antigravity_load().unwrap();
    let mut alice_id = None;
    for account in &mut store.accounts {
        account.first_request_pending = false;
        let is_alice = pool_login::antigravity::access_token(&account.document).as_deref()
            == Some("access-alice");
        if is_alice {
            alice_id = Some(account.id.clone());
        }
        account.own.project = Some(if is_alice { "proj-alice" } else { "proj-bob" }.into());
        account.usage = Some(
            serde_json::from_value(json!({
                "fetchedAt": now,
                "fiveHourWindow": {
                    "usedPercent": if is_alice { 10.0 } else { 50.0 },
                    "windowSeconds": 18000,
                    "resetAt": now + 3600
                }
            }))
            .unwrap(),
        );
    }
    store.current_account_id = alice_id;
    app.antigravity_save(&store).unwrap();
    app.set_antigravity_environment(Arc::new(|names, _| {
        names
            .iter()
            .map(|name| (*name == "RELAY_KEY").then(|| "sub2api-upstream-key".to_owned()))
            .collect()
    }));

    let mut storage = app.proxy_storage(Pool::Antigravity);
    storage.upstream_base_url = Some(base.clone());
    let status = crate::proxy_service::start_api_proxy_with_runtime(
        &storage,
        &app.state.antigravity_api_proxy,
        Some(0),
        "127.0.0.1",
    )
    .await
    .unwrap();
    let proxy_base = status.base_url.unwrap();
    let api_key = status.api_key.unwrap();
    let client = reqwest::Client::new();

    // 1. Wrong path key is rejected with 401.
    let unauth = client
        .post(format!(
            "{proxy_base}/k/wrong-key/v1internal:loadCodeAssist"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    // 2. Control RPC (loadCodeAssist) forwards with official candidate's token.
    let lca = client
        .post(format!(
            "{proxy_base}/k/{api_key}/v1internal:loadCodeAssist"
        ))
        .header("authorization", "Bearer caller-oauth-should-not-leak")
        .json(&json!({"metadata": {"ideType": "ANTIGRAVITY"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(lca.status(), 200);
    assert_eq!(
        lca.json::<Value>().await.unwrap()["cloudaicompanionProject"],
        "proj-upstream"
    );

    // 3. streamGenerateContent: alice returns 429, proxy fails over to bob and rewrites project.
    let resp = client
        .post(format!(
            "{proxy_base}/k/{api_key}/v1internal:streamGenerateContent?alt=sse"
        ))
        .header("authorization", "Bearer caller-oauth-should-not-leak")
        .json(&json!({
            "project": "stale-caller-project",
            "model": "gemini-4-neon-medium",
            "request": {"contents": [{"role": "user", "parts": [{"text": "hello"}]}]}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("from-bob"), "unexpected body: {body}");

    // Verify alice got proj-alice, bob got proj-bob, and caller's token never leaked.
    {
        let log = seen_calls.lock().unwrap();
        assert!(log.iter().any(|(m, a, p)| m == "streamGenerateContent"
            && a == "Bearer access-alice"
            && p == "proj-alice"));
        assert!(log.iter().any(|(m, a, p)| m == "streamGenerateContent"
            && a == "Bearer access-bob"
            && p == "proj-bob"));
        assert!(log
            .iter()
            .all(|(_, a, _)| !a.contains("caller-oauth-should-not-leak")));
    }

    // 4. Replace official accounts with a Sub2api provider: verify synthetic control RPCs
    //    and Sub2api v1beta -> v1internal SSE wrapping.
    let mut store = app.antigravity_load().unwrap();
    store.accounts.clear();
    store.providers.push(
        serde_json::from_value(json!({
            "id": "relay",
            "name": "relay",
            "baseURL": base,
            "apiKeyVariable": "RELAY_KEY",
            "importedAccountIDs": [7],
            "cachedAccounts": [{
                "id": 7,
                "name": "sub2api-acc",
                "accountType": "oauth",
                "status": "active"
            }]
        }))
        .unwrap(),
    );
    app.antigravity_save(&store).unwrap();

    let synth_lca = client
        .post(format!(
            "{proxy_base}/k/{api_key}/v1internal:loadCodeAssist"
        ))
        .json(&json!({"metadata": {"ideType": "ANTIGRAVITY"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(synth_lca.status(), 200);
    assert_eq!(
        synth_lca.json::<Value>().await.unwrap()["cloudaicompanionProject"],
        "copool-proxy"
    );

    let sub_resp = client
        .post(format!(
            "{proxy_base}/k/{api_key}/v1internal:streamGenerateContent?alt=sse"
        ))
        .json(&json!({
            "project": "copool-proxy",
            "model": "gemini-4-neon-medium",
            "request": {"contents": [{"role": "user", "parts": [{"text": "via-sub2api"}]}]}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(sub_resp.status(), 200);
    let sub_body = sub_resp.text().await.unwrap();
    // Sub2api returned raw Gemini candidate; Copool must wrap it in {"response": ...}.
    let data_line = sub_body
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("SSE data line");
    let parsed: Value = serde_json::from_str(data_line).unwrap();
    assert_eq!(
        parsed["response"]["candidates"][0]["content"]["parts"][0]["text"],
        "from-sub2api"
    );

    app.stop_proxy(Pool::Antigravity).await.unwrap();
}
