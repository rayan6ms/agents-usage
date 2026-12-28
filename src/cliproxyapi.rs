//! Local CLIProxyAPI credentials are a discovery source, not a second login
//! manager. Never rewrite credentials or redeem credits through this source.
use crate::config::AppConfig;
use crate::domain::{RateWindow, UsageSnapshot};
use crate::providers::{self, ProviderCandidate, ProviderError, ProviderReading};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const PREFIX: &str = "cliproxyapi:";
pub const GROUP_PREFIX: &str = "cliproxyapi-group:";
pub const MAX_SEGMENTS: usize = 6;
const MAX_AUTH_BYTES: u64 = 1_048_576;

pub fn is_provider(provider: &str) -> bool { provider.starts_with(PREFIX) }

pub fn native_provider(provider: &str) -> &str {
    match provider.strip_prefix(PREFIX) {
        Some("codex") => providers::OPENAI,
        Some("claude") => providers::ANTHROPIC,
        Some("gemini") => providers::GOOGLE,
        Some("antigravity") => crate::antigravity::ID,
        Some("xai") => providers::XAI,
        Some(_) => "cliproxyapi",
        _ => provider,
    }
}

pub fn provider_name(provider: &str) -> &str {
    match provider.strip_prefix(PREFIX) {
        Some("codex") => "Codex",
        Some("claude") => "Claude",
        Some("gemini") => "Gemini",
        Some("antigravity") => "Antigravity",
        Some("xai") => "Grok",
        _ => "CLIProxyAPI",
    }
}

fn read_auth(path: &Path) -> Result<Value, ProviderError> {
    let mut bytes = Vec::new();
    fs::File::open(path).and_then(|file| file.take(MAX_AUTH_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| ProviderError::Message("CLIProxyAPI credential is missing or unreadable · check its auth directory".into()))?;
    if bytes.len() as u64 > MAX_AUTH_BYTES {
        return Err(ProviderError::Message("CLIProxyAPI credential exceeds the size limit".into()));
    }
    serde_json::from_slice(&bytes).map_err(|_| ProviderError::Message("CLIProxyAPI credential is invalid · check its sign-in".into()))
}

fn auth_type(auth: &Value) -> Option<String> {
    let kind = auth.get("type")?.as_str()?.trim();
    (!kind.is_empty() && kind.len() <= 64 && kind.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        .then(|| kind.to_ascii_lowercase())
}

pub fn candidates(config: &AppConfig) -> Vec<ProviderCandidate> {
    let mut directories = config.additional_cliproxyapi_auth_dirs.clone();
    if let Some(home) = crate::discovery::user_home() {
        directories.push(home.join(".cli-proxy-api"));
        let config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config"));
        for file in [config_home.join("cli-proxy-api/config.yaml"), config_home.join("cliproxyapi/config.yaml"), home.join(".cli-proxy-api/config.yaml")] {
            if let Some(directory) = configured_auth_dir(&file, &home) { directories.push(directory); }
        }
    }
    if let Some(value) = std::env::var_os("AGENTS_USAGE_CLIPROXYAPI_AUTH_DIRS") { directories.extend(std::env::split_paths(&value)); }
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for directory in directories {
        let canonical = directory.canonicalize().unwrap_or_else(|_| directory.clone());
        if !seen.insert(canonical) { continue; }
        result.extend(candidates_in(&directory));
    }
    result
}

fn parse_yaml_scalar(scalar: &str) -> Option<String> {
    let scalar = scalar.trim();
    if let Some(rest) = scalar.strip_prefix('"') {
        // Parse a double-quoted YAML/JSON string left-to-right so quotes inside
        // trailing `# comments` do not corrupt the closing quote search.
        let mut escaped = false;
        for (idx, ch) in rest.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return serde_json::from_str::<String>(&scalar[..=idx + 1]).ok();
            }
        }
        return None;
    }
    if let Some(rest) = scalar.strip_prefix('\'') {
        // YAML single-quoted string: `''` escapes a literal `'`.
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    return Some(out);
                }
            } else {
                out.push(ch);
            }
        }
        return None;
    }
    let unquoted = match scalar.find(" #").into_iter().chain(scalar.find("\t#")).min() {
        Some(pos) => &scalar[..pos],
        None => scalar,
    };
    Some(unquoted.trim().to_string())
}

fn configured_auth_dir(config: &Path, home: &Path) -> Option<PathBuf> {
    // Only the ordinary YAML path scalar is needed; never load or expose the
    // rest of a proxy config, which can contain management and provider keys.
    let mut bytes = Vec::new();
    fs::File::open(config).ok()?.take(65_536).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let scalar = text
        .lines()
        .filter(|line| !line.starts_with(char::is_whitespace))
        .find_map(|line| line.strip_prefix("auth-dir:"))?;
    let path = parse_yaml_scalar(scalar)?;
    if path.is_empty() { return None; }
    if path == "~" { return Some(home.to_path_buf()); }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return Some(home.join(rest));
    }
    let path = PathBuf::from(path);
    // CLIProxyAPI resolves relative paths against its own working directory,
    // which may differ from both ours and the config directory. Do not guess.
    path.is_absolute().then_some(path)
}

fn candidates_in(directory: &Path) -> Vec<ProviderCandidate> {
    let Ok(entries) = fs::read_dir(directory) else { return Vec::new(); };
    let mut paths = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|ext| ext == "json")).collect::<Vec<_>>();
    paths.sort();
    paths.into_iter().filter_map(|home| {
        let auth = read_auth(&home).ok()?;
        let kind = auth_type(&auth)?;
        if kind == "antigravity" { return None; }
        Some(ProviderCandidate { provider_id: format!("{PREFIX}{kind}"), home })
    }).collect()
}

pub fn is_marked(provider: &str, path: &Path) -> bool {
    if provider.eq_ignore_ascii_case("cliproxyapi:antigravity") { return false; }
    read_auth(path)
        .ok()
        .is_some_and(|auth| auth_type(&auth).as_deref() == provider.strip_prefix(PREFIX))
}

pub fn local_email(path: &Path) -> Option<String> {
    let auth = read_auth(path).ok()?;
    auth.get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn local_identity(provider: &str, path: &Path) -> Option<(Option<String>, Option<String>)> {
    let auth = read_auth(path).ok()?;
    if auth_type(&auth).as_deref() != provider.strip_prefix(PREFIX) { return None; }
    let email = auth
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((email, quota_identity_from_auth(provider, &auth)))
}

/// Provider account IDs identify quota ownership. An email alone is not enough
/// to merge personal and organization subscriptions or unrelated provider pools.
pub fn quota_identity(provider: &str, home: &Path) -> Option<String> {
    let path = if is_provider(provider) { home.to_path_buf() } else { home.join("auth.json") };
    let auth = read_auth(&path).ok()?;
    quota_identity_from_auth(provider, &auth)
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn auth_account_id(auth: &Value) -> Option<&str> {
    non_empty_str(auth.get("account_id")).or_else(|| non_empty_str(auth.pointer("/tokens/account_id")))
}

fn quota_identity_from_auth(provider: &str, auth: &Value) -> Option<String> {
    if native_provider(provider) != providers::OPENAI { return None; }
    let account = auth_account_id(auth)?;
    Some(format!("openai:{account}"))
}

pub fn group_id(home: &Path) -> String { format!("{GROUP_PREFIX}{}", crate::canonical_id(home.parent().unwrap_or(home))) }

pub async fn read_account(candidate: &ProviderCandidate) -> Result<ProviderReading, ProviderError> {
    if candidate.provider_id.eq_ignore_ascii_case("cliproxyapi:antigravity") {
        return Err(ProviderError::Message("Save an Antigravity snapshot in Settings".into()));
    }
    let auth = read_auth(&candidate.home)?;
    if auth_type(&auth).as_deref() != candidate.provider_id.strip_prefix(PREFIX) {
        return Err(ProviderError::Message("CLIProxyAPI credential changed provider · refresh account discovery".into()));
    }
    let mut snapshot = UsageSnapshot {
        quota_identity: quota_identity_from_auth(&candidate.provider_id, &auth),
        email: non_empty_str(auth.get("email")).map(str::to_string),
        plan_type: non_empty_str(auth.get("plan_type")).map(str::to_string),
        bucket_name: Some(provider_name(&candidate.provider_id).into()),
        windows: Vec::new(), reset_available_count: 0, reset_credits: Vec::new(),
        fetched_at: Some(chrono::Utc::now().timestamp()),
    };
    if auth.get("disabled").and_then(Value::as_bool) == Some(true) {
        return Ok(ProviderReading { snapshot, notice: Some("Disabled in CLIProxyAPI".into()) });
    }
    let token = non_empty_str(auth.get("access_token"))
        .or_else(|| non_empty_str(auth.pointer("/token/access_token")));
    let Some(token) = token else {
        return Ok(ProviderReading { snapshot, notice: Some("Quota is unavailable for this CLIProxyAPI credential type".into()) });
    };
    let kind = candidate.provider_id.strip_prefix(PREFIX).unwrap_or_default();
    let client = providers::http_client("CLIProxyAPI")?;
    let expected_account_id = auth_account_id(&auth);
    let value = match kind {
        "codex" => {
            let mut request = client.get("https://chatgpt.com/backend-api/wham/usage").bearer_auth(token);
            if let Some(account) = expected_account_id {
                request = request.header("ChatGPT-Account-Id", account);
            }
            let body = response_json(request).await?;
            if let Some(expected) = expected_account_id
                && non_empty_str(body.get("account_id")).is_some_and(|actual| actual != expected)
            {
                return Err(ProviderError::Message(
                    "CLIProxyAPI Codex response did not match the credential's account".into(),
                ));
            }
            body
        }
        "claude" => response_json(client.get("https://api.anthropic.com/api/oauth/usage").bearer_auth(token).header("anthropic-beta", "oauth-2025-04-20")).await?,
        "gemini" => {
            if let Some(project) = non_empty_str(auth.get("project_id")) {
                google_post(&client, token, "retrieveUserQuota", json!({"project":project})).await?
            } else {
                let cache_key = format!(
                    "cliproxy:{}:{}",
                    crate::canonical_id(&candidate.home),
                    snapshot.email.as_deref().unwrap_or("")
                );
                if let Some(project) = providers::cached_gemini_project(&cache_key) {
                    match google_post(&client, token, "retrieveUserQuota", json!({"project":project})).await {
                        Ok(value) => value,
                        Err(error) if is_project_lookup_retryable(&error) => {
                            providers::invalidate_gemini_project(&cache_key);
                            let load = google_post(&client, token, "loadCodeAssist", json!({"metadata":{"ideType":"IDE_UNSPECIFIED","platform":"PLATFORM_UNSPECIFIED","pluginType":"GEMINI"}})).await?;
                            let project = non_empty_str(load.get("cloudaicompanionProject")).map(str::to_string)
                                .ok_or_else(|| ProviderError::Message("CLIProxyAPI Gemini account has no Code Assist project".into()))?;
                            providers::store_gemini_project(cache_key, project.clone());
                            google_post(&client, token, "retrieveUserQuota", json!({"project":project})).await?
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    let load = google_post(&client, token, "loadCodeAssist", json!({"metadata":{"ideType":"IDE_UNSPECIFIED","platform":"PLATFORM_UNSPECIFIED","pluginType":"GEMINI"}})).await?;
                    let project = non_empty_str(load.get("cloudaicompanionProject")).map(str::to_string)
                        .ok_or_else(|| ProviderError::Message("CLIProxyAPI Gemini account has no Code Assist project".into()))?;
                    providers::store_gemini_project(cache_key, project.clone());
                    google_post(&client, token, "retrieveUserQuota", json!({"project":project})).await?
                }
            }
        }
        _ => return Ok(ProviderReading { snapshot, notice: Some("Quota is unavailable for this CLIProxyAPI provider".into()) }),
    };
    snapshot.windows = match kind {
        "codex" => {
            if let Some(plan) = non_empty_str(value.get("plan_type")) { snapshot.plan_type = Some(plan.into()); }
            normalize_codex(&value, chrono::Utc::now().timestamp())
        }
        "claude" => providers::normalize_claude_usage(&value),
        "gemini" => providers::normalize_gemini_quota(&value),
        _ => Vec::new(),
    };
    if snapshot.windows.is_empty() { return Err(ProviderError::Message("CLIProxyAPI account returned no supported quota pools".into())); }
    Ok(ProviderReading { snapshot, notice: None })
}

fn is_project_lookup_retryable(error: &ProviderError) -> bool {
    matches!(
        error,
        ProviderError::Request { source, .. }
            if source
                .status()
                .is_some_and(|s| matches!(s, reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::NOT_FOUND))
    )
}

async fn google_post(client: &reqwest::Client, token: &str, method: &str, body: Value) -> Result<Value, ProviderError> {
    response_json(client.post(format!("https://cloudcode-pa.googleapis.com/v1internal:{method}"))
        .bearer_auth(token).json(&body)).await
}

async fn response_json(request: reqwest::RequestBuilder) -> Result<Value, ProviderError> {
    let mut response = request.send().await.map_err(|source| ProviderError::Request { provider: "CLIProxyAPI", source })?;
    if matches!(response.status(), reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN) {
        return Err(ProviderError::Message("CLIProxyAPI sign-in expired or denied · let CLIProxyAPI refresh it, then try again".into()));
    }
    response = response.error_for_status().map_err(|source| ProviderError::Request { provider: "CLIProxyAPI", source })?;
    if response.content_length().is_some_and(|len| len > MAX_AUTH_BYTES) {
        return Err(ProviderError::Message("CLIProxyAPI quota response exceeds size limit".into()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|source| ProviderError::Request { provider: "CLIProxyAPI", source })?
    {
        if chunk.len() as u64 > MAX_AUTH_BYTES.saturating_sub(body.len() as u64) {
            return Err(ProviderError::Message("CLIProxyAPI quota response exceeds size limit".into()));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|_| ProviderError::Message("CLIProxyAPI returned invalid quota JSON".into()))
}

fn format_codex_period(duration: Option<u64>) -> String {
    match duration {
        Some(300) => "5-hour".into(),
        Some(10_080) => "Weekly".into(),
        Some(43_200) => "Monthly".into(),
        Some(1_440) => "Daily".into(),
        Some(m) if m % 1_440 == 0 => format!("{}-day", m / 1_440),
        Some(m) if m % 60 == 0 => format!("{}-hour", m / 60),
        Some(m) => format!("{m}-min"),
        None => "Usage".into(),
    }
}

fn non_null(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

fn normalize_codex_pools(
    pools: Vec<(Option<String>, Option<String>, Option<&Value>)>,
    now: i64,
) -> Vec<RateWindow> {
    let mut windows = Vec::new();
    for (pool_id_prefix, pool_name, pool) in pools {
        let Some(pool) = pool.and_then(Value::as_object) else { continue; };
        for (snake, camel) in [("primary_window", "primaryWindow"), ("secondary_window", "secondaryWindow")] {
            let Some(window) = non_null(pool.get(snake)).or_else(|| non_null(pool.get(camel))) else { continue; };
            let Some(used) = window
                .get("used_percent")
                .or_else(|| window.get("usedPercent"))
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())
            else {
                continue;
            };
            let duration = window
                .get("limit_window_seconds")
                .or_else(|| window.get("limitWindowSeconds"))
                .and_then(Value::as_u64)
                .map(|s| s / 60)
                .filter(|&m| m > 0);
            let period = format_codex_period(duration);
            let reset = providers::timestamp(window.get("reset_at").or_else(|| window.get("resetAt"))).or_else(|| {
                window
                    .get("reset_after_seconds")
                    .or_else(|| window.get("resetAfterSeconds"))
                    .and_then(Value::as_i64)
                    .map(|s| now.saturating_add(s.max(0)))
            });
            windows.push(RateWindow {
                pool_id: Some(match &pool_id_prefix {
                    Some(prefix) => format!("codex:{prefix}:{snake}"),
                    None => format!("codex:{snake}"),
                }),
                label: Some(match &pool_name {
                    Some(name) => format!("{period} · {name}"),
                    None => period,
                }),
                used_percent: (used as f32).clamp(0.0, 100.0),
                duration_mins: duration,
                resets_at: reset,
            });
        }
    }
    windows
}

pub(crate) fn normalize_codex_extra_pools(value: &Value, now: i64) -> Vec<RateWindow> {
    let mut pools: Vec<(Option<String>, Option<String>, Option<&Value>)> = vec![(
        Some("code_review".into()),
        Some("Code review".into()),
        non_null(value.get("code_review_rate_limit")).or_else(|| non_null(value.get("codeReviewRateLimit"))),
    )];
    if let Some(additional) = non_null(value.get("additional_rate_limits"))
        .or_else(|| non_null(value.get("additionalRateLimits")))
        .and_then(Value::as_array)
    {
        pools.extend(additional.iter().enumerate().map(|(index, pool)| {
            let name = non_empty_str(pool.get("limit_name"))
                .or_else(|| non_empty_str(pool.get("limitName")))
                .or_else(|| non_empty_str(pool.get("metered_feature")))
                .or_else(|| non_empty_str(pool.get("meteredFeature")))
                .map(str::to_string)
                .unwrap_or_else(|| format!("Additional quota {}", index + 1));
            let inner = non_null(pool.get("rate_limit")).or_else(|| non_null(pool.get("rateLimit")));
            (Some(format!("additional:{index}:{name}")), Some(name), inner)
        }));
    }
    normalize_codex_pools(pools, now)
}

fn normalize_codex(value: &Value, now: i64) -> Vec<RateWindow> {
    let primary = vec![(
        None,
        None,
        non_null(value.get("rate_limit")).or_else(|| non_null(value.get("rateLimit"))),
    )];
    let mut windows = normalize_codex_pools(primary, now);
    windows.extend(normalize_codex_extra_pools(value, now));
    windows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_is_shallow_typed_and_rejects_unrelated_or_oversized_json() {
        let root = std::env::temp_dir().join(format!("agents-usage-proxy-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("account.json"), br#"{"type":"codex","email":"fixture@example.com","account_id":"account-a"}"#).unwrap();
        fs::write(root.join("unrelated.json"), b"{}").unwrap();
        fs::write(root.join("nested/hidden.json"), br#"{"type":"claude"}"#).unwrap();
        fs::write(root.join("oversized.json"), vec![b' '; MAX_AUTH_BYTES as usize + 1]).unwrap();
        let found = candidates_in(&root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].provider_id, "cliproxyapi:codex");
        assert!(is_marked(&found[0].provider_id, &found[0].home));
        assert_eq!(quota_identity(&found[0].provider_id, &found[0].home).as_deref(), Some("openai:account-a"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_periods_and_additional_model_pools_keep_separate_resets() {
        let windows = normalize_codex(&json!({"rate_limit":{"primary_window":{"used_percent":25,"limit_window_seconds":18000,"reset_at":10000},"secondary_window":{"used_percent":60,"limit_window_seconds":604800,"reset_after_seconds":7200}},"additional_rate_limits":[{"limit_name":"Review","rate_limit":{"primary_window":{"used_percent":100,"limit_window_seconds":18000,"reset_at":20000}}}]}), 100);
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].label.as_deref(), Some("5-hour"));
        assert_eq!(windows[1].resets_at, Some(7300));
        assert_eq!(windows[2].label.as_deref(), Some("5-hour · Review"));
        assert!(normalize_codex(&json!({"total_tokens":123}), 0).is_empty());
    }

    #[test]
    fn monthly_and_review_quotas_are_not_relabelled_as_weekly_or_five_hour() {
        let windows = normalize_codex(&json!({"rate_limit":{"primary_window":{"used_percent":10,"limit_window_seconds":2592000}},"code_review_rate_limit":{"secondary_window":{"used_percent":90,"limit_window_seconds":604800}}}), 0);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label.as_deref(), Some("Monthly"));
        assert_eq!(windows[1].label.as_deref(), Some("Weekly · Code review"));
        assert_ne!(windows[0].pool_id, windows[1].pool_id);
    }

    #[test]
    fn proxy_config_discovery_reads_only_the_auth_directory_scalar() {
        let root = std::env::temp_dir().join(format!("agents-usage-proxy-config-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("config.yaml");
        fs::write(&path, "auth-dir: '~/proxy auths' # local credentials\n").unwrap();
        assert_eq!(configured_auth_dir(&path, &root), Some(root.join("proxy auths")));
        fs::write(&path, "oauth:\n  auth-dir: '~/unrelated'\n").unwrap();
        assert_eq!(configured_auth_dir(&path, &root), None);
        fs::write(&path, "auth-dir: './relative-to-proxy-working-directory'\n").unwrap();
        assert_eq!(configured_auth_dir(&path, &root), None);
        let abs = root.join("proxy-auth");
        let abs_yaml = abs.to_string_lossy().replace('\\', "/");
        let abs_expected = PathBuf::from(&abs_yaml);
        fs::write(&path, format!("auth-dir: \"{abs_yaml}\"\n")).unwrap();
        assert_eq!(configured_auth_dir(&path, &root), Some(abs_expected.clone()));
        // Quotes/apostrophes inside trailing comments and tab comments must not corrupt the path.
        fs::write(&path, "auth-dir: '~/proxy auths' # user's proxy auths\n").unwrap();
        assert_eq!(configured_auth_dir(&path, &root), Some(root.join("proxy auths")));
        fs::write(&path, format!("auth-dir: \"{abs_yaml}\" # \"prod\"\n")).unwrap();
        assert_eq!(configured_auth_dir(&path, &root), Some(abs_expected.clone()));
        fs::write(&path, format!("\u{FEFF}auth-dir: {abs_yaml}\t# comment\n")).unwrap();
        assert_eq!(configured_auth_dir(&path, &root), Some(abs_expected));
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn disabled_and_unsupported_credentials_do_not_request_quota() {
        let root = std::env::temp_dir().join(format!("agents-usage-proxy-disabled-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let home = root.join("account.json");
        fs::write(&home, br#"{"type":"codex","disabled":true,"access_token":"must-not-be-sent"}"#).unwrap();
        let reading = read_account(&ProviderCandidate { provider_id: "cliproxyapi:codex".into(), home: home.clone() }).await.unwrap();
        assert!(reading.snapshot.windows.is_empty());
        assert_eq!(reading.notice.as_deref(), Some("Disabled in CLIProxyAPI"));
        fs::write(&home, br#"{"type":"unsupported","access_token":"must-not-be-sent"}"#).unwrap();
        let reading = read_account(&ProviderCandidate { provider_id: "cliproxyapi:unsupported".into(), home }).await.unwrap();
        assert!(reading.snapshot.windows.is_empty());
        assert!(reading.notice.unwrap().contains("unavailable"));
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[ignore = "Requires local CLIProxyAPI Codex credentials and first-party network access"]
    async fn live_local_codex_quota() {
        let accounts = candidates(&AppConfig::default()).into_iter().filter(|c| c.provider_id == "cliproxyapi:codex").take(2).collect::<Vec<_>>();
        assert!(!accounts.is_empty(), "No local CLIProxyAPI Codex credentials found");
        for account in accounts {
            let reading = read_account(&account).await.unwrap();
            assert!(reading.notice.is_none());
            assert!(!reading.snapshot.windows.is_empty());
            assert!(reading.snapshot.windows.iter().all(|w| w.used_percent.is_finite() && (0.0..=100.0).contains(&w.used_percent)));
            println!("CLIProxyAPI Codex: {} quota pools returned", reading.snapshot.windows.len());
        }
    }
}
