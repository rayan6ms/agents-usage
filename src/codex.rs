use crate::discovery::user_home;
use crate::domain::{RateWindow, ResetCredit, UsageSnapshot};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Semaphore;
use tokio::time::timeout;

const RPC_TIMEOUT: Duration = Duration::from_secs(8);
const READ_ATTEMPTS: usize = 3;
const READ_RETRY_BASE_MS: u64 = 350;

#[derive(Debug, Error)]
pub enum CodexError {
    #[error("Codex executable was not found")]
    NotFound,
    #[error("could not start Codex: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("Codex App Server I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("Codex App Server timed out waiting for response {0}")]
    Timeout(i64),
    #[error("Codex App Server exited before response {0}")]
    Exited(i64),
    #[error("Codex App Server returned an error for {method}: {message}")]
    Rpc { method: String, message: String },
    #[error("Codex App Server returned an unexpected response: {0}")]
    Protocol(String),
    #[error("Codex quota request failed: {0}")]
    Http(#[from] reqwest::Error),
}

const MAX_AUTH_BYTES: u64 = 1_048_576;

fn read_auth_json_bounded(path: &Path) -> Result<Value, CodexError> {
    use std::io::Read;
    let file = fs::File::open(path).map_err(|error| {
        let detail = match error.kind() {
            std::io::ErrorKind::NotFound => "was not found",
            std::io::ErrorKind::PermissionDenied => "could not be read (permission denied)",
            _ => "could not be read",
        };
        CodexError::Protocol(format!("Codex auth.json {detail}"))
    })?;
    let mut data = Vec::new();
    file.take(MAX_AUTH_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|error| CodexError::Protocol(format!("Codex auth.json could not be read: {error}")))?;
    if data.len() as u64 > MAX_AUTH_BYTES {
        return Err(CodexError::Protocol("Codex auth.json exceeds size limit".into()));
    }
    serde_json::from_slice(&data)
        .map_err(|_| CodexError::Protocol("Codex auth.json is invalid".into()))
}

/// Read the non-secret identity claims from a local Codex auth file.
/// Returns `(email, optional quota_identity, login_time)`.
/// The token itself is never returned or persisted.
pub fn local_auth_identity_full(
    codex_home: &Path,
) -> Result<Option<(String, Option<String>, i64)>, CodexError> {
    let path = codex_home.join("auth.json");
    let auth = read_auth_json_bounded(&path)?;
    let Some(token) = auth
        .get("tokens")
        .and_then(|tokens| tokens.get("id_token"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let Some(payload) = token.split('.').nth(1).map(|s| s.trim_end_matches('=')) else {
        return Ok(None);
    };
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| CodexError::Protocol("Codex auth identity token is invalid".into()))?;
    let claims: Value = serde_json::from_slice(&decoded)
        .map_err(|_| CodexError::Protocol("Codex auth identity token is invalid".into()))?;
    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            claims
                .get("https://api.openai.com/profile")
                .and_then(|v| v.get("email"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .map(str::to_ascii_lowercase);
    let Some(email) = email else {
        return Ok(None);
    };
    let quota_identity = auth
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|account| format!("openai:{account}"));
    let login_time = claims
        .get("auth_time")
        .and_then(Value::as_i64)
        .or_else(|| claims.get("iat").and_then(Value::as_i64))
        .unwrap_or_else(|| {
            fs::metadata(path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0)
        });
    Ok(Some((email, quota_identity, login_time)))
}

/// Read the non-secret identity claims from a local Codex auth file.
/// The token itself is never returned or persisted.
pub fn local_auth_identity(codex_home: &Path) -> Result<Option<(String, i64)>, CodexError> {
    Ok(local_auth_identity_full(codex_home)?
        .map(|(email, _, login_time)| (email, login_time)))
}

impl CodexError {
    pub fn is_transient_read(&self) -> bool {
        match self {
            // A short-lived App Server child can race with transient local/transport
            // failures. Reads are safe to retry because they have no side effects.
            Self::Io(_) | Self::Timeout(_) | Self::Exited(_) => true,
            Self::Http(error) => {
                error.is_timeout()
                    || error.is_connect()
                    || error.is_request()
                    || error.is_body()
                    || error.status().is_some_and(|s| s.is_server_error())
            }
            Self::Rpc { message, .. } => {
                let lower = message.to_ascii_lowercase();
                if ["500", "502", "503", "504"]
                    .iter()
                    .any(|status| contains_http_status(&lower, status))
                {
                    return true;
                }
                [
                    "503 service unavailable",
                    "502 bad gateway",
                    "504 gateway timeout",
                    "server overloaded",
                    "retry later",
                    "upstream connect error",
                    "connection termination",
                    "connection reset",
                    "temporarily unavailable",
                ]
                .iter()
                .any(|needle| lower.contains(needle))
            }
            Self::NotFound | Self::Spawn(_) | Self::Protocol(_) => false,
        }
    }

    pub fn user_message(&self) -> &'static str {
        match self {
            Self::Rpc { message, .. } => {
                let lower = message.to_ascii_lowercase();
                // Authentication failures must win over quota wording. Some
                // App Server versions mention rate-limit data while reporting
                // that auth.json is missing or unusable.
                if [
                    "auth.json",
                    "authentication required",
                    "authentication",
                    "authorization",
                    "not authenticated",
                    "unauthenticated",
                    "login required",
                    "not logged in",
                    "sign in required",
                    "credential",
                    "auth file",
                ]
                .iter()
                .any(|needle| lower.contains(needle))
                {
                    "Codex sign-in is missing or invalid · check auth.json or log in again"
                } else if lower.contains("401 unauthorized")
                    || lower.contains("token_revoked")
                    || lower.contains("invalidated oauth token")
                {
                    "Sign-in expired · log in to this account again"
                } else if contains_http_status(&lower, "429")
                    || lower.contains("429 too many requests")
                    || lower.contains("too many requests")
                    || lower.contains("rate limit exceeded")
                    || lower.contains("rate_limit_exceeded")
                {
                    "Service rate-limited · try again shortly"
                } else if [
                    "internal server error",
                    "service unavailable",
                    "bad gateway",
                    "gateway timeout",
                ]
                .iter()
                .any(|needle| lower.contains(needle))
                    || self.is_transient_read()
                {
                    "Temporary service error · keeping last data"
                } else {
                    "Could not read usage data · keeping last data"
                }
            }
            Self::Io(_) | Self::Timeout(_) | Self::Exited(_) => {
                "Temporary service error · keeping last data"
            }
            Self::Http(error) if error.status() == Some(reqwest::StatusCode::TOO_MANY_REQUESTS) => {
                "Service rate-limited · try again shortly"
            }
            Self::Http(_) => "Temporary service error · keeping last data",
            Self::NotFound | Self::Spawn(_) => "Codex could not be started for this account",
            Self::Protocol(message) if message.to_ascii_lowercase().contains("auth.json") => {
                "Codex sign-in is missing or invalid · check auth.json or log in again"
            }
            Self::Protocol(_) => "Usage data was not available for this account",
        }
    }
}

fn contains_http_status(message: &str, status: &str) -> bool {
    let bytes = message.as_bytes();
    let status_bytes = status.as_bytes();
    if status_bytes.is_empty() || bytes.len() < status_bytes.len() {
        return false;
    }
    for index in 0..=bytes.len() - status_bytes.len() {
        if &bytes[index..index + status_bytes.len()] != status_bytes {
            continue;
        }
        let before_ok = index == 0 || !bytes[index - 1].is_ascii_digit();
        let after_ok = index + status_bytes.len() == bytes.len()
            || !bytes[index + status_bytes.len()].is_ascii_digit();
        if !before_ok || !after_ok {
            continue;
        }
        // Require HTTP/status context or message start to avoid matching unrelated
        // 3-digit numbers like ports or request IDs.
        let prefix = message[..index].trim_end();
        let at_start = prefix.is_empty();
        let has_context = prefix.ends_with("http")
            || prefix.ends_with("http/")
            || prefix.ends_with("status")
            || prefix.ends_with("status:")
            || prefix.ends_with("status=")
            || prefix.ends_with("code")
            || prefix.ends_with("code:")
            || prefix.ends_with("code=")
            || prefix.ends_with("error")
            || prefix.ends_with("error:")
            || prefix.ends_with('(')
            || prefix.ends_with('[');
        if at_start || has_context {
            return true;
        }
    }
    false
}

fn retry_delay(codex_home: &Path, attempt: usize) -> Duration {
    let mut hasher = DefaultHasher::new();
    codex_home.hash(&mut hasher);
    attempt.hash(&mut hasher);
    let jitter = hasher.finish() % 151;
    let exponential = READ_RETRY_BASE_MS.saturating_mul(1u64 << attempt.saturating_sub(1));
    Duration::from_millis(exponential + jitter)
}

pub fn locate_codex(configured: Option<&Path>) -> Result<PathBuf, CodexError> {
    let mut candidates = Vec::new();
    if let Some(value) = std::env::var_os("AGENTS_USAGE_CODEX_BIN") {
        candidates.push(PathBuf::from(value));
    }
    if let Some(path) = configured {
        candidates.push(path.to_path_buf());
    }
    for name in executable_names() {
        if let Some(path) = find_on_path(name) {
            candidates.push(path);
        }
    }
    if let Some(home) = user_home() {
        for name in executable_names() {
            candidates.push(home.join(".local").join("bin").join(name));
        }
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let bin = PathBuf::from(local).join("Programs").join("OpenAI").join("Codex").join("bin");
        candidates.extend(executable_names().iter().map(|name| bin.join(name)));
    }
    #[cfg(target_os = "windows")]
    if let Some(app_data) = std::env::var_os("APPDATA") {
        let npm = PathBuf::from(app_data).join("npm");
        candidates.extend(executable_names().iter().map(|name| npm.join(name)));
    }
    for directory in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        candidates.extend(executable_names().iter().map(|name| PathBuf::from(directory).join(name)));
    }

    candidates
        .into_iter()
        .find(|path| is_executable_file(path))
        .ok_or(CodexError::NotFound)
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn executable_names() -> &'static [&'static str] {
    #[cfg(target_os = "windows")]
    { &["codex.exe", "codex.cmd", "codex.bat"] }
    #[cfg(not(target_os = "windows"))]
    { &["codex"] }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

pub async fn read_openai_account(
    codex: &Path,
    codex_home: &Path,
    cli_semaphore: &Semaphore,
) -> Result<UsageSnapshot, CodexError> {
    let keyring = crate::codex_http::uses_keyring_store(codex_home);
    if !keyring || codex_home.join("auth.json").exists() {
        validate_auth_file(codex_home)?;
    }
    let mut last_error = None;
    let mut skip_http = keyring;
    for attempt in 1..=READ_ATTEMPTS {
        let reading = if !skip_http {
            match crate::codex_http::read_if_supported(codex_home).await {
                Ok(Some(mut snapshot)) => {
                    snapshot.quota_identity = crate::cliproxyapi::quota_identity(crate::providers::OPENAI, codex_home);
                    return Ok(snapshot);
                }
                Ok(None) => {
                    skip_http = true;
                    let _permit = cli_semaphore
                        .acquire()
                        .await
                        .map_err(|_| CodexError::Protocol("Codex refresh queue closed".into()))?;
                    read_openai_account_once(codex, codex_home).await
                }
                Err(error) => Err(error),
            }
        } else {
            let _permit = cli_semaphore
                .acquire()
                .await
                .map_err(|_| CodexError::Protocol("Codex refresh queue closed".into()))?;
            read_openai_account_once(codex, codex_home).await
        };
        match reading {
            Ok(mut snapshot) => {
                snapshot.quota_identity = crate::cliproxyapi::quota_identity(crate::providers::OPENAI, codex_home);
                if attempt > 1 {
                    eprintln!(
                        "Codex read recovered: {} succeeded on attempt {attempt}/{READ_ATTEMPTS}",
                        codex_home.display()
                    );
                }
                return Ok(snapshot);
            }
            Err(error) => {
                let retryable = error.is_transient_read();
                if !retryable || attempt == READ_ATTEMPTS {
                    return Err(error);
                }
                let delay = retry_delay(codex_home, attempt);
                eprintln!(
                    "Codex read transient failure: {} attempt {attempt}/{READ_ATTEMPTS}: {error}; retrying in {}ms",
                    codex_home.display(),
                    delay.as_millis(),
                );
                last_error = Some(error);
                tokio::time::sleep(delay).await;
            }
        }
    }
    Err(last_error.expect("read retry loop always records an error before exhaustion"))
}

fn validate_auth_file(codex_home: &Path) -> Result<(), CodexError> {
    let _ = read_auth_json_bounded(&codex_home.join("auth.json"))?;
    Ok(())
}

pub async fn read_openai_identity(
    codex: &Path,
    codex_home: &Path,
    cli_semaphore: &Semaphore,
) -> Result<Option<String>, CodexError> {
    if let Ok(Some((email, _))) = local_auth_identity(codex_home) {
        return Ok(Some(email));
    }
    let _permit = cli_semaphore
        .acquire()
        .await
        .map_err(|_| CodexError::Protocol("Codex identity queue closed".into()))?;
    let mut session = AppServerSession::start(codex, codex_home).await?;
    let result = async {
        session.initialize().await?;
        let account = session
            .request(1, "account/read", Some(json!({"refreshToken": false})))
            .await?;
        Ok(account_email(&account))
    }
    .await;
    session.shutdown().await;
    result
}

async fn read_openai_account_once(codex: &Path, codex_home: &Path) -> Result<UsageSnapshot, CodexError> {
    let mut session = AppServerSession::start(codex, codex_home).await?;
    let result = async {
        session.initialize().await?;
        let account = session
            .request(1, "account/read", Some(json!({"refreshToken": false})))
            .await?;
        let limits = session
            .request(2, "account/rateLimits/read", None)
            .await?;
        normalize_snapshot(account, limits)
    }
    .await;
    session.shutdown().await;
    result
}

pub async fn consume_reset(
    codex: &Path,
    codex_home: &Path,
    idempotency_key: &str,
    credit_id: Option<&str>,
) -> Result<String, CodexError> {
    let mut session = AppServerSession::start(codex, codex_home).await?;
    let result = async {
        session.initialize().await?;
        let mut params = serde_json::Map::new();
        params.insert("idempotencyKey".into(), Value::String(idempotency_key.to_string()));
        if let Some(credit_id) = credit_id.filter(|value| !value.is_empty()) {
            params.insert("creditId".into(), Value::String(credit_id.to_string()));
        }
        let value = session
            .request(8, "account/rateLimitResetCredit/consume", Some(Value::Object(params)))
            .await?;
        value
            .get("outcome")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| CodexError::Protocol("reset response is missing outcome".into()))
    }
    .await;
    session.shutdown().await;
    result
}

struct AppServerSession {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<BufReader<ChildStdout>>,
}

impl AppServerSession {
    async fn start(codex: &Path, codex_home: &Path) -> Result<Self, CodexError> {
        let mut command = Command::new(codex);
        command
            .arg("app-server")
            .env("CODEX_HOME", codex_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(target_os = "windows")]
        {
            // Keep short-lived CLI children from flashing console windows out
            // of the tray application. CREATE_NO_WINDOW is 0x08000000.
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn()
            .map_err(CodexError::Spawn)?;
        let stdin = child.stdin.take().ok_or_else(|| CodexError::Protocol("missing App Server stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| CodexError::Protocol("missing App Server stdout".into()))?;
        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout).lines(),
        })
    }

    async fn initialize(&mut self) -> Result<(), CodexError> {
        self.send(&json!({
            "method": "initialize",
            "id": 0,
            "params": {
                "clientInfo": {
                    "name": "agents-usage",
                    "title": "Agents Usage",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": { "experimentalApi": false }
            }
        }))
        .await?;
        let _ = self.wait_for_id(0, "initialize").await?;
        self.send(&json!({"method": "initialized", "params": {}})).await
    }

    async fn request(
        &mut self,
        id: i64,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, CodexError> {
        let mut request = serde_json::Map::new();
        request.insert("method".into(), Value::String(method.to_string()));
        request.insert("id".into(), Value::Number(id.into()));
        if let Some(params) = params {
            request.insert("params".into(), params);
        }
        self.send(&Value::Object(request)).await?;
        self.wait_for_id(id, method).await
    }

    async fn send(&mut self, value: &Value) -> Result<(), CodexError> {
        let mut encoded = serde_json::to_vec(value)
            .map_err(|error| CodexError::Protocol(error.to_string()))?;
        encoded.push(b'\n');
        let stdin = self.stdin.as_mut().ok_or_else(|| CodexError::Protocol("App Server stdin is closed".into()))?;
        stdin.write_all(&encoded).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn wait_for_id(&mut self, id: i64, method: &str) -> Result<Value, CodexError> {
        let future = async {
            loop {
                let line = self.stdout.next_line().await?;
                let Some(line) = line else {
                    return Err(CodexError::Exited(id));
                };
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if message.get("method").is_some() {
                    continue;
                }
                if message.get("id").and_then(Value::as_i64) != Some(id) {
                    continue;
                }
                if let Some(error) = message.get("error").filter(|v| !v.is_null()) {
                    let message_text = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown App Server error")
                        .to_string();
                    return Err(CodexError::Rpc {
                        method: method.to_string(),
                        message: message_text,
                    });
                }
                return message
                    .get("result")
                    .cloned()
                    .ok_or_else(|| CodexError::Protocol(format!("{method} response is missing result")));
            }
        };
        timeout(RPC_TIMEOUT, future)
            .await
            .map_err(|_| CodexError::Timeout(id))?
    }

    async fn shutdown(&mut self) {
        self.stdin.take();
        match timeout(Duration::from_secs(2), self.child.wait()).await {
            Ok(_) => {}
            Err(_) => {
                #[cfg(target_os = "windows")]
                if let Some(pid) = self.child.id() {
                    let mut kill_tree = Command::new("taskkill");
                    kill_tree
                        .args(["/F", "/T", "/PID", &pid.to_string()])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .creation_flags(0x0800_0000);
                    let _ = timeout(Duration::from_secs(2), kill_tree.status()).await;
                }
                let _ = self.child.start_kill();
                let _ = timeout(Duration::from_secs(2), self.child.wait()).await;
            }
        }
    }
}

pub(crate) fn normalize_snapshot(account: Value, limits: Value) -> Result<UsageSnapshot, CodexError> {
    let email = account_email(&account);
    let plan_type = account_plan_type(&account);
    let (bucket_name, windows) = normalize_windows(&limits);
    if windows.is_empty() {
        return Err(CodexError::Protocol("account/rateLimits/read returned no usable windows".into()));
    }

    let (reset_available_count, reset_credits) = normalize_reset_credits(&limits);
    Ok(UsageSnapshot {
        quota_identity: None,
        email,
        plan_type,
        bucket_name,
        windows,
        reset_available_count,
        reset_credits,
        fetched_at: Some(chrono::Utc::now().timestamp()),
    })
}

fn account_plan_type(account: &Value) -> Option<String> {
    account
        .get("account")
        .and_then(Value::as_object)
        .and_then(|value| value.get("planType"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
}

fn account_email(account: &Value) -> Option<String> {
    account
        .get("account")
        .and_then(Value::as_object)
        .and_then(|value| value.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn extract_bucket_windows(bucket: &Value) -> (Option<String>, Vec<RateWindow>) {
    let name = bucket.get("limitName").and_then(Value::as_str).map(str::to_string);
    let mut windows = Vec::new();
    for field in ["primary", "secondary"] {
        let Some(value) = bucket.get(field).and_then(Value::as_object) else { continue; };
        let Some(used) = value.get("usedPercent").and_then(Value::as_f64).filter(|v| v.is_finite()) else { continue; };
        windows.push(RateWindow {
            pool_id: None,
            label: None,
            used_percent: (used as f32).clamp(0.0, 100.0),
            duration_mins: value
                .get("windowDurationMins")
                .and_then(Value::as_u64)
                .filter(|&m| m > 0),
            resets_at: value.get("resetsAt").and_then(Value::as_i64),
        });
    }
    windows.sort_by_key(|window| window.duration_mins.unwrap_or(u64::MAX));
    (name, windows)
}

fn normalize_windows(result: &Value) -> (Option<String>, Vec<RateWindow>) {
    if let Some(map) = result.get("rateLimitsByLimitId").and_then(Value::as_object).filter(|m| !m.is_empty()) {
        let primary_key = if map.contains_key("codex") {
            "codex"
        } else {
            map.keys().min().map(String::as_str).unwrap_or_default()
        };
        if let Some(primary) = map.get(primary_key) {
            let (name, mut windows) = extract_bucket_windows(primary);
            if !windows.is_empty() {
                // Keep additional limit buckets as distinct labeled pools.
                let mut extras = map.iter().filter(|(k, _)| k.as_str() != primary_key).collect::<Vec<_>>();
                extras.sort_by_key(|(k, _)| *k);
                for (key, bucket) in extras {
                    let (bucket_label, extra_windows) = extract_bucket_windows(bucket);
                    let pool_label = bucket_label.unwrap_or_else(|| key.clone());
                    for mut w in extra_windows {
                        let period = match w.duration_mins {
                            Some(300) => "5-hour".into(),
                            Some(10_080) => "Weekly".into(),
                            Some(43_200) => "Monthly".into(),
                            Some(1_440) => "Daily".into(),
                            Some(m) if m % 1_440 == 0 => format!("{}-day", m / 1_440),
                            Some(m) if m % 60 == 0 => format!("{}-hour", m / 60),
                            Some(m) => format!("{m}-min"),
                            None => "Usage".into(),
                        };
                        w.pool_id = Some(format!("codex:{key}:{period}"));
                        w.label = Some(format!("{period} · {pool_label}"));
                        windows.push(w);
                    }
                }
                return (name, windows);
            }
        }
    }
    result
        .get("rateLimits")
        .map(extract_bucket_windows)
        .unwrap_or((None, Vec::new()))
}

pub(crate) fn normalize_reset_credits(result: &Value) -> (u32, Vec<ResetCredit>) {
    let Some(value) = result.get("rateLimitResetCredits").and_then(Value::as_object) else {
        return (0, Vec::new());
    };
    let count = value
        .get("availableCount")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(u32::MAX as u64) as u32;
    let credits = value
        .get("credits")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let object = item.as_object()?;
                    Some(ResetCredit {
                        id: object.get("id").and_then(Value::as_str).map(str::to_string),
                        title: object.get("title").and_then(Value::as_str).map(str::to_string),
                        description: object.get("description").and_then(Value::as_str).map(str::to_string),
                        expires_at: object.get("expiresAt").and_then(Value::as_i64),
                        status: object.get("status").and_then(Value::as_str).map(str::to_string),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    (count, credits)
}

#[cfg(test)]
mod tests {
    use super::{account_email, account_plan_type, validate_auth_file, CodexError};
    use serde_json::json;
    use std::fs;

    fn rpc(message: &str) -> CodexError {
        CodexError::Rpc {
            method: "account/rateLimits/read".into(),
            message: message.into(),
        }
    }

    #[test]
    fn authentication_errors_are_actionable_and_not_retried() {
        let error = rpc("401 Unauthorized: token_revoked: invalidated oauth token");
        assert!(!error.is_transient_read());
        assert_eq!(error.user_message(), "Sign-in expired · log in to this account again");
    }

    #[test]
    fn rate_limits_are_actionable_and_not_amplified_by_retries() {
        let error = rpc("429 Too Many Requests: rate limit exceeded");
        assert!(!error.is_transient_read());
        assert_eq!(error.user_message(), "Service rate-limited · try again shortly");
    }

    #[test]
    fn temporary_upstream_errors_keep_the_retry_path() {
        let error = rpc("503 Service Unavailable: retry later");
        assert!(error.is_transient_read());
        assert_eq!(error.user_message(), "Temporary service error · keeping last data");
    }

    #[test]
    fn auth_file_failures_are_not_reported_as_rate_limits() {
        let error = rpc("could not read auth.json: rate limit data is unavailable");
        assert_eq!(
            error.user_message(),
            "Codex sign-in is missing or invalid · check auth.json or log in again"
        );
    }

    #[test]
    fn generic_server_errors_are_temporary() {
        let error = rpc("500 Internal Server Error");
        assert_eq!(error.user_message(), "Temporary service error · keeping last data");
    }

    #[test]
    fn missing_and_invalid_auth_files_have_auth_specific_feedback() {
        let home = std::env::temp_dir().join(format!("agents-usage-auth-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();

        let missing = validate_auth_file(&home).unwrap_err();
        assert_eq!(
            missing.user_message(),
            "Codex sign-in is missing or invalid · check auth.json or log in again"
        );

        fs::write(home.join("auth.json"), b"not json").unwrap();
        let invalid = validate_auth_file(&home).unwrap_err();
        assert_eq!(
            invalid.user_message(),
            "Codex sign-in is missing or invalid · check auth.json or log in again"
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn account_identity_is_available_without_a_usage_response() {
        let account = json!({
            "account": {
                "type": "chatgpt",
                "email": "Moved.Account@Example.com",
                "planType": "plus"
            }
        });

        assert_eq!(
            account_email(&account).as_deref(),
            Some("Moved.Account@Example.com")
        );
        assert_eq!(account_plan_type(&account).as_deref(), Some("plus"));
    }

    #[tokio::test]
    async fn local_identity_read_does_not_wait_on_cli_semaphore() {
        let home = std::env::temp_dir().join(format!("agents-usage-id-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        let claims = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            br#"{"email":"Fast.Path@Example.com","auth_time":1700000000}"#,
        );
        let auth = json!({"tokens": {"id_token": format!("e30.{claims}.sig")}});
        fs::write(home.join("auth.json"), auth.to_string()).unwrap();

        let semaphore = tokio::sync::Semaphore::new(1);
        let _held = semaphore.acquire().await.unwrap();
        let unavailable = home.join("missing-codex");
        let email = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            super::read_openai_identity(&unavailable, &home, &semaphore),
        )
        .await
        .expect("local identity read should not block on CLI semaphore")
        .unwrap();
        assert_eq!(email.as_deref(), Some("fast.path@example.com"));
        fs::remove_dir_all(home).unwrap();
    }
}
