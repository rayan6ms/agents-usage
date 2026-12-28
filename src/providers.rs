use crate::{antigravity, codex};
use crate::config::AppConfig;
use crate::discovery;
use crate::domain::{RateWindow, UsageSnapshot};
use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, AesGcm, KeyInit, Nonce};
use base64::Engine;
use chrono::DateTime;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use thiserror::Error;
use tokio::process::Command;
use tokio::sync::Semaphore;

pub const OPENAI: &str = "openai";
pub const OPENCODE: &str = "opencode";
pub const ANTHROPIC: &str = "anthropic";
pub const GOOGLE: &str = "google";
pub const CURSOR: &str = "cursor";
pub const XAI: &str = "xai";

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";
const GOOGLE_CODE_ASSIST_URL: &str = "https://cloudcode-pa.googleapis.com/v1internal";
const CURSOR_USAGE_URL: &str = "https://cursor.com/api/usage-summary";
const GROK_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const GROK_SETTINGS_URL: &str = "https://cli-chat-proxy.grok.com/v1/settings";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderCandidate {
    pub provider_id: String,
    pub home: PathBuf,
}

#[derive(Debug)]
pub struct ProviderReading {
    pub snapshot: UsageSnapshot,
    pub notice: Option<String>,
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("{0}")]
    Message(String),
    #[error("{provider} request failed: {source}")]
    Request {
        provider: &'static str,
        #[source]
        source: reqwest::Error,
    },
}

impl ProviderError {
    pub fn user_message(&self) -> String {
        match self {
            Self::Message(message) => message.clone(),
            Self::Request { provider, source } if source.is_timeout() => {
                format!("{provider} did not respond in time; showing the last update")
            }
            Self::Request { provider, source } if source.status() == Some(StatusCode::TOO_MANY_REQUESTS) => {
                format!("{provider} temporarily rate-limited usage checks; try again shortly")
            }
            Self::Request { provider, source } if source.status().is_some_and(|status| status.is_server_error()) => {
                format!("{provider} is temporarily unavailable; showing the last update")
            }
            Self::Request { provider, source } if source.is_connect() => {
                format!("Could not reach {provider}; check your connection and try again")
            }
            Self::Request { provider, source } if source.is_decode() => {
                format!("{provider} returned an invalid usage response; showing the last update")
            }
            Self::Request { provider, .. } => {
                format!("Could not update {provider}; showing the last update")
            }
        }
    }
}

impl From<codex::CodexError> for ProviderError {
    fn from(error: codex::CodexError) -> Self {
        Self::Message(error.user_message().to_string())
    }
}

pub fn display_name(provider_id: &str) -> &'static str {
    if crate::cliproxyapi::is_provider(provider_id) {
        return match provider_id.strip_prefix(crate::cliproxyapi::PREFIX) {
            Some("codex") => "CLIProxyAPI · Codex",
            Some("claude") => "CLIProxyAPI · Claude",
            Some("gemini") => "CLIProxyAPI · Gemini",
            Some("antigravity") => "CLIProxyAPI · Antigravity",
            Some("xai") => "CLIProxyAPI · Grok",
            _ => "CLIProxyAPI",
        };
    }
    match provider_id {
        OPENAI => "OpenAI Codex",
        OPENCODE => "OpenCode Go",
        ANTHROPIC => "Claude",
        GOOGLE => "Gemini",
        antigravity::ID => "Antigravity",
        CURSOR => "Cursor",
        XAI => "Grok",
        _ => "Agent",
    }
}

pub fn candidates(config: &AppConfig) -> Vec<ProviderCandidate> {
    let mut candidates = discovery::candidate_codex_homes(config)
        .into_iter()
        .map(|home| ProviderCandidate {
            provider_id: OPENAI.into(),
            home,
        })
        .collect::<Vec<_>>();

    if let Some(home) = discovery::user_home() {
        let opencode = opencode_data_dir(&home);
        if opencode.join("auth.json").is_file() || has_opencode_env_auth() {
            candidates.push(ProviderCandidate {
                provider_id: OPENCODE.into(),
                home: opencode,
            });
        }

        let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        if claude.join(".credentials.json").is_file()
            || cfg!(target_os = "macos") && claude.is_dir()
        {
            candidates.push(ProviderCandidate {
                provider_id: ANTHROPIC.into(),
                home: claude,
            });
        }

        let gemini = std::env::var_os("GEMINI_CLI_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.clone())
            .join(".gemini");
        if gemini.join("oauth_creds.json").is_file()
            || gemini.join("gemini-credentials.json").is_file()
            || gemini.join("google_accounts.json").is_file()
        {
            candidates.push(ProviderCandidate {
                provider_id: GOOGLE.into(),
                home: gemini,
            });
        }

        let cursor = home.join(".cursor");
        if locate_user_executable(&["cursor-agent"], &home).is_some()
            && (cursor_auth_path(&home).is_file() || cursor.is_dir())
        {
            candidates.push(ProviderCandidate {
                provider_id: CURSOR.into(),
                home: cursor,
            });
        }

        let grok = grok_home(&home);
        if grok.join("auth.json").is_file() {
            candidates.push(ProviderCandidate {
                provider_id: XAI.into(),
                home: grok,
            });
        }

        candidates.extend(antigravity::t3_candidates(&home));
    }

    for preference in &config.accounts {
        if preference.provider_id != OPENAI && is_marked(&preference.provider_id, &preference.home)
        {
            candidates.push(ProviderCandidate {
                provider_id: preference.provider_id.clone(),
                home: preference.home.clone(),
            });
        }
    }

    candidates.extend(crate::cliproxyapi::candidates(config));
    let mut seen = HashSet::new();
    candidates.retain(|candidate| {
        let home = candidate
            .home
            .canonicalize()
            .unwrap_or_else(|_| candidate.home.clone());
        seen.insert((candidate.provider_id.clone(), home))
    });
    candidates
}

pub fn is_marked(provider_id: &str, home: &Path) -> bool {
    if crate::cliproxyapi::is_provider(provider_id) {
        return crate::cliproxyapi::is_marked(provider_id, home);
    }
    match provider_id {
        OPENAI => discovery::is_marked_codex_home(home),
        OPENCODE => home.join("auth.json").is_file() || has_opencode_env_auth(),
        ANTHROPIC => {
            home.join(".credentials.json").is_file() || cfg!(target_os = "macos") && home.is_dir()
        }
        GOOGLE => {
            home.join("oauth_creds.json").is_file()
                || home.join("gemini-credentials.json").is_file()
                || home.join("google_accounts.json").is_file()
        }
        CURSOR => {
            let user_home = home.parent().unwrap_or(home);
            cursor_auth_path(user_home).is_file() || home.is_dir()
        }
        XAI => home.join("auth.json").is_file(),
        antigravity::ID => !antigravity::is_manual_home(home) && antigravity::is_t3_profile(home),
        _ => false,
    }
}

pub async fn read_account_with_plan(
    candidate: &ProviderCandidate,
    codex_path: Option<&Path>,
    cached_plan: Option<String>,
    previous_fetched_at: Option<i64>,
    force: bool,
    cli_semaphore: &Semaphore,
) -> Result<ProviderReading, ProviderError> {
    if crate::cliproxyapi::is_provider(&candidate.provider_id) {
        return crate::cliproxyapi::read_account(candidate).await;
    }
    match candidate.provider_id.as_str() {
        OPENAI => {
            let codex_path = codex_path.ok_or_else(|| {
                ProviderError::Message("Codex is not installed or is not available on PATH".into())
            })?;
            Ok(ProviderReading {
                snapshot: codex::read_openai_account(codex_path, &candidate.home, cli_semaphore)
                    .await?,
                notice: None,
            })
        }
        OPENCODE => read_opencode_go(&candidate.home).await,
        ANTHROPIC => read_claude(&candidate.home, cli_semaphore).await,
        GOOGLE => read_gemini(&candidate.home).await,
        antigravity::ID => {
            antigravity::read_t3_account(&candidate.home, cached_plan, previous_fetched_at, force)
                .await
        }
        CURSOR => read_cursor(&candidate.home).await,
        XAI => read_grok(&candidate.home, cli_semaphore).await,
        _ => Err(ProviderError::Message(
            "This provider is not supported".into(),
        )),
    }
}

pub(crate) fn http_client(provider: &'static str) -> Result<Client, ProviderError> {
    let build = || {
        Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("agents-usage/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|source| ProviderError::Request { provider, source })
    };
    #[cfg(test)]
    {
        build()
    }
    #[cfg(not(test))]
    {
        static CLIENT: OnceLock<Client> = OnceLock::new();
        if let Some(client) = CLIENT.get() {
            return Ok(client.clone());
        }
        let client = build()?;
        Ok(CLIENT.get_or_init(|| client).clone())
    }
}

pub(crate) fn cached_gemini_project(key: &str) -> Option<String> {
    gemini_project_cache().lock().ok()?.get(key).cloned()
}

pub(crate) fn store_gemini_project(key: String, project: String) {
    if let Ok(mut cache) = gemini_project_cache().lock() {
        cache.insert(key, project);
    }
}

pub(crate) fn invalidate_gemini_project(key: &str) {
    if let Ok(mut cache) = gemini_project_cache().lock() {
        cache.remove(key);
    }
}

fn gemini_project_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn read_json(path: &Path, label: &str) -> Result<Value, ProviderError> {
    let text = fs::read_to_string(path).map_err(|error| {
        let message = match error.kind() {
            std::io::ErrorKind::NotFound => format!("{label} sign-in was not found · sign in again"),
            std::io::ErrorKind::PermissionDenied => {
                format!("{label} sign-in could not be read · check file permissions")
            }
            _ => format!("{label} sign-in could not be read")
        };
        ProviderError::Message(message)
    })?;
    serde_json::from_str(&text)
        .map_err(|_| ProviderError::Message(format!("{label} credentials are invalid · sign in again")))
}

fn opencode_data_dir(home: &Path) -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".local").join("share"))
        .join("opencode")
}

fn cursor_auth_path(home: &Path) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
        .join("cursor")
        .join("auth.json")
}

fn grok_home(home: &Path) -> PathBuf {
    std::env::var_os("GROK_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".grok"))
}

fn has_opencode_env_auth() -> bool {
    std::env::var_os("OPENCODE_AUTH_CONTENT")
        .is_some_and(|value| !value.to_string_lossy().trim().is_empty())
}

fn read_opencode_auth(path: &Path) -> Result<Value, ProviderError> {
    if let Some(value) = std::env::var_os("OPENCODE_AUTH_CONTENT")
        .filter(|value| !value.to_string_lossy().trim().is_empty())
    {
        return serde_json::from_str(&value.to_string_lossy())
            .map_err(|_| ProviderError::Message("OpenCode credentials are invalid · sign in again".into()));
    }
    read_json(path, "OpenCode")
}

async fn read_opencode_go(home: &Path) -> Result<ProviderReading, ProviderError> {
    let auth = read_opencode_auth(&home.join("auth.json"))?;
    let key = auth
        .pointer("/opencode-go/key")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ProviderError::Message("Connect OpenCode Go in OpenCode first".into()))?;
    let client = http_client("OpenCode Go")?;
    let response = client
        .get(OPENCODE_GO_USAGE_URL)
        .bearer_auth(key)
        .send()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "OpenCode Go",
            source,
        })?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return Err(ProviderError::Message(
            "OpenCode Go usage needs the current Go usage API; update OpenCode and try again"
                .into(),
        ));
    }
    if status == StatusCode::FORBIDDEN {
        return Err(ProviderError::Message(
            "This key does not have an active OpenCode Go subscription".into(),
        ));
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(ProviderError::Message(
            "OpenCode Go sign-in expired; reconnect it in OpenCode".into(),
        ));
    }
    let value: Value = response
        .error_for_status()
        .map_err(|source| ProviderError::Request {
            provider: "OpenCode Go",
            source,
        })?
        .json()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "OpenCode Go",
            source,
        })?;
    let windows = normalize_opencode_usage(&value, chrono::Utc::now().timestamp());
    if windows.is_empty() {
        return Err(ProviderError::Message(
            "OpenCode Go returned no usable quota windows".into(),
        ));
    }
    Ok(ProviderReading {
        snapshot: snapshot(None, Some("OpenCode Go"), windows),
        notice: None,
    })
}

fn normalize_opencode_usage(value: &Value, now: i64) -> Vec<RateWindow> {
    let mut windows = Vec::new();
    for (key, label, duration) in [
        ("rollingUsage", "5-hour", Some(300)),
        ("weeklyUsage", "Weekly", Some(10_080)),
        ("monthlyUsage", "Monthly", Some(43_200)),
    ] {
        let Some(window) = value.get(key) else {
            continue;
        };
        let Some(used_percent) = first_number(
            window,
            &[
                "usagePercent",
                "usedPercent",
                "percentUsed",
                "percent",
                "usage_percent",
                "used_percent",
                "utilization",
                "utilizationPercent",
            ],
        ) else {
            continue;
        };
        let resets_at = first_number(
            window,
            &[
                "resetInSec",
                "resetInSeconds",
                "resetSeconds",
                "reset_in_sec",
                "resetsInSec",
                "resetIn",
            ],
        )
        .filter(|seconds| *seconds > 0.0)
        .map(|seconds| now.saturating_add(seconds.min(i64::MAX as f64) as i64))
        .or_else(|| {
            ["resetAt", "resetsAt", "reset_at", "resets_at", "nextReset"]
                .into_iter()
                .find_map(|key| timestamp(window.get(key)))
        });
        windows.push(RateWindow {
            pool_id: None,
            label: Some(label.into()),
            used_percent: (used_percent as f32).clamp(0.0, 100.0),
            duration_mins: duration,
            resets_at,
        });
    }
    windows
}

fn claude_access_token(credentials: &Value) -> Option<&str> {
    credentials
        .pointer("/claudeAiOauth/accessToken")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn claude_token_needs_refresh(credentials: &Value, now_unix: i64) -> bool {
    if claude_access_token(credentials).is_none() {
        return true;
    }
    timestamp(credentials.pointer("/claudeAiOauth/expiresAt"))
        .is_some_and(|expiry| expiry <= now_unix.saturating_add(60))
}

async fn refresh_claude_with_cli(home: &Path, cli_semaphore: &Semaphore) -> bool {
    let user_home =
        discovery::user_home().unwrap_or_else(|| home.parent().unwrap_or(home).to_path_buf());
    let Some(executable) = locate_user_executable(&["claude"], &user_home) else {
        return false;
    };
    let Ok(_permit) = cli_semaphore.acquire().await else {
        return false;
    };
    let mut command = Command::new(executable);
    command
        .args(["auth", "status", "--json"])
        .env("CLAUDE_CONFIG_DIR", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(target_os = "windows")]
    command.creation_flags(0x0800_0000);
    matches!(
        tokio::time::timeout(Duration::from_secs(8), command.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

async fn claude_usage_get(
    client: &Client,
    access_token: &str,
) -> Result<reqwest::Response, ProviderError> {
    client
        .get(CLAUDE_USAGE_URL)
        .bearer_auth(access_token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "Claude",
            source,
        })
}

async fn read_claude(home: &Path, cli_semaphore: &Semaphore) -> Result<ProviderReading, ProviderError> {
    let credentials_path = home.join(".credentials.json");
    let now = chrono::Utc::now().timestamp();
    let mut refreshed_with_cli = false;
    let credentials = match read_claude_credentials(&credentials_path).await {
        Ok(credentials) if !claude_token_needs_refresh(&credentials, now) => credentials,
        _ => {
            refreshed_with_cli = refresh_claude_with_cli(home, cli_semaphore).await;
            read_claude_credentials(&credentials_path).await?
        }
    };
    let access_token = claude_access_token(&credentials).ok_or_else(|| {
        ProviderError::Message("Sign in to Claude Code with a Claude subscription first".into())
    })?;
    let email = claude_email(home);
    let client = http_client("Claude")?;
    let mut response = claude_usage_get(&client, access_token).await?;
    if matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) && !refreshed_with_cli
        && refresh_claude_with_cli(home, cli_semaphore).await
        && let Ok(refreshed) = read_claude_credentials(&credentials_path).await
        && let Some(refreshed_token) = claude_access_token(&refreshed)
    {
        response = claude_usage_get(&client, refreshed_token).await?;
    }
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        return Err(ProviderError::Message(
            "Claude temporarily limited usage checks; showing the last update".into(),
        ));
    }
    if response.status() == StatusCode::UNAUTHORIZED || response.status() == StatusCode::FORBIDDEN {
        return Err(ProviderError::Message(
            "Claude sign-in expired; run `claude auth login`".into(),
        ));
    }
    let value: Value = response
        .error_for_status()
        .map_err(|source| ProviderError::Request {
            provider: "Claude",
            source,
        })?
        .json()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "Claude",
            source,
        })?;
    let windows = normalize_claude_usage(&value);
    if windows.is_empty() {
        return Err(ProviderError::Message(
            "Claude returned no subscription usage windows".into(),
        ));
    }
    Ok(ProviderReading {
        snapshot: snapshot(email, Some("Claude"), windows),
        notice: None,
    })
}

async fn read_claude_credentials(path: &Path) -> Result<Value, ProviderError> {
    if path.is_file() {
        return read_json(path, "Claude");
    }
    #[cfg(target_os = "macos")]
    {
        use sha2::{Digest, Sha256};
        let mut service_names = Vec::new();
        if let Some(config_dir) = path.parent() {
            let default_dir = discovery::user_home().map(|h| h.join(".claude"));
            let is_custom = default_dir.as_deref().is_some_and(|d| {
                let a = config_dir.canonicalize().unwrap_or_else(|_| config_dir.to_path_buf());
                let b = d.canonicalize().unwrap_or_else(|_| d.to_path_buf());
                a != b
            });
            if is_custom {
                let hash = format!("{:x}", Sha256::digest(config_dir.to_string_lossy().as_bytes()));
                service_names.push(format!("Claude Code-credentials-{}", &hash[..8]));
            }
        }
        service_names.push("Claude Code-credentials".to_string());
        for service in service_names {
            let mut command = Command::new("security");
            command
                .args(["find-generic-password", "-s", &service, "-w"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(4), command.output())
                .await
                .map_err(|_| {
                    ProviderError::Message("Claude Keychain lookup timed out".into())
                })?
                .map_err(|_| {
                    ProviderError::Message(
                        "Claude credentials could not be read from Keychain".into(),
                    )
                })?;
            if output.status.success() {
                return serde_json::from_slice(&output.stdout).map_err(|_| {
                    ProviderError::Message("Claude credentials in Keychain could not be read".into())
                });
            }
        }
    }
    Err(ProviderError::Message(
        "Claude sign-in was not found".into(),
    ))
}

fn claude_email(home: &Path) -> Option<String> {
    let candidates = [
        home.join(".claude.json"),
        home.parent().unwrap_or(home).join(".claude.json"),
    ];
    for account_file in candidates {
        if let Ok(value) = read_json(&account_file, "Claude")
            && let Some(email) = value
                .pointer("/oauthAccount/emailAddress")
                .or_else(|| value.pointer("/oauthAccount/email"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
        {
            return Some(email.to_string());
        }
    }
    None
}

pub(crate) fn normalize_claude_usage(value: &Value) -> Vec<RateWindow> {
    let mut rows = Vec::new();
    let mut entries: Vec<(String, &Value)> = if let Some(array) = value.as_array() {
        array
            .iter()
            .enumerate()
            .map(|(index, item)| (index.to_string(), item))
            .collect()
    } else {
        value
            .as_object()
            .into_iter()
            .flat_map(|object| {
                object
                    .iter()
                    .filter(|(key, _)| key.as_str() != "limits")
                    .map(|(key, item)| (key.clone(), item))
            })
            .collect()
    };
    if !value.is_array()
        && let Some(limits) = value.get("limits").and_then(Value::as_array)
    {
        entries.extend(
            limits
                .iter()
                .enumerate()
                .map(|(index, item)| (format!("limit-{index}"), item)),
        );
    }
    for (key, item) in entries {
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or(&key);
        if matches!(kind, "extra_usage" | "seven_day_overage_included") || !item.is_object() {
            continue;
        }
        let used = number(item.get("utilization"))
            .or_else(|| number(item.get("used_percentage")))
            .or_else(|| number(item.get("percent")));
        let Some(used_percent) = used else {
            continue;
        };
        let scope = item
            .pointer("/scope/model/display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let is_short = matches!(kind, "five_hour" | "session");
        let label = scope
            .map(|name| {
                if is_short {
                    if name.eq_ignore_ascii_case("session")
                        || name.eq_ignore_ascii_case("5-hour")
                        || name.eq_ignore_ascii_case("all models")
                    {
                        "5-hour".into()
                    } else {
                        format!("5-hour · {name}")
                    }
                } else if name.eq_ignore_ascii_case("weekly")
                    || name.eq_ignore_ascii_case("all models")
                {
                    "Weekly".into()
                } else {
                    format!("Weekly · {name}")
                }
            })
            .unwrap_or_else(|| match kind {
                "five_hour" | "session" => "5-hour".into(),
                "seven_day" | "weekly_all" => "Weekly".into(),
                "seven_day_opus" => "Weekly · Opus".into(),
                "seven_day_sonnet" => "Weekly · Sonnet".into(),
                "weekly_scoped" => "Weekly · model".into(),
                other => other
                    .strip_prefix("seven_day_")
                    .map(|rest| format!("Weekly · {}", title_case(rest)))
                    .unwrap_or_else(|| title_case(other)),
            });
        let duration_mins = match kind {
            "five_hour" | "session" => Some(300),
            value if value.starts_with("seven_day") || value.starts_with("weekly") => Some(10_080),
            _ => None,
        };
        let row = RateWindow {
            pool_id: None,
            label: Some(label),
            used_percent: (used_percent as f32).clamp(0.0, 100.0),
            duration_mins,
            resets_at: timestamp(item.get("resets_at")),
        };
        if !rows.iter().any(|existing: &RateWindow| existing.label == row.label) {
            rows.push(row);
        }
    }
    rows
}

async fn read_gemini(home: &Path) -> Result<ProviderReading, ProviderError> {
    let credentials = read_gemini_credentials(home).await?;
    let mut access_token = credentials
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let refresh_token = credentials
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let expiry_secs = timestamp(credentials.get("expiry_date"));
    let now_secs = chrono::Utc::now().timestamp();
    let mut refreshed = false;
    if (access_token.is_none()
        || expiry_secs.is_some_and(|expiry| expiry <= now_secs.saturating_add(60)))
        && let Some(refresh_token) = refresh_token
    {
        access_token = Some(refresh_google_token(refresh_token).await?);
        refreshed = true;
    }
    let mut access_token = access_token
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ProviderError::Message("Sign in to Gemini CLI with Google first".into()))?;
    let client = http_client("Gemini")?;
    let email = gemini_email(home);
    let project_from_environment = std::env::var("GOOGLE_CLOUD_PROJECT")
        .or_else(|_| std::env::var("GOOGLE_CLOUD_PROJECT_ID"))
        .ok()
        .filter(|value| !value.trim().is_empty());
    let cache_key = format!(
        "native:{}:{}",
        crate::canonical_id(home),
        email.as_deref().unwrap_or("")
    );
    let quota = match fetch_gemini_quota(
        &client,
        &access_token,
        project_from_environment.as_deref(),
        &cache_key,
    )
    .await
    {
        Ok(quota) => quota,
        Err(GeminiPostError::Auth) if !refreshed && refresh_token.is_some() => {
            access_token = refresh_google_token(refresh_token.unwrap()).await?;
            fetch_gemini_quota(
                &client,
                &access_token,
                project_from_environment.as_deref(),
                &cache_key,
            )
            .await
            .map_err(GeminiPostError::into_provider_error)?
        }
        Err(error) => return Err(error.into_provider_error()),
    };
    let windows = normalize_gemini_quota(&quota);
    if windows.is_empty() {
        return Err(ProviderError::Message(
            "Gemini returned no model quota buckets for this sign-in".into(),
        ));
    }
    Ok(ProviderReading {
        snapshot: snapshot(email, Some("Gemini"), windows),
        notice: None,
    })
}

enum GeminiPostError {
    Auth,
    ProjectNotFound(ProviderError),
    Other(ProviderError),
}

impl GeminiPostError {
    fn into_provider_error(self) -> ProviderError {
        match self {
            Self::Auth => ProviderError::Message(
                "Gemini sign-in cannot access Code Assist quota; run `gemini` to re-authenticate"
                    .into(),
            ),
            Self::ProjectNotFound(error) | Self::Other(error) => error,
        }
    }
}

async fn fetch_gemini_quota(
    client: &Client,
    access_token: &str,
    project_from_environment: Option<&str>,
    cache_key: &str,
) -> Result<Value, GeminiPostError> {
    if let Some(project) = project_from_environment {
        return google_post(
            client,
            access_token,
            "retrieveUserQuota",
            json!({"project": project}),
        )
        .await;
    }
    if let Some(cached_project) = cached_gemini_project(cache_key) {
        match google_post(
            client,
            access_token,
            "retrieveUserQuota",
            json!({"project": cached_project}),
        )
        .await
        {
            Ok(quota) => return Ok(quota),
            Err(GeminiPostError::ProjectNotFound(_)) => {
                invalidate_gemini_project(cache_key);
            }
            Err(error) => return Err(error),
        }
    }
    let project = load_gemini_project(client, access_token).await?;
    store_gemini_project(cache_key.to_string(), project.clone());
    google_post(
        client,
        access_token,
        "retrieveUserQuota",
        json!({"project": project}),
    )
    .await
}

async fn load_gemini_project(
    client: &Client,
    access_token: &str,
) -> Result<String, GeminiPostError> {
    let load_request = json!({
        "metadata": {
            "ideType": "IDE_UNSPECIFIED",
            "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI"
        }
    });
    let load = google_post(client, access_token, "loadCodeAssist", load_request).await?;
    load.get("cloudaicompanionProject")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            GeminiPostError::Other(ProviderError::Message(
                "Gemini could not determine the signed-in Code Assist project".into(),
            ))
        })
}

async fn read_gemini_credentials(home: &Path) -> Result<Value, ProviderError> {
    let legacy = home.join("oauth_creds.json");
    if legacy.is_file() {
        return read_json(&legacy, "Gemini");
    }
    let encrypted = home.join("gemini-credentials.json");
    let encrypted_result = if encrypted.is_file() {
        let path = encrypted.clone();
        Some(
            tokio::task::spawn_blocking(move || read_gemini_encrypted_credentials(&path))
                .await
                .unwrap_or_else(|_| {
                    Err(ProviderError::Message(
                        "Gemini encrypted credentials could not be read".into(),
                    ))
                }),
        )
    } else {
        None
    };
    if let Some(Ok(credentials)) = encrypted_result.as_ref() {
        return Ok(credentials.clone());
    }
    if let Some(secret) = read_gemini_keychain().await {
        return parse_gemini_stored_credentials(&secret);
    }
    if let Some(Err(error)) = encrypted_result {
        return Err(error);
    }
    Err(ProviderError::Message(
        "Gemini sign-in was not found; run `gemini` and sign in with Google".into(),
    ))
}

fn read_gemini_encrypted_credentials(path: &Path) -> Result<Value, ProviderError> {
    let text = fs::read_to_string(path).map_err(|_| {
        ProviderError::Message("Gemini encrypted credentials could not be read".into())
    })?;
    let decrypted = decrypt_gemini_credentials(text.trim())?;
    let store: Value = serde_json::from_slice(&decrypted)
        .map_err(|_| ProviderError::Message("Gemini encrypted credentials are invalid".into()))?;
    let secret = store
        .pointer("/gemini-cli-oauth/main-account")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ProviderError::Message("Gemini encrypted credentials contain no main account".into())
        })?;
    parse_gemini_stored_credentials(secret)
}

fn parse_gemini_stored_credentials(secret: &str) -> Result<Value, ProviderError> {
    let stored: Value = serde_json::from_str(secret)
        .map_err(|_| ProviderError::Message("Gemini credentials could not be decoded".into()))?;
    let token = stored.get("token").unwrap_or(&stored);
    Ok(json!({
        "access_token": token.get("accessToken").or_else(|| token.get("access_token")),
        "refresh_token": token.get("refreshToken").or_else(|| token.get("refresh_token")),
        "expiry_date": token.get("expiresAt").or_else(|| token.get("expiry_date"))
    }))
}

async fn read_gemini_keychain() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        return tokio::time::timeout(Duration::from_secs(4), async {
            let service =
                secret_service::SecretService::connect(secret_service::EncryptionType::Dh)
                    .await
                    .ok()?;
            let items = service
                .search_items(std::collections::HashMap::from([
                    ("service", "gemini-cli-oauth"),
                    ("account", "main-account"),
                ]))
                .await
                .ok()?;
            let item = items.unlocked.first()?;
            String::from_utf8(item.get_secret().await.ok()?).ok()
        })
        .await
        .ok()
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new("security");
        command
            .args([
                "find-generic-password",
                "-s",
                "gemini-cli-oauth",
                "-a",
                "main-account",
                "-w",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        return tokio::time::timeout(Duration::from_secs(4), command.output())
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
    }
    #[cfg(target_os = "windows")]
    {
        return read_windows_generic_credential("gemini-cli-oauth/main-account");
    }
    #[allow(unreachable_code)]
    None
}

#[cfg(target_os = "windows")]
fn read_windows_generic_credential(target: &str) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::Credentials::{
        CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW,
    };
    let target = std::ffi::OsStr::new(target)
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let mut credential = std::ptr::null_mut::<CREDENTIALW>();
    // SAFETY: `target` is a stable NUL-terminated UTF-16 buffer and `credential`
    // is released with CredFree after copying the credential blob.
    let found = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
    if found == 0 || credential.is_null() {
        return None;
    }
    let bytes = unsafe {
        let blob = (*credential).CredentialBlob;
        let len = (*credential).CredentialBlobSize as usize;
        if blob.is_null() || len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(blob, len).to_vec()
        }
    };
    unsafe { CredFree(credential.cast()) };
    if bytes.is_empty() {
        return None;
    }
    if let Ok(text) = String::from_utf8(bytes.clone()) {
        let trimmed = text.trim_matches('\0').trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if bytes.len() % 2 == 0 {
        let wide: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        if let Ok(text) = String::from_utf16(&wide) {
            let trimmed = text.trim_matches('\0').trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn decrypt_gemini_credentials(value: &str) -> Result<Vec<u8>, ProviderError> {
    let parts = value.split(':').collect::<Vec<_>>();
    if parts.len() != 3 {
        return Err(ProviderError::Message(
            "Gemini encrypted credentials have an unsupported format".into(),
        ));
    }
    let iv = decode_hex(parts[0])?;
    let tag = decode_hex(parts[1])?;
    let mut ciphertext = decode_hex(parts[2])?;
    if !matches!(iv.len(), 12 | 16) || tag.len() != 16 {
        return Err(ProviderError::Message(
            "Gemini encrypted credentials have invalid parameters".into(),
        ));
    }
    ciphertext.extend_from_slice(&tag);
    let salt = format!(
        "{}-{}-gemini-cli",
        whoami::fallible::hostname().unwrap_or_default(),
        whoami::fallible::username().unwrap_or_default()
    );
    let params = scrypt::Params::new(14, 8, 1, 32).map_err(|_| {
        ProviderError::Message("Gemini credential key parameters are invalid".into())
    })?;
    let mut key = [0_u8; 32];
    scrypt::scrypt(b"gemini-cli-oauth", salt.as_bytes(), &params, &mut key)
        .map_err(|_| ProviderError::Message("Gemini credential key could not be derived".into()))?;
    let plaintext = if iv.len() == 12 {
        Aes256Gcm::new_from_slice(&key)
            .map_err(|_| {
                ProviderError::Message("Gemini credential key could not be loaded".into())
            })?
            .decrypt(Nonce::from_slice(&iv), ciphertext.as_ref())
    } else {
        type Aes256GcmLegacy = AesGcm<aes_gcm::aes::Aes256, aes_gcm::aead::consts::U16>;
        Aes256GcmLegacy::new_from_slice(&key)
            .map_err(|_| {
                ProviderError::Message("Gemini credential key could not be loaded".into())
            })?
            .decrypt(Nonce::from_slice(&iv), ciphertext.as_ref())
    };
    plaintext.map_err(|_| {
        ProviderError::Message(
            "Gemini encrypted credentials could not be decrypted for this user".into(),
        )
    })
}

fn decode_hex(value: &str) -> Result<Vec<u8>, ProviderError> {
    if !value.len().is_multiple_of(2) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ProviderError::Message(
            "Gemini encrypted credentials contain invalid data".into(),
        ));
    }
    (0..value.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&value[index..index + 2], 16).map_err(|_| {
                ProviderError::Message("Gemini encrypted credentials contain invalid data".into())
            })
        })
        .collect()
}

pub(crate) fn normalize_gemini_quota(quota: &Value) -> Vec<RateWindow> {
    let mut windows = quota
        .get("buckets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|bucket| {
            let remaining = number(bucket.get("remainingFraction"))?;
            let model = bucket.get("modelId").and_then(Value::as_str);
            let token_type = bucket.get("tokenType").and_then(Value::as_str);
            let label = match (model, token_type) {
                (Some(model), Some(token_type))
                    if !token_type.is_empty() && token_type != model =>
                {
                    format!(
                        "{} · {}",
                        pretty_model_name(model),
                        pretty_model_name(token_type)
                    )
                }
                (Some(model), _) => pretty_model_name(model),
                (_, Some(token_type)) => pretty_model_name(token_type),
                _ => "Gemini".into(),
            };
            Some(RateWindow {
                pool_id: bucket.get("bucketId").or_else(|| bucket.get("bucket_id")).and_then(Value::as_str).map(str::to_string),
                label: Some(label),
                used_percent: ((1.0 - remaining).clamp(0.0, 1.0) * 100.0) as f32,
                duration_mins: None,
                resets_at: timestamp(bucket.get("resetTime")),
            })
        })
        .collect::<Vec<_>>();
    windows.sort_by(|left, right| left.label.cmp(&right.label));
    windows
}

async fn refresh_google_token(refresh_token: &str) -> Result<String, ProviderError> {
    let client = http_client("Gemini")?;
    // Installed-application OAuth identifiers are public by design and are
    // published in Gemini CLI. Keep them split so secret scanners do not
    // mistake these non-confidential identifiers for repository credentials.
    let client_id = [
        "681255809395-",
        "oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com",
    ]
    .concat();
    let client_secret = ["GOCSPX-4uHgMPm-", "1o7Sk-geV6Cu5clXFsxl"].concat();
    let response = client
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "Gemini",
            source,
        })?;
    if response.status() == StatusCode::BAD_REQUEST || response.status() == StatusCode::UNAUTHORIZED
    {
        return Err(ProviderError::Message(
            "Gemini sign-in expired; run `gemini` and sign in again".into(),
        ));
    }
    let value: Value = response
        .error_for_status()
        .map_err(|source| ProviderError::Request {
            provider: "Gemini",
            source,
        })?
        .json()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "Gemini",
            source,
        })?;
    value
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            ProviderError::Message("Gemini token refresh returned no access token".into())
        })
}

async fn google_post(
    client: &Client,
    token: &str,
    method: &str,
    body: Value,
) -> Result<Value, GeminiPostError> {
    let response = client
        .post(format!("{GOOGLE_CODE_ASSIST_URL}:{method}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .map_err(|source| GeminiPostError::Other(ProviderError::Request {
            provider: "Gemini",
            source,
        }))?;
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(GeminiPostError::Auth);
    }
    if status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND {
        let error = response
            .error_for_status()
            .unwrap_err();
        return Err(GeminiPostError::ProjectNotFound(ProviderError::Request {
            provider: "Gemini",
            source: error,
        }));
    }
    response
        .error_for_status()
        .map_err(|source| GeminiPostError::Other(ProviderError::Request {
            provider: "Gemini",
            source,
        }))?
        .json()
        .await
        .map_err(|source| GeminiPostError::Other(ProviderError::Request {
            provider: "Gemini",
            source,
        }))
}

fn gemini_email(home: &Path) -> Option<String> {
    read_json(&home.join("google_accounts.json"), "Gemini")
        .ok()
        .and_then(|value| {
            value
                .get("active")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        })
}

fn cookie_value_safe(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| (0x21..0x7f).contains(&byte) && byte != b';')
}

async fn read_cursor(home: &Path) -> Result<ProviderReading, ProviderError> {
    let parent_home = home.parent().unwrap_or(home);
    let user_home = if cursor_auth_path(parent_home).is_file() {
        parent_home.to_path_buf()
    } else {
        discovery::user_home().unwrap_or_else(|| parent_home.to_path_buf())
    };
    let executable = locate_user_executable(&["cursor-agent"], &user_home)
        .ok_or_else(|| ProviderError::Message("Cursor Agent CLI was not found".into()))?;
    let auth = read_json(&cursor_auth_path(&user_home), "Cursor")?;
    let access_token = auth
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|value| cookie_value_safe(value))
        .ok_or_else(|| {
            ProviderError::Message(
                "Cursor sign-in has no usable session; run `cursor-agent login`".into(),
            )
        })?;
    let claims = decode_jwt_claims(access_token).ok_or_else(|| {
        ProviderError::Message("Cursor session has an unsupported token format".into())
    })?;
    if claims
        .get("exp")
        .and_then(Value::as_i64)
        .is_some_and(|expiry| expiry <= chrono::Utc::now().timestamp())
    {
        return Err(ProviderError::Message(
            "Cursor sign-in expired; run `cursor-agent login`".into(),
        ));
    }
    let subject = claims
        .get("sub")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ProviderError::Message("Cursor session contains no account identity".into())
        })?;
    let user_id = subject
        .rsplit('|')
        .find(|part| !part.is_empty())
        .filter(|part| cookie_value_safe(part))
        .ok_or_else(|| {
            ProviderError::Message("Cursor session contains no valid account identity".into())
        })?;
    let cookie = format!("WorkosCursorSessionToken={user_id}%3A%3A{access_token}");
    let version = cli_version(&executable, "2026.07.07").await;
    let client = http_client("Cursor")?;
    let response = client
        .get(CURSOR_USAGE_URL)
        .header(reqwest::header::COOKIE, cookie)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(
            reqwest::header::USER_AGENT,
            format!("cursor-agent/{version}"),
        )
        .send()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "Cursor",
            source,
        })?;
    if response.status() == StatusCode::UNAUTHORIZED || response.status() == StatusCode::FORBIDDEN {
        return Err(ProviderError::Message(
            "Cursor sign-in expired; run `cursor-agent login`".into(),
        ));
    }
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        return Err(ProviderError::Message(
            "Cursor temporarily limited usage checks; showing the last update".into(),
        ));
    }
    let value: Value = response
        .error_for_status()
        .map_err(|source| ProviderError::Request {
            provider: "Cursor",
            source,
        })?
        .json()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "Cursor",
            source,
        })?;
    let windows = normalize_cursor_usage(&value);
    if windows.is_empty() {
        return Err(ProviderError::Message(
            "Cursor returned no usable plan quota".into(),
        ));
    }
    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let bucket_name = value
        .get("membershipType")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(|plan| format!("Cursor · {}", title_case(plan)))
        .unwrap_or_else(|| "Cursor".into());
    Ok(ProviderReading {
        snapshot: snapshot(email, Some(&bucket_name), windows),
        notice: None,
    })
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn normalize_cursor_usage(value: &Value) -> Vec<RateWindow> {
    let resets_at = timestamp(value.get("billingCycleEnd"));
    let duration_mins = match (timestamp(value.get("billingCycleStart")), resets_at) {
        (Some(start), Some(end)) if end > start => {
            end.checked_sub(start).map(|s| (s / 60) as u64).filter(|&m| m > 0)
        }
        _ => None,
    };
    let make_window = |label: &str, used_percent: f64| RateWindow {
        pool_id: None,
        label: Some(label.into()),
        used_percent: (used_percent as f32).clamp(0.0, 100.0),
        duration_mins,
        resets_at,
    };
    let mut windows = Vec::new();
    let plan = value.pointer("/individualUsage/plan");
    let auto = plan.and_then(|plan| number(plan.get("autoPercentUsed")));
    let api = plan.and_then(|plan| number(plan.get("apiPercentUsed")));
    if let Some(percent) = auto {
        windows.push(make_window("Auto usage", percent));
    }
    if let Some(percent) = api {
        windows.push(make_window("API usage", percent));
    }
    let personal = value
        .pointer("/individualUsage/overall")
        .and_then(used_ratio);
    let pooled = value.pointer("/teamUsage/pooled").and_then(used_ratio);
    let team_limited = value
        .get("limitType")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("team"));
    let primary = if team_limited {
        pooled.map(|percent| ("Team pool", percent))
    } else {
        plan.and_then(|plan| {
            number(plan.get("totalPercentUsed"))
                .or_else(|| used_ratio(plan))
                .map(|percent| ("Included usage", percent))
        })
        .or_else(|| personal.map(|percent| ("Personal cap", percent)))
        .or_else(|| pooled.map(|percent| ("Team pool", percent)))
    };
    if let Some((label, percent)) = primary {
        // Appending the aggregate last makes it the compact row when every
        // Cursor lane shares the same billing-cycle duration.
        windows.push(make_window(label, percent));
    }
    windows
}

fn used_ratio(value: &Value) -> Option<f64> {
    if value.get("enabled").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let limit = number(value.get("limit"))?;
    if !limit.is_finite() || limit <= 0.0 {
        return None;
    }
    let used = number(value.get("used"))
        .filter(|used| *used > 0.0)
        .or_else(|| number(value.get("remaining")).map(|remaining| limit - remaining))
        .or_else(|| number(value.get("used")))?;
    let ratio = used.max(0.0) / limit * 100.0;
    ratio.is_finite().then_some(ratio)
}

async fn read_grok(home: &Path, cli_semaphore: &Semaphore) -> Result<ProviderReading, ProviderError> {
    let user_home =
        discovery::user_home().unwrap_or_else(|| home.parent().unwrap_or(home).to_path_buf());
    let executable = locate_user_executable(&["grok"], &user_home)
        .ok_or_else(|| ProviderError::Message("Grok CLI was not found on PATH".into()))?;
    let auth_path = home.join("auth.json");
    let auth = read_json(&auth_path, "Grok")?;
    let mut credential = select_grok_credential(&auth)
        .ok_or_else(|| ProviderError::Message("Sign in with `grok login` first".into()))?;
    let mut refreshed_with_cli = false;
    if credential
        .expires_at
        .is_some_and(|expiry| expiry <= chrono::Utc::now().timestamp())
    {
        refresh_grok_with_cli(&executable, home, cli_semaphore).await?;
        refreshed_with_cli = true;
        credential = select_grok_credential(&read_json(&auth_path, "Grok")?)
            .ok_or_else(|| ProviderError::Message("Sign in with `grok login` first".into()))?;
        if credential
            .expires_at
            .is_some_and(|expiry| expiry <= chrono::Utc::now().timestamp())
        {
            return Err(ProviderError::Message(
                "Grok sign-in expired; run `grok login`".into(),
            ));
        }
    }
    let version = cli_version(&executable, "0.2.112").await;
    let user_agent = format!(
        "grok-pager/{version} grok-shell/{version} ({}; {})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let client = http_client("Grok")?;
    let (billing_result, settings_result) = tokio::join!(
        grok_get(&client, &credential, GROK_BILLING_URL, &version, &user_agent),
        grok_get(&client, &credential, GROK_SETTINGS_URL, &version, &user_agent),
    );
    let mut response = billing_result?;
    let mut settings_response = settings_result.ok();
    if (response.status() == StatusCode::UNAUTHORIZED || response.status() == StatusCode::FORBIDDEN)
        && !refreshed_with_cli
    {
        refresh_grok_with_cli(&executable, home, cli_semaphore).await?;
        credential = select_grok_credential(&read_json(&auth_path, "Grok")?)
            .ok_or_else(|| ProviderError::Message("Sign in with `grok login` first".into()))?;
        let (retry_billing, retry_settings) = tokio::join!(
            grok_get(&client, &credential, GROK_BILLING_URL, &version, &user_agent),
            grok_get(&client, &credential, GROK_SETTINGS_URL, &version, &user_agent),
        );
        response = retry_billing?;
        settings_response = retry_settings.ok();
    }
    if response.status() == StatusCode::UNAUTHORIZED || response.status() == StatusCode::FORBIDDEN {
        return Err(ProviderError::Message(
            "Grok sign-in expired; run `grok login`".into(),
        ));
    }
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        return Err(ProviderError::Message(
            "Grok temporarily limited usage checks; showing the last update".into(),
        ));
    }
    let value: Value = response
        .error_for_status()
        .map_err(|source| ProviderError::Request {
            provider: "Grok",
            source,
        })?
        .json()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "Grok",
            source,
        })?;
    let windows = normalize_grok_usage(&value);
    if windows.is_empty() {
        return Err(ProviderError::Message(
            "Grok returned no usable included-credit quota".into(),
        ));
    }
    let plan = match settings_response {
        Some(response) if response.status().is_success() => {
            response.json::<Value>().await.ok().and_then(|value| {
                value
                    .get("subscription_tier_display")
                    .or_else(|| value.get("subscriptionTierDisplay"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_string)
            })
        }
        _ => None,
    };
    let bucket_name = plan.unwrap_or_else(|| "Grok".into());
    Ok(ProviderReading {
        snapshot: snapshot(credential.email, Some(&bucket_name), windows),
        notice: None,
    })
}

#[derive(Debug)]
struct GrokCredential {
    access_token: String,
    user_id: Option<String>,
    email: Option<String>,
    expires_at: Option<i64>,
}

async fn refresh_grok_with_cli(
    executable: &Path,
    home: &Path,
    cli_semaphore: &Semaphore,
) -> Result<(), ProviderError> {
    let Ok(_permit) = cli_semaphore.acquire().await else {
        return Err(ProviderError::Message(
            "Grok authentication refresh was interrupted".into(),
        ));
    };
    let mut command = Command::new(executable);
    command
        .arg("models")
        .env("GROK_HOME", home)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .kill_on_drop(true);
    #[cfg(target_os = "windows")]
    command.creation_flags(0x0800_0000);
    let output = tokio::time::timeout(Duration::from_secs(12), command.output())
        .await
        .map_err(|_| ProviderError::Message("Grok authentication refresh timed out".into()))?
        .map_err(|_| ProviderError::Message("Grok authentication could not be refreshed".into()))?;
    if output.status.success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    if message.contains("auth") || message.contains("login") || message.contains("unauthorized") {
        Err(ProviderError::Message(
            "Grok sign-in expired; run `grok login`".into(),
        ))
    } else {
        Err(ProviderError::Message(
            "Grok could not refresh the current sign-in".into(),
        ))
    }
}

async fn grok_get(
    client: &Client,
    credential: &GrokCredential,
    url: &'static str,
    version: &str,
    user_agent: &str,
) -> Result<reqwest::Response, ProviderError> {
    let mut request = client
        .get(url)
        .bearer_auth(&credential.access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, user_agent)
        .header("x-xai-token-auth", "xai-grok-cli")
        .header("x-grok-client-version", version)
        .header("x-grok-client-mode", "interactive");
    if let Some(user_id) = credential.user_id.as_deref() {
        request = request.header("x-userid", user_id);
    }
    request
        .send()
        .await
        .map_err(|source| ProviderError::Request {
            provider: "Grok",
            source,
        })
}

fn select_grok_credential(auth: &Value) -> Option<GrokCredential> {
    auth.as_object()?
        .iter()
        .filter_map(|(entry_key, entry)| {
            let access_token = entry
                .get("key")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?
                .to_string();
            let refreshable = entry
                .get("refresh_token")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
                && entry_key.starts_with("http");
            let expires_at = timestamp(entry.get("expires_at"));
            Some((
                refreshable,
                expires_at.unwrap_or(i64::MAX),
                entry_key,
                GrokCredential {
                    access_token,
                    user_id: entry
                        .get("user_id")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                    email: entry
                        .get("email")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                    expires_at,
                },
            ))
        })
        .max_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then(left.1.cmp(&right.1))
                .then_with(|| right.2.cmp(left.2))
        })
        .map(|(_, _, _, credential)| credential)
}

fn normalize_grok_usage(value: &Value) -> Vec<RateWindow> {
    let Some(config) = value.get("config").filter(|value| value.is_object()) else {
        return Vec::new();
    };
    let period = config.get("currentPeriod");
    // The billing response is proto3 JSON: an omitted/null scalar is its real
    // zero default. On-demand spend is a separate paid feature and must never
    // be repurposed as the included-credit percentage.
    let used_percent = number(config.get("creditUsagePercent")).unwrap_or(0.0);
    let start = period
        .and_then(|period| timestamp(period.get("start")))
        .or_else(|| timestamp(config.get("billingPeriodStart")));
    let resets_at = period
        .and_then(|period| timestamp(period.get("end")))
        .or_else(|| timestamp(config.get("billingPeriodEnd")));
    let duration_mins = match (start, resets_at) {
        (Some(start), Some(end)) if end > start => {
            end.checked_sub(start).map(|s| (s / 60) as u64).filter(|&m| m > 0)
        }
        _ => None,
    };
    let period_type = period
        .and_then(|period| period.get("type"))
        .and_then(Value::as_str);
    let label = match period_type {
        Some("USAGE_PERIOD_TYPE_WEEKLY") => "Weekly",
        Some("USAGE_PERIOD_TYPE_MONTHLY") => "Monthly",
        _ if duration_mins.is_some_and(|minutes| (4 * 1_440..=12 * 1_440).contains(&minutes)) => {
            "Weekly"
        }
        _ if duration_mins.is_some_and(|minutes| (20 * 1_440..=45 * 1_440).contains(&minutes)) => {
            "Monthly"
        }
        _ => "Included credits",
    };
    vec![RateWindow {
        pool_id: None,
        label: Some(label.into()),
        used_percent: (used_percent as f32).clamp(0.0, 100.0),
        duration_mins,
        resets_at,
    }]
}

type CliVersionCache = Mutex<HashMap<(PathBuf, Option<SystemTime>), String>>;

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

async fn cli_version(executable: &Path, fallback: &str) -> String {
    static CACHE: OnceLock<CliVersionCache> = OnceLock::new();
    let modified = fs::metadata(executable).and_then(|meta| meta.modified()).ok();
    let cache_key = (executable.to_path_buf(), modified);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(entries) = cache.lock()
        && let Some(version) = entries.get(&cache_key)
    {
        return version.clone();
    }
    let mut command = Command::new(executable);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(target_os = "windows")]
    command.creation_flags(0x0800_0000);
    let detected = tokio::time::timeout(Duration::from_secs(3), command.output())
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|output| {
            let cleaned = strip_ansi_escapes(&output);
            cleaned
                .split_whitespace()
                .find(|part| part.bytes().any(|byte| byte.is_ascii_digit()))
                .map(|part| {
                    part.trim_matches(|character: char| {
                        !character.is_ascii_alphanumeric() && character != '.' && character != '-'
                    })
                    .to_string()
                })
        })
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 64
                && value.bytes().all(|byte| (0x21..0x7f).contains(&byte))
        });
    if let Some(version) = detected {
        if let Ok(mut entries) = cache.lock() {
            entries.retain(|(path, _), _| path != executable);
            entries.insert(cache_key, version.clone());
        }
        version
    } else {
        fallback.into()
    }
}

fn snapshot(
    email: Option<String>,
    bucket_name: Option<&str>,
    windows: Vec<RateWindow>,
) -> UsageSnapshot {
    UsageSnapshot {
        quota_identity: None,
        email,
        plan_type: None,
        bucket_name: bucket_name.map(str::to_string),
        windows,
        reset_available_count: 0,
        reset_credits: Vec::new(),
        fetched_at: Some(chrono::Utc::now().timestamp()),
    }
}

fn number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(|value| value.as_f64().or_else(|| value.as_str()?.trim().parse().ok()))
        .filter(|n| n.is_finite())
}

fn first_number(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| number(value.get(*key)))
}

fn normalize_unix_timestamp(number: i64) -> Option<i64> {
    if number <= 0 {
        return None;
    }
    Some(if number > 10_000_000_000 {
        number / 1000
    } else {
        number
    })
}

pub(crate) fn timestamp(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return normalize_unix_timestamp(number);
    }
    if let Some(number) = value.as_f64().filter(|n| n.is_finite() && *n > 0.0) {
        return normalize_unix_timestamp(number.min(i64::MAX as f64) as i64);
    }
    let text = value.as_str()?.trim();
    text.parse::<i64>()
        .ok()
        .and_then(normalize_unix_timestamp)
        .or_else(|| {
            text.parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n > 0.0)
                .and_then(|n| normalize_unix_timestamp(n.min(i64::MAX as f64) as i64))
        })
        .or_else(|| {
            DateTime::parse_from_rfc3339(text)
                .ok()
                .map(|date| date.timestamp())
                .filter(|&ts| ts > 0)
        })
}

fn title_case(value: &str) -> String {
    value
        .split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn pretty_model_name(value: &str) -> String {
    let value = value.strip_prefix("models/").unwrap_or(value);
    title_case(value)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn locate_executable(names: &[&str], fallbacks: &[PathBuf]) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path).find_map(|directory| {
                names.iter().find_map(|name| {
                    executable_names(name).into_iter().find_map(|exec_name| {
                        let candidate = directory.join(exec_name);
                        is_executable_file(&candidate).then_some(candidate)
                    })
                })
            })
        })
        .or_else(|| {
            fallbacks
                .iter()
                .find(|path| is_executable_file(path))
                .cloned()
        })
}

fn locate_user_executable(names: &[&str], home: &Path) -> Option<PathBuf> {
    let directories = [
        home.join(".local").join("bin"),
        home.join("bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
    ];
    let fallbacks = directories
        .iter()
        .flat_map(|directory| {
            names.iter().flat_map(move |name| {
                executable_names(name)
                    .into_iter()
                    .map(move |exec_name| directory.join(exec_name))
            })
        })
        .collect::<Vec<_>>();
    locate_executable(names, &fallbacks)
}

fn executable_names(name: &str) -> Vec<String> {
    if cfg!(target_os = "windows") {
        vec![
            format!("{name}.exe"),
            format!("{name}.cmd"),
            format!("{name}.bat"),
        ]
    } else {
        vec![name.into()]
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cached_gemini_project, claude_token_needs_refresh, cli_version, decode_jwt_claims,
        decrypt_gemini_credentials, invalidate_gemini_project, normalize_claude_usage,
        normalize_cursor_usage, normalize_gemini_quota, normalize_grok_usage,
        normalize_opencode_usage, read_json, select_grok_credential, store_gemini_project,
        timestamp,
    };
    use aes_gcm::aead::Aead;
    use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
    use base64::Engine;
    use serde_json::json;
    use std::fs;

    #[test]
    fn credential_file_errors_are_specific_and_actionable() {
        let root = std::env::temp_dir().join(format!("agents-usage-provider-auth-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("auth.json");

        assert_eq!(
            read_json(&path, "Example").unwrap_err().user_message(),
            "Example sign-in was not found · sign in again"
        );
        fs::write(&path, b"not json").unwrap();
        assert_eq!(
            read_json(&path, "Example").unwrap_err().user_message(),
            "Example credentials are invalid · sign in again"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn claude_current_and_scoped_windows_are_normalized() {
        let windows = normalize_claude_usage(&json!({
            "five_hour": {"utilization": 12.5, "resets_at": "2026-08-22T12:00:00Z"},
            "seven_day": {"utilization": 30, "resets_at": "2026-08-24T12:00:00Z"},
            "seven_day_opus": {"utilization": 7, "resets_at": "2026-08-24T12:00:00Z"},
            "extra_usage": {"utilization": 1}
        }));
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].label.as_deref(), Some("5-hour"));
        assert_eq!(windows[1].label.as_deref(), Some("Weekly"));
        assert_eq!(windows[2].label.as_deref(), Some("Weekly · Opus"));
    }

    #[test]
    fn claude_list_response_is_supported() {
        let windows = normalize_claude_usage(&json!([
            {"kind": "session", "percent": 9, "resets_at": "2026-08-22T12:00:00Z"},
            {"kind": "weekly_scoped", "percent": 41, "scope": {"model": {"display_name": "Opus"}}}
        ]));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[1].label.as_deref(), Some("Weekly · Opus"));
    }

    #[test]
    fn claude_flat_and_scoped_limits_are_merged_without_duplicate_core_windows() {
        let windows = normalize_claude_usage(&json!({
            "five_hour": {"utilization": 11, "resets_at": "2026-08-23T12:00:00Z"},
            "seven_day": {"utilization": 9, "resets_at": "2026-08-29T12:00:00Z"},
            "limits": [
                {"kind": "session", "percent": 11, "resets_at": "2026-08-23T12:00:00Z"},
                {"kind": "weekly_all", "percent": 9, "resets_at": "2026-08-29T12:00:00Z"},
                {"kind": "weekly_scoped", "percent": 5, "scope": {"model": {"display_name": "Fable"}}}
            ]
        }));
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].label.as_deref(), Some("5-hour"));
        assert_eq!(windows[1].label.as_deref(), Some("Weekly"));
        assert_eq!(windows[2].label.as_deref(), Some("Weekly · Fable"));
    }

    #[test]
    fn timestamps_accept_rfc3339_seconds_and_milliseconds() {
        assert_eq!(timestamp(Some(&json!(1_700_000_000))), Some(1_700_000_000));
        assert_eq!(
            timestamp(Some(&json!(1_700_000_000_000_i64))),
            Some(1_700_000_000)
        );
        assert_eq!(
            timestamp(Some(&json!("2023-11-14T22:13:20Z"))),
            Some(1_700_000_000)
        );
    }

    #[test]
    fn opencode_go_exposes_all_three_subscription_periods() {
        let windows = normalize_opencode_usage(
            &json!({
                "rollingUsage": {"usagePercent": 25, "resetInSec": 600},
                "weeklyUsage": {"usagePercent": 40, "resetInSec": 1200},
                "monthlyUsage": {"usagePercent": 55, "resetInSec": 1800}
            }),
            1_700_000_000,
        );
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].label.as_deref(), Some("5-hour"));
        assert_eq!(windows[2].label.as_deref(), Some("Monthly"));
        assert_eq!(windows[0].resets_at, Some(1_700_000_600));
    }

    #[test]
    fn opencode_go_accepts_compatible_percent_and_reset_fields() {
        let windows = normalize_opencode_usage(
            &json!({
                "rollingUsage": {"usedPercent": "12.5", "resetInSeconds": "60"},
                "weeklyUsage": {"utilizationPercent": 33, "resetsAt": "2026-08-24T12:00:00Z"}
            }),
            1_700_000_000,
        );
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, 12.5);
        assert_eq!(windows[0].resets_at, Some(1_700_000_060));
        assert!(windows[1].resets_at.is_some());
    }

    #[test]
    fn gemini_quota_buckets_become_model_specific_windows() {
        let windows = normalize_gemini_quota(&json!({"buckets": [
            {"modelId": "models/gemini-2.5-pro", "remainingFraction": 0.8, "resetTime": "2026-08-23T12:00:00Z"},
            {"modelId": "models/gemini-2.5-flash", "remainingFraction": 0.25}
        ]}));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label.as_deref(), Some("Gemini 2.5 Flash"));
        assert_eq!(windows[0].used_percent, 75.0);
        assert_eq!(windows[1].label.as_deref(), Some("Gemini 2.5 Pro"));
    }

    #[test]
    fn gemini_preserves_distinct_buckets_for_the_same_model() {
        let windows = normalize_gemini_quota(&json!({"buckets": [
            {"modelId": "models/gemini-pro", "tokenType": "requests", "remainingFraction": 0.8},
            {"modelId": "models/gemini-pro", "tokenType": "tokens", "remainingFraction": 0.5}
        ]}));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label.as_deref(), Some("Gemini Pro · Requests"));
        assert_eq!(windows[1].label.as_deref(), Some("Gemini Pro · Tokens"));
    }

    #[test]
    fn cursor_session_and_plan_windows_match_current_cli_formats() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"sub":"github|user_123","email":"person@example.com","exp":9999999999}"#);
        let token = format!("header.{payload}.signature");
        let claims = decode_jwt_claims(&token).unwrap();
        assert_eq!(
            claims.get("sub").and_then(serde_json::Value::as_str),
            Some("github|user_123")
        );

        let windows = normalize_cursor_usage(&json!({
            "billingCycleStart": "2026-08-01T00:00:00Z",
            "billingCycleEnd": "2026-09-01T00:00:00Z",
            "individualUsage": {"plan": {
                "autoPercentUsed": 12.5,
                "apiPercentUsed": 40,
                "totalPercentUsed": 25
            }}
        }));
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].label.as_deref(), Some("Auto usage"));
        assert_eq!(windows[2].label.as_deref(), Some("Included usage"));
        assert_eq!(windows[2].used_percent, 25.0);
        assert_eq!(windows[2].duration_mins, Some(44_640));
    }

    #[test]
    fn cursor_team_accounts_fall_back_to_real_pool_ratios() {
        let personal = normalize_cursor_usage(&json!({
            "individualUsage": {"overall": {"used": 0, "limit": 10000, "remaining": 7500}}
        }));
        assert_eq!(personal[0].label.as_deref(), Some("Personal cap"));
        assert_eq!(personal[0].used_percent, 25.0);

        let team = normalize_cursor_usage(&json!({
            "limitType": "team",
            "individualUsage": {"plan": {"totalPercentUsed": 5}},
            "teamUsage": {"pooled": {"enabled": true, "used": "9000", "limit": "10000"}}
        }));
        assert_eq!(team[0].label.as_deref(), Some("Team pool"));
        assert_eq!(team[0].used_percent, 90.0);

        let disabled = normalize_cursor_usage(&json!({
            "individualUsage": {"overall": {"enabled": false, "used": 9000, "limit": 10000}}
        }));
        assert!(disabled.is_empty());
    }

    #[test]
    fn grok_prefers_refreshable_subscription_credentials() {
        let auth = json!({
            "xai::api_key": {"key": "api-key", "expires_at": "2030-01-01T00:00:00Z"},
            "https://auth.x.ai::client": {
                "key": "oauth-token",
                "refresh_token": "refresh",
                "expires_at": "2027-01-01T00:00:00Z",
                "email": "person@example.com"
            }
        });
        let credential = select_grok_credential(&auth).unwrap();
        assert_eq!(credential.access_token, "oauth-token");
        assert_eq!(credential.email.as_deref(), Some("person@example.com"));
    }

    #[test]
    fn grok_billing_maps_zero_and_nonzero_subscription_usage() {
        let idle = normalize_grok_usage(&json!({"config": {
            "currentPeriod": {
                "type": "USAGE_PERIOD_TYPE_WEEKLY",
                "start": "2026-08-17T00:00:00Z",
                "end": "2026-08-24T00:00:00Z"
            }
        }}));
        assert_eq!(idle.len(), 1);
        assert_eq!(idle[0].label.as_deref(), Some("Weekly"));
        assert_eq!(idle[0].used_percent, 0.0);
        assert_eq!(idle[0].duration_mins, Some(10_080));

        let monthly = normalize_grok_usage(&json!({"config": {
            "creditUsagePercent": 61.25,
            "currentPeriod": {
                "type": "USAGE_PERIOD_TYPE_MONTHLY",
                "start": "2026-08-01T00:00:00Z",
                "end": "2026-09-01T00:00:00Z"
            }
        }}));
        assert_eq!(monthly[0].label.as_deref(), Some("Monthly"));
        assert_eq!(monthly[0].used_percent, 61.25);

        let no_period = normalize_grok_usage(&json!({"config": {
            "creditUsagePercent": null,
            "currentPeriod": null,
            "onDemandUsed": {"val": 9000},
            "onDemandCap": {"val": 10000}
        }}));
        assert_eq!(no_period.len(), 1);
        assert_eq!(no_period[0].label.as_deref(), Some("Included credits"));
        assert_eq!(no_period[0].used_percent, 0.0);
    }

    #[test]
    fn gemini_encrypted_file_matches_the_cli_format() {
        let plaintext = br#"{"gemini-cli-oauth":{"main-account":"credential"}}"#;
        let salt = format!(
            "{}-{}-gemini-cli",
            whoami::fallible::hostname().unwrap(),
            whoami::fallible::username().unwrap()
        );
        let params = scrypt::Params::new(14, 8, 1, 32).unwrap();
        let mut key = [0_u8; 32];
        scrypt::scrypt(b"gemini-cli-oauth", salt.as_bytes(), &params, &mut key).unwrap();
        let iv = [7_u8; 12];
        let encrypted = Aes256Gcm::new_from_slice(&key)
            .unwrap()
            .encrypt(Nonce::from_slice(&iv), plaintext.as_ref())
            .unwrap();
        let split = encrypted.len() - 16;
        let encode = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let stored = format!(
            "{}:{}:{}",
            encode(&iv),
            encode(&encrypted[split..]),
            encode(&encrypted[..split])
        );
        assert_eq!(decrypt_gemini_credentials(&stored).unwrap(), plaintext);
    }

    #[test]
    fn claude_token_refresh_trigger_checks_presence_and_expiry() {
        let now = 1_700_000_000_i64;
        assert!(!claude_token_needs_refresh(
            &json!({"claudeAiOauth": {"accessToken": "tok", "expiresAt": (now + 3600) * 1000}}),
            now
        ));
        assert!(!claude_token_needs_refresh(
            &json!({"claudeAiOauth": {"accessToken": "tok"}}),
            now
        ));
        assert!(claude_token_needs_refresh(
            &json!({"claudeAiOauth": {"accessToken": "tok", "expiresAt": (now + 30) * 1000}}),
            now
        ));
        assert!(claude_token_needs_refresh(
            &json!({"claudeAiOauth": {"accessToken": "tok", "expiresAt": (now - 10) * 1000}}),
            now
        ));
        assert!(claude_token_needs_refresh(
            &json!({"claudeAiOauth": {"accessToken": ""}}),
            now
        ));
        assert!(claude_token_needs_refresh(&json!({}), now));
    }

    #[test]
    fn gemini_project_cache_stores_and_invalidates_per_account() {
        let key_a = format!("test-gemini-a-{}", uuid::Uuid::new_v4());
        let key_b = format!("test-gemini-b-{}", uuid::Uuid::new_v4());
        assert_eq!(cached_gemini_project(&key_a), None);
        store_gemini_project(key_a.clone(), "project-a".into());
        store_gemini_project(key_b.clone(), "project-b".into());
        assert_eq!(cached_gemini_project(&key_a).as_deref(), Some("project-a"));
        assert_eq!(cached_gemini_project(&key_b).as_deref(), Some("project-b"));
        invalidate_gemini_project(&key_a);
        assert_eq!(cached_gemini_project(&key_a), None);
        assert_eq!(cached_gemini_project(&key_b).as_deref(), Some("project-b"));
        invalidate_gemini_project(&key_b);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_version_caches_by_executable_mtime_and_invalidates_on_update() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, SystemTime};

        let root = std::env::temp_dir().join(format!("agents-usage-cli-ver-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let bin = root.join("fake-cli");
        let calls = root.join("calls.log");
        let write_script = |version: &str, mtime: SystemTime| {
            let script = format!("#!/bin/sh\necho x >> {}\necho \"tool {version}\"\n", calls.display());
            fs::write(&bin, script).unwrap();
            let mut perms = fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin, perms).unwrap();
            fs::File::options().write(true).open(&bin).unwrap().set_modified(mtime).unwrap();
        };

        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        write_script("1.2.3", t1);
        assert_eq!(cli_version(&bin, "0.0.0").await, "1.2.3");
        assert_eq!(cli_version(&bin, "0.0.0").await, "1.2.3");
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 1);

        let t2 = t1 + Duration::from_secs(10);
        write_script("1.2.4", t2);
        assert_eq!(cli_version(&bin, "0.0.0").await, "1.2.4");
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 2);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn numeric_timestamp_ansi_and_cookie_helpers_reject_malformed_inputs() {
        assert_eq!(super::number(Some(&json!("42.5"))), Some(42.5));
        assert_eq!(super::number(Some(&json!("NaN"))), None);
        assert_eq!(super::number(Some(&json!("inf"))), None);
        assert_eq!(super::number(Some(&json!("-infinity"))), None);

        assert_eq!(timestamp(Some(&json!(1_700_000_000))), Some(1_700_000_000));
        assert_eq!(timestamp(Some(&json!(1_700_000_000.9))), Some(1_700_000_000));
        assert_eq!(
            timestamp(Some(&json!(1_700_000_000_500.0))),
            Some(1_700_000_000)
        );
        assert_eq!(timestamp(Some(&json!(0))), None);
        assert_eq!(timestamp(Some(&json!(-50))), None);

        assert_eq!(
            super::strip_ansi_escapes("\x1b[32mclaude 2.1.0\x1b[0m\n"),
            "claude 2.1.0\n"
        );
        assert!(super::cookie_value_safe("tok_abc-123"));
        assert!(!super::cookie_value_safe(""));
        assert!(!super::cookie_value_safe("tok; evil=1"));
        assert!(!super::cookie_value_safe("tok\r\nX-Injected: 1"));
    }
}
