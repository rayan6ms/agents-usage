//! Small, read-only quota requests for ordinary file-backed Codex sign-ins.
//! Codex still owns token refresh, keyring/custom routing, and reset redemption.
use crate::codex::CodexError;
use crate::domain::UsageSnapshot;
use base64::Engine;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

const BACKEND: &str = "https://chatgpt.com/backend-api";
const MAX_BYTES: usize = 1_048_576;

struct Auth {
    access_token: String,
    account_id: String,
    email: String,
    plan: Option<String>,
}

fn read_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    fs::File::open(path)?.take(MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
    if data.len() > MAX_BYTES { return Err(std::io::Error::other("file exceeds quota-reader limit")); }
    Ok(data)
}

fn needs_cli_config(value: &toml::Value) -> bool {
    match value {
        toml::Value::Table(table) => table.iter().any(|(key, value)| {
            (key == "chatgpt_base_url" && value.as_str().map(|v| v.trim_end_matches('/')) != Some(BACKEND))
                || (key == "cli_auth_credentials_store" && value.as_str().is_some_and(|v| v != "file"))
                || needs_cli_config(value)
        }),
        toml::Value::Array(values) => values.iter().any(needs_cli_config),
        _ => false,
    }
}

fn value_uses_keyring_store(value: &toml::Value) -> bool {
    match value {
        toml::Value::Table(table) => table.iter().any(|(key, value)| {
            (key == "cli_auth_credentials_store" && value.as_str().is_some_and(|v| v != "file"))
                || value_uses_keyring_store(value)
        }),
        toml::Value::Array(values) => values.iter().any(value_uses_keyring_store),
        _ => false,
    }
}

pub(crate) fn uses_keyring_store(home: &Path) -> bool {
    let config = home.join("config.toml");
    let Ok(bytes) = read_bounded(&config) else { return false; };
    let Ok(text) = std::str::from_utf8(&bytes) else { return false; };
    let Ok(value) = toml::from_str::<toml::Value>(text) else { return false; };
    value_uses_keyring_store(&value)
}

fn header_safe(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| (0x20..0x7f).contains(&b))
}

fn file_auth(home: &Path) -> Option<Auth> {
    let config = home.join("config.toml");
    if config.exists() {
        let bytes = read_bounded(&config).ok()?;
        let value: toml::Value = toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
        if needs_cli_config(&value) { return None; }
    }
    let value: Value = serde_json::from_slice(&read_bounded(&home.join("auth.json")).ok()?).ok()?;
    if value.get("auth_mode").and_then(Value::as_str).is_some_and(|mode| mode != "chatgpt") { return None; }
    if value.get("OPENAI_API_KEY").and_then(Value::as_str).is_some_and(|key| !key.is_empty()) { return None; }
    let tokens = value.get("tokens")?;
    let access_token = tokens.get("access_token")?.as_str()?.to_string();
    let account_id = tokens.get("account_id")?.as_str()?.to_string();
    if !header_safe(&access_token) || !header_safe(&account_id) { return None; }
    let token = tokens.get("id_token")?.as_str()?.split('.').nth(1)?.trim_end_matches('=');
    let claims: Value = serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(token).ok()?).ok()?;
    let account_claims = claims.get("https://api.openai.com/auth");
    if account_claims.and_then(|v| v.get("chatgpt_account_is_fedramp")).and_then(Value::as_bool) == Some(true) { return None; }
    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            claims
                .pointer("/https:~1~1api.openai.com~1profile/email")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })?
        .to_ascii_lowercase();
    let plan = account_claims
        .and_then(|v| v.get("chatgpt_plan_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Some(Auth { access_token, account_id, email, plan })
}

pub async fn read_if_supported(home: &Path) -> Result<Option<UsageSnapshot>, CodexError> {
    let Some(auth) = file_auth(home) else { return Ok(None); };
    let client = shared_client()?;
    read_usage(&client, &auth, BACKEND).await
}

fn shared_client() -> Result<Client, reqwest::Error> {
    let build = || {
        Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("agents-usage/", env!("CARGO_PKG_VERSION")))
            .build()
    };
    #[cfg(test)]
    {
        build()
    }
    #[cfg(not(test))]
    {
        static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
        if let Some(client) = CLIENT.get() {
            return Ok(client.clone());
        }
        let client = build()?;
        Ok(CLIENT.get_or_init(|| client).clone())
    }
}

fn get(client: &Client, auth: &Auth, url: String) -> reqwest::RequestBuilder {
    client.get(url).bearer_auth(&auth.access_token).header("ChatGPT-Account-Id", &auth.account_id)
}

async fn bounded_json(mut response: reqwest::Response) -> Result<Value, CodexError> {
    if response.content_length().is_some_and(|length| length > MAX_BYTES as u64) {
        return Err(CodexError::Protocol("Codex quota response exceeds the size limit".into()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_BYTES.saturating_sub(body.len()) {
            return Err(CodexError::Protocol("Codex quota response exceeds the size limit".into()));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| CodexError::Protocol("Codex returned invalid quota JSON".into()))
}

async fn read_usage(client: &Client, auth: &Auth, backend: &str) -> Result<Option<UsageSnapshot>, CodexError> {
    let response = get(client, auth, format!("{backend}/wham/usage")).send().await?;
    // Let the CLI recover its own sign-in or handle endpoint/redirect changes.
    // Network/server errors and 429s do not start a heavyweight helper for the
    // same failing request.
    let status = response.status();
    if status.is_redirection()
        || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST)
    {
        return Ok(None);
    }
    let value = bounded_json(response.error_for_status()?).await?;
    if value.get("account_id").and_then(Value::as_str).is_some_and(|id| id != auth.account_id) {
        return Err(CodexError::Protocol("Codex quota response did not match the signed-in account".into()));
    }
    let Some(mut snapshot) = normalize_usage(auth, &value) else { return Ok(None); };
    if snapshot.reset_available_count > 0 {
        // The usage response already contains the count. Credit details are
        // optional and use the same short timeout/fallback as the App Server.
        let details = async {
            let response = get(client, auth, format!("{backend}/wham/rate-limit-reset-credits"))
                .timeout(Duration::from_secs(5)).send().await?.error_for_status()?;
            bounded_json(response).await
        }.await;
        if let Ok(details) = details {
            let (count, credits) = crate::codex::normalize_reset_credits(&credit_summary(&details));
            if details.get("available_count").and_then(Value::as_u64).is_some() && details.get("credits").is_some_and(Value::is_array) {
                snapshot.reset_available_count = count;
                snapshot.reset_credits = credits;
            }
        }
    }
    Ok(Some(snapshot))
}

fn credit_summary(value: &Value) -> Value {
    let credits = value.get("credits").and_then(Value::as_array).map(|credits| credits.iter().map(|credit| json!({
        "id": credit.get("id"), "title": credit.get("title"), "description": credit.get("description"),
        "status": credit.get("status"), "expiresAt": crate::providers::timestamp(credit.get("expires_at")),
    })).collect::<Vec<_>>());
    json!({"rateLimitResetCredits":{"availableCount":value.get("available_count"),"credits":credits}})
}

fn normalize_usage(auth: &Auth, value: &Value) -> Option<UsageSnapshot> {
    // Map to the existing native normalizer so quota selection, colors, credit
    // controls, and the stored/mobile snapshot keep their current behavior.
    let window = |name: &str| value.get("rate_limit").and_then(|limit| limit.get(name)).and_then(|window| {
        let used = window.get("used_percent")?.as_f64().filter(|v| v.is_finite())?;
        let duration_mins = window
            .get("limit_window_seconds")
            .and_then(Value::as_u64)
            .map(|s| s / 60)
            .filter(|&m| m > 0);
        Some(json!({"usedPercent":used,"windowDurationMins":duration_mins,
            "resetsAt":crate::providers::timestamp(window.get("reset_at")).or_else(|| window.get("reset_after_seconds").and_then(Value::as_i64).map(|s| chrono::Utc::now().timestamp().saturating_add(s.max(0))))}))
    });
    let mut limits = credit_summary(value.get("rate_limit_reset_credits").unwrap_or(&Value::Null));
    limits["rateLimits"] = json!({"primary":window("primary_window"),"secondary":window("secondary_window")});
    let response_plan = value
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let account = json!({"account":{"email":auth.email,"planType":response_plan.or(auth.plan.as_deref())}});
    let mut snapshot = crate::codex::normalize_snapshot(account, limits).ok()?;
    // Retain code-review and additional rate-limit pools when present, matching CLIProxyAPI.
    let extra = crate::cliproxyapi::normalize_codex_extra_pools(value, chrono::Utc::now().timestamp());
    snapshot.windows.extend(extra);
    Some(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn auth() -> Auth {
        Auth { access_token: "fixture-access-token".into(), account_id: "fixture-account".into(),
            email: "fixture@example.com".into(), plan: Some("plus".into()) }
    }

    fn usage() -> Value {
        json!({"account_id":"fixture-account","plan_type":"pro","rate_limit":{
            "primary_window":{"used_percent":25,"limit_window_seconds":18000,"reset_at":1900000000},
            "secondary_window":{"used_percent":75,"limit_window_seconds":604800,"reset_at":1900500000}},
            "rate_limit_reset_credits":{"available_count":2}})
    }

    async fn server(responses: Vec<(u16, String)>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await.unwrap().unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let byte = tokio::time::timeout(Duration::from_secs(3), stream.read_u8()).await.unwrap().unwrap();
                    request.push(byte);
                    assert!(request.len() < 16_384);
                }
                requests.push(String::from_utf8(request).unwrap());
                let response = format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                if stream.write_all(response.as_bytes()).await.is_err() { break; }
            }
            requests
        });
        (format!("http://{address}"), task)
    }

    #[tokio::test]
    async fn direct_reads_preserve_native_quotas_identity_and_credit_details() {
        let details = json!({"available_count":2,"credits":[{"id":"credit-fixture","status":"available","title":"Reset credit","expires_at":"2030-01-01T00:00:00Z"}]});
        let (url, task) = server(vec![(200, usage().to_string()), (200, details.to_string())]).await;
        let snapshot = read_usage(&Client::new(), &auth(), &url).await.unwrap().unwrap();
        assert_eq!(snapshot.email.as_deref(), Some("fixture@example.com"));
        assert_eq!(snapshot.plan_type.as_deref(), Some("pro"));
        assert_eq!(snapshot.windows.len(), 2);
        assert_eq!(snapshot.windows[0].used_percent, 25.0);
        assert_eq!(snapshot.windows[0].duration_mins, Some(300));
        assert_eq!(snapshot.windows[1].duration_mins, Some(10_080));
        assert_eq!(snapshot.windows[1].resets_at, Some(1_900_500_000));
        assert_eq!(snapshot.reset_available_count, 2);
        assert_eq!(snapshot.reset_credits[0].id.as_deref(), Some("credit-fixture"));
        assert_eq!(snapshot.reset_credits[0].expires_at, Some(1_893_456_000));
        let requests = task.await.unwrap();
        assert!(requests[0].starts_with("GET /wham/usage "));
        assert!(requests[1].starts_with("GET /wham/rate-limit-reset-credits "));
        assert!(requests.iter().all(|request| request.to_ascii_lowercase().contains("chatgpt-account-id: fixture-account")));
        assert!(requests.iter().all(|request| request.contains("Bearer fixture-access-token")));
        assert!(!serde_json::to_string(&snapshot).unwrap().contains("fixture-access-token"));
    }

    #[tokio::test]
    async fn unavailable_optional_credit_details_keep_the_usage_count() {
        let (url, task) = server(vec![(200, usage().to_string()), (503, "{}".into())]).await;
        let snapshot = read_usage(&Client::new(), &auth(), &url).await.unwrap().unwrap();
        assert_eq!(snapshot.reset_available_count, 2);
        assert!(snapshot.reset_credits.is_empty());
        task.await.unwrap();
    }

    #[tokio::test]
    async fn only_authentication_or_unsupported_payloads_request_cli_fallback() {
        for status in [401, 403, 429, 503] {
            let (url, task) = server(vec![(status, "{}".into())]).await;
            let result = read_usage(&Client::new(), &auth(), &url).await;
            if matches!(status, 401 | 403) { assert!(result.unwrap().is_none()); }
            else {
                let error = result.unwrap_err();
                assert!(matches!(error, CodexError::Http(_)));
                assert_eq!(error.is_transient_read(), status == 503);
            }
            assert_eq!(task.await.unwrap().len(), 1);
        }
        let (url, task) = server(vec![(200, "{}".into())]).await;
        assert!(read_usage(&Client::new(), &auth(), &url).await.unwrap().is_none());
        task.await.unwrap();
    }

    #[tokio::test]
    async fn mismatched_or_oversized_responses_cannot_replace_account_usage() {
        let mut mismatch = usage();
        mismatch["account_id"] = json!("other-workspace");
        for body in [mismatch.to_string(), " ".repeat(MAX_BYTES + 1)] {
            let (url, task) = server(vec![(200, body)]).await;
            assert!(matches!(read_usage(&Client::new(), &auth(), &url).await, Err(CodexError::Protocol(_))));
            // The oversized response can be rejected before its body is read.
            let _ = task.await;
        }
    }

    #[test]
    fn keyring_custom_routing_and_api_key_auth_stay_with_the_cli() {
        let home = std::env::temp_dir().join(format!("agents-usage-http-auth-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"email":"Fixture@Example.com","https://api.openai.com/auth":{"chatgpt_plan_type":"plus"}}"#);
        let auth = json!({"auth_mode":"chatgpt","tokens":{"access_token":"fixture","account_id":"account-fixture","id_token":format!("e30.{claims}.sig")}});
        fs::write(home.join("auth.json"), auth.to_string()).unwrap();
        assert_eq!(file_auth(&home).unwrap().email, "fixture@example.com");
        for config in ["cli_auth_credentials_store = 'keyring'", "cli_auth_credentials_store = 'auto'", "chatgpt_base_url = 'https://custom.example'", "[profiles.work]\nchatgpt_base_url = 'https://custom.example'"] {
            fs::write(home.join("config.toml"), config).unwrap();
            assert!(file_auth(&home).is_none());
        }
        fs::remove_file(home.join("config.toml")).unwrap();
        for auth in [json!({"auth_mode":"apikey","OPENAI_API_KEY":"fixture"}), json!({"auth_mode":"chatgpt"})] {
            fs::write(home.join("auth.json"), auth.to_string()).unwrap();
            assert!(file_auth(&home).is_none());
        }
        fs::remove_dir_all(home).unwrap();
    }
}
