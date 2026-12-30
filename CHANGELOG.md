# Changelog

## 0.6.5 — 2026-12-29

- Fix stale cached mobile companion UI persisting after desktop or Android app updates: clear WebView HTTP cache on Android APK upgrades, automatically reload the live page when recovering from offline cache fallback, version `app.css`/`app.js` asset URLs, and self-reload when `/api/state` reports a newer desktop `app_version`.

## 0.6.4 — 2026-12-29

- Redesign the mobile companion for full-bleed phone screens with a working sticky header (`overflow: clip`), full-width pill usage bars, 44px touch targets, WCAG AA contrast, desktop-connections icon, and honest provider-freshness status in the footer.
- Fix reset countdown separator spacing, round ≥24h countdowns to the nearest hour with short weekdays on multi-day reset clocks (e.g. `6d0h (Mon 8:39pm)`), and keep 100% unused window timers neutral instead of red across desktop and mobile.
- Keep distinguishing first/last characters when privacy-masking longer account names and emails, and add distinct badge colors for Google AI Pro, Ultra, and Plus plans.
- Include security, reliability, UI, mobile, and packaging fixes across subsystems.

## 0.6.3 — 2026-12-24

- Run up to six Antigravity CLI profile refreshes in parallel (prioritized ahead of fast HTTPS providers) and return quota as soon as the complete JSON payload arrives on stdout while reaping CLI shutdown cleanly in the background.
- Sync fresher readings from T3 Code's local per-profile status caches (`~/.t3/caches/*.json`) automatically into T3 Antigravity accounts with zero-read mtime fingerprinting, and reuse very fresh (<15s) T3 cache readings on automatic tray/mobile opens while keeping manual Refresh live.

## 0.6.2 — 2026-12-19

- Show the first two quota pools on the collapsed CLIProxyAPI group, including weekly and 5-hour limits for standard Codex accounts.
- Indent proxy members under the expanded group on desktop and phone. Label native Codex and CLIProxyAPI sources separately in Settings.

## 0.6.1 — 2026-12-19

- Identify CLIProxyAPI accounts in Settings and clarify how to include them in the grouped dashboard.
- Bundle variable Noto Sans so packaged builds render the same regular, medium and semibold text as local builds. Match phone reset colors to the desktop palette.
- Keep minutes in whole-hour countdowns such as `5h00m` and reserve space for reset text so usage bars stay aligned as timers change.

## 0.6.0 — 2026-12-17

- Add CLIProxyAPI provider discovery and first-party quota reading for local Codex, Claude, and Gemini proxy auth files (`~/.cli-proxy-api`, `config.yaml` `auth-dir`, `additional_cliproxyapi_auth_dirs`, and `AGENTS_USAGE_CLIPROXYAPI_AUTH_DIRS`).
- Add **Settings → Group CLIProxyAPI accounts** to combine enabled accounts per auth directory into a single segmented dashboard row (up to 6 segments per quota pool with expandable individual accounts and desktop + phone companion support).

## 0.5.12 — 2026-12-12

- Show a rolling 5-hour reset timer on full (100%) Antigravity 5-hour windows when Google omits `reset_time` (such as when the weekly limit is exhausted), matching Codex's 5-hour display.

## 0.5.11 — 2026-12-12

- Keep Antigravity 5-hour quota windows visible when the paired weekly limit is exhausted instead of dropping buckets marked disabled, and preserve valid 5-hour reset timers on unused or freshly started windows as well as across transient provider nulls.
- Prevent stale T3 Code caches or older snapshots from overwriting fresher quota readings during refreshes, and retry transient Antigravity CLI failures once before falling back.
- Add an opt-in **Allow banked resets from phone** toggle in desktop Settings (`Phone companion`) with inline confirmation and reset-credit redemption in the phone companion.
- Add daily in-app update checks (at most once every 24 hours when opening the panel) with a centered **Update available** banner and **Update** button in the dashboard header that downloads, SHA-256 verifies, installs, and restarts Agents Usage automatically.

## 0.5.10 — 2026-12-05

- Embed Noto Sans consistently in Linux CI and portable release builds instead of falling back to DejaVu Sans.
- Read routine file-backed Codex usage and reset credits over pooled HTTPS, falling back to `codex app-server` only when needed for auth recovery, keyring/custom routing, or reset redemption.
- Speed up multi-provider refreshes with a shared HTTP client pool, higher HTTPS refresh concurrency, Gemini project caching, lazy Claude/Grok CLI auth refreshes, cached CLI version lookups, and batched usage-cache writes.
- Reuse a warm per-profile isolated home for T3 Code Antigravity `agy usage --json` checks (cleaning up the temporary token copy on exit) and remove the 5-minute tray-open Antigravity throttle.

## 0.5.9 — 2026-12-03

- Use the official `agy usage --json` command for standalone and T3 Code Antigravity accounts.
- Update the dashboard as soon as an Antigravity report arrives, including imports from older CLI versions and status lines.

## 0.5.8 — 2026-12-01

- Overlap Antigravity CLI refreshes with Codex and run up to two Antigravity profile checks concurrently while keeping Codex RPC refreshes serialized, cutting multi-account refresh times roughly in half.
- Run headless Antigravity CLI (`agy -p /usage`) refreshes inside an empty isolated working directory so they avoid scanning the app's working directory or nearby repositories.

## 0.5.7 — 2026-11-28

- Restore the **Show reset clock time** toggle to replace `• resets in` with a compact countdown and local reset clock (e.g. `2d23h (8:20am)` or `2d23h (08:20)`) on desktop and in the phone companion.
- Add **Reset clock format** (`12-hour` / `24-hour`) buttons in Settings when reset clock time is enabled.

## 0.5.6 — 2026-11-26

- Discover and refresh every personal Google Antigravity account signed into T3 Code independently via the official CLI in an isolated temporary environment, migrating matching legacy manual entries without duplicates.
- Add a conditional **Show Antigravity Claude/GPT limits** toggle in Settings (shown only when an Antigravity account is connected) to hide third-party Claude/GPT quota bars on desktop and in the phone companion.

## 0.5.5 — 2026-11-25

- Smooth software-rendered provider icons across DPI scales with linear-light premultiplied-alpha resampling and normalized 128×128 SVG artwork.
- Remove excess gaps between limit labels/timers and usage bars by sizing label boxes tightly to their text.
- Refresh Antigravity quota automatically via the official `agy` CLI and passively sync fresher readings from T3 Code's local provider status cache.

## 0.5.4 — 2026-11-25

- Show account color dots only when multiple enabled accounts share a provider, on desktop and in the phone companion.

## 0.5.3 — 2026-11-22

- Replace direct Antigravity subscription requests with imports of Google’s official CLI quota output.
- Keep Antigravity reset countdowns readable and use the provider artwork from T3 Code.

## 0.5.0 — 2026-11-20

- Discover personal Google Antigravity sign-ins from T3 Code and show the Google AI plan, shared Gemini quota, and any additional quota windows Google reports.
- Update the Android Gradle wrapper to 8.14.8 with its verified distribution checksum.

## 0.4.20 — 2026-11-13

- Enable the GNOME Shell tray integration on GNOME 51, retaining GNOME 49 and 50 support.
- Update the Android Gradle wrapper to 8.14.7 with its verified distribution checksum so release lint passes.

## 0.4.19 — 2026-10-01

- Optically align the dashboard header, reset timers, usage bars, and plan badges at small sizes.

## 0.4.18 — 2026-10-01

- Sharpen small and secondary text by embedding software-renderer glyphs at build time, avoiding blurry unhinted runtime outlines.

## 0.4.17 — 2026-09-30

- Reduce steady Linux memory usage by selecting Slint's software renderer instead of the OpenGL/FemtoVG path.
- Serialize Codex refresh subprocesses so concurrent account refreshes cannot multiply their memory footprint into large spikes.

## 0.4.16 — 2026-09-29

- Reduce Linux memory and thread overhead by using the runtime-agnostic async-io D-Bus integrations instead of an implicit multi-thread Tokio pool.
- Preserve custom account names during reconciliation and display cleaner names for hidden `.codex` homes.
- Persist mobile device activity timestamps so “last seen” information survives restarts.

## 0.4.15 — 2026-09-21

- Give Settings a minimum height of 520 logical pixels even with zero or one enabled account, while keeping the main menu compact.
- Add a headless UI regression check for opening Settings, refreshing while there, and returning to the dashboard.

## 0.4.14 — 2026-09-13

- Keep each Codex home and its display name attached to that directory when sign-ins overlap.
- Select the newest duplicate login for refreshes and leave older duplicate homes visible but disabled.
- Read local sign-in identity before refreshes so cached usage cannot relabel an account.
- Render the Settings and Refresh header controls as pixel aligned vector icons.

## 0.4.13 — 2026-09-13

- Keep Codex account preferences attached to their own `.codex` home when two homes contain the same sign-in.
- Prefer the newest login for refreshes, while leaving older duplicate homes visible and disabled in Settings.
- Repair generated account names from their home directory and replace the rotating chevron image with a crisp vector path.

## 0.4.12 — 2026-09-04

- Keep account-name fields compact, vertically centered with their labels, and aligned consistently in FemtoVG.
- Add balanced settings gutters, deepen account-card surfaces, and smooth checked switches by using pixel-aligned native rails.

## 0.4.11 — 2026-09-04

- Constrain settings content to the actual visible scroll viewport so cards and controls no longer extend behind the right edge.
- Reserve the Fluent scrollbar's full width while keeping balanced visible gutters around settings content.

## 0.4.10 — 2026-09-04

- Rebalance the settings viewport gutters so account cards and other controls fit without clipping while retaining equal visible space on both sides.
- Slightly darken account-card surfaces to strengthen their separation from the settings background.

## 0.4.9 — 2026-09-04

- Keep plan badges visible in account settings while letting the display preference control only the main dashboard.
- Separate account settings into compact bordered cards and restore a subtle amount of breathing room below the final dashboard account.
- Shorten CI and release turnaround with parallel checks, Rust build caches, lightweight release validation, and Android-only signing preflights.

## 0.4.8 — 2026-09-04

- Remove the remaining space below the final account so the desktop window ends flush with its content.
- Show a centered yellow warning icon beside account names and plan badges when an account has an error, including in the phone companion.

## 0.4.7 — 2026-09-03

- Remove the trailing account separator from the final visible row on desktop and phone views.

## 0.4.6 — 2026-09-03

- Report missing, unreadable, expired, or invalid provider credentials separately from genuine rate limits, with actionable recovery guidance.
- Distinguish provider timeouts, connection failures, malformed responses, and temporary server errors while preserving the last valid usage snapshot.
- Keep saved accounts visible when credentials disappear so their authentication failure can be explained instead of silently dropping the account.
- Refresh the phone companion more quickly with adaptive polling, shorter background checks, desktop-equivalent freshness, accessible error announcements, and a new service-worker cache.

## 0.4.5 — 2026-08-30

- Added provider-supplied plan badges to desktop and phone account rows with a setting to hide them.
- Improved account controls, layout behavior, and Codex authentication feedback.

## 0.4.4 — 2026-08-26

- Made multi-route phone pairing succeed when either LAN or Tailscale works instead of reporting a global error after one route has already paired.
- Made pairing retries skip saved routes whose authenticated health check already passes, preserving the remaining one-time token use for an unpaired route.
- Added actionable Android Tailscale DNS guidance and made desktop Tailscale Serve setup non-interactive, verified, and advertised only when it targets the active companion port.

## 0.4.3 — 2026-08-25

- Kept very dark account colors legible in quota bars on desktop and phone while preserving the chosen color for account indicators.
- Replaced the ambiguous custom-color swatch with a distinct spectrum control and kept the account color picker open while selecting hue, saturation, and brightness.
- Gave Android installations stable identities, consolidated historical duplicate phone entries into the most recently used record, and preserved their working LAN and Tailscale sessions.
- Added dashboard, settings, and account-color screenshots to the README.

## 0.4.2 — 2026-08-25

- Added an option to hide banked resets across desktop and phone views, while showing their exact local expiration time when visible.
- Kept the dashboard scrollbar at a steady width on hover and aligned settings switches directly with their labels.
- Added concise contribution guidance covering regression checks and disclosure of AI-agent assistance.

## 0.4.1 — 2026-08-23

- Kept the Android companion's last successful usage snapshot available while every desktop route is offline, with an explicit age indicator, advancing reset countdowns, and working Back navigation from Connections.
- Added breathing room above Android connection errors and cleared cached account data when an endpoint is removed or explicitly rejects a revoked session.
- Added live Cursor Included/Auto/API bars with individual and team-plan fallbacks, plus Grok included-credit bars with provider-returned weekly or monthly periods.
- Hardened provider compatibility for Claude's mixed core/scoped limits, Gemini's same-model token buckets, OpenCode field aliases, expired sessions, rate limits, and deterministic Grok credential selection.

## 0.4.0 — 2026-08-22

- Added automatic discovery and live quota adapters for OpenCode Go, Anthropic Claude, and Google Gemini alongside OpenAI Codex.
- Added authenticated Cursor and xAI Grok discovery with honest capability notices while their individual consumer usage remains unavailable through supported APIs.
- Preserved every provider-specific quota window, including OpenCode monthly and Claude/Gemini scoped limits, across the desktop and phone views.
- Added current Gemini keychain, encrypted-file, and legacy OAuth credential compatibility; provider-aware settings/cache identities; bounded provider requests; actionable first-refresh failures; and stale-data fallback.
- Added the complete provider icon set and provider-specific marks to both desktop and mobile.

## 0.3.1 — 2026-08-22

- Replaced the global 5-hour expansion option with an independent reset-counter preference that keeps countdowns visible without opening account details.
- Refined the Android connection screen with the canonical dark-and-white app icon, visible back navigation, neutral monochrome actions, a solid red icon-labeled Remove action, and clearer two-step pairing guidance.
- Improved first-run pairing language and automatic LAN/Tailscale route selection, and documented how to distinguish and remove obsolete browser shortcuts from the single native Android app.

## 0.3.0 — 2026-08-21

- Added an opt-in, token-protected phone view with the desktop's accounts, quota bars, countdowns, privacy choices, and Refresh action.
- Added a native Android 8+ companion with API-26-safe code, authenticated endpoint health probes, network-change failover, visible connection management, and automatic LAN/Tailscale pairing from one deep link.
- Added an in-app desktop setup wizard with hot enable/disable, safe loopback-by-default listening, explicit LAN access, address discovery, QR pairing, Tailscale Serve setup, status diagnostics, and per-phone revocation.
- Replaced the shared token with hashed ten-minute pairing credentials and independent, revocable phone sessions that do not require routine re-pairing; reverse-proxy cookies are path-scoped and forced refreshes are rate-limited.
- Added signed Android APKs and checksums to tagged GitHub releases, a signed workflow preflight, certificate verification, pinned Actions, Gradle checksum verification, desktop HTTP integration tests, and API 26/current Android emulator smoke tests.
- Added complete LAN, Tailscale Serve, updates, platform support, recovery, verification, troubleshooting, and security documentation.
- Unified setup and usage into one release app with matching visuals, and matched the desktop behavior by coloring only the reset countdown.

## 0.2.7 — 2026-08-20

- Reconcile moved Codex homes by normalized account email while preserving account settings and ordering.
- Ignore stale homes without current Codex authentication evidence and deduplicate account, cache, and refresh state.
- Fetch fresh usage only after the panel is opened or Refresh is requested, avoiding hidden startup traffic.
- Keep long account lists reachable with dashboard scrolling and add breathing room above Settings.
- Use the standard StatusNotifier tray fallback on non-GNOME Linux desktops.

## 0.2.6 — 2026-08-20

- Added account, remaining-quota gradient, and shared custom usage-bar color modes.
- Reduced the background startup refresh delay and made startup account checks concurrent.
- Stabilized reset countdown boundaries and removed redundant startup renders.
- Removed the ineffective global XInput outside-click listener.

## 0.2.5 — 2026-08-19

- Dismiss the Linux popup when clicking the bare desktop as well as another window.
- Render the compact OpenAI provider mark directly as a pixel-aligned vector path.
- Clarify first-run usage loading and report how many cached snapshots were restored.

## 0.2.4 — 2026-08-19

- Reduced multi-account refresh latency and restored click-away popup dismissal.
- Restored the last valid usage snapshot immediately at startup before refreshing it.
- Added account-name privacy, optional reset-timer colors, and a full custom color picker.
- Removed white from the preset palette and sharpened the compact OpenAI provider mark.

## 0.2.3 — 2026-08-17

- Reduced interactive refresh latency while keeping startup refresh sequential and delayed.
- Persisted account detail expansion and made the global 5-hour option expand every account.
- Refined settings sizing, color order, toggle styling, and public documentation.

## 0.2.2 — 2026-08-17

- Fixed hidden startup, first-open tray placement, fixed-height Settings scrolling, account ordering, stale-data errors, and reset persistence.
- Delayed background refresh by 10 seconds and bounded/coalesced Codex work.
- Added KDE, Windows, and macOS tray paths plus native release packaging.
- Added marker-based account discovery, portable Codex lookup, and optimized verified Linux packages.

## 0.2.1 — 2026-08-15

- Added account customization and ordering, hardened discovery and refresh errors, and verified Linux packages.

## 0.2.0 — 2026-08-15

- Added account settings, compact popup sizing, and reproducible Linux packaging.

## 0.1.0

- Initial OpenAI/Codex usage tray release.
