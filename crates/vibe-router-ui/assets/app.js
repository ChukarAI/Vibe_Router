// Vibe Router Web Dashboard — Vanilla JS, zero dependencies.
// Talks directly to /v1/* and /api/* endpoints.
//
// Security: every dynamic value is inserted with textContent / createElement
// (never innerHTML interpolation), and every request carries the session admin
// key as `Authorization: Bearer <key>`. The key lives in sessionStorage only.

const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------- SAFE DOM

function el(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text != null) n.textContent = String(text);
  return n;
}

function badge(text, cls, title) {
  const b = el("span", "badge" + (cls ? " " + cls : ""), text);
  if (title) b.title = title;
  return b;
}

function td(cls, content) {
  const c = el("td", cls);
  if (content == null) return c;
  if (typeof content === "string" || typeof content === "number") {
    c.textContent = String(content);
  } else if (Array.isArray(content)) {
    for (const node of content) if (node) c.appendChild(node);
  } else {
    c.appendChild(content);
  }
  return c;
}

// ---------------------------------------------------------------- STORAGE

// Blocked storage (private mode, disabled cookies/storage, an
// embedded webview policy) must not kill the whole dashboard:
// every access is best-effort and a failure just means "not
// remembered", never a dead page.
function safeStorageGet(area, key) {
  try {
    return (area === "session" ? sessionStorage : localStorage).getItem(key);
  } catch {
    return null;
  }
}

function safeStorageSet(area, key, value) {
  try {
    (area === "session" ? sessionStorage : localStorage).setItem(key, value);
  } catch {
    // Not remembered; the in-memory value still applies.
  }
}

function safeStorageRemove(area, key) {
  try {
    (area === "session" ? sessionStorage : localStorage).removeItem(key);
  } catch {
    // Nothing else to do: the in-memory value is cleared by callers.
  }
}

// ---------------------------------------------------------------- ADMIN KEY

const KEY_STORAGE = "vibe_router_admin_key";
let adminKey = safeStorageGet("session", KEY_STORAGE) || "";

function clearAdminKey() {
  adminKey = "";
  safeStorageRemove("session", KEY_STORAGE);
}

function authHeaders() {
  // X-Vibe-Admin marks a deliberate admin call so bodyless DELETEs pass the
  // server's CSRF check (a cross-site simple request cannot set this header).
  const h = { "X-Vibe-Admin": "1" };
  if (adminKey) h.Authorization = "Bearer " + adminKey;
  return h;
}

function showKeyBar(locked) {
  const bar = $("api-key-bar");
  const status = $("api-key-status");
  if (locked) {
    bar.hidden = false;
    status.hidden = false;
    status.textContent = "Locked";
    status.className = "badge err";
  } else if (adminKey) {
    bar.hidden = true;
    status.hidden = false;
    status.textContent = "Unlocked";
    status.className = "badge ok";
  } else {
    bar.hidden = true;
    status.hidden = true;
  }
}

function initKeyUI() {
  showKeyBar(false);
  $("api-key-save")?.addEventListener("click", () => {
    adminKey = $("api-key-input").value.trim();
    if (adminKey) safeStorageSet("session", KEY_STORAGE, adminKey);
    else safeStorageRemove("session", KEY_STORAGE);
    $("api-key-input").value = "";
    showKeyBar(false);
    loadStatus();
  });
  $("api-key-input")?.addEventListener("keydown", (e) => {
    if (e.key === "Enter") $("api-key-save").click();
  });
}

// ---------------------------------------------------------------- THEME

const THEME_KEY = "vibe_router_theme";

function initTheme() {
  const saved = safeStorageGet("local", THEME_KEY) || safeStorageGet("local", "vr_theme");
  const preferred = window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
  applyTheme(saved || preferred);

  $("theme-toggle").addEventListener("click", () => {
    const cur = document.documentElement.getAttribute("data-theme") || "dark";
    const next = cur === "dark" ? "light" : "dark";
    applyTheme(next);
    safeStorageSet("local", THEME_KEY, next);
  });
}

function applyTheme(theme) {
  document.documentElement.setAttribute("data-theme", theme);
  const icon = $("theme-toggle").querySelector(".theme-icon");
  if (icon) icon.textContent = theme === "dark" ? "☼" : "☾";
}

// ---------------------------------------------------------------- NAVIGATION

document.querySelectorAll(".tab").forEach((btn) => {
  btn.addEventListener("click", () => showPage(btn.dataset.page));
});

document.querySelectorAll(".tab-link").forEach((link) => {
  link.addEventListener("click", (e) => {
    e.preventDefault();
    showPage(link.dataset.page);
  });
});

function showPage(name) {
  document.querySelectorAll(".tab").forEach((b) =>
    b.classList.toggle("active", b.dataset.page === name)
  );
  document.querySelectorAll(".page").forEach((p) => {
    p.hidden = p.id !== "page-" + name;
  });
  if (name === "connect") loadConnect();
  if (name === "assignment") loadAssignment();
  if (name === "providers") loadProviders();
  if (name === "free-tiers") loadFreeTiers();
  if (name === "combos") loadCombos();
  if (name === "aliases") loadAliases();
  if (name === "proxies") loadProxies();
  if (name === "costs") loadCosts();
  if (name === "usage") loadUsage();
}

// ---------------------------------------------------------------- API

async function api(path, opts = {}) {
  const headers = { ...(opts.headers || {}), ...authHeaders() };
  const resp = await fetch(path, { ...opts, headers });
  if (resp.status === 401) {
    // A stored key the server just rejected is a bad key: drop it
    // (and the "Unlocked" badge with it) instead of replaying it
    // on every poll and leaving the dashboard looking unlocked.
    clearAdminKey();
    showKeyBar(true);
    throw new Error("Authentication required — enter the admin API key.");
  }
  if (!resp.ok) {
    let detail = "";
    try {
      detail = (await resp.json()).error?.message ?? "";
    } catch {
      detail = resp.statusText;
    }
    throw new Error(detail || resp.status);
  }
  return resp.status === 204 ? null : resp.json();
}

// Raw fetch that still carries the admin key (playground, relay script).
function authFetch(path, opts = {}) {
  const headers = { ...(opts.headers || {}), ...authHeaders() };
  return fetch(path, { ...opts, headers });
}

function fmtTokens(n) {
  if (n == null) return "0";
  return n >= 1_000_000
    ? (n / 1_000_000).toFixed(1) + "M"
    : n >= 1_000
      ? (n / 1_000).toFixed(1) + "k"
      : String(n);
}

function fmtUsd(micros) {
  if (!micros) return "$0.0000";
  // Non-zero spend under $0.00005 would round to "$0.0000" at 4dp,
  // indistinguishable from free: mark it as a small positive amount.
  if (micros > 0 && micros < 50) return "<$0.0001";
  return "$" + (micros / 1_000_000).toFixed(4);
}

function fmtTime(tsMs) {
  const d = new Date(tsMs);
  return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
}

// ---------------------------------------------------------------- STATUS & TOKENS

// The 5s poll must not stack overlapping loads on a slow server:
// a tick that finds a load already running is skipped, so a late
// response can never overwrite a newer one with staler data.
let statusLoadInFlight = false;

async function loadStatus() {
  if (statusLoadInFlight) return;
  statusLoadInFlight = true;
  try {
    const [statusData, totals, costsData, healthData] = await Promise.all([
      api("/api/status"),
      api("/api/usage/totals"),
      api("/api/costs").catch(() => null),
      api("/api/health").catch(() => null),
    ]);

    $("endpoint").textContent = statusData.endpoint;
    // Version comes from the status payload; absent = show nothing
    // rather than a hardcoded guess.
    $("version").textContent = statusData.version ? `v${statusData.version}` : "";
    $("stat-requests").textContent = fmtTokens(totals.requests);
    $("stat-ok").textContent = fmtTokens(totals.succeeded);
    $("stat-fail").textContent = fmtTokens(totals.failed);
    // "Client Auth" is about inference clients, so it reads
    // inference_auth_required — auth_required is the admin
    // surface's semantics and would claim a client key is needed
    // when only the dashboard is locked (or vice versa).
    const clientAuthRequired = statusData.inference_auth_required ?? statusData.auth_required;
    $("stat-auth").textContent = clientAuthRequired ? "API Key Required" : "Open";
    // Open client auth AND open admin is the dangerous combination:
    // anyone who can reach the port owns the dashboard too. The
    // status payload carries no bind address, so the badge claims
    // nothing about loopback — it just names the exposure.
    $("open-auth-badge").hidden = !(
      !clientAuthRequired && statusData.admin_auth_required === false
    );

    const prompt = totals.prompt_tokens || 0;
    const comp = totals.completion_tokens || 0;
    const totalReported = prompt + comp;
    const estRows = totals.estimated_usage_rows || 0;

    $("stat-tokens-prompt").textContent = fmtTokens(prompt);
    $("stat-tokens-completion").textContent = fmtTokens(comp);
    $("stat-tokens-reported-total").textContent = `${fmtTokens(totalReported)} total recorded`;
    $("stat-estimated-rows").textContent = `${estRows} requests`;
    // Prompt-cache subsets of the prompt total, from
    // /api/usage/totals (same field names as /api/costs metrics):
    // they stay readable even when the costs fetch fails.
    $("stat-tokens-cache-read").textContent = fmtTokens(totals.cache_read_input_tokens || 0);
    $("stat-tokens-cache-creation").textContent = fmtTokens(totals.cache_creation_input_tokens || 0);

    const ratio = totals.requests > 0 ? Math.round((estRows / totals.requests) * 100) : 0;
    const ratioBadge = $("token-ratio-badge");
    ratioBadge.textContent = `${ratio}% estimated`;
    ratioBadge.className = `badge ${ratio > 25 ? "warn" : ratio === 0 ? "ok" : ""}`;

    if (costsData && costsData.metrics) {
      const m = costsData.metrics;
      const totalMicros = costsData.breakdown?.total_micros || 0;
      $("stat-total-spend").textContent = fmtUsd(totalMicros);
      // Zero requests: latency is n/a, never a measured-looking 0 ms.
      $("stat-avg-latency").textContent = m.requests > 0 ? `${m.avg_latency_ms || 0} ms` : "n/a";
      $("stat-percentiles").textContent =
        m.requests > 0
          ? `${m.p50_latency_ms || 0} / ${m.p95_latency_ms || 0} / ${m.p99_latency_ms || 0} ms`
          : "n/a";
      const unpriced = costsData.breakdown?.unpriced_rows || 0;
      const unpricedBadge = $("unpriced-badge");
      unpricedBadge.hidden = unpriced === 0;
      if (unpriced > 0) {
        unpricedBadge.textContent = `${unpriced} unpriced requests — spend understated`;
      }
    } else {
      // Fetch failure is "unavailable", never $0 / 0ms: the old
      // code left the initial zeros standing, indistinguishable
      // from a fresh install with no spend.
      $("stat-total-spend").textContent = "unavailable";
      $("stat-avg-latency").textContent = "unavailable";
      $("stat-percentiles").textContent = "unavailable";
      const unpricedBadge = $("unpriced-badge");
      unpricedBadge.hidden = false;
      unpricedBadge.textContent = "costs unavailable";
    }

    const circuitBadge = $("circuit-summary-badge");
    if (!healthData || !Array.isArray(healthData.circuits)) {
      circuitBadge.textContent = "Circuits unavailable";
      circuitBadge.className = "badge err";
    } else if (healthData.circuits.length === 0) {
      // No circuit has ever been observed: that is absence of
      // evidence, not evidence of health — never green.
      circuitBadge.textContent = "Circuits: no data yet";
      circuitBadge.className = "badge";
    } else {
      const openCount = healthData.circuits.filter((c) => c.state === "open").length;
      const halfOpenCount = healthData.circuits.filter((c) => c.state === "half-open").length;
      const degradedCount = healthData.circuits.filter(
        (c) => c.state === "closed" && c.consecutive_failures > 0
      ).length;
      const unknownCount = healthData.circuits.filter(
        (c) => c.state !== "open" && c.state !== "half-open" && c.state !== "closed"
      ).length;
      if (openCount > 0) {
        circuitBadge.textContent = `${openCount} Circuit(s) OPEN`;
        circuitBadge.className = "badge err";
      } else if (halfOpenCount > 0) {
        circuitBadge.textContent = `${halfOpenCount} Circuit(s) HALF-OPEN (probing)`;
        circuitBadge.className = "badge warn";
      } else if (degradedCount > 0) {
        circuitBadge.textContent = `${degradedCount} Circuit(s) degraded (recent failures)`;
        circuitBadge.className = "badge degraded";
      } else if (unknownCount > 0) {
        circuitBadge.textContent = "Circuits: state unknown";
        circuitBadge.className = "badge warn";
      } else {
        circuitBadge.textContent = "Circuits Healthy";
        circuitBadge.className = "badge ok";
      }
    }

    const cache = statusData.cache || {};
    const cacheHits = cache.hits || 0;
    const cacheMisses = cache.misses || 0;
    const cachedTotal = (cache.cached_prompts || 0) + (cache.cached_streams || 0);
    $("stat-cache-count").textContent = fmtTokens(cachedTotal);
    $("stat-cache-mem").textContent = `${((cache.memory_bytes || 0) / 1_048_576).toFixed(1)} MB`;
    const cacheBadge = $("cache-badge");
    if (cacheHits + cacheMisses === 0) {
      // Zero traffic: a 0% hit rate is no evidence either way,
      // so the rate and badge stay neutral instead of reading
      // as a measured (bad or good) rate.
      $("stat-cache-rate").textContent = "—";
      cacheBadge.textContent = "no cache traffic yet";
      cacheBadge.className = "badge";
    } else {
      const cacheRate = ((cache.hit_rate || 0) * 100).toFixed(1);
      $("stat-cache-rate").textContent = `${cacheRate}%`;
      cacheBadge.textContent = `${cacheHits} hits / ${cacheMisses} misses`;
      cacheBadge.className = `badge ${cacheHits > cacheMisses ? "ok" : ""}`;
    }

    // Quota/health cards + daily-budget strip. Countdowns and
    // ages are server-computed durations anchored at fetch
    // time (see fmtCountdown), refreshed by this 5s poll.
    renderQuota(healthData, statusData, Date.now());

    loadAssignmentPreview();
  } catch (e) {
    console.error("Failed to load status:", e);
    // Stale quota cards must not stand as current.
    renderQuotaUnavailable();
    const circuitBadge = $("circuit-summary-badge");
    if (circuitBadge) {
      circuitBadge.textContent = "Status unavailable (stale)";
      circuitBadge.className = "badge err";
    }
    // Every card fed by this fetch reads "unavailable", not the
    // initial 0 / $0.0000 placeholders (which look like a fresh
    // install). A later successful poll overwrites them.
    $("open-auth-badge").hidden = true;
    $("version").textContent = "";
    for (const id of [
      "endpoint",
      "stat-requests", "stat-ok", "stat-fail", "stat-auth",
      "stat-tokens-prompt", "stat-tokens-completion",
      "stat-tokens-reported-total", "stat-estimated-rows",
      "stat-total-spend", "stat-avg-latency", "stat-percentiles",
      "stat-cache-rate", "stat-cache-count", "stat-cache-mem",
    ]) {
      const node = $(id);
      if (node) node.textContent = "unavailable";
    }
    // The badges fed by this fetch must not keep their last
    // (possibly green) verdict standing as if it were current.
    for (const id of ["token-ratio-badge", "cache-badge"]) {
      const node = $(id);
      if (node) {
        node.textContent = "unavailable (stale)";
        node.className = "badge err";
      }
    }
    const unpricedBadge = $("unpriced-badge");
    if (unpricedBadge) {
      unpricedBadge.hidden = false;
      unpricedBadge.textContent = "costs unavailable";
    }
    // The roles preview is fed by its own fetch: retry it so it
    // either refreshes or marks itself unavailable, never stale.
    loadAssignmentPreview();
  } finally {
    statusLoadInFlight = false;
  }
}

// ---------------------------------------------------------------- PROVIDER QUOTA & HEALTH

// Server durations (reset_in_ms, age_ms, earliest_cooldown_ms)
// are anchored at fetch: the client clock never has to agree
// with the server's, only measure elapsed time since the poll.
function fmtDurationMs(ms) {
  const secs = Math.max(0, Math.round(ms / 1000));
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  if (mins < 60) return secs % 60 ? `${mins}m ${secs % 60}s` : `${mins}m`;
  const hours = Math.floor(mins / 60);
  return mins % 60 ? `${hours}h ${mins % 60}m` : `${hours}h`;
}

function fmtCountdown(resetInMs, fetchedAt) {
  const remaining = resetInMs - (Date.now() - fetchedAt);
  return remaining <= 0 ? "due" : fmtDurationMs(remaining);
}

function fmtAge(ageMs, fetchedAt) {
  return fmtDurationMs(ageMs + (Date.now() - fetchedAt));
}

function bareModel(providerId, model) {
  const prefix = providerId + "/";
  return model && model.startsWith(prefix) ? model.slice(prefix.length) : model;
}

function quotaBar(fraction, label) {
  const pct = Math.max(0, Math.min(100, fraction * 100));
  const bar = el("div", "quota-bar");
  bar.title = label;
  const fill = el("div", "quota-fill" + (pct < 10 ? " low" : pct < 25 ? " mid" : ""));
  fill.style.width = pct + "%";
  bar.appendChild(fill);
  return bar;
}

function renderDailyBudget(budget, fetchedAt) {
  const strip = $("daily-budget-strip");
  if (!strip) return;
  if (!budget) {
    strip.hidden = true;
    strip.replaceChildren();
    return;
  }
  strip.hidden = false;
  strip.replaceChildren();
  const line = el("div", "quota-line");
  line.appendChild(el("b", "", "Daily budget"));
  if (budget.spent_today_micros == null || budget.remaining_micros == null) {
    // Cap set but no cached same-day total: unknown, not $0.
    line.appendChild(
      document.createTextNode(
        ` · cap ${fmtUsd(budget.cap_micros)} · spend unknown — no cached total yet (not $0)`
      )
    );
  } else {
    line.appendChild(
      document.createTextNode(
        ` · ${fmtUsd(budget.spent_today_micros)} spent of ${fmtUsd(budget.cap_micros)} cap · ${fmtUsd(budget.remaining_micros)} remaining`
      )
    );
  }
  strip.appendChild(line);
  if (budget.spent_today_micros != null && budget.cap_micros > 0) {
    // Spent fraction: colour by how much cap is left, matching
    // the quota bars (low remaining = red).
    const left = budget.remaining_micros / budget.cap_micros;
    const bar = el("div", "quota-bar");
    bar.title = "Daily budget remaining";
    const fill = el(
      "div",
      "quota-fill" + (left < 0.1 ? " low" : left < 0.25 ? " mid" : "")
    );
    fill.style.width = Math.max(0, Math.min(100, left * 100)) + "%";
    bar.appendChild(fill);
    strip.appendChild(bar);
  }
  const meta = [`resets in ${fmtCountdown(budget.reset_in_ms, fetchedAt)} (UTC midnight)`];
  if (budget.spend_as_of_age_ms != null) {
    meta.push(`spend as of ${fmtAge(budget.spend_as_of_age_ms, fetchedAt)} ago`);
  }
  strip.appendChild(el("div", "quota-line", meta.join(" · ")));
}

// Worst-state badge: disabled/open/no-keys outrank cooling and
// degraded, which outrank unknown; green only when every model
// in view is healthy (unknown is not healthy).
function quotaWorstBadge(p) {
  const counts = p.health_counts || {};
  const keys = p.keys || {};
  const circuit = p.circuit || null;
  if (p.enabled === false) return badge("disabled", "err", "Stored but not serving");
  if (circuit && circuit.state === "open") return badge("circuit open", "err");
  if (keys.total > 0 && keys.healthy === 0) return badge("no healthy keys", "err");
  if (circuit && circuit.state === "half-open") return badge("circuit half-open", "warn");
  if (counts.cooling > 0) return badge(`cooling (${counts.cooling})`, "cooling");
  if (
    counts.degraded > 0 ||
    (circuit && circuit.state === "closed" && circuit.consecutive_failures > 0)
  ) {
    return badge("degraded", "degraded");
  }
  if (keys.total > 0 && keys.healthy < keys.total) return badge("keys cooling", "warn");
  if (counts.unknown > 0) return badge("unknown", "", "No health evidence for some models");
  if (counts.healthy > 0) return badge("healthy", "ok");
  return badge("unknown", "", "No health evidence yet");
}

function renderQuotaCard(p, models, healthData, fetchedAt) {
  const card = el("div", "quota-card");

  const head = el("div", "quota-head");
  const title = el("div");
  title.appendChild(el("span", "quota-provider", p.id));
  if (p.display_name && p.display_name !== p.id) {
    title.appendChild(el("div", "quota-display", p.display_name));
  }
  head.appendChild(title);
  head.appendChild(quotaWorstBadge(p));
  card.appendChild(head);

  // Keys / circuit / in-flight line.
  const keys = p.keys || { healthy: 0, total: 0, earliest_cooldown_ms: null };
  const parts = [];
  if (p.enabled === false) {
    parts.push(`disabled — not serving · ${keys.total} keys configured`);
  } else {
    parts.push(keys.total === 0 ? "no keys" : `keys ${keys.healthy}/${keys.total} healthy`);
    if (keys.earliest_cooldown_ms != null && keys.healthy < keys.total) {
      parts.push(`next key back in ${fmtCountdown(keys.earliest_cooldown_ms, fetchedAt)}`);
    }
    if (!p.circuit) {
      parts.push("circuit unknown");
    } else if (p.circuit.state === "open" && p.circuit.tripped_until_ms != null) {
      parts.push(`circuit open · probes in ${fmtCountdown(p.circuit.tripped_until_ms, fetchedAt)}`);
    } else if (p.circuit.state === "closed" && p.circuit.consecutive_failures > 0) {
      parts.push(`circuit closed · ${p.circuit.consecutive_failures} recent failures`);
    } else {
      parts.push(`circuit ${p.circuit.state}`);
    }
  }
  const inFlight = models.reduce((sum, m) => sum + (m.in_flight || 0), 0);
  if (inFlight > 0) parts.push(`${inFlight} in flight`);
  card.appendChild(el("div", "quota-line", parts.join(" · ")));

  // Model health counts (declared + tracked union, server-side).
  const counts = p.health_counts || {};
  const countParts = ["healthy", "cooling", "degraded", "unknown"]
    .filter((word) => counts[word] > 0)
    .map((word) => `${counts[word]} ${word}`);
  card.appendChild(
    el(
      "div",
      "quota-line",
      countParts.length ? `models: ${countParts.join(" · ")}` : "models: none declared or tracked"
    )
  );

  // Quota: lowest reported remaining, never summed. The bar
  // exists only when both limit and remaining are known.
  const quota = p.quota || {};
  const reporting =
    quota.models_declared > 0
      ? `${quota.models_reporting || 0} of ${quota.models_declared} models reporting quota`
      : quota.models_reporting > 0
        ? `${quota.models_reporting} passthrough models reporting quota · 0 declared`
        : "0 models declared";
  const lowest = quota.lowest_remaining || null;
  if (!lowest) {
    card.appendChild(
      el("div", "quota-unknown", `Quota unknown — no rate-limit headers seen · ${reporting}`)
    );
  } else {
    if (lowest.limit_requests != null && lowest.limit_requests > 0) {
      card.appendChild(
        quotaBar(
          lowest.remaining_requests / lowest.limit_requests,
          `${lowest.remaining_requests} of ${lowest.limit_requests} requests remaining (lowest reported)`
        )
      );
    }
    const resetPart = lowest.reset_clamped
      ? "reset ≥10m after report (≥10m hint capped)"
      : lowest.reset_in_ms == null
        ? "reset unknown"
        : `resets in ${fmtCountdown(lowest.reset_in_ms, fetchedAt)}`;
    card.appendChild(
      el(
        "div",
        "quota-line",
        `Lowest reported: ${bareModel(p.id, lowest.model)} · ${lowest.remaining_requests}` +
          `${lowest.limit_requests != null ? ` of ${lowest.limit_requests}` : ""} requests left · ` +
          `${resetPart} · reported ${fmtAge(lowest.age_ms, fetchedAt)} ago · ${reporting}`
      )
    );
  }

  // Configured RPM is the router's own cap, labelled as such
  // and kept separate from provider-reported quota above.
  const capped = models
    .filter((m) => m.rpm_limit != null)
    .sort((a, b) => String(a.model).localeCompare(String(b.model)));
  if (capped.length > 0) {
    const shown = capped.slice(0, 3).map((m) => {
      const left = m.rpm_remaining != null ? m.rpm_remaining : m.rpm_limit - (m.rpm_used || 0);
      const reset =
        m.rpm_reset_after_ms != null
          ? ` · resets in ${fmtCountdown(m.rpm_reset_after_ms, fetchedAt)}`
          : "";
      return `${bareModel(p.id, m.model)} ${m.rpm_used || 0}/${m.rpm_limit} used · ${left} left${reset}`;
    });
    if (capped.length > shown.length) shown.push(`+${capped.length - shown.length} more`);
    card.appendChild(
      el("div", "quota-line", `Router cap (configured RPM): ${shown.join("; ")}`)
    );
  }

  // Measured trailing-24h outcomes, pooled over served models.
  if (healthData.measured_available === false) {
    card.appendChild(
      el("div", "quota-unknown", "Measured unavailable — storage error (not zero traffic)")
    );
  } else if (!p.measured) {
    card.appendChild(el("div", "quota-unknown", "No measured traffic in 24h — unknown"));
  } else {
    const p50s = models
      .filter((m) => m.measured && m.measured.latency_p50_ms != null)
      .sort((a, b) => (b.measured.samples || 0) - (a.measured.samples || 0))
      .slice(0, 3)
      .map((m) => `${bareModel(p.id, m.model)} p50 ${m.measured.latency_p50_ms}ms`);
    const p50Part = p50s.length
      ? ` · ${p50s.join(" · ")}`
      : p.measured.success_samples === 0
        ? " · p50 unknown (no successes)"
        : "";
    card.appendChild(
      el(
        "div",
        "quota-line",
        `Measured 24h: ${(p.measured.success_rate * 100).toFixed(1)}% success · ${p.measured.samples} samples${p50Part}`
      )
    );
  }

  return card;
}

function renderQuota(healthData, statusData, fetchedAt) {
  // The budget strip rides /api/status, so it renders even
  // when /api/health failed.
  renderDailyBudget(statusData ? statusData.daily_budget : null, fetchedAt);
  const grid = $("quota-grid");
  const note = $("quota-note");
  if (!grid || !note) return;
  if (!healthData || !Array.isArray(healthData.providers)) {
    // Failed health fetch: clear the grid rather than leaving
    // stale cards standing as current.
    note.textContent = "unavailable (stale)";
    note.className = "badge err";
    grid.replaceChildren();
    return;
  }
  note.textContent = `${healthData.providers.length} providers`;
  note.className = "badge";
  const modelsByProvider = {};
  for (const m of healthData.models || []) {
    const provider = m.provider || String(m.model || "").split("/")[0];
    (modelsByProvider[provider] = modelsByProvider[provider] || []).push(m);
  }
  grid.replaceChildren(
    ...healthData.providers.map((p) =>
      renderQuotaCard(p, modelsByProvider[p.id] || [], healthData, fetchedAt)
    )
  );
  if (healthData.providers.length === 0) {
    grid.appendChild(el("p", "muted", "No providers configured — quota unknown."));
  }
}

function renderQuotaUnavailable() {
  const strip = $("daily-budget-strip");
  if (strip) {
    strip.hidden = true;
    strip.replaceChildren();
  }
  const grid = $("quota-grid");
  const note = $("quota-note");
  if (grid) grid.replaceChildren();
  if (note) {
    note.textContent = "unavailable (stale)";
    note.className = "badge err";
  }
}

// ---------------------------------------------------------------- ROLES / ASSIGNMENT

function renderRoleCard(roleKey, roleData) {
  const card = el("div", `role-card role-${roleKey}`);

  const header = el("div", "role-header");
  header.appendChild(el("span", "role-title", roleKey));
  const status = roleData.status || "unavailable";
  // "ready" is only proven when readiness.basis says a success
  // was actually observed; never_observed (or a missing basis)
  // is an untested route and renders neutral, distinct from a
  // proven-ready green badge.
  const basis = roleData.readiness?.basis;
  const provenReady = status === "ready" && basis === "observed_success";
  const untestedReady = status === "ready" && !provenReady;
  const statusCls = provenReady
    ? "ok"
    : status === "cooling"
      ? "cooling"
      : status === "rate_limited"
        ? "rate_limited"
        : "";
  const statusText =
    status === "rate_limited"
      ? "rate limited"
      : untestedReady
        ? basis === "never_observed"
          ? "ready (untested)"
          : "ready (unverified)"
        : status;
  header.appendChild(
    badge(
      statusText,
      statusCls,
      untestedReady
        ? "No successful request has been observed on this route yet"
        : undefined
    )
  );
  card.appendChild(header);

  const modelWrap = el("div");
  const model = roleData.model ? String(roleData.model) : "";
  if (!model) {
    modelWrap.appendChild(el("span", "muted", "(no model assigned)"));
  } else {
    const isVr = model.startsWith("VIBE_ROUTER_") || model.startsWith("VR_");
    modelWrap.appendChild(el("span", isVr ? "badge badge-vibe-router-combo" : "role-model", model));
    if (roleData.name) {
      modelWrap.appendChild(document.createTextNode(" "));
      modelWrap.appendChild(el("span", "muted font-xs", roleData.name));
    }
  }
  card.appendChild(modelWrap);

  const meta = el("div", "role-meta");
  meta.appendChild(badge(roleData.class || "generic", "role-class-badge"));
  if (roleData.context_window) {
    meta.appendChild(
      badge(
        `${fmtTokens(roleData.context_window)} ctx${roleData.context_window_defaulted ? " (default)" : ""}`,
        "role-class-badge",
        roleData.context_window_defaulted
          ? "Default figure — the model's actual context window is unknown"
          : undefined
      )
    );
  }
  if (roleData.recommended_ticket_size) {
    meta.appendChild(badge(`Ticket ${roleData.recommended_ticket_size}`, "role-class-badge"));
  }
  card.appendChild(meta);

  return card;
}

async function loadAssignment() {
  const grid = $("roles-full-grid");
  try {
    const data = await api("/api/assignment");
    $("assignment-refreshed").textContent = `Assignment refreshed: ${data.refreshed_at}`;
    const offlineBadge = $("assignment-offline-badge");
    const roles = Object.values(data.roles || {});
    // Green only with evidence: at least one role whose readiness
    // basis is an actually observed success. All-ready-but-never-
    // observed is "Ready (untested)" in amber, matching the cards —
    // never a green "Online Ready" over untested routes.
    const anyProven = roles.some(
      (r) => r.status === "ready" && r.readiness?.basis === "observed_success"
    );
    const allReady = roles.length > 0 && roles.every((r) => r.status === "ready");
    if (data.offline_fallback_recommended) {
      offlineBadge.textContent = "Offline Fallback Recommended";
      offlineBadge.className = "badge err";
    } else if (allReady && anyProven) {
      offlineBadge.textContent = "Online Ready";
      offlineBadge.className = "badge ok";
    } else if (allReady) {
      offlineBadge.textContent = "Ready (untested)";
      offlineBadge.className = "badge warn";
      offlineBadge.title = "Every role has an assigned model, but no successful request has been observed on any role route yet";
    } else {
      offlineBadge.textContent = "Roles not all ready";
      offlineBadge.className = "badge warn";
      offlineBadge.title = "";
    }
    grid.replaceChildren();
    for (const [key, role] of Object.entries(data.roles)) {
      grid.appendChild(renderRoleCard(key, role));
    }
  } catch (e) {
    // The badge and refresh line must not keep claiming readiness
    // or a fresh refresh time when the load just failed.
    const offlineBadge = $("assignment-offline-badge");
    offlineBadge.textContent = "Unavailable (stale)";
    offlineBadge.className = "badge err";
    offlineBadge.title = "";
    $("assignment-refreshed").textContent = "Assignment refresh failed — assignments unavailable";
    grid.replaceChildren(el("p", "muted", `Could not load assignments: ${e.message}`));
  }
}

async function loadAssignmentPreview() {
  try {
    const data = await api("/api/assignment");
    const previewGrid = $("roles-preview-grid");
    previewGrid.replaceChildren();
    for (const [key, role] of Object.entries(data.roles)) {
      previewGrid.appendChild(renderRoleCard(key, role));
    }
  } catch (e) {
    // Never leave the previous role cards standing as current.
    const previewGrid = $("roles-preview-grid");
    if (previewGrid) {
      previewGrid.replaceChildren(
        el("p", "muted", `Roles unavailable (stale): ${e.message}`)
      );
    }
  }
}

// ---------------------------------------------------------------- PROVIDERS

async function loadProviders() {
  try {
    const [providers, healthData] = await Promise.all([
      api("/api/providers"),
      api("/api/health").catch(() => null),
    ]);

    $("providers-count").textContent = `${providers.length} providers`;
    const rows = $("provider-rows");
    rows.replaceChildren();
    const providerNote = $("provider-note");
    providerNote.hidden = providers.length > 0;
    if (providers.length === 0) {
      providerNote.textContent =
        "No providers configured. Define providers in vibe-router.toml or add them via POST /api/providers.";
    }

    // healthData is null when /api/health failed: rows must
    // still render, with every circuit "unknown" — dereferencing
    // it here used to crash the whole providers page.
    const circuitMap = {};
    for (const c of healthData?.circuits || []) circuitMap[c.provider] = c;

    for (const p of providers) {
      const tr = el("tr");

      const modelsCell = td("");
      if (p.enabled === false) {
        modelsCell.appendChild(badge("disabled", "err", "Stored but not serving"));
        modelsCell.appendChild(document.createTextNode(" "));
      }
      if (p.models.length > 0) {
        for (const m of p.models) {
          const h = m.health || "unknown";
          const badgeCls = h === "healthy" ? "ok" : h === "cooling" ? "cooling" : h === "degraded" ? "degraded" : h === "rate_limited" ? "rate_limited" : "";
          modelsCell.appendChild(badge(m.id, badgeCls, `status: ${h}`));
          modelsCell.appendChild(document.createTextNode(" "));
        }
      } else {
        modelsCell.appendChild(
          el(
            "span",
            "muted font-xs",
            p.passthrough ? "(passthrough all)" : "(no models declared)"
          )
        );
      }

      const originCell = td("");
      originCell.appendChild(p.from_file ? badge("file", "") : badge("runtime", ""));
      originCell.appendChild(document.createTextNode(" "));
      const keyCount = p.key_count || 0;
      const healthyKeys = p.healthy_keys ?? keyCount;
      originCell.appendChild(
        keyCount === 0
          ? badge("no key", "")
          : badge(
              `${healthyKeys}/${keyCount} keys`,
              // Green only when every key is healthy; a partial
              // pool is degraded, not ok.
              healthyKeys === keyCount ? "ok" : healthyKeys === 0 ? "cooling" : "warn",
              "healthy / total keys"
            )
      );

      const circuit = circuitMap[p.id];
      // No health data (fetch failed) or no circuit entry is
      // "unknown", never a fabricated "closed (healthy)".
      const circuitState = !healthData ? "unknown" : circuit ? circuit.state : "unknown";
      const circuitBadge =
        p.enabled === false
          ? badge("not serving", "", "Provider disabled")
          : circuitState === "open"
            ? badge("circuit open", "err", "Circuit OPEN (5xx tripped)")
            : circuitState === "half-open"
              ? badge("circuit half-open", "warn", "Circuit HALF-OPEN (probing)")
              : circuitState === "closed" && circuit && circuit.consecutive_failures > 0
                ? badge(
                    `circuit closed · ${circuit.consecutive_failures} recent failure${circuit.consecutive_failures === 1 ? "" : "s"}`,
                    "degraded",
                    "Circuit CLOSED but the freshest verdicts are failures (below the trip threshold) — degraded, not healthy"
                  )
                : circuitState === "closed"
                  ? badge("circuit closed", "ok", "Circuit CLOSED (no recent failures)")
                : badge("circuit unknown", "", "No health data");

      tr.appendChild(td("mono font-bold", p.id));
      tr.appendChild(td("mono muted font-xs", p.base_url));
      tr.appendChild(modelsCell);
      tr.appendChild(originCell);
      tr.appendChild(td("", circuitBadge));
      rows.appendChild(tr);
    }
  } catch (e) {
    console.error("Failed to load providers:", e);
    $("providers-count").textContent = "unavailable (stale)";
    // Old rows must not stand as the current provider list.
    $("provider-rows").replaceChildren();
    const note = $("provider-note");
    note.hidden = false;
    note.textContent = `Could not load providers (unavailable): ${e.message}`;
  }
}

// ---------------------------------------------------------------- COMBOS

async function loadCombos() {
  try {
    const [combos, models] = await Promise.all([api("/api/combos"), api("/v1/models")]);

    $("combos-count").textContent = `${combos.length} combos`;
    $("combo-note").hidden = true;
    const list = $("combo-list");
    list.replaceChildren();

    const dl = $("model-list");
    dl.replaceChildren();
    for (const m of models.data || []) {
      const opt = el("option");
      opt.value = m.id;
      dl.appendChild(opt);
    }

    for (const c of combos) {
      // Origin comes from the server (`auto`/`origin`): generated
      // auto-combos are named after models, not a VR_ prefix.
      const isAuto = c.auto === true || c.origin === "auto";
      const div = el("div", `combo ${isAuto ? "is-vibe-router-combo is-vr-combo" : ""}`);

      div.appendChild(el("span", "name", c.name));
      if (isAuto) div.appendChild(badge("AUTO", "badge-vibe-router-combo", "Generated auto-combo"));
      div.appendChild(
        c.origin === "file" || (c.from_file && !c.shadowed_file)
          ? badge("file", "", "Declared in vibe-router.toml")
          : isAuto
            ? badge("generated", "", "Generated from same-model providers")
            : badge("runtime", "", "Authored in runtime")
      );
      if (c.shadowed_file) {
        div.appendChild(
          badge("shadows file", "warn", "Runtime combo shadows the file combo of the same name; deleting it restores the file combo")
        );
      }
      div.appendChild(el("span", "chain", c.models.join(" → ")));

      const actions = el("span", "actions");
      const testBtn = el("button", "btn-test-combo", "Select Test");
      testBtn.dataset.name = c.name;
      testBtn.addEventListener("click", () => {
        $("test-model").value = c.name;
        showPage("combos");
        $("test-prompt").focus();
      });
      actions.appendChild(testBtn);

      // Delete only for runtime combos (including one shadowing
      // a file combo — deleting it restores the file version).
      // File combos are config-managed; auto/catalog combos
      // would simply regenerate.
      if (c.origin === "runtime" && !isAuto) {
        const delBtn = el("button", "btn-del danger", "Delete");
        delBtn.dataset.name = c.name;
        delBtn.addEventListener("click", async () => {
          if (!confirm(`Delete runtime combo "${c.name}"?`)) return;
          try {
            await api(`/api/combos/${encodeURIComponent(c.name)}`, { method: "DELETE" });
            loadCombos();
          } catch (e) {
            alert(`Delete failed: ${e.message}`);
          }
        });
        actions.appendChild(delBtn);
      }

      div.appendChild(actions);
      list.appendChild(div);
    }
  } catch (e) {
    console.error("Failed to load combos:", e);
    $("combos-count").textContent = "unavailable (stale)";
    $("combo-list").replaceChildren();
    const note = $("combo-note");
    note.hidden = false;
    note.textContent = `Could not load combos (unavailable): ${e.message}`;
  }
}

$("combo-save")?.addEventListener("click", async () => {
  const msg = $("combo-message");
  msg.textContent = "";
  const name = $("combo-name").value.trim();
  const models = $("combo-models").value.split(",").map((s) => s.trim()).filter(Boolean);

  if (!name || models.length === 0) {
    msg.textContent = "Name and at least one model required.";
    return;
  }
  // Omit an empty description: the API preserves the stored
  // one on omit, so a blank box cannot erase it on save.
  const description = $("combo-desc").value;
  try {
    await api("/api/combos", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name, ...(description ? { description } : {}), models }),
    });
    $("combo-name").value = "";
    $("combo-desc").value = "";
    $("combo-models").value = "";
    msg.textContent = "Saved!";
    setTimeout(() => { msg.textContent = ""; }, 2000);
    loadCombos();
  } catch (e) {
    msg.textContent = "Save failed: " + e.message;
  }
});

// ---------------------------------------------------------------- VIRTUAL ALIASES

async function loadAliases() {
  try {
    const data = await api("/api/aliases");
    const aliases = data.aliases || {};
    const keys = Object.keys(aliases);
    $("aliases-count").textContent = `${keys.length} aliases`;
    const tbody = $("alias-rows");
    tbody.replaceChildren();
    const aliasNote = $("alias-note");
    aliasNote.hidden = keys.length > 0;
    if (keys.length === 0) aliasNote.textContent = "No virtual aliases configured yet.";

    for (const key of keys) {
      const tr = el("tr");
      tr.appendChild(td("mono font-bold", key));
      tr.appendChild(td("mono muted font-xs", aliases[key]));

      const actionCell = td("right");
      const delBtn = el("button", "btn-del danger font-xs", "Delete");
      delBtn.dataset.alias = key;
      delBtn.addEventListener("click", async () => {
        if (!confirm(`Delete alias "${key}"?`)) return;
        try {
          await api(`/api/aliases/${encodeURIComponent(key)}`, { method: "DELETE" });
          loadAliases();
        } catch (e) {
          alert(`Delete failed: ${e.message}`);
        }
      });
      actionCell.appendChild(delBtn);
      tr.appendChild(actionCell);
      tbody.appendChild(tr);
    }
  } catch (e) {
    console.error("Failed to load aliases:", e);
    $("aliases-count").textContent = "unavailable (stale)";
    $("alias-rows").replaceChildren();
    const note = $("alias-note");
    note.hidden = false;
    note.textContent = `Could not load aliases (unavailable): ${e.message}`;
  }
}

$("alias-save")?.addEventListener("click", async () => {
  const msg = $("alias-message");
  msg.textContent = "";
  const alias = $("alias-name").value.trim();
  const target = $("alias-target").value.trim();

  if (!alias || !target) {
    msg.textContent = "Alias and target required.";
    return;
  }
  try {
    await api("/api/aliases", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ alias, target }),
    });
    $("alias-name").value = "";
    $("alias-target").value = "";
    msg.textContent = "Alias saved!";
    setTimeout(() => { msg.textContent = ""; }, 2000);
    loadAliases();
  } catch (e) {
    msg.textContent = "Save failed: " + e.message;
  }
});

// ---------------------------------------------------------------- PROXIES & RELAY

async function loadProxies() {
  try {
    const data = await api("/api/proxies");
    const proxies = data.proxies || [];
    $("proxies-count").textContent = `${proxies.length} proxies`;
    const tbody = $("proxy-rows");
    tbody.replaceChildren();
    const proxyNote = $("proxy-note");
    proxyNote.hidden = proxies.length > 0;
    if (proxies.length === 0) proxyNote.textContent = "No tagged proxies registered yet.";

    for (const p of proxies) {
      const tr = el("tr");
      tr.appendChild(td("mono font-bold", p.id));
      tr.appendChild(td("", badge(p.tag, p.tag === "cf-worker" ? "badge-vibe-router-combo" : "ok")));
      tr.appendChild(td("mono muted font-xs", p.url));
      tr.appendChild(td("", p.enabled ? badge("active", "ok") : badge("disabled", "cooling")));

      const actionCell = td("right");
      const delBtn = el("button", "btn-del danger font-xs", "Delete");
      delBtn.dataset.id = p.id;
      delBtn.addEventListener("click", async () => {
        if (!confirm(`Remove proxy "${p.id}"?`)) return;
        try {
          await api(`/api/proxies/${encodeURIComponent(p.id)}`, { method: "DELETE" });
          loadProxies();
        } catch (e) {
          alert(`Delete failed: ${e.message}`);
        }
      });
      actionCell.appendChild(delBtn);
      tr.appendChild(actionCell);
      tbody.appendChild(tr);
    }
  } catch (e) {
    console.error("Failed to load proxies:", e);
    $("proxies-count").textContent = "unavailable (stale)";
    $("proxy-rows").replaceChildren();
    const note = $("proxy-note");
    note.hidden = false;
    note.textContent = `Could not load proxies (unavailable): ${e.message}`;
  }
}

// Derive a proxy id from the URL's host, port, and path only —
// never userinfo or query/fragment (mirrors the CLI's
// derive_proxy_id). Deriving from the raw URL minted an id
// containing the password, which then persisted and listed
// (GET /api/proxies redacts the url, not the id).
function deriveProxyId(url) {
  const rest = url.includes("://") ? url.split("://").slice(1).join("://") : url;
  const authorityEnd = rest.search(/[/?#]/);
  const authority = authorityEnd === -1 ? rest : rest.slice(0, authorityEnd);
  const hostPort = authority.slice(authority.lastIndexOf("@") + 1);
  let path = "";
  if (authorityEnd !== -1 && rest[authorityEnd] === "/") {
    const tail = rest.slice(authorityEnd);
    const pathEnd = tail.search(/[?#]/);
    path = pathEnd === -1 ? tail : tail.slice(0, pathEnd);
  }
  const id = (hostPort + path)
    .replace(/[^a-zA-Z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return id || "proxy";
}

$("proxy-save")?.addEventListener("click", async () => {
  const msg = $("proxy-message");
  msg.textContent = "";
  const url = $("proxy-url").value.trim();
  const tag = $("proxy-tag").value;
  const customId = $("proxy-id").value.trim();

  if (!url) {
    msg.textContent = "Proxy URL required.";
    return;
  }
  const id = customId || deriveProxyId(url);

  try {
    // Omit enabled/weight: the admin API preserves the stored
    // pair on update (hardcoding them silently re-enabled a
    // disabled proxy and reset its weight).
    const result = await api("/api/proxies", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ id, url, tag }),
    });
    $("proxy-url").value = "";
    $("proxy-id").value = "";
    msg.textContent =
      result?.outcome === "updated"
        ? "Proxy updated!"
        : result?.outcome === "unchanged"
          ? "Proxy already exists (unchanged)."
          : "Proxy added!";
    setTimeout(() => { msg.textContent = ""; }, 2000);
    loadProxies();
  } catch (e) {
    msg.textContent = "Add failed: " + e.message;
  }
});

$("btn-copy-worker-script")?.addEventListener("click", async () => {
  const btn = $("btn-copy-worker-script");
  try {
    const resp = await authFetch("/api/relay/worker.js");
    if (!resp.ok) {
      // Never copy an error envelope to the clipboard as if it
      // were the worker script.
      throw new Error(`server returned ${resp.status}`);
    }
    const script = await resp.text();
    await navigator.clipboard.writeText(script);
    const orig = btn.textContent;
    btn.textContent = "✓ Copied to Clipboard!";
    setTimeout(() => { btn.textContent = orig; }, 2500);
  } catch (e) {
    alert(`Could not copy script: ${e.message}. Open /api/relay/worker.js in your browser.`);
  }
});

// ---------------------------------------------------------------- COSTS & LATENCY

async function loadCosts() {
  try {
    const data = await api("/api/costs");
    const m = data.metrics || {};
    const b = data.breakdown || {};

    $("costs-total-spend").textContent = fmtUsd(b.total_micros || 0);
    // Zero requests: latency is n/a, never a measured-looking 0 ms.
    $("costs-avg-lat").textContent = m.requests > 0 ? `${m.avg_latency_ms || 0} ms` : "n/a";
    $("costs-p50").textContent = m.requests > 0 ? `${m.p50_latency_ms || 0} ms` : "n/a";
    $("costs-p95-p99").textContent =
      m.requests > 0 ? `${m.p95_latency_ms || 0} / ${m.p99_latency_ms || 0} ms` : "n/a";

    const fillSpend = (tbodyId, entries) => {
      const tbody = $(tbodyId);
      tbody.replaceChildren();
      for (const [name, line] of Object.entries(entries || {})) {
        const tr = el("tr");
        tr.appendChild(td("mono font-bold", name));
        tr.appendChild(td("", fmtTokens(line.requests)));
        tr.appendChild(td("", fmtTokens(line.prompt_tokens)));
        tr.appendChild(td("", fmtTokens(line.cache_read_input_tokens)));
        tr.appendChild(td("", fmtTokens(line.cache_creation_input_tokens)));
        tr.appendChild(td("", fmtTokens(line.completion_tokens)));
        tr.appendChild(td("right mono font-bold ok", fmtUsd(line.cost_micros)));
        tbody.appendChild(tr);
      }
    };
    fillSpend("costs-provider-rows", b.by_provider);
    fillSpend("costs-model-rows", b.by_model);
    const unpriced = b.unpriced_rows || 0;
    const note = $("costs-unpriced-note");
    note.hidden = unpriced === 0;
    if (unpriced > 0) {
      note.textContent = `Warning: ${unpriced} requests were served without a declared pricing rate — total spend is understated.`;
    }
  } catch (e) {
    console.error("Failed to load costs:", e);
    $("costs-total-spend").textContent = "unavailable";
    $("costs-avg-lat").textContent = "unavailable";
    $("costs-p50").textContent = "unavailable";
    $("costs-p95-p99").textContent = "unavailable";
    // The spend tables must not keep the previous load's rows
    // standing as current figures.
    $("costs-provider-rows").replaceChildren();
    $("costs-model-rows").replaceChildren();
    const note = $("costs-unpriced-note");
    note.hidden = false;
    note.textContent = `Could not load costs (unavailable): ${e.message}`;
  }
}

$("btn-refresh-costs")?.addEventListener("click", loadCosts);

// ---------------------------------------------------------------- PLAYGROUND TESTER

$("btn-run-test")?.addEventListener("click", async () => {
  const model = $("test-model").value.trim();
  const prompt = $("test-prompt").value.trim();
  const outBox = $("test-output-box");
  const statusEl = $("test-status");

  if (!model) {
    statusEl.textContent = "Specify a target model, combo, or alias";
    return;
  }

  statusEl.textContent = "Connecting...";
  outBox.hidden = false;
  outBox.textContent = "";

  const t0 = performance.now();
  try {
    const resp = await authFetch("/v1/chat/completions", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        model,
        messages: [{ role: "user", content: prompt }],
        stream: true,
      }),
    });

    if (!resp.ok) {
      let errText = resp.statusText;
      try {
        const errJson = await resp.json();
        errText = errJson.error?.message || errText;
      } catch {}
      if (resp.status === 401) {
        // The playground spends inference quota, so it needs an
        // inference key (server.api_keys); a distinct admin key
        // (server.admin_keys) alone cannot run it.
        errText +=
          " — the playground requires an inference API key (server.api_keys); an admin-only key cannot spend inference quota.";
      }
      outBox.textContent = `[HTTP ${resp.status}] ${errText}`;
      statusEl.textContent = `Failed in ${(performance.now() - t0).toFixed(0)}ms`;
      return;
    }

    statusEl.textContent = "Streaming response...";
    const reader = resp.body.getReader();
    const decoder = new TextDecoder();
    let text = "";

    // SSE events: a payload may span several `data:` lines
    // (joined with "\n"); the event ends at a blank line. Strip
    // exactly one leading space after the colon, per spec.
    // A terminal failure after commit arrives as an in-stream
    // `data: {"error": ...}` frame with no [DONE] (an upstream
    // error chunk may even be followed by [DONE]): track both
    // so neither reads as "Completed".
    let dataLines = [];
    let sawDone = false;
    let streamError = null;
    const flushSseEvent = () => {
      if (dataLines.length === 0) return;
      const dataStr = dataLines.join("\n");
      dataLines = [];
      if (dataStr === "[DONE]") {
        sawDone = true;
        return;
      }
      try {
        const parsed = JSON.parse(dataStr);
        if (parsed.error) {
          streamError =
            typeof parsed.error === "string"
              ? parsed.error
              : parsed.error.message || JSON.stringify(parsed.error);
          return;
        }
        if (parsed.choices?.[0]?.finish_reason === "error") {
          streamError = streamError || "upstream reported finish_reason: error";
        }
        const delta = parsed.choices?.[0]?.delta?.content || "";
        text += delta;
        outBox.textContent = text;
      } catch {}
    };
    const handleSseLine = (line) => {
      const bare = line.endsWith("\r") ? line.slice(0, -1) : line;
      if (bare === "") {
        flushSseEvent();
      } else if (bare.startsWith("data:")) {
        const rest = bare.slice(5);
        dataLines.push(rest.startsWith(" ") ? rest.slice(1) : rest);
      }
    };

    // A network chunk can split an SSE line anywhere: buffer the
    // trailing partial line across chunks and only parse whole
    // lines, then flush whatever remains at end of stream.
    let sseBuffer = "";
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      sseBuffer += decoder.decode(value, { stream: true });
      const lines = sseBuffer.split("\n");
      sseBuffer = lines.pop();
      for (const line of lines) handleSseLine(line);
    }
    sseBuffer += decoder.decode();
    if (sseBuffer.trim()) handleSseLine(sseBuffer);
    flushSseEvent();
    const elapsed = (performance.now() - t0).toFixed(0);
    if (streamError) {
      outBox.textContent = text ? `${text}\n[error] ${streamError}` : `[error] ${streamError}`;
      statusEl.textContent = `Failed in ${elapsed}ms: ${streamError}`;
    } else if (!sawDone) {
      statusEl.textContent = `Truncated in ${elapsed}ms (stream ended without [DONE])`;
    } else {
      statusEl.textContent = `Completed in ${elapsed}ms`;
    }
    loadStatus();
  } catch (e) {
    outBox.textContent = `Error: ${e.message}`;
    statusEl.textContent = "Execution failed";
  }
});

// ---------------------------------------------------------------- FREE TIERS
//
// Catalog-stated free quota only (/api/free-tiers). Unknown is
// rendered as unknown / not stated — never unlimited, never
// zero. Identical stated limit sets arrive collapsed from the
// server and are shown once, never multiplied by model count.
// Totals are labelled sum-of-stated-only with the count of
// providers that have no stated estimate beside them.

const LIMIT_DIMENSIONS = [
  ["rpm", "requests/min"],
  ["rpd", "requests/day"],
  ["rpw", "requests/week"],
  ["rpmo", "requests/month"],
  ["tpm", "tokens/min"],
  ["tpd", "tokens/day"],
  ["tpw", "tokens/week"],
  ["tpmo", "tokens/month"],
  ["concurrency", "concurrent"],
];

function fmtCount(n) {
  return Number(n).toLocaleString("en-US");
}

function estimateText(estimate, unit) {
  if (!estimate) return null;
  const basis =
    estimate.basis === "stated_monthly"
      ? "stated monthly limit"
      : estimate.basis === "stated_daily_x30"
        ? "stated daily limit × 30 days"
        : "smaller of stated daily × 30 and stated monthly limit";
  return `≈ ${fmtCount(estimate.value)} ${unit}/month (${basis})`;
}

function renderFreeTierCard(p) {
  const card = el("div", "quota-card");
  const head = el("div", "quota-head");
  const title = el("div");
  title.appendChild(el("span", "quota-provider", p.id));
  if (p.display_name && p.display_name !== p.id) {
    title.appendChild(el("div", "quota-display", p.display_name));
  }
  head.appendChild(title);
  head.appendChild(
    p.models_with_stated_quota > 0
      ? badge("stated limits", "ok")
      : badge("quota unknown", "warn", "No catalog source stated a free-tier limit")
  );
  card.appendChild(head);

  card.appendChild(el("div", "quota-line", p.base_url || "endpoint unknown"));
  const freeParts = [];
  if (p.free_models > 0) freeParts.push(`${p.free_models} known-free`);
  if (p.paid_models > 0) freeParts.push(`${p.paid_models} known-paid`);
  if (p.unknown_free_models > 0) freeParts.push(`${p.unknown_free_models} free/paid unknown`);
  card.appendChild(
    el(
      "div",
      "quota-line",
      `models: ${p.models_total} · ${p.models_with_stated_quota} with stated quota · ` +
        `${p.models_unknown_quota} quota unknown / not stated` +
        (freeParts.length ? ` · ${freeParts.join(" · ")}` : "")
    )
  );
  if (p.billing) {
    card.appendChild(el("div", "quota-line", `billing: ${p.billing} (operator-declared)`));
  }
  if (p.duplicate_of) {
    card.appendChild(
      el(
        "div",
        "quota-unknown",
        `Duplicate registration of ${p.duplicate_of} (identical endpoint + stated limits) — counted once in totals.`
      )
    );
  }

  const sets = Array.isArray(p.limit_sets) ? p.limit_sets : [];
  if (sets.length === 0) {
    card.appendChild(
      el("div", "quota-unknown", "Free quota unknown — no stated limits in the catalog.")
    );
  }
  for (const set of sets) {
    const limits = set.limits || {};
    const stated = LIMIT_DIMENSIONS.filter(([key]) => limits[key] != null).map(
      ([key, label]) => `${fmtCount(limits[key])} ${label}`
    );
    card.appendChild(
      el(
        "div",
        "quota-line",
        stated.length
          ? `Stated: ${stated.join(" · ")}`
          : "Stated: no numeric quota (note only) — quota unknown"
      )
    );
    const meta = [];
    if (limits.basis) meta.push(`basis ${limits.basis}`);
    if (limits.reset_window) meta.push(`resets ${limits.reset_window}`);
    if (limits.source) meta.push(`source ${limits.source}`);
    if (meta.length) card.appendChild(el("div", "quota-line", meta.join(" · ")));
    const modelNames = Array.isArray(set.models) ? set.models : [];
    const shown = modelNames.slice(0, 4).join(", ");
    card.appendChild(
      el(
        "div",
        "quota-line",
        `stated identically for ${set.model_count} model${set.model_count === 1 ? "" : "s"}` +
          (shown ? `: ${shown}` : "") +
          (modelNames.length > 4 ? ` +${modelNames.length - 4} more` : "") +
          " — shown once, never multiplied (sharing per account vs per model is not stated)"
      )
    );
    const estimates = [
      estimateText(set.monthly_requests_estimate, "requests"),
      estimateText(set.monthly_tokens_estimate, "tokens"),
    ].filter(Boolean);
    card.appendChild(
      el(
        "div",
        estimates.length ? "quota-line" : "quota-unknown",
        estimates.length
          ? `Monthly estimate: ${estimates.join(" · ")}`
          : "Monthly estimate unknown — no stated daily or monthly limit."
      )
    );
  }
  if (sets.length > 1) {
    card.appendChild(
      el(
        "div",
        "quota-unknown",
        "Multiple distinct stated limit sets — no provider monthly estimate (sets are not summed; sharing is unknown)."
      )
    );
  }
  return card;
}

async function loadFreeTiers() {
  const grid = $("free-tiers-grid");
  const note = $("free-tiers-note");
  const totalsBox = $("free-tiers-totals");
  try {
    const data = await api("/api/free-tiers");
    const providers = Array.isArray(data.providers) ? data.providers : [];
    const totals = data.totals || {};
    grid.replaceChildren(...providers.map(renderFreeTierCard));
    note.hidden = providers.length > 0;
    if (providers.length === 0) {
      note.textContent = "No registered providers — free quota unknown.";
    }
    totalsBox.replaceChildren();
    const reqTotal = totals.monthly_requests_estimate_stated_only;
    const tokTotal = totals.monthly_tokens_estimate_stated_only;
    totalsBox.appendChild(
      el(
        "div",
        "quota-line",
        reqTotal != null
          ? `Sum of stated-only monthly requests estimate: ≈ ${fmtCount(reqTotal)} requests/month ` +
              `from ${totals.providers_counted_in_requests_total} provider(s); ` +
              `${totals.providers_without_monthly_requests_estimate} of ${totals.providers_total} ` +
              `providers have no stated monthly requests estimate (unknown, not zero).`
          : `Monthly requests total unknown — no provider has a stated daily/monthly requests ` +
              `limit on known-free models (${totals.providers_without_monthly_requests_estimate} of ` +
              `${totals.providers_total} providers without a stated estimate).`
      )
    );
    totalsBox.appendChild(
      el(
        "div",
        "quota-line",
        tokTotal != null
          ? `Sum of stated-only monthly tokens estimate: ≈ ${fmtCount(tokTotal)} tokens/month ` +
              `from ${totals.providers_counted_in_tokens_total} provider(s); ` +
              `${totals.providers_without_monthly_tokens_estimate} of ${totals.providers_total} ` +
              `providers have no stated monthly tokens estimate (unknown, not zero).`
          : `Monthly tokens total unknown — no provider has a stated daily/monthly tokens ` +
              `limit on known-free models (${totals.providers_without_monthly_tokens_estimate} of ` +
              `${totals.providers_total} providers without a stated estimate).`
      )
    );
    totalsBox.appendChild(
      el(
        "div",
        "quota-line",
        `Providers with stated quota: ${totals.providers_with_stated_quota} · ` +
          `quota unknown / not stated: ${totals.providers_unknown_quota}` +
          (Array.isArray(totals.duplicate_registrations_excluded) &&
          totals.duplicate_registrations_excluded.length
            ? ` · duplicate registrations counted once: ${totals.duplicate_registrations_excluded.join(", ")}`
            : "")
      )
    );
    totalsBox.hidden = false;
  } catch (e) {
    grid.replaceChildren();
    totalsBox.hidden = true;
    totalsBox.replaceChildren();
    note.hidden = false;
    note.textContent = `Could not load free tiers (unavailable): ${e.message}`;
  }
}

// ---------------------------------------------------------------- CONNECT

// Tool order matches the server renderer's presentation order.
const CONNECT_TOOLS = ["claude-code", "codex", "cursor", "cline", "opencode", "openai"];

async function loadConnect() {
  const list = $("connect-list");
  const note = $("connect-note");
  try {
    const data = await api("/api/connect");
    list.replaceChildren();
    note.hidden = true;
    for (const id of CONNECT_TOOLS) {
      const tool = data.tools?.[id];
      if (!tool) continue;
      const card = el("div", "connect-card");
      const head = el("div", "connect-head");
      head.appendChild(el("h3", null, tool.title || id));
      const copyBtn = el("button", "btn-primary font-xs", "Copy");
      copyBtn.addEventListener("click", async () => {
        try {
          await navigator.clipboard.writeText(tool.snippet);
          copyBtn.textContent = "✓ Copied";
        } catch {
          copyBtn.textContent = "Copy failed — select manually";
        }
        setTimeout(() => { copyBtn.textContent = "Copy"; }, 2500);
      });
      head.appendChild(copyBtn);
      card.appendChild(head);
      for (const warning of tool.warnings || []) {
        card.appendChild(el("p", "connect-warning", "⚠ " + warning));
      }
      // Snippet text is server-rendered but still inserted with
      // textContent only, like every dynamic value here.
      card.appendChild(el("pre", "connect-snippet mono", tool.snippet));
      list.appendChild(card);
    }
    if (list.childElementCount === 0) {
      note.hidden = false;
      note.textContent = "No snippets returned by the server.";
    }
  } catch (e) {
    list.replaceChildren();
    note.hidden = false;
    note.textContent = `Could not load connection snippets: ${e.message}`;
  }
}

// ---------------------------------------------------------------- USAGE LOG

async function loadUsage() {
  try {
    const rows = await api("/api/usage/recent?limit=50");
    const tbody = $("usage-rows");
    tbody.replaceChildren();
    const usageNote = $("usage-note");
    usageNote.hidden = rows.length > 0;
    if (rows.length === 0) usageNote.textContent = "No requests recorded yet.";

    for (const r of rows) {
      const isEst = r.usage_estimated;
      const prefix = isEst ? "~" : "";
      const promptTok = r.prompt_tokens ? `${prefix}${fmtTokens(r.prompt_tokens)}` : "0";
      const compTok = r.completion_tokens ? `${prefix}${fmtTokens(r.completion_tokens)}` : "0";

      const tokenCell = td("mono right", `${promptTok} / ${compTok}`);
      // Per-request prompt-cache subsets of the prompt total,
      // shown only when nonzero so cache-free rows stay clean.
      const cacheParts = [];
      if (r.cache_read_input_tokens) {
        cacheParts.push(`cache read ${fmtTokens(r.cache_read_input_tokens)}`);
      }
      if (r.cache_creation_input_tokens) {
        cacheParts.push(`cache creation ${fmtTokens(r.cache_creation_input_tokens)}`);
      }
      if (cacheParts.length > 0) {
        const cacheLine = el("div", "muted font-xs", cacheParts.join(" · "));
        cacheLine.title = "Prompt-cache tokens, already included in the prompt total";
        tokenCell.appendChild(cacheLine);
      }
      if (isEst) {
        tokenCell.appendChild(document.createTextNode(" "));
        const est = el("span", "estimated", "~est");
        est.title = "Estimated, not reported by provider";
        tokenCell.appendChild(est);
      }

      const tr = el("tr");
      tr.appendChild(td("mono muted font-xs", fmtTime(r.ts_ms)));
      tr.appendChild(td("mono font-bold", r.requested_model));
      tr.appendChild(td("mono muted font-xs", `${r.provider || "—"} / ${r.served_model || "—"}`));
      tr.appendChild(td("", badge(r.status, r.status < 300 ? "ok" : "err")));
      tr.appendChild(tokenCell);
      tr.appendChild(td("mono right muted font-xs", `${r.latency_ms} ms`));
      tbody.appendChild(tr);
    }
  } catch (e) {
    console.error("Failed to load usage:", e);
    $("usage-rows").replaceChildren();
    const note = $("usage-note");
    note.hidden = false;
    note.textContent = `Could not load usage (unavailable): ${e.message}`;
  }
}

// ---------------------------------------------------------------- INIT

initTheme();
initKeyUI();
loadStatus();
$("btn-refresh-status")?.addEventListener("click", loadStatus);
$("btn-refresh-connect")?.addEventListener("click", loadConnect);
$("btn-refresh-free-tiers")?.addEventListener("click", loadFreeTiers);
setInterval(loadStatus, 5000);