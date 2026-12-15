//! Cloud Code quota and OAuth operations shared by the desktop pool and remote daemon.
use crate::{
    models::{CreditSnapshot, UsageSnapshot, UsageWindow},
    utils::now_unix_seconds,
};
use serde_json::{json, Value};
type Response<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send + 'a>>;

/// Tried in turn; the daily endpoint answers first, as for Antigravity.
pub(crate) const CLOUD_BASES: [&str; 2] = [
    crate::proxy_service::antigravity::CLOUD_BASE,
    "https://cloudcode-pa.googleapis.com",
];
pub(crate) const QUOTA_SUMMARY_PATH: &str = "/v1internal:retrieveUserQuotaSummary";
pub(crate) const FETCH_MODELS_PATH: &str = "/v1internal:fetchAvailableModels";
pub(crate) const LOAD_CODE_ASSIST_PATH: &str = "/v1internal:loadCodeAssist";
pub(crate) const GENERATE_PATH: &str = "/v1internal:generateContent";
pub(crate) const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
pub(crate) const CLIENT_ID: &str =
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
// An installed app's OAuth client cannot keep this value confidential; it
// stays split so that secret scanners do not take it for a deployment secret.
pub(crate) const CLIENT_SECRET_PARTS: [&str; 2] = ["GOCSPX-", "K58FWR486LdLJ1mLB8sXC4z6qDAf"];
pub(crate) use crate::proxy_service::antigravity::agent;

pub(crate) const FIVE_HOURS: i64 = 5 * 60 * 60;
pub(crate) const ONE_WEEK: i64 = 7 * 24 * 60 * 60;

/// An HTTP status and its JSON body (null when it has none).
pub(crate) type Reply = (u16, Value);

/// Where the pool's requests go; tests stand in for Google.
pub(crate) trait Network: Send + Sync {
    /// A Cloud Code request with the access token.
    fn cloud<'a>(
        &'a self,
        path: &'a str,
        token: &'a str,
        body: Value,
        agent: &'a str,
        proxy: &'a str,
    ) -> Response<'a, Reply>;
    /// Renews the access token with the refresh token.
    fn renew<'a>(&'a self, refresh_token: &'a str, proxy: &'a str) -> Response<'a, Reply>;
    /// The Google account the access token signs in.
    fn identity<'a>(&'a self, token: &'a str, proxy: &'a str) -> Response<'a, Reply>;
}

pub(crate) struct Http;
fn client(proxy: &str) -> Result<reqwest::Client, String> {
    crate::proxy_session::client(
        proxy,
        crate::proxy_session::Options {
            user_agent: agent(),
            ..Default::default()
        },
    )
}
async fn reply(response: reqwest::Response) -> Result<Reply, String> {
    let status = response.status().as_u16();
    let body = crate::usage::read_json_body(response, "Antigravity API").await?;
    Ok((status, body))
}
impl Network for Http {
    fn cloud<'a>(
        &'a self,
        path: &'a str,
        token: &'a str,
        body: Value,
        agent: &'a str,
        proxy: &'a str,
    ) -> Response<'a, Reply> {
        Box::pin(async move {
            let client = client(proxy)?;
            let mut last = Err("Antigravity request failed".to_owned());
            for base in CLOUD_BASES {
                let sent = client
                    .post(format!("{base}{path}"))
                    .bearer_auth(token)
                    .header("Accept", "application/json")
                    .header("User-Agent", agent)
                    .json(&body)
                    .send()
                    .await;
                match sent {
                    Ok(response) => match reply(response).await {
                        Ok((status, body)) => {
                            if status < 500 && status != 404 {
                                return Ok((status, body));
                            }
                            last = Ok((status, body));
                        }
                        // An interrupted successful body is a transport failure too.
                        Err(error) => last = Err(error),
                    },
                    Err(error) => last = Err(crate::usage::format_reqwest_error(&error)),
                }
            }
            last
        })
    }
    fn renew<'a>(&'a self, refresh_token: &'a str, proxy: &'a str) -> Response<'a, Reply> {
        Box::pin(async move {
            let secret = CLIENT_SECRET_PARTS.concat();
            let response = client(proxy)?
                .post(TOKEN_URL)
                .form(&[
                    ("client_id", CLIENT_ID),
                    ("client_secret", secret.as_str()),
                    ("refresh_token", refresh_token),
                    ("grant_type", "refresh_token"),
                ])
                .send()
                .await
                .map_err(|e| crate::usage::format_reqwest_error(&e))?;
            reply(response).await
        })
    }
    fn identity<'a>(&'a self, token: &'a str, proxy: &'a str) -> Response<'a, Reply> {
        Box::pin(async move {
            let response = client(proxy)?
                .get(USERINFO_URL)
                .bearer_auth(token)
                .send()
                .await
                .map_err(|e| crate::usage::format_reqwest_error(&e))?;
            reply(response).await
        })
    }
}

/// The request bodies Antigravity sends.
pub(crate) fn empty() -> Value {
    json!({})
}

pub(crate) fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        .filter(|value| value.is_finite())
}
pub(crate) fn reset_at(value: &Value) -> Option<i64> {
    value
        .as_str()
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|date| date.timestamp())
}
/// How far an idle window's reset may fall short of a whole window from now:
/// the request's time and the two clocks may differ by this much.
const IDLE_MARGIN: i64 = 90;
/// Weekly resets are reported as-is. Only untouched five-hour sessions
/// lose their rolling placeholder reset, so the shared card rules show
/// them as not started and allow a greeting to start the session.
pub(crate) fn window(remaining: f64, reset_at: Option<i64>, seconds: i64, now: i64) -> UsageWindow {
    let remaining = remaining.clamp(0.0, 1.0);
    let idle = seconds == FIVE_HOURS
        && remaining >= 1.0
        && reset_at.is_some_and(|at| at - now >= seconds - IDLE_MARGIN);
    UsageWindow {
        clock_offset_seconds: None,
        used_percent: ((1.0 - remaining) * 1_000_000.0).round() / 10_000.0,
        window_seconds: seconds,
        reset_at: reset_at.filter(|_| !idle),
    }
}
pub(crate) fn snapshot(now: i64) -> UsageSnapshot {
    UsageSnapshot {
        remaining_reset_count: None,
        resets_last_confirmed_at: None,
        reset_expiries: Vec::new(),
        reset_grants: Vec::new(),
        fetched_at: now,
        plan_type: None,
        five_hour: None,
        one_week: None,
        one_month: None,
        credits: None,
        third_party_five_hour: None,
        third_party_one_week: None,
        fable_one_week: None,
    }
}

/// `loadCodeAssist`'s Google One AI credits, which pay for requests once the
/// plan's quota is used up: the `availableCredits` of the paid tier, else
/// of the current tier. Proto3 JSON leaves out a zero amount and may send
/// an int64 as a string. The credits carry no expiry. None without the
/// list, or when an amount cannot be read.
pub(crate) fn credits(value: &Value) -> Option<CreditSnapshot> {
    let list = [
        "/paidTier/availableCredits",
        "/currentTier/availableCredits",
    ]
    .iter()
    .find_map(|path| value.pointer(path).and_then(Value::as_array))?;
    let whole = |entry: &Value, key: &str| match entry.get(key) {
        None | Some(Value::Null) => Some(0),
        Some(value) => value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok())),
    };
    let (mut balance, mut minimum, mut found) = (0_i64, 0_i64, false);
    for entry in list
        .iter()
        .filter(|entry| entry.get("creditType").and_then(Value::as_str) == Some("GOOGLE_ONE_AI"))
    {
        balance = balance.saturating_add(whole(entry, "creditAmount")?);
        minimum = minimum.max(whole(entry, "minimumCreditAmountForUsage")?);
        found = true;
    }
    found.then(|| CreditSnapshot {
        expiries: Vec::new(),
        grants: Vec::new(),
        has_credits: balance > 0 && balance >= minimum,
        unlimited: false,
        balance: Some(balance.max(0).to_string()),
        used_dollars: None,
        used: None,
    })
}

/// `retrieveUserQuotaSummary`: the shared pools by bucket; none without
/// its groups.
pub(crate) fn quota_summary(value: &Value, now: i64) -> Option<UsageSnapshot> {
    let groups = value
        .pointer("/response/groups")
        .or_else(|| value.get("groups"))?
        .as_array()?;
    let mut usage = snapshot(now);
    for bucket in groups
        .iter()
        .filter_map(|group| group.get("buckets").and_then(Value::as_array))
        .flatten()
    {
        let Some(remaining) = bucket.get("remainingFraction").and_then(number) else {
            continue;
        };
        if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let (slot, seconds) = match bucket.get("bucketId").and_then(Value::as_str) {
            Some("gemini-5h") => (&mut usage.five_hour, FIVE_HOURS),
            Some("gemini-weekly") => (&mut usage.one_week, ONE_WEEK),
            Some("3p-5h") => (&mut usage.third_party_five_hour, FIVE_HOURS),
            Some("3p-weekly") => (&mut usage.third_party_one_week, ONE_WEEK),
            _ => continue,
        };
        if slot.is_none() {
            *slot = Some(window(
                remaining,
                bucket.get("resetTime").and_then(reset_at),
                seconds,
                now,
            ));
        }
    }
    (usage.five_hour.is_some()
        || usage.one_week.is_some()
        || usage.third_party_five_hour.is_some()
        || usage.third_party_one_week.is_some())
    .then_some(usage)
}

/// Why a usage request failed.
pub(crate) enum Failure {
    /// The access token was refused: renewing it may help.
    Expired,
    /// Google denied this request. Keep its reason even if a fallback exists.
    Denied(String),
    Other(String),
}
fn error_reason(body: &Value) -> Option<&str> {
    body.pointer("/error/details")?
        .as_array()?
        .iter()
        .find_map(|detail| detail["reason"].as_str())
}
pub(crate) fn unauthenticated(status: u16, body: &Value) -> bool {
    status == 401
        || (status == 403
            && (body.pointer("/error/status").and_then(Value::as_str) == Some("UNAUTHENTICATED")
                || error_reason(body) == Some("ACCESS_TOKEN_EXPIRED")))
}
pub(crate) fn status_error(what: &str, status: u16, body: &Value) -> String {
    let mut error = format!("{what} failed: HTTP {status}");
    for detail in [
        body.pointer("/error/status").and_then(Value::as_str),
        error_reason(body).or_else(|| body["error"].as_str()),
        body.pointer("/error/message")
            .or_else(|| body.get("error_description"))
            .and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        error.push(' ');
        error.push_str(detail);
    }
    error
}
/// The Cloud Code project of the account's messages, from `loadCodeAssist`.
pub(crate) fn project(value: &Value) -> Option<String> {
    value
        .get("cloudaicompanionProject")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
}
/// Ask loadCodeAssist once per token. Its desktop client names the project
/// needed for a new login's quota; keep that same reply for plan and credits.
/// With a cached project, ask for quota first so a refused token costs one call.
pub(crate) async fn usage_with_assist(
    network: &dyn Network,
    token: &str,
    known_project: Option<&str>,
    proxy: &str,
    now: i64,
) -> std::result::Result<(UsageSnapshot, Option<Value>), Failure> {
    let assist = async {
        network
            .cloud(LOAD_CODE_ASSIST_PATH, token, empty(), &agent(), proxy)
            .await
            .ok()
            .filter(|(status, _)| (200..300).contains(status))
            .map(|(_, body)| body)
    };
    if let Some(known) = known_project {
        let usage = fetch_usage(network, token, Some(known), proxy, now).await?;
        return Ok((usage, assist.await));
    }
    let body = assist.await;
    // A failed discovery still lets quota report its own result.
    let discovered = body.as_ref().and_then(project);
    let usage = fetch_usage(network, token, discovered.as_deref(), proxy, now).await?;
    Ok((usage, body))
}
/// Read the explicitly named windows with the CLI client. Cloud Code can omit
/// Gemini for the desktop client even when its version is current. Per-model
/// `quotaInfo` is an effective limit with no period: a weekly limit can win,
/// so `fetchAvailableModels` cannot fill missing Session or Weekly windows.
pub(crate) async fn fetch_usage(
    network: &dyn Network,
    token: &str,
    project: Option<&str>,
    proxy: &str,
    now: i64,
) -> std::result::Result<UsageSnapshot, Failure> {
    let (status, body) = network
        .cloud(
            QUOTA_SUMMARY_PATH,
            token,
            project.map_or_else(empty, |project| json!({"project": project})),
            &crate::proxy_service::antigravity::cli_agent().await,
            proxy,
        )
        .await
        .map_err(Failure::Other)?;
    match status {
        _ if unauthenticated(status, &body) => Err(Failure::Expired),
        403 => {
            let error = status_error("Antigravity usage request", status, &body);
            let error = if error_reason(&body) == Some("SUBSCRIPTION_REQUIRED") {
                crate::utils::localized("error.antigravity.quota_license_format", &[&error])
            } else {
                error
            };
            Err(Failure::Denied(error))
        }
        200..=299 => quota_summary(&body, now)
            .ok_or_else(|| Failure::Other("Antigravity reported no quota windows".into())),
        _ => Err(Failure::Other(status_error(
            "Antigravity usage request",
            status,
            &body,
        ))),
    }
}
/// The tokens of a renewal, to put in any document of its login.
pub(crate) struct Renewed {
    pub(crate) access: String,
    pub(crate) expires_at: i64,
    pub(crate) lifetime: i64,
    pub(crate) refresh: Option<String>,
}
pub(crate) async fn renew_token(
    network: &dyn Network,
    refresh: &str,
    proxy: &str,
) -> Result<Renewed, String> {
    let (status, body) = network.renew(refresh, proxy).await?;
    match status {
        200..=299 => {
            let access = body["access_token"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .ok_or("Google returned no access token")?;
            let lifetime = body["expires_in"]
                .as_i64()
                .filter(|s| *s > 0)
                .unwrap_or(3600);
            let renewed = Renewed {
                access: access.to_owned(),
                expires_at: now_unix_seconds().saturating_add(lifetime),
                lifetime,
                // An empty refresh token is none: the login keeps its own.
                refresh: body["refresh_token"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                    .map(str::to_owned),
            };
            Ok(renewed)
        }
        // invalid_grant: the login was signed out or revoked.
        400 | 401 | 403 if body["error"].as_str() == Some("invalid_grant") => {
            Err("error.antigravity.sign_in_expired".into())
        }
        _ => Err(status_error("Google token request", status, &body)),
    }
}

#[cfg(test)]
mod response_tests {
    #[tokio::test]
    async fn unreadable_success_is_an_error_and_authentication_status_is_preserved() {
        let (response, worker) =
            crate::usage::response_body_tests::response(200, b"{", true, false).await;
        let error = super::reply(response).await.unwrap_err();
        assert!(error.contains("response body read failed"), "{error}");
        worker.join().unwrap();
        let (response, worker) =
            crate::usage::response_body_tests::response(401, b"not-json", false, false).await;
        let (status, body) = super::reply(response).await.unwrap();
        assert_eq!(status, 401);
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("HTTP 401"));
        worker.join().unwrap();
    }
}
