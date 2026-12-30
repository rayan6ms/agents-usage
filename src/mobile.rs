use crate::WorkerCommand;
use crate::config;
use crate::config::{AppConfig, MobileConfig, MobileDevice, MobilePairing};
use crate::domain::AccountRecord;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, ETAG, HOST, HeaderName,
    IF_NONE_MATCH, LOCATION, ORIGIN, RETRY_AFTER, SET_COOKIE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use slint::Model;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

const COOKIE_NAME: &str = "agents_usage_mobile";
const PAIRING_TTL_SECONDS: i64 = 10 * 60;
// Android requires a finite Max-Age even though desktop-side sessions remain
// active until explicitly revoked. Ten years avoids routine re-pairing.
const SESSION_COOKIE_MAX_AGE_SECONDS: i64 = 10 * 365 * 24 * 60 * 60;
const FORCE_REFRESH_COOLDOWN: Duration = Duration::from_secs(2);
const PAIR_DISK_FALLBACK_COOLDOWN: Duration = Duration::from_secs(2);
const PAIR_FAILURE_COOLDOWN: Duration = Duration::from_millis(500);
const RESET_DISPATCH_COOLDOWN: Duration = Duration::from_secs(2);
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const ASSET_ETAG: &str = concat!("\"agents-usage-", env!("CARGO_PKG_VERSION"), "\"");
const REFERRER_POLICY: HeaderName = HeaderName::from_static("referrer-policy");
const PERMISSIONS_POLICY: HeaderName = HeaderName::from_static("permissions-policy");
const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");
const INDEX_HTML: &str = include_str!("../mobile/index.html");
const APP_CSS: &str = include_str!("../mobile/app.css");
const APP_JS: &str = include_str!("../mobile/app.js");
const MANIFEST: &str = include_str!("../mobile/manifest.webmanifest");
const SERVICE_WORKER: &str = include_str!("../mobile/sw.js");
const ICON_SVG: &str = include_str!("../packaging/linux/agents-usage.svg");
const WARNING_ICON_SVG: &str = include_str!("../assets/icons/triangle-alert.svg");
const PROVIDER_ANTIGRAVITY: &[u8] = include_bytes!("../assets/providers/antigravity.png");
const PROVIDER_OPENAI: &str = include_str!("../assets/providers/openai.svg");
const PROVIDER_OPENCODE: &str = include_str!("../assets/providers/opencode.svg");
const PROVIDER_ANTHROPIC: &str = include_str!("../assets/providers/anthropic.svg");
const PROVIDER_GOOGLE: &str = include_str!("../assets/providers/gemini.svg");
const PROVIDER_CURSOR: &str = include_str!("../assets/providers/cursor.svg");
const PROVIDER_XAI: &str = include_str!("../assets/providers/xai.svg");
const PROVIDER_CLIPROXYAPI: &str = include_str!("../assets/providers/cliproxyapi.svg");
const ICON_192: &[u8] = include_bytes!("../mobile/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../mobile/icon-512.png");

#[derive(Clone)]
struct MobileServerState {
    accounts: Arc<Mutex<Vec<AccountRecord>>>,
    config: Arc<Mutex<AppConfig>>,
    refreshing: Arc<AtomicBool>,
    reset_busy: Arc<AtomicBool>,
    tx: UnboundedSender<WorkerCommand>,
    persist_config: bool,
    last_forced_refresh: Arc<Mutex<Option<Instant>>>,
    last_pair_failure: Arc<Mutex<Option<Instant>>>,
    last_disk_pair_check: Arc<Mutex<Option<Instant>>>,
    last_reset_dispatch: Arc<Mutex<Option<Instant>>>,
    pair_lock: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Deserialize)]
struct PairQuery {
    token: Option<String>,
    path: Option<String>,
    device: Option<String>,
    device_id: Option<String>,
}

#[derive(Serialize)]
struct MobileSnapshot {
    app_version: String,
    server_time: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage_updated_at: Option<i64>,
    refreshing: bool,
    reset_busy: bool,
    blur_names: bool,
    blur_emails: bool,
    color_reset_timers: bool,
    show_reset_clock_time: bool,
    reset_clock_24_hour: bool,
    usage_bar_color_mode: String,
    usage_bar_custom_color: String,
    always_show_reset_counter: bool,
    show_banked_resets: bool,
    allow_banked_reset: bool,
    show_plan_badges: bool,
    groups: Vec<MobileGroup>,
    hidden_account_keys: Vec<usize>,
    accounts: Vec<MobileAccount>,
}

#[derive(Serialize)]
struct MobileGroup {
    id: String,
    key: usize,
    member_keys: Vec<usize>,
    account_count: String,
    expanded: bool,
    error: Option<String>,
    pools: Vec<MobileGroupPool>,
}

#[derive(Serialize)]
struct MobileGroupPool {
    label: String,
    summary: String,
    segments: Vec<MobileGroupSegment>,
}

#[derive(Serialize)]
struct MobileGroupSegment {
    label: String,
    remaining: f32,
    color: String,
    known: bool,
}

#[derive(Serialize)]
struct MobileAccount {
    key: usize,
    id: String,
    provider_id: String,
    display_name: String,
    masked_display_name: String,
    color: String,
    email: String,
    masked_email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bucket_name: Option<String>,
    pin_short: bool,
    expanded: bool,
    error: Option<String>,
    windows: Vec<MobileWindow>,
    reset_available_count: u32,
    reset_credits: Vec<MobileResetCredit>,
}

#[derive(Serialize)]
struct MobileWindow {
    label: Option<String>,
    used_percent: f32,
    duration_mins: Option<u64>,
    resets_at: Option<i64>,
}

#[derive(Serialize)]
struct MobileResetCredit {
    id: String,
    title: String,
    description: String,
    expires_at: Option<i64>,
}

#[derive(Deserialize)]
struct ResetCreditRequest {
    account_id: String,
    #[serde(default)]
    credit_id: String,
}

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    mobile_config: MobileConfig,
    accounts: Arc<Mutex<Vec<AccountRecord>>>,
    config: Arc<Mutex<AppConfig>>,
    refreshing: Arc<AtomicBool>,
    reset_busy: Arc<AtomicBool>,
    tx: UnboundedSender<WorkerCommand>,
    shutdown: oneshot::Receiver<()>,
    ready: oneshot::Sender<Result<String, String>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = MobileServerState {
        accounts,
        config,
        refreshing,
        reset_busy,
        tx,
        persist_config: true,
        last_forced_refresh: Arc::new(Mutex::new(None)),
        last_pair_failure: Arc::new(Mutex::new(None)),
        last_disk_pair_check: Arc::new(Mutex::new(None)),
        last_reset_dispatch: Arc::new(Mutex::new(None)),
        pair_lock: Arc::new(tokio::sync::Mutex::new(())),
    };
    let app = router(state);
    let address = match parse_bind_address(&mobile_config.bind, mobile_config.port) {
        Ok(address) => address,
        Err(error) => {
            let _ = ready.send(Err(format!("Invalid listen address: {error}")));
            return Err(error.into());
        }
    };
    let listener = match TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(error) => {
            let _ = ready.send(Err(format!("Could not listen on {address}: {error}")));
            return Err(error.into());
        }
    };
    let _ = ready.send(Ok(format!("Listening on {address}")));
    eprintln!("mobile: companion view listening on http://{address}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown.await;
        })
        .await?;
    Ok(())
}

fn build_routes(state: MobileServerState, prefixed: bool) -> Router {
    let base = Router::new()
        .route("/index.html", get(index))
        .route("/app.css", get(styles))
        .route("/app.js", get(script))
        .route("/manifest.webmanifest", get(manifest))
        .route("/sw.js", get(service_worker))
        .route("/icon.svg", get(icon_svg))
        .route("/warning-icon.svg", get(warning_icon_svg))
        .route("/provider-icons/{provider}", get(provider_icon))
        .route("/icon-192.png", get(icon_192))
        .route("/icon-512.png", get(icon_512))
        .route("/api/health", get(api_health))
        .route("/api/state", get(api_state))
        .route("/api/refresh", post(api_refresh))
        .route("/api/refresh-if-stale", post(api_refresh_if_stale))
        .route("/api/reset-credit", post(api_reset_credit));
    let router = if prefixed {
        base.route("/pair", get(pair_prefixed))
    } else {
        base.route("/", get(index)).route("/pair", get(pair_root))
    };
    router.with_state(state)
}

async fn redirect_agents_usage_prefix() -> Response {
    let mut response = StatusCode::PERMANENT_REDIRECT.into_response();
    response
        .headers_mut()
        .insert(LOCATION, HeaderValue::from_static("/agents-usage/"));
    insert_security_headers(response.headers_mut());
    response
}

fn router(state: MobileServerState) -> Router {
    // The second mount also permits a direct reverse proxy that preserves its
    // path prefix. Tailscale Serve normally strips the prefix before proxying.
    // Redirect `/agents-usage` without a trailing slash so relative `./` URLs
    // and `/agents-usage/` cookies resolve consistently.
    Router::new()
        .merge(build_routes(state.clone(), false))
        .route("/agents-usage", get(redirect_agents_usage_prefix))
        .route("/agents-usage/", get(index))
        .nest("/agents-usage", build_routes(state, true))
}

fn rendered_index_html() -> &'static [u8] {
    static RENDERED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RENDERED
        .get_or_init(|| {
            INDEX_HTML
                .replace(
                    "<html lang=\"en\">",
                    &format!("<html lang=\"en\" data-app-version=\"{APP_VERSION}\">"),
                )
                .replace("./app.css", &format!("./app.css?v={APP_VERSION}"))
                .replace("./app.js", &format!("./app.js?v={APP_VERSION}"))
        })
        .as_bytes()
}

async fn index(headers: HeaderMap) -> Response {
    static_response_etag(
        &headers,
        rendered_index_html(),
        "text/html; charset=utf-8",
        // The shell contains no account data. `private, no-cache` stores it in
        // WebView's HTTP cache for offline LOAD_CACHE_ELSE_NETWORK fallback
        // while revalidating via ETag when online after desktop upgrades.
        "private, no-cache",
    )
}

async fn styles(headers: HeaderMap) -> Response {
    static_response_etag(
        &headers,
        APP_CSS.as_bytes(),
        "text/css; charset=utf-8",
        "public, no-cache",
    )
}

async fn script(headers: HeaderMap) -> Response {
    static_response_etag(
        &headers,
        APP_JS.as_bytes(),
        "text/javascript; charset=utf-8",
        "public, no-cache",
    )
}

async fn manifest(headers: HeaderMap) -> Response {
    static_response_etag(
        &headers,
        MANIFEST.as_bytes(),
        "application/manifest+json",
        "public, no-cache",
    )
}

async fn service_worker() -> Response {
    static_response(
        SERVICE_WORKER.as_bytes(),
        "text/javascript; charset=utf-8",
        "no-cache",
    )
}

async fn icon_svg() -> Response {
    static_response(
        ICON_SVG.as_bytes(),
        "image/svg+xml",
        "public, max-age=86400",
    )
}

async fn warning_icon_svg() -> Response {
    static_response(
        WARNING_ICON_SVG.as_bytes(),
        "image/svg+xml",
        "public, max-age=86400",
    )
}

async fn provider_icon(AxumPath(provider): AxumPath<String>) -> Response {
    if provider == crate::antigravity::ID {
        return static_response(PROVIDER_ANTIGRAVITY, "image/png", "public, max-age=86400");
    }
    let icon = match provider.as_str() {
        "openai" => PROVIDER_OPENAI,
        "opencode" => PROVIDER_OPENCODE,
        "anthropic" => PROVIDER_ANTHROPIC,
        "google" => PROVIDER_GOOGLE,
        "cursor" => PROVIDER_CURSOR,
        "xai" => PROVIDER_XAI,
        "cliproxyapi" => PROVIDER_CLIPROXYAPI,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    static_response(icon.as_bytes(), "image/svg+xml", "public, max-age=86400")
}

async fn icon_192() -> Response {
    static_response(ICON_192, "image/png", "public, max-age=86400")
}

async fn icon_512() -> Response {
    static_response(ICON_512, "image/png", "public, max-age=86400")
}

async fn pair_root(
    state: State<MobileServerState>,
    headers: HeaderMap,
    query: Query<PairQuery>,
) -> Response {
    pair(state, headers, query, false).await
}

async fn pair_prefixed(
    state: State<MobileServerState>,
    headers: HeaderMap,
    query: Query<PairQuery>,
) -> Response {
    pair(state, headers, query, true).await
}

async fn pair(
    State(state): State<MobileServerState>,
    headers: HeaderMap,
    Query(query): Query<PairQuery>,
    prefixed: bool,
) -> Response {
    let Some(token) = query.token else {
        return unauthorized();
    };
    if let Ok(last_fail) = state.last_pair_failure.lock()
        && last_fail.is_some_and(|when| when.elapsed() < PAIR_FAILURE_COOLDOWN)
    {
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pairing attempts. Wait briefly and try again.",
        )
            .into_response();
        response.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static("1"));
        response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        insert_security_headers(response.headers_mut());
        return response;
    }

    let _pair_guard = state.pair_lock.lock().await;
    let now = chrono::Utc::now().timestamp();
    let supplied_hash = hash_token(&token);
    let session_token = new_token();
    let session_hash = hash_token(&session_token);
    let device_name = normalized_device_name(query.device.as_deref());
    let installation_id = normalized_installation_id(query.device_id.as_deref());
    let pairing_matches = |pairing: &MobilePairing| {
        pairing.expires_at >= now
            && pairing.remaining_uses > 0
            && constant_time_eq(pairing.token_hash.as_bytes(), supplied_hash.as_bytes())
    };

    let mut next_config = match state.config.lock() {
        Ok(cfg) => cfg.clone(),
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Desktop configuration is unavailable.").into_response();
        }
    };
    let mut pairing_valid = next_config.mobile.pairing.as_ref().is_some_and(pairing_matches);
    if !pairing_valid {
        let allow_disk_check = state
            .last_disk_pair_check
            .lock()
            .ok()
            .is_some_and(|mut slot| {
                if slot.is_some_and(|when| when.elapsed() < PAIR_DISK_FALLBACK_COOLDOWN) {
                    false
                } else {
                    *slot = Some(Instant::now());
                    true
                }
            });
        if allow_disk_check
            && let Ok(Ok(disk_config)) = tokio::task::spawn_blocking(config::try_load).await
            && disk_config.mobile.enabled
            && disk_config.mobile.pairing.as_ref().is_some_and(pairing_matches)
        {
            next_config.mobile.pairing = disk_config.mobile.pairing;
            pairing_valid = true;
        }
    }
    if !pairing_valid {
        if let Ok(mut slot) = state.last_pair_failure.lock() {
            *slot = Some(Instant::now());
        }
        return unauthorized();
    }
    next_config.mobile.devices.retain(|device| device_is_active(device, now));
    deduplicate_devices(&mut next_config.mobile.devices);
    // Match an existing device only via the active multi-route pairing's
    // `device_id` or the phone's stable `installation_id`. Never fall back to
    // name-only matching so one physical device or anonymous browser cannot
    // hijack or merge into another device's session.
    let device_id = next_config
        .mobile
        .pairing
        .as_ref()
        .and_then(|pairing| pairing.device_id.clone())
        .or_else(|| {
            installation_id.as_ref().and_then(|installation_id| {
                next_config
                    .mobile
                    .devices
                    .iter()
                    .find(|device| device.installation_id.as_ref() == Some(installation_id))
                    .map(|device| device.id.clone())
            })
        })
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let Some(pairing) = next_config.mobile.pairing.as_mut() {
        pairing.remaining_uses = pairing.remaining_uses.saturating_sub(1);
        pairing.device_id = Some(device_id.clone());
        if pairing.remaining_uses == 0 {
            next_config.mobile.pairing = None;
        }
    }
    if let Some(device) = next_config.mobile.devices.iter_mut().find(|device| device.id == device_id) {
        if device.token_hash != session_hash && !device.additional_token_hashes.contains(&session_hash) {
            device.additional_token_hashes.push(session_hash);
        }
        device.name = device_name;
        if installation_id.is_some() {
            device.installation_id = installation_id;
        }
        device.expires_at = 0;
        device.last_seen_at = Some(now);
    } else {
        next_config.mobile.devices.push(MobileDevice {
            id: device_id,
            name: device_name,
            installation_id,
            token_hash: session_hash,
            additional_token_hashes: Vec::new(),
            created_at: now,
            expires_at: 0,
            last_seen_at: Some(now),
        });
    }
    if state.persist_config {
        let to_save = next_config.clone();
        let saved = tokio::task::spawn_blocking(move || config::save(&to_save))
            .await
            .map_err(|_| std::io::Error::other("config save task failed"))
            .and_then(|res| res);
        if saved.is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Could not save the paired device.").into_response();
        }
    }
    if let Ok(mut current_config) = state.config.lock() {
        *current_config = next_config;
    } else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Desktop configuration is unavailable.").into_response();
    }
    let _ = state.tx.send(WorkerCommand::MobileDeviceListChanged);

    let https = forwarded_over_https(&headers);
    let cookie_path = normalized_cookie_path_for_request(query.path.as_deref(), prefixed, https);
    let secure = if https { "; Secure" } else { "" };
    let cookie = format!(
        "{COOKIE_NAME}={session_token}; Path={cookie_path}; HttpOnly; SameSite=Strict; Max-Age={SESSION_COOKIE_MAX_AGE_SECONDS}{secure}"
    );
    let Ok(cookie) = HeaderValue::from_str(&cookie) else {
        return (StatusCode::BAD_REQUEST, "The requested cookie path is invalid.").into_response();
    };
    let mut response = StatusCode::SEE_OTHER.into_response();
    response.headers_mut().insert(SET_COOKIE, cookie);
    // A relative redirect preserves a Tailscale Serve path prefix.
    response
        .headers_mut()
        .insert(LOCATION, HeaderValue::from_static("./"));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_security_headers(response.headers_mut());
    response
}

async fn api_state(State(state): State<MobileServerState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.config, &state.tx, state.persist_config) {
        return unauthorized();
    }
    let config = state
        .config
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let accounts = state
        .accounts
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let show_antigravity_third_party_limits = config.show_antigravity_third_party_limits;
    let (groups, hidden_account_keys) = mobile_groups(&accounts, &config);
    let usage_updated_at = accounts
        .iter()
        .filter(|account| account.enabled)
        .filter_map(|account| account.snapshot.as_ref().and_then(|s| s.fetched_at))
        .max();
    let accounts = accounts
        .into_iter()
        .enumerate()
        .filter(|(_, account)| account.enabled)
        .map(|(key, account)| mobile_account(key, account, show_antigravity_third_party_limits))
        .collect();
    let snapshot = MobileSnapshot {
        app_version: APP_VERSION.into(),
        server_time: chrono::Utc::now().timestamp(),
        usage_updated_at,
        refreshing: state.refreshing.load(Ordering::SeqCst),
        reset_busy: state.reset_busy.load(Ordering::SeqCst),
        blur_names: config.blur_names,
        blur_emails: config.blur_emails,
        color_reset_timers: config.color_reset_timers,
        show_reset_clock_time: config.show_reset_clock_time,
        reset_clock_24_hour: config.reset_clock_24_hour,
        usage_bar_color_mode: config.usage_bar_color_mode.as_str().into(),
        usage_bar_custom_color: config.usage_bar_custom_color,
        always_show_reset_counter: config.always_show_reset_counter,
        show_banked_resets: config.show_banked_resets,
        allow_banked_reset: config.mobile.allow_banked_reset,
        show_plan_badges: config.show_plan_badges,
        groups,
        hidden_account_keys,
        accounts,
    };
    let mut response = Json(snapshot).into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_security_headers(response.headers_mut());
    response
}

async fn api_health(State(state): State<MobileServerState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.config, &state.tx, state.persist_config) {
        return unauthorized();
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_security_headers(response.headers_mut());
    response
}

fn same_origin_post(headers: &HeaderMap) -> bool {
    if let Some(site) = headers.get(&SEC_FETCH_SITE).and_then(|v| v.to_str().ok())
        && !matches!(site.trim().to_ascii_lowercase().as_str(), "same-origin" | "none")
    {
        return false;
    }
    if let Some(origin) = headers.get(ORIGIN).and_then(|v| v.to_str().ok()) {
        let Ok(parsed) = url::Url::parse(origin.trim()) else {
            return false;
        };
        let Some(origin_host) = parsed.host_str() else {
            return false;
        };
        let origin_authority = match parsed.port() {
            Some(port) => format!("{origin_host}:{port}"),
            None => origin_host.to_string(),
        };
        let expected_host = headers
            .get("x-forwarded-host")
            .or_else(|| headers.get(HOST))
            .and_then(|v| v.to_str().ok())
            .map(str::trim);
        if let Some(expected) = expected_host
            && !origin_authority.eq_ignore_ascii_case(expected)
        {
            return false;
        }
    }
    true
}

fn forbidden_csrf() -> Response {
    let mut response = (StatusCode::FORBIDDEN, "Cross-origin request rejected.").into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_security_headers(response.headers_mut());
    response
}

async fn api_refresh(State(state): State<MobileServerState>, headers: HeaderMap) -> Response {
    if !same_origin_post(&headers) {
        return forbidden_csrf();
    }
    if !authorized(&headers, &state.config, &state.tx, state.persist_config) {
        return unauthorized();
    }
    if let Ok(mut last_refresh) = state.last_forced_refresh.lock() {
        if last_refresh.is_some_and(|when| when.elapsed() < FORCE_REFRESH_COOLDOWN) {
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                "Wait briefly before refreshing again.",
            )
                .into_response();
            response.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static("2"));
            response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            insert_security_headers(response.headers_mut());
            return response;
        }
        *last_refresh = Some(Instant::now());
    }
    if state.tx.send(WorkerCommand::Refresh).is_err() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "desktop worker unavailable",
        )
            .into_response();
    }
    let mut response = StatusCode::ACCEPTED.into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_security_headers(response.headers_mut());
    response
}

async fn api_refresh_if_stale(State(state): State<MobileServerState>, headers: HeaderMap) -> Response {
    if !same_origin_post(&headers) {
        return forbidden_csrf();
    }
    if !authorized(&headers, &state.config, &state.tx, state.persist_config) {
        return unauthorized();
    }
    if state.tx.send(WorkerCommand::RefreshIfStaleMobile).is_err() {
        return (StatusCode::SERVICE_UNAVAILABLE, "desktop worker unavailable").into_response();
    }
    let mut response = StatusCode::ACCEPTED.into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_security_headers(response.headers_mut());
    response
}

async fn api_reset_credit(
    State(state): State<MobileServerState>,
    headers: HeaderMap,
    Json(payload): Json<ResetCreditRequest>,
) -> Response {
    if !same_origin_post(&headers) {
        return forbidden_csrf();
    }
    if !authorized(&headers, &state.config, &state.tx, state.persist_config) {
        return unauthorized();
    }
    let (allowed, configured_codex) = state
        .config
        .lock()
        .map(|cfg| (cfg.mobile.allow_banked_reset && cfg.show_banked_resets, cfg.codex_executable.clone()))
        .unwrap_or((false, None));
    if !allowed {
        let mut response = (
            StatusCode::FORBIDDEN,
            "Using banked resets from the phone is disabled in desktop settings.",
        )
            .into_response();
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        insert_security_headers(response.headers_mut());
        return response;
    }
    if state.reset_busy.load(Ordering::SeqCst) {
        let mut response = (
            StatusCode::CONFLICT,
            "A rate-limit reset is already in progress.",
        )
            .into_response();
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        insert_security_headers(response.headers_mut());
        return response;
    }

    let credit_id = payload.credit_id.trim().to_string();
    let matched_account_id = state.accounts.lock().ok().and_then(|records| {
        let record = records.iter().find(|record| {
            record.enabled
                && (opaque_id(&record.id) == payload.account_id
                    || record.id == payload.account_id)
        })?;
        if record.provider_id != crate::providers::OPENAI {
            return None;
        }
        let snapshot = record.snapshot.as_ref()?;
        let available: Vec<_> = snapshot
            .reset_credits
            .iter()
            .filter(|credit| {
                credit
                    .status
                    .as_deref()
                    .map(|status| status == "available")
                    .unwrap_or(true)
            })
            .collect();
        let total = snapshot.reset_available_count.max(available.len() as u32);
        if total == 0 {
            return None;
        }
        if credit_id.is_empty() || credit_id == "__next__" {
            return Some(record.id.clone());
        }
        available
            .iter()
            .any(|credit| credit.id.as_deref() == Some(credit_id.as_str()))
            .then(|| record.id.clone())
    });
    let Some(real_account_id) = matched_account_id else {
        let mut response = (
            StatusCode::BAD_REQUEST,
            "No matching banked reset credit is available for this account.",
        )
            .into_response();
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        insert_security_headers(response.headers_mut());
        return response;
    };

    if state.persist_config && crate::codex::locate_codex(configured_codex.as_deref()).is_err() {
        let mut response = (
            StatusCode::SERVICE_UNAVAILABLE,
            "Codex CLI is not available on the desktop.",
        )
            .into_response();
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        insert_security_headers(response.headers_mut());
        return response;
    }

    if let Ok(mut last_dispatch) = state.last_reset_dispatch.lock() {
        if last_dispatch.is_some_and(|when| when.elapsed() < RESET_DISPATCH_COOLDOWN) {
            let mut response = (
                StatusCode::CONFLICT,
                "A rate-limit reset is already in progress.",
            )
                .into_response();
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            insert_security_headers(response.headers_mut());
            return response;
        }
        *last_dispatch = Some(Instant::now());
    }

    if state
        .tx
        .send(WorkerCommand::ConsumeReset {
            account_id: real_account_id,
            credit_id,
        })
        .is_err()
    {
        return (StatusCode::SERVICE_UNAVAILABLE, "desktop worker unavailable").into_response();
    }
    let mut response = StatusCode::ACCEPTED.into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_security_headers(response.headers_mut());
    response
}

fn forwarded_over_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("https"))
}

fn opaque_id(raw: &str) -> String {
    let hex = format!("{:x}", Sha256::digest(raw.as_bytes()));
    hex[..24].to_string()
}

fn mobile_account(
    key: usize,
    account: AccountRecord,
    show_antigravity_third_party_limits: bool,
) -> MobileAccount {
    let mut snapshot = account
        .snapshot
        .unwrap_or_else(|| crate::domain::UsageSnapshot {
            quota_identity: None,
            email: None,
            plan_type: None,
            bucket_name: None,
            windows: Vec::new(),
            reset_available_count: 0,
            reset_credits: Vec::new(),
            fetched_at: None,
        });
    if !show_antigravity_third_party_limits && account.provider_id == crate::antigravity::ID {
        snapshot
            .windows
            .retain(|window| !crate::antigravity::is_third_party_window(window));
    }
    let email = snapshot.email.clone().unwrap_or_default();
    let plan_name = crate::ui_model::plan_display_name(snapshot.plan_type.as_deref());
    let mut reset_credits: Vec<MobileResetCredit> = snapshot
        .reset_credits
        .iter()
        .filter(|credit| {
            credit
                .status
                .as_deref()
                .map(|status| status == "available")
                .unwrap_or(true)
        })
        .map(|credit| MobileResetCredit {
            id: credit.id.clone().unwrap_or_default(),
            title: credit
                .title
                .clone()
                .unwrap_or_else(|| "Rate-limit reset".into()),
            description: credit.description.clone().unwrap_or_default(),
            expires_at: credit.expires_at,
        })
        .collect();
    let reset_available_count = snapshot
        .reset_available_count
        .max(reset_credits.len() as u32);
    if reset_available_count > reset_credits.len() as u32 {
        reset_credits.push(MobileResetCredit {
            id: "__next__".into(),
            title: "Rate-limit reset".into(),
            description: "Next available reset".into(),
            expires_at: None,
        });
    }
    MobileAccount {
        key,
        id: opaque_id(&account.id),
        provider_id: crate::cliproxyapi::native_provider(&account.provider_id).into(),
        masked_display_name: crate::ui_model::mask_account_name(&account.display_name),
        display_name: account.display_name,
        color: account.color_name,
        masked_email: crate::ui_model::mask_email(&email),
        email,
        plan_name: (!plan_name.is_empty()).then_some(plan_name),
        bucket_name: snapshot.bucket_name,
        pin_short: account.pin_short,
        expanded: account.expanded,
        error: account.last_error,
        windows: snapshot.windows.into_iter().map(|window| MobileWindow {
            label: window.label,
            used_percent: window.used_percent,
            duration_mins: window.duration_mins,
            resets_at: window.resets_at,
        }).collect(),
        reset_available_count,
        reset_credits,
    }
}

fn mobile_groups(accounts: &[AccountRecord], config: &AppConfig) -> (Vec<MobileGroup>, Vec<usize>) {
    if !config.group_cliproxyapi_accounts { return (Vec::new(), Vec::new()); }
    let (rows, _, _) = crate::ui_model::dashboard_model(accounts, config);
    let visible_ids = rows.iter().map(|r| r.id.to_string()).collect::<std::collections::HashSet<_>>();
    let mut hidden = accounts.iter().enumerate().filter(|(_, r)| r.enabled && !crate::cliproxyapi::is_provider(&r.provider_id) && !visible_ids.contains(&r.id))
        .map(|(key, _)| key).collect::<Vec<_>>();
    let pool = |label: &str, summary: &str, segments: &slint::ModelRc<crate::UsageSegmentView>| MobileGroupPool {
        label: label.into(), summary: summary.into(), segments: segments.iter().map(|s| MobileGroupSegment {
            label: s.label.into(), remaining: s.remaining, color: format!("#{:02x}{:02x}{:02x}", s.color.red(), s.color.green(), s.color.blue()), known: s.known,
        }).collect(),
    };
    let groups = rows.iter().filter(|r| r.is_group).filter_map(|row| {
        let members = accounts.iter().enumerate().filter(|(_, r)| r.enabled && crate::cliproxyapi::is_provider(&r.provider_id) && crate::cliproxyapi::group_id(&r.home) == row.id.as_str()).collect::<Vec<_>>();
        let key = members.first()?.0;
        let unique = crate::ui_model::unique_proxy_members(&members.iter().map(|(_, record)| *record).collect::<Vec<_>>());
        let member_keys = unique.iter().filter_map(|r| members.iter().find(|(_, member)| member.id == r.id).map(|(key, _)| *key)).collect::<Vec<_>>();
        hidden.extend(members.iter().filter(|(key, _)| !member_keys.contains(key)).map(|(key, _)| *key));
        let mut pools = Vec::new();
        if row.has_usage { pools.push(pool(&row.long_label, &row.long_percent_text, &row.long_segments)); }
        if row.has_short_limit { pools.push(pool(&row.short_label, &row.short_percent_text, &row.short_segments)); }
        pools.extend(row.detail_limits.iter().map(|limit| pool(&limit.label, &limit.percent_text, &limit.segments)));
        Some(MobileGroup { id: opaque_id(row.id.as_str()), key, member_keys, account_count: row.email.to_string(), expanded: row.expanded,
            error: row.has_error.then(|| row.error_text.into()), pools })
    }).collect();
    (groups, hidden)
}

fn authorized(
    headers: &HeaderMap,
    config: &Arc<Mutex<AppConfig>>,
    tx: &UnboundedSender<WorkerCommand>,
    persist_config: bool,
) -> bool {
    let supplied_hashes: Vec<String> = headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .filter_map(|cookie| {
            let (name, value) = cookie.trim().split_once('=')?;
            (name == COOKIE_NAME && !value.is_empty()).then(|| hash_token(value))
        })
        .collect();
    if supplied_hashes.is_empty() {
        return false;
    }
    let now = chrono::Utc::now().timestamp();
    let Ok(mut config) = config.lock() else { return false; };
    let mut last_seen_changed = false;
    let authorized = if let Some(device) = config.mobile.devices.iter_mut().find(|device| {
            device_is_active(device, now)
                && std::iter::once(&device.token_hash)
                    .chain(device.additional_token_hashes.iter())
                    .any(|expected| {
                        supplied_hashes
                            .iter()
                            .any(|supplied| constant_time_eq(expected.as_bytes(), supplied.as_bytes()))
                    })
        }) {
        if device.last_seen_at.is_none_or(|last_seen| now - last_seen >= 60) {
            device.last_seen_at = Some(now);
            last_seen_changed = true;
        }
        true
    } else {
        false
    };
    drop(config);
    if authorized && last_seen_changed && persist_config {
        let _ = tx.send(WorkerCommand::PersistSettings);
    }
    authorized
}

pub fn create_pairing(config: &mut AppConfig, uses: u8) -> String {
    let token = new_token();
    config.mobile.pairing = Some(MobilePairing {
        token_hash: hash_token(&token),
        expires_at: chrono::Utc::now().timestamp() + PAIRING_TTL_SECONDS,
        remaining_uses: uses.clamp(1, 4),
        device_id: None,
    });
    token
}

pub fn migrate_legacy_access(config: &mut AppConfig) -> bool {
    let Some(token) = config.mobile.access_token.take().filter(|value| value.len() >= 32) else {
        config.mobile.access_token = None;
        return false;
    };
    let now = chrono::Utc::now().timestamp();
    config.mobile.devices.push(MobileDevice {
        id: uuid::Uuid::new_v4().to_string(),
        name: "Previously paired phone".into(),
        installation_id: None,
        token_hash: hash_token(&token),
        additional_token_hashes: Vec::new(),
        created_at: now,
        expires_at: 0,
        last_seen_at: None,
    });
    true
}

pub fn make_device_sessions_persistent(config: &mut AppConfig) -> bool {
    let now = chrono::Utc::now().timestamp();
    let previous_len = config.mobile.devices.len();
    config.mobile.devices.retain(|device| device_is_active(device, now));
    let mut changed = config.mobile.devices.len() != previous_len;
    for device in &mut config.mobile.devices {
        if device.expires_at != 0 {
            device.expires_at = 0;
            changed = true;
        }
    }
    changed |= deduplicate_devices(&mut config.mobile.devices);
    changed
}

fn deduplicate_devices(devices: &mut Vec<MobileDevice>) -> bool {
    let original = devices.clone();
    devices.sort_by_key(|device| {
        std::cmp::Reverse((device.last_seen_at.unwrap_or(device.created_at), device.created_at))
    });

    let mut consolidated: Vec<MobileDevice> = Vec::with_capacity(devices.len());
    for device in std::mem::take(devices) {
        let duplicate = consolidated.iter_mut().find(|existing| {
            match (&existing.installation_id, &device.installation_id) {
                (Some(left), Some(right)) => left == right,
                (None, None) => existing.name.trim().eq_ignore_ascii_case(device.name.trim()),
                _ => false,
            }
        });
        if let Some(existing) = duplicate {
            merge_device_tokens(existing, &device);
        } else {
            consolidated.push(device);
        }
    }
    *devices = consolidated;
    *devices != original
}

fn merge_device_tokens(target: &mut MobileDevice, source: &MobileDevice) {
    for token_hash in std::iter::once(&source.token_hash).chain(source.additional_token_hashes.iter()) {
        if token_hash != &target.token_hash && !target.additional_token_hashes.contains(token_hash) {
            target.additional_token_hashes.push(token_hash.clone());
        }
    }
}

pub fn device_is_active(device: &MobileDevice, now: i64) -> bool {
    device.expires_at == 0 || device.expires_at >= now
}

pub fn revoke_device(config: &mut AppConfig, id: &str) -> bool {
    let previous = config.mobile.devices.len();
    config.mobile.devices.retain(|device| device.id != id);
    previous != config.mobile.devices.len()
}

pub fn revoke_all_devices(config: &mut AppConfig) {
    config.mobile.devices.clear();
    config.mobile.pairing = None;
    config.mobile.access_token = None;
}

fn new_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

fn hash_token(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

fn normalized_device_name(value: Option<&str>) -> String {
    let value = value.unwrap_or("Android phone").trim();
    let sanitized = value
        .chars()
        .filter(|character| !character.is_control())
        .take(64)
        .collect::<String>();
    if sanitized.is_empty() { "Android phone".into() } else { sanitized }
}

fn normalized_installation_id(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    (value.len() >= 16
        && value.len() <= 64
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
        .then(|| value.to_ascii_lowercase())
}

fn normalized_cookie_path_for_request(
    value: Option<&str>,
    prefixed: bool,
    https: bool,
) -> String {
    if prefixed {
        return "/agents-usage/".into();
    }
    let normalized = normalized_cookie_path(value);
    if https && normalized == "/" && value.is_none() {
        return "/agents-usage/".into();
    }
    normalized
}

fn normalized_cookie_path(value: Option<&str>) -> String {
    let Some(path) = value else { return "/".into(); };
    if !path.starts_with('/')
        || !path.ends_with('/')
        || path.contains("..")
        || path.bytes().any(|byte| !byte.is_ascii() || byte <= 0x20 || byte == 0x7f || byte == b';')
    {
        return "/".into();
    }
    path.into()
}

fn parse_bind_address(bind: &str, port: u16) -> Result<std::net::SocketAddr, std::net::AddrParseError> {
    if let Ok(address) = bind.parse::<std::net::IpAddr>() {
        return Ok(std::net::SocketAddr::new(address, port));
    }
    format!("{bind}:{port}").parse()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

fn unauthorized() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        "Pair this device from the desktop first.",
    )
        .into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    insert_security_headers(response.headers_mut());
    response
}

fn insert_security_headers(headers: &mut HeaderMap) {
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        PERMISSIONS_POLICY,
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
}

fn static_response_etag(
    headers: &HeaderMap,
    body: &'static [u8],
    content_type: &'static str,
    cache_control: &'static str,
) -> Response {
    if headers
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|etag| etag.trim() == ASSET_ETAG)
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response.headers_mut().insert(ETAG, HeaderValue::from_static(ASSET_ETAG));
        response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
        insert_security_headers(response.headers_mut());
        return response;
    }
    let mut response = static_response(body, content_type, cache_control);
    response.headers_mut().insert(ETAG, HeaderValue::from_static(ASSET_ETAG));
    response
}

fn static_response(
    body: &'static [u8],
    content_type: &'static str,
    cache_control: &'static str,
) -> Response {
    let mut response = body.into_response();
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    response.headers_mut().insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; img-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"),
    );
    insert_security_headers(response.headers_mut());
    response
}

#[cfg(test)]
mod tests {
    use super::{
        MobileServerState, constant_time_eq, create_pairing, device_is_active,
        forwarded_over_https, make_device_sessions_persistent, migrate_legacy_access, mobile_account,
        normalized_cookie_path, parse_bind_address, router,
    };
    use crate::WorkerCommand;
    use crate::config::AppConfig;
    use crate::domain::{AccountRecord, UsageSnapshot};
    use axum::body::Body;
    use axum::http::header::{CACHE_CONTROL, RETRY_AFTER, SET_COOKIE};
    use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
    use http_body_util::BodyExt;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc::unbounded_channel;
    use tower::ServiceExt;

    #[test]
    fn constant_time_comparison_rejects_different_tokens() {
        assert!(constant_time_eq(b"same", b"same"));
        assert!(!constant_time_eq(b"same", b"diff"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn phone_groups_share_desktop_alias_selection_without_exposing_local_ids() {
        let make = |index: usize, owner: &str| AccountRecord {
            id: format!("source-{index}"), home: PathBuf::from(format!("/fixture/proxy/account-{index}.json")),
            provider_id: "cliproxyapi:codex".into(), display_name: format!("Private account {index}"), color_name: "cyan".into(),
            enabled: true, pin_short: false, expanded: false, name_revealed: false, email_revealed: false,
            confirm_credit_id: String::new(), last_error: None,
            snapshot: Some(UsageSnapshot { quota_identity: Some(owner.into()), email: None, plan_type: None, bucket_name: None,
                windows: vec![crate::domain::RateWindow { pool_id: Some("private-bucket-id".into()), label: Some("Weekly".into()), used_percent: 20.0, duration_mins: Some(10_080), resets_at: None }],
                reset_available_count: 0, reset_credits: Vec::new(), fetched_at: None }),
        };
        let mut first = make(1, "owner-a");
        first.last_error = Some("Expired".into());
        let other = make(2, "owner-b");
        let alias = make(3, "owner-a");
        let mut native = first.clone();
        native.id = "native".into(); native.provider_id = "openai".into(); native.last_error = None;
        let accounts = vec![native, first, other, alias];
        let config = AppConfig { group_cliproxyapi_accounts: true, blur_names: true, ..AppConfig::default() };
        let (groups, hidden) = super::mobile_groups(&accounts, &config);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].key, 1);
        assert_eq!(groups[0].member_keys, vec![3, 2]);
        assert_eq!(hidden, vec![0, 1]);
        assert_eq!(groups[0].pools[0].summary, "2/2");
        let serialized = serde_json::to_string(&groups).unwrap();
        assert!(!serialized.contains("/fixture") && !serialized.contains("owner-a") && !serialized.contains("Private account"));
        let serialized = serde_json::to_string(&mobile_account(3, accounts[3].clone(), true)).unwrap();
        assert!(!serialized.contains("private-bucket-id") && !serialized.contains("owner-a"));

        let mut accounts = accounts;
        accounts[0].enabled = false;
        let (groups, hidden) = super::mobile_groups(&accounts, &config);
        assert_eq!(groups[0].member_keys, vec![3, 2]);
        assert_eq!(groups[0].pools[0].summary, "2/2");
        assert_eq!(hidden, vec![1]);
    }

    #[test]
    fn phone_accounts_include_the_authoritative_display_plan() {
        let account = mobile_account(
            0,
            AccountRecord {
                id: "openai:test".into(),
                home: PathBuf::new(),
                provider_id: "openai".into(),
                display_name: "Test".into(),
                color_name: "cyan".into(),
                enabled: true,
                pin_short: false,
                expanded: false,
                name_revealed: false,
                email_revealed: false,
                confirm_credit_id: String::new(),
                snapshot: Some(UsageSnapshot {
                    quota_identity: None,
                    email: Some("test@example.com".into()),
                    plan_type: Some("free".into()),
                    bucket_name: None,
                    windows: Vec::new(),
                    reset_available_count: 0,
                    reset_credits: Vec::new(),
                    fetched_at: None,
                }),
                last_error: None,
            },
            true,
        );

        assert_eq!(account.plan_name.as_deref(), Some("Free"));
        assert!(serde_json::to_string(&account).unwrap().contains("\"plan_name\":\"Free\""));
    }

    #[test]
    fn phone_accounts_filter_antigravity_third_party_limits_when_disabled() {
        let record = AccountRecord {
            id: "antigravity:test".into(),
            home: PathBuf::new(),
            provider_id: crate::antigravity::ID.into(),
            display_name: "Antigravity".into(),
            color_name: "red".into(),
            enabled: true,
            pin_short: false,
            expanded: true,
            name_revealed: false,
            email_revealed: false,
            confirm_credit_id: String::new(),
            snapshot: Some(UsageSnapshot {
                quota_identity: None,
                email: Some("test@example.com".into()),
                plan_type: Some("Google AI Pro".into()),
                bucket_name: Some("Antigravity".into()),
                windows: vec![
                    crate::domain::RateWindow { pool_id: None, label: Some("5-hour".into()), used_percent: 10.0, duration_mins: Some(300), resets_at: None },
                    crate::domain::RateWindow { pool_id: None, label: Some("Claude/GPT 5-hour".into()), used_percent: 0.0, duration_mins: Some(300), resets_at: None },
                    crate::domain::RateWindow { pool_id: None, label: Some("Claude/GPT weekly".into()), used_percent: 0.0, duration_mins: Some(10_080), resets_at: None },
                    crate::domain::RateWindow { pool_id: None, label: Some("Weekly".into()), used_percent: 25.0, duration_mins: Some(10_080), resets_at: None },
                ],
                reset_available_count: 0,
                reset_credits: Vec::new(),
                fetched_at: Some(1_798_500_000),
            }),
            last_error: None,
        };

        assert_eq!(mobile_account(0, record.clone(), true).windows.len(), 4);
        let filtered = mobile_account(0, record, false);
        assert_eq!(filtered.windows.len(), 2);
        assert!(filtered.windows.iter().all(|w| w.label.as_deref().is_none_or(|l| !l.starts_with("Claude/GPT"))));
    }

    #[test]
    fn secure_cookie_transport_is_detected_from_reverse_proxy_header() {
        let mut headers = HeaderMap::new();
        assert!(!forwarded_over_https(&headers));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert!(forwarded_over_https(&headers));
    }

    #[test]
    fn ipv4_and_ipv6_bind_addresses_are_supported() {
        assert_eq!(parse_bind_address("0.0.0.0", 3765).unwrap().to_string(), "0.0.0.0:3765");
        assert_eq!(parse_bind_address("::", 3765).unwrap().to_string(), "[::]:3765");
    }

    #[test]
    fn cookie_paths_reject_header_injection_and_traversal() {
        assert_eq!(normalized_cookie_path(Some("/agents-usage/")), "/agents-usage/");
        assert_eq!(normalized_cookie_path(Some("/bad\r\npath/")), "/");
        assert_eq!(normalized_cookie_path(Some("/../private/")), "/");
        assert_eq!(normalized_cookie_path(Some("relative/")), "/");
    }

    #[test]
    fn legacy_master_token_becomes_an_individual_device_session() {
        let mut config = AppConfig::default();
        config.mobile.access_token = Some("a".repeat(64));
        assert!(migrate_legacy_access(&mut config));
        assert!(config.mobile.access_token.is_none());
        assert_eq!(config.mobile.devices.len(), 1);
        assert!(!config.mobile.devices[0].token_hash.contains(&"a".repeat(32)));
        assert_eq!(config.mobile.devices[0].expires_at, 0);
    }

    #[test]
    fn existing_device_sessions_become_persistent_and_remain_active() {
        let mut config = AppConfig::default();
        let now = chrono::Utc::now().timestamp();
        config.mobile.devices.push(crate::config::MobileDevice {
            id: "phone".into(),
            name: "Phone".into(),
            installation_id: None,
            token_hash: "hash".into(),
            additional_token_hashes: Vec::new(),
            created_at: now - 100,
            expires_at: now + 100,
            last_seen_at: None,
        });
        assert!(make_device_sessions_persistent(&mut config));
        assert_eq!(config.mobile.devices[0].expires_at, 0);
        assert!(device_is_active(&config.mobile.devices[0], now));
        assert!(!make_device_sessions_persistent(&mut config));
    }

    #[test]
    fn expired_device_sessions_are_not_revived() {
        let mut config = AppConfig::default();
        let now = chrono::Utc::now().timestamp();
        config.mobile.devices.push(crate::config::MobileDevice {
            id: "old-phone".into(),
            name: "Old phone".into(),
            installation_id: None,
            token_hash: "hash".into(),
            additional_token_hashes: Vec::new(),
            created_at: now - 200,
            expires_at: now - 100,
            last_seen_at: None,
        });
        assert!(make_device_sessions_persistent(&mut config));
        assert!(config.mobile.devices.is_empty());
    }

    #[test]
    fn historical_duplicate_phones_keep_the_most_recent_record_and_all_sessions() {
        let mut config = AppConfig::default();
        let now = chrono::Utc::now().timestamp();
        config.mobile.devices.extend([
            crate::config::MobileDevice {
                id: "older".into(),
                name: "Google Pixel".into(),
                installation_id: None,
                token_hash: "older-primary".into(),
                additional_token_hashes: vec!["older-route".into()],
                created_at: now - 200,
                expires_at: 0,
                last_seen_at: Some(now - 100),
            },
            crate::config::MobileDevice {
                id: "newer".into(),
                name: "google pixel".into(),
                installation_id: None,
                token_hash: "newer-primary".into(),
                additional_token_hashes: Vec::new(),
                created_at: now - 50,
                expires_at: 0,
                last_seen_at: Some(now - 10),
            },
        ]);

        assert!(make_device_sessions_persistent(&mut config));
        assert_eq!(config.mobile.devices.len(), 1);
        let device = &config.mobile.devices[0];
        assert_eq!(device.id, "newer");
        assert!(device.additional_token_hashes.contains(&"older-primary".into()));
        assert!(device.additional_token_hashes.contains(&"older-route".into()));
    }

    #[tokio::test]
    async fn pairing_is_one_time_and_issues_a_prefix_scoped_device_session() {
        let mut config = AppConfig::default();
        config.mobile.enabled = true;
        config.always_show_reset_counter = true;
        let pairing_token = create_pairing(&mut config, 1);
        let config = Arc::new(Mutex::new(config));
        let (tx, mut rx) = unbounded_channel::<WorkerCommand>();
        let accounts = Arc::new(Mutex::new(vec![AccountRecord {
            id: "openai:test".into(),
            home: PathBuf::new(),
            provider_id: "openai".into(),
            display_name: "Codex".into(),
            color_name: "cyan".into(),
            enabled: true,
            pin_short: false,
            expanded: true,
            name_revealed: false,
            email_revealed: false,
            confirm_credit_id: String::new(),
            snapshot: Some(UsageSnapshot {
                quota_identity: None,
                email: Some("test@example.com".into()),
                plan_type: Some("plus".into()),
                bucket_name: None,
                windows: Vec::new(),
                reset_available_count: 1,
                reset_credits: vec![crate::domain::ResetCredit {
                    id: Some("credit-1".into()),
                    title: Some("Full reset".into()),
                    description: None,
                    expires_at: None,
                    status: Some("available".into()),
                }],
                fetched_at: Some(1_798_500_000),
            }),
            last_error: None,
        }]));
        let reset_busy = Arc::new(AtomicBool::new(false));
        let app = router(MobileServerState {
            accounts,
            config: config.clone(),
            refreshing: Arc::new(AtomicBool::new(false)),
            reset_busy: reset_busy.clone(),
            tx,
            persist_config: false,
            last_forced_refresh: Arc::new(Mutex::new(None)),
            last_pair_failure: Arc::new(Mutex::new(None)),
            last_disk_pair_check: Arc::new(Mutex::new(None)),
            last_reset_dispatch: Arc::new(Mutex::new(None)),
            pair_lock: Arc::new(tokio::sync::Mutex::new(())),
        });

        let shell = app
            .clone()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(shell.status(), StatusCode::OK);
        assert_eq!(
            shell.headers().get(CACHE_CONTROL).unwrap(),
            "private, no-cache"
        );
        assert!(shell.headers().get(super::ETAG).is_some());

        let unauthenticated = app
            .clone()
            .oneshot(Request::get("/api/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

        for (provider, content_type) in [
            ("openai", "image/svg+xml"),
            ("opencode", "image/svg+xml"),
            ("anthropic", "image/svg+xml"),
            ("google", "image/svg+xml"),
            ("cursor", "image/svg+xml"),
            ("xai", "image/svg+xml"),
            ("antigravity", "image/png"),
        ] {
            let icon = app
                .clone()
                .oneshot(
                    Request::get(format!("/provider-icons/{provider}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(icon.status(), StatusCode::OK);
            assert_eq!(icon.headers().get("content-type").unwrap(), content_type);
        }

        let warning_icon = app
            .clone()
            .oneshot(Request::get("/warning-icon.svg").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(warning_icon.status(), StatusCode::OK);
        assert_eq!(
            warning_icon.headers().get("content-type").unwrap(),
            "image/svg+xml"
        );

        let uri = format!(
            "/agents-usage/pair?token={pairing_token}&path=/agents-usage/&device=Pixel%20test&device_id=11111111-2222-4333-8444-555555555555"
        );
        let paired = app
            .clone()
            .oneshot(
                Request::get(&uri)
                    .header("x-forwarded-proto", "https")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(paired.status(), StatusCode::SEE_OTHER);
        assert!(matches!(rx.recv().await, Some(WorkerCommand::MobileDeviceListChanged)));
        let set_cookie = paired.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
        assert!(set_cookie.contains("Path=/agents-usage/"));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        assert!(set_cookie.contains("Secure"));
        let cookie = set_cookie.split(';').next().unwrap();

        let healthy = app
            .clone()
            .oneshot(
                Request::get("/agents-usage/api/health")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(healthy.status(), StatusCode::NO_CONTENT);
        assert_eq!(config.lock().unwrap().mobile.devices[0].name, "Pixel test");

        let state = app
            .clone()
            .oneshot(
                Request::get("/agents-usage/api/state")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(state.status(), StatusCode::OK);
        let state_body = String::from_utf8(state.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(!state_body.contains("token_hash"));
        assert!(!state_body.contains("codex_executable"));
        assert!(!state_body.contains("additional_codex_homes"));
        assert!(!state_body.contains("openai:test"), "local desktop account IDs/paths must not leak to mobile");
        assert!(state_body.contains("\"always_show_reset_counter\":true"));
        assert!(state_body.contains("\"show_banked_resets\":true"));
        assert!(state_body.contains("\"usage_updated_at\":1798500000"));
        assert!(state_body.contains(&format!("\"app_version\":\"{}\"", super::APP_VERSION)));
        assert!(!state_body.contains("pin_short_global"));

        let next_pairing_token = {
            let mut config = config.lock().unwrap();
            create_pairing(&mut config, 1)
        };
        let repaired = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/agents-usage/pair?token={next_pairing_token}&path=/agents-usage/&device=Pixel%20test&device_id=11111111-2222-4333-8444-555555555555"
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(repaired.status(), StatusCode::SEE_OTHER);
        assert!(matches!(rx.recv().await, Some(WorkerCommand::MobileDeviceListChanged)));
        assert_eq!(config.lock().unwrap().mobile.devices.len(), 1);

        let stale_refresh = app
            .clone()
            .oneshot(
                Request::post("/agents-usage/api/refresh-if-stale")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_refresh.status(), StatusCode::ACCEPTED);
        assert!(matches!(rx.recv().await, Some(WorkerCommand::RefreshIfStaleMobile)));

        let manual_refresh = app
            .clone()
            .oneshot(
                Request::post("/agents-usage/api/refresh")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(manual_refresh.status(), StatusCode::ACCEPTED);
        assert!(matches!(rx.recv().await, Some(WorkerCommand::Refresh)));
        let rate_limited = app
            .clone()
            .oneshot(
                Request::post("/agents-usage/api/refresh")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rate_limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(rate_limited.headers().get(RETRY_AFTER).unwrap(), "2");

        // Banked reset redemption from phone is forbidden until enabled in desktop settings.
        let opaque = super::opaque_id("openai:test");
        let reset_body = format!(r#"{{"account_id":"{opaque}","credit_id":"credit-1"}}"#);
        let reset_forbidden = app
            .clone()
            .oneshot(
                Request::post("/agents-usage/api/reset-credit")
                    .header("cookie", cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(reset_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reset_forbidden.status(), StatusCode::FORBIDDEN);

        config.lock().unwrap().mobile.allow_banked_reset = true;
        reset_busy.store(true, std::sync::atomic::Ordering::SeqCst);
        let reset_conflict = app
            .clone()
            .oneshot(
                Request::post("/agents-usage/api/reset-credit")
                    .header("cookie", cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(reset_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reset_conflict.status(), StatusCode::CONFLICT);

        reset_busy.store(false, std::sync::atomic::Ordering::SeqCst);
        let reset_ok = app
            .clone()
            .oneshot(
                Request::post("/agents-usage/api/reset-credit")
                    .header("cookie", cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(reset_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reset_ok.status(), StatusCode::ACCEPTED);
        assert!(matches!(
            rx.recv().await,
            Some(WorkerCommand::ConsumeReset { account_id, credit_id })
                if account_id == "openai:test" && credit_id == "credit-1"
        ));

        // Cross-origin POSTs must be rejected with 403.
        let csrf = app
            .clone()
            .oneshot(
                Request::post("/agents-usage/api/refresh")
                    .header("cookie", cookie)
                    .header("sec-fetch-site", "cross-site")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf.status(), StatusCode::FORBIDDEN);

        // Trailing-slash redirect on /agents-usage.
        let redirect = app
            .clone()
            .oneshot(Request::get("/agents-usage").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(redirect.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(redirect.headers().get(super::LOCATION).unwrap(), "/agents-usage/");

        // Multiple cookies with the same name must still authorize if any matches.
        let multi_cookie = app
            .clone()
            .oneshot(
                Request::get("/agents-usage/api/health")
                    .header("cookie", format!("agents_usage_mobile=stale_bad_token; {cookie}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(multi_cookie.status(), StatusCode::NO_CONTENT);

        // ETag conditional request returns 304 Not Modified.
        let not_modified = app
            .clone()
            .oneshot(
                Request::get("/")
                    .header(super::IF_NONE_MATCH, super::ASSET_ETAG)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);

        let reused = app
            .oneshot(Request::get(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(reused.status(), StatusCode::UNAUTHORIZED);
    }
}
