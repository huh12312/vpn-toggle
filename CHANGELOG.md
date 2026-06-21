# Changelog

All notable changes to VPN Toggle are documented here.

## [Unreleased]

### Added
- **macOS support** — the app now builds and runs on macOS (universal binary: Apple Silicon + Intel), distributed as a `.dmg`. It runs as a menu-bar/tray-only app (no Dock icon) via the macOS Accessory activation policy, matching the Windows tray-only experience. The window foregrounds correctly when shown from the tray under that policy.
- **macOS CI builds** — the GitHub Actions release workflow now builds Windows **and** macOS from a single `v*` tag. The `lint` job is matrixed over both OSes (so the macOS-only keyring backend is compiled and gated in CI), a dedicated `create-release` job creates one draft release (avoiding duplicate-draft races), and a macOS first-boot smoke step launches the built app and asserts startup reaches "Setup: complete".

### Notes
- macOS builds are currently **unsigned / not notarized** — see the README for the one-time Gatekeeper "Open Anyway" / `xattr` step. The CI workflow has commented-out `APPLE_*` signing secrets ready to enable later with no rework.

## [1.1.24] — 2026-06-21

### Fixed
- **Credentials no longer lost on restart/reboot** — the `keyring` v3 dependency was declared with no backend feature, so it silently fell back to an in-memory mock store: saves (and their post-save verification) succeeded within the running process, but every credential vanished on the next launch. Enabled the real OS backends per platform (Windows Credential Manager via `windows-native`, macOS Keychain via `apple-native`, Linux Secret Service via `sync-secret-service`). Credentials now persist across reboots. **Note:** old credentials only ever lived in volatile memory, so you must re-enter the API key/secret once after updating.

### Changed
- **Keyring error reporting** — startup credential load now distinguishes "not configured" (`NoEntry`, silent) from a genuine backend failure (logged), instead of swallowing every error identically.
- **Cross-platform logging** — `app.log` location now resolves correctly on Linux (`$XDG_STATE_HOME`/`~/.local/state`) and macOS (`~/Library/Logs`) in addition to Windows (`%APPDATA%`); previously logging was a silent no-op off Windows.

## [1.1.14] — 2026-03-13

### Security
- **Keyring credential storage** — API key and API secret are now stored in the OS native secret store (Windows Credential Manager / macOS Keychain / Linux Secret Service) instead of plain JSON on disk
- **API key field masked** — both API key and API secret fields are now password-type inputs with a shared show/hide toggle
- **Credential validation** — `save_credentials` now rejects empty strings before writing to the keyring

### Added
- **Clear credentials** — Settings now has a "Clear saved credentials…" button with inline confirmation
- **Credential cache** — credentials are loaded from keyring once at startup and cached in app state; avoids hitting the keyring on every API call (important on Linux)
- **Startup alias pre-fetch** — alias states are fetched in the background on launch so the tray icon is accurate from the first second, not just after the first manual refresh
- **First-run auto-show** — window opens automatically on first launch (no credentials configured); stays in tray on subsequent starts

### Fixed
- **Log rotation** — app.log now rotates to app.log.1 at 1 MB; log no longer grows unboundedly
- **`useCallback` deps** — VpnList now depends on the full `settings` object; renaming a gateway without changing count or URL now correctly triggers a refresh
- **Inline error handling** — load failures show a retry screen; save failures show an inline banner; no more `alert()` / `window.confirm()` native dialogs
- **Bundle identifier** — changed from `com.vpntoggle.app` (conflicts with macOS `.app` extension) to `com.vpntoggle.desktop`

### CI
- **Lint job** — `tsc --noEmit` + `cargo check` now run before the full Tauri build, catching type and compile errors in ~1 minute instead of ~13
- **Node 22** — upgraded from Node 20 (deprecated June 2026) to Node 22 LTS
- **Multiline regex** — fixed PowerShell version-bump regex to use `(?m)` flag so `^` matches line-start correctly

## [1.1.13] — 2026-03-12

### Changed
- Code review cleanup: CSP hardening, minimum window size, import order, URL whitespace normalization, removed unused deps

## [1.1.x] — 2026-03-12

### Fixed
- Store `TrayIcon` in managed state instead of ID lookup (Tauri 2.10 API change)
- Add `image-png` feature flag to enable `Image::from_bytes` for dynamic tray icon
- Explicit closure type annotations for tray builder

## [1.1.0] — 2026-03-12

### Added
- **Dynamic tray icon** — green when any VPN is active, red when all are off
- **Alias state cache** — tracks per-gateway state for accurate aggregate tray icon when toggling individual gateways

## [1.0.0] — Initial Release

### Added
- System tray app with minimize-to-tray behavior
- Multiple VPN gateway support with per-gateway configuration (Display Name, Gateway Name, Alias Name)
- Gateway status via OPNsense routes API (`/api/routes/gateway/status`)
- VPN toggle via firewall alias add/remove (`/api/firewall/alias_util/add|delete`)
- Auto-refresh every 30 seconds
- RTT / packet loss display per gateway
- Settings UI with validation
- NSIS Windows installer via GitHub Actions on `v*` tags
