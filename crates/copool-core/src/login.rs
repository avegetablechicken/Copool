//! Browser OAuth with PKCE, state validation, bounded callback listener and cancellation.
use axum::{extract::Query, http::StatusCode, response::Html, routing::get, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::{oneshot, watch, Mutex};
const CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
use crate::claude_api::{
    CLIENT as CLAUDE_CLIENT, SCOPES as CLAUDE_SCOPES, TOKEN_URL as CLAUDE_TOKEN_URL,
};
use crate::pool::Pool;
fn nonce() -> String {
    URL_SAFE_NO_PAD.encode(
        [
            uuid::Uuid::new_v4().as_bytes().as_slice(),
            uuid::Uuid::new_v4().as_bytes().as_slice(),
        ]
        .concat(),
    )
}
/// Where the sign-in's authorization code is sent, once: by the callback
/// listener, or by a callback URL pasted in (`Login::complete`).
type CodeSender = Arc<Mutex<Option<oneshot::Sender<Result<String, String>>>>>;
/// A callback's authorization code, or the error it reports; none when its
/// state is not the sign-in's.
fn callback_result(
    params: &HashMap<String, String>,
    state: &str,
) -> Option<Result<String, String>> {
    if params.get("state").map(String::as_str) != Some(state) {
        return None;
    }
    Some(
        if let Some(code) = params.get("code").filter(|c| !c.is_empty()) {
            Ok(code.clone())
        } else {
            Err(params
                .get("error_description")
                .or_else(|| params.get("error"))
                .cloned()
                .unwrap_or("Missing authorization code".into()))
        },
    )
}
pub struct Login {
    pub url: String,
    pub id: String,
    receiver: Mutex<Option<oneshot::Receiver<Result<String, String>>>>,
    sender: CodeSender,
    cancel: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    verifier: String,
    state: String,
    redirect: String,
    workspace: Option<String>,
    pool: Pool,
}
impl Drop for Login {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Login {
    /// The pool the sign-in adds an account to.
    pub fn pool(&self) -> Pool {
        self.pool
    }
    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }
    /// The address the browser is sent back to, which `complete` takes.
    pub fn redirect(&self) -> &str {
        &self.redirect
    }
    /// A browser sign-in to the pool's service; a Codex one may be pinned to
    /// a workspace.
    pub async fn begin(pool: Pool, workspace: Option<String>) -> Result<Arc<Self>, String> {
        match pool {
            Pool::Codex => Self::begin_codex(workspace).await,
            Pool::Claude => Self::begin_claude().await,
            Pool::Antigravity => Self::begin_antigravity().await,
            Pool::Grok => Self::begin_grok().await,
        }
    }
    /// An xAI sign-in with Grok Build's client, which comes back to a
    /// loopback listener on any port, as Grok Build's own.
    async fn begin_grok() -> Result<Arc<Self>, String> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| e.to_string())?;
        let redirect = format!(
            "http://127.0.0.1:{}/callback",
            listener.local_addr().map_err(|e| e.to_string())?.port()
        );
        let verifier = nonce();
        let state = nonce();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let url = crate::grok::sign_in_url(&redirect, &challenge, &state);
        Ok(Self::listen(
            listener,
            "/callback",
            url,
            verifier,
            state,
            redirect,
            None,
            Pool::Grok,
        ))
    }
    /// A Google sign-in with Antigravity's client, which takes any loopback
    /// port.
    async fn begin_antigravity() -> Result<Arc<Self>, String> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| e.to_string())?;
        let redirect = format!(
            "http://localhost:{}/oauth-callback",
            listener.local_addr().map_err(|e| e.to_string())?.port()
        );
        let verifier = nonce();
        let state = nonce();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let url = crate::antigravity::sign_in_url(&redirect, &challenge, &state);
        Ok(Self::listen(
            listener,
            "/oauth-callback",
            url,
            verifier,
            state,
            redirect,
            None,
            Pool::Antigravity,
        ))
    }
    /// A Claude Code sign-in on claude.ai; Claude accepts any loopback port.
    async fn begin_claude() -> Result<Arc<Self>, String> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| e.to_string())?;
        let redirect = format!(
            "http://localhost:{}/callback",
            listener.local_addr().map_err(|e| e.to_string())?.port()
        );
        let verifier = nonce();
        let state = nonce();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = reqwest::Url::parse("https://claude.ai/oauth/authorize").unwrap();
        url.query_pairs_mut().extend_pairs([
            ("code", "true"),
            ("client_id", CLAUDE_CLIENT),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", CLAUDE_SCOPES),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
        ]);
        Ok(Self::listen(
            listener,
            "/callback",
            url.into(),
            verifier,
            state,
            redirect,
            None,
            Pool::Claude,
        ))
    }
    async fn begin_codex(workspace: Option<String>) -> Result<Arc<Self>, String> {
        let mut listener = None;
        for port in 1455..=1467 {
            if let Ok(bound) =
                tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await
            {
                listener = Some(bound);
                break;
            }
        }
        let listener = listener.ok_or("OAuth callback ports 1455–1467 are occupied")?;
        let redirect = format!(
            "http://localhost:{}/auth/callback",
            listener.local_addr().map_err(|e| e.to_string())?.port()
        );
        let verifier = nonce();
        let state = nonce();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = reqwest::Url::parse("https://auth.openai.com/oauth/authorize").unwrap();
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", CLIENT),
            ("redirect_uri", &redirect),
            (
                "scope",
                "openid profile email offline_access api.connectors.read api.connectors.invoke",
            ),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("state", &state),
            ("originator", "codex_cli_rs"),
        ]);
        if let Some(id) = &workspace {
            url.query_pairs_mut()
                .append_pair("allowed_workspace_id", id);
        }
        Ok(Self::listen(
            listener,
            "/auth/callback",
            url.into(),
            verifier,
            state,
            redirect,
            workspace,
            Pool::Codex,
        ))
    }
    #[allow(clippy::too_many_arguments)]
    fn listen(
        listener: tokio::net::TcpListener,
        path: &str,
        url: String,
        verifier: String,
        state: String,
        redirect: String,
        workspace: Option<String>,
        pool: Pool,
    ) -> Arc<Self> {
        let (sender, receiver) = oneshot::channel();
        let sender: CodeSender = Arc::new(Mutex::new(Some(sender)));
        let listener_sender = sender.clone();
        let expected = state.clone();
        let router = Router::new().route(
            path,
            get(move |Query(params): Query<HashMap<String, String>>| {
                let sender = listener_sender.clone();
                let state = expected.clone();
                async move {
                    let Some(result) = callback_result(&params, &state) else {
                        return (
                            StatusCode::BAD_REQUEST,
                            Html("Invalid OAuth state. Return to Copool and retry."),
                        );
                    };
                    let ok = result.is_ok();
                    if let Some(tx) = sender.lock().await.take() {
                        let _ = tx.send(result);
                    }
                    (
                        if ok {
                            StatusCode::OK
                        } else {
                            StatusCode::UNAUTHORIZED
                        },
                        Html(if ok {
                            "Authorization received. Return to Copool to finish signing in."
                        } else {
                            "Authorization failed. Return to Copool to retry."
                        }),
                    )
                }
            }),
        );
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let (cancel, _) = watch::channel(false);
        Arc::new(Self {
            url,
            id: uuid::Uuid::new_v4().to_string(),
            receiver: Mutex::new(Some(receiver)),
            sender,
            cancel,
            task,
            verifier,
            state,
            redirect,
            workspace,
            pool,
        })
    }
    pub async fn cancelled(&self) {
        let mut receiver = self.cancel.subscribe();
        while !*receiver.borrow_and_update() {
            if receiver.changed().await.is_err() {
                break;
            }
        }
    }
    /// Finishes the sign-in with the callback URL the browser was sent to,
    /// pasted in where the browser cannot reach this computer's listener
    /// (a sign-in over SSH). Its state must be this sign-in's.
    pub async fn complete(&self, callback: &str) -> Result<(), String> {
        let url = reqwest::Url::parse(callback.trim())
            .map_err(|_| "Not a callback URL: paste the whole address the browser shows")?;
        let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
        let result = callback_result(&params, &self.state).ok_or("Invalid OAuth state")?;
        let sender = self
            .sender
            .lock()
            .await
            .take()
            .ok_or("The sign-in already received its callback")?;
        let _ = sender.send(result);
        Ok(())
    }
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
        self.task.abort();
    }
    pub async fn finish(&self) -> Result<Value, String> {
        let mut cancellation = self.cancel.subscribe();
        if *cancellation.borrow() {
            return Err("error.oauth.request_cancelled".into());
        }
        let receiver = self
            .receiver
            .lock()
            .await
            .take()
            .ok_or("Login already awaited")?;
        let operation = async {
            let code = receiver
                .await
                .map_err(|_| "error.oauth.request_cancelled")??;
            if self.pool == Pool::Claude {
                return self.exchange_claude(&code).await;
            }
            if self.pool == Pool::Antigravity {
                return crate::antigravity::sign_in(&code, &self.verifier, &self.redirect).await;
            }
            if self.pool == Pool::Grok {
                return crate::grok::sign_in(&code, &self.verifier, &self.redirect).await;
            }
            let response = crate::utils::with_account_proxy(reqwest::Client::builder(), "")?
                .build()
                .map_err(|e| e.to_string())?
                .post("https://auth.openai.com/oauth/token")
                .timeout(Duration::from_secs(30))
                .form(&[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", &self.redirect),
                    ("client_id", CLIENT),
                    ("code_verifier", &self.verifier),
                ])
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !response.status().is_success() {
                return Err(format!(
                    "OAuth token exchange failed: {}",
                    response.status()
                ));
            }
            let tokens: Value = response.json().await.map_err(|e| e.to_string())?;
            let auth =
                crate::pool_login::codex::normalized_auth_for_write(json!({"tokens":tokens}))?;
            if let Some(expected) = &self.workspace {
                if crate::pool_login::codex::extract_auth(&auth)?.account_id != *expected {
                    return Err("error.oauth.workspace_mismatch".into());
                }
            }
            Ok(auth)
        };
        let result = tokio::select! {v=tokio::time::timeout(Duration::from_secs(600),operation)=>v.map_err(|_|"error.accounts.add_account_timeout".to_string())?,_=cancellation.changed()=>Err("error.oauth.request_cancelled".into())};
        self.task.abort();
        result
    }
    /// Claude's token response: tokens, expiry, scopes, account and organization.
    async fn exchange_claude(&self, code: &str) -> Result<Value, String> {
        // claude.ai may append the state to the code it shows for manual entry.
        let code = code.split('#').next().unwrap_or(code);
        let response = crate::utils::with_account_proxy(reqwest::Client::builder(), "")?
            .build()
            .map_err(|e| e.to_string())?
            .post(CLAUDE_TOKEN_URL)
            .timeout(Duration::from_secs(30))
            .json(&json!({
                "grant_type": "authorization_code",
                "code": code,
                "redirect_uri": self.redirect,
                "client_id": CLAUDE_CLIENT,
                "code_verifier": self.verifier,
                "state": self.state,
            }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "OAuth token exchange failed: {}",
                response.status()
            ));
        }
        response.json().await.map_err(|e| e.to_string())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn callback(login: &Login, state: &str) -> String {
        let mut url = reqwest::Url::parse(&login.redirect).unwrap();
        url.query_pairs_mut()
            .append_pair("code", "the-code")
            .append_pair("state", state);
        url.into()
    }

    #[tokio::test]
    async fn a_pasted_callback_delivers_its_code_once() {
        let login = Login::begin(Pool::Grok, None).await.unwrap();
        assert_eq!(
            login.complete(&callback(&login, "other")).await,
            Err("Invalid OAuth state".into())
        );
        assert!(login.complete("not a url").await.is_err());
        login
            .complete(&callback(&login, &login.state))
            .await
            .unwrap();
        let receiver = login.receiver.lock().await.take().unwrap();
        assert_eq!(receiver.await.unwrap(), Ok("the-code".into()));
        assert!(login
            .complete(&callback(&login, &login.state))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_pasted_callback_reports_the_error_it_carries() {
        let login = Login::begin(Pool::Claude, None).await.unwrap();
        let mut url = reqwest::Url::parse(&login.redirect).unwrap();
        url.query_pairs_mut()
            .append_pair("error", "access_denied")
            .append_pair("state", &login.state);
        login.complete(url.as_str()).await.unwrap();
        let receiver = login.receiver.lock().await.take().unwrap();
        assert_eq!(receiver.await.unwrap(), Err("access_denied".into()));
    }
}
