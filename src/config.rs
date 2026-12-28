use crate::domain::{CachedUsage, PendingReset};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "legacy_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub blur_emails: bool,
    #[serde(default)]
    pub blur_names: bool,
    #[serde(default)]
    pub color_reset_timers: bool,
    #[serde(default)]
    pub show_reset_clock_time: bool,
    #[serde(default = "default_true")]
    pub reset_clock_24_hour: bool,
    #[serde(default)]
    pub group_cliproxyapi_accounts: bool,
    #[serde(default)]
    pub expanded_cliproxyapi_groups: Vec<String>,
    #[serde(default)]
    pub additional_cliproxyapi_auth_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub usage_bar_color_mode: UsageBarColorMode,
    #[serde(default = "default_usage_bar_custom_color")]
    pub usage_bar_custom_color: String,
    #[serde(default, alias = "pin_short_global")]
    pub always_show_reset_counter: bool,
    #[serde(default = "default_true")]
    pub show_banked_resets: bool,
    #[serde(default = "default_true")]
    pub show_plan_badges: bool,
    #[serde(default = "default_true")]
    pub show_antigravity_third_party_limits: bool,
    #[serde(default)]
    pub codex_executable: Option<PathBuf>,
    #[serde(default)]
    pub additional_codex_homes: Vec<PathBuf>,
    #[serde(default)]
    pub accounts: Vec<AccountPreference>,
    #[serde(skip)]
    pub antigravity_report: Option<crate::antigravity::SavedQuota>,
    #[serde(default)]
    pub mobile: MobileConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: schema_version(),
            blur_emails: false,
            blur_names: false,
            color_reset_timers: false,
            show_reset_clock_time: false,
            reset_clock_24_hour: true,
            group_cliproxyapi_accounts: false,
            expanded_cliproxyapi_groups: Vec::new(),
            additional_cliproxyapi_auth_dirs: Vec::new(),
            usage_bar_color_mode: UsageBarColorMode::default(),
            usage_bar_custom_color: default_usage_bar_custom_color(),
            always_show_reset_counter: false,
            show_banked_resets: true,
            show_plan_badges: true,
            show_antigravity_third_party_limits: true,
            codex_executable: None,
            additional_codex_homes: Vec::new(),
            accounts: Vec::new(),
            antigravity_report: None,
            mobile: MobileConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MobileConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_mobile_bind")]
    pub bind: String,
    #[serde(default = "default_mobile_port")]
    pub port: u16,
    #[serde(default)]
    pub allow_lan: Option<bool>,
    #[serde(default)]
    pub allow_banked_reset: bool,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub pairing: Option<MobilePairing>,
    #[serde(default)]
    pub devices: Vec<MobileDevice>,
}

impl Default for MobileConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_mobile_bind(),
            port: default_mobile_port(),
            allow_lan: None,
            allow_banked_reset: false,
            access_token: None,
            pairing: None,
            devices: Vec::new(),
        }
    }
}

impl MobileConfig {
    pub fn allows_lan(&self) -> bool {
        self.allow_lan
            .unwrap_or_else(|| !is_loopback_bind(&self.bind))
    }
}

pub fn is_loopback_bind(bind: &str) -> bool {
    let trimmed = bind.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed
        .parse::<std::net::IpAddr>()
        .is_ok_and(|address| address.is_loopback())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MobilePairing {
    pub token_hash: String,
    pub expires_at: i64,
    #[serde(default = "default_pairing_uses")]
    pub remaining_uses: u8,
    #[serde(default)]
    pub device_id: Option<String>,
}

fn default_pairing_uses() -> u8 { 1 }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MobileDevice {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub installation_id: Option<String>,
    pub token_hash: String,
    #[serde(default)]
    pub additional_token_hashes: Vec<String>,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default)]
    pub last_seen_at: Option<i64>,
}

fn default_mobile_bind() -> String { "127.0.0.1".into() }
fn default_mobile_port() -> u16 { 3765 }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageBarColorMode {
    #[default]
    Account,
    Remaining,
    Custom,
}

impl UsageBarColorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Remaining => "remaining",
            Self::Custom => "custom",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "account" => Some(Self::Account),
            "remaining" => Some(Self::Remaining),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

fn default_usage_bar_custom_color() -> String { "#27bfce".into() }

fn legacy_schema_version() -> u32 { 1 }
fn schema_version() -> u32 { 3 }

pub fn migrate_display_preferences(config: &mut AppConfig) -> bool {
    if config.schema_version >= schema_version() {
        return false;
    }
    // The old global 5-hour option permanently expanded every account. This
    // migration was introduced in schema 2; do not repeat it for later schema
    // upgrades.
    if config.schema_version < 2 && config.always_show_reset_counter {
        for preference in &mut config.accounts {
            preference.expanded = false;
        }
    }
    config.schema_version = schema_version();
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountPreference {
    #[serde(default = "default_provider_id")]
    pub provider_id: String,
    pub home: PathBuf,
    #[serde(default)]
    pub identity_email: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Set when this sign-in is an older copy of another Codex home.
    /// The home remains visible in Settings so its path and preferences are
    /// never silently lost.
    #[serde(default)]
    pub duplicate_of: Option<PathBuf>,
    #[serde(default)]
    pub pin_short: bool,
    #[serde(default)]
    pub expanded: bool,
}

fn default_true() -> bool { true }

impl Default for AccountPreference {
    fn default() -> Self {
        Self {
            provider_id: default_provider_id(),
            home: PathBuf::new(),
            identity_email: None,
            display_name: None,
            color: None,
            enabled: true,
            duplicate_of: None,
            pin_short: false,
            expanded: false,
        }
    }
}

fn default_provider_id() -> String { "openai".into() }

pub fn app_config_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(value) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(value).join("Agents Usage");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Agents Usage");
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(value) = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return value.join("agents-usage");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".config").join("agents-usage");
        }
    }
    PathBuf::from(".").join(".agents-usage")
}

pub fn app_cache_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(value) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(value).join("Agents Usage");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join("Library")
                .join("Caches")
                .join("Agents Usage");
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(value) = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return value.join("agents-usage");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".cache").join("agents-usage");
        }
    }
    app_config_dir().join("cache")
}

pub fn config_path() -> PathBuf { app_config_dir().join("config.toml") }
pub fn pending_reset_path() -> PathBuf { app_config_dir().join("pending-reset.json") }
pub fn usage_cache_path() -> PathBuf { app_config_dir().join("usage-cache.json") }

pub fn try_load() -> io::Result<AppConfig> {
    let path = config_path();
    match fs::read_to_string(&path) {
        Ok(text) => Ok(toml::from_str(&text).unwrap_or_else(|error| {
            eprintln!("settings: could not parse {}: {error}", path.display());
            preserve_invalid_file(&path, "config");
            AppConfig::default()
        })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(AppConfig::default()),
        Err(error) => {
            eprintln!("settings: could not read {}: {error}", path.display());
            Err(error)
        }
    }
}

pub fn save(config: &AppConfig) -> io::Result<()> {
    let path = config_path();
    let text = toml::to_string_pretty(config)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write(&path, text.as_bytes())
}

pub fn load_usage_cache() -> Vec<CachedUsage> {
    let path = usage_cache_path();
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
            eprintln!("cache: could not parse {}: {error}", path.display());
            preserve_invalid_file(&path, "usage cache");
            Vec::new()
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            eprintln!("cache: could not read {}: {error}", path.display());
            Vec::new()
        }
    }
}

pub fn save_usage_cache(cache: &[CachedUsage]) -> io::Result<()> {
    let text = serde_json::to_vec_pretty(cache)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write(&usage_cache_path(), &text)
}


pub fn preference_for_provider_mut<'a>(
    config: &'a mut AppConfig,
    provider_id: &str,
    home: &Path,
) -> &'a mut AccountPreference {
    if let Some(index) = config.accounts.iter().position(|pref| {
        pref.provider_id == provider_id && same_path(&pref.home, home)
    }) {
        return &mut config.accounts[index];
    }
    config.accounts.push(AccountPreference {
        provider_id: provider_id.into(),
        home: home.to_path_buf(),
        ..AccountPreference::default()
    });
    config.accounts.last_mut().expect("just pushed account preference")
}

fn same_path(a: &Path, b: &Path) -> bool {
    let ca = a.canonicalize().unwrap_or_else(|_| a.to_path_buf());
    let cb = b.canonicalize().unwrap_or_else(|_| b.to_path_buf());
    ca == cb
}

pub fn load_pending_reset() -> io::Result<Option<PendingReset>> {
    let path = pending_reset_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| io::Error::new(
            io::ErrorKind::InvalidData,
            format!("could not parse {}: {error}", path.display()),
        ))
}

pub fn save_pending_reset(pending: &PendingReset) -> io::Result<()> {
    let text = serde_json::to_vec_pretty(pending)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write(&pending_reset_path(), &text)
}

pub fn clear_pending_reset() -> io::Result<()> {
    match fs::remove_file(pending_reset_path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
    let write_result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    match replace_file(&tmp, path) {
        Ok(()) => {
            #[cfg(unix)]
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && let Ok(dir) = fs::File::open(parent)
            {
                let _ = dir.sync_all();
            }
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(error)
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

#[cfg(target_os = "windows")]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let source = source.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let destination = destination.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    // SAFETY: both paths are stable, NUL-terminated UTF-16 buffers for the
    // duration of the call. MoveFileExW provides replace-existing semantics
    // that std::fs::rename intentionally does not provide on Windows.
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn preserve_invalid_file(path: &Path, label: &str) {
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let backup = path.with_extension(format!("invalid-{suffix}-{}", &unique[..8]));
    match fs::rename(path, &backup) {
        Ok(()) => eprintln!(
            "settings: preserved invalid {label} as {}",
            backup.display()
        ),
        Err(error) => eprintln!(
            "settings: could not preserve invalid {label} {}: {error}",
            path.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{AccountPreference, AppConfig, MobileConfig, atomic_write, migrate_display_preferences};
    use crate::domain::{CachedUsage, UsageSnapshot};
    use std::fs;

    #[test]
    fn atomic_write_replaces_content_without_leaving_temp_files() {
        let root = std::env::temp_dir().join(format!("agents-usage-config-{}", uuid::Uuid::new_v4()));
        let path = root.join("config.toml");
        atomic_write(&path, b"first").unwrap();
        atomic_write(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn older_account_settings_default_to_collapsed() {
        let preference: AccountPreference = toml::from_str(
            r#"
home = "/tmp/example"
enabled = true
pin_short = false
"#,
        )
        .unwrap();

        assert!(!preference.expanded);
        assert!(preference.identity_email.is_none());
    }

    #[test]
    fn expanded_account_state_round_trips() {
        let preference = AccountPreference {
            expanded: true,
            ..AccountPreference::default()
        };
        let serialized = toml::to_string(&preference).unwrap();
        let restored: AccountPreference = toml::from_str(&serialized).unwrap();

        assert!(restored.expanded);
    }

    #[test]
    fn older_settings_default_new_display_options_to_off() {
        let config: AppConfig = toml::from_str("schema_version = 1\n").unwrap();
        assert!(!config.blur_names);
        assert!(!config.color_reset_timers);
        assert!(!config.group_cliproxyapi_accounts);
        assert!(config.expanded_cliproxyapi_groups.is_empty());
        assert!(!config.always_show_reset_counter);
        assert!(config.show_banked_resets);
        assert!(config.show_plan_badges);
        assert!(config.show_antigravity_third_party_limits);
        assert_eq!(config.usage_bar_color_mode, super::UsageBarColorMode::Account);
        assert_eq!(config.usage_bar_custom_color, "#27bfce");
    }

    #[test]
    fn legacy_global_five_hour_setting_becomes_a_non_expanding_counter_setting() {
        let mut config: AppConfig = toml::from_str(
            r#"
schema_version = 1
pin_short_global = true

[[accounts]]
home = "/tmp/example"
expanded = true
"#,
        )
        .unwrap();

        assert!(migrate_display_preferences(&mut config));
        assert_eq!(config.schema_version, 3);
        assert!(config.always_show_reset_counter);
        assert!(!config.accounts[0].expanded);
        let encoded = toml::to_string(&config).unwrap();
        assert!(encoded.contains("always_show_reset_counter = true"));
        assert!(!encoded.contains("pin_short_global"));
    }

    #[test]
    fn new_phone_companion_configs_do_not_expose_the_lan_by_default() {
        let mobile = MobileConfig::default();
        assert_eq!(mobile.bind, "127.0.0.1");
        assert!(!mobile.allows_lan());
        assert!(!mobile.allow_banked_reset);
    }

    #[test]
    fn existing_lan_bindings_keep_their_previous_behavior() {
        let mobile: MobileConfig = toml::from_str(
            r#"
enabled = true
bind = "0.0.0.0"
port = 3765
"#,
        )
        .unwrap();

        assert_eq!(mobile.allow_lan, None);
        assert!(mobile.allows_lan());
    }

    #[test]
    fn usage_bar_color_settings_round_trip() {
        let config = AppConfig {
            usage_bar_color_mode: super::UsageBarColorMode::Custom,
            usage_bar_custom_color: "#123abc".into(),
            show_banked_resets: false,
            show_antigravity_third_party_limits: false,
            ..AppConfig::default()
        };
        let encoded = toml::to_string(&config).unwrap();
        let restored: AppConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(restored.usage_bar_color_mode, super::UsageBarColorMode::Custom);
        assert_eq!(restored.usage_bar_custom_color, "#123abc");
        assert!(!restored.show_banked_resets);
        assert!(!restored.show_antigravity_third_party_limits);
        assert_eq!(super::UsageBarColorMode::parse("remaining"), Some(super::UsageBarColorMode::Remaining));
        assert_eq!(super::UsageBarColorMode::parse("invalid"), None);
    }

    #[test]
    fn cliproxyapi_preferences_round_trip() {
        let config = AppConfig {
            group_cliproxyapi_accounts: true,
            expanded_cliproxyapi_groups: vec!["cliproxyapi-group:/fixture".into()],
            ..AppConfig::default()
        };
        let restored: AppConfig = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
        assert!(restored.group_cliproxyapi_accounts);
        assert_eq!(restored.expanded_cliproxyapi_groups, config.expanded_cliproxyapi_groups);
    }

    #[test]
    fn usage_cache_round_trips_without_authentication_data() {
        let cache = vec![CachedUsage {
            provider_id: "openai".into(),
            home: "/tmp/example".into(),
            snapshot: UsageSnapshot {
                quota_identity: None,
                email: Some("cached@example.com".into()),
                plan_type: Some("plus".into()),
                bucket_name: Some("codex".into()),
                windows: Vec::new(),
                reset_available_count: 0,
                reset_credits: Vec::new(),
                fetched_at: None,
            },
        }];
        let encoded = serde_json::to_string(&cache).unwrap();
        let restored: Vec<CachedUsage> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored[0].snapshot.email.as_deref(), Some("cached@example.com"));
        assert_eq!(restored[0].snapshot.plan_type.as_deref(), Some("plus"));
        assert!(!encoded.contains("token"));

        let legacy: UsageSnapshot = serde_json::from_str(
            r#"{"email":"legacy@example.com","bucket_name":"codex","windows":[],"reset_available_count":0,"reset_credits":[]}"#,
        )
        .unwrap();
        assert!(legacy.plan_type.is_none());
    }
}
