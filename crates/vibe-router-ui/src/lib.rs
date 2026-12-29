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
    fn tab_hash_state_wave91() {
        // Wave 91 batch C L4: reload/shared link/back
        // button reset to Status; the active tab now
        // rides in location.hash, validated against the
        // real tab names. Wave 92 batch C: a user click
        // pushState's so back/forward walk the visited
        // tabs (replaceState on every click made back
        // leave the dashboard), while normalization —
        // initial load, hashchange, unknown hash to
        // Status — replaceState's and adds no entry.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        for needle in [
            "function pageFromHash()",
            "window.addEventListener(\"hashchange\"",
            "window.history.replaceState(null, \"\", hash)",
            "window.history.pushState(null, \"\", hash)",
            "showPage(btn.dataset.page, \"push\")",
            "showPage(link.dataset.page, \"push\")",
            "function showPage(name, historyMode = \"replace\")",
            "showPage(pageFromHash());",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        // The hashchange handler itself never pushes: the
        // browser already recorded that entry.
        let hashchange = js
            .split("window.addEventListener(\"hashchange\"")
            .nth(1)
            .expect("hashchange handler present");
        let handler = hashchange
            .split("\n});")
            .next()
            .expect("hashchange handler body");
        assert!(
            handler.contains("showPage(name);") && !handler.contains("push"),
            "hashchange normalizes, never pushes: {handler}"
        );
    }

    #[test]
    fn tester_empty_prompt_and_no_text_completion_wave92() {
        // Wave 92 batch C: an empty tester prompt spent a
        // real inference request, and a reasoning/tool-only
        // or empty completion read as a plain "Completed"
        // over an empty box. The prompt is rejected before
        // any fetch, and the no-text verdict names what
        // arrived — both languages.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        for key in [
            "tester_prompt_required:",
            "tester_no_text:",
            "tester_no_text_reasoning:",
            "tester_no_text_tool:",
            "tester_no_text_reasoning_tool:",
        ] {
            assert_eq!(js.matches(key).count(), 2, "{key} in both languages");
        }
        let tester = js
            .split("PLAYGROUND TESTER")
            .nth(1)
            .expect("tester present");
        let prompt_guard = tester
            .find("tester_prompt_required")
            .expect("empty-prompt rejection");
        let fetch_at = tester
            .find("fetch(\"/v1/chat/completions\"")
            .expect("tester fetch");
        assert!(
            prompt_guard < fetch_at,
            "empty prompt rejected before any request"
        );
        for needle in [
            "sawReasoning",
            "sawToolCall",
            "delta.reasoning_content",
            "delta.tool_calls",
            "delta.refusal",
            "finishReason",
        ] {
            assert!(tester.contains(needle), "tester tracks {needle}");
        }
        // The no-text branch precedes the plain Completed
        // verdict and fills the output box, not only the
        // status line.
        let no_text = tester.find("tester_no_text_reasoning_tool").unwrap();
        let completed = tester.rfind("completed_in").unwrap();
        assert!(no_text < completed, "no-text verdict before Completed");
        assert!(
            tester.contains("outBox.textContent = note;"),
            "output box carries the no-text note, never stays empty"
        );
    }

    #[test]
    fn enter_submits_and_onboarding_one_path_wave101() {
        // Wave 101 batch C: only the admin-key field wired
        // Enter; the tester/alias/proxy/combo fields ignored
        // it (phone keyboard "go" included). Each field now
        // submits its own button, except the combo models
        // datalist field where Enter confirms a suggestion.
        // The onboarding snippet also now says to comment
        // the catalog line when switching to an own
        // provider, so exactly one path stays live.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        for pair in [
            "[\"test-prompt\", \"btn-run-test\"]",
            "[\"alias-target\", \"alias-save\"]",
            "[\"proxy-url\", \"proxy-save\"]",
            "[\"combo-name\", \"combo-save\"]",
        ] {
            assert!(js.contains(pair), "Enter wiring {pair}");
        }
        assert!(
            !js.contains("[\"combo-models\", \"combo-save\"]"),
            "datalist field keeps Enter for suggestions"
        );
        assert!(
            js.contains("comment the") && js.contains("remote_catalog_url line above"),
            "onboarding names the switch-off step"
        );
        // No-JS: a named notice, not eternal loading
        // skeletons.
        let html = String::from_utf8_lossy(&index().unwrap().data).into_owned();
        assert!(
            html.contains("<noscript>") && html.contains("needs JavaScript"),
            "noscript notice present"
        );
    }

    #[test]
    fn outcome_labels_cover_every_code_wave92() {
        // Wave 92 batch C: skipped_provider_preference and
        // skipped_require_parameters rendered as raw codes
        // in the attempt trail. Every outcome code the
        // driver can state maps to a label in both
        // languages.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        for code in [
            "served",
            "failed",
            "client_error",
            "context_overflow",
            "blocked_cooldown",
            "blocked_rate_limited",
            "demoted_capability",
            "demoted_context",
            "demoted_modality",
            "skipped_budget",
            "skipped_capability",
            "skipped_data_policy",
            "skipped_price_ceiling",
            "skipped_provider_preference",
            "skipped_require_parameters",
            "malformed",
            "format_mismatch",
            "budget_blocked",
            "not_tried_attempt_cap",
            "not_tried_deadline",
        ] {
            let key = format!("outcome_{code}:");
            assert_eq!(js.matches(&key).count(), 2, "{key} in both languages");
            assert!(
                js.contains(&format!("{code}: \"outcome_{code}\"")),
                "{code} mapped in outcomeKeys"
            );
        }
    }

    #[test]
    fn passthrough_badge_beside_declared_models_wave82() {
        // Wave 82 batch C: loadProviders only mentioned
        // passthrough when no models were declared, hiding
        // that undeclared models also forward. The marker
        // now appends beside the declared badges too (it
        // wraps with them in the cell, portrait included),
        // in both languages.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        assert_eq!(
            js.matches("passthrough_badge:").count(),
            2,
            "both languages"
        );
        assert_eq!(
            js.matches("passthrough_title:").count(),
            2,
            "both languages"
        );
        let load = js
            .split("async function loadProviders()")
            .nth(1)
            .expect("loadProviders present");
        let load = &load[..load.len().min(3000)];
        assert!(
            load.contains("p.models.length > 0") && load.contains("passthrough_badge"),
            "declared branch appends the passthrough marker: {load}"
        );
    }

    #[test]
    fn tester_has_session_inference_key_and_real_placeholder() {
        // Wave 78 batch C: with distinct admin_keys the tester
        // sent the admin key to /v1/chat/completions and always
        // 401'd; it needs its own session-only inference key.
        // The model placeholder must name a combo that exists
        // by default (`auto`), not unqualified `gpt-4o`.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        let html = String::from_utf8_lossy(&get("index.html").unwrap().data).into_owned();
        for needle in [
            "vibe_router_inference_key",
            "test-inference-key",
            "tester_inference_key_label",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        assert!(html.contains("test-inference-key"), "tester key input");
        assert!(
            html.contains("auto, auto/fast"),
            "placeholder names a default combo"
        );
        assert!(
            !html.contains("placeholder=\"gpt-4o"),
            "unqualified gpt-4o placeholder 404s"
        );
        // Both languages carry the label.
        assert_eq!(js.matches("tester_inference_key_label:").count(), 2);
    }

    #[test]
    fn unlock_reloads_current_view_wave79() {
        // Wave 79 batch C: unlocking reloaded only the
        // status data, so a locked Providers/Combos page
        // stayed errored until re-clicked. The save handler
        // must reload the current view (status + the current
        // page's loader), like a language switch does.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        assert!(
            js.contains("function reloadCurrentView()"),
            "shared reload helper"
        );
        let save = js
            .split("api-key-save")
            .nth(1)
            .expect("save handler present");
        let handler = &save[..save.len().min(600)];
        assert!(
            handler.contains("reloadCurrentView()"),
            "unlock reloads the current view, not only status: {handler}"
        );
    }

    #[test]
    fn key_lock_change_and_unverified_badge_wave83() {
        // Wave 83 batch C: no way to lock or switch the
        // saved admin key, and the badge claimed "Unlocked"
        // before any request proved the key. Lock clears
        // the session key, Change reopens the bar, and the
        // badge reads unverified until loadStatus's
        // authenticated poll proves it (admin_auth_required
        // must be true — an open admin surface proves
        // nothing). Both languages carry the new strings.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        let html = String::from_utf8_lossy(&get("index.html").unwrap().data).into_owned();
        for id in ["api-key-actions", "api-key-change", "api-key-lock"] {
            assert!(html.contains(id), "index.html must carry {id}");
            assert!(js.contains(id), "app.js must wire {id}");
        }
        for key in ["\n  lock:", "\n  change_key:", "\n  key_unverified:"] {
            assert_eq!(js.matches(key).count(), 2, "{key} in both languages");
        }
        // Save lands on unverified, never straight to unlocked.
        let save = js
            .split("api-key-save")
            .nth(1)
            .expect("save handler present");
        let handler = &save[..save.len().min(700)];
        assert!(
            handler.contains("keyState = \"unverified\""),
            "save is unverified until proven: {handler}"
        );
        // Lock clears the session key and shows locked.
        let lock = js
            .split("api-key-lock")
            .nth(1)
            .expect("lock handler present");
        let handler = &lock[..lock.len().min(700)];
        assert!(
            handler.contains("clearAdminKey()") && handler.contains("keyState = \"locked\""),
            "lock clears the session key: {handler}"
        );
        // Verification is earned in the status poll only.
        let load = js
            .split("async function loadStatus(")
            .nth(1)
            .expect("loadStatus present");
        let load = &load[..load.len().min(2500)];
        assert!(
            load.contains("admin_auth_required === true") && load.contains("\"verified\""),
            "unlocked only after an authenticated poll: {load}"
        );
        assert!(
            !js.contains("showKeyBar"),
            "the unverified-badge helper is gone"
        );
    }

    #[test]
    fn api_401_only_clears_the_rejected_key_wave84() {
        // Wave 84 batch C: the shared api() 401 handler
        // cleared adminKey unconditionally, so a slow poll
        // sent with the old key landing after the user saved
        // a new one wiped the new key (loadStatus already
        // guarded its success verdict with keyAtStart). The
        // handler must capture the key at send time and only
        // clear/lock when it is still current.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        let api = js
            .split("async function api(path, opts = {})")
            .nth(1)
            .expect("api() present");
        let body = &api[..api.len().min(1600)];
        let capture = body
            .find("const keyAtStart = adminKey;")
            .expect("api() captures the key at send time");
        let fetch = body.find("await fetch").expect("api() fetches");
        assert!(capture < fetch, "capture precedes the fetch: {body}");
        assert!(
            body.contains("if (adminKey === keyAtStart)"),
            "401 clears only the still-current key: {body}"
        );
        let guard = body.find("if (adminKey === keyAtStart)").unwrap();
        let clear = body.find("clearAdminKey()").expect("401 still clears");
        assert!(guard < clear, "the clear sits inside the guard: {body}");
    }

    #[test]
    fn dashboard_wave100_onboarding_locked_combo_offer() {
        // Wave 100 batch C: (1) onboarding snippet had
        // both catalog and Groq paths live when copied
        // whole; Groq block is commented with uncomment
        // instruction. (2) Locked dashboard called
        // never-loaded combos "stale" and left combo
        // editor live; locked state disables editor.
        // (3) Combo rows carry stated-offer badge.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        assert!(
            js.contains("# [[providers]]") && js.contains("uncomment"),
            "groq onboarding block commented"
        );
        assert!(
            js.contains("syncComboEditorLock") && js.contains("combo-save"),
            "locked combo editor sync present"
        );
        assert!(
            js.contains("offerLine(c.offer)"),
            "combo offer badge present"
        );
        let combos = js
            .split("async function loadCombos()")
            .nth(1)
            .expect("loadCombos present");
        let combos = &combos[..combos.len().min(9000)];
        assert!(
            combos.contains("staleOrLockedLabel()"),
            "locked combos labelled locked, not stale"
        );
    }

    #[test]
    fn dashboard_wave149_locked_first_touch_not_stale() {
        // Wave 149 batch C stranger rehearsal (390px
        // portrait, locked first touch): combos alone
        // read "Locked" (wave 100); every other surface
        // read "unavailable (stale)" / "Status
        // unavailable (stale)" over data that had never
        // loaded, contradicting the wave-93 rule that a
        // locked 401 is the expected first-touch state,
        // not a connection failure. One helper now
        // labels locked as locked at every badge site,
        // the alias/proxy editors disable while locked
        // like the combo editor (they stayed live,
        // inviting edits that could only 401), and
        // disabled controls finally look disabled (no
        // :disabled rule existed, so the locked Save
        // button kept its live saturated styling).
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        let css = String::from_utf8_lossy(&get("app.css").unwrap().data).into_owned();
        for needle in [
            "function staleOrLockedLabel()",
            "function staleOrLockedStatusLabel()",
            "function staleOrLockedCapLabel()",
        ] {
            assert!(js.contains(needle), "helper {needle}");
        }
        // No badge site may state the stale label
        // directly any more; the helpers own the choice.
        for direct in [
            "textContent = t(\"unavailable_stale\")",
            "textContent = t(\"status_unavailable_stale\")",
            "textContent = t(\"unavailable_stale_cap\")",
        ] {
            assert!(!js.contains(direct), "direct stale label remains: {direct}");
        }
        assert!(
            js.contains("keyState === \"locked\" ? \"roles_locked\" : \"roles_unavailable_stale\""),
            "roles preview must not call locked data stale"
        );
        assert_eq!(js.matches("roles_locked:").count(), 2, "both languages");
        // Alias/proxy editors join the combo editor lock.
        let lock = js
            .split("function syncComboEditorLock()")
            .nth(1)
            .expect("syncComboEditorLock present");
        let lock = &lock[..lock.len().min(1200)];
        for id in [
            "alias-name",
            "alias-target",
            "alias-save",
            "proxy-url",
            "proxy-tag",
            "proxy-id",
            "proxy-save",
        ] {
            assert!(lock.contains(id), "editor lock covers {id}: {lock}");
        }
        // Disabled controls read as disabled.
        assert!(
            css.contains("button:disabled") && css.contains("input:disabled"),
            "disabled styling present"
        );
    }

    #[test]
    fn dashboard_wave85_tester_copy_loaders_prompt() {
        // Wave 85 batch B dashboard contracts (no JS runner
        // in this repo; string contracts like the rest):
        // 6. tester double-submit guard + disabled button,
        //    re-enabled in a finally;
        // 7. copy works on plain-HTTP LAN (clipboard API is
        //    secure-context only): one copyText helper with
        //    a textarea/execCommand fallback, and the relay
        //    script presented in a manually copyable box
        //    when copying still fails;
        // 8. page loaders carry a generation guard so a
        //    stale (pre-unlock) load cannot overwrite the
        //    newer view;
        // 11. the tester default prompt is i18n'd and a
        //    user-edited prompt survives a language switch.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        let html = String::from_utf8_lossy(&index().unwrap().data).into_owned();

        // 6. Tester in-flight guard.
        for needle in [
            "testerInFlight",
            "if (testerInFlight) return;",
            "runBtn.disabled = true;",
            "runBtn.disabled = false;",
        ] {
            assert!(js.contains(needle), "tester guard: {needle}");
        }
        let tester = js
            .split("$(\"btn-run-test\")?.addEventListener")
            .nth(1)
            .expect("tester handler present");
        let tester = &tester[..tester.len().min(14000)];
        assert!(
            tester.contains("} finally {") && tester.contains("testerInFlight = false;"),
            "tester re-enables in finally: {}",
            &tester[..tester.len().min(1200)]
        );

        // 7. One copy helper; the Clipboard API appears only
        // inside it, with the execCommand fallback beside it.
        assert_eq!(
            js.matches("navigator.clipboard").count(),
            1,
            "clipboard API only inside copyText"
        );
        for needle in [
            "async function copyText(text)",
            "document.execCommand(\"copy\")",
            "createElement(\"textarea\")",
            "copyText(ONBOARD_SNIPPET)",
            "copyText(tool.snippet)",
            "copyText(r.request_id)",
            "copyText(r.trace_id)",
            "copyText(script)",
            "relay-script-manual",
            "copy_failed_manual",
        ] {
            assert!(js.contains(needle), "copy fallback: {needle}");
        }
        assert!(
            html.contains("id=\"relay-script-manual\""),
            "manual relay box"
        );
        assert!(
            html.contains("<textarea"),
            "relay script is manually copyable"
        );

        // 8. Generation guard on every page loader.
        for needle in [
            "pageLoadGen",
            "function beginPageLoad(name)",
            "function isCurrentPageLoad(name, gen)",
        ] {
            assert!(js.contains(needle), "loader guard: {needle}");
        }
        for loader in [
            "status",
            "assignment",
            "assignment-preview",
            "providers",
            "combos",
            "aliases",
            "proxies",
            "daily-usage",
            "costs",
            "free-tiers",
            "connect",
            "usage",
        ] {
            assert!(
                js.contains(&format!("beginPageLoad(\"{loader}\")")),
                "loader {loader} begins a generation"
            );
            assert!(
                js.contains(&format!("isCurrentPageLoad(\"{loader}\", gen)")),
                "loader {loader} checks its generation"
            );
        }
        // A forced status reload while a poll is in flight
        // queues a rerun instead of being dropped (the stale
        // poll then cannot render over the unlocked view).
        assert!(
            js.contains("statusReloadQueued"),
            "forced status reload queues"
        );
        assert!(
            js.contains("loadStatus(true)"),
            "unlock/lang force status reload"
        );

        // 11. Default prompt i18n + user-edit preservation.
        assert_eq!(
            js.matches("tester_default_prompt:").count(),
            2,
            "both languages"
        );
        assert!(
            html.contains("data-i18n-value=\"tester_default_prompt\""),
            "prompt input carries the i18n value hook"
        );
        for needle in ["data-i18n-value", "userEdited"] {
            assert!(js.contains(needle), "prompt i18n: {needle}");
        }
    }

    #[test]
    fn dashboard_wave86_batch_c_contracts() {
        // Wave 86 batch C dashboard contracts (string
        // contracts; the file also passes `node --check`):
        // P1 Lock clears the tester inference key from
        //    sessionStorage and its input;
        // P2 observed_success_not_ready_member renders amber
        //    untested, only true observed_success is green;
        // P8 zero-traffic estimated badge is a neutral dash;
        // P10 a failed status poll marks the current page
        //    stale via a banner present on every page, in
        //    both languages, portrait-safe CSS.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        let html = String::from_utf8_lossy(&index().unwrap().data).into_owned();
        let css = String::from_utf8_lossy(&get("app.css").unwrap().data).into_owned();

        // P1: clearInferenceKey removes storage + input, and
        // the Lock handler calls it.
        for needle in [
            "function clearInferenceKey()",
            "safeStorageRemove(\"session\", INFERENCE_KEY_STORAGE)",
            "input.value = \"\"",
        ] {
            assert!(js.contains(needle), "P1: {needle}");
        }
        let lock = js
            .split("$(\"api-key-lock\")?.addEventListener")
            .nth(1)
            .expect("lock handler present");
        let lock = &lock[..lock.len().min(900)];
        assert!(
            lock.contains("clearAdminKey();") && lock.contains("clearInferenceKey();"),
            "lock clears both keys: {lock}"
        );

        // P2: distinct basis handled, amber untested class,
        // green only on exact observed_success.
        for needle in [
            "observed_success_not_ready_member",
            "untested_member_title",
            "basis === \"observed_success\"",
        ] {
            assert!(js.contains(needle), "P2: {needle}");
        }
        assert_eq!(
            js.matches("untested_member_title:").count(),
            2,
            "both languages"
        );
        let card = js
            .split("function renderRoleCard")
            .nth(1)
            .expect("renderRoleCard present");
        let card = &card[..card.len().min(2600)];
        assert!(
            card.contains("untestedReady\n      ? \"warn\""),
            "untested ready is amber: {card}"
        );

        // P8: zero requests renders the neutral dash, not a
        // green 0%.
        assert!(
            js.contains("if (totals.requests > 0) {"),
            "estimated ratio gated on traffic"
        );
        let ratio = js
            .split("const ratioBadge = $(\"token-ratio-badge\");")
            .nth(1)
            .expect("ratio badge present");
        let ratio = &ratio[..ratio.len().min(900)];
        assert!(
            ratio.contains("ratioBadge.textContent = \"—\";")
                && ratio.contains("ratioBadge.className = \"badge\";"),
            "zero-traffic badge neutral: {ratio}"
        );

        // P10: banner element outside the page sections,
        // poll failure/success wiring, both languages, and
        // CSS that cannot overflow a 390px portrait viewport
        // (block, max-width 100%, wraps; main padding 14px
        // under 640px, border-box globally).
        assert!(
            html.contains("id=\"page-stale-banner\""),
            "stale banner element"
        );
        let banner_at = html.find("page-stale-banner").expect("banner");
        let first_page_at = html.find("id=\"page-status\"").expect("status page");
        assert!(
            banner_at < first_page_at,
            "banner sits above every page section"
        );
        for needle in [
            "function renderPageStaleBanner()",
            "statusPollFailed = !(e && (e.status === 401 || e.status === 403));",
            "statusPollFailed = false;",
            "lastStatusOkAt = Date.now();",
            "page_stale_banner",
            "page_stale_banner_never",
        ] {
            assert!(js.contains(needle), "P10: {needle}");
        }
        assert_eq!(
            js.matches("page_stale_banner:").count(),
            2,
            "both languages"
        );
        assert_eq!(
            js.matches("page_stale_banner_never:").count(),
            2,
            "both languages"
        );
        for needle in [
            "#page-stale-banner {",
            "display: block;",
            "max-width: 100%;",
            "overflow-wrap: break-word;",
            "* { box-sizing: border-box; }",
            "main { padding: 16px 14px; }",
        ] {
            assert!(css.contains(needle), "P10 portrait CSS: {needle}");
        }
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
            // Wave 60 batch B: the Recent log shows each
            // row's correlation id with a copy affordance.
            "r.request_id",
            "copy_request_id",
            // Wave 71 batch B: the Recent log shows each
            // traced row's client trace id with a copy
            // affordance, like the request id.
            "r.trace_id",
            "copy_trace_id",
            "trace_id_label",
            // Wave 74 batch B: tag chips in the Recent log
            // and the by-tag costs table with its overlap
            // caveat key.
            "r.tags",
            "by_tag",
            "tag_overlap_note",
            "costs-tag-rows",
            // Wave 64 batch B: measured TTFT / decode-speed
            // display. Null averages render n/a with the
            // sample count always shown; per-model speed
            // rides the provider measured line; usage rows
            // carry a TTFT sub-line (n/a when null).
            "avg_ttft_ms",
            "avg_throughput_tps_milli",
            "ttft_samples",
            "throughput_samples",
            "renderSpeedCards",
            "measured_speed_line",
            "measured_speed_none",
            "ttft_p50_ms",
            "throughput_p50_tps_milli",
            "r.ttft_ms",
            "usage_ttft",
            "TTFT n/a",
            // Wave 65 batch B: daily usage trend. Zero
            // window is the empty state (no fake bars),
            // today hatched/partial, exact numbers in the
            // bar title, cost a floor with unpriced rows,
            // failure clears the chart and says so.
            "/api/usage/daily?days=30",
            "loadDailyUsage",
            "daily_empty",
            "daily_note",
            "daily_bar_title",
            "daily_unpriced_note",
            "daily-bar-partial",
            "could_not_daily",
            "fmtUsdFloor(d.cost_micros",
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
        assert!(html.contains(
            "id=\"assignment-offline-badge\" class=\"badge\" data-i18n=\"loading_cap\">Loading…"
        ));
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
        assert_eq!(
            html.matches("data-i18n=\"th_successful_requests\">Successful requests</th>")
                .count(),
            2
        );
        // Wave 19: both spend tables carry the cache columns,
        // labelled as prompt subsets so they are not read as
        // additional tokens.
        assert_eq!(
            html.matches("data-i18n=\"th_cache_read_tokens\">Cache Read Tokens</th>")
                .count(),
            2
        );
        assert_eq!(
            html.matches("data-i18n=\"th_cache_creation_tokens\">Cache Creation Tokens</th>")
                .count(),
            2
        );
        assert!(html.contains("subsets of prompt tokens"));
        // Wave 26 batch C labels: plain "Providers" heading (the
        // list includes catalog/discovered/runtime entries, not
        // only configured ones), honest proxies copy, open-admin
        // badge, version slot, and repo link in the header.
        assert!(html.contains("data-i18n=\"providers_title\">Providers</h2>"));
        assert!(!html.contains("Configured Providers"));
        assert!(!html.contains("mass-banning"));
        assert!(html.contains("Reduces account/IP churn"));
        assert!(html.contains("Open — admin too"));
        assert!(html.contains("id=\"version\""));
        assert!(html.contains("https://github.com/ChukarAI/Vibe_Router"));
        assert!(html.contains("id=\"stat-tokens-cache-read\""));
        // Wave 30 batch 3: guardrails status card (toggle
        // badge + cumulative counters, counts/kinds only).
        assert!(html.contains("data-i18n=\"guardrails_card\">Guardrails (PII &amp; Injection)"));
        assert!(html.contains("id=\"guardrails-badge\""));
        assert!(html.contains("id=\"stat-guardrails-scanned\""));
        assert!(html.contains("id=\"stat-guardrails-blocked\""));
        assert!(html.contains("id=\"guardrails-kinds\""));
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
            "finishReason === \"error\"",
            "Truncated in ",
            "Failed in ",
            // #6 (wave 53 audit): combo save sends a cleared
            // description as explicit null so the editor can
            // erase the stored one (omit preserves it).
            "description: description || null",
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
            "reported {age} ago",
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
            "copyText(tool.snippet)",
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
        // Wave 94 batch E: one-time credit is labelled as
        // such (never daily/recurring free), grant size
        // only where stated, note verbatim, unregistered
        // catalog offers listed separately with no route.
        for needle in [
            "One-time credit — {n} tokens, not recurring",
            "One-time credit — grant size not stated, not recurring",
            "catalog_offers",
            "renderCatalogOfferCard",
            "one_time_credit",
            "grant_tokens_total",
            "Not registered: no route until the operator configures this provider.",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        for key in [
            "one_time_credit_line:",
            "one_time_credit_unknown:",
            "catalog_offers_title:",
            "catalog_offers_desc:",
        ] {
            assert_eq!(js.matches(key).count(), 2, "{key} in both languages");
        }
        // Wave 95 batch C: assignment role cards render
        // the role's stated offer through the same
        // offerLine badge/meta as free-tiers (fa/en
        // strings reused, no new copy), so a one-time
        // credit role is labelled on Roles too.
        let role_card = js
            .split("function renderRoleCard")
            .nth(1)
            .expect("renderRoleCard present");
        let role_card = &role_card[..role_card
            .find("\nasync function loadAssignment")
            .unwrap_or(role_card.len())];
        assert!(
            role_card.contains("offerLine(roleData.offer)"),
            "role card renders offerLine(roleData.offer): {role_card}"
        );
        // Wave 96 batch C: an `unknown` stated offer (the
        // fail-closed wire type for unrecognized catalog
        // vocabulary) must be labelled on free-tier and
        // role cards, never silently unlabelled beside
        // quota lines that read as recurring free. Any
        // unrecognized future type fails closed the same
        // way (offerLine's default is the unknown line,
        // not null).
        assert_eq!(
            js.matches("unknown_offer_line:").count(),
            2,
            "unknown_offer_line in both languages"
        );
        let offer_line = js
            .split("function offerLine")
            .nth(1)
            .expect("offerLine present");
        let offer_line = &offer_line[..offer_line
            .find("\nfunction appendOfferLines")
            .unwrap_or(offer_line.len())];
        assert!(
            offer_line.contains("unknown_offer_line"),
            "offerLine labels unknown/unrecognized offers: {offer_line}"
        );
        assert!(html.contains("id=\"free-tiers-catalog-offers\""));
        assert!(html.contains("id=\"free-tiers-catalog-grid\""));
        assert!(html.contains("One-time credit in the catalog (not registered)"));
        assert!(html.contains("data-i18n=\"free_tiers_title\">Free Tiers — Stated Quota"));
        assert!(html.contains("unknown / not stated"));
        assert!(html.contains("never multiplied by model count"));
        assert!(html.contains("data-page=\"connect\""));
        assert!(html.contains("id=\"page-connect\""));
        assert!(html.contains("id=\"connect-list\""));
        assert!(html.contains("data-i18n=\"connect_title\">Connect a Tool"));
        assert!(html.contains("data-i18n=\"quota_health_title\">Provider Quota &amp; Health"));
        assert!(html.contains("never summed across models or keys"));
        assert!(html.contains("id=\"quota-grid\""));
        assert!(html.contains("id=\"daily-budget-strip\""));
        assert!(html.contains("id=\"quota-note\" data-i18n=\"loading\">loading…"));
        // Wave 31 empty-state onboarding: Status + Providers
        // render next steps + copyable snippet when no provider
        // is registered (i18n parity covers en/fa keys).
        for needle in [
            "renderOnboarding",
            "onboard_step_catalog",
            "onboard_step_demo",
            "remote_catalog_url",
            "daily-free",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        assert!(html.contains("id=\"provider-note\""));
        // Wave 33 audit L5: the cached badge renders on cache
        // hits (no failovers, no route trail), the per-api-key
        // status strip renders, and unknown-cost rows label
        // the budget spend a floor.
        for needle in [
            "r.failovers > 0 || route || r.cached",
            "renderPerApiKey",
            "statusData.per_api_key",
            "unknown_spend_rows_today",
            "spend is a floor, not exact",
            // Wave 34 audit M1: the trail head renders the
            // affinity disposition the explanation carries.
            "route.affinity",
            "route_affinity_from",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        assert!(html.contains("id=\"per-api-key-strip\""));
        // Wave 72 batch B: the client-deadline status strip
        // renders the switch + counters from /api/status.
        assert!(html.contains("id=\"deadline-strip\""));
        for needle in [
            "renderDeadline",
            "statusData.deadline",
            "client_deadline_exhausted_total",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        // Wave 65 batch B: daily chart mount + axis.
        assert!(html.contains("id=\"daily-chart\""));
        assert!(html.contains("data-i18n=\"daily_usage_title\""));
        assert!(html.contains("id=\"daily-chart-note\""));
        // Wave 52 dashboard strategy picker: badge, edit
        // population, explicit strategy/sticky save payload,
        // shadows-file warning, usage operation + strategy.
        for needle in [
            "combo_strategy_badge_rr",
            "combo_strategy_badge_fallback",
            "btn-edit-combo",
            "combo_shadow_warning",
            "syncComboStrategyControls",
            "sticky_limit: stickyLimit",
            // Wave 53 audit: a cleared description sends
            // explicit null (omit would preserve the stored
            // one, so the editor could never erase it).
            "description: description || null",
            "r.operation",
            "route.combo_strategy",
            "route_combo_strategy",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        assert!(html.contains("id=\"combo-strategy\""));
        assert!(html.contains("id=\"combo-sticky\""));
        assert!(html.contains("id=\"combo-shadow-warning\""));
        // Wave 40 batch C data-policy dashboard: summary card
        // + per-provider declaration cards from /api/status.
        // Unrestricted is neutral (never green-by-absence),
        // unknown is stated as unknown (never no-training),
        // declarations are operator-declared, not verified,
        // provenance is not proof, eligibility is null (—)
        // when not judged, and a failed poll clears the counts
        // and cards instead of leaving them stale.
        for needle in [
            "statusData.data_policy",
            "providers_declared",
            "providers_unknown",
            "providers_eligible",
            "providers_ineligible",
            "data_policy_eligible",
            "renderDataPolicy(statusData)",
            "renderDataPolicyUnavailable()",
            "No requirement — unrestricted",
            "absence of a restriction, not a privacy guarantee",
            "operator-declared, not verified",
            "can only tighten the operator requirement, never loosen it",
            "Unknown is never read as no-training, zero retention, or unrestricted",
            "provenance, not proof",
            "stat-data-policy-declared",
            "stat-data-policy-eligible",
            "data-policy-badge",
            "data-policy-grid",
            // Wave 41 audit: render-on-change — an unchanged
            // 5s poll must not rebuild the provider cards.
            "lastDataPolicySlice",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        assert!(html.contains("data-i18n=\"data_policy_card\">Data Policy (operator-declared)"));
        assert!(html.contains("id=\"data-policy-badge\""));
        assert!(html.contains("id=\"data-policy-detail\""));
        assert!(html.contains("id=\"stat-data-policy-declared\""));
        assert!(html.contains("id=\"stat-data-policy-unknown\""));
        assert!(html.contains("id=\"stat-data-policy-eligible\""));
        assert!(html.contains("id=\"stat-data-policy-ineligible\""));
        assert!(html.contains("id=\"data-policy-grid\""));
        assert!(html.contains("not verified"));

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

    /// Parse one `const I18N_XX = { … };` dictionary out of
    /// app.js: one `key: "value",` per line by construction.
    fn dictionary(js: &str, name: &str) -> std::collections::BTreeMap<String, String> {
        let start = js
            .find(&format!("const {name} = {{"))
            .unwrap_or_else(|| panic!("{name} dictionary present"));
        let body = &js[start..];
        let end = body.find("\n};").expect("dictionary closes");
        let mut out = std::collections::BTreeMap::new();
        for line in body[..end].lines().skip(1) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (key, value) = line
                .split_once(':')
                .unwrap_or_else(|| panic!("dictionary line parses: {line}"));
            let key = key.trim();
            assert!(
                !key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "dictionary key shape: {key}"
            );
            let value = value.trim().trim_end_matches(',');
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or_else(|| panic!("dictionary value is a string: {line}"));
            assert!(
                out.insert(key.to_string(), value.to_string()).is_none(),
                "duplicate dictionary key: {key}"
            );
        }
        out
    }

    fn placeholders(value: &str) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        let mut rest = value;
        while let Some(open) = rest.find('{') {
            rest = &rest[open + 1..];
            let Some(close) = rest.find('}') else { break };
            out.insert(rest[..close].to_string());
            rest = &rest[close + 1..];
        }
        out
    }

    #[test]
    fn dashboard_i18n_dictionaries_complete() {
        // Wave 30 batch 2 fa/en: identical key sets, identical
        // {placeholder} sets per key, every data-i18n* attribute
        // and every t("…") call resolves in both languages, and
        // Persian values are actually Persian (not copied
        // English) apart from a small allowlist of technical
        // labels. A missing key must fall back to English and
        // log, never render the key name.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        let html = String::from_utf8_lossy(&index().unwrap().data).into_owned();
        let en = dictionary(&js, "I18N_EN");
        let fa = dictionary(&js, "I18N_FA");
        assert!(
            en.len() > 300,
            "dictionary covers the dashboard: {}",
            en.len()
        );
        assert_eq!(
            en.keys().collect::<Vec<_>>(),
            fa.keys().collect::<Vec<_>>(),
            "en/fa key sets identical"
        );
        for (key, en_value) in &en {
            let fa_value = &fa[key];
            assert!(
                !en_value.is_empty() && !fa_value.is_empty(),
                "empty value: {key}"
            );
            assert_eq!(
                placeholders(en_value),
                placeholders(fa_value),
                "placeholder parity: {key}"
            );
        }
        // Honesty labels stay exact in meaning in Persian:
        // unknown/not stated, ready (untested), estimates.
        assert!(fa["unknown_not_stated"].contains("نامعلوم"));
        assert!(fa["ready_untested"].contains("تست‌نشده"));
        assert!(fa["monthly_estimate_unknown"].contains("نامعلوم"));
        assert!(fa["quota_unknown_headers"].contains("نامعلوم"));
        assert!(fa["est_badge_title"].contains("برآوردی"));
        // Persian values carry Persian script, except technical
        // labels that stay Latin by design.
        let latin_ok = ["comma_space", "close_paren", "period"];
        let persian = fa
            .iter()
            .filter(|(key, value)| {
                latin_ok.contains(&key.as_str())
                    || value
                        .chars()
                        .any(|c| ('\u{0600}'..='\u{06ff}').contains(&c))
            })
            .count();
        assert_eq!(persian, fa.len(), "every fa value is Persian script");

        // Every static hook resolves.
        let mut rest = html.as_str();
        let mut static_keys = 0;
        while let Some(at) = rest.find("data-i18n") {
            rest = &rest[at + "data-i18n".len()..];
            let Some(eq) = rest.find("=\"") else { break };
            rest = &rest[eq + 2..];
            let Some(close) = rest.find('"') else { break };
            let key = &rest[..close];
            assert!(en.contains_key(key), "data-i18n key in en: {key}");
            assert!(fa.contains_key(key), "data-i18n key in fa: {key}");
            static_keys += 1;
            rest = &rest[close..];
        }
        assert!(static_keys > 100, "static hooks present: {static_keys}");

        // Every t("…") call resolves; dynamic keys (dimension
        // and unit labels, ctx variants) are named literals in
        // the source and checked the same way.
        let mut rest = js.as_str();
        let mut calls = 0;
        while let Some(at) = rest.find("t(\"") {
            // Word boundary: safeStorageGet("local", …) is not t(…).
            let boundary = at == 0
                || !rest[..at]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            rest = &rest[at + 3..];
            if !boundary {
                continue;
            }
            let Some(close) = rest.find('"') else { break };
            let key = &rest[..close];
            if key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                && !key.is_empty()
            {
                assert!(en.contains_key(key), "t() key in en: {key}");
                assert!(fa.contains_key(key), "t() key in fa: {key}");
                calls += 1;
            }
            rest = &rest[close..];
        }
        assert!(calls > 150, "t() calls present: {calls}");
        for key in en.keys() {
            let named = js.contains(&format!("\"{key}\"")) || html.contains(&format!("\"{key}\""));
            assert!(named, "dictionary key is used somewhere: {key}");
        }

        // Language plumbing: persisted choice, browser-language
        // detection, dir/lang mirroring, missing-key behaviour.
        for needle in [
            "vibe_router_lang",
            "navigator.language",
            "document.documentElement.dir",
            "document.documentElement.lang",
            "missing i18n key",
            "applyStaticI18n",
            "rerenderForLang",
            "lang-toggle",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        assert!(
            !js.contains("return key;"),
            "missing key must never render the key name"
        );
        assert!(html.contains("id=\"lang-toggle\""));
        let css = String::from_utf8_lossy(&get("app.css").unwrap().data).into_owned();
        for needle in [
            "[dir=\"rtl\"]",
            "unicode-bidi: isolate",
            "border-inline-start",
            "margin-inline-start",
            "text-align: start",
            "letter-spacing: normal",
        ] {
            assert!(css.contains(needle), "app.css must contain `{needle}`");
        }
        assert!(
            !css.contains("border-left") && !css.contains("margin-left"),
            "physical left properties break RTL mirroring"
        );
    }

    #[test]
    fn show_page_scrolls_active_tab_into_view() {
        // Wave 81 batch C: on a phone the tab strip
        // overflows horizontally, so switching pages (deep
        // link, unlock reload, language rerender) could
        // leave the active tab scrolled out of sight.
        // `showPage` must scroll it into view inline,
        // nearest edge, without moving the page vertically.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        let start = js.find("function showPage(name,").expect("showPage exists");
        let body = &js[start..start + 1200.min(js.len() - start)];
        assert!(
            body.contains("scrollIntoView"),
            "showPage scrolls the active tab into view: {body}"
        );
        assert!(body.contains("inline: \"nearest\""), "{body}");
        assert!(body.contains("block: \"nearest\""), "{body}");
    }

    #[test]
    fn header_api_key_bar_scoped_and_page_updated_label_wave87() {
        // Wave 87 batch C: at 390px the header measured
        // 202px tall — the global `input { width: 100% }`
        // and `.btn-primary { margin-top }` rules stacked
        // the admin-key input over the Unlock button inside
        // the header bar. Scoped rules keep them on one row.
        // Non-status pages also sat stale with no age: an
        // updated/opened label now names when the showing
        // page's data was loaded.
        let css = String::from_utf8_lossy(&get("app.css").unwrap().data).into_owned();
        assert!(
            css.contains(".api-key-bar input"),
            "scoped api-key input rule"
        );
        assert!(
            css.contains(".api-key-bar .btn-primary"),
            "scoped api-key button rule"
        );
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        let html = String::from_utf8_lossy(&get("index.html").unwrap().data).into_owned();
        assert!(
            html.contains("id=\"page-updated\""),
            "updated label element"
        );
        assert!(
            js.contains("function renderPageUpdated()"),
            "updated label renderer"
        );
        for key in ["page_updated_status:", "page_opened_static:"] {
            assert_eq!(js.matches(key).count(), 2, "{key} in both languages");
        }
    }

    #[test]
    fn token_counter_header_wraps_at_portrait_width_wave89() {
        // Wave 89 batch C: at 390px the token-counter
        // header (label plus badges) overflowed its card
        // instead of wrapping.
        let css = String::from_utf8_lossy(&get("app.css").unwrap().data).into_owned();
        let start = css
            .find(".token-counter-header {")
            .expect("token-counter-header rule");
        let rule = &css[start..css[start..].find('}').map(|end| start + end).unwrap()];
        assert!(rule.contains("flex-wrap: wrap"), "{rule}");
        assert!(rule.contains("gap:"), "{rule}");
        assert!(
            css.contains(".token-counter-header .label-accent") && css.contains("min-width: 0"),
            "label may shrink/wrap instead of overflowing"
        );
    }

    #[test]
    fn combo_and_stat_rows_wrap_at_portrait_width_wave90c() {
        // Wave 90 batch C: at 390px a long combo name/chain
        // (min-width 120px, unbreakable mono) forced
        // horizontal scroll; a long card value and the
        // token-stat row had the same automatic-minimum
        // overflow. Each may shrink and wrap anywhere.
        let css = String::from_utf8_lossy(&get("app.css").unwrap().data).into_owned();
        let rule = |selector: &str| {
            let start = css
                .find(selector)
                .unwrap_or_else(|| panic!("{selector} rule"));
            let end = css[start..].find('}').map(|end| start + end).unwrap();
            css[start..end].to_string()
        };
        for selector in [
            ".combo .name {",
            ".combo .chain {",
            ".card .value {",
            ".token-stat {",
        ] {
            let rule = rule(selector);
            assert!(rule.contains("min-width: 0"), "{selector}: {rule}");
            assert!(
                rule.contains("overflow-wrap: anywhere"),
                "{selector}: {rule}"
            );
        }
        assert!(
            rule(".token-stat {").contains("flex-wrap: wrap"),
            "token-stat wraps"
        );
        assert!(!css.contains("min-width: 120px"), "combo name floor gone");
    }

    #[test]
    fn combo_chain_stacks_and_locked_is_not_connection_lost_wave93() {
        // Wave 93 batch C HIGH: at 390px the combo
        // chain's flex:1 remainder beside name/badges/
        // actions was a few px, so overflow-wrap:anywhere
        // rendered one character per line (~900px card).
        // Phone rule: the chain stacks full-width.
        let css = String::from_utf8_lossy(&get("app.css").unwrap().data).into_owned();
        let phone = css
            .split("@media (max-width: 640px)")
            .nth(1)
            .expect("phone media block");
        assert!(
            phone.contains(".combo .chain { flex: 1 1 100%; }"),
            "chain stacks full-width at phone width"
        );
        assert!(
            phone.contains(".combo .actions { flex: 1 1 100%; }"),
            "actions stack below the chain"
        );
        // MED-HIGH: a locked dashboard (expected 401, no
        // admin key yet) read "Connection lost" with an
        // "Updated" label over data that never loaded.
        // Auth failure is not connection failure: the
        // error carries its status, the poll banner
        // ignores 401/403, and "Updated" waits for the
        // first successful poll (hidden while locked).
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        for needle in [
            "authError.status = 401",
            "httpError.status = resp.status",
            "statusPollFailed = !(e && (e.status === 401 || e.status === 403))",
            "if (lastStatusOkAt == null || keyState === \"locked\")",
            "when: ltr(fmtTime(lastStatusOkAt))",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
    }

    #[test]
    fn catalog_replay_pending_badge_wave97() {
        // Wave 97 batch C: batch B labelled assignment
        // payloads `catalog_replay_pending` until the
        // first catalog replay completes, but the
        // dashboard ignored the field — a first poll in
        // that window could badge green "Online Ready"
        // over config-only roles with tier/quality
        // nulls that are not stated-unknown. The badge
        // must name the pending replay (warn, never
        // green) in both languages; the offline-fallback
        // verdict still outranks it.
        let js = String::from_utf8_lossy(&get("app.js").unwrap().data).into_owned();
        for needle in [
            "data.catalog_replay_pending",
            "catalog_replay_pending_cap",
            "catalog_replay_pending_title",
            // Empty provider/model cost rows label
            // "(unattributed)", never blank.
            "name || t(\"unattributed_label\")",
        ] {
            assert!(js.contains(needle), "app.js must contain `{needle}`");
        }
        let offline_at = js.find("if (data.offline_fallback_recommended)").unwrap();
        let pending_at = js.find("data.catalog_replay_pending").unwrap();
        let ready_at = js.find("t(\"online_ready\")").unwrap();
        assert!(
            offline_at < pending_at && pending_at < ready_at,
            "pending badge sits between offline verdict and ready claims"
        );
    }
}
