//! Static UI assets, embedded at compile time.
//!
//! Plain HTML/CSS/vanilla JS — no framework, no build step, no Node. The
//! whole dashboard is a handful of files here; `rust-embed` bakes them into
//! the binary so the single-binary promise holds: there is nothing to install
//! alongside it and no directory to get wrong on a VPS.
//!
//! In release builds the bytes are a static slice with zero runtime cost; in
//! debug builds rust-embed reads from disk so UI edits show up on refresh
//! without recompiling. Both modes return the same `Cow<'static, [u8]>`, so
//! callers cannot tell the difference.

#![forbid(unsafe_code)]

use std::borrow::Cow;

use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "assets/"]
pub struct Assets;

/// An embedded asset: its bytes and the content type to serve them with.
pub struct Asset {
    pub data: Cow<'static, [u8]>,
    pub mime: &'static str,
}

/// Look up an embedded asset by path (leading `/` tolerated).
pub fn get(path: &str) -> Option<Asset> {
    let file = Assets::get(path.trim_start_matches('/'))?;
    Some(Asset {
        data: file.data,
        mime: mime_for(path),
    })
}

/// The single-page dashboard, always served at `/`.
pub fn index() -> Option<Asset> {
    get("index.html")
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_is_embedded() {
        assert!(
            index().is_some(),
            "index.html must be compiled into the binary"
        );
    }

    #[test]
    fn known_assets_resolve_with_types() {
        let css = get("app.css").expect("app.css embedded");
        assert!(css.mime.starts_with("text/css"));
        assert!(!css.data.is_empty());

        let js = get("app.js").expect("app.js embedded");
        assert!(js.mime.starts_with("application/javascript"));
        // The estimate marker contract: the UI must flag estimated usage.
        assert!(
            String::from_utf8_lossy(&js.data).contains("usage_estimated"),
            "app.js must render the estimated-usage marker"
        );
    }

    #[test]
    fn unknown_paths_miss() {
        assert!(get("nope.html").is_none());
    }

    #[test]
    fn paths_tolerate_leading_slash() {
        assert!(get("/index.html").is_some());
    }

    #[test]
    fn dashboard_js_honesty_contracts() {
        // String contracts for behaviours with no JS test runner
        // in this repo (the file also passes `node --check`):
        // a syntax error once shipped (`});` closing two async
        // functions) and killed the whole dashboard silently.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        assert!(
            !js.contains("console.error(\"Failed to load aliases:\", e);\n  }\n});"),
            "loadAliases must close with a brace, not a paren-brace"
        );
        assert!(
            !js.contains("console.error(\"Failed to load proxies:\", e);\n  }\n});"),
            "loadProxies must close with a brace, not a paren-brace"
        );
        for needle in [
            "unpriced",           // unpriced-rows warning surfaces
            "unavailable",        // fetch failure != $0/healthy
            "resp.ok",            // relay copy checks status
            "Delete failed",      // delete failures surface
            "no models declared", // empty non-passthrough provider
            "context_window_defaulted",
            "shadowed_file",
            // M1: a failed /api/health (null) must not crash the
            // providers page; circuits render "unknown".
            "healthData?.circuits",
            "circuit unknown",
            // M2: every loader marks failure visibly instead of
            // leaving stale data standing as current.
            "Could not load combos (unavailable)",
            "Could not load aliases (unavailable)",
            "Could not load proxies (unavailable)",
            "Could not load usage (unavailable)",
            "Could not load providers (unavailable)",
            "Could not load costs (unavailable)",
            "Roles unavailable (stale)",
            "Unavailable (stale)",
            "Assignment refresh failed — assignments unavailable",
            "unavailable (stale)",
            // M3: no-evidence / degraded health is never green,
            // and an untested role is distinct from proven ready.
            "Circuits: no data yet",
            "HALF-OPEN (probing)",
            "degraded (recent failures)",
            "never_observed",
            "ready (untested)",
            "observed_success",
            // M4: playground SSE lines split across chunks are
            // buffered, and the remainder flushes at stream end.
            "sseBuffer",
            "lines.pop()",
            "handleSseLine(sseBuffer)",
            // L1: Client Auth reads inference semantics.
            "inference_auth_required",
            // L3 cheap wins.
            "<$0.0001",
            "no cache traffic yet",
            "healthyKeys === keyCount",
            // L4: a 401 drops the stored bad admin key.
            "clearAdminKey()",
            // L6 cheap wins: blocked storage cannot kill the
            // dashboard, and the status poll cannot overlap.
            "safeStorageGet",
            "safeStorageSet",
            "safeStorageRemove",
            "statusLoadInFlight",
            // Wave 19: prompt-cache token subsets display in the
            // status token card and the spend tables (the fields
            // ride /api/costs metrics + breakdown lines).
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "stat-tokens-cache-read",
            "stat-tokens-cache-creation",
            // Wave 19 batch 3: /api/usage/totals carries the cache
            // subsets for the status card, and each
            // /api/usage/recent row carries them for the Recent
            // Request Log (shown only when nonzero).
            "totals.cache_read_input_tokens",
            "totals.cache_creation_input_tokens",
            "r.cache_read_input_tokens",
            "r.cache_creation_input_tokens",
            "cache read ",
            "cache creation ",
            // Wave 26 batch C: the Roles header badge is green
            // only with an observed success, the refresh line is
            // not a "sync", open-admin exposure is named, and the
            // version comes from the status payload.
            "Assignment refreshed:",
            "Ready (untested)",
            "Roles not all ready",
            "anyProven",
            "open-auth-badge",
            "admin_auth_required === false",
            "statusData.version",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        // Direct storage access outside the safe wrappers would
        // reintroduce the blocked-storage crash.
        assert!(
            !js.contains("sessionStorage.getItem")
                && !js.contains("sessionStorage.setItem")
                && !js.contains("localStorage.getItem")
                && !js.contains("localStorage.setItem"),
            "storage access must go through the safe wrappers"
        );
        // The silent-catch loaders are gone: no catch may only log.
        for silent in [
            "console.error(\"Failed to load combos:\", e);\n  }\n}",
            "console.error(\"Failed to load aliases:\", e);\n  }\n}",
            "console.error(\"Failed to load proxies:\", e);\n  }\n}",
            "console.error(\"Failed to load usage:\", e);\n  }\n}",
            "Silent on background preview error",
        ] {
            assert!(
                !js.contains(silent),
                "silent loader catch remains: {silent}"
            );
        }
        let html = String::from_utf8_lossy(&index().unwrap().data).into_owned();
        assert!(
            html.contains("Recorded Tokens (incl. estimates"),
            "token card must not claim provider-reported for estimated/cache rows"
        );
        assert!(!html.contains("Provider-Reported Tokens"));
        // M2: initial placeholders must not claim online/empty
        // before the first successful load.
        assert!(!html.contains("Online Active"));
        assert!(html.contains("id=\"assignment-offline-badge\" class=\"badge\">Loading…"));
        for placeholder in ["0 providers", "0 combos", "0 aliases", "0 proxies"] {
            assert!(
                !html.contains(placeholder),
                "initial placeholder claims empty: {placeholder}"
            );
        }
        assert!(
            html.contains("id=\"combo-note\""),
            "combos failure note exists"
        );
        // L2: the costs breakdown counts only 2xx rows as
        // requests, so the column says so.
        assert!(html.contains("<th>Successful requests</th>"));
        // Wave 19: both spend tables carry the cache columns,
        // labelled as prompt subsets so they are not read as
        // additional tokens.
        assert_eq!(html.matches("<th>Cache Read Tokens</th>").count(), 2);
        assert_eq!(html.matches("<th>Cache Creation Tokens</th>").count(), 2);
        assert!(html.contains("subsets of prompt tokens"));
        // Wave 26 batch C labels: plain "Providers" heading (the
        // list includes catalog/discovered/runtime entries, not
        // only configured ones), honest proxies copy, open-admin
        // badge, version slot, and repo link in the header.
        assert!(html.contains("<h2>Providers</h2>"));
        assert!(!html.contains("Configured Providers"));
        assert!(!html.contains("mass-banning"));
        assert!(html.contains("Reduces account/IP churn"));
        assert!(html.contains("Open — admin too"));
        assert!(html.contains("id=\"version\""));
        assert!(html.contains("https://github.com/ChukarAI/Vibe_Router"));
        assert!(html.contains("id=\"stat-tokens-cache-read\""));
        assert!(html.contains("id=\"stat-tokens-cache-creation\""));
        // Wave 24 dashboard contracts.
        // #1: proxy save derives the id from host/port/path only
        // (userinfo/query never enter it), omits enabled/weight
        // (the admin API preserves the stored pair), and reports
        // the server's created/updated/unchanged outcome.
        for needle in [
            "deriveProxyId",
            "lastIndexOf(\"@\")",
            "Proxy updated!",
            "Proxy already exists (unchanged).",
            "result?.outcome",
            // #4: playground tracks the in-stream error frame and
            // [DONE]; neither may read as "Completed".
            "streamError",
            "sawDone",
            "finish_reason === \"error\"",
            "Truncated in ",
            "Failed in ",
            // #6: combo save omits an empty description so a
            // blank box cannot erase the stored one.
            "description ? { description } : {}",
            // #7: zero requests render latencies as n/a, not 0 ms.
            "m.requests > 0",
            "\"n/a\"",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        assert!(
            !js.contains("enabled: true, weight: 1"),
            "proxy save must not hardcode enabled/weight (re-enables + resets)"
        );
        assert!(
            !js.contains("url.replace(/^https?:\\/\\//, \"\")"),
            "proxy id must not derive from the raw URL (password in id)"
        );
        // Wave 28 batch 2 quota/health cards: lowest-reported
        // quota (never summed), unknown stated as unknown,
        // router cap labelled separate from provider quota,
        // measured-24h honesty (no traffic vs storage error),
        // daily-budget unknown spend, countdowns anchored at
        // fetch, and a failed health fetch clearing the grid.
        for needle in [
            "Quota unknown — no rate-limit headers seen",
            "Lowest reported:",
            "reset unknown",
            "≥10m hint capped",
            "reported ${fmtAge(lowest.age_ms, fetchedAt)} ago",
            "Router cap (configured RPM):",
            "No measured traffic in 24h — unknown",
            "Measured unavailable — storage error (not zero traffic)",
            "Measured 24h:",
            "p50 unknown (no successes)",
            "daily_budget",
            "spend unknown — no cached total yet (not $0)",
            "resetInMs - (Date.now() - fetchedAt)",
            "renderQuota(healthData, statusData, Date.now())",
            "renderQuotaUnavailable()",
            "healthData.providers",
            "models_reporting",
            "lowest_remaining",
            "earliest_cooldown_ms",
            "quotaWorstBadge",
            "no healthy keys",
            "circuit unknown",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        // Dynamic values go through el()/textContent only.
        assert!(
            !js.contains(".innerHTML"),
            "dashboard must never assign innerHTML"
        );
        // Wave 28 batch 3 Connect tab: server-rendered snippets
        // from /api/connect, copy buttons, failure stated.
        for needle in [
            "/api/connect",
            "loadConnect",
            "Could not load connection snippets",
            "navigator.clipboard.writeText(tool.snippet)",
            "connect-warning",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        // Wave 30 free-tiers page: stated-only quota, unknown
        // stated as unknown, identical sets never multiplied,
        // totals labelled sum-of-stated-only with the unknown
        // provider count, duplicates named, failure visible.
        for needle in [
            "/api/free-tiers",
            "loadFreeTiers",
            "Could not load free tiers (unavailable)",
            "Free quota unknown — no stated limits in the catalog.",
            "quota unknown / not stated",
            "shown once, never multiplied",
            "Monthly estimate unknown — no stated daily or monthly limit.",
            "Sum of stated-only monthly requests estimate:",
            "Sum of stated-only monthly tokens estimate:",
            "have no stated monthly requests estimate (unknown, not zero)",
            "duplicate registrations counted once:",
            "Multiple distinct stated limit sets",
            "monthly_requests_estimate_stated_only",
            "providers_unknown_quota",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        assert!(html.contains("data-page=\"free-tiers\""));
        assert!(html.contains("id=\"page-free-tiers\""));
        assert!(html.contains("id=\"free-tiers-grid\""));
        assert!(html.contains("id=\"free-tiers-totals\""));
        assert!(html.contains("Free Tiers — Stated Quota"));
        assert!(html.contains("unknown / not stated"));
        assert!(html.contains("never multiplied by model count"));
        assert!(html.contains("data-page=\"connect\""));
        assert!(html.contains("id=\"page-connect\""));
        assert!(html.contains("id=\"connect-list\""));
        assert!(html.contains("Connect a Tool"));
        assert!(html.contains("Provider Quota &amp; Health"));
        assert!(html.contains("never summed across models or keys"));
        assert!(html.contains("id=\"quota-grid\""));
        assert!(html.contains("id=\"daily-budget-strip\""));
        assert!(html.contains("id=\"quota-note\">loading…"));
        let css = String::from_utf8_lossy(&get("app.css").unwrap().data).into_owned();
        assert!(
            css.contains("overflow-x: auto"),
            "tab bar scrolls at phone width"
        );
        assert!(css.contains("white-space: nowrap"), "title does not wrap");
        // Wave 28 quota grid: phone-safe auto-fit columns.
        assert!(
            css.contains("repeat(auto-fit, minmax(min(260px, 100%), 1fr))"),
            "quota grid must fit a 390px phone without overflow"
        );
    }
}
