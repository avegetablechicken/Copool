//! Anthropic's API as Claude Code reads it: a login's OAuth usage, its
//! profile, its renewal, and the hi that starts its
//! five-hour window.
use super::{hex, Result, HELLO_MODEL};
use crate::{
    claude_api::{
        clock_offset_seconds, refresh_at, request_error, reset_at, UsageResponse, SIGN_IN_EXPIRED,
        USER_AGENT,
    },
    models::UsageWindow,
    pool::Response,
    utils::now_unix_seconds,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PROFILE_PATH: &str = "/api/oauth/profile";
const FIVE_HOUR_SECONDS: i64 = 5 * 60 * 60;
const ONE_WEEK_SECONDS: i64 = 7 * 24 * 60 * 60;

/// Rate-limit windows reported by `/v1/messages` response headers on a
/// successful hi (`anthropic-ratelimit-unified-{5h,7d}-{reset,utilization}`).
#[derive(Debug, Clone, Default)]
pub(crate) struct HelloLimits {
    pub(crate) five_hour: Option<UsageWindow>,
    pub(crate) one_week: Option<UsageWindow>,
}

impl HelloLimits {
    pub(crate) fn is_empty(&self) -> bool {
        self.five_hour.is_none() && self.one_week.is_none()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HelloResponse {
    pub(crate) status: u16,
    pub(crate) body: Value,
    pub(crate) limits: HelloLimits,
}

impl HelloResponse {
    pub(crate) fn new(status: u16, body: Value) -> Self {
        Self {
            status,
            body,
            limits: HelloLimits::default(),
        }
    }
}

pub(crate) fn parse_hello_limits(headers: &reqwest::header::HeaderMap, now: i64) -> HelloLimits {
    let clock_offset = headers
        .get(reqwest::header::DATE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| clock_offset_seconds(v, now));
    HelloLimits {
        five_hour: parse_unified_window(headers, "5h", FIVE_HOUR_SECONDS, clock_offset),
        one_week: parse_unified_window(headers, "7d", ONE_WEEK_SECONDS, clock_offset),
    }
}

fn parse_unified_window(
    headers: &reqwest::header::HeaderMap,
    prefix: &str,
    window_seconds: i64,
    clock_offset_seconds: Option<i64>,
) -> Option<UsageWindow> {
    let reset_header = format!("anthropic-ratelimit-unified-{prefix}-reset");
    let raw_reset = headers.get(&reset_header)?.to_str().ok()?.trim();
    let reset = raw_reset
        .parse::<i64>()
        .ok()
        .or_else(|| reset_at(&Value::String(raw_reset.to_owned())))
        .filter(|&ts| ts > 0)?;
    let util_header = format!("anthropic-ratelimit-unified-{prefix}-utilization");
    let used_percent = headers
        .get(&util_header)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * 100.0).clamp(0.0, 100.0))
        .unwrap_or(0.0);
    Some(UsageWindow {
        clock_offset_seconds,
        used_percent,
        window_seconds,
        reset_at: Some(reset),
    })
}

pub(crate) trait Network: Send + Sync {
    /// The HTTP status and body of the OAuth usage endpoint, with the seconds
    /// of a `Retry-After` header.
    fn usage<'a>(
        &'a self,
        api: &'a str,
        token: &'a str,
        agent: &'a str,
        proxy: &'a str,
    ) -> Response<'a, UsageResponse>;
    /// A token response for a refresh token, asking again for `scope`.
    fn refresh<'a>(
        &'a self,
        refresh_token: &'a str,
        scope: &'a str,
        proxy: &'a str,
    ) -> Response<'a, Value>;
    fn profile<'a>(&'a self, api: &'a str, token: &'a str, proxy: &'a str) -> Response<'a, Value>;
    /// The HTTP status, body, and unified rate-limit headers of a one-token
    /// "hi" to the messages `url`, as Claude Code says it in a terminal
    /// session of the `account` (its UUID).
    fn hello<'a>(
        &'a self,
        url: &'a str,
        token: &'a str,
        account: &'a str,
        proxy: &'a str,
    ) -> Response<'a, HelloResponse>;
}
pub(super) struct Http;
fn client(proxy: &str) -> Result<reqwest::Client> {
    crate::proxy_session::client(
        proxy,
        crate::proxy_session::Options {
            user_agent: USER_AGENT.into(),
            ..Default::default()
        },
    )
}
impl Network for Http {
    fn usage<'a>(
        &'a self,
        api: &'a str,
        token: &'a str,
        agent: &'a str,
        proxy: &'a str,
    ) -> Response<'a, UsageResponse> {
        Box::pin(crate::claude_api::request_usage(api, token, agent, proxy))
    }
    fn refresh<'a>(
        &'a self,
        refresh_token: &'a str,
        scope: &'a str,
        proxy: &'a str,
    ) -> Response<'a, Value> {
        Box::pin(refresh_at(
            crate::claude_api::TOKEN_URL,
            refresh_token,
            scope,
            proxy,
        ))
    }
    fn profile<'a>(&'a self, api: &'a str, token: &'a str, proxy: &'a str) -> Response<'a, Value> {
        Box::pin(async move {
            let response = client(proxy)?
                .get(format!("{api}{PROFILE_PATH}"))
                .bearer_auth(token.trim())
                .header("Accept", "application/json")
                .header("anthropic-beta", "oauth-2025-04-20")
                .send()
                .await
                .map_err(request_error)?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                return Err(SIGN_IN_EXPIRED.into());
            }
            if !response.status().is_success() {
                return Err(format!(
                    "Claude profile request failed: HTTP {}",
                    response.status().as_u16()
                ));
            }
            response.json().await.map_err(request_error)
        })
    }
    fn hello<'a>(
        &'a self,
        url: &'a str,
        token: &'a str,
        account: &'a str,
        proxy: &'a str,
    ) -> Response<'a, HelloResponse> {
        Box::pin(async move {
            // A subscription login is served only Claude Code's requests; its
            // terminal sessions name the session and the device, which stands
            // here for the account.
            let session = uuid::Uuid::new_v4().to_string();
            let device = hex(&Sha256::digest(format!("copool:{account}")));
            let user = json!({"device_id": device, "account_uuid": account, "session_id": session});
            let response = client(proxy)?
                .post(url)
                .bearer_auth(token.trim())
                .header(
                    reqwest::header::USER_AGENT,
                    crate::claude_api::usage_user_agent().await,
                )
                .header("Accept", "application/json")
                .header("anthropic-beta", "claude-code-20250219,oauth-2025-04-20")
                .header("anthropic-version", "2023-06-01")
                .header("x-app", "cli")
                .header("X-Claude-Code-Session-Id", &session)
                .json(&json!({
                    "model": HELLO_MODEL,
                    "max_tokens": 1,
                    // Sonnet 5.5 refuses thinking turned off; the least effort
                    // costs least.
                    "output_config": {"effort": "low"},
                    "system": "You are Claude Code, Anthropic's official CLI for Claude.",
                    "metadata": {"user_id": user.to_string()},
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .send()
                .await
                .map_err(request_error)?;
            let status = response.status().as_u16();
            let limits = parse_hello_limits(response.headers(), now_unix_seconds());
            let body = response.json().await.unwrap_or(Value::Null);
            Ok(HelloResponse {
                status,
                body,
                limits,
            })
        })
    }
}
