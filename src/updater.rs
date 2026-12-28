use crate::config;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASES_API_URL: &str =
    "https://api.github.com/repos/rayan6ms/agents-usage/releases/latest";
const TRUSTED_HOST: &str = "github.com";
const DOWNLOAD_PATH_PREFIX: &str = "/rayan6ms/agents-usage/releases/download/";
const RELEASE_PAGE_PATH_PREFIX: &str = "/rayan6ms/agents-usage/releases/";
pub const DAILY_CHECK_INTERVAL_SECS: i64 = 24 * 60 * 60;
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_METADATA_BYTES: usize = 512 * 1024;
const MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
const UPDATE_CACHE_FILE: &str = "update-check.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub version: String,
    pub release_url: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_sha256: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCache {
    pub checked_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<UpdateInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallMode {
    #[cfg(target_os = "linux")]
    LinuxTarball(PathBuf),
    #[cfg(target_os = "linux")]
    LinuxAppImage(PathBuf),
    #[cfg(target_os = "windows")]
    WindowsPortable(PathBuf),
    #[cfg(target_os = "macos")]
    MacOsApp { bundle_path: PathBuf, exe_path: PathBuf },
    ExternalPackageManager,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    RestartWith(PathBuf),
    OpenedReleasePage,
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    if trimmed.contains('-') || trimmed.contains('+') {
        return None;
    }
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    match (parse_semver(candidate), parse_semver(current)) {
        (Some(next), Some(now)) => next > now,
        _ => false,
    }
}

pub fn should_check_now(cache: Option<&UpdateCache>, now: i64) -> bool {
    let Some(cache) = cache else {
        return true;
    };
    if cache.checked_at <= 0 || cache.checked_at > now.saturating_add(3_600) {
        return true;
    }
    now.saturating_sub(cache.checked_at) >= DAILY_CHECK_INTERVAL_SECS
}

fn cache_path() -> PathBuf {
    config::app_cache_dir().join(UPDATE_CACHE_FILE)
}

pub fn load_cache() -> Option<UpdateCache> {
    load_cache_from(&cache_path())
}

fn load_cache_from(path: &Path) -> Option<UpdateCache> {
    let bytes = fs::read(path).ok()?;
    let mut cache: UpdateCache = serde_json::from_slice(&bytes).ok()?;
    if cache
        .available
        .as_ref()
        .is_some_and(|info| !is_newer_version(&info.version, CURRENT_VERSION))
    {
        cache.available = None;
        let _ = save_cache_to(path, &cache);
    }
    Some(cache)
}

fn save_cache(cache: &UpdateCache) {
    let _ = save_cache_to(&cache_path(), cache);
}

fn save_cache_to(path: &Path, cache: &UpdateCache) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(cache)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    config::atomic_write(path, &bytes)
}

pub fn cached_available_update() -> Option<UpdateInfo> {
    load_cache().and_then(|cache| cache.available)
}

fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(
        ".agents-usage-write-probe-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn is_trusted_github_url(raw: &str, required_path_prefix: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.to_ascii_lowercase().contains("%2e")
        || trimmed.bytes().any(|b| {
            b <= 0x20 || b == 0x7f || matches!(b, b'&' | b'|' | b'^' | b'%' | b'<' | b'>' | b'"' | b'\'' | b'`' | b';')
        })
    {
        return false;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str().is_some_and(|h| h.eq_ignore_ascii_case(TRUSTED_HOST))
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.path().starts_with(required_path_prefix)
}

fn is_trusted_release_url(raw: &str) -> bool {
    is_trusted_github_url(raw, RELEASE_PAGE_PATH_PREFIX)
}

fn is_trusted_download_url(raw: &str) -> bool {
    is_trusted_github_url(raw, DOWNLOAD_PATH_PREFIX)
}

pub fn detect_install_mode() -> InstallMode {
    let Ok(exe) = std::env::current_exe() else {
        return InstallMode::ExternalPackageManager;
    };
    let exe = exe.canonicalize().unwrap_or(exe);

    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("FLATPAK_ID").is_some() || Path::new("/.flatpak-info").exists() {
            return InstallMode::ExternalPackageManager;
        }
        // When launched from an AppImage (including `--appimage-extract-and-run`
        // where `exe` lives in a writable /tmp directory), never fall through to
        // `LinuxTarball` and overwrite an ephemeral extracted binary.
        if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()).map(PathBuf::from) {
            if appimage.is_file() && appimage.parent().is_some_and(dir_is_writable) {
                return InstallMode::LinuxAppImage(appimage);
            }
            return InstallMode::ExternalPackageManager;
        }
        if exe.parent().is_some_and(dir_is_writable) {
            return InstallMode::LinuxTarball(exe);
        }
        InstallMode::ExternalPackageManager
    }

    #[cfg(target_os = "windows")]
    {
        if exe.parent().is_some_and(dir_is_writable) {
            return InstallMode::WindowsPortable(exe);
        }
        InstallMode::ExternalPackageManager
    }

    #[cfg(target_os = "macos")]
    {
        // Expect `<parent>/Agents Usage.app/Contents/MacOS/agents-usage`.
        if let Some(macos_dir) = exe.parent()
            && macos_dir.file_name().and_then(|n| n.to_str()) == Some("MacOS")
            && let Some(contents_dir) = macos_dir.parent()
            && contents_dir.file_name().and_then(|n| n.to_str()) == Some("Contents")
            && let Some(bundle_path) = contents_dir.parent()
            && bundle_path.extension().and_then(|e| e.to_str()) == Some("app")
            && bundle_path.parent().is_some_and(dir_is_writable)
        {
            return InstallMode::MacOsApp {
                bundle_path: bundle_path.to_path_buf(),
                exe_path: exe,
            };
        }
        InstallMode::ExternalPackageManager
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = exe;
        InstallMode::ExternalPackageManager
    }
}

pub fn expected_asset_name(version: &str, mode: &InstallMode) -> Option<String> {
    let arch = std::env::consts::ARCH;
    match mode {
        #[cfg(target_os = "linux")]
        InstallMode::LinuxTarball(_) => Some(format!("agents-usage-{version}-linux-{arch}.tar.gz")),
        #[cfg(target_os = "linux")]
        InstallMode::LinuxAppImage(_) => Some(format!("Agents_Usage-{version}-{arch}.AppImage")),
        #[cfg(target_os = "windows")]
        InstallMode::WindowsPortable(_) => {
            Some(format!("Agents_Usage-{version}-windows-{arch}.zip"))
        }
        #[cfg(target_os = "macos")]
        InstallMode::MacOsApp { .. } => {
            Some(format!("Agents_Usage-{version}-macos-universal.zip"))
        }
        InstallMode::ExternalPackageManager => None,
    }
}

fn parse_sha256_digest(raw: Option<&str>) -> Option<String> {
    let hex = raw?.trim().strip_prefix("sha256:")?;
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

fn parse_release_update(
    bytes: &[u8],
    current_version: &str,
    mode: &InstallMode,
) -> Result<Option<UpdateInfo>, String> {
    let release: GithubRelease =
        serde_json::from_slice(bytes).map_err(|_| "Invalid GitHub release metadata.".to_string())?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let version = release
        .tag_name
        .trim()
        .strip_prefix('v')
        .unwrap_or(release.tag_name.trim())
        .to_string();
    if !is_newer_version(&version, current_version) {
        return Ok(None);
    }
    if !is_trusted_release_url(&release.html_url) {
        return Err("Release URL did not match the official repository.".into());
    }
    let wanted_asset = expected_asset_name(&version, mode);
    let matched_asset = wanted_asset.as_deref().and_then(|wanted| {
        release.assets.iter().find(|asset| {
            asset.name == wanted && is_trusted_download_url(&asset.browser_download_url)
        })
    });
    Ok(Some(UpdateInfo {
        version,
        release_url: release.html_url,
        asset_name: matched_asset.map(|asset| asset.name.clone()),
        asset_url: matched_asset.map(|asset| asset.browser_download_url.clone()),
        asset_sha256: matched_asset.and_then(|asset| parse_sha256_digest(asset.digest.as_deref())),
    }))
}

fn http_client(timeout: Duration) -> Result<Client, String> {
    Client::builder()
        .timeout(timeout)
        .https_only(true)
        .user_agent(concat!("agents-usage/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("Could not initialize update client: {error}"))
}

async fn read_bounded_response(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err("Update payload exceeded the maximum allowed size.".into());
    }
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("Download interrupted: {error}"))?
    {
        if chunk.len() > limit.saturating_sub(data.len()) {
            return Err("Update payload exceeded the maximum allowed size.".into());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

pub async fn check_for_update(force: bool) -> Result<Option<UpdateInfo>, String> {
    let now = chrono::Utc::now().timestamp();
    let cached = load_cache();
    if !force && !should_check_now(cached.as_ref(), now) {
        return Ok(cached.and_then(|entry| entry.available));
    }

    let mode = detect_install_mode();
    let client = http_client(CHECK_TIMEOUT)?;
    let response = client
        .get(RELEASES_API_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| format!("Could not check for updates: {error}"))?
        .error_for_status()
        .map_err(|error| format!("Update check failed: {error}"))?;
    let bytes = read_bounded_response(response, MAX_METADATA_BYTES).await?;
    let available = parse_release_update(&bytes, CURRENT_VERSION, &mode)?;
    save_cache(&UpdateCache {
        checked_at: now,
        available: available.clone(),
    });
    Ok(available)
}

fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(expected_hex) {
        Ok(())
    } else {
        Err("Downloaded update failed SHA-256 verification.".into())
    }
}

pub async fn install_update(info: &UpdateInfo) -> Result<InstallOutcome, String> {
    let mode = detect_install_mode();
    if matches!(mode, InstallMode::ExternalPackageManager) {
        open_release_url(&info.release_url)?;
        return Ok(InstallOutcome::OpenedReleasePage);
    }

    // If the cached UpdateInfo was fetched under a different install format
    // (e.g. switching between AppImage, tarball, or DEB/RPM within 24h), refresh
    // release metadata for the current mode instead of downloading the wrong asset.
    let expected_name = expected_asset_name(&info.version, &mode);
    let effective = if info.asset_name != expected_name {
        match check_for_update(true).await? {
            Some(fresh) => fresh,
            None => return Err("This installation is already up to date.".into()),
        }
    } else {
        info.clone()
    };

    let Some(asset_url) = effective.asset_url.as_deref() else {
        open_release_url(&effective.release_url)?;
        return Ok(InstallOutcome::OpenedReleasePage);
    };
    if !is_trusted_download_url(asset_url) {
        return Err("Refusing to download update from an untrusted URL.".into());
    }
    let Some(expected_sha256) = effective.asset_sha256.as_deref() else {
        return Err("Release asset is missing a verified SHA-256 digest.".into());
    };

    let client = http_client(DOWNLOAD_TIMEOUT)?;
    let response = client
        .get(asset_url)
        .send()
        .await
        .map_err(|error| format!("Could not download update: {error}"))?
        .error_for_status()
        .map_err(|error| format!("Update download failed: {error}"))?;
    let payload = read_bounded_response(response, MAX_DOWNLOAD_BYTES).await?;
    verify_sha256(&payload, expected_sha256)?;

    let restart_exe = apply_payload(&payload, &mode)?;
    save_cache(&UpdateCache {
        checked_at: chrono::Utc::now().timestamp(),
        available: None,
    });
    Ok(InstallOutcome::RestartWith(restart_exe))
}

fn apply_payload(payload: &[u8], mode: &InstallMode) -> Result<PathBuf, String> {
    match mode {
        #[cfg(target_os = "linux")]
        InstallMode::LinuxTarball(exe_path) => install_linux_tarball(payload, exe_path),
        #[cfg(target_os = "linux")]
        InstallMode::LinuxAppImage(appimage_path) => install_linux_appimage(payload, appimage_path),
        #[cfg(target_os = "windows")]
        InstallMode::WindowsPortable(exe_path) => install_windows_portable(payload, exe_path),
        #[cfg(target_os = "macos")]
        InstallMode::MacOsApp {
            bundle_path,
            exe_path,
        } => install_macos_app(payload, bundle_path, exe_path),
        InstallMode::ExternalPackageManager => {
            Err("This installation is managed externally.".into())
        }
    }
}

#[cfg(target_os = "linux")]
fn write_executable_atomically(target: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    if bytes.len() < 4 || &bytes[0..4] != b"\x7fELF" {
        return Err("Downloaded Linux update is not a valid ELF executable.".into());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "Target executable has no parent directory.".to_string())?;
    let temp = parent.join(format!(
        ".agents-usage-update-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let write_res = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o755))?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(format!("Could not stage updated binary: {error}"));
    }
    if let Err(error) = fs::rename(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(format!("Could not replace binary: {error}"));
    }
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_linux_appimage(payload: &[u8], appimage_path: &Path) -> Result<PathBuf, String> {
    write_executable_atomically(appimage_path, payload)?;
    Ok(appimage_path.to_path_buf())
}

#[cfg(target_os = "linux")]
fn install_linux_tarball(payload: &[u8], exe_path: &Path) -> Result<PathBuf, String> {
    use flate2::read::GzDecoder;
    use std::io::Read as _;
    use tar::Archive;

    let mut archive = Archive::new(GzDecoder::new(payload));
    let mut binary_bytes: Option<Vec<u8>> = None;
    let mut extension_files: Vec<(PathBuf, Vec<u8>)> = Vec::new();

    let entries = archive
        .entries()
        .map_err(|error| format!("Could not read update archive: {error}"))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("Corrupted entry in update archive: {error}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|error| format!("Invalid path in update archive: {error}"))?
            .into_owned();
        if path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("Update archive contained an unsafe path.".into());
        }
        let parts: Vec<&str> = path
            .iter()
            .filter_map(|part| part.to_str())
            .collect();
        if parts.len() == 3 && parts[1] == "bin" && parts[2] == "agents-usage" {
            let mut buf = Vec::new();
            entry
                .take(MAX_DOWNLOAD_BYTES as u64 + 1)
                .read_to_end(&mut buf)
                .map_err(|error| format!("Could not extract updated binary: {error}"))?;
            if buf.len() > MAX_DOWNLOAD_BYTES {
                return Err("Extracted binary exceeded size limit.".into());
            }
            binary_bytes = Some(buf);
        } else if parts.len() >= 6
            && parts[1] == "share"
            && parts[2] == "gnome-shell"
            && parts[3] == "extensions"
            && parts[4] == "agents-usage@local"
            && parts[5..].iter().all(|part| !part.is_empty() && !part.contains('/') && *part != "." && *part != "..")
        {
            let mut rel = PathBuf::new();
            for part in &parts[5..] {
                rel.push(part);
            }
            let mut buf = Vec::new();
            entry
                .take(512 * 1024 + 1)
                .read_to_end(&mut buf)
                .map_err(|error| format!("Could not extract extension file: {error}"))?;
            if buf.len() <= 512 * 1024 {
                extension_files.push((rel, buf));
            }
        }
    }

    let binary_bytes = binary_bytes
        .ok_or_else(|| "Update archive did not contain bin/agents-usage.".to_string())?;
    write_executable_atomically(exe_path, &binary_bytes)?;
    update_gnome_extension_if_installed(&extension_files);
    Ok(exe_path.to_path_buf())
}

#[cfg(target_os = "linux")]
fn update_gnome_extension_if_installed(files: &[(PathBuf, Vec<u8>)]) {
    let Some(home) = crate::discovery::user_home() else {
        return;
    };
    let ext_root = home
        .join(".local")
        .join("share")
        .join("gnome-shell")
        .join("extensions");
    let target = ext_root.join("agents-usage@local");
    let existing_meta = target.join("metadata.json");
    if !existing_meta.is_file() {
        return;
    }
    let Some((_, new_meta_bytes)) = files.iter().find(|(rel, _)| rel == Path::new("metadata.json")) else {
        return;
    };
    let extract_version = |bytes: &[u8]| -> Option<u64> {
        serde_json::from_slice::<serde_json::Value>(bytes)
            .ok()?
            .get("version")?
            .as_u64()
    };
    let old_version = fs::read(&existing_meta)
        .ok()
        .and_then(|bytes| extract_version(&bytes));
    let new_version = extract_version(new_meta_bytes);
    if old_version.is_none() || new_version.is_none() || old_version == new_version {
        return;
    }

    let suffix = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4());
    let stage = ext_root.join(format!(".agents-usage@local.stage-{suffix}"));
    let previous = ext_root.join(format!(".agents-usage@local.previous-{suffix}"));
    if fs::create_dir_all(&stage).is_err() {
        return;
    }
    for (rel, bytes) in files {
        let dest = stage.join(rel);
        if let Some(parent) = dest.parent()
            && fs::create_dir_all(parent).is_err()
        {
            let _ = fs::remove_dir_all(&stage);
            return;
        }
        if fs::write(&dest, bytes).is_err() {
            let _ = fs::remove_dir_all(&stage);
            return;
        }
    }
    if fs::rename(&target, &previous).is_ok() {
        if fs::rename(&stage, &target).is_ok() {
            let _ = fs::remove_dir_all(&previous);
        } else {
            let _ = fs::rename(&previous, &target);
            let _ = fs::remove_dir_all(&stage);
        }
    } else {
        let _ = fs::remove_dir_all(&stage);
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
struct StageDirGuard(PathBuf);

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl Drop for StageDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "windows")]
fn windows_system32_binary(name: &str) -> PathBuf {
    std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
        .join(name)
}

#[cfg(target_os = "windows")]
fn install_windows_portable(payload: &[u8], exe_path: &Path) -> Result<PathBuf, String> {
    use std::os::windows::process::CommandExt as _;
    let parent = exe_path
        .parent()
        .ok_or_else(|| "Target executable has no parent directory.".to_string())?;
    let stage = std::env::temp_dir().join(format!("agents-usage-update-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&stage).map_err(|e| format!("Could not create staging dir: {e}"))?;
    let _stage_guard = StageDirGuard(stage.clone());
    let zip_path = stage.join("update.zip");
    fs::write(&zip_path, payload).map_err(|e| format!("Could not write update archive: {e}"))?;
    let extract_dir = stage.join("extracted");
    fs::create_dir_all(&extract_dir).map_err(|e| format!("Could not create extract dir: {e}"))?;

    let tar_exe = windows_system32_binary("tar.exe");
    let status = std::process::Command::new(&tar_exe)
        .args(["-xf"])
        .arg(&zip_path)
        .arg("-C")
        .arg(&extract_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0800_0000)
        .status()
        .map_err(|e| format!("Could not extract Windows update archive: {e}"))?;
    if !status.success() {
        return Err("Could not unpack Windows update archive.".into());
    }

    let extracted_exe = extract_dir.join("agents-usage.exe");
    let header = fs::read(&extracted_exe)
        .map_err(|_| "Windows update archive is missing agents-usage.exe.".to_string())?;
    if header.len() < 2 || &header[0..2] != b"MZ" {
        return Err("Extracted Windows update is not a valid executable.".into());
    }

    let staged_exe = parent.join(format!("agents-usage.exe.new-{}", std::process::id()));
    let backup_exe = exe_path.with_extension("exe.old");
    let _ = fs::remove_file(&backup_exe);
    if let Err(error) = fs::write(&staged_exe, &header) {
        return Err(format!("Could not stage updated executable: {error}"));
    }

    if let Err(error) = fs::rename(exe_path, &backup_exe) {
        let _ = fs::remove_file(&staged_exe);
        return Err(format!("Could not prepare executable swap: {error}"));
    }
    if let Err(error) = fs::rename(&staged_exe, exe_path) {
        let _ = fs::rename(&backup_exe, exe_path);
        let _ = fs::remove_file(&staged_exe);
        return Err(format!("Could not install updated executable: {error}"));
    }
    Ok(exe_path.to_path_buf())
}

#[cfg(target_os = "macos")]
fn install_macos_app(
    payload: &[u8],
    bundle_path: &Path,
    exe_path: &Path,
) -> Result<PathBuf, String> {
    let parent = bundle_path
        .parent()
        .ok_or_else(|| "App bundle has no parent directory.".to_string())?;
    let stage = parent.join(format!(
        ".agents-usage-update-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&stage).map_err(|e| format!("Could not create staging dir: {e}"))?;
    let _stage_guard = StageDirGuard(stage.clone());
    let zip_path = stage.join("update.zip");
    fs::write(&zip_path, payload).map_err(|e| format!("Could not write update archive: {e}"))?;

    let status = std::process::Command::new("ditto")
        .args(["-x", "-k"])
        .arg(&zip_path)
        .arg(&stage)
        .status()
        .map_err(|e| format!("Could not extract macOS update archive: {e}"))?;
    if !status.success() {
        return Err("Could not unpack macOS update archive.".into());
    }

    let extracted_app = stage.join("Agents Usage.app");
    let extracted_exe = extracted_app.join("Contents/MacOS/agents-usage");
    if !extracted_exe.is_file() {
        return Err("macOS update archive is missing Agents Usage.app.".into());
    }

    let backup_app = parent.join(format!(
        ".agents-usage-previous-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    if let Err(error) = fs::rename(bundle_path, &backup_app) {
        return Err(format!("Could not replace Agents Usage.app: {error}"));
    }
    if let Err(error) = fs::rename(&extracted_app, bundle_path) {
        let _ = fs::rename(&backup_app, bundle_path);
        return Err(format!("Could not move updated app bundle into place: {error}"));
    }
    let _ = fs::remove_dir_all(&backup_app);
    Ok(exe_path.to_path_buf())
}

fn open_release_url(url: &str) -> Result<(), String> {
    if !is_trusted_release_url(url) {
        return Err("Release URL did not match the official repository.".into());
    }
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        use std::os::windows::process::CommandExt as _;
        let mut c = std::process::Command::new(windows_system32_binary("rundll32.exe"));
        c.args(["url.dll,FileProtocolHandler", url]);
        c.creation_flags(0x0800_0000);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not open release page: {error}"))
}

pub fn cleanup_old_binary() {
    #[cfg(target_os = "windows")]
    if let Ok(exe) = std::env::current_exe() {
        let backup = exe.with_extension("exe.old");
        if backup.exists() {
            for _ in 0..5 {
                if fs::remove_file(&backup).is_ok() || !backup.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

pub fn restart_into(exe: &Path) {
    eprintln!("updater: restarting into {}", exe.display());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let error = std::process::Command::new(exe).arg("--open").exec();
        eprintln!("updater: exec restart failed: {error}");
    }
    #[cfg(target_os = "windows")]
    {
        if let Err(error) = std::process::Command::new(exe).arg("--open").spawn() {
            eprintln!("updater: spawn restart failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn semver_comparison_handles_tags_and_prereleases() {
        assert!(is_newer_version("0.5.11", "0.5.10"));
        assert!(is_newer_version("v0.6.0", "0.5.10"));
        assert!(is_newer_version("1.0.0", "0.9.99"));
        assert!(!is_newer_version("0.5.10", "0.5.10"));
        assert!(!is_newer_version("0.5.9", "0.5.10"));
        assert!(!is_newer_version("0.5.11-rc.1", "0.5.10"));
        assert!(!is_newer_version("invalid", "0.5.10"));
    }

    #[test]
    fn daily_check_runs_at_most_once_every_24_hours() {
        let now = 1_800_000_000;
        assert!(should_check_now(None, now));
        assert!(!should_check_now(
            Some(&UpdateCache {
                checked_at: now - 10,
                available: None,
            }),
            now
        ));
        assert!(!should_check_now(
            Some(&UpdateCache {
                checked_at: now - DAILY_CHECK_INTERVAL_SECS + 1,
                available: None,
            }),
            now
        ));
        assert!(should_check_now(
            Some(&UpdateCache {
                checked_at: now - DAILY_CHECK_INTERVAL_SECS,
                available: None,
            }),
            now
        ));
        assert!(should_check_now(
            Some(&UpdateCache {
                checked_at: now + 7_200,
                available: None,
            }),
            now
        ));
    }

    #[test]
    fn release_parser_picks_matching_asset_and_validates_urls_and_digest() {
        let digest = "a".repeat(64);
        let arch = std::env::consts::ARCH;
        let mode = {
            #[cfg(target_os = "linux")]
            {
                InstallMode::LinuxTarball(PathBuf::from("/tmp/agents-usage"))
            }
            #[cfg(target_os = "windows")]
            {
                InstallMode::WindowsPortable(PathBuf::from("C:\\agents-usage.exe"))
            }
            #[cfg(target_os = "macos")]
            {
                InstallMode::MacOsApp {
                    bundle_path: PathBuf::from("/Applications/Agents Usage.app"),
                    exe_path: PathBuf::from("/Applications/Agents Usage.app/Contents/MacOS/agents-usage"),
                }
            }
        };
        let asset_name = expected_asset_name("0.6.0", &mode).unwrap();
        let payload = json!({
            "tag_name": "v0.6.0",
            "html_url": "https://github.com/rayan6ms/agents-usage/releases/tag/v0.6.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": asset_name,
                    "browser_download_url": format!("https://github.com/rayan6ms/agents-usage/releases/download/v0.6.0/{asset_name}"),
                    "digest": format!("sha256:{digest}")
                },
                {
                    "name": format!("agents-usage-0.6.0-1.{arch}.rpm"),
                    "browser_download_url": "https://github.com/rayan6ms/agents-usage/releases/download/v0.6.0/other.rpm",
                    "digest": format!("sha256:{digest}")
                }
            ]
        });
        let info = parse_release_update(payload.to_string().as_bytes(), "0.5.10", &mode)
            .unwrap()
            .unwrap();
        assert_eq!(info.version, "0.6.0");
        assert_eq!(info.asset_name.as_deref(), Some(asset_name.as_str()));
        assert_eq!(info.asset_sha256.as_deref(), Some(digest.as_str()));

        // Same or older version yields None.
        assert!(
            parse_release_update(payload.to_string().as_bytes(), "0.6.0", &mode)
                .unwrap()
                .is_none()
        );

        // Untrusted release URL is rejected.
        let spoofed = json!({
            "tag_name": "v0.6.0",
            "html_url": "https://evil.example/releases/tag/v0.6.0",
            "assets": []
        });
        assert!(parse_release_update(spoofed.to_string().as_bytes(), "0.5.10", &mode).is_err());

        // Path traversal and shell metacharacters in release/download URLs are rejected.
        assert!(!is_trusted_release_url(
            "https://github.com/rayan6ms/agents-usage/releases/../../other/repo/releases/tag/v1"
        ));
        assert!(!is_trusted_release_url(
            "https://github.com/rayan6ms/agents-usage/releases/tag/v0.6.0&calc.exe"
        ));
        assert!(!is_trusted_download_url(
            "https://github.com/rayan6ms/agents-usage/releases/download/../../evil/repo/releases/download/v1/x"
        ));
        assert!(is_trusted_release_url(
            "https://github.com/rayan6ms/agents-usage/releases/tag/v0.6.0"
        ));
    }

    #[test]
    fn sha256_verification_accepts_matching_and_rejects_mismatched_payloads() {
        let data = b"agents-usage-binary-payload";
        let expected = format!("{:x}", Sha256::digest(data));
        assert!(verify_sha256(data, &expected).is_ok());
        assert!(verify_sha256(b"tampered", &expected).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_tarball_installer_replaces_binary_atomically_and_validates_elf() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::os::unix::fs::PermissionsExt as _;

        let root = std::env::temp_dir().join(format!("agents-usage-upd-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let target = root.join("agents-usage");
        fs::write(&target, b"\x7fELF-old-binary").unwrap();

        let make_tarball = |entry_path: &str, content: &[u8]| -> Vec<u8> {
            let encoder = GzEncoder::new(Vec::new(), Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, entry_path, content).unwrap();
            builder.into_inner().unwrap().finish().unwrap()
        };

        // Valid ELF replacement succeeds and sets executable bit.
        let valid_tar = make_tarball(
            "agents-usage-0.6.0-linux-x86_64/bin/agents-usage",
            b"\x7fELF-new-binary",
        );
        let installed = install_linux_tarball(&valid_tar, &target).unwrap();
        assert_eq!(installed, target);
        assert_eq!(fs::read(&target).unwrap(), b"\x7fELF-new-binary");
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o111, 0o111);

        // Non-ELF payload is rejected and leaves existing binary untouched.
        let bad_tar = make_tarball(
            "agents-usage-0.6.0-linux-x86_64/bin/agents-usage",
            b"not-an-elf-binary",
        );
        assert!(install_linux_tarball(&bad_tar, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"\x7fELF-new-binary");

        fs::remove_dir_all(root).unwrap();
    }
}
