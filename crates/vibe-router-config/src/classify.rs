//! Error classification: the rule table as a decision function.
//!
//! This is the "behaviour is configuration" principle applied to failure:
//! whether an upstream error means *fall over* or *hand it back* is decided
//! by an ordered table defined in TOML, not by code.
//!
//! Evaluation order is the semantics:
//!   1. Text rules, in declaration order (a `429` whose body says
//!      "quota exceeded" should back off exponentially, not sleep 5s),
//!      but only on statuses where the wording is plausible
//!      evidence of a provider/account fault (401/402/403/408/429
//!      and 5xx): a 400 mentioning "capacity" is the client's bad
//!      request, not an overloaded provider.
//!   2. Status rules, in declaration order.
//!   3. Built-in fallbacks: non-account 4xx are request-scoped (do NOT fall
//!      over, do NOT cool down — that would remove a healthy connection from
//!      rotation and hide the real cause), except 404 and 408 (the
//!      candidate never answered in time): the candidate was
//!      chosen by the router from config/catalog, so an upstream 404 (JSON
//!      model-not-found or a non-JSON error page alike) means that
//!      candidate's model/endpoint is gone — fall over and cool it, or a
//!      dead catalog entry stops the whole free/auto chain. The non-JSON
//!      404/410 (HTML auth wall / dead gateway, the router-generated
//!      detail) cools at provider scope — siblings share the gateway —
//!      while a JSON model-not-found cools only that model. Anything else
//!      is transient. Same for a 400 whose wording/code clearly
//!      names an invalid/unknown model or alias (a stale catalog
//!      alias, e.g. "Invalid model or alias: …"): candidate fault,
//!      fall over + cool. A 400/413 whose wording clearly names a
//!      context-window overflow ("context_length_exceeded",
//!      "prompt is too long", …) is candidate-scoped too: fall
//!      over preferring a larger stated window, without cooling
//!      (the candidate is healthy for smaller requests). A
//!      400/409/422 whose wording/code clearly names a
//!      content-filter refusal is the same candidate-scoped
//!      verdict as a content-filter 403: fail over without
//!      cooling (wave 90 batch A). Candidate-scoped
//!      upstream statuses (405/406/407/413/414/415/417/
//!      421/424/426/431/451, waves 92 batch C and 113
//!      batch A) likewise fail over without
//!      cooling: the router chose this candidate and its
//!      endpoint/protocol/legal posture, so another member
//!      may serve what this one refused, and the candidate
//!      stays in rotation for requests it can serve. Any
//!      other 400 is the client's and stops the chain. An
//!      explicit operator rule still wins.
//!
//! The classifier returns an [`Outcome`] carrying the cooldown and backoff
//! level it decided, so the routing loop passes one value to health accounting
//! with no intermediate representation to keep in sync.

use std::time::Duration;

use vibe_router_core::{
    floor_fallback_cooldown, is_account_billing_wording, is_account_state_wording, is_auth_wording,
    is_clear_account_wording, is_content_filter_only_wording, is_context_overflow_only_wording,
    is_context_overflow_wording, is_dead_model_only_wording, is_invalid_model_wording,
    is_non_json_gateway_detail, is_overloaded_wording, is_permission_wording, is_quota_wording,
    is_rate_limit_wording, needle_at_token_start, needle_at_token_start_not_key_governed,
    needle_contains_not_key_governed, parse_stated_wait, transient_upstream_status,
    with_normalized_code_segments, CooldownScope, ErrorClassifier, Fallback, Outcome, RetryHint,
};

use crate::schema::{
    default_error_rules, ErrorRule, ErrorRuleMatch, LimitsConfig, RetryConfig, StrategyConfig,
    ACCOUNT_BLOCKED_COOLDOWN_MS, ACCOUNT_BLOCKED_NEEDLES, QUOTA_COOLDOWN_FLOOR_MS, QUOTA_NEEDLES,
};

/// Classifier backed by the config rule table.
#[derive(Debug, Clone)]
pub struct ConfigClassifier {
    rules: Vec<ErrorRule>,
    /// The built-in default table, kept to tell a default
    /// verdict (which may carry provider scope, wave 89
    /// batch B) from an operator custom rule (always model
    /// scope: the operator stated a candidate verdict, not
    /// an account verdict). A custom rule byte-identical to
    /// a default is the default verdict.
    defaults: Vec<ErrorRule>,
    transient_ms: u64,
    max_ms: u64,
    backoff_base_ms: u64,
    backoff_max_ms: u64,
    backoff_max_levels: u32,
    retry: RetryConfig,
}

impl ConfigClassifier {
    pub fn new(limits: &LimitsConfig, strategy: &StrategyConfig, rules: Vec<ErrorRule>) -> Self {
        Self {
            rules,
            defaults: default_error_rules(),
            transient_ms: limits.cooldown.transient_ms,
            max_ms: limits.cooldown.max_ms,
            backoff_base_ms: limits.backoff.base_ms,
            backoff_max_ms: limits.backoff.max_ms,
            backoff_max_levels: limits.backoff.max_levels,
            retry: strategy.retry.clone(),
        }
    }

    fn verdict(&self, rule: &ErrorRule, status: u16, prev_level: u32, lower: &str) -> Outcome {
        let scope = if self.defaults.iter().any(|d| d == rule) {
            scope_for(status, lower)
        } else {
            CooldownScope::Model
        };
        if rule.failover_without_cooldown {
            return Outcome::FailoverNoCooldown { status };
        }
        if !rule.fallback {
            return Outcome::ClientError { status };
        }
        if rule.backoff {
            let level = (prev_level + 1).min(self.backoff_max_levels);
            // `cooldown_ms` on a backoff rule is the floor
            // the verdict never drops below (wave 88 batch
            // B2: the default quota rules floor at 10
            // minutes, past the backoff ceiling, because an
            // exhausted free allowance stating no wait is
            // not a short-backoff fault). The operator cap
            // still applies via `capped`.
            let delay = self
                .backoff_base_ms
                .saturating_mul(1u64 << level.saturating_sub(1).min(20))
                .min(self.backoff_max_ms)
                .max(rule.cooldown_ms.unwrap_or(0))
                .max(1);
            return Outcome::Fallback(
                Fallback::new(status)
                    .with_scope(scope)
                    .with_cooldown(self.capped(Duration::from_millis(delay)))
                    .with_backoff(level),
            );
        }
        let cooldown = rule
            .cooldown_ms
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_millis(self.transient_ms));
        // No `with_backoff`: a fixed-cooldown fallback leaves the
        // stored exponential-backoff level untouched — only a
        // success resets it, and only a backoff rule raises it.
        Outcome::Fallback(
            Fallback::new(status)
                .with_scope(scope)
                .with_cooldown(self.capped(cooldown)),
        )
    }

    /// Account-blocked verdict: long cooldown, scope from
    /// the wording (account evidence is provider scope
    /// unless it states a per-model limit).
    fn account_blocked_verdict(&self, status: u16, lower: &str) -> Outcome {
        Outcome::Fallback(
            Fallback::new(status)
                .with_scope(scope_for(status, lower))
                .with_cooldown(self.capped(Duration::from_millis(ACCOUNT_BLOCKED_COOLDOWN_MS))),
        )
    }

    /// Quota/free-allowance verdict: exponential backoff
    /// floored at the quota floor, scope from the wording.
    fn quota_verdict(&self, status: u16, lower: &str, prev_level: u32) -> Outcome {
        let level = (prev_level + 1).min(self.backoff_max_levels);
        let delay = self
            .backoff_base_ms
            .saturating_mul(1u64 << level.saturating_sub(1).min(20))
            .min(self.backoff_max_ms)
            .max(QUOTA_COOLDOWN_FLOOR_MS)
            .max(1);
        Outcome::Fallback(
            Fallback::new(status)
                .with_scope(scope_for(status, lower))
                .with_cooldown(self.capped(Duration::from_millis(delay)))
                .with_backoff(level),
        )
    }

    /// Rate-limit/overload verdict on a client-error
    /// envelope (wave 93 batch A): exponential backoff
    /// exactly as the default text rules give the same
    /// wording on 429/529, scope from the wording.
    fn pacing_verdict(&self, status: u16, lower: &str, prev_level: u32) -> Outcome {
        let level = (prev_level + 1).min(self.backoff_max_levels);
        let delay = self
            .backoff_base_ms
            .saturating_mul(1u64 << level.saturating_sub(1).min(20))
            .min(self.backoff_max_ms)
            .max(1);
        Outcome::Fallback(
            Fallback::new(status)
                .with_scope(scope_for(status, lower))
                .with_cooldown(self.capped(Duration::from_millis(delay)))
                .with_backoff(level),
        )
    }

    /// Cooldown for a dead-catalog candidate fault (404 /
    /// invalid-model 400, wave 88 quota-failover): at
    /// least 10 minutes so a gone model stops re-burning
    /// attempt-cap slots on the transient flap, never
    /// below an operator's longer transient window, and
    /// capped at `limits.cooldown.max_ms` like every
    /// verdict.
    fn dead_candidate_cooldown(&self) -> Duration {
        self.capped(Duration::from_millis(self.transient_ms.max(10 * 60_000)))
    }

    fn builtin(&self, status: u16, lower: &str, prev_level: u32) -> Outcome {
        // Account-blocked wording (wave 88 quota-failover)
        // cools the candidate long even when the default
        // text rules were replaced: the account cannot
        // serve on any key, so failover-without-cooldown
        // re-burns an attempt every request. Quota wording
        // on an account status backs off the same way.
        // Narrow needles only — a content-filter 403 and a
        // generic dead key keep the verdict below.
        // Wave 89 batch B: the same account evidence on
        // 408/429/5xx (text-rule-plausible statuses) is the
        // same account fault; with defaults replaced it fell
        // to the transient window at model scope and siblings
        // re-burned the cap.
        if (matches!(status, 401 | 402 | 403 | 408 | 429) || status >= 500)
            && (ACCOUNT_BLOCKED_NEEDLES
                .iter()
                .any(|needle| needle_at_token_start_not_key_governed(lower, needle))
                // Wave 151 batch A: the copula/status
                // account states book the same verdict
                // as their bare needle twins. Wave 152
                // batch A: exhausted credit/balance/
                // budget evidence beside them.
                || is_account_state_wording(lower)
                || is_account_billing_wording(lower))
        {
            return self.account_blocked_verdict(status, lower);
        }
        // 429 included (batch B2): with the defaults
        // replaced and no operator 429 rule, canonical
        // quota wording fell to the transient window
        // instead of the floored quota verdict the default
        // text rules give. An explicit operator rule still
        // wins (checked earlier).
        // Wave 160 batch A: the quota-exceeded needle
        // judges at a token boundary with its negated
        // tail (`quota exceeded: no` states the
        // healthy account), not as a substring.
        if (matches!(status, 401 | 402 | 403 | 408 | 429) || status >= 500)
            && (needle_at_token_start(lower, "quota exceeded")
                // Wave 152 batch A: the consumed/gone/
                // zero-remaining quota/allowance
                // predicates beside the quota needles.
                || is_quota_wording(lower)
                || QUOTA_NEEDLES.iter().any(|needle| needle_at_token_start(lower, needle))
                // Billing-only wording on a bare 402 keeps
                // the account-blocked verdict below, not the
                // quota floor.
                || (status != 402 && is_provider_scope_wording(lower)))
        {
            return self.quota_verdict(status, lower, prev_level);
        }
        // Wave 103 batch A: the same account/quota
        // evidence on a candidate-fault envelope
        // (404/410 dead catalog, 405/413/415/421/424/
        // 426/451 candidate-scoped) is the same account
        // fault — judged at the envelope it cooled one
        // model at model scope (or failed over cooling
        // nothing), so siblings re-burned attempts on
        // an account the upstream stated cannot serve.
        // Generic wording keeps the envelope verdict
        // below; an explicit operator status rule was
        // checked earlier and still wins.
        if matches!(
            status,
            404 | 405 | 406 | 407 | 410 | 413 | 414 | 415 | 417 | 421 | 424 | 425 | 426 | 431 | 451
        ) && (ACCOUNT_BLOCKED_NEEDLES
            .iter()
            .any(|needle| needle_at_token_start_not_key_governed(lower, needle))
            // Wave 151 batch A: see the account arm above.
            || is_account_state_wording(lower)
            || is_account_billing_wording(lower)
            || is_billing_wording(lower))
        {
            return self.account_blocked_verdict(status, lower);
        }
        if matches!(
            status,
            404 | 405 | 406 | 407 | 410 | 413 | 414 | 415 | 417 | 421 | 424 | 425 | 426 | 431 | 451
        ) && (needle_at_token_start(lower, "quota exceeded")
            || is_quota_wording(lower)
            || QUOTA_NEEDLES
                .iter()
                .any(|needle| needle_at_token_start(lower, needle))
            || is_provider_scope_wording(lower))
        {
            return self.quota_verdict(status, lower, prev_level);
        }
        // A content-only verdict on a 402/429/5xx
        // envelope (wave 97 batch A) is the 403
        // failover-without-cooldown verdict: with the
        // defaults replaced it cooled the model as a
        // billing/pacing/provider fault. Quota/account
        // wording above already kept its verdict; an
        // explicit operator rule was checked earlier.
        // Wave 104 batch A: dead-candidate/timeout
        // envelopes join the content-only set; judged at
        // the envelope they booked a model cooldown for
        // a request-scoped refusal.
        if (matches!(
            status,
            402 | 404 | 406 | 407 | 408 | 410 | 414 | 417 | 425 | 429 | 431
        ) || status >= 500)
            && is_content_filter_only_wording(lower)
        {
            return Outcome::FailoverNoCooldown { status };
        }
        // Account-scoped 4xx keep their configured rules (401/402/403/429);
        // a bare 4xx that matched nothing is the caller's problem.
        // Unmatched 401/403 (defaults replaced) still fail over
        // without cooling, matching the default rules: a dead key
        // is never a reason to stop the chain or cool the model.
        if matches!(status, 401 | 403) {
            return Outcome::FailoverNoCooldown { status };
        }
        // Bare 402 is the billing fault without the wording
        // (wave 88 quota-failover): the account cannot pay
        // for this candidate, so it cools on the
        // account-blocked scale, not the transient window.
        // An explicit operator 402 rule still wins.
        if status == 402 {
            // Provider scope (wave 89 batch B), gated to
            // pool-less candidates by the driver: a pooled
            // 402 does not rotate, so its other keys are
            // untested and the provider must not cool.
            return self.account_blocked_verdict(status, lower);
        }
        // Upstream 404 is a candidate fault, not a client fault:
        // the client asked for a combo/auto model (or a declared
        // provider/model) and the router picked this candidate.
        // A catalog model that vanished — JSON `model_not_found`
        // or a bare non-JSON 404 page — must fail over to the
        // next chain member and cool long (wave 88
        // quota-failover: the 30s transient window let dead
        // catalog entries re-burn attempt-cap slots on every
        // flap), not stop the chain as
        // `invalid_request_error`. The client's own bad
        // request is 400/422 and still stops the chain below.
        // An explicit operator 404 rule still wins (checked
        // earlier).
        // 410 Gone is the same dead-catalog fault stated
        // permanently (wave 88 quota-failover same-class
        // hunt: it fell into the client-4xx arm and stopped
        // the chain).
        // Scope (wave 89 batch B2 live follow-up): a JSON
        // model-not-found is this candidate's model gone —
        // model scope, siblings may serve. A non-JSON
        // 404/410 (the router-generated detail for an HTML
        // auth-wall/dead-gateway page, live: ten kilo
        // siblings each burned an attempt on it) is the
        // gateway itself — provider scope, so the driver's
        // pool-less gate cools the provider and its in-walk
        // sibling skip stops the burn. An explicit operator
        // 404/410 rule still wins above at model scope.
        if matches!(status, 404 | 410) {
            return Outcome::Fallback(
                Fallback::new(status)
                    .with_scope(scope_for(status, lower))
                    .with_cooldown(self.dead_candidate_cooldown()),
            );
        }
        // Upstream 408 is the candidate not answering in
        // time (wave 79 batch B): text rules already treat
        // it as provider-fault evidence, but a bare 408
        // fell into the client-4xx arm below and stopped
        // the chain. Fail over with a transient cooldown
        // like 429/5xx; the driver surfaces a terminal 408
        // only when the chain is exhausted. An explicit
        // operator 408 rule still wins (checked earlier).
        if status == 408 {
            return Outcome::Fallback(
                Fallback::new(status)
                    .with_cooldown(self.capped(Duration::from_millis(self.transient_ms))),
            );
        }
        // Quota/billing/account wording on 400/409/422 is
        // the same candidate fault in client-error clothing
        // (wave 89 batch B): some gateways state an exhausted
        // free allowance or a blocked account as a 400, and
        // the terminal client-error verdict stopped the whole
        // daily-free chain on one dead member. Narrow wording
        // only — a generic 400/409/422 stays a client error
        // below, and an explicit operator status rule still
        // wins (checked earlier). Wave 111 batch A: judged
        // before the dead-model arm below — quota/account
        // wording beside a dead model keeps the account
        // verdict (wave 110 on a pacing envelope), where
        // the model-scope dead cooldown left siblings
        // re-burning the exhausted allowance.
        if matches!(status, 400 | 409 | 422)
            && (ACCOUNT_BLOCKED_NEEDLES
                .iter()
                .any(|needle| needle_at_token_start_not_key_governed(lower, needle))
                // Wave 151 batch A: see the account arm above.
                || is_account_state_wording(lower)
                || is_account_billing_wording(lower)
                || is_billing_wording(lower))
        {
            return self.account_blocked_verdict(status, lower);
        }
        if matches!(status, 400 | 409 | 422)
            && (needle_at_token_start(lower, "quota exceeded")
                || is_quota_wording(lower)
                || QUOTA_NEEDLES
                    .iter()
                    .any(|needle| needle_at_token_start(lower, needle))
                || is_provider_scope_wording(lower))
        {
            return self.quota_verdict(status, lower, prev_level);
        }
        // Upstream 400 naming an invalid/unknown model or alias
        // is the same candidate fault in 400 clothing (wave-32
        // watch: daily-free died on a stale catalog alias,
        // "Invalid model or alias: openai/gpt-6-luna:classic").
        // The router chose this candidate, so the next member
        // may serve; cool long like 404 so a gone model is
        // not hammered every request. Narrow wording only —
        // a generic 400 (bad params, …) stays a client error
        // below.
        if matches!(status, 400 | 409 | 422) && is_invalid_model_wording(lower) {
            return Outcome::Fallback(
                Fallback::new(status).with_cooldown(self.dead_candidate_cooldown()),
            );
        }
        // Context-window overflow (400, or 413 from gateways
        // that phrase it as payload-too-large) is scoped to
        // this candidate's window, not to the request: a
        // chain member with a larger stated window may serve
        // it, so the driver fails over preferring larger
        // windows instead of handing the client a terminal
        // 400 while one remains. No cooldown — the candidate
        // is healthy for smaller requests. Narrow wording
        // only: a rate-limit "request too large … tokens per
        // minute" on 429 keeps its backoff rule, a bare 413
        // takes the candidate-scoped failover below, and a
        // parameter error mentioning `context_length` stays
        // a client error. The driver still answers the
        // honest terminal 400 when no larger (or unknown)
        // window remains, so this never makes a genuinely
        // oversized request retry pointlessly.
        if matches!(status, 400 | 409 | 413 | 422) && is_context_overflow_wording(lower) {
            return Outcome::ContextOverflow { status };
        }
        // Content-filter wording on 400/409/422 is the
        // same candidate-scoped refusal a content-filter
        // 403 states (wave 90 batch A): another chain
        // member may serve the content, and this candidate
        // is healthy for other requests, so fail over
        // without cooling instead of stopping the chain
        // as a terminal client error. Narrow wording/code
        // only (shared core verdict); account/quota
        // wording above still wins when both are stated,
        // and an explicit operator rule was checked
        // earlier. Wave 111 batch A: content stated
        // alone — a rate/auth/overload fault beside it
        // is not content-only (waves 98/100) and books
        // its own verdict in the arms below, instead
        // of failing over cooling and marking nothing.
        if matches!(status, 400 | 409 | 422) && is_content_filter_only_wording(lower) {
            return Outcome::FailoverNoCooldown { status };
        }
        // Typed/text rate-limit, overload, and auth
        // verdicts on 400/409/422 (wave 93 batch A
        // finding 1) are the same candidate faults the
        // in-stream twin maps to 429/529/401: the text
        // rules are gated away from these statuses (a 400
        // mentioning "capacity" is the client's request),
        // so without these arms the verdict stopped the
        // chain as a terminal client error and never
        // rotated or marked a key. Narrow wording only
        // (shared core verdicts); account/quota/content
        // wording above still wins when both are stated,
        // a generic 400/409/422 stays a client error
        // below, and an explicit operator status rule was
        // checked earlier. Auth/permission fails over
        // without cooling the model (the key is the
        // fault, exactly as a 401/403); rate/overload
        // cools with backoff, as on 429/529.
        if matches!(status, 400 | 406 | 407 | 409 | 414 | 417 | 422 | 425 | 431)
            && (is_rate_limit_wording(lower)
                || is_overloaded_wording(lower)
                // Wave 117 batch A: a typed transient
                // upstream verdict on a client envelope
                // is the same candidate fault its
                // 502/504 twin books.
                || transient_upstream_status(lower).is_some())
        {
            return self.pacing_verdict(status, lower, prev_level);
        }
        if matches!(status, 400 | 406 | 407 | 409 | 414 | 417 | 422 | 425 | 431)
            && (is_auth_wording(lower) || is_permission_wording(lower))
        {
            return Outcome::FailoverNoCooldown { status };
        }
        // Candidate-scoped upstream statuses (wave 92
        // batch C): each names this candidate's endpoint,
        // protocol, dependency, or legal posture, not a
        // defect in the client's request — the router
        // chose the candidate, so another chain member
        // may serve it, and stopping the chain handed the
        // client a terminal error while a healthy member
        // sat behind a misconfigured one. 405 (method not
        // allowed on this endpoint), 415 (media type this
        // endpoint refuses), 421 (misdirected request /
        // authority mismatch on this connection), 424 (a
        // dependency of this candidate failed), 426 (this
        // candidate demands a protocol upgrade), and 451
        // (legal/region block on this provider) all fail
        // over. No cooldown: none of them states the
        // candidate is unhealthy for the requests it can
        // serve, and the attempt cap already bounds the
        // re-burn if the refusal is permanent; an operator
        // who wants one cooled states a status rule,
        // which was checked earlier and still wins.
        // Bare 413 is the same shape: payload too large
        // for this candidate or its gateway (a smaller
        // request, a larger-window member, or a later
        // per-minute window may all serve), while the
        // overflow-worded 413 above keeps its
        // larger-window verdict. Generic 400/409/422
        // wording above is unchanged and still stops the
        // chain.
        // Wave 113 batch A: 425 Too Early is
        // explicitly retryable — it cools
        // transiently like 408 so a stated wait
        // floors the cooldown instead of the
        // candidate reopening inside it on the
        // next request. Wording verdicts above
        // (account/quota/content/pacing/auth)
        // already booked their own verdict.
        if status == 425 {
            return Outcome::Fallback(
                Fallback::new(status)
                    .with_cooldown(self.capped(Duration::from_millis(self.transient_ms))),
            );
        }
        if matches!(
            status,
            405 | 406 | 407 | 413 | 414 | 415 | 417 | 421 | 424 | 426 | 431 | 451
        ) {
            return Outcome::FailoverNoCooldown { status };
        }
        if (400..500).contains(&status) && !matches!(status, 402 | 429) {
            return Outcome::ClientError { status };
        }
        // As above: leave the backoff level untouched.
        Outcome::Fallback(
            Fallback::new(status)
                .with_cooldown(self.capped(Duration::from_millis(self.transient_ms))),
        )
    }

    fn capped(&self, d: Duration) -> Duration {
        let ms = d.as_millis() as u64;
        Duration::from_millis(ms.min(self.max_ms.max(1)))
    }
}

/// Clear account/provider quota wording (wave 89 batch B):
/// the evidence names the account, organisation, project,
/// free allowance, credits/balance, or billing state — every
/// sibling model on the provider shares it. Deliberately
/// absent: bare `quota_exceeded` / `quota exceeded`, generic
/// rate limit, capacity, overloaded, and per-model limits
/// (see [`is_model_scope_wording`]) — those cool one model.
/// `insufficient_quota` is included: it states the account
/// has no quota left (the billing fault), unlike the bare
/// `quota_exceeded` a per-model window also states. Wave 89
/// batch B2 live follow-up: llm7's exact wording is "Your
/// free token allowance has been reached. Please retry in
/// 32768 seconds." — it carries none of the batch-B needles
/// ("free allowance" is split by "token", the verb is
/// "reached" not "exhausted"), so siblings kept burning
/// attempts; the token/reached variants are listed
/// explicitly even where one subsumes another.
fn is_provider_scope_wording(lower: &str) -> bool {
    const NEEDLES: &[&str] = &[
        // Wave 151 batch A: the allowance ran-out/gone
        // forms scope to the provider as allowance
        // exhausted does, as core clear-account judges.
        "ran out of allowance",
        "out of allowance",
        "allowance is gone",
        "free allowance",
        "free token allowance",
        "free allowance reached",
        "free-tier allowance",
        "free tier allowance",
        "allowance exhausted",
        "allowance has been exhausted",
        "allowance is exhausted",
        "allowance has been reached",
        "allowance reached",
        "token allowance reached",
        "token allowance exhausted",
        "daily free",
        "daily_free",
        "daily allowance",
        "insufficient_quota",
        "insufficient quota",
        "resource_exhausted",
        "resource exhausted",
        "account quota",
        "account's quota",
        "quota for this account",
        "quota for your account",
        "organization quota",
        "organisation quota",
        "organization's quota",
        "organisation's quota",
        "org quota",
        "project quota",
        "project's quota",
        "quota for this project",
        "quota for your project",
        "workspace quota",
        "organization blocked",
        "organisation blocked",
        "organization is blocked",
        "organisation is blocked",
        "project blocked",
        "project is blocked",
        "project suspended",
        "project is suspended",
        "billing_error",
        "billing error",
        "payment required",
        "payment_required",
        "add credits",
        // Wave 106 batch A: the clear-account twin of
        // "add credits" was missing here, so the
        // verdict cooled one model at model scope and
        // the sibling skip never engaged.
        "add a payment method",
        // Wave 107 batch A: the current-quota account
        // state, as in core's clear-account list.
        "exceeded your current quota",
        // Wave 126 batch A: see core clear-account.
        "exhausted your quota",
        "exhausted the quota",
        // Wave 127 batch A: used-up quota/credits
        // and not-enough/low-balance account states
        // scope to the provider as exhausted quota
        // does.
        "used up your quota",
        "used up the quota",
        "quota used up",
        "credits used up",
        "used up your credits",
        "not enough credits",
        "not enough balance",
        "low balance",
        "balance low",
        "exceeded the current quota",
        // Wave 128 batch A: the overdue/unpaid/
        // outstanding payment, spend/budget-cap,
        // billing/payment-issue, wallet/top-up, and
        // plan-limit-reached account states scope to
        // the provider as out-of-credits does, as
        // core clear-account judges.
        "payment overdue",
        "payment_overdue",
        "overdue payment",
        "overdue_payment",
        "invoice overdue",
        "invoice_overdue",
        "unpaid invoice",
        "unpaid_invoice",
        "unpaid balance",
        "unpaid_balance",
        "outstanding balance",
        "outstanding_balance",
        "outstanding invoice",
        "outstanding_invoice",
        "balance overdue",
        "balance_overdue",
        "spend cap reached",
        "code: spending_cap)",
        "code: spend_cap)",
        "budget cap reached",
        "budget cap exceeded",
        "code: budget_cap)",
        "billing issue",
        "code: billing_issue)",
        "payment issue",
        "code: payment_issue)",
        "wallet exhausted",
        "insufficient wallet balance",
        "insufficient_wallet_balance",
        "insufficient account balance",
        "top up your account",
        "please top up",
        "recharge your account",
        "add funds",
        "plan limit reached",
        "plan_limit_reached",
        // Wave 129 batch A: the credit-limit-reached,
        // empty-balance, trial-period-expired,
        // credits-run-out, invoice-is-unpaid,
        // states scope to the provider as credit
        // limit exceeded / unpaid invoice do, as
        // core clear-account judges.
        "credit limit reached",
        "credit_limit_reached",
        "credit-limit-reached",
        "balance is empty",
        "empty balance",
        "trial period expired",
        "trial_period_expired",
        "trial-period-expired",
        "credits have run out",
        "credit has run out",
        "invoice is unpaid",
        "account past due",
        "past due balance",
        "past-due balance",
        "balance past due",
        // Wave 130 batch A: the reversed overdue/
        // unpaid/past-due, no-funds, empty-wallet,
        // subscription-ended, and membership-
        // expired account states, and the
        // insufficient/depleted/exhausted balance
        // and inactive/locked/closed/terminated/
        // banned/blocked/suspended account states
        // scope to the provider as out-of-credits
        // does, as core clear-account judges;
        // judged model-scope, siblings re-burned
        // the account.
        "overdue invoice",
        "overdue_invoice",
        "past due invoice",
        "past_due_invoice",
        "invoice past due",
        "invoice_past_due",
        "bill overdue",
        "overdue bill",
        "unpaid bill",
        "bill unpaid",
        "invoice unpaid",
        "payment past due",
        "past due payment",
        "no funds",
        "no funds remaining",
        "no_funds_remaining",
        "funds insufficient",
        "funds are insufficient",
        "credits insufficient",
        "credits are depleted",
        "empty wallet",
        "wallet is empty",
        "subscription ended",
        "subscription_ended",
        "subscription has ended",
        "membership expired",
        "membership_expired",
        "membership has expired",
        "balance is depleted",
        "funds are depleted",
        "account is inactive",
        "account is locked",
        "account is closed",
        "credits remaining is zero",
        "balance remaining is zero",
        "insufficient balance",
        "balance too low",
        "credits depleted",
        "insufficient funds",
        "balance depleted",
        "balance exhausted",
        "credits exhausted",
        "credit exhausted",
        "free credits exhausted",
        "account inactive",
        "account locked",
        "account closed",
        "account terminated",
        "account deactivated",
        "account banned",
        "account blocked",
        "account suspended",
        "account disabled",
        "billing account suspended",
        // Wave 131 batch A: the balance/amount-due,
        // is-inactive/is-expired, low/running-low,
        // credits-left-zero, and payment-is-
        // required account states, and the
        // balance-is-zero / insufficient-credit-
        // balance / organization-deactivated /
        // workspace-suspended states that already
        // booked 402, scope to the provider as
        // out-of-credits does, as core
        // clear-account judges; judged model-
        // scope, siblings re-burned the account.
        "balance due",
        "balance_due",
        "amount due",
        "amount_due",
        "balance is due",
        "amount is due",
        "subscription is inactive",
        "subscription inactive",
        "subscription_inactive",
        "plan is expired",
        "plan has expired",
        "membership is expired",
        "trial is expired",
        "balance is low",
        "balance_low",
        "low_balance",
        "credits are low",
        "funds are low",
        "balance running low",
        "credits running low",
        "low credits",
        "low funds",
        "funds low",
        "credits left is zero",
        "remaining credits is zero",
        "payment is required",
        "wallet is depleted",
        "balance has been depleted",
        "account balance is zero",
        "balance is zero",
        "wallet balance is zero",
        "insufficient credit balance",
        "organization deactivated",
        "workspace suspended",
        // Wave 132 batch A: the charge-failed,
        // billing-failed, account-has-been-
        // closed, subscription-has-been-
        // cancelled, plan-has-ended, and plan-
        // is-inactive account states, and the
        // account-has-been-suspended /
        // workspace-deactivated states that
        // already booked 402, scope to the
        // provider as payment failed does, as
        // core clear-account judges; judged
        // model-scope, siblings re-burned the
        // account.
        "charge failed",
        "charge_failed",
        "billing failed",
        "billing_failed",
        "account has been closed",
        "account has been terminated",
        "account has been locked",
        "account has been suspended",
        "account_has_been_suspended",
        "account has been disabled",
        "account has been deactivated",
        "account has been banned",
        "account has been blocked",
        "workspace has been suspended",
        "organization has been suspended",
        "workspace deactivated",
        "subscription has been cancelled",
        "subscription has been canceled",
        "plan has been cancelled",
        "plan has been canceled",
        "membership has been cancelled",
        "trial has been cancelled",
        "plan has ended",
        "subscription is cancelled",
        "subscription is canceled",
        "subscription is ended",
        "plan is cancelled",
        "plan is ended",
        "plan is inactive",
        "membership is inactive",
        "trial is inactive",
        "organization closed",
        "organization terminated",
        "workspace closed",
        "workspace terminated",
        "account is terminated",
        // Wave 108 batch A: squashed typed tokens
        // state the same account verdict.
        "insufficientquota",
        "resourceexhausted",
        // Wave 109 batch A: machine-code underscore
        // twins of the allowance/account phrases
        // above; stated only as a code, the verdict
        // cooled one model and siblings re-burned it.
        "free_allowance",
        "free_token_allowance",
        "free_tier_allowance",
        "allowance_exhausted",
        "allowance_reached",
        "token_allowance_reached",
        "token_allowance_exhausted",
        "daily_allowance",
        "account_quota",
        "organization_quota",
        "organisation_quota",
        "org_quota",
        "project_quota",
        "workspace_quota",
        // Wave 111 batch A: hyphenated slug twins.
        "free-allowance",
        "free-token-allowance",
        "free-tier-allowance",
        "allowance-exhausted",
        "allowance-reached",
        "token-allowance-reached",
        "token-allowance-exhausted",
        "daily-allowance",
        "insufficient-quota",
        "resource-exhausted",
        "account-quota",
        "organization-quota",
        "organisation-quota",
        "org-quota",
        "project-quota",
        "workspace-quota",
        "billing-error",
        "payment-required",
        // Wave 112 batch A: dotted slug twins.
        "free.allowance",
        "free.token.allowance",
        "free.tier.allowance",
        "allowance.exhausted",
        "allowance.reached",
        "token.allowance.reached",
        "token.allowance.exhausted",
        "daily.allowance",
        "insufficient.quota",
        "resource.exhausted",
        "account.quota",
        "organization.quota",
        "organisation.quota",
        "org.quota",
        "project.quota",
        "workspace.quota",
        "billing.error",
        "payment.required",
        // Wave 113 batch A: squashed camelCase
        // typed tokens state the same account verdict.
        "freeallowance",
        "freetokenallowance",
        "freetierallowance",
        "allowanceexhausted",
        "allowancereached",
        "tokenallowancereached",
        "tokenallowanceexhausted",
        "dailyallowance",
        "accountquota",
        "organizationquota",
        "organisationquota",
        "orgquota",
        "projectquota",
        "workspacequota",
        "billingerror",
        // Wave 114 batch A: the depleted
        // allowance account state, as its
        // exhausted twin above.
        "allowance depleted",
        "allowance_depleted",
        "allowance-depleted",
        "allowance.depleted",
        "allowancedepleted",
        "paymentrequired",
        // Wave 115 batch A: the exceeded-allowance and
        // add-credits account states, as their
        // exhausted twins above (the remaining wave-115
        // account forms arrive via ACCOUNT_BLOCKED).
        "allowance exceeded",
        "allowance_exceeded",
        "allowance-exceeded",
        "allowance.exceeded",
        "allowanceexceeded",
        "add_credits",
        "add-credits",
        "add.credits",
        "addcredits",
        "add_a_payment_method",
        "add-a-payment-method",
        "add.a.payment.method",
        "addapaymentmethod",
        "add payment method",
        "add_payment_method",
        "add-payment-method",
        "add.payment.method",
        "addpaymentmethod",
        // Wave 116 batch A: the exhausted free
        // tier is the free-allowance account state
        // every sibling shares.
        "free tier exhausted",
        "free_tier_exhausted",
        "free-tier-exhausted",
        "free.tier.exhausted",
        "freetierexhausted",
        "free tier limit reached",
        "free_tier_limit_reached",
        "free-tier-limit-reached",
        "free.tier.limit.reached",
        "freetierlimitreached",
        // Wave 119 batch A: the exceeded-current-
        // quota account state, as its current-quota
        // twin above.
        "exceeded current quota",
        "exceeded_current_quota",
        "exceeded-current-quota",
        "exceeded.current.quota",
        "exceededcurrentquota",
        // Wave 120 batch A: the service-quota and
        // free-quota account states every sibling
        // shares (plan-required arrives via
        // ACCOUNT_BLOCKED).
        "service quota exceeded",
        "service_quota_exceeded",
        "service-quota-exceeded",
        "service.quota.exceeded",
        "servicequotaexceeded",
        "service quota exceeded exception",
        "service_quota_exceeded_exception",
        "service-quota-exceeded-exception",
        "service.quota.exceeded.exception",
        "servicequotaexceededexception",
        "free quota exhausted",
        "free_quota_exhausted",
        "free-quota-exhausted",
        "free.quota.exhausted",
        "freequotaexhausted",
        "free quota exceeded",
        "free_quota_exceeded",
        "free-quota-exceeded",
        "free.quota.exceeded",
        "freequotaexceeded",
        // Wave 123 batch A: free/plan/seat/org limit account states every sibling shares, as core clear-account judges.
        "free limit exceeded",
        "free_limit_exceeded",
        "free-limit-exceeded",
        "free.limit.exceeded",
        "freelimitexceeded",
        "plan limit exceeded",
        "plan_limit_exceeded",
        "plan-limit-exceeded",
        "plan.limit.exceeded",
        "planlimitexceeded",
        "seat limit exceeded",
        "seat_limit_exceeded",
        "seat-limit-exceeded",
        "seat.limit.exceeded",
        "seatlimitexceeded",
        "user limit exceeded",
        "user_limit_exceeded",
        "user-limit-exceeded",
        "user.limit.exceeded",
        "userlimitexceeded",
        "member limit exceeded",
        "member_limit_exceeded",
        "member-limit-exceeded",
        "member.limit.exceeded",
        "memberlimitexceeded",
        "project limit exceeded",
        "project_limit_exceeded",
        "project-limit-exceeded",
        "project.limit.exceeded",
        "projectlimitexceeded",
        "organization limit exceeded",
        "organization_limit_exceeded",
        "organization-limit-exceeded",
        "organization.limit.exceeded",
        "organizationlimitexceeded",
        "workspace limit exceeded",
        "workspace_limit_exceeded",
        "workspace-limit-exceeded",
        "workspace.limit.exceeded",
        "workspacelimitexceeded",
        "account limit exceeded",
        "account_limit_exceeded",
        "account-limit-exceeded",
        "account.limit.exceeded",
        "accountlimitexceeded",
        "customer limit exceeded",
        "customer_limit_exceeded",
        "customer-limit-exceeded",
        "customer.limit.exceeded",
        "customerlimitexceeded",
        "tenant limit exceeded",
        "tenant_limit_exceeded",
        "tenant-limit-exceeded",
        "tenant.limit.exceeded",
        "tenantlimitexceeded",
        "storage limit exceeded",
        "storage_limit_exceeded",
        "storage-limit-exceeded",
        "storage.limit.exceeded",
        "storagelimitexceeded",
    ];
    ACCOUNT_BLOCKED_NEEDLES
        .iter()
        .chain(NEEDLES.iter())
        .any(|needle| needle_at_token_start_not_key_governed(lower, needle))
        // Wave 151 batch A: the copula/status account
        // states scope to the provider as their bare
        // twins do, so the sibling skip engages.
        || is_account_state_wording(lower)
        // Wave 152 batch A: clear-account evidence is
        // by definition the state every sibling shares
        // (exhausted allowance/credit beside the
        // account states), so it scopes to the
        // provider; insufficient credit(s) is not
        // clear and stays model scope.
        || is_clear_account_wording(lower)
}

/// Wording that scopes a quota/allowance fault to one model
/// (wave 89 batch B): it wins over provider wording in the
/// same message, because the upstream stated the narrower
/// fault. Model TPM/RPM windows are the canonical case.
fn is_model_scope_wording(lower: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "per-model",
        "per model",
        "model quota",
        "quota for this model",
        "quota for the model",
        "model's quota",
        "model allowance",
        "allowance for this model",
        // Wave 89 batch B2: the token/reached provider
        // variants must not widen a stated per-model
        // allowance ("free token allowance for this model
        // has been reached", "allowance reached for this
        // model") to the whole provider.
        "model token allowance",
        "token allowance for this model",
        "allowance reached for this model",
        "allowance exhausted for this model",
        "tokens per minute",
        "token per minute",
        "requests per minute",
        "request per minute",
        "tpm limit",
        "rpm limit",
        "model tpm",
        "model rpm",
        // Wave 111 batch A: hyphenated slug twins.
        "model-quota",
        "model-allowance",
        "tokens-per-minute",
        "requests-per-minute",
        "tpm-limit",
        "rpm-limit",
        // Wave 112 batch A: dotted slug twins, so a
        // stated per-model scope still wins over
        // the dotted provider reading.
        "model.quota",
        "model.allowance",
        "tokens.per.minute",
        "requests.per.minute",
        "tpm.limit",
        "rpm.limit",
        // Wave 113 batch A: squashed per-model
        // scope still wins over the provider reading.
        "modelquota",
        "modelallowance",
        "tokensperminute",
        "requestsperminute",
        "tpmlimit",
        "rpmlimit",
        // Wave 115 batch A: a stated per-model scope
        // still wins over the exceeded-allowance
        // provider reading.
        "allowance exceeded for this model",
        "allowance_exceeded_for_this_model",
        "free tier exhausted for this model",
        "free_tier_exhausted_for_this_model",
        // Wave 125 batch A: the underscore spelling
        // of a stated per-model scope wins over the
        // provider reading as its spaced/hyphenated/
        // dotted/squashed twins do (one model's
        // pacing window cooled the whole provider).
        "per_model",
        "per.model",
        "permodel",
        "model_quota",
        "model_allowance",
        "quota_for_this_model",
        "quota_for_the_model",
        "allowance_for_this_model",
        "model_token_allowance",
        "token_allowance_for_this_model",
        "allowance_reached_for_this_model",
        "allowance_exhausted_for_this_model",
        "tokens_per_minute",
        "token_per_minute",
        "token-per-minute",
        "token.per.minute",
        "tokenperminute",
        "requests_per_minute",
        "request_per_minute",
        "request-per-minute",
        "request.per.minute",
        "requestperminute",
        "tpm_limit",
        "rpm_limit",
        "model_tpm",
        "model-tpm",
        "model.tpm",
        "modeltpm",
        "model_rpm",
        "model-rpm",
        "model.rpm",
        "modelrpm",
    ];
    NEEDLES
        .iter()
        .any(|needle| needle_at_token_start(lower, needle))
}

/// Narrow billing wording for the 400/409/422 candidate-fault
/// arm (wave 89 batch B). The account-blocked needles cover
/// credits/balance/billing-disabled; this adds the machine
/// billing shapes a gateway states on a client-error status.
fn is_billing_wording(lower: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "billing_error",
        "billing error",
        "payment required",
        "payment_required",
        "add credits",
        "add a payment method",
        // Wave 108 batch A: credits/spending-limit
        // account states on a client envelope.
        "requires more credits",
        "monthly spending limit",
        "used all available credits",
        // Wave 111 batch A: hyphenated slug twins.
        "billing-error",
        "payment-required",
        "requires-more-credits",
        "monthly-spending-limit",
        "used-all-available-credits",
        // Wave 112 batch A: dotted slug twins.
        "billing.error",
        "payment.required",
        "requires.more.credits",
        "monthly.spending.limit",
        "used.all.available.credits",
        // Wave 113 batch A: squashed camelCase
        // typed tokens state the same billing fault.
        "billingerror",
        "paymentrequired",
        "requiresmorecredits",
        "monthlyspendinglimit",
        "usedallavailablecredits",
        // Wave 115 batch A: the underscore twins of
        // the add-credits / spending phrases above.
        "add_credits",
        "add-credits",
        "add.credits",
        "addcredits",
        "add_a_payment_method",
        "add-a-payment-method",
        "add.a.payment.method",
        "addapaymentmethod",
        "add payment method",
        "add_payment_method",
        "add-payment-method",
        "add.payment.method",
        "addpaymentmethod",
        "requires_more_credits",
        "monthly_spending_limit",
        "used_all_available_credits",
    ];
    NEEDLES
        .iter()
        .any(|needle| needle_at_token_start(lower, needle))
}

/// A non-JSON 404/410: the router's own generated detail
/// for an HTML error page (auth wall / dead gateway), wave
/// 89 batch B2 live follow-up. The phrase is not upstream
/// vocabulary — the driver's error extraction and core's
/// in-stream detail replace an HTML body/message with
/// exactly "upstream returned a non-JSON error response
/// (HTTP {status})" — so matching it (status included) is
/// matching a router-stated fact, the explicit-flag
/// equivalent without plumbing a flag through the
/// classifier trait and both detail paths. A JSON
/// model-not-found 404 keeps the provider's own wording
/// ("model_not_found: …") and never carries the phrase:
/// that candidate's model is gone, its siblings may serve.
/// The HTML 404/410 is the gateway itself answering, so
/// every sibling behind it shares the fault.
fn is_non_json_gateway_wording(status: u16, lower: &str) -> bool {
    // Shared core verdict (wave 148 batch A): the driver
    // and stream completion judge the same sentence for
    // the pooled sibling skip and provider health scope.
    is_non_json_gateway_detail(status, lower)
}

/// The cooldown scope a default/builtin verdict carries for
/// this status + wording (wave 89 batch B). Provider only
/// on clear account/provider evidence, a bare 402 (the
/// billing fault without wording; the driver gates it to
/// pool-less candidates), or a non-JSON 404/410 dead
/// gateway (batch B2; same pool-less gate and in-walk
/// sibling skip in the driver). JSON dead-catalog 404/410
/// and stated per-model limits are always model scope.
fn scope_for(status: u16, lower: &str) -> CooldownScope {
    if is_non_json_gateway_wording(status, lower) {
        return CooldownScope::Provider;
    }
    if is_model_scope_wording(lower) {
        return CooldownScope::Model;
    }
    // Wave 103 batch A: clear provider wording on a
    // 404/410 is the account verdict, not the
    // dead-catalog model verdict; a JSON
    // model-not-found states no such wording and
    // stays model scope below.
    if status == 402 || is_provider_scope_wording(lower) {
        CooldownScope::Provider
    } else {
        CooldownScope::Model
    }
}

impl ErrorClassifier for ConfigClassifier {
    fn classify(&self, status: u16, body_text: &str, prev_level: u32) -> Outcome {
        let lower = body_text.to_ascii_lowercase();
        // Wave 142 batch A: a hyphen/dotted typed code
        // (`(code: workspace-locked)`) states the
        // underscored verdict the in-stream reader
        // books; judged whole it matched no account/
        // quota needle here and stopped terminal or
        // cooled one model. Operator text rules still
        // match the original spelling beside it.
        let judged = with_normalized_code_segments(&lower);

        // Candidate-scoped-only verdict (wave 110 batch
        // A): a dead model or context overflow stated
        // alone books its candidate verdict on every
        // envelope — judged at a default 401/403 status
        // rule it failed over cooling nothing and
        // re-burned an attempt every request, at 402 it
        // cooled the provider as billing, at 429/503 it
        // cooled the model for a request it serves
        // smaller. An explicit operator rule (one not
        // byte-identical to a default, as `verdict`
        // judges scope) still wins; the default table
        // does not override the stated verdict.
        // A 404/410 envelope already books the
        // dead-candidate verdict, overflow wording
        // included (settled wave 43 semantics).
        let dead_model = !matches!(status, 404 | 410) && is_dead_model_only_wording(&judged);
        let overflow = !dead_model
            && !matches!(status, 404 | 410)
            && is_context_overflow_only_wording(&judged);
        if dead_model || overflow {
            let text_plausible = matches!(status, 401 | 402 | 403 | 408 | 429) || status >= 500;
            let operator_rule_matches = self.rules.iter().any(|rule| {
                !self.defaults.iter().any(|d| d == rule)
                    && match &rule.match_ {
                        ErrorRuleMatch::Text(needle) => {
                            text_plausible
                                && !lower.is_empty()
                                && (lower.contains(&needle.to_ascii_lowercase())
                                    || judged.contains(&needle.to_ascii_lowercase()))
                        }
                        ErrorRuleMatch::Status(s) => *s == status,
                    }
            });
            if !operator_rule_matches {
                if dead_model {
                    return Outcome::Fallback(
                        Fallback::new(status).with_cooldown(self.dead_candidate_cooldown()),
                    );
                }
                return Outcome::ContextOverflow { status };
            }
        }

        // Text rules are gated to statuses where overload/quota
        // wording is plausible provider/account evidence. Without
        // the gate a 400 "context capacity exceeded" matched the
        // default "capacity" rule and fell over with exponential
        // backoff instead of returning the client's bad request.
        // 529 (Anthropic overloaded) is 5xx; quota wording also
        // arrives on 402/403, rate-limit wording on 429/503.
        let text_plausible = matches!(status, 401 | 402 | 403 | 408 | 429) || status >= 500;
        if text_plausible {
            for rule in &self.rules {
                if let ErrorRuleMatch::Text(needle) = &rule.match_ {
                    let needle_lower = needle.to_ascii_lowercase();
                    // Wave 154 batch A: a default account
                    // needle matching only inside a
                    // key-governed phrase (`key for your
                    // account is disabled`) states the
                    // key, not the account, so it does not
                    // book the provider verdict; an
                    // operator rule still matches as
                    // stated.
                    let matched = !lower.is_empty()
                        && (lower.contains(&needle_lower) || judged.contains(&needle_lower));
                    let governed_only = matched
                        && ACCOUNT_BLOCKED_NEEDLES.contains(&needle_lower.as_str())
                        && self.defaults.iter().any(|d| d == rule)
                        && !needle_contains_not_key_governed(&lower, &needle_lower)
                        && !needle_contains_not_key_governed(&judged, &needle_lower);
                    if matched && !governed_only {
                        return self.verdict(rule, status, prev_level, &judged);
                    }
                }
            }
        }
        // Wave 151 batch A: a copula/status account
        // state (`account is currently suspended` on a
        // 401/403/429/5xx envelope) matches no default
        // text needle, so the default status rule
        // booked generic auth/pacing and siblings
        // re-burned the stated-dead account, where its
        // bare needle twin books the account verdict
        // through the text table. Any text rule that
        // does match (operator or default quota) keeps
        // its verdict above; only the unmatched
        // account state pre-empts the status table.
        if text_plausible && is_account_state_wording(&judged) {
            return self.account_blocked_verdict(status, &judged);
        }
        // Wave 152 batch A: the same for account-billing
        // and quota wording no text rule matched
        // (`credits are gone` on a 429 envelope booked
        // generic pacing at model scope, where its
        // `credits exhausted` twin books the provider
        // account verdict through the text table).
        // Allowance wording takes the quota verdict
        // below, as its exhausted twin does, never the
        // account-blocked scale.
        if text_plausible && is_account_billing_wording(&judged) {
            return self.account_blocked_verdict(status, &judged);
        }
        if text_plausible && status != 402 && is_quota_wording(&judged) {
            return self.quota_verdict(status, &judged, prev_level);
        }
        for rule in &self.rules {
            if let ErrorRuleMatch::Status(s) = &rule.match_ {
                if *s == status {
                    return self.verdict(rule, status, prev_level, &judged);
                }
            }
        }
        self.builtin(status, &judged, prev_level)
    }

    fn classify_with_retry_after(
        &self,
        status: u16,
        body_text: &str,
        prev_level: u32,
        retry_after: Option<Duration>,
    ) -> Outcome {
        // The stated wait floors the rule cooldown, capped at
        // the configured `limits.cooldown.max_ms` ceiling —
        // the same cap every rule verdict already carries.
        // Wave 88 quota-failover: a wait stated only in the
        // message text ("retry in 19618 seconds", no header
        // or field) counts exactly like a stated
        // Retry-After; the longer stated wait wins. The
        // floor applies to fallback verdicts only, so a
        // client error quoting a wait stays a client error.
        let stated = retry_after.max(parse_stated_wait(body_text));
        floor_fallback_cooldown(
            self.classify(status, body_text, prev_level),
            stated,
            Some(Duration::from_millis(self.max_ms)),
        )
    }

    fn retry_for(&self, status: u16) -> Option<RetryHint> {
        let entry = self.retry.by_status.get(&status.to_string())?;
        if entry.attempts == 0 {
            return None;
        }
        Some(RetryHint {
            attempts: entry.attempts,
            delay: Duration::from_millis(entry.delay_ms),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{BackoffConfig, CooldownConfig};

    fn limits() -> LimitsConfig {
        LimitsConfig {
            cooldown: CooldownConfig {
                transient_ms: 30_000,
                max_ms: 30 * 60_000,
            },
            backoff: BackoffConfig {
                base_ms: 2_000,
                max_ms: 300_000,
                max_levels: 15,
            },
            rate_limits: Default::default(),
            daily_budget_micros: None,
            per_api_key: None,
        }
    }

    fn classifier(rules: Vec<ErrorRule>) -> ConfigClassifier {
        ConfigClassifier::new(&limits(), &StrategyConfig::default(), rules)
    }

    fn rules() -> Vec<ErrorRule> {
        vec![
            ErrorRule {
                match_: ErrorRuleMatch::Text("rate limit".into()),
                fallback: true,
                backoff: true,
                cooldown_ms: None,
                failover_without_cooldown: false,
            },
            ErrorRule {
                match_: ErrorRuleMatch::Status(401),
                fallback: true,
                backoff: false,
                cooldown_ms: Some(120_000),
                failover_without_cooldown: false,
            },
            ErrorRule {
                match_: ErrorRuleMatch::Status(503),
                fallback: true,
                backoff: false,
                cooldown_ms: Some(5_000),
                failover_without_cooldown: false,
            },
        ]
    }

    fn fb(o: &Outcome) -> &Fallback {
        match o {
            Outcome::Fallback(f) => f,
            other => panic!("expected a Fallback outcome, got {other:?}"),
        }
    }

    #[test]
    fn text_rule_wins_over_status_and_backs_off() {
        let c = classifier(rules());
        let o = c.classify(429, "Rate limit exceeded", 2);
        assert_eq!(o.status(), 429);
        let f = fb(&o);
        assert_eq!(f.backoff_level, Some(3));
        assert_eq!(f.cooldown, Some(Duration::from_millis(8_000)));
    }

    #[test]
    fn status_rule_applies_when_no_text_rule_matches() {
        let c = classifier(rules());
        let o = c.classify(503, "upstream went away", 0);
        let f = fb(&o);
        assert_eq!(f.cooldown, Some(Duration::from_millis(5_000)));
        assert_eq!(
            f.backoff_level, None,
            "fixed-cooldown fallback leaves the backoff level untouched"
        );
    }

    #[test]
    fn stated_wait_floors_rule_cooldown_capped_at_max() {
        // Wave 77 batch C: a stated Retry-After floors the
        // health cooldown for every fallback status, not only
        // via the 429 key pool; a short stated wait never
        // under-cools below the rule, a long one is capped at
        // limits.cooldown.max_ms (30min in `limits()`), and a
        // non-fallback verdict stands unchanged.
        let c = classifier(rules());
        let floored = |status: u16, body: &str, wait: u64| {
            fb(&c.classify_with_retry_after(status, body, 0, Some(Duration::from_secs(wait))))
                .cooldown
        };
        assert_eq!(
            floored(503, "upstream went away", 120),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            floored(503, "upstream went away", 1),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            floored(503, "upstream went away", 86_400),
            Some(Duration::from_millis(30 * 60_000)),
            "capped at max_ms"
        );
        assert_eq!(
            c.classify_with_retry_after(
                400,
                "invalid parameter",
                0,
                Some(Duration::from_secs(120))
            ),
            Outcome::ClientError { status: 400 },
            "operator/client verdict is not floored into a cooldown"
        );
    }

    #[test]
    fn unmatched_4xx_is_a_client_error() {
        let c = classifier(rules());
        let o = c.classify(400, "invalid parameter", 0);
        assert_eq!(o, Outcome::ClientError { status: 400 });
    }

    #[test]
    fn bare_upstream_408_falls_back_but_explicit_rule_wins() {
        // Wave 79 batch B: bare 408 was a client error
        // stopping the chain, contradicting the text-rule
        // gate that treats 408 as provider fault.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for body in ["", "Request Timeout", "upstream timed out waiting"] {
            let o = c.classify(408, body, 0);
            assert_eq!(o.status(), 408, "{body}");
            assert!(fb(&o).cooldown.is_some(), "408 cools: {body}");
        }
        // Defaults replaced: the builtin agrees.
        let c = classifier(vec![]);
        assert!(fb(&c.classify(408, "", 0)).cooldown.is_some());
        // An explicit operator 408 rule still wins.
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Status(408),
            fallback: false,
            backoff: false,
            cooldown_ms: None,
            failover_without_cooldown: false,
        }]);
        assert_eq!(c.classify(408, "", 0), Outcome::ClientError { status: 408 });
        // Neighbouring client 4xx still stop the chain.
        let c = classifier(vec![]);
        assert_eq!(
            c.classify(400, "bad params", 0),
            Outcome::ClientError { status: 400 }
        );
        assert_eq!(
            c.classify(422, "bad params", 0),
            Outcome::ClientError { status: 422 }
        );
    }

    #[test]
    fn unmatched_5xx_falls_back_on_transient_cooldown() {
        let c = classifier(rules());
        let o = c.classify(502, "", 0);
        assert_eq!(fb(&o).cooldown, Some(Duration::from_millis(30_000)));
    }

    #[test]
    fn backoff_level_saturates_and_cooldown_caps() {
        let c = classifier(rules());
        let o = c.classify(429, "rate limit: slow down", 14);
        let f = fb(&o);
        assert_eq!(f.backoff_level, Some(15));
        assert_eq!(f.cooldown, Some(Duration::from_millis(300_000)));
    }

    #[test]
    fn status_401_rule_cools_down_for_two_minutes() {
        let c = classifier(rules());
        let o = c.classify(401, "bad key", 0);
        assert_eq!(fb(&o).cooldown, Some(Duration::from_millis(120_000)));
    }

    #[test]
    fn explicit_non_fallback_rule_wins() {
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Status(404),
            fallback: false,
            backoff: false,
            cooldown_ms: None,
            failover_without_cooldown: false,
        }]);
        assert_eq!(
            c.classify(404, "model not found", 0),
            Outcome::ClientError { status: 404 }
        );
    }

    #[test]
    fn default_401_403_fail_over_without_cooldown() {
        // The real default rule table: 401/403 are key faults —
        // fail over, never cool, never stop the chain. A genuine
        // request error (400) still stops it.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for status in [401, 403] {
            assert_eq!(
                c.classify(status, "invalid api key", 0),
                Outcome::FailoverNoCooldown { status },
                "default {status}"
            );
        }
        assert_eq!(
            c.classify(400, "bad params", 0),
            Outcome::ClientError { status: 400 }
        );
        // Defaults replaced and no 401 rule: builtin agrees.
        let c = classifier(vec![]);
        assert_eq!(
            c.classify(401, "invalid api key", 0),
            Outcome::FailoverNoCooldown { status: 401 }
        );
    }

    #[test]
    fn text_rules_do_not_turn_client_errors_into_fallbacks() {
        // Wave-26 audit: text rules were status-blind, so a 400
        // whose body mentioned "capacity" (context window) or
        // "overloaded" matched the default overload rules and
        // fell over with exponential backoff instead of handing
        // the client its own bad request back.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for body in [
            "context capacity exceeded: too many tokens",
            "request overloaded with parameters",
            "rate limit field must be a positive integer",
        ] {
            assert_eq!(
                c.classify(400, body, 3),
                Outcome::ClientError { status: 400 },
                "400 mentioning overload wording is still a client error: {body}"
            );
        }
        assert_eq!(
            c.classify(422, "capacity must be at least 1", 0),
            Outcome::ClientError { status: 422 }
        );
        // Genuine overload wording on plausible statuses still
        // falls back with backoff: 529 overloaded, 503 capacity,
        // 402 quota, 429 rate limit.
        for (status, body) in [
            (529, "overloaded_error"),
            (503, "service at capacity"),
            (402, "quota exceeded"),
            (429, "rate limit exceeded"),
        ] {
            let o = c.classify(status, body, 2);
            assert_eq!(o.status(), status, "{status} {body}");
            assert_eq!(
                fb(&o).backoff_level,
                Some(3),
                "{status} {body} backs off from the previous level"
            );
        }
    }

    #[test]
    fn upstream_404_fails_over_but_client_400_stops_chain() {
        // Wave-31 rehearsal: a free/auto chain died when a
        // catalog candidate returned a non-JSON 404, classified
        // invalid_request_error. The candidate is router-chosen,
        // so 404 (non-JSON page or JSON model-not-found) is a
        // candidate fault: fall over + cool. A genuine client
        // 400 still stops the chain.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for body in [
            "upstream returned a non-JSON error response (HTTP 404)",
            "model_not_found: the model does not exist",
            "Not Found",
        ] {
            let o = c.classify(404, body, 0);
            assert_eq!(o.status(), 404, "{body}");
            assert!(fb(&o).cooldown.is_some(), "404 cools the candidate: {body}");
        }
        assert_eq!(
            c.classify(400, "invalid parameter", 0),
            Outcome::ClientError { status: 400 }
        );
        // Defaults replaced: the builtin agrees on 404.
        let c = classifier(vec![]);
        assert_eq!(fb(&c.classify(404, "gone", 0)).status, 404);
    }

    #[test]
    fn upstream_400_invalid_model_fails_over_generic_400_stops() {
        // Wave-32 watch: daily-free returned HTTP 400 "Invalid
        // model or alias: openai/gpt-6-luna:classic" for a stale
        // catalog candidate and the chain terminated. That is a
        // candidate fault like the wave-31 404: fall over and
        // cool (model-gone must not be hammered). Generic client
        // 400s stay terminal.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for body in [
            "Invalid model or alias: openai/gpt-6-luna:classic",
            "invalid model: foo/bar",
            "Unknown model 'foo/bar'",
            "The model does not exist",
            "no such model: foo",
            "request failed (code: model_not_found)",
            "request failed (code: invalid_model)",
            "unknown alias: daily-free",
            // Wave 33 audit L1: quoted/named model + gone wording.
            "The model `foo/bar` does not exist",
            "model foo/bar not found",
            "unsupported model: foo/bar",
            "model is not supported",
            "model foo/bar is not supported",
            "deployment not found: foo",
        ] {
            let o = c.classify(400, body, 0);
            assert_eq!(o.status(), 400, "{body}");
            assert!(
                fb(&o).cooldown.is_some(),
                "invalid-model 400 cools like 404: {body}"
            );
        }
        for body in [
            "invalid parameter: temperature",
            "invalid model parameter: max_tokens must be positive",
            // Wave 33 audit M1: code/wording that merely contains
            // an invalid-model phrase as a prefix is a client
            // parameter error, not a gone model.
            "request failed (code: invalid_model_parameter)",
            "request failed (code: unknown_model_parameter)",
            "unknown model parameter: temperature",
            "unsupported model parameter: temperature",
            "model parameter is not supported",
            "model field is required",
            "bad params",
            "invalid request: messages must not be empty",
        ] {
            assert_eq!(
                c.classify(400, body, 0),
                Outcome::ClientError { status: 400 },
                "generic 400 stays terminal: {body}"
            );
        }
        // Defaults replaced: the builtin agrees.
        let c = classifier(vec![]);
        assert_eq!(
            fb(&c.classify(400, "Invalid model or alias: x/y", 0)).status,
            400
        );
        // An explicit operator 400 rule still wins.
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Status(400),
            fallback: false,
            backoff: false,
            cooldown_ms: None,
            failover_without_cooldown: false,
        }]);
        assert_eq!(
            c.classify(400, "Invalid model or alias: x/y", 0),
            Outcome::ClientError { status: 400 }
        );
        // Wave 89 batch B widened the candidate-fault
        // statuses to 400/409/422 (gateways state a gone
        // model as any of them); 404 already falls over by
        // status alone.
        let c = classifier(vec![]);
        assert_eq!(fb(&c.classify(422, "unknown model", 0)).status, 422);
    }

    #[test]
    fn context_overflow_400_fails_over_to_larger_window_generic_400_stops() {
        // Wave 43 batch A: overflow wording is scoped to the
        // candidate's window — the driver fails over preferring
        // a larger stated window, without cooling. Generic
        // client 400s (including near-miss wording) stay
        // terminal, and an explicit operator rule still wins.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for body in [
            "This model's maximum context length is 8192 tokens. However, your messages resulted in 9000 tokens. Please reduce the length of the messages.",
            "request failed (code: context_length_exceeded)",
            "Your input exceeds the context window of this model. Please adjust your input and try again.",
            "prompt is too long: 213462 tokens > 200000 maximum",
            "The input token count (1234567) exceeds the maximum number of tokens allowed (1048576).",
            "This endpoint's maximum context length is 32768 tokens. However, you requested about 40000 tokens",
            "the request exceeds the available context size, try increasing it",
            "context length exceeded",
        ] {
            assert_eq!(
                c.classify(400, body, 0),
                Outcome::ContextOverflow { status: 400 },
                "overflow wording fails over: {body}"
            );
        }
        // 413 phrasing of the same verdict, from gateways that
        // call it payload-too-large.
        assert_eq!(
            c.classify(413, "prompt is too long: 9000 tokens > 8192 maximum", 0),
            Outcome::ContextOverflow { status: 413 }
        );
        for (status, body) in [
            (400, "invalid parameter: temperature"),
            (400, "context_length must be a positive integer"),
            (400, "context capacity exceeded: too many tokens"),
            (400, "max_tokens is too large: 100000. This model supports at most 4096 completion tokens"),
            (400, "request failed (code: context_length_exceeded_parameter)"),
            // 404 is a dead-candidate fallback by status,
            // never an overflow verdict. (422 overflow
            // wording widened in wave 89 batch B.)
            (404, "prompt is too long"),
        ] {
            let o = c.classify(status, body, 0);
            assert_ne!(
                o,
                Outcome::ContextOverflow { status },
                "{status} near-miss is not overflow: {body}"
            );
            if status != 404 {
                assert_eq!(
                    o,
                    Outcome::ClientError { status },
                    "{status} near-miss stays terminal: {body}"
                );
            }
        }
        // Defaults replaced: the builtin agrees.
        let c = classifier(vec![]);
        assert_eq!(
            c.classify(400, "prompt is too long: 9 > 8", 0),
            Outcome::ContextOverflow { status: 400 }
        );
        // An explicit operator 400 rule still wins.
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Status(400),
            fallback: false,
            backoff: false,
            cooldown_ms: None,
            failover_without_cooldown: false,
        }]);
        assert_eq!(
            c.classify(400, "prompt is too long: 9 > 8", 0),
            Outcome::ClientError { status: 400 }
        );
    }

    #[test]
    fn candidate_scoped_statuses_fail_over_wave92() {
        // Wave 92 batch C: 405/415/421/424/426/451 (and a
        // bare 413) fell into the generic client-4xx arm
        // and stopped the chain, although each names the
        // router-chosen candidate's endpoint, protocol,
        // dependency, size limit, or legal posture — the
        // next member may serve. All fail over without
        // cooling; an explicit operator status rule still
        // wins, and generic 400/409/422 still stop.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for (status, body) in [
            (405, "Method Not Allowed"),
            (415, "Unsupported Media Type"),
            (421, "Misdirected Request"),
            (424, "Failed Dependency"),
            (426, "Upgrade Required"),
            (451, "Unavailable For Legal Reasons"),
            (413, "Payload Too Large"),
            // Rate-limit size wording on 413 is not
            // overflow, but it is still this candidate's
            // per-minute window: fail over, do not cool.
            (
                413,
                "Request too large for model x on tokens per minute (TPM): Limit 30000, Requested 40000",
            ),
            (405, ""),
            (451, ""),
        ] {
            assert_eq!(
                c.classify(status, body, 0),
                Outcome::FailoverNoCooldown { status },
                "{status} is candidate-scoped: {body}"
            );
        }
        // Overflow-worded 413 keeps the larger-window
        // verdict, not the bare-413 failover.
        assert_eq!(
            c.classify(413, "prompt is too long: 9000 tokens > 8192 maximum", 0),
            Outcome::ContextOverflow { status: 413 }
        );
        // Defaults replaced: the builtin agrees.
        let c = classifier(vec![]);
        for status in [405, 413, 415, 421, 424, 426, 451] {
            assert_eq!(
                c.classify(status, "", 0),
                Outcome::FailoverNoCooldown { status },
                "builtin {status}"
            );
        }
        // An explicit operator rule still wins, both as a
        // terminal verdict and as a cooled fallback.
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Status(451),
            fallback: false,
            backoff: false,
            cooldown_ms: None,
            failover_without_cooldown: false,
        }]);
        assert_eq!(
            c.classify(451, "Unavailable For Legal Reasons", 0),
            Outcome::ClientError { status: 451 },
            "operator 451 rule wins over the builtin"
        );
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Status(405),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(60_000),
            failover_without_cooldown: false,
        }]);
        assert_eq!(
            fb(&c.classify(405, "Method Not Allowed", 0)).cooldown,
            Some(Duration::from_millis(60_000)),
            "operator 405 rule cools as stated"
        );
        // Generic client errors are unchanged.
        let c = classifier(vec![]);
        for status in [400, 409, 422] {
            assert_eq!(
                c.classify(status, "invalid parameter: temperature", 0),
                Outcome::ClientError { status },
                "generic {status} still stops the chain"
            );
        }
    }

    #[test]
    fn fixed_cooldown_fallbacks_leave_backoff_level_untouched() {
        // Wave-26 audit: a fixed-cooldown fallback (503 status
        // rule, builtin transient) carried `with_backoff(0)`,
        // resetting an earned exponential-backoff level even
        // though only a success should reset it. `None` is the
        // "do not touch the stored level" verdict.
        let c = classifier(rules());
        assert_eq!(
            fb(&c.classify(503, "upstream went away", 7)).backoff_level,
            None,
            "status-rule fallback must not reset the backoff level"
        );
        assert_eq!(
            fb(&c.classify(401, "bad key", 7)).backoff_level,
            None,
            "fixed auth cooldown must not reset the backoff level"
        );
        let c = classifier(vec![]);
        assert_eq!(
            fb(&c.classify(502, "", 7)).backoff_level,
            None,
            "builtin transient fallback must not reset the level"
        );
    }

    #[test]
    fn quota_text_wait_floors_cooldown_capped_at_max() {
        // Wave 88 quota-failover (live daily-free): a 429
        // whose message stated "retry in ~19618 seconds"
        // with no Retry-After header/field cooled only the
        // short backoff window, reopened, and burned the
        // attempt cap again every request. The stated wait
        // in the message text floors the cooldown, capped
        // at limits.cooldown.max_ms (30min by default).
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        let cooldown = |status: u16, body: &str| {
            fb(&c.classify_with_retry_after(status, body, 0, None)).cooldown
        };
        assert_eq!(
            cooldown(
                429,
                "daily free allowance exhausted, retry in 19618 seconds (code: quota_exceeded)"
            ),
            Some(Duration::from_secs(30 * 60)),
            "stated daily wait floors, capped at max_ms"
        );
        assert_eq!(
            cooldown(429, "rate limit exceeded, try again in 5 minutes"),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            cooldown(429, "quota exceeded; retry after 2 hours"),
            Some(Duration::from_secs(30 * 60)),
            "hours parse and cap"
        );
        // A short stated wait never under-cools the rule.
        let short = cooldown(429, "rate limit exceeded, retry in 1 seconds").unwrap();
        assert!(short >= Duration::from_secs(2), "{short:?}");
        // No stated wait: quota wording still backs off.
        assert!(fb(&c.classify(429, "insufficient_quota", 0))
            .backoff_level
            .is_some());
        // A client error quoting a wait stays a client error.
        assert_eq!(
            c.classify_with_retry_after(400, "retry in 5 minutes is not a parameter", 0, None),
            Outcome::ClientError { status: 400 }
        );
    }

    #[test]
    fn specific_quota_account_wording_beats_generic_pacing_wave100() {
        // Wave 100 batch A: generic pacing needles were
        // declared before quota/account needles, so a
        // message stating both took the short backoff and
        // reopened inside the quota/account window.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for (status, body, secs) in [
            (429, "rate limit exceeded: insufficient_quota", 600),
            (429, "overloaded: quota_exceeded", 600),
            (403, "capacity exceeded: account suspended", 1_800),
        ] {
            assert_eq!(
                fb(&c.classify(status, body, 0)).cooldown,
                Some(Duration::from_secs(secs)),
                "{status} {body}"
            );
        }
        // Content plus an explicit pacing verdict is not
        // content-only: the pacing fault cools/rotates.
        assert!(
            fb(&c.classify(429, "content policy violation; rate limit exceeded", 0))
                .cooldown
                .is_some()
        );
    }

    #[test]
    fn account_blocked_403_cools_content_filter_and_dead_key_do_not() {
        // Wave 88 quota-failover (live daily-free): OpenRouter
        // `*:free` candidates answered 403 inference_blocked
        // (account-level) and classified failover_no_cooldown,
        // so every request re-burned attempts on them. Narrow
        // account/billing wording cools the candidate long;
        // a content-filter 403 and a generic dead-key 401/403
        // keep failover-without-cooldown (transport key
        // rotation still runs first for pooled keys; this
        // verdict is what surfaces when rotation is done or
        // there is no pool).
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for body in [
            "inference_blocked: inference is blocked for this account",
            // Batch B2 live follow-up: the actual upstream
            // wording probed live carries no machine code and
            // neither batch-B needle ("inference blocked" /
            // "account is blocked") appears in it, so the
            // `*:free` candidates kept classifying
            // failover_no_cooldown and burning the attempt
            // cap. Each narrow needle alone must also cool.
            "Inference is blocked on this account. Please contact support@openrouter.ai.",
            "inference is blocked",
            "access blocked on this account",
            "account suspended",
            "your account is blocked",
            "insufficient credits: add credits to continue",
            "credits exhausted",
            "insufficient balance",
        ] {
            let o = c.classify(403, body, 0);
            assert_eq!(
                fb(&o).cooldown,
                Some(Duration::from_secs(30 * 60)),
                "account-blocked cools long, capped at max_ms: {body}"
            );
        }
        for (status, body) in [
            (403, "content_filter: flagged by the content policy"),
            (403, "invalid api key"),
            (401, "invalid api key"),
            (401, "unauthorized"),
        ] {
            assert_eq!(
                c.classify(status, body, 0),
                Outcome::FailoverNoCooldown { status },
                "generic key/content fault unchanged: {status} {body}"
            );
        }
        // Bare 402 is the same billing fault without the
        // wording: long cooldown, not the transient window.
        assert_eq!(
            fb(&c.classify(402, "payment required", 0)).cooldown,
            Some(Duration::from_secs(30 * 60))
        );
        // Defaults replaced: the builtin agrees on the
        // account-blocked wording, including the exact live
        // sentence (batch B2).
        let c = classifier(vec![]);
        for body in [
            "inference_blocked",
            "Inference is blocked on this account. Please contact support@openrouter.ai.",
        ] {
            assert_eq!(
                fb(&c.classify(403, body, 0)).cooldown,
                Some(Duration::from_secs(30 * 60)),
                "builtin cools account-blocked: {body}"
            );
        }
        assert_eq!(
            c.classify(403, "invalid api key", 0),
            Outcome::FailoverNoCooldown { status: 403 }
        );
        assert_eq!(
            c.classify(403, "content_filter: flagged by the content policy", 0),
            Outcome::FailoverNoCooldown { status: 403 },
            "builtin leaves content-filter 403 unchanged"
        );
        // The long cooldown is capped at the operator's
        // limits.cooldown.max_ms, on both paths.
        let mut small = limits();
        small.cooldown.max_ms = 60_000;
        let cfg = crate::schema::RouterConfig::default();
        for c in [
            ConfigClassifier::new(&small, &cfg.strategy, cfg.error_rules.clone()),
            ConfigClassifier::new(&small, &StrategyConfig::default(), vec![]),
        ] {
            assert_eq!(
                fb(&c.classify(
                    403,
                    "Inference is blocked on this account. Please contact support@openrouter.ai.",
                    0
                ))
                .cooldown,
                Some(Duration::from_secs(60)),
                "account-blocked cooldown capped at max_ms"
            );
        }
    }

    #[test]
    fn quota_wording_without_stated_wait_cools_at_least_ten_minutes() {
        // Batch B2 live follow-up: the llm7 twin of the
        // radar quota row cooled only 60s against radar's
        // capped 1800s: its wording stated no wait, so the
        // verdict was the short backoff step alone and the
        // candidate reopened inside the exhausted
        // free-allowance window. Quota/free-allowance
        // wording is not a 60s fault: the verdict floors at
        // 10 minutes (capped at limits.cooldown.max_ms)
        // even with no stated wait, while a plain rate
        // limit keeps the short backoff step.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for body in [
            "request failed (code: quota_exceeded)",
            "daily free allowance exhausted",
            "quota exceeded",
            "insufficient_quota",
            "allowance exhausted",
            // Wave 89 batch B2 live follow-up: llm7's
            // wording without its stated wait still floors
            // (it matched no quota needle before, so the
            // verdict was the bare 429 backoff step).
            "Your free token allowance has been reached.",
            "token allowance reached",
            "allowance reached",
        ] {
            let o = c.classify(429, body, 0);
            assert_eq!(
                fb(&o).cooldown,
                Some(Duration::from_secs(600)),
                "quota wording floors at 10 minutes: {body}"
            );
            assert_eq!(
                fb(&o).backoff_level,
                Some(1),
                "quota verdict still backs off: {body}"
            );
        }
        // A short stated wait never under-cools the floor;
        // a longer stated wait still wins, capped.
        assert_eq!(
            fb(&c.classify_with_retry_after(429, "quota_exceeded, retry in 60 seconds", 0, None))
                .cooldown,
            Some(Duration::from_secs(600)),
            "stated 60s does not under-cool the quota floor"
        );
        assert_eq!(
            fb(&c.classify_with_retry_after(
                429,
                "daily free allowance exhausted, retry in 19618 seconds (code: quota_exceeded)",
                0,
                None
            ))
            .cooldown,
            Some(Duration::from_secs(30 * 60)),
            "longer stated wait still floors, capped at max_ms"
        );
        // Wave 89 batch B2: llm7's exact live sentence,
        // stated wait and all, floors capped the same way.
        assert_eq!(
            fb(&c.classify_with_retry_after(
                429,
                "Your free token allowance has been reached. Please retry in 32768 seconds.",
                0,
                None
            ))
            .cooldown,
            Some(Duration::from_secs(30 * 60)),
            "llm7 exact wording: stated wait floors, capped at max_ms"
        );
        // Plain rate-limit wording is unchanged.
        assert_eq!(
            fb(&c.classify(429, "rate limit exceeded", 0)).cooldown,
            Some(Duration::from_secs(2)),
            "rate limit keeps the short backoff step"
        );
        // Defaults replaced: the builtin agrees on quota
        // wording (402/403 billing shape and the canonical
        // 429), still floored and capped.
        let c = classifier(vec![]);
        for (status, body) in [
            (429, "request failed (code: quota_exceeded)"),
            (403, "daily free allowance exhausted"),
            (402, "insufficient_quota"),
        ] {
            assert_eq!(
                fb(&c.classify(status, body, 0)).cooldown,
                Some(Duration::from_secs(600)),
                "builtin quota floor: {status} {body}"
            );
        }
        // The floor is capped at the operator's max_ms on
        // both paths.
        let mut small = limits();
        small.cooldown.max_ms = 120_000;
        for c in [
            ConfigClassifier::new(&small, &cfg.strategy, cfg.error_rules.clone()),
            ConfigClassifier::new(&small, &StrategyConfig::default(), vec![]),
        ] {
            assert_eq!(
                fb(&c.classify(429, "quota_exceeded", 0)).cooldown,
                Some(Duration::from_secs(120)),
                "quota floor capped at max_ms"
            );
        }
        // An operator rule for the same needle still wins:
        // replacing the quota text rule with a short fixed
        // cooldown is the operator's stated verdict.
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Text("quota_exceeded".into()),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(5_000),
            failover_without_cooldown: false,
        }]);
        assert_eq!(
            fb(&c.classify(429, "quota_exceeded", 0)).cooldown,
            Some(Duration::from_secs(5)),
            "operator quota rule wins over the default floor"
        );
    }

    #[test]
    fn dead_candidate_404_and_invalid_model_cool_long_operator_rule_wins() {
        // Wave 88 quota-failover: dead catalog entries
        // (404 / invalid-model 400) cooled only the 30s
        // transient window, so the hourly flap re-burned
        // attempt-cap slots on them. They are candidate
        // faults with no near-term self-heal: cool at
        // least 10 minutes (capped at max_ms). An explicit
        // operator rule still wins.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for (status, body) in [
            (404, "model_not_found: gone"),
            (404, "Not Found"),
            // 410 Gone is the same dead-catalog fault.
            (410, "gone"),
            (400, "Invalid model or alias: foo/bar"),
        ] {
            let cooldown = fb(&c.classify(status, body, 0)).cooldown.unwrap();
            assert!(
                cooldown >= Duration::from_secs(600),
                "{status} {body} cools long, got {cooldown:?}"
            );
        }
        // Operator explicit 404 rule wins over the builtin.
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Status(404),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(5_000),
            failover_without_cooldown: false,
        }]);
        assert_eq!(
            fb(&c.classify(404, "gone", 0)).cooldown,
            Some(Duration::from_secs(5))
        );
        // Batch B2: the operator rule also wins over the
        // non-JSON provider-scope verdict (custom rules are
        // always model scope).
        let o = c.classify(
            404,
            "upstream returned a non-JSON error response (HTTP 404)",
            0,
        );
        assert_eq!(fb(&o).cooldown, Some(Duration::from_secs(5)));
        assert_eq!(fb(&o).scope, CooldownScope::Model);
        // A transient 503 keeps its short rule cooldown.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        assert_eq!(
            fb(&c.classify(503, "upstream went away", 0)).cooldown,
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn provider_scope_only_on_clear_account_quota_wording() {
        // Wave 89 batch B: provider scope cools every sibling
        // on the provider, so only clear account/provider
        // quota evidence earns it. Bare quota, generic rate
        // limit/capacity/overload, per-model limits, dead
        // catalog, and content faults stay model scope, and
        // an operator custom rule is always model scope.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        let scope = |status: u16, body: &str| fb(&c.classify(status, body, 0)).scope;
        for (status, body) in [
            (429, "daily free allowance exhausted"),
            (429, "free allowance exhausted for this account"),
            (429, "allowance exhausted"),
            // Wave 89 batch B2 live follow-up: llm7's exact
            // sentence and every token/reached variant are
            // account allowance evidence, provider scope.
            (
                429,
                "Your free token allowance has been reached. Please retry in 32768 seconds.",
            ),
            (429, "free token allowance exhausted"),
            (429, "token allowance reached"),
            (429, "token allowance exhausted"),
            (429, "allowance has been reached"),
            (429, "allowance reached"),
            (429, "free allowance reached"),
            (400, "Your free token allowance has been reached."),
            // Batch B2: a non-JSON 404/410 is the dead
            // gateway itself (router-generated detail for
            // an HTML page), provider scope.
            (
                404,
                "upstream returned a non-JSON error response (HTTP 404)",
            ),
            (
                410,
                "upstream returned a non-JSON error response (HTTP 410)",
            ),
            (429, "account quota exceeded"),
            (429, "organization quota exceeded"),
            (429, "project quota exceeded"),
            (429, "insufficient_quota"),
            (403, "Inference is blocked on this account"),
            (403, "account suspended"),
            (403, "insufficient credits"),
            (402, "credits exhausted"),
            (402, "insufficient balance"),
            (402, "billing disabled"),
            (402, "payment required"),
            (400, "daily free allowance exhausted"),
        ] {
            assert_eq!(
                scope(status, body),
                CooldownScope::Provider,
                "{status} {body}"
            );
        }
        for (status, body) in [
            (429, "request failed (code: quota_exceeded)"),
            (429, "quota exceeded"),
            (429, "rate limit exceeded"),
            (429, "too many requests"),
            (503, "overloaded"),
            (503, "capacity exceeded"),
            (429, "per-model quota exceeded"),
            (429, "model quota exceeded: tokens per minute limit"),
            (429, "free allowance for this model exhausted"),
            // Batch B2 guard: per-model allowance wording
            // still wins over the new token/reached provider
            // needles in the same message.
            (429, "free token allowance for this model has been reached"),
            (429, "token allowance for this model reached"),
            (429, "allowance reached for this model"),
            (429, "free allowance exhausted for this model"),
            // Batch B2: JSON model-not-found and a plain
            // 404/410 stay model scope; only the exact
            // router-generated non-JSON detail (status
            // matching) is the dead gateway.
            (404, "model_not_found: gone"),
            (404, "Not Found"),
            (
                404,
                "upstream returned a non-JSON error response (HTTP 403)",
            ),
            (410, "gone"),
            (400, "Invalid model or alias: foo/bar"),
        ] {
            assert_eq!(scope(status, body), CooldownScope::Model, "{status} {body}");
        }
        // Content-filter / dead-key 403 is not a fallback at
        // all, so it can never cool the provider.
        assert_eq!(
            c.classify(403, "content_filter: flagged", 0),
            Outcome::FailoverNoCooldown { status: 403 }
        );
        // Defaults replaced: builtin scope agrees.
        let c = classifier(vec![]);
        assert_eq!(
            fb(&c.classify(429, "daily free allowance exhausted", 0)).scope,
            CooldownScope::Provider
        );
        // Batch B2: the builtin agrees on llm7's exact
        // wording and on the non-JSON dead gateway, while
        // a JSON model-not-found stays model scope.
        assert_eq!(
            fb(&c.classify(
                429,
                "Your free token allowance has been reached. Please retry in 32768 seconds.",
                0
            ))
            .scope,
            CooldownScope::Provider
        );
        assert_eq!(
            fb(&c.classify(
                404,
                "upstream returned a non-JSON error response (HTTP 404)",
                0
            ))
            .scope,
            CooldownScope::Provider
        );
        assert_eq!(
            fb(&c.classify(404, "model_not_found: gone", 0)).scope,
            CooldownScope::Model
        );
        assert_eq!(
            fb(&c.classify(402, "payment required", 0)).scope,
            CooldownScope::Provider,
            "bare 402 is provider scope (driver gates pool-less)"
        );
        assert_eq!(
            fb(&c.classify(429, "quota_exceeded", 0)).scope,
            CooldownScope::Model
        );
        // Operator custom rule: model scope even on provider
        // wording (the operator stated a candidate verdict).
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Text("free allowance".into()),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(5_000),
            failover_without_cooldown: false,
        }]);
        let o = c.classify(429, "free allowance exhausted", 0);
        assert_eq!(fb(&o).scope, CooldownScope::Model);
        assert_eq!(fb(&o).cooldown, Some(Duration::from_secs(5)));
    }

    #[test]
    fn candidate_fault_wording_on_400_409_422_fails_over_generic_stays_terminal() {
        // Wave 89 batch B: quota/billing/account, invalid-model,
        // and context wording arriving on 400/409/422 was a
        // terminal client error, so one dead daily-free member
        // stopped the whole chain. Narrow candidate-fault
        // wording fails over; a generic bad request on the
        // same statuses stays terminal.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for status in [400, 409, 422] {
            for body in [
                "daily free allowance exhausted (code: quota_exceeded)",
                // Batch B2: llm7's allowance wording on a
                // client-error status is the same candidate
                // fault, not a terminal client error.
                "Your free token allowance has been reached. Please retry in 32768 seconds.",
                "insufficient credits: add credits to continue",
                "Inference is blocked on this account",
                "billing disabled for this account",
                "Invalid model or alias: foo/bar",
                "unknown model: foo/bar",
            ] {
                let o = c.classify(status, body, 0);
                assert_eq!(o.status(), status, "{status} {body}");
                assert!(
                    fb(&o).cooldown.is_some(),
                    "candidate fault cools: {status} {body}"
                );
            }
            for body in [
                "context_length_exceeded: prompt is too long",
                "This model's maximum context length is 8192 tokens",
            ] {
                assert_eq!(
                    c.classify(status, body, 0),
                    Outcome::ContextOverflow { status },
                    "{status} {body}"
                );
            }
            for body in ["invalid parameter: temperature", "bad params", ""] {
                assert_eq!(
                    c.classify(status, body, 0),
                    Outcome::ClientError { status },
                    "generic stays terminal: {status} {body}"
                );
            }
        }
        // Defaults replaced: the builtin agrees.
        let c = classifier(vec![]);
        assert!(fb(&c.classify(422, "insufficient credits", 0))
            .cooldown
            .is_some());
        assert_eq!(
            c.classify(409, "bad params", 0),
            Outcome::ClientError { status: 409 }
        );
    }

    #[test]
    fn content_filter_wording_fails_over_without_cooldown_wave90() {
        // Wave 90 batch A (F2): the same content block was
        // FailoverNoCooldown on 403 but a terminal
        // ClientError on 400/409/422, stopping the chain on
        // a candidate-scoped refusal another member may
        // serve. Narrow wording/code only; a generic bad
        // request on the same statuses stays terminal, and
        // an explicit operator rule still wins.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for status in [400, 409, 422] {
            for body in [
                "blocked (code: content_filter)",
                "request failed (code: content_policy_violation)",
                "your prompt was flagged by the content policy",
                "content_filter: flagged",
                "blocked by the content filter",
                "moderation_blocked: flagged by moderation",
            ] {
                assert_eq!(
                    c.classify(status, body, 0),
                    Outcome::FailoverNoCooldown { status },
                    "{status} {body}"
                );
            }
            for body in [
                "invalid parameter: temperature",
                "content filter parameter is invalid",
                "request failed (code: content_filter_parameter)",
                "account flagged for review",
                "bad params",
                "",
            ] {
                assert_eq!(
                    c.classify(status, body, 0),
                    Outcome::ClientError { status },
                    "generic stays terminal: {status} {body}"
                );
            }
        }
        // 401/403 content wording keeps the same verdict.
        for status in [401, 403] {
            assert_eq!(
                c.classify(status, "content_filter: flagged by the content policy", 0),
                Outcome::FailoverNoCooldown { status }
            );
        }
        // Defaults replaced: the builtin agrees.
        let c = classifier(vec![]);
        assert_eq!(
            c.classify(422, "blocked (code: content_policy_violation)", 0),
            Outcome::FailoverNoCooldown { status: 422 }
        );
        // An explicit operator status rule still wins.
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Status(400),
            fallback: false,
            backoff: false,
            cooldown_ms: None,
            failover_without_cooldown: false,
        }]);
        assert_eq!(
            c.classify(400, "blocked (code: content_filter)", 0),
            Outcome::ClientError { status: 400 },
            "operator rule wins over the content-filter verdict"
        );
    }

    #[test]
    fn resource_exhausted_typed_quota_not_terminal_wave91() {
        // Wave 91 batch A (H1): Gemini's RESOURCE_EXHAUSTED
        // status token (now carried in the detail) matched
        // no quota/provider-scope needle, so on a generic
        // 400 it stayed a terminal client error.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        for status in [400, 409, 422, 429, 503] {
            let outcome = c.classify(status, "request failed (code: RESOURCE_EXHAUSTED)", 0);
            assert!(
                fb(&outcome).is_provider_scope(),
                "{status} resource_exhausted is provider-scope quota: {outcome:?}"
            );
        }
        // Defaults replaced: the builtin agrees on 400.
        let c = classifier(vec![]);
        let outcome = c.classify(400, "request failed (code: RESOURCE_EXHAUSTED)", 0);
        assert!(fb(&outcome).is_provider_scope(), "{outcome:?}");
    }

    #[test]
    fn typed_rate_overload_auth_on_client_status_fail_over_wave93() {
        // Wave 93 batch A finding 1: typed/text rate-limit,
        // overload, and auth verdicts stated on a generic
        // 400/409/422 envelope stopped the chain as terminal
        // client errors, while the in-stream twin maps them
        // to 429/529/401. Parity pre-stream: rate/overload
        // cool with backoff, auth fails over without cooling
        // the model (the key is the fault), and a generic
        // 400/409/422 stays terminal.
        let cfg = crate::schema::RouterConfig::default();
        for c in [
            ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone()),
            classifier(vec![]),
        ] {
            for status in [400, 409, 422] {
                for body in [
                    "request failed (code: rate_limit_error)",
                    "Rate limit exceeded, slow down",
                    "too many requests",
                ] {
                    let o = c.classify(status, body, 0);
                    assert!(
                        fb(&o).cooldown.is_some() && fb(&o).backoff_level.is_some(),
                        "{status} {body}: rate verdict cools with backoff: {o:?}"
                    );
                }
                for body in [
                    "request failed (code: overloaded_error)",
                    "the model is overloaded, try again later",
                ] {
                    let o = c.classify(status, body, 0);
                    assert!(
                        fb(&o).cooldown.is_some(),
                        "{status} {body}: overload verdict cools: {o:?}"
                    );
                }
                for body in [
                    "request failed (code: authentication_error)",
                    "request failed (code: invalid_api_key)",
                    "invalid api key provided",
                    "unauthorized",
                ] {
                    assert_eq!(
                        c.classify(status, body, 0),
                        Outcome::FailoverNoCooldown { status },
                        "{status} {body}: auth verdict fails over, model uncooled"
                    );
                }
                assert_eq!(
                    c.classify(status, "invalid parameter: temperature", 0),
                    Outcome::ClientError { status },
                    "{status} generic stays terminal"
                );
                assert_eq!(
                    c.classify(status, "context capacity exceeded for parameter", 0),
                    Outcome::ClientError { status },
                    "{status} capacity parameter wording stays terminal"
                );
            }
        }
    }

    #[test]
    fn clear_account_wording_on_candidate_fault_envelopes_wave103() {
        // Wave 103 batch A: clear account/billing
        // wording on a candidate-fault envelope
        // (404/410 dead catalog, 405/413/415/421/424/
        // 426/451 candidate-scoped) took the envelope
        // verdict — model-scope dead-candidate cooling
        // or failover-without-cooldown — so siblings
        // re-burned attempts on an account the upstream
        // stated cannot serve, where the same wording
        // on 400/408/5xx already cooled at provider
        // scope. Generic wording keeps the envelope
        // verdict, and an explicit operator status rule
        // still wins.
        let c = classifier(vec![]);
        for status in [404u16, 410, 405, 413, 415, 421, 424, 426, 451] {
            let o = c.classify(status, "insufficient_quota: free allowance exhausted", 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{status}: clear account wording is provider scope: {o:?}"
            );
            assert!(
                fb(&o)
                    .cooldown
                    .is_some_and(|d| d >= Duration::from_secs(600)),
                "{status}: quota floor applies: {o:?}"
            );
            let o = c.classify(status, "account suspended", 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{status}: account-blocked wording is provider scope: {o:?}"
            );
        }
        // Generic candidate faults keep their verdicts.
        assert_eq!(
            fb(&c.classify(404, "model not found", 0)).scope,
            vibe_router_core::CooldownScope::Model
        );
        assert_eq!(
            c.classify(405, "method not allowed", 0),
            Outcome::FailoverNoCooldown { status: 405 }
        );
        // Per-model scope stated in the wording wins.
        assert_eq!(
            fb(&c.classify(
                404,
                "free token allowance for this model has been reached",
                0
            ))
            .scope,
            vibe_router_core::CooldownScope::Model
        );
    }

    #[test]
    fn content_only_on_dead_candidate_envelopes_wave104() {
        // Wave 104 batch A: a content-only verdict on a
        // 404/408/410 envelope booked the dead-candidate
        // (or transient) model cooldown for a
        // request-scoped refusal, benching a healthy
        // model; the same verdict on 402/429/5xx already
        // failed over without cooling.
        let c = classifier(vec![]);
        for status in [404u16, 408, 410] {
            assert_eq!(
                c.classify(status, "content_filter: prompt was blocked", 0),
                Outcome::FailoverNoCooldown { status },
                "{status}: content-only fails over without cooling"
            );
        }
        // Generic dead-catalog wording keeps its verdict.
        assert!(matches!(
            c.classify(404, "model not found", 0),
            Outcome::Fallback(_)
        ));
    }

    #[test]
    fn add_a_payment_method_is_provider_scope_wave106() {
        // Wave 106 batch A: "add a payment method" is
        // clear-account wording (core) and billing
        // wording (the 400 arm), but the provider-scope
        // list carried only its "add credits" twin — on
        // a 5xx envelope the verdict cooled one model at
        // model scope, so the driver's sibling skip never
        // engaged and every sibling re-burned an attempt
        // on the same unpaid account.
        let c = classifier(vec![]);
        let o = c.classify(503, "please add a payment method to continue", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota-floored, not the transient window: {o:?}"
        );
        // The default table's 503 status rule carries
        // the same provider scope from the wording.
        let cfg = crate::schema::RouterConfig::default();
        let c = ConfigClassifier::new(&cfg.limits, &cfg.strategy, cfg.error_rules.clone());
        let o = c.classify(503, "please add a payment method to continue", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
    }

    #[test]
    fn credit_balance_and_current_quota_verdicts_wave107() {
        // Wave 107 batch A: Anthropic's credit-balance
        // 400 and OpenAI's current-quota message stated
        // without the typed code matched no account/quota
        // needle, so the first stopped the chain as a
        // terminal client error and the second cooled
        // one model at model scope with siblings
        // re-burning the same dead account.
        let c = classifier(vec![]);
        let o = c.classify(
            400,
            "Your credit balance is too low to access the Anthropic API.",
            0,
        );
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(1500)),
            "account scale: {o:?}"
        );
        let o = c.classify(
            503,
            "You exceeded your current quota, please check your plan and billing details.",
            0,
        );
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        // Expired-key wording on a client envelope is
        // the auth failover verdict, not a terminal 400.
        let o = c.classify(400, "the api key expired", 0);
        assert!(matches!(o, Outcome::FailoverNoCooldown { .. }), "{o:?}");
    }

    #[test]
    fn real_wording_verdicts_wave108() {
        // Wave 108 batch A: Google's invalid-key 400,
        // DeepSeek's dead-model 400, and the xAI
        // credits/spending-limit account state matched
        // no needle: the first two stopped the chain as
        // terminal client errors, the third cooled one
        // model with no sibling skip.
        let c = classifier(vec![]);
        let o = c.classify(400, "API key not valid. Please pass a valid API key.", 0);
        assert!(matches!(o, Outcome::FailoverNoCooldown { .. }), "{o:?}");
        let o = c.classify(400, "Model Not Exist", 0);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "dead-candidate scale: {o:?}"
        );
        let o = c.classify(
            403,
            "Your team has either used all available credits or reached its monthly spending limit.",
            0,
        );
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(1500)),
            "account scale: {o:?}"
        );
    }

    #[test]
    fn machine_code_wording_verdicts_wave109() {
        // Wave 109 batch A: machine-code quota/auth/
        // dead-model wording on a client envelope (or a
        // quota code on 429) took the generic verdict —
        // terminal 400, or the short pacing backoff at
        // model scope with siblings re-burning the
        // account — where the spaced twin already
        // classified quota/auth/dead-candidate.
        let c = classifier(vec![]);
        let o = c.classify(429, "request failed (code: quota_exhausted)", 0);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
        let o = c.classify(429, "request failed (code: free_allowance)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        let o = c.classify(400, "request failed (code: incorrect_api_key)", 0);
        assert!(matches!(o, Outcome::FailoverNoCooldown { .. }), "{o:?}");
        let o = c.classify(400, "request failed (code: model_decommissioned)", 0);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "dead-candidate scale: {o:?}"
        );
        let o = c.classify(400, "request failed (code: server_overloaded)", 0);
        assert!(matches!(o, Outcome::Fallback(_)), "{o:?}");
    }

    #[test]
    fn candidate_scoped_verdict_on_quota_auth_envelopes_wave110() {
        // Wave 110 batch A: with the default table, a
        // dead-model verdict on 401/403 failed over
        // cooling nothing (re-burning an attempt every
        // request), on 402 cooled the provider as
        // billing, and a context overflow on 429/402
        // cooled the model/provider for a request the
        // candidate serves at a smaller size. The
        // candidate-scoped verdict stands on every
        // envelope; an explicit operator rule still wins.
        let c = classifier(default_error_rules());
        for status in [401, 402, 403, 429, 503] {
            let o = c.classify(status, "model not found: llama-x", 0);
            assert!(
                fb(&o).cooldown >= Some(Duration::from_secs(600)),
                "{status} dead-candidate scale: {o:?}"
            );
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Model,
                "{status} model scope: {o:?}"
            );
            let o = c.classify(status, "prompt is too long: 9000 tokens > 8000 maximum", 0);
            assert!(
                matches!(o, Outcome::ContextOverflow { .. }),
                "{status} overflow verdict: {o:?}"
            );
        }
        // Quota wording beside the dead model keeps the
        // quota verdict.
        let o = c.classify(429, "model not found; insufficient_quota", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        // An explicit operator status rule still wins
        // (a rule byte-identical to a default is the
        // default verdict, as scope judging reads it).
        let c = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Status(401),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(5_000),
            failover_without_cooldown: false,
        }]);
        let o = c.classify(401, "model not found: llama-x", 0);
        assert_eq!(fb(&o).cooldown, Some(Duration::from_millis(5_000)), "{o:?}");
    }

    #[test]
    fn second_fault_beside_content_and_dead_model_wave111() {
        // Wave 111 batch A: on a 400/409/422 envelope
        // the builtin judged the content wording alone
        // (failover cooling nothing) ahead of the
        // rate/auth arms, and the dead-model wording
        // alone (model-scope dead cooldown) ahead of
        // the account/quota arms — the second stated
        // fault booked nothing, siblings re-burned the
        // exhausted allowance, and the limited/dead
        // key kept winning selection, where the same
        // detail on a pacing envelope (wave 110) and
        // mid-stream books the second fault.
        let c = classifier(default_error_rules());
        let o = c.classify(400, "content policy violation: rate limit exceeded", 0);
        assert!(
            matches!(o, Outcome::Fallback(_)),
            "content+rate paces: {o:?}"
        );
        let o = c.classify(422, "content policy violation: server overloaded", 0);
        assert!(
            matches!(o, Outcome::Fallback(_)),
            "content+overload paces: {o:?}"
        );
        let o = c.classify(400, "content policy violation: invalid api key", 0);
        assert!(
            matches!(o, Outcome::FailoverNoCooldown { .. }),
            "content+auth fails over: {o:?}"
        );
        // Content alone keeps its verdict.
        let o = c.classify(400, "content policy violation", 0);
        assert!(
            matches!(o, Outcome::FailoverNoCooldown { .. }),
            "content alone: {o:?}"
        );
        for detail in [
            "model not found; insufficient_quota",
            "unknown model; account suspended",
            "invalid model; billing_error",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        // Dead model alone keeps its verdict.
        let o = c.classify(400, "model not found: llama-x", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        // Hyphenated quota code scopes to the provider
        // like its underscored twin.
        let o = c.classify(429, "request failed (code: insufficient-quota)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
    }

    #[test]
    fn dotted_slug_twins_wave112() {
        // Wave 112 batch A: dotted machine codes
        // stated only as `error.code` matched no
        // scope/billing needle, so an exhausted
        // allowance cooled one model at the short
        // pacing scale and siblings re-burned it,
        // where the underscored/hyphenated twins
        // book the provider quota verdict.
        let c = classifier(default_error_rules());
        let o = c.classify(429, "request failed (code: insufficient.quota)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
        for detail in [
            "request failed (code: billing.error)",
            "request failed (code: payment.required)",
            "request failed (code: account.suspended)",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        // A stated per-model dotted scope stays
        // model scope, as its spaced twin does.
        let o = c.classify(429, "request failed (code: model.quota.exceeded)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
    }

    #[test]
    fn squashed_camel_case_twins_and_candidate_statuses_wave113() {
        // Wave 113 batch A: squashed camelCase typed
        // tokens stated only as `error.code`/`name`
        // matched no scope/billing needle, so an
        // exhausted allowance cooled one model at
        // the short pacing scale and a billing /
        // dead-model / overflow / content / permission
        // verdict on a 400 stopped the chain as a
        // terminal client error, where the
        // underscored twins book their verdicts.
        let c = classifier(default_error_rules());
        let o = c.classify(429, "request failed (code: AllowanceExhausted)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
        for detail in [
            "request failed (code: BillingError)",
            "request failed (code: PaymentRequired)",
            "request failed (code: AccountSuspended)",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        let o = c.classify(400, "request failed (code: ModelNotFound)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        assert!(
            matches!(
                c.classify(400, "request failed (code: ContextLengthExceeded)", 0),
                Outcome::ContextOverflow { .. }
            ),
            "squashed overflow fails over to a larger window"
        );
        for detail in [
            "request failed (code: SafetyFilter)",
            "request failed (code: PermissionError)",
        ] {
            assert!(
                matches!(
                    c.classify(400, detail, 0),
                    Outcome::FailoverNoCooldown { .. }
                ),
                "{detail} fails over without cooling"
            );
        }
        // A stated per-model squashed scope stays
        // model scope, as its spaced twin does.
        let o = c.classify(429, "request failed (code: ModelQuotaExceeded)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        // Candidate-scoped statuses the wave-92 set
        // missed (406 endpoint format, 407 proxy
        // credentials, 414/431 gateway size/header
        // limits, 417 expectation) stopped the chain
        // as terminal client errors while a healthy
        // member sat behind the refusing candidate;
        // 425 Too Early is explicitly retryable, so
        // it cools transiently and a stated wait
        // floors that cooldown instead of reopening
        // inside it.
        for status in [406, 407, 414, 417, 431] {
            assert!(
                matches!(
                    c.classify(status, "candidate refused", 0),
                    Outcome::FailoverNoCooldown { .. }
                ),
                "{status} fails over without cooling"
            );
        }
        let o = c.classify(425, "too early", 0);
        assert_eq!(fb(&o).cooldown, Some(Duration::from_millis(30_000)));
        let o = c.classify_with_retry_after(425, "too early", 0, Some(Duration::from_secs(120)));
        assert_eq!(fb(&o).cooldown, Some(Duration::from_secs(120)));
        // Wording verdicts on the new candidate
        // envelopes book their own verdict, as on
        // the wave-92/103 candidate set.
        let o = c.classify(407, "insufficient_quota", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            matches!(
                c.classify(425, "invalid api key", 0),
                Outcome::FailoverNoCooldown { .. }
            ),
            "auth wording on 425 retires the key, not the model"
        );
        assert!(
            matches!(
                c.classify(425, "content policy violation", 0),
                Outcome::FailoverNoCooldown { .. }
            ),
            "content-only on 425 cools nothing"
        );
    }

    #[test]
    fn standard_typed_verdict_codes_wave114() {
        // Wave 114 batch A: the standard typed
        // verdict codes core learned stated only as
        // `error.code` on a 400 stopped the chain as
        // a terminal client error (or cooled one
        // model at the pacing scale), where their
        // spaced twins book the account / quota /
        // pacing / key / candidate verdict.
        let c = classifier(default_error_rules());
        for detail in [
            "request failed (code: organization_disabled)",
            "request failed (code: project_suspended)",
            "request failed (code: payment_failed)",
            "request failed (code: credits_depleted)",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        let o = c.classify(429, "request failed (code: allowance_depleted)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
        // A stated per-model scope stays model
        // scope, as its exhausted twin does.
        let o = c.classify(429, "model quota: allowance_depleted", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        for detail in [
            "request failed (code: rate-limit)",
            "request failed (code: throttling_error)",
        ] {
            let o = c.classify(400, detail, 0);
            assert!(
                matches!(o, Outcome::Fallback(_)),
                "{detail} paces instead of stopping the chain: {o:?}"
            );
        }
        for detail in [
            "request failed (code: authorization_error)",
            "request failed (code: invalid_token)",
            "request failed (code: insufficient_permissions)",
            "request failed (code: content_blocked)",
        ] {
            assert!(
                matches!(
                    c.classify(400, detail, 0),
                    Outcome::FailoverNoCooldown { .. }
                ),
                "{detail} fails over without cooling"
            );
        }
        let o = c.classify(400, "request failed (code: model_not_supported)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        assert!(
            matches!(
                c.classify(400, "request failed (code: prompt_too_long)", 0),
                Outcome::ContextOverflow { .. }
            ),
            "prompt_too_long fails over to a larger window"
        );
    }

    #[test]
    fn deferred_and_standard_typed_verdict_codes_wave115() {
        // Wave 115 batch A: the deferred/standard
        // typed codes core learned stated only as
        // `error.code` on a 400 stopped the chain as
        // a terminal client error (or cooled one
        // model at the pacing scale while siblings
        // re-burned the account), where their spaced
        // twins book the account / quota / pacing /
        // key / candidate verdict.
        let c = classifier(default_error_rules());
        for detail in [
            "request failed (code: subscription_expired)",
            "request failed (code: trial_expired)",
            "request failed (code: budget_exceeded)",
            "request failed (code: out_of_credits)",
            "request failed (code: monthly_spending_limit)",
            "request failed (code: requires_more_credits)",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        let o = c.classify(429, "request failed (code: allowance_exceeded)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
        // A stated per-model scope stays model
        // scope, as its exhausted twin does.
        let o = c.classify(429, "allowance exceeded for this model", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        let o = c.classify(400, "request failed (code: usage_exceeded)", 0);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "usage quota floor: {o:?}"
        );
        for detail in [
            "request failed (code: slow_down)",
            "request failed (code: server_busy)",
            "request failed (code: insufficient_capacity)",
            "request failed (code: model_unavailable)",
        ] {
            let o = c.classify(400, detail, 0);
            assert!(
                matches!(o, Outcome::Fallback(_)),
                "{detail} paces instead of stopping the chain: {o:?}"
            );
        }
        for detail in [
            "request failed (code: invalid_subscription_key)",
            "request failed (code: api_key_not_found)",
            "request failed (code: insufficient_scope)",
            "request failed (code: safety_violation)",
        ] {
            assert!(
                matches!(
                    c.classify(400, detail, 0),
                    Outcome::FailoverNoCooldown { .. }
                ),
                "{detail} fails over without cooling"
            );
        }
        let o = c.classify(400, "request failed (code: model_disabled)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "dead-candidate cooldown: {o:?}"
        );
        assert!(
            matches!(
                c.classify(400, "request failed (code: message_too_long)", 0),
                Outcome::ContextOverflow { .. }
            ),
            "message_too_long fails over to a larger window"
        );
    }

    #[test]
    fn standard_typed_verdict_codes_wave116() {
        // Wave 116 batch A: the account/quota codes
        // core learned stated only as `error.code` on
        // a 400 stopped the chain (or cooled one model
        // while siblings re-burned the account), where
        // their spaced twins book the provider verdict.
        let c = classifier(default_error_rules());
        for detail in [
            "request failed (code: trial_exhausted)",
            "request failed (code: free_trial_exhausted)",
            "request failed (code: credits_ran_out)",
            "request failed (code: payment_method_required)",
            "request failed (code: no_payment_method)",
            "request failed (code: billing_not_enabled)",
            "request failed (code: account_expired)",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        let o = c.classify(429, "request failed (code: free_tier_exhausted)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Provider);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
        for detail in [
            "request failed (code: throttling_exception)",
            "request failed (code: concurrent_request_limit)",
            "request failed (code: gateway_overloaded)",
            "request failed (code: no_capacity)",
        ] {
            let o = c.classify(400, detail, 0);
            assert!(
                matches!(o, Outcome::Fallback(_)),
                "{detail} paces instead of stopping the chain: {o:?}"
            );
        }
        for detail in [
            "request failed (code: login_required)",
            "request failed (code: permission_required)",
            "request failed (code: response_blocked)",
        ] {
            assert!(
                matches!(
                    c.classify(400, detail, 0),
                    Outcome::FailoverNoCooldown { .. }
                ),
                "{detail} fails over without cooling"
            );
        }
        let o = c.classify(400, "request failed (code: unsupported_model)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "dead-candidate cooldown: {o:?}"
        );
        assert!(
            matches!(
                c.classify(400, "request failed (code: context_limit_exceeded)", 0),
                Outcome::ContextOverflow { .. }
            ),
            "context_limit_exceeded fails over to a larger window"
        );
    }

    #[test]
    fn standard_typed_verdict_codes_wave117() {
        // Wave 117 batch A: the account/quota codes
        // core learned stated only as `error.code` on
        // a 400 stopped the chain (or cooled one model
        // while siblings re-burned the account), where
        // their spaced twins book the provider verdict;
        // typed transient upstream codes stopped the
        // chain as a terminal client error.
        let c = classifier(default_error_rules());
        for detail in [
            "request failed (code: billing_hard_limit_reached)",
            "request failed (code: no_active_subscription)",
            "request failed (code: subscription_not_active)",
            "request failed (code: billing_not_active)",
            "request failed (code: temporarily_blocked)",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        // The per-key limit cools the candidate at
        // model scope with the quota floor; sibling
        // keys keep their own limit.
        let o = c.classify(429, "Key limit exceeded (daily limit)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
        for detail in [
            "request failed (code: tpm_limit_exceeded)",
            "request failed (code: server_error)",
            "request failed (code: api_error)",
            "request failed (code: model_not_ready)",
            "request failed (code: deadline_exceeded)",
            "request failed (code: gateway_timeout)",
            "request failed (code: service_unavailable)",
        ] {
            assert!(
                matches!(c.classify(400, detail, 0), Outcome::Fallback(_)),
                "{detail} fails over instead of stopping the chain"
            );
        }
        for detail in [
            "request failed (code: invalid_x_api_key)",
            "request failed (code: invalid_grant)",
            "request failed (code: model_not_allowed)",
            "request failed (code: unsupported_region)",
        ] {
            assert!(
                matches!(
                    c.classify(400, detail, 0),
                    Outcome::FailoverNoCooldown { .. }
                ),
                "{detail} fails over without cooling"
            );
        }
        let o = c.classify(400, "request failed (code: engine_not_found)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "dead-candidate cooldown: {o:?}"
        );
    }

    #[test]
    fn standard_typed_verdict_codes_wave118() {
        // Wave 118 batch A: the account codes core
        // learned stated only as `error.code` on a 400
        // stopped the chain (or cooled one model while
        // siblings re-burned the account), where their
        // spaced twins book the provider verdict; the
        // hourly allowance window took the short pacing
        // mark; pacing/overload/transient typed codes
        // stopped the chain as a terminal client error.
        let c = classifier(default_error_rules());
        for detail in [
            "request failed (code: account_restricted)",
            "request failed (code: card_declined)",
            "request failed (code: subscription_not_found)",
            "request failed (code: billing_required)",
            "request failed (code: credits_expired)",
            "request failed (code: cost_limit_exceeded)",
            "request failed (code: budget_limit_reached)",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        let o = c.classify(429, "request failed (code: hourly_limit_exceeded)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
        for detail in [
            "request failed (code: request_rate_too_large)",
            "request failed (code: under_maintenance)",
            "request failed (code: provider_error)",
            "request failed (code: model_timeout)",
            "request failed (code: unimplemented)",
        ] {
            assert!(
                matches!(c.classify(400, detail, 0), Outcome::Fallback(_)),
                "{detail} fails over instead of stopping the chain"
            );
        }
        for detail in [
            "request failed (code: session_expired)",
            "request failed (code: api_key_service_blocked)",
            "request failed (code: ip_not_allowed)",
            "request failed (code: region_blocked)",
        ] {
            assert!(
                matches!(
                    c.classify(400, detail, 0),
                    Outcome::FailoverNoCooldown { .. }
                ),
                "{detail} fails over without cooling"
            );
        }
    }

    #[test]
    fn standard_typed_verdict_codes_wave119() {
        // Wave 119 batch A: the account codes core
        // learned stated only as `error.code` on a 400
        // stopped the chain (or cooled one model while
        // siblings re-burned the account), the allocation
        // quota window took the short pacing mark, and
        // pacing/overload/transient/permission/content
        // typed codes stopped the chain as a terminal
        // client error.
        let c = classifier(default_error_rules());
        for detail in [
            "request failed (code: Arrearage)",
            "request failed (code: exceeded_current_quota_error)",
            "request failed (code: project_archived)",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        let o = c.classify(429, "request failed (code: allocation_quota)", 0);
        assert_eq!(fb(&o).scope, vibe_router_core::CooldownScope::Model);
        assert!(
            fb(&o).cooldown >= Some(Duration::from_secs(600)),
            "quota floor: {o:?}"
        );
        for detail in [
            "request failed (code: throttling)",
            "request failed (code: out_of_capacity)",
            "request failed (code: model_stream_error)",
            "request failed (code: connection_timed_out)",
        ] {
            assert!(
                matches!(c.classify(400, detail, 0), Outcome::Fallback(_)),
                "{detail} fails over instead of stopping the chain"
            );
        }
        for detail in [
            "request failed (code: api_key_http_referrer_blocked)",
            "request failed (code: service_disabled)",
            "request failed (code: gated_repo)",
            "request failed (code: data_inspection_failed)",
        ] {
            assert!(
                matches!(
                    c.classify(400, detail, 0),
                    Outcome::FailoverNoCooldown { .. }
                ),
                "{detail} fails over without cooling"
            );
        }
    }
    #[test]
    fn deferred_verdict_codes_wave120() {
        // Wave 120 batch A: plan-required and
        // service/free-quota account codes cooled one
        // model (or stopped the chain) while siblings
        // re-burned the account, and the capacity/
        // bandwidth/connection/model-loading/deprecated
        // typed codes stopped the chain as a terminal
        // client error.
        let c = classifier(default_error_rules());
        for detail in [
            "request failed (code: plan_required)",
            "request failed (code: service_quota_exceeded)",
            "request failed (code: free_quota_exhausted)",
        ] {
            let o = c.classify(400, detail, 0);
            assert_eq!(
                fb(&o).scope,
                vibe_router_core::CooldownScope::Provider,
                "{detail}: {o:?}"
            );
        }
        for detail in [
            "request failed (code: capacity_exceeded)",
            "request failed (code: bandwidth_limit_exceeded)",
            "request failed (code: connection_limit_exceeded)",
            "request failed (code: model_loading)",
            "request failed (code: model_retired)",
        ] {
            assert!(
                matches!(c.classify(400, detail, 0), Outcome::Fallback(_)),
                "{detail} fails over instead of stopping the chain"
            );
        }
        for detail in [
            "request failed (code: content_filtered)",
            "request failed (code: insufficient_access)",
        ] {
            assert!(
                matches!(
                    c.classify(400, detail, 0),
                    Outcome::FailoverNoCooldown { .. }
                ),
                "{detail} fails over without cooling"
            );
        }
    }
    #[test]
    fn model_scope_underscore_wave125() {
        // Wave 125 batch A: a stated per-model scope
        // in underscore spelling (model_allowance,
        // tokens_per_minute, tpm_limit) did not win
        // over the provider reading its spaced twin
        // wins over, so one model's pacing window
        // cooled the whole provider.
        let c = classifier(default_error_rules());
        for body in [
            "insufficient_quota: model_allowance_exhausted",
            "insufficient_quota: tokens_per_minute limit",
            "insufficient_quota: tpm_limit exceeded",
            "insufficient_quota: model_tpm exceeded",
            "insufficient_quota: per_model limit",
        ] {
            assert_eq!(
                fb(&c.classify(429, body, 0)).scope,
                CooldownScope::Model,
                "{body}"
            );
        }
    }

    #[test]
    fn bare_typed_and_verbal_verdicts_wave126() {
        // Wave 126 batch A: bare typed codes and the
        // reversed/is-form verdict sentences stopped
        // terminal on a 400 envelope in the classifier
        // too, where the in-stream twin books the
        // candidate fault; they book the same fallback
        // verdicts as their canonical twins now.
        let c = classifier(default_error_rules());
        for body in [
            "request failed (code: quota)",
            "request failed (code: allowance)",
            "You have exhausted your quota",
            "You have reached your daily limit",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "request failed (code: overloaded)",
            "model is busy",
            "Internal server error",
            "Your balance is insufficient",
            "request failed (code: billing)",
            "requests_per_minute_exceeded",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(outcome, Outcome::Fallback(_)),
                "{body} -> {outcome:?}"
            );
        }
        // Generic client wording still stops the chain.
        assert!(matches!(
            c.classify(400, "quota field must be a positive integer", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn used_up_and_named_limit_verdicts_wave127() {
        // Wave 127 batch A: used-up / named-limit /
        // low-balance verdicts stopped terminal on
        // a 400 envelope in the classifier too,
        // where the in-stream twin books the
        // candidate fault; they book the same
        // fallback verdicts as their canonical
        // twins now, provider-scoped where the
        // account state is clear.
        let c = classifier(default_error_rules());
        for body in [
            "You have used up your quota",
            "request failed (code: daily_limit)",
            "request failed (code: usage_limit)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "no capacity",
            "key is invalid",
            "not enough credits",
            "request failed (code: spend_limit)",
            "request failed (code: overload)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "daily_limit parameter out of range", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn overdue_and_named_code_verdicts_wave128() {
        // Wave 128 batch A: overdue/unpaid payment,
        // has-been-exceeded quota, plan-limit-
        // reached, frequency pacing, servers-busy/
        // maintenance overload, spaced server-error,
        // and bad/unknown credential verdicts
        // stopped terminal on a 400 envelope in the
        // classifier too, where the in-stream twin
        // books the candidate fault; they book the
        // same fallback verdicts as their canonical
        // twins now, provider-scoped where the
        // account state is clear.
        let c = classifier(default_error_rules());
        for body in [
            "payment overdue",
            "unpaid invoice",
            "spend cap reached",
            "billing issue",
            "wallet exhausted",
            "plan limit reached",
            "request failed (code: billing_issue)",
            "request failed (code: spending_cap)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota has been exceeded",
            "no quota left",
            "request failed (code: monthly_quota)",
            "request failed (code: plan_limit)",
            "frequency limit exceeded",
            "request failed (code: burst_limit)",
            "servers are busy",
            "engine overloaded",
            "down for maintenance",
            "request failed (code: maintenance)",
            "bad credentials",
            "unknown api key",
            "key deactivated",
            "ip address not allowed",
            "response filtered",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "burst_limit parameter out of range", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn credit_limit_past_due_and_friends_wave129() {
        // Wave 129 batch A: credit-limit-reached,
        // empty-balance, trial-period-expired,
        // credits-run-out, invoice-is-unpaid,
        // states stopped terminal on a 400 envelope
        // in the classifier too, where the
        // in-stream twin books 402; they book the
        // provider-scoped account verdict as their
        // credit-limit-exceeded / unpaid-invoice
        // twins do. The quota-for-today, pacing,
        // heavy-load, auth, permission, dead-model,
        // and overflow sentences book their
        // candidate verdicts likewise.
        let c = classifier(default_error_rules());
        for body in [
            "credit limit reached",
            "balance is empty",
            "trial period expired",
            "credits have run out",
            "invoice is unpaid",
            "account past due",
            "request failed (code: credit_limit_reached)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota for today exhausted",
            "limit for today reached",
            "request failed (code: daily-free-exhausted)",
            "request frequency too high",
            "under heavy load",
            "try again shortly",
            "failed to authenticate",
            "api key not provided",
            "unknown credentials",
            "not available on your plan",
            "model not available for your account",
            "invalid model",
            "model no longer available",
            "input exceeds context",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn overdue_invoice_no_funds_and_friends_wave130() {
        // Wave 130 batch A: the reversed overdue/
        // unpaid/past-due invoice, no-funds, empty-
        // wallet, subscription-ended, and
        // membership-expired account states stopped
        // terminal on a 400 envelope in the
        // classifier too, where the in-stream twin
        // books 402; they book the provider-scoped
        // account verdict as their invoice-overdue /
        // unpaid-invoice twins do. The billing
        // states that already booked 402
        // (insufficient balance, account suspended)
        // cooled one model at model scope, so
        // siblings re-burned the account. The
        // pacing, overload, transient, auth,
        // permission, dead-candidate, and overflow
        // sentences book their candidate verdicts
        // likewise.
        let c = classifier(default_error_rules());
        for body in [
            "overdue invoice",
            "past due invoice",
            "invoice past due",
            "no funds",
            "empty wallet",
            "subscription ended",
            "membership expired",
            "insufficient balance",
            "account suspended",
            "account blocked",
            "request failed (code: overdue_invoice)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "hit rate limit",
            "quota insufficient",
            "max concurrency reached",
            "peak demand",
            "worker overloaded",
            "something went wrong",
            "invalid key",
            "signature mismatch",
            "not on the allowlist",
            "account not verified",
            "route not found",
            "exceeds maximum length",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn balance_due_low_balance_and_friends_wave131() {
        // Wave 131 batch A: the balance/amount-due,
        // is-inactive/is-expired, low/running-low,
        // credits-left-zero, and payment-is-
        // required account states stopped terminal
        // on a 400 envelope in the classifier too,
        // where the in-stream twin books 402; they
        // book the provider-scoped account verdict
        // as their outstanding-balance /
        // subscription-cancelled twins do. The
        // billing states that already booked 402
        // (balance is zero, organization
        // deactivated, workspace suspended) cooled
        // one model at model scope, so siblings
        // re-burned the account. The quota,
        // overload, transient, auth, permission,
        // dead-candidate, and overflow sentences
        // book their candidate verdicts likewise.
        let c = classifier(default_error_rules());
        for body in [
            "balance due",
            "amount due",
            "subscription is inactive",
            "plan is expired",
            "balance is low",
            "credits are low",
            "payment is required",
            "wallet is depleted",
            "balance is zero",
            "organization deactivated",
            "workspace suspended",
            "request failed (code: balance_due)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "exceeded your quota",
            "over quota",
            "limit reached for today",
            "currently overloaded",
            "workers unavailable",
            "socket closed",
            "auth required",
            "expired credentials",
            "access not allowed",
            "model unknown",
            "context is too long",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn charge_failed_has_been_cancelled_and_friends_wave132() {
        // Wave 132 batch A: the charge-failed,
        // billing-failed, account-has-been-
        // closed, subscription-has-been-
        // cancelled, plan-has-ended, and plan-is-
        // inactive account states stopped
        // terminal on a 400 envelope in the
        // classifier too, where the in-stream
        // twin books 402; they book the
        // provider-scoped account verdict as
        // their payment-failed / subscription-
        // cancelled twins do. The billing states
        // that already booked 402 (account has
        // been suspended, workspace deactivated)
        // cooled one model at model scope, so
        // siblings re-burned the account. The
        // quota, overload, transient, auth,
        // permission, dead-candidate, and
        // overflow sentences book their
        // candidate verdicts likewise.
        let c = classifier(default_error_rules());
        for body in [
            "charge failed",
            "billing failed",
            "account has been closed",
            "account has been suspended",
            "workspace deactivated",
            "subscription has been cancelled",
            "plan has ended",
            "plan is inactive",
            "request failed (code: charge_failed)",
            "request failed (code: account_has_been_suspended)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota is depleted",
            "limit has been reached",
            "backend is busy",
            "error connecting to upstream",
            "missing bearer token",
            "permissions denied",
            "model is unsupported",
            "context length is too long",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn low_account_balance_is_suspended_and_friends_wave133() {
        // Wave 133 batch A: the low-account-
        // balance, credits-have-been-depleted,
        // billing-is-suspended, account-is-
        // deactivated, user-is-suspended, and
        // account-is-not-active account states
        // stopped terminal on a 400 envelope in
        // the classifier too, where the
        // in-stream twin books 402; they book
        // the provider-scoped account verdict
        // as their low-balance / credits-
        // depleted / account-suspended twins
        // do. The quota, pacing, overload,
        // transient, auth, permission, dead-
        // candidate, and overflow sentences
        // book their candidate verdicts
        // likewise.
        let c = classifier(default_error_rules());
        for body in [
            "low account balance",
            "credits have been depleted",
            "billing is suspended",
            "account is deactivated",
            "user is suspended",
            "account is not active",
            "request failed (code: low_account_balance)",
            "request failed (code: billing_is_suspended)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "exceeded quota",
            "usage cap is reached",
            "limits exceeded",
            "instance is busy",
            "network is unreachable",
            "invalid apikey",
            "api key is [redacted]",
            "request forbidden",
            "model is retired",
            "messages too long",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn account_has_expired_was_suspended_and_friends_wave134() {
        // Wave 134 batch A: the account-has-
        // expired, billing-has-been-suspended,
        // account-was-suspended, and
        // subscription-was-cancelled account
        // states stopped terminal on a 400
        // envelope in the classifier too, where
        // the in-stream twin books 402; they
        // book the provider-scoped account
        // verdict as their account-suspended /
        // subscription-cancelled twins do. The
        // quota, pacing, overload, transient,
        // auth, permission, dead-candidate, and
        // overflow sentences book their
        // candidate verdicts likewise.
        let c = classifier(default_error_rules());
        for body in [
            "account has expired",
            "billing has been suspended",
            "account was suspended",
            "subscription was cancelled",
            "card is declined",
            "balance is running low",
            "request failed (code: account_has_expired)",
            "request failed (code: billing_has_been_suspended)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota cap reached",
            "exceeding your quota",
            "over the limit",
            "system under load",
            "service is unavailable",
            "connection error",
            "expired key",
            "permissions required",
            "model has been removed",
            "request is too long",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn account_is_expired_was_terminated_and_friends_wave135() {
        // Wave 135 batch A: the account-is-
        // expired, organization-was-terminated,
        // billing-was-suspended, transaction-
        // declined, renewal-failed, and
        // credits-are-exhausted account states
        // stopped terminal on a 400 envelope
        // in the classifier too, where the
        // in-stream twin books 402; they book
        // the provider-scoped account verdict
        // as their account-has-expired /
        // account-was-terminated twins do. The
        // quota, pacing, overload, transient,
        // auth, permission, and overflow
        // sentences book their candidate
        // verdicts likewise.
        let c = classifier(default_error_rules());
        for body in [
            "account is expired",
            "organization was terminated",
            "billing was suspended",
            "transaction declined",
            "renewal failed",
            "credits are exhausted",
            "request failed (code: account_is_expired)",
            "request failed (code: billing_was_suspended)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "allowance is used up",
            "hitting the rate limit",
            "limit exceeded",
            "traffic overload",
            "overloaded",
            "currently unavailable",
            "api key is revoked",
            "unverified email",
            "too long for the context",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "request overloaded with parameters", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn subscription_was_terminated_and_friends_wave136() {
        // Wave 136 batch A: the subscription-
        // was-terminated, organisation-
        // terminated, overdue-balance, billing-
        // problem, payment-method-failed, on-
        // hold, membership-cancelled, license-
        // expired, spending/service-suspended,
        // premium-required, and not-subscribed
        // account states stopped terminal on a
        // 400 envelope in the classifier too,
        // where the in-stream twin books 402;
        // they book the provider-scoped account
        // verdict as their subscription-
        // cancelled / organization-was-
        // terminated twins do. The quota,
        // pacing, overload, transient, auth,
        // permission, dead-model, and overflow
        // sentences book their candidate
        // verdicts likewise.
        let c = classifier(default_error_rules());
        for body in [
            "subscription was terminated",
            "subscription is suspended",
            "organisation was terminated",
            "overdue balance",
            "billing problem",
            "payment method failed",
            "account on hold",
            "membership cancelled",
            "license expired",
            "spending suspended",
            "service is suspended",
            "usage suspended",
            "premium required",
            "not subscribed",
            "paid users only",
            "request failed (code: subscription_was_terminated)",
            "request failed (code: premium_required)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "exceeding quota",
            "reached the rate limit",
            "provider busy",
            "connection was reset",
            "empty response",
            "malformed api key",
            "key is disabled",
            "not entitled",
            "verify your email",
            "model no longer exists",
            "context overflow",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "request overloaded with parameters", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn team_suspended_and_friends_wave137() {
        // Wave 137 batch A: the team-suspended,
        // organisation-was-suspended, outstanding-
        // payment, not-enough-credit, exhausted-
        // your-credits, top-up-your-balance,
        // payment-method-invalid, billing-declined,
        // payment-unsuccessful, failed-payment,
        // delinquent, overdrawn, budget-reached,
        // paid-account-required, not-a-subscriber,
        // and members/pro/premium/paid/enterprise-
        // only account states stopped terminal on
        // a 400 envelope in the classifier too,
        // where the in-stream twin books 402; they
        // book the provider-scoped account verdict
        // as their workspace-suspended / outstanding-
        // balance / payment-declined / paid-users-
        // only twins do. The quota, overload,
        // transient, auth, permission, dead-model,
        // and overflow sentences book their
        // candidate verdicts likewise.
        let c = classifier(default_error_rules());
        for body in [
            "team suspended",
            "organisation was suspended",
            "outstanding payment",
            "not enough credit",
            "exhausted your credits",
            "top up your balance",
            "payment method invalid",
            "billing declined",
            "payment unsuccessful",
            "failed payment",
            "account delinquent",
            "account overdrawn",
            "budget reached",
            "paid account required",
            "not a subscriber",
            "members only",
            "pro only",
            "premium only",
            "paid only",
            "enterprise only",
            "request failed (code: subscription_terminated)",
            "request failed (code: membership_suspended)",
            "request failed (code: license_expired)",
            "request failed (code: payment_method_failed)",
            "request failed (code: autopay_failed)",
            "request failed (code: spending_suspended)",
            "request failed (code: service_suspended)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota ran out",
            "overloaded servers",
            "inference overloaded",
            "failed to resolve",
            "empty reply",
            "generation failed",
            "credentials incorrect",
            "session terminated",
            "verify your identity",
            "complete verification",
            "no such endpoint",
            "context too large",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "request overloaded with parameters", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn workspace_was_disabled_and_friends_wave138() {
        // Wave 138 batch A: the workspace-was-disabled,
        // tenant-is-suspended, membership-required,
        // outstanding-charges, recharge-account,
        // purchase-credits, budget-is-exhausted,
        // auto-pay-failed, organisation-closed, only-
        // on-premium, feature-requires-paid, payment-
        // method-is-invalid, and subscription-lapsed
        // account states stopped terminal on a 400
        // envelope in the classifier too, where the
        // in-stream twin books 402; they book the
        // provider-scoped account verdict as their
        // workspace-disabled / subscription-required /
        // outstanding-payment / top-up / budget-reached
        // / autopay-failed / organization-closed / only
        // on pro / feature requires pro / payment
        // method invalid / subscription-expired twins
        // do. The quota, pacing, overload, transient,
        // auth, permission, dead-model, and overflow
        // sentences book their candidate verdicts
        // likewise.
        let c = classifier(default_error_rules());
        for body in [
            "workspace was disabled",
            "tenant is suspended",
            "membership required",
            "outstanding charges",
            "recharge account",
            "purchase credits",
            "budget is exhausted",
            "auto-pay failed",
            "organisation closed",
            "only on premium",
            "feature requires paid",
            "payment method is invalid",
            "subscription lapsed",
            "request failed (code: workspace_closed)",
            "request failed (code: team_disabled)",
            "request failed (code: balance_too_low)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota is used up",
            "allowance ran out",
            "exceeded request rate",
            "no available servers",
            "queue overloaded",
            "invalid response",
            "failed to connect",
            "api key wrong",
            "session is invalid",
            "workspace not verified",
            "domain blocked",
            "model could not be found",
            "beyond context window",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "request overloaded with parameters", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn team_was_disabled_and_friends_wave139() {
        // Wave 139 batch A: the team-was-disabled,
        // tenant-was-suspended, workspace-has-been-
        // closed, membership-ended, deposit-required,
        // subscription-is-required, autopay-declined,
        // charges-failed, only-for-premium-users,
        // available-only-to-pro-users, and requires-
        // subscription account states stopped terminal
        // on a 400 envelope in the classifier too,
        // where the in-stream twin books 402; they book
        // the provider-scoped account verdict as their
        // workspace-was-disabled / subscription-ended /
        // top-up / subscription-required / autopay-
        // failed / charge-failed / only-for-pro-users /
        // available-only-on-pro / feature-requires-
        // subscription twins do. The quota, overload,
        // transient, auth, permission, dead-model, and
        // overflow sentences book their candidate
        // verdicts likewise.
        let c = classifier(default_error_rules());
        for body in [
            "team was disabled",
            "team has been disabled",
            "tenant was suspended",
            "workspace has been closed",
            "membership ended",
            "deposit required",
            "subscription is required",
            "autopay declined",
            "charges failed",
            "only for premium users",
            "available only to pro users",
            "requires subscription",
            "request failed (code: team_was_disabled)",
            "request failed (code: membership_ended)",
            "request failed (code: deposit_required)",
            "request failed (code: requires_subscription)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota empty",
            "capacity is full",
            "nodes busy",
            "gpu unavailable",
            "no response",
            "malformed completion",
            "api key rejected",
            "sign-in failed",
            "feature disabled",
            "permission missing",
            "model not available to you",
            "no deployment",
            "context window is full",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "request overloaded with parameters", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn tenant_has_been_disabled_and_friends_wave140() {
        // Wave 140 batch A: the tenant-has-been-
        // disabled, project-was-closed, team-is-
        // closed, deposit-is-required, only-
        // available-to-premium-users, requires-
        // active-subscription, charges-were-declined,
        // subscription-past-due, billing-method-
        // required, inactive-subscription, no-active-
        // plan, and no-membership account states
        // stopped terminal on a 400 envelope in the
        // classifier too, where the in-stream twin
        // books 402; they book the provider-scoped
        // account verdict as their team-was-disabled /
        // workspace-has-been-closed / deposit-required
        // twins do. The quota, overload, transient,
        // auth, permission, dead-model, and overflow
        // sentences book their candidate verdicts
        // likewise.
        let c = classifier(default_error_rules());
        for body in [
            "tenant has been disabled",
            "project was closed",
            "team is closed",
            "deposit is required",
            "only available to premium users",
            "requires active subscription",
            "charges were declined",
            "subscription past due",
            "billing method required",
            "inactive subscription",
            "no active plan",
            "no membership",
            "request failed (code: tenant_has_been_disabled)",
            "request failed (code: team_is_closed)",
            "request failed (code: inactive_subscription)",
            "request failed (code: no_membership)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota fully used",
            "usage empty",
            "nodes unavailable",
            "capacity exhausted",
            "completion empty",
            "malformed output",
            "api key was rejected",
            "no credentials",
            "unavailable for you",
            "permission is missing",
            "model not available for you",
            "deployment does not exist",
            "context window exceeded",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "request overloaded with parameters", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn workspace_locked_and_friends_wave141() {
        // Wave 141 batch A: the workspace-locked,
        // team-blocked, tenant-banned, project-
        // terminated, subscription-terminated, plan-
        // canceled, upgrade-to-a-paid-plan,
        // subscription-needed, no-paid-plan,
        // unsubscribed, no-active-membership, and
        // account-paused account states stopped
        // terminal on a 400 envelope in the
        // classifier too, where the in-stream twin
        // books 402; they book the provider-scoped
        // account verdict as their account-locked /
        // workspace-blocked / subscription-cancelled
        // twins do. The quota, overload, transient,
        // auth, permission, dead-model, and overflow
        // sentences book their candidate verdicts
        // likewise.
        let c = classifier(default_error_rules());
        for body in [
            "workspace locked",
            "team blocked",
            "tenant banned",
            "project terminated",
            "subscription terminated",
            "plan canceled",
            "upgrade to a paid plan",
            "subscription needed",
            "no paid plan",
            "unsubscribed",
            "no active membership",
            "account paused",
            "request failed (code: workspace_locked)",
            "request failed (code: team_blocked)",
            "request failed (code: unsubscribed)",
            "request failed (code: no_paid_plan)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota consumed",
            "all quota used",
            "in-flight limit reached",
            "servers unavailable",
            "hosts full",
            "blank output",
            "garbled completion",
            "token not recognized",
            "entitlement required",
            "model not recognized",
            "deployment retired",
            "context is full",
            "context limit reached",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "request overloaded with parameters", 0),
            Outcome::ClientError { .. }
        ));
    }
    #[test]
    fn account_is_paused_and_friends_wave142() {
        // Wave 142 batch A: the account-is-paused,
        // subscription-frozen, card-invalid, usage-
        // exhausted, engines-unavailable, blank-
        // content, key-missing, permission-
        // insufficient, deployment-deleted, and
        // context-full forms stopped terminal on a
        // 400 envelope in the classifier too, and
        // hyphen/dotted typed codes matched no
        // account/quota needle there, where the
        // in-stream twin books the verdict; they
        // book their candidate/provider verdicts as
        // their twins do.
        let c = classifier(default_error_rules());
        for body in [
            "account is paused",
            "subscription frozen",
            "card invalid",
            "organisation is blocked",
            "request failed (code: workspace-locked)",
            "request failed (code: account.suspended)",
            "request failed (code: workspace_blocked)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "usage exhausted",
            "engines unavailable",
            "blank content",
            "key missing",
            "permission insufficient",
            "deployment deleted",
            "context full",
            "request failed (code: quota-consumed)",
            "request failed (code: servers-unavailable)",
            "request failed (code: missing-permission)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "quota parameter must be positive", 0),
            Outcome::ClientError { .. }
        ));
    }
    #[test]
    fn membership_blocked_and_friends_wave143() {
        // Wave 143 batch A: membership blocked/banned
        // booked the permission failover verdict on the
        // `ip blocked` substring, and the account-
        // revoked, payment-rejected, quota-hit, server-
        // full, response-truncated, revoked-key,
        // license-required, and endpoint-unknown forms
        // stopped terminal on a 400 envelope in the
        // classifier too, where the in-stream twin
        // books the verdict; they book their candidate/
        // provider verdicts as their twins do.
        let c = classifier(default_error_rules());
        for body in [
            "membership blocked",
            "membership banned",
            "account revoked",
            "workspace blacklisted",
            "payment rejected",
            "balance zero",
            "request failed (code: membership_blocked)",
            "request failed (code: account-revoked)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota hit",
            "server full",
            "node unavailable",
            "response truncated",
            "revoked key",
            "endpoint unknown",
            "blocked by policy",
            "request failed (code: quota_hit)",
            "request failed (code: server_full)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "membership parameter is invalid", 0),
            Outcome::ClientError { .. }
        ));
    }
    #[test]
    fn turnkey_disabled_and_friends_wave144() {
        // Wave 144 batch A: `turnkey disabled` booked
        // the auth failover verdict on the `key
        // disabled` substring, and the company-
        // suspended, license-expired, access-
        // suspended, quota-has-been-hit, overloaded-
        // server, backend-unavailable, temporary-
        // outage, secret-expired, admin-only,
        // model-sunset, and context-window-limit-
        // exceeded forms stopped terminal on a 400
        // envelope in the classifier too, where the
        // in-stream twin books the verdict; they book
        // their candidate/provider verdicts as their
        // twins do.
        let c = classifier(default_error_rules());
        for body in [
            "company suspended",
            "license expired",
            "access suspended",
            "subscription ended",
            "account put on hold",
            "purchase declined",
            "suspended account",
            "request failed (code: company_suspended)",
            "request failed (code: license-expired)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota has been hit",
            "overloaded server",
            "backend unavailable",
            "temporary outage",
            "secret expired",
            "admin only",
            "model sunset",
            "guardrail triggered",
            "request failed (code: quota_has_been_hit)",
            "request failed (code: overloaded_server)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "context window limit exceeded", 0),
            Outcome::ContextOverflow { .. }
        ));
        assert!(matches!(
            c.classify(400, "turnkey disabled", 0),
            Outcome::ClientError { .. }
        ));
        assert!(matches!(
            c.classify(400, "invalid model parameter", 0),
            Outcome::ClientError { .. }
        ));
    }

    #[test]
    fn retrial_ended_and_friends_wave145() {
        // Wave 145 batch A: `retrial ended` booked
        // the account verdict on the `trial ended`
        // substring in the classifier too, and the
        // client-suspended, account-barred, hourly-
        // cap-reached, platform-busy, broken-
        // connection, jwt-expired, scope-
        // insufficient, model-retired, and
        // message-tokens-exceeded forms stopped
        // terminal on a 400 envelope where the
        // in-stream twin books the verdict; they
        // book their candidate/provider verdicts as
        // their twins do.
        let c = classifier(default_error_rules());
        for body in [
            "client suspended",
            "merchant deactivated",
            "account barred",
            "workspace permanently suspended",
            "failed charge",
            "debt collection",
            "request failed (code: client_suspended)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "hourly cap reached",
            "platform busy",
            "overloaded node",
            "broken connection",
            "jwt expired",
            "scope insufficient",
            "model retired",
            "jailbreak attempt",
            "request failed (code: hourly_cap_reached)",
            "request failed (code: model_retired)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        assert!(matches!(
            c.classify(400, "message tokens exceeded", 0),
            Outcome::ContextOverflow { .. }
        ));
        for body in [
            "retrial ended",
            "steam suspended",
            "invalid model parameter",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }

    #[test]
    fn company_has_been_suspended_and_friends_wave146() {
        // Wave 146 batch A: the has-been/was account
        // container states, the subscriber/vendor/
        // seller/business containers, and the
        // nonpayment payment forms stopped terminal
        // on a 400 envelope in the classifier too,
        // where the in-stream twin books the account
        // verdict; they book the provider verdict as
        // their twins do. The daily-quota, per-model-
        // quota, shard-overloaded, service-
        // unavailable, jwt-invalid, privilege-
        // required, model-not-loaded, and explicit-
        // content forms book their candidate verdicts.
        let c = classifier(default_error_rules());
        for body in [
            "company has been suspended",
            "account was barred",
            "subscriber suspended",
            "vendor terminated",
            "business closed",
            "subscription was cancelled",
            "nonpayment",
            "cost cap reached",
            "request failed (code: subscriber_suspended)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
            assert!(
                fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "daily quota exceeded",
            "per-model quota exceeded",
            "shard overloaded",
            "planned maintenance",
            "database unavailable",
            "jwt invalid",
            "privilege required",
            "model not loaded",
            "explicit content",
            "request failed (code: daily_quota_exceeded)",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        // A stated per-model quota cools the one
        // model, never the provider.
        let outcome = c.classify(400, "per-model quota exceeded", 0);
        assert_eq!(fb(&outcome).scope, CooldownScope::Model, "{outcome:?}");
        assert!(matches!(
            c.classify(400, "max tokens exceeded", 0),
            Outcome::ContextOverflow { .. }
        ));
        assert!(matches!(
            c.classify(400, "history limit exceeded", 0),
            Outcome::ContextOverflow { .. }
        ));
        for body in [
            "retrial ended",
            "steam suspended",
            "businessman suspended",
            "account was not suspended",
            "model deprecated",
            "invalid model parameter",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }

    #[test]
    fn account_is_currently_suspended_and_friends_wave151() {
        // Wave 151 batch A: the copula/status account
        // states matched no default text needle, so a
        // 400 envelope stopped terminal and a 401/403/
        // 429/5xx envelope booked generic auth/pacing
        // at model scope, where their bare needle twins
        // book the provider-scope account verdict and
        // engage the sibling skip. The allowance
        // ran-out/gone forms scope to the provider as
        // allowance exhausted does.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account is currently suspended",
                "workspace remains blocked",
                "subscription status: cancelled",
                "account holder suspended",
                "subscription blacklisted",
                "membership deleted",
                "account quarantined",
                "request failed (code: account_suspended)",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "ran out of allowance",
            "out of allowance",
            "allowance is gone",
        ] {
            let outcome = c.classify(400, body, 0);
            assert_eq!(
                fb(&outcome).scope,
                CooldownScope::Provider,
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "zero quota remaining",
            "back off",
            "no such api key",
            "scope missing",
            "busy try again",
            "eof occurred",
            "model end of life",
            "context length is exceeded",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_)
                        | Outcome::FailoverNoCooldown { .. }
                        | Outcome::ContextOverflow { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "account is not suspended",
            "steam suspended",
            "businessman suspended",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        // An operator text rule still wins over the
        // account-state verdict.
        let operator = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Text("currently suspended".into()),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(5_000),
            failover_without_cooldown: false,
        }]);
        let outcome = operator.classify(403, "account is currently suspended", 0);
        assert_eq!(
            fb(&outcome).cooldown,
            Some(Duration::from_secs(5)),
            "{outcome:?}"
        );
    }

    #[test]
    fn account_is_presently_suspended_and_friends_wave152() {
        // Wave 152 batch A: the adverb/punctuation
        // account states, the consumed/gone credit and
        // allowance forms, and the key-state forms
        // matched no default text needle, so a 400
        // envelope stopped terminal and a 401/403/429/
        // 5xx envelope booked generic auth/pacing at
        // model scope, where their bare needle twins
        // book the provider-scope account verdict and
        // engage the sibling skip. A dead key stated in
        // the same bridges fails over without cooling.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account is presently suspended",
                "account is still suspended",
                "accounts are suspended",
                "account: suspended",
                "account deactivation",
                "plan has lapsed",
                "access has been revoked",
                "credits are gone",
                "budget depleted",
                "allowance consumed",
                "free tier gone",
                "used up all credits",
                "request failed (code: account_lapsed)",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "api key is currently disabled",
            "api key status: revoked",
            "credentials are suspended",
            "quota completely used",
            "cap exhausted",
            "too much concurrency",
            "capacity exceeded",
            "timestamp expired",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "account is not currently suspended",
            "account is still active",
            "quota field must be a positive integer",
            "upstream error",
            "service unavailable",
            "account is flagged",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        // An operator text rule still wins over the
        // account-state verdict.
        let operator = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Text("presently suspended".into()),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(5_000),
            failover_without_cooldown: false,
        }]);
        let outcome = operator.classify(403, "account is presently suspended", 0);
        assert_eq!(
            fb(&outcome).cooldown,
            Some(Duration::from_secs(5)),
            "{outcome:?}"
        );
    }

    #[test]
    fn account_colon_currently_suspended_and_friends_wave153() {
        // Wave 153 batch A: the punctuation-plus-adverb,
        // relative-clause, verb-first, noun-first, and
        // wallet/entitlement account forms, and the
        // allocation/no-allowance-left forms, matched no
        // default text needle, so a 400 envelope stopped
        // terminal and a 401/403/429/5xx envelope booked
        // generic auth/pacing at model scope, where their
        // bare needle twins book the provider-scope
        // account verdict and engage the sibling skip. A
        // dead key stated in the same forms fails over
        // without cooling the provider.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account: currently suspended",
                "account, which is suspended, cannot make requests",
                "account is in a state of suspension",
                "suspension of your account",
                "we suspended your account",
                "wallet is frozen",
                "entitlement is expired",
                "allocation exhausted",
                "no allowance left",
                "request failed (code: account_suspended)",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "api key: currently disabled",
            "api key is no longer valid",
            "we revoked your api key",
            "cap reached",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "account will be suspended",
            "account, which is not suspended, can make requests",
            "we never suspended your account",
            "upstream error",
            "service unavailable",
            "account is flagged",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        // An operator text rule still wins over the
        // account-state verdict.
        let operator = classifier(vec![ErrorRule {
            match_: ErrorRuleMatch::Text("currently suspended".into()),
            fallback: true,
            backoff: false,
            cooldown_ms: Some(5_000),
            failover_without_cooldown: false,
        }]);
        let outcome = operator.classify(403, "account: currently suspended", 0);
        assert_eq!(
            fb(&outcome).cooldown,
            Some(Duration::from_secs(5)),
            "{outcome:?}"
        );
    }

    #[test]
    fn account_pipe_suspended_and_friends_wave154() {
        // Wave 154 batch A: the pipe/markdown/stays/
        // licence-lapsed/remaining-none account forms
        // matched no default text needle, so a 400
        // envelope stopped terminal and a 401/403/429/
        // 5xx envelope booked generic auth/pacing at
        // model scope, where their bare needle twins
        // book the provider-scope account verdict and
        // engage the sibling skip. A dead key governed
        // by an account phrase (`key for your account
        // is disabled`) booked that provider verdict
        // instead of failing over past the one key.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account | suspended",
                "account stays suspended",
                "account continues to be suspended",
                "licence has lapsed",
                "credits remaining: none",
                "allowance remaining: none",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "api key | disabled",
            "api key is closed",
            "key for your account is disabled",
            "token for account is expired",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
            if let Outcome::Fallback(_) = outcome {
                assert_ne!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "account will stay suspended",
            "key for account is not suspended",
            "upstream error",
            "service unavailable",
            "account is flagged",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }

    #[test]
    fn account_associated_key_and_friends_wave155() {
        // Wave 155 batch A: the brace/newline account
        // bridges and the reverse governed statement
        // (`account for this key is suspended`) matched
        // no default text needle, so a 400 envelope
        // stopped terminal and a 401/403/429/5xx
        // envelope booked generic auth/pacing at model
        // scope, where their bare needle twins book
        // the provider-scope account verdict and engage
        // the sibling skip. A dead key governed by an
        // extended account phrase (`api key associated
        // with your account is disabled`) booked that
        // provider verdict instead of failing over past
        // the one key.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account {suspended}",
                "account\nis suspended",
                "account for this key is suspended",
                "account associated with this key is suspended",
                "nothing left in your allowance",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "api key associated with your account is disabled",
            "key on your account is revoked",
            "token issued for your account has expired",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
            if let Outcome::Fallback(_) = outcome {
                assert_ne!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "account for this key is not suspended",
            "upstream error",
            "service unavailable",
            "account is flagged",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }

    #[test]
    fn account_behind_key_and_friends_wave156() {
        // Wave 156 batch A: the account-behind/belongs-to
        // statement and the verb-first allowance/credits
        // forms matched no default text needle, so a 400
        // envelope stopped terminal and a 401/403/429/5xx
        // envelope booked generic auth/pacing at model
        // scope, where their bare twins book the
        // provider-scope account verdict and engage the
        // sibling skip. A dead key issued by its account
        // booked that provider verdict instead of failing
        // over past the one key, and a negated/lifted
        // account suspension booked it on a healthy
        // account.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account behind this key is suspended",
                "account to which this key belongs is suspended",
                "account of the api key is suspended",
                "allowance for this month is exhausted",
                "you used up your allowance",
                "used up all your credits",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "key issued by your account is revoked",
            "credential issued by your account is invalid",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
            if let Outcome::Fallback(_) = outcome {
                assert_ne!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "not an account suspension",
            "no account suspension",
            "account suspension lifted",
            "your account suspension has been lifted",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }

    #[test]
    fn owned_by_key_and_friends_wave157() {
        // Wave 157 batch A: the account-that-owns/holds
        // statement and the hit-allowance / spending-
        // limit forms matched no default text needle,
        // so a 400 envelope stopped terminal and a
        // 401/403/429/5xx envelope booked generic
        // auth/pacing at model scope, where their bare
        // twins book the provider-scope account verdict
        // and engage the sibling skip. A dead key
        // owned/under its account booked that provider
        // verdict instead of failing over past the one
        // key, and a negated quota statement booked a
        // verdict on a healthy account.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account that owns this key is suspended",
                "account holding this api key is suspended",
                "account that issued this key is suspended",
                "you hit your allowance",
                "you exceeded your spending limit",
                "out of budget",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "key owned by your account is revoked",
            "key under your account is revoked",
            "key that belongs to your account is revoked",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
            if let Outcome::Fallback(_) = outcome {
                assert_ne!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "you have not exceeded your quota",
            "not rate limited",
            "account_suspended: false",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }

    #[test]
    fn bound_mapped_key_and_friends_wave158() {
        // Wave 158 batch A: the account-bound/governing
        // statement and the no-token-allowance-left
        // form matched no default text needle, so a 400
        // envelope stopped terminal and a 401/403/429/
        // 5xx envelope booked generic auth/pacing at
        // model scope, where their bare twins book the
        // provider-scope account verdict and engage the
        // sibling skip. A dead key bound to its account
        // booked that provider verdict instead of
        // failing over past the one key, and a negated
        // machine code booked a verdict on a healthy
        // account.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account bound to this key is suspended",
                "account governing this key is suspended",
                "account assigned to this key is suspended",
                "no token allowance left",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "key bound to your account is revoked",
            "key mapped to your account is revoked",
            "key generated by your account is revoked",
            "key from your account is revoked",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
            if let Outcome::Fallback(_) = outcome {
                assert_ne!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "request failed (code: quota_not_exceeded)",
            "request failed (code: rate_limit_not_exceeded)",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }
    #[test]
    fn allocated_administered_key_and_friends_wave159() {
        // Wave 159 batch A: the account-administering /
        // responsible-for statement and the out-of-your-
        // token-allowance / no-more-allowance forms
        // matched no default text needle, so a 400
        // envelope stopped terminal and a 401/403/429/
        // 5xx envelope booked generic auth/pacing at
        // model scope, where their bare twins book the
        // provider-scope account verdict and engage the
        // sibling skip. A dead key allocated to or
        // administered by its account booked that
        // provider verdict instead of failing over past
        // the one key.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account administering this key is suspended",
                "account responsible for this key is suspended",
                "out of your token allowance",
                "no more allowance",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "key allocated to your account is revoked",
            "key administered by your account is revoked",
            "key managed by your account is revoked",
            "key controlled by your account is revoked",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
            if let Outcome::Fallback(_) = outcome {
                assert_ne!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "request failed (code: quota_not_exceeded)",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }
    #[test]
    fn registered_configured_key_and_friends_wave160() {
        // Wave 160 batch A: the account-registering
        // statement and the allowance-at-zero form
        // matched no default text needle, so a 400
        // envelope stopped terminal and a 401/403/429/
        // 5xx envelope booked generic auth/pacing at
        // model scope, where their bare twins book the
        // provider-scope account verdict and engage the
        // sibling skip. A dead key registered by its
        // account booked that provider verdict instead
        // of failing over past the one key. A negated
        // quota verdict states nothing.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account registering this key is suspended",
                "account in possession of this key is suspended",
                "allowance at zero",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "key registered by your account is revoked",
            "key configured by your account is revoked",
            "key hosted by your account is revoked",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
            if let Outcome::Fallback(_) = outcome {
                assert_ne!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "quota exceeded: no",
            "account suspension has been reversed",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }
    #[test]
    fn paid_for_by_cancelled_suspension_and_friends_wave161() {
        // Wave 161 batch A: the account-who-registered
        // statement and the only-available-on-higher
        // form matched no default text needle, so a
        // 400 envelope stopped terminal and a 401/403/
        // 429/5xx envelope booked generic auth/pacing
        // at model scope, where their bare twins book
        // the provider-scope account verdict and engage
        // the sibling skip. A dead key paid for by its
        // account booked that provider verdict instead
        // of failing over past the one key. A cancelled
        // suspension states nothing.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "account who registered this key is suspended",
                "only available on higher plans",
                "available only on a paid plan",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "key paid for by your account is revoked",
            "key inside your account is revoked",
            "account's api key is revoked",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                matches!(
                    outcome,
                    Outcome::Fallback(_) | Outcome::FailoverNoCooldown { .. }
                ),
                "{body} -> {outcome:?}"
            );
            if let Outcome::Fallback(_) = outcome {
                assert_ne!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "account suspension has been cancelled",
            "restriction on your account has been removed",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
    }
    #[test]
    fn revoked_suspension_subscribers_and_friends_wave162() {
        // Wave 162 batch A: the available-only-to-
        // subscribers statement matched no default
        // text needle, so a 400 envelope stopped
        // terminal and a 401/403/429/5xx envelope
        // booked generic auth/pacing at model scope,
        // where its subscribers-only twin books the
        // provider-scope account verdict and engages
        // the sibling skip. A revoked suspension
        // states a healthy account and nothing; a
        // revoked account keeps its verdict.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "available only to subscribers",
                "only for subscribers",
                "allowance for your account is exhausted",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "account suspension has been revoked",
            "suspension of your account has been revoked",
            "account ban vacated",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "account has been revoked", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "revoked account keeps its verdict: {outcome:?}"
        );
    }
    #[test]
    fn other_account_enterprise_and_friends_wave163() {
        // Wave 163 batch A: the enterprise/paid-users
        // audience and allowance-of-account statements
        // matched no default text needle, so a 400
        // envelope stopped terminal and a 401/403/429/
        // 5xx envelope booked generic auth/pacing at
        // model scope, where their subscribers-only
        // twin books the provider-scope account
        // verdict and engages the sibling skip. A
        // verdict stated for another account states
        // nothing on this candidate; your own account
        // keeps its verdict.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "available only to enterprise customers",
                "restricted to paid users",
                "allowance of your account is exhausted",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "another account is suspended",
            "credits exhausted for another account",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn paying_customers_payments_disabled_and_friends_wave164() {
        // Wave 164 batch A: the paying-customers /
        // business-plan audience and payments-
        // disabled / recharge-failed statements
        // matched no default text needle, so a 400
        // envelope stopped terminal and a 401/403/
        // 429/5xx envelope booked generic auth/
        // pacing at model scope, where their paid-
        // users / billing-disabled twins book the
        // provider-scope account verdict and engage
        // the sibling skip. A verdict stated for
        // other people states nothing on this
        // candidate; your own account keeps its
        // verdict.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "only for paying customers",
                "enterprise clients only",
                "requires a business plan",
                "payments are disabled",
                "auto-recharge failed",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "other people's accounts are suspended",
            "other accounts' credits are exhausted",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn professional_plan_payment_not_processed_and_friends_wave165() {
        // Wave 165 batch A: the premium/professional
        // audience and plan and payment-could-not-be-
        // processed statements matched no default text
        // needle, so a 400 envelope stopped terminal
        // and a 401/403/429/5xx envelope booked generic
        // auth/pacing at model scope, where their
        // paying-customers / payment-failed twins book
        // the provider-scope account verdict and engage
        // the sibling skip. A verdict stated for other
        // developers or a separate account, and a
        // dropped suspension, state nothing on this
        // candidate; your own account keeps its verdict.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "only for premium members",
                "requires a professional plan",
                "payment could not be processed",
                "unable to charge your card",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "other developers' accounts are suspended",
            "a separate account is suspended",
            "account suspension has been dropped",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn team_audience_payment_not_processed_and_friends_wave166() {
        // Wave 166 batch A: the team/organization
        // audience and payment-was-not-processed
        // statements matched no default text needle,
        // so a 400 envelope stopped terminal and a
        // 401/403/429/5xx envelope booked generic
        // auth/pacing at model scope, where their
        // business-accounts-only / payment-failed
        // twins book the provider-scope account
        // verdict and engage the sibling skip. A
        // verdict stated for other companies, a
        // reinstated account, and a none tail state
        // nothing on this candidate; your own account
        // keeps its verdict.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "team accounts only",
                "organization accounts only",
                "payment was not processed",
                "unable to process payment",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "other companies' accounts are suspended",
            "suspended account reinstated",
            "quota_exceeded: none",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn verified_audience_failed_to_process_and_friends_wave167() {
        // Wave 167 batch A: the verified/registered
        // audience and failed-to-process-payment
        // statements matched no default text needle,
        // so a 400 envelope stopped terminal and a
        // 401/403/429/5xx envelope booked generic
        // auth/pacing at model scope, where their
        // premium-accounts-only / unable-to-process-
        // payment twins book the provider-scope
        // account verdict and engage the sibling
        // skip. A verdict stated for other suppliers,
        // a reactivated account, and an na tail state
        // nothing on this candidate; your own account
        // keeps its verdict.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "verified accounts only",
                "registered users only",
                "failed to process payment",
                "unable to process your card",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "other suppliers' accounts are suspended",
            "suspended account reactivated",
            "quota_exceeded: na",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn selected_audience_failed_to_charge_and_friends_wave168() {
        // Wave 168 batch A: the selected-accounts-only
        // audience, the failed-to-charge-payment-
        // method / failed-to-renew-subscription
        // billing forms, and the credits-for-today
        // quota form matched no default text needle,
        // so a 400 envelope stopped terminal and a
        // 401/403/429/5xx envelope booked generic
        // auth/pacing at model scope, where their
        // verified-accounts-only / unable-to-charge-
        // your-payment-method twins book the
        // provider-scope account verdict and engage
        // the sibling skip. A verdict stated for
        // other clinics, a recovered account, and an
        // ok tail state nothing on this candidate;
        // your own account keeps its verdict, as do
        // other-reasons and other-violations.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "selected accounts only",
                "staff only",
                "failed to charge your payment method",
                "failed to renew your subscription",
                "credits for today are gone",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "other clinics' accounts are suspended",
            "credits exhausted for other clinics",
            "suspended account recovered",
            "quota_exceeded: ok",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn subscriber_audience_processing_billing_and_friends_wave169() {
        // Wave 169 batch A: the subscriber-accounts-only
        // audience, the payment-processing-failed
        // billing form, and the upgrade-account gate
        // booked the permission verdict or matched no
        // default text needle, so a 400 envelope
        // stopped terminal and a 401/403/429/5xx
        // envelope booked generic auth/pacing at
        // model scope, where their subscribers-
        // only / payment-failed twins book the
        // provider-scope account verdict and engage
        // the sibling skip. A verdict stated by other
        // clinics, a released account, a now-active
        // account, and a lifted tail state nothing on
        // this candidate; your own account keeps its
        // verdict, as do other-violations and the
        // by-count quota form.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "subscriber accounts only",
                "payment processing failed",
                "upgrade your account",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "credits exhausted by other clinics",
            "suspended accounts of other clinics",
            "suspended account released",
            "account was suspended but is now active",
            "account_suspended: lifted",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
    }
    #[test]
    fn member_audience_seat_limit_and_friends_wave170() {
        // Wave 170 batch A: the member-accounts-only
        // audience and the seat-limit-reached form
        // matched no default text needle, so a 400
        // envelope stopped terminal and a 401/403/
        // 429/5xx envelope booked generic auth/pacing
        // at model scope, where their members-only /
        // seat-limit-exceeded twins book the provider-
        // scope account verdict and engage the sibling
        // skip. A verdict stated from other clinics,
        // a now-restored account, and a restored tail
        // state nothing on this candidate; your own
        // account keeps its verdict, as do other-
        // grounds and the on-your-account quota form.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in ["member accounts only", "seat limit reached"] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "credits exhausted from other clinics",
            "quota exceeded on another account",
            "suspended account now restored",
            "cancelled subscription reactivated",
            "account_suspended: restored",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn member_only_account_holders_maximum_seats_and_friends_wave171() {
        // Wave 171 batch A: the member-only-access
        // and account-holders-only audiences and the
        // maximum-seats-reached form matched no
        // default text needle, so a 400 envelope
        // stopped terminal and a 401/403/429/5xx
        // envelope booked generic auth/pacing at
        // model scope, where their members-only /
        // seat-limit-reached twins book the provider-
        // scope account verdict and engage the sibling
        // skip. A verdict stated via another account,
        // under someone's possessive, and a now-enabled
        // account state nothing on this candidate;
        // your own account keeps its verdict, as does
        // the via-other-means quota form.
        let c = classifier(default_error_rules());
        for status in [400, 401, 403, 404, 429, 503] {
            for body in [
                "member-only access",
                "account holders only",
                "maximum seats reached",
            ] {
                let outcome = c.classify(status, body, 0);
                assert_eq!(
                    fb(&outcome).scope,
                    CooldownScope::Provider,
                    "{status} {body} -> {outcome:?}"
                );
                assert!(
                    fb(&outcome).cooldown.is_some_and(|d| d.as_secs() >= 600),
                    "{status} {body} -> {outcome:?}"
                );
            }
        }
        for body in [
            "quota exceeded via another account",
            "someone's account is suspended",
            "disabled account now enabled",
            "account_suspended: enabled",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn permission_cancelled_device_limit_and_friends_wave172() {
        // Wave 172 batch A: the permission-cancelled
        // and device-limit-reached forms matched no
        // default text needle, so a 400 envelope
        // stopped terminal where their permission-
        // revoked / seat-limit-reached twins book
        // their verdict. A verdict stated at another
        // workspace, under anybody else's possessive,
        // and a now-valid account state nothing on
        // this candidate; your own account keeps its
        // verdict, as does the at-other-times quota
        // form.
        let c = classifier(default_error_rules());
        for body in [
            "permission cancelled",
            "privileges suspended",
            "role removed",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                !matches!(outcome, Outcome::ClientError { .. }),
                "{body} -> {outcome:?}"
            );
        }
        let outcome = c.classify(400, "device limit reached", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "device limit reached -> {outcome:?}"
        );
        for body in [
            "quota exceeded at another workspace",
            "anybody else's account is suspended",
            "suspended account now valid",
            "account_suspended: cured",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
        let outcome = c.classify(400, "quota exceeded at other times", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "at other times keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn seat_removed_deprovisioned_and_friends_wave173() {
        // Wave 173 batch A: the seat-removed and
        // removed-from-workspace forms matched no
        // default text needle, so a 400 envelope
        // stopped terminal where their role-removed
        // twin books its verdict. A verdict stated
        // inside another workspace, under a
        // colleague's possessive, and a formerly
        // suspended account state nothing on this
        // candidate; your own account keeps its
        // verdict, as does the except-another quota
        // form.
        let c = classifier(default_error_rules());
        for body in [
            "seat removed",
            "removed from the workspace",
            "account deprovisioned",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                !matches!(outcome, Outcome::ClientError { .. }),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "quota exceeded inside another workspace",
            "a colleague's account is suspended",
            "formerly suspended account",
            "account_suspended: freed",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
        let outcome = c.classify(400, "quota exceeded except another account", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "except another keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn seat_deactivated_friend_possessive_and_friends_wave174() {
        // Wave 174 batch A: the seat-deactivated,
        // removed-from-this-organization, and
        // not-part-of forms matched no default text
        // needle, so a 400 envelope stopped terminal
        // where their seat-removed twin books its
        // verdict. A verdict under a friend's or an
        // indefinite possessive and an account
        // suspended but pardoned state nothing on
        // this candidate; your own account and a
        // day's quota keep their verdicts, and seat
        // suspended stays deferred.
        let c = classifier(default_error_rules());
        for body in [
            "seat deactivated",
            "your seat has been deactivated",
            "removed from this organization",
            "removed from the group",
            "banned from the workspace",
            "not part of this organization",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                !matches!(outcome, Outcome::ClientError { .. }),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "a friend's account is suspended",
            "a clinic's account is suspended",
            "account suspended but pardoned",
            "account was suspended; it has been restored",
            "seat suspended",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
        let outcome = c.classify(400, "a day's quota exceeded", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "a day's quota keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn seat_terminated_pronoun_possessive_and_friends_wave175() {
        // Wave 175 batch A: the seat-terminated and
        // no-longer-a-member forms matched no
        // default text needle, so a 400 envelope
        // stopped terminal where their seat-
        // cancelled / not-a-member twins book their
        // verdict. A verdict under a his/her/their
        // pronoun possessive, an indefinite
        // quantifier, or a bare possessive and an
        // account suspended but lifted state
        // nothing on this candidate; your own
        // account and all accounts keep their
        // verdicts, and seat suspended stays
        // deferred.
        let c = classifier(default_error_rules());
        for body in [
            "seat terminated",
            "your seat was terminated",
            "no longer a member of this workspace",
            "no longer part of this workspace",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                !matches!(outcome, Outcome::ClientError { .. }),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "his account is suspended",
            "their account is suspended",
            "some accounts are suspended",
            "spouse's account is suspended",
            "account suspended but lifted",
            "account suspended. it has been restored",
            "seat suspended",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
        let outcome = c.classify(400, "all accounts are suspended", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "all accounts keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn access_ended_partitive_distal_and_friends_wave176() {
        // Wave 176 batch A: the access-ended and
        // no-longer-have-access forms and the
        // you-are subject matched no default text
        // needle, so a 400 envelope stopped terminal
        // where their access-revoked / user-is twins
        // book their verdict. A verdict under a
        // pronoun-own, that-distal, or partitive
        // subset and an account suspended but
        // currently active state nothing on this
        // candidate; your own account and all of
        // your accounts keep their verdicts, and
        // seat suspended stays deferred.
        let c = classifier(default_error_rules());
        for body in [
            "access ended",
            "your access has ended",
            "you no longer have access to this workspace",
            "you are suspended",
            "you have been banned",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                !matches!(outcome, Outcome::ClientError { .. }),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "his own account is suspended",
            "that account is suspended",
            "some of the accounts are suspended",
            "one of your accounts is suspended",
            "account suspended but currently active",
            "account suspended. service restored",
            "seat suspended",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "your own account is suspended", 0);
        assert_eq!(
            fb(&outcome).scope,
            CooldownScope::Provider,
            "own account keeps its verdict: {outcome:?}"
        );
        let outcome = c.classify(400, "all of your accounts are suspended", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "all of your accounts keeps its verdict: {outcome:?}"
        );
    }

    #[test]
    fn lost_access_numeric_indefinite_and_friends_wave177() {
        // Wave 177 batch A: the lost-access forms and
        // the you-are-terminated / you're-suspended
        // subjects matched no default text needle, so
        // a 400 envelope stopped terminal where their
        // access-ended / you-are-suspended twins book
        // their verdict. A verdict under a numeric
        // subset, an indefinite subject, a the-other
        // governor, or an account suspended but paid
        // and a quota exceeded but reset state
        // nothing on this candidate; most accounts
        // and quota renewed keep their verdicts, and
        // seat suspended stays deferred.
        let c = classifier(default_error_rules());
        for body in [
            "you lost access",
            "lost access to this workspace",
            "access lost",
            "you are terminated",
            "you're suspended",
            "you got banned",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                !matches!(outcome, Outcome::ClientError { .. }),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "two accounts are suspended",
            "an account is suspended",
            "a handful of accounts are suspended",
            "quota exceeded for the other account",
            "account suspended but paid",
            "quota exceeded but reset",
            "seat suspended",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "most accounts are suspended", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "most accounts keeps its verdict: {outcome:?}"
        );
        let outcome = c.classify(400, "quota exceeded but renewed", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "quota renewed keeps its verdict: {outcome:?}"
        );
    }
    #[test]
    fn plenty_credits_added_role_and_friends_wave178() {
        // Wave 178 batch A: the role-does-not-permit
        // and all-keys-revoked forms matched no
        // default text needle, so a 400 envelope
        // stopped terminal where their plan-does-not-
        // allow / api-keys-revoked twins book their
        // verdict. A verdict under a plenty/fraction
        // partitive, a some-other governor, or a
        // quota exceeded but credits added states
        // nothing on this candidate; most accounts
        // and quota renewed keep their verdicts, and
        // seat suspended stays deferred.
        let c = classifier(default_error_rules());
        for body in [
            "your role does not permit this",
            "all keys were revoked",
            "all tokens were revoked",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                !matches!(outcome, Outcome::ClientError { .. }),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "plenty of accounts are suspended",
            "a third of the accounts are suspended",
            "quota exceeded for some other account",
            "quota exceeded but credits added",
            "account suspended but no longer",
            "seat suspended",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "most accounts are suspended", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "most accounts keeps its verdict: {outcome:?}"
        );
        let outcome = c.classify(400, "quota exceeded but renewed", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "quota renewed keeps its verdict: {outcome:?}"
        );
    }
    #[test]
    fn loads_distinct_credit_added_and_friends_wave179() {
        // Wave 179 batch A: the level-does-not-allow
        // and all-secrets-revoked forms matched no
        // default text needle, so a 400 envelope
        // stopped terminal where their role-does-not-
        // permit / keys-revoked twins book their
        // verdict. A verdict under a loads/fraction
        // partitive, a distinct governor, or a quota
        // exceeded but credit added states nothing
        // on this candidate; most accounts and quota
        // renewed keep their verdicts, and seat
        // suspended stays deferred.
        let c = classifier(default_error_rules());
        for body in ["your level does not allow this", "all secrets were revoked"] {
            let outcome = c.classify(400, body, 0);
            assert!(
                !matches!(outcome, Outcome::ClientError { .. }),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "loads of accounts are suspended",
            "a fraction of accounts are suspended",
            "quota exceeded for a distinct account",
            "quota exceeded but credit added",
            "account suspended but not anymore",
            "some credentials were revoked",
            "seat suspended",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "most accounts are suspended", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "most accounts keeps its verdict: {outcome:?}"
        );
        let outcome = c.classify(400, "quota exceeded but renewed", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "quota renewed keeps its verdict: {outcome:?}"
        );
    }
    #[test]
    fn minority_slice_penalty_removed_and_friends_wave180() {
        // Wave 180 batch A: the plan-level-too-low
        // and role-lacks-permission forms matched no
        // default text needle, so a 400 envelope
        // stopped terminal where their access-level-
        // insufficient twin books its verdict. A
        // verdict under a the-minority/slice/under-
        // half partitive, a penalty-removed revival,
        // or a top-up-applied quota revival states
        // nothing on this candidate; a majority and
        // quota-reset keep their verdicts, and seat
        // suspended stays deferred.
        let c = classifier(default_error_rules());
        for body in [
            "your plan level is too low",
            "role lacks the required permission",
        ] {
            let outcome = c.classify(400, body, 0);
            assert!(
                !matches!(outcome, Outcome::ClientError { .. }),
                "{body} -> {outcome:?}"
            );
        }
        for body in [
            "the minority of accounts are suspended",
            "a slice of accounts are suspended",
            "less than half of accounts are suspended",
            "account suspended but restriction removed",
            "account suspended; account restored",
            "quota exceeded but top-up applied",
            "seat suspended",
            "upstream error",
            "service unavailable",
        ] {
            assert!(
                matches!(c.classify(400, body, 0), Outcome::ClientError { .. }),
                "{body}"
            );
        }
        let outcome = c.classify(400, "a majority of accounts are suspended", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "majority keeps its verdict: {outcome:?}"
        );
        let outcome = c.classify(400, "quota exceeded but quota reset", 0);
        assert!(
            !matches!(outcome, Outcome::ClientError { .. }),
            "quota reset keeps its verdict: {outcome:?}"
        );
    }
}
