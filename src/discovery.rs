use crate::config::AppConfig;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_MARKER_BYTES: u64 = 1_048_576;

pub fn candidate_codex_homes(config: &AppConfig) -> Vec<PathBuf> {
    let mut raw = Vec::new();

    if let Some(value) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        raw.push(PathBuf::from(value));
    }
    if let Some(value) = std::env::var_os("AGENTS_USAGE_CODEX_HOMES").filter(|v| !v.is_empty()) {
        raw.extend(std::env::split_paths(&value).filter(|p| !p.as_os_str().is_empty()));
    }

    // Other providers also use auth.json. Their saved paths are not evidence
    // of a Codex sign-in and must not trigger App Server discovery probes.
    raw.extend(
        config
            .accounts
            .iter()
            .filter(|account| account.provider_id == crate::providers::OPENAI)
            .map(|account| account.home.clone()),
    );
    raw.extend(config.additional_codex_homes.iter().cloned());

    if let Some(home) = user_home() {
        // Deliberately shallow: inspect direct children only and select them by
        // a Codex-owned marker rather than by the user's directory naming scheme.
        let mut marked = Vec::new();
        if let Ok(entries) = fs::read_dir(&home) {
            for entry in entries.flatten() {
                let path = entry.path();
                if is_marked_codex_home(&path) {
                    marked.push(path);
                }
            }
        }
        marked.sort();
        raw.extend(marked);
    }

    dedupe_existing_dirs(raw)
}

pub fn is_marked_codex_home(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    if has_codex_auth_file(&path.join("auth.json")) {
        return true;
    }
    crate::codex_http::uses_keyring_store(path)
}

fn has_codex_auth_file(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut data = Vec::new();
    if file.take(MAX_MARKER_BYTES + 1).read_to_end(&mut data).is_err()
        || data.len() as u64 > MAX_MARKER_BYTES
    {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&data) else {
        return false;
    };
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.get("tokens").is_some_and(serde_json::Value::is_object)
        || obj.get("auth_mode").is_some_and(serde_json::Value::is_string)
        || obj
            .get("OPENAI_API_KEY")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|key| !key.is_empty())
}

pub fn user_home() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

fn dedupe_existing_dirs(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in paths {
        if !is_marked_codex_home(&path) {
            continue;
        }
        let canonical = canonicalish(&path);
        if seen.insert(canonical.clone()) {
            out.push(path);
        }
    }
    out
}

fn canonicalish(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::{candidate_codex_homes, dedupe_existing_dirs, is_marked_codex_home};
    use crate::config::{AccountPreference, AppConfig};
    use std::fs;

    #[test]
    fn other_providers_saved_auth_paths_do_not_start_codex_probes() {
        let root = std::env::temp_dir().join(format!(
            "agents-usage-provider-discovery-{}",
            uuid::Uuid::new_v4()
        ));
        let native = root.join("codex");
        let other = root.join("opencode");
        for home in [&native, &other] {
            fs::create_dir_all(home).unwrap();
            fs::write(home.join("auth.json"), br#"{"auth_mode":"chatgpt","tokens":{}}"#).unwrap();
        }
        let config = AppConfig {
            accounts: vec![
                AccountPreference {
                    home: native.clone(),
                    ..AccountPreference::default()
                },
                AccountPreference {
                    provider_id: crate::providers::OPENCODE.into(),
                    home: other.clone(),
                    ..AccountPreference::default()
                },
            ],
            ..AppConfig::default()
        };
        let candidates = candidate_codex_homes(&config);
        assert!(candidates.contains(&native));
        assert!(!candidates.contains(&other));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_discovery_uses_a_codex_marker_not_a_directory_name() {
        let root = std::env::temp_dir().join(format!("agents-usage-discovery-{}", uuid::Uuid::new_v4()));
        let arbitrary = root.join("work-account-any-name");
        let misleading = root.join(".codex_p42");
        fs::create_dir_all(&arbitrary).unwrap();
        fs::create_dir_all(&misleading).unwrap();
        fs::write(arbitrary.join("auth.json"), br#"{"auth_mode":"chatgpt","tokens":{}}"#).unwrap();

        assert!(is_marked_codex_home(&arbitrary));
        assert!(!is_marked_codex_home(&misleading));
        // Non-Codex auth.json files (e.g. Grok CLI ~/.grok/auth.json) must not match.
        let grok = root.join(".grok");
        fs::create_dir_all(&grok).unwrap();
        fs::write(grok.join("auth.json"), br#"{"credentials":[]}"#).unwrap();
        assert!(!is_marked_codex_home(&grok));
        // Keyring-backed Codex home without auth.json must still be discovered.
        let keyring_home = root.join(".codex-keyring");
        fs::create_dir_all(&keyring_home).unwrap();
        fs::write(keyring_home.join("config.toml"), b"cli_auth_credentials_store = 'keyring'\n").unwrap();
        assert!(is_marked_codex_home(&keyring_home));
        assert_eq!(
            dedupe_existing_dirs(vec![misleading, grok, arbitrary.clone()]),
            vec![arbitrary]
        );

        fs::remove_dir_all(root).unwrap();
    }
}
