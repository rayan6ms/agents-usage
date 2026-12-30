"use strict";

const accountsNode = document.querySelector("#accounts");
const noticeNode = document.querySelector("#notice");
const refreshButton = document.querySelector("#refresh");
const connectionsButton = document.querySelector("#connections");
const statusNode = document.querySelector("#live-status");
const statusTextNode = document.querySelector("#live-status-text");
const updatedNode = document.querySelector("#updated");
const STATE_CACHE_KEY = "agents-usage:last-state:v1";
const RELOADED_VERSION_KEY = "agents-usage:reloaded-version:v1";
const PAGE_APP_VERSION = document.documentElement.dataset.appVersion || "";
const expandedOverrides = new Map();
const revealedNames = new Set();
const revealedEmails = new Set();
const armedResetCredits = new Map();
let latestState = null;
let lastSuccess = 0;
let isUnpaired = false;
let locallyRefreshing = false;
let locallyResetting = false;
let requestInFlight = false;
let resumedAt = Date.now();
let refreshPollTimer = null;
let refreshPollActive = false;
let refreshPollAttempt = 0;
let refreshPollSawBusy = false;
let offlineRenderCounter = 0;

function endpoint(path) { return new URL(`./${path}`, window.location.href); }
function escapeHtml(value) { return String(value ?? "").replace(/[&<>"']/g, character => ({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;","'":"&#39;"})[character]); }

function validState(value) {
  return value && typeof value === "object" && Array.isArray(value.accounts) && Number.isFinite(value.server_time);
}

function setConnectionState(mode, label) {
  statusNode.className = mode ? `live-status ${mode}` : "live-status";
  if (statusTextNode) statusTextNode.textContent = label;
}

async function httpError(response, fallback) {
  let detail = "";
  try { detail = (await response.text()).trim(); } catch {}
  // Avoid showing an HTML proxy page or an unbounded server response in the
  // compact phone notice. Plain-text API errors remain useful and actionable.
  if (detail.length > 180 || /<[^>]+>/.test(detail)) detail = "";
  if (response.status === 429) return `${fallback} Please wait a moment and try again.`;
  if (detail) return `${fallback} ${detail}`;
  return `${fallback} (HTTP ${response.status}).`;
}

function stopRefreshPolling() {
  if (refreshPollTimer !== null) {
    clearTimeout(refreshPollTimer);
    refreshPollTimer = null;
  }
  refreshPollActive = false;
  refreshPollAttempt = 0;
  refreshPollSawBusy = false;
}

function scheduleRefreshPoll(delay = 250) {
  refreshPollActive = true;
  if (refreshPollTimer !== null) return;
  refreshPollTimer = setTimeout(async () => {
    refreshPollTimer = null;
    const result = await loadState({quiet: true});
    if (result === "busy") {
      scheduleRefreshPoll(150);
      return;
    }
    refreshPollAttempt += 1;
    if (latestState?.refreshing === true || latestState?.reset_busy === true) refreshPollSawBusy = true;
    const stillBusy = latestState?.refreshing === true || latestState?.reset_busy === true;
    const continuePolling = refreshPollAttempt < 4 || refreshPollSawBusy;
    if (continuePolling && (!refreshPollSawBusy || stillBusy) && refreshPollAttempt < 25) {
      scheduleRefreshPoll(Math.min(250 + refreshPollAttempt * 200, 2000));
      return;
    }
    locallyRefreshing = false;
    locallyResetting = false;
    stopRefreshPolling();
    render();
  }, delay);
}

function restoreCachedState() {
  try {
    const cached = JSON.parse(localStorage.getItem(STATE_CACHE_KEY) || "null");
    if (!cached || !validState(cached.state) || !Number.isFinite(cached.saved_at)) return false;
    latestState = cached.state;
    lastSuccess = cached.saved_at;
    return true;
  } catch {
    return false;
  }
}

function cacheState(state) {
  try {
    localStorage.setItem(STATE_CACHE_KEY, JSON.stringify({saved_at: Date.now(), state}));
  } catch {
    // A full or disabled WebView storage area must not hide otherwise live data.
  }
}

function clearCachedState() {
  stopRefreshPolling();
  try { localStorage.removeItem(STATE_CACHE_KEY); } catch {}
  isUnpaired = true;
  latestState = null;
  lastSuccess = 0;
  locallyRefreshing = false;
  locallyResetting = false;
  setConnectionState("offline", "Not paired");
  accountsNode.innerHTML = '<div class="empty">This phone is no longer paired.</div>';
  updatedNode.textContent = "This phone is not paired";
}

function currentServerTime() {
  if (!latestState) return Math.floor(Date.now() / 1000);
  return latestState.server_time + (lastSuccess ? Math.max(0, Math.floor((Date.now() - lastSuccess) / 1000)) : 0);
}

function formatAgeSeconds(elapsedSeconds) {
  if (elapsedSeconds < 45) return "just now";
  const minutes = Math.round(elapsedSeconds / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.round(minutes / 60);
  if (hours < 48) return `${hours}h ago`;
  return `${Math.round(hours / 24)}d ago`;
}

function lastUpdateText(prefix) {
  if (!lastSuccess) return prefix;
  const elapsed = Math.max(0, Math.round((Date.now() - lastSuccess) / 1000));
  const age = formatAgeSeconds(elapsed);
  return age === "just now" ? `${prefix} just now` : `${prefix} ${age}`;
}

function connectedFooterText() {
  const updatedAt = latestState?.usage_updated_at;
  if (Number.isFinite(updatedAt) && updatedAt > 0) {
    const elapsed = Math.max(0, currentServerTime() - updatedAt);
    const age = formatAgeSeconds(elapsed);
    return age === "just now"
      ? "Connected to desktop · usage updated just now"
      : `Connected to desktop · usage updated ${age}`;
  }
  return "Connected to desktop";
}

function colorValue(value) {
  if (/^#[0-9a-f]{6}$/i.test(value || "")) return value;
  return ({red:"#ef4444",orange:"#f97316",yellow:"#eab308",green:"#22c55e",cyan:"#27bfce",blue:"#3b82f6",purple:"#8c6dd8",pink:"#ec4899",gray:"#9ca3af",black:"#141414"})[value] || "#27bfce";
}

function relativeLuminance(color) {
  const channels = color.slice(1).match(/.{2}/g).map(value => parseInt(value, 16) / 255);
  const linear = channels.map(value => value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4);
  return 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2];
}

function visibleUsageColor(value) {
  const color = colorValue(value);
  if (relativeLuminance(color) >= 0.24) return color;
  const source = color.slice(1).match(/.{2}/g).map(channel => parseInt(channel, 16));
  let lower = 0;
  let upper = 1;
  let result = source;
  for (let step = 0; step < 10; step += 1) {
    const blend = (lower + upper) / 2;
    result = source.map(channel => Math.round(channel + (255 - channel) * blend));
    const candidate = `#${result.map(channel => channel.toString(16).padStart(2, "0")).join("")}`;
    if (relativeLuminance(candidate) < 0.24) lower = blend;
    else upper = blend;
  }
  result = source.map(channel => Math.round(channel + (255 - channel) * upper));
  return `#${result.map(channel => channel.toString(16).padStart(2, "0")).join("")}`;
}

function sortedWindows(account) {
  const windows = [...account.windows].sort((a, b) => (a.duration_mins ?? Number.MAX_SAFE_INTEGER) - (b.duration_mins ?? Number.MAX_SAFE_INTEGER));
  if (!windows.length) return windows;
  const priority = window => window.label === "Monthly" ? 4 : window.label === "Weekly" ? 3 : 0;
  let primary = -1;
  for (let index = 0; index < windows.length; index += 1) {
    if (primary < 0 || priority(windows[index]) > priority(windows[primary]) ||
        (priority(windows[index]) === priority(windows[primary]) && priority(windows[index]) > 0 && (windows[index].duration_mins || 0) >= (windows[primary].duration_mins || 0))) primary = index;
  }
  if (primary < 0 || priority(windows[primary]) === 0) {
    const timed = windows.map((window, index) => [window, index]).filter(([window]) => window.duration_mins != null);
    primary = timed.length ? timed.reduce((best, current) => current[0].duration_mins >= best[0].duration_mins ? current : best)[1]
      : windows.reduce((best, window, index) => window.used_percent >= windows[best].used_percent ? index : best, 0);
  }
  if (primary >= 0) windows.push(windows.splice(primary, 1)[0]);
  return windows;
}

function windowLabel(window, long, bucketName) {
  if (window?.label && window.label.trim()) return window.label;
  const minutes = window?.duration_mins;
  if (minutes === 10080) return "Weekly";
  if (minutes === 300) return "5-hour";
  if (minutes > 0 && minutes % 1440 === 0) return minutes / 1440 === 7 ? "Weekly" : `${minutes / 1440}-day`;
  if (minutes > 0 && minutes % 60 === 0) return `${minutes / 60}-hour`;
  if (minutes > 0) return `${minutes}-min`;
  if (bucketName) return bucketName;
  return long ? "Usage" : "Short";
}

function remaining(window) {
  const used = Number(window?.used_percent);
  if (!Number.isFinite(used)) return 0;
  return Math.max(0, Math.min(1, (100 - used) / 100));
}

function countdown(timestamp, now) {
  const seconds = Math.max(0, timestamp - now);
  if (!seconds) return "0m";
  const minutes = Math.ceil(seconds / 60);
  if (minutes >= 24 * 60) {
    const hours = Math.round(seconds / 3600);
    return `${Math.floor(hours / 24)}d ${hours % 24}h`;
  }
  if (minutes >= 60) return `${Math.floor(minutes / 60)}h${String(minutes % 60).padStart(2, "0")}m`;
  return `${minutes}m`;
}

function resetText(timestamp, now) {
  const duration = countdown(timestamp, now);
  if (!latestState.show_reset_clock_time) return duration;
  const compact = duration.replaceAll(" ", "");
  if (timestamp <= now) return compact;
  const date = new Date(timestamp * 1000);
  if (!Number.isFinite(date.getTime())) return compact;
  const hours = date.getHours();
  const minutes = String(date.getMinutes()).padStart(2, "0");
  const clock = latestState.reset_clock_24_hour !== false
    ? `${String(hours).padStart(2, "0")}:${minutes}`
    : `${hours % 12 || 12}:${minutes}${hours < 12 ? "am" : "pm"}`;
  const totalMinutes = Math.ceil(Math.max(0, timestamp - now) / 60);
  if (totalMinutes >= 24 * 60) {
    const day = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][date.getDay()];
    return `${compact} (${day} ${clock})`;
  }
  return `${compact} (${clock})`;
}

function timerColor(window, now) {
  const left = Math.max(0, (window.resets_at || now) - now);
  const durationMins = window.duration_mins > 0 ? window.duration_mins : 10080;
  const maximum = durationMins * 60;
  const minimum = maximum / 10;
  const redWeight = Math.max(0, Math.min(1, (left - minimum) / (maximum - minimum)));
  // Match desktop HSV saturation 0.78 and value 0.95 in CSS HSL.
  return `hsl(${120 * (1 - redWeight)} 88.11% 57.95%)`;
}

function barColor(account, window, accountCount) {
  if (latestState.usage_bar_color_mode === "remaining") return `hsl(${120 * remaining(window)} 88.11% 57.95%)`;
  if (latestState.usage_bar_color_mode === "custom") return colorValue(latestState.usage_bar_custom_color);
  return accountCount <= 1 ? "#ffffff" : visibleUsageColor(account.color);
}

function limitHtml(account, window, showResetCounter, accountCount, isPrimary = false) {
  const showReset = showResetCounter && window.resets_at;
  const now = currentServerTime();
  const label = windowLabel(window, isPrimary, account.bucket_name);
  const rem = remaining(window);
  const pctValue = Math.round(rem * 100);
  const colorTimer = latestState.color_reset_timers && rem < 0.995;
  const sep = latestState.show_reset_clock_time ? "•" : "• resets in";
  const reset = showReset
    ? `<span class="reset-text"><span class="reset-sep" aria-hidden="true">${sep}</span><span class="reset-timer${colorTimer ? " colored" : ""}" style="--timer-color:${timerColor(window, now)}">${escapeHtml(resetText(window.resets_at, now))}</span></span>`
    : "";
  return `<div class="limit"><div class="limit-row"><span class="limit-info"><span class="limit-label">${escapeHtml(label)}</span>${reset}</span><span class="percent">${pctValue}%</span></div><span class="bar" role="progressbar" aria-valuenow="${pctValue}" aria-valuemin="0" aria-valuemax="100" aria-label="${escapeHtml(label)} remaining quota"><span class="bar-fill" style="--remaining:${rem};--bar-color:${barColor(account, window, accountCount)}"></span></span></div>`;
}

function expiryText(credit) {
  if (!credit.expires_at) return credit.description || "";
  const date = new Date(credit.expires_at * 1000);
  const dateText = date.toLocaleDateString(undefined, {month:"short", day:"numeric"});
  const timeText = date.toLocaleTimeString(undefined, {hour:"numeric", minute:"2-digit"});
  const days = Math.max(0, Math.ceil((credit.expires_at - currentServerTime()) / 86400));
  const dayText = days === 1 ? " · 1 day" : days > 1 ? ` · ${days} days` : "";
  return `Expires ${dateText} at ${timeText}${dayText}`;
}

function creditHtml(account, credit, allowReset, resetBusy) {
  const creditId = credit.id || "__next__";
  const confirming = allowReset && armedResetCredits.get(account.id) === creditId;
  let actions = "";
  if (allowReset) {
    if (confirming) {
      actions = `<div class="credit-confirm"><span class="credit-confirm-label">Confirm reset?</span><button class="tiny-action" data-action="cancel-reset" type="button"${resetBusy ? " disabled" : ""}>Cancel</button><button class="tiny-action primary" data-action="confirm-reset" data-credit-id="${escapeHtml(creditId)}" type="button"${resetBusy ? " disabled" : ""}>Use reset</button></div>`;
    } else {
      actions = `<button class="tiny-action" data-action="arm-reset" data-credit-id="${escapeHtml(creditId)}" type="button"${resetBusy ? " disabled" : ""}>Use</button>`;
    }
  }
  return `<div class="credit${confirming ? " confirming" : ""}"><div class="credit-info"><div class="credit-title">${escapeHtml(credit.title)}</div><div class="credit-expiry">${escapeHtml(expiryText(credit))}</div></div>${actions}</div>`;
}

function accountHtml(account, accountCount, visibleProviderCounts, groupMember = false) {
  const windows = sortedWindows(account);
  const shortWindow = windows.length >= 2 ? windows[0] : null;
  const longWindow = windows.at(-1) || null;
  const stableId = account.id || String(account.key);
  const isExpanded = expandedOverrides.has(stableId) ? expandedOverrides.get(stableId) : account.expanded;
  const alwaysShowResetCounter = latestState.always_show_reset_counter === true;
  const showBankedResets = latestState.show_banked_resets !== false;
  const allowBankedReset = latestState.allow_banked_reset === true && account.provider_id === "openai";
  const resetBusy = latestState.reset_busy === true || locallyResetting;
  const resetCountValue = Math.max(account.reset_available_count || 0, account.reset_credits.length);
  const pinShort = isExpanded && !!shortWindow;
  const detailWindows = windows.slice(0, -1).filter((_, index) => !(pinShort && index === 0));
  const hasDetails = !!shortWindow || detailWindows.length > 0 || !!longWindow?.resets_at || (showBankedResets && resetCountValue > 0);
  const nameBlurred = latestState.blur_names === true;
  const nameMasked = nameBlurred && !revealedNames.has(stableId);
  const shownName = nameMasked ? account.masked_display_name : account.display_name;
  const emailBlurred = latestState.blur_emails === true && !!account.email;
  const emailMasked = emailBlurred && !revealedEmails.has(stableId);
  const shownEmail = emailMasked ? account.masked_email : account.email;
  const identityHtml = nameBlurred
    ? `<button class="identity-button" data-action="name" data-masked="${nameMasked}" type="button" aria-label="${nameMasked ? "Reveal" : "Hide"} account name">${escapeHtml(shownName)}</button>`
    : `<span class="identity-text">${escapeHtml(shownName)}</span>`;
  const emailHtml = emailBlurred
    ? `<button class="email-button" data-action="email" data-masked="${emailMasked}" type="button" aria-label="${emailMasked ? "Reveal" : "Hide"} account email">${escapeHtml(shownEmail)}</button>`
    : `<span class="email-text">${escapeHtml(shownEmail)}</span>`;
  const planClass = account.plan_name ? ` plan-${account.plan_name.toLowerCase().replace(/[^a-z0-9]+/g, "-")}` : "";
  const planBadge = latestState.show_plan_badges !== false && account.plan_name ? `<span class="plan-badge${planClass}" aria-label="${escapeHtml(account.plan_name)} plan">${escapeHtml(account.plan_name)}</span>` : "";
  const warningIcon = account.error ? `<span class="warning-icon" role="img" aria-label="Account warning: ${escapeHtml(account.error)}"></span>` : "";
  const mainLimit = longWindow ? limitHtml(account, longWindow, isExpanded || alwaysShowResetCounter, accountCount, true) : `<div class="checking">${escapeHtml(account.error || "Checking usage…")}</div>`;
  const pinned = pinShort ? limitHtml(account, shortWindow, isExpanded || alwaysShowResetCounter, accountCount, false) : "";
  const detailLimits = isExpanded ? detailWindows.map(window => limitHtml(account, window, true, accountCount, false)).join("") : "";
  const resetCount = isExpanded && showBankedResets && resetCountValue ? `<div class="detail-line"><span>Reset credits</span><span>${resetCountValue} available</span></div>` : "";
  const credits = isExpanded && showBankedResets ? account.reset_credits.map(credit => creditHtml(account, credit, allowBankedReset, resetBusy)).join("") : "";
  const error = longWindow && account.error ? `<div class="error">${escapeHtml(account.error)}</div>` : "";
  const showAccent = (visibleProviderCounts.get(account.provider_id) || 0) > 1;
  const iconSrc = escapeHtml(endpoint(`provider-icons/${encodeURIComponent(account.provider_id)}`).toString());
  return `<article class="account${groupMember ? " group-member" : ""}" data-id="${escapeHtml(stableId)}" style="--account-color:${colorValue(account.color)}">
    <div class="account-head${hasDetails ? " expandable" : ""}">
      <span class="provider-wrap"><img class="provider-mark" src="${iconSrc}" alt="">${showAccent ? '<span class="accent-dot" aria-hidden="true"></span>' : ""}</span>
      ${identityHtml}
      ${planBadge}
      ${warningIcon}
      ${emailHtml}
      ${hasDetails ? `<button class="details-button" data-action="details" type="button" aria-label="${isExpanded ? "Hide" : "Show"} account details" aria-expanded="${isExpanded}"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="m6 9 6 6 6-6"></path></svg></button>` : ""}
    </div>
    ${mainLimit}${error}${pinned}<div class="details">${detailLimits}${resetCount}${credits}</div>
  </article>`;
}

function isGroupExpanded(group) {
  const groupId = group.id || `group-${group.key}`;
  return expandedOverrides.has(groupId) ? expandedOverrides.get(groupId) : group.expanded;
}

function groupHtml(group, accountCount, visibleProviderCounts) {
  const groupId = group.id || `group-${group.key}`;
  const expanded = isGroupExpanded(group);
  const poolHtml = pool => {
    const segments = pool.segments.map(segment => {
      const rem = Number.isFinite(segment.remaining) ? Math.max(0, Math.min(1, segment.remaining)) : 0;
      const color = latestState.usage_bar_color_mode === "custom" ? colorValue(latestState.usage_bar_custom_color)
        : latestState.usage_bar_color_mode === "remaining" ? `hsl(${120 * rem} 88.11% 57.95%)` : colorValue(segment.color);
      return `<span class="bar-segment${segment.known ? "" : " unknown"}" role="img" aria-label="${escapeHtml(segment.label)}">${segment.known ? `<span style="width:${rem * 100}%;background:${color}"></span>` : ""}</span>`;
    }).join("");
    return `<div class="limit"><div class="limit-row"><span class="limit-info"><span class="limit-label">${escapeHtml(pool.label)}</span></span><span class="percent">${escapeHtml(pool.summary)}</span></div><span class="bar grouped" role="img" aria-label="${escapeHtml(pool.summary)} accounts with remaining quota">${segments}</span></div>`;
  };
  const pools = (expanded ? group.pools : group.pools.slice(0, 2)).map(poolHtml).join("");
  const warning = group.error ? `<span class="warning-icon" role="img" aria-label="${escapeHtml(group.error)}"></span>` : "";
  const header = `<article class="account" data-group-id="${escapeHtml(groupId)}"><div class="account-head expandable"><span class="provider-wrap"><svg class="provider-mark" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><path d="M4 4h6v6H4z M14 14h6v6h-6z M7 10v7h7 M10 7h7v7"/></svg></span><span class="identity-text">CLIProxyAPI</span>${warning}<span class="email-text">${escapeHtml(group.account_count)}</span><button class="details-button" type="button" data-action="group-details" aria-label="${expanded ? "Hide" : "Show"} CLIProxyAPI account details" aria-expanded="${expanded}"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="m6 9 6 6 6-6"></path></svg></button></div>${pools || '<div class="checking">Quota unavailable · expand for account details</div>'}${group.error ? `<div class="error">${escapeHtml(group.error)}</div>` : ""}</article>`;
  return header + (expanded ? group.member_keys.map(key => latestState.accounts.find(a => a.key === key)).filter(Boolean).map(a => accountHtml(a, accountCount, visibleProviderCounts, true)).join("") : "");
}

function render() {
  if (!latestState) return;
  const groups = Array.isArray(latestState.groups) ? latestState.groups : [];
  const groupedKeys = new Set(groups.flatMap(group => group.member_keys));
  const hiddenKeys = new Set(latestState.hidden_account_keys || []);
  const visibleProviderCounts = new Map();
  let visibleRowCount = 0;
  for (const account of latestState.accounts) {
    const group = groups.find(g => g.key === account.key);
    if (group) {
      visibleRowCount += 1;
      if (isGroupExpanded(group)) {
        for (const memberKey of group.member_keys) {
          const member = latestState.accounts.find(a => a.key === memberKey);
          if (member) {
            visibleRowCount += 1;
            visibleProviderCounts.set(member.provider_id, (visibleProviderCounts.get(member.provider_id) || 0) + 1);
          }
        }
      }
    } else if (!groupedKeys.has(account.key) && !hiddenKeys.has(account.key)) {
      visibleRowCount += 1;
      visibleProviderCounts.set(account.provider_id, (visibleProviderCounts.get(account.provider_id) || 0) + 1);
    }
  }
  accountsNode.innerHTML = latestState.accounts.length ? latestState.accounts.map(account => {
    const group = groups.find(g => g.key === account.key);
    if (group) return groupHtml(group, visibleRowCount, visibleProviderCounts);
    return groupedKeys.has(account.key) || hiddenKeys.has(account.key) ? "" : accountHtml(account, visibleRowCount, visibleProviderCounts);
  }).join("") : '<div class="empty">No tracked agent accounts were found.</div>';
  const busy = latestState.refreshing || locallyRefreshing;
  refreshButton.classList.toggle("busy", busy);
  refreshButton.disabled = busy;
  refreshButton.setAttribute("aria-label", busy ? "Refreshing usage" : "Refresh usage");
}

async function loadState({quiet = false} = {}) {
  if (requestInFlight) return "busy";
  requestInFlight = true;
  try {
    const response = await fetch(endpoint("api/state"), {cache:"no-store", credentials:"same-origin"});
    if (response.status === 401 || response.status === 403) {
      clearCachedState();
      throw new Error("This phone is not paired. Open the private pairing link again.");
    }
    if (!response.ok) throw new Error(await httpError(response, "Desktop could not provide usage."));
    const state = await response.json();
    if (!validState(state)) throw new Error("Desktop returned an invalid usage update.");
    if (PAGE_APP_VERSION && typeof state.app_version === "string" && state.app_version && state.app_version !== PAGE_APP_VERSION) {
      let alreadyReloaded = false;
      try {
        alreadyReloaded = sessionStorage.getItem(RELOADED_VERSION_KEY) === state.app_version;
        if (!alreadyReloaded) sessionStorage.setItem(RELOADED_VERSION_KEY, state.app_version);
      } catch {}
      if (!alreadyReloaded) {
        window.location.reload();
        return true;
      }
    }
    isUnpaired = false;
    latestState = state;
    lastSuccess = Date.now();
    cacheState(latestState);
    if (!latestState.refreshing && !refreshPollActive) locallyRefreshing = false;
    if (!latestState.reset_busy && !refreshPollActive) locallyResetting = false;
    if (!latestState.allow_banked_reset) armedResetCredits.clear();
    noticeNode.hidden = true;
    setConnectionState("online", "Live");
    updatedNode.textContent = connectedFooterText();
    render();
    return true;
  } catch (error) {
    setConnectionState("offline", "Offline");
    noticeNode.textContent = error.message || "Desktop unavailable.";
    noticeNode.hidden = false;
    if (!refreshPollActive) {
      locallyRefreshing = false;
      refreshButton.classList.remove("busy");
      refreshButton.disabled = false;
    }
    if (latestState) updatedNode.textContent = lastUpdateText("Desktop unavailable · last synced");
    if (!quiet && !latestState && !isUnpaired) accountsNode.innerHTML = '<div class="empty">The desktop companion is unavailable.</div>';
    return false;
  } finally {
    requestInFlight = false;
  }
}

async function refreshUsage() {
  stopRefreshPolling();
  locallyRefreshing = true;
  refreshPollAttempt = 0;
  render();
  try {
    const response = await fetch(endpoint("api/refresh"), {method:"POST", cache:"no-store", credentials:"same-origin"});
    if (response.status === 401 || response.status === 403) {
      clearCachedState();
      throw new Error("This phone is not paired. Open the private pairing link again.");
    }
    if (!response.ok) throw new Error(await httpError(response, "Refresh failed."));
    // The desktop accepts the command asynchronously. Poll quickly while it
    // runs so the phone reflects each account as soon as it is available,
    // instead of waiting for the normal background poll.
    scheduleRefreshPoll();
  } catch (error) {
    stopRefreshPolling();
    locallyRefreshing = false;
    noticeNode.textContent = error.message;
    noticeNode.hidden = false;
    render();
  }
}

async function refreshUsageIfStale() {
  try {
    await fetch(endpoint("api/refresh-if-stale"), {method:"POST", cache:"no-store", credentials:"same-origin"});
  } catch {
    // The normal state poll owns connection messaging and endpoint failover.
  }
}

async function consumeResetCredit(accountId, creditId) {
  if (!accountId || locallyResetting || latestState?.reset_busy) return;
  stopRefreshPolling();
  locallyResetting = true;
  armedResetCredits.delete(accountId);
  refreshPollAttempt = 0;
  render();
  try {
    const response = await fetch(endpoint("api/reset-credit"), {
      method: "POST",
      cache: "no-store",
      credentials: "same-origin",
      headers: {"Content-Type": "application/json"},
      body: JSON.stringify({account_id: accountId, credit_id: creditId || ""}),
    });
    if (response.status === 401 || response.status === 403) {
      if (response.status === 401) clearCachedState();
      throw new Error(await httpError(response, "Could not use banked reset."));
    }
    if (!response.ok) throw new Error(await httpError(response, "Could not use banked reset."));
    scheduleRefreshPoll();
  } catch (error) {
    stopRefreshPolling();
    locallyResetting = false;
    noticeNode.textContent = error.message;
    noticeNode.hidden = false;
    render();
  }
}

accountsNode.addEventListener("click", event => {
  if (!latestState) return;
  const accountNode = event.target.closest(".account");
  if (!accountNode) return;
  let button = event.target.closest("button[data-action]");
  if (!button) {
    const head = event.target.closest(".account-head.expandable");
    if (head) button = head.querySelector("button[data-action='details'], button[data-action='group-details']");
  }
  if (!button) return;
  if (button.dataset.action === "group-details") {
    const groupId = accountNode.dataset.groupId;
    const group = latestState.groups?.find(item => (item.id || `group-${item.key}`) === groupId);
    if (!group) return;
    expandedOverrides.set(groupId, !isGroupExpanded(group));
    render();
    return;
  }
  const stableId = accountNode.dataset.id;
  const account = latestState.accounts.find(item => (item.id || String(item.key)) === stableId);
  if (!account) return;
  const action = button.dataset.action;
  if (action === "details") {
    const nextExpanded = !(expandedOverrides.has(stableId) ? expandedOverrides.get(stableId) : account.expanded);
    expandedOverrides.set(stableId, nextExpanded);
    if (!nextExpanded) armedResetCredits.delete(account.id);
  }
  if (action === "name" && latestState.blur_names) {
    if (revealedNames.has(stableId)) revealedNames.delete(stableId);
    else revealedNames.add(stableId);
  }
  if (action === "email" && latestState.blur_emails) {
    if (revealedEmails.has(stableId)) revealedEmails.delete(stableId);
    else revealedEmails.add(stableId);
  }
  if (action === "arm-reset") armedResetCredits.set(account.id, button.dataset.creditId || "__next__");
  if (action === "cancel-reset") armedResetCredits.delete(account.id);
  if (action === "confirm-reset") {
    consumeResetCredit(account.id, button.dataset.creditId || "__next__");
    return;
  }
  render();
});

refreshButton.addEventListener("click", refreshUsage);
if (/AgentsUsageAndroid\//.test(navigator.userAgent)) {
  connectionsButton.hidden = false;
  connectionsButton.addEventListener("click", () => { window.location.href = "agents-usage://connections"; });
}
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "hidden") { resumedAt = Date.now(); return; }
  loadState().then(ok => {
    if (ok === true && Date.now() - resumedAt > 30000) refreshUsageIfStale();
  });
});

setInterval(() => {
  if (!lastSuccess || !latestState) return;
  if (statusNode.classList.contains("offline")) {
    updatedNode.textContent = lastUpdateText("Desktop unavailable · last synced");
    // Keep offline quota-reset countdowns advancing every 15s from cached state.
    offlineRenderCounter += 1;
    if (offlineRenderCounter % 3 === 0) render();
  } else {
    offlineRenderCounter = 0;
    updatedNode.textContent = connectedFooterText();
  }
}, 5000);
setInterval(() => { if (document.visibilityState === "visible") loadState({quiet:true}); }, 5000);

if (restoreCachedState()) {
  setConnectionState("offline", "Reconnecting");
  updatedNode.textContent = lastUpdateText("Last synced");
  render();
}
loadState().then(ok => { if (ok === true) refreshUsageIfStale(); });
if ("serviceWorker" in navigator && window.isSecureContext) navigator.serviceWorker.register("./sw.js");
