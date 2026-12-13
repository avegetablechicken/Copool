//! The Codex pool's CLIProxyAPI credentials: their usage, asked of ChatGPT
//! as the pool asks for its own accounts' and read the same way, their idle
//! windows confirmed and their reset credits read as theirs are.
use crate::{
    cliproxyapi::{Relay, TOKEN},
    models::UsageSnapshot,
    provider_accounts::Account,
    utils::now_unix_seconds,
};

pub(crate) async fn usage(relay: &Relay<'_>, account: &Account) -> Result<UsageSnapshot, String> {
    // CLIProxyAPI reaches ChatGPT itself, never through Copool's
    // `chatgpt_base_url`.
    let url = crate::usage::usage_urls(&crate::usage::chatgpt_base_origin(None))
        .into_iter()
        .next()
        .ok_or("No ChatGPT usage URL")?;
    let bearer = format!("Bearer {TOKEN}");
    let mut headers = vec![
        ("Authorization", bearer.as_str()),
        ("Accept", "application/json"),
    ];
    if let Some(id) = account.account_id.as_deref() {
        headers.push(("ChatGPT-Account-Id", id));
    }
    let with = |own: &[(&'static str, &'static str)]| {
        let mut all = headers.clone();
        all.extend_from_slice(own);
        all
    };
    let reading = with(&[("User-Agent", "codex-tools-swift/0.1")]);
    let reply = relay.send("GET", &url, &reading, None).await?;
    // As the other pools' credentials: a refused token is a sign-in to
    // renew at CLIProxyAPI.
    if reply.status == 401 {
        return Err(crate::codex::SIGN_IN_EXPIRED.into());
    }
    if !(200..=299).contains(&reply.status) {
        let error = &reply.body["error"];
        let message = error["message"]
            .as_str()
            .or(error.as_str())
            .or(reply.body["detail"].as_str())
            .unwrap_or_default();
        return Err(format!(
            "ChatGPT usage request failed: HTTP {} {message}",
            reply.status
        )
        .trim()
        .to_owned());
    }
    // Each reading is as of its answer, as the pool's own are.
    let payload_account_id = reply
        .body
        .get("account_id")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let first = crate::usage::parse_payload(reply.body, now_unix_seconds())?;
    let confirmation = with(&[
        ("User-Agent", "codex-tools-swift/0.1"),
        ("Cache-Control", "no-cache"),
    ]);
    let confirm = || async {
        let reply = relay.send("GET", &url, &confirmation, None).await.ok()?;
        (200..=299).contains(&reply.status).then_some(())?;
        crate::usage::parse_payload(reply.body, now_unix_seconds()).ok()
    };
    let mut usage = crate::usage::confirm_idle_window(first, confirm).await;
    if let Some(reset_url) = crate::usage::reset_credits_url(&url) {
        let credits = with(&[("OpenAI-Beta", "codex-1"), ("originator", "Codex Desktop")]);
        if let Ok(reply) = relay.send("GET", &reset_url, &credits, None).await {
            if (200..=299).contains(&reply.status) {
                crate::usage::apply_reset_credits(&mut usage, &reply.body);
            }
        }
    }
    let resolved_account_id = account
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .or(payload_account_id.as_deref());
    if crate::usage::needs_credit_balance_details(&usage) {
        if let Some((balance_url, header_account_id)) = resolved_account_id
            .and_then(|id| crate::usage::remaining_balance_url(&url, id).map(|u| (u, id)))
        {
            let mut balance_headers: Vec<_> = reading
                .iter()
                .copied()
                .filter(|(name, _)| *name != "ChatGPT-Account-Id")
                .collect();
            balance_headers.push(("ChatGPT-Account-Id", header_account_id));
            if let Ok(reply) = relay
                .send("GET", &balance_url, &balance_headers, None)
                .await
            {
                if (200..=299).contains(&reply.status) {
                    let fetched_at = usage.fetched_at;
                    crate::usage::apply_credit_balance(&mut usage, &reply.body, fetched_at);
                }
            }
        }
    }
    Ok(usage)
}
