use crate::config::{self, AppConfig};
use crate::discovery;
use crate::domain::{RateWindow, UsageSnapshot};
use crate::providers::{ProviderCandidate, ProviderError, ProviderReading};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

pub const ID: &str = "antigravity";
pub const IMPORT_COMMAND: &str =
    "agy usage --json | agents-usage --import-antigravity-usage";
const REPORT_FILE: &str = "antigravity-usage.json";
const PROFILE_DIR: &str = "antigravity-acp";
const TOKEN_FILE: &str = "antigravity-oauth-token";
const SETTINGS_FILE: &str = "settings.json";
const MAX_REPORT_BYTES: u64 = 1024 * 1024;
const MAX_PROFILE_FILE_BYTES: u64 = 64 * 1024;
const CLI_REFRESH_TIMEOUT: Duration = Duration::from_secs(15);
const CLI_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
const ACP_TIER_TIMEOUT: Duration = Duration::from_secs(6);
const T3_CACHE_FRESH_SECS: i64 = 15;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct SavedQuota {
    windows: Vec<QuotaWindow>,
    email: Option<String>,
    plan: Option<String>,
    saved_at: i64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
struct QuotaWindow {
    id: String,
    remaining: f32,
    reset_at: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
enum CliRefreshError {
    NotFound,
    AuthRequired,
    UpdateRequired,
    Failed(String),
}

fn window_kind(id: &str) -> Option<(&'static str, u64, u8)> {
    match id {
        "gemini-5h" => Some(("5-hour", 300, 0)),
        "3p-5h" => Some(("Claude/GPT 5-hour", 300, 1)),
        "3p-weekly" => Some(("Claude/GPT weekly", 10_080, 2)),
        "gemini-argon-wtu-weekly" => Some(("Argon weekly", 10_080, 3)),
        "gemini-carbon-wtu-weekly" => Some(("Carbon weekly", 10_080, 4)),
        "gemini-weekly" => Some(("Weekly", 10_080, 5)),
        _ => None,
    }
}

pub fn is_third_party_window(window: &RateWindow) -> bool {
    window.label.as_deref().is_some_and(|label| {
        label.starts_with("Claude/GPT") || label.starts_with("Claude & GPT")
    })
}

fn text(value: Option<&Value>, limit: usize) -> Option<String> {
    let value = value?.as_str()?.trim();
    (!value.is_empty() && value.chars().count() <= limit && !value.chars().any(char::is_control))
        .then(|| value.to_owned())
}

impl SavedQuota {
    fn parse(bytes: &[u8], now: i64) -> Result<(Self, bool), &'static str> {
        let report: Value =
            serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
                .map_err(|_| "Expected quota JSON from agy usage --json.")?;
        let status_line = report.get("product").and_then(Value::as_str) == Some(ID)
            && report.get("quota").is_some_and(Value::is_object);
        let mut raw_buckets: Vec<(&str, &Value)> = Vec::new();
        let data = if status_line {
            if let Some(buckets) = report.get("quota").and_then(Value::as_object) {
                for (id, bucket) in buckets {
                    raw_buckets.push((id.as_str(), bucket));
                }
            }
            &report
        } else {
            if report.get("status").and_then(Value::as_str) != Some("SUCCESS")
                || !matches!(
                    report.pointer("/command/name").and_then(Value::as_str),
                    Some("usage" | "quota")
                )
            {
                return Err(
                    "Antigravity did not return a successful quota report. Run agy and check your sign-in.",
                );
            }
            for group in report
                .pointer("/command/data/groups")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                for bucket in group
                    .get("buckets")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(id) = bucket.get("id").and_then(Value::as_str) {
                        raw_buckets.push((id, bucket));
                    }
                }
            }
            report
                .pointer("/command/data")
                .ok_or("Antigravity did not include quota details.")?
        };
        let weekly_active = |weekly_id: &str| {
            raw_buckets.iter().any(|(id, bucket)| {
                *id == weekly_id && bucket.get("disabled").and_then(Value::as_bool) != Some(true)
            })
        };
        let gemini_weekly_active = weekly_active("gemini-weekly");
        let third_party_weekly_active = weekly_active("3p-weekly");

        let mut windows = Vec::new();
        for (id, bucket) in raw_buckets {
            let Some((_, duration, order)) = window_kind(id) else {
                continue;
            };
            // Antigravity marks 5-hour buckets `disabled: true` when the paired
            // weekly limit hits 0%. Keep the 5-hour window visible as long as
            // its model family's weekly bucket is active; still skip truly
            // disabled buckets (such as unavailable 3p tiers).
            if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
                let keep_disabled_short = match id {
                    "gemini-5h" => gemini_weekly_active,
                    "3p-5h" => third_party_weekly_active,
                    _ => false,
                };
                if !keep_disabled_short {
                    continue;
                }
            }
            let Some(remaining) = bucket
                .get("remaining_fraction")
                .and_then(Value::as_f64)
                .filter(|value| (0.0..=1.0).contains(value))
            else {
                continue;
            };
            if windows
                .iter()
                .any(|(_, window): &(u8, QuotaWindow)| window.id == id)
            {
                continue;
            }
            let reset_at = bucket
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|time| time.timestamp())
                .or_else(|| {
                    let seconds = bucket
                        .get("reset_in_seconds")
                        .and_then(|v| {
                            v.as_i64().or_else(|| {
                                v.as_f64()
                                    .filter(|n| n.is_finite() && *n >= 0.0)
                                    .map(|n| n.min(i64::MAX as f64) as i64)
                            })
                        })?;
                    (seconds >= 0).then_some(())?;
                    now.checked_add(seconds)
                })
                // Reject sentinel Unix epoch timestamps while preserving valid
                // rolling reset timers (including unused 5-hour windows).
                .filter(|time| *time > 0)
                // Match Codex's rolling 5-hour display when a full (100%)
                // 5-hour bucket omits reset_time (e.g. when weekly is 0% or
                // the 5-hour window has not started yet).
                .or_else(|| {
                    (matches!(id, "gemini-5h" | "3p-5h") && remaining == 1.0)
                        .then(|| now.saturating_add(duration as i64 * 60))
                });
            windows.push((
                order,
                QuotaWindow {
                    id: id.into(),
                    remaining: remaining as f32,
                    reset_at,
                },
            ));
        }
        if windows.is_empty() {
            return Err("Antigravity did not include any supported quota windows.");
        }
        windows.sort_by_key(|(order, _)| *order);
        Ok((
            Self {
                windows: windows.into_iter().map(|(_, window)| window).collect(),
                email: text(data.get("email"), 254),
                plan: text(data.get("plan_tier"), 40),
                saved_at: now,
            },
            status_line,
        ))
    }

    /// Parse T3 Code's non-secret provider status cache (`~/.t3/caches/*.json`)
    /// when it holds a live `usageLimits` snapshot for the Antigravity driver.
    #[cfg(test)]
    fn parse_t3_cache(bytes: &[u8]) -> Option<Self> {
        let root: Value =
            serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).ok()?;
        Self::parse_t3_cache_value(&root)
    }

    fn parse_t3_cache_value(root: &Value) -> Option<Self> {
        if root.get("driver").and_then(Value::as_str) != Some(ID) {
            return None;
        }
        let limits = root.get("usageLimits")?.as_object()?;
        if limits.get("unavailable").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let checked_at = limits
            .get("checkedAt")
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|time| time.timestamp())?;
        let raw_windows = limits.get("windows").and_then(Value::as_array)?;
        let mut windows = Vec::new();
        for item in raw_windows {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some((_, duration, order)) = window_kind(id) else {
                continue;
            };
            let Some(used_percent) = item
                .get("usedPercent")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
            else {
                continue;
            };
            if windows
                .iter()
                .any(|(_, window): &(u8, QuotaWindow)| window.id == id)
            {
                continue;
            }
            let remaining = (1.0 - used_percent / 100.0).clamp(0.0, 1.0);
            let reset_at = item
                .get("resetsAt")
                .and_then(Value::as_str)
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|time| time.timestamp())
                .filter(|time| *time > 0)
                .or_else(|| {
                    (matches!(id, "gemini-5h" | "3p-5h") && remaining == 1.0)
                        .then(|| checked_at.saturating_add(duration as i64 * 60))
                });
            windows.push((
                order,
                QuotaWindow {
                    id: id.into(),
                    remaining: remaining as f32,
                    reset_at,
                },
            ));
        }
        if windows.is_empty() {
            return None;
        }
        windows.sort_by_key(|(order, _)| *order);
        Some(Self {
            windows: windows.into_iter().map(|(_, window)| window).collect(),
            email: None,
            plan: None,
            saved_at: checked_at,
        })
    }

    fn with_fallback_metadata(mut self, fallback: Option<&Self>) -> Self {
        if let Some(other) = fallback {
            if self.email.is_none() {
                self.email.clone_from(&other.email);
            }
            if self.plan.is_none() {
                self.plan.clone_from(&other.plan);
            }
        }
        self
    }

    fn pick_fresher(primary: Option<Self>, secondary: Option<Self>) -> Option<Self> {
        match (primary, secondary) {
            (Some(first), Some(second)) => {
                if second.saved_at > first.saved_at {
                    Some(second.with_fallback_metadata(Some(&first)))
                } else {
                    Some(first.with_fallback_metadata(Some(&second)))
                }
            }
            (Some(first), None) => Some(first),
            (None, Some(second)) => Some(second),
            (None, None) => None,
        }
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        UsageSnapshot {
            quota_identity: None,
            email: self.email.clone(),
            plan_type: self.plan.clone(),
            bucket_name: Some("Antigravity".into()),
            windows: self
                .windows
                .iter()
                .filter_map(|window| {
                    let (label, duration_mins, _) = window_kind(&window.id)?;
                    Some(RateWindow {
                        pool_id: None,
                        label: Some(label.into()),
                        used_percent: (1.0 - window.remaining.clamp(0.0, 1.0)) * 100.0,
                        duration_mins: Some(duration_mins),
                        resets_at: window.reset_at,
                    })
                })
                .collect(),
            reset_available_count: 0,
            reset_credits: Vec::new(),
            fetched_at: Some(self.saved_at),
        }
    }

    pub fn set_email(&mut self, email: String) {
        self.email = Some(email);
    }

    pub fn saved_label(&self) -> String {
        chrono::DateTime::from_timestamp(self.saved_at, 0)
            .map(|time| {
                format!(
                    "Updated {}",
                    time.with_timezone(&chrono::Local).format("%b %e at %H:%M")
                )
            })
            .unwrap_or_else(|| "Updated quota report".into())
    }
}

pub fn manual_home() -> PathBuf {
    config::config_path().with_file_name("manual-antigravity")
}

pub fn is_manual_home(home: &Path) -> bool {
    let manual = manual_home();
    let a = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let b = manual.canonicalize().unwrap_or(manual);
    a == b
}

#[derive(Deserialize)]
struct ProfileTokenMetadata {
    auth_method: String,
    id_token_email: String,
}

fn read_profile_file(path: &Path) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_PROFILE_FILE_BYTES).then_some(bytes)
}

fn profile_metadata(profile: &Path) -> Option<ProfileTokenMetadata> {
    let dir = profile.join(PROFILE_DIR);
    let settings: Value = serde_json::from_slice(&read_profile_file(&dir.join(SETTINGS_FILE))?).ok()?;
    if settings.pointer("/auth/type")?.as_str()? != "oauth-personal" {
        return None;
    }
    let metadata: ProfileTokenMetadata =
        serde_json::from_slice(&read_profile_file(&dir.join(TOKEN_FILE))?).ok()?;
    let email = metadata.id_token_email.trim();
    if metadata.auth_method != "consumer"
        || email.is_empty()
        || email.chars().count() > 254
        || email.chars().any(char::is_control)
    {
        return None;
    }
    Some(ProfileTokenMetadata {
        auth_method: metadata.auth_method,
        id_token_email: email.to_owned(),
    })
}

pub fn local_email(profile: &Path) -> Option<String> {
    profile_metadata(profile).map(|meta| meta.id_token_email)
}

pub fn local_identity(profile: &Path) -> Option<(String, i64)> {
    let email = local_email(profile)?.to_ascii_lowercase();
    let mtime = fs::metadata(profile.join(PROFILE_DIR).join(TOKEN_FILE))
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    Some((email, mtime))
}

pub fn is_t3_profile(profile: &Path) -> bool {
    local_email(profile).is_some()
}

fn t3_root(home: &Path) -> PathBuf {
    std::env::var_os("T3CODE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".t3"))
}

pub fn t3_candidates(home: &Path) -> Vec<ProviderCandidate> {
    let Ok(profiles) = fs::read_dir(t3_root(home).join("userdata/providers/antigravity")) else {
        return Vec::new();
    };
    let mut homes: Vec<_> = profiles
        .flatten()
        .map(|entry| entry.path())
        .filter(|profile| is_t3_profile(profile))
        .collect();
    homes.sort();
    homes
        .into_iter()
        .map(|home| ProviderCandidate {
            provider_id: ID.into(),
            home,
        })
        .collect()
}

pub fn t3_profile_homes() -> Vec<PathBuf> {
    discovery::user_home()
        .map(|home| t3_candidates(&home).into_iter().map(|c| c.home).collect())
        .unwrap_or_default()
}

pub fn has_t3_profiles() -> bool {
    !t3_profile_homes().is_empty()
}

fn managed_executable(profile: &Path) -> Option<PathBuf> {
    // Profile layout: <t3 root>/userdata/providers/antigravity/<profile>.
    let root = profile.ancestors().nth(4)?;
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    let runtime = root
        .join("tools")
        .join(PROFILE_DIR)
        .join(format!("{os}-{arch}"));
    let executable_name = if cfg!(windows) {
        "agy.exe"
    } else {
        "antigravity"
    };
    if let Some(active) = read_profile_file(&runtime.join("active.json"))
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        && let Some(release) = active.get("releaseId").and_then(Value::as_str)
        && release.len() == 64
        && release.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        let executable = runtime.join("versions").join(release).join(executable_name);
        if is_executable_file(&executable) {
            return Some(executable);
        }
    }
    None
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn copy_secret_file_private(source: &Path, destination: &Path) -> io::Result<()> {
    use std::io::Write as _;
    let data = fs::read(source)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let result = (|| -> io::Result<()> {
        let mut file = options.open(destination)?;
        file.write_all(&data)?;
        file.sync_all()
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(destination);
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(error) = fs::set_permissions(destination, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(destination);
            return Err(error);
        }
    }
    Ok(())
}

/// Remove any copied Antigravity OAuth tokens left behind in warm isolated homes
/// after an unexpected crash, SIGTERM, or panic-abort.
pub fn cleanup_stale_warm_tokens() {
    let homes_dir = config::app_cache_dir().join("antigravity-homes");
    let Ok(entries) = fs::read_dir(&homes_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let token_copy = entry
            .path()
            .join(".gemini")
            .join("antigravity-cli")
            .join(TOKEN_FILE);
        if token_copy.is_file() {
            let _ = fs::remove_file(&token_copy);
        }
    }
}

struct IsolatedCliHome(PathBuf);

impl IsolatedCliHome {
    fn empty() -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("agents-usage-agy-{}", uuid::Uuid::new_v4()));
        create_private_dir(&root)?;
        Ok(Self(root))
    }

    fn for_acp_profile(profile: &Path) -> io::Result<Self> {
        let src_dir = profile.join(PROFILE_DIR);
        let token_source = src_dir.join(TOKEN_FILE);
        let settings_source = src_dir.join(SETTINGS_FILE);
        if !token_source.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Antigravity profile token file not found",
            ));
        }
        let guard = Self::empty()?;
        let dst_dir = guard.0.join(PROFILE_DIR);
        create_private_dir(&dst_dir)?;
        if settings_source.is_file() {
            let _ = copy_secret_file_private(&settings_source, &dst_dir.join(SETTINGS_FILE));
        }
        copy_secret_file_private(&token_source, &dst_dir.join(TOKEN_FILE))?;
        Ok(guard)
    }

    #[cfg(test)]
    fn for_profile(profile: &Path) -> io::Result<Self> {
        let token_source = profile.join(PROFILE_DIR).join(TOKEN_FILE);
        if !token_source.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Antigravity profile token file not found",
            ));
        }
        let guard = Self::empty()?;
        let cli_dir = guard.0.join(".gemini").join("antigravity-cli");
        create_private_dir(&cli_dir)?;
        let token_copy = cli_dir.join(TOKEN_FILE);
        copy_secret_file_private(&token_source, &token_copy)?;
        Ok(guard)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for IsolatedCliHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Persistent per-profile isolated HOME for `agy usage --json`. Reusing the
/// warm CLI state avoids re-extracting bundled assets and running migrations
/// on every refresh, while the copied token file is refreshed before each run
/// and removed immediately when the guard drops.
struct WarmProfileCliHome {
    root: PathBuf,
    token_copy: PathBuf,
    _guard: OwnedMutexGuard<()>,
}

impl WarmProfileCliHome {
    async fn prepare(profile: &Path) -> io::Result<Self> {
        Self::prepare_in(profile, &config::app_cache_dir()).await
    }

    async fn prepare_in(profile: &Path, cache_root: &Path) -> io::Result<Self> {
        let token_source = profile.join(PROFILE_DIR).join(TOKEN_FILE);
        if !token_source.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Antigravity profile token file not found",
            ));
        }
        let canonical = profile.canonicalize().unwrap_or_else(|_| profile.to_path_buf());
        let lock = profile_home_lock(&canonical);
        let guard = lock.lock_owned().await;

        let homes_parent = cache_root.join("antigravity-homes");
        create_private_dir(&homes_parent)?;
        let key = sha256_hex(&canonical.to_string_lossy());
        let root = homes_parent.join(key);
        create_private_dir(&root)?;
        let cli_dir = root.join(".gemini").join("antigravity-cli");
        create_private_dir(&cli_dir)?;
        let token_copy = cli_dir.join(TOKEN_FILE);
        copy_secret_file_private(&token_source, &token_copy)?;
        Ok(Self {
            root,
            token_copy,
            _guard: guard,
        })
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for WarmProfileCliHome {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.token_copy);
    }
}

fn profile_home_lock(profile: &Path) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .entry(profile.to_path_buf())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

fn sha256_hex(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn t3_profile_hash(profile: &Path) -> Option<String> {
    let hash = profile.file_name()?.to_str()?.to_ascii_lowercase();
    (hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(hash)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheFileStamp {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
}

#[derive(Clone, Default)]
struct T3CacheSnapshot {
    stamps: Vec<CacheFileStamp>,
    by_profile: HashMap<String, SavedQuota>,
    newest_any: Option<SavedQuota>,
}

fn collect_t3_cache_stamps(dirs: &[PathBuf]) -> Vec<CacheFileStamp> {
    let mut stamps = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() || metadata.len() > MAX_REPORT_BYTES {
                continue;
            }
            stamps.push(CacheFileStamp {
                path,
                modified: metadata.modified().ok(),
                len: metadata.len(),
            });
        }
    }
    stamps.sort_by(|a, b| a.path.cmp(&b.path));
    stamps
}

fn scan_t3_cache_stamps(stamps: &[CacheFileStamp]) -> (HashMap<String, SavedQuota>, Option<SavedQuota>) {
    let mut by_profile: HashMap<String, SavedQuota> = HashMap::new();
    let mut newest_any: Option<SavedQuota> = None;
    for stamp in stamps {
        let mut bytes = Vec::new();
        let Ok(file) = fs::File::open(&stamp.path) else {
            continue;
        };
        if file.take(MAX_REPORT_BYTES + 1).read_to_end(&mut bytes).is_err()
            || bytes.len() as u64 > MAX_REPORT_BYTES
        {
            continue;
        }
        let stripped = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let Ok(root) = serde_json::from_slice::<Value>(stripped) else {
            continue;
        };
        let Some(parsed) = SavedQuota::parse_t3_cache_value(&root) else {
            continue;
        };
        newest_any = SavedQuota::pick_fresher(newest_any, Some(parsed.clone()));
        if let Some(instance_id) = root.get("instanceId").and_then(Value::as_str) {
            let hash = sha256_hex(instance_id);
            let existing = by_profile.remove(&hash);
            if let Some(merged) = SavedQuota::pick_fresher(existing, Some(parsed)) {
                by_profile.insert(hash, merged);
            }
        }
    }
    (by_profile, newest_any)
}

#[cfg(test)]
fn scan_t3_cache_dirs(dirs: &[PathBuf]) -> (HashMap<String, SavedQuota>, Option<SavedQuota>) {
    let stamps = collect_t3_cache_stamps(dirs);
    scan_t3_cache_stamps(&stamps)
}

fn t3_cache_snapshot() -> T3CacheSnapshot {
    static CACHE: OnceLock<StdMutex<T3CacheSnapshot>> = OnceLock::new();
    let dirs = t3_cache_dirs();
    let stamps = collect_t3_cache_stamps(&dirs);
    let cache = CACHE.get_or_init(|| StdMutex::new(T3CacheSnapshot::default()));
    {
        let guard = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.stamps == stamps {
            return guard.clone();
        }
    }
    let (by_profile, newest_any) = scan_t3_cache_stamps(&stamps);
    let updated = T3CacheSnapshot {
        stamps,
        by_profile,
        newest_any,
    };
    let mut guard = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = updated.clone();
    updated
}

pub fn read_t3_profile_caches() -> HashMap<String, SavedQuota> {
    t3_cache_snapshot().by_profile
}

fn read_t3_cache_for_profile(profile: &Path) -> Option<SavedQuota> {
    let profile_hash = t3_profile_hash(profile)?;
    t3_cache_snapshot().by_profile.remove(&profile_hash)
}

fn report_path() -> PathBuf {
    config::app_config_dir().join(REPORT_FILE)
}

pub fn watch_report(
    directory: &Path,
    on_change: impl Fn() + Send + 'static,
) -> notify::Result<RecommendedWatcher> {
    fs::create_dir_all(directory).map_err(notify::Error::io)?;
    let directory = directory.canonicalize().map_err(notify::Error::io)?;
    let report_name = std::ffi::OsStr::new(REPORT_FILE);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| match event {
        Ok(event)
            if event.need_rescan()
                || (!event.kind.is_access()
                    && event.paths.iter().any(|path| {
                        path.file_name().is_some_and(|name| {
                            name == report_name || name.to_string_lossy().eq_ignore_ascii_case(REPORT_FILE)
                        })
                    })) =>
        {
            on_change()
        }
        Err(_) => on_change(),
        _ => {}
    })?;
    // Atomic replacement gives the report a new inode, so watch its directory.
    watcher.watch(&directory, RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

fn report_lock() -> io::Result<File> {
    let directory = config::app_config_dir();
    fs::create_dir_all(&directory)?;
    let mut options = File::options();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(directory.join("antigravity-usage.lock"))?;
    file.lock()?;
    Ok(file)
}

fn write_report(report: &SavedQuota) -> Result<(), String> {
    let data =
        serde_json::to_vec(report).map_err(|_| "Could not encode the Antigravity report.")?;
    config::atomic_write(&report_path(), &data)
        .map_err(|error| format!("Could not save the Antigravity report: {error}"))
}

pub fn read_report() -> Option<SavedQuota> {
    let mut bytes = Vec::new();
    fs::File::open(report_path())
        .ok()?
        .take(MAX_REPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_REPORT_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn t3_cache_dirs() -> Vec<PathBuf> {
    if let Some(t3_home) = std::env::var_os("T3CODE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return vec![t3_home.join("caches")];
    }
    discovery::user_home()
        .map(|home| vec![home.join(".t3").join("caches")])
        .unwrap_or_default()
}

pub fn read_t3_cache() -> Option<SavedQuota> {
    t3_cache_snapshot().newest_any
}

/// Return the freshest available local Antigravity reading across the saved
/// report file and T3 Code's non-secret provider status cache.
pub fn read_effective_report() -> Option<SavedQuota> {
    SavedQuota::pick_fresher(read_report(), read_t3_cache())
}

pub fn has_live_source() -> bool {
    locate_agy_executable().is_some() || read_t3_cache().is_some()
}

pub fn clear_report() -> io::Result<()> {
    let _lock = report_lock()?;
    match fs::remove_file(report_path()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn import_report(input: impl Read) -> Result<(), String> {
    let mut bytes = Vec::new();
    input
        .take(MAX_REPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read the Antigravity report.".to_string())?;
    if bytes.len() as u64 > MAX_REPORT_BYTES {
        return Err("The Antigravity report is too large.".into());
    }
    let (mut report, status_line) =
        SavedQuota::parse(&bytes, chrono::Utc::now().timestamp()).map_err(str::to_owned)?;
    let _lock = report_lock().map_err(|_| "Could not lock the Antigravity report.")?;
    let previous = read_report();
    report = report.with_fallback_metadata(previous.as_ref());
    // The official status hook may repeat a payload frequently while typing.
    // Avoid rewriting an unchanged snapshot or making it look freshly fetched.
    // Full (100%) 5-hour buckets synthesize `saved_at + 300m` when reset_time is
    // omitted, so normalize those synthetic timers before equality checks.
    if status_line && let Some(previous) = previous {
        let normalize_synthetic = |quota: &SavedQuota| -> Vec<(String, f32, Option<i64>)> {
            quota
                .windows
                .iter()
                .map(|w| {
                    let synthetic = matches!(w.id.as_str(), "gemini-5h" | "3p-5h")
                        && w.remaining == 1.0
                        && w.reset_at == Some(quota.saved_at.saturating_add(300 * 60));
                    (w.id.clone(), w.remaining, if synthetic { None } else { w.reset_at })
                })
                .collect()
        };
        if report.email == previous.email
            && report.plan == previous.plan
            && normalize_synthetic(&report) == normalize_synthetic(&previous)
        {
            return Ok(());
        }
    }
    write_report(&report)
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

fn locate_agy_executable() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let names: &[&str] = &["agy.exe", "agy.cmd", "agy.bat"];
    #[cfg(not(target_os = "windows"))]
    let names: &[&str] = &["agy"];

    if let Some(path_env) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path_env) {
            for name in names {
                let candidate = directory.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    if let Some(home) = discovery::user_home() {
        let fallbacks = [
            home.join(".local").join("bin"),
            home.join("bin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/opt/homebrew/bin"),
        ];
        for directory in fallbacks {
            for name in names {
                let candidate = directory.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

async fn read_bounded(pipe: impl AsyncRead + Unpin, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take(limit + 1).read_to_end(&mut bytes).await?;
    Ok(bytes)
}

enum CliCleanupGuard {
    Warm(#[allow(dead_code)] WarmProfileCliHome),
    Isolated(#[allow(dead_code)] IsolatedCliHome),
    None,
}

fn apply_isolated_home_env(command: &mut Command, home: &Path) {
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local").join("share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_STATE_HOME", home.join(".local").join("state"))
        // Otherwise the standalone command can prefer the shared desktop keyring.
        .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
        .env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_TTY");
    #[cfg(target_os = "windows")]
    command
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("AppData").join("Roaming"))
        .env("LOCALAPPDATA", home.join("AppData").join("Local"));
}

async fn run_agy_usage_cli(
    executable: &Path,
    isolated_home: Option<&Path>,
    working_dir: &Path,
    cleanup_guard: CliCleanupGuard,
) -> Result<SavedQuota, CliRefreshError> {
    let mut command = Command::new(executable);
    command
        .args(["usage", "--json"])
        .current_dir(working_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env_remove("AGY_ACP_FORCE_FILE_STORAGE")
        .env_remove("GEMINI_HOME")
        .env_remove("ANTIGRAVITY_GEMINI_DIR")
        .env_remove("ANTIGRAVITY_APP_DATA_DIR")
        .env_remove("ANTIGRAVITY_LS_ADDRESS")
        .env_remove("ANTIGRAVITY_CSRF_TOKEN")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("AGY_ADC_AUTH");
    #[cfg(unix)]
    command.env("BROWSER", "/bin/true");
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    if let Some(home) = isolated_home {
        apply_isolated_home_env(&mut command, home);
    }

    let mut child = command
        .spawn()
        .map_err(|_| CliRefreshError::Failed("Could not run the Antigravity CLI.".into()))?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let stderr_task = tokio::spawn(read_bounded(stderr, 16 * 1024));
    let mut stdout_reader = BufReader::new(stdout.take(MAX_REPORT_BYTES + 1));

    let read_result = tokio::time::timeout(CLI_REFRESH_TIMEOUT, async {
        let mut stdout_buf = Vec::new();
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = stdout_reader.read_until(b'\n', &mut line).await?;
            if read == 0 {
                break;
            }
            stdout_buf.extend_from_slice(&line);
            if stdout_buf.len() as u64 > MAX_REPORT_BYTES {
                break;
            }
            // `agy usage --json` emits the complete JSON payload on stdout
            // ~350-400ms before its embedded language server finishes shutting
            // down. Return as soon as a valid SUCCESS report parses, while
            // letting the child exit cleanly in the background before dropping
            // the isolated home / token cleanup guard.
            if stdout_buf
                .iter()
                .rev()
                .find(|byte| !byte.is_ascii_whitespace())
                == Some(&b'}')
                && let Ok((report, _)) =
                    SavedQuota::parse(&stdout_buf, chrono::Utc::now().timestamp())
            {
                return Ok::<_, io::Error>(Ok(report));
            }
        }
        Ok(Err(stdout_buf))
    })
    .await;

    // Drop stdout_reader before waiting so the child can never deadlock on a full pipe.
    drop(stdout_reader);

    let stdout_or_report = match read_result {
        Ok(Ok(Ok(report))) => {
            tokio::spawn(async move {
                let _guard = cleanup_guard;
                let _stderr = stderr_task;
                if tokio::time::timeout(CLI_SHUTDOWN_GRACE, child.wait())
                    .await
                    .is_err()
                {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                }
            });
            return Ok(report);
        }
        Ok(Ok(Err(stdout_buf))) => stdout_buf,
        Ok(Err(_)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            drop(cleanup_guard);
            return Err(CliRefreshError::Failed(
                "Could not run the Antigravity CLI.".into(),
            ));
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            drop(cleanup_guard);
            return Err(CliRefreshError::Failed(
                "Antigravity CLI timed out; showing the last update".into(),
            ));
        }
    };

    let status = match tokio::time::timeout(CLI_SHUTDOWN_GRACE, child.wait()).await {
        Ok(Ok(status)) => status,
        _ => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            drop(cleanup_guard);
            return Err(CliRefreshError::Failed(
                "Antigravity CLI timed out; showing the last update".into(),
            ));
        }
    };
    let stderr = stderr_task
        .await
        .unwrap_or_else(|_| Ok(Vec::new()))
        .unwrap_or_default();
    drop(cleanup_guard);
    let stdout = stdout_or_report;

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr).to_ascii_lowercase();
        if stderr.contains("please sign in") || stderr.contains("authentication required") {
            return Err(CliRefreshError::AuthRequired);
        }
        if stderr.contains("unexpected argument \"usage\"") {
            return Err(CliRefreshError::UpdateRequired);
        }
        return Err(CliRefreshError::Failed("Antigravity CLI could not refresh quota.".into()));
    }
    if stdout.len() as u64 > MAX_REPORT_BYTES {
        return Err(CliRefreshError::Failed("The Antigravity report is too large.".into()));
    }
    SavedQuota::parse(&stdout, chrono::Utc::now().timestamp())
        .map(|(report, _)| report)
        .map_err(|error| CliRefreshError::Failed(error.into()))
}

async fn fetch_t3_plan_tier(executable: &Path, profile: &Path) -> Option<String> {
    let isolated = IsolatedCliHome::for_acp_profile(profile).ok()?;
    let isolated_dir = isolated.path();
    let mut command = Command::new(executable);
    command
        .args(["acp", "--gemini-dir"])
        .arg(isolated_dir)
        .args(["--app-data-dir", PROFILE_DIR, "--disable-telemetry"])
        .current_dir(isolated_dir)
        .env("GEMINI_HOME", isolated_dir)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("AGY_ADC_AUTH")
        .env_remove("ANTIGRAVITY_GEMINI_DIR")
        .env_remove("ANTIGRAVITY_APP_DATA_DIR")
        .env_remove("ANTIGRAVITY_LS_ADDRESS")
        .env_remove("ANTIGRAVITY_CSRF_TOKEN")
        .env_remove("ANTIGRAVITY_AGENT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply_isolated_home_env(&mut command, isolated_dir);
    #[cfg(unix)]
    command.env("BROWSER", "/bin/true");
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let mut lines = BufReader::new(stdout.take(256 * 1024)).lines();

    let tier = tokio::time::timeout(ACP_TIER_TIMEOUT, async {
        let requests = [
            (
                1_u64,
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientInfo": {"name": "agents-usage", "version": env!("CARGO_PKG_VERSION")}
                }),
            ),
            (2_u64, "authenticate", json!({"methodId": "oauth-personal"})),
        ];
        let mut plan = None;
        for (id, method, params) in requests {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            stdin
                .write_all(format!("{request}\n").as_bytes())
                .await
                .ok()?;
            let _ = stdin.flush().await;
            loop {
                let line = lines.next_line().await.ok()??;
                let Ok(response) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if response.get("id").and_then(Value::as_u64) == Some(id) {
                    if response.get("error").is_some_and(|v| !v.is_null()) {
                        return None;
                    }
                    if id == 2 {
                        let tier_obj = response.pointer("/result/_meta/antigravity/tier");
                        plan = text(tier_obj.and_then(|value| value.get("name")), 40).or_else(
                            || {
                                (tier_obj
                                    .and_then(|value| value.get("id"))
                                    .and_then(Value::as_str)
                                    == Some("free-tier"))
                                .then(|| "Free".into())
                            },
                        );
                    }
                    break;
                }
            }
        }
        plan
    })
    .await
    .ok()
    .flatten();

    drop(stdin);
    let _ = child.kill().await;
    let _ = child.wait().await;
    drop(isolated);
    tier
}

/// Refresh one T3 Code Antigravity profile by invoking the official CLI against
/// an isolated temporary HOME with a copy of that profile's token file. Never reads
/// OAuth access/refresh tokens or calls Google quota endpoints directly.
pub async fn read_t3_account(
    profile: &Path,
    cached_plan: Option<String>,
    previous_fetched_at: Option<i64>,
    force: bool,
) -> Result<ProviderReading, ProviderError> {
    let email = local_email(profile).ok_or_else(|| {
        ProviderError::Message(
            "Open Antigravity in T3 Code to sign in with Google, then refresh".into(),
        )
    })?;
    // On automatic tray/mobile opens (`!force`), reuse T3 Code's local status
    // cache if T3 Code just updated this profile within the last few seconds
    // and we already know the plan tier. Manual Refresh always queries live.
    if !force
        && cached_plan.is_some()
        && let Some(mut cached) = read_t3_cache_for_profile(profile)
    {
        let now = chrono::Utc::now().timestamp();
        if cached.saved_at <= now
            && now.saturating_sub(cached.saved_at) <= T3_CACHE_FRESH_SECS
            && previous_fetched_at.is_none_or(|prev| cached.saved_at >= prev)
        {
            cached.email = Some(email);
            if cached.plan.is_none() {
                cached.plan = cached_plan;
            }
            return Ok(ProviderReading {
                snapshot: cached.snapshot(),
                notice: None,
            });
        }
    }
    let executable = managed_executable(profile).or_else(locate_agy_executable);
    let cli_error = if let Some(executable) = executable {
        let mut last_error = None;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let isolated = match WarmProfileCliHome::prepare(profile).await {
                Ok(isolated) => isolated,
                Err(_) => {
                    last_error = Some(CliRefreshError::Failed(
                        "Could not prepare isolated Antigravity CLI environment".into(),
                    ));
                    break;
                }
            };
            let isolated_path = isolated.path().to_path_buf();
            let output = run_agy_usage_cli(
                &executable,
                Some(&isolated_path),
                &isolated_path,
                CliCleanupGuard::Warm(isolated),
            )
            .await;
            match output {
                Ok(mut report) => {
                    report.email = Some(email);
                    if report.plan.is_none() {
                        report.plan = cached_plan;
                    }
                    if report.plan.is_none() {
                        report.plan = fetch_t3_plan_tier(&executable, profile).await;
                    }
                    return Ok(ProviderReading {
                        snapshot: report.snapshot(),
                        notice: None,
                    });
                }
                Err(error @ (CliRefreshError::AuthRequired | CliRefreshError::UpdateRequired)) => {
                    last_error = Some(error);
                    break;
                }
                Err(error) => {
                    last_error = Some(error);
                }
            }
        }
        last_error.unwrap_or(CliRefreshError::NotFound)
    } else {
        CliRefreshError::NotFound
    };

    // Only fall back to T3 Code's local cache when it is strictly newer than
    // what we already display, and never hide explicit AuthRequired/UpdateRequired errors.
    if !matches!(
        cli_error,
        CliRefreshError::AuthRequired | CliRefreshError::UpdateRequired
    ) && let Some(mut cached) = read_t3_cache_for_profile(profile)
        && previous_fetched_at.is_none_or(|prev| cached.saved_at > prev)
    {
        cached.email = Some(email);
        if cached.plan.is_none() {
            cached.plan = cached_plan;
        }
        return Ok(ProviderReading {
            snapshot: cached.snapshot(),
            notice: None,
        });
    }

    Err(ProviderError::Message(match cli_error {
        CliRefreshError::AuthRequired => {
            "Open Antigravity in T3 Code to renew its Google sign-in, then refresh".into()
        }
        CliRefreshError::NotFound => {
            "Antigravity CLI was not found; open Antigravity in T3 Code or install agy".into()
        }
        CliRefreshError::UpdateRequired => {
            "Update the Antigravity provider in T3 Code to CLI 1.5.22 or newer to refresh quota".into()
        }
        CliRefreshError::Failed(message) => message,
    }))
}

/// Refresh Antigravity quota using the official `agy` CLI when signed in,
/// falling back to T3 Code's non-secret provider status cache when `agy` is
/// unavailable or not signed in. Never reads OAuth tokens or calls Google APIs.
pub async fn refresh_live(previous: Option<SavedQuota>) -> Option<Result<SavedQuota, String>> {
    let saved = read_report();
    let fallback_meta = previous.as_ref().or(saved.as_ref());

    let cli_error = match locate_agy_executable() {
        Some(executable) => {
            let empty_cwd = IsolatedCliHome::empty().ok();
            let fallback_cwd = std::env::temp_dir();
            let working_dir = empty_cwd
                .as_ref()
                .map(|dir| dir.path().to_path_buf())
                .unwrap_or(fallback_cwd);
            let cleanup_guard = empty_cwd
                .map(CliCleanupGuard::Isolated)
                .unwrap_or(CliCleanupGuard::None);
            match run_agy_usage_cli(&executable, None, &working_dir, cleanup_guard).await {
                Ok(parsed) => {
                    let report = parsed.with_fallback_metadata(fallback_meta);
                    let saved_before = saved.clone();
                    return tokio::task::spawn_blocking(move || {
                        let Ok(_lock) = report_lock() else {
                            return Some(Err("Could not lock the Antigravity report.".into()));
                        };
                        let current = read_report();
                        // An import or clear can arrive while the CLI runs.
                        if current != saved_before {
                            return current.map(Ok);
                        }
                        Some(write_report(&report).map(|()| report))
                    })
                    .await
                    .unwrap_or_else(|_| Some(Err("Could not save the Antigravity report.".into())));
                }
                Err(error) => error,
            }
        }
        None => CliRefreshError::NotFound,
    };

    // Never hide AuthRequired or UpdateRequired behind a stale T3 cache;
    // only adopt a T3 cache when CLI is absent or the cache is strictly fresher
    // than what we already hold.
    let existing = saved.or(previous);
    if !matches!(
        cli_error,
        CliRefreshError::AuthRequired | CliRefreshError::UpdateRequired
    ) && let Some(t3_cache) = read_t3_cache()
        && (matches!(cli_error, CliRefreshError::NotFound)
            || existing
                .as_ref()
                .is_none_or(|prev| t3_cache.saved_at > prev.saved_at))
    {
        let merged = SavedQuota::pick_fresher(existing, Some(t3_cache))?;
        return Some(Ok(merged));
    }

    match cli_error {
        CliRefreshError::NotFound => None,
        CliRefreshError::AuthRequired => Some(Err(
            "Sign in to the Antigravity CLI (agy) to refresh live quota".into(),
        )),
        CliRefreshError::UpdateRequired => Some(Err(
            "Update Antigravity CLI to 1.5.22 or newer to refresh live quota".into(),
        )),
        CliRefreshError::Failed(message) => Some(Err(message)),
    }
}

pub fn report_covered_by_t3(config: &AppConfig, report: &SavedQuota) -> bool {
    let mut t3_emails = HashSet::new();
    for account in &config.accounts {
        if account.provider_id != ID
            || is_manual_home(&account.home)
            || !account.enabled
            || !is_t3_profile(&account.home)
        {
            continue;
        }
        if let Some(email) = account
            .identity_email
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase)
            .or_else(|| local_email(&account.home).map(|email| email.to_ascii_lowercase()))
        {
            t3_emails.insert(email);
        }
    }
    if t3_emails.is_empty() {
        return false;
    }
    match report
        .email
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
    {
        Some(email) => t3_emails.contains(&email),
        None => true,
    }
}

pub fn set_quota(config: &mut AppConfig, report: Option<SavedQuota>) {
    let report = report.filter(|value| !report_covered_by_t3(config, value));
    if let Some(value) = &report {
        let home = manual_home();
        let has_preference = config
            .accounts
            .iter()
            .any(|account| account.provider_id == ID && is_manual_home(&account.home));
        let pref = config::preference_for_provider_mut(config, ID, &home);
        if value.email.is_some() {
            pref.identity_email.clone_from(&value.email);
        }
        if !has_preference {
            pref.expanded = true;
        }
    }
    config.antigravity_report = report;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_usage_report_keeps_shared_windows_and_provider_reset() {
        let payload = json!({"status":"SUCCESS", "command":{"name":"usage", "data":{"groups":[{"name":"Gemini Models","buckets":[
            {"id":"gemini-weekly","remaining_fraction":0.75,"reset_time":"2026-11-23T03:00:00Z"},
            {"id":"gemini-5h","remaining_fraction":0.0},
            {"id":"3p-5h","remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00Z"},
            {"id":"3p-weekly","remaining_fraction":1.0,"disabled":true}
        ]}]}}});
        let (report, status_line) =
            SavedQuota::parse(payload.to_string().as_bytes(), 1_799_000_000).unwrap();
        assert!(!status_line);
        let usage = report.snapshot();
        assert_eq!(usage.email, None);
        assert_eq!(usage.windows.len(), 3);
        assert_eq!(usage.windows[0].used_percent, 100.0);
        assert_eq!(usage.windows[0].resets_at, None);
        assert_eq!(usage.windows[1].resets_at, Some(1_799_000_000 + 300 * 60));
        assert_eq!(usage.windows[2].used_percent, 25.0);
        assert_eq!(usage.windows[2].resets_at, Some(1795402800));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn watcher_observes_atomic_import_replacements_and_removal() {
        let directory = IsolatedCliHome::empty().unwrap();
        let report = directory.path().join(REPORT_FILE);
        let watched = report.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let _watcher = watch_report(directory.path(), move || {
            let _ = tx.send(fs::read(&watched).ok());
        }).unwrap();
        let expect = |value: Option<&[u8]>| {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                let observed = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).unwrap();
                if observed.as_deref() == value { break; }
            }
        };
        for bytes in [b"first".as_slice(), b"second".as_slice()] {
            config::atomic_write(&report, bytes).unwrap();
            expect(Some(bytes));
        }
        fs::remove_file(&report).unwrap();
        expect(None);
    }

    #[test]
    fn status_line_keeps_only_quota_identity_and_plan_and_rejects_empty_or_failed_reports() {
        let input = br#"{"product":"antigravity","email":"user@example.com","plan_tier":"Google AI Pro","transcript_path":"private","quota":{"gemini-weekly":{"remaining_fraction":0.5,"reset_in_seconds":3601},"gemini-5h":{"remaining_fraction":1,"reset_in_seconds":18000}}}"#;
        let (report, status_line) = SavedQuota::parse(input, 0).unwrap();
        assert!(status_line);
        assert_eq!(
            report.snapshot().plan_type.as_deref(),
            Some("Google AI Pro")
        );
        let windows = report.snapshot().windows;
        assert_eq!(windows[0].label.as_deref(), Some("5-hour"));
        assert_eq!(windows[0].resets_at, Some(18000));
        assert_eq!(windows[1].label.as_deref(), Some("Weekly"));
        assert_eq!(windows[1].resets_at, Some(3601));
        assert!(!serde_json::to_string(&report).unwrap().contains("private"));
        for input in [
            "{}",
            r#"{"status":"ERROR"}"#,
            r#"{"product":"antigravity","quota":{"gemini-weekly":{"remaining_fraction":1.1}}}"#,
        ] {
            assert!(SavedQuota::parse(input.as_bytes(), 0).is_err());
        }
    }

    #[test]
    fn t3_cache_parser_reads_antigravity_limits_and_preserves_metadata_when_fresher() {
        let cache = json!({
            "driver": "antigravity",
            "usageLimits": {
                "checkedAt": "2026-11-23T09:32:57.918Z",
                "windows": [
                    {"id": "gemini-5h", "usedPercent": 6.0, "resetsAt": "2026-11-23T14:32:57Z", "windowDurationMins": 300},
                    {"id": "gemini-weekly", "usedPercent": 12.5, "resetsAt": "2026-11-29T12:06:46.000Z", "windowDurationMins": 10080},
                    {"id": "3p-weekly", "usedPercent": 0.0, "windowDurationMins": 10080}
                ]
            }
        });
        let parsed = SavedQuota::parse_t3_cache(cache.to_string().as_bytes()).unwrap();
        let older = SavedQuota {
            windows: vec![QuotaWindow {
                id: "gemini-weekly".into(),
                remaining: 0.99,
                reset_at: None,
            }],
            email: Some("user@example.com".into()),
            plan: Some("Google AI Pro".into()),
            saved_at: parsed.saved_at - 600,
        };
        let merged = SavedQuota::pick_fresher(Some(older), Some(parsed)).unwrap();
        let snap = merged.snapshot();
        assert_eq!(snap.email.as_deref(), Some("user@example.com"));
        assert_eq!(snap.plan_type.as_deref(), Some("Google AI Pro"));
        assert_eq!(snap.windows.len(), 3);
        assert_eq!(snap.windows[0].label.as_deref(), Some("5-hour"));
        assert!((snap.windows[0].used_percent - 6.0).abs() < 0.01);
        assert_eq!(snap.windows[2].label.as_deref(), Some("Weekly"));
        assert!((snap.windows[2].used_percent - 12.5).abs() < 0.01);

        // Non-antigravity T3 cache files must be ignored.
        let codex_cache = json!({"driver": "codex", "usageLimits": {"checkedAt": "2026-11-23T09:32:57Z", "windows": [{"id": "gemini-weekly", "usedPercent": 50.0}]}});
        assert!(SavedQuota::parse_t3_cache(codex_cache.to_string().as_bytes()).is_none());
    }

    #[test]
    fn disabled_five_hour_window_is_kept_when_weekly_limit_is_exhausted_and_full_timers_preserved() {
        let payload = json!({"status":"SUCCESS", "command":{"name":"usage", "data":{"groups":[
            {"name":"Gemini Models","buckets":[
                {"id":"gemini-weekly","remaining_fraction":0.0,"reset_time":"2026-12-14T22:14:24Z"},
                {"id":"gemini-5h","remaining_fraction":1.0,"disabled":true,"description":"You have hit your weekly limit, the 5-hour limit does not currently apply."}
            ]},
            {"name":"Claude and GPT models","buckets":[
                {"id":"3p-weekly","remaining_fraction":1.0,"disabled":true},
                {"id":"3p-5h","remaining_fraction":1.0,"disabled":true}
            ]}
        ]}}});
        let (report, _) = SavedQuota::parse(payload.to_string().as_bytes(), 1_797_122_000).unwrap();
        let snap = report.snapshot();
        let labels: Vec<_> = snap.windows.iter().filter_map(|w| w.label.as_deref()).collect();
        assert_eq!(labels, vec!["5-hour", "Weekly"]);
        assert_eq!(snap.windows[0].used_percent, 0.0);
        assert_eq!(snap.windows[0].resets_at, Some(1_797_122_000 + 300 * 60));
        assert_eq!(snap.windows[1].used_percent, 100.0);

        // Full 5-hour timer on an unused T3 cache window must be preserved.
        let cache = json!({
            "driver": "antigravity",
            "usageLimits": {
                "checkedAt": "2026-12-13T00:39:22.303Z",
                "windows": [
                    {"id": "gemini-5h", "usedPercent": 0, "resetsAt": "2026-12-13T05:39:24.000Z", "windowDurationMins": 300},
                    {"id": "gemini-weekly", "usedPercent": 0, "resetsAt": "2026-12-19T23:43:56.000Z", "windowDurationMins": 10080}
                ]
            }
        });
        let parsed = SavedQuota::parse_t3_cache(cache.to_string().as_bytes()).unwrap();
        let snap = parsed.snapshot();
        assert!(snap.windows[0].resets_at.is_some());
        assert_eq!(snap.fetched_at, Some(parsed.saved_at));
    }

    #[test]
    fn t3_profile_discovery_and_isolated_cli_home_handle_multiple_accounts_safely() {
        let root = std::env::temp_dir().join(format!("agents-usage-ag-profiles-{}", uuid::Uuid::new_v4()));
        let profile_a = root.join("profile-a");
        let profile_b = root.join("profile-b");
        let api_key_profile = root.join("profile-apikey");
        for (profile, auth_type, email) in [
            (&profile_a, "oauth-personal", "first@example.com"),
            (&profile_b, "oauth-personal", "second@example.com"),
            (&api_key_profile, "gemini-api-key", "ignored@example.com"),
        ] {
            let acp = profile.join(PROFILE_DIR);
            fs::create_dir_all(&acp).unwrap();
            fs::write(acp.join(SETTINGS_FILE), json!({"auth": {"type": auth_type}}).to_string()).unwrap();
            fs::write(
                acp.join(TOKEN_FILE),
                json!({"auth_method": "consumer", "id_token_email": email}).to_string(),
            )
            .unwrap();
        }

        assert_eq!(local_email(&profile_a).as_deref(), Some("first@example.com"));
        assert_eq!(local_email(&profile_b).as_deref(), Some("second@example.com"));
        assert_eq!(local_email(&api_key_profile), None);

        let empty = IsolatedCliHome::empty().unwrap();
        let empty_path = empty.path().to_path_buf();
        assert!(empty_path.is_dir());
        assert!(fs::read_dir(&empty_path).unwrap().next().is_none());
        drop(empty);
        assert!(!empty_path.exists());

        let isolated = IsolatedCliHome::for_profile(&profile_a).unwrap();
        let tmp_path = isolated.path().to_path_buf();
        let copied = tmp_path.join(".gemini").join("antigravity-cli").join(TOKEN_FILE);
        let original = profile_a.join(PROFILE_DIR).join(TOKEN_FILE);
        assert_eq!(fs::read(&copied).unwrap(), fs::read(&original).unwrap());
        fs::write(copied, "temporary token refresh").unwrap();
        assert_eq!(local_email(&profile_a).as_deref(), Some("first@example.com"));
        drop(isolated);
        assert!(!tmp_path.exists());
        assert!(profile_a.join(PROFILE_DIR).join(TOKEN_FILE).is_file());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn set_quota_never_overwrites_t3_profiles_and_suppresses_covered_manual_reports() {
        let root = std::env::temp_dir().join(format!("agents-usage-t3-cover-{}", uuid::Uuid::new_v4()));
        let t3_home = root.join("userdata/providers/antigravity/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let acp = t3_home.join(PROFILE_DIR);
        fs::create_dir_all(&acp).unwrap();
        fs::write(acp.join(SETTINGS_FILE), json!({"auth": {"type": "oauth-personal"}}).to_string()).unwrap();
        fs::write(
            acp.join(TOKEN_FILE),
            json!({"auth_method": "consumer", "id_token_email": "user@example.com"}).to_string(),
        )
        .unwrap();

        let mut config = AppConfig {
            accounts: vec![crate::config::AccountPreference {
                provider_id: ID.into(),
                home: t3_home.clone(),
                identity_email: Some("user@example.com".into()),
                ..crate::config::AccountPreference::default()
            }],
            ..AppConfig::default()
        };
        let covered = SavedQuota {
            windows: vec![QuotaWindow { id: "gemini-weekly".into(), remaining: 0.5, reset_at: None }],
            email: Some("USER@example.com".into()),
            plan: Some("Google AI Pro".into()),
            saved_at: 100,
        };
        set_quota(&mut config, Some(covered.clone()));
        assert!(config.antigravity_report.is_none());
        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.accounts[0].home, t3_home);

        let unnamed = SavedQuota {
            windows: vec![QuotaWindow { id: "gemini-weekly".into(), remaining: 0.5, reset_at: None }],
            email: None,
            plan: None,
            saved_at: 100,
        };
        set_quota(&mut config, Some(unnamed));
        assert!(config.antigravity_report.is_none());
        assert_eq!(config.accounts.len(), 1);

        let distinct = SavedQuota {
            windows: vec![QuotaWindow { id: "gemini-weekly".into(), remaining: 0.8, reset_at: None }],
            email: Some("separate@example.com".into()),
            plan: None,
            saved_at: 100,
        };
        set_quota(&mut config, Some(distinct));
        assert!(config.antigravity_report.is_some());
        assert_eq!(config.accounts.len(), 2);
        assert_eq!(config.accounts[0].home, t3_home);
        assert!(is_manual_home(&config.accounts[1].home));

        // Disabling or removing the T3 profile allows a manual report for that email again.
        config.antigravity_report = None;
        config.accounts[0].enabled = false;
        set_quota(&mut config, Some(covered.clone()));
        assert!(config.antigravity_report.is_some());

        config.antigravity_report = None;
        config.accounts[0].enabled = true;
        fs::remove_dir_all(&root).unwrap();
        set_quota(&mut config, Some(covered));
        assert!(config.antigravity_report.is_some());
    }

    #[tokio::test]
    async fn warm_profile_cli_home_reuses_state_and_removes_copied_token_on_drop() {
        let root = std::env::temp_dir().join(format!("agents-usage-warm-ag-{}", uuid::Uuid::new_v4()));
        let profile = root.join("profile-a");
        let cache_root = root.join("cache");
        fs::create_dir_all(profile.join(PROFILE_DIR)).unwrap();
        let source_token = profile.join(PROFILE_DIR).join(TOKEN_FILE);
        fs::write(&source_token, br#"{"auth_method":"consumer","id_token_email":"first@example.com"}"#).unwrap();

        let first = WarmProfileCliHome::prepare_in(&profile, &cache_root).await.unwrap();
        let warm_root = first.path().to_path_buf();
        let copied_token = warm_root.join(".gemini").join("antigravity-cli").join(TOKEN_FILE);
        assert!(copied_token.is_file());
        let marker = warm_root.join(".gemini").join("antigravity-cli").join("warm-marker");
        fs::write(&marker, b"ok").unwrap();
        drop(first);

        // Credential copy is cleaned up immediately, while warm CLI state persists.
        assert!(!copied_token.exists());
        assert!(marker.is_file());

        let second = WarmProfileCliHome::prepare_in(&profile, &cache_root).await.unwrap();
        assert_eq!(second.path(), warm_root);
        assert!(copied_token.is_file());
        assert!(marker.is_file());
        drop(second);
        assert!(!copied_token.exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn t3_profile_cache_scanner_indexes_profiles_by_instance_hash() {
        let root = std::env::temp_dir().join(format!("agents-usage-t3-scan-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let make_cache = |instance_id: &str, checked_at: &str, used: f64| {
            json!({
                "driver": "antigravity",
                "instanceId": instance_id,
                "usageLimits": {
                    "checkedAt": checked_at,
                    "windows": [
                        {"id": "gemini-5h", "usedPercent": used, "windowDurationMins": 300},
                        {"id": "gemini-weekly", "usedPercent": used, "windowDurationMins": 10080}
                    ]
                }
            })
            .to_string()
        };
        fs::write(
            root.join("antigravity.json"),
            make_cache("antigravity", "2026-12-24T14:24:46Z", 12.0),
        )
        .unwrap();
        fs::write(
            root.join("antigravity_two.json"),
            make_cache("antigravity_two", "2026-12-24T14:25:00Z", 45.0),
        )
        .unwrap();
        fs::write(
            root.join("codex.json"),
            json!({"driver": "codex", "instanceId": "codex"}).to_string(),
        )
        .unwrap();

        let (by_profile, newest_any) = scan_t3_cache_dirs(std::slice::from_ref(&root));
        assert_eq!(by_profile.len(), 2);
        let first = by_profile.get(&sha256_hex("antigravity")).unwrap();
        let second = by_profile.get(&sha256_hex("antigravity_two")).unwrap();
        assert!((first.snapshot().windows[0].used_percent - 12.0).abs() < 0.01);
        assert!((second.snapshot().windows[0].used_percent - 45.0).abs() < 0.01);
        assert_eq!(newest_any.unwrap().saved_at, second.saved_at);

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_agy_usage_cli_returns_on_complete_json_before_shutdown_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("agents-usage-agy-stream-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let script = root.join("fake-agy");
        let payload = json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [
                            {"id": "gemini-5h", "remaining_fraction": 0.8},
                            {"id": "gemini-weekly", "remaining_fraction": 0.6}
                        ]
                    }]
                }
            }
        });
        fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s\\n' '{}'\nsleep 0.6\n", payload),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let isolated = IsolatedCliHome::empty().unwrap();
        let isolated_path = isolated.path().to_path_buf();
        let started = std::time::Instant::now();
        let report = run_agy_usage_cli(
            &script,
            Some(&isolated_path),
            &isolated_path,
            CliCleanupGuard::Isolated(isolated),
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(report.snapshot().windows.len(), 2);
        // Should return as soon as the JSON line arrives instead of waiting for
        // the 600ms shutdown tail.
        assert!(elapsed < Duration::from_millis(450), "elapsed was {elapsed:?}");

        // The background reaper must still clean up the isolated directory once
        // the child exits cleanly.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while isolated_path.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!isolated_path.exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[ignore = "Requires local T3 Code Antigravity profiles and network access"]
    async fn live_t3_antigravity_profiles_return_quota_and_plan() {
        let home = discovery::user_home().expect("HOME");
        let found = t3_candidates(&home);
        assert!(!found.is_empty(), "No T3 Antigravity profiles found");
        let started = std::time::Instant::now();
        let mut jobs = tokio::task::JoinSet::new();
        for candidate in found {
            jobs.spawn(async move {
                let t0 = std::time::Instant::now();
                let reading = read_t3_account(&candidate.home, Some("Google AI Pro".into()), None, true)
                    .await
                    .unwrap();
                (reading, t0.elapsed())
            });
        }
        while let Some(joined) = jobs.join_next().await {
            let (reading, elapsed) = joined.unwrap();
            assert!(!reading.snapshot.windows.is_empty());
            println!(
                "Antigravity live ({elapsed:.2?}): email={:?} plan={:?} windows={}",
                reading.snapshot.email,
                reading.snapshot.plan_type,
                reading.snapshot.windows.len()
            );
        }
        println!("Total parallel wall time: {:.2?}", started.elapsed());
    }
}
