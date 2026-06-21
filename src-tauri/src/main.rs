// Prevents additional console window on Windows in release
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use base64::{engine::general_purpose, Engine as _};
use futures::future::join_all;
use keyring::Entry;
use local_ip_address::local_ip;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_store::StoreExt;

// ── Tray icons (embedded at compile time) ────────────────────────────────────

const TRAY_ICON_ON: &[u8] = include_bytes!("../icons/tray-on-32.png");
const TRAY_ICON_OFF: &[u8] = include_bytes!("../icons/tray-off-32.png");

// ── RwLock helper trait ──────────────────────────────────────────────────────

trait RwLockExt<T> {
    fn read_safe(&self) -> std::sync::RwLockReadGuard<'_, T>;
    fn write_safe(&self) -> std::sync::RwLockWriteGuard<'_, T>;
}

impl<T> RwLockExt<T> for std::sync::RwLock<T> {
    fn read_safe(&self) -> std::sync::RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }
    fn write_safe(&self) -> std::sync::RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| e.into_inner())
    }
}

struct TrayState(tauri::tray::TrayIcon);

fn update_tray_icon(app: &AppHandle, any_enabled: bool) {
    let bytes = if any_enabled {
        TRAY_ICON_ON
    } else {
        TRAY_ICON_OFF
    };
    if let Ok(icon) = tauri::image::Image::from_bytes(bytes) {
        let tray = app.state::<TrayState>();
        let _ = tray.0.set_icon(Some(icon));
    }
}

// ── Startup logging ──────────────────────────────────────────────────────────

fn log_path() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var("APPDATA").ok().map(|appdata| {
            std::path::PathBuf::from(appdata)
                .join("VPN Toggle")
                .join("app.log")
        })
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var("HOME").ok().map(|home| {
            std::path::PathBuf::from(home)
                .join("Library")
                .join("Logs")
                .join("VPN Toggle")
                .join("app.log")
        })
    }
    #[cfg(target_os = "linux")]
    {
        let base = std::env::var("XDG_STATE_HOME")
            .ok()
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|home| std::path::PathBuf::from(home).join(".local").join("state"))
            });
        base.map(|b| b.join("VPN Toggle").join("app.log"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

const LOG_MAX_BYTES: u64 = 1_000_000; // 1 MB — rotate when exceeded

fn write_log(msg: &str) {
    use std::io::Write;
    if let Some(path) = log_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Rotate: if log exceeds 1 MB, rename to app.log.1 and start fresh.
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() >= LOG_MAX_BYTES {
                let backup = path.with_extension("log.1");
                let _ = std::fs::rename(&path, &backup);
            }
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(file, "[{}] {}", ts, msg);
        }
    }
}

fn setup_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        write_log(&format!("[PANIC] {}", info));
    }));
}

// ── Constants ────────────────────────────────────────────────────────────────

const STORE_KEY: &str = "settings";
const REQUEST_TIMEOUT_SECS: u64 = 10;

// ── Data types ───────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
struct VpnGateway {
    display_name: String,
    gateway_name: String, // OPNsense gateway name for status checks (e.g. WAN_VPN)
    #[serde(default)]
    alias_name: String, // Firewall alias name for toggle — serde(default) handles schema upgrades
    #[serde(default)]
    id: String, // Stable client-side ID for React key — not used by backend logic
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Settings {
    base_url: String,
    gateways: Vec<VpnGateway>,
    #[serde(default = "default_verify_tls")]
    verify_tls: bool,
    #[serde(default)]
    interface_ip: String,
}

fn default_verify_tls() -> bool {
    false
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            base_url: "https://10.0.0.1:444".to_string(),
            gateways: Vec::new(),
            verify_tls: false,
            interface_ip: String::new(),
        }
    }
}

#[derive(Debug, Serialize)]
struct VpnStatus {
    gateway_name: String,
    alias_name: String,
    display_name: String,
    enabled: bool,          // device IP is in the alias
    online: bool,           // OPNsense gateway is up (not offline)
    gateway_status: String, // raw status: "online", "latency", "offline", etc.
    rtt: Option<String>,    // round-trip time (e.g. "12.3 ms")
    rttd: Option<String>,   // RTT deviation
    loss: Option<String>,   // packet loss (e.g. "0.0 %")
    error: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
struct GatewayItem {
    name: String,
    status: String,
    #[serde(rename = "delay")]
    rtt: Option<String>,
    #[serde(rename = "stddev")]
    rttd: Option<String>,
    loss: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GatewayStatusResponse {
    items: Vec<GatewayItem>,
}

// ── App state ────────────────────────────────────────────────────────────────

struct AppState {
    settings: RwLock<Settings>,
    client: reqwest::Client, // TLS verification disabled (default, self-signed compat)
    client_verified: reqwest::Client, // TLS verification enabled
    /// Cached credentials loaded from OS keyring at startup.
    /// Updated on save_credentials / cleared on delete_credentials.
    /// Avoids hitting the keyring on every API call (important on Linux).
    credentials: RwLock<Option<(String, String)>>,
    /// Last known enabled state per alias — used for accurate aggregate tray icon
    /// when a single gateway is toggled.
    alias_states: RwLock<HashMap<String, bool>>,
    toggle_lock: tokio::sync::Mutex<()>,
}

fn make_unverified_client() -> reqwest::Client {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .build()
        .expect("Failed to build unverified HTTP client")
}

fn make_verified_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .build()
        .expect("Failed to build verified HTTP client")
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Lock the settings mutex, recovering from poisoning.
fn lock_settings(state: &State<'_, AppState>) -> Settings {
    state.settings.read_safe().clone()
}

/// Map a keyring result to an `Option`, distinguishing "not set" from a real failure.
///
/// `NoEntry` (the credential simply isn't stored) returns `None` silently — that's the normal
/// first-run state. Any other error (backend unavailable, keyring locked, etc.) is logged before
/// returning `None`, so a missing-credentials state and a broken-keyring state are no longer
/// conflated. `keyring::Error` is `#[non_exhaustive]`, so the catch-all arm is required.
fn keyring_ok<T>(result: std::result::Result<T, keyring::Error>) -> Option<T> {
    match result {
        Ok(v) => Some(v),
        Err(keyring::Error::NoEntry) => None,
        Err(e) => {
            write_log(&format!(
                "Keyring: backend error reading credentials: {}",
                e
            ));
            None
        }
    }
}

/// Load credentials from OS keyring.
///
/// Returns `None` if either credential is not set (`NoEntry`), logging nothing in that case.
/// Returns `None` and logs an error if the keyring backend is unavailable, locked, or otherwise
/// returns an unexpected error — so the caller can assume any log line has already been written.
fn load_credentials_from_keyring() -> Option<(String, String)> {
    // `Entry::new` only constructs the handle and never yields `NoEntry`; `keyring_ok` still
    // covers that variant for completeness since the error type is non-exhaustive.
    let api_key_entry = keyring_ok(Entry::new("vpn-toggle", "api_key"))?;
    let api_secret_entry = keyring_ok(Entry::new("vpn-toggle", "api_secret"))?;

    let api_key = keyring_ok(api_key_entry.get_password())?;
    let api_secret = keyring_ok(api_secret_entry.get_password())?;

    Some((api_key, api_secret))
}

fn auth_header(api_key: &str, api_secret: &str) -> String {
    format!(
        "Basic {}",
        general_purpose::STANDARD.encode(format!("{}:{}", api_key, api_secret))
    )
}

fn host_from_url(url: &str) -> Option<String> {
    let stripped = url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let host_port = stripped.split('/').next().unwrap_or("");
    let host = if host_port.starts_with('[') {
        // IPv6 literal: [::1]:444 — extract between brackets
        host_port
            .find(']')
            .map(|i| &host_port[1..i])
            .unwrap_or("")
            .trim()
    } else {
        host_port.split(':').next().unwrap_or("").trim()
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

fn get_local_ip_for(settings: &Settings) -> Result<String, String> {
    let override_ip = settings.interface_ip.trim();
    if !override_ip.is_empty() {
        return Ok(override_ip.to_string());
    }
    if let Some(host) = host_from_url(&settings.base_url) {
        let probe = format!("{}:80", host);
        if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if socket.connect(probe.as_str()).is_ok() {
                if let Ok(local_addr) = socket.local_addr() {
                    return Ok(local_addr.ip().to_string());
                }
            }
        }
    }
    local_ip()
        .map(|ip| ip.to_string())
        .map_err(|e| format!("Failed to detect local IP: {}", e))
}

fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

fn pick_client<'a>(state: &'a AppState, settings: &Settings) -> &'a reqwest::Client {
    if settings.verify_tls {
        &state.client_verified
    } else {
        &state.client
    }
}

fn load_settings_from_store(app: &AppHandle) -> Settings {
    match app.store(".vpn-toggle.dat") {
        Ok(s) => {
            if let Some(val) = s.get(STORE_KEY) {
                serde_json::from_value(val).unwrap_or_default()
            } else {
                Settings::default()
            }
        }
        Err(e) => {
            write_log(&format!("Failed to open settings store: {}", e));
            Settings::default()
        }
    }
}

fn persist_settings(app: &AppHandle, settings: &Settings) -> Result<(), String> {
    let store = app
        .store(".vpn-toggle.dat")
        .map_err(|e| format!("Store error: {}", e))?;
    store.set(
        STORE_KEY,
        serde_json::to_value(settings).map_err(|e| e.to_string())?,
    );
    store
        .save()
        .map_err(|e| format!("Failed to save store: {}", e))?;
    Ok(())
}

// ── OPNsense API helpers ─────────────────────────────────────────────────────

/// Check if the device's local IP is in the firewall alias.
/// Uses GET /api/firewall/alias_util/list/{alias} — returns JSON with "rows" array.
/// `local_ip` is passed in to avoid redundant system calls when checking multiple gateways.
async fn fetch_alias_enabled(
    alias_name: &str,
    local_ip: &str,
    settings: &Settings,
    api_key: &str,
    api_secret: &str,
    client: &reqwest::Client,
) -> Result<bool, String> {
    if api_key.is_empty() || api_secret.is_empty() {
        return Err("API credentials not configured".to_string());
    }

    let url = format!(
        "{}/api/firewall/alias_util/list/{}",
        settings.base_url, alias_name
    );

    let response = client
        .get(&url)
        .header("Authorization", auth_header(api_key, api_secret))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Connection to OPNsense timed out".to_string()
            } else {
                format!("Alias API request failed: {}", e)
            }
        })?;

    let http_status = response.status();
    let text = response.text().await.unwrap_or_default();

    if !http_status.is_success() {
        return Err(format!("Alias API error ({}): {}", http_status, text));
    }

    // Response: {"rows":[{"ip":"10.0.0.16","..."},...],"total":1}
    // Fall back to plain-text line scan if JSON parsing fails (older OPNsense).
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
        if let Some(rows) = json.get("rows").and_then(|v| v.as_array()) {
            return Ok(rows.iter().any(|row| {
                row.get("ip")
                    .and_then(|v| v.as_str())
                    .map(|ip| ip.trim() == local_ip)
                    .unwrap_or(false)
                    || row.as_str().map(|s| s.trim() == local_ip).unwrap_or(false)
            }));
        }
    }
    // Plain-text fallback
    Ok(text.lines().any(|line| line.trim() == local_ip))
}

#[derive(Debug)]
struct GatewayInfo {
    online: bool,
    status: String,
    rtt: Option<String>,
    rttd: Option<String>,
    loss: Option<String>,
}

/// Fetch the raw gateway status JSON from OPNsense once.
/// Returns the parsed "items" array, or an error string.
async fn fetch_all_gateway_statuses(
    settings: &Settings,
    api_key: &str,
    api_secret: &str,
    client: &reqwest::Client,
) -> Result<Vec<GatewayItem>, String> {
    if api_key.is_empty() || api_secret.is_empty() {
        return Err("API credentials not configured".to_string());
    }

    let url = format!("{}/api/routes/gateway/status", settings.base_url);

    let response = client
        .get(&url)
        .header("Authorization", auth_header(api_key, api_secret))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Connection to OPNsense timed out".to_string()
            } else {
                format!("Gateway status API request failed: {}", e)
            }
        })?;

    let http_status = response.status();
    if !http_status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(format!(
            "Gateway status API error ({}): {}",
            http_status, text
        ));
    }

    let resp: GatewayStatusResponse = response
        .json()
        .await
        .map_err(|e| format!("Failed to parse gateway status response: {}", e))?;
    Ok(resp.items)
}

/// Look up a single gateway by name from a pre-fetched items list.
/// Pure synchronous lookup — no I/O. Gateway list is fetched once per cycle
/// by fetch_all_gateway_statuses and shared across all gateways.
fn lookup_gateway_info(
    gateway_name: &str,
    items_result: &Result<Vec<GatewayItem>, String>,
) -> Result<GatewayInfo, String> {
    let items = items_result.as_ref().map_err(|e| e.clone())?;
    for item in items {
        if item.name == gateway_name {
            let is_online = !matches!(item.status.as_str(), "offline" | "down" | "force_down");
            if !is_online || item.status == "latency" {
                write_log(&format!(
                    "Gateway '{}' status='{}' online={} rtt={:?} loss={:?}",
                    gateway_name, item.status, is_online, item.rtt, item.loss
                ));
            }
            return Ok(GatewayInfo {
                online: is_online,
                status: item.status.clone(),
                rtt: item.rtt.clone(),
                rttd: item.rttd.clone(),
                loss: item.loss.clone(),
            });
        }
    }
    let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
    let msg = format!(
        "Gateway '{}' not found. Available: [{}]",
        gateway_name,
        names.join(", ")
    );
    write_log(&msg);
    Err(msg)
}

// ── OPNsense alias reconfigure helper ────────────────────────────────────────

/// POST /api/firewall/alias/reconfigure — applies pending alias changes to the running ruleset.
/// OPNsense requires Content-Length to be set explicitly (returns 411 otherwise).
async fn call_reconfigure(
    base_url: &str,
    auth: &str,
    client: &reqwest::Client,
) -> Result<(), String> {
    let url = format!("{}/api/firewall/alias/reconfigure", base_url);
    let response = client
        .post(&url)
        .header("Authorization", auth)
        .header("Content-Length", "0")
        .body("")
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Alias updated but reconfigure timed out — changes may not be applied yet"
                    .to_string()
            } else {
                format!("Reconfigure request failed: {}", e)
            }
        })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("Failed to reconfigure firewall: {}", text));
    }
    // OPNsense may return 200 with {"status":"failed"} for application-level errors
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
        if json.get("status").and_then(|v| v.as_str()) == Some("failed") {
            let detail = json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error")
                .to_string();
            return Err(format!("Firewall reconfigure failed: {}", detail));
        }
    }
    Ok(())
}

// ── Tauri commands ────────────────────────────────────────────────────────────

#[tauri::command]
async fn save_credentials(
    api_key: String,
    api_secret: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if api_key.trim().is_empty() {
        return Err("API key cannot be empty".to_string());
    }
    if api_secret.trim().is_empty() {
        return Err("API secret cannot be empty".to_string());
    }

    let api_key_entry = Entry::new("vpn-toggle", "api_key")
        .map_err(|e| format!("Failed to create keyring entry for api_key: {}", e))?;
    let api_secret_entry = Entry::new("vpn-toggle", "api_secret")
        .map_err(|e| format!("Failed to create keyring entry for api_secret: {}", e))?;

    // Read existing values before overwriting so we can restore them if the second write fails.
    let old_api_secret = api_secret_entry.get_password().ok();
    let old_api_key = api_key_entry.get_password().ok();

    api_secret_entry.set_password(&api_secret).map_err(|e| {
        write_log(&format!("Keyring: failed to write api_secret: {}", e));
        format!("Failed to save api_secret to keyring: {}", e)
    })?;

    api_key_entry.set_password(&api_key).map_err(|e| {
        write_log(&format!(
            "Keyring: failed to write api_key, restoring previous state: {}",
            e
        ));
        // Restore api_secret to its previous state rather than deleting it.
        match &old_api_secret {
            Some(old) => {
                let _ = api_secret_entry.set_password(old);
            }
            None => {
                let _ = api_secret_entry.delete_credential();
            }
        }
        format!("Failed to save api_key to keyring: {}", e)
    })?;

    // Verify both values round-trip correctly to catch silent keyring failures.
    let saved_key = api_key_entry.get_password().ok();
    let saved_secret = api_secret_entry.get_password().ok();
    if saved_key.as_deref() != Some(&api_key) || saved_secret.as_deref() != Some(&api_secret) {
        write_log("Keyring: post-save verification failed — restoring previous credentials");
        // Restore previous state
        match &old_api_key {
            Some(old) => {
                let _ = api_key_entry.set_password(old);
            }
            None => {
                let _ = api_key_entry.delete_credential();
            }
        }
        match &old_api_secret {
            Some(old) => {
                let _ = api_secret_entry.set_password(old);
            }
            None => {
                let _ = api_secret_entry.delete_credential();
            }
        }
        return Err(
            "Credentials could not be verified after saving. Please try again.".to_string(),
        );
    }

    *state.credentials.write_safe() = Some((api_key, api_secret));
    Ok(())
}

#[tauri::command]
async fn load_credentials(state: State<'_, AppState>) -> Result<Option<(String, String)>, String> {
    Ok(state.credentials.read_safe().clone())
}

#[tauri::command]
async fn delete_credentials(state: State<'_, AppState>) -> Result<(), String> {
    let api_key_entry = Entry::new("vpn-toggle", "api_key")
        .map_err(|e| format!("Failed to create keyring entry for api_key: {}", e))?;
    let api_secret_entry = Entry::new("vpn-toggle", "api_secret")
        .map_err(|e| format!("Failed to create keyring entry for api_secret: {}", e))?;

    // Attempt keyring deletions before clearing in-memory cache.
    let key_result = api_key_entry.delete_credential();
    let secret_result = api_secret_entry.delete_credential();

    let mut errors: Vec<String> = Vec::new();
    if let Err(e) = &key_result {
        if !matches!(e, keyring::Error::NoEntry) {
            errors.push(format!("api_key: {}", e));
            write_log(&format!(
                "delete_credentials: failed to delete api_key from keyring: {}",
                e
            ));
        }
    }
    if let Err(e) = &secret_result {
        if !matches!(e, keyring::Error::NoEntry) {
            errors.push(format!("api_secret: {}", e));
            write_log(&format!(
                "delete_credentials: failed to delete api_secret from keyring: {}",
                e
            ));
        }
    }

    if !errors.is_empty() {
        return Err(format!(
            "Failed to delete credentials from keyring: {}. Credentials may still exist on this device.",
            errors.join("; ")
        ));
    }

    *state.credentials.write_safe() = None;
    Ok(())
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> Result<Settings, String> {
    Ok(lock_settings(&state))
}

#[tauri::command]
async fn save_settings(
    settings: Settings,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    let normalized = Settings {
        base_url: normalize_url(&settings.base_url),
        ..settings
    };

    // Validate alias names server-side (defense in depth against direct IPC calls).
    for gw in &normalized.gateways {
        if !gw.alias_name.is_empty() {
            let valid = gw
                .alias_name
                .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && gw
                    .alias_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                && gw.alias_name.len() <= 32;
            if !valid {
                return Err(format!(
                    "Invalid alias name '{}': must start with a letter or underscore, contain only letters, numbers, and underscores, and be at most 32 characters.",
                    gw.alias_name
                ));
            }
        }
    }

    // Identify aliases being removed so we can clean up OPNsense and alias_states.
    let old_settings = lock_settings(&state);
    let new_alias_set: std::collections::HashSet<&str> = normalized
        .gateways
        .iter()
        .map(|g| g.alias_name.as_str())
        .collect();
    let removed_aliases: Vec<String> = old_settings
        .gateways
        .iter()
        .filter(|g| !new_alias_set.contains(g.alias_name.as_str()) && !g.alias_name.is_empty())
        .map(|g| g.alias_name.clone())
        .collect();

    // Persist to disk on a blocking thread — store.save() is synchronous I/O
    let app_clone = app.clone();
    let to_save = normalized.clone();
    tokio::task::spawn_blocking(move || persist_settings(&app_clone, &to_save))
        .await
        .map_err(|e| format!("Settings save task panicked: {}", e))??;

    // Update in-memory state only after successful persist
    *state.settings.write_safe() = normalized.clone();

    // Prune alias_states for removed gateways and sync tray icon
    {
        let mut states = state.alias_states.write_safe();
        states.retain(|k, _| normalized.gateways.iter().any(|g| g.alias_name == *k));
        let any_enabled = states.values().any(|&v| v);
        drop(states);
        update_tray_icon(&app, any_enabled);
    }

    // Best-effort: remove this device's IP from deleted aliases on OPNsense.
    // Failures are logged but do not fail the save — gateway is already removed from settings.
    if !removed_aliases.is_empty() {
        let saved_creds = state.credentials.read_safe().clone();
        if let Some((api_key, api_secret)) = saved_creds {
            let auth = auth_header(&api_key, &api_secret);
            let base_url = old_settings.base_url.clone();
            let cleanup_client = pick_client(&*state, &old_settings);
            match get_local_ip_for(&old_settings) {
                Ok(local_ip) => {
                    let delete_futures = removed_aliases.iter().map(|alias_name| {
                        let url =
                            format!("{}/api/firewall/alias_util/delete/{}", base_url, alias_name);
                        let mut body = HashMap::new();
                        body.insert("address", local_ip.clone());
                        cleanup_client
                            .post(&url)
                            .header("Authorization", auth.clone())
                            .json(&body)
                            .send()
                    });
                    let delete_results = join_all(delete_futures).await;
                    let mut any_delete_succeeded = false;
                    for (alias_name, result) in removed_aliases.iter().zip(delete_results) {
                        match result {
                            Ok(resp) if resp.status().is_success() => any_delete_succeeded = true,
                            Ok(resp) => write_log(&format!(
                                "save_settings: alias_util/delete failed for '{}': HTTP {}",
                                alias_name,
                                resp.status()
                            )),
                            Err(e) => write_log(&format!(
                                "save_settings: alias_util/delete request error for '{}': {}",
                                alias_name, e
                            )),
                        }
                    }
                    if any_delete_succeeded {
                        if let Err(e) = call_reconfigure(&base_url, &auth, cleanup_client).await {
                            write_log(&format!(
                                "save_settings: reconfigure failed after alias cleanup: {}",
                                e
                            ));
                        }
                    }
                }
                Err(e) => write_log(&format!(
                    "save_settings: alias cleanup skipped — could not detect local IP: {}",
                    e
                )),
            }
        } else {
            write_log("save_settings: alias cleanup skipped — no credentials configured");
        }
    }

    Ok(())
}

#[tauri::command]
async fn toggle_vpn(
    app: AppHandle,
    alias_name: String,
    enable: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let settings = lock_settings(&state);

    let _toggle_guard = state
        .toggle_lock
        .try_lock()
        .map_err(|_| "A toggle is already in progress — please wait and try again".to_string())?;

    let (api_key, api_secret) = state
        .credentials
        .read_safe()
        .clone()
        .ok_or_else(|| "API credentials not configured".to_string())?;

    let local_ip = get_local_ip_for(&settings)?;
    let auth = auth_header(&api_key, &api_secret);
    let endpoint = if enable { "add" } else { "delete" };
    let url = format!(
        "{}/api/firewall/alias_util/{}/{}",
        settings.base_url, endpoint, &alias_name
    );

    let mut body = HashMap::new();
    body.insert("address", local_ip.as_str());

    let client = pick_client(&*state, &settings);
    let response = client
        .post(&url)
        .header("Authorization", auth.clone())
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Connection to OPNsense timed out".to_string()
            } else {
                format!("API request failed: {}", e)
            }
        })?;

    if !response.status().is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(format!("Failed to update alias: {}", text));
    }

    // Apply firewall changes
    call_reconfigure(&settings.base_url, &auth, client).await?;

    // Update alias state cache and compute accurate aggregate for tray icon.
    // This prevents a false red icon when disabling one gateway while another is still active.
    let any_enabled = {
        let mut states = state.alias_states.write_safe();
        states.insert(alias_name, enable);
        states.values().any(|&v| v)
    };
    update_tray_icon(&app, any_enabled);

    Ok(())
}

#[tauri::command]
async fn get_all_vpn_status(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<VpnStatus>, String> {
    let settings = lock_settings(&state);
    let client = pick_client(&*state, &settings);

    let (api_key, api_secret) = state
        .credentials
        .read_safe()
        .clone()
        .ok_or_else(|| "API credentials not configured".to_string())?;

    // Resolve local IP once — reused for all alias checks this cycle.
    let local_ip = get_local_ip_for(&settings)?;

    // Fetch gateway status list once (1 HTTP request)
    let gateway_status_list =
        fetch_all_gateway_statuses(&settings, &api_key, &api_secret, client).await;

    // Look up all gateway statuses synchronously (no I/O)
    let gw_results: Vec<Result<GatewayInfo, String>> = settings
        .gateways
        .iter()
        .map(|gw| lookup_gateway_info(&gw.gateway_name, &gateway_status_list))
        .collect();

    // Fetch all alias states in parallel (N HTTP requests → max(latencies) not sum)
    let alias_futures = settings.gateways.iter().map(|gw| {
        fetch_alias_enabled(
            &gw.alias_name,
            &local_ip,
            &settings,
            &api_key,
            &api_secret,
            client,
        )
    });
    let alias_results = join_all(alias_futures).await;

    // Build status vec
    let mut statuses = Vec::with_capacity(settings.gateways.len());
    for ((gateway, gw_result), enabled_result) in
        settings.gateways.iter().zip(gw_results).zip(alias_results)
    {
        let enabled = enabled_result.as_ref().copied().unwrap_or(false);
        let (online, gw_status, rtt, rttd, loss) = match &gw_result {
            Ok(info) => (
                info.online,
                info.status.clone(),
                info.rtt.clone(),
                info.rttd.clone(),
                info.loss.clone(),
            ),
            Err(_) => (false, "unknown".to_string(), None, None, None),
        };
        let error = match (enabled_result.err(), gw_result.err()) {
            (None, None) => None,
            (Some(e), None) => Some(format!("Alias: {}", e)),
            (None, Some(e)) => Some(format!("Gateway: {}", e)),
            (Some(e1), Some(e2)) => Some(format!("Alias: {} | Gateway: {}", e1, e2)),
        };
        statuses.push(VpnStatus {
            gateway_name: gateway.gateway_name.clone(),
            alias_name: gateway.alias_name.clone(),
            display_name: gateway.display_name.clone(),
            enabled,
            online,
            gateway_status: gw_status,
            rtt,
            rttd,
            loss,
            error,
        });
    }

    // Refresh alias state cache and sync tray icon.
    {
        let mut states = state.alias_states.write_safe();
        for s in &statuses {
            states.insert(s.alias_name.clone(), s.enabled);
        }
    }
    let any_enabled = statuses.iter().any(|s| s.enabled);
    update_tray_icon(&app, any_enabled);

    Ok(statuses)
}

#[tauri::command]
async fn get_window_visible(app: AppHandle) -> bool {
    app.get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(true)
}

#[tauri::command]
async fn test_connection(state: State<'_, AppState>) -> Result<String, String> {
    let settings = lock_settings(&state);
    if settings.base_url.is_empty() {
        return Err("Base URL is not configured".to_string());
    }
    let saved_creds = state.credentials.read_safe().clone();
    let (api_key, api_secret) =
        saved_creds.ok_or_else(|| "No credentials configured".to_string())?;
    let client = pick_client(&*state, &settings);
    let url = format!("{}/api/routes/gateway/status", settings.base_url);
    let response = client
        .get(&url)
        .header("Authorization", auth_header(&api_key, &api_secret))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Connection timed out".to_string()
            } else {
                format!("Connection failed: {}", e)
            }
        })?;
    let status = response.status();
    if status.is_success() {
        Ok(format!("Connected (HTTP {})", status))
    } else if status.as_u16() == 401 {
        Err("Authentication failed — check API key and secret".to_string())
    } else {
        Err(format!("Connection failed: HTTP {}", status))
    }
}

// ── Main ─────────────────────────────────────────────────────────────────────

fn main() {
    setup_panic_hook();
    write_log("Application starting");

    tauri::Builder::default()
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // Second instance launched — focus the existing window
            if let Some(window) = app.get_webview_window("main") {
                #[cfg(target_os = "macos")]
                let _ = app.show();
                let _ = window.show();
                let _ = window.set_focus();
                let _ = window.emit("window-visibility", true);
            }
        }))
        .setup(|app| {
            // macOS: run as a menu-bar/tray-only app — no Dock icon, not in Cmd-Tab.
            // Log on failure: a silent failure would leave a Dock icon and change the UX.
            #[cfg(target_os = "macos")]
            if let Err(e) = app.handle().set_activation_policy(tauri::ActivationPolicy::Accessory) {
                write_log(&format!("Setup: set_activation_policy(Accessory) failed: {e}"));
            }

            write_log("Setup: loading settings");
            let settings = load_settings_from_store(app.handle());
            let cached_credentials = load_credentials_from_keyring();
            if cached_credentials.is_some() {
                write_log("Setup: credentials loaded from keyring");
            } else {
                write_log("Setup: no credentials in keyring (not configured or backend unavailable — see above)");
            }
            app.manage(AppState {
                settings: RwLock::new(settings.clone()),
                client: make_unverified_client(),
                client_verified: make_verified_client(),
                credentials: RwLock::new(cached_credentials),
                alias_states: RwLock::new(HashMap::with_capacity(settings.gateways.len())),
                toggle_lock: tokio::sync::Mutex::new(()),
            });

            let show_item = MenuItem::with_id(app, "show", "Show Window", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

            write_log("Setup: building tray icon");
            let tray_icon = TrayIconBuilder::new()
                .icon(tauri::image::Image::from_bytes(TRAY_ICON_OFF).expect("tray-off icon"))
                .menu(&menu)
                .on_menu_event(|app: &AppHandle, event| match event.id().as_ref() {
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            #[cfg(target_os = "macos")]
                            let _ = app.show();
                            let _ = window.show();
                            let _ = window.set_focus();
                            let _ = window.emit("window-visibility", true);
                        }
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray: &tauri::tray::TrayIcon, event| {
                    if let TrayIconEvent::Click {
                        button: tauri::tray::MouseButton::Left,
                        ..
                    } = event
                    {
                        if let Some(window) = tray.app_handle().get_webview_window("main") {
                            #[cfg(target_os = "macos")]
                            let _ = tray.app_handle().show();
                            let _ = window.show();
                            let _ = window.set_focus();
                            let _ = window.emit("window-visibility", true);
                        }
                    }
                })
                .build(app)?;
            app.manage(TrayState(tray_icon));

            // Pre-populate alias_states by fetching alias membership for all configured
            // gateways in the background. This ensures the tray icon reflects the true
            // VPN state immediately, even before the first manual refresh or toggle.
            {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let state: State<'_, AppState> = app_handle.state();
                    let settings = lock_settings(&state);
                    let creds = state.credentials.read_safe().clone();

                    if let Some((api_key, api_secret)) = creds {
                        if let Ok(local_ip) = get_local_ip_for(&settings) {
                            let client = pick_client(&*state, &settings);
                            // Fetch all alias states in parallel — mirrors get_all_vpn_status behavior.
                            let alias_futures = settings.gateways.iter()
                                .map(|gw| fetch_alias_enabled(
                                    &gw.alias_name, &local_ip, &settings,
                                    &api_key, &api_secret, client,
                                ));
                            let alias_results = join_all(alias_futures).await;
                            let mut states = HashMap::with_capacity(settings.gateways.len());
                            for (gw, result) in settings.gateways.iter().zip(alias_results) {
                                if let Ok(enabled) = result {
                                    states.insert(gw.alias_name.clone(), enabled);
                                }
                            }
                            let any_enabled = states.values().any(|&v| v);
                            *state.alias_states.write_safe() = states;
                            update_tray_icon(&app_handle, any_enabled);
                            // write_log does blocking I/O — offload from async executor.
                            tokio::task::spawn_blocking(|| write_log("Setup: alias_states pre-populated from OPNsense")).await.ok();
                        }
                    }
                });
            }

            // First-run: show window automatically if no credentials are saved yet,
            // so the user can configure the app. Otherwise stay hidden in tray.
            {
                let has_credentials = app.state::<AppState>()
                    .credentials.read_safe().is_some();
                if !has_credentials {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.set_focus();
                        write_log("Setup: first run — showing window for initial configuration");
                    }
                }
            }

            // Tray behavior:
            // - Minimize (zero-size Resized on Windows) → hide to tray, removes from taskbar.
            //   Uses zero-size check instead of is_minimized() to avoid IPC overhead on every resize.
            // - Close button (X) → hide to tray instead of exiting.
            //   Use the "Quit" tray menu item to exit the app.
            if let Some(window) = app.get_webview_window("main") {
                let window_clone = window.clone();
                window.on_window_event(move |event| {
                    match event {
                        tauri::WindowEvent::Resized(size) => {
                            if size.width == 0 && size.height == 0 {
                                let _ = window_clone.hide();
                                let _ = window_clone.emit("window-visibility", false);
                            }
                        }
                        tauri::WindowEvent::CloseRequested { api, .. } => {
                            api.prevent_close();
                            let _ = window_clone.hide();
                            let _ = window_clone.emit("window-visibility", false);
                        }
                        _ => {}
                    }
                });
            }

            write_log("Setup: complete");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            save_credentials,
            load_credentials,
            delete_credentials,
            toggle_vpn,
            get_all_vpn_status,
            get_window_visible,
            test_connection
        ])
        .run(tauri::generate_context!())
        .unwrap_or_else(|e| {
            write_log(&format!("[FATAL] Tauri runtime error: {}", e));
            std::process::exit(1);
        });
}
