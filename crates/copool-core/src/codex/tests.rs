use super::workspaces::Metadata;
use super::*;
use crate::{codex::api::AccountNetwork, pool::Response};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::sync::Mutex;

/// A token, its claims readable: `token` names it to the tests.
fn token(name: &str, expires: Option<i64>) -> String {
    let mut claims = json!({"token": name});
    if let Some(expires) = expires {
        claims["exp"] = expires.into();
    }
    format!(
        "e30.{}.test",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    )
}
fn name_of(token: &str) -> Option<String> {
    let claims = codex::decode_jwt_payload(token).ok()?;
    claims["token"].as_str().map(str::to_owned)
}
fn timestamp(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .unwrap()
        .to_rfc3339()
}

/// ChatGPT, answering by the access token: those named "expired..." are
/// refused, and a renewal of `user`'s login hands out "fresh-<user>".
#[derive(Default)]
struct Fake {
    renewals: Mutex<usize>,
    /// What Codex writes to `auth.json` while a renewal is asked.
    meanwhile: Mutex<Option<(std::path::PathBuf, Value)>>,
    /// When set, `usage` notifies the first and awaits the second before answering.
    usage_gate: Mutex<
        Option<(
            std::sync::Arc<tokio::sync::Notify>,
            std::sync::Arc<tokio::sync::Notify>,
        )>,
    >,
}
impl AccountNetwork for Fake {
    fn usage<'a>(&'a self, auth: &'a Value, _: &'a str) -> Response<'a, UsageSnapshot> {
        Box::pin(async move {
            let gate = self.usage_gate.lock().unwrap().clone();
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            let access = codex::extract_auth(auth)?.access_token;
            if name_of(&access).is_some_and(|n| n.starts_with("expired")) {
                return Err("token_expired".into());
            }
            Ok(
                serde_json::from_value(json!({"fetchedAt": now_unix_seconds(),
                    "fiveHour": {"usedPercent": 10, "windowSeconds": 18000},
                    "oneWeek": {"usedPercent": 20, "windowSeconds": 604800}}))
                .unwrap(),
            )
        })
    }
    fn refresh<'a>(&'a self, auth: &'a Value, _: &'a str) -> Response<'a, Value> {
        *self.renewals.lock().unwrap() += 1;
        if let Some((path, document)) = self.meanwhile.lock().unwrap().take() {
            write_json(&path, &document).unwrap();
        }
        Box::pin(async move {
            let user = codex::extract_auth(auth)?.principal_id.unwrap_or_default();
            let mut renewed = auth.clone();
            let now = now_unix_seconds();
            renewed["tokens"]["access_token"] =
                token(&format!("fresh-{user}"), Some(now + 3600)).into();
            renewed["last_refresh"] = timestamp(now).into();
            Ok(renewed)
        })
    }
    fn workspaces<'a>(&'a self, _: &'a str, _: &'a str) -> Response<'a, Vec<Metadata>> {
        Box::pin(async { Ok(vec![]) })
    }
}

/// The Codex pool as the store's suite drives it.
/// Secrets in memory.
#[derive(Default)]
struct Secrets(Mutex<std::collections::HashMap<String, String>>);
impl crate::credentials::SecretStore for Secrets {
    fn get(&self, id: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(id).cloned())
    }
    fn set(&self, id: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(id.into(), value.into());
        Ok(())
    }
    fn remove(&self, id: &str) -> Result<()> {
        self.0.lock().unwrap().remove(id);
        Ok(())
    }
}
struct Fixture {
    app: Application,
    fake: std::sync::Arc<Fake>,
    _dir: tempfile::TempDir,
}
impl crate::login_store::suite::Fixture for Fixture {
    const POOL: Pool = Pool::Codex;
    const LIVE_UNREADABLE: &'static str = <CodexLogins as LoginPool>::LIVE_UNREADABLE;
    async fn open(request_new_accounts: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Never the user's Keychain.
        let mut app = Application::open_with_secrets(
            Paths {
                data_dir: dir.path().join("data"),
                codex_auth: dir.path().join("codex/auth.json"),
            },
            std::sync::Arc::new(Secrets::default()),
        )
        .unwrap();
        let fake = std::sync::Arc::new(Fake::default());
        app.network = fake.clone();
        let preferences = crate::Preferences {
            request_new_accounts,
            ..app.preferences().unwrap()
        };
        app.save_preferences(preferences).await.unwrap();
        Self {
            app,
            fake,
            _dir: dir,
        }
    }
    fn app(&self) -> &Application {
        &self.app
    }
    /// `user`'s login to their workspace, refreshed an hour before its
    /// token expires.
    fn login(user: &str, access: &str, expires: i64) -> Value {
        let id = format!(
            "e30.{}.test",
            URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(
                    &json!({"sub": user, "email": format!("{user}@example.test"),
                        "https://api.openai.com/auth": {"chatgpt_account_id": format!("ws-{user}"),
                            "chatgpt_plan_type": "plus"}})
                )
                .unwrap()
            )
        );
        json!({"auth_mode": "chatgpt", "last_refresh": timestamp(expires - 3600),
                "tokens": {"access_token": token(access, Some(expires)),
                    "refresh_token": format!("refresh-{user}"), "id_token": id,
                    "account_id": format!("ws-{user}")}})
    }
    fn with_refresh(login: &Value, refresh: &str) -> Value {
        let mut login = login.clone();
        login["tokens"]["refresh_token"] = refresh.into();
        login
    }
    fn without_expiry(login: &Value) -> Value {
        let mut login = login.clone();
        let access = login["tokens"]["access_token"].as_str().unwrap().to_owned();
        login["tokens"]["access_token"] = token(&name_of(&access).unwrap(), None).into();
        login
    }
    fn no_login() -> Value {
        json!({"tokens": {"access_token": "", "account_id": "ws-x"}})
    }
    fn access(document: &Value) -> Option<String> {
        name_of(&CodexLogins::access_token(document)?)
    }
    fn renewed(user: &str) -> String {
        format!("fresh-{user}")
    }
    fn sign_in(&self, login: &Value) {
        write_json(&self.app.paths.codex_auth, login).unwrap();
    }
    fn live(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.app.paths.codex_auth).unwrap()).unwrap()
    }
    fn corrupt_live(&self) {
        fs::write(&self.app.paths.codex_auth, b"not a login").unwrap();
    }
    fn delay_live_reads(&self, ms: u64) {
        self.app
            .codex_live_read_delay_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }
    fn meanwhile(&self, login: Value) {
        *self.fake.meanwhile.lock().unwrap() = Some((self.app.paths.codex_auth.clone(), login));
    }
    fn renewals(&self) -> usize {
        *self.fake.renewals.lock().unwrap()
    }
    fn id_of(&self, user: &str) -> String {
        let email = format!("{user}@example.test");
        self.app
            .codex_load()
            .unwrap()
            .accounts
            .into_iter()
            .find(|a| a.email.as_deref() == Some(email.as_str()))
            .unwrap()
            .id
    }
    fn stored(&self, id: &str) -> Value {
        self.app
            .codex_load()
            .unwrap()
            .accounts
            .into_iter()
            .find(|a| a.id == id)
            .unwrap()
            .document
    }
    fn current(&self) -> Option<String> {
        self.app.codex_load().unwrap().current_account_id
    }
}
crate::login_store::login_store_suite!(super::Fixture);

/// An account file's document (`{"accounts": [...]}`, as an earlier
/// version or a remote node keeps it) imports each account's login,
/// `authJson`, and nothing else of it.
#[tokio::test]
async fn an_account_files_logins_are_imported_without_the_rest() {
    use crate::login_store::suite::Fixture as _;
    let pool = Fixture::open(false).await;
    let expires = now_unix_seconds() + 3600;
    let document = json!({"version": 1, "currentAccountId": "b", "accounts": [
            {"id": "a", "label": "Kept label", "proxyURL": "socks5://127.0.0.1:1080",
                "authJson": Fixture::login("alice", "access-alice", expires)},
            {"id": "b", "authJson": Fixture::login("bob", "access-bob", expires)}]});
    let app = pool.app();
    assert_eq!(
        app.codex_import_json(&document.to_string()).await.unwrap(),
        2
    );
    let store = app.codex_load().unwrap();
    let mut emails: Vec<_> = store
        .accounts
        .iter()
        .filter_map(|a| a.email.clone())
        .collect();
    emails.sort();
    assert_eq!(emails, ["alice@example.test", "bob@example.test"]);
    let alice = store
        .accounts
        .iter()
        .find(|a| a.email.as_deref() == Some("alice@example.test"))
        .unwrap();
    assert_ne!(alice.id, "a");
    assert_ne!(alice.label, "Kept label");
    assert_eq!(alice.proxy_url, "");
    assert_eq!(store.current_account_id, None);
    // An entry without a usable login fails the whole document.
    let broken = json!({"accounts": [{"authJson": Fixture::no_login()}]});
    assert!(app.codex_import_json(&broken.to_string()).await.is_err());
    assert_eq!(app.codex_load().unwrap().accounts.len(), 2);
}

/// The accounts `accounts.json` kept move to the pool's file once, as
/// they were: their workspace, standing, renewal choice and wait, the
/// account current, the providers and the workspace directory.
/// `accounts.json` stays as it was.
#[test]
fn the_accounts_json_store_moves_to_the_pools_file_once() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        data_dir: dir.path().join("data"),
        codex_auth: dir.path().join("codex/auth.json"),
    };
    let login = |user: &str| {
        <Fixture as crate::login_store::suite::Fixture>::login(
            user,
            "access",
            now_unix_seconds() + 3600,
        )
    };
    let old = json!({"version": 1, "currentAccountId": "b", "accounts": [
            {"id": "a", "label": "A", "accountId": "old-ws", "authJson": login("alice"),
                "addedAt": 1, "updatedAt": 2, "renewal": "never", "firstRequestPending": true,
                "teamName": "Team A", "proxyURL": "socks5://127.0.0.1:1080"},
            {"id": "b", "label": "B", "accountId": "ws-bob", "authJson": login("bob"),
                "addedAt": 1, "updatedAt": 2, "workspaceStatus": "deactivated",
                "displayStatus": "deactivated"},
            {"id": "c", "label": "C", "accountId": "ws-carol", "authJson": login("carol"),
                "addedAt": 1, "updatedAt": 2, "workspaceStatus": "deactivated",
                "displayStatus": "deleted"}],
            "providers": [{"id": "p", "name": "my"}],
            "workspaceDirectory": [{"workspaceId": "ws-x", "visibility": "deleted"}],
            "currentSelection": {"cardId": "b", "selectedAt": 1, "sourceDeviceId": "macos-local"}});
    fs::create_dir_all(&paths.data_dir).unwrap();
    write_json(&paths.store(), &old).unwrap();
    let before = fs::read(paths.store()).unwrap();
    migrate(&paths).unwrap();
    let store = load(&paths).unwrap();
    let a = &store.accounts[0];
    // The login names its workspace; the rest is as kept.
    assert_eq!(a.own.workspace_id, "ws-alice");
    assert_eq!(a.own.team_name.as_deref(), Some("Team A"));
    assert_eq!(a.email.as_deref(), Some("alice@example.test"));
    assert_eq!(a.renewal, Some(Renewal::Never));
    assert!(a.first_request_pending);
    assert_eq!(a.proxy_url, "socks5://127.0.0.1:1080");
    assert_eq!(a.standing, None);
    assert_eq!(store.accounts[1].standing, Some(Standing::Deactivated));
    assert_eq!(store.accounts[2].standing, Some(Standing::Deleted));
    assert_eq!(store.current_account_id.as_deref(), Some("b"));
    assert_eq!(store.providers[0].name, "my");
    assert_eq!(store.workspace_directory[0]["workspaceId"], "ws-x");
    assert_eq!(fs::read(paths.store()).unwrap(), before);
    // Once: a later run keeps what the pool's file holds.
    write_json(&paths.store(), &json!({"accounts": []})).unwrap();
    migrate(&paths).unwrap();
    assert_eq!(load(&paths).unwrap().accounts.len(), 3);
}

/// A deactivated workspace's account is listed so, cannot be switched
/// to nor used by the proxy, and once deleted stays hidden, its
/// workspace remembered as gone.
#[tokio::test]
async fn a_deactivated_workspace_stays_listed_until_deleted_then_hidden() {
    use crate::login_store::suite::Fixture as _;
    let f = Fixture::open(true).await;
    let login = Fixture::login("alice", "access-alice", now_unix_seconds() + 3600);
    f.app
        .import_json(Pool::Codex, &login.to_string())
        .await
        .unwrap();
    let id = f.id_of("alice");
    f.app
        .codex_logins()
        .change(|store| {
            let account = &mut store.accounts[0];
            Logins::<CodexLogins>::record_usage(account, &Err("workspace_deactivated".into()), 1);
            Ok(())
        })
        .await
        .unwrap();
    let card = &f.app.accounts(Pool::Codex).await.unwrap()[0];
    assert_eq!(
        (card.display_status.as_str(), card.available),
        ("deactivated", false)
    );
    assert!(f.app.switch_account(Pool::Codex, &id).await.is_err());
    assert!(proxy::proxy_candidates(&f.app.paths).unwrap().is_empty());
    f.app.delete_account(Pool::Codex, &id).await.unwrap();
    let store = f.app.codex_load().unwrap();
    assert_eq!(store.accounts[0].standing, Some(Standing::Deleted));
    assert_eq!(store.workspace_directory[0]["workspaceId"], "ws-alice");
    assert_eq!(store.workspace_directory[0]["visibility"], "deleted");
    // Deleted once more, it is gone.
    f.app.delete_account(Pool::Codex, &id).await.unwrap();
    assert!(f.app.codex_load().unwrap().accounts.is_empty());
}

#[tokio::test]
async fn switches_run_their_effects_in_the_order_they_were_made() {
    use crate::login_store::suite::Fixture as _;
    use std::sync::Arc;
    let fixture = Fixture::open(false).await;
    let expires = now_unix_seconds() + 3600;
    fixture
        .app
        .import_json(
            Pool::Codex,
            &json!([
                Fixture::login("alice", "access-alice", expires),
                Fixture::login("bob", "access-bob", expires)
            ])
            .to_string(),
        )
        .await
        .unwrap();
    let alice = fixture.id_of("alice");
    let bob = fixture.id_of("bob");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let synced = Arc::new(Mutex::new(String::new()));
    let (entered_effect, release_effect, synced_effect) =
        (entered.clone(), release.clone(), synced.clone());
    fixture
        .app
        .on_switch_effects(Arc::new(move |_, _, credential| {
            let (entered, release, synced) = (
                entered_effect.clone(),
                release_effect.clone(),
                synced_effect.clone(),
            );
            Box::pin(async move {
                let name = name_of(&credential.unwrap().unwrap().access).unwrap();
                if name == "access-alice" {
                    entered.notify_one();
                    release.notified().await;
                }
                *synced.lock().unwrap() = name;
                Ok(crate::SwitchExecution::default())
            })
        }));
    let (first, second) = tokio::join!(fixture.app.switch_account(Pool::Codex, &alice), async {
        entered.notified().await;
        // Alice's effects end well after Bob's switch would have run its own.
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            release.notify_one();
        };
        tokio::join!(fixture.app.switch_account(Pool::Codex, &bob), release).0
    });
    first.unwrap();
    second.unwrap();
    assert_eq!(
        Fixture::access(&fixture.live()).as_deref(),
        Some("access-bob")
    );
    assert_eq!(*synced.lock().unwrap(), "access-bob");
}

#[tokio::test]
async fn a_keyring_login_is_followed_imported_and_switched() {
    use crate::login_store::suite::Fixture as _;
    let fixture = Fixture::open(false).await;
    let home = fixture.app.paths.codex_auth.parent().unwrap().to_path_buf();
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        "cli_auth_credentials_store = \"keyring\"\n[features]\nsecret_auth_storage = false\n",
    )
    .unwrap();
    let keyring = |login: &Value| live::system::set(&home, Some(Ok(login.to_string())));
    let keyring_login =
        || -> Value { serde_json::from_str(&live::system::get(&home).unwrap().unwrap()).unwrap() };
    let expires = now_unix_seconds() + 3600;
    // A stale auth.json is not Codex's login.
    fixture.sign_in(&Fixture::login("bob", "access-bob", expires));
    let mut alice = Fixture::login("alice", "access-alice", expires);
    alice["OPENAI_API_KEY"] = "sk-kept".into();
    keyring(&alice);
    fixture.app.import_current(Pool::Codex).await.unwrap();
    let cards = fixture.app.accounts(Pool::Codex).await.unwrap();
    assert_eq!(cards.len(), 1);
    assert!(cards[0].is_current);
    fixture
        .app
        .import_json(
            Pool::Codex,
            &Fixture::login("bob", "access-bob", expires).to_string(),
        )
        .await
        .unwrap();
    let bob = fixture.id_of("bob");
    fixture.app.switch_account(Pool::Codex, &bob).await.unwrap();
    let written = keyring_login();
    assert_eq!(Fixture::access(&written).as_deref(), Some("access-bob"));
    // The API key beside Codex's login stays; the file the keyring replaces goes.
    assert_eq!(written["OPENAI_API_KEY"], "sk-kept");
    assert!(!fixture.app.paths.codex_auth.exists());
    let current: Vec<_> = fixture
        .app
        .accounts(Pool::Codex)
        .await
        .unwrap()
        .into_iter()
        .filter(|card| card.is_current)
        .map(|card| card.id)
        .collect();
    assert_eq!(current, [bob]);
    live::system::set(&home, None);
}

#[tokio::test]
async fn a_renewal_is_kept_though_its_refresh_is_cancelled() {
    use crate::login_store::suite::Fixture as _;
    struct RotationThenSlowUsage {
        usage_started: tokio::sync::Notify,
    }
    impl AccountNetwork for RotationThenSlowUsage {
        fn usage<'a>(&'a self, _: &'a Value, _: &'a str) -> Response<'a, UsageSnapshot> {
            Box::pin(async move {
                self.usage_started.notify_one();
                std::future::pending().await
            })
        }
        fn refresh<'a>(&'a self, auth: &'a Value, _: &'a str) -> Response<'a, Value> {
            Box::pin(async move {
                let mut next = auth.clone();
                next["tokens"]["access_token"] =
                    token("fresh-alice", Some(now_unix_seconds() + 3600)).into();
                next["tokens"]["refresh_token"] = "rotated-refresh-alice".into();
                next["last_refresh"] = timestamp(now_unix_seconds()).into();
                Ok(next)
            })
        }
        fn workspaces<'a>(&'a self, _: &'a str, _: &'a str) -> Response<'a, Vec<Metadata>> {
            Box::pin(async { Ok(vec![]) })
        }
    }
    let mut fixture = Fixture::open(false).await;
    fixture
        .app
        .import_json(
            Pool::Codex,
            &Fixture::login("alice", "expired-alice", now_unix_seconds() - 1).to_string(),
        )
        .await
        .unwrap();
    let id = fixture.id_of("alice");
    fixture
        .app
        .release_new_accounts(Pool::Codex, Some(&id))
        .await
        .unwrap();
    let network = std::sync::Arc::new(RotationThenSlowUsage {
        usage_started: tokio::sync::Notify::new(),
    });
    fixture.app.network = network.clone();
    // Cancel only once renewal has reached the pending usage request, as
    // a greeting's deadline would. Scheduler speed must not choose the stage.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            result = fixture.app.say_hi(Pool::Codex, &id) => {
                panic!("greeting completed before cancellation: {result:?}");
            }
            _ = network.usage_started.notified() => {}
        }
    })
    .await
    .expect("renewal did not reach the usage request");
    assert_eq!(
        fixture.stored(&id)["tokens"]["refresh_token"],
        "rotated-refresh-alice"
    );
}

#[tokio::test]
async fn a_deleted_account_is_never_refreshed_in_the_background() {
    use crate::login_store::suite::Fixture as _;
    let fixture = Fixture::open(false).await;
    fixture
        .app
        .import_json(
            Pool::Codex,
            &Fixture::login("alice", "expired-alice", now_unix_seconds() - 1).to_string(),
        )
        .await
        .unwrap();
    let id = fixture.id_of("alice");
    fixture
        .app
        .release_new_accounts(Pool::Codex, Some(&id))
        .await
        .unwrap();
    fixture
        .app
        .codex_logins()
        .change(|store| {
            store.accounts[0].standing = Some(Standing::Deactivated);
            store.accounts[0].updated_at = 0;
            Ok(())
        })
        .await
        .unwrap();
    fixture.app.delete_account(Pool::Codex, &id).await.unwrap();
    assert_eq!(
        fixture.app.codex_load().unwrap().accounts[0].standing,
        Some(Standing::Deleted)
    );
    fixture.app.refresh_recurring(Pool::Codex, 0).await.unwrap();
    assert_eq!(fixture.renewals(), 0);
}

#[tokio::test]
async fn a_renewal_cancelled_waiting_for_the_store_is_saved_next() {
    use crate::login_store::suite::Fixture as _;
    use std::sync::Arc;
    struct Network {
        started: Arc<tokio::sync::Notify>,
        answer: Arc<tokio::sync::Notify>,
        rotated: Arc<tokio::sync::Notify>,
    }
    impl AccountNetwork for Network {
        fn usage<'a>(&'a self, _: &'a Value, _: &'a str) -> Response<'a, UsageSnapshot> {
            Box::pin(std::future::pending())
        }
        fn refresh<'a>(&'a self, auth: &'a Value, _: &'a str) -> Response<'a, Value> {
            Box::pin(async move {
                self.started.notify_one();
                self.answer.notified().await;
                let mut next = auth.clone();
                next["tokens"]["access_token"] =
                    token("fresh-alice", Some(now_unix_seconds() + 3600)).into();
                next["tokens"]["refresh_token"] = "rotated-refresh-alice".into();
                next["last_refresh"] = timestamp(now_unix_seconds()).into();
                self.rotated.notify_one();
                Ok(next)
            })
        }
        fn workspaces<'a>(&'a self, _: &'a str, _: &'a str) -> Response<'a, Vec<Metadata>> {
            Box::pin(async { Ok(vec![]) })
        }
    }
    let mut fixture = Fixture::open(false).await;
    fixture
        .app
        .import_json(
            Pool::Codex,
            &Fixture::login("alice", "expired-alice", now_unix_seconds() - 1).to_string(),
        )
        .await
        .unwrap();
    let id = fixture.id_of("alice");
    fixture
        .app
        .release_new_accounts(Pool::Codex, Some(&id))
        .await
        .unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let answer = Arc::new(tokio::sync::Notify::new());
    let rotated = Arc::new(tokio::sync::Notify::new());
    fixture.app.network = Arc::new(Network {
        started: started.clone(),
        answer: answer.clone(),
        rotated: rotated.clone(),
    });
    let cancelled = Arc::new(tokio::sync::Notify::new());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            async {
                tokio::select! {
                    result = fixture.app.say_hi(Pool::Codex, &id) => {
                        panic!("greeting completed before cancellation: {result:?}");
                    }
                    // The refresh returns in the same poll that signals rotation,
                    // then waits for the store lock before we cancel it.
                    _ = rotated.notified() => {}
                }
                cancelled.notify_one();
            },
            async {
                started.notified().await;
                let _store = fixture.app.codex.store.lock().await;
                answer.notify_one();
                cancelled.notified().await;
            }
        );
    })
    .await
    .expect("renewal did not reach cancellation while waiting for the store");
    assert_eq!(
        fixture.stored(&id)["tokens"]["refresh_token"],
        "rotated-refresh-alice"
    );
    // The next save, whatever it changes, writes it to the file.
    fixture.app.codex_logins().change(|_| Ok(())).await.unwrap();
    let file: Value = serde_json::from_slice(
        &std::fs::read(fixture.app.paths.data_dir.join("codex-accounts.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        file["accounts"][0]["document"]["tokens"]["refresh_token"],
        "rotated-refresh-alice"
    );
}

#[tokio::test]
async fn refreshing_the_whole_pool_leaves_out_a_deleted_account() {
    use crate::login_store::suite::Fixture as _;
    let fixture = Fixture::open(false).await;
    fixture
        .app
        .import_json(
            Pool::Codex,
            &Fixture::login("alice", "expired-alice", now_unix_seconds() - 1).to_string(),
        )
        .await
        .unwrap();
    let id = fixture.id_of("alice");
    fixture
        .app
        .release_new_accounts(Pool::Codex, Some(&id))
        .await
        .unwrap();
    fixture
        .app
        .codex_logins()
        .change(|store| {
            store.accounts[0].standing = Some(Standing::Deactivated);
            store.accounts[0].updated_at = 0;
            Ok(())
        })
        .await
        .unwrap();
    fixture.app.delete_account(Pool::Codex, &id).await.unwrap();
    fixture.app.refresh_now(Pool::Codex, None).await.unwrap();
    assert_eq!(fixture.renewals(), 0);
}
#[tokio::test]
async fn an_unsaved_renewal_gives_way_to_a_newer_login_saved_since() {
    use crate::login_store::suite::Fixture as _;
    use std::sync::Arc;
    struct Network {
        started: Arc<tokio::sync::Notify>,
        answer: Arc<tokio::sync::Notify>,
        rotated: Arc<tokio::sync::Notify>,
    }
    impl AccountNetwork for Network {
        fn usage<'a>(&'a self, _: &'a Value, _: &'a str) -> Response<'a, UsageSnapshot> {
            Box::pin(std::future::pending())
        }
        fn refresh<'a>(&'a self, auth: &'a Value, _: &'a str) -> Response<'a, Value> {
            Box::pin(async move {
                self.started.notify_one();
                self.answer.notified().await;
                let mut next = auth.clone();
                next["tokens"]["access_token"] =
                    token("fresh-alice", Some(now_unix_seconds() + 3600)).into();
                next["tokens"]["refresh_token"] = "rotated-refresh-alice".into();
                next["last_refresh"] = timestamp(now_unix_seconds()).into();
                self.rotated.notify_one();
                Ok(next)
            })
        }
        fn workspaces<'a>(&'a self, _: &'a str, _: &'a str) -> Response<'a, Vec<Metadata>> {
            Box::pin(async { Ok(vec![]) })
        }
    }
    let mut fixture = Fixture::open(false).await;
    fixture
        .app
        .import_json(
            Pool::Codex,
            &Fixture::login("alice", "expired-alice", now_unix_seconds() - 1).to_string(),
        )
        .await
        .unwrap();
    let id = fixture.id_of("alice");
    fixture
        .app
        .release_new_accounts(Pool::Codex, Some(&id))
        .await
        .unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let answer = Arc::new(tokio::sync::Notify::new());
    let rotated = Arc::new(tokio::sync::Notify::new());
    fixture.app.network = Arc::new(Network {
        started: started.clone(),
        answer: answer.clone(),
        rotated: rotated.clone(),
    });
    let cancelled = Arc::new(tokio::sync::Notify::new());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            async {
                tokio::select! {
                    result = fixture.app.say_hi(Pool::Codex, &id) => {
                        panic!("greeting completed before cancellation: {result:?}");
                    }
                    // The refresh returns in the same poll that signals rotation,
                    // then waits for the store lock before we cancel it.
                    _ = rotated.notified() => {}
                }
                cancelled.notify_one();
            },
            async {
                started.notified().await;
                let _store = fixture.app.codex.store.lock().await;
                answer.notify_one();
                cancelled.notified().await;
            }
        );
    })
    .await
    .expect("renewal did not reach cancellation while waiting for the store");
    assert_eq!(
        fixture.stored(&id)["tokens"]["refresh_token"],
        "rotated-refresh-alice"
    );
    // The next save, whatever it changes, writes it to the file.
    let newer = Fixture::login("alice", "newer-alice", now_unix_seconds() + 7200);
    fixture
        .app
        .codex_logins()
        .change(|store| {
            store.accounts[0].document = newer;
            Ok(())
        })
        .await
        .unwrap();
    let file: Value = serde_json::from_slice(
        &std::fs::read(fixture.app.paths.data_dir.join("codex-accounts.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        file["accounts"][0]["document"]["tokens"]["refresh_token"],
        "refresh-alice"
    );
}

#[tokio::test]
async fn a_deleted_account_has_no_scheduled_greeting() {
    use crate::login_store::suite::Fixture as _;
    use axum::{extract::Request, routing::any, Router};
    use std::sync::Arc;
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let said = Arc::new(tokio::sync::Notify::new());
    let (recorder, signal) = (seen.clone(), said.clone());
    let router = Router::new().fallback(any(move |request: Request| {
        let (recorder, signal) = (recorder.clone(), signal.clone());
        async move {
            let path = request.uri().path().to_owned();
            recorder.lock().unwrap().push(path.clone());
            if path.ends_with("/models") {
                json!({"models": [{"slug": "gpt-5.6-luna", "supported_in_api": true}]}).to_string()
            } else {
                signal.notify_one();
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n".to_owned()
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let fixture = Fixture::open(false).await;
    fixture
        .app
        .import_json(
            Pool::Codex,
            &Fixture::login("alice", "access-alice", now_unix_seconds() + 3600).to_string(),
        )
        .await
        .unwrap();
    let id = fixture.id_of("alice");
    fixture
        .app
        .release_new_accounts(Pool::Codex, Some(&id))
        .await
        .unwrap();
    fixture
        .app
        .save_account_proxy(Pool::Codex, &id, "direct://")
        .await
        .unwrap();
    std::fs::create_dir_all(fixture.app.codex_config_path().parent().unwrap()).unwrap();
    std::fs::write(
        fixture.app.codex_config_path(),
        format!("chatgpt_base_url = \"{base}\"\n"),
    )
    .unwrap();
    fixture
        .app
        .set_greeting_schedule(
            Pool::Codex,
            &id,
            false,
            vec![chrono::Utc::now().format("%H:%M").to_string()],
            None,
            None,
        )
        .await
        .unwrap();
    fixture
        .app
        .codex_logins()
        .change(|store| {
            store.accounts[0].standing = Some(Standing::Deactivated);
            Ok(())
        })
        .await
        .unwrap();
    fixture.app.delete_account(Pool::Codex, &id).await.unwrap();
    assert_eq!(
        fixture.app.codex_load().unwrap().accounts[0].standing,
        Some(Standing::Deleted)
    );
    let app = fixture.app.into_shared();
    let task = tokio::spawn(app.background_greetings());
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), said.notified()).await;
    task.abort();
    server.abort();
    assert!(result.is_err(), "{:?}", seen.lock().unwrap());
}

#[tokio::test]
async fn a_deleted_account_never_says_hi() {
    use crate::login_store::suite::Fixture as _;
    let fixture = Fixture::open(false).await;
    fixture
        .app
        .import_json(
            Pool::Codex,
            &Fixture::login("alice", "expired-alice", now_unix_seconds() - 1).to_string(),
        )
        .await
        .unwrap();
    let id = fixture.id_of("alice");
    fixture
        .app
        .codex_logins()
        .change(|store| {
            store.accounts[0].standing = Some(Standing::Deactivated);
            Ok(())
        })
        .await
        .unwrap();
    fixture.app.delete_account(Pool::Codex, &id).await.unwrap();
    assert_eq!(
        fixture.app.say_hi(Pool::Codex, &id).await,
        Err("Account not found".into())
    );
    assert_eq!(fixture.renewals(), 0);
}

#[tokio::test]
async fn an_account_deleted_while_its_hi_renews_says_no_hi() {
    use crate::login_store::suite::Fixture as _;
    use axum::{extract::Request, routing::any, Router};
    use std::sync::Arc;
    struct Paused {
        fake: Fake,
        started: Arc<tokio::sync::Notify>,
        answer: Arc<tokio::sync::Notify>,
    }
    impl AccountNetwork for Paused {
        fn usage<'a>(&'a self, auth: &'a Value, proxy: &'a str) -> Response<'a, UsageSnapshot> {
            self.fake.usage(auth, proxy)
        }
        fn refresh<'a>(&'a self, auth: &'a Value, proxy: &'a str) -> Response<'a, Value> {
            Box::pin(async move {
                self.started.notify_one();
                self.answer.notified().await;
                self.fake.refresh(auth, proxy).await
            })
        }
        fn workspaces<'a>(&'a self, _: &'a str, _: &'a str) -> Response<'a, Vec<Metadata>> {
            Box::pin(async { Ok(vec![]) })
        }
    }
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorder = seen.clone();
    let router = Router::new().fallback(any(move |request: Request| {
        let recorder = recorder.clone();
        async move {
            let path = request.uri().path().to_owned();
            recorder.lock().unwrap().push(path.clone());
            if path.ends_with("/models") {
                json!({"models": [{"slug": "gpt-5.6-luna", "supported_in_api": true}]}).to_string()
            } else {
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n".to_owned()
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut fixture = Fixture::open(false).await;
    fixture
        .app
        .import_json(
            Pool::Codex,
            &Fixture::login("alice", "expired-alice", now_unix_seconds() - 1).to_string(),
        )
        .await
        .unwrap();
    let id = fixture.id_of("alice");
    fixture
        .app
        .release_new_accounts(Pool::Codex, Some(&id))
        .await
        .unwrap();
    fixture
        .app
        .save_account_proxy(Pool::Codex, &id, "direct://")
        .await
        .unwrap();
    std::fs::create_dir_all(fixture.app.codex_config_path().parent().unwrap()).unwrap();
    std::fs::write(
        fixture.app.codex_config_path(),
        format!("chatgpt_base_url = \"{base}\"\n"),
    )
    .unwrap();
    fixture
        .app
        .codex_logins()
        .change(|store| {
            store.accounts[0].standing = Some(Standing::Deactivated);
            Ok(())
        })
        .await
        .unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let answer = Arc::new(tokio::sync::Notify::new());
    fixture.app.network = Arc::new(Paused {
        fake: Fake::default(),
        started: started.clone(),
        answer: answer.clone(),
    });
    let (greeting, ()) = tokio::join!(fixture.app.say_hi(Pool::Codex, &id), async {
        started.notified().await;
        fixture.app.delete_account(Pool::Codex, &id).await.unwrap();
        assert_eq!(
            fixture.app.codex_load().unwrap().accounts[0].standing,
            Some(Standing::Deleted)
        );
        answer.notify_one();
    });
    server.abort();
    assert!(
        greeting.is_err() && seen.lock().unwrap().is_empty(),
        "{greeting:?} {:?}",
        seen.lock().unwrap()
    );
}

/// A provider of this mode and address, named Relay.
fn relay(mode: &str, base_url: &str) -> Provider {
    let mut p = Provider {
        mode: mode.into(),
        ..Default::default()
    };
    p.api_key_variable = "RELAY_KEY".into();
    p.name = "Relay".into();
    p.base_url = base_url.into();
    p
}
fn defined(id: &str, base_url: &str) -> config::Definition {
    config::Definition {
        id: id.into(),
        base_url: Some(base_url.into()),
        wire_api: None,
        env_key: Some("RELAY_KEY".into()),
        requires_openai_auth: None,
    }
}

/// A provider named after a `config.toml` provider is sent to it; one given
/// by its address reuses the provider at its gateway sending its key,
/// whatever its name and whether its address ends in `/v1`, one of its name
/// first, else is the one Copool writes, unless the user's own has its name.
#[test]
fn a_codex_provider_reuses_the_configs_provider_at_its_gateway_else_one_is_written() {
    use sub2api::{target, Target, PROVIDER_AMBIGUOUS, PROVIDER_CONFLICT};
    let root = "https://relay.example.com";
    let named = relay("", "");
    let own = defined("relay", "https://other.example.com/v1");
    assert_eq!(
        target(&[own.clone()], None, &named),
        Ok(Target::Reused(own.clone()))
    );
    assert!(target(&[], None, &named).is_err());
    let address = relay("address", root);
    let mine = defined("mine", "https://relay.example.com/v1/");
    assert_eq!(
        target(&[mine.clone()], None, &address),
        Ok(Target::Reused(mine.clone()))
    );
    let bare = defined("bare", root);
    assert_eq!(
        target(&[bare.clone()], None, &address),
        Ok(Target::Reused(bare.clone()))
    );
    let at_gateway = defined("Relay", root);
    assert_eq!(
        target(&[mine.clone(), at_gateway.clone()], None, &address),
        Ok(Target::Reused(at_gateway))
    );
    assert_eq!(
        target(&[mine.clone(), bare], None, &address),
        Err(PROVIDER_AMBIGUOUS.to_owned())
    );
    // One at its gateway with another key is another provider's: its own
    // is written beside it.
    let mut other_key = address.clone();
    other_key.api_key_variable = "TEAM_KEY".into();
    assert!(matches!(
        target(&[mine.clone()], None, &other_key),
        Ok(Target::Written(d)) if d.env_key.as_deref() == Some("TEAM_KEY")
    ));
    // None at its gateway: written under its name, unless one of the user's
    // has the name, or the name is the official provider's.
    assert_eq!(
        target(&[], None, &address),
        Ok(Target::Written(config::Definition {
            id: "Relay".into(),
            base_url: Some(format!("{root}/v1")),
            wire_api: Some("responses".into()),
            env_key: Some("RELAY_KEY".into()),
            requires_openai_auth: None,
        }))
    );
    assert_eq!(
        target(&[own.clone()], None, &address),
        Err(PROVIDER_CONFLICT.to_owned())
    );
    // Unless it is the one Copool wrote, as it wrote it: Copool's own.
    assert!(matches!(
        target(&[own.clone()], Some(&own), &address),
        Ok(Target::Written(d)) if d.base_url.as_deref() == Some(&*format!("{root}/v1"))
    ));
    let mut edited = own.clone();
    edited.env_key = Some("OTHER".into());
    assert_eq!(
        target(&[edited], Some(&own), &address),
        Err(PROVIDER_CONFLICT.to_owned())
    );
    let mut official = address.clone();
    official.name = "OpenAI".into();
    assert_eq!(
        target(&[], None, &official),
        Err(PROVIDER_CONFLICT.to_owned())
    );
    // A CLIProxyAPI record kept from before Codex's were given by their
    // address, nor their address shared, is given its management site's
    // server and the variable every pool's form gives.
    let mut kept = relay("", "");
    kept.kind = crate::provider_registry::Kind::CliProxyApi;
    kept.api_key_variable.clear();
    let mut shared = crate::cliproxyapi::shared::Shared::default();
    shared.admin_base_url = "http://127.0.0.1:8317/v8/management".into();
    shared.apply(&mut kept);
    assert!(matches!(
        target(&[], None, &kept),
        Ok(Target::Written(d)) if d.base_url.as_deref() == Some("http://127.0.0.1:8317/v1")
            && d.env_key.as_deref() == Some("CLIPROXYAPI_API_KEY")
    ));
    // Addresses are the same as a request reaches them: an IP written short,
    // a host's case, a port implied.
    kept.base_url = "http://127.0.01:8317".into();
    let mut own = defined("localCPA", "http://127.0.0.1:8317/v1");
    own.env_key = Some("CLIPROXYAPI_API_KEY".into());
    assert_eq!(target(&[own.clone()], None, &kept), Ok(Target::Reused(own)));
    let mut named = address.clone();
    named.base_url = "HTTPS://Relay.Example.com:443".into();
    let at = defined("at", "https://relay.example.com/v1");
    assert_eq!(target(&[at.clone()], None, &named), Ok(Target::Reused(at)));
}

/// A switch to a card of a provider given by its address writes its model
/// provider once a new shell exports its key, and selects it; another
/// switch to it reuses it; a switch to an account removes it, and the
/// `config.toml` is as it was but for the official provider. One whose key
/// nothing exports, or whose name the user's own provider has, changes
/// nothing.
#[tokio::test]
async fn a_provider_given_by_its_address_is_written_and_removed_with_its_switch() {
    use crate::login_store::suite::Fixture as _;
    let f = Fixture::open(false).await;
    let config = f.app.codex_config_path();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let before = "model = \"gpt\"\n";
    std::fs::write(&config, before).unwrap();
    let saved = f
        .app
        .save_provider(
            Pool::Codex,
            json!({"name": "Relay", "mode": "address", "baseURL": "https://relay.example.com/v1/",
                "apiKeyVariable": "COPOOL_TEST_RELAY_KEY", "username": "admin", "password": "p"}),
        )
        .await
        .unwrap();
    assert_eq!(saved["baseURL"], "https://relay.example.com");
    let id = saved["id"].as_str().unwrap().to_owned();
    f.app
        .registry(Pool::Codex)
        .edit_member(&id, &mut |m: &mut crate::provider_accounts::Member| {
            m.imported = vec![7];
            m.cached = vec![serde_json::from_value(
                json!({"id": 7, "name": "Seven", "accountType": "oauth", "status": "active"}),
            )
            .unwrap()];
        })
        .await
        .unwrap();
    let card = f.app.provider_cards(Pool::Codex, None).unwrap()[0]
        .id
        .clone();
    // Nothing exports its key yet.
    assert_eq!(
        f.app.switch_account(Pool::Codex, &card).await.unwrap_err(),
        sub2api::API_KEY_MISSING
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
    // Codex loads its `.env`, as a new shell's exports.
    std::fs::write(config.with_file_name(".env"), "COPOOL_TEST_RELAY_KEY=key\n").unwrap();
    f.app.switch_account(Pool::Codex, &card).await.unwrap();
    let written = config::definitions(&config)
        .into_iter()
        .find(|d| d.id == "Relay")
        .unwrap();
    assert_eq!(
        written.base_url.as_deref(),
        Some("https://relay.example.com/v1")
    );
    assert_eq!(written.env_key.as_deref(), Some("COPOOL_TEST_RELAY_KEY"));
    assert_eq!(config::resolve_path(&config).id, "Relay");
    assert_eq!(f.app.codex_provider_in_use().unwrap(), Some(id.clone()));
    assert_eq!(
        f.app.codex_load().unwrap().written_provider,
        Some(written.clone())
    );
    // Again: the one written is reused, and still Copool's.
    f.app.switch_account(Pool::Codex, &card).await.unwrap();
    assert_eq!(
        f.app.codex_load().unwrap().written_provider,
        Some(written.clone())
    );
    // Its address changed, the one Copool wrote is still Copool's to write
    // over, never the user's own of its name, and Codex is still on it.
    f.app
        .save_provider(
            Pool::Codex,
            json!({"id": id, "name": "Relay", "mode": "address", "baseURL": "https://moved.example.com",
                "apiKeyVariable": "COPOOL_TEST_RELAY_KEY", "username": "admin", "password": ""}),
        )
        .await
        .unwrap();
    assert_eq!(f.app.codex_provider_in_use().unwrap(), Some(id.clone()));
    f.app.switch_account(Pool::Codex, &card).await.unwrap();
    let moved = config::definitions(&config)
        .into_iter()
        .find(|d| d.id == "Relay")
        .unwrap();
    assert_eq!(
        moved.base_url.as_deref(),
        Some("https://moved.example.com/v1")
    );
    assert_eq!(config::resolve_path(&config).id, "Relay");
    assert_eq!(f.app.codex_load().unwrap().written_provider, Some(moved));
    assert_eq!(f.app.codex_provider_in_use().unwrap(), Some(id.clone()));
    // An account's switch takes it away.
    let login = Fixture::login("alice", "access-alice", now_unix_seconds() + 3600);
    f.app
        .import_json(Pool::Codex, &login.to_string())
        .await
        .unwrap();
    f.app
        .switch_account(Pool::Codex, &f.id_of("alice"))
        .await
        .unwrap();
    assert_eq!(
        config::read(&config).unwrap().trim(),
        "model = \"gpt\"\n\nmodel_provider = \"openai\""
    );
    assert_eq!(f.app.codex_load().unwrap().written_provider, None);
    // The user's own provider of its name, at another gateway, is kept.
    let own = "model_provider = \"openai\"\n[model_providers.relay]\nbase_url = \"https://own.example\"\n";
    std::fs::write(&config, own).unwrap();
    assert_eq!(
        f.app.switch_account(Pool::Codex, &card).await.unwrap_err(),
        sub2api::PROVIDER_CONFLICT
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), own);
}

/// A provider Codex uses that goes, its last card deleted or itself
/// removed, takes Codex back to the official provider and the model
/// provider Copool wrote for it away; a card deleted beside another keeps
/// Codex on it.
#[tokio::test]
async fn a_provider_in_use_that_goes_takes_codex_off_it() {
    use crate::login_store::suite::Fixture as _;
    let f = Fixture::open(false).await;
    let config = f.app.codex_config_path();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "model = \"gpt\"\n").unwrap();
    std::fs::write(config.with_file_name(".env"), "COPOOL_TEST_GONE_KEY=key\n").unwrap();
    let saved = f
        .app
        .save_provider(
            Pool::Codex,
            json!({"name": "Gone", "mode": "address", "baseURL": "https://gone.example.com",
                "apiKeyVariable": "COPOOL_TEST_GONE_KEY", "username": "admin", "password": "p"}),
        )
        .await
        .unwrap();
    let id = saved["id"].as_str().unwrap().to_owned();
    let cards = |ids: Vec<i64>| {
        let id = id.clone();
        let app = &f.app;
        async move {
            app.registry(Pool::Codex)
                .edit_member(&id, &mut |m: &mut crate::provider_accounts::Member| {
                    m.removed.clear();
                    m.imported = ids.clone();
                    m.cached = ids
                        .iter()
                        .map(|n| {
                            serde_json::from_value(json!({"id": n, "name": format!("Card {n}"),
                                "accountType": "oauth", "status": "active"}))
                            .unwrap()
                        })
                        .collect();
                })
                .await
                .unwrap();
            let mut ids: Vec<String> = app
                .provider_cards(Pool::Codex, None)
                .unwrap()
                .into_iter()
                .map(|c| c.id)
                .collect();
            ids.sort();
            ids
        }
    };
    let left = "model = \"gpt\"\n\nmodel_provider = \"openai\"";
    let ids = cards(vec![7, 8]).await;
    f.app.switch_account(Pool::Codex, &ids[0]).await.unwrap();
    assert_eq!(config::resolve_path(&config).id, "Gone");
    // Another card stays to be on it for.
    f.app.delete_account(Pool::Codex, &ids[0]).await.unwrap();
    assert_eq!(f.app.codex_provider_in_use().unwrap(), Some(id.clone()));
    assert!(f.app.codex_load().unwrap().written_provider.is_some());
    // The last one goes.
    f.app.delete_account(Pool::Codex, &ids[1]).await.unwrap();
    assert_eq!(config::read(&config).unwrap().trim(), left);
    assert_eq!(f.app.codex_load().unwrap().written_provider, None);
    // So does the provider itself.
    let ids = cards(vec![9]).await;
    f.app.switch_account(Pool::Codex, &ids[0]).await.unwrap();
    assert_eq!(config::resolve_path(&config).id, "Gone");
    f.app.remove_provider(Pool::Codex, &id).await.unwrap();
    assert_eq!(config::read(&config).unwrap().trim(), left);
    assert_eq!(f.app.codex_load().unwrap().written_provider, None);
    // One Codex does not use is removed without touching `config.toml`.
    std::fs::write(&config, "model_provider = \"mine\"\n").unwrap();
    f.app
        .remove_provider(Pool::Codex, "no-such-provider")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        "model_provider = \"mine\"\n"
    );
}

/// Switching between Codex providers (e.g. CLIProxyAPI to Sub2api) only edits
/// `config.toml` and `written_provider`, so it must not wait behind an
/// official Codex account refresh holding `codex.operations` across HTTP I/O.
#[tokio::test]
async fn switching_codex_providers_does_not_wait_for_account_refresh() {
    use crate::login_store::suite::Fixture as _;
    use std::sync::Arc;
    let f = Fixture::open(true).await;
    let config = f.app.codex_config_path();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "model = \"gpt\"\n").unwrap();
    std::fs::write(
        config.with_file_name(".env"),
        "COPOOL_TEST_CPA_KEY=cpa-key\nCOPOOL_TEST_SUB2API_KEY=sub-key\n",
    )
    .unwrap();
    let cpa = f
        .app
        .save_cliproxyapi_provider(json!({
            "name": "CPA",
            "baseURL": "https://cpa.example.com",
            "apiKeyVariable": "COPOOL_TEST_CPA_KEY",
            "password": "p",
        }))
        .await
        .unwrap();
    let cpa_id = cpa["id"].as_str().unwrap().to_owned();
    let sub = f
        .app
        .save_provider(
            Pool::Codex,
            json!({
                "name": "Sub",
                "mode": "address",
                "baseURL": "https://sub.example.com",
                "apiKeyVariable": "COPOOL_TEST_SUB2API_KEY",
                "username": "admin",
                "password": "p",
            }),
        )
        .await
        .unwrap();
    let sub_id = sub["id"].as_str().unwrap().to_owned();
    for (provider_id, account_id, name) in [(&cpa_id, 1, "CPA Card"), (&sub_id, 2, "Sub Card")] {
        f.app
            .registry(Pool::Codex)
            .edit_member(
                provider_id,
                &mut |m: &mut crate::provider_accounts::Member| {
                    m.imported = vec![account_id];
                    m.cached = vec![serde_json::from_value(json!({
                        "id": account_id,
                        "name": name,
                        "accountType": "oauth",
                        "status": "active",
                    }))
                    .unwrap()];
                },
            )
            .await
            .unwrap();
    }
    let cpa_card = crate::provider_accounts::card_id(Pool::Codex, &cpa_id, 1);
    let sub_card = crate::provider_accounts::card_id(Pool::Codex, &sub_id, 2);
    // Start on CPA.
    f.app.switch_account(Pool::Codex, &cpa_card).await.unwrap();
    assert_eq!(f.app.codex_provider_in_use().unwrap(), Some(cpa_id));

    // Import an official account and block its refresh mid-network while it
    // holds `codex.operations`.
    let login = Fixture::login("alice", "access-alice", now_unix_seconds() + 3600);
    f.app
        .import_json(Pool::Codex, &login.to_string())
        .await
        .unwrap();
    let alice_id = f.id_of("alice");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *f.fake.usage_gate.lock().unwrap() = Some((entered.clone(), release.clone()));

    let (refresh_result, switch_result) =
        tokio::join!(f.app.refresh_usage(Pool::Codex, &alice_id), async {
            entered.notified().await;
            let switched = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                f.app.switch_account(Pool::Codex, &sub_card),
            )
            .await;
            release.notify_one();
            switched
        });
    refresh_result.unwrap();
    switch_result
        .expect("provider switch should not wait behind an official account refresh")
        .unwrap();
    assert_eq!(f.app.codex_provider_in_use().unwrap(), Some(sub_id));
    assert_eq!(config::resolve_path(&config).id, "Sub");
}

#[tokio::test]
async fn codex_local_proxy_config_activates_deactivates_and_restores_on_switch() {
    use crate::login_store::suite::Fixture as _;
    let f = Fixture::open(true).await;
    let config = f.app.codex_config_path();
    let env = config.with_file_name(".env");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "model = \"gpt\"\n").unwrap();
    std::fs::write(&env, "USER_KEY=keep-me\n").unwrap();

    // Activating requires the proxy to be running.
    let err = f.app.activate_proxy_config(Pool::Codex).await.unwrap_err();
    assert_eq!(err, "proxy.notice.start_api_proxy_first");
    assert!(!f.app.codex_local_proxy_active());

    // Activate local proxy config directly and verify config.toml + .env.
    f.app
        .codex_activate_local_proxy("http://127.0.0.1:8787/v1", "cpk_test_codex")
        .await
        .unwrap();
    assert!(f.app.codex_local_proxy_active());
    let selected = config::resolve_path(&config);
    assert_eq!(selected.id, "copool");
    assert_eq!(
        selected.base_url.as_deref(),
        Some("http://127.0.0.1:8787/v1")
    );
    assert_eq!(selected.env_key.as_deref(), Some("COPOOL_CODEX_API_KEY"));
    let env_text = std::fs::read_to_string(&env).unwrap();
    assert!(env_text.contains("USER_KEY=keep-me"));
    assert!(env_text.contains("COPOOL_CODEX_API_KEY=cpk_test_codex"));

    // Proxy failover must not kick Codex off the local proxy while active.
    let login = Fixture::login("alice", "access-alice", now_unix_seconds() + 3600);
    f.app
        .import_json(Pool::Codex, &login.to_string())
        .await
        .unwrap();
    let alice_id = f.id_of("alice");
    assert!(!f.app.codex_follow_proxy(&alice_id, &login).await.unwrap());
    assert!(f.app.codex_local_proxy_active());

    // Deactivating restores official provider and removes Copool's .env block.
    f.app.codex_deactivate_local_proxy().await.unwrap();
    assert!(!f.app.codex_local_proxy_active());
    assert!(config::resolve_path(&config).is_official());
    assert_eq!(std::fs::read_to_string(&env).unwrap(), "USER_KEY=keep-me\n");

    // Re-activate, then switch to an official account card: restores config + .env.
    f.app
        .codex_activate_local_proxy("http://127.0.0.1:8787/v1", "cpk_test_codex")
        .await
        .unwrap();
    assert!(f.app.codex_local_proxy_active());
    f.app.switch_account(Pool::Codex, &alice_id).await.unwrap();
    assert!(!f.app.codex_local_proxy_active());
    assert!(config::resolve_path(&config).is_official());
    assert_eq!(std::fs::read_to_string(&env).unwrap(), "USER_KEY=keep-me\n");
}

#[tokio::test]
async fn codex_local_proxy_refuses_to_overwrite_users_own_copool_provider() {
    use crate::login_store::suite::Fixture as _;
    let f = Fixture::open(true).await;
    let config = f.app.codex_config_path();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        "[model_providers.copool]\nbase_url = \"https://custom.example.com/v1\"\nenv_key = \"CUSTOM_KEY\"\n",
    )
    .unwrap();
    let err = f
        .app
        .codex_activate_local_proxy("http://127.0.0.1:8787/v1", "cpk_test_codex")
        .await
        .unwrap_err();
    assert_eq!(err, super::sub2api::PROVIDER_CONFLICT);
    assert!(!f.app.codex_local_proxy_active());
}
