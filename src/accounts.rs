//! Reconcile local sign-ins before selecting accounts for network refreshes.
//! Preferences belong to a provider/home pair, never to an email address.
use crate::config::{AccountPreference, AppConfig};
use crate::domain::{CachedUsage, UsageSnapshot};
use crate::{account_id, antigravity, codex, normalized_account_email, providers};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

pub fn identity_snapshot(email: String) -> UsageSnapshot {
    UsageSnapshot {
        quota_identity: None,
        email: Some(email), plan_type: None, bucket_name: None, windows: Vec::new(),
        reset_available_count: 0, reset_credits: Vec::new(), fetched_at: None,
    }
}

pub fn reconcile(
    config: &mut AppConfig,
    cache: Vec<CachedUsage>,
    homes: Vec<PathBuf>,
    antigravity_homes: Vec<PathBuf>,
) -> Vec<CachedUsage> {
    // Deduplicate existing config entries that canonicalize to the same provider/home
    // so a symlinked or hand-edited entry cannot self-duplicate.
    let mut seen_config_ids = HashSet::new();
    config.accounts.retain(|pref| seen_config_ids.insert(account_id(&pref.provider_id, &pref.home)));

    let mut newly_added_ids = HashSet::new();
    // Read every home, including disabled ones, exactly once per pass. auth_time
    // measures a login; file mtime/iat alone could favor a routine token refresh.
    let mut identities = HashMap::<String, Option<(String, Option<String>, i64)>>::new();
    let mut paths = homes;
    paths.extend(config.accounts.iter().filter(|p| p.provider_id == providers::OPENAI).map(|p| p.home.clone()));
    for home in paths {
        let id = account_id(providers::OPENAI, &home);
        if identities.contains_key(&id) { continue; }
        let identity = codex::local_auth_identity_full(&home).ok().flatten();
        if let Some((email, _, _)) = &identity {
            if !config.accounts.iter().any(|p| account_id(&p.provider_id, &p.home) == id) {
                config.accounts.push(AccountPreference {
                    home: home.clone(), identity_email: Some(email.clone()),
                    ..AccountPreference::default()
                });
                newly_added_ids.insert(id.clone());
            }
        }
        identities.insert(id, identity);
    }

    let mut cached = cache.into_iter().map(|c| (account_id(&c.provider_id, &c.home), c.snapshot)).collect::<HashMap<_, _>>();

    let mut ag_paths = antigravity_homes;
    ag_paths.extend(
        config
            .accounts
            .iter()
            .filter(|p| p.provider_id == antigravity::ID && !antigravity::is_manual_home(&p.home))
            .map(|p| p.home.clone()),
    );
    let mut ag_emails = HashSet::new();
    for home in ag_paths {
        if antigravity::is_manual_home(&home) { continue; }
        let id = account_id(antigravity::ID, &home);
        if identities.contains_key(&id) { continue; }
        let identity = antigravity::local_identity(&home).map(|(email, time)| (email, None, time));
        if let Some((email, _, _)) = &identity {
            ag_emails.insert(email.clone());
            if !config.accounts.iter().any(|p| account_id(&p.provider_id, &p.home) == id) {
                if let Some(manual) = config.accounts.iter_mut().find(|p| {
                    p.provider_id == antigravity::ID
                        && antigravity::is_manual_home(&p.home)
                        && normalized_account_email(p.identity_email.as_deref()).as_ref() == Some(email)
                }) {
                    let old_id = account_id(antigravity::ID, &manual.home);
                    manual.home = home.clone();
                    manual.identity_email = Some(email.clone());
                    if let Some(snapshot) = cached.remove(&old_id).or_else(|| {
                        config.antigravity_report.as_ref().and_then(|report| {
                            let snap = report.snapshot();
                            (normalized_account_email(snap.email.as_deref()).as_ref() == Some(email))
                                .then_some(snap)
                        })
                    }) {
                        cached.insert(id.clone(), snapshot);
                    }
                } else {
                    config.accounts.push(AccountPreference {
                        provider_id: antigravity::ID.into(),
                        home: home.clone(),
                        identity_email: Some(email.clone()),
                        ..AccountPreference::default()
                    });
                    newly_added_ids.insert(id.clone());
                }
            }
        }
        identities.insert(id, identity);
    }

    if !ag_emails.is_empty() {
        config.accounts.retain(|pref| {
            !(pref.provider_id == antigravity::ID
                && antigravity::is_manual_home(&pref.home)
                && normalized_account_email(pref.identity_email.as_deref())
                    .is_none_or(|email| ag_emails.contains(&email)))
        });
        if config
            .antigravity_report
            .as_ref()
            .is_some_and(|report| antigravity::report_covered_by_t3(config, report))
        {
            config.antigravity_report = None;
        }
    }

    let mut groups = HashMap::<(String, String), Vec<(usize, i64)>>::new();
    let mut result = Vec::new();
    for (index, pref) in config.accounts.iter_mut().enumerate() {
        let id = account_id(&pref.provider_id, &pref.home);
        let local = identities.get(&id).and_then(Option::as_ref);
        let mut snapshot = cached.get(&id).cloned();
        if pref.provider_id == antigravity::ID && antigravity::is_manual_home(&pref.home) {
            snapshot = config
                .antigravity_report
                .as_ref()
                .map(antigravity::SavedQuota::snapshot);
        } else if let Some((email, quota_identity, login_time)) = local {
            let previous = pref.identity_email.as_deref();
            if normalized_account_email(previous).as_ref() != Some(email) {
                // Update an old auto-generated email label, but preserve custom names.
                if let (Some(current_name), Some(prev_prefix)) = (
                    pref.display_name.as_deref(),
                    previous.and_then(|e| e.split('@').next()),
                ) && current_name.eq_ignore_ascii_case(prev_prefix)
                {
                    pref.display_name = None;
                }
            }
            pref.identity_email = Some(email.clone());
            let email_changed = normalized_account_email(snapshot.as_ref().and_then(|s| s.email.as_deref())).as_ref() != Some(email);
            let workspace_changed = quota_identity.is_some()
                && snapshot
                    .as_ref()
                    .and_then(|s| s.quota_identity.as_ref())
                    .is_some_and(|existing| Some(existing) != quota_identity.as_ref());
            if email_changed || workspace_changed {
                // Never show the previous identity's or workspace's quota or redeemable credits.
                let mut clean = identity_snapshot(email.clone());
                clean.quota_identity = quota_identity.clone();
                snapshot = Some(clean);
            } else if let Some(snap) = snapshot.as_mut()
                && snap.quota_identity.is_none()
                && quota_identity.is_some()
            {
                snap.quota_identity = quota_identity.clone();
            }
            // Group by workspace quota_identity when available so separate Codex
            // workspaces (personal vs Team/Enterprise) sharing an email are never
            // force-disabled as duplicates.
            let dedupe_key = quota_identity.clone().unwrap_or_else(|| email.clone());
            groups.entry((pref.provider_id.clone(), dedupe_key)).or_default().push((index, *login_time));
        } else {
            // If a previously-deduplicated home lost its local auth, clear stale duplicate_of.
            if pref.duplicate_of.is_some() && identities.contains_key(&id) {
                pref.duplicate_of = None;
            }
            if pref.identity_email.is_none() {
                pref.identity_email = normalized_account_email(snapshot.as_ref().and_then(|s| s.email.as_deref()));
            }
        }
        if let Some(snapshot) = snapshot {
            result.push(CachedUsage { provider_id: pref.provider_id.clone(), home: pref.home.clone(), snapshot });
        }
    }

    for ((provider_id, _), group) in groups {
        // On timestamp ties retain the current selection; sorting/reordering
        // settings must not change the active home.
        let winner = group.iter().max_by_key(|(i, time)| (
            *time, config.accounts[*i].duplicate_of.is_none(), config.accounts[*i].enabled,
            std::cmp::Reverse(account_id(&provider_id, &config.accounts[*i].home)),
        )).unwrap().0;
        let was_auto_disabled = config.accounts[winner].duplicate_of.is_some();
        // Only transfer enabled state from *previously existing* duplicates, not
        // newly discovered older copies, so discovering an older copy never undoes
        // a user's explicit disable of the active home.
        let transfer_enabled = group.iter().any(|(i, _)| {
            *i != winner
                && config.accounts[*i].enabled
                && !newly_added_ids.contains(&account_id(&provider_id, &config.accounts[*i].home))
        });
        if was_auto_disabled || transfer_enabled { config.accounts[winner].enabled = true; }
        config.accounts[winner].duplicate_of = None;
        let home = config.accounts[winner].home.clone();
        for &(index, _) in &group {
            if index == winner { continue; }
            let pref = &mut config.accounts[index];
            if pref.enabled || pref.duplicate_of.is_some() {
                pref.enabled = false;
                pref.duplicate_of = Some(home.clone());
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::fs;

    fn write_codex_auth(home: &std::path::Path, email: &str, account_id: &str, iat: i64) {
        fs::create_dir_all(home).unwrap();
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "email": email,
                "iat": iat,
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": account_id
                }
            })
            .to_string(),
        );
        let jwt = format!("{header}.{payload}.sig");
        fs::write(
            home.join("auth.json"),
            serde_json::json!({
                "tokens": {
                    "id_token": jwt,
                    "access_token": "tok",
                    "account_id": account_id
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn reconcile_keeps_distinct_codex_workspaces_for_same_email_enabled() {
        let root = std::env::temp_dir().join(format!("agents-usage-acct-ws-{}", uuid::Uuid::new_v4()));
        let personal = root.join("personal");
        let team = root.join("team");
        write_codex_auth(&personal, "dev@example.com", "acct-personal", 1_700_000_100);
        write_codex_auth(&team, "dev@example.com", "acct-team", 1_700_000_200);

        let mut config = AppConfig::default();
        reconcile(&mut config, Vec::new(), vec![personal.clone(), team.clone()], Vec::new());

        assert_eq!(config.accounts.len(), 2);
        assert!(config.accounts.iter().all(|a| a.enabled && a.duplicate_of.is_none()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reconcile_newly_discovered_older_duplicate_does_not_reenable_disabled_winner() {
        let root = std::env::temp_dir().join(format!("agents-usage-acct-dup-{}", uuid::Uuid::new_v4()));
        let newer = root.join("newer");
        let older = root.join("older");
        write_codex_auth(&newer, "dev@example.com", "acct-same", 1_700_000_200);
        write_codex_auth(&older, "dev@example.com", "acct-same", 1_700_000_100);

        let mut config = AppConfig {
            accounts: vec![AccountPreference {
                home: newer.clone(),
                enabled: false,
                identity_email: Some("dev@example.com".into()),
                ..AccountPreference::default()
            }],
            ..AppConfig::default()
        };
        reconcile(&mut config, Vec::new(), vec![newer.clone(), older.clone()], Vec::new());

        let newer_pref = config.accounts.iter().find(|a| a.home == newer).unwrap();
        let older_pref = config.accounts.iter().find(|a| a.home == older).unwrap();
        assert!(!newer_pref.enabled, "explicitly disabled winner must remain disabled");
        assert!(!older_pref.enabled);
        assert_eq!(older_pref.duplicate_of.as_ref(), Some(&newer));
        fs::remove_dir_all(root).unwrap();
    }
}
