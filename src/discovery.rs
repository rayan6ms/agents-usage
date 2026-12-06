use crate::config::AppConfig;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub fn candidate_codex_homes(config: &AppConfig) -> Vec<PathBuf> {
    let mut raw = Vec::new();

    if let Some(value) = std::env::var_os("CODEX_HOME") {
        raw.push(PathBuf::from(value));
    }
    if let Some(value) = std::env::var_os("AGENTS_USAGE_CODEX_HOMES") {
        raw.extend(std::env::split_paths(&value));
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
    path.is_dir() && path.join("auth.json").is_file()
}

pub fn user_home() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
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
            fs::write(home.join("auth.json"), b"{}").unwrap();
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
        fs::write(arbitrary.join("auth.json"), b"{}").unwrap();

        assert!(is_marked_codex_home(&arbitrary));
        assert!(!is_marked_codex_home(&misleading));
        assert_eq!(
            dedupe_existing_dirs(vec![misleading, arbitrary.clone()]),
            vec![arbitrary]
        );

        fs::remove_dir_all(root).unwrap();
    }
}
