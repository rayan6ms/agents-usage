# Provider support

Agents Usage discovers providers from the same local state their official command-line tools use. Install a CLI, sign in through that CLI, then press **Refresh** in Agents Usage. No provider token, account path, or server address normally needs to be entered.

## Capability matrix

| Provider | Prerequisite | Quota source | Supported result |
| --- | --- | --- | --- |
| [OpenAI Codex](https://developers.openai.com/codex/app-server/) | `codex` on `PATH`, signed in | Pooled HTTPS for routine file-backed sign-ins, with local Codex App Server fallback for auth recovery, keyring/custom routing, and resets | All returned rate-limit windows and reset credits |
| [OpenCode Go](https://dev.opencode.ai/docs/go/) | OpenCode with an active `opencode-go` connection | `opencode.ai/zen/go/v1/usage` | Rolling 5-hour, weekly, and monthly windows |
| [Anthropic Claude](https://code.claude.com/docs/en/statusline) | Claude Code subscription sign-in | Anthropic OAuth usage endpoint used by Claude Code | Session, weekly, and any model-scoped windows returned for the account |
| [Google Gemini](https://github.com/google-gemini/gemini-cli) | Gemini CLI Google OAuth sign-in | Gemini Code Assist `retrieveUserQuota` | Every model quota bucket and its reset time |
| [Google Antigravity](https://antigravity.google/docs/cli/commands/usage) | Signed in to Google’s Antigravity CLI (`agy`) 1.5.22+ or T3 Code | Official `agy usage --json` command, T3 Code’s local status cache, or stdin import | Reported quota windows and reset times |
| [Cursor](https://docs.cursor.com/en/cli/reference/authentication) | Cursor Agent CLI on `PATH`, signed in | Cursor's authenticated usage-summary endpoint | Included, Auto, and API usage; individual and team-plan fallbacks |
| [xAI Grok](https://x.ai/news/grok-build-cli) | Grok CLI sign-in | Grok CLI's authenticated billing endpoint | Included-credit usage and the returned weekly or monthly period |
| [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) | Local proxy auth JSON files | First-party quota endpoints using the proxy's existing access tokens | Codex, Claude, and Gemini pools; optional grouping |

Cursor and Grok do not currently document these usage endpoints as stable public APIs. Agents Usage follows the authenticated, first-party request formats used by current CLI/account integrations, validates the returned periods and percentages, and keeps the last successful snapshot when a request is unavailable or rate-limited. It never derives a bar from spend or invents a quota period.

## CLIProxyAPI

Press **Refresh** to discover typed auth JSON files directly inside `~/.cli-proxy-api`. Agents Usage also checks the top-level `auth-dir` in `~/.config/cli-proxy-api/config.yaml`, `~/.config/cliproxyapi/config.yaml`, and `~/.cli-proxy-api/config.yaml`; the first two honor `XDG_CONFIG_HOME`. Use an absolute or `~/` path there. Relative paths depend on the proxy's working directory and cannot be inferred reliably.

For another local auth directory, set `additional_cliproxyapi_auth_dirs = ["/absolute/path/to/auths"]` in Agents Usage's `config.toml`, or supply a platform path list through `AGENTS_USAGE_CLIPROXYAPI_AUTH_DIRS`. The directory must be readable by Agents Usage. Remote proxies and container-only credentials are not discovered through the management API, and no management key is requested.

Codex keeps each returned period, including monthly, code-review, and additional quota pools. Claude keeps its session, weekly, and scoped limits. Gemini uses Code Assist quotas. For Antigravity subscription quota, sign in to the standalone CLI or T3 Code. Disabled credentials are reported without making quota requests. Unsupported credential types and missing quotas show an unavailable notice rather than a full bar. CLIProxyAPI remains responsible for signing in and refreshing its credentials; Agents Usage never rewrites them.

**Settings → Group CLIProxyAPI accounts** combines enabled accounts from each auth directory into one row using the existing chevron and bar layout. Different providers, periods, and pool IDs remain separate. Each bar has at most six segments; more than six accounts use five individual segments plus a neutral overflow segment. The collapsed group shows the first two quota pools. Expand it to see additional pools and each proxy account with its own reset timers. For proxy-only tracking, enable the entries marked **CLIProxyAPI** and disable the matching **Codex** entries. The switches are independent. `2/3` means two of three accounts have known remaining quota in that pool, not an average percentage or a guarantee that a model is routable. Unknown segments are unfilled with a center marker. Repeated Codex account IDs count once, and a matching native Codex row is hidden from the grouped dashboard; all original accounts remain in Settings. Emails alone never merge accounts.

## Discovery and refresh behavior

- Discovery runs on first launch and after every manual Refresh. Each provider is probed independently, so one unavailable service cannot block another.
- A successful response replaces only that provider account's snapshot. A timeout, rate limit, or temporary service failure keeps the last successful bars visible and adds a short status message.
- Strong evidence of a provider sign-in creates a visible row even when its first usage check fails, so expired authentication is actionable rather than silently ignored.
- Provider identity is part of every preference and cache key. Accounts from different providers cannot overwrite one another even if their local directories happen to match.
- Every returned quota bucket is retained. Monthly or weekly periods take the compact row when present; otherwise the longest known period, or the most constrained model bucket, is surfaced. Additional periods appear under the account chevron, and the existing short-period preference can still pin the first short window.

## Authentication and privacy

OpenAI Codex reads routine file-backed sign-ins directly over HTTPS and falls back to its local App Server for token refresh, keyring/custom routing, and reset redemption. The other providers do not expose an equivalent local usage service; for them Agents Usage reads the existing CLI credential only in memory and sends it solely to that provider's first-party HTTPS quota endpoint. Credentials are never included in the usage cache, mobile API, logs, or phone companion.

The Gemini adapter refreshes an expired access token with the installed-application OAuth client published by Gemini CLI, without changing the CLI's credential file. Claude only asks the installed Claude CLI to validate/refresh its sign-in when its cached token is missing, expiring, or rejected. On macOS it supports Claude Code's Keychain-backed credential as well as its configuration file. Grok delegates expired-session refresh to its installed CLI and then rereads the credential; Cursor reports an expired sign-in without modifying it.

## Google Antigravity quota

Agents Usage keeps Antigravity quota up to date without reading Google OAuth tokens or calling Google quota endpoints directly:

1. **T3 Code Antigravity accounts:** Agents Usage automatically discovers every personal Google Antigravity sign-in configured in T3 Code (`~/.t3/userdata/providers/antigravity/*`), tracks each account separately, syncs fresher readings from T3 Code’s local status cache as they arrive, and refreshes up to six profiles in parallel through the official Antigravity CLI in warm per-profile isolated homes (copying the profile token for the duration of the command and removing the copy immediately on exit).
2. **Official standalone Antigravity CLI (`agy`):** When Google’s standalone `agy` CLI 1.5.22 or later is signed in (and no T3 Code profiles cover it), opening the tray or pressing **Refresh** runs `agy usage --json` and updates the dashboard and phone companion.
3. **T3 Code local cache:** When T3 Code’s non-secret provider status cache (`~/.t3/caches/*.json`) holds fresher `usageLimits`, Agents Usage can also adopt those readings.
4. **Manual or status-line import:** You can still pipe a report directly at any time:

```sh
agy usage --json | agents-usage --import-antigravity-usage
```

In Agents Usage, **Settings → Antigravity quota → Copy import command** copies this command. Older CLI versions can still use `agy -p /usage --output-format json` as the input. The app watches for incoming reports so the dashboard can update immediately. The CLI’s [documented status line](https://antigravity.google/docs/cli/statusline/) can also send quota to `agents-usage --import-antigravity-usage --quiet`. A failed refresh keeps the previous reading visible.

## Troubleshooting

- **Provider is missing:** run its official CLI once and complete sign-in, then press Refresh. Confirm the executable is on the desktop app's `PATH` where required.
- **OpenCode appears but not OpenCode Go:** a normal OpenCode Zen key is not a Go subscription. Connect the `opencode-go` provider in OpenCode.
- **Claude says sign-in expired:** run `claude auth login`, then Refresh.
- **Gemini says sign-in expired or Code Assist is unavailable:** run `gemini`, select Google sign-in, and complete any project or eligibility prompt there.
- **Cursor is missing or expired:** install Cursor Agent CLI and run `cursor-agent login`, then Refresh.
- **Grok is missing or expired:** install Grok CLI and complete its login flow. Agents Usage asks the CLI to refresh an expired session once before reporting that login is required.
- **CLIProxyAPI is missing:** in Settings, enable tracking for each account marked **CLIProxyAPI**. Grouping only combines enabled accounts. If no accounts are listed, check the local auth directory and use an explicit absolute directory setting if its config lives elsewhere. Press Refresh after changes.
- **CLIProxyAPI quota sign-in expired:** let CLIProxyAPI refresh or sign in again, then Refresh in Agents Usage. Native CLI login commands do not manage proxy credentials.
