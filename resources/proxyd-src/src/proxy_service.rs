#[path = "antigravity_proxy.rs"]
pub(crate) mod antigravity;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;

use async_stream::stream;
use axum::body::Body;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::Method;
use axum::http::Response;
use axum::http::StatusCode;
use axum::http::Uri;
use axum::response::IntoResponse;
use axum::routing::any;
use axum::routing::get;
use axum::routing::post;
use axum::Json;
use axum::Router;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::auth::refresh_chatgpt_auth_tokens;
use crate::auth::write_active_codex_auth;
use crate::models::ApiProxyStatus;
use crate::models::Pool;
use crate::models::StoredAccount;
use crate::models::UsageSnapshot;
use crate::pool_login::ProxyLogin;
use crate::state::ApiProxyRuntimeHandle;
use crate::state::ApiProxyRuntimeSnapshot;
use crate::store::account_store_path_from_data_dir;
use crate::store::load_store_from_path;
use crate::store::save_store_to_path;
use crate::usage::fetch_usage_snapshot_from;
use crate::usage::{chatgpt_base_origin, resolve_chatgpt_base_origin};
use crate::utils::constant_time_eq;
use crate::utils::localized;
use crate::utils::now_unix_seconds;
use crate::utils::truncate_for_error;
use crate::utils::unlocalized;

const DEFAULT_PROXY_PORT: u16 = 8787;
const DEFAULT_PROXY_REQUEST_BODY_LIMIT_MIB: usize = 8;
const DEFAULT_PROXY_REQUEST_BODY_LIMIT_BYTES: usize =
    DEFAULT_PROXY_REQUEST_BODY_LIMIT_MIB * 1024 * 1024;
const PROXY_REQUEST_BODY_LIMIT_MIB_ENV_VAR: &str = "CODEX_TOOLS_PROXY_MAX_BODY_MIB";
const FALLBACK_CODEX_VERSION: &str = "0.177.4";
const UNSUPPORTED_RESPONSES_FORWARDING_KEYS: &[&str] = &[
    "prompt_cache_key",
    "prompt_cache_retention",
    "safety_identifier",
    "service_tier",
    "max_output_tokens",
    "temperature",
];
const SSE_DONE: &str = "data: [DONE]\n\n";
/// The reasoning efforts a listed model is also offered at, as an alias
/// (`GPT-6.2-Sol-High`), when the upstream reports the model supports them.
const REASONING_ALIAS_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
/// How long the upstream's model list is served before it is asked again.
const MODELS_TTL_SECONDS: i64 = 300;
const REQUEST_MODEL_MAPPINGS: &[(&str, &str)] = &[
    ("gpt-5-4", "gpt-5.4"),
    ("gpt-5.4", "gpt-5.4"),
    ("gpt5.4", "gpt-5.4"),
];
const ACTIVE_USAGE_REFRESH_INTERVAL_SECONDS: u64 = 10;
const FULL_USAGE_REFRESH_TICKS: u64 = 6;
/// The Claude usage endpoint answers HTTP 429 to frequent requests: every
/// account is asked as often as the app's own rounds ask.
const CLAUDE_USAGE_REFRESH_INTERVAL_SECONDS: u64 = 300;
/// A future that answers a candidate's renewal from outside the engine.
pub(crate) type RenewCandidate = Arc<
    dyn Fn(
            String,
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub(crate) struct ProxyStorageContext {
    /// The pool whose accounts the proxy serves, and whose API it offers.
    pub(crate) pool: Pool,
    /// The proxy's API key file in `data_dir`.
    pub(crate) key_file: &'static str,
    /// Whether the candidates include the accounts of `accounts.json`, where
    /// renewals and usage are then stored.
    pub(crate) read_store: bool,
    remote_renewal: Arc<tokio::sync::Mutex<()>>,
    /// Whether the proxy refreshes its accounts' usage itself.
    pub(crate) refresh_usage: bool,
    /// Renews a candidate's login where the pool keeps it, returning the
    /// login now kept; without, the engine renews into `accounts.json`.
    pub(crate) renew_candidate: Option<RenewCandidate>,
    pub(crate) data_dir: PathBuf,
    pub(crate) store_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) sync_active_auth_on_refresh: bool,
    pub(crate) prefer_local_selection: bool,
    pub(crate) active_auth_path: Option<PathBuf>,
    pub(crate) upstream_base_url: Option<String>,
    /// A login renewed from the first one (id, from, renewed), once stored.
    pub(crate) on_auth_refreshed:
        Option<Arc<dyn Fn(&str, &Value, &Value) -> Result<(), String> + Send + Sync>>,
    pub(crate) account_proxy: Option<Arc<dyn Fn() -> Result<String, String> + Send + Sync>>,
    pub(crate) provider_candidates:
        Option<Arc<dyn Fn() -> Result<Vec<StoredAccount>, String> + Send + Sync>>,
    pub(crate) on_selected: Option<
        Arc<
            dyn Fn(
                    String,
                    Value,
                ) -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<(), String>> + Send>,
                > + Send
                + Sync,
        >,
    >,
}

#[derive(Clone)]
struct ProxyCandidate {
    /// The pool whose account it is, which ranks its plan.
    pool: Pool,
    is_preferred_current: bool,
    id: String,
    label: String,
    account_id: String,
    access_token: String,
    auth_json: Value,
    proxy_url: String,
    plan_type: Option<String>,
    added_at: i64,
    usage: Option<UsageSnapshot>,
    /// The account's renewal choice allows renewing its tokens.
    renews: bool,
}

#[derive(Clone)]
struct ProxyContext {
    storage: ProxyStorageContext,
    api_key: Arc<RwLock<String>>,
    upstream_base_url: String,
    client: reqwest::Client,
    shared: Arc<tokio::sync::Mutex<ApiProxyRuntimeSnapshot>>,
    antigravity_models: antigravity::Catalog,
    /// The model list last fetched from the upstream.
    models: Arc<tokio::sync::Mutex<Option<FetchedModels>>>,
}

/// The models the upstream listed for a client version, as clients see them.
struct FetchedModels {
    client_version: String,
    fetched_at: i64,
    ids: Vec<String>,
}

struct ApiProxyHandleState {
    pool: Pool,
    port: u16,
    api_key: Arc<RwLock<String>>,
    task_finished: bool,
    shared: Arc<tokio::sync::Mutex<ApiProxyRuntimeSnapshot>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RetryFailureCategory {
    QuotaExceeded,
    RateLimited,
    ModelRestricted,
    Authentication,
    Permission,
}

struct RetryFailureInfo {
    category: RetryFailureCategory,
    detail: String,
}

#[derive(Default)]
struct SseDecoder {
    buffer: Vec<u8>,
}

#[derive(Debug, Clone)]
struct SseEvent {
    event: Option<String>,
    data: String,
}

#[derive(Default)]
struct CompletedResponseAccumulator {
    output_items: BTreeMap<u64, Value>,
}

impl CompletedResponseAccumulator {
    fn observe(&mut self, event: &SseEvent) {
        let Ok(parsed) = serde_json::from_str::<Value>(&event.data) else {
            return;
        };
        if parsed.get("type").and_then(Value::as_str) != Some("response.output_item.done") {
            return;
        }

        let Some(item) = parsed.get("item").cloned() else {
            return;
        };
        let index = parsed
            .get("output_index")
            .and_then(Value::as_u64)
            .unwrap_or(self.output_items.len() as u64);
        self.output_items.insert(index, item);
    }

    fn finalize_response(&self, response: Value) -> Value {
        if !response_output_is_empty(&response) || self.output_items.is_empty() {
            return response;
        }

        let mut response_object = response.as_object().cloned().unwrap_or_default();
        response_object.insert(
            "output".to_string(),
            Value::Array(self.output_items.values().cloned().collect()),
        );
        Value::Object(response_object)
    }
}

struct ChatStreamState {
    response_id: String,
    created_at: i64,
    model: String,
    /// The response's function calls, in the order of their chat `index`.
    tool_calls: Vec<ChatToolCall>,
}

/// A function call of the response being streamed: the keys its events
/// name it by, and what has been sent of it.
struct ChatToolCall {
    output_index: Option<u64>,
    item_id: Option<String>,
    received_arguments_delta: bool,
    /// Announced when it was added, and not done yet.
    open: bool,
}

impl ChatStreamState {
    /// The chat index of the call an event names, by its `output_index`,
    /// then its `item_id`.
    fn tool_call_named_by(&self, event: &Value) -> Option<usize> {
        let output_index = event.get("output_index").and_then(Value::as_u64);
        let item_id = event
            .get("item_id")
            .or_else(|| event.get("item").and_then(|item| item.get("id")))
            .and_then(Value::as_str);
        output_index
            .and_then(|wanted| {
                self.tool_calls
                    .iter()
                    .position(|call| call.output_index == Some(wanted))
            })
            .or_else(|| {
                item_id.and_then(|wanted| {
                    self.tool_calls
                        .iter()
                        .position(|call| call.item_id.as_deref() == Some(wanted))
                })
            })
    }

    /// The call an arguments event belongs to: the one it names, else the
    /// latest, as a stream of one call at a time need not name it.
    fn tool_call_for_arguments(&self, event: &Value) -> Option<usize> {
        self.tool_call_named_by(event)
            .or_else(|| self.tool_calls.len().checked_sub(1))
    }

    /// Adds the call an output item event carries; returns its chat index.
    fn add_tool_call(&mut self, event: &Value, open: bool) -> usize {
        self.tool_calls.push(ChatToolCall {
            output_index: event.get("output_index").and_then(Value::as_u64),
            item_id: event
                .get("item")
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            received_arguments_delta: false,
            open,
        });
        self.tool_calls.len() - 1
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientModelResolution {
    upstream_model: String,
    default_reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpstreamRouteFamily {
    Codex,
    General,
}

impl Default for ChatStreamState {
    fn default() -> Self {
        Self {
            response_id: String::new(),
            created_at: 0,
            model: String::new(),
            tool_calls: Vec::new(),
        }
    }
}

pub(crate) fn new_proxy_storage_context(
    data_dir: PathBuf,
    store_lock: Arc<tokio::sync::Mutex<()>>,
    sync_active_auth_on_refresh: bool,
) -> ProxyStorageContext {
    ProxyStorageContext {
        pool: Pool::Codex,
        key_file: "api-proxy.key",
        read_store: true,
        remote_renewal: Default::default(),
        refresh_usage: true,
        renew_candidate: None,
        data_dir,
        store_lock,
        sync_active_auth_on_refresh,
        prefer_local_selection: false,
        active_auth_path: None,
        upstream_base_url: None,
        on_auth_refreshed: None,
        account_proxy: None,
        provider_candidates: None,
        on_selected: None,
    }
}

pub(crate) async fn get_api_proxy_status_with_runtime(
    storage: &ProxyStorageContext,
    runtime_slot: &tokio::sync::Mutex<Option<ApiProxyRuntimeHandle>>,
) -> Result<ApiProxyStatus, String> {
    let handle_state = {
        let guard = runtime_slot.lock().await;
        guard.as_ref().map(snapshot_handle_state)
    };

    let shared = handle_state.as_ref().map(|state| state.shared.clone());
    let mut status = match handle_state {
        Some(handle_state) => status_from_handle_state(handle_state).await,
        None => stopped_status(read_persisted_api_proxy_key(storage).await?, None),
    };
    status.available_accounts = available_candidate_count(storage, shared).await;
    Ok(status)
}

/// SwiftNativeProxyRuntimeService.status: currentCandidates().count, which
/// leaves out accounts in a cooldown after the upstream refused them.
async fn available_candidate_count(
    storage: &ProxyStorageContext,
    shared: Option<Arc<tokio::sync::Mutex<ApiProxyRuntimeSnapshot>>>,
) -> i64 {
    let Ok(candidates) = load_proxy_candidates(storage).await else {
        return -1;
    };
    let now = now_unix_seconds();
    let cooldowns = match shared {
        Some(shared) => shared.lock().await.cooldown_until_by_account_id.clone(),
        None => Default::default(),
    };
    candidates
        .iter()
        .filter(|c| cooldowns.get(&c.id).is_none_or(|until| *until <= now))
        .count() as i64
}

pub(crate) async fn start_api_proxy_with_runtime(
    storage: &ProxyStorageContext,
    runtime_slot: &tokio::sync::Mutex<Option<ApiProxyRuntimeHandle>>,
    preferred_port: Option<u16>,
    bind_host: &str,
) -> Result<ApiProxyStatus, String> {
    let existing_handle = {
        let mut guard = runtime_slot.lock().await;
        if let Some(existing) = guard.as_ref() {
            if !existing.task.is_finished() {
                Some(snapshot_handle_state(existing))
            } else {
                guard.take();
                None
            }
        } else {
            None
        }
    };

    if let Some(existing_handle) = existing_handle {
        return Ok(status_from_handle_state(existing_handle).await);
    }

    let available_accounts = load_proxy_candidates(storage).await?;
    if available_accounts.is_empty() {
        return Err(localized("error.proxy_runtime.no_accounts_available", &[]));
    }

    let preferred_port = preferred_port.unwrap_or(DEFAULT_PROXY_PORT);
    let listener = TcpListener::bind((bind_host, preferred_port))
        .await
        .map_err(|error| {
            localized(
                "error.proxy_runtime.listen_failed_format",
                &[&preferred_port, &error],
            )
        })?;
    let port = listener
        .local_addr()
        .map_err(|error| localized("error.proxy_runtime.start_failed_format", &[&error]))?
        .port();
    let api_key = ensure_persisted_api_proxy_key(storage).await?;
    let shared_api_key = Arc::new(RwLock::new(api_key));

    // Accounts without their own proxy share this client: the system proxy.
    let client = crate::utils::with_account_proxy(
        reqwest::Client::builder()
            .user_agent("codex-tools-proxy/0.1")
            .timeout(std::time::Duration::from_secs(180)),
        "",
    )?
    .build()
    .map_err(|error| localized("error.proxy_runtime.start_failed_format", &[&error]))?;

    let shared = Arc::new(tokio::sync::Mutex::new(ApiProxyRuntimeSnapshot::default()));
    let context = Arc::new(ProxyContext {
        storage: storage.clone(),
        api_key: shared_api_key.clone(),
        upstream_base_url: storage.upstream_base_url.clone().unwrap_or_else(|| {
            match storage.pool {
                Pool::Antigravity => antigravity::CLOUD_BASE.into(),
                Pool::Codex => resolve_codex_upstream_base_url(),
                Pool::Claude => crate::claude_api::API_ROOT.into(),
                // Copool runs no proxy for Grok; nothing is forwarded there.
                Pool::Grok => String::new(),
            }
        }),
        client,
        shared: shared.clone(),
        antigravity_models: Default::default(),
        models: Default::default(),
    });
    let request_body_limit = resolve_proxy_request_body_limit_bytes();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let router = Router::new().route("/health", get(health_handler));
    let router = match storage.pool {
        Pool::Antigravity => router
            .route(
                "/antigravity/v1beta/models/:operation",
                post(antigravity::handle),
            )
            .route(
                "/antigravity/k/:key/:rpc",
                post(antigravity::handle_cloud_keyed),
            )
            .route("/antigravity/:rpc", post(antigravity::handle_cloud)),
        Pool::Codex => router
            .route("/v1/models", get(models_handler))
            .route("/v1/chat/completions", post(chat_completions_handler))
            .route("/v1/responses", post(responses_handler)),
        Pool::Claude => router
            .route("/anthropic/v1/messages", post(claude_messages_handler))
            .route(
                "/anthropic/v1/messages/count_tokens",
                post(claude_messages_handler),
            ),
        // Never started: Copool has no Grok proxy.
        Pool::Grok => router,
    };
    let router = router
        .fallback(any(unsupported_proxy_handler))
        .layer(DefaultBodyLimit::max(request_body_limit))
        .with_state(context.clone());

    let server_context = context.clone();
    let task = tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });

        if let Err(error) = server.await {
            let mut snapshot = server_context.shared.lock().await;
            snapshot.last_error = Some(localized("error.proxy_runtime.exited_format", &[&error]));
        }
    });
    let usage_refresh_context = context.clone();
    let usage_refresh_task = tokio::spawn(async move {
        run_usage_refresh_loop(usage_refresh_context).await;
    });

    let handle = ApiProxyRuntimeHandle {
        pool: storage.pool,
        port,
        api_key: shared_api_key,
        shutdown_tx: Some(shutdown_tx),
        task,
        usage_refresh_task,
        shared,
    };
    let status = status_from_handle_state(snapshot_handle_state(&handle)).await;

    let mut guard = runtime_slot.lock().await;
    *guard = Some(handle);

    Ok(status)
}

pub(crate) async fn stop_api_proxy_with_runtime(
    storage: &ProxyStorageContext,
    runtime_slot: &tokio::sync::Mutex<Option<ApiProxyRuntimeHandle>>,
) -> Result<ApiProxyStatus, String> {
    let handle = {
        let mut guard = runtime_slot.lock().await;
        guard.take()
    };

    let Some(mut handle) = handle else {
        return Ok(stopped_status(
            read_persisted_api_proxy_key(storage).await?,
            None,
        ));
    };

    if let Some(shutdown_tx) = handle.shutdown_tx.take() {
        let _ = shutdown_tx.send(());
    }
    handle.usage_refresh_task.abort();
    if tokio::time::timeout(std::time::Duration::from_secs(5), &mut handle.task)
        .await
        .is_err()
    {
        handle.task.abort();
        let _ = handle.task.await;
    }

    let snapshot = handle.shared.lock().await.clone();
    Ok(stopped_status(
        Some(read_current_api_key(&handle.api_key)),
        snapshot.last_error,
    ))
}

pub(crate) async fn refresh_api_proxy_key_with_runtime(
    storage: &ProxyStorageContext,
    runtime_slot: &tokio::sync::Mutex<Option<ApiProxyRuntimeHandle>>,
) -> Result<ApiProxyStatus, String> {
    let new_api_key = regenerate_persisted_api_proxy_key(storage).await?;

    let handle_state = {
        let guard = runtime_slot.lock().await;
        if let Some(handle) = guard.as_ref() {
            if let Ok(mut key_guard) = handle.api_key.write() {
                *key_guard = new_api_key.clone();
            }
            Some(snapshot_handle_state(handle))
        } else {
            None
        }
    };

    match handle_state {
        Some(handle_state) => Ok(status_from_handle_state(handle_state).await),
        None => Ok(stopped_status(Some(new_api_key), None)),
    }
}

async fn health_handler() -> impl IntoResponse {
    Json(json!({ "ok": true }))
}

/// The models the upstream serves, as Codex asks for them, with an alias
/// for each reasoning effort a model supports.
async fn models_handler(
    State(context): State<Arc<ProxyContext>>,
    headers: HeaderMap,
) -> Response<Body> {
    if let Some(response) = ensure_authorized(&headers, &context) {
        return response;
    }
    let ids = match listed_models(&context, &headers).await {
        Ok(ids) => ids,
        Err(error) => return json_error_response(StatusCode::BAD_GATEWAY, &error),
    };
    Json(json!({
        "object": "list",
        "data": ids
            .iter()
            .map(|model| {
                json!({
                    "id": model,
                    "object": "model",
                    "created": 0,
                    "owned_by": "openai",
                })
            })
            .collect::<Vec<_>>(),
    }))
    .into_response()
}

/// The model list for the client's version: the one fetched within the
/// last minutes, else the upstream's now, else the last the upstream gave.
async fn listed_models(context: &ProxyContext, headers: &HeaderMap) -> Result<Vec<String>, String> {
    let (user_agent, version) = codex_client(headers).await;
    let mut cached = context.models.lock().await;
    if let Some(models) = cached.as_ref().filter(|m| {
        m.client_version == version && now_unix_seconds() - m.fetched_at < MODELS_TTL_SECONDS
    }) {
        return Ok(models.ids.clone());
    }
    match fetch_upstream_models(context, &user_agent, version).await {
        Ok(ids) => {
            *cached = Some(FetchedModels {
                client_version: version.to_owned(),
                fetched_at: now_unix_seconds(),
                ids: ids.clone(),
            });
            Ok(ids)
        }
        Err(error) => cached.as_ref().map(|m| m.ids.clone()).ok_or(error),
    }
}

/// Asks the accounts in routing order for the upstream's models, as Codex
/// does with its own login; a login the upstream refuses is renewed once.
/// The listing selects no account.
async fn fetch_upstream_models(
    context: &ProxyContext,
    user_agent: &str,
    version: &str,
) -> Result<Vec<String>, String> {
    let candidates = load_proxy_candidates(&context.storage).await?;
    let candidates = order_proxy_candidates_for_runtime(context, candidates).await;
    if candidates.is_empty() {
        return Err("No authorized account is available for proxying.".into());
    }
    let mut errors = Vec::new();
    for mut candidate in candidates {
        let mut did_refresh = false;
        loop {
            let (status, body) =
                match request_models(context, &candidate, user_agent, version).await {
                    Ok(answer) => answer,
                    Err(error) => {
                        errors.push(format!("{}: {error}", candidate.label));
                        break;
                    }
                };
            if status.is_success() {
                match serde_json::from_slice::<Value>(&body)
                    .ok()
                    .map(|listed| client_models(&listed))
                {
                    Some(ids) if !ids.is_empty() => return Ok(ids),
                    _ => errors.push(format!(
                        "{}: the upstream listed no models",
                        candidate.label
                    )),
                }
                break;
            }
            if candidate.auth_json.get("copoolProvider").is_none()
                && !did_refresh
                && should_retry_with_token_refresh(status, &body)
            {
                match refresh_proxy_candidate_auth(&context.storage, &candidate).await {
                    Ok(refreshed) => {
                        candidate = refreshed;
                        did_refresh = true;
                        continue;
                    }
                    Err(error) => {
                        errors.push(format!(
                            "{}: failed to refresh the login: {}",
                            candidate.label,
                            unlocalized(&error)
                        ));
                        break;
                    }
                }
            }
            errors.push(format!(
                "{}: HTTP {} {}",
                candidate.label,
                status.as_u16(),
                extract_error_signals(&body).brief
            ));
            break;
        }
    }
    Err(errors.into_iter().take(3).collect::<Vec<_>>().join(" | "))
}

/// One account's model list: the Codex endpoint's with a login, a Sub2api
/// gateway's with its key.
async fn request_models(
    context: &ProxyContext,
    candidate: &ProxyCandidate,
    user_agent: &str,
    version: &str,
) -> Result<(StatusCode, Bytes), String> {
    let provider = candidate.auth_json.get("copoolProvider");
    let base = match provider.and_then(|p| p["baseUrl"].as_str()) {
        Some(base) => base.to_owned(),
        None => resolve_upstream_base_url(&context.upstream_base_url, UpstreamRouteFamily::Codex),
    };
    let client = candidate_client(context, candidate)?;
    let account_id = provider.is_none().then_some(candidate.account_id.as_str());
    let response = codex_models_request(
        &client,
        &base,
        &candidate.access_token,
        account_id,
        user_agent,
        version,
    )
    .send()
    .await
    .map_err(|error| format!("Codex models request failed {base}/models: {error}"))?;
    let status = response.status();
    Ok((status, read_capped(response, 8 * 1024 * 1024).await?))
}

/// The client's names for an upstream model list. Codex's endpoint lists
/// the models its picker shows, by priority, each with the reasoning
/// efforts it supports; a gateway's OpenAI list is taken as it is.
fn client_models(listed: &Value) -> Vec<String> {
    if let Some(models) = listed["models"].as_array() {
        let mut shown = models
            .iter()
            .filter(|m| m["visibility"].as_str().unwrap_or("list") == "list")
            .filter(|m| m["supported_in_api"].as_bool() != Some(false))
            .filter_map(|m| Some((m["slug"].as_str()?, m)))
            .collect::<Vec<_>>();
        shown.sort_by_key(|(_, m)| m["priority"].as_i64().unwrap_or(i64::MAX));
        let mut ids = Vec::new();
        for (slug, model) in shown {
            let name = client_display_model_name(slug);
            let efforts = model["supported_reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|level| level["effort"].as_str())
                .filter(|effort| REASONING_ALIAS_EFFORTS.contains(effort))
                .map(|effort| format!("{name}-{}", display_segment(effort)))
                .collect::<Vec<_>>();
            ids.push(name);
            ids.extend(efforts);
        }
        return ids;
    }
    listed["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str())
        .map(normalize_model_for_client)
        .collect()
}

async fn chat_completions_handler(
    State(context): State<Arc<ProxyContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    if let Some(response) = ensure_authorized(&headers, &context) {
        return response;
    }

    let request_json = match parse_json_request(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };

    let (upstream_payload, downstream_stream) =
        match convert_openai_chat_request_to_codex(&request_json) {
            Ok(value) => value,
            Err(message) => return invalid_request_response(&message),
        };

    let upstream =
        match send_over_candidates(&context, &headers, &Outbound::Codex(&upstream_payload)).await {
            Ok(value) => value,
            Err(response) => return response,
        };

    let (candidate, upstream_response) = upstream;
    update_proxy_target(&context, &candidate).await;

    if downstream_stream {
        build_chat_streaming_response(upstream_response)
    } else {
        let upstream_headers = upstream_response.headers().clone();
        let upstream_body = match upstream_response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                let message = format!("Failed to read the Codex upstream response: {error}");
                update_proxy_error(&context, Some(message.clone())).await;
                return json_error_response(StatusCode::BAD_GATEWAY, &message);
            }
        };

        let completed = match extract_completed_response_from_sse(&upstream_body) {
            Ok(value) => value,
            Err(message) => {
                update_proxy_error(&context, Some(message.clone())).await;
                return json_error_response(StatusCode::BAD_GATEWAY, &message);
            }
        };

        let body =
            match serde_json::to_vec(&convert_completed_response_to_chat_completion(&completed)) {
                Ok(bytes) => Bytes::from(bytes),
                Err(error) => {
                    let message = format!("Failed to serialize the chat response: {error}");
                    update_proxy_error(&context, Some(message.clone())).await;
                    return json_error_response(StatusCode::BAD_GATEWAY, &message);
                }
            };

        build_json_proxy_response(StatusCode::OK, &upstream_headers, body)
    }
}

async fn responses_handler(
    State(context): State<Arc<ProxyContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    if let Some(response) = ensure_authorized(&headers, &context) {
        return response;
    }

    let request_json = match parse_json_request(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };

    let (upstream_payload, downstream_stream) =
        match normalize_openai_responses_request(request_json) {
            Ok(value) => value,
            Err(message) => return invalid_request_response(&message),
        };

    let upstream =
        match send_over_candidates(&context, &headers, &Outbound::Codex(&upstream_payload)).await {
            Ok(value) => value,
            Err(response) => return response,
        };

    let (candidate, upstream_response) = upstream;
    update_proxy_target(&context, &candidate).await;

    if downstream_stream {
        build_passthrough_sse_response(upstream_response)
    } else {
        let upstream_headers = upstream_response.headers().clone();
        let upstream_body = match upstream_response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                let message = format!("Failed to read the Codex upstream response: {error}");
                update_proxy_error(&context, Some(message.clone())).await;
                return json_error_response(StatusCode::BAD_GATEWAY, &message);
            }
        };

        let completed = match extract_completed_response_from_sse(&upstream_body) {
            Ok(value) => value,
            Err(message) => {
                update_proxy_error(&context, Some(message.clone())).await;
                return json_error_response(StatusCode::BAD_GATEWAY, &message);
            }
        };

        let completed = rewrite_response_models_for_client(completed);
        let body = match serde_json::to_vec(&completed) {
            Ok(bytes) => Bytes::from(bytes),
            Err(error) => {
                let message = format!("Failed to serialize the responses response: {error}");
                update_proxy_error(&context, Some(message.clone())).await;
                return json_error_response(StatusCode::BAD_GATEWAY, &message);
            }
        };

        build_json_proxy_response(StatusCode::OK, &upstream_headers, body)
    }
}

/// Anthropic's Messages API, passed through to the Claude pool's accounts:
/// the request and the answer as they are, streamed or not.
async fn claude_messages_handler(
    State(context): State<Arc<ProxyContext>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response<Body> {
    if let Some(response) = ensure_authorized(&headers, &context) {
        return response;
    }
    if is_payload_oversized(&body, resolve_proxy_request_body_limit_bytes()) {
        return json_error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request body exceeds the configured limit",
        );
    }
    // The upstream's own path: the request's, without the proxy's base path.
    let path = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or(uri.path());
    let path = path.strip_prefix(Pool::Claude.base_path()).unwrap_or(path);
    let outbound = Outbound::Claude { path, body: &body };
    let (candidate, upstream) = match send_over_candidates(&context, &headers, &outbound).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    update_proxy_target(&context, &candidate).await;
    build_streamed_response(upstream)
}

async fn unsupported_proxy_handler(
    State(context): State<Arc<ProxyContext>>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response<Body> {
    if uri.path() == "/health" {
        return health_handler().await.into_response();
    }

    if let Some(response) = ensure_authorized(&headers, &context) {
        return response;
    }

    let supported = match context.storage.pool {
        Pool::Antigravity => {
            "POST /antigravity/v1beta/models/{model}:streamGenerateContent, :generateContent, or /antigravity/k/{key}/v1internal:{method}"
        }
        Pool::Codex => "GET /v1/models, POST /v1/chat/completions and POST /v1/responses",
        Pool::Claude => "POST /anthropic/v1/messages and POST /anthropic/v1/messages/count_tokens",
        Pool::Grok => "no requests",
    };
    json_error_response(
        StatusCode::NOT_FOUND,
        &format!(
            "This proxy supports only {supported}; received {method} {}",
            uri.path()
        ),
    )
}

fn ensure_authorized(headers: &HeaderMap, context: &ProxyContext) -> Option<Response<Body>> {
    let key = read_current_api_key(&context.api_key);
    let authorized = match context.storage.pool {
        Pool::Antigravity => headers
            .get("x-goog-api-key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|value| !key.is_empty() && constant_time_eq(value, &key)),
        Pool::Codex | Pool::Claude => is_authorized(headers, &key),
        Pool::Grok => false,
    };
    if authorized {
        None
    } else {
        Some(json_error_response(
            StatusCode::UNAUTHORIZED,
            "Invalid proxy api key.",
        ))
    }
}

fn parse_json_request(body: &Bytes) -> Result<Value, Response<Body>> {
    if is_payload_oversized(body, resolve_proxy_request_body_limit_bytes()) {
        return Err(json_error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request body exceeds the configured limit",
        ));
    }
    serde_json::from_slice::<Value>(body).map_err(|error| {
        invalid_request_response(&format!("The request body is not valid JSON: {error}"))
    })
}

fn invalid_request_response(message: &str) -> Response<Body> {
    let mut response = Json(json!({
        "error": {
            "message": message,
            "type": "invalid_request_error",
        }
    }))
    .into_response();
    *response.status_mut() = StatusCode::BAD_REQUEST;
    response
}

fn convert_openai_chat_request_to_codex(request: &Value) -> Result<(Value, bool), String> {
    let request_object = request
        .as_object()
        .ok_or_else(|| "The chat request must be a JSON object".to_string())?;

    // Cursor Agent may send Responses-style payloads to /v1/chat/completions.
    if request_object
        .get("messages")
        .and_then(Value::as_array)
        .is_none()
        && request_object.contains_key("input")
    {
        return normalize_openai_responses_request(request.clone());
    }

    let model_resolution = resolve_client_model(&required_string(request_object, "model")?)?;
    let model = model_resolution.upstream_model.clone();
    let messages = request_object
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "The chat request is missing the messages array".to_string())?;

    let downstream_stream = request_object
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut root = Map::new();
    root.insert("model".to_string(), Value::String(model.clone()));
    root.insert("stream".to_string(), Value::Bool(true));
    root.insert("store".to_string(), Value::Bool(false));
    root.insert("instructions".to_string(), Value::String(String::new()));
    root.insert(
        "parallel_tool_calls".to_string(),
        Value::Bool(
            request_object
                .get("parallel_tool_calls")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        ),
    );
    root.insert(
        "include".to_string(),
        Value::Array(vec![Value::String(
            "reasoning.encrypted_content".to_string(),
        )]),
    );
    root.insert(
        "reasoning".to_string(),
        merged_reasoning_for_upstream(
            request_object.get("reasoning").and_then(Value::as_object),
            request_object
                .get("reasoning_effort")
                .and_then(Value::as_str),
            model_resolution.default_reasoning_effort.as_deref(),
            Some(model.as_str()),
        ),
    );

    let mut input = Vec::new();
    for message in messages {
        let message_object = message
            .as_object()
            .ok_or_else(|| "Every item in the messages array must be an object".to_string())?;
        let role = required_string(message_object, "role")?;

        if role == "tool" {
            let tool_call_id = required_string(message_object, "tool_call_id")?;
            input.push(json!({
                "type": "function_call_output",
                "call_id": tool_call_id,
                "output": stringify_message_content(message_object.get("content")),
            }));
            continue;
        }

        let codex_role = match role.as_str() {
            "system" => "developer",
            "developer" => "developer",
            "assistant" => "assistant",
            _ => "user",
        };
        let mut content_parts = Vec::new();

        if let Some(content) = message_object.get("content") {
            content_parts.extend(convert_message_content_to_codex_parts(
                role.as_str(),
                content,
            ));
        }

        input.push(json!({
            "type": "message",
            "role": codex_role,
            "content": content_parts,
        }));

        if role == "assistant" {
            if let Some(tool_calls) = message_object.get("tool_calls").and_then(Value::as_array) {
                for tool_call in tool_calls {
                    let tool_call_object = match tool_call.as_object() {
                        Some(value) => value,
                        None => continue,
                    };
                    if tool_call_object
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("function")
                        != "function"
                    {
                        continue;
                    }

                    let function = match tool_call_object.get("function").and_then(Value::as_object)
                    {
                        Some(value) => value,
                        None => continue,
                    };
                    let name = function
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let arguments = stringify_json_field(function.get("arguments"));
                    let call_id = tool_call_object
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();

                    input.push(json!({
                        "type": "function_call",
                        "call_id": call_id,
                        "name": name,
                        "arguments": arguments,
                    }));
                }
            }
        }
    }
    root.insert("input".to_string(), Value::Array(input));

    if let Some(tools) = request_object.get("tools").and_then(Value::as_array) {
        let mut converted = Vec::new();
        for tool in tools {
            let tool_object = match tool.as_object() {
                Some(value) => value,
                None => continue,
            };
            match tool_object
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "function" => {
                    let Some(function) = tool_object.get("function").and_then(Value::as_object)
                    else {
                        continue;
                    };
                    let mut converted_tool = Map::new();
                    converted_tool
                        .insert("type".to_string(), Value::String("function".to_string()));
                    if let Some(name) = function.get("name").and_then(Value::as_str) {
                        converted_tool.insert("name".to_string(), Value::String(name.to_string()));
                    }
                    if let Some(description) = function.get("description") {
                        converted_tool.insert("description".to_string(), description.clone());
                    }
                    if let Some(parameters) = function.get("parameters") {
                        converted_tool.insert("parameters".to_string(), parameters.clone());
                    }
                    if let Some(strict) = function.get("strict") {
                        converted_tool.insert("strict".to_string(), strict.clone());
                    }
                    converted.push(Value::Object(converted_tool));
                }
                _ => converted.push(tool.clone()),
            }
        }

        if !converted.is_empty() {
            root.insert("tools".to_string(), Value::Array(converted));
        }
    }

    if let Some(tool_choice) = request_object.get("tool_choice") {
        root.insert("tool_choice".to_string(), tool_choice.clone());
    }

    if let Some(response_format) = request_object.get("response_format") {
        map_response_format(&mut root, response_format);
    }
    if let Some(text) = request_object.get("text") {
        map_text_settings(&mut root, text);
    }

    Ok((Value::Object(root), downstream_stream))
}

fn normalize_openai_responses_request(mut request: Value) -> Result<(Value, bool), String> {
    let object = request
        .as_object_mut()
        .ok_or_else(|| "The responses request must be a JSON object".to_string())?;

    let model_resolution = resolve_client_model(&required_string(object, "model")?)?;
    let model = model_resolution.upstream_model.clone();
    let downstream_stream = object
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    for key in UNSUPPORTED_RESPONSES_FORWARDING_KEYS {
        object.remove(*key);
    }
    object.insert("model".to_string(), Value::String(model));
    object.insert("stream".to_string(), Value::Bool(true));
    object.insert("store".to_string(), Value::Bool(false));
    if let Some(input) = object.get("input").cloned() {
        object.insert("input".to_string(), normalize_responses_input(input));
    }
    if !object.contains_key("instructions") {
        object.insert("instructions".to_string(), Value::String(String::new()));
    }
    if !object.contains_key("parallel_tool_calls") {
        object.insert("parallel_tool_calls".to_string(), Value::Bool(true));
    }

    let reasoning = object
        .entry("reasoning".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !reasoning.is_object() {
        *reasoning = Value::Object(Map::new());
    }
    if let Some(reasoning_object) = reasoning.as_object_mut() {
        let existing_effort = reasoning_object
            .get("effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if existing_effort.is_none() {
            let default_effort = model_resolution
                .default_reasoning_effort
                .as_deref()
                .unwrap_or("medium");
            reasoning_object.insert(
                "effort".to_string(),
                Value::String(default_effort.to_string()),
            );
        }
        if !reasoning_object.contains_key("summary") {
            reasoning_object.insert("summary".to_string(), Value::String("auto".to_string()));
        }
    }

    let include = object
        .entry("include".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !include.is_array() {
        *include = Value::Array(Vec::new());
    }
    if let Some(items) = include.as_array_mut() {
        let exists = items.iter().any(|value| {
            value
                .as_str()
                .map(|value| value == "reasoning.encrypted_content")
                .unwrap_or(false)
        });
        if !exists {
            items.push(Value::String("reasoning.encrypted_content".to_string()));
        }
    }

    Ok((request, downstream_stream))
}

fn normalize_responses_input(input: Value) -> Value {
    match input {
        Value::String(text) => Value::Array(vec![json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": text,
            }],
        })]),
        Value::Object(message) => {
            if let Some(role) = message.get("role").and_then(Value::as_str) {
                let codex_role = match role {
                    "system" | "developer" => "developer",
                    "assistant" => "assistant",
                    _ => "user",
                };
                let content = message
                    .get("content")
                    .map(|value| convert_message_content_to_codex_parts(role, value))
                    .unwrap_or_default();
                Value::Array(vec![json!({
                    "type": "message",
                    "role": codex_role,
                    "content": content,
                })])
            } else {
                Value::Object(message)
            }
        }
        other => other,
    }
}

fn map_client_model_to_upstream(model: &str) -> Result<String, String> {
    Ok(resolve_client_model(model)?.upstream_model)
}

fn resolve_client_model(model: &str) -> Result<ClientModelResolution, String> {
    let normalized = model.trim().to_lowercase();
    if let Some(alias_resolution) = resolve_reasoning_alias(&normalized)? {
        return Ok(alias_resolution);
    }

    if let Some(mapped) = remap_model_name(&normalized, REQUEST_MODEL_MAPPINGS) {
        return Ok(ClientModelResolution {
            upstream_model: mapped,
            default_reasoning_effort: None,
        });
    }

    Ok(ClientModelResolution {
        upstream_model: normalize_numeric_model_revision_if_needed(&normalized),
        default_reasoning_effort: None,
    })
}

fn resolve_reasoning_alias(model: &str) -> Result<Option<ClientModelResolution>, String> {
    for effort in ["low", "medium", "high", "xhigh"] {
        let suffix = format!("-{effort}");
        if let Some(base) = model.strip_suffix(&suffix) {
            if base.is_empty() {
                continue;
            }
            let base_resolution = resolve_client_model(base)?;
            return Ok(Some(ClientModelResolution {
                upstream_model: base_resolution.upstream_model,
                default_reasoning_effort: Some(effort.to_string()),
            }));
        }
    }

    Ok(None)
}

fn normalize_model_for_client(model: &str) -> String {
    client_display_model_name(model)
}

fn normalized_reasoning_summary(value: Option<&str>) -> String {
    let value = value.unwrap_or_default().trim().to_lowercase();
    if ["auto", "concise", "detailed"].contains(&value.as_str()) {
        value
    } else {
        "auto".into()
    }
}
fn normalized_reasoning_effort(value: Option<&str>, model: Option<&str>) -> String {
    let value = value.unwrap_or_default().trim().to_lowercase();
    let codex = model
        .is_some_and(|m| matches!(resolve_upstream_route_family(m), UpstreamRouteFamily::Codex));
    if ["low", "medium", "high", "xhigh"].contains(&value.as_str())
        || (!codex && ["none", "minimal"].contains(&value.as_str()))
    {
        value
    } else {
        default_reasoning_effort_for_upstream(model).into()
    }
}
fn merged_reasoning_for_upstream(
    existing: Option<&Map<String, Value>>,
    explicit_effort: Option<&str>,
    default_effort: Option<&str>,
    upstream_model: Option<&str>,
) -> Value {
    let mut merged = existing.cloned().unwrap_or_default();
    let effort = normalized_reasoning_effort(
        explicit_effort
            .or_else(|| {
                existing
                    .and_then(|v| v.get("effort"))
                    .and_then(Value::as_str)
            })
            .or(default_effort),
        upstream_model,
    );
    let summary = normalized_reasoning_summary(
        existing
            .and_then(|v| v.get("summary"))
            .and_then(Value::as_str),
    );
    merged.insert("effort".into(), effort.into());
    merged.insert("summary".into(), summary.into());
    merged.into()
}

fn default_reasoning_effort_for_upstream(upstream_model: Option<&str>) -> &'static str {
    let route_family = upstream_model
        .map(resolve_upstream_route_family)
        .unwrap_or(UpstreamRouteFamily::General);
    match route_family {
        UpstreamRouteFamily::Codex => "medium",
        UpstreamRouteFamily::General => "none",
    }
}

/// Codex models and every GPT generation from 5 on (`gpt-5.4`, `gpt5.4`,
/// `gpt-6-…`) are served by the Codex endpoint.
fn resolve_upstream_route_family(model: &str) -> UpstreamRouteFamily {
    let normalized = model.trim().to_lowercase();
    let generation = normalized
        .strip_prefix("gpt")
        .map(|rest| rest.trim_start_matches('-'))
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|digits| digits.parse::<u32>().ok());
    if normalized.contains("codex") || generation.is_some_and(|g| g >= 5) {
        UpstreamRouteFamily::Codex
    } else {
        UpstreamRouteFamily::General
    }
}

fn remap_model_name(model: &str, mappings: &[(&str, &str)]) -> Option<String> {
    for (from, to) in mappings {
        if model == *from {
            return Some((*to).to_string());
        }
        if let Some(rest) = model.strip_prefix(from) {
            if rest.starts_with('-') {
                return Some(format!("{to}{rest}"));
            }
        }
    }

    None
}

fn normalize_numeric_model_revision_if_needed(model: &str) -> String {
    if !model.starts_with("gpt-5-") {
        return model.to_string();
    }

    let suffix = &model["gpt-5-".len()..];
    let mut segments = suffix.splitn(2, '-');
    let revision = segments.next().unwrap_or_default();
    if revision.is_empty() || !revision.chars().all(|ch| ch.is_ascii_digit()) {
        return model.to_string();
    }

    let remaining = segments
        .next()
        .map(|value| format!("-{value}"))
        .unwrap_or_default();
    format!("gpt-5.{revision}{remaining}")
}

fn client_display_model_name(model: &str) -> String {
    let lowercased = model.trim().to_lowercase();
    let normalized = if lowercased == "gpt5.4" {
        "gpt-5.4".to_string()
    } else if let Some(rest) = lowercased.strip_prefix("gpt5.4-") {
        format!("gpt-5.4-{rest}")
    } else {
        lowercased
    };
    let parts = normalized.split('-').collect::<Vec<_>>();
    if parts.len() < 2 || parts[0] != "gpt" {
        return model.to_string();
    }

    let (version, suffix_start) =
        if parts.len() >= 3 && parts[1] == "5" && parts[2].chars().all(|ch| ch.is_ascii_digit()) {
            (format!("5.{}", parts[2]), 3)
        } else {
            (parts[1].to_string(), 2)
        };

    let mut display_parts = vec!["GPT".to_string(), version];
    display_parts.extend(
        parts
            .iter()
            .skip(suffix_start)
            .map(|segment| display_segment(segment)),
    );
    display_parts.join("-")
}

fn display_segment(segment: &str) -> String {
    if segment == "xhigh" {
        return "xHigh".to_string();
    }
    let mut chars = segment.chars();
    match chars.next() {
        Some(first) => format!(
            "{}{}",
            first.to_ascii_uppercase(),
            chars.as_str().to_ascii_lowercase()
        ),
        None => String::new(),
    }
}

fn rewrite_response_models_for_client(mut value: Value) -> Value {
    remap_model_fields_to_client(&mut value);
    value
}

fn remap_model_fields_to_client(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, item) in object.iter_mut() {
                if key == "model" {
                    if let Some(model) = item.as_str() {
                        *item = Value::String(normalize_model_for_client(model));
                    }
                    continue;
                }
                remap_model_fields_to_client(item);
            }
        }
        Value::Array(items) => {
            for item in items {
                remap_model_fields_to_client(item);
            }
        }
        _ => {}
    }
}

fn required_string(object: &Map<String, Value>, key: &str) -> Result<String, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| format!("Missing required field {key}"))
}

fn convert_message_content_to_codex_parts(role: &str, content: &Value) -> Vec<Value> {
    let text_type = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };

    match content {
        Value::String(text) => {
            if text.is_empty() {
                Vec::new()
            } else {
                vec![json!({
                    "type": text_type,
                    "text": text,
                })]
            }
        }
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                let Some(item_object) = item.as_object() else {
                    continue;
                };
                match item_object
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                {
                    "text" => {
                        if let Some(text) = item_object.get("text").and_then(Value::as_str) {
                            parts.push(json!({
                                "type": text_type,
                                "text": text,
                            }));
                        }
                    }
                    "image_url" if role == "user" || role == "developer" || role == "system" => {
                        if let Some(url) = item_object
                            .get("image_url")
                            .and_then(|value| value.get("url"))
                            .and_then(Value::as_str)
                        {
                            parts.push(json!({
                                "type": "input_image",
                                "image_url": url,
                            }));
                        }
                    }
                    "file" if role == "user" || role == "developer" || role == "system" => {
                        let Some(file_object) = item_object.get("file").and_then(Value::as_object)
                        else {
                            continue;
                        };
                        let mut file_part = Map::new();
                        file_part
                            .insert("type".to_string(), Value::String("input_file".to_string()));
                        if let Some(file_data) =
                            file_object.get("file_data").and_then(Value::as_str)
                        {
                            file_part.insert(
                                "file_data".to_string(),
                                Value::String(file_data.to_string()),
                            );
                        }
                        if let Some(file_id) = file_object.get("file_id").and_then(Value::as_str) {
                            file_part
                                .insert("file_id".to_string(), Value::String(file_id.to_string()));
                        }
                        if let Some(filename) = file_object.get("filename").and_then(Value::as_str)
                        {
                            file_part.insert(
                                "filename".to_string(),
                                Value::String(filename.to_string()),
                            );
                        }
                        parts.push(Value::Object(file_part));
                    }
                    _ => {}
                }
            }
            parts
        }
        _ => Vec::new(),
    }
}

fn stringify_message_content(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };

    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                item.as_object()
                    .and_then(|object| object.get("text"))
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn stringify_json_field(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
        None => String::new(),
    }
}

fn map_response_format(root: &mut Map<String, Value>, response_format: &Value) {
    let Some(response_format_object) = response_format.as_object() else {
        return;
    };
    let Some(format_type) = response_format_object.get("type").and_then(Value::as_str) else {
        return;
    };

    let text = root
        .entry("text".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !text.is_object() {
        *text = Value::Object(Map::new());
    }
    let Some(text_object) = text.as_object_mut() else {
        return;
    };
    let format = text_object
        .entry("format".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !format.is_object() {
        *format = Value::Object(Map::new());
    }
    let Some(format_object) = format.as_object_mut() else {
        return;
    };

    match format_type {
        "text" => {
            format_object.insert("type".to_string(), Value::String("text".to_string()));
        }
        "json_object" => {
            format_object.insert("type".to_string(), Value::String("json_object".to_string()));
        }
        "json_schema" => {
            format_object.insert("type".to_string(), Value::String("json_schema".to_string()));
            if let Some(schema_object) = response_format_object
                .get("json_schema")
                .and_then(Value::as_object)
            {
                if let Some(name) = schema_object.get("name") {
                    format_object.insert("name".to_string(), name.clone());
                }
                if let Some(strict) = schema_object.get("strict") {
                    format_object.insert("strict".to_string(), strict.clone());
                }
                if let Some(schema) = schema_object.get("schema") {
                    format_object.insert("schema".to_string(), schema.clone());
                }
            }
        }
        _ => {}
    }
}

fn map_text_settings(root: &mut Map<String, Value>, text: &Value) {
    let Some(text_value) = text.as_object() else {
        return;
    };
    let Some(verbosity) = text_value.get("verbosity") else {
        return;
    };

    let target = root
        .entry("text".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    if let Some(target_object) = target.as_object_mut() {
        target_object.insert("verbosity".to_string(), verbosity.clone());
    }
}

/// A request for the upstream: Codex's payload, or an Anthropic API request
/// passed through as it came.
enum Outbound<'a> {
    Codex(&'a Value),
    Antigravity(&'a antigravity::Generate),
    AntigravityCloud(&'a antigravity::CloudRequest),
    AntigravityCloudControl(&'a antigravity::CloudRequest),
    Claude { path: &'a str, body: &'a Bytes },
}

async fn send_over_candidates(
    context: &ProxyContext,
    headers: &HeaderMap,
    outbound: &Outbound<'_>,
) -> Result<(ProxyCandidate, reqwest::Response), Response<Body>> {
    let candidates = match load_proxy_candidates(&context.storage).await {
        Ok(items) if !items.is_empty() => items,
        Ok(_) => {
            return Err(json_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "No authorized account is available for proxying.",
            ));
        }
        Err(error) => {
            update_proxy_error(context, Some(error.clone())).await;
            return Err(json_error_response(StatusCode::BAD_GATEWAY, &error));
        }
    };
    let candidates = order_proxy_candidates_for_runtime(context, candidates).await;

    let mut attempt_errors = Vec::new();
    let mut retriable_failures = Vec::new();

    for mut candidate in candidates {
        let mut did_refresh = false;

        loop {
            let forwarded = match outbound {
                Outbound::Antigravity(generate) => {
                    antigravity::forward(context, &candidate, generate).await
                }
                Outbound::AntigravityCloud(request) => {
                    antigravity::forward_cloud(context, &candidate, request).await
                }
                Outbound::AntigravityCloudControl(request) => {
                    antigravity::forward_cloud_control(context, &candidate, request).await
                }
                Outbound::Codex(payload) => {
                    forward_codex_request_with_candidate(context, &candidate, headers, payload)
                        .await
                }
                Outbound::Claude { path, body } => {
                    forward_claude_request_with_candidate(context, &candidate, headers, path, body)
                        .await
                }
            };
            let upstream = match forwarded {
                Ok(response) => response,
                Err(error) => {
                    attempt_errors.push(format!("{}: {}", candidate.label, error));
                    break;
                }
            };

            let status = upstream.status();
            if status.is_success() {
                record_successful_candidate(context, &candidate).await;
                return Ok((candidate, upstream));
            }

            let upstream_headers = upstream.headers().clone();
            let upstream_body = match upstream.bytes().await {
                Ok(bytes) => bytes,
                Err(error) => {
                    attempt_errors.push(format!(
                        "{}: failed to read the upstream response: {}",
                        candidate.label, error
                    ));
                    break;
                }
            };

            if candidate.auth_json.get("copoolProvider").is_none()
                && !did_refresh
                && should_retry_with_token_refresh(status, &upstream_body)
            {
                match refresh_proxy_candidate_auth(&context.storage, &candidate).await {
                    Ok(refreshed_candidate) => {
                        candidate = refreshed_candidate;
                        did_refresh = true;
                        continue;
                    }
                    Err(error) => {
                        attempt_errors.push(format!(
                            "{}: failed to refresh the login: {}",
                            candidate.label,
                            unlocalized(&error)
                        ));
                        break;
                    }
                }
            }

            if let Some(failure) = classify_retriable_failure(status, &upstream_body) {
                // Only an account-scoped rejection parks the account. A request the
                // upstream rejects on its own terms (a model no account serves, a
                // malformed body) must still fail over, but cooling every candidate
                // down over it would stall the whole pool for minutes.
                if is_account_scoped_failure(status) {
                    mark_candidate_cooldown(context, &candidate, failure.category).await;
                }
                retriable_failures.push(failure);
                break;
            }

            let signals = extract_error_signals(&upstream_body);
            update_proxy_error(
                context,
                Some(format!("HTTP {}: {}", status.as_u16(), signals.brief)),
            )
            .await;
            return Err(build_proxy_response(
                status,
                &upstream_headers,
                upstream_body,
            ));
        }
    }

    let merged_error = if !retriable_failures.is_empty() && attempt_errors.is_empty() {
        build_retriable_failure_summary(&retriable_failures)
    } else if attempt_errors.is_empty() {
        "No proxy account is available".to_string()
    } else {
        let base = attempt_errors
            .into_iter()
            .take(3)
            .collect::<Vec<_>>()
            .join(" | ");
        if retriable_failures.is_empty() {
            base
        } else {
            format!(
                "{base} | {}",
                build_retriable_failure_summary(&retriable_failures)
            )
        }
    };

    update_proxy_error(context, Some(merged_error.clone())).await;
    Err(json_error_response(StatusCode::BAD_GATEWAY, &merged_error))
}

/// The model a greeting last completed with, per upstream.
static HELLO_MODELS: std::sync::Mutex<BTreeMap<String, HelloModel>> =
    std::sync::Mutex::new(BTreeMap::new());

#[derive(Clone, Debug, PartialEq, Eq)]
struct HelloModel {
    slug: String,
    effort: String,
}

/// Why a greeting failed: an expired login, a model the upstream no
/// longer serves, or anything else, which another model would meet too.
enum HelloFailure {
    Expired,
    Model(String),
    Other(String),
}

/// A bounded greeting on the selected subscription, independent of proxy
/// routing. It is said with the model the last one completed with; failing
/// that model, or without one, with the oldest mini or luna model the
/// upstream lists, the next one if the upstream no longer serves it.
pub(crate) async fn say_hi(base: &str, auth: &Value, proxy: &str) -> Result<(), String> {
    let auth = crate::pool_login::codex::extract_auth(auth)?;
    let version = local_codex_version().await;
    let user_agent = format!("codex_cli_rs/{version}");
    let client = crate::proxy_session::client(
        proxy,
        crate::proxy_session::Options {
            timeout: std::time::Duration::from_secs(60),
            user_agent: user_agent.clone(),
            ..Default::default()
        },
    )?;
    let upstream = resolve_upstream_base_url(base, UpstreamRouteFamily::Codex);
    let cached = HELLO_MODELS.lock().unwrap().get(&upstream).cloned();
    let expired = || Err("Provided authentication token is expired".to_owned());
    let mut errors = Vec::new();
    if let Some(model) = &cached {
        match greet(&client, &upstream, &auth, model).await {
            Ok(()) => return Ok(()),
            Err(HelloFailure::Expired) => return expired(),
            Err(HelloFailure::Other(error)) => return Err(error),
            Err(HelloFailure::Model(error)) => {
                forget_hello_model(&upstream, model);
                errors.push(error);
            }
        }
    }
    let response = codex_models_request(
        &client,
        &upstream,
        &auth.access_token,
        Some(&auth.account_id),
        &user_agent,
        version,
    )
    .send()
    .await
    .map_err(|e| format!("Codex greeting failed to list models: {e}"))?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return expired();
    }
    let body = read_capped(response, 8 * 1024 * 1024).await?;
    if !status.is_success() {
        let detail = extract_error_signals(&body).brief;
        return Err(format!(
            "Codex greeting failed to list models: HTTP {status}: {detail}"
        ));
    }
    let listed = serde_json::from_slice::<Value>(&body).unwrap_or_default();
    let models = hello_models(&listed)
        .into_iter()
        .filter(|m| cached.as_ref() != Some(m));
    for model in models {
        match greet(&client, &upstream, &auth, &model).await {
            Ok(()) => {
                HELLO_MODELS.lock().unwrap().insert(upstream, model);
                return Ok(());
            }
            Err(HelloFailure::Expired) => return expired(),
            Err(HelloFailure::Other(error)) => return Err(error),
            Err(HelloFailure::Model(error)) => errors.push(error),
        }
    }
    Err(if errors.is_empty() {
        "Codex greeting failed: the upstream lists no mini or luna model".into()
    } else {
        errors.join(" | ")
    })
}

/// Forgets the cached greeting model, unless a greeting meanwhile
/// completed with another.
fn forget_hello_model(upstream: &str, model: &HelloModel) {
    let mut cached = HELLO_MODELS.lock().unwrap();
    if cached.get(upstream) == Some(model) {
        cached.remove(upstream);
    }
}

/// The mini and luna models of an upstream list, the oldest version first,
/// each with the lowest reasoning effort it supports.
fn hello_models(listed: &Value) -> Vec<HelloModel> {
    let mut models = listed["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["supported_in_api"].as_bool() != Some(false))
        .filter_map(|m| {
            let slug = m["slug"].as_str()?;
            slug.split('-')
                .any(|part| matches!(part, "mini" | "luna"))
                .then_some((slug, m))
        })
        .collect::<Vec<_>>();
    // An unknown version goes last.
    models.sort_by_key(|(slug, _)| {
        slug.strip_prefix("gpt-")
            .and_then(|rest| rest.split('-').next())
            .and_then(|version| {
                version
                    .split('.')
                    .map(|n| n.parse::<u32>().ok())
                    .collect::<Option<Vec<_>>>()
            })
            .map_or((1, Vec::new()), |version| (0, version))
    });
    models
        .into_iter()
        .map(|(slug, m)| {
            let supported = m["supported_reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|level| level["effort"].as_str())
                .collect::<Vec<_>>();
            let effort = REASONING_ALIAS_EFFORTS
                .iter()
                .find(|effort| supported.is_empty() || supported.contains(effort))
                .copied()
                .unwrap_or("low");
            HelloModel {
                slug: slug.to_owned(),
                effort: effort.to_owned(),
            }
        })
        .collect()
}

/// Says hi with one model.
async fn greet(
    client: &reqwest::Client,
    upstream: &str,
    auth: &crate::models::ExtractedAuth,
    model: &HelloModel,
) -> Result<(), HelloFailure> {
    let failed = |detail: String| {
        let error = format!("Codex greeting with {} failed: {detail}", model.slug);
        if contains_model_restriction_signal(&detail.to_lowercase()) {
            HelloFailure::Model(error)
        } else {
            HelloFailure::Other(error)
        }
    };
    let (payload, _) = normalize_openai_responses_request(json!({
        "model": model.slug,
        "instructions": "Reply only with Hi.",
        "input": "Hi",
        "reasoning": {"effort": model.effort}
    }))
    .map_err(HelloFailure::Other)?;
    let response = client
        .post(format!("{upstream}/responses"))
        .bearer_auth(&auth.access_token)
        .header("ChatGPT-Account-Id", &auth.account_id)
        .header("Originator", "codex_cli_rs")
        .header("Version", local_codex_version().await)
        .header("Session_id", uuid::Uuid::new_v4().to_string())
        .header("Accept", "text/event-stream")
        .json(&payload)
        .send()
        .await
        .map_err(|e| HelloFailure::Other(format!("Codex greeting failed: {e}")))?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(HelloFailure::Expired);
    }
    let body = read_capped(response, 1024 * 1024)
        .await
        .map_err(HelloFailure::Other)?;
    if !status.is_success() {
        let detail = extract_error_signals(&body).brief;
        return Err(match failed(format!("HTTP {status}: {detail}")) {
            // A model the upstream cannot find is no longer served.
            HelloFailure::Other(error) if status == reqwest::StatusCode::NOT_FOUND => {
                HelloFailure::Model(error)
            }
            failure => failure,
        });
    }
    let reply = extract_completed_response_from_sse(&body).map_err(failed)?;
    if reply["status"] != "completed" {
        return Err(HelloFailure::Other(
            "Codex greeting did not complete".into(),
        ));
    }
    Ok(())
}

/// A response body read up to a limit.
async fn read_capped(mut response: reqwest::Response, limit: usize) -> Result<Bytes, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > limit {
            return Err(format!(
                "The upstream response exceeded {} MiB",
                limit / 1024 / 1024
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(body))
}

/// Codex's request for the models an upstream serves its version, with a
/// login (its workspace given) or a gateway's key.
fn codex_models_request(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    account_id: Option<&str>,
    user_agent: &str,
    version: &str,
) -> reqwest::RequestBuilder {
    let mut request = client
        .get(format!("{}/models", base.trim_end_matches('/')))
        .query(&[("client_version", version)])
        .bearer_auth(token)
        .header("Accept", "application/json")
        .header("Originator", "codex_cli_rs")
        .header("Version", version)
        .header("User-Agent", user_agent)
        .timeout(std::time::Duration::from_secs(30));
    if let Some(account_id) = account_id {
        request = request.header("ChatGPT-Account-Id", account_id);
    }
    request
}

async fn forward_codex_request_with_candidate(
    context: &ProxyContext,
    candidate: &ProxyCandidate,
    headers: &HeaderMap,
    payload: &Value,
) -> Result<reqwest::Response, String> {
    let family = resolve_upstream_route_family(
        payload
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let provider = candidate.auth_json.get("copoolProvider");
    let upstream_url = if let Some(base) = provider.and_then(|p| p["baseUrl"].as_str()) {
        format!("{}/responses", base.trim_end_matches('/'))
    } else {
        format!(
            "{}/responses",
            resolve_upstream_base_url(&context.upstream_base_url, family)
        )
    };
    let session_id = headers
        .get("session_id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let (user_agent, version) = codex_client(headers).await;
    let originator = headers
        .get("originator")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("codex_cli_rs");

    let serialized = serde_json::to_vec(payload)
        .map_err(|error| format!("Failed to serialize the upstream request: {error}"))?;

    let client = candidate_client(context, candidate)?;
    let mut request = client
        .post(&upstream_url)
        .header(
            "Authorization",
            format!("Bearer {}", candidate.access_token),
        )
        .header("Accept", "text/event-stream")
        .header("Content-Type", "application/json")
        .header("Originator", originator)
        .header("Version", version)
        .header("Session_id", session_id)
        .header("User-Agent", user_agent)
        .header("Connection", "Keep-Alive")
        .body(serialized);
    if provider.is_none() {
        request = request.header("ChatGPT-Account-Id", &candidate.account_id);
    }
    request
        .send()
        .await
        .map_err(|error| format!("Codex upstream request failed {upstream_url}: {error}"))
}

/// Request headers not passed on: the client's credential for the proxy,
/// and those of its own connection.
fn forwards_request_header(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "authorization"
            | "x-api-key"
            | "content-length"
            | "connection"
            | "transfer-encoding"
            | "accept-encoding"
            | "proxy-authorization"
    )
}

/// Sends an Anthropic API request with a Claude account's login, or to a
/// Sub2api provider's gateway with its key.
async fn forward_claude_request_with_candidate(
    context: &ProxyContext,
    candidate: &ProxyCandidate,
    headers: &HeaderMap,
    path: &str,
    body: &Bytes,
) -> Result<reqwest::Response, String> {
    let provider = candidate.auth_json.get("copoolProvider");
    let base = provider
        .and_then(|p| p["baseUrl"].as_str())
        .unwrap_or(&context.upstream_base_url);
    let upstream_url = format!("{}{path}", base.trim_end_matches('/'));
    let client = candidate_client(context, candidate)?;
    let mut request = client.post(&upstream_url).body(body.clone());
    for (name, value) in headers {
        if forwards_request_header(name.as_str()) && name.as_str() != "anthropic-beta" {
            request = request.header(name, value);
        }
    }
    let betas = headers
        .get_all("anthropic-beta")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let mut betas: Vec<String> = betas.collect();
    match provider {
        Some(provider) if provider["authHeader"] == "x-api-key" => {
            request = request.header("x-api-key", &candidate.access_token);
        }
        Some(_) => request = request.bearer_auth(&candidate.access_token),
        None => {
            // A subscription login is accepted on the API with its beta.
            request = request.bearer_auth(&candidate.access_token);
            if !betas.iter().any(|b| b == crate::claude_api::OAUTH_BETA) {
                betas.push(crate::claude_api::OAUTH_BETA.into());
            }
        }
    }
    if !betas.is_empty() {
        request = request.header("anthropic-beta", betas.join(","));
    }
    request
        .send()
        .await
        .map_err(|error| format!("Claude upstream request failed {upstream_url}: {error}"))
}

/// The client for a candidate: the shared one, or one through its proxy.
fn candidate_client(
    context: &ProxyContext,
    candidate: &ProxyCandidate,
) -> Result<reqwest::Client, String> {
    let provider = candidate.auth_json.get("copoolProvider");
    let insecure = provider.is_some_and(|p| p["allowInsecureTLS"] == true);
    // A redirect to another host drops Authorization but would carry a key
    // sent in x-api-key (or Antigravity's x-goog-api-key) there.
    let follow_redirects = context.storage.pool != Pool::Antigravity
        && provider.is_none_or(|p| p["authHeader"] != "x-api-key");
    if candidate.proxy_url.trim().is_empty() && !insecure && follow_redirects {
        return Ok(context.client.clone());
    }
    // Cached per proxy, so a shared account proxy keeps its connections.
    crate::proxy_session::client(
        &candidate.proxy_url,
        crate::proxy_session::Options {
            timeout: std::time::Duration::from_secs(180),
            user_agent: "codex-tools-proxy/0.1".into(),
            insecure,
            follow_redirects,
        },
    )
}

// Probe only when a request needs a default. Share the result across pools
// and retries, including when the CLI is absent or unresponsive.
async fn local_codex_version() -> &'static str {
    static VERSION: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();
    VERSION
        .get_or_init(|| async {
            let output = crate::client_versions::probe("codex").await;
            let stdout = output.as_ref().map(|(_, text)| text.as_str());
            codex_version_or_default(stdout).to_owned()
        })
        .await
}

fn codex_version_or_default(stdout: Option<&str>) -> &str {
    stdout
        .and_then(|text| {
            text.lines().find_map(|line| {
                let mut words = line.split_whitespace();
                match words.next()? {
                    "codex-cli" | "codex" => words
                        .next()
                        .filter(|version| is_valid_codex_version(version)),
                    _ => None,
                }
            })
        })
        .unwrap_or(FALLBACK_CODEX_VERSION)
}

/// The client's user agent and Codex version, as passed upstream.
async fn codex_client(headers: &HeaderMap) -> (String, &str) {
    let user_agent = headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty());
    let explicit_version = headers.get("version").and_then(|value| value.to_str().ok());
    let version =
        resolve_codex_client_version(explicit_version, user_agent.unwrap_or_default()).await;
    (
        user_agent
            .map(str::to_owned)
            .unwrap_or_else(|| format!("codex_cli_rs/{version}")),
        version,
    )
}

fn parse_codex_version_from_user_agent(user_agent: &str) -> Option<&str> {
    user_agent.split_whitespace().find_map(|token| {
        let (product, version) = token.split_once('/')?;
        let is_codex = product.eq_ignore_ascii_case("codex-tui")
            || (product.get(..6)?.eq_ignore_ascii_case("codex_")
                && product.len() > 6
                && product[6..]
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'));
        (is_codex && is_valid_codex_version(version)).then_some(version)
    })
}

async fn resolve_codex_client_version<'a>(
    explicit_version: Option<&'a str>,
    user_agent: &'a str,
) -> &'a str {
    match explicit_version
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| parse_codex_version_from_user_agent(user_agent))
    {
        Some(version) => version,
        None => local_codex_version().await,
    }
}

fn is_valid_codex_version(value: &str) -> bool {
    if value.is_empty()
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+'))
    {
        return false;
    }

    let core_end = value
        .find(|ch| ch == '-' || ch == '+')
        .unwrap_or(value.len());
    let components = value[..core_end].split('.').collect::<Vec<_>>();
    components.len() >= 2
        && components.iter().all(|component| {
            !component.is_empty() && component.chars().all(|ch| ch.is_ascii_digit())
        })
}

/// The store's lock while its accounts are read, changed and written back,
/// or read, which may write them in their current form: in this process,
/// and, where the accounts are `accounts.json`, on `accounts.json.lock`
/// ([`crate::store::lock_accounts_file`]), which Copool's sync of a remote
/// node also takes while it checks that the accounts are as it last read
/// them and replaces them. A renewal saved here is then never replaced by an
/// upload merged before it. Without the file lock nothing is read or
/// written.
pub(crate) struct StoreLock {
    _file: Option<std::fs::File>,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

async fn lock_store(storage: &ProxyStorageContext) -> Result<StoreLock, String> {
    let guard = storage.store_lock.clone().lock_owned().await;
    let file = if storage.read_store {
        let dir = storage.data_dir.clone();
        let file = tokio::task::spawn_blocking(move || crate::store::lock_accounts_file(&dir))
            .await
            .map_err(|e| e.to_string())??;
        Some(file)
    } else {
        None
    };
    Ok(StoreLock {
        _file: file,
        _guard: guard,
    })
}

async fn load_proxy_candidates(
    storage: &ProxyStorageContext,
) -> Result<Vec<ProxyCandidate>, String> {
    // The store's lock is held to read the accounts and the selection, not
    // while providers' keys are looked up, which can take seconds.
    let guard = lock_store(storage).await?;
    let store = if storage.read_store {
        load_store_from_path(&account_store_path_from_data_dir(&storage.data_dir))?
    } else {
        Default::default()
    };

    let selected = if storage.prefer_local_selection {
        store
            .extra
            .get("currentAccountId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                storage
                    .active_auth_path
                    .as_ref()
                    .and_then(|path| fs::read(path).ok())
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .and_then(|auth| crate::pool_login::codex::account_identity(&auth).ok())
                    .and_then(|identity| {
                        store
                            .accounts
                            .iter()
                            .find(|a| {
                                crate::pool_login::codex::account_identity(&a.auth_json)
                                    .ok()
                                    .as_ref()
                                    == Some(&identity)
                            })
                            .map(|a| a.id.clone())
                    })
            })
    } else {
        None
    };
    drop(guard);
    let mut accounts = store.accounts;
    if let Some(load) = &storage.provider_candidates {
        // Provider credentials can require a shell or keyring lookup.
        let load = Arc::clone(load);
        accounts.extend(
            tokio::task::spawn_blocking(move || load())
                .await
                .map_err(|e| e.to_string())??,
        );
    }
    let account_proxy = storage
        .account_proxy
        .as_ref()
        .map(|load| load())
        .transpose()?
        .unwrap_or_default();
    // An account the pool reports as the one its tool uses.
    let selected = selected.or_else(|| {
        accounts
            .iter()
            .find(|a| a.extra.get("copoolCurrent").and_then(Value::as_bool) == Some(true))
            .map(|a| a.id.clone())
    });
    let mut candidates = accounts
        .into_iter()
        .filter_map(|account| account_to_proxy_candidate(storage.pool, account))
        .map(|mut candidate| {
            if candidate.auth_json.get("copoolProvider").is_none()
                && candidate.proxy_url.trim().is_empty()
                && !account_proxy.trim().is_empty()
            {
                candidate.proxy_url = account_proxy.clone();
            }
            candidate.is_preferred_current = candidate
                .auth_json
                .pointer("/copoolProvider/preferred")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| selected.as_ref().is_some_and(|id| *id == candidate.id));
            candidate
        })
        .collect::<Vec<_>>();
    candidates.sort_by(compare_proxy_candidates);
    Ok(candidates)
}

fn account_to_proxy_candidate(pool: Pool, account: StoredAccount) -> Option<ProxyCandidate> {
    if !account.is_available() || account.awaiting_first_request() {
        return None;
    }
    // A Sub2api provider's route sends its key in place of a login's token.
    let login = match (pool, account.auth_json.get("copoolProvider")) {
        // Copool serves no Grok proxy.
        (Pool::Grok, _) => return None,
        (_, None) => crate::pool_login::proxy_login(pool, &account.auth_json).ok()?,
        // Codex's route also names its account as a login does.
        (Pool::Codex, Some(provider)) => ProxyLogin {
            access_token: provider["apiKey"].as_str()?.into(),
            ..crate::pool_login::proxy_login(pool, &account.auth_json).ok()?
        },
        (Pool::Antigravity, Some(provider)) => ProxyLogin {
            access_token: crate::claude_api::text(&provider["apiKey"])?,
            ..ProxyLogin::default()
        },
        (Pool::Claude, Some(provider)) => ProxyLogin {
            access_token: provider["apiKey"].as_str()?.into(),
            ..ProxyLogin::default()
        },
    };
    let renews = account.renews();
    Some(ProxyCandidate {
        pool,
        renews,
        is_preferred_current: false,
        id: account.id,
        label: account.label,
        account_id: login.account_id.unwrap_or(account.account_id),
        access_token: login.access_token,
        auth_json: account.auth_json,
        proxy_url: account.proxy_url,
        plan_type: account
            .usage
            .as_ref()
            .and_then(|usage| usage.plan_type.clone())
            .or(account.plan_type)
            .or(login.plan_type),
        added_at: account.added_at,
        usage: account.usage,
    })
}

fn compare_proxy_candidates(left: &ProxyCandidate, right: &ProxyCandidate) -> Ordering {
    let preferred = right.is_preferred_current.cmp(&left.is_preferred_current);
    if preferred != Ordering::Equal {
        return preferred;
    }
    match remaining_score(right).total_cmp(&remaining_score(left)) {
        Ordering::Equal => {}
        ordering => return ordering,
    }

    match left.added_at.cmp(&right.added_at) {
        Ordering::Equal => {}
        ordering => return ordering,
    }

    left.id.cmp(&right.id)
}

/// The candidate's usage score, as the app ranks its cards; 0 without usage.
fn remaining_score(candidate: &ProxyCandidate) -> f64 {
    candidate.usage.as_ref().map_or(0.0, |usage| {
        usage.remaining_score(candidate.pool, candidate.plan_type.as_deref())
    })
}

async fn order_proxy_candidates_for_runtime(
    context: &ProxyContext,
    candidates: Vec<ProxyCandidate>,
) -> Vec<ProxyCandidate> {
    let now = now_unix_seconds();
    let (sticky_account_id, cooldowns) = {
        let mut snapshot = context.shared.lock().await;
        snapshot
            .cooldown_until_by_account_id
            .retain(|_, until| *until > now);
        (
            snapshot.sticky_account_id.clone(),
            snapshot.cooldown_until_by_account_id.clone(),
        )
    };

    let mut ordered = candidates
        .into_iter()
        .filter(|candidate| {
            cooldowns
                .get(&candidate.id)
                .map(|until| *until <= now)
                .unwrap_or(true)
        })
        .collect::<Vec<_>>();

    let sticky_account_id = sticky_account_id.as_deref();
    ordered.sort_by(|left, right| {
        if context.storage.prefer_local_selection {
            right
                .is_preferred_current
                .cmp(&left.is_preferred_current)
                .then_with(|| {
                    (sticky_account_id == Some(right.id.as_str()))
                        .cmp(&(sticky_account_id == Some(left.id.as_str())))
                })
                .then_with(|| compare_proxy_candidates(left, right))
        } else {
            compare_runtime_proxy_candidates(sticky_account_id, left, right)
        }
    });
    ordered
}

fn compare_runtime_proxy_candidates(
    sticky_account_id: Option<&str>,
    left: &ProxyCandidate,
    right: &ProxyCandidate,
) -> Ordering {
    match remaining_score(right).total_cmp(&remaining_score(left)) {
        Ordering::Equal => {}
        ordering => return ordering,
    }

    let left_sticky = sticky_account_id == Some(left.id.as_str());
    let right_sticky = sticky_account_id == Some(right.id.as_str());
    match right_sticky.cmp(&left_sticky) {
        Ordering::Equal => {}
        ordering => return ordering,
    }

    match left.added_at.cmp(&right.added_at) {
        Ordering::Equal => {}
        ordering => return ordering,
    }

    left.id.cmp(&right.id)
}

async fn sleep_usage_refresh_interval(pool: Pool) {
    tokio::time::sleep(std::time::Duration::from_secs(match pool {
        Pool::Codex => ACTIVE_USAGE_REFRESH_INTERVAL_SECONDS,
        Pool::Claude | Pool::Antigravity | Pool::Grok => CLAUDE_USAGE_REFRESH_INTERVAL_SECONDS,
    }))
    .await;
}

async fn run_usage_refresh_loop(context: Arc<ProxyContext>) {
    // The pool's own refresh keeps the usage current.
    if !context.storage.refresh_usage {
        return;
    }
    refresh_all_proxy_account_usage(&context.storage).await;

    let mut tick = 0u64;
    loop {
        sleep_usage_refresh_interval(context.storage.pool).await;
        tick = tick.saturating_add(1);
        refresh_proxy_account_usage_for_tick(&context, tick).await;
    }
}

async fn refresh_all_proxy_account_usage(storage: &ProxyStorageContext) {
    let candidates = match load_proxy_candidates(storage).await {
        Ok(candidates) => candidates,
        Err(error) => {
            log::warn!("Failed to read accounts before refreshing remote account usage: {error}");
            return;
        }
    };

    refresh_proxy_candidate_usage(storage, candidates).await;
}

async fn refresh_proxy_account_usage_for_tick(context: &ProxyContext, tick: u64) {
    let candidates = match load_proxy_candidates(&context.storage).await {
        Ok(candidates) => candidates,
        Err(error) => {
            log::warn!("Failed to read accounts before refreshing remote account usage: {error}");
            return;
        }
    };
    let active_account_id = {
        let snapshot = context.shared.lock().await;
        snapshot.active_account_id.clone()
    };
    // Each Claude round asks for every account.
    let refresh_candidates = match context.storage.pool {
        Pool::Codex => {
            usage_refresh_candidates_for_tick(tick, active_account_id.as_deref(), candidates)
        }
        Pool::Claude | Pool::Antigravity | Pool::Grok => candidates,
    };
    refresh_proxy_candidate_usage(&context.storage, refresh_candidates).await;
}

fn usage_refresh_candidates_for_tick(
    tick: u64,
    active_account_id: Option<&str>,
    candidates: Vec<ProxyCandidate>,
) -> Vec<ProxyCandidate> {
    if tick % FULL_USAGE_REFRESH_TICKS == 0 {
        return candidates;
    }

    let Some(active_account_id) = active_account_id else {
        return Vec::new();
    };

    candidates
        .into_iter()
        .filter(|candidate| candidate.account_id == active_account_id)
        .collect()
}

async fn refresh_proxy_candidate_usage(
    storage: &ProxyStorageContext,
    candidates: Vec<ProxyCandidate>,
) {
    // The upstream the proxy forwards to is also where usage is read.
    let origin = match storage.pool {
        // The remote pool uses Cloud Code; Grok has no proxy.
        Pool::Antigravity | Pool::Grok => String::new(),
        Pool::Codex => storage
            .upstream_base_url
            .as_deref()
            .map(|configured| chatgpt_base_origin(Some(configured)))
            .unwrap_or_else(resolve_chatgpt_base_origin),
        Pool::Claude => storage
            .upstream_base_url
            .clone()
            .unwrap_or_else(|| crate::claude_api::API_ROOT.into()),
    };
    // Sub2api providers carry their API key as the token; it is never sent to
    // the usage endpoints.
    for candidate in candidates
        .into_iter()
        .filter(|c| c.auth_json.get("copoolProvider").is_none())
    {
        let result = match storage.pool {
            Pool::Antigravity => antigravity::remote_usage(storage, &candidate)
                .await
                .map(|usage| (usage, Value::Null)),
            Pool::Codex => fetch_usage_snapshot_from(
                &origin,
                &candidate.access_token,
                &candidate.account_id,
                &candidate.proxy_url,
            )
            .await
            .map(|usage| (usage, Value::Null)),
            Pool::Claude => {
                crate::claude_api::fetch_usage(
                    &origin,
                    crate::pool_login::claude::oauth(&candidate.auth_json),
                    &candidate.proxy_url,
                )
                .await
            }
            Pool::Grok => continue,
        };
        persist_candidate_usage_result(storage, &candidate.id, result).await;
    }
}

async fn persist_candidate_usage_result(
    storage: &ProxyStorageContext,
    account_id: &str,
    result: Result<(UsageSnapshot, Value), String>,
) {
    let _guard = match lock_store(storage).await {
        Ok(guard) => guard,
        Err(error) => {
            log::warn!("Failed to lock accounts to save remote account usage: {error}");
            return;
        }
    };
    let store_path = account_store_path_from_data_dir(&storage.data_dir);
    let mut store = match load_store_from_path(&store_path) {
        Ok(store) => store,
        Err(error) => {
            log::warn!("Failed to read accounts after refreshing remote account usage: {error}");
            return;
        }
    };

    let Some(account) = store
        .accounts
        .iter_mut()
        .find(|account| account.id == account_id)
    else {
        return;
    };

    match result {
        Ok((mut usage, body)) => {
            if storage.pool == Pool::Claude {
                crate::claude_api::retain_known_resets(&mut usage, account.usage.as_ref(), &body);
            }
            account.usage = Some(usage);
            account.usage_error = None;
        }
        Err(error) => {
            account.usage_error = Some(error);
        }
    }

    if let Err(error) = save_store_to_path(&store_path, &store) {
        log::warn!("Failed to save remote account usage: {error}");
    }
}

/// Whether a rejection says something about the account rather than the request.
fn is_account_scoped_failure(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::UNAUTHORIZED
            | StatusCode::PAYMENT_REQUIRED
            | StatusCode::FORBIDDEN
            | StatusCode::TOO_MANY_REQUESTS
    )
}

fn cooldown_duration_seconds(category: RetryFailureCategory) -> i64 {
    match category {
        RetryFailureCategory::RateLimited => 60,
        RetryFailureCategory::QuotaExceeded
        | RetryFailureCategory::ModelRestricted
        | RetryFailureCategory::Authentication
        | RetryFailureCategory::Permission => 300,
    }
}

async fn mark_candidate_cooldown(
    context: &ProxyContext,
    candidate: &ProxyCandidate,
    category: RetryFailureCategory,
) {
    let mut snapshot = context.shared.lock().await;
    snapshot.cooldown_until_by_account_id.insert(
        candidate.id.clone(),
        now_unix_seconds() + cooldown_duration_seconds(category),
    );
    if snapshot.sticky_account_id.as_deref() == Some(candidate.id.as_str()) {
        snapshot.sticky_account_id = None;
    }
}

async fn record_successful_candidate(context: &ProxyContext, candidate: &ProxyCandidate) {
    update_proxy_target(context, candidate).await;
    update_proxy_error(context, None).await;
    if let Some(callback) = &context.storage.on_selected {
        if let Err(error) = callback(candidate.id.clone(), candidate.auth_json.clone()).await {
            update_proxy_error(context, Some(error)).await;
        }
    }
    {
        let mut snapshot = context.shared.lock().await;
        snapshot.sticky_account_id = Some(candidate.id.clone());
        snapshot.cooldown_until_by_account_id.remove(&candidate.id);
    }
}

async fn refresh_proxy_candidate_auth(
    storage: &ProxyStorageContext,
    candidate: &ProxyCandidate,
) -> Result<ProxyCandidate, String> {
    if !candidate.renews {
        return Err(crate::models::RENEWAL_OFF.into());
    }
    let refreshed_auth_json = match &storage.renew_candidate {
        // The pool renews the login where it keeps it.
        Some(renew) => renew(candidate.id.clone(), candidate.access_token.clone()).await?,
        None => {
            // One renewal at a time: a refresh token is spent by its first
            // use, so concurrent refusals must not each renew.
            let _renewal = storage.remote_renewal.lock().await;
            // Another rejected request or a desktop sync may have supplied a new login.
            let current = load_proxy_candidates(storage)
                .await?
                .into_iter()
                .find(|c| c.id == candidate.id)
                .ok_or(match storage.pool {
                    Pool::Antigravity => "Antigravity account removed",
                    Pool::Claude => "Claude account removed",
                    Pool::Codex => "Codex account removed",
                    Pool::Grok => "Grok accounts have no API proxy",
                })?;
            if current.auth_json != candidate.auth_json {
                return Ok(current);
            }
            if !current.renews {
                return Err(crate::models::RENEWAL_OFF.into());
            }
            let refreshed = match storage.pool {
                Pool::Antigravity => {
                    antigravity::renew_remote(
                        &current.auth_json,
                        &current.proxy_url,
                        &crate::antigravity_cloud::Http,
                    )
                    .await?
                }
                Pool::Codex => {
                    refresh_chatgpt_auth_tokens(&current.auth_json, &current.proxy_url).await?
                }
                Pool::Claude => {
                    let mut auth = current.auth_json.clone();
                    crate::claude_api::renew(
                        crate::pool_login::claude::oauth_mut(&mut auth),
                        &current.proxy_url,
                    )
                    .await?;
                    auth
                }
                Pool::Grok => return Err("Grok accounts have no API proxy".into()),
            };
            // A login renewed elsewhere in the meantime is the one to retry with.
            persist_refreshed_candidate_auth(
                storage,
                &candidate.id,
                &candidate.auth_json,
                &refreshed,
            )
            .await?
        }
    };

    let login =
        crate::pool_login::proxy_login(storage.pool, &refreshed_auth_json).map_err(|error| {
            match storage.pool {
                Pool::Codex => format!(
                    "Failed to parse the account login after refresh: {}",
                    unlocalized(&error)
                ),
                Pool::Antigravity => "Antigravity returned no access token".into(),
                Pool::Claude => "Claude returned no access token".into(),
                Pool::Grok => error,
            }
        })?;

    Ok(ProxyCandidate {
        pool: candidate.pool,
        renews: candidate.renews,
        is_preferred_current: candidate.is_preferred_current,
        id: candidate.id.clone(),
        label: candidate.label.clone(),
        account_id: login
            .account_id
            .unwrap_or_else(|| candidate.account_id.clone()),
        access_token: login.access_token,
        auth_json: refreshed_auth_json,
        proxy_url: candidate.proxy_url.clone(),
        plan_type: candidate.plan_type.clone().or(login.plan_type),
        added_at: candidate.added_at,
        usage: candidate.usage.clone(),
    })
}

/// Stores a login renewed from `from`, unless the stored one was renewed
/// since; returns the login now stored. auth.json gets the same check.
async fn persist_refreshed_candidate_auth(
    storage: &ProxyStorageContext,
    account_id: &str,
    from: &Value,
    refreshed_auth_json: &Value,
) -> Result<Value, String> {
    let _guard = lock_store(storage).await?;
    let store_path = account_store_path_from_data_dir(&storage.data_dir);
    let mut store = load_store_from_path(&store_path)?;

    if let Some(account) = store
        .accounts
        .iter_mut()
        .find(|account| account.id == account_id)
    {
        let replaces = match storage.pool {
            Pool::Antigravity => account.auth_json == *from && account.renews(),
            Pool::Codex => crate::pool_login::codex::renewal_replaces(
                refreshed_auth_json,
                from,
                &account.auth_json,
            ),
            Pool::Claude => {
                account.auth_json == *from
                    || crate::pool_login::claude::newer_login(
                        crate::pool_login::claude::oauth(refreshed_auth_json),
                        crate::pool_login::claude::oauth(&account.auth_json),
                    )
            }
            Pool::Grok => false,
        };
        if !replaces {
            return Ok(account.auth_json.clone());
        }
        account.auth_json = refreshed_auth_json.clone();
        account.updated_at = now_unix_seconds();
    } else if storage.pool == Pool::Antigravity {
        return Err("Antigravity account removed".into());
    }

    save_store_to_path(&store_path, &store)?;
    if let Some(callback) = &storage.on_auth_refreshed {
        callback(account_id, from, refreshed_auth_json)?;
    }

    if storage.sync_active_auth_on_refresh
        && storage.pool == Pool::Codex
        && crate::auth::read_current_codex_auth()
            .ok()
            .as_ref()
            .is_some_and(|current| {
                crate::pool_login::codex::account_identity(current).ok()
                    == crate::pool_login::codex::account_identity(refreshed_auth_json).ok()
                    && crate::pool_login::codex::renewal_replaces(
                        refreshed_auth_json,
                        from,
                        current,
                    )
            })
    {
        write_active_codex_auth(refreshed_auth_json)?;
    }

    Ok(refreshed_auth_json.clone())
}

fn should_retry_with_token_refresh(status: StatusCode, body: &Bytes) -> bool {
    if status == StatusCode::UNAUTHORIZED {
        return true;
    }

    let signals = extract_error_signals(body);
    signals.normalized.contains("token expired")
        || signals.normalized.contains("jwt expired")
        || signals.normalized.contains("invalid token")
        || signals.normalized.contains("invalid_token")
        || signals.normalized.contains("session expired")
        || signals.normalized.contains("login required")
}

fn classify_retriable_failure(status: StatusCode, body: &Bytes) -> Option<RetryFailureInfo> {
    let signals = extract_error_signals(body);

    if matches!(status, StatusCode::PAYMENT_REQUIRED) || contains_quota_signal(&signals.normalized)
    {
        return Some(RetryFailureInfo {
            category: RetryFailureCategory::QuotaExceeded,
            detail: format!("Quota exhausted: {}", signals.brief),
        });
    }

    if contains_model_restriction_signal(&signals.normalized) {
        return Some(RetryFailureInfo {
            category: RetryFailureCategory::ModelRestricted,
            detail: format!("Model restricted: {}", signals.brief),
        });
    }

    if status == StatusCode::TOO_MANY_REQUESTS || contains_rate_limit_signal(&signals.normalized) {
        return Some(RetryFailureInfo {
            category: RetryFailureCategory::RateLimited,
            detail: format!("Rate limited: {}", signals.brief),
        });
    }

    if status == StatusCode::UNAUTHORIZED || contains_auth_signal(&signals.normalized) {
        return Some(RetryFailureInfo {
            category: RetryFailureCategory::Authentication,
            detail: format!("Authentication failed: {}", signals.brief),
        });
    }

    if status == StatusCode::FORBIDDEN || contains_permission_signal(&signals.normalized) {
        return Some(RetryFailureInfo {
            category: RetryFailureCategory::Permission,
            detail: format!("Permission denied: {}", signals.brief),
        });
    }

    None
}

struct ErrorSignals {
    normalized: String,
    brief: String,
}

fn extract_error_signals(body: &Bytes) -> ErrorSignals {
    let raw_text = String::from_utf8_lossy(body).trim().to_string();
    let mut parts = Vec::new();

    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        collect_error_parts(&value, &mut parts);
    }

    if parts.is_empty() && !raw_text.is_empty() {
        parts.push(raw_text.clone());
    }

    let joined = parts
        .into_iter()
        .filter(|item| !item.trim().is_empty())
        .fold(Vec::<String>::new(), |mut acc, item| {
            if !acc.iter().any(|existing| existing == &item) {
                acc.push(item);
            }
            acc
        })
        .join(" | ");
    let brief = if joined.is_empty() {
        "No error details returned".to_string()
    } else {
        truncate_for_error(&joined, 120)
    };

    ErrorSignals {
        normalized: format!("{} {}", joined, raw_text).to_ascii_lowercase(),
        brief,
    }
}

fn collect_error_parts(value: &Value, parts: &mut Vec<String>) {
    if let Some(error) = value.get("error") {
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            parts.push(message.trim().to_string());
        }
        if let Some(code) = error.get("code").and_then(Value::as_str) {
            parts.push(code.trim().to_string());
        }
        if let Some(kind) = error.get("type").and_then(Value::as_str) {
            parts.push(kind.trim().to_string());
        }
    }

    if let Some(message) = value.get("message").and_then(Value::as_str) {
        parts.push(message.trim().to_string());
    }
}

fn contains_quota_signal(text: &str) -> bool {
    text.contains("insufficient_quota")
        || text.contains("quota exceeded")
        || text.contains("usage_limit")
        || text.contains("usage limit")
        || text.contains("credit balance")
        || text.contains("billing hard limit")
        || text.contains("exceeded your current quota")
        || text.contains("usage_limit_reached")
}

fn contains_rate_limit_signal(text: &str) -> bool {
    text.contains("rate limit")
        || text.contains("rate_limit")
        || text.contains("too many requests")
        || text.contains("requests per min")
        || text.contains("tokens per min")
        || text.contains("retry after")
        || text.contains("requests too quickly")
}

fn contains_model_restriction_signal(text: &str) -> bool {
    text.contains("model_not_found")
        || text.contains("does not have access to model")
        || text.contains("do not have access to model")
        || text.contains("access to model")
        || text.contains("unsupported model")
        || text.contains("model is not supported")
        || text.contains("not available on your account")
        || text.contains("model access")
}

fn contains_auth_signal(text: &str) -> bool {
    text.contains("invalid_api_key")
        || text.contains("invalid api key")
        || text.contains("authentication")
        || text.contains("unauthorized")
        || text.contains("token expired")
        || text.contains("account deactivated")
        || text.contains("invalid token")
}

fn contains_permission_signal(text: &str) -> bool {
    text.contains("permission")
        || text.contains("forbidden")
        || text.contains("not allowed")
        || text.contains("organization")
        || text.contains("access denied")
}

fn build_retriable_failure_summary(failures: &[RetryFailureInfo]) -> String {
    let mut quota = 0usize;
    let mut rate = 0usize;
    let mut model = 0usize;
    let mut auth = 0usize;
    let mut permission = 0usize;

    for failure in failures {
        match failure.category {
            RetryFailureCategory::QuotaExceeded => quota += 1,
            RetryFailureCategory::RateLimited => rate += 1,
            RetryFailureCategory::ModelRestricted => model += 1,
            RetryFailureCategory::Authentication => auth += 1,
            RetryFailureCategory::Permission => permission += 1,
        }
    }

    let mut parts = Vec::new();
    if quota > 0 {
        parts.push(format!("{quota} quota exhausted"));
    }
    if rate > 0 {
        parts.push(format!("{rate} rate limited"));
    }
    if model > 0 {
        parts.push(format!("{model} model restricted"));
    }
    if auth > 0 {
        parts.push(format!("{auth} authentication failed"));
    }
    if permission > 0 {
        parts.push(format!("{permission} permission denied"));
    }
    let sample = failures
        .iter()
        .map(|item| item.detail.as_str())
        .find(|detail| !detail.trim().is_empty());

    let mut message = format!(
        "The upstream rejected all {} accounts tried: {}.",
        failures.len(),
        parts.join(", ")
    );
    if let Some(sample) = sample {
        message.push_str(" Example: ");
        message.push_str(sample);
    }
    message
}

fn is_authorized(headers: &HeaderMap, api_key: &str) -> bool {
    if api_key.is_empty() {
        return false;
    }
    if let Some(value) = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
    {
        if constant_time_eq(value, api_key) {
            return true;
        }
    }

    if let Some(value) = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
    {
        if let Some(token) = value.strip_prefix("Bearer ") {
            return constant_time_eq(token, api_key);
        }
    }

    false
}

async fn read_persisted_api_proxy_key(
    storage: &ProxyStorageContext,
) -> Result<Option<String>, String> {
    if let Some(value) = read_api_proxy_key_file(storage)? {
        return Ok(Some(value));
    }
    if !keeps_legacy_key(storage) {
        return Ok(None);
    }

    let _guard = lock_store(storage).await?;
    let store = load_store_from_path(&account_store_path_from_data_dir(&storage.data_dir))?;
    let legacy_value = store
        .settings
        .api_proxy_api_key
        .clone()
        .filter(|value| !value.trim().is_empty());

    if let Some(value) = legacy_value.clone() {
        write_api_proxy_key_file(storage, &value)?;
    }

    Ok(legacy_value)
}

async fn ensure_persisted_api_proxy_key(storage: &ProxyStorageContext) -> Result<String, String> {
    if let Some(existing) = read_api_proxy_key_file(storage)? {
        return Ok(existing);
    }
    if !keeps_legacy_key(storage) {
        let new_key = generate_api_proxy_key();
        write_api_proxy_key_file(storage, &new_key)?;
        return Ok(new_key);
    }

    let _guard = lock_store(storage).await?;
    let store_path = account_store_path_from_data_dir(&storage.data_dir);
    let mut store = load_store_from_path(&store_path)?;

    if let Some(existing) = store
        .settings
        .api_proxy_api_key
        .clone()
        .filter(|value| !value.trim().is_empty())
    {
        write_api_proxy_key_file(storage, &existing)?;
        return Ok(existing);
    }

    let new_key = generate_api_proxy_key();
    store.settings.api_proxy_api_key = Some(new_key.clone());
    save_store_to_path(&store_path, &store)?;
    write_api_proxy_key_file(storage, &new_key)?;
    Ok(new_key)
}

async fn regenerate_persisted_api_proxy_key(
    storage: &ProxyStorageContext,
) -> Result<String, String> {
    let new_key = generate_api_proxy_key();
    write_api_proxy_key_file(storage, &new_key)?;
    if !keeps_legacy_key(storage) {
        return Ok(new_key);
    }

    let _guard = lock_store(storage).await?;
    let store_path = account_store_path_from_data_dir(&storage.data_dir);
    let mut store = load_store_from_path(&store_path)?;
    store.settings.api_proxy_api_key = Some(new_key.clone());
    save_store_to_path(&store_path, &store)?;

    Ok(new_key)
}

fn generate_api_proxy_key() -> String {
    format!("sk-{}", uuid::Uuid::new_v4().simple())
}

fn read_api_proxy_key_file(storage: &ProxyStorageContext) -> Result<Option<String>, String> {
    let path = api_proxy_key_path(storage)?;
    if !path.exists() {
        return Ok(None);
    }

    let raw = fs::read_to_string(&path).map_err(|error| {
        localized(
            "error.proxy_runtime.read_api_key_failed_format",
            &[&format!("{}: {error}", path.display())],
        )
    })?;
    let value = raw.trim();
    if value.is_empty() {
        return Ok(None);
    }

    Ok(Some(value.to_string()))
}

fn write_api_proxy_key_file(storage: &ProxyStorageContext, api_key: &str) -> Result<(), String> {
    let path = api_proxy_key_path(storage)?;
    crate::utils::write_private_file_atomically(&path, api_key.as_bytes())
}

fn api_proxy_key_path(storage: &ProxyStorageContext) -> Result<PathBuf, String> {
    Ok(storage.data_dir.join(storage.key_file))
}
/// Only the Codex proxy's key was once kept in its account store.
fn keeps_legacy_key(storage: &ProxyStorageContext) -> bool {
    storage.pool == Pool::Codex && storage.read_store
}

fn read_current_api_key(shared: &Arc<RwLock<String>>) -> String {
    shared.read().map(|value| value.clone()).unwrap_or_default()
}

fn should_forward_response_header(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "content-length" | "connection" | "transfer-encoding" | "content-type"
    )
}

fn build_proxy_response(
    status: StatusCode,
    upstream_headers: &HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let mut response = Response::builder().status(status);
    for (name, value) in upstream_headers {
        if should_forward_response_header(name.as_str()) {
            response = response.header(name, value);
        }
    }

    response
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap_or_else(|_| {
            json_error_response(
                StatusCode::BAD_GATEWAY,
                "Failed to build the proxy response",
            )
        })
}

fn build_json_proxy_response(
    status: StatusCode,
    upstream_headers: &HeaderMap,
    body: Bytes,
) -> Response<Body> {
    build_proxy_response(status, upstream_headers, body)
}

/// The upstream's answer as it is: its status, headers and body, streamed.
fn build_streamed_response(upstream: reqwest::Response) -> Response<Body> {
    let status = upstream.status();
    let mut response = Response::builder().status(status.as_u16());
    for (name, value) in upstream.headers() {
        if should_forward_response_header(name.as_str())
            || name.as_str().eq_ignore_ascii_case("content-type")
        {
            response = response.header(name, value);
        }
    }
    let output = stream! {
        let mut upstream = upstream;
        loop {
            match upstream.chunk().await {
                Ok(Some(chunk)) => yield Ok::<Bytes, std::io::Error>(chunk),
                Ok(None) => break,
                Err(error) => {
                    yield Err(std::io::Error::other(error.to_string()));
                    return;
                }
            }
        }
    };
    response
        .body(Body::from_stream(output))
        .unwrap_or_else(|_| {
            json_error_response(
                StatusCode::BAD_GATEWAY,
                "Failed to build the streaming proxy response",
            )
        })
}

fn build_passthrough_sse_response(upstream: reqwest::Response) -> Response<Body> {
    let upstream_headers = upstream.headers().clone();
    let output = stream! {
        let mut upstream = upstream;
        let mut decoder = SseDecoder::default();

        loop {
            match upstream.chunk().await {
                Ok(Some(chunk)) => {
                    for event in decoder.push(&chunk) {
                        yield Ok::<Bytes, Infallible>(serialize_sse_event(
                            event.event.as_deref(),
                            &rewrite_sse_event_data_models_for_client(&event.data),
                        ));
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    // Tell the client the stream broke; an already-200 SSE body that
                    // just stops is indistinguishable from a finished answer.
                    yield Ok::<Bytes, Infallible>(serialize_sse_event(
                        None,
                        &json!({
                            "type": "error",
                            "code": "upstream_error",
                            "message": format!("The upstream stream was interrupted: {error}"),
                        })
                        .to_string(),
                    ));
                    return;
                }
            }
        }

        for event in decoder.finish() {
            yield Ok::<Bytes, Infallible>(serialize_sse_event(
                event.event.as_deref(),
                &rewrite_sse_event_data_models_for_client(&event.data),
            ));
        }
    };
    let mut response = Response::builder().status(StatusCode::OK);
    for (name, value) in &upstream_headers {
        if should_forward_response_header(name.as_str()) {
            response = response.header(name, value);
        }
    }

    response
        .header("content-type", "text/event-stream; charset=utf-8")
        .header("cache-control", "no-cache")
        .body(Body::from_stream(output))
        .unwrap_or_else(|_| {
            json_error_response(
                StatusCode::BAD_GATEWAY,
                "Failed to build the streaming proxy response",
            )
        })
}

fn build_chat_streaming_response(mut upstream: reqwest::Response) -> Response<Body> {
    let upstream_headers = upstream.headers().clone();
    let output = stream! {
        let mut decoder = SseDecoder::default();
        let mut state = ChatStreamState::default();

        loop {
            match upstream.chunk().await {
                Ok(Some(chunk)) => {
                    for event in decoder.push(&chunk) {
                        for value in translate_sse_event_to_chat_chunk(&event, &mut state) {
                            yield Ok::<Bytes, Infallible>(sse_data_chunk(&value));
                        }
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    yield Ok::<Bytes, Infallible>(sse_data_chunk(&json!({
                        "error": {
                            "message": format!("The upstream stream was interrupted: {error}")
                        }
                    })));
                    yield Ok::<Bytes, Infallible>(Bytes::from_static(SSE_DONE.as_bytes()));
                    return;
                }
            }
        }

        for event in decoder.finish() {
            for value in translate_sse_event_to_chat_chunk(&event, &mut state) {
                yield Ok::<Bytes, Infallible>(sse_data_chunk(&value));
            }
        }

        yield Ok::<Bytes, Infallible>(Bytes::from_static(SSE_DONE.as_bytes()));
    };

    let mut response = Response::builder().status(StatusCode::OK);
    for (name, value) in &upstream_headers {
        if should_forward_response_header(name.as_str()) {
            response = response.header(name, value);
        }
    }

    response
        .header("content-type", "text/event-stream; charset=utf-8")
        .header("cache-control", "no-cache")
        .body(Body::from_stream(output))
        .unwrap_or_else(|_| {
            json_error_response(
                StatusCode::BAD_GATEWAY,
                "Failed to build the chat streaming response",
            )
        })
}

fn sse_data_chunk(value: &Value) -> Bytes {
    let serialized = serde_json::to_string(value).unwrap_or_else(|_| {
        "{\"error\":{\"message\":\"stream serialization failed\"}}".to_string()
    });
    Bytes::from(format!("data: {serialized}\n\n"))
}

fn rewrite_sse_event_data_models_for_client(data: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(data) else {
        return data.to_string();
    };
    remap_model_fields_to_client(&mut value);
    serde_json::to_string(&value).unwrap_or_else(|_| data.to_string())
}

fn serialize_sse_event(event: Option<&str>, data: &str) -> Bytes {
    let mut serialized = String::new();
    if let Some(event) = event.filter(|value| !value.is_empty()) {
        serialized.push_str("event: ");
        serialized.push_str(event);
        serialized.push('\n');
    }
    if data.is_empty() {
        serialized.push_str("data:\n");
    } else {
        for line in data.lines() {
            serialized.push_str("data: ");
            serialized.push_str(line);
            serialized.push('\n');
        }
    }
    serialized.push('\n');
    Bytes::from(serialized)
}

fn extract_completed_response_from_sse(bytes: &[u8]) -> Result<Value, String> {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        if value
            .get("type")
            .and_then(Value::as_str)
            .map(|value| value == "response.completed")
            .unwrap_or(false)
        {
            return value
                .get("response")
                .cloned()
                .map(|response| CompletedResponseAccumulator::default().finalize_response(response))
                .ok_or_else(|| "The Codex response is missing the response field".to_string());
        }
    }

    let mut decoder = SseDecoder::default();
    let mut accumulator = CompletedResponseAccumulator::default();
    let mut completed_response = None;
    let mut failure = None;
    let mut events = decoder.push(bytes);
    events.extend(decoder.finish());
    for event in events {
        accumulator.observe(&event);
        if let Some(response) = response_completed_from_event(&event) {
            completed_response = Some(response);
        }
        failure = failure.or_else(|| failure_from_event(&event));
    }

    // A failure the upstream reported is the reason, not a missing event.
    completed_response
        .map(|response| accumulator.finalize_response(response))
        .ok_or_else(|| {
            failure.unwrap_or_else(|| {
                "No response.completed event in the Codex SSE stream".to_string()
            })
        })
}

/// The Chat Completions finish reason of an answer the upstream cut off.
fn incomplete_finish_reason(parsed: &Value) -> Option<&'static str> {
    if parsed.get("type").and_then(Value::as_str) != Some("response.incomplete") {
        return None;
    }
    match parsed["response"]["incomplete_details"]["reason"].as_str() {
        Some("max_output_tokens") => Some("length"),
        Some("content_filter") => Some("content_filter"),
        _ => None,
    }
}

/// The error a failed, incomplete or error event reports, as Chat
/// Completions errors are shaped.
fn stream_failure(parsed: &Value) -> Value {
    let error = match parsed.get("type").and_then(Value::as_str) {
        Some("error") => parsed.get("error").unwrap_or(parsed),
        _ => &parsed["response"]["error"],
    };
    let reason = parsed["response"]["incomplete_details"]["reason"].as_str();
    let message = error["message"]
        .as_str()
        .filter(|message| !message.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| match reason {
            Some(reason) => format!("The upstream response is incomplete: {reason}"),
            None => "The upstream response failed".to_owned(),
        });
    let mut failure = json!({"message": message, "type": "upstream_error"});
    if let Some(code) = error.get("code").filter(|code| !code.is_null()) {
        failure["code"] = code.clone();
    }
    failure
}

/// The failure an SSE event reports, if it is one.
fn failure_from_event(event: &SseEvent) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(&event.data).ok()?;
    match parsed.get("type").and_then(Value::as_str)? {
        "response.failed" | "response.incomplete" | "error" => stream_failure(&parsed)["message"]
            .as_str()
            .map(str::to_owned),
        _ => None,
    }
}

fn response_completed_from_event(event: &SseEvent) -> Option<Value> {
    let parsed = serde_json::from_str::<Value>(&event.data).ok()?;
    if parsed.get("type").and_then(Value::as_str) != Some("response.completed") {
        return None;
    }
    parsed.get("response").cloned()
}

fn response_output_is_empty(response: &Value) -> bool {
    response
        .get("output")
        .and_then(Value::as_array)
        .map(|output| output.is_empty())
        .unwrap_or(true)
}

fn convert_completed_response_to_chat_completion(response: &Value) -> Value {
    let response_object = response.as_object().cloned().unwrap_or_default();
    let mut message = Map::new();
    message.insert("role".to_string(), Value::String("assistant".to_string()));

    let mut reasoning_content = None::<String>;
    let mut text_content = None::<String>;
    let mut tool_calls = Vec::new();

    if let Some(output) = response_object.get("output").and_then(Value::as_array) {
        for item in output {
            let Some(item_object) = item.as_object() else {
                continue;
            };
            match item_object
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "reasoning" => {
                    if let Some(summary) = item_object.get("summary").and_then(Value::as_array) {
                        for summary_item in summary {
                            if summary_item.get("type").and_then(Value::as_str)
                                == Some("summary_text")
                            {
                                if let Some(text) = summary_item.get("text").and_then(Value::as_str)
                                {
                                    if !text.trim().is_empty() {
                                        reasoning_content = Some(text.to_string());
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                "message" => {
                    if let Some(content) = item_object.get("content").and_then(Value::as_array) {
                        let mut collected = Vec::new();
                        for content_item in content {
                            let Some(content_object) = content_item.as_object() else {
                                continue;
                            };
                            if content_object.get("type").and_then(Value::as_str)
                                == Some("output_text")
                            {
                                if let Some(text) =
                                    content_object.get("text").and_then(Value::as_str)
                                {
                                    if !text.is_empty() {
                                        collected.push(text.to_string());
                                    }
                                }
                            }
                        }
                        if !collected.is_empty() {
                            text_content = Some(collected.join(""));
                        }
                    }
                }
                "function_call" => {
                    tool_calls.push(json!({
                        "id": item_object.get("call_id").and_then(Value::as_str).unwrap_or_default(),
                        "type": "function",
                        "function": {
                            "name": item_object.get("name").and_then(Value::as_str).unwrap_or_default(),
                            "arguments": item_object.get("arguments").and_then(Value::as_str).unwrap_or_default(),
                        }
                    }));
                }
                _ => {}
            }
        }
    }

    message.insert(
        "content".to_string(),
        text_content.map(Value::String).unwrap_or(Value::Null),
    );
    if let Some(reasoning) = reasoning_content {
        message.insert("reasoning_content".to_string(), Value::String(reasoning));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".to_string(), Value::Array(tool_calls.clone()));
    }

    let finish_reason = if tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let mut root = Map::new();
    root.insert(
        "id".to_string(),
        response_object
            .get("id")
            .cloned()
            .unwrap_or(Value::String(String::new())),
    );
    root.insert(
        "object".to_string(),
        Value::String("chat.completion".to_string()),
    );
    root.insert(
        "created".to_string(),
        response_object
            .get("created_at")
            .cloned()
            .unwrap_or(Value::Number(serde_json::Number::from(0))),
    );
    root.insert(
        "model".to_string(),
        response_object
            .get("model")
            .and_then(Value::as_str)
            .map(|model| Value::String(normalize_model_for_client(model)))
            .unwrap_or(Value::String(String::new())),
    );
    root.insert(
        "choices".to_string(),
        Value::Array(vec![json!({
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason,
            "native_finish_reason": finish_reason,
        })]),
    );

    if let Some(usage) = response_object.get("usage") {
        root.insert("usage".to_string(), build_openai_usage(usage));
    }

    Value::Object(root)
}

fn build_openai_usage(usage: &Value) -> Value {
    let mut root = Map::new();
    if let Some(input_tokens) = usage.get("input_tokens") {
        root.insert("prompt_tokens".to_string(), input_tokens.clone());
    }
    if let Some(output_tokens) = usage.get("output_tokens") {
        root.insert("completion_tokens".to_string(), output_tokens.clone());
    }
    if let Some(total_tokens) = usage.get("total_tokens") {
        root.insert("total_tokens".to_string(), total_tokens.clone());
    }
    if let Some(cached_tokens) = usage
        .get("input_tokens_details")
        .and_then(|value| value.get("cached_tokens"))
    {
        root.insert(
            "prompt_tokens_details".to_string(),
            json!({ "cached_tokens": cached_tokens }),
        );
    }
    if let Some(reasoning_tokens) = usage
        .get("output_tokens_details")
        .and_then(|value| value.get("reasoning_tokens"))
    {
        root.insert(
            "completion_tokens_details".to_string(),
            json!({ "reasoning_tokens": reasoning_tokens }),
        );
    }
    Value::Object(root)
}

fn translate_sse_event_to_chat_chunk(event: &SseEvent, state: &mut ChatStreamState) -> Vec<Value> {
    let Ok(parsed) = serde_json::from_str::<Value>(&event.data) else {
        return Vec::new();
    };
    let Some(kind) = parsed.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };

    match kind {
        "response.created" => {
            state.response_id = parsed
                .get("response")
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            state.created_at = parsed
                .get("response")
                .and_then(|value| value.get("created_at"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            state.model = parsed
                .get("response")
                .and_then(|value| value.get("model"))
                .and_then(Value::as_str)
                .map(normalize_model_for_client)
                .unwrap_or_default();
            Vec::new()
        }
        "response.reasoning_summary_text.delta" => parsed
            .get("delta")
            .and_then(Value::as_str)
            .map(|delta| {
                vec![build_chat_chunk(
                    state,
                    json!({
                        "role": "assistant",
                        "reasoning_content": delta,
                    }),
                    None,
                    parsed.get("response").and_then(|value| value.get("usage")),
                )]
            })
            .unwrap_or_default(),
        "response.reasoning_summary_text.done" => vec![build_chat_chunk(
            state,
            json!({
                "role": "assistant",
                "reasoning_content": "\n\n",
            }),
            None,
            parsed.get("response").and_then(|value| value.get("usage")),
        )],
        "response.output_text.delta" => parsed
            .get("delta")
            .and_then(Value::as_str)
            .map(|delta| {
                vec![build_chat_chunk(
                    state,
                    json!({
                        "role": "assistant",
                        "content": delta,
                    }),
                    None,
                    parsed.get("response").and_then(|value| value.get("usage")),
                )]
            })
            .unwrap_or_default(),
        "response.output_item.added" => {
            let Some(item) = parsed.get("item").and_then(Value::as_object) else {
                return Vec::new();
            };
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return Vec::new();
            }

            // OpenAI tool call chunk indices are zero-based.
            let index = state.add_tool_call(&parsed, true);

            vec![build_chat_chunk(
                state,
                json!({
                    "role": "assistant",
                    "tool_calls": [{
                        "index": index,
                        "id": item.get("call_id").and_then(Value::as_str).unwrap_or_default(),
                        "type": "function",
                        "function": {
                            "name": item.get("name").and_then(Value::as_str).unwrap_or_default(),
                            "arguments": "",
                        }
                    }]
                }),
                None,
                parsed.get("response").and_then(|value| value.get("usage")),
            )]
        }
        "response.function_call_arguments.delta" => {
            let Some(index) = state.tool_call_for_arguments(&parsed) else {
                return Vec::new();
            };
            state.tool_calls[index].received_arguments_delta = true;
            vec![build_chat_chunk(
                state,
                json!({
                    "tool_calls": [{
                        "index": index,
                        "function": {
                            "arguments": parsed.get("delta").and_then(Value::as_str).unwrap_or_default(),
                        }
                    }]
                }),
                None,
                parsed.get("response").and_then(|value| value.get("usage")),
            )]
        }
        "response.function_call_arguments.done" => {
            let Some(index) = state.tool_call_for_arguments(&parsed) else {
                return Vec::new();
            };
            if state.tool_calls[index].received_arguments_delta {
                return Vec::new();
            }

            vec![build_chat_chunk(
                state,
                json!({
                    "tool_calls": [{
                        "index": index,
                        "function": {
                            "arguments": parsed.get("arguments").and_then(Value::as_str).unwrap_or_default(),
                        }
                    }]
                }),
                None,
                parsed.get("response").and_then(|value| value.get("usage")),
            )]
        }
        "response.output_item.done" => {
            let Some(item) = parsed.get("item").and_then(Value::as_object) else {
                return Vec::new();
            };
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return Vec::new();
            }
            // A call already sent is done; when the event or the latest call
            // names no key, it is the latest call, while that is still open.
            let unnamed = parsed.get("output_index").is_none() && item.get("id").is_none();
            let sent = state.tool_call_named_by(&parsed).or_else(|| {
                let latest = state.tool_calls.len().checked_sub(1)?;
                let call = &state.tool_calls[latest];
                let unkeyed = call.output_index.is_none() && call.item_id.is_none();
                (call.open && (unnamed || unkeyed)).then_some(latest)
            });
            if let Some(index) = sent {
                state.tool_calls[index].open = false;
                return Vec::new();
            }

            let index = state.add_tool_call(&parsed, false);
            vec![build_chat_chunk(
                state,
                json!({
                    "role": "assistant",
                    "tool_calls": [{
                        "index": index,
                        "id": item.get("call_id").and_then(Value::as_str).unwrap_or_default(),
                        "type": "function",
                        "function": {
                            "name": item.get("name").and_then(Value::as_str).unwrap_or_default(),
                            "arguments": item.get("arguments").and_then(Value::as_str).unwrap_or_default(),
                        }
                    }]
                }),
                None,
                parsed.get("response").and_then(|value| value.get("usage")),
            )]
        }
        "response.completed" => {
            let finish_reason = if !state.tool_calls.is_empty() {
                "tool_calls"
            } else {
                "stop"
            };
            vec![build_chat_chunk(
                state,
                json!({}),
                Some(finish_reason),
                parsed.get("response").and_then(|value| value.get("usage")),
            )]
        }
        // A cut-off answer ends as Chat Completions reports one; any other
        // failure inside the 200 stream is passed on rather than dropped.
        "response.incomplete" | "response.failed" | "error" => {
            match incomplete_finish_reason(&parsed) {
                Some(finish_reason) => vec![build_chat_chunk(
                    state,
                    json!({}),
                    Some(finish_reason),
                    parsed.get("response").and_then(|value| value.get("usage")),
                )],
                None => vec![json!({"error": stream_failure(&parsed)})],
            }
        }
        _ => {
            let _ = &event.event;
            Vec::new()
        }
    }
}

fn build_chat_chunk(
    state: &ChatStreamState,
    delta: Value,
    finish_reason: Option<&str>,
    usage: Option<&Value>,
) -> Value {
    let mut root = Map::new();
    root.insert("id".to_string(), Value::String(state.response_id.clone()));
    root.insert(
        "object".to_string(),
        Value::String("chat.completion.chunk".to_string()),
    );
    root.insert(
        "created".to_string(),
        Value::Number(serde_json::Number::from(state.created_at.max(0))),
    );
    root.insert("model".to_string(), Value::String(state.model.clone()));

    let mut choice = Map::new();
    choice.insert(
        "index".to_string(),
        Value::Number(serde_json::Number::from(0)),
    );
    choice.insert("delta".to_string(), delta);
    choice.insert(
        "finish_reason".to_string(),
        finish_reason
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null),
    );
    choice.insert(
        "native_finish_reason".to_string(),
        finish_reason
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null),
    );

    root.insert(
        "choices".to_string(),
        Value::Array(vec![Value::Object(choice)]),
    );
    if let Some(usage) = usage {
        root.insert("usage".to_string(), build_openai_usage(usage));
    }
    Value::Object(root)
}

impl SseDecoder {
    fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buffer.extend_from_slice(chunk);
        self.take_ready_events()
    }

    fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = self.take_ready_events();
        if !self.buffer.is_empty() {
            if let Some(event) = parse_sse_event(&self.buffer) {
                events.push(event);
            }
            self.buffer.clear();
        }
        events
    }

    fn take_ready_events(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        while let Some(boundary) = find_sse_boundary(&self.buffer) {
            let block = self.buffer.drain(..boundary).collect::<Vec<_>>();
            let delimiter = if self.buffer.starts_with(b"\r\n\r\n") {
                4
            } else {
                2
            };
            self.buffer.drain(..delimiter);
            if let Some(event) = parse_sse_event(&block) {
                events.push(event);
            }
        }
        events
    }
}

fn find_sse_boundary(buffer: &[u8]) -> Option<usize> {
    // Respect wire order even when adjacent events use different line endings.
    buffer.iter().enumerate().position(|(i, byte)| match byte {
        b'\n' => buffer[i..].starts_with(b"\n\n"),
        b'\r' => buffer[i..].starts_with(b"\r\n\r\n"),
        _ => false,
    })
}

fn parse_sse_event(block: &[u8]) -> Option<SseEvent> {
    let text = String::from_utf8_lossy(block);
    let mut event = None;
    let mut data_lines = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(value) = line.strip_prefix("event:") {
            event = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("data:") {
            data_lines.push(value.trim_start().to_string());
        }
    }

    if data_lines.is_empty() {
        return None;
    }

    Some(SseEvent {
        event,
        data: data_lines.join("\n"),
    })
}

fn json_error_response(status: StatusCode, message: &str) -> Response<Body> {
    let mut response = Json(json!({
        "error": {
            "message": message,
        }
    }))
    .into_response();
    *response.status_mut() = status;
    response
}

async fn update_proxy_target(context: &ProxyContext, candidate: &ProxyCandidate) {
    let mut snapshot = context.shared.lock().await;
    snapshot.active_account_id = Some(candidate.account_id.clone());
    snapshot.active_account_label = Some(candidate.label.clone());
}

async fn update_proxy_error(context: &ProxyContext, error: Option<String>) {
    let mut snapshot = context.shared.lock().await;
    snapshot.last_error = error;
}

fn snapshot_handle_state(handle: &ApiProxyRuntimeHandle) -> ApiProxyHandleState {
    ApiProxyHandleState {
        pool: handle.pool,
        port: handle.port,
        api_key: handle.api_key.clone(),
        task_finished: handle.task.is_finished(),
        shared: handle.shared.clone(),
    }
}

async fn status_from_handle_state(handle: ApiProxyHandleState) -> ApiProxyStatus {
    let snapshot = handle.shared.lock().await.clone();
    if handle.task_finished {
        ApiProxyStatus {
            running: false,
            port: None,
            api_key: Some(read_current_api_key(&handle.api_key)),
            base_url: None,
            active_account_id: snapshot.active_account_id,
            active_account_label: snapshot.active_account_label,
            last_error: snapshot.last_error,
            available_accounts: 0,
            config_active: false,
        }
    } else {
        ApiProxyStatus {
            running: true,
            port: Some(handle.port),
            api_key: Some(read_current_api_key(&handle.api_key)),
            base_url: Some(proxy_base_url(handle.pool, handle.port)),
            active_account_id: snapshot.active_account_id,
            active_account_label: snapshot.active_account_label,
            last_error: snapshot.last_error,
            available_accounts: 0,
            config_active: false,
        }
    }
}

fn stopped_status(api_key: Option<String>, last_error: Option<String>) -> ApiProxyStatus {
    ApiProxyStatus {
        running: false,
        port: None,
        api_key,
        base_url: None,
        active_account_id: None,
        active_account_label: None,
        last_error,
        available_accounts: 0,
        config_active: false,
    }
}

fn resolve_upstream_base_url(configured: &str, family: UpstreamRouteFamily) -> String {
    let base = configured.trim().trim_end_matches('/');
    let base = base.strip_suffix("/responses").unwrap_or(base);
    let base = base.strip_suffix("/codex").unwrap_or(base);
    let base = if base.ends_with("/backend-api") {
        base.to_owned()
    } else {
        format!("{base}/backend-api")
    };
    match family {
        UpstreamRouteFamily::Codex => format!("{base}/codex"),
        UpstreamRouteFamily::General => base,
    }
}
fn resolve_codex_upstream_base_url() -> String {
    resolve_upstream_base_url(&resolve_chatgpt_base_origin(), UpstreamRouteFamily::Codex)
}

fn proxy_base_url(pool: Pool, port: u16) -> String {
    format!("http://127.0.0.1:{port}{}", pool.base_path())
}

fn resolve_proxy_request_body_limit_bytes() -> usize {
    resolve_proxy_request_body_limit_bytes_from_mib_value(
        std::env::var(PROXY_REQUEST_BODY_LIMIT_MIB_ENV_VAR)
            .ok()
            .as_deref(),
    )
}

fn resolve_proxy_request_body_limit_bytes_from_mib_value(value: Option<&str>) -> usize {
    parse_proxy_request_body_limit_mib(value)
        .and_then(|mib| mib.checked_mul(1024 * 1024))
        .unwrap_or(DEFAULT_PROXY_REQUEST_BODY_LIMIT_BYTES)
}

fn parse_proxy_request_body_limit_mib(value: Option<&str>) -> Option<usize> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }

    match raw.parse::<usize>() {
        Ok(parsed) if parsed > 0 => Some(parsed),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::compare_proxy_candidates;
    use super::compare_runtime_proxy_candidates;
    use super::convert_completed_response_to_chat_completion;
    use super::convert_openai_chat_request_to_codex;
    use super::extract_completed_response_from_sse;
    use super::local_codex_version;
    use super::map_client_model_to_upstream;
    use super::normalize_model_for_client;
    use super::normalize_openai_responses_request;
    use super::parse_codex_version_from_user_agent;
    use super::parse_proxy_request_body_limit_mib;
    use super::resolve_codex_client_version;
    use super::resolve_proxy_request_body_limit_bytes_from_mib_value;
    use super::rewrite_response_models_for_client;
    use super::rewrite_sse_event_data_models_for_client;
    use super::translate_sse_event_to_chat_chunk;
    use super::usage_refresh_candidates_for_tick;
    use super::ChatStreamState;
    use super::ProxyCandidate;
    use super::SseEvent;
    use super::DEFAULT_PROXY_REQUEST_BODY_LIMIT_BYTES;
    use super::{
        new_proxy_storage_context, persist_candidate_usage_result,
        persist_refreshed_candidate_auth, refresh_proxy_candidate_auth,
    };
    use crate::models::Pool;
    use crate::models::UsageSnapshot;
    use crate::models::UsageWindow;
    use crate::store::{
        account_store_path_from_data_dir, load_store_from_path, save_store_to_path,
    };
    use serde_json::json;
    use std::sync::Arc;

    /// The daemon's Claude pool: its own accounts.json, the usage it asks
    /// for itself, and Anthropic's API passed through with each login.
    #[tokio::test]
    async fn a_claude_daemon_serves_messages_with_the_logins_it_keeps() {
        use axum::{extract::Request, routing::any, Router};
        let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let log = requests.clone();
        let router = Router::new().fallback(any(move |request: Request| {
            let log = log.clone();
            async move {
                let path = request.uri().path().to_owned();
                let auth = request
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                log.lock().unwrap().push((path.clone(), auth));
                let body = if path.starts_with("/api/oauth/usage") {
                    json!({"five_hour": {"utilization": 10}, "seven_day": {"utilization": 20}})
                } else {
                    json!({"type": "message", "content": []})
                };
                ([("content-type", "application/json")], body.to_string())
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let path = super::account_store_path_from_data_dir(dir.path());
        let mut store = super::load_store_from_path(&path).unwrap();
        store.accounts.push(
            serde_json::from_value(json!({
                "id": "alice", "label": "Alice", "accountId": "acct-alice", "addedAt": 1, "updatedAt": 1,
                "authJson": {"claudeAiOauth": {"accessToken": "alice-access", "refreshToken": "alice-refresh", "expiresAt": 4_000_000_000_000_i64}}
            }))
            .unwrap(),
        );
        super::save_store_to_path(&path, &store).unwrap();
        let mut storage = super::new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        storage.pool = crate::models::Pool::Claude;
        storage.upstream_base_url = Some(base);
        let slot = tokio::sync::Mutex::new(None);
        let status = super::start_api_proxy_with_runtime(&storage, &slot, Some(0), "127.0.0.1")
            .await
            .unwrap();
        // The daemon's key file is the one its status reads.
        assert!(dir.path().join("api-proxy.key").exists());
        let url = format!("{}/v1/messages", status.base_url.unwrap());
        let response = reqwest::Client::new()
            .post(url)
            .bearer_auth(status.api_key.unwrap())
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let seen = requests.lock().unwrap().clone();
        assert!(seen.contains(&("/v1/messages".into(), "Bearer alice-access".into())));
        // Its usage is asked for and kept, as the Codex daemon keeps its own.
        for _ in 0..50 {
            if super::load_store_from_path(&path).unwrap().accounts[0]
                .usage
                .is_some()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let usage = super::load_store_from_path(&path).unwrap().accounts[0]
            .usage
            .clone()
            .unwrap();
        assert_eq!(usage.one_week.unwrap().used_percent, 20.0);
        super::stop_api_proxy_with_runtime(&storage, &slot)
            .await
            .unwrap();

        // A Sub2api provider in use is sent its gateway's requests, with the
        // key of its settings in the header they name.
        let gateway = format!("{}/gateway", storage.upstream_base_url.clone().unwrap());
        let provider: super::StoredAccount = serde_json::from_value(json!({
            "id": "claude-sub2api-provider:p", "label": "Team", "accountId": "route",
            "addedAt": 1, "updatedAt": 1,
            "authJson": {"copoolProvider": {"id": "p", "baseUrl": gateway, "apiKey": "sk-team",
                "authHeader": "x-api-key", "preferred": true}}
        }))
        .unwrap();
        storage.provider_candidates = Some(Arc::new(move || Ok(vec![provider.clone()])));
        storage.prefer_local_selection = true;
        let status = super::start_api_proxy_with_runtime(&storage, &slot, Some(0), "127.0.0.1")
            .await
            .unwrap();
        requests.lock().unwrap().clear();
        let response = reqwest::Client::new()
            .post(format!("{}/v1/messages", status.base_url.unwrap()))
            .header("x-api-key", status.api_key.unwrap())
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        // No OAuth credential goes to a gateway: its key goes in x-api-key.
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.0 == "/gateway/v1/messages")
                .cloned(),
            Some(("/gateway/v1/messages".into(), String::new()))
        );
        super::stop_api_proxy_with_runtime(&storage, &slot)
            .await
            .unwrap();
    }

    /// Providers' keys, which may take a shell seconds to give, are looked
    /// up without the store's lock.
    #[tokio::test]
    async fn provider_keys_are_looked_up_without_the_stores_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store_lock = Arc::new(tokio::sync::Mutex::new(()));
        let mut storage =
            new_proxy_storage_context(dir.path().to_path_buf(), store_lock.clone(), false);
        let free = Arc::new(std::sync::Mutex::new(None));
        let (lock, seen) = (store_lock.clone(), free.clone());
        storage.provider_candidates = Some(Arc::new(move || {
            *seen.lock().unwrap() = Some(lock.try_lock().is_ok());
            Ok(Vec::new())
        }));
        super::load_proxy_candidates(&storage).await.unwrap();
        assert_eq!(*free.lock().unwrap(), Some(true));
    }

    /// A gateway's key in x-api-key, which a redirect to another host
    /// would carry along, never follows a redirect.
    #[tokio::test]
    async fn a_claude_gateway_key_in_x_api_key_is_not_sent_where_it_redirects() {
        use axum::{extract::Request, routing::any, Router};
        let elsewhere = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = elsewhere.clone();
        let other = Router::new().fallback(any(move |request: Request| {
            let seen = seen.clone();
            async move {
                let key = request.headers().get("x-api-key");
                seen.lock().unwrap().push(
                    key.and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned(),
                );
                "{}"
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, other).await.unwrap() });
        let gateway = Router::new().fallback(any(move |request: Request| {
            let location = format!("{other_base}{}", request.uri().path());
            async move {
                (
                    axum::http::StatusCode::TEMPORARY_REDIRECT,
                    [("location", location)],
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, gateway).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let mut storage = super::new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        storage.pool = crate::models::Pool::Claude;
        storage.upstream_base_url = Some(base.clone());
        let provider: super::StoredAccount = serde_json::from_value(json!({
            "id": "claude-sub2api-provider:p", "label": "Team", "accountId": "route",
            "addedAt": 1, "updatedAt": 1,
            "authJson": {"copoolProvider": {"id": "p", "baseUrl": base, "apiKey": "sk-team",
                "authHeader": "x-api-key", "preferred": true}}
        }))
        .unwrap();
        storage.provider_candidates = Some(Arc::new(move || Ok(vec![provider.clone()])));
        storage.prefer_local_selection = true;
        let slot = tokio::sync::Mutex::new(None);
        let status = super::start_api_proxy_with_runtime(&storage, &slot, Some(0), "127.0.0.1")
            .await
            .unwrap();
        // As Claude Code, which follows no redirect either.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let response = client
            .post(format!("{}/v1/messages", status.base_url.unwrap()))
            .header("x-api-key", status.api_key.unwrap())
            .body("{}")
            .send()
            .await
            .unwrap();
        assert!(response.status().is_redirection());
        assert!(elsewhere.lock().unwrap().is_empty());
        super::stop_api_proxy_with_runtime(&storage, &slot)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn account_proxy_is_fallback_for_forwarding_candidates_without_persisting() {
        let dir = tempfile::tempdir().unwrap();
        let mut storage = super::new_proxy_storage_context(
            dir.path().to_path_buf(),
            std::sync::Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        let path = super::account_store_path_from_data_dir(dir.path());
        let mut store = super::load_store_from_path(&path).unwrap();
        store.accounts.push(
            serde_json::from_value(json!({
                "id":"alice", "label":"Alice", "accountId":"alice", "addedAt":1,"updatedAt":1,
                "authJson":{"tokens":{"access_token":"synthetic-access","id_token":"synthetic-id","account_id":"alice"}},
                "proxyURL":"http://127.0.0.1:7891"
            }))
            .unwrap(),
        );
        super::save_store_to_path(&path, &store).unwrap();
        storage.account_proxy = Some(std::sync::Arc::new(|| Ok("http://127.0.0.1:7890".into())));
        let candidates = super::load_proxy_candidates(&storage).await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].proxy_url, "http://127.0.0.1:7891");
        assert_eq!(
            super::load_store_from_path(&path).unwrap().accounts[0].proxy_url,
            "http://127.0.0.1:7891"
        );
        store.accounts[0].proxy_url.clear();
        super::save_store_to_path(&path, &store).unwrap();
        assert_eq!(
            super::load_proxy_candidates(&storage).await.unwrap()[0].proxy_url,
            "http://127.0.0.1:7890"
        );
        assert!(super::load_store_from_path(&path).unwrap().accounts[0]
            .proxy_url
            .is_empty());
        let mut provider = store.accounts[0].clone();
        provider.id = "provider".into();
        provider.auth_json["copoolProvider"] = json!({"apiKey":"synthetic-provider-key"});
        storage.provider_candidates = Some(Arc::new(move || Ok(vec![provider.clone()])));
        let candidates = super::load_proxy_candidates(&storage).await.unwrap();
        assert_eq!(
            candidates
                .iter()
                .find(|c| c.id == "alice")
                .unwrap()
                .proxy_url,
            "http://127.0.0.1:7890"
        );
        assert!(candidates
            .iter()
            .find(|c| c.id == "provider")
            .unwrap()
            .proxy_url
            .is_empty());
        storage.account_proxy = Some(std::sync::Arc::new(|| Ok(String::new())));
        assert_eq!(
            super::load_proxy_candidates(&storage).await.unwrap()[0].proxy_url,
            ""
        );
    }

    #[test]
    fn parses_codex_version_only_from_recognized_user_agent_products() {
        assert_eq!(
            parse_codex_version_from_user_agent(
                "codex_exec/7.8.9 (Mac OS 26.0.1; arm64) Apple_Terminal/464"
            ),
            Some("7.8.9")
        );
        assert_eq!(
            parse_codex_version_from_user_agent("codex_cli_rs/6.7.8 (Linux; x86_64)"),
            Some("6.7.8")
        );
        assert_eq!(
            parse_codex_version_from_user_agent("openai-python/1.101.0 Python/3.13"),
            None
        );
        assert_eq!(
            parse_codex_version_from_user_agent("codex_exec/not-a-version"),
            None
        );
    }

    #[test]
    fn detects_cli_version_or_uses_pinned_fallback() {
        use super::codex_version_or_default;
        assert_eq!(
            codex_version_or_default(Some("codex-cli 0.185.2-alpha.1\r\n")),
            "0.185.2-alpha.1"
        );
        for output in [
            None,
            Some(""),
            Some("codex-cli unknown"),
            Some("node 20.1.0"),
        ] {
            assert_eq!(codex_version_or_default(output), "0.177.4");
        }
    }

    #[tokio::test]
    async fn resolves_codex_version_from_explicit_header_then_user_agent_then_local_cli() {
        let ua = "codex-tui/0.181.1 (Mac OS 26.0.1; arm64)";
        assert_eq!(
            resolve_codex_client_version(Some("9.9.9"), ua).await,
            "9.9.9"
        );
        assert_eq!(resolve_codex_client_version(None, ua).await, "0.181.1");
        let version = local_codex_version().await;
        assert_eq!(
            resolve_codex_client_version(None, "openai-python/1.101.0").await,
            version
        );
        assert_eq!(
            super::codex_client(&axum::http::HeaderMap::new()).await,
            (format!("codex_cli_rs/{version}"), version)
        );
    }

    #[test]
    fn converts_chat_request_to_codex_payload() {
        let request = json!({
            "model": "gpt-5",
            "stream": false,
            "messages": [
                { "role": "system", "content": "You are terse." },
                { "role": "user", "content": "1+1 等于几？" }
            ]
        });

        let (payload, downstream_stream) =
            convert_openai_chat_request_to_codex(&request).expect("payload should convert");

        assert!(!downstream_stream);
        assert_eq!(
            payload.get("model").and_then(|value| value.as_str()),
            Some("gpt-5")
        );
        assert_eq!(
            payload.get("stream").and_then(|value| value.as_bool()),
            Some(true)
        );
        assert_eq!(
            payload.get("store").and_then(|value| value.as_bool()),
            Some(false)
        );
        assert_eq!(
            payload
                .get("input")
                .and_then(|value| value.as_array())
                .map(|items| items.len()),
            Some(2)
        );
        assert_eq!(
            payload
                .get("input")
                .and_then(|value| value.get(0))
                .and_then(|value| value.get("role"))
                .and_then(|value| value.as_str()),
            Some("developer")
        );
    }

    #[test]
    fn maps_chat_request_model_alias_to_upstream() {
        let request = json!({
            "model": "gpt-5-4",
            "messages": [
                { "role": "user", "content": "hello" }
            ]
        });

        let (payload, _) =
            convert_openai_chat_request_to_codex(&request).expect("payload should convert");

        assert_eq!(
            payload.get("model").and_then(|value| value.as_str()),
            Some("gpt-5.4")
        );
    }

    #[test]
    fn maps_chat_json_object_response_format_to_upstream_text_format() {
        let request = json!({
            "model": "gpt-5.4",
            "messages": [
                { "role": "user", "content": "return valid json" }
            ],
            "response_format": {
                "type": "json_object"
            }
        });

        let (payload, _) =
            convert_openai_chat_request_to_codex(&request).expect("payload should convert");

        assert_eq!(
            payload
                .get("text")
                .and_then(|value| value.get("format"))
                .and_then(|value| value.get("type"))
                .and_then(|value| value.as_str()),
            Some("json_object")
        );
    }

    #[test]
    fn accepts_responses_style_input_on_chat_completions_route() {
        let request = json!({
            "model": "gpt-5-4",
            "input": "hello"
        });

        let (payload, downstream_stream) =
            convert_openai_chat_request_to_codex(&request).expect("payload should convert");

        assert!(!downstream_stream);
        assert_eq!(
            payload.get("model").and_then(|value| value.as_str()),
            Some("gpt-5.4")
        );
        let input = payload
            .get("input")
            .and_then(|value| value.as_array())
            .expect("input should normalize to message array");
        assert_eq!(input.len(), 1);
        assert_eq!(
            input[0]
                .get("content")
                .and_then(|value| value.as_array())
                .and_then(|value| value.first())
                .and_then(|value| value.get("text"))
                .and_then(|value| value.as_str()),
            Some("hello")
        );
        assert_eq!(
            payload.get("stream").and_then(|value| value.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn maps_responses_request_model_alias_to_upstream() {
        let request = json!({
            "model": "gpt-5-4",
            "input": "hello"
        });

        let (payload, downstream_stream) =
            normalize_openai_responses_request(request).expect("request should normalize");

        assert!(!downstream_stream);
        assert_eq!(
            payload.get("model").and_then(|value| value.as_str()),
            Some("gpt-5.4")
        );
        assert_eq!(
            payload
                .get("input")
                .and_then(|value| value.as_array())
                .and_then(|value| value.first())
                .and_then(|value| value.get("type"))
                .and_then(|value| value.as_str()),
            Some("message")
        );
        assert_eq!(
            payload
                .get("input")
                .and_then(|value| value.as_array())
                .and_then(|value| value.first())
                .and_then(|value| value.get("content"))
                .and_then(|value| value.as_array())
                .and_then(|value| value.first())
                .and_then(|value| value.get("type"))
                .and_then(|value| value.as_str()),
            Some("input_text")
        );
    }

    #[test]
    fn strips_responses_parameters_rejected_by_codex_upstream() {
        let request = json!({
            "model": "gpt-5.4",
            "input": "hello",
            "max_output_tokens": 32,
            "temperature": 0.1
        });

        let (payload, _) =
            normalize_openai_responses_request(request).expect("request should normalize");

        assert!(payload.get("max_output_tokens").is_none());
        assert!(payload.get("temperature").is_none());
    }

    #[test]
    fn maps_display_model_names_to_upstream() {
        assert_eq!(
            map_client_model_to_upstream("GPT-5.4").expect("display model should map"),
            "gpt-5.4"
        );
        assert_eq!(
            map_client_model_to_upstream("GPT-5.4-Mini").expect("display model should map"),
            "gpt-5.4-mini"
        );
        assert_eq!(
            map_client_model_to_upstream("GPT-5.3-Codex").expect("display model should map"),
            "gpt-5.3-codex"
        );
    }

    #[test]
    fn maps_display_model_alias_names_to_upstream() {
        assert_eq!(
            map_client_model_to_upstream("GPT-5.4-Low").expect("alias model should map"),
            "gpt-5.4"
        );
        assert_eq!(
            map_client_model_to_upstream("GPT-5.4-High").expect("alias model should map"),
            "gpt-5.4"
        );
        assert_eq!(
            map_client_model_to_upstream("GPT-5.4-Mini-High").expect("alias model should map"),
            "gpt-5.4-mini"
        );
        assert_eq!(
            map_client_model_to_upstream("GPT-5.4-Mini-xHigh").expect("alias model should map"),
            "gpt-5.4-mini"
        );
        assert_eq!(
            map_client_model_to_upstream("GPT-5.3-Codex-Medium").expect("alias model should map"),
            "gpt-5.3-codex"
        );
    }

    #[test]
    fn normalizes_upstream_models_for_client_display() {
        assert_eq!(normalize_model_for_client("gpt-5"), "GPT-5");
        assert_eq!(normalize_model_for_client("gpt-5.3-codex"), "GPT-5.3-Codex");
        assert_eq!(normalize_model_for_client("gpt-5-4"), "GPT-5.4");
        assert_eq!(normalize_model_for_client("gpt-5-4-mini"), "GPT-5.4-Mini");
        assert_eq!(normalize_model_for_client("gpt-5-4-xhigh"), "GPT-5.4-xHigh");
        assert_eq!(
            normalize_model_for_client("gpt5.4-2026-03-09"),
            "GPT-5.4-2026-03-09"
        );
    }

    #[test]
    fn accepts_chat_request_with_dot_gpt_5_4_name() {
        let request = json!({
            "model": "gpt-5.4",
            "messages": [
                { "role": "user", "content": "hello" }
            ]
        });

        let (payload, _) =
            convert_openai_chat_request_to_codex(&request).expect("request should convert");
        assert_eq!(
            payload.get("model").and_then(|value| value.as_str()),
            Some("gpt-5.4")
        );
    }

    #[test]
    fn accepts_responses_request_with_legacy_gpt5_4_name() {
        let request = json!({
            "model": "gpt5.4",
            "input": "hello"
        });

        let (payload, _) =
            normalize_openai_responses_request(request).expect("request should normalize");
        assert_eq!(
            payload.get("model").and_then(|value| value.as_str()),
            Some("gpt-5.4")
        );
    }

    #[test]
    fn drops_unsupported_forwarding_fields_from_responses_request() {
        let request = json!({
            "model": "gpt-5.4",
            "input": "hello",
            "prompt_cache_key": "factory-droid",
            "prompt_cache_retention": "24h",
            "safety_identifier": "user-123",
            "service_tier": "auto"
        });

        let (payload, _) =
            normalize_openai_responses_request(request).expect("request should normalize");

        assert!(payload.get("prompt_cache_key").is_none());
        assert!(payload.get("prompt_cache_retention").is_none());
        assert!(payload.get("safety_identifier").is_none());
        assert!(payload.get("service_tier").is_none());
    }

    #[test]
    fn injects_reasoning_effort_from_model_alias_when_missing() {
        let request = json!({
            "model": "GPT-5.4-High",
            "input": "hello"
        });

        let (payload, _) =
            normalize_openai_responses_request(request).expect("request should normalize");

        assert_eq!(
            payload
                .get("reasoning")
                .and_then(|value| value.get("effort"))
                .and_then(|value| value.as_str()),
            Some("high")
        );
        assert_eq!(
            payload
                .get("reasoning")
                .and_then(|value| value.get("summary"))
                .and_then(|value| value.as_str()),
            Some("auto")
        );
    }

    #[test]
    fn keeps_explicit_reasoning_effort_over_model_alias_default() {
        let request = json!({
            "model": "GPT-5.4-High",
            "input": "hello",
            "reasoning": {
                "effort": "low"
            }
        });

        let (payload, _) =
            normalize_openai_responses_request(request).expect("request should normalize");

        assert_eq!(
            payload
                .get("reasoning")
                .and_then(|value| value.get("effort"))
                .and_then(|value| value.as_str()),
            Some("low")
        );
    }

    #[test]
    fn chat_conversion_injects_reasoning_effort_from_model_alias() {
        let request = json!({
            "model": "GPT-5.3-Codex-High",
            "messages": [
                { "role": "user", "content": "hello" }
            ]
        });

        let (payload, _) =
            convert_openai_chat_request_to_codex(&request).expect("request should convert");

        assert_eq!(
            payload
                .get("reasoning")
                .and_then(|value| value.get("effort"))
                .and_then(|value| value.as_str()),
            Some("high")
        );
    }

    #[test]
    fn extracts_completed_response_from_sse_body() {
        let body = br#"event: response.completed
data: {"type":"response.completed","response":{"id":"resp_123","created_at":1,"model":"gpt-5","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"2"}]}],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}

"#;

        let response =
            extract_completed_response_from_sse(body).expect("response.completed expected");
        assert_eq!(
            response.get("id").and_then(|value| value.as_str()),
            Some("resp_123")
        );
        assert_eq!(
            response
                .get("output")
                .and_then(|value| value.get(0))
                .and_then(|value| value.get("type"))
                .and_then(|value| value.as_str()),
            Some("message")
        );
    }

    #[test]
    fn extracts_completed_response_from_sse_body_when_output_only_exists_in_output_item_done() {
        let body = br#"event: response.output_item.done
data: {"type":"response.output_item.done","item":{"id":"msg_123","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK"}]},"output_index":1,"sequence_number":9}

event: response.completed
data: {"type":"response.completed","response":{"id":"resp_123","created_at":1,"model":"gpt-5","status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}

"#;

        let response =
            extract_completed_response_from_sse(body).expect("response.completed expected");
        assert_eq!(
            response
                .get("output")
                .and_then(|value| value.get(0))
                .and_then(|value| value.get("content"))
                .and_then(|value| value.get(0))
                .and_then(|value| value.get("text"))
                .and_then(|value| value.as_str()),
            Some("OK")
        );
    }

    #[test]
    fn converts_completed_response_to_chat_completion() {
        let response = json!({
            "id": "resp_123",
            "created_at": 1772966030i64,
            "model": "gpt-5-2025-08-07",
            "status": "completed",
            "output": [
                {
                    "type": "reasoning",
                    "summary": [
                        { "type": "summary_text", "text": "math" }
                    ]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        { "type": "output_text", "text": "2" }
                    ]
                }
            ],
            "usage": {
                "input_tokens": 17,
                "output_tokens": 85,
                "total_tokens": 102,
                "input_tokens_details": { "cached_tokens": 0 },
                "output_tokens_details": { "reasoning_tokens": 64 }
            }
        });

        let converted = convert_completed_response_to_chat_completion(&response);
        assert_eq!(
            converted
                .get("choices")
                .and_then(|value| value.get(0))
                .and_then(|value| value.get("message"))
                .and_then(|value| value.get("content"))
                .and_then(|value| value.as_str()),
            Some("2")
        );
        assert_eq!(
            converted
                .get("usage")
                .and_then(|value| value.get("completion_tokens"))
                .and_then(|value| value.as_i64()),
            Some(85)
        );
    }

    #[test]
    fn maps_completed_response_model_alias_back_to_client() {
        let response = json!({
            "id": "resp_123",
            "created_at": 1772966030i64,
            "model": "gpt5.4-2026-03-09",
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        { "type": "output_text", "text": "2" }
                    ]
                }
            ]
        });

        let converted = convert_completed_response_to_chat_completion(&response);

        assert_eq!(
            converted.get("model").and_then(|value| value.as_str()),
            Some("GPT-5.4-2026-03-09")
        );
    }

    #[test]
    fn rewrites_responses_payload_models_for_client() {
        let response = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_123",
                "model": "gpt5.4",
                "status": "completed"
            }
        });

        let rewritten = rewrite_response_models_for_client(response);

        assert_eq!(
            rewritten
                .get("response")
                .and_then(|value| value.get("model"))
                .and_then(|value| value.as_str()),
            Some("GPT-5.4")
        );
    }

    #[test]
    fn rewrites_sse_event_models_for_client() {
        let data = r#"{"type":"response.created","response":{"id":"resp_123","model":"gpt5.4"}}"#;

        let rewritten = rewrite_sse_event_data_models_for_client(data);
        let parsed: serde_json::Value =
            serde_json::from_str(&rewritten).expect("rewritten event should stay valid json");

        assert_eq!(
            parsed
                .get("response")
                .and_then(|value| value.get("model"))
                .and_then(|value| value.as_str()),
            Some("GPT-5.4")
        );
    }

    #[test]
    fn streaming_failures_reach_the_chat_client() {
        let event = |data: serde_json::Value| SseEvent {
            event: data["type"].as_str().map(str::to_owned),
            data: data.to_string(),
        };
        let mut state = ChatStreamState::default();
        let failed = event(
            json!({"type": "response.failed", "response": {"status": "failed",
            "error": {"code": "server_error", "message": "The model failed"}}}),
        );
        assert_eq!(
            translate_sse_event_to_chat_chunk(&failed, &mut state),
            [
                json!({"error": {"message": "The model failed", "type": "upstream_error",
                "code": "server_error"}})
            ]
        );
        let error = event(json!({"type": "error", "error": {"message": "Rate limited"}}));
        assert_eq!(
            translate_sse_event_to_chat_chunk(&error, &mut state)[0]["error"]["message"],
            "Rate limited"
        );
        let cut_off = |reason: &str| {
            event(
                json!({"type": "response.incomplete", "response": {"status": "incomplete",
                "incomplete_details": {"reason": reason}}}),
            )
        };
        let chunks = translate_sse_event_to_chat_chunk(&cut_off("max_output_tokens"), &mut state);
        assert_eq!(chunks[0]["choices"][0]["finish_reason"], "length");
        let chunks = translate_sse_event_to_chat_chunk(&cut_off("other"), &mut state);
        assert_eq!(
            chunks[0]["error"]["message"],
            "The upstream response is incomplete: other"
        );
        // Without streaming, the reported failure is the error.
        let body = format!("event: response.failed\ndata: {}\n\n", failed.data);
        assert_eq!(
            extract_completed_response_from_sse(body.as_bytes()).unwrap_err(),
            "The model failed"
        );
    }

    #[test]
    fn streaming_completed_without_tool_calls_finishes_with_stop() {
        let mut state = ChatStreamState::default();
        let created = SseEvent {
            event: Some("response.created".to_string()),
            data: json!({
                "type": "response.created",
                "response": {
                    "id": "resp_123",
                    "created_at": 1,
                    "model": "gpt-5"
                }
            })
            .to_string(),
        };
        let completed = SseEvent {
            event: Some("response.completed".to_string()),
            data: json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_123",
                    "created_at": 1,
                    "model": "gpt-5",
                    "status": "completed"
                }
            })
            .to_string(),
        };

        assert!(translate_sse_event_to_chat_chunk(&created, &mut state).is_empty());

        let chunks = translate_sse_event_to_chat_chunk(&completed, &mut state);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0]
                .get("choices")
                .and_then(|value| value.get(0))
                .and_then(|value| value.get("finish_reason"))
                .and_then(|value| value.as_str()),
            Some("stop")
        );
    }

    #[test]
    fn streaming_first_tool_call_uses_zero_based_index() {
        let mut state = ChatStreamState::default();
        let added = SseEvent {
            event: Some("response.output_item.added".to_string()),
            data: json!({
                "type": "response.output_item.added",
                "item": {
                    "type": "function_call",
                    "call_id": "call_123",
                    "name": "lookup_weather"
                }
            })
            .to_string(),
        };

        let chunks = translate_sse_event_to_chat_chunk(&added, &mut state);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0]
                .get("choices")
                .and_then(|value| value.get(0))
                .and_then(|value| value.get("delta"))
                .and_then(|value| value.get("tool_calls"))
                .and_then(|value| value.get(0))
                .and_then(|value| value.get("index"))
                .and_then(|value| value.as_i64()),
            Some(0)
        );
    }

    /// Parallel calls' arguments interleave: each event goes to the call it
    /// names, by its output index or else its item id.
    #[test]
    fn interleaved_tool_arguments_follow_their_own_call() {
        let mut state = ChatStreamState::default();
        let mut translate = |data: serde_json::Value| {
            let event = SseEvent {
                event: None,
                data: data.to_string(),
            };
            translate_sse_event_to_chat_chunk(&event, &mut state)
        };
        let call_index = |chunks: &[serde_json::Value]| {
            chunks
                .iter()
                .map(|chunk| chunk["choices"][0]["delta"]["tool_calls"][0]["index"].clone())
                .collect::<Vec<_>>()
        };
        for index in 0..2 {
            let added = translate(json!({
                "type": "response.output_item.added", "output_index": index,
                "item": {
                    "type": "function_call", "id": format!("fc_{index}"),
                    "call_id": format!("call_{index}"), "name": "tool"
                }
            }));
            assert_eq!(call_index(&added), [json!(index)]);
        }
        let by_output_index = translate(json!({
            "type": "response.function_call_arguments.delta", "output_index": 0,
            "item_id": "fc_0", "delta": "{\"a\":1}"
        }));
        assert_eq!(call_index(&by_output_index), [json!(0)]);
        let by_item_id = translate(json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_0", "delta": "{\"b\":2}"
        }));
        assert_eq!(call_index(&by_item_id), [json!(0)]);
        // The second call streamed no delta: its arguments come whole.
        let done = translate(json!({
            "type": "response.function_call_arguments.done", "output_index": 1,
            "item_id": "fc_1", "arguments": "{\"c\":3}"
        }));
        assert_eq!(call_index(&done), [json!(1)]);
        assert_eq!(
            done[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"c\":3}"
        );
        // The first call's whole arguments repeat what its deltas sent.
        let repeated = translate(json!({
            "type": "response.function_call_arguments.done", "output_index": 0,
            "item_id": "fc_0", "arguments": "{\"a\":1}"
        }));
        assert!(repeated.is_empty());
        for index in [1, 0] {
            let item_done = translate(json!({
                "type": "response.output_item.done", "output_index": index,
                "item": {"type": "function_call", "id": format!("fc_{index}")}
            }));
            assert!(item_done.is_empty());
        }
    }

    /// A call that names neither key keeps the latest call's index.
    #[test]
    fn unnamed_tool_arguments_go_to_the_latest_call() {
        let mut state = ChatStreamState::default();
        let mut translate = |data: serde_json::Value| {
            let event = SseEvent {
                event: None,
                data: data.to_string(),
            };
            translate_sse_event_to_chat_chunk(&event, &mut state)
        };
        translate(json!({
            "type": "response.output_item.added",
            "item": {"type": "function_call", "call_id": "call_0", "name": "tool"}
        }));
        let delta = translate(json!({
            "type": "response.function_call_arguments.delta", "delta": "{}"
        }));
        assert_eq!(delta[0]["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
        let item_done = translate(json!({
            "type": "response.output_item.done",
            "item": {"type": "function_call", "call_id": "call_0", "name": "tool"}
        }));
        assert!(item_done.is_empty());
        // A call first seen when done is sent whole, as the next call.
        let late = translate(json!({
            "type": "response.output_item.done",
            "item": {"type": "function_call", "call_id": "call_1", "name": "tool", "arguments": "{}"}
        }));
        assert_eq!(late[0]["choices"][0]["delta"]["tool_calls"][0]["index"], 1);
    }

    #[test]
    fn parses_proxy_request_body_limit_mib_from_valid_value() {
        assert_eq!(parse_proxy_request_body_limit_mib(Some("1024")), Some(1024));
    }

    #[test]
    fn ignores_invalid_proxy_request_body_limit_values() {
        assert_eq!(parse_proxy_request_body_limit_mib(Some("")), None);
        assert_eq!(parse_proxy_request_body_limit_mib(Some("0")), None);
        assert_eq!(parse_proxy_request_body_limit_mib(Some("-1")), None);
        assert_eq!(parse_proxy_request_body_limit_mib(Some("abc")), None);
    }

    #[test]
    fn falls_back_to_default_proxy_request_body_limit_bytes() {
        assert_eq!(
            resolve_proxy_request_body_limit_bytes_from_mib_value(None),
            DEFAULT_PROXY_REQUEST_BODY_LIMIT_BYTES
        );
        assert_eq!(
            resolve_proxy_request_body_limit_bytes_from_mib_value(Some("bad")),
            DEFAULT_PROXY_REQUEST_BODY_LIMIT_BYTES
        );
    }

    #[test]
    fn converts_proxy_request_body_limit_mib_to_bytes() {
        assert_eq!(
            resolve_proxy_request_body_limit_bytes_from_mib_value(Some("1")),
            1024 * 1024
        );
    }

    #[test]
    fn compare_proxy_candidates_prefers_remaining_then_age() {
        let richer = make_proxy_candidate("richer", "acc-a", Some(5.0), Some(5.0), 10);
        let older = make_proxy_candidate("older", "acc-c", None, None, 5);
        let newer = make_proxy_candidate("newer", "acc-d", None, None, 15);

        assert_eq!(
            compare_proxy_candidates(&richer, &older),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_proxy_candidates(&older, &newer),
            std::cmp::Ordering::Less
        );
    }

    #[tokio::test]
    async fn remote_claude_reset_retention_respects_the_response_reason() {
        let dir = tempfile::tempdir().unwrap();
        let mut storage = new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        storage.pool = super::Pool::Claude;
        let inventory = json!({"cedar_ember": {"eligible": true, "grants": [
            {"resets_left": 2, "ends_at": 2000}
        ]}});
        for (body, expected) in [
            (json!({}), Some(2)),
            (
                json!({"cedar_ember": {"eligible": false, "ineligible_reason": "surface"}}),
                Some(2),
            ),
            (
                json!({"cedar_ember": {"eligible": false, "ineligible_reason": "cli_version"}}),
                Some(2),
            ),
            (
                json!({"cedar_ember": {"eligible": false, "ineligible_reason": "plan"}}),
                Some(0),
            ),
            (
                json!({"cedar_ember": {"eligible": false, "ineligible_reason": "no_grant", "grants": []}}),
                Some(0),
            ),
            (json!({"cedar_ember": {"eligible": false}}), None),
            // Null says no more than an absent block.
            (json!({"cedar_ember": null}), Some(2)),
            (
                json!({"cedar_ember": {"eligible": true, "grants": []}}),
                Some(0),
            ),
        ] {
            let previous = crate::claude_api::usage_snapshot(&inventory, None, 1000).unwrap();
            let store = serde_json::from_value(json!({"accounts": [{
                "id": "alice", "label": "alice", "accountId": "alice", "authJson": {},
                "addedAt": 1, "updatedAt": 1, "usage": previous
            }]}))
            .unwrap();
            let path = account_store_path_from_data_dir(dir.path());
            save_store_to_path(&path, &store).unwrap();
            let latest = crate::claude_api::usage_snapshot(&body, None, 1100).unwrap();
            persist_candidate_usage_result(&storage, "alice", Ok((latest, body.clone()))).await;
            let saved = load_store_from_path(&path).unwrap();
            let latest = saved.accounts[0].usage.as_ref().unwrap();
            assert_eq!(latest.remaining_reset_count, expected, "{body}");
            if expected != Some(2) {
                assert!(latest.reset_grants.is_empty());
                assert!(latest.reset_expiries.is_empty());
                assert_eq!(latest.resets_last_confirmed_at, None);
            }
        }
    }

    #[tokio::test]
    async fn refreshed_credentials_and_usage_update_only_the_selected_record() {
        let dir = tempfile::tempdir().unwrap();
        let storage = new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        let account = |id: &str| json!({"id":id,"label":id,"accountId":"shared-team","authJson":{"tokens":{"access_token":id,"id_token":"test", "account_id":"shared-team"}},"addedAt":1,"updatedAt":1});
        let saved =
            serde_json::from_value(json!({"accounts":[account("alice"),account("bob")]})).unwrap();
        let path = account_store_path_from_data_dir(dir.path());
        save_store_to_path(&path, &saved).unwrap();
        let from = account("bob")["authJson"].clone();
        persist_refreshed_candidate_auth(&storage, "bob", &from, &json!({"updated":"bob"}))
            .await
            .unwrap();
        persist_candidate_usage_result(&storage, "bob", Err("bob-only".into())).await;
        let saved = load_store_from_path(&path).unwrap();
        assert_eq!(
            saved.accounts[0].auth_json["tokens"]["access_token"],
            "alice"
        );
        assert_eq!(saved.accounts[0].usage_error, None);
        assert_eq!(saved.accounts[1].auth_json["updated"], "bob");
        assert_eq!(saved.accounts[1].usage_error.as_deref(), Some("bob-only"));
    }

    #[tokio::test]
    async fn the_renewal_choice_holds_back_and_outlasts_a_proxy_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let storage = new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        // Turned off, a candidate is not renewed: no request is made.
        let mut candidate = make_proxy_candidate("bob", "team", None, None, 1);
        candidate.renews = false;
        assert_eq!(
            refresh_proxy_candidate_auth(&storage, &candidate)
                .await
                .err()
                .as_deref(),
            Some(crate::models::RENEWAL_OFF)
        );
        // A renewal made through the proxy leaves the choice as it was; an
        // earlier build's "once" reads as never.
        let account = |id: &str, renewal: Option<&str>| {
            let mut value = json!({"id":id,"label":id,"accountId":"team","authJson":{"tokens":{"access_token":id,"id_token":"test","account_id":"team"}},"addedAt":1,"updatedAt":1});
            if let Some(renewal) = renewal {
                value["renewal"] = renewal.into();
            }
            value
        };
        let saved = serde_json::from_value(json!({"accounts":[
            account("once", Some("once")),
            account("always", Some("always")),
            account("default", None),
        ]}))
        .unwrap();
        let path = account_store_path_from_data_dir(dir.path());
        save_store_to_path(&path, &saved).unwrap();
        for id in ["once", "always", "default"] {
            let from = account(id, None)["authJson"].clone();
            persist_refreshed_candidate_auth(&storage, id, &from, &json!({"updated": id}))
                .await
                .unwrap();
        }
        let saved = load_store_from_path(&path).unwrap();
        let renewals: Vec<_> = saved
            .accounts
            .iter()
            .map(|a| (a.renewal().as_str(), a.extra.get("renewal").cloned()))
            .collect();
        assert_eq!(
            renewals,
            [
                ("never", Some(json!("once"))),
                ("always", Some(json!("always"))),
                ("always", None),
            ]
        );
        let candidates: Vec<_> = saved
            .accounts
            .into_iter()
            .map(|a| (a.renewal().as_str(), a.renews()))
            .collect();
        assert_eq!(
            candidates,
            [("never", false), ("always", true), ("always", true)]
        );
    }

    /// The store's lock is also its file lock, which Copool's sync of a
    /// remote node waits for.
    #[tokio::test]
    async fn the_store_lock_holds_the_accounts_file_lock() {
        let dir = tempfile::tempdir().unwrap();
        let storage = new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        let other = || {
            std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(dir.path().join("accounts.json.lock"))
                .unwrap()
        };
        let guard = super::lock_store(&storage).await.unwrap();
        assert!(matches!(
            other().try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        assert!(other().try_lock().is_ok());
    }

    /// Reading the accounts may write them in their current form: it waits
    /// for the file lock too.
    #[tokio::test]
    async fn reading_the_accounts_waits_for_their_file_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = account_store_path_from_data_dir(dir.path());
        // A proxy written inline moves to the settings when read.
        let original = json!({"version": 1, "accounts": [{
            "id": "a", "label": "A", "accountId": "a", "addedAt": 1, "updatedAt": 1,
            "proxyURL": "direct://",
            "authJson": {"tokens": {"account_id": "a", "access_token": "fake", "id_token": ""}}
        }]})
        .to_string();
        std::fs::write(&path, &original).unwrap();
        let lock = crate::store::lock_accounts_file(dir.path()).unwrap();
        let storage = new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        let read = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            super::load_proxy_candidates(&storage),
        )
        .await;
        assert!(read.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        drop(lock);
        assert!(super::load_proxy_candidates(&storage).await.is_ok());
        assert_ne!(std::fs::read_to_string(&path).unwrap(), original);
    }

    /// A request refused with a login another request has since renewed
    /// retries with the stored login instead of spending its refresh token.
    #[tokio::test]
    async fn a_stale_codex_refusal_reuses_the_login_renewed_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let storage = new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        let row = |access: &str| {
            serde_json::from_value::<super::StoredAccount>(json!({
                "id": "a", "label": "A", "accountId": "a", "addedAt": 1, "updatedAt": 1,
                "authJson": {"tokens": {
                    "account_id": "a", "access_token": access,
                    "refresh_token": "fixture-only", "id_token": ""
                }}
            }))
            .unwrap()
        };
        let stale =
            super::account_to_proxy_candidate(crate::models::Pool::Codex, row("expired")).unwrap();
        let path = account_store_path_from_data_dir(dir.path());
        let mut store = load_store_from_path(&path).unwrap();
        store.accounts.push(row("fresh-already-rotated"));
        save_store_to_path(&path, &store).unwrap();
        // An empty ID token makes a renewal fail before any request is made.
        let renewed = refresh_proxy_candidate_auth(&storage, &stale).await;
        assert_eq!(
            renewed.map(|candidate| candidate.access_token),
            Ok("fresh-already-rotated".to_owned())
        );
    }

    #[test]
    fn candidates_take_the_login_and_the_account_through_pool_login() {
        use crate::models::Pool;
        let account = |account_id: &str, auth: serde_json::Value| -> super::StoredAccount {
            serde_json::from_value(
                json!({"id": "card", "label": "Card", "accountId": account_id,
                "addedAt": 1, "updatedAt": 1, "authJson": auth}),
            )
            .unwrap()
        };
        let candidate = |pool, account| super::account_to_proxy_candidate(pool, account);
        // Antigravity's proxy form names no account: the one stored with it.
        let agy = candidate(
            Pool::Antigravity,
            account(
                "google-stored",
                json!({"accessToken": "agy-at", "project": "p", "expiresAt": 1_783_850_400}),
            ),
        )
        .unwrap();
        assert_eq!(
            (agy.access_token.as_str(), agy.account_id.as_str()),
            ("agy-at", "google-stored")
        );
        assert!(candidate(
            Pool::Antigravity,
            account("g", json!({"token": {"access_token": "agy-at"}}))
        )
        .is_none());
        // Claude's OAuth entry is also read by itself, at the root.
        for auth in [
            json!({"claudeAiOauth": {"accessToken": "claude-at", "refreshToken": "rt"}}),
            json!({"accessToken": "claude-at", "refreshToken": "rt"}),
        ] {
            let claude = candidate(Pool::Claude, account("acct-alice", auth)).unwrap();
            assert_eq!(
                (claude.access_token.as_str(), claude.account_id.as_str()),
                ("claude-at", "acct-alice")
            );
        }
        // A provider's route sends its key.
        let route = candidate(
            Pool::Antigravity,
            account("route", json!({"copoolProvider": {"apiKey": " sk-agy "}})),
        )
        .unwrap();
        assert_eq!(
            (route.access_token.as_str(), route.account_id.as_str()),
            ("sk-agy", "route")
        );
        assert!(candidate(Pool::Grok, account("g", json!({"access_token": "x"}))).is_none());
    }

    #[tokio::test]
    async fn a_refused_claude_login_renewed_meanwhile_is_retried_without_renewing() {
        let dir = tempfile::tempdir().unwrap();
        let mut storage = new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        storage.pool = crate::models::Pool::Claude;
        let account = |access: &str, renewal: &str| {
            json!({"id": "alice", "label": "Alice", "accountId": "acct-alice", "addedAt": 1,
                "updatedAt": 1, "renewal": renewal,
                "authJson": {"claudeAiOauth": {"accessToken": access,
                    "refreshToken": format!("{access}-refresh"), "expiresAt": 4_000_000_000_000_i64}}})
        };
        let path = account_store_path_from_data_dir(dir.path());
        let save = |access: &str, renewal: &str| {
            let store = serde_json::from_value(json!({"accounts": [account(access, renewal)]}));
            save_store_to_path(&path, &store.unwrap()).unwrap();
        };
        save("old", "always");
        let refused = super::load_proxy_candidates(&storage)
            .await
            .unwrap()
            .remove(0);
        // Another refused request renewed the login meanwhile: this one
        // takes that login, unrenewed.
        save("new", "always");
        let retried = refresh_proxy_candidate_auth(&storage, &refused)
            .await
            .unwrap();
        assert_eq!(retried.access_token, "new");
        // Refused by a request that chose it before renewal was turned off,
        // the login is not renewed.
        save("new", "never");
        assert_eq!(
            refresh_proxy_candidate_auth(&storage, &retried)
                .await
                .err()
                .as_deref(),
            Some(crate::models::RENEWAL_OFF)
        );
    }

    #[tokio::test]
    async fn a_late_renewal_keeps_the_login_stored_since() {
        let dir = tempfile::tempdir().unwrap();
        let storage = new_proxy_storage_context(
            dir.path().to_path_buf(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
        );
        let auth = |token: &str, refreshed: &str| {
            json!({"tokens":{"access_token":token,
            "id_token":"test","account_id":"team"},"last_refresh":refreshed})
        };
        let older = auth("older", "2026-01-01T00:00:00Z");
        let newer = auth("newer", "2026-01-03T00:00:00Z");
        let late = auth("late", "2026-01-02T00:00:00Z");
        let saved = serde_json::from_value(json!({"accounts":[{"id":"bob","label":"bob",
            "accountId":"team","authJson":newer,"addedAt":1,"updatedAt":1}]}))
        .unwrap();
        let path = account_store_path_from_data_dir(dir.path());
        save_store_to_path(&path, &saved).unwrap();
        // Renewed from the older login, after another path stored the newer.
        let kept = persist_refreshed_candidate_auth(&storage, "bob", &older, &late)
            .await
            .unwrap();
        assert_eq!(kept, newer);
        let stored = load_store_from_path(&path).unwrap().accounts[0]
            .auth_json
            .clone();
        assert_eq!(stored, newer);
        // Renewed from the login stored, it replaces it.
        let renewed = auth("renewed", "2026-01-04T00:00:00Z");
        persist_refreshed_candidate_auth(&storage, "bob", &newer, &renewed)
            .await
            .unwrap();
        let stored = load_store_from_path(&path).unwrap().accounts[0]
            .auth_json
            .clone();
        assert_eq!(stored, renewed);
    }

    #[test]
    fn stickiness_is_per_record_even_when_workspace_is_shared() {
        let alice = make_proxy_candidate("alice", "shared-team", Some(10.0), Some(10.0), 1);
        let bob = make_proxy_candidate("bob", "shared-team", Some(10.0), Some(10.0), 1);
        assert_eq!(
            compare_runtime_proxy_candidates(Some("bob"), &alice, &bob),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn compare_runtime_proxy_candidates_prefers_remaining_over_sticky_account() {
        let sticky = make_proxy_candidate("sticky", "acc-a", None, None, 1);
        let richer = make_proxy_candidate("richer", "acc-b", Some(1.0), Some(1.0), 2);

        assert_eq!(
            compare_runtime_proxy_candidates(Some("sticky"), &richer, &sticky),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_runtime_proxy_candidates(Some("sticky"), &sticky, &richer),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn compare_proxy_candidates_ignores_local_current_selection_for_remote_autonomy() {
        let selected_low_remaining =
            make_proxy_candidate("selected", "acc-a", Some(99.0), Some(99.0), 1);
        let richer = make_proxy_candidate("richer", "acc-b", Some(1.0), Some(1.0), 2);

        assert_eq!(
            compare_proxy_candidates(&richer, &selected_low_remaining),
            std::cmp::Ordering::Less
        );
    }

    /// The proxy ranks as the cards do: what is left, unrounded, before when
    /// an account was added.
    #[test]
    fn accounts_a_fraction_apart_rank_as_the_cards_do() {
        let earlier = make_proxy_candidate("earlier", "acc-a", Some(10.0), Some(50.4), 1);
        let later = make_proxy_candidate("later", "acc-b", Some(10.0), Some(50.2), 2);
        assert_eq!(
            compare_proxy_candidates(&later, &earlier),
            std::cmp::Ordering::Less
        );
        assert!(
            earlier
                .usage
                .as_ref()
                .unwrap()
                .remaining_score(Pool::Codex, None)
                < later
                    .usage
                    .as_ref()
                    .unwrap()
                    .remaining_score(Pool::Codex, None)
        );
    }

    #[test]
    fn a_monthly_window_ranks_as_the_weekly_one() {
        // Codex Free: a monthly window and none of five hours or a week.
        let free = |id: &str, used: f64, added_at: i64| {
            let mut candidate = make_proxy_candidate(id, id, None, None, added_at);
            let usage = candidate.usage.as_mut().unwrap();
            usage.one_month = Some(UsageWindow {
                clock_offset_seconds: None,
                used_percent: used,
                window_seconds: 30 * 24 * 60 * 60,
                reset_at: None,
            });
            candidate
        };
        // Added first, the spent account would win a tie.
        let fresh = free("fresh", 0.0, 2);
        let spent = free("spent", 100.0, 1);
        assert_eq!(
            compare_proxy_candidates(&fresh, &spent),
            std::cmp::Ordering::Less
        );
    }

    /// The proxies weigh plans as the cards do: a Free account half used
    /// gives way to a paid one with less of its own left.
    #[test]
    fn a_used_free_account_gives_way_to_a_paid_one() {
        let mut free = make_proxy_candidate("free", "acc-free", None, None, 1);
        let usage = free.usage.as_mut().unwrap();
        usage.one_month = Some(UsageWindow {
            clock_offset_seconds: None,
            used_percent: 50.0,
            window_seconds: 30 * 24 * 60 * 60,
            reset_at: None,
        });
        free.plan_type = Some("free".into());
        let mut plus = make_proxy_candidate("plus", "acc-plus", Some(60.0), Some(50.0), 2);
        plus.plan_type = Some("plus".into());
        for compare in [
            compare_proxy_candidates,
            |a: &ProxyCandidate, b: &ProxyCandidate| compare_runtime_proxy_candidates(None, a, b),
        ] {
            assert_eq!(compare(&plus, &free), std::cmp::Ordering::Less);
        }
    }

    #[test]
    fn usage_refresh_tick_targets_active_account_between_full_refreshes() {
        let active = make_proxy_candidate("active", "acc-active", Some(1.0), Some(1.0), 1);
        let idle = make_proxy_candidate("idle", "acc-idle", Some(1.0), Some(1.0), 2);
        let candidates = vec![active, idle];

        let tick_one = usage_refresh_candidates_for_tick(1, Some("acc-active"), candidates.clone());
        assert_eq!(
            tick_one
                .iter()
                .map(|candidate| candidate.account_id.as_str())
                .collect::<Vec<_>>(),
            vec!["acc-active"]
        );

        let tick_six = usage_refresh_candidates_for_tick(6, Some("acc-active"), candidates);
        assert_eq!(
            tick_six
                .iter()
                .map(|candidate| candidate.account_id.as_str())
                .collect::<Vec<_>>(),
            vec!["acc-active", "acc-idle"]
        );
    }

    fn make_proxy_candidate(
        id: &str,
        account_id: &str,
        one_week_used: Option<f64>,
        five_hour_used: Option<f64>,
        added_at: i64,
    ) -> ProxyCandidate {
        ProxyCandidate {
            pool: Pool::Codex,
            renews: true,
            is_preferred_current: false,
            id: id.to_string(),
            label: id.to_string(),
            account_id: account_id.to_string(),
            access_token: "token".to_string(),
            auth_json: json!({}),
            proxy_url: String::new(),
            plan_type: None,
            added_at,
            usage: Some(UsageSnapshot {
                remaining_reset_count: None,
                resets_last_confirmed_at: None,
                reset_expiries: Vec::new(),
                reset_grants: Vec::new(),
                fetched_at: 0,
                plan_type: None,
                five_hour: five_hour_used.map(|used_percent| UsageWindow {
                    clock_offset_seconds: None,
                    used_percent,
                    window_seconds: 1,
                    reset_at: None,
                }),
                one_week: one_week_used.map(|used_percent| UsageWindow {
                    clock_offset_seconds: None,
                    used_percent,
                    window_seconds: 1,
                    reset_at: None,
                }),
                one_month: None,
                credits: None,
                third_party_five_hour: None,
                third_party_one_week: None,
                fable_one_week: None,
            }),
        }
    }
}

#[cfg(test)]
#[path = "legacy_proxy_tests.rs"]
mod swift_contracts;

#[cfg(test)]
mod loopback_upstream_tests {
    use super::{resolve_upstream_base_url, UpstreamRouteFamily};

    #[test]
    fn loopback_upstream_preserves_the_configured_scheme() {
        for scheme in ["http", "https"] {
            for host in ["127.0.0.1", "localhost", "[::1]"] {
                let base = format!("{scheme}://{host}:8787/backend-api");
                assert_eq!(
                    resolve_upstream_base_url(&base, UpstreamRouteFamily::Codex),
                    format!("{base}/codex")
                );
            }
        }
    }
}

fn is_payload_oversized(buffer: &[u8], limit: usize) -> bool {
    if buffer.len() > limit {
        return true;
    }
    if !buffer.starts_with(b"POST ")
        && !buffer.starts_with(b"PUT ")
        && !buffer.starts_with(b"PATCH ")
    {
        return false;
    }
    let headers = buffer
        .split(|b| *b == b'\n')
        .take_while(|line| !line.is_empty() && *line != b"\r");
    headers
        .filter_map(|line| std::str::from_utf8(line).ok())
        .filter_map(|line| line.split_once(':'))
        .any(|(name, value)| {
            name.eq_ignore_ascii_case("content-length")
                && value.trim().parse::<u64>().is_ok_and(|n| n > limit as u64)
        })
}

#[cfg(test)]
mod say_hi_tests {
    use super::*;
    use axum::{extract::Request, routing::any, Router};

    const COMPLETED: &str = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";

    type Seen = Arc<std::sync::Mutex<Vec<(String, HeaderMap, Value)>>>;

    /// An upstream listing `models` and answering a greeting with each
    /// model by `reply`; returns its Codex base and the requests it saw.
    async fn upstream(
        models: Value,
        reply: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (String, Seen, tokio::task::JoinHandle<()>) {
        let seen: Seen = Default::default();
        let (recorder, reply) = (seen.clone(), Arc::new(reply));
        let router = Router::new().fallback(any(move |request: Request| {
            let (recorder, reply, models) = (recorder.clone(), reply.clone(), models.clone());
            async move {
                let uri = request.uri().to_string();
                let headers = request.headers().clone();
                let bytes = axum::body::to_bytes(request.into_body(), 4096)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
                let (status, text) = if uri.contains("/models") {
                    (200, json!({"models": models}).to_string())
                } else {
                    reply(body["model"].as_str().unwrap_or_default())
                };
                recorder.lock().unwrap().push((uri, headers, body));
                (StatusCode::from_u16(status).unwrap(), text)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!(
            "http://{}/backend-api/codex",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (base, seen, server)
    }

    fn model(slug: &str, efforts: &[&str]) -> Value {
        let levels: Vec<Value> = efforts.iter().map(|e| json!({"effort": e})).collect();
        json!({"slug": slug, "supported_in_api": true, "supported_reasoning_levels": levels})
    }

    fn auth() -> Value {
        json!({"tokens": {"access_token": "test-only", "id_token": "test-only", "account_id": "selected-account"}})
    }

    /// The models greeted with, in order.
    fn greeted(seen: &Seen) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.0.ends_with("/responses"))
            .map(|r| r.2["model"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn greeting_uses_selected_login_and_requires_completed_response() {
        for (status, reply, succeeds) in [
            (200, COMPLETED, true),
            (200, "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"quota exhausted\"}}}\n\n", false),
            (200, "data: {\"type\":\"response.created\"}\n\n", false),
            (400, r#"{"error":{"message":"Unsupported value for input type","code":"invalid_request_error"}}"#, false),
            (401, "unauthorized", false),
            (429, "rate limited", false),
        ] {
            let models = json!([model("gpt-5.6-luna", &["low", "medium"])]);
            let (base, seen, server) =
                upstream(models, move |_| (status, reply.to_owned())).await;
            let result = say_hi(&base, &auth(), "").await;
            server.abort();
            assert_eq!(result.is_ok(), succeeds, "{result:?}");
            if status == 400 {
                assert!(result.unwrap_err().contains("Unsupported value for input type"));
            }
            let seen = seen.lock().unwrap().clone();
            // The models are asked for as Codex asks, then one greeting is sent.
            assert_eq!(seen.len(), 2, "{status} {reply}");
            let version = local_codex_version().await;
            assert_eq!(seen[0].0, format!("/backend-api/codex/models?client_version={version}"));
            let (uri, _, body) = &seen[1];
            assert_eq!(uri, "/backend-api/codex/responses");
            for (_, headers, _) in &seen {
                assert_eq!(headers["authorization"], "Bearer test-only");
                assert_eq!(headers["chatgpt-account-id"], "selected-account");
                assert_eq!(headers["version"], version);
                assert_eq!(headers["user-agent"], format!("codex_cli_rs/{version}"));
            }
            assert_eq!(body["input"][0]["content"][0]["text"], "Hi");
            assert_eq!(body["input"][0]["type"], "message");
            assert_eq!(body["model"], "gpt-5.6-luna");
            assert_eq!(body["reasoning"]["effort"], "low");
            assert_eq!(body["parallel_tool_calls"], true);
            assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
            assert_eq!(body["stream"], true);
            assert_eq!(body["store"], false);
            assert!(body.get("tools").is_none());
        }
    }

    /// The oldest mini or luna model is greeted with, the next ones while
    /// the upstream no longer serves it; the one that answered is kept for
    /// the next greetings until it too is no longer served.
    #[tokio::test]
    async fn greeting_adapts_to_the_mini_and_luna_models_served() {
        let models = json!([
            model("gpt-6.2-sol", &["low"]),
            model("gpt-6-luna", &["low"]),
            model("gpt-5.4-mini", &["medium", "high"]),
            model("gpt-5.1-codex-mini", &["low"]),
        ]);
        let retired = Arc::new(std::sync::Mutex::new(vec!["gpt-5.1-codex-mini".to_owned()]));
        let gone = retired.clone();
        let (base, seen, server) = upstream(models, move |model| {
            if gone.lock().unwrap().iter().any(|m| m == model) {
                (400, format!(r#"{{"error":{{"message":"The '{model}' model is not supported when using Codex with a ChatGPT account."}}}}"#))
            } else {
                (200, COMPLETED.to_owned())
            }
        })
        .await;
        say_hi(&base, &auth(), "").await.unwrap();
        assert_eq!(greeted(&seen), ["gpt-5.1-codex-mini", "gpt-5.4-mini"]);
        // Its lowest supported effort.
        assert_eq!(
            seen.lock().unwrap().last().unwrap().2["reasoning"]["effort"],
            "medium"
        );

        seen.lock().unwrap().clear();
        say_hi(&base, &auth(), "").await.unwrap();
        // The model that answered, without asking for the list.
        assert_eq!(greeted(&seen), ["gpt-5.4-mini"]);
        assert_eq!(seen.lock().unwrap().len(), 1);

        // A greeting on a different upstream must not evict this one's model.
        let (other, _, other_server) = upstream(json!([model("gpt-6-luna", &["low"])]), |_| {
            (200, COMPLETED.to_owned())
        })
        .await;
        say_hi(&other, &auth(), "").await.unwrap();
        other_server.abort();

        seen.lock().unwrap().clear();
        retired.lock().unwrap().push("gpt-5.4-mini".into());
        say_hi(&base, &auth(), "").await.unwrap();
        assert_eq!(
            greeted(&seen),
            ["gpt-5.4-mini", "gpt-5.1-codex-mini", "gpt-6-luna"]
        );
        server.abort();
    }

    /// A failure another model would meet as well ends the greeting; so
    /// does a list without mini or luna models.
    #[tokio::test]
    async fn greeting_stops_on_failures_no_model_avoids() {
        let models = json!([
            model("gpt-5.1-codex-mini", &["low"]),
            model("gpt-6-luna", &["low"])
        ]);
        let (base, seen, server) = upstream(models, |_| (429, "rate limited".to_owned())).await;
        assert!(say_hi(&base, &auth(), "").await.is_err());
        assert_eq!(greeted(&seen), ["gpt-5.1-codex-mini"]);
        server.abort();

        let (base, seen, server) = upstream(json!([model("gpt-6.2-sol", &["low"])]), |_| {
            (200, COMPLETED.to_owned())
        })
        .await;
        let error = say_hi(&base, &auth(), "").await.unwrap_err();
        assert!(error.contains("no mini or luna model"), "{error}");
        assert!(greeted(&seen).is_empty());
        server.abort();
    }
}
