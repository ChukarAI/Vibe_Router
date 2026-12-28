//! Classification vocabulary: how an upstream failure is interpreted.
//!
//! The *rules* are config (`vibe-router-config` builds a [`ErrorClassifier`] from the
//! TOML table); the *decision shape* is core vocabulary so `vibe-router-routing` can
//! consume a classifier without depending on the config crate.
//!
//! A classifier returns an [`Outcome`] directly: for a fallback that is an
//! [`Outcome::Fallback`] carrying the cooldown and backoff level the rules
//! decided, so the routing loop hands one value to health accounting with no
//! intermediate representation to keep in sync.

use std::time::Duration;

use crate::{Fallback, Outcome};

/// Attempts and delay for retrying the *same* candidate before giving up on
/// it and falling over. Kept separate from [`Outcome`] because retry is a
/// per-candidate concern decided by a different table than failover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryHint {
    pub attempts: u32,
    pub delay: Duration,
}

/// Classifies upstream failures and knows the same-candidate retry policy.
///
/// Implementations must be pure (no I/O, no state) so the routing loop stays
/// deterministic and the classifier is trivially testable.
pub trait ErrorClassifier: Send + Sync {
    /// Decide from HTTP status + error text, given the candidate's current
    /// exponential-backoff level.
    fn classify(&self, status: u16, body_text: &str, prev_level: u32) -> Outcome;

    /// Same-candidate retry policy for a status, if any.
    fn retry_for(&self, status: u16) -> Option<RetryHint>;

    /// [`Self::classify`] with the upstream's stated wait
    /// (`Retry-After` / in-stream `retry_after`) applied as a
    /// floor on a fallback verdict's cooldown: the candidate
    /// must not reopen before the wait the upstream stated,
    /// and a short stated wait must not under-cool below the
    /// rule verdict either (floor, never replacement). A
    /// non-fallback verdict (client error, failover without
    /// cooldown, context overflow) is the operator's stated
    /// policy and stands unchanged. Implementations with a
    /// configured cooldown ceiling override this to cap the
    /// floored cooldown at that ceiling; the default floors
    /// uncapped (health recording caps at its own bound).
    fn classify_with_retry_after(
        &self,
        status: u16,
        body_text: &str,
        prev_level: u32,
        retry_after: Option<Duration>,
    ) -> Outcome {
        floor_fallback_cooldown(
            self.classify(status, body_text, prev_level),
            retry_after,
            None,
        )
    }
}

/// Apply a stated wait as a floor on a fallback cooldown,
/// capped at `max_cooldown` when the classifier states one.
/// Shared by the trait default and the config classifier so
/// pre-stream (driver) and mid-stream (pump) verdicts floor
/// identically.
pub fn floor_fallback_cooldown(
    outcome: Outcome,
    retry_after: Option<Duration>,
    max_cooldown: Option<Duration>,
) -> Outcome {
    match (outcome, retry_after) {
        (Outcome::Fallback(mut fallback), Some(stated)) => {
            let floored = fallback.cooldown.unwrap_or(Duration::ZERO).max(stated);
            fallback.cooldown = Some(match max_cooldown {
                Some(cap) => floored.min(cap.max(Duration::from_millis(1))),
                None => floored,
            });
            Outcome::Fallback(fallback)
        }
        (other, _) => other,
    }
}

/// The wait an error message states in its own text
/// (wave 88 quota-failover): "retry in 19618 seconds",
/// "retry after 2 hours", "try again in 5 minutes".
/// Some upstreams state the quota window only there — no
/// `Retry-After` header, no `retry_after` field — and the
/// candidate then cooled only the short rule window,
/// reopened inside the stated wait, and burned failover
/// attempts on every request. Narrow phrase shapes only
/// (a retry verb, an optional softener, a number, a time
/// unit): "retry in 3 attempts" and a bare "5 minutes"
/// state no wait. Wave 91 batch A (L1): compound waits
/// sum ("1 hour 30 minutes", "1h30m", "1 hour, 30
/// minutes"), comma-grouped numbers read whole
/// ("1,000 seconds"), and a colon may separate the verb
/// from the wait ("retry after: 5 minutes"). The longest
/// stated wait wins; the result is capped at 7 days here
/// and at the operator's cooldown ceiling by the caller
/// that floors with it.
pub fn parse_stated_wait(text: &str) -> Option<Duration> {
    const VERBS: &[&str] = &[
        "retry in ",
        "retry in:",
        "retry after ",
        "retry after:",
        "retrying in ",
        "try again in ",
        "try again in:",
        "try again after ",
        "try again after:",
        "retry-after:",
        "retry_after:",
        // Wave 97 batch A: reset/availability/wait
        // phrasings stating the same window.
        "resets in ",
        "reset in ",
        "available again in ",
        "please wait ",
        "try again later in ",
        // Wave 98 batch A: the same window stated
        // with these verbs.
        "wait for ",
        "available in ",
        "try again within ",
        "retry within ",
        // Wave 99 batch A: the same window stated
        // with these verbs.
        "wait ",
        "available after ",
        "come back in ",
        "try in ",
        // Wave 102 batch A: the header/field spelling
        // stated in message text with a space or `=`
        // instead of a colon, and camelCase (the text
        // is lowercased before matching).
        "retry-after ",
        "retry-after=",
        "retry_after ",
        "retry_after=",
        "retryafter: ",
        "retryafter:",
        "retryafter ",
        "retryafter=",
        // Wave 103 batch A: reset/retry-later/
        // check-back/cooldown phrasings stating the
        // same window.
        "resets after ",
        "reset after ",
        "retry later in ",
        "check back in ",
        "come back after ",
        "available again after ",
        "cooldown for ",
        "cooling down for ",
        // Wave 108 batch A: back-off / retry-delay /
        // wait-time / cooldown message spellings.
        "back off for ",
        "backoff for ",
        "sleep for ",
        "retry_delay:",
        "retry_delay ",
        "retry-delay:",
        "retry-delay ",
        "retry delay ",
        "retry_after_seconds:",
        "retry-after-seconds:",
        "wait_time:",
        "wait time:",
        "cooldown:",
        "cooldown ",
        // Wave 109 batch A: throttled/blocked-for and
        // pause phrasings state the same window.
        "throttled for ",
        "rate limited for ",
        "blocked for ",
        "unavailable for ",
        "pause for ",
        // Wave 116 batch A: the negated-retry and
        // field-spelling forms state the same wait.
        "do not retry for ",
        "don't retry for ",
        "no retries for ",
        "retry_after_seconds=",
        "retry_after_seconds:",
        "retry_in_seconds:",
        "retry_in_seconds=",
        "wait_seconds:",
        "wait_seconds=",
        "cooldown_seconds:",
        "cooldown_seconds=",
        "retryafterseconds:",
        "retryafterseconds=",
        "backoff:",
        "back-off for ",
        // Wave 117 batch A: the retrying/try-later/
        // check-back/resubmit phrasings state the
        // same window.
        "retrying after ",
        "try later in ",
        "check back after ",
        "resubmit in ",
        "re-try in ",
        "retry again in ",
        "return in ",
        // Wave 118 batch A: the next-attempt /
        // resend / reset / availability phrasings
        // state the same window.
        "next retry in ",
        "next attempt in ",
        "attempt again in ",
        "trying again in ",
        "resend in ",
        "send again in ",
        "will reset in ",
        "becomes available in ",
        "available for retry in ",
        "cooldown ends in ",
        "unlocks in ",
        "reopens in ",
        // Wave 119 batch A: check-again / try-back /
        // hold-on verbs state the same wait.
        "check again in ",
        "check again after ",
        "try back in ",
        "try back after ",
        "hold on for ",
        // Wave 120 batch A: back/return/once-more
        // verbs state the same wait.
        "back in ",
        "return after ",
        "try once more in ",
        // Wave 121 batch A: the retry-once-more
        // spelling beside try-once-more.
        "retry once more in ",
        // Wave 122 batch A: next-window / unblocked /
        // cooldown-of / retry-once / backoff verbs.
        "next window in ",
        "unblocked in ",
        "cooldown of ",
        "retry once in ",
        "backoff ",
        "delay of ",
        // Wave 123 batch A: suspended/locked/banned-for, hold, cool-down, try-once, resumes verbs.
        "suspended for ",
        "locked for ",
        "banned for ",
        "hold for ",
        "cool down for ",
        "backoff of ",
        "try once in ",
        "resumes in ",
        "refreshes in ",
        "renews in ",
        "delayed by ",
        "postpone for ",
        "defer for ",
        // Wave 126 batch A: the delay / wait-time /
        // estimated-wait / window-opens phrasings
        // state the same wait.
        "delay: ",
        "delay ",
        "wait time ",
        "estimated wait: ",
        "estimated wait ",
        "window opens in ",
        // Wave 127 batch A: the after twins of the
        // unlock/reopen/resume/refresh verbs above.
        "unlocks after ",
        "reopens after ",
        "resumes after ",
        "refreshes after ",
        "renews after ",
        "window opens after ",
        // Wave 128 batch A: the refill/replenish
        // verbs beside renews, and the seconds
        // stated-wait fields spelled in message
        // text beside retry_in_seconds (the same
        // field in the body floors the cooldown;
        // stated only in the message it paced
        // nothing).
        "refills in ",
        "refills after ",
        "replenishes in ",
        "replenishes after ",
        "retry_in=",
        "retry_in:",
        "retry_in ",
        "delay_seconds=",
        "delay_seconds:",
        "backoff_seconds=",
        "backoff_seconds:",
        "reset_seconds=",
        "reset_seconds:",
        "resets_in=",
        "resets_in:",
        "next_retry_in=",
        "next_retry_in:",
        "retry_delay_seconds=",
        "retry_delay_seconds:",
        "throttle_delay=",
        "throttle_delay:",
        "throttle_delay ",
        // Wave 129 batch A: the remaining seconds
        // stated-wait fields spelled in message text
        // beside delay_seconds/reset_seconds (the
        // same field in the body floors the
        // cooldown; stated only in the message it
        // paced nothing), and the bare delay/wait
        // field spellings beside retry_after=.
        "wait_time_seconds=",
        "wait_time_seconds:",
        "cooldown_remaining=",
        "cooldown_remaining:",
        "cooldown_remaining_seconds=",
        "cooldown_remaining_seconds:",
        "retry_after_sec=",
        "retry_after_sec:",
        "delay_sec=",
        "delay_sec:",
        "throttle_seconds=",
        "throttle_seconds:",
        "reset_in_seconds=",
        "reset_in_seconds:",
        "available_in_seconds=",
        "available_in_seconds:",
        "next_retry_seconds=",
        "next_retry_seconds:",
        "wait_for_seconds=",
        "wait_for_seconds:",
        "seconds_remaining=",
        "seconds_remaining:",
        "remaining_seconds=",
        "remaining_seconds:",
        "time_remaining=",
        "time_remaining:",
        "retry_in_sec=",
        "retry_in_sec:",
        "backoff_sec=",
        "backoff_sec:",
        "reset_in_sec=",
        "reset_in_sec:",
        "available_in=",
        "available_in:",
        "reset_in=",
        "reset_in:",
        "wait_time=",
        "wait-time:",
        "wait=",
        "delay=",
    ];
    const SOFTENERS: &[&str] = &[
        "another ",
        "about ",
        "approximately ",
        "approx. ",
        "approx ",
        "~",
        "in ",
        // Wave 116 batch A: a stated minimum /
        // approximate wait floors the cooldown the
        // same way ("retry in at least 60 seconds"
        // paced nothing).
        "at least ",
        "around ",
        "roughly ",
        "nearly ",
        "more than ",
        "over ",
        "+",
    ];
    // Wave 101 batch A: millisecond spellings too
    // ("retry in 90000ms" stated no wait at all, where
    // the body-field duration parser already knew `ms`).
    const UNITS: &[(&str, f64)] = &[
        ("milliseconds", 0.001),
        ("millisecond", 0.001),
        ("seconds", 1.0),
        ("second", 1.0),
        ("secs", 1.0),
        ("sec", 1.0),
        ("minutes", 60.0),
        ("minute", 60.0),
        ("mins", 60.0),
        ("min", 60.0),
        ("hours", 3_600.0),
        ("hour", 3_600.0),
        ("hrs", 3_600.0),
        ("hr", 3_600.0),
        ("days", 86_400.0),
        ("day", 86_400.0),
        // Wave 103 batch A: week units (a monthly
        // allowance reset stated in weeks paced
        // nothing; the 7-day cap still bounds it).
        ("weeks", 604_800.0),
        ("week", 604_800.0),
        ("ms", 0.001),
        ("s", 1.0),
        ("m", 60.0),
        ("h", 3_600.0),
        ("d", 86_400.0),
        ("w", 604_800.0),
    ];
    /// One `<number><unit>` component at the head of
    /// `rest`: `(seconds, tail)`. The number may carry
    /// comma grouping and a decimal part; the unit must
    /// end at a token boundary ("5 meters" states no
    /// wait, and a compound stops there).
    fn component(rest: &str) -> Option<(f64, &str)> {
        let bytes = rest.as_bytes();
        let mut i = 0;
        let mut seen_digit = false;
        let mut seen_dot = false;
        while i < bytes.len() {
            match bytes[i] {
                b'0'..=b'9' => {
                    seen_digit = true;
                    i += 1;
                }
                // Comma grouping only between digits:
                // "1,000" is one number, "1, 30 minutes"
                // is a compound separator after a unit.
                // Wave 116 batch A: underscore
                // grouping states the same count.
                b',' | b'_'
                    if seen_digit
                        && !seen_dot
                        && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit()) =>
                {
                    i += 1;
                }
                b'.' if !seen_dot => {
                    seen_dot = true;
                    i += 1;
                }
                _ => break,
            }
        }
        if !seen_digit {
            return None;
        }
        let value: f64 = rest[..i].replace([',', '_'], "").parse().ok()?;
        if !value.is_finite() || value <= 0.0 {
            return None;
        }
        let unit_rest = rest[i..].trim_start_matches([' ', '\t', '-', '+']);
        let mut units: Vec<&(&str, f64)> = UNITS.iter().collect();
        units.sort_by_key(|(unit, _)| std::cmp::Reverse(unit.len()));
        for (unit, secs) in units {
            let Some(tail) = unit_rest.strip_prefix(unit) else {
                continue;
            };
            // A digit right after the unit is the next
            // glued compound component ("1h30m"); a letter
            // means the unit is a longer word ("meters").
            if tail
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            {
                continue;
            }
            return Some((value * secs, tail));
        }
        None
    }
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut best: Option<Duration> = None;
    // Wave 126 batch A: a millisecond stated-wait
    // field spelled in message text
    // (`retry_after_ms=90000`, `wait_ms: 90000`)
    // paced nothing, where the same field in the
    // body floors the cooldown; the bare number is
    // milliseconds, never the implied-seconds form
    // the retry verbs below read.
    for field in [
        "retry_after_ms",
        "retryafterms",
        "retry-after-ms",
        "retry_in_ms",
        "wait_ms",
        "cooldown_ms",
        "delay_ms",
        "backoff_ms",
        "reset_in_ms",
        "available_in_ms",
        "throttle_ms",
        "throttled_ms",
        // Wave 127 batch A: available-after /
        // wait-for / reset-in millisecond fields
        // stated in message text.
        "available_after_ms",
        "wait_for_ms",
        "quota_reset_in_ms",
        "limit_reset_in_ms",
        "window_reset_in_ms",
        // Wave 129 batch A: retry-delay / next-retry
        // / reset / throttle-delay millisecond
        // fields stated in message text beside
        // retry_after_ms.
        "retry_delay_ms",
        "next_retry_ms",
        "reset_ms",
        "throttle_delay_ms",
    ] {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(field) {
            let start = from + pos;
            from = start + 1;
            if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
                continue;
            }
            let rest = lower[start + field.len()..].trim_start_matches([' ', '\t', ':', '=']);
            let digits: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
                .collect();
            if let Ok(ms) = digits.replace(',', "").parse::<f64>() {
                if ms.is_finite() && ms > 0.0 {
                    let wait = Duration::from_secs_f64((ms / 1_000.0).min(7.0 * 86_400.0));
                    if best.is_none_or(|b| wait > b) {
                        best = Some(wait);
                    }
                }
            }
        }
    }
    for verb in VERBS {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(verb) {
            let start = from + pos;
            from = start + 1;
            // Token boundary before the verb: "xretry in"
            // is not the phrase.
            if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
                continue;
            }
            let mut rest = lower[start + verb.len()..].trim_start_matches([' ', '\t', ':']);
            // Wave 118 batch A: stacked softeners
            // ("at least about 60 seconds", "roughly
            // another 5 minutes") state the same wait;
            // stripping one left the other as the count.
            for _ in 0..3 {
                let mut stripped_any = false;
                for softener in SOFTENERS {
                    if let Some(stripped) = rest.strip_prefix(softener) {
                        rest = stripped;
                        stripped_any = true;
                        break;
                    }
                }
                if !stripped_any {
                    break;
                }
            }
            let mut rest = rest.trim_start_matches([' ', '\t', ':']);
            // Bare delay-seconds (wave 96 batch A):
            // "retry after 60" / "retry-after: 60" is the
            // Retry-After spelling with the unit implied.
            // Only a number ending the clause counts — a
            // following word ("3 attempts") is not a wait,
            // and a stated unit takes the compound path.
            if component(rest).is_none() {
                // Wave 116 batch A: an ISO-8601
                // duration stated in message text
                // ("retry after PT5M") is the wait the
                // body-field parser already reads.
                {
                    let token_end = rest
                        .bytes()
                        .position(|b| !(b.is_ascii_alphanumeric() || b == b'.'))
                        .unwrap_or(rest.len());
                    let token = &rest[..token_end];
                    if token.len() > 2 && token.starts_with('p') {
                        let body = &token[1..];
                        let (date, time) = match body.split_once('t') {
                            Some((date, time)) => (date, time),
                            None => (body, ""),
                        };
                        let date_ok = date
                            .bytes()
                            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'w' | b'd'));
                        let time_ok = time
                            .bytes()
                            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'h' | b'm' | b's'));
                        if date_ok && time_ok && !(date.is_empty() && time.is_empty()) {
                            let mut total = 0.0f64;
                            let mut valid = true;
                            for part in [date, time] {
                                let bytes = part.as_bytes();
                                let mut i = 0;
                                while i < bytes.len() {
                                    let start = i;
                                    while i < bytes.len()
                                        && (bytes[i].is_ascii_digit() || bytes[i] == b'.')
                                    {
                                        i += 1;
                                    }
                                    let Ok(value) = part[start..i].parse::<f64>() else {
                                        valid = false;
                                        break;
                                    };
                                    let Some(unit) = bytes.get(i) else {
                                        valid = false;
                                        break;
                                    };
                                    total += value
                                        * match unit {
                                            b'w' => 604_800.0,
                                            b'd' => 86_400.0,
                                            b'h' => 3_600.0,
                                            b'm' => 60.0,
                                            b's' => 1.0,
                                            _ => {
                                                valid = false;
                                                0.0
                                            }
                                        };
                                    i += 1;
                                }
                            }
                            if valid && total > 0.0 {
                                let wait = Duration::from_secs_f64(total.min(7.0 * 86_400.0));
                                best = Some(best.map_or(wait, |b: Duration| b.max(wait)));
                                continue;
                            }
                        }
                    }
                }
                // Wave 116 batch A: "half an hour" /
                // "half a minute" state the same wait
                // the article count states.
                // Wave 117 batch A: "half hour" and
                // "quarter of an hour" state the same
                // wait the article forms state.
                let fraction = rest
                    .strip_prefix("half an ")
                    .or_else(|| rest.strip_prefix("half a "))
                    .or_else(|| rest.strip_prefix("half "))
                    .map(|r| (0.5, r))
                    .or_else(|| {
                        rest.strip_prefix("quarter of an ")
                            .or_else(|| rest.strip_prefix("quarter of a "))
                            .or_else(|| rest.strip_prefix("quarter "))
                            .map(|r| (0.25, r))
                    });
                if let Some((fraction, half_rest)) = fraction {
                    let mut units: Vec<&(&str, f64)> = UNITS.iter().collect();
                    units.sort_by_key(|(unit, _)| std::cmp::Reverse(unit.len()));
                    for (unit, secs) in units {
                        if let Some(tail) = half_rest.strip_prefix(unit) {
                            if tail
                                .bytes()
                                .next()
                                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                            {
                                continue;
                            }
                            let wait =
                                Duration::from_secs_f64((fraction * secs).min(7.0 * 86_400.0));
                            best = Some(best.map_or(wait, |b: Duration| b.max(wait)));
                            break;
                        }
                    }
                    continue;
                }
                // Word-number unit (wave 102 batch A):
                // "retry in an hour" / "try again in a
                // minute" states the same wait with the
                // count spelled as the article. Wave 103
                // batch A: spelled-out counts state it
                // too ("retry in five minutes").
                const WORD_COUNTS: &[(&str, f64)] = &[
                    ("one ", 1.0),
                    ("two ", 2.0),
                    ("three ", 3.0),
                    ("four ", 4.0),
                    ("five ", 5.0),
                    ("six ", 6.0),
                    ("seven ", 7.0),
                    ("eight ", 8.0),
                    ("nine ", 9.0),
                    ("ten ", 10.0),
                    ("eleven ", 11.0),
                    ("twelve ", 12.0),
                    ("fifteen ", 15.0),
                    ("twenty ", 20.0),
                    ("thirty ", 30.0),
                    ("forty ", 40.0),
                    ("fifty ", 50.0),
                    ("sixty ", 60.0),
                    ("ninety ", 90.0),
                    // Wave 117 batch A: the remaining
                    // spelled-out counts and the couple
                    // form state the same wait.
                    ("thirteen ", 13.0),
                    ("fourteen ", 14.0),
                    ("sixteen ", 16.0),
                    ("seventeen ", 17.0),
                    ("eighteen ", 18.0),
                    ("nineteen ", 19.0),
                    ("a couple of ", 2.0),
                    ("couple of ", 2.0),
                    // Wave 120 batch A: hyphenated
                    // compound counts state the same
                    // wait.
                    ("twenty-five ", 25.0),
                    ("forty-five ", 45.0),
                    // Wave 127 batch A: the spaced
                    // compound counts state the same
                    // wait as their hyphenated twins.
                    ("twenty one ", 21.0),
                    ("twenty five ", 25.0),
                    ("thirty five ", 35.0),
                    ("forty five ", 45.0),
                    ("fifty five ", 55.0),
                    ("sixty five ", 65.0),
                    ("seventy five ", 75.0),
                    ("eighty five ", 85.0),
                    ("ninety five ", 95.0),
                ];
                // Longest spelled count wins: the
                // spaced compound "forty five" must
                // not read as "forty" plus a stray
                // unit word.
                let word_count = WORD_COUNTS
                    .iter()
                    .filter_map(|(word, count)| {
                        rest.strip_prefix(word).map(|r| (word.len(), *count, r))
                    })
                    .max_by_key(|(len, _, _)| *len)
                    .map(|(_, count, r)| (count, r));
                if let Some((count, unit_rest)) = word_count.or_else(|| {
                    rest.strip_prefix("an ")
                        .or_else(|| rest.strip_prefix("a "))
                        .map(|r| (1.0, r))
                }) {
                    let mut units: Vec<&(&str, f64)> = UNITS.iter().collect();
                    units.sort_by_key(|(unit, _)| std::cmp::Reverse(unit.len()));
                    for (unit, secs) in units {
                        if let Some(tail) = unit_rest.strip_prefix(unit) {
                            if tail
                                .bytes()
                                .next()
                                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                            {
                                continue;
                            }
                            let wait = Duration::from_secs_f64((count * secs).min(7.0 * 86_400.0));
                            best = Some(best.map_or(wait, |b: Duration| b.max(wait)));
                            break;
                        }
                    }
                    continue;
                }
                // Range wait (wave 117 batch A):
                // "retry in 15-30 seconds" / "15 to 30
                // seconds" states the window; the upper
                // bound floors the cooldown, so the
                // candidate does not reopen inside it.
                {
                    // Wave 120 batch A: a between/and
                    // range states the same window by
                    // its upper bound.
                    let range_rest = rest.strip_prefix("between ").unwrap_or(rest);
                    let bytes = range_rest.as_bytes();
                    let mut i = 0;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i > 0 {
                        let after_first = range_rest[i..].trim_start_matches([' ', '\t']);
                        let after_sep = after_first
                            .strip_prefix('-')
                            .or_else(|| after_first.strip_prefix('\u{2013}'))
                            .or_else(|| after_first.strip_prefix('\u{2014}'))
                            .or_else(|| after_first.strip_prefix("to "))
                            .or_else(|| after_first.strip_prefix("and "))
                            .map(|r| r.trim_start_matches([' ', '\t']));
                        if let Some(upper_rest) = after_sep {
                            if let Some((secs, _tail)) = component(upper_rest) {
                                let wait = Duration::from_secs_f64(secs.min(7.0 * 86_400.0));
                                best = Some(best.map_or(wait, |b: Duration| b.max(wait)));
                                continue;
                            }
                        }
                    }
                }
                // Colon duration (wave 100 batch A):
                // "retry in 1:30" / "1:30:00" is mm:ss /
                // hh:mm:ss; the bare-seconds scan below
                // read only the first component.
                let colon_parts: Vec<&str> = rest
                    .split(|c: char| !(c.is_ascii_digit() || c == ':'))
                    .next()
                    .unwrap_or_default()
                    .split(':')
                    .collect();
                if (2..=3).contains(&colon_parts.len())
                    && colon_parts
                        .iter()
                        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                {
                    let values: Vec<u64> = colon_parts
                        .iter()
                        .filter_map(|part| part.parse().ok())
                        .collect();
                    let tail = &rest[colon_parts.join(":").len()..];
                    let clause_end = tail.is_empty()
                        || tail.starts_with(['.', ',', ';', ')', ']', '}', '"', '\'']);
                    if values.len() == colon_parts.len()
                        && values[1..].iter().all(|value| *value < 60)
                        && clause_end
                    {
                        let secs = values.iter().fold(0u64, |acc, value| {
                            acc.saturating_mul(60).saturating_add(*value)
                        });
                        if secs > 0 {
                            let wait = Duration::from_secs(secs.min(7 * 86_400));
                            best = Some(best.map_or(wait, |b: Duration| b.max(wait)));
                        }
                        continue;
                    }
                }
                // Digits with internal separators only: a
                // trailing comma/dot is clause punctuation
                // ("retry in 60, please", "in 45.").
                let bytes = rest.as_bytes();
                let mut digits = 0;
                while digits < bytes.len()
                    && (bytes[digits].is_ascii_digit()
                        || ((bytes[digits] == b','
                            || bytes[digits] == b'_'
                            || bytes[digits] == b'.')
                            && bytes
                                .get(digits + 1)
                                .is_some_and(|next| next.is_ascii_digit())))
                {
                    digits += 1;
                }
                if digits > 0 {
                    let tail = &rest[digits..];
                    let clause_end = tail.is_empty()
                        || tail.starts_with(['.', ',', ';', ':', ')', ']', '}', '"', '\'']);
                    if clause_end {
                        if let Ok(value) = rest[..digits].replace([',', '_'], "").parse::<f64>() {
                            if value.is_finite() && value > 0.0 {
                                let wait = Duration::from_secs_f64(value.min(7.0 * 86_400.0));
                                best = Some(best.map_or(wait, |b: Duration| b.max(wait)));
                            }
                        }
                    }
                }
                continue;
            }
            // Compound: sum consecutive components joined
            // by spaces, a comma, or "and". A tail that is
            // not another component ends the wait ("1 hour
            // of meetings" is one hour).
            let mut total_secs = 0.0f64;
            let mut components = 0u32;
            while let Some((secs, tail)) = component(rest) {
                total_secs += secs;
                components += 1;
                let tail = tail.trim_start_matches([' ', '\t']);
                // Wave 118 batch A: a unit-carrying
                // range ("15 seconds to 30 seconds",
                // "1 minute to 2 minutes") states the
                // window by its upper bound; summing
                // only the first component reopened
                // inside it.
                let range_tail = tail
                    .strip_prefix("to ")
                    .or_else(|| tail.strip_prefix('-'))
                    .or_else(|| tail.strip_prefix('\u{2013}'))
                    .or_else(|| tail.strip_prefix('\u{2014}'))
                    .map(|r| r.trim_start_matches([' ', '\t']));
                if let Some(upper_rest) = range_tail {
                    if let Some((upper_secs, _upper_tail)) = component(upper_rest) {
                        total_secs = total_secs.max(upper_secs);
                        break;
                    }
                }
                let tail = tail
                    .strip_prefix(',')
                    .map_or(tail, |t| t.trim_start_matches([' ', '\t']));
                let tail = tail.strip_prefix("and ").unwrap_or(tail);
                rest = tail.trim_start_matches([' ', '\t']);
                if rest.is_empty() || !rest.as_bytes()[0].is_ascii_digit() {
                    break;
                }
            }
            if components == 0 {
                continue;
            }
            let wait = Duration::from_secs_f64(total_secs.min(7.0 * 86_400.0));
            best = Some(best.map_or(wait, |b: Duration| b.max(wait)));
        }
    }
    best
}
/// Narrow content-filter wording (wave 90 batch A): the
/// upstream refused this request's content — a
/// candidate-scoped fault another chain member may serve,
/// never a key fault (rotating/retiring every pooled key
/// on it was the bug) and never a model cooldown. Shared
/// by the transport rotation loop, the stream pump, the
/// config classifier, and the in-stream status verdict so
/// every layer judges the same evidence the same way.
/// Phrase/code-shaped and token-bounded: a parameter
/// continuation (`content filter parameter`,
/// `content_filter_parameter`) is a client parameter
/// error, and a bare `flagged` (account flagged for
/// review) states no content verdict.
pub fn is_content_filter_wording(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "content_filter_error",
        "content_filter_result",
        "content_filter",
        "content-filter-error",
        "content-filter",
        "content_policy_violation",
        "content-policy-violation",
        "content policy violation",
        "content_policy",
        "content policy",
        "content management policy",
        "content filtering",
        "content filter",
        "content moderation",
        "responsibleaipolicyviolation",
        "responsible_ai_policy",
        "responsible ai policy",
        "moderation_blocked",
        "blocked by moderation",
        "flagged by moderation",
        "flagged by our moderation",
        "safety_filter",
        "safety filter",
        "blocked by safety",
        "safety policy violation",
        "rejected as a result of our safety system",
        "prohibited_content",
        "prohibited content",
        "disallowed content",
        "content is disallowed",
        "usage policy violation",
        "violates our usage policy",
        "violates the usage policy",
        "blocked by guardrail",
        "guardrail intervention",
        "prompt was blocked",
        "prompt blocked",
        "blocked prompt",
        "was filtered due to",
        "flagged by the content",
        "flagged by content",
        "flagged for content",
        "content was flagged",
        "prompt was flagged",
        "input was flagged",
        "message was flagged",
        "request was flagged",
        "flagged as unsafe",
        "flagged as harmful",
        // Wave 108 batch A: squashed camelCase typed
        // tokens state the same verdict.
        "contentfilter",
        "contentpolicyviolation",
        // Wave 112 batch A: dotted slug twins.
        "content.filter",
        "content.policy.violation",
        "content.policy",
        "safety.filter",
        "prohibited.content",
        "moderation.blocked",
        // Wave 113 batch A: squashed camelCase
        // typed tokens (`SafetyFilter`,
        // `ContentFilterError`) state the same
        // verdict as their underscored twins.
        "contentpolicy",
        "safetyfilter",
        "prohibitedcontent",
        "moderationblocked",
        // Wave 114 batch A: the machine-code
        // moderation form and the blocked-content
        // verdict beside "content moderation".
        "content_moderation",
        "content-moderation",
        // Wave 122 batch A: harmful/flagged/disallowed/rejected/safety-blocked content codes.
        "harmful content",
        "harmful_content",
        "harmful-content",
        "harmful.content",
        "harmfulcontent",
        "flagged content",
        "flagged_content",
        "flagged-content",
        "flagged.content",
        "flaggedcontent",
        "disallowed content",
        "disallowed_content",
        "disallowed-content",
        "disallowed.content",
        "disallowedcontent",
        "content rejected",
        "content_rejected",
        "content-rejected",
        "content.rejected",
        "contentrejected",
        "safety blocked",
        "safety_blocked",
        "safety-blocked",
        "safety.blocked",
        "safetyblocked",
        "content.moderation",
        "contentmoderation",
        "content blocked",
        "content_blocked",
        "content-blocked",
        "content.blocked",
        "contentblocked",
        "contentfiltererror",
        // Wave 115 batch A: the safety/policy/content
        // violation, blocked, flagged, and filtering
        // forms beside `content_filter` (bare
        // `policy_violation` stays deferred: an account
        // usage-policy block states it too).
        "safety violation",
        "safety_violation",
        "safety-violation",
        "safety.violation",
        "safetyviolation",
        "safety_policy_violation",
        "safety-policy-violation",
        "safety.policy.violation",
        "safetypolicyviolation",
        "usage_policy_violation",
        "usage-policy-violation",
        "usage.policy.violation",
        "usagepolicyviolation",
        "content violation",
        "content_violation",
        "content-violation",
        "content.violation",
        "contentviolation",
        "unsafe content",
        "unsafe_content",
        "unsafe-content",
        "unsafe.content",
        "unsafecontent",
        "harmful content",
        "harmful_content",
        "harmful-content",
        "harmful.content",
        "harmfulcontent",
        "content rejected",
        "content_rejected",
        "content-rejected",
        "content.rejected",
        "contentrejected",
        "guardrail blocked",
        "guardrail_blocked",
        "guardrail-blocked",
        "guardrail.blocked",
        "guardrailblocked",
        "safety blocked",
        "safety_blocked",
        "safety-blocked",
        "safety.blocked",
        "safetyblocked",
        "prompt_blocked",
        "prompt-blocked",
        "prompt.blocked",
        "promptblocked",
        "input blocked",
        "input_blocked",
        "input-blocked",
        "input.blocked",
        "inputblocked",
        "output blocked",
        "output_blocked",
        "output-blocked",
        "output.blocked",
        "outputblocked",
        "content flagged",
        "content_flagged",
        "content-flagged",
        "content.flagged",
        "contentflagged",
        "content_filtering",
        "content-filtering",
        "content.filtering",
        "contentfiltering",
        "content_management_policy",
        "content-management-policy",
        "content.management.policy",
        "contentmanagementpolicy",
        "disallowed_content",
        "disallowed-content",
        "disallowed.content",
        "disallowedcontent",
        "blocked_by_moderation",
        "blocked-by-moderation",
        "blocked.by.moderation",
        "blockedbymoderation",
        "blocked_by_safety",
        "blocked-by-safety",
        "blocked.by.safety",
        "blockedbysafety",
        "blocked_by_guardrail",
        "blocked-by-guardrail",
        "blocked.by.guardrail",
        "blockedbyguardrail",
        "guardrail_intervention",
        "guardrail-intervention",
        "guardrail.intervention",
        "guardrailintervention",
        "flagged_as_unsafe",
        "flagged-as-unsafe",
        "flagged.as.unsafe",
        "flaggedasunsafe",
        "flagged_as_harmful",
        "flagged-as-harmful",
        "flagged.as.harmful",
        "flaggedasharmful",
        // Wave 116 batch A: standard typed codes
        // whose spaced twins already booked this
        // verdict read as a generic fault.
        "response blocked",
        "response_blocked",
        "response-blocked",
        "response.blocked",
        "responseblocked",
        "safety rejected",
        "safety_rejected",
        "safety-rejected",
        "safety.rejected",
        "safetyrejected",
        "blocked content",
        "blocked_content",
        "blocked-content",
        "blocked.content",
        "blockedcontent",
        "moderation rejected",
        "moderation_rejected",
        "moderation-rejected",
        "moderation.rejected",
        "moderationrejected",
        "flagged content",
        "flagged_content",
        "flagged-content",
        "flagged.content",
        "flaggedcontent",
        "response flagged",
        "response_flagged",
        "response-flagged",
        "response.flagged",
        "responseflagged",
        // Wave 118 batch A: the moderation-error and
        // flagged-input forms state the same content
        // verdict.
        "moderation error",
        "moderation_error",
        "moderation-error",
        "moderation.error",
        "moderationerror",
        "input flagged",
        "input_flagged",
        "input-flagged",
        "input.flagged",
        "inputflagged",
        "flagged input",
        "flagged_input",
        "flagged-input",
        "flagged.input",
        "flaggedinput",
        // Wave 119 batch A: DashScope's data-
        // inspection refusal is the content verdict.
        "data inspection failed",
        "data_inspection_failed",
        "data-inspection-failed",
        "data.inspection.failed",
        "datainspectionfailed",
        // Wave 120 batch A: Azure's content-filtered
        // verdict beside `content_filter`.
        "content filtered",
        "content was filtered",
        "content_filtered",
        "content-filtered",
        "content.filtered",
        // Wave 123 batch A: prompt/input/output/response/generation/completion flagged/rejected/blocked and unsafe/harmful/disallowed prompt content codes.
        "prompt flagged",
        "prompt_flagged",
        "prompt-flagged",
        "prompt.flagged",
        "promptflagged",
        "content policy blocked",
        "content_policy_blocked",
        "content-policy-blocked",
        "content.policy.blocked",
        "contentpolicyblocked",
        "moderation flagged",
        "moderation_flagged",
        "moderation-flagged",
        "moderation.flagged",
        "moderationflagged",
        "content moderated",
        "content_moderated",
        "content-moderated",
        "content.moderated",
        "contentmoderated",
        "prompt rejected",
        "prompt_rejected",
        "prompt-rejected",
        "prompt.rejected",
        "promptrejected",
        "prompt violation",
        "prompt_violation",
        "prompt-violation",
        "prompt.violation",
        "promptviolation",
        "input rejected",
        "input_rejected",
        "input-rejected",
        "input.rejected",
        "inputrejected",
        "output flagged",
        "output_flagged",
        "output-flagged",
        "output.flagged",
        "outputflagged",
        "output rejected",
        "output_rejected",
        "output-rejected",
        "output.rejected",
        "outputrejected",
        "response rejected",
        "response_rejected",
        "response-rejected",
        "response.rejected",
        "responserejected",
        "generation blocked",
        "generation_blocked",
        "generation-blocked",
        "generation.blocked",
        "generationblocked",
        "generation rejected",
        "generation_rejected",
        "generation-rejected",
        "generation.rejected",
        "generationrejected",
        "completion blocked",
        "completion_blocked",
        "completion-blocked",
        "completion.blocked",
        "completionblocked",
        "completion rejected",
        "completion_rejected",
        "completion-rejected",
        "completion.rejected",
        "completionrejected",
        "request flagged",
        "request_flagged",
        "request-flagged",
        "request.flagged",
        "requestflagged",
        "request rejected by safety",
        "request_rejected_by_safety",
        "request-rejected-by-safety",
        "request.rejected.by.safety",
        "requestrejectedbysafety",
        "unsafe prompt",
        "unsafe_prompt",
        "unsafe-prompt",
        "unsafe.prompt",
        "unsafeprompt",
        "harmful prompt",
        "harmful_prompt",
        "harmful-prompt",
        "harmful.prompt",
        "harmfulprompt",
        "disallowed prompt",
        "disallowed_prompt",
        "disallowed-prompt",
        "disallowed.prompt",
        "disallowedprompt",
        "prohibited prompt",
        "prohibited_prompt",
        "prohibited-prompt",
        "prohibited.prompt",
        "prohibitedprompt",
        "blocked by content filter",
        "blocked_by_content_filter",
        "blocked-by-content-filter",
        "blocked.by.content.filter",
        "blockedbycontentfilter",
        "contentfiltered",
        // Wave 124 batch A: the squashed
        // ContentPolicyViolationError typed token
        // stated no content verdict in any layer.
        "contentpolicyviolation",
        "contentpolicyviolationerror",
        "contentpolicyviolationexception",
        // Wave 128 batch A: the response/output/
        // completion/generation-filtered forms
        // beside content filtered (stated only as
        // the message they read generic in-stream
        // and terminal pre-stream, cooling the
        // model for a request-scoped refusal).
        "response filtered",
        "response was filtered",
        "response_filtered",
        "output filtered",
        "output_filtered",
        "completion filtered",
        "completion_filtered",
        "generation filtered",
        "generation_filtered",
        "answer filtered",
    ];
    let lower = text.to_ascii_lowercase();
    NEEDLES.iter().any(|needle| bounded_needle(&lower, needle))
}

/// Wave 121 batch A: a machine code carrying an
/// error/exception suffix (`model_deprecated_error`,
/// `content_filtered_exception`, `prompt.too.long.
/// error`) states the same verdict as the bare code;
/// the bounded checks refused it on the suffix word
/// byte, where a parameter suffix must still refuse.
/// `rest` is the text right after the phrase.
fn verdict_suffix(rest: &str) -> bool {
    let Some(tail) = rest.strip_prefix(['_', '-', '.', ' ']) else {
        return false;
    };
    ["error", "exception"].iter().any(|suffix| {
        tail.strip_prefix(suffix).is_some_and(|after| {
            after
                .bytes()
                .next()
                .is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_')
        })
    })
}

/// `needle` occurs in `lower` at a token boundary (no word
/// byte directly before or after it) and is not followed
/// by a parameter-shaped word.
fn bounded_needle(lower: &str, needle: &str) -> bool {
    fn is_word_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(needle) {
        let start = from + pos;
        let end = start + needle.len();
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok =
            end == bytes.len() || !is_word_byte(bytes[end]) || verdict_suffix(&lower[end..]);
        if before_ok && after_ok {
            let rest = &lower[end..];
            // Wave 111 batch A: a hyphen parameter
            // suffix (`content-filter-parameter`) is
            // the client parameter error the spaced /
            // underscored suffix already states.
            // Wave 112 batch A: the dotted suffix
            // (`content.filter.parameter`,
            // `content_filter.parameter`) states it
            // too; a sentence boundary (`. Parameter`)
            // strips to a space-led tail whose first
            // word is empty, so it stays a verdict.
            let trimmed = rest
                .trim_start_matches([' ', '\t'])
                .strip_prefix(['-', '.'])
                .unwrap_or_else(|| rest.trim_start_matches([' ', '\t']));
            let parameter_continuation = trimmed.len() != rest.len() && {
                let word: String = trimmed
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                matches!(
                    word.as_str(),
                    "parameter" | "param" | "field" | "property" | "option" | "setting"
                )
            };
            if !parameter_continuation {
                return true;
            }
        }
        from = start + 1;
    }
    false
}

/// Whether an upstream error body states a content-filter
/// refusal (wave 90 batch A), judged on the error fields
/// only — message/code/type/status of the top level and
/// the `error` object (or a string error/body), Google
/// `error.details[]` reason/message, choice-level errors,
/// and a Gemini `promptFeedback.blockReason` safety
/// verdict. The whole body is never scanned: an echoed
/// prompt mentioning a content policy must not turn a
/// dead-key 403 into a content verdict.
pub fn is_content_filter_error(body: &serde_json::Value) -> bool {
    fn push_fields<'a>(texts: &mut Vec<&'a str>, value: &'a serde_json::Value) {
        for field in [
            "message",
            // Wave 108 batch A: message-field spellings
            // and the JS-style `name` typed field.
            "error_message",
            "errorMessage",
            "error_description",
            "errorDescription",
            // Wave 116 batch A: message/typed field
            // spellings, as every other reader judges.
            "msg",
            "description",
            "title",
            "faultstring",
            "errmsg",
            "errMsg",
            "statusMessage",
            "status_message",
            "error_text",
            // Wave 118 batch A: camelCase message
            // field spellings.
            "errorText",
            "err_msg",
            "error_msg",
            "errMessage",
            "err_message",
            "errorMsg",
            "faultString",
            "fault_string",
            "errCode",
            "error-code",
            "error_name",
            "errorName",
            "error_status",
            "errorStatus",
            "name",
            "err_code",
            "http_code",
            "httpCode",
            "code",
            "type",
            "status",
            "reason",
            "error_code",
            "errorCode",
            "error_type",
            "errorType",
            // Wave 107 batch A: the status-field
            // spellings state the same typed verdict.
            "status_code",
            "statusCode",
            "http_status",
            "httpStatus",
            "__type",
            "@type",
            // Wave 117 batch A: Apigee/errmsg field
            // spellings and typed subcode fields.
            "faultstring",
            "errmsg",
            "errMsg",
            "statusMessage",
            "status_message",
            "error_text",
            // Wave 118 batch A: camelCase message
            // field spellings.
            "errorText",
            "err_msg",
            "error_msg",
            "errMessage",
            "err_message",
            "errorMsg",
            "faultString",
            "fault_string",
            "errorcode",
            "failure_reason",
            "failureReason",
            "error_reason",
            "errorReason",
            "error_subcode",
            "errorSubcode",
            "subcode",
            // Wave 118 batch A: SOAP faultcode and
            // camelCase status-text typed fields.
            "faultcode",
            "faultCode",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            "failure_code",
            "fault_code",
            "response_code",
            "http_status_code",
            // Wave 118 batch A: camelCase twins the
            // other readers already judge.
            "failureCode",
            "responseCode",
            "httpStatusCode",
            "status_text",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba field spellings.
            "Code",
            "Message",
            "detail_message",
            "detailMessage",
            "display_message",
            "displayMessage",
            "user_message",
            "userMessage",
            "developer_message",
            "developerMessage",
            "message_text",
            "messageText",
            "upstream_message",
            "upstreamMessage",
            "provider_message",
            "providerMessage",
            "error_detail",
            // Wave 123 batch A: reason/failure/summary/public/client message fields.
            "reason_message",
            "reasonMessage",
            "failure_message",
            "failureMessage",
            "fault_message",
            "faultMessage",
            "exception_message",
            "exceptionMessage",
            "cause_message",
            "causeMessage",
            "root_cause_message",
            "rootCauseMessage",
            "summary",
            "error_summary",
            "errorSummary",
            "short_message",
            "shortMessage",
            "long_message",
            "longMessage",
            "full_message",
            "fullMessage",
            "raw_message",
            "rawMessage",
            "original_message",
            "originalMessage",
            "nested_message",
            "nestedMessage",
            "inner_message",
            "innerMessage",
            "child_message",
            "childMessage",
            "public_message",
            "publicMessage",
            "client_message",
            "clientMessage",
            "friendly_message",
            "friendlyMessage",
            "human_message",
            "humanMessage",
            "readable_message",
            "readableMessage",
            "localized_message",
            "localizedMessage",
            "problem_message",
            "problemMessage",
            "issue_message",
            "issueMessage",
            "service_message",
            "serviceMessage",
            "api_message",
            "apiMessage",
            "platform_message",
            "platformMessage",
            "vendor_message",
            "vendorMessage",
            "result_message",
            "resultMessage",
            "response_message",
            "responseMessage",
            "status_detail",
            "statusDetail",
            "message_detail",
            "messageDetail",
            "message_body",
            "messageBody",
            "message_content",
            "messageContent",
            "explanation",
            "reason_text",
            "hint",
            "note",
            "err",
            "error_string",
            "msg_text",
            "status_text",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            "text",
            "failure_reason",
            "error_reason",
            "reasonText",
            "error_explanation",
            "errorExplanation",
            "Type",
            // Wave 120 batch A: HubSpot `category`
            // and Stripe `decline_code` typed fields.
            "category",
            "error_category",
            "errorCategory",
            "decline_code",
            "declineCode",
            // Wave 121 batch A: exception-type /
            // error-class typed fields state the
            // same verdict as `error_type`.
            "exception_type",
            "exceptionType",
            "error_class",
            "errorClass",
            "error_kind",
            "errorKind",
            "sub_status",
            "subStatus",
            "http_response_code",
            "httpResponseCode",
            "response_status",
            "responseStatus",
            "err_type",
            "errType",
            "upstream_status",
            "upstreamStatus",
            "upstream_code",
            "upstreamCode",
            "provider_code",
            "providerCode",
            "provider_status",
            "providerStatus",
            "gateway_code",
            "gatewayCode",
            "reason_code",
            "reasonCode",
            "fault_type",
            "faultType",
            "exception_code",
            "exceptionCode",
            "exception_name",
            "exceptionName",
            "http_error_code",
            "httpErrorCode",
            "upstream_status_code",
            "upstreamStatusCode",
            "provider_status_code",
            "providerStatusCode",
            // Wave 123 batch A: kind/result-code/downstream/backend/service typed fields.
            "kind",
            "status_name",
            "statusName",
            "result_code",
            "resultCode",
            "return_code",
            "returnCode",
            "reason_type",
            "reasonType",
            "failure_type",
            "failureType",
            "failure_kind",
            "failureKind",
            "problem_type",
            "problemType",
            "issue_type",
            "issueType",
            "cause_type",
            "causeType",
            "upstream_type",
            "upstreamType",
            "provider_type",
            "providerType",
            "gateway_type",
            "gatewayType",
            "downstream_code",
            "downstreamCode",
            "downstream_status",
            "downstreamStatus",
            "backend_code",
            "backendCode",
            "service_code",
            "serviceCode",
            "api_code",
            "apiCode",
            "platform_code",
            "platformCode",
            "vendor_code",
            "vendorCode",
            "origin_code",
            "originCode",
            "original_code",
            "originalCode",
            "raw_code",
            "rawCode",
            "inner_code",
            "innerCode",
            "nested_code",
            "nestedCode",
            "sub_error_code",
            "subErrorCode",
            "child_error_code",
            "childErrorCode",
            "failure_status",
            "failureStatus",
            "fault_status",
            "faultStatus",
            "exception_status",
            "exceptionStatus",
            "error_slug",
            "errorSlug",
            "type_code",
            "typeCode",
            "type_name",
            "typeName",
            "code_name",
            "codeName",
            "code_type",
            "codeType",
            "status_type",
            "statusType",
            "status_kind",
            "statusKind",
            "result_status",
            "resultStatus",
            "result_type",
            "resultType",
            "failure_class",
            "failureClass",
            "fault_class",
            "faultClass",
            "exception_class",
            "exceptionClass",
            "cause_code",
            "causeCode",
            "service_status",
            "serviceStatus",
            "api_status",
            "apiStatus",
            "platform_status",
            "platformStatus",
            "vendor_status",
            // Wave 130 batch A: error-id/key/
            // state and slug typed fields state
            // the same verdict as error_code.
            "error_id",
            "errorId",
            "error_key",
            "errorKey",
            "error_state",
            "errorState",
            "state",
            "slug",
            "classification",
            "subtype",
            "sub_code",
            "subCode",
            "vendorStatus",
        ] {
            if let Some(text) = value.get(field).and_then(serde_json::Value::as_str) {
                texts.push(text);
            }
            // Wave 121 batch A: OData message object.
            if let Some(text) = value
                .get(field)
                .and_then(|message| message.get("value"))
                .and_then(serde_json::Value::as_str)
            {
                texts.push(text);
            }
        }
        match value.get("details") {
            Some(serde_json::Value::Array(details)) => {
                for detail in details {
                    for field in [
                        "message",
                        "reason",
                        "code",
                        "type",
                        "error_code",
                        "errorCode",
                        "__type",
                        "@type",
                        "errorcode",
                        "failure_reason",
                        "failureReason",
                        "error_reason",
                        "errorReason",
                        // Wave 118 batch A: SOAP faultcode.
                        "faultcode",
                        "faultCode",
                        "statusText",
                        "desc",
                        "content",
                        "value",
                        "label",
                        "debug_message",
                        "detail_text",
                        "text_message",
                        "Code",
                        "Message",
                        "detail_message",
                        "detailMessage",
                        "display_message",
                        "displayMessage",
                        "user_message",
                        "userMessage",
                        "developer_message",
                        "developerMessage",
                        "message_text",
                        "messageText",
                        "upstream_message",
                        "upstreamMessage",
                        "provider_message",
                        "providerMessage",
                        "error_detail",
                        // Wave 123 batch A: reason/failure/summary/public/client message fields.
                        "reason_message",
                        "reasonMessage",
                        "failure_message",
                        "failureMessage",
                        "fault_message",
                        "faultMessage",
                        "exception_message",
                        "exceptionMessage",
                        "cause_message",
                        "causeMessage",
                        "root_cause_message",
                        "rootCauseMessage",
                        "summary",
                        "error_summary",
                        "errorSummary",
                        "short_message",
                        "shortMessage",
                        "long_message",
                        "longMessage",
                        "full_message",
                        "fullMessage",
                        "raw_message",
                        "rawMessage",
                        "original_message",
                        "originalMessage",
                        "nested_message",
                        "nestedMessage",
                        "inner_message",
                        "innerMessage",
                        "child_message",
                        "childMessage",
                        "public_message",
                        "publicMessage",
                        "client_message",
                        "clientMessage",
                        "friendly_message",
                        "friendlyMessage",
                        "human_message",
                        "humanMessage",
                        "readable_message",
                        "readableMessage",
                        "localized_message",
                        "localizedMessage",
                        "problem_message",
                        "problemMessage",
                        "issue_message",
                        "issueMessage",
                        "service_message",
                        "serviceMessage",
                        "api_message",
                        "apiMessage",
                        "platform_message",
                        "platformMessage",
                        "vendor_message",
                        "vendorMessage",
                        "result_message",
                        "resultMessage",
                        "response_message",
                        "responseMessage",
                        "status_detail",
                        "statusDetail",
                        "message_detail",
                        "messageDetail",
                        "message_body",
                        "messageBody",
                        "message_content",
                        "messageContent",
                        "explanation",
                        "reason_text",
                        "hint",
                        "note",
                        "err",
                        "error_string",
                        "msg_text",
                        "status_text",
                        "statusText",
                        "desc",
                        "content",
                        "value",
                        "label",
                        "debug_message",
                        "detail_text",
                        "text_message",
                        "text",
                        "failure_reason",
                        "error_reason",
                        "reasonText",
                        "error_explanation",
                        "errorExplanation",
                    ] {
                        if let Some(text) = detail.get(field).and_then(serde_json::Value::as_str) {
                            texts.push(text);
                        }
                    }
                }
            }
            // Wave 105 batch A: `details` as one object
            // states the same verdict as the array.
            Some(detail @ serde_json::Value::Object(_)) => {
                for field in [
                    "message",
                    "reason",
                    "code",
                    "type",
                    "error_code",
                    "errorCode",
                    "__type",
                    "@type",
                    "errorcode",
                    "failure_reason",
                    "failureReason",
                    "error_reason",
                    "errorReason",
                    // Wave 118 batch A: SOAP faultcode.
                    "faultcode",
                    "faultCode",
                    "statusText",
                    "desc",
                    "content",
                    "value",
                    "label",
                    "debug_message",
                    "detail_text",
                    "text_message",
                    "Code",
                    "Message",
                    "detail_message",
                    "detailMessage",
                    "display_message",
                    "displayMessage",
                    "user_message",
                    "userMessage",
                    "developer_message",
                    "developerMessage",
                    "message_text",
                    "messageText",
                    "upstream_message",
                    "upstreamMessage",
                    "provider_message",
                    "providerMessage",
                    "error_detail",
                    // Wave 123 batch A: reason/failure/summary/public/client message fields.
                    "reason_message",
                    "reasonMessage",
                    "failure_message",
                    "failureMessage",
                    "fault_message",
                    "faultMessage",
                    "exception_message",
                    "exceptionMessage",
                    "cause_message",
                    "causeMessage",
                    "root_cause_message",
                    "rootCauseMessage",
                    "summary",
                    "error_summary",
                    "errorSummary",
                    "short_message",
                    "shortMessage",
                    "long_message",
                    "longMessage",
                    "full_message",
                    "fullMessage",
                    "raw_message",
                    "rawMessage",
                    "original_message",
                    "originalMessage",
                    "nested_message",
                    "nestedMessage",
                    "inner_message",
                    "innerMessage",
                    "child_message",
                    "childMessage",
                    "public_message",
                    "publicMessage",
                    "client_message",
                    "clientMessage",
                    "friendly_message",
                    "friendlyMessage",
                    "human_message",
                    "humanMessage",
                    "readable_message",
                    "readableMessage",
                    "localized_message",
                    "localizedMessage",
                    "problem_message",
                    "problemMessage",
                    "issue_message",
                    "issueMessage",
                    "service_message",
                    "serviceMessage",
                    "api_message",
                    "apiMessage",
                    "platform_message",
                    "platformMessage",
                    "vendor_message",
                    "vendorMessage",
                    "result_message",
                    "resultMessage",
                    "response_message",
                    "responseMessage",
                    "status_detail",
                    "statusDetail",
                    "message_detail",
                    "messageDetail",
                    "message_body",
                    "messageBody",
                    "message_content",
                    "messageContent",
                    "explanation",
                    "reason_text",
                    "hint",
                    "note",
                    "err",
                    "error_string",
                    "msg_text",
                    "status_text",
                    "statusText",
                    "desc",
                    "content",
                    "value",
                    "label",
                    "debug_message",
                    "detail_text",
                    "text_message",
                    "text",
                    "failure_reason",
                    "error_reason",
                    "reasonText",
                    "error_explanation",
                    "errorExplanation",
                ] {
                    if let Some(text) = detail.get(field).and_then(serde_json::Value::as_str) {
                        texts.push(text);
                    }
                }
            }
            _ => {}
        }
        // Wave 105 batch A: the FastAPI `detail`
        // container and `errors[]` entries state the
        // verdict the same way (the stated-wait reader
        // already judges both); stated only there, a
        // content block cooled the model as a provider
        // fault instead of failing over.
        // Wave 116 batch A: the Azure `innererror`
        // and the other standard containers state it
        // in their entries too.
        for field in [
            "detail",
            "details",
            "errors",
            "error",
            "error_details",
            "error_chain",
            "errorChain",
            "errordetails",
            "innererror",
            "inner_error",
            "data",
            "result",
            "fault",
            "exception",
            "cause",
            "metadata",
            "extensions",
            "error_info",
            "info",
            "errorInfo",
            // Wave 118 batch A: camelCase and
            // root-cause container spellings.
            "innerError",
            "errorDetails",
            "errorDetail",
            "error_detail",
            "sub_error",
            "subError",
            "root_cause",
            "rootCause",
            "caused_by",
            "causedBy",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba envelope containers.
            "Response",
            "Error",
            // Wave 121 batch A: the Responses-API
            // `response.error` and gateway
            // `upstream_error`/`provider_error`
            // envelope containers state the verdict
            // in their entries, as `Response.Error`
            // already did.
            "response",
            "upstream_error",
            "upstreamError",
            "provider_error",
            "providerError",
            "raw_error",
            "rawError",
            "original_error",
            "originalError",
            "nested_error",
            "nestedError",
            "error_response",
            "errorResponse",
            "inner_exception",
            "innerException",
            "gateway_error",
            "gatewayError",
            "downstream_error",
            "downstreamError",
            // Wave 123 batch A: problem/failure/child-error/wrapped/response-error containers.
            "problem",
            "issue",
            "failure",
            "error_list",
            "errorList",
            "error_object",
            "errorObject",
            "error_body",
            "errorBody",
            "error_payload",
            "errorPayload",
            "error_data",
            "errorData",
            "error_result",
            "errorResult",
            "causes",
            // Wave 127 batch A: plural error
            // containers beside errors/causes.
            "exceptions",
            "failures",
            "problems",
            "issues",
            "faults",
            // Wave 128 batch A: diagnostics/violations/
            // reasons/messages containers and the
            // payload/body wrappers beside errors/causes.
            "diagnostics",
            "violations",
            "reasons",
            "messages",
            "payload",
            "body",
            "output",
            "envelope",
            "meta",
            // Wave 130 batch A: a stated wait
            // nested under a headers object paced
            // nothing beside the meta wrapper.
            "headers",
            "inner",
            "nested",
            "child_error",
            "childError",
            "suberror",
            "sub_errors",
            "subErrors",
            "wrapped_error",
            "wrappedError",
            "underlying_error",
            "underlyingError",
            "source_error",
            "sourceError",
            "base_error",
            "baseError",
            "parent_error",
            "parentError",
            "error_envelope",
            "errorEnvelope",
            "problem_detail",
            "problemDetail",
            "problem_details",
            "problemDetails",
            "root_error",
            "rootError",
            "outer_error",
            "outerError",
            "external_error",
            "externalError",
            "response_error",
            "responseError",
            "http_error",
            "httpError",
            "service_error",
            "serviceError",
            "api_error",
            "apiError",
            "platform_error",
            "platformError",
            "vendor_error",
            "vendorError",
            "upstream_response",
            "upstreamResponse",
            "provider_response",
            "providerResponse",
            "gateway_response",
            "gatewayResponse",
            "response_body",
            "responseBody",
        ] {
            match value.get(field) {
                Some(child @ serde_json::Value::Object(_)) => push_fields(texts, child),
                Some(serde_json::Value::Array(entries)) => {
                    for entry in entries {
                        match entry {
                            serde_json::Value::Object(_) => push_fields(texts, entry),
                            serde_json::Value::String(text) => texts.push(text),
                            _ => {}
                        }
                    }
                }
                Some(serde_json::Value::String(text))
                    // Wave 121 batch A: a string
                    // container states the verdict as
                    // its object/array twin does
                    // (`details: "insufficient_quota"`
                    // read as a generic fault).
                    if matches!(
                        field,
                        "detail"
                            | "details"
                            | "errors"
                            | "error"
                            | "error_details"
                            | "error_chain"
                            | "errorChain"
                            | "errordetails"
                            | "innererror"
                            | "inner_error"
                            | "data"
                            | "result"
                            | "fault"
                            | "exception"
                            | "cause"
                            | "metadata"
                            | "extensions"
                            | "error_info"
                            | "info"
                            | "errorInfo"
                            | "innerError"
                            | "errorDetails"
                            | "errorDetail"
                            | "error_detail"
                            | "sub_error"
                            | "subError"
                            | "root_cause"
                            | "rootCause"
                            | "caused_by"
                            | "causedBy"
                            | "Response"
                            | "Error"
                            | "response"
                            | "upstream_error"
                            | "upstreamError"
                            | "provider_error"
                            | "providerError"
                            | "raw_error"
                            | "rawError"
                            | "original_error"
                            | "originalError"
                            | "nested_error"
                            | "nestedError"
                            | "error_response"
                            | "errorResponse"
                            | "inner_exception"
                            | "innerException"
                            | "gateway_error"
                            | "gatewayError"
                            | "downstream_error"
                            | "downstreamError"
                            | "problem"
                            | "issue"
                            | "failure"
                            | "error_list"
                            | "errorList"
                            | "error_object"
                            | "errorObject"
                            | "error_body"
                            | "errorBody"
                            | "error_payload"
                            | "errorPayload"
                            | "error_data"
                            | "errorData"
                            | "error_result"
                            | "errorResult"
                            | "causes"
                            | "exceptions"
                            | "failures"
                            | "problems"
                            | "issues"
                            | "faults"
                            // Wave 128 batch A: diagnostics/violations/
                            // reasons/messages containers and the
                            // payload/body wrappers beside errors/causes.
                            | "diagnostics"
                            | "violations"
                            | "reasons"
                            | "messages"
                            | "payload"
                            | "body"
                            | "output"
                            | "envelope"
                            | "meta"
                            | "inner"
                            | "nested"
                            | "child_error"
                            | "childError"
                            | "suberror"
                            | "sub_errors"
                            | "subErrors"
                            | "wrapped_error"
                            | "wrappedError"
                            | "underlying_error"
                            | "underlyingError"
                            | "source_error"
                            | "sourceError"
                            | "base_error"
                            | "baseError"
                            | "parent_error"
                            | "parentError"
                            | "error_envelope"
                            | "errorEnvelope"
                            | "problem_detail"
                            | "problemDetail"
                            | "problem_details"
                            | "problemDetails"
                            | "root_error"
                            | "rootError"
                            | "outer_error"
                            | "outerError"
                            | "external_error"
                            | "externalError"
                            | "response_error"
                            | "responseError"
                            | "http_error"
                            | "httpError"
                            | "service_error"
                            | "serviceError"
                            | "api_error"
                            | "apiError"
                            | "platform_error"
                            | "platformError"
                            | "vendor_error"
                            | "vendorError"
                            | "upstream_response"
                            | "upstreamResponse"
                            | "provider_response"
                            | "providerResponse"
                            | "gateway_response"
                            | "gatewayResponse"
                            | "response_body"
                            | "responseBody"
                    ) =>
                {
                    texts.push(text);
                }
                _ => {}
            }
        }
        if let Some(entries) = value.as_array() {
            for entry in entries {
                match entry {
                    serde_json::Value::Object(_) => push_fields(texts, entry),
                    serde_json::Value::String(text) => texts.push(text),
                    _ => {}
                }
            }
        }
    }
    if let Some(text) = body.as_str() {
        return is_content_filter_wording(text);
    }
    if let Some(reason) = body
        .pointer("/promptFeedback/blockReason")
        .and_then(serde_json::Value::as_str)
    {
        if matches!(
            reason.trim().to_ascii_uppercase().as_str(),
            "SAFETY"
                | "PROHIBITED_CONTENT"
                | "BLOCKLIST"
                | "IMAGE_SAFETY"
                | "IMAGE_PROHIBITED_CONTENT"
                | "RECITATION"
                // Wave 119 batch A: Gemini SPII and
                // image-recitation block reasons.
                | "SPII"
                | "IMAGE_RECITATION"
        ) {
            return true;
        }
    }
    // Wave 120 batch A: the same Gemini block
    // verdict stated as a candidate `finishReason`,
    // and an OpenAI choice `finish_reason`, beside
    // the prompt-feedback spelling above.
    if let Some(candidates) = body.get("candidates").and_then(serde_json::Value::as_array) {
        for candidate in candidates {
            if let Some(reason) = candidate
                .get("finishReason")
                .and_then(serde_json::Value::as_str)
            {
                if matches!(
                    reason.trim().to_ascii_uppercase().as_str(),
                    "SAFETY"
                        | "PROHIBITED_CONTENT"
                        | "BLOCKLIST"
                        | "IMAGE_SAFETY"
                        | "IMAGE_PROHIBITED_CONTENT"
                        | "RECITATION"
                        | "SPII"
                        | "IMAGE_RECITATION"
                ) {
                    return true;
                }
            }
        }
    }
    if let Some(choices) = body.get("choices").and_then(serde_json::Value::as_array) {
        for choice in choices {
            for field in ["finish_reason", "finishReason"] {
                if let Some(reason) = choice.get(field).and_then(serde_json::Value::as_str) {
                    if is_content_filter_wording(reason) {
                        return true;
                    }
                }
            }
        }
    }
    let mut texts: Vec<&str> = Vec::new();
    push_fields(&mut texts, body);
    match body.get("error") {
        Some(error @ serde_json::Value::Object(_)) => push_fields(&mut texts, error),
        Some(serde_json::Value::String(text)) => texts.push(text),
        _ => {}
    }
    if let Some(choices) = body.get("choices").and_then(serde_json::Value::as_array) {
        for choice in choices {
            match choice.get("error") {
                Some(error @ serde_json::Value::Object(_)) => push_fields(&mut texts, error),
                Some(serde_json::Value::Array(errors)) => {
                    for error in errors {
                        match error {
                            serde_json::Value::Object(_) => push_fields(&mut texts, error),
                            serde_json::Value::String(text) => texts.push(text),
                            _ => {}
                        }
                    }
                }
                Some(serde_json::Value::String(text)) => texts.push(text),
                _ => {}
            }
        }
    }
    texts.iter().any(|text| is_content_filter_wording(text))
}

/// A content-filter verdict stating no quota/account
/// fault beside it (wave 97 batch A): the request was
/// refused, so no key rotates/cools and no model
/// cooldown books, whatever envelope status (429/402/
/// 5xx included) carried it. Quota/account/billing
/// wording in the same detail keeps its own verdict,
/// exactly as the 400-envelope arms already judge.
/// Wave 98 batch A: an auth/permission verdict beside
/// the content wording is likewise not content-only —
/// the upstream stated the credential fault too, and
/// exempting it left the dead key unmarked and
/// unrotated on a 401/403 envelope.
pub fn is_content_filter_only_wording(text: &str) -> bool {
    is_content_filter_wording(text)
        && !is_quota_wording(text)
        && !is_clear_account_wording(text)
        && !is_account_billing_wording(text)
        && !is_auth_wording(text)
        && !is_permission_wording(text)
        // Wave 100 batch A: explicit pacing beside the
        // content verdict is likewise not content-only;
        // classifier cooled the model while transport
        // left every key untouched.
        && !is_rate_limit_wording(text)
        && !is_overloaded_wording(text)
        && transient_upstream_status(text).is_none()
}

/// Narrow context-overflow wording (shared core verdict,
/// wave 110 batch A; the phrase list lived in the config
/// classifier, so no other layer could judge it).
/// Phrase-shaped like the invalid-model list,
/// token-bounded the same way: a bare "too many tokens"
/// or "capacity exceeded" is not enough (rate-limit and
/// parameter errors say those too), and a
/// parameter-shaped continuation ("context length
/// exceeded parameter …") stays a client error.
pub fn is_context_overflow_wording(text: &str) -> bool {
    const PHRASES: &[&str] = &[
        // Machine codes (error.code, appended by the driver).
        "context_length_exceeded",
        "context_window_exceeded",
        // Wave 111 batch A: hyphenated slug twins.
        "context-length-exceeded",
        "context-window-exceeded",
        // Wave 112 batch A: dotted slug twins.
        "context.length.exceeded",
        "context.window.exceeded",
        // OpenAI / OpenRouter / vLLM: "This model's maximum
        // context length is N tokens. However, …".
        "maximum context length",
        "context length exceeded",
        // OpenAI: "Your input exceeds the context window of
        // this model. Please adjust your input and try again."
        "exceeds the context window",
        "exceed the context window",
        "context window exceeded",
        // Anthropic: "prompt is too long: N tokens > M maximum".
        "prompt is too long",
        // Gemini: "The input token count (N) exceeds the
        // maximum number of tokens allowed (M)."
        "exceeds the maximum number of tokens",
        "maximum number of tokens allowed",
        // OpenAI / Groq / vLLM remediation wording.
        "reduce the length of the messages",
        "reduce the length of the input",
        // llama.cpp: "the request exceeds the available
        // context size, try increasing it".
        "exceeds the available context size",
        "available context size exceeded",
        // Bedrock: "Input is too long for requested model".
        "input is too long for",
        // Wave 113 batch A: squashed camelCase
        // typed tokens state the same verdict.
        "contextlengthexceeded",
        // Wave 114 batch A: the machine-code
        // too-long forms beside "prompt is too
        // long" / "input is too long for".
        "prompt too long",
        "prompt_too_long",
        "prompt-too-long",
        "prompt.too.long",
        "prompttoolong",
        "input too long",
        "input_too_long",
        "input-too-long",
        "input.too.long",
        "inputtoolong",
        "contextwindowexceeded",
        // Wave 115 batch A: the context-exceeded /
        // too-long forms beside `prompt_too_long`
        // (`request_too_large` stays deferred: Groq
        // states it for a tokens-per-minute rate
        // limit, Anthropic for a 413 payload).
        "context exceeded",
        "context_exceeded",
        "context-exceeded",
        "context.exceeded",
        "contextexceeded",
        "maximum_context_length",
        "maximum-context-length",
        "maximum.context.length",
        "maximumcontextlength",
        "prompt_is_too_long",
        "prompt-is-too-long",
        "prompt.is.too.long",
        "promptistoolong",
        "input is too long",
        "input_is_too_long",
        "input-is-too-long",
        "input.is.too.long",
        "inputistoolong",
        "message too long",
        "message_too_long",
        "message-too-long",
        "message.too.long",
        "messagetoolong",
        "conversation too long",
        "conversation_too_long",
        "conversation-too-long",
        "conversation.too.long",
        "conversationtoolong",
        "exceeds context length",
        "exceeds_context_length",
        "exceeds-context-length",
        "exceeds.context.length",
        "exceedscontextlength",
        "context too long",
        "context_too_long",
        "context-too-long",
        "context.too.long",
        "contexttoolong",
        // Wave 116 batch A: standard typed codes
        // whose spaced twins already booked this
        // verdict read as a generic fault.
        "context limit exceeded",
        "context_limit_exceeded",
        "context-limit-exceeded",
        "context.limit.exceeded",
        "contextlimitexceeded",
        "max context exceeded",
        "max_context_exceeded",
        "max-context-exceeded",
        "max.context.exceeded",
        "maxcontextexceeded",
        "context window limit exceeded",
        "context_window_limit_exceeded",
        "context-window-limit-exceeded",
        "context.window.limit.exceeded",
        "contextwindowlimitexceeded",
        "input length exceeded",
        "input_length_exceeded",
        "input-length-exceeded",
        "input.length.exceeded",
        "inputlengthexceeded",
        "max input length exceeded",
        "max_input_length_exceeded",
        "max-input-length-exceeded",
        "max.input.length.exceeded",
        "maxinputlengthexceeded",
        "input token limit exceeded",
        "input_token_limit_exceeded",
        "input-token-limit-exceeded",
        "input.token.limit.exceeded",
        "inputtokenlimitexceeded",
        "maximum input length exceeded",
        "maximum_input_length_exceeded",
        "maximum-input-length-exceeded",
        "maximum.input.length.exceeded",
        "maximuminputlengthexceeded",
        // Wave 129 batch A: the exceeds-context
        // sentences
        // beside prompt too long / input is too
        // long for (a 400 envelope stopped
        // terminal instead of the larger-window
        // failover; a pacing fault beside it keeps
        // its verdict via the only-wording guard).
        "input exceeds context",
        "prompt exceeds context",
        "exceeds context window",
        "exceeds the context window",
        // Wave 130 batch A: the exceeds-maximum-
        // length and exceeded/exceeds-the-
        // context forms beside exceeds context
        // window / maximum context length stated
        // no verdict, so a 400 envelope stopped
        // terminal instead of the larger-window
        // failover.
        "exceeds maximum length",
        "maximum length exceeded",
        "exceeded context",
        "exceeds the context",
        "input exceeds the maximum",
        "too long for the model",
        // Wave 131 batch A: the input-length-
        // exceeds, exceeds-(the-)maximum-context,
        // maximum-context-exceeded, length-
        // exceeds-maximum, and context-is-too-long
        // overflow forms beside input exceeds the
        // maximum / prompt is too long.
        "input length exceeds",
        "exceeds the maximum context",
        "exceeds maximum context",
        "maximum context exceeded",
        "length exceeds maximum",
        // Wave 132 batch A: the prompt-length-
        // exceeds and prompt/input/context-
        // length-is-too-long overflow forms
        // beside input length exceeds / context
        // is too long.
        "prompt length exceeds",
        "prompt length is too long",
        "input length is too long",
        "context length is too long",
        "context length too long",
        // Wave 133 batch A: the messages-
        // too-long / messages-are-too-long
        // / message-is-too-long overflow
        // forms and exceeds-the-maximum-
        // length / exceeds-max-length
        // beside message too long /
        // exceeds maximum length.
        "messages too long",
        "messages are too long",
        "message is too long",
        "messages_too_long",
        "exceeds the maximum length",
        "exceeds max length",
        // Wave 134 batch A: the request-is-
        // too-long, conversation-is-too-long,
        // history-too-long, exceeds-the-
        // model's-context, longer-than-the-
        // maximum-context, and input-tokens-
        // exceed overflow forms beside input
        // is too long / conversation too long
        // / exceeds the context.
        "request is too long",
        "request_is_too_long",
        "conversation is too long",
        "conversation_is_too_long",
        "history too long",
        "exceeds the model's context",
        "longer than the maximum context",
        "input tokens exceed",
        "context is too long",
    ];
    let lower = text.to_ascii_lowercase();
    PHRASES.iter().any(|phrase| bounded_phrase(&lower, phrase))
}

/// A candidate-scoped verdict (dead model, context
/// overflow) stating no quota/account/auth/pacing fault
/// beside it (wave 110 batch A), exactly as
/// [`is_content_filter_only_wording`] judges the content
/// verdict: every pooled key states it identically, so
/// it rotates/retires/paces no key, cools no provider,
/// and books the candidate verdict (dead-candidate
/// cooldown, larger-window failover) whatever envelope
/// carried it. A second stated fault keeps its own
/// verdict.
fn is_candidate_scoped_only(text: &str, candidate: bool) -> bool {
    candidate
        && !is_content_filter_wording(text)
        && !is_quota_wording(text)
        && !is_clear_account_wording(text)
        && !is_account_billing_wording(text)
        && !is_auth_wording(text)
        && !is_permission_wording(text)
        && !is_rate_limit_wording(text)
        && !is_overloaded_wording(text)
        && transient_upstream_status(text).is_none()
}

/// Dead-model wording alone (wave 110 batch A): see
/// [`is_candidate_scoped_only`].
pub fn is_dead_model_only_wording(text: &str) -> bool {
    is_candidate_scoped_only(text, is_invalid_model_wording(text))
}

/// Context-overflow wording alone (wave 110 batch A):
/// see [`is_candidate_scoped_only`].
pub fn is_context_overflow_only_wording(text: &str) -> bool {
    is_candidate_scoped_only(text, is_context_overflow_wording(text))
}

/// The status a candidate-scoped-only verdict stands
/// for (wave 110 batch A), when it overrides the stated
/// envelope/typed status: content-only on a
/// pacing/billing/provider envelope is the 403
/// failover-without-cooldown verdict, dead-model-only
/// and overflow-only are the 400 the classifier judges
/// as dead-candidate / larger-window. Envelopes already
/// stating the candidate verdict (404/410 dead catalog,
/// 413 overflow) keep their status (`None`).
pub fn candidate_scoped_verdict_status(status: u16, detail: &str) -> Option<u16> {
    if (matches!(
        status,
        402 | 404 | 406 | 407 | 408 | 410 | 414 | 417 | 425 | 429 | 431
    ) || status >= 500)
        && is_content_filter_only_wording(detail)
    {
        return Some(403);
    }
    if !matches!(status, 404 | 410) && is_dead_model_only_wording(detail) {
        return Some(400);
    }
    // A 404/410 envelope already books the dead-candidate
    // verdict, overflow wording included (settled wave 43
    // semantics); a 413 already states the overflow.
    if !matches!(status, 404 | 410 | 413) && is_context_overflow_only_wording(detail) {
        return Some(400);
    }
    None
}

/// The longest wait an error body states in its own
/// fields (wave 90 batch A), capped at one day — the
/// error layer's advertised-wait ceiling, and the clamp
/// the in-stream `retry_after` already carried. Covers
/// `error.retry_after` / `retryAfter` and the top-level
/// spellings (seconds, number or string),
/// `retry_after_ms` / `retryAfterMs` (milliseconds),
/// Gemini `error.details[].retryDelay` duration strings
/// (`"57s"`), and `reset_at` / `resets_at` / `retry_at`
/// instants (epoch seconds/milliseconds or RFC 3339,
/// sanity-windowed to the next 7 days) at either level,
/// plus a wait stated in the message text itself
/// ([`parse_stated_wait`]). A bare `reset` is ambiguous
/// (duration or instant, in unknown units) and is
/// deliberately not read. Negative, zero, garbage, and
/// absurd-instant values state no wait; a garbage field
/// beside a valid one does not poison it, and the
/// longest valid stated wait wins. Pre-stream bodies
/// used to drop every one of these: only a `Retry-After`
/// header or an in-stream `retry_after` counted, so a
/// body-only 429 cooled the key/model for the short
/// rule window and reopened inside the stated wait.
pub fn body_stated_wait(body: &serde_json::Value) -> Option<Duration> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    body_stated_wait_at(body, now)
}

/// [`body_stated_wait`] against an explicit `now` (Unix
/// epoch seconds), for callers that already hold a clock
/// reading and for tests.
pub fn body_stated_wait_at(body: &serde_json::Value, now_unix_secs: u64) -> Option<Duration> {
    const MAX_SECS: f64 = 86_400.0;
    fn clamped(secs: f64) -> Option<Duration> {
        (secs.is_finite() && secs > 0.0).then(|| Duration::from_secs_f64(secs.min(MAX_SECS)))
    }
    /// A compound duration string (`"57s"`, `"1.5s"`,
    /// `"1m30s"`, `"250ms"`): the whole string must be
    /// `<number><unit>` components.
    fn duration_string(raw: &str) -> Option<Duration> {
        let v = raw.trim();
        // Colon duration (wave 108 batch A): the
        // TimeSpan spelling (`00:01:30`, `1:30`) states
        // the same wait the message-text colon shape
        // already reads; in a `retryDelay` field it
        // stated none.
        if v.contains(':')
            && v.bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'.'))
        {
            let parts: Vec<&str> = v.split(':').collect();
            if (2..=3).contains(&parts.len()) && parts.iter().all(|part| !part.is_empty()) {
                let mut total = 0.0f64;
                let mut valid = true;
                for (index, part) in parts.iter().enumerate() {
                    match part.parse::<f64>() {
                        Ok(value) if value >= 0.0 => {
                            if index > 0 && value >= 60.0 {
                                valid = false;
                            }
                            total = total * 60.0 + value;
                        }
                        _ => valid = false,
                    }
                }
                if valid && total > 0.0 {
                    return clamped(total);
                }
            }
            return None;
        }
        // ISO-8601 duration shape (wave 102 batch A):
        // `PT1M30S` states the same wait as `1m30s`.
        // Wave 103 batch A: the full shape too
        // (`P1DT2H`, `P1W`); a date-side `M`/`Y` is a
        // month/year, not a stated wait, and refuses.
        let lowered = v.to_ascii_lowercase();
        let iso_owned;
        let v = if let Some(rest) = lowered.strip_prefix('p') {
            let (date, time) = match rest.split_once('t') {
                Some((date, time)) => (date, time),
                None => (rest, ""),
            };
            let date_ok = date.is_empty()
                || date
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'w' | b'd'));
            let time_ok = time
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'h' | b'm' | b's'));
            if !date_ok || !time_ok || (date.is_empty() && time.is_empty()) {
                return None;
            }
            iso_owned = format!("{date}{time}");
            &iso_owned
        } else {
            &lowered
        };
        let bytes = v.as_bytes();
        let mut i = 0;
        let mut total_secs = 0.0f64;
        let mut components = 0u32;
        while i < bytes.len() {
            let start = i;
            let mut seen_digit = false;
            let mut seen_dot = false;
            while i < bytes.len() {
                match bytes[i] {
                    b'0'..=b'9' => {
                        seen_digit = true;
                        i += 1;
                    }
                    b'.' if !seen_dot => {
                        seen_dot = true;
                        i += 1;
                    }
                    _ => break,
                }
            }
            if !seen_digit {
                return None;
            }
            let num: f64 = v[start..i].parse().ok()?;
            // Long unit spellings beside the short ones
            // (wave 102 batch A): `"90 seconds"` /
            // `"1 minute 30 seconds"` stated no wait.
            // Longest match wins, a space may separate
            // the count from its unit, and the unit
            // must end at a token boundary.
            let unit_rest = v[i..].trim_start_matches(' ');
            let skipped = v[i..].len() - unit_rest.len();
            const UNITS: &[(&str, f64)] = &[
                ("milliseconds", 0.001),
                ("millisecond", 0.001),
                ("seconds", 1.0),
                ("second", 1.0),
                ("minutes", 60.0),
                ("minute", 60.0),
                ("hours", 3_600.0),
                ("hour", 3_600.0),
                ("days", 86_400.0),
                ("day", 86_400.0),
                ("weeks", 604_800.0),
                ("week", 604_800.0),
                ("secs", 1.0),
                ("sec", 1.0),
                ("mins", 60.0),
                ("min", 60.0),
                ("hrs", 3_600.0),
                ("hr", 3_600.0),
                ("ms", 0.001),
                ("s", 1.0),
                ("m", 60.0),
                ("h", 3_600.0),
                ("d", 86_400.0),
                ("w", 604_800.0),
            ];
            let mut matched = None;
            for (unit, secs) in UNITS {
                if let Some(tail) = unit_rest.strip_prefix(unit) {
                    if tail
                        .bytes()
                        .next()
                        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                    {
                        continue;
                    }
                    matched = Some((*secs, skipped + unit.len()));
                    break;
                }
            }
            let (unit_secs, len) = matched?;
            i += len;
            total_secs += num * unit_secs;
            components += 1;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            // Wave 108 batch A: a comma or `and` joins
            // compound components (`1m, 30s`), as the
            // message-text compound already reads.
            if i < bytes.len() && bytes[i] == b',' {
                i += 1;
                while i < bytes.len() && bytes[i] == b' ' {
                    i += 1;
                }
            } else if v[i..].starts_with("and ") {
                i += 4;
                while i < bytes.len() && bytes[i] == b' ' {
                    i += 1;
                }
            }
        }
        if components == 0 {
            return None;
        }
        clamped(total_secs)
    }
    fn seconds_value(value: &serde_json::Value, now_unix_secs: u64) -> Option<Duration> {
        // Wave 91 batch A (L1): an epoch-shaped
        // `retry_after` (seconds or milliseconds by
        // magnitude) is an instant, sanity-windowed like
        // `reset_at` — clamping it as a duration cooled
        // a full day for a ten-minute wait, and a past
        // epoch cooled a day for no wait at all.
        // Plausible epoch magnitudes only (seconds to
        // ~year 5138, milliseconds likewise): an absurd
        // 1e300 is a duration claim and keeps the one-day
        // clamp, never a far-future instant.
        let epoch_shaped = match value {
            serde_json::Value::Number(n) => n
                .as_f64()
                .is_some_and(|n| (1_000_000_000.0..100_000_000_000_000.0).contains(&n)),
            serde_json::Value::String(s) => s
                .trim()
                .parse::<f64>()
                .is_ok_and(|n| (1_000_000_000.0..100_000_000_000_000.0).contains(&n)),
            _ => false,
        };
        if epoch_shaped {
            return instant_value(value, now_unix_secs);
        }
        // Wave 116 batch A: a protobuf Duration
        // object (`{"seconds": 60, "nanos": …}`)
        // states the same wait as its string form.
        if let serde_json::Value::Object(map) = value {
            let secs = map.get("seconds").and_then(serde_json::Value::as_f64);
            let nanos = map
                .get("nanos")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            if let Some(secs) = secs {
                return clamped(secs + nanos / 1_000_000_000.0);
            }
            return None;
        }
        match value {
            serde_json::Value::Number(n) => clamped(n.as_f64()?),
            serde_json::Value::String(s) => {
                let s = s.trim();
                s.parse::<f64>()
                    .ok()
                    .and_then(clamped)
                    .or_else(|| duration_string(s))
            }
            _ => None,
        }
    }
    fn millis_value(value: &serde_json::Value, now_unix_secs: u64) -> Option<Duration> {
        if value.is_object() {
            return seconds_value(value, now_unix_secs);
        }
        let ms = match value {
            serde_json::Value::Number(n) => n.as_f64()?,
            // Wave 107 batch A: a duration-suffixed
            // string (`"60s"`, `"60000ms"`) in the
            // millisecond field states the same wait
            // the seconds field already reads.
            serde_json::Value::String(s) => match s.trim().parse::<f64>() {
                Ok(ms) => ms,
                Err(_) => return duration_string(s),
            },
            _ => return None,
        };
        // Epoch-shaped milliseconds (or epoch seconds in
        // the millisecond field): an instant, as above.
        if (1_000_000_000.0..100_000_000_000_000.0).contains(&ms) {
            return instant_value(value, now_unix_secs);
        }
        clamped(ms / 1000.0)
    }
    fn instant_value(value: &serde_json::Value, now_unix_secs: u64) -> Option<Duration> {
        let epoch_secs = match value {
            serde_json::Value::Number(n) => epoch_number(n.as_f64()?)?,
            serde_json::Value::String(s) => {
                let s = s.trim();
                match s.parse::<f64>() {
                    Ok(n) => epoch_number(n)?,
                    Err(_) => parse_rfc3339_epoch_secs(s)?,
                }
            }
            _ => return None,
        };
        let wait = epoch_secs - now_unix_secs as f64;
        // Sanity window: a reset in the past, or more
        // than 7 days out, is garbage/clock skew, not a
        // stated wait to cool on.
        if wait <= 0.0 || wait > 7.0 * 86_400.0 {
            return None;
        }
        clamped(wait)
    }
    /// Epoch seconds vs milliseconds by magnitude; a
    /// small number is neither (it is not an instant).
    fn epoch_number(n: f64) -> Option<f64> {
        if !n.is_finite() || n < 1_000_000_000.0 {
            None
        } else if n >= 1_000_000_000_000.0 {
            Some(n / 1000.0)
        } else {
            Some(n)
        }
    }
    let mut best: Option<Duration> = None;
    let mut consider = |candidate: Option<Duration>| {
        if let Some(candidate) = candidate {
            best = Some(best.map_or(candidate, |b: Duration| b.max(candidate)));
        }
    };
    if let Some(text) = body.as_str() {
        consider(parse_stated_wait(text).and_then(|d| clamped(d.as_secs_f64())));
        return best;
    }
    // Wave 109 batch A: every container the other
    // error readers judge states its wait in the same
    // fields, in any nesting order — GraphQL
    // `extensions`, an `error`/`detail`/`errors`
    // container nested under another container. The
    // one-level expansions before missed exactly
    // those (a wait in `extensions` paced nothing).
    // Bounded depth/count, as the in-stream reader.
    fn collect_containers<'a>(
        value: &'a serde_json::Value,
        depth: u32,
        containers: &mut Vec<(&'a serde_json::Value, bool)>,
        texts: &mut Vec<&'a str>,
    ) {
        if depth > 32 || containers.len() > 1024 {
            return;
        }
        if let Some(text) = value.as_str() {
            texts.push(text);
            return;
        }
        if let Some(entries) = value.as_array() {
            for entry in entries {
                collect_containers(entry, depth + 1, containers, texts);
            }
            return;
        }
        if !value.is_object() {
            return;
        }
        containers.push((value, false));
        // `details` entries are not full containers:
        // their bare `retryDelay` string keeps its
        // duration-only reading in the per-container
        // loop below (a bare "57" states no wait).
        // Wave 116 batch A: the Azure `innererror`
        // and the other standard containers state
        // the wait in the same fields.
        for field in [
            "error",
            "detail",
            "details",
            "errors",
            "extensions",
            "error_info",
            "info",
            "errorInfo",
            // Wave 118 batch A: camelCase and
            // root-cause container spellings.
            "innerError",
            "errorDetails",
            "errorDetail",
            "error_detail",
            "sub_error",
            "subError",
            "root_cause",
            "rootCause",
            "caused_by",
            "causedBy",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba envelope containers.
            "Response",
            "Error",
            // Wave 121 batch A: the Responses-API
            // `response.error` and gateway
            // `upstream_error`/`provider_error`
            // envelope containers state the verdict
            // in their entries, as `Response.Error`
            // already did.
            "response",
            "upstream_error",
            "upstreamError",
            "provider_error",
            "providerError",
            "raw_error",
            "rawError",
            "original_error",
            "originalError",
            "nested_error",
            "nestedError",
            "error_response",
            "errorResponse",
            "inner_exception",
            "innerException",
            "gateway_error",
            "gatewayError",
            "downstream_error",
            "downstreamError",
            // Wave 123 batch A: problem/failure/child-error/wrapped/response-error containers.
            "problem",
            "issue",
            "failure",
            "error_list",
            "errorList",
            "error_object",
            "errorObject",
            "error_body",
            "errorBody",
            "error_payload",
            "errorPayload",
            "error_data",
            "errorData",
            "error_result",
            "errorResult",
            "causes",
            // Wave 127 batch A: plural error
            // containers beside errors/causes.
            "exceptions",
            "failures",
            "problems",
            "issues",
            "faults",
            // Wave 128 batch A: diagnostics/violations/
            // reasons/messages containers and the
            // payload/body wrappers beside errors/causes.
            "diagnostics",
            "violations",
            "reasons",
            "messages",
            "payload",
            "body",
            "output",
            "envelope",
            "meta",
            // Wave 130 batch A: a stated wait
            // nested under a headers object paced
            // nothing beside the meta wrapper.
            "headers",
            "inner",
            "nested",
            "child_error",
            "childError",
            "suberror",
            "sub_errors",
            "subErrors",
            "wrapped_error",
            "wrappedError",
            "underlying_error",
            "underlyingError",
            "source_error",
            "sourceError",
            "base_error",
            "baseError",
            "parent_error",
            "parentError",
            "error_envelope",
            "errorEnvelope",
            "problem_detail",
            "problemDetail",
            "problem_details",
            "problemDetails",
            "root_error",
            "rootError",
            "outer_error",
            "outerError",
            "external_error",
            "externalError",
            "response_error",
            "responseError",
            "http_error",
            "httpError",
            "service_error",
            "serviceError",
            "api_error",
            "apiError",
            "platform_error",
            "platformError",
            "vendor_error",
            "vendorError",
            "upstream_response",
            "upstreamResponse",
            "provider_response",
            "providerResponse",
            "gateway_response",
            "gatewayResponse",
            "response_body",
            "responseBody",
            "error_details",
            "error_chain",
            "errorChain",
            "errordetails",
            "innererror",
            "inner_error",
            "data",
            "result",
            "fault",
            "exception",
            "cause",
            "metadata",
        ] {
            match value.get(field) {
                Some(child @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
                    // Wave 127 batch A: a `details`
                    // entry states its wait in the
                    // full field families its error
                    // container twin does (only a
                    // subset read before, so
                    // available_in / retry_after_
                    // minutes / throttle_ms inside
                    // details paced nothing); flagged
                    // so its bare retryDelay string
                    // keeps the duration-only reading
                    // below.
                    if field == "details" {
                        let before = containers.len();
                        collect_containers(child, depth + 1, containers, texts);
                        for entry in &mut containers[before..] {
                            if std::ptr::eq(entry.0, child)
                                || matches!(child, serde_json::Value::Array(entries)
                                    if entries.iter().any(|e| std::ptr::eq(e, entry.0)))
                            {
                                entry.1 = true;
                            }
                        }
                    } else {
                        collect_containers(child, depth + 1, containers, texts);
                    }
                }
                // Wave 121 batch A: a string container
                // states the wait as its object twin
                // does.
                Some(serde_json::Value::String(text)) => {
                    texts.push(text);
                }
                _ => {}
            }
        }
    }
    let mut containers: Vec<(&serde_json::Value, bool)> = Vec::new();
    let mut container_texts: Vec<&str> = Vec::new();
    collect_containers(body, 0, &mut containers, &mut container_texts);
    for text in container_texts {
        consider(parse_stated_wait(text).and_then(|d| clamped(d.as_secs_f64())));
    }
    for (container, from_details) in containers {
        for field in [
            "retry_after",
            "retryAfter",
            "retry_after_seconds",
            "retryAfterSeconds",
            // Wave 98 batch A: the same stated wait
            // under these field spellings.
            "retry_in_seconds",
            "retryInSeconds",
            "retry_in",
            "retryIn",
            // Wave 118 batch A: reset-in / try-again-in
            // spellings of the same wait.
            "reset_in",
            "resetIn",
            "resets_in",
            "resetsIn",
            "try_again_in",
            "tryAgainIn",
            "cooldown_seconds",
            "cooldownSeconds",
            "wait_seconds",
            "reset_in_seconds",
            "resets_in_seconds",
            // Wave 102 batch A: the delay spelling at
            // top level (it only read inside Google
            // `details[]` before).
            "retry_delay",
            "retryDelay",
            "retry_delay_seconds",
            "delay_seconds",
            // Wave 103 batch A: `*_secs`, reset-after,
            // and backoff spellings of the same wait.
            "retry_after_secs",
            "retryAfterSecs",
            "reset_after_seconds",
            "reset_after",
            "resetAfter",
            "backoff_seconds",
            // Wave 104 batch A: the header spelling
            // stated as a body field.
            "retry-after",
            "x-retry-after",
            "retry-after-seconds",
            // Wave 108 batch A: camelCase twins of the
            // seconds fields above.
            "waitSeconds",
            "resetInSeconds",
            "resetsInSeconds",
            "delaySeconds",
            "backoffSeconds",
            "resetAfterSeconds",
            "retryDelaySeconds",
            // Wave 120 batch A: the Hugging Face
            // model-loading estimate and the
            // available/next-retry spellings state
            // the same wait in seconds.
            "estimated_time",
            "estimatedTime",
            "available_in_seconds",
            "availableInSeconds",
            "available_in",
            "availableIn",
            "next_retry_in_seconds",
            "nextRetryInSeconds",
            "next_retry_in",
            "nextRetryIn",
            // Wave 121 batch A: the window-reset /
            // cooldown-remaining spellings state the
            // same wait in seconds.
            "window_reset_in",
            "windowResetIn",
            "cooldown_remaining_seconds",
            "cooldownRemainingSeconds",
            "remaining_cooldown_seconds",
            "remainingCooldownSeconds",
            "cooldown_remaining",
            // Wave 122 batch A: try-again / wait-time / limit-and-quota-reset remaining fields.
            "try_again_in_seconds",
            "tryAgainInSeconds",
            "wait_time_seconds",
            "waitTimeSeconds",
            "retry_wait_seconds",
            "retryWaitSeconds",
            "seconds_until_retry",
            "secondsUntilRetry",
            "seconds_to_wait",
            "secondsToWait",
            "limit_reset_in_seconds",
            "limitResetInSeconds",
            "quota_reset_in_seconds",
            "quotaResetInSeconds",
            "window_reset_seconds",
            "windowResetSeconds",
            "window_reset_in_seconds",
            "windowResetInSeconds",
            "cooldownRemaining",
            // Wave 123 batch A: next-attempt / reset-seconds / pause / blocked-for remaining fields.
            "next_attempt_in",
            "nextAttemptIn",
            "unblock_in_seconds",
            "unblockInSeconds",
            "throttle_reset_seconds",
            "throttleResetSeconds",
            "rate_limit_reset_seconds",
            "rateLimitResetSeconds",
            "quota_reset_seconds",
            "quotaResetSeconds",
            "limit_reset_seconds",
            "limitResetSeconds",
            "pause_seconds",
            "pauseSeconds",
            "sleep_seconds",
            "sleepSeconds",
            "hold_seconds",
            "holdSeconds",
            "blocked_for_seconds",
            "blockedForSeconds",
            "banned_for_seconds",
            "bannedForSeconds",
            "suspended_for_seconds",
            "suspendedForSeconds",
            "locked_for_seconds",
            "lockedForSeconds",
            "retry_secs",
            "retrySecs",
            "wait_secs",
            "waitSecs",
            "cooldown_secs",
            "cooldownSecs",
            "backoff_secs",
            "backoffSecs",
            "delay_secs",
            "delaySecs",
            "seconds_to_retry",
            "secondsToRetry",
            "seconds_remaining",
            "secondsRemaining",
            "remaining_seconds",
            "remainingSeconds",
            "time_remaining",
            "timeRemaining",
            "time_to_retry",
            "timeToRetry",
            "time_until_retry",
            "timeUntilRetry",
            "time_until_reset",
            "timeUntilReset",
            "quota_reset_in",
            "quotaResetIn",
            "rate_limit_reset_in",
            "rateLimitResetIn",
            "limit_reset_in",
            "limitResetIn",
            "throttle_reset_in",
            "throttleResetIn",
            "unblocked_in",
            "unblockedIn",
            "resumes_in",
            "resumesIn",
            "reopen_in",
            "reopenIn",
            "refresh_in",
            "refreshIn",
            "renew_in",
            "renewIn",
            "earliest_retry_in",
            "earliestRetryIn",
            // Wave 124 batch A: wait-time / retry-wait /
            // wait-for / block / reset seconds fields.
            "wait_time",
            "waitTime",
            "retry_wait",
            "retryWait",
            "wait_for_seconds",
            "waitForSeconds",
            "block_seconds",
            "blockSeconds",
            "reset_seconds",
            "resetSeconds",
            // Wave 127 batch A: throttle / available-
            // after / cooldown-for / next-available
            // seconds fields beside available_in.
            "throttle_seconds",
            "throttleSeconds",
            "throttled_for_seconds",
            "throttledForSeconds",
            "available_after_seconds",
            "availableAfterSeconds",
            "cooldown_for_seconds",
            "cooldownForSeconds",
            "pause_for_seconds",
            "pauseForSeconds",
            "unavailable_for_seconds",
            "unavailableForSeconds",
            "next_available_in",
            "nextAvailableIn",
            // Wave 128 batch A: the throttle-delay
            // seconds field beside throttle_seconds.
            "throttle_delay",
            "throttleDelay",
            "throttle_delay_seconds",
            "throttleDelaySeconds",
            // Wave 129 batch A: the bare delay/wait/
            // cooldown/backoff and available-after/
            // wait-for/pause-for fields beside their
            // _seconds twins (a stated wait in the
            // bare field paced nothing).
            "delay",
            "wait",
            "cooldown",
            "backoff",
            "available_after",
            "availableAfter",
            "wait_for",
            "waitFor",
            "pause_for",
            // Wave 130 batch A: the bare throttle/
            // sleep/pause fields beside delay/wait/
            // cooldown/backoff and their _seconds
            // twins paced nothing.
            "throttle",
            "sleep",
            "sleep_for",
            "pause",
            // Wave 131 batch A: the resets-after and
            // unlock-after/in seconds fields beside
            // reset_after paced nothing.
            "resets_after",
            "resetsAfter",
            "resets_after_seconds",
            "resetsAfterSeconds",
            "unlock_after",
            "unlockAfter",
            "unlock_in",
            "unlockIn",
            // Wave 132 batch A: the reset-after
            // seconds fields (the Discord
            // x-ratelimit-reset-after spelling and
            // its rate-limit twins) and the
            // unlock-after-seconds / unlocks-in /
            // unblock-after / unblocks-in seconds
            // fields beside resets_after /
            // unlock_in paced nothing.
            "x-ratelimit-reset-after",
            "x-rate-limit-reset-after",
            "ratelimit-reset-after",
            "rate-limit-reset-after",
            "unlock_after_seconds",
            "unlockAfterSeconds",
            "unlocks_in",
            "unlocksIn",
            "unblock_after",
            "unblockAfter",
            "unblocks_in",
            "unblocksIn",
            "pauseFor",
        ] {
            if let Some(value) = container.get(field) {
                // A details entry's bare retryDelay
                // string ("57") states no wait: the
                // Gemini duration spelling needs its
                // unit, judged in the details loop
                // below. Every other field reads as
                // its container twin does.
                if from_details
                    && matches!(field, "retry_delay" | "retryDelay")
                    && value.is_string()
                {
                    continue;
                }
                consider(seconds_value(value, now_unix_secs));
            }
        }
        // Wave 118 batch A: minute spellings beside
        // the seconds fields they mirror; a plain
        // count is minutes, a duration string states
        // its own unit.
        for field in [
            "retry_after_minutes",
            "retryAfterMinutes",
            "retry_in_minutes",
            "retryInMinutes",
            "wait_minutes",
            "waitMinutes",
            "cooldown_minutes",
            "cooldownMinutes",
            "reset_in_minutes",
            "resetInMinutes",
            "delay_minutes",
            "delayMinutes",
            "backoff_minutes",
            "backoffMinutes",
        ] {
            if let Some(value) = container.get(field) {
                let wait = match value {
                    serde_json::Value::Number(n) => {
                        n.as_f64().and_then(|minutes| clamped(minutes * 60.0))
                    }
                    serde_json::Value::String(text) => match text.trim().parse::<f64>() {
                        Ok(minutes) => clamped(minutes * 60.0),
                        Err(_) => duration_string(text),
                    },
                    _ => None,
                };
                consider(wait);
            }
        }
        // Wave 119 batch A: hour spellings beside
        // the minute fields they mirror; a plain
        // count is hours, a duration string states
        // its own unit.
        for field in [
            "retry_after_hours",
            "retryAfterHours",
            "retry_in_hours",
            "retryInHours",
            "wait_hours",
            "waitHours",
            "cooldown_hours",
            "cooldownHours",
            "reset_in_hours",
            "resetInHours",
            "try_again_in_hours",
            "tryAgainInHours",
            "delay_hours",
            "delayHours",
            "backoff_hours",
            "backoffHours",
        ] {
            if let Some(value) = container.get(field) {
                let wait = match value {
                    serde_json::Value::Number(n) => {
                        n.as_f64().and_then(|hours| clamped(hours * 3600.0))
                    }
                    serde_json::Value::String(text) => match text.trim().parse::<f64>() {
                        Ok(hours) => clamped(hours * 3600.0),
                        Err(_) => duration_string(text),
                    },
                    _ => None,
                };
                consider(wait);
            }
        }
        // Wave 120 batch A: day spellings beside
        // the hour fields they mirror; a plain
        // count is days, a duration string states
        // its own unit (the one-day clamp bounds it).
        for field in [
            "retry_after_days",
            "retryAfterDays",
            "retry_in_days",
            "retryInDays",
            "wait_days",
            "waitDays",
            "cooldown_days",
            "cooldownDays",
            "reset_in_days",
            "resetInDays",
            "delay_days",
            "delayDays",
            "backoff_days",
            "backoffDays",
        ] {
            if let Some(value) = container.get(field) {
                let wait = match value {
                    serde_json::Value::Number(n) => {
                        n.as_f64().and_then(|days| clamped(days * 86_400.0))
                    }
                    serde_json::Value::String(text) => match text.trim().parse::<f64>() {
                        Ok(days) => clamped(days * 86_400.0),
                        Err(_) => duration_string(text),
                    },
                    _ => None,
                };
                consider(wait);
            }
        }
        // Millisecond spellings beside the seconds
        // fields they mirror (wave 102 batch A).
        for field in [
            "retry_after_ms",
            "retryAfterMs",
            "wait_ms",
            "cooldown_ms",
            "retry_in_ms",
            "reset_in_ms",
            "retry_delay_ms",
            "delay_ms",
            "backoff_ms",
            // Wave 104 batch A: header-spelling and
            // reset-after millisecond fields.
            "retry-after-ms",
            "x-retry-after-ms",
            "reset_after_ms",
            // Wave 126 batch A: available-in /
            // throttle millisecond fields beside
            // reset_in_ms paced nothing.
            "available_in_ms",
            "availableInMs",
            "throttle_ms",
            "throttleMs",
            "throttled_ms",
            "throttledMs",
            // Wave 108 batch A: camelCase twins of the
            // millisecond fields above, and the millis
            // spellings.
            "waitMs",
            "cooldownMs",
            "retryInMs",
            "resetInMs",
            "retryDelayMs",
            "delayMs",
            "backoffMs",
            "resetAfterMs",
            "retry_after_millis",
            "retryAfterMillis",
            "retry_in_millis",
            "retryInMillis",
            "delay_millis",
            "delayMillis",
            "wait_millis",
            "waitMillis",
            "cooldown_millis",
            "cooldownMillis",
            // Wave 123 batch A: cooldown-remaining / wait-time / pause millisecond fields.
            "cooldown_remaining_ms",
            "cooldownRemainingMs",
            "wait_time_ms",
            "waitTimeMs",
            "backoff_time_ms",
            "backoffTimeMs",
            "pause_ms",
            "pauseMs",
            "sleep_ms",
            "sleepMs",
            "hold_ms",
            "holdMs",
            "blocked_for_ms",
            "blockedForMs",
            "banned_for_ms",
            "bannedForMs",
            "suspended_for_ms",
            "suspendedForMs",
            "locked_for_ms",
            "lockedForMs",
            "next_attempt_in_ms",
            "nextAttemptInMs",
            "quota_reset_ms",
            "quotaResetMs",
            "rate_limit_reset_ms",
            "rateLimitResetMs",
            "limit_reset_ms",
            "limitResetMs",
            "throttle_reset_ms",
            "throttleResetMs",
            // Wave 124 batch A: the retry-ms spelling.
            "retry_ms",
            "retryMs",
            // Wave 127 batch A: available-after /
            // wait-for / reset-in millisecond fields
            // beside available_in_ms.
            "available_after_ms",
            "availableAfterMs",
            "wait_for_ms",
            "waitForMs",
            "quota_reset_in_ms",
            "quotaResetInMs",
            "limit_reset_in_ms",
            "limitResetInMs",
            "window_reset_in_ms",
            "windowResetInMs",
        ] {
            if let Some(value) = container.get(field) {
                consider(millis_value(value, now_unix_secs));
            }
        }
        for field in [
            "reset_at",
            "resets_at",
            "retry_at",
            "resetAt",
            "resetsAt",
            "retryAt",
            // Wave 108 batch A: the available-at /
            // next-retry instant spellings, and the
            // epoch-millisecond field spellings (the
            // instant reader judges magnitude).
            "available_at",
            "availableAt",
            "next_retry_at",
            "nextRetryAt",
            "retry_time",
            "retryTime",
            "reset_time",
            "resetTime",
            "quota_reset_at",
            "quotaResetAt",
            "retry_at_ms",
            "reset_at_ms",
            "resets_at_ms",
            "available_at_ms",
            // Wave 121 batch A: the cooldown-until /
            // retry-after-at / next-available instant
            // spellings beside `available_at`.
            "cooldown_until",
            "cooldownUntil",
            "retry_after_at",
            "retryAfterAt",
            "next_available_at",
            "nextAvailableAt",
            "try_again_at",
            "tryAgainAt",
            "wait_until",
            "waitUntil",
            "unavailable_until",
            "unavailableUntil",
            "blocked_until",
            // Wave 122 batch A: limit/window-reset, unblocked, cooldown-end, throttled/limited-until instant fields.
            "limit_reset_at",
            "limitResetAt",
            "window_reset_at",
            "windowResetAt",
            "unblocked_at",
            "unblockedAt",
            "cooldown_ends_at",
            "cooldownEndsAt",
            "cooldown_end_at",
            "cooldownEndAt",
            "next_attempt_at",
            "nextAttemptAt",
            "throttled_until",
            "throttledUntil",
            "limited_until",
            "limitedUntil",
            "resume_at",
            "resumeAt",
            "resumes_at",
            "resumesAt",
            "blockedUntil",
            // Wave 123 batch A: banned/suspended/locked-until, retry-not-before, allowance/usage/credit reset instant fields.
            "unblock_at",
            "unblockAt",
            "rate_limit_reset_at",
            "rateLimitResetAt",
            "throttle_reset_at",
            "throttleResetAt",
            "banned_until",
            "bannedUntil",
            "suspended_until",
            "suspendedUntil",
            "locked_until",
            "lockedUntil",
            "pause_until",
            "pauseUntil",
            "hold_until",
            "holdUntil",
            "retry_not_before",
            "retryNotBefore",
            "earliest_retry_at",
            "earliestRetryAt",
            "reopen_at",
            "reopenAt",
            "reopens_at",
            "reopensAt",
            "refresh_at",
            "refreshAt",
            "refreshes_at",
            "refreshesAt",
            "renew_at",
            "renewAt",
            "renewal_at",
            "renewalAt",
            "quota_reset_time",
            "quotaResetTime",
            "rate_limit_reset_time",
            "rateLimitResetTime",
            "limit_reset_time",
            "limitResetTime",
            "window_reset_time",
            "windowResetTime",
            "throttle_reset_time",
            "throttleResetTime",
            "next_window_at",
            "nextWindowAt",
            "allowance_reset_at",
            "allowanceResetAt",
            "usage_reset_at",
            "usageResetAt",
            "credit_reset_at",
            "creditResetAt",
            "billing_reset_at",
            "billingResetAt",
            "daily_reset_at",
            "dailyResetAt",
            "monthly_reset_at",
            "monthlyResetAt",
            "hourly_reset_at",
            "hourlyResetAt",
            // Wave 124 batch A: the not-before instant
            // beside retry-not-before.
            "not_before",
            "notBefore",
            // Wave 129 batch A: the unlock instant
            // and the rate-limit-reset epoch fields
            // beside reset_at/cooldown_until.
            "unlock_at",
            "unlockAt",
            "rate_limit_reset",
            "rateLimitReset",
            "x-ratelimit-reset",
            // Wave 130 batch A: the x-rate-limit-
            // reset spelling beside x-ratelimit-
            // reset, the next-available and
            // unlocks-at instants beside
            // available_at/unlock_at paced nothing.
            "x-rate-limit-reset",
            "next_available",
            "nextAvailable",
            "unlocks_at",
            "unlocksAt",
            // Wave 131 batch A: the unblocks-at
            // instant beside unlocks_at/unblock_at.
            "unblocks_at",
            "unblocksAt",
            "ratelimit-reset",
        ] {
            if let Some(value) = container.get(field) {
                consider(instant_value(value, now_unix_secs));
            }
        }
        // `details` as one object states the same
        // RetryInfo as the array spelling (wave 102
        // batch A).
        let detail_objects: Vec<&serde_json::Value> = match container.get("details") {
            Some(serde_json::Value::Array(details)) => details.iter().collect(),
            Some(detail @ serde_json::Value::Object(_)) => vec![detail],
            _ => Vec::new(),
        };
        {
            for detail in detail_objects {
                for field in ["retryDelay", "retry_delay"] {
                    match detail.get(field) {
                        Some(serde_json::Value::String(s)) => consider(duration_string(s)),
                        Some(value) => consider(seconds_value(value, now_unix_secs)),
                        None => {}
                    }
                }
                // Wave 107 batch A: a `details[]` entry
                // states the wait in the other fields
                // too, not only `retryDelay`
                // (`details: [{retry_after: 90}]` paced
                // nothing). The bare `retryDelay` string
                // above keeps its duration-only reading.
                for field in [
                    "retry_after",
                    "retryAfter",
                    "retry_in",
                    "retryIn",
                    "cooldown_seconds",
                    "wait_seconds",
                    "reset_in_seconds",
                ] {
                    if let Some(value) = detail.get(field) {
                        consider(seconds_value(value, now_unix_secs));
                    }
                }
                for field in ["retry_after_ms", "retryAfterMs", "cooldown_ms", "wait_ms"] {
                    if let Some(value) = detail.get(field) {
                        consider(millis_value(value, now_unix_secs));
                    }
                }
                for field in ["reset_at", "resets_at", "retry_at", "resetAt", "retryAt"] {
                    if let Some(value) = detail.get(field) {
                        consider(instant_value(value, now_unix_secs));
                    }
                }
                for field in [
                    "message",
                    "msg",
                    "description",
                    "title",
                    "faultstring",
                    "errmsg",
                    "errMsg",
                    "statusMessage",
                    "status_message",
                    "error_text",
                    // Wave 118 batch A: camelCase message
                    // field spellings.
                    "errorText",
                    "err_msg",
                    "error_msg",
                    "errMessage",
                    "err_message",
                    "errorMsg",
                    "faultString",
                    "fault_string",
                    "reason",
                    // Wave 119 batch A: capitalised
                    // Tencent/Alibaba message spelling.
                    "Message",
                    "detail_message",
                    "detailMessage",
                    "display_message",
                    "displayMessage",
                    "user_message",
                    "userMessage",
                    "developer_message",
                    "developerMessage",
                    "message_text",
                    "messageText",
                    "upstream_message",
                    "upstreamMessage",
                    "provider_message",
                    "providerMessage",
                    "error_detail",
                    // Wave 123 batch A: reason/failure/summary/public/client message fields.
                    "reason_message",
                    "reasonMessage",
                    "failure_message",
                    "failureMessage",
                    "fault_message",
                    "faultMessage",
                    "exception_message",
                    "exceptionMessage",
                    "cause_message",
                    "causeMessage",
                    "root_cause_message",
                    "rootCauseMessage",
                    "summary",
                    "error_summary",
                    "errorSummary",
                    "short_message",
                    "shortMessage",
                    "long_message",
                    "longMessage",
                    "full_message",
                    "fullMessage",
                    "raw_message",
                    "rawMessage",
                    "original_message",
                    "originalMessage",
                    "nested_message",
                    "nestedMessage",
                    "inner_message",
                    "innerMessage",
                    "child_message",
                    "childMessage",
                    "public_message",
                    "publicMessage",
                    "client_message",
                    "clientMessage",
                    "friendly_message",
                    "friendlyMessage",
                    "human_message",
                    "humanMessage",
                    "readable_message",
                    "readableMessage",
                    "localized_message",
                    "localizedMessage",
                    "problem_message",
                    "problemMessage",
                    "issue_message",
                    "issueMessage",
                    "service_message",
                    "serviceMessage",
                    "api_message",
                    "apiMessage",
                    "platform_message",
                    "platformMessage",
                    "vendor_message",
                    "vendorMessage",
                    "result_message",
                    "resultMessage",
                    "response_message",
                    "responseMessage",
                    "status_detail",
                    "statusDetail",
                    "message_detail",
                    "messageDetail",
                    "message_body",
                    "messageBody",
                    "message_content",
                    "messageContent",
                    "explanation",
                    "reason_text",
                    "hint",
                    "note",
                    "err",
                    "error_string",
                    "msg_text",
                    "status_text",
                    "statusText",
                    "desc",
                    "content",
                    "value",
                    "label",
                    "debug_message",
                    "detail_text",
                    "text_message",
                    "text",
                    "failure_reason",
                    "error_reason",
                    "reasonText",
                    "error_explanation",
                    "errorExplanation",
                ] {
                    if let Some(message) = detail.get(field).and_then(serde_json::Value::as_str) {
                        consider(parse_stated_wait(message).and_then(|d| clamped(d.as_secs_f64())));
                    }
                    // Wave 121 batch A: OData message object.
                    if let Some(message) = detail
                        .get(field)
                        .and_then(|message| message.get("value"))
                        .and_then(serde_json::Value::as_str)
                    {
                        consider(parse_stated_wait(message).and_then(|d| clamped(d.as_secs_f64())));
                    }
                }
            }
        }
        // `message`, and the FastAPI-style `detail`
        // string beside it (wave 97 batch A).
        for field in [
            "message",
            "detail",
            // Wave 108 batch A: message-field spellings.
            "error_message",
            "errorMessage",
            "error_description",
            "errorDescription",
            // Wave 116 batch A: the remaining
            // message-field spellings, and a prose
            // `reason` stating the wait.
            "msg",
            "description",
            "title",
            "faultstring",
            "errmsg",
            "errMsg",
            "statusMessage",
            "status_message",
            "error_text",
            // Wave 118 batch A: camelCase message
            // field spellings.
            "errorText",
            "err_msg",
            "error_msg",
            "errMessage",
            "err_message",
            "errorMsg",
            "faultString",
            "fault_string",
            "reason",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba message spelling.
            "Message",
            "detail_message",
            "detailMessage",
            "display_message",
            "displayMessage",
            "user_message",
            "userMessage",
            "developer_message",
            "developerMessage",
            "message_text",
            "messageText",
            "upstream_message",
            "upstreamMessage",
            "provider_message",
            "providerMessage",
            "error_detail",
            // Wave 123 batch A: reason/failure/summary/public/client message fields.
            "reason_message",
            "reasonMessage",
            "failure_message",
            "failureMessage",
            "fault_message",
            "faultMessage",
            "exception_message",
            "exceptionMessage",
            "cause_message",
            "causeMessage",
            "root_cause_message",
            "rootCauseMessage",
            "summary",
            "error_summary",
            "errorSummary",
            "short_message",
            "shortMessage",
            "long_message",
            "longMessage",
            "full_message",
            "fullMessage",
            "raw_message",
            "rawMessage",
            "original_message",
            "originalMessage",
            "nested_message",
            "nestedMessage",
            "inner_message",
            "innerMessage",
            "child_message",
            "childMessage",
            "public_message",
            "publicMessage",
            "client_message",
            "clientMessage",
            "friendly_message",
            "friendlyMessage",
            "human_message",
            "humanMessage",
            "readable_message",
            "readableMessage",
            "localized_message",
            "localizedMessage",
            "problem_message",
            "problemMessage",
            "issue_message",
            "issueMessage",
            "service_message",
            "serviceMessage",
            "api_message",
            "apiMessage",
            "platform_message",
            "platformMessage",
            "vendor_message",
            "vendorMessage",
            "result_message",
            "resultMessage",
            "response_message",
            "responseMessage",
            "status_detail",
            "statusDetail",
            "message_detail",
            "messageDetail",
            "message_body",
            "messageBody",
            "message_content",
            "messageContent",
            "explanation",
            "reason_text",
            "hint",
            "note",
            "err",
            "error_string",
            "msg_text",
            "status_text",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            "text",
            "failure_reason",
            "error_reason",
            "reasonText",
            "error_explanation",
            "errorExplanation",
        ] {
            if let Some(message) = container.get(field).and_then(serde_json::Value::as_str) {
                consider(parse_stated_wait(message).and_then(|d| clamped(d.as_secs_f64())));
            }
            // Wave 121 batch A: OData message object.
            if let Some(message) = container
                .get(field)
                .and_then(|message| message.get("value"))
                .and_then(serde_json::Value::as_str)
            {
                consider(parse_stated_wait(message).and_then(|d| clamped(d.as_secs_f64())));
            }
        }
    }
    // A choice-level error states its wait the same way
    // (wave 97 batch A; the content-filter verdict
    // already reads choice errors).
    if let Some(choices) = body.get("choices").and_then(serde_json::Value::as_array) {
        for choice in choices {
            if let Some(error) = choice.get("error") {
                consider(body_stated_wait_at(
                    &serde_json::json!({ "error": error }),
                    now_unix_secs,
                ));
            }
        }
    }
    best
}

/// Parse an RFC 3339 timestamp (`2026-11-27T12:01:05Z`,
/// optional fractional seconds, `Z` or `±HH:MM` offset)
/// into Unix epoch seconds. Pure arithmetic
/// (days-from-civil); no date crate. The day must exist
/// in the month, leap years included.
fn parse_rfc3339_epoch_secs(v: &str) -> Option<f64> {
    let b = v.as_bytes();
    // Wave 106 batch A: omitted seconds
    // (`2026-11-27T12:01Z`, 17 bytes) states the
    // same instant.
    if b.len() < 17 {
        return None;
    }
    let num = |from: usize, len: usize| -> Option<i64> { v.get(from..from + len)?.parse().ok() };
    let year = num(0, 4)?;
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let month = num(5, 2)?;
    let day = num(8, 2)?;
    if !matches!(b.get(10), Some(b'T') | Some(b't') | Some(b' ')) {
        return None;
    }
    let hour = num(11, 2)?;
    if b.get(13) != Some(&b':') {
        return None;
    }
    let minute = num(14, 2)?;
    let (second, mut idx) = if b.get(16) == Some(&b':') {
        (num(17, 2)?, 19)
    } else {
        (0, 16)
    };
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    if day < 1 || day > days_in_month || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut frac_secs = 0.0f64;
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        let mut scale = 0.1f64;
        while let Some(c) = b.get(idx) {
            if !c.is_ascii_digit() {
                break;
            }
            frac_secs += f64::from(c - b'0') * scale;
            scale /= 10.0;
            idx += 1;
        }
        if idx == start {
            return None;
        }
    }
    let offset_secs: i64 = match b.get(idx) {
        Some(b'Z') | Some(b'z') => {
            idx += 1;
            0
        }
        Some(sign @ (b'+' | b'-')) => {
            let oh = num(idx + 1, 2)?;
            // Wave 106 batch A: `±HH:MM`, `±HHMM`, and
            // `±HH` state the same offset.
            let (om, len) = match b.get(idx + 3) {
                Some(b':') => (num(idx + 4, 2)?, 6),
                Some(c) if c.is_ascii_digit() => (num(idx + 3, 2)?, 5),
                None => (0, 3),
                _ => return None,
            };
            if oh > 23 || om > 59 {
                return None;
            }
            idx += len;
            let mag = oh * 3600 + om * 60;
            if *sign == b'+' {
                mag
            } else {
                -mag
            }
        }
        _ => return None,
    };
    if idx != b.len() {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let epoch = (((days * 24 + hour) * 60 + minute) * 60 + second) - offset_secs;
    if epoch < 0 {
        return None;
    }
    Some(epoch as f64 + frac_secs)
}

/// A numeric status code stated as an integer, an
/// integral float (`429.0`), or either spelling as a
/// string (wave 107 batch A). A fractional or
/// non-numeric value states no code.
fn numeric_code_value(value: &serde_json::Value) -> Option<u64> {
    fn integral(n: f64) -> Option<u64> {
        (n.is_finite() && n.fract() == 0.0 && (0.0..=9999.0).contains(&n)).then_some(n as u64)
    }
    match value {
        serde_json::Value::Number(n) => n.as_u64().or_else(|| n.as_f64().and_then(integral)),
        serde_json::Value::String(s) => {
            let s = s.trim();
            // Wave 108 batch A: a status string carrying
            // its reason phrase (`429 Too Many
            // Requests`, `HTTP 429`) states the same
            // numeric verdict as the bare code.
            let stripped = s
                .strip_prefix("HTTP ")
                .or_else(|| s.strip_prefix("http "))
                .unwrap_or(s);
            let head_len = stripped.bytes().take_while(|b| b.is_ascii_digit()).count();
            let headed = (head_len > 0
                && (stripped[head_len..].is_empty() && stripped.len() != s.len()
                    || stripped[head_len..]
                        .bytes()
                        .next()
                        .is_some_and(|b| matches!(b, b' ' | b'-' | b':' | b'\t'))))
            .then(|| stripped[..head_len].parse::<u64>().ok())
            .flatten();
            s.parse::<u64>()
                .ok()
                .or_else(|| s.parse::<f64>().ok().and_then(integral))
                .or(headed)
        }
        _ => None,
    }
}

/// The HTTP status an in-stream error payload stands for, so
/// the driver's classifier (text rules, retry table, terminal
/// ranking) judges it exactly like the same error returned
/// pre-stream: an explicit numeric `code`/`status` wins, then
/// the known type/code vocabulary (Anthropic `overloaded_error`
/// (wave 89 batch B: a generic numeric 400/409/422 does not
/// override a typed quota/billing vocabulary, and typed
/// `context_length_exceeded` / `invalid_model` stand for the
/// 400 the classifier judges as candidate-scoped context
/// overflow / invalid model, not a generic 502),
/// is 529, Gemini `RESOURCE_EXHAUSTED` is 429, …), then the
/// message's own rate-limit/overload wording, else 502. A
/// typed/message content-filter verdict is 403 (wave 90
/// batch A: the classifier's failover-without-cooldown
/// verdict, not a generic 502 model cooldown). The wait
/// the error body states in its own fields
/// ([`body_stated_wait`]) rides along for the retry
/// floor / terminal `Retry-After`. One shared verdict for
/// every layer that meets the payload (commit gate, stream
/// pump health/key accounting, client-surface usage rows),
/// so a typed error cannot classify one way pre-content
/// and as a generic 502 after it (wave 76 audit).
pub fn in_stream_error_status(error: &serde_json::Value) -> (u16, Option<Duration>) {
    // Every body-stated wait shape, clamped inside the
    // helper (an absurd 1e300 must not panic a conversion,
    // and the error layer caps the advertised wait at one
    // day anyway).
    let retry_after = body_stated_wait(error);
    // Wave 106 batch A: the typed verdict may be stated
    // only in a container (`errors[]`, a `detail`
    // object, Google `details[]` reason/`@type`) or
    // under a field spelling (`error_code`/`errorCode`,
    // AWS `__type`) — the containers/spellings the
    // detail, content, and stated-wait readers already
    // judge. Collect vocabulary, messages, and numeric
    // codes from all of them (bounded depth/count), so
    // the mid-stream verdict matches the pre-stream
    // twin instead of reading a generic 502.
    fn collect(
        value: &serde_json::Value,
        depth: u32,
        vocabulary: &mut Vec<String>,
        messages: &mut Vec<String>,
        numeric_codes: &mut Vec<u64>,
    ) {
        if depth > 4 || vocabulary.len() > 32 {
            return;
        }
        if let Some(text) = value.as_str() {
            messages.push(text.to_string());
            return;
        }
        // Wave 108 batch A: a top-level array of
        // errors states its verdict in its entries.
        if let Some(entries) = value.as_array() {
            for entry in entries {
                collect(entry, depth + 1, vocabulary, messages, numeric_codes);
            }
            return;
        }
        for field in [
            "type",
            // Wave 108 batch A: the JS-style `name`
            // typed field and the remaining numeric
            // field spellings.
            "name",
            "err_code",
            "http_code",
            "httpCode",
            "code",
            "status",
            "reason",
            "error_code",
            "errorCode",
            "error_type",
            "errorType",
            // Wave 107 batch A: the status-field
            // spellings state the same typed verdict.
            "status_code",
            "statusCode",
            "http_status",
            "httpStatus",
            "__type",
            "@type",
            // Wave 116 batch A: the remaining typed
            // field spellings.
            "errCode",
            "error-code",
            "error_name",
            "errorName",
            "http_status_code",
            "httpStatusCode",
            "error_status",
            "errorStatus",
            "response_code",
            "responseCode",
            "failure_code",
            "failureCode",
            "fault_code",
            "status_text",
            "errorcode",
            "failure_reason",
            "failureReason",
            "error_reason",
            "errorReason",
            "error_subcode",
            "errorSubcode",
            "subcode",
            // Wave 118 batch A: SOAP faultcode and
            // camelCase status-text typed fields.
            "faultcode",
            "faultCode",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba field spellings.
            "Code",
            "Type",
            // Wave 120 batch A: HubSpot `category`
            // and Stripe `decline_code` typed fields.
            "category",
            "error_category",
            "errorCategory",
            "decline_code",
            "declineCode",
            // Wave 121 batch A: exception-type /
            // error-class typed fields state the
            // same verdict as `error_type`.
            "exception_type",
            "exceptionType",
            "error_class",
            "errorClass",
            "error_kind",
            "errorKind",
            "sub_status",
            "subStatus",
            "http_response_code",
            "httpResponseCode",
            "response_status",
            "responseStatus",
            "err_type",
            "errType",
            "upstream_status",
            "upstreamStatus",
            "upstream_code",
            "upstreamCode",
            "provider_code",
            "providerCode",
            "provider_status",
            "providerStatus",
            "gateway_code",
            "gatewayCode",
            "reason_code",
            "reasonCode",
            "fault_type",
            "faultType",
            "exception_code",
            "exceptionCode",
            "exception_name",
            "exceptionName",
            "http_error_code",
            "httpErrorCode",
            "upstream_status_code",
            "upstreamStatusCode",
            "provider_status_code",
            "providerStatusCode",
            // Wave 123 batch A: kind/result-code/downstream/backend/service typed fields.
            "kind",
            "status_name",
            "statusName",
            "result_code",
            "resultCode",
            "return_code",
            "returnCode",
            "reason_type",
            "reasonType",
            "failure_type",
            "failureType",
            "failure_kind",
            "failureKind",
            "problem_type",
            "problemType",
            "issue_type",
            "issueType",
            "cause_type",
            "causeType",
            "upstream_type",
            "upstreamType",
            "provider_type",
            "providerType",
            "gateway_type",
            "gatewayType",
            "downstream_code",
            "downstreamCode",
            "downstream_status",
            "downstreamStatus",
            "backend_code",
            "backendCode",
            "service_code",
            "serviceCode",
            "api_code",
            "apiCode",
            "platform_code",
            "platformCode",
            "vendor_code",
            "vendorCode",
            "origin_code",
            "originCode",
            "original_code",
            "originalCode",
            "raw_code",
            "rawCode",
            "inner_code",
            "innerCode",
            "nested_code",
            "nestedCode",
            "sub_error_code",
            "subErrorCode",
            "child_error_code",
            "childErrorCode",
            "failure_status",
            "failureStatus",
            "fault_status",
            "faultStatus",
            "exception_status",
            "exceptionStatus",
            "error_slug",
            "errorSlug",
            "type_code",
            "typeCode",
            "type_name",
            "typeName",
            "code_name",
            "codeName",
            "code_type",
            "codeType",
            "status_type",
            "statusType",
            "status_kind",
            "statusKind",
            "result_status",
            "resultStatus",
            "result_type",
            "resultType",
            "failure_class",
            "failureClass",
            "fault_class",
            "faultClass",
            "exception_class",
            "exceptionClass",
            "cause_code",
            "causeCode",
            "service_status",
            "serviceStatus",
            "api_status",
            "apiStatus",
            "platform_status",
            "platformStatus",
            "vendor_status",
            // Wave 130 batch A: error-id/key/
            // state and slug typed fields state
            // the same verdict as error_code.
            "error_id",
            "errorId",
            "error_key",
            "errorKey",
            "error_state",
            "errorState",
            "state",
            "slug",
            "classification",
            "subtype",
            "sub_code",
            "subCode",
            "vendorStatus",
        ] {
            if let Some(raw) = value.get(field).and_then(serde_json::Value::as_str) {
                // `com.amazonaws...#ThrottlingException`
                // and `type.googleapis.com/google.rpc.
                // QuotaFailure` state the verdict in the
                // final segment.
                let token = raw.rsplit('#').next().unwrap_or(raw);
                let token = token.rsplit('/').next().unwrap_or(token);
                vocabulary.push(token.to_string());
            }
        }
        // Wave 107 batch A: the numeric verdict stated
        // as `status_code` / `http_status` /
        // `error_code`, or as a float code (`429.0`),
        // is the typed verdict `code` states.
        for field in [
            "code",
            "status",
            "error_code",
            "errorCode",
            "status_code",
            "statusCode",
            "http_status",
            "httpStatus",
            "err_code",
            "http_code",
            "httpCode",
            // Wave 116 batch A: numeric twins of the
            // typed field spellings above.
            "errCode",
            "error-code",
            "http_status_code",
            "httpStatusCode",
            "error_status",
            "errorStatus",
            "response_code",
            "responseCode",
            "failure_code",
            "failureCode",
            "fault_code",
            // Wave 117 batch A: numeric subcode fields.
            "errorcode",
            "error_subcode",
            "errorSubcode",
            "subcode",
            // Wave 118 batch A: SOAP faultcode and
            // camelCase status-text typed fields.
            "faultcode",
            "faultCode",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            // Wave 127 batch A: the snake_case
            // status_text numeric twin the pre-stream
            // typed reader already judges (a numeric
            // status_text stated no verdict in-stream
            // where statusText did).
            "status_text",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba field spellings.
            "Code",
            "Type",
            // Wave 121 batch A: numeric twins of
            // the response-status typed fields.
            "http_response_code",
            "httpResponseCode",
            "response_status",
            "responseStatus",
            "err_type",
            "errType",
            "upstream_status",
            "upstreamStatus",
            "upstream_code",
            "upstreamCode",
            "provider_code",
            "providerCode",
            "provider_status",
            "providerStatus",
            "gateway_code",
            "gatewayCode",
            "reason_code",
            "reasonCode",
            "fault_type",
            "faultType",
            "exception_code",
            "exceptionCode",
            "exception_name",
            "exceptionName",
            "http_error_code",
            "httpErrorCode",
            "upstream_status_code",
            "upstreamStatusCode",
            "provider_status_code",
            "providerStatusCode",
            // Wave 123 batch A: kind/result-code/downstream/backend/service typed fields.
            "kind",
            "status_name",
            "statusName",
            "result_code",
            "resultCode",
            "return_code",
            "returnCode",
            "reason_type",
            "reasonType",
            "failure_type",
            "failureType",
            "failure_kind",
            "failureKind",
            "problem_type",
            "problemType",
            "issue_type",
            "issueType",
            "cause_type",
            "causeType",
            "upstream_type",
            "upstreamType",
            "provider_type",
            "providerType",
            "gateway_type",
            "gatewayType",
            "downstream_code",
            "downstreamCode",
            "downstream_status",
            "downstreamStatus",
            "backend_code",
            "backendCode",
            "service_code",
            "serviceCode",
            "api_code",
            "apiCode",
            "platform_code",
            "platformCode",
            "vendor_code",
            "vendorCode",
            "origin_code",
            "originCode",
            "original_code",
            "originalCode",
            "raw_code",
            "rawCode",
            "inner_code",
            "innerCode",
            "nested_code",
            "nestedCode",
            "sub_error_code",
            "subErrorCode",
            "child_error_code",
            "childErrorCode",
            "failure_status",
            "failureStatus",
            "fault_status",
            "faultStatus",
            "exception_status",
            "exceptionStatus",
            "error_slug",
            "errorSlug",
            "type_code",
            "typeCode",
            "type_name",
            "typeName",
            "code_name",
            "codeName",
            "code_type",
            "codeType",
            "status_type",
            "statusType",
            "status_kind",
            "statusKind",
            "result_status",
            "resultStatus",
            "result_type",
            "resultType",
            "failure_class",
            "failureClass",
            "fault_class",
            "faultClass",
            "exception_class",
            "exceptionClass",
            "cause_code",
            "causeCode",
            "service_status",
            "serviceStatus",
            "api_status",
            "apiStatus",
            "platform_status",
            "platformStatus",
            "vendor_status",
            // Wave 130 batch A: error-id/key/
            // state and slug typed fields state
            // the same verdict as error_code.
            "error_id",
            "errorId",
            "error_key",
            "errorKey",
            "error_state",
            "errorState",
            "state",
            "slug",
            "classification",
            "subtype",
            "sub_code",
            "subCode",
            "vendorStatus",
        ] {
            if let Some(code) = value.get(field).and_then(numeric_code_value) {
                numeric_codes.push(code);
            }
        }
        for field in [
            "message",
            "error_message",
            "errorMessage",
            "error_description",
            "errorDescription",
            // Wave 116 batch A: message-field spellings.
            "msg",
            "description",
            "title",
            "faultstring",
            "errmsg",
            "errMsg",
            "statusMessage",
            "status_message",
            "error_text",
            // Wave 118 batch A: camelCase message
            // field spellings.
            "errorText",
            "err_msg",
            "error_msg",
            "errMessage",
            "err_message",
            "errorMsg",
            "faultString",
            "fault_string",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba message spelling.
            "Message",
            "detail_message",
            "detailMessage",
            "display_message",
            "displayMessage",
            "user_message",
            "userMessage",
            "developer_message",
            "developerMessage",
            "message_text",
            "messageText",
            "upstream_message",
            "upstreamMessage",
            "provider_message",
            "providerMessage",
            "error_detail",
            // Wave 123 batch A: reason/failure/summary/public/client message fields.
            "reason_message",
            "reasonMessage",
            "failure_message",
            "failureMessage",
            "fault_message",
            "faultMessage",
            "exception_message",
            "exceptionMessage",
            "cause_message",
            "causeMessage",
            "root_cause_message",
            "rootCauseMessage",
            "summary",
            "error_summary",
            "errorSummary",
            "short_message",
            "shortMessage",
            "long_message",
            "longMessage",
            "full_message",
            "fullMessage",
            "raw_message",
            "rawMessage",
            "original_message",
            "originalMessage",
            "nested_message",
            "nestedMessage",
            "inner_message",
            "innerMessage",
            "child_message",
            "childMessage",
            "public_message",
            "publicMessage",
            "client_message",
            "clientMessage",
            "friendly_message",
            "friendlyMessage",
            "human_message",
            "humanMessage",
            "readable_message",
            "readableMessage",
            "localized_message",
            "localizedMessage",
            "problem_message",
            "problemMessage",
            "issue_message",
            "issueMessage",
            "service_message",
            "serviceMessage",
            "api_message",
            "apiMessage",
            "platform_message",
            "platformMessage",
            "vendor_message",
            "vendorMessage",
            "result_message",
            "resultMessage",
            "response_message",
            "responseMessage",
            "status_detail",
            "statusDetail",
            "message_detail",
            "messageDetail",
            "message_body",
            "messageBody",
            "message_content",
            "messageContent",
            "explanation",
            "reason_text",
            "hint",
            "note",
            "err",
            "error_string",
            "msg_text",
            "status_text",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            "text",
            "failure_reason",
            "error_reason",
            "reasonText",
            "error_explanation",
            "errorExplanation",
        ] {
            if let Some(text) = value.get(field).and_then(serde_json::Value::as_str) {
                messages.push(text.to_string());
            }
            // Wave 121 batch A: the OData message
            // object (`message: {lang, value}`) states
            // the message in its `value`.
            if let Some(text) = value
                .get(field)
                .and_then(|message| message.get("value"))
                .and_then(serde_json::Value::as_str)
            {
                messages.push(text.to_string());
            }
        }
        // Wave 116 batch A: the Azure `innererror`
        // and the other standard containers state
        // the verdict in their entries, as
        // `detail`/`details`/`errors` already did.
        for field in [
            "detail",
            "details",
            "errors",
            "error",
            "error_details",
            "error_chain",
            "errorChain",
            "errordetails",
            "innererror",
            "inner_error",
            "data",
            "result",
            "fault",
            "exception",
            "cause",
            "metadata",
            "extensions",
            "error_info",
            "info",
            "errorInfo",
            // Wave 118 batch A: camelCase and
            // root-cause container spellings.
            "innerError",
            "errorDetails",
            "errorDetail",
            "error_detail",
            "sub_error",
            "subError",
            "root_cause",
            "rootCause",
            "caused_by",
            "causedBy",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba envelope containers.
            "Response",
            "Error",
            // Wave 121 batch A: the Responses-API
            // `response.error` and gateway
            // `upstream_error`/`provider_error`
            // envelope containers state the verdict
            // in their entries, as `Response.Error`
            // already did.
            "response",
            "upstream_error",
            "upstreamError",
            "provider_error",
            "providerError",
            "raw_error",
            "rawError",
            "original_error",
            "originalError",
            "nested_error",
            "nestedError",
            "error_response",
            "errorResponse",
            "inner_exception",
            "innerException",
            "gateway_error",
            "gatewayError",
            "downstream_error",
            "downstreamError",
            // Wave 123 batch A: problem/failure/child-error/wrapped/response-error containers.
            "problem",
            "issue",
            "failure",
            "error_list",
            "errorList",
            "error_object",
            "errorObject",
            "error_body",
            "errorBody",
            "error_payload",
            "errorPayload",
            "error_data",
            "errorData",
            "error_result",
            "errorResult",
            "causes",
            // Wave 127 batch A: plural error
            // containers beside errors/causes.
            "exceptions",
            "failures",
            "problems",
            "issues",
            "faults",
            // Wave 128 batch A: diagnostics/violations/
            // reasons/messages containers and the
            // payload/body wrappers beside errors/causes.
            "diagnostics",
            "violations",
            "reasons",
            "messages",
            "payload",
            "body",
            "output",
            "envelope",
            "meta",
            // Wave 130 batch A: a stated wait
            // nested under a headers object paced
            // nothing beside the meta wrapper.
            "headers",
            "inner",
            "nested",
            "child_error",
            "childError",
            "suberror",
            "sub_errors",
            "subErrors",
            "wrapped_error",
            "wrappedError",
            "underlying_error",
            "underlyingError",
            "source_error",
            "sourceError",
            "base_error",
            "baseError",
            "parent_error",
            "parentError",
            "error_envelope",
            "errorEnvelope",
            "problem_detail",
            "problemDetail",
            "problem_details",
            "problemDetails",
            "root_error",
            "rootError",
            "outer_error",
            "outerError",
            "external_error",
            "externalError",
            "response_error",
            "responseError",
            "http_error",
            "httpError",
            "service_error",
            "serviceError",
            "api_error",
            "apiError",
            "platform_error",
            "platformError",
            "vendor_error",
            "vendorError",
            "upstream_response",
            "upstreamResponse",
            "provider_response",
            "providerResponse",
            "gateway_response",
            "gatewayResponse",
            "response_body",
            "responseBody",
        ] {
            match value.get(field) {
                Some(child @ serde_json::Value::Object(_)) => {
                    collect(child, depth + 1, vocabulary, messages, numeric_codes);
                }
                Some(serde_json::Value::Array(entries)) => {
                    for entry in entries {
                        collect(entry, depth + 1, vocabulary, messages, numeric_codes);
                    }
                }
                Some(serde_json::Value::String(text))
                    // Wave 121 batch A: a string
                    // container states the verdict as
                    // its object/array twin does
                    // (`details: "insufficient_quota"`
                    // read as a generic fault).
                    if matches!(
                        field,
                        "detail"
                            | "details"
                            | "errors"
                            | "error"
                            | "error_details"
                            | "error_chain"
                            | "errorChain"
                            | "errordetails"
                            | "innererror"
                            | "inner_error"
                            | "data"
                            | "result"
                            | "fault"
                            | "exception"
                            | "cause"
                            | "metadata"
                            | "extensions"
                            | "error_info"
                            | "info"
                            | "errorInfo"
                            | "innerError"
                            | "errorDetails"
                            | "errorDetail"
                            | "error_detail"
                            | "sub_error"
                            | "subError"
                            | "root_cause"
                            | "rootCause"
                            | "caused_by"
                            | "causedBy"
                            | "Response"
                            | "Error"
                            | "response"
                            | "upstream_error"
                            | "upstreamError"
                            | "provider_error"
                            | "providerError"
                            | "raw_error"
                            | "rawError"
                            | "original_error"
                            | "originalError"
                            | "nested_error"
                            | "nestedError"
                            | "error_response"
                            | "errorResponse"
                            | "inner_exception"
                            | "innerException"
                            | "gateway_error"
                            | "gatewayError"
                            | "downstream_error"
                            | "downstreamError"
                            | "problem"
                            | "issue"
                            | "failure"
                            | "error_list"
                            | "errorList"
                            | "error_object"
                            | "errorObject"
                            | "error_body"
                            | "errorBody"
                            | "error_payload"
                            | "errorPayload"
                            | "error_data"
                            | "errorData"
                            | "error_result"
                            | "errorResult"
                            | "causes"
                            | "exceptions"
                            | "failures"
                            | "problems"
                            | "issues"
                            | "faults"
                            // Wave 128 batch A: diagnostics/violations/
                            // reasons/messages containers and the
                            // payload/body wrappers beside errors/causes.
                            | "diagnostics"
                            | "violations"
                            | "reasons"
                            | "messages"
                            | "payload"
                            | "body"
                            | "output"
                            | "envelope"
                            | "meta"
                            | "inner"
                            | "nested"
                            | "child_error"
                            | "childError"
                            | "suberror"
                            | "sub_errors"
                            | "subErrors"
                            | "wrapped_error"
                            | "wrappedError"
                            | "underlying_error"
                            | "underlyingError"
                            | "source_error"
                            | "sourceError"
                            | "base_error"
                            | "baseError"
                            | "parent_error"
                            | "parentError"
                            | "error_envelope"
                            | "errorEnvelope"
                            | "problem_detail"
                            | "problemDetail"
                            | "problem_details"
                            | "problemDetails"
                            | "root_error"
                            | "rootError"
                            | "outer_error"
                            | "outerError"
                            | "external_error"
                            | "externalError"
                            | "response_error"
                            | "responseError"
                            | "http_error"
                            | "httpError"
                            | "service_error"
                            | "serviceError"
                            | "api_error"
                            | "apiError"
                            | "platform_error"
                            | "platformError"
                            | "vendor_error"
                            | "vendorError"
                            | "upstream_response"
                            | "upstreamResponse"
                            | "provider_response"
                            | "providerResponse"
                            | "gateway_response"
                            | "gatewayResponse"
                            | "response_body"
                            | "responseBody"
                    ) =>
                {
                    messages.push(text.clone());
                }
                _ => {}
            }
        }
    }
    let mut vocabulary_parts: Vec<String> = Vec::new();
    let mut message_parts: Vec<String> = Vec::new();
    let mut numeric_codes: Vec<u64> = Vec::new();
    collect(
        error,
        0,
        &mut vocabulary_parts,
        &mut message_parts,
        &mut numeric_codes,
    );
    // Wave 111 batch A: a hyphenated slug token
    // (`rate-limit-error`, `invalid-api-key`) is the
    // underscored typed verdict it spells.
    // Wave 112 batch A: a dotted slug token
    // (`rate.limit.error`, `invalid.api.key`) is
    // the same verdict; vocabulary is typed fields
    // only, never message prose, so the dot is a
    // code separator here.
    let mut vocabulary = vocabulary_parts
        .join(" ")
        .to_ascii_lowercase()
        .replace(['-', '.'], "_");
    // Wave 108 batch A: squashed camelCase typed
    // tokens (`RateLimitError`, `ResourceExhausted`)
    // state the same verdict as their underscored
    // twins; canonicalize the known squashed forms so
    // every vocabulary check below judges them alike.
    for (squashed, canonical) in [
        ("ratelimitexceeded", "rate_limit"),
        ("ratelimiterror", "rate_limit_error"),
        ("toomanyrequests", "too_many_requests"),
        ("resourceexhausted", "resource_exhausted"),
        ("insufficientquota", "insufficient_quota"),
        ("quotaexceeded", "quota_exceeded"),
        ("invalidapikey", "invalid_api_key"),
        ("apikeyinvalid", "api_key_invalid"),
        ("permissiondenied", "permission_denied"),
        ("contextlengthexceeded", "context_length_exceeded"),
        ("contextwindowexceeded", "context_window_exceeded"),
        ("invalidmodel", "invalid_model"),
        ("unknownmodel", "unknown_model"),
        ("invalidalias", "invalid_alias"),
        ("unknownalias", "unknown_alias"),
        ("invalidrequest", "invalid_request"),
        ("invalidargument", "invalid_argument"),
        ("contentfilter", "content_filter"),
        // Wave 113 batch A: before the bare
        // `notfound` canonicalization below, which
        // would otherwise rewrite these first.
        ("modelnotfound", "model_not_found"),
        ("deploymentnotfound", "deployment_not_found"),
        ("notfound", "not_found"),
        // Wave 109 batch A: Azure's authorization
        // verdict and Groq's decommissioned model.
        ("authorizationfailed", "authorization_failed"),
        ("modeldecommissioned", "model_decommissioned"),
        // Wave 113 batch A: the remaining squashed
        // typed verdicts canonicalize the same way
        // (`AccountSuspended` read as a generic 502,
        // `ModelNotFound` as a 404 dead catalog).
        ("accountsuspended", "account_suspended"),
        ("accountdisabled", "account_disabled"),
        ("accountblocked", "account_blocked"),
        ("accountdeactivated", "account_deactivated"),
        ("accountbanned", "account_banned"),
        ("insufficientcredits", "insufficient_credits"),
        ("insufficientcredit", "insufficient_credit"),
        ("creditsexhausted", "credits_exhausted"),
        ("insufficientbalance", "insufficient_balance"),
        ("insufficientfunds", "insufficient_funds"),
        ("billingdisabled", "billing_disabled"),
        ("billingerror", "billing_error"),
        ("paymentrequired", "payment_required"),
        ("allowanceexhausted", "allowance_exhausted"),
        ("allowancereached", "allowance_reached"),
        ("freeallowance", "free_allowance"),
        ("safetyfilter", "safety_filter"),
        ("permissionerror", "permission_error"),
        ("missingapikey", "missing_api_key"),
        ("expiredapikey", "expired_api_key"),
        ("invalidcredentials", "invalid_credentials"),
        ("ratelimitreached", "rate_limit_reached"),
        ("serveroverloaded", "server_overloaded"),
        // Wave 114 batch A: the squashed standard
        // typed verdicts canonicalize the same way.
        ("ratelimit", "rate_limit"),
        ("authorizationerror", "authorization_error"),
        ("invalidtoken", "invalid_token"),
        ("tokenexpired", "token_expired"),
        ("expiredtoken", "expired_token"),
        ("apikeyrevoked", "api_key_revoked"),
        // Wave 116 batch A: squashed twins of the
        // standard codes core learned.
        ("loginrequired", "login_required"),
        ("missingcredentials", "missing_credentials"),
        ("permissionrequired", "permission_required"),
        ("authorizationdenied", "authorization_denied"),
        ("gatewayoverloaded", "gateway_overloaded"),
        ("accountexpired", "account_expired"),
        ("trialexhausted", "trial_exhausted"),
        ("freetierexhausted", "free_tier_exhausted"),
        ("unsupportedmodel", "unsupported_model"),
        ("contextlimitexceeded", "context_limit_exceeded"),
        ("responseblocked", "response_blocked"),
        ("throttlingexception", "throttling_exception"),
        // Wave 117 batch A: squashed twins of the
        // standard codes core learned.
        ("billinghardlimitreached", "billing_hard_limit_reached"),
        ("keylimitexceeded", "key_limit_exceeded"),
        ("invalidxapikey", "invalid_x_api_key"),
        ("invalidgrant", "invalid_grant"),
        ("modelnotallowed", "model_not_allowed"),
        ("insufficientprivileges", "insufficient_privileges"),
        ("noactivesubscription", "no_active_subscription"),
        ("temporarilyblocked", "temporarily_blocked"),
        ("enginenotfound", "engine_not_found"),
        ("tpmilimitexceeded", "tpm_limit_exceeded"),
        ("tpmlimitexceeded", "tpm_limit_exceeded"),
        ("rpmlimitexceeded", "rpm_limit_exceeded"),
        ("modelnotready", "model_not_ready"),
        ("modelnotreadyexception", "model_not_ready"),
        ("serviceunavailableexception", "service_unavailable"),
        ("deadlineexceeded", "deadline_exceeded"),
        ("timeouterror", "timeout_error"),
        ("gatewaytimeout", "gateway_timeout"),
        ("badgateway", "bad_gateway"),
        ("upstreamerror", "upstream_error"),
        ("servererror", "server_error"),
        ("internalerror", "internal_error"),
        ("internalservererror", "internal_server_error"),
        ("apierror", "api_error"),
        ("unsupportedregion", "unsupported_region"),
    ] {
        if vocabulary.contains(squashed) {
            vocabulary = vocabulary.replace(squashed, canonical);
        }
    }
    // A string-shaped error (the Ollama spelling, and some
    // OpenAI-shaped gateways) states no type/code: its own
    // wording is the message evidence, exactly as the
    // top-level-error normalizer treats it.
    let message = message_parts.join(" ").to_ascii_lowercase();
    // Wave 133 batch A: vocabulary and message
    // judge together, but no phrase spans the
    // boundary between them: a typed
    // `unsupported_model` / `invalid_model` code
    // beside a generic "error" message stated the
    // phantom transient phrase "model error"
    // across the join, defeating the dead-model-
    // only verdict below (in-stream generic 502,
    // pre-stream candidate 400, so the known-dead
    // candidate cooled as a provider fault and
    // re-burned attempts). The separator breaks
    // cross-boundary phrases while each side's
    // own verdicts still judge together.
    let combined = format!("{vocabulary} | {message}");
    // Typed content-filter vocabulary is the 403
    // failover-without-cooldown verdict whatever generic
    // numeric rides beside it (wave 90 batch A) —
    // stated alone (wave 111 batch A): a quota/auth/
    // rate/overload fault beside it is not
    // content-only (waves 98/100), and judging the
    // vocabulary alone left that fault's key unpaced
    // and unretired where the pre-stream twin books
    // it. Vocabulary and message judge together.
    if is_content_filter_wording(&vocabulary) && is_content_filter_only_wording(&combined) {
        return (403, retry_after);
    }
    // Wave 110 batch A: a dead-model / context-overflow
    // verdict stated alone is the candidate-scoped 400
    // whatever numeric envelope rides beside it — judged
    // at a typed 401/402/429 it retired/paced the serving
    // key and cooled the provider as billing. Vocabulary
    // and message judge together, so a typed quota/auth
    // token beside the wording keeps its verdict.
    // A numeric 404/410 already states the dead-candidate
    // verdict and a numeric 413 the overflow; those keep
    // their status below.
    // Wave 125 batch A: a bare typed not-found
    // verdict with no numeric envelope is the
    // 404 the vocabulary arm below books, not
    // the dead-model-only 400 (the phrase list
    // now judges bare `not_found` pre-stream).
    let stated_dead = numeric_codes.iter().any(|code| matches!(code, 404 | 410))
        || (numeric_codes.is_empty()
            && vocabulary.split_whitespace().any(|token| {
                matches!(
                    token,
                    "not_found" | "resource_not_found" | "resourcenotfoundexception"
                )
            }));
    let stated_overflow = stated_dead || numeric_codes.contains(&413);
    if (!stated_dead && is_dead_model_only_wording(&combined))
        || (!stated_overflow && is_context_overflow_only_wording(&combined))
    {
        return (400, retry_after);
    }
    for (index, code) in numeric_codes.iter().enumerate() {
        let code = *code;
        // Wave 109 batch A: a generic numeric verdict
        // (400/409/422) states nothing beside a specific
        // one nested in a container, exactly as the
        // pre-stream typed-numeric reader judges it;
        // returning the generic code stopped the chain
        // as a terminal client error.
        if matches!(code, 400 | 409 | 422)
            && numeric_codes[index + 1..]
                .iter()
                .any(|later| (400..=599).contains(later) && !matches!(later, 400 | 409 | 422))
        {
            continue;
        }
        {
            if (400..=599).contains(&code) {
                // A generic client-error numeric does not
                // override a typed quota/billing verdict
                // (wave 89 batch B): `{"code":400,"type":
                // "insufficient_quota"}` is the account quota
                // fault, and judging it as a plain 400 made
                // it terminal. Wave 93 batch A extends the
                // same parity to typed rate-limit/overload/
                // auth/permission vocabulary, exactly as
                // pre-stream (`pre_stream_effective_status`).
                // Typed context/invalid-model vocabulary
                // under a 400 stays 400 below via the detail
                // text, exactly as pre-stream.
                // Wave 104 batch A: candidate-fault
                // numeric codes carry the same typed
                // verdicts as 400/409/422 (pre-stream
                // parity); judged at the envelope they
                // cooled the model as a dead catalog
                // entry instead of pacing/retiring.
                if matches!(
                    code,
                    400 | 404
                        | 405
                        | 406
                        | 407
                        | 409
                        | 410
                        | 413
                        | 414
                        | 415
                        | 417
                        | 421
                        | 422
                        | 424
                        | 425
                        | 426
                        | 431
                        | 451
                ) {
                    // Wave 115 batch A: the vocabulary
                    // arms judge the shared wording
                    // helpers, not a narrower substring
                    // list: `invalid_credentials`,
                    // `missing_api_key`, `slow_down`,
                    // `server_busy`, `usage_exceeded`,
                    // and `monthly_spending_limit`
                    // stated only as the type read as
                    // the generic envelope / 502 where
                    // the pre-stream detail twin books
                    // the verdict.
                    if vocabulary.contains("quota")
                        || vocabulary.contains("rate_limit")
                        || vocabulary.contains("resource_exhausted")
                        || is_rate_limit_wording(&vocabulary)
                        || is_quota_wording(&vocabulary)
                        // Wave 114 batch A: a typed
                        // allowance verdict
                        // (`allowance_exhausted` /
                        // `allowance_depleted`) stated
                        // no quota/rate token and read
                        // as the generic envelope.
                        || vocabulary.contains("allowance")
                        || vocabulary.contains("throttl")
                        // Wave 127 batch A: named-limit
                        // typed codes state the quota
                        // verdict their bounded detail
                        // needles book pre-stream.
                        || vocabulary.contains("daily_limit")
                        || vocabulary.contains("monthly_limit")
                        || vocabulary.contains("usage_limit")
                        || vocabulary.contains("request_limit")
                        || vocabulary.contains("free_limit")
                        // Wave 128 batch A: the plan/
                        // hourly/weekly named-limit and
                        // bare frequency/burst/concurrent/
                        // parallel/minute limit codes state
                        // the same pacing verdict; their
                        // detail twins are the bounded
                        // code needles in the wording lists.
                        || vocabulary.contains("plan_limit")
                        || vocabulary.contains("hourly_limit")
                        || vocabulary.contains("weekly_limit")
                        || vocabulary.contains("frequency_limit")
                        || vocabulary.contains("burst_limit")
                        || vocabulary.contains("concurrent_limit")
                        || vocabulary.contains("parallel_limit")
                        || vocabulary.contains("parallel_requests_limit")
                        || vocabulary.contains("minute_limit")
                        || vocabulary.contains("per_minute_limit")
                        || vocabulary.contains("daily_free")
                        || vocabulary.contains("daily-free")
                    {
                        return (429, retry_after);
                    }
                    if vocabulary.contains("overloaded")
                        || vocabulary.contains("overload")
                        || vocabulary.contains("capacity")
                        // Wave 128 batch A: the bare
                        // maintenance typed code beside
                        // under/scheduled maintenance.
                        || vocabulary.contains("maintenance")
                        || is_overloaded_wording(&vocabulary)
                    {
                        return (529, retry_after);
                    }
                    if vocabulary.contains("authentication")
                        || (vocabulary.contains("invalid_api_key")
                            || vocabulary.contains("api_key_invalid"))
                        || vocabulary.contains("unauthenticated")
                        || vocabulary.split_whitespace().any(|token| token == "auth")
                        || vocabulary.contains("unauthorized")
                        || vocabulary.contains("authorization_failed")
                        || vocabulary.contains("authorization_error")
                        || vocabulary.contains("invalid_token")
                        || vocabulary.contains("token_expired")
                        || vocabulary.contains("expired_token")
                        || vocabulary.contains("api_key_revoked")
                        || is_auth_wording(&vocabulary)
                    {
                        return (401, retry_after);
                    }
                    if vocabulary.contains("permission")
                        || vocabulary.contains("forbidden")
                        || vocabulary.contains("access_denied")
                        || vocabulary.contains("accessdenied")
                        || is_permission_wording(&vocabulary)
                    {
                        return (403, retry_after);
                    }
                    if vocabulary.contains("billing")
                        || vocabulary.contains("payment")
                        || vocabulary.contains("spending_limit")
                        || vocabulary.contains("spend_limit")
                        || vocabulary.contains("credit_limit")
                        || vocabulary.contains("low_balance")
                        // Wave 128 batch A: the spend/
                        // budget-cap and promo-expired
                        // typed codes beside spend_limit.
                        || vocabulary.contains("spending_cap")
                        || vocabulary.contains("spend_cap")
                        || vocabulary.contains("budget_cap")
                        || vocabulary.contains("promo_expired")
                        || ACCOUNT_BLOCKED_NEEDLES
                            .iter()
                            .any(|needle| vocabulary.contains(needle))
                        || is_account_billing_wording(&vocabulary)
                        || is_clear_account_wording(&vocabulary)
                    {
                        return (402, retry_after);
                    }
                    // Wave 117 batch A: a typed transient
                    // upstream verdict (server/api/
                    // gateway error, model not ready,
                    // deadline) beside a generic numeric
                    // is the candidate fault its 502/504
                    // twin books, not the generic
                    // envelope's terminal client error.
                    if let Some(status) = transient_upstream_status(&vocabulary) {
                        return (status, retry_after);
                    }
                }
                // A generic 502 stating a content block in
                // its message is that content verdict, not
                // a provider-fault cooldown (wave 90 batch
                // A); a 400/409/422 keeps its own status,
                // which the classifier judges the same way.
                if code == 502 && is_content_filter_only_wording(&message) {
                    return (403, retry_after);
                }
                // A content-only verdict on a 429/402/5xx
                // envelope is the same 403 failover
                // verdict (wave 97 batch A), not a pacing
                // or billing fault.
                if (matches!(code, 402 | 404 | 408 | 410 | 429) || code >= 500)
                    && is_content_filter_only_wording(&message)
                {
                    return (403, retry_after);
                }
                // Wave 104 batch A: message-only rate/auth
                // verdicts on a numeric candidate code,
                // as pre-stream judges the detail text.
                // Wave 111 batch A: a generic numeric
                // (400/409/422) states no more than the
                // candidate codes do — typed vocabulary
                // already overrides it (wave 93), and
                // the message verdict beside a content
                // token was judged content alone.
                if matches!(
                    code,
                    400 | 404
                        | 405
                        | 406
                        | 407
                        | 409
                        | 410
                        | 413
                        | 414
                        | 415
                        | 417
                        | 421
                        | 422
                        | 424
                        | 425
                        | 426
                        | 431
                        | 451
                ) && !is_content_filter_only_wording(&combined)
                {
                    // Wave 115 batch A: a quota/account
                    // verdict stated only in the
                    // message books its 429/402, as
                    // pre-stream judges the detail.
                    if is_quota_wording(&message) || is_rate_limit_wording(&message) {
                        return (429, retry_after);
                    }
                    if is_overloaded_wording(&message) {
                        return (529, retry_after);
                    }
                    if is_auth_wording(&message) {
                        return (401, retry_after);
                    }
                    if is_permission_wording(&message) {
                        return (403, retry_after);
                    }
                    if is_account_billing_wording(&message) || is_clear_account_wording(&message) {
                        return (402, retry_after);
                    }
                    if let Some(status) = transient_upstream_status(&message) {
                        return (status, retry_after);
                    }
                }
                return (code as u16, retry_after);
            }
        }
    }
    // Wave 115 batch A: see the numeric-envelope
    // vocabulary arms above.
    let status = if vocabulary.contains("rate_limit")
        || vocabulary.contains("too_many_requests")
        || vocabulary.contains("resource_exhausted")
        || vocabulary.contains("quota")
        || is_rate_limit_wording(&vocabulary)
        || is_quota_wording(&vocabulary)
        // Wave 114 batch A: see the numeric-envelope
        // arm above.
        || vocabulary.contains("allowance")
        || vocabulary.contains("throttl")
        || vocabulary.contains("daily_limit")
        || vocabulary.contains("monthly_limit")
        || vocabulary.contains("usage_limit")
        || vocabulary.contains("request_limit")
        || vocabulary.contains("free_limit")
        // Wave 128 batch A: see the numeric-envelope
        // arm above.
        || vocabulary.contains("plan_limit")
        || vocabulary.contains("hourly_limit")
        || vocabulary.contains("weekly_limit")
        || vocabulary.contains("frequency_limit")
        || vocabulary.contains("burst_limit")
        || vocabulary.contains("concurrent_limit")
        || vocabulary.contains("parallel_limit")
        || vocabulary.contains("parallel_requests_limit")
        || vocabulary.contains("minute_limit")
        || vocabulary.contains("per_minute_limit")
                        || vocabulary.contains("daily_free")
                        || vocabulary.contains("daily-free")
    {
        429
    } else if vocabulary.contains("overloaded")
        || vocabulary.contains("overload")
        || vocabulary.contains("capacity")
        // Wave 128 batch A: see the numeric-envelope
        // arm above.
        || vocabulary.contains("maintenance")
        || is_overloaded_wording(&vocabulary)
    {
        529
    } else if vocabulary.contains("authentication")
        || vocabulary.contains("invalid_api_key")
        || vocabulary.contains("api_key_invalid")
        || vocabulary.contains("unauthenticated")
        || vocabulary.split_whitespace().any(|token| token == "auth")
        || vocabulary.contains("unauthorized")
        || vocabulary.contains("authorization_failed")
        || vocabulary.contains("authorization_error")
        || vocabulary.contains("invalid_token")
        || vocabulary.contains("token_expired")
        || vocabulary.contains("expired_token")
        || vocabulary.contains("api_key_revoked")
        || is_auth_wording(&vocabulary)
    {
        401
    } else if vocabulary.contains("permission")
        || vocabulary.contains("forbidden")
        || vocabulary.contains("access_denied")
        || vocabulary.contains("accessdenied")
        || is_permission_wording(&vocabulary)
    {
        403
    } else if vocabulary.contains("billing")
        || vocabulary.contains("payment")
        || vocabulary.contains("spending_limit")
        || vocabulary.contains("spend_limit")
        || vocabulary.contains("credit_limit")
        || vocabulary.contains("low_balance")
        // Wave 128 batch A: see the numeric-envelope
        // arm above.
        || vocabulary.contains("spending_cap")
        || vocabulary.contains("spend_cap")
        || vocabulary.contains("budget_cap")
        || vocabulary.contains("promo_expired")
        || ACCOUNT_BLOCKED_NEEDLES
            .iter()
            .any(|needle| vocabulary.contains(needle))
        || is_account_billing_wording(&vocabulary)
        || is_clear_account_wording(&vocabulary)
    {
        402
    } else if vocabulary.contains("context_length_exceeded")
        || vocabulary.contains("context_window_exceeded")
        || vocabulary.contains("invalid_model")
        || vocabulary.contains("unknown_model")
        || vocabulary.contains("invalid_alias")
        || vocabulary.contains("unknown_alias")
        || vocabulary.contains("model_decommissioned")
        || vocabulary.contains("model_not_supported")
    {
        // Candidate-scoped 400 shapes (wave 89 batch B): the
        // classifier's context-overflow / invalid-model
        // wording judges the detail text, which carries this
        // vocabulary as its code. A generic 502 here cooled
        // the candidate as a provider fault instead.
        400
    } else if vocabulary.contains("not_found") {
        404
    } else if is_content_filter_only_wording(&message) {
        // Message-only content block: the same 403
        // failover verdict as the typed spelling. A
        // second fault beside it (wave 111 batch A)
        // falls to its own arm below.
        403
    } else if vocabulary.contains("invalid_request") || vocabulary.contains("invalid_argument") {
        400
    } else if vocabulary.contains("unavailable") {
        503
    } else if vocabulary.contains("deadline")
        || vocabulary.contains("timeout")
        || vocabulary.contains("timed_out")
    {
        504
    } else if message.contains("rate limit")
        || message.contains("too many requests")
        || message.contains("quota")
        || is_rate_limit_wording(&message)
        // Wave 115 batch A: an allowance verdict
        // stated only in the message ("allowance
        // depleted") is the 429 quota verdict, not
        // a generic 502.
        || is_quota_wording(&message)
    {
        429
    } else if message.contains("overloaded") || is_overloaded_wording(&message) {
        529
    } else if is_auth_wording(&message) {
        // Wave 103 batch A: message-only verdicts the
        // typed vocabulary already mapped — an
        // "invalid api key" stated only in the message
        // read as a generic 502, so the pump cooled
        // the model briefly and never retired the
        // dead key, where the pre-stream twin rotates.
        401
    } else if is_permission_wording(&message) {
        403
    } else if message.contains("payment required")
        || message.contains("payment_required")
        || message.contains("add credits")
        || message.contains("billing_error")
        || message.contains("billing error")
        || is_account_billing_wording(&message)
        || is_clear_account_wording(&message)
    {
        402
    } else if let Some(status) = transient_upstream_status(&message) {
        // Wave 123 batch A: a transient verdict stated
        // only in the message (`gateway_timeout`,
        // `connection_lost`, `backend_unavailable`)
        // books its pre-stream 504/502, not a generic
        // 502 that cooled the model on the wrong scale
        // and never paced the serving key as a timeout.
        status
    } else if is_invalid_model_wording(&message) {
        400
    } else {
        // `api_error`/`server_error`/`internal`: a
        // candidate-scoped 502 the chain can fail over from,
        // never a client-error verdict on the request itself.
        502
    };
    (status, retry_after)
}

/// Scrub credential shapes out of an upstream error message
/// before it reaches the client, the logs, or the classifier
/// (wave 89 batch A): an upstream that echoes the presented
/// key in its refusal (`invalid api key sk-…`, a signed URL,
/// `Authorization: Bearer …`) used to relay that secret
/// verbatim on every surface that surfaces the message. The
/// shapes are the guardrails API-key prefixes (mirrored from
/// `vibe-router-translate`'s `KEY_PREFIXES`, plus the AWS
/// access-key ids that scanner also knows), a `Bearer`
/// token, an `api_key=` / `key=` query value, and URL
/// userinfo (`scheme://user:pass@host`). Only the credential
/// span is replaced (`[redacted]`), so the provider's own
/// wording the classifier judges — quota, overloaded, retry
/// waits — survives intact. Placeholder tails (`sk-xxxx…`,
/// docs examples) are not credentials and stay, exactly as
/// the guardrails scanner reads them.
pub fn scrub_upstream_error_message(text: &str) -> String {
    // `(prefix, minimum tail length)`, tail charset
    // `[A-Za-z0-9_-]`: the guardrails `KEY_PREFIXES` table.
    const KEY_PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 20),
        ("sk-proj-", 20),
        ("sk-", 20),
        ("sk_live_", 16),
        ("sk_test_", 16),
        ("rk_live_", 16),
        ("whsec_", 16),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghu_", 20),
        ("ghs_", 20),
        ("ghr_", 20),
        ("github_pat_", 20),
        ("glpat-", 20),
        ("xoxb-", 10),
        ("xoxp-", 10),
        ("xoxa-", 10),
        ("xoxr-", 10),
        ("xoxs-", 10),
        ("AIza", 35),
        // Wave 91 batch C defence in depth: Groq,
        // NVIDIA, xAI, Perplexity, Cerebras,
        // Hugging Face, and Replicate key prefixes.
        // The exact presented secret is scrubbed
        // separately at the transport; these shapes
        // catch a sibling/rotated key echoed beside it.
        ("gsk_", 20),
        ("nvapi-", 20),
        ("xai-", 20),
        ("pplx-", 20),
        ("csk-", 20),
        ("hf_", 20),
        ("r8_", 20),
        // Wave 107 batch A: npm, PyPI, DigitalOcean,
        // Shopify, and Slack app-token prefixes.
        ("npm_", 20),
        ("pypi-", 20),
        ("dop_v1_", 20),
        ("shpat_", 20),
        ("xapp-", 10),
        // Wave 116 batch A: a Slack rotation token
        // beside the `xoxb-` family.
        ("xoxe-", 10),
        // Wave 117 batch A: Google OAuth client
        // secret, Resend, Supabase, and Databricks
        // key prefixes leaked bare beside the shapes
        // above.
        ("GOCSPX-", 20),
        ("re_", 20),
        ("sbp_", 20),
        ("sb_secret_", 20),
        ("dapi", 20),
        ("doo_v1_", 20),
        ("dor_v1_", 20),
        ("shppa_", 16),
        ("shpca_", 16),
        ("shpss_", 16),
        // Wave 118 batch A: Fireworks, Jina, Voyage,
        // Pinecone, LangSmith, and GitLab key
        // prefixes leaked bare.
        ("fw_", 20),
        ("jina_", 20),
        ("pa-", 20),
        ("pcsk_", 20),
        ("lsv2_pt_", 20),
        ("lsv2_sk_", 20),
        ("glrt-", 20),
        ("gldt-", 20),
        ("glsoat-", 20),
        // Wave 119 batch A: ElevenLabs/Cartesia,
        // Linear, Notion, Figma, Docker, Grafana,
        // Sentry, Postman, Tavily, and Atlassian key
        // prefixes leaked bare.
        ("sk_", 20),
        ("lin_api_", 20),
        ("ntn_", 20),
        ("figd_", 20),
        ("dckr_pat_", 20),
        ("glsa_", 20),
        ("sntrys_", 20),
        ("PMAK-", 20),
        ("tvly-", 20),
        ("ATATT3xFfGF0", 20),
        // Wave 120 batch A: Stripe restricted-test,
        // Cloudflare, Netlify, PlanetScale, GitLab
        // CI/pipeline, 1Password, Sentry user, Figma
        // user, Kaggle, RunPod, and Modal key
        // prefixes leaked bare.
        ("rk_test_", 16),
        ("cfat_", 20),
        ("cfut_", 20),
        ("nfp_", 20),
        ("pscale_tkn_", 20),
        ("pscale_oauth_", 20),
        ("pscale_pw_", 20),
        ("glcbt-", 20),
        ("glptt-", 20),
        ("ops_", 20),
        ("sntryu_", 20),
        ("figu_", 20),
        ("KGAT_", 20),
        ("rpa_", 20),
        ("ak-", 20),
        ("as-", 20),
        // Wave 121 batch A: Square, Brevo, Fly.io,
        // Heroku, and Facebook access-token prefixes
        // leaked bare.
        ("sq0atp-", 20),
        ("sq0csp-", 20),
        ("xkeysib-", 20),
        ("fo1_", 20),
        ("fm1_", 20),
        ("HRKU-", 20),
        ("EAACEdEose0cBA", 20),
        // Wave 122 batch A: Stripe publishable prefixes
        // beside sk_live_/rk_live_.
        ("pk_live_", 16),
        ("pk_test_", 16),
        // Wave 124 batch A: Tencent AKID, Volcengine
        // AKLT, and Baidu ALTAK key prefixes leaked
        // bare beside the AWS access-key shapes.
        ("AKID", 20),
        ("AKLT", 20),
        ("ALTAK-", 16),
        // Wave 126 batch A: Alibaba's LTAI
        // access-key id beside the AKID/AKLT/ALTAK
        // shapes above.
        ("LTAI", 16),
        // Wave 125 batch A: Render, WooCommerce,
        // Vercel AI Gateway, Langfuse, legacy
        // Hugging Face, Square, Bitbucket, and
        // GitLab agent key prefixes leaked bare.
        ("rnd_", 20),
        ("ck_", 20),
        ("cs_", 20),
        ("vck_", 20),
        ("pk-lf-", 20),
        ("api_org_", 20),
        ("EAAA", 20),
        ("ATBB", 20),
        ("glagent-", 20),
    ];
    fn placeholder_word(tail: &str) -> bool {
        let lower = tail.to_ascii_lowercase();
        [
            "xxxx",
            "example",
            "placeholder",
            "your-",
            "your_",
            "changeme",
            "redacted",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    }
    fn placeholder_tail(tail: &str) -> bool {
        if placeholder_word(tail) {
            return true;
        }
        let mut distinct = [false; 128];
        let mut count = 0usize;
        for b in tail.bytes() {
            if (b as usize) < 128 && !distinct[b as usize] {
                distinct[b as usize] = true;
                count += 1;
            }
        }
        count < 4
    }
    let bytes = text.as_bytes();
    let boundary_before = |start: usize| {
        start == 0
            || !(bytes[start - 1].is_ascii_alphanumeric()
                || matches!(bytes[start - 1], b'_' | b'-'))
    };
    let mut spans: Vec<(usize, usize)> = Vec::new();
    // Known key prefixes.
    for (prefix, min_tail) in KEY_PREFIXES {
        for (start, _) in text.match_indices(prefix) {
            if !boundary_before(start) {
                continue;
            }
            let tail_start = start + prefix.len();
            let mut end = tail_start;
            while end < text.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            let tail = &text[tail_start..end];
            if tail.len() >= *min_tail && !placeholder_tail(tail) {
                spans.push((start, end));
            }
        }
    }
    // AWS access key ids: AKIA/ASIA + 16 uppercase/digits,
    // exactly 20 chars (the guardrails rule). Wave 120
    // batch A: the remaining AWS unique-id prefixes
    // state the same credential shape.
    for prefix in [
        "AKIA", "ASIA", "ABIA", "ACCA", "AGPA", "AIDA", "AIPA", "ANPA", "ANVA", "APKA", "AROA",
        "ASCA",
    ] {
        for (start, _) in text.match_indices(prefix) {
            if !boundary_before(start) {
                continue;
            }
            let end = start + 20;
            let Some(candidate) = text.get(start..end) else {
                continue;
            };
            if candidate[4..]
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && !bytes.get(end).is_some_and(|b| b.is_ascii_alphanumeric())
                && !placeholder_tail(&candidate[4..])
            {
                spans.push((start, end));
            }
        }
    }
    // Bare JWTs (wave 99 batch A): three base64url
    // segments, the first the `eyJ` JSON-header shape.
    // The presented secret is exact-scrubbed at the
    // transport; this catches a sibling/rotated session
    // credential echoed beside it, like the key
    // prefixes above. Two segments or a short eyJ word
    // is prose, and trailing sentence punctuation is
    // not part of the token.
    for (start, _) in text.match_indices("eyJ") {
        if !boundary_before(start) {
            continue;
        }
        let mut end = start;
        while end < text.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.'))
        {
            end += 1;
        }
        while end > start && bytes[end - 1] == b'.' {
            end -= 1;
        }
        let candidate = &text[start..end];
        let mut segments = candidate.split('.');
        let jwt_shape = candidate.len() >= 40
            && segments.clone().count() == 3
            && segments.all(|segment| segment.len() >= 4);
        if jwt_shape && !placeholder_word(candidate) {
            spans.push((start, end));
        }
    }
    // Google OAuth access tokens (wave 107 batch A):
    // the `ya29.` prefix with a dotted tail scrubbed
    // nothing bare, where the presented secret is only
    // exact-scrubbed and a sibling token leaked whole.
    for (start, _) in text.match_indices("ya29.") {
        if !boundary_before(start) {
            continue;
        }
        let mut end = start;
        while end < text.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.'))
        {
            end += 1;
        }
        while end > start && bytes[end - 1] == b'.' {
            end -= 1;
        }
        if end - start >= 30 && !placeholder_word(&text[start..end]) {
            spans.push((start, end));
        }
    }
    // Current Google API keys (wave 108 batch A):
    // the `AQ.` auth-key shape leaked bare beside the
    // legacy `AIza` prefix the table already knows.
    for (start, _) in text.match_indices("AQ.") {
        if !boundary_before(start) {
            continue;
        }
        let mut end = start;
        while end < text.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.'))
        {
            end += 1;
        }
        while end > start && bytes[end - 1] == b'.' {
            end -= 1;
        }
        if end - start >= 30 && !placeholder_word(&text[start..end]) {
            spans.push((start, end));
        }
    }
    // Wave 124 batch A: a Baidu bearer token
    // (`bce-v3/ALTAK-<id>/<signature>`) leaked its
    // signature tail bare; the prefix scan above
    // stops at the slash.
    for (start, _) in text.match_indices("bce-v3/") {
        if !boundary_before(start) {
            continue;
        }
        let mut end = start;
        while end < text.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'/'))
        {
            end += 1;
        }
        while end > start && bytes[end - 1] == b'/' {
            end -= 1;
        }
        if end - start >= 30 && !placeholder_word(&text[start..end]) {
            spans.push((start, end));
        }
    }
    // PEM private-key blocks (wave 107 batch A): the
    // header, base64 body, and footer are one
    // credential; a field echo scrubbed only the first
    // token and the body leaked line by line.
    for (start, _) in text.match_indices("-----BEGIN ") {
        let Some(header_end) = text[start..].find("PRIVATE KEY-----") else {
            continue;
        };
        let body_start = start + header_end + "PRIVATE KEY-----".len();
        let end = match text[body_start..].find("-----END ") {
            Some(end_start) => {
                let end_start = body_start + end_start;
                match text[end_start + 10..].find("-----") {
                    Some(close) => end_start + 10 + close + 5,
                    _ => end_start,
                }
            }
            None => {
                // No footer: the base64 body run is
                // still the credential.
                let mut end = body_start;
                while end < text.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || matches!(bytes[end], b'+' | b'/' | b'=' | b'\n' | b'\r' | b' '))
                {
                    end += 1;
                }
                end
            }
        };
        if end > start {
            spans.push((start, end));
        }
    }
    // `Bearer <token>` / `Basic <token>` (any case): the token span only, so
    // the scheme word the message states survives. A short
    // token is prose (`bearer token is invalid`), not a
    // credential. The token may be quoted (wave 98 batch
    // A: `Bearer "…"` leaked).
    let lower = text.to_ascii_lowercase();
    let token_end = |from: usize| {
        let mut end = from;
        while end < text.len()
            && (bytes[end].is_ascii_alphanumeric()
                // A colon or percent inside the value is
                // part of the credential (`abc:def`, a
                // percent-encoded echo); stopping there
                // scrubbed only the head and leaked the
                // tail (wave 102 batch A). A pipe joins
                // the same way (wave 105 batch A: the
                // Sanctum `123|secret` shape scrubbed
                // only the short head), and so do the
                // password punctuation bytes `@!#$*`
                // (wave 106 batch A) and `&^` (wave 108
                // batch A: stopping there scrubbed only
                // a short head, or nothing).
                || matches!(bytes[end], b'_' | b'-' | b'.' | b'~' | b'+' | b'/' | b'=' | b':' | b'%' | b'|' | b'@' | b'!' | b'#' | b'$' | b'*' | b'^'))
        {
            end += 1;
        }
        end
    };
    // Wave 108 batch A: a Bearer/Basic credential may
    // carry `&`; the shared token scan must not, or a
    // query/connection-string value would swallow the
    // parameters after its `&` separator.
    let bearer_token_end = |from: usize| {
        let mut end = token_end(from);
        while bytes.get(end) == Some(&b'&') {
            let next = token_end(end + 1);
            if next == end + 1 {
                break;
            }
            end = next;
        }
        end
    };
    for scheme in ["bearer", "basic"] {
        for (start, _) in lower.match_indices(scheme) {
            if !boundary_before(start) {
                continue;
            }
            let mut token_start = start + scheme.len();
            if !bytes
                .get(token_start)
                .is_some_and(|b| matches!(b, b' ' | b'\t'))
            {
                continue;
            }
            while bytes
                .get(token_start)
                .is_some_and(|b| matches!(b, b' ' | b'\t' | b'"' | b'\''))
            {
                token_start += 1;
            }
            let end = bearer_token_end(token_start);
            let token = &text[token_start..end];
            if token.len() >= 8 && !placeholder_word(token) {
                spans.push((token_start, end));
            }
        }
    }
    // Wave 116 batch A: a Google OAuth refresh
    // token (`1//0…`) echoed beside the `ya29.`
    // access token above.
    for (start, _) in text.match_indices("1//") {
        if !boundary_before(start) {
            continue;
        }
        let mut end = start + 3;
        while end < text.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
        {
            end += 1;
        }
        let tail = &text[start + 3..end];
        if tail.len() >= 20 && !placeholder_tail(tail) {
            spans.push((start, end));
        }
    }
    // Wave 117 batch A: dotted and URL-shaped
    // credentials leaked whole: a SendGrid key
    // (`SG.<id>.<secret>`), a Slack incoming-webhook
    // URL (the path is the credential), and a
    // Telegram bot token (`<digits>:AA<secret>`).
    for (start, _) in text.match_indices("SG.") {
        if !boundary_before(start) {
            continue;
        }
        let mut end = start;
        while end < text.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.'))
        {
            end += 1;
        }
        while end > start && bytes[end - 1] == b'.' {
            end -= 1;
        }
        let candidate = &text[start..end];
        if candidate.len() >= 40
            && candidate.matches('.').count() == 2
            && !placeholder_word(candidate)
        {
            spans.push((start, end));
        }
    }
    for marker in ["hooks.slack.com/services/", "discord.com/api/webhooks/"] {
        for (start, _) in text.match_indices(marker) {
            let mut end = start + marker.len();
            while end < text.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'/'))
            {
                end += 1;
            }
            if end - (start + marker.len()) >= 20 {
                spans.push((start + marker.len(), end));
            }
        }
    }
    {
        let mut i = 0;
        while i < text.len() {
            if bytes[i].is_ascii_digit() && boundary_before(i) {
                let mut j = i;
                while j < text.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if (6..=12).contains(&(j - i))
                    && bytes.get(j) == Some(&b':')
                    && text[j + 1..].starts_with("AA")
                {
                    let mut end = j + 1;
                    while end < text.len()
                        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
                    {
                        end += 1;
                    }
                    if end - (j + 1) >= 30 && !placeholder_word(&text[j + 1..end]) {
                        spans.push((i, end));
                    }
                    i = end;
                    continue;
                }
                i = j;
                continue;
            }
            i += 1;
        }
    }
    // Wave 118 batch A: a Twilio API key
    // (`SK` + 32 hex) echoed bare leaked whole.
    for (start, _) in text.match_indices("SK") {
        if !boundary_before(start) {
            continue;
        }
        let end = start + 34;
        let Some(candidate) = text.get(start..end) else {
            continue;
        };
        if candidate[2..].bytes().all(|b| b.is_ascii_hexdigit())
            && !bytes.get(end).is_some_and(|b| b.is_ascii_alphanumeric())
            && !placeholder_tail(&candidate[2..])
        {
            spans.push((start, end));
        }
    }
    // Credential field/header echoes (wave 97 batch A,
    // generalized wave 98 batch A): `x-api-key: <value>`,
    // the JSON echo `"api_key": "<value>"`, and friends
    // stated the presented (or a sibling/rotated)
    // credential verbatim; the exact-secret scrub covers
    // the presented value, this covers the shape. The
    // separator may be `:` or `=`, the name and value
    // may be quoted, and an authorization value may carry
    // a non-Bearer scheme (`Token`, `ApiKey`, …) whose
    // credential is the token after it. A cookie value
    // is every `name=value` pair it states. A short value
    // is prose.
    for name in [
        "x-api-key",
        "api-key",
        "api_key",
        "apikey",
        // Wave 126 batch A: the spaced `api key`
        // label leaked its value whole beside the
        // api_key/apikey twins.
        "api key",
        // Wave 127 batch A: the remaining spaced
        // credential labels leaked whole beside
        // their api_key/private_key/access_token
        // twins (the colon form of token/secret
        // labels scrubbed by the bare second word,
        // the is form and every key/code label
        // did not).
        "private key",
        "secret key",
        "access key",
        "subscription key",
        "master key",
        "service key",
        "account key",
        "signing key",
        "encryption key",
        "license key",
        "consumer key",
        "webhook key",
        "ssh key",
        "admin key",
        "root key",
        "decryption key",
        "session key",
        "shared access key",
        "secret access key",
        "access key id",
        "auth key",
        "api token",
        "access token",
        "refresh token",
        "id token",
        "client secret",
        "api secret",
        "auth token",
        "session token",
        "bearer token",
        "csrf token",
        "private token",
        "verification code",
        "recovery code",
        "one time code",
        "pin code",
        "security code",
        "confirmation code",
        "activation code",
        "pairing code",
        "device code",
        "user code",
        "grant code",
        "exchange code",
        "two factor code",
        "backup code",
        "mfa code",
        "pass phrase",
        "app secret",
        "application secret",
        "shared secret",
        "consumer secret",
        "webhook secret",
        "signing secret",
        "encryption secret",
        // Wave 128 batch A: the remaining spaced
        // credential labels leaked whole beside
        // their api_key/private_key twins (the
        // colon form of some scrubbed by the bare
        // second word, the is form and every
        // key/code/phrase label did not).
        "otp code",
        "one-time code",
        "pgp key",
        "activation key",
        "product key",
        "seed phrase",
        "mnemonic phrase",
        "wallet seed",
        "tenant key",
        "project key",
        "org key",
        "organization key",
        "organisation key",
        "gateway key",
        "provider key",
        "vendor key",
        "partner key",
        "developer key",
        "app key",
        "application key",
        "client key",
        "shared key",
        "saml assertion",
        "database password",
        "db password",
        "admin password",
        "user password",
        "login password",
        "account password",
        "wifi password",
        "totp secret",
        "master secret",
        "secret token",
        "session cookie",
        "auth cookie",
        "jwt token",
        "oauth token",
        "one-time password",
        "one time password",
        "x-goog-api-key",
        "proxy-authorization",
        "authorization",
        "x-auth-token",
        "auth-token",
        "auth_token",
        "authtoken",
        "access_token",
        "accesstoken",
        "refresh_token",
        "refreshtoken",
        "id_token",
        "idtoken",
        "x-access-token",
        "x-session-id",
        "session-id",
        "session_id",
        "sessionid",
        "client_secret",
        "clientsecret",
        "api_secret",
        "apisecret",
        "private_key",
        "privatekey",
        "password",
        "passwd",
        // Wave 121 batch A: the `pwd` password
        // label beside `passwd`.
        "pwd",
        "cookie",
        // Wave 101 batch A: the hyphenated header
        // spellings of the names above, and `Set-Cookie`
        // (the bare `cookie` match inside it failed the
        // token boundary on the hyphen).
        "access-token",
        "refresh-token",
        "id-token",
        "client-secret",
        "api-secret",
        "private-key",
        "session-token",
        "x-session-token",
        "set-cookie",
        // Wave 102 batch A: the remaining common field
        // spellings, and env-assignment suffixes
        // (`OPENAI_API_KEY=…` — the compound name's `_`
        // prefix defeated the token boundary, so a
        // custom value in a config-dump echo leaked).
        "x_api_key",
        "secret_key",
        "secret-key",
        "access_key",
        "access-key",
        "x-access-key",
        "bearer_token",
        "bearer-token",
        "csrf_token",
        "x-csrf-token",
        "private-token",
        "personal_access_token",
        "x-signature",
        "signature",
        "token",
        "secret",
        "session",
        "_api_key",
        "_access_key",
        "_private_key",
        "_token",
        "_secret",
        "_password",
        // Wave 103 batch A: camelCase compounds
        // (lowercased here: `secretKey`, `accessKey`,
        // `xApiKey`, `bearerToken`, `csrfToken`),
        // env compounds whose credential segment is
        // not final (`MY_SECRET_KEY`, `MY_SESSION_ID`,
        // `MY_AUTHORIZATION`), and the remaining
        // common header compounds.
        "secretkey",
        "accesskey",
        "xapikey",
        "bearertoken",
        "csrftoken",
        "sessiontoken",
        "personalaccesstoken",
        "_secret_key",
        "_session_id",
        "_authorization",
        "x-api-token",
        "api-token",
        "auth-key",
        "x-auth-key",
        "subscription-key",
        "ocp-apim-subscription-key",
        "x-rapidapi-key",
        "x-authorization",
        // Wave 104 batch A: hyphen compounds
        // (`anthropic-api-key`, `openai-auth-token`)
        // state the credential as the tail of a
        // compound name, exactly as the underscore
        // compounds above; the hyphen defeated the
        // token boundary and the value leaked.
        "-api-key",
        "-auth-token",
        "-access-token",
        "-refresh-token",
        "-id-token",
        "-api-secret",
        "-client-secret",
        "-private-key",
        "-access-key",
        "-secret-key",
        "-session-id",
        "-authorization",
        "-secret",
        "-token",
        "-password",
        // Wave 105 batch A: camelCase twins of the
        // hyphenated names above (`apiToken` beside
        // `api-token`, `subscriptionKey` beside
        // `subscription-key`; lowercased here).
        "apitoken",
        "authkey",
        "xauthkey",
        "xapitoken",
        "privatetoken",
        "subscriptionkey",
        "secrettoken",
        "ocpapimsubscriptionkey",
        "xrapidapikey",
        // Wave 106 batch A: the Azure credential names
        // (`AccountKey` in a connection-string echo,
        // `masterKey`, `sharedAccessKey`) and the plain
        // `credentials` field, hyphenated and camelCase
        // (lowercased here).
        "accountkey",
        "account-key",
        "masterkey",
        "master-key",
        "servicekey",
        "service-key",
        "sharedaccesskey",
        "shared-access-key",
        "connectionstring",
        "connection-string",
        "credential",
        "credentials",
        // Wave 107 batch A: the access-key-id,
        // OAuth-token, JWT/bearer field, passphrase,
        // and encryption/signing-key names.
        "access_key_id",
        "access-key-id",
        "accesskeyid",
        "oauth_token",
        "oauth-token",
        "oauthtoken",
        "jwt",
        "bearer",
        "passphrase",
        // Wave 122 batch A: pass-phrase / consumer-key /
        // auth-code / license-key / seed-phrase /
        // password-hash / verification-code names.
        "pass_phrase",
        "pass-phrase",
        "consumer_key",
        "consumer-key",
        "consumerkey",
        "auth_code",
        "auth-code",
        "authorization_code",
        "authorization-code",
        "license_key",
        "license-key",
        "seed_phrase",
        "seed-phrase",
        "mnemonic",
        "password_hash",
        "password-hash",
        "verification_code",
        "verification-code",
        "mfa_code",
        "mfa-code",
        "encryption_key",
        "encryption-key",
        "signing_key",
        "signing-key",
        // Wave 123 batch A: session/master/service/account-key, session-cookie, and otp/recovery/backup-code labels (camelCase spellings lowercased here: the scan runs on lowercased text, wave 125 batch A).
        "session_key",
        "session-key",
        "sessionkey",
        "master_key",
        "master-key",
        "masterkey",
        "service_key",
        "service-key",
        "servicekey",
        "account_key",
        "account-key",
        "accountkey",
        "decryption_key",
        "decryption-key",
        "decryptionkey",
        "root_key",
        "root-key",
        "rootkey",
        "admin_key",
        "admin-key",
        "adminkey",
        "webhook_key",
        "webhook-key",
        "webhookkey",
        "ssh_key",
        "ssh-key",
        "sshkey",
        "session_cookie",
        "session-cookie",
        "sessioncookie",
        "otp",
        "totp",
        "pin_code",
        "pin-code",
        "pincode",
        "recovery_code",
        "recovery-code",
        "recoverycode",
        "backup_code",
        "backup-code",
        "backupcode",
        "security_code",
        "security-code",
        "securitycode",
        "confirmation_code",
        "confirmation-code",
        "confirmationcode",
        "activation_code",
        "activation-code",
        "activationcode",
        "pairing_code",
        "pairing-code",
        "pairingcode",
        "device_code",
        "device-code",
        "devicecode",
        "user_code",
        "user-code",
        "usercode",
        "grant_code",
        "grant-code",
        "grantcode",
        "exchange_code",
        "exchange-code",
        "exchangecode",
        "one_time_code",
        "one-time-code",
        "onetimecode",
        "two_factor_code",
        "two-factor-code",
        "twofactorcode",
        // Wave 108 batch A: credential-id fields,
        // signed-URL signature/credential parameters
        // (`X-Amz-Signature`, `X-Amz-Credential`), and
        // the Azure shared-access-signature name.
        "private_key_id",
        "api_key_id",
        "secret_key_id",
        "sharedaccesssignature",
        "shared-access-signature",
        "shared_access_signature",
        "awsaccesskeyid",
        "googleaccessid",
        "-signature",
        "-credential",
        // Wave 116 batch A: the AWS secret-access-key
        // field beside `secret_key` / `access_key`.
        "secret_access_key",
        "secret-access-key",
        "secretaccesskey",
        "_secret_access_key",
        // Wave 124 batch A: the bare secret-access
        // label beside secret-access-key leaked.
        "secret_access",
        "secret-access",
        "secretaccess",
        // Wave 129 batch A: the spaced database-url
        // / connection-string / auth-header /
        // basic-auth / session-id / storage-key /
        // auth-code / login-code / magic-link /
        // signed-url labels and the dsn/passcode/pin
        // labels leaked whole beside their
        // connection-string/session_id/auth_code
        // twins, with the underscore spellings.
        "database url",
        "database_url",
        "connection string",
        "connection_string",
        "dsn",
        "passcode",
        "auth header",
        "auth_header",
        "basic auth",
        "basic_auth",
        "session id",
        "storage key",
        "storage_key",
        "pin",
        "auth code",
        "login code",
        "login_code",
        "magic link",
        "magic_link",
        "signed url",
        "signed_url",
        "presigned url",
        // Wave 130 batch A: the cvv/cvc, card-
        // number/credit-card, iban/ssn, and
        // 2fa/totp-code labels leaked whole
        // beside security code / verification
        // code / otp.
        "cvv",
        "cvc",
        "card number",
        "card_number",
        "credit card",
        "credit-card",
        "credit_card",
        "iban",
        "ssn",
        "2fa code",
        "2fa_code",
        "totp code",
        "totp_code",
        "presigned_url",
        // Wave 131 batch A: the password-hash/
        // digest, otp-code, bare 2fa,
        // authenticator-code, security/secret-
        // answer, and recovery/backup-key labels
        // beside password_hash / otp code / 2fa
        // code / verification code leaked whole.
        "password hash",
        "password digest",
        "otp_code",
        "otp-code",
        "2fa",
        "authenticator code",
        "authenticator_code",
        "security answer",
        "security_answer",
        "secret answer",
        "secret_answer",
        "recovery key",
        "recovery_key",
        "backup key",
        // Wave 132 batch A: the account/routing/
        // passport-number, bank-account, sort-
        // code, and tax/national-id labels beside
        // iban / ssn / card number leaked whole.
        "account number",
        "account_number",
        "routing number",
        "routing_number",
        "passport number",
        "passport_number",
        "bank account",
        "bank_account",
        "sort code",
        "sort_code",
        "tax id",
        "tax_id",
        "national id",
        "national_id",
        "backup_key",
        // Wave 133 batch A: the driver-
        // license, license-number, social-
        // security-number, date-of-birth,
        // iban-number, swift-code, wallet-
        // address, and recovery-phrase
        // labels beside ssn / iban / seed
        // phrase leaked whole.
        "driver license",
        "drivers license",
        "license number",
        "social security number",
        "social_security_number",
        "date of birth",
        "birth date",
        "dob",
        "iban number",
        "swift code",
        "wallet address",
        // Wave 134 batch A: the pin-number,
        // maiden-name, cvv2/cvc2, expiry/
        // expiration-date, card-expiry, seed-
        // words, private-seed, and secret/
        // backup-phrase labels beside pin code
        // / cvv / seed phrase / recovery
        // phrase leaked whole.
        "pin number",
        "maiden name",
        "mother's maiden name",
        "cvv2",
        "cvc2",
        "expiry date",
        "expiration date",
        "card expiry",
        "seed words",
        "private seed",
        "secret phrase",
        "backup phrase",
        "recovery phrase",
    ] {
        for (start, _) in lower.match_indices(name) {
            // An underscore-suffix name (`_api_key`)
            // states its credential as the tail of a
            // compound env-style name, so a word byte
            // before it is the compound, not a boundary
            // failure (wave 102 batch A).
            let compound = name.starts_with(['_', '-'])
                && start > 0
                && (bytes[start - 1].is_ascii_alphanumeric()
                    || matches!(bytes[start - 1], b'_' | b'-'));
            if !boundary_before(start) && !compound {
                continue;
            }
            let mut value_start = start + name.len();
            // Optional closing quote of a JSON field name,
            // then the separator.
            if bytes
                .get(value_start)
                .is_some_and(|b| matches!(b, b'"' | b'\''))
            {
                value_start += 1;
            }
            while bytes
                .get(value_start)
                .is_some_and(|b| matches!(b, b' ' | b'\t'))
            {
                value_start += 1;
            }
            // Wave 128 batch A: a single-word label
            // states its credential in the is form
            // too (`the password is <value>`,
            // `credential is <value>` leaked whole
            // beside the spaced-label twin); the long
            // floor below keeps prose (`password is
            // incorrect`, `token is invalid`) intact.
            let mut is_form_long_floor = false;
            if bytes
                .get(value_start)
                .is_some_and(|b| matches!(b, b':' | b'='))
            {
                value_start += 1;
            } else if lower[value_start..].starts_with("is ") {
                // Wave 126 batch A: `api key is <value>`
                // states the credential as the colon
                // form does.
                is_form_long_floor = !name.contains(' ');
                value_start += 3;
            } else {
                continue;
            }
            while bytes
                .get(value_start)
                .is_some_and(|b| matches!(b, b' ' | b'\t'))
            {
                value_start += 1;
            }
            // A quoted value runs to its closing quote
            // (wave 107 batch A): a passphrase with
            // spaces scrubbed only its first word, or
            // nothing under the length floor, and the
            // rest leaked. The quotes themselves stay.
            let quote = match bytes.get(value_start) {
                Some(q @ (b'"' | b'\'')) => {
                    value_start += 1;
                    Some(*q)
                }
                _ => None,
            };
            if let Some(quote) = quote {
                if !matches!(name, "cookie" | "set-cookie") {
                    let mut end = value_start;
                    while end < text.len() && bytes[end] != quote && bytes[end] != b'\n' {
                        // An escaped quote inside the
                        // value is not the closing quote.
                        if bytes[end] == b'\\' && bytes.get(end + 1) == Some(&quote) {
                            end += 1;
                        }
                        end += 1;
                    }
                    let value = &text[value_start..end];
                    // Wave 123 batch A: a short one-time
                    // code / password value (`mfa_code:
                    // 482916`) is the credential; the
                    // 8-char prose floor leaked it where
                    // the `=` query form already scrubbed.
                    let min_len = if is_form_long_floor {
                        16
                    } else if matches!(name, "cvv" | "cvc") {
                        // Wave 130 batch A: a 3-digit
                        // card code is the credential;
                        // the is-form floor above keeps
                        // cvv-is-incorrect prose intact.
                        3
                    } else if name.contains("code")
                        || matches!(
                            name,
                            "otp"
                                | "totp"
                                | "2fa"
                                | "pwd"
                                | "passwd"
                                | "password"
                                | "pin"
                                | "passcode"
                        )
                    {
                        4
                    } else {
                        8
                    };
                    if value.len() >= min_len && !placeholder_word(value) {
                        spans.push((value_start, end));
                    }
                    continue;
                }
            }
            if matches!(name, "cookie" | "set-cookie") {
                // Every pair value in the cookie string:
                // `session=…; theme=…` — the first pair
                // alone was scrubbed before, the rest
                // leaked. Pair names survive.
                let mut cursor = value_start;
                loop {
                    // Pair name only: the token charset
                    // includes `=`, which is the pair
                    // separator here.
                    let mut pair_end = cursor;
                    while pair_end < text.len()
                        && (bytes[pair_end].is_ascii_alphanumeric()
                            || matches!(bytes[pair_end], b'_' | b'-' | b'.'))
                    {
                        pair_end += 1;
                    }
                    if bytes.get(pair_end) == Some(&b'=') {
                        let v_start = pair_end + 1;
                        let v_end = token_end(v_start);
                        let value = &text[v_start..v_end];
                        if value.len() >= if is_form_long_floor { 16 } else { 8 }
                            && !placeholder_word(value)
                        {
                            spans.push((v_start, v_end));
                        }
                        cursor = v_end;
                    } else {
                        let value = &text[cursor..pair_end];
                        if value.len() >= if is_form_long_floor { 16 } else { 8 }
                            && !placeholder_word(value)
                        {
                            spans.push((cursor, pair_end));
                        }
                        cursor = pair_end;
                    }
                    // `; next=value` continues the cookie.
                    let mut next = cursor;
                    while bytes.get(next).is_some_and(|b| matches!(b, b' ' | b'\t')) {
                        next += 1;
                    }
                    if bytes.get(next) != Some(&b';') {
                        break;
                    }
                    next += 1;
                    while bytes.get(next).is_some_and(|b| matches!(b, b' ' | b'\t')) {
                        next += 1;
                    }
                    if next >= text.len() || token_end(next) == next {
                        break;
                    }
                    cursor = next;
                }
                continue;
            }
            let mut end = token_end(value_start);
            // Scheme word: the credential is the token
            // after a known scheme word, not the scheme
            // itself. Wave 104 batch A: any credential
            // field may state it (`x-authorization: Token
            // ...`, `auth-key: ApiKey ...` leaked the
            // credential after the scheme word).
            {
                let scheme = &lower[value_start..end];
                if matches!(
                    scheme,
                    "token"
                        | "apikey"
                        | "api-key"
                        | "digest"
                        | "signature"
                        | "hmac"
                        | "negotiate"
                        | "ntlm"
                        | "aws4-hmac-sha256"
                ) {
                    let mut token_start = end;
                    while bytes
                        .get(token_start)
                        .is_some_and(|b| matches!(b, b' ' | b'\t' | b'"' | b'\''))
                    {
                        token_start += 1;
                    }
                    let token_span_end = token_end(token_start);
                    if token_span_end > token_start {
                        value_start = token_start;
                        end = token_span_end;
                    }
                }
            }
            let value = &text[value_start..end];
            // Wave 123 batch A: see the quoted-value
            // floor above (short code/password values).
            let min_len = if is_form_long_floor {
                16
            } else if matches!(name, "cvv" | "cvc") {
                3
            } else if name.contains("code")
                || matches!(
                    name,
                    "otp" | "totp" | "2fa" | "pwd" | "passwd" | "password" | "pin" | "passcode"
                )
            {
                4
            } else {
                8
            };
            if value.len() >= min_len && !placeholder_word(value) {
                spans.push((value_start, end));
            }
        }
    }
    // `api_key=` / `key=` query values. The `api_key`
    // spellings are credential names wherever they state a
    // value; a bare `key=` only in query position (`?`/`&`/
    // `;` before it), so prose (`key=value pairs`) and
    // longer names (`monkey=`) stay. The value runs to the
    // next query/quote/whitespace delimiter.
    for (name, query_only) in [
        ("api_key", false),
        ("apikey", false),
        ("api-key", false),
        ("access_token", false),
        ("accesstoken", false),
        ("auth_token", false),
        ("authtoken", false),
        ("refresh_token", false),
        ("refreshtoken", false),
        ("id_token", false),
        ("idtoken", false),
        ("client_secret", false),
        ("clientsecret", false),
        ("api_secret", false),
        ("apisecret", false),
        ("session_id", false),
        ("sessionid", false),
        // Wave 101 batch A: hyphenated query spellings.
        ("access-token", false),
        ("refresh-token", false),
        ("id-token", false),
        ("client-secret", false),
        ("api-secret", false),
        ("session-token", false),
        // Wave 102 batch A: env-assignment suffixes and
        // the remaining field spellings in query form.
        ("secret_key", false),
        ("access_key", false),
        ("x_api_key", false),
        ("_api_key", false),
        ("_access_key", false),
        ("_private_key", false),
        ("_token", false),
        ("_secret", false),
        ("_password", false),
        // Wave 103 batch A: camelCase/env compounds
        // in query form, as in the field list above.
        ("secretkey", false),
        ("accesskey", false),
        ("xapikey", false),
        ("bearertoken", false),
        ("csrftoken", false),
        ("sessiontoken", false),
        ("_secret_key", false),
        ("_session_id", false),
        ("_authorization", false),
        ("signature", true),
        ("password", true),
        ("key", true),
        // Wave 105 batch A: camelCase twins in query
        // form, as in the field list above.
        ("apitoken", false),
        ("authkey", false),
        ("xauthkey", false),
        ("xapitoken", false),
        ("privatetoken", false),
        ("subscriptionkey", false),
        ("secrettoken", false),
        // Wave 106 batch A: Azure/credential names in
        // query form, as in the field list above (a
        // short query value states the credential too).
        ("accountkey", false),
        ("account-key", false),
        ("masterkey", false),
        ("master-key", false),
        ("servicekey", false),
        ("service-key", false),
        ("sharedaccesskey", false),
        ("shared-access-key", false),
        ("credentials", false),
        // Wave 104 batch A: signed-URL query spellings.
        ("token", true),
        ("secret", true),
        ("auth", true),
        // Wave 107 batch A: the remaining credential
        // names in query form (a short query value
        // states the credential too).
        ("access_key_id", false),
        ("oauth_token", false),
        ("passwd", true),
        // Wave 121 batch A: see the field list.
        ("pwd", true),
        ("session", true),
        ("csrf_token", false),
        ("x-signature", true),
        ("jwt", true),
        ("bearer", true),
        ("passphrase", true),
        ("pass_phrase", false),
        ("pass-phrase", false),
        ("consumer_key", false),
        ("consumer-key", false),
        ("consumerkey", false),
        ("auth_code", false),
        ("auth-code", false),
        ("authorization_code", false),
        ("authorization-code", false),
        ("license_key", false),
        ("license-key", false),
        ("seed_phrase", false),
        ("seed-phrase", false),
        ("mnemonic", false),
        ("password_hash", false),
        ("password-hash", false),
        ("verification_code", false),
        ("verification-code", false),
        ("mfa_code", false),
        ("mfa-code", false),
        // Wave 108 batch A: signed-URL parameters
        // (AWS `X-Amz-*`, Azure SAS `sig`) and the
        // credential-id spellings in query form.
        ("-signature", false),
        ("-credential", false),
        ("sig", true),
        ("sharedaccesssignature", false),
        ("awsaccesskeyid", false),
        ("googleaccessid", false),
        ("private_key_id", false),
        ("api_key_id", false),
        ("secret_access_key", false),
        ("secretaccesskey", false),
        // Wave 117 batch A: hyphen-compound query
        // names (`?x-api-key=`, `?anthropic-api-key=`,
        // `?X-Amz-Security-Token=`) state the
        // credential as the tail of a compound name,
        // exactly as the field list above judges; the
        // hyphen defeated the token boundary and the
        // query value leaked.
        ("x-api-key", false),
        ("x-auth-token", false),
        ("bearer-token", false),
        ("secret-access-key", false),
        ("_secret_access_key", false),
        ("-api-key", false),
        ("-auth-token", false),
        ("-access-token", false),
        ("-refresh-token", false),
        ("-id-token", false),
        ("-api-secret", false),
        ("-client-secret", false),
        ("-private-key", false),
        ("-access-key", false),
        ("-secret-key", false),
        ("-session-id", false),
        ("-authorization", false),
        ("-secret", false),
        ("-token", false),
        ("-password", false),
        // Wave 118 batch A: subscription-key and the
        // remaining field-list names in query form.
        ("subscription-key", false),
        ("-subscription-key", false),
        ("auth-key", false),
        ("x-auth-key", false),
        ("api-token", false),
        ("x-api-token", false),
        ("private_key", false),
        ("privatekey", false),
        ("connectionstring", false),
        ("connection-string", false),
        ("credential", false),
        ("encryption_key", false),
        ("encryption-key", false),
        ("signing_key", false),
        ("signing-key", false),
        // Wave 123 batch A: see the field list.
        ("session_key", false),
        ("session-key", false),
        ("sessionkey", false),
        ("master_key", false),
        ("master-key", false),
        ("masterkey", false),
        ("service_key", false),
        ("service-key", false),
        ("servicekey", false),
        ("account_key", false),
        ("account-key", false),
        ("accountkey", false),
        ("decryption_key", false),
        ("decryption-key", false),
        ("decryptionkey", false),
        ("root_key", false),
        ("root-key", false),
        ("rootkey", false),
        ("admin_key", false),
        ("admin-key", false),
        ("adminkey", false),
        ("webhook_key", false),
        ("webhook-key", false),
        ("webhookkey", false),
        ("ssh_key", false),
        ("ssh-key", false),
        ("sshkey", false),
        ("session_cookie", false),
        ("session-cookie", false),
        ("sessioncookie", false),
        ("otp", false),
        ("totp", false),
        ("pin_code", false),
        ("pin-code", false),
        ("pincode", false),
        ("recovery_code", false),
        ("recovery-code", false),
        ("recoverycode", false),
        ("backup_code", false),
        ("backup-code", false),
        ("backupcode", false),
        ("security_code", false),
        ("security-code", false),
        ("securitycode", false),
        ("confirmation_code", false),
        ("confirmation-code", false),
        ("confirmationcode", false),
        ("activation_code", false),
        ("activation-code", false),
        ("activationcode", false),
        ("pairing_code", false),
        ("pairing-code", false),
        ("pairingcode", false),
        ("device_code", false),
        ("device-code", false),
        ("devicecode", false),
        ("user_code", false),
        ("user-code", false),
        ("usercode", false),
        ("grant_code", false),
        ("grant-code", false),
        ("grantcode", false),
        ("exchange_code", false),
        ("exchange-code", false),
        ("exchangecode", false),
        ("one_time_code", false),
        ("one-time-code", false),
        ("onetimecode", false),
        ("two_factor_code", false),
        ("two-factor-code", false),
        ("twofactorcode", false),
        ("shared_access_signature", false),
        ("secret_key_id", false),
        // Wave 124 batch A: secret-access in query form.
        ("secret_access", false),
        ("secret-access", false),
        ("secretaccess", false),
        // Wave 129 batch A: see the field list.
        ("database_url", false),
        ("connection_string", false),
        ("dsn", false),
        ("passcode", false),
        ("auth_header", false),
        ("basic_auth", false),
        ("storage_key", false),
        ("pin", true),
        ("login_code", false),
        ("magic_link", false),
        ("signed_url", false),
        // Wave 130 batch A: see the field list.
        ("cvv", false),
        ("cvc", false),
        ("card_number", false),
        ("credit_card", false),
        ("iban", false),
        ("ssn", false),
        ("2fa_code", false),
        ("totp_code", false),
        ("presigned_url", false),
        ("otp_code", false),
        ("2fa", false),
        ("authenticator_code", false),
        ("security_answer", false),
        ("secret_answer", false),
        ("recovery_key", false),
        // Wave 132 batch A: see the field list.
        ("account_number", false),
        ("routing_number", false),
        ("passport_number", false),
        ("bank_account", false),
        ("sort_code", false),
        ("tax_id", false),
        ("national_id", false),
        // Wave 133 batch A: see the field list.
        ("social_security_number", false),
        ("date_of_birth", false),
        ("birth_date", false),
        ("dob", false),
        ("license_number", false),
        ("driver_license", false),
        ("swift_code", false),
        ("wallet_address", false),
        // Wave 134 batch A: see the field list.
        ("pin_number", false),
        ("maiden_name", false),
        ("cvv2", false),
        ("cvc2", false),
        ("expiry_date", false),
        ("expiration_date", false),
        ("card_expiry", false),
        ("seed_words", false),
        ("private_seed", false),
        ("secret_phrase", false),
        ("backup_phrase", false),
        ("recovery_phrase", false),
        ("backup_key", false),
        ("cookie", true),
    ] {
        for (start, _) in lower.match_indices(name) {
            let value_start = start + name.len();
            if bytes.get(value_start) != Some(&b'=') {
                continue;
            }
            let before_ok = if query_only {
                start > 0 && matches!(bytes[start - 1], b'?' | b'&' | b';')
            } else {
                boundary_before(start)
                    || (name.starts_with(['_', '-'])
                        && start > 0
                        && (bytes[start - 1].is_ascii_alphanumeric()
                            || matches!(bytes[start - 1], b'_' | b'-')))
            };
            if !before_ok {
                continue;
            }
            let value_start = value_start + 1;
            let mut end = value_start;
            while end < text.len()
                && !matches!(
                    bytes[end],
                    b'&' | b';'
                        | b'#'
                        | b' '
                        | b'\t'
                        | b'\n'
                        | b'\r'
                        | b'"'
                        | b'\''
                        | b'<'
                        | b'>'
                        | b')'
                        | b']'
                        | b'}'
                        | b','
                )
            {
                end += 1;
            }
            let value = &text[value_start..end];
            if !value.is_empty() && !placeholder_word(value) {
                spans.push((value_start, end));
            }
        }
    }
    // URL userinfo: `scheme://userinfo@host` — the whole
    // userinfo (user, password, or a bare token) goes, the
    // host and path the message names stay.
    for (scheme_end, _) in text.match_indices("://") {
        let authority_start = scheme_end + 3;
        let mut authority_end = authority_start;
        while authority_end < text.len()
            && !matches!(
                bytes[authority_end],
                b'/' | b'?' | b'#' | b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'<' | b'>'
            )
        {
            authority_end += 1;
        }
        if let Some(at) = text[authority_start..authority_end].rfind('@') {
            if at > 0 {
                spans.push((authority_start, authority_start + at));
            }
        }
    }
    if spans.is_empty() {
        return text.to_string();
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end) in spans {
        if end <= cursor {
            continue;
        }
        // Wave 108 batch A: an overlapping span (a key
        // prefix inside a query/Bearer value span)
        // extends the one redaction; emitting a second
        // `[redacted]` for the overlap garbled the
        // message the classifier and client read.
        if start < cursor {
            cursor = end;
            continue;
        }
        out.push_str(&text[cursor..start]);
        out.push_str("[redacted]");
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Scrub the exact secret(s) presented to a candidate
/// out of an upstream error surface (wave 91 batch C
/// H1): the shape scrubber above cannot know a short
/// custom key (`k7x9q2`) or a short prefixed tail, and
/// an upstream echoing the presented credential in its
/// refusal relayed it verbatim to the terminal body,
/// the logs, and committed stream error frames. The
/// transport, which resolved the secret, replaces
/// every exact occurrence with `[redacted]` before the
/// body/frame leaves it. Longest first, so a secret
/// containing another is removed whole; empty secrets
/// state nothing. Wording around the secret survives,
/// so classifier verdicts (quota, auth) are unchanged.
pub fn scrub_exact_secrets(text: &str, secrets: &[String]) -> String {
    // The presented secret echoed percent-encoded (a
    // signed-URL refusal) or JSON-escaped (a message
    // embedding a JSON document) is the same credential
    // (wave 102 batch A): scrub those spellings too,
    // both hex cases. Variants are derived from the
    // secret and dropped with it, never stored.
    fn variants(secret: &str) -> Vec<String> {
        let mut out = vec![secret.to_string()];
        for upper in [true, false] {
            let mut encoded = String::with_capacity(secret.len());
            for byte in secret.bytes() {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                    encoded.push(byte as char);
                } else if upper {
                    encoded.push_str(&format!("%{byte:02X}"));
                } else {
                    encoded.push_str(&format!("%{byte:02x}"));
                }
            }
            if encoded != secret {
                out.push(encoded);
            }
        }
        let json_escaped = secret
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('/', "\\/");
        if json_escaped != secret {
            out.push(json_escaped);
        }
        // Wave 107 batch A: the hex and base64
        // spellings of the presented secret (a Basic
        // echo, a digest-style refusal) are the same
        // credential. Only for secrets long enough
        // that the encoding is not a common word.
        if secret.len() >= 6 {
            let hex_lower: String = secret.bytes().map(|b| format!("{b:02x}")).collect();
            out.push(hex_lower.to_ascii_uppercase());
            out.push(hex_lower);
            const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let bytes = secret.as_bytes();
            let mut encoded = String::new();
            for chunk in bytes.chunks(3) {
                let n = chunk.iter().fold(0u32, |acc, b| (acc << 8) | u32::from(*b))
                    << (8 * (3 - chunk.len()));
                for i in 0..4 {
                    if i <= chunk.len() {
                        encoded.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
                    } else {
                        encoded.push('=');
                    }
                }
            }
            out.push(encoded.trim_end_matches('=').to_string());
            out.push(encoded.replace('+', "-").replace('/', "_"));
            // Wave 108 batch A: unpadded base64url.
            out.push(
                encoded
                    .replace('+', "-")
                    .replace('/', "_")
                    .trim_end_matches('=')
                    .to_string(),
            );
            out.push(encoded);
        }
        out
    }
    /// One encoded spelling of `secret` at `start` in
    /// `text`: each secret byte stated literally,
    /// percent-encoded (either hex case, mixed or
    /// partial — wave 107 batch A: the uniform-case
    /// variants above missed both), form-encoded
    /// (`+` for a space), or JSON-escaped (`\/`,
    /// `\u002f`). Returns the end offset when at
    /// least one byte was encoded; a purely literal
    /// match is the exact replace's job.
    fn encoded_match(text: &str, start: usize, secret: &str) -> Option<usize> {
        let bytes = text.as_bytes();
        let secret_bytes = secret.as_bytes();
        let hex = |b: u8| -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        };
        let mut i = start;
        let mut j = 0;
        let mut encoded = false;
        while j < secret_bytes.len() {
            let want = secret_bytes[j];
            // Wave 109 batch A: an encoded opener byte
            // (`&amp;` for `&`, `%25` for `%`, `\\` for
            // `\`) must not be consumed as the literal
            // byte it encodes, or the rest of the echo
            // never matches and the secret leaks.
            let encoded_opener = bytes.get(i) == Some(&want)
                && match want {
                    b'&' => {
                        // Wave 110 batch A: uppercase and
                        // semicolon-less entity spellings
                        // state the same byte.
                        let rest = text[i + 1..].to_ascii_lowercase();
                        rest.starts_with("amp")
                            || rest.starts_with("#38")
                            || rest.starts_with("#x26")
                    }
                    b'%' => {
                        bytes
                            .get(i + 1)
                            .zip(bytes.get(i + 2))
                            .and_then(|(hi, lo)| Some(hex(*hi)? * 16 + hex(*lo)?))
                            == Some(b'%')
                    }
                    b'\\' => matches!(bytes.get(i + 1), Some(b'\\' | b'x')),
                    _ => false,
                };
            if bytes.get(i) == Some(&want) && !encoded_opener {
                i += 1;
                j += 1;
            } else if bytes.get(i) == Some(&b'%')
                && bytes
                    .get(i + 1)
                    .zip(bytes.get(i + 2))
                    .and_then(|(hi, lo)| Some(hex(*hi)? * 16 + hex(*lo)?))
                    == Some(want)
            {
                i += 3;
                j += 1;
                encoded = true;
            } else if want == b' ' && bytes.get(i) == Some(&b'+') {
                i += 1;
                j += 1;
                encoded = true;
            } else if bytes.get(i) == Some(&b'&')
                && ["amp", "lt", "gt", "quot", "apos"]
                    .iter()
                    .any(|entity| text[i + 1..].to_ascii_lowercase().starts_with(entity))
            {
                // Wave 109 batch A: a named HTML entity
                // (`&amp;`) states one byte, as the
                // numeric spelling below already does.
                // Wave 110 batch A: the uppercase
                // (`&AMP;`) and legacy semicolon-less
                // (`&amp`) spellings a browser decodes
                // state it too (`&apos` has no legacy
                // form and keeps its semicolon).
                let lower_rest = text[i + 1..].to_ascii_lowercase();
                let (len, ch) = [
                    ("amp", '&', true),
                    ("lt", '<', true),
                    ("gt", '>', true),
                    ("quot", '"', true),
                    ("apos", '\'', false),
                ]
                .into_iter()
                .find_map(|(name, ch, legacy)| {
                    if lower_rest.starts_with(&format!("{name};")) {
                        Some((name.len() + 1, ch))
                    } else if legacy && lower_rest.starts_with(name) {
                        Some((name.len(), ch))
                    } else {
                        None
                    }
                })?;
                let rest = secret.get(j..)?;
                if !rest.starts_with(ch) {
                    return None;
                }
                i += 1 + len;
                j += ch.len_utf8();
                encoded = true;
            } else if bytes.get(i) == Some(&b'&') && bytes.get(i + 1) == Some(&b'#') {
                // Wave 108 batch A: an HTML-entity echo
                // (`&#107;`, `&#x6b;`) states one byte.
                // Wave 110 batch A: the semicolon-less
                // spelling decodes the same way, and the
                // digit scan stops at the base's own
                // digits (a following letter is the next
                // secret byte, not part of the entity).
                let hex_entity = matches!(bytes.get(i + 2), Some(b'x' | b'X'));
                let digits_start = if hex_entity { i + 3 } else { i + 2 };
                let mut end = digits_start;
                while bytes.get(end).is_some_and(|b| {
                    if hex_entity {
                        b.is_ascii_hexdigit()
                    } else {
                        b.is_ascii_digit()
                    }
                }) {
                    end += 1;
                }
                if end == digits_start {
                    return None;
                }
                let digits = text.get(digits_start..end)?;
                let code = u32::from_str_radix(digits, if hex_entity { 16 } else { 10 }).ok()?;
                let ch = char::from_u32(code)?;
                let rest = secret.get(j..)?;
                if !rest.starts_with(ch) {
                    return None;
                }
                i = if bytes.get(end) == Some(&b';') {
                    end + 1
                } else {
                    end
                };
                j += ch.len_utf8();
                encoded = true;
            } else if bytes.get(i) == Some(&b'\\')
                && bytes.get(i + 1) == Some(&b'x')
                && bytes
                    .get(i + 2)
                    .zip(bytes.get(i + 3))
                    .and_then(|(hi, lo)| Some(hex(*hi)? * 16 + hex(*lo)?))
                    == Some(want)
            {
                // Wave 108 batch A: a `\xNN` escape echo.
                i += 4;
                j += 1;
                encoded = true;
            } else if bytes.get(i) == Some(&b'\\') {
                // JSON escapes: `\/` `\"` `\\` and the
                // control spellings state one byte;
                // `\uXXXX` states one codepoint.
                let simple = match bytes.get(i + 1) {
                    Some(b'/') => Some(b'/'),
                    Some(b'"') => Some(b'"'),
                    Some(b'\\') => Some(b'\\'),
                    Some(b'b') => Some(0x08),
                    Some(b'f') => Some(0x0c),
                    Some(b'n') => Some(b'\n'),
                    Some(b'r') => Some(b'\r'),
                    Some(b't') => Some(b'\t'),
                    _ => None,
                };
                if simple == Some(want) {
                    i += 2;
                    j += 1;
                    encoded = true;
                } else if bytes.get(i + 1) == Some(&b'u') {
                    let digits = text.get(i + 2..i + 6)?;
                    let code = u32::from_str_radix(digits, 16).ok()?;
                    let ch = char::from_u32(code)?;
                    let rest = secret.get(j..)?;
                    if !rest.starts_with(ch) {
                        return None;
                    }
                    i += 6;
                    j += ch.len_utf8();
                    encoded = true;
                } else {
                    return None;
                }
            } else {
                return None;
            }
        }
        encoded.then_some(i)
    }
    let mut ordered: Vec<String> = secrets
        .iter()
        .filter(|secret| !secret.is_empty())
        .flat_map(|secret| variants(secret))
        .collect();
    if ordered.is_empty() {
        return text.to_string();
    }
    ordered.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    ordered.dedup();
    let mut out = text.to_string();
    for secret in &ordered {
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "[redacted]");
        }
    }
    // Encoded spellings the uniform variants cannot
    // enumerate, longest secret first.
    let mut raw_secrets: Vec<&String> = secrets.iter().filter(|s| !s.is_empty()).collect();
    raw_secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    raw_secrets.dedup();
    for secret in raw_secrets {
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let bytes = out.as_bytes();
        let mut start = 0;
        while start < out.len() {
            // Only a literal first byte or an escape
            // opener can begin an encoded spelling.
            if bytes[start] == secret.as_bytes()[0]
                || matches!(bytes[start], b'%' | b'\\' | b'+' | b'&')
            {
                if let Some(end) = encoded_match(&out, start, secret) {
                    spans.push((start, end));
                    start = end;
                    continue;
                }
            }
            start += out[start..].chars().next().map_or(1, char::len_utf8);
        }
        if !spans.is_empty() {
            let mut scrubbed = String::with_capacity(out.len());
            let mut cursor = 0;
            for (span_start, span_end) in spans {
                scrubbed.push_str(&out[cursor..span_start]);
                scrubbed.push_str("[redacted]");
                cursor = span_end;
            }
            scrubbed.push_str(&out[cursor..]);
            out = scrubbed;
        }
    }
    out
}

/// Narrow account/billing-blocked wording (wave 88
/// quota-failover; moved to core wave 92 batch A so the
/// classifier, the transport key mark, and the cooldown
/// floor judge one list): the account itself cannot
/// serve — inference blocked, account suspended, credits
/// gone — as opposed to one dead key or a content-filter
/// refusal. The wording actually probed upstream was
/// "Inference is blocked on this account. Please contact
/// support@..." with no machine code: neither "inference
/// blocked" nor "account is blocked" appears in it, so
/// the needles that sentence carries are listed
/// explicitly.
pub const ACCOUNT_BLOCKED_NEEDLES: &[&str] = &[
    "inference_blocked",
    "inference blocked",
    "inference is blocked",
    "blocked on this account",
    "account_blocked",
    "account blocked",
    "account is blocked",
    "account_suspended",
    "account suspended",
    "account is suspended",
    "account_disabled",
    "account disabled",
    "account deactivated",
    "account banned",
    "organization suspended",
    "organisation suspended",
    "workspace suspended",
    "insufficient credits",
    "insufficient credit",
    "credits exhausted",
    "credit exhausted",
    "out of credits",
    "no credits remaining",
    "insufficient balance",
    "balance exhausted",
    "insufficient funds",
    "billing disabled",
    // Wave 105 batch A: the underscore machine-code
    // spellings of the same account verdicts
    // (`insufficient_balance`, `credits_exhausted`
    // stated only as `error.code` matched no needle,
    // where the spaced message spelling cooled the
    // account and skipped siblings).
    "insufficient_credits",
    "insufficient_credit",
    "credits_exhausted",
    "credit_exhausted",
    "insufficient_balance",
    "balance_exhausted",
    "insufficient_funds",
    "account_deactivated",
    "account_banned",
    "organization_suspended",
    "organisation_suspended",
    "workspace_suspended",
    "billing_disabled",
    // Wave 107 batch A: Anthropic's credit-balance
    // refusal and the has-been account forms stated
    // the same account fault with no needle matching.
    "credit balance is too low",
    "credit balance too low",
    "credit_balance_too_low",
    "account has been suspended",
    "account has been disabled",
    "account has been deactivated",
    "account has been banned",
    "account has been blocked",
    "organization has been suspended",
    "organisation has been suspended",
    "organization has been disabled",
    "organisation has been disabled",
    "workspace has been suspended",
    "workspace has been disabled",
    "workspace has been deactivated",
    "project has been suspended",
    "project has been disabled",
    "project has been banned",
    // Wave 108 batch A: the xAI credits/spending-
    // limit account state and OpenRouter's
    // more-credits refusal state the same account
    // fault with no needle matching.
    "used all available credits",
    "monthly spending limit",
    "spending limit reached",
    "reached its spending limit",
    "requires more credits",
    "more credits are required",
    // Wave 111 batch A: hyphenated slug twins of
    // the spaced/underscored codes above.
    "inference-blocked",
    "account-blocked",
    "account-suspended",
    "account-disabled",
    "account-deactivated",
    "account-banned",
    "organization-suspended",
    "organisation-suspended",
    "workspace-suspended",
    "insufficient-credits",
    "insufficient-credit",
    "credits-exhausted",
    "credit-exhausted",
    "insufficient-balance",
    "balance-exhausted",
    "insufficient-funds",
    "billing-disabled",
    "credit-balance-too-low",
    "monthly-spending-limit",
    "spending-limit-reached",
    "requires-more-credits",
    // Wave 112 batch A: dotted slug twins of the
    // spaced/underscored/hyphenated codes above
    // (`account.suspended` stated only as
    // `error.code` matched no needle, where its
    // twins book the account verdict).
    "inference.blocked",
    "account.blocked",
    "account.suspended",
    "account.disabled",
    "account.deactivated",
    "account.banned",
    "organization.suspended",
    "organisation.suspended",
    "workspace.suspended",
    "insufficient.credits",
    "insufficient.credit",
    "credits.exhausted",
    "credit.exhausted",
    "insufficient.balance",
    "balance.exhausted",
    "insufficient.funds",
    "billing.disabled",
    "credit.balance.too.low",
    "monthly.spending.limit",
    "spending.limit.reached",
    "requires.more.credits",
    // Wave 113 batch A: squashed camelCase typed
    // tokens state the same account verdict.
    "inferenceblocked",
    "accountblocked",
    "accountsuspended",
    "accountdisabled",
    "accountdeactivated",
    "accountbanned",
    "organizationsuspended",
    "organisationsuspended",
    "workspacesuspended",
    "insufficientcredits",
    "insufficientcredit",
    "creditsexhausted",
    "creditexhausted",
    "insufficientbalance",
    "balanceexhausted",
    "insufficientfunds",
    "billingdisabled",
    "creditbalancetoolow",
    "monthlyspendinglimit",
    "spendinglimitreached",
    // Wave 114 batch A: the bare organisation/
    // workspace/project/user blocked forms (only
    // the has-been spaced forms and the account
    // forms were needles), a locked/inactive/
    // closed account, depleted credits/balance
    // beside the exhausted forms, and a failed/
    // declined payment beside `payment_required`
    // state the same account verdict.
    "organization disabled",
    "organization_disabled",
    "organization-disabled",
    "organization.disabled",
    "organizationdisabled",
    "organization deactivated",
    "organization_deactivated",
    "organization-deactivated",
    "organization.deactivated",
    "organizationdeactivated",
    "organization banned",
    "organization_banned",
    "organization-banned",
    "organization.banned",
    "organizationbanned",
    "organization blocked",
    "organization_blocked",
    "organization-blocked",
    "organization.blocked",
    "organizationblocked",
    "organisation disabled",
    "organisation_disabled",
    "organisation-disabled",
    "organisation.disabled",
    "organisationdisabled",
    "organisation deactivated",
    "organisation_deactivated",
    "organisation-deactivated",
    "organisation.deactivated",
    "organisationdeactivated",
    "organisation banned",
    "organisation_banned",
    "organisation-banned",
    "organisation.banned",
    "organisationbanned",
    "organisation blocked",
    "organisation_blocked",
    "organisation-blocked",
    "organisation.blocked",
    "organisationblocked",
    "workspace disabled",
    "workspace_disabled",
    "workspace-disabled",
    "workspace.disabled",
    "workspacedisabled",
    "workspace deactivated",
    "workspace_deactivated",
    "workspace-deactivated",
    "workspace.deactivated",
    "workspacedeactivated",
    "workspace banned",
    "workspace_banned",
    "workspace-banned",
    "workspace.banned",
    "workspacebanned",
    "workspace blocked",
    "workspace_blocked",
    "workspace-blocked",
    "workspace.blocked",
    "workspaceblocked",
    "project suspended",
    "project_suspended",
    "project-suspended",
    "project.suspended",
    "projectsuspended",
    "project disabled",
    "project_disabled",
    "project-disabled",
    "project.disabled",
    "projectdisabled",
    "project deactivated",
    "project_deactivated",
    "project-deactivated",
    "project.deactivated",
    "projectdeactivated",
    "project banned",
    "project_banned",
    "project-banned",
    "project.banned",
    "projectbanned",
    "project blocked",
    "project_blocked",
    "project-blocked",
    "project.blocked",
    "projectblocked",
    "user suspended",
    "user_suspended",
    "user-suspended",
    "user.suspended",
    "usersuspended",
    "user disabled",
    "user_disabled",
    "user-disabled",
    "user.disabled",
    "userdisabled",
    "user deactivated",
    "user_deactivated",
    "user-deactivated",
    "user.deactivated",
    "userdeactivated",
    "user banned",
    "user_banned",
    "user-banned",
    "user.banned",
    "userbanned",
    "user blocked",
    "user_blocked",
    "user-blocked",
    "user.blocked",
    "userblocked",
    "account locked",
    "account_locked",
    "account-locked",
    "account.locked",
    "accountlocked",
    "account inactive",
    "account_inactive",
    "account-inactive",
    "account.inactive",
    "accountinactive",
    "account closed",
    "account_closed",
    "account-closed",
    "account.closed",
    "accountclosed",
    "credits depleted",
    "credits_depleted",
    "credits-depleted",
    "credits.depleted",
    "creditsdepleted",
    "credit depleted",
    "credit_depleted",
    "credit-depleted",
    "credit.depleted",
    "creditdepleted",
    "balance depleted",
    "balance_depleted",
    "balance-depleted",
    "balance.depleted",
    "balancedepleted",
    "payment failed",
    "payment_failed",
    "payment-failed",
    "payment.failed",
    "paymentfailed",
    "payment declined",
    "payment_declined",
    "payment-declined",
    "payment.declined",
    "paymentdeclined",
    "requiresmorecredits",
    // Wave 115 batch A: an expired/cancelled
    // subscription, trial, or plan and an exceeded
    // budget/spending/credit limit state the same
    // account verdict as depleted credits; the
    // underscore twins of the spaced credits/
    // spending phrases above were missing, so the
    // typed code alone cooled nothing.
    "subscription expired",
    "subscription_expired",
    "subscription-expired",
    "subscription.expired",
    "subscriptionexpired",
    "trial expired",
    "trial_expired",
    "trial-expired",
    "trial.expired",
    "trialexpired",
    "plan expired",
    "plan_expired",
    "plan-expired",
    "plan.expired",
    "planexpired",
    "subscription cancelled",
    "subscription_cancelled",
    "subscription-cancelled",
    "subscription.cancelled",
    "subscriptioncancelled",
    "subscription canceled",
    "subscription_canceled",
    "subscription-canceled",
    "subscription.canceled",
    "subscriptioncanceled",
    "subscription inactive",
    "subscription_inactive",
    "subscription-inactive",
    "subscription.inactive",
    "subscriptioninactive",
    "plan inactive",
    "plan_inactive",
    "plan-inactive",
    "plan.inactive",
    "planinactive",
    "trial ended",
    "trial_ended",
    "trial-ended",
    "trial.ended",
    "trialended",
    "budget exceeded",
    "budget_exceeded",
    "budget-exceeded",
    "budget.exceeded",
    "budgetexceeded",
    "max budget exceeded",
    "max_budget_exceeded",
    "max-budget-exceeded",
    "max.budget.exceeded",
    "maxbudgetexceeded",
    "spending limit exceeded",
    "spending_limit_exceeded",
    "spending-limit-exceeded",
    "spending.limit.exceeded",
    "spendinglimitexceeded",
    "credit limit exceeded",
    "credit_limit_exceeded",
    "credit-limit-exceeded",
    "credit.limit.exceeded",
    "creditlimitexceeded",
    "out_of_credits",
    "out-of-credits",
    "out.of.credits",
    "outofcredits",
    "no_credits_remaining",
    "no-credits-remaining",
    "no.credits.remaining",
    "nocreditsremaining",
    "used_all_available_credits",
    "used-all-available-credits",
    "used.all.available.credits",
    "usedallavailablecredits",
    "monthly_spending_limit",
    "spending_limit_reached",
    "requires_more_credits",
    "billing suspended",
    "billing_suspended",
    "billing-suspended",
    "billing.suspended",
    "billingsuspended",
    "billing blocked",
    "billing_blocked",
    "billing-blocked",
    "billing.blocked",
    "billingblocked",
    "negative balance",
    "negative_balance",
    "negative-balance",
    "negative.balance",
    "negativebalance",
    "balance insufficient",
    "balance_insufficient",
    "balance-insufficient",
    "balance.insufficient",
    "balanceinsufficient",
    "insufficient prepaid balance",
    "insufficient_prepaid_balance",
    "insufficient-prepaid-balance",
    "insufficient.prepaid.balance",
    "insufficientprepaidbalance",
    "subscription has expired",
    "trial has expired",
    "plan has expired",
    "free trial has expired",
    // Wave 116 batch A: standard typed codes
    // whose spaced twins already booked this
    // verdict read as a generic fault.
    "account expired",
    "account_expired",
    "account-expired",
    "account.expired",
    "accountexpired",
    "account not active",
    "account_not_active",
    "account-not-active",
    "account.not.active",
    "accountnotactive",
    "org suspended",
    "org_suspended",
    "org-suspended",
    "org.suspended",
    "orgsuspended",
    "org disabled",
    "org_disabled",
    "org-disabled",
    "org.disabled",
    "orgdisabled",
    "org blocked",
    "org_blocked",
    "org-blocked",
    "org.blocked",
    "orgblocked",
    "org banned",
    "org_banned",
    "org-banned",
    "org.banned",
    "orgbanned",
    "org deactivated",
    "org_deactivated",
    "org-deactivated",
    "org.deactivated",
    "orgdeactivated",
    "org inactive",
    "org_inactive",
    "org-inactive",
    "org.inactive",
    "orginactive",
    "organization inactive",
    "organization_inactive",
    "organization-inactive",
    "organization.inactive",
    "organizationinactive",
    "organisation inactive",
    "organisation_inactive",
    "organisation-inactive",
    "organisation.inactive",
    "organisationinactive",
    "workspace inactive",
    "workspace_inactive",
    "workspace-inactive",
    "workspace.inactive",
    "workspaceinactive",
    "project inactive",
    "project_inactive",
    "project-inactive",
    "project.inactive",
    "projectinactive",
    "user inactive",
    "user_inactive",
    "user-inactive",
    "user.inactive",
    "userinactive",
    "trial exhausted",
    "trial_exhausted",
    "trial-exhausted",
    "trial.exhausted",
    "trialexhausted",
    "free trial exhausted",
    "free_trial_exhausted",
    "free-trial-exhausted",
    "free.trial.exhausted",
    "freetrialexhausted",
    "credits ran out",
    "credits_ran_out",
    "credits-ran-out",
    "credits.ran.out",
    "creditsranout",
    "ran out of credits",
    "ran_out_of_credits",
    "ran-out-of-credits",
    "ran.out.of.credits",
    "ranoutofcredits",
    "payment method required",
    "payment_method_required",
    "payment-method-required",
    "payment.method.required",
    "paymentmethodrequired",
    "payment method missing",
    "payment_method_missing",
    "payment-method-missing",
    "payment.method.missing",
    "paymentmethodmissing",
    "no payment method",
    "no_payment_method",
    "no-payment-method",
    "no.payment.method",
    "nopaymentmethod",
    "billing not enabled",
    "billing_not_enabled",
    "billing-not-enabled",
    "billing.not.enabled",
    "billingnotenabled",
    "billing not setup",
    "billing_not_setup",
    "billing-not-setup",
    "billing.not.setup",
    "billingnotsetup",
    // Wave 117 batch A: the OpenAI billing hard
    // limit, a missing/inactive subscription or
    // billing state, and the Azure temporarily-
    // blocked resource state the same account
    // verdict; stated only as the typed code they
    // cooled nothing and siblings re-burned it.
    "billing hard limit",
    "billing_hard_limit",
    "billing-hard-limit",
    "billing.hard.limit",
    "billinghardlimit",
    "hard limit reached",
    "hard_limit_reached",
    "hard-limit-reached",
    "hard.limit.reached",
    "hardlimitreached",
    "no active subscription",
    "no_active_subscription",
    "no-active-subscription",
    "no.active.subscription",
    "noactivesubscription",
    "subscription not active",
    "subscription_not_active",
    "subscription-not-active",
    "subscription.not.active",
    "subscriptionnotactive",
    "billing not active",
    "billing_not_active",
    "billing-not-active",
    "billing.not.active",
    "billingnotactive",
    "temporarily blocked",
    "temporarily_blocked",
    "temporarily-blocked",
    "temporarily.blocked",
    "temporarilyblocked",
    "hard limit has been reached",
    "subscription is not active",
    // Wave 118 batch A: a restricted/terminated
    // account, a declined/expired payment method, a
    // missing/required subscription or billing state,
    // expired credits/balance, and an exceeded cost/
    // usage/spend/budget cap state the same account
    // verdict; stated only as the typed code they
    // cooled nothing and siblings re-burned it.
    "account restricted",
    "account_restricted",
    "account-restricted",
    "account.restricted",
    "accountrestricted",
    "organization restricted",
    "organization_restricted",
    "organization-restricted",
    "organization.restricted",
    "organizationrestricted",
    "organisation restricted",
    "organisation_restricted",
    "organisation-restricted",
    "organisation.restricted",
    "organisationrestricted",
    "org restricted",
    "org_restricted",
    "org-restricted",
    "org.restricted",
    "orgrestricted",
    "account terminated",
    "account_terminated",
    "account-terminated",
    "account.terminated",
    "accountterminated",
    "access terminated",
    "access_terminated",
    "access-terminated",
    "access.terminated",
    "accessterminated",
    "card declined",
    "card_declined",
    "card-declined",
    "card.declined",
    "carddeclined",
    "card expired",
    "card_expired",
    "card-expired",
    "card.expired",
    "cardexpired",
    "payment method declined",
    "payment_method_declined",
    "payment-method-declined",
    "payment.method.declined",
    "paymentmethoddeclined",
    "payment method expired",
    "payment_method_expired",
    "payment-method-expired",
    "payment.method.expired",
    "paymentmethodexpired",
    "invalid payment method",
    "invalid_payment_method",
    "invalid-payment-method",
    "invalid.payment.method",
    "invalidpaymentmethod",
    "subscription not found",
    "subscription_not_found",
    "subscription-not-found",
    "subscription.not.found",
    "subscriptionnotfound",
    "no subscription",
    "no_subscription",
    "no-subscription",
    "no.subscription",
    "nosubscription",
    "subscription missing",
    "subscription_missing",
    "subscription-missing",
    "subscription.missing",
    "subscriptionmissing",
    "subscription required",
    "subscription_required",
    "subscription-required",
    "subscription.required",
    "subscriptionrequired",
    "billing required",
    "billing_required",
    "billing-required",
    "billing.required",
    "billingrequired",
    "credits expired",
    "credits_expired",
    "credits-expired",
    "credits.expired",
    "creditsexpired",
    "credit expired",
    "credit_expired",
    "credit-expired",
    "credit.expired",
    "creditexpired",
    "balance expired",
    "balance_expired",
    "balance-expired",
    "balance.expired",
    "balanceexpired",
    "prepaid balance exhausted",
    "prepaid_balance_exhausted",
    "prepaid-balance-exhausted",
    "prepaid.balance.exhausted",
    "prepaidbalanceexhausted",
    "cost limit exceeded",
    "cost_limit_exceeded",
    "cost-limit-exceeded",
    "cost.limit.exceeded",
    "costlimitexceeded",
    "cost limit reached",
    "cost_limit_reached",
    "cost-limit-reached",
    "cost.limit.reached",
    "costlimitreached",
    "usage cap exceeded",
    "usage_cap_exceeded",
    "usage-cap-exceeded",
    "usage.cap.exceeded",
    "usagecapexceeded",
    "spend cap exceeded",
    "spend_cap_exceeded",
    "spend-cap-exceeded",
    "spend.cap.exceeded",
    "spendcapexceeded",
    "spending cap exceeded",
    "spending_cap_exceeded",
    "spending-cap-exceeded",
    "spending.cap.exceeded",
    "spendingcapexceeded",
    "spending cap reached",
    "spending_cap_reached",
    "spending-cap-reached",
    "spending.cap.reached",
    "spendingcapreached",
    "budget limit exceeded",
    "budget_limit_exceeded",
    "budget-limit-exceeded",
    "budget.limit.exceeded",
    "budgetlimitexceeded",
    "budget limit reached",
    "budget_limit_reached",
    "budget-limit-reached",
    "budget.limit.reached",
    "budgetlimitreached",
    // Wave 119 batch A: DashScope's arrearage
    // billing state and OpenAI's archived project
    // state the same account fault as the
    // suspended/deactivated forms above.
    "arrearage",
    "in arrears",
    "account arrears",
    "account_arrears",
    "account-arrears",
    "account.arrears",
    "accountarrears",
    "project archived",
    "project_archived",
    "project-archived",
    "project.archived",
    "projectarchived",
    // Wave 120 batch A: the plan-required account
    // state beside `subscription_required` (bare
    // `upgrade_required` stays deferred: the 426
    // protocol verdict states it too).
    "plan required",
    "plan_required",
    "plan-required",
    "plan.required",
    "planrequired",
    "paid plan required",
    "paid_plan_required",
    "paid-plan-required",
    "paid.plan.required",
    "paidplanrequired",
    "plan upgrade required",
    "plan_upgrade_required",
    "plan-upgrade-required",
    "plan.upgrade.required",
    "planupgraderequired",
    "upgrade plan required",
    "upgrade_plan_required",
    "upgrade-plan-required",
    "upgrade.plan.required",
    "upgradeplanrequired",
    "premium plan required",
    "premium_plan_required",
    "premium-plan-required",
    "premium.plan.required",
    "premiumplanrequired",
    "upgrade your plan",
    "upgrade_your_plan",
    "upgrade-your-plan",
    "upgrade.your.plan",
    "upgradeyourplan",
    "requires a paid plan",
    "requires_a_paid_plan",
    "requires-a-paid-plan",
    "requires.a.paid.plan",
    "requiresapaidplan",
    "requires an upgraded plan",
    "requires_an_upgraded_plan",
    "requires-an-upgraded-plan",
    "requires.an.upgraded.plan",
    "requiresanupgradedplan",
    // Wave 121 batch A: the Google consumer
    // suspended/blocked account state (bare
    // `consumer_invalid` stays deferred), the
    // token-balance / out-of-balance forms beside
    // `insufficient_balance` / `out_of_credits`,
    // and Stripe's expired-card decline beside
    // `card_declined`.
    "consumer suspended",
    "consumer_suspended",
    "consumer-suspended",
    "consumer.suspended",
    "consumersuspended",
    "consumer blocked",
    "consumer_blocked",
    "consumer-blocked",
    "consumer.blocked",
    "consumerblocked",
    "insufficient token balance",
    "insufficient_token_balance",
    "insufficient-token-balance",
    "insufficient.token.balance",
    "insufficienttokenbalance",
    "out of balance",
    "out_of_balance",
    "out-of-balance",
    "out.of.balance",
    "outofbalance",
    "expired card",
    "expired_card",
    "expired-card",
    "expired.card",
    "expiredcard",
    // Wave 122 batch A: funds/credits/balance/budget/spend-limit account codes beside insufficient_funds.
    "funds exhausted",
    "funds_exhausted",
    "funds-exhausted",
    "funds.exhausted",
    "fundsexhausted",
    "no credits",
    "no_credits",
    "no-credits",
    "no.credits",
    "nocredits",
    "no balance",
    "no_balance",
    "no-balance",
    "no.balance",
    "nobalance",
    "zero balance",
    "zero_balance",
    "zero-balance",
    "zero.balance",
    "zerobalance",
    "out of funds",
    "out_of_funds",
    "out-of-funds",
    "out.of.funds",
    "outoffunds",
    "budget exhausted",
    "budget_exhausted",
    "budget-exhausted",
    "budget.exhausted",
    "budgetexhausted",
    "spend limit exceeded",
    "spend_limit_exceeded",
    "spend-limit-exceeded",
    "spend.limit.exceeded",
    "spendlimitexceeded",
    // Wave 123 batch A: spend/balance/wallet, top-up, subscription/plan, tenant/customer/user account codes beside consumer_suspended.
    "spend limit reached",
    "spend_limit_reached",
    "spend-limit-reached",
    "spend.limit.reached",
    "spendlimitreached",
    "funds depleted",
    "funds_depleted",
    "funds-depleted",
    "funds.depleted",
    "fundsdepleted",
    "wallet empty",
    "wallet_empty",
    "wallet-empty",
    "wallet.empty",
    "walletempty",
    "wallet depleted",
    "wallet_depleted",
    "wallet-depleted",
    "wallet.depleted",
    "walletdepleted",
    "balance empty",
    "balance_empty",
    "balance-empty",
    "balance.empty",
    "balanceempty",
    "credits empty",
    "credits_empty",
    "credits-empty",
    "credits.empty",
    "creditsempty",
    "credit empty",
    "credit_empty",
    "credit-empty",
    "credit.empty",
    "creditempty",
    "money exhausted",
    "money_exhausted",
    "money-exhausted",
    "money.exhausted",
    "moneyexhausted",
    "prepaid exhausted",
    "prepaid_exhausted",
    "prepaid-exhausted",
    "prepaid.exhausted",
    "prepaidexhausted",
    "topup required",
    "topup_required",
    "topup-required",
    "topup.required",
    "topuprequired",
    "top up required",
    "top_up_required",
    "top-up-required",
    "top.up.required",
    "recharge required",
    "recharge_required",
    "recharge-required",
    "recharge.required",
    "rechargerequired",
    "refill required",
    "refill_required",
    "refill-required",
    "refill.required",
    "refillrequired",
    "renew subscription",
    "renew_subscription",
    "renew-subscription",
    "renew.subscription",
    "renewsubscription",
    "subscription suspended",
    "subscription_suspended",
    "subscription-suspended",
    "subscription.suspended",
    "subscriptionsuspended",
    "subscription blocked",
    "subscription_blocked",
    "subscription-blocked",
    "subscription.blocked",
    "subscriptionblocked",
    "plan cancelled",
    "plan_cancelled",
    "plan-cancelled",
    "plan.cancelled",
    "plancancelled",
    "plan suspended",
    "plan_suspended",
    "plan-suspended",
    "plan.suspended",
    "plansuspended",
    "plan blocked",
    "plan_blocked",
    "plan-blocked",
    "plan.blocked",
    "planblocked",
    "account deleted",
    "account_deleted",
    "account-deleted",
    "account.deleted",
    "accountdeleted",
    "account limited",
    "account_limited",
    "account-limited",
    "account.limited",
    "accountlimited",
    "account on hold",
    "account_on_hold",
    "account-on-hold",
    "account.on.hold",
    "accountonhold",
    "account under review",
    "account_under_review",
    "account-under-review",
    "account.under.review",
    "accountunderreview",
    "account frozen",
    "account_frozen",
    "account-frozen",
    "account.frozen",
    "accountfrozen",
    "tenant suspended",
    "tenant_suspended",
    "tenant-suspended",
    "tenant.suspended",
    "tenantsuspended",
    "tenant blocked",
    "tenant_blocked",
    "tenant-blocked",
    "tenant.blocked",
    "tenantblocked",
    "tenant disabled",
    "tenant_disabled",
    "tenant-disabled",
    "tenant.disabled",
    "tenantdisabled",
    "tenant inactive",
    "tenant_inactive",
    "tenant-inactive",
    "tenant.inactive",
    "tenantinactive",
    "customer blocked",
    "customer_blocked",
    "customer-blocked",
    "customer.blocked",
    "customerblocked",
    "customer suspended",
    "customer_suspended",
    "customer-suspended",
    "customer.suspended",
    "customersuspended",
    "customer disabled",
    "customer_disabled",
    "customer-disabled",
    "customer.disabled",
    "customerdisabled",
    "user restricted",
    "user_restricted",
    "user-restricted",
    "user.restricted",
    "userrestricted",
    "user locked",
    "user_locked",
    "user-locked",
    "user.locked",
    "userlocked",
    "user frozen",
    "user_frozen",
    "user-frozen",
    "user.frozen",
    "userfrozen",
    "user terminated",
    "user_terminated",
    "user-terminated",
    "user.terminated",
    "userterminated",
    "user deleted",
    "user_deleted",
    "user-deleted",
    "user.deleted",
    "userdeleted",
    "user closed",
    "user_closed",
    "user-closed",
    "user.closed",
    "userclosed",
    "billing limit exceeded",
    "billing_limit_exceeded",
    "billing-limit-exceeded",
    "billing.limit.exceeded",
    "billinglimitexceeded",
    "billing limit reached",
    "billing_limit_reached",
    "billing-limit-reached",
    "billing.limit.reached",
    "billinglimitreached",
    "payment limit exceeded",
    "payment_limit_exceeded",
    "payment-limit-exceeded",
    "payment.limit.exceeded",
    "paymentlimitexceeded",
    "spending exceeded",
    "spending_exceeded",
    "spending-exceeded",
    "spending.exceeded",
    "spendingexceeded",
    "spend exceeded",
    "spend_exceeded",
    "spend-exceeded",
    "spend.exceeded",
    "spendexceeded",
    "cost exceeded",
    "cost_exceeded",
    "cost-exceeded",
    "cost.exceeded",
    "costexceeded",
    "charges exceeded",
    "charges_exceeded",
    "charges-exceeded",
    "charges.exceeded",
    "chargesexceeded",
    // Wave 124 batch A: the message spellings of the
    // billing-not-active / restricted / card-declined /
    // trial-ended account states (an intervening
    // is/has-been/was/period defeated the typed-code
    // needles), stated only as the message they stopped
    // terminal and siblings re-burned the account.
    "billing is not active",
    "organization has been restricted",
    "organisation has been restricted",
    "account has been restricted",
    "card was declined",
    "trial period has ended",
    "trial has ended",
    // Wave 126 batch A: the bare typed billing /
    // payment / payment_error / spending_limit
    // codes (in-stream books the first three 402 by
    // vocabulary substring; the detail twin stopped
    // terminal), and the is-form balance /
    // suspended sentences of the insufficient
    // balance / organization suspended verdicts
    // above. Bounded by the detail format's
    // closing paren: bare `billing` / `payment`
    // stay prose in a message.
    "code: billing)",
    "code: payment)",
    "code: payment_error)",
    "code: spending_limit)",
    "balance is insufficient",
    "balance too low",
    "balance is too low",
    "balance is zero",
    "organization is suspended",
    "organisation is suspended",
    "org is suspended",
    "workspace is suspended",
    // Wave 127 batch A: used-up / not-enough /
    // low-balance / is-banned sentences and the
    // spend/credit-limit and low-balance typed
    // codes beside their exhausted/insufficient
    // twins (spending_limit booked 402, its
    // spend_limit twin stopped terminal).
    "credits used up",
    "credit used up",
    "used up your credits",
    "used up the credits",
    "credits have expired",
    "credit has expired",
    "not enough credits",
    "not enough balance",
    "low balance",
    "balance low",
    "account is banned",
    "organisation is banned",
    "organization is banned",
    "code: spend_limit)",
    "code: credit_limit)",
    "code: low_balance)",
    // Wave 128 batch A: the overdue/unpaid/
    // outstanding payment sentences and codes, the
    // spend/budget-cap forms beside spending cap
    // reached, the are/is-expired credit sentences
    // beside credits have expired, the billing/
    // payment-issue forms (in-stream books the
    // typed codes 402 by vocabulary substring; the
    // detail twin stopped terminal), and the
    // wallet/top-up account states beside wallet
    // depleted / top up required. Underscore forms
    // book the typed code in-stream and in the
    // detail alike.
    "payment overdue",
    "payment_overdue",
    "payment is overdue",
    "overdue payment",
    "overdue_payment",
    "invoice overdue",
    "invoice_overdue",
    "invoice is overdue",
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
    "credits are expired",
    "credit is expired",
    "balance has expired",
    "billing issue",
    "code: billing_issue)",
    "payment issue",
    "code: payment_issue)",
    "code: promo_expired)",
    "promo expired",
    "wallet exhausted",
    "insufficient wallet balance",
    "insufficient_wallet_balance",
    "insufficient account balance",
    "top up your account",
    "please top up",
    "recharge your account",
    "add funds",
    // Wave 129 batch A: the credit-limit-reached
    // sentence and typed code (in-stream books
    // 402 by the credit_limit vocabulary; the
    // detail twin stopped terminal beside
    // credit limit exceeded), the empty-balance,
    // trial-period-expired, credits-run-out,
    // invoice-is-unpaid, and past-due account
    // states beside unpaid invoice / overdue
    // code beside upgrade your plan. Codes
    // bounded by the detail paren.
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
    // Wave 130 batch A: the reversed overdue/
    // unpaid/past-due invoice and bill forms
    // beside invoice overdue / unpaid invoice /
    // account past due, the no-funds and
    // reversed insufficient-funds/credits forms
    // beside insufficient funds, the empty-
    // wallet form beside wallet empty / empty
    // balance, the subscription-ended and
    // membership-expired forms beside trial
    // ended / subscription expired, and the
    // is-depleted / is-inactive / is-locked /
    // is-closed account states beside their
    // bare twins stated no verdict, so a 400
    // envelope stopped terminal, no key cooled,
    // and siblings re-burned the account.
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
    "balance past due",
    // Wave 131 batch A: the balance/amount-due,
    // subscription/plan/membership/trial
    // is-inactive/is-expired, balance/credits/
    // funds low and running-low, credits-left/
    // remaining-credits zero, payment-is-
    // required, wallet-depleted, and balance-
    // has-been-depleted account states beside
    // outstanding balance / subscription
    // cancelled / plan expired / balance too
    // low / credits remaining is zero /
    // payment required stated no verdict, so a
    // 400 envelope stopped terminal, no key
    // rotated or cooled, and siblings
    // re-burned the account.
    "balance due",
    "balance_due",
    "amount due",
    "amount_due",
    "balance is due",
    "amount is due",
    "subscription is inactive",
    "plan is expired",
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
    // Wave 132 batch A: the charge-failed/
    // declined, payment-was/has-failed/
    // declined, card-has-been-declined, and
    // billing-failed states beside payment
    // failed / card declined, the account-
    // has-been-closed/terminated/locked,
    // account-is-terminated, organization/
    // workspace-closed/terminated,
    // subscription/plan/membership/trial-
    // has-been-cancelled, plan-has-ended,
    // subscription/plan-is-cancelled/ended,
    // and plan/membership/trial-is-inactive
    // states beside account closed /
    // subscription cancelled / plan inactive
    // stated no verdict, so a 400 envelope
    // stopped terminal, no key rotated or
    // cooled, and siblings re-burned the
    // account.
    "charge failed",
    "charge_failed",
    "charge declined",
    "charge was declined",
    "payment was declined",
    "payment has been declined",
    "payment was failed",
    "payment has failed",
    "card has been declined",
    "billing failed",
    "billing_failed",
    "billing has failed",
    "account has been closed",
    "account has been terminated",
    "account has been locked",
    "account_has_been_suspended",
    "account is terminated",
    "organization closed",
    "organization terminated",
    "workspace closed",
    "workspace terminated",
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
    // Wave 133 batch A: the low-account-
    // balance / credits-low, credits/funds/
    // balance-have-been-depleted/exhausted,
    // payment-method/charge-has-been-
    // declined, invoice-has-not-been-paid,
    // balance-outstanding, credit-
    // insufficient, budget-has-been/is/was-
    // exceeded, suspended-due-to-non-
    // payment, account/organization/
    // workspace/user/project/billing-is-
    // suspended/disabled/deactivated/
    // banned/blocked/closed/locked,
    // user-has-been-suspended/disabled/
    // deactivated/banned/blocked/locked,
    // plan/subscription/membership/trial/
    // account-is-not-active, membership/
    // trial-not-active, user-is-inactive,
    // and subscription/trial/plan-has-
    // been-expired account states beside
    // low balance / credits depleted /
    // payment declined / unpaid invoice /
    // outstanding balance / insufficient
    // credit / budget exceeded / account
    // suspended / user suspended /
    // subscription not active / trial
    // expired stated no verdict, so a 400
    // envelope stopped terminal, no key
    // rotated or cooled, and siblings
    // re-burned the account (the
    // billing_is_suspended code booked 402
    // in-stream, terminal pre-stream).
    "low account balance",
    "low_account_balance",
    "credits low",
    "credits have been depleted",
    "credits_have_been_depleted",
    "credits have been exhausted",
    "funds have been depleted",
    "funds have been exhausted",
    "balance has been exhausted",
    "payment method has been declined",
    "charge has been declined",
    "invoice has not been paid",
    "balance outstanding",
    "credit insufficient",
    "credit is insufficient",
    "credits are insufficient",
    "no credit remaining",
    "budget has been exceeded",
    "budget is exceeded",
    "budget was exceeded",
    "suspended due to non-payment",
    "suspended due to nonpayment",
    "account is deactivated",
    "account is disabled",
    "organization is disabled",
    "organization is deactivated",
    "organization is blocked",
    "workspace is disabled",
    "workspace is deactivated",
    "workspace is banned",
    "workspace is blocked",
    "workspace is closed",
    "user is deactivated",
    "user is suspended",
    "user_is_suspended",
    "user is disabled",
    "user is blocked",
    "user is locked",
    "user has been deactivated",
    "user has been banned",
    "user has been disabled",
    "user has been blocked",
    "user has been locked",
    "user has been suspended",
    "project is suspended",
    "project is deactivated",
    "billing is suspended",
    "billing_is_suspended",
    "billing is disabled",
    "account is not active",
    "plan is not active",
    "membership is not active",
    "trial is not active",
    "membership not active",
    "trial not active",
    "user is inactive",
    "subscription has been expired",
    "trial has been expired",
    "plan has been expired",
    // Wave 134 batch A: the account-has-
    // expired, organization/workspace/user/
    // project-has-been-terminated, billing-
    // has-been-suspended/disabled, account-
    // was-suspended/disabled/banned/blocked/
    // closed/locked/deactivated/terminated,
    // organization/workspace/user-was-
    // suspended, user-was-banned,
    // subscription/plan/trial/membership-
    // was-cancelled/canceled, payment-
    // method-is/was-declined, card-is-
    // declined, invoice-is-past-due, bill-
    // is-overdue/unpaid, balance-is-running-
    // low, funds-running-low, credits-are-
    // zero, wallet-has-been-depleted,
    // balance-is-negative, amount-is-
    // overdue, subscription/account-is-past-
    // due, trial-is-over, and trial/
    // subscription-period-ended account
    // states beside subscription has
    // expired / account has been terminated
    // / billing is suspended / account
    // suspended / subscription cancelled /
    // payment method declined / card
    // declined / invoice overdue / balance
    // running low / credits zero / wallet
    // depleted / negative balance / amount
    // due / account past due / trial ended
    // stated no verdict, so a 400 envelope
    // stopped terminal, no key rotated or
    // cooled, and siblings re-burned the
    // account.
    "account has expired",
    "account_has_expired",
    "organization has been terminated",
    "organization_has_been_terminated",
    "workspace has been terminated",
    "user has been terminated",
    "project has been terminated",
    "billing has been suspended",
    "billing_has_been_suspended",
    "billing has been disabled",
    "account was suspended",
    "account_was_suspended",
    "account was disabled",
    "account was banned",
    "account was blocked",
    "account was closed",
    "account was locked",
    "account was deactivated",
    "account was terminated",
    "organization was suspended",
    "workspace was suspended",
    "user was suspended",
    "user was banned",
    "subscription was cancelled",
    "subscription_was_cancelled",
    "subscription was canceled",
    "plan was cancelled",
    "trial was cancelled",
    "membership was cancelled",
    "payment method is declined",
    "payment_method_is_declined",
    "payment method was declined",
    "card is declined",
    "card_is_declined",
    "invoice is past due",
    "invoice_is_past_due",
    "bill is overdue",
    "bill is unpaid",
    "balance is running low",
    "balance_is_running_low",
    "funds running low",
    "credits are zero",
    "credits_are_zero",
    "wallet has been depleted",
    "wallet_has_been_depleted",
    "balance is negative",
    "balance_is_negative",
    "amount is overdue",
    "subscription is past due",
    "account is past due",
    "trial is over",
    "trial period ended",
    "subscription period ended",
    "account_is_suspended",
];

/// Cooldown for an account-blocked candidate / key: long
/// (the auth-cooldown scale), capped at the operator
/// cooldown ceiling wherever it is applied.
pub const ACCOUNT_BLOCKED_COOLDOWN_MS: u64 = 30 * 60_000;

/// Narrow quota/free-allowance wording beyond the
/// original "quota exceeded" (wave 88 quota-failover;
/// moved to core wave 92 batch A): the machine code
/// `quota_exceeded` never matched the spaced needle, and
/// `insufficient_quota` / free-allowance exhaustion fell
/// to the bare status rule. The reached/token variants
/// cover "Your free token allowance has been reached.
/// Please retry in 32768 seconds." — only the
/// unsubsumed needles are listed.
pub const QUOTA_NEEDLES: &[&str] = &[
    "quota_exceeded",
    "quota exhausted",
    "insufficient_quota",
    "insufficient quota",
    "resource_exhausted",
    "resource exhausted",
    "free allowance",
    "free token allowance",
    "allowance exhausted",
    "allowance has been reached",
    "allowance reached",
    "daily limit reached",
    "daily quota",
    "usage limit reached",
    // Wave 106 batch A: the Google `QuotaFailure`
    // detail type (and its spaced/underscored twins)
    // states the same quota verdict.
    "quotafailure",
    "quota_failure",
    "quota failure",
    // Wave 107 batch A: OpenAI's current-quota
    // message stated without its typed
    // `insufficient_quota` code.
    "exceeded your current quota",
    "exceeded the current quota",
    // Wave 108 batch A: squashed camelCase typed
    // tokens (`ResourceExhausted`, `InsufficientQuota`).
    "resourceexhausted",
    "insufficientquota",
    "quotaexceeded",
    // Wave 109 batch A: machine-code underscore
    // twins of the spaced phrases above (the
    // `quota_exhausted` code took the short pacing mark where
    // "quota exhausted" floors at the quota scale).
    "quota_exhausted",
    "free_allowance",
    "free_token_allowance",
    "allowance_exhausted",
    "allowance_reached",
    "daily_limit_reached",
    "daily_quota",
    "usage_limit_reached",
    // Wave 110 batch A: the reached-your / exceeded
    // spellings of the usage/daily/monthly allowance
    // window state the same quota verdict as
    // `usage limit reached` (a 429 "reached your usage
    // limit" took the short pacing mark and siblings
    // re-burned the exhausted allowance).
    "reached your usage limit",
    "reached the usage limit",
    "usage limit exceeded",
    "usage_limit_exceeded",
    "daily limit exceeded",
    "daily_limit_exceeded",
    "monthly limit reached",
    "monthly limit exceeded",
    "monthly usage limit",
    "monthly_limit_reached",
    "monthly_limit_exceeded",
    // Wave 111 batch A: hyphenated slug twins.
    "quota-exceeded",
    "quota-exhausted",
    "insufficient-quota",
    "resource-exhausted",
    "free-allowance",
    "free-token-allowance",
    "allowance-exhausted",
    "allowance-reached",
    "daily-limit-reached",
    "daily-quota",
    "usage-limit-reached",
    "quota-failure",
    "usage-limit-exceeded",
    "daily-limit-exceeded",
    "monthly-limit-reached",
    "monthly-limit-exceeded",
    "monthly-usage-limit",
    // Wave 112 batch A: dotted slug twins.
    "quota.exceeded",
    "quota.exhausted",
    "insufficient.quota",
    "resource.exhausted",
    "free.allowance",
    "free.token.allowance",
    "allowance.exhausted",
    "allowance.reached",
    "daily.limit.reached",
    "daily.quota",
    "usage.limit.reached",
    "quota.failure",
    "usage.limit.exceeded",
    "daily.limit.exceeded",
    "monthly.limit.reached",
    "monthly.limit.exceeded",
    "monthly.usage.limit",
    // Wave 113 batch A: squashed camelCase typed
    // tokens state the same quota verdict.
    "quotaexhausted",
    "freeallowance",
    "freetokenallowance",
    "allowanceexhausted",
    "allowancereached",
    "dailylimitreached",
    "dailyquota",
    "usagelimitreached",
    "usagelimitexceeded",
    "dailylimitexceeded",
    "monthlylimitreached",
    "monthlylimitexceeded",
    // Wave 114 batch A: the depleted spelling of
    // the exhausted quota/allowance verdict.
    "quota depleted",
    "quota_depleted",
    "quota-depleted",
    "quota.depleted",
    "quotadepleted",
    "allowance depleted",
    "allowance_depleted",
    "allowance-depleted",
    "allowance.depleted",
    "allowancedepleted",
    "monthlyusagelimit",
    // Wave 115 batch A: the exceeded usage/quota-
    // limit/allowance forms beside the exhausted/
    // reached/depleted verdicts (bare
    // `limit_exceeded` stays deferred: context and
    // parameter limits state it too).
    "usage exceeded",
    "usage_exceeded",
    "usage-exceeded",
    "usage.exceeded",
    "usageexceeded",
    "quota limit exceeded",
    "quota_limit_exceeded",
    "quota-limit-exceeded",
    "quota.limit.exceeded",
    "quotalimitexceeded",
    "allowance exceeded",
    "allowance_exceeded",
    "allowance-exceeded",
    "allowance.exceeded",
    "allowanceexceeded",
    "monthly_usage_limit",
    // Wave 116 batch A: the exhausted free tier
    // is the free-allowance verdict.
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
    // Wave 117 batch A: the OpenRouter per-key
    // limit is the tried key quota window; it
    // stated no quota needle, so the key took the
    // short pacing mark and reopened inside the
    // daily window.
    "key limit exceeded",
    "key_limit_exceeded",
    "key-limit-exceeded",
    "key.limit.exceeded",
    "keylimitexceeded",
    "key limit reached",
    "key_limit_reached",
    "key-limit-reached",
    "key.limit.reached",
    "keylimitreached",
    // Wave 118 batch A: the hourly/weekly allowance
    // windows and the reached quota-limit form state
    // the same quota verdict as the daily/monthly
    // windows above.
    "hourly limit exceeded",
    "hourly_limit_exceeded",
    "hourly-limit-exceeded",
    "hourly.limit.exceeded",
    "hourlylimitexceeded",
    "hourly limit reached",
    "hourly_limit_reached",
    "hourly-limit-reached",
    "hourly.limit.reached",
    "hourlylimitreached",
    "weekly limit exceeded",
    "weekly_limit_exceeded",
    "weekly-limit-exceeded",
    "weekly.limit.exceeded",
    "weeklylimitexceeded",
    "weekly limit reached",
    "weekly_limit_reached",
    "weekly-limit-reached",
    "weekly.limit.reached",
    "weeklylimitreached",
    "hourly quota",
    "hourly_quota",
    "hourly-quota",
    "hourly.quota",
    "hourlyquota",
    "weekly quota",
    "weekly_quota",
    "weekly-quota",
    "weekly.quota",
    "weeklyquota",
    "quota limit reached",
    "quota_limit_reached",
    "quota-limit-reached",
    "quota.limit.reached",
    "quotalimitreached",
    // Wave 119 batch A: Moonshot's exceeded-
    // current-quota code and DashScope's
    // allocation quota state the same quota
    // verdict as `insufficient_quota`.
    "exceeded current quota",
    "exceeded_current_quota",
    "exceeded-current-quota",
    "exceeded.current.quota",
    "exceededcurrentquota",
    "allocation quota",
    "allocation_quota",
    "allocation-quota",
    "allocation.quota",
    "allocationquota",
    // Wave 120 batch A: AWS's service-quota verdict
    // and the exhausted free quota state the same
    // quota verdict as `insufficient_quota`.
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
    // Wave 122 batch A: out-of-quota and free/trial limit allowance codes.
    "out of quota",
    "out_of_quota",
    "out-of-quota",
    "out.of.quota",
    "outofquota",
    "free limit reached",
    "free_limit_reached",
    "free-limit-reached",
    "free.limit.reached",
    "freelimitreached",
    "trial limit reached",
    "trial_limit_reached",
    "trial-limit-reached",
    "trial.limit.reached",
    "triallimitreached",
    // Wave 123 batch A: quota-reached, free/plan/seat/org limit, annual/total, daily/monthly call/token allowance codes.
    "quota reached",
    "quota_reached",
    "quota-reached",
    "quota.reached",
    "quotareached",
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
    "annual limit exceeded",
    "annual_limit_exceeded",
    "annual-limit-exceeded",
    "annual.limit.exceeded",
    "annuallimitexceeded",
    "yearly limit exceeded",
    "yearly_limit_exceeded",
    "yearly-limit-exceeded",
    "yearly.limit.exceeded",
    "yearlylimitexceeded",
    "total limit exceeded",
    "total_limit_exceeded",
    "total-limit-exceeded",
    "total.limit.exceeded",
    "totallimitexceeded",
    "aggregate limit exceeded",
    "aggregate_limit_exceeded",
    "aggregate-limit-exceeded",
    "aggregate.limit.exceeded",
    "aggregatelimitexceeded",
    "daily calls exceeded",
    "daily_calls_exceeded",
    "daily-calls-exceeded",
    "daily.calls.exceeded",
    "dailycallsexceeded",
    "monthly calls exceeded",
    "monthly_calls_exceeded",
    "monthly-calls-exceeded",
    "monthly.calls.exceeded",
    "monthlycallsexceeded",
    "daily tokens exceeded",
    "daily_tokens_exceeded",
    "daily-tokens-exceeded",
    "daily.tokens.exceeded",
    "dailytokensexceeded",
    "monthly tokens exceeded",
    "monthly_tokens_exceeded",
    "monthly-tokens-exceeded",
    "monthly.tokens.exceeded",
    "monthlytokensexceeded",
    "data limit exceeded",
    "data_limit_exceeded",
    "data-limit-exceeded",
    "data.limit.exceeded",
    "datalimitexceeded",
    "storage limit exceeded",
    "storage_limit_exceeded",
    "storage-limit-exceeded",
    "storage.limit.exceeded",
    "storagelimitexceeded",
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
    // Wave 124 batch A: the quota is-exhausted /
    // resets message spellings (in-stream's bare
    // `quota` message arm booked them 429; pre-stream
    // stopped terminal on a 400 envelope).
    "quota is exhausted",
    "quota has been exhausted",
    "quota resets",
    "quota reset",
    "quota_reset",
    "quota-reset",
    "quota.reset",
    "quotareset",
    // Wave 126 batch A: the bare typed quota /
    // quota_error / allowance codes (in-stream books
    // them 429 by vocabulary substring; the detail
    // twin stopped terminal on a 400 envelope), the
    // reversed exhausted/reached/exceeded sentences
    // of the quota/daily/monthly/usage verdicts
    // above, and the tier-limit allowance codes
    // beside plan limit exceeded. Bounded by the
    // detail format's closing paren: bare `quota`
    // stays prose in a message.
    "code: quota)",
    "code: quota_error)",
    "code: allowance)",
    "exhausted your quota",
    "exhausted the quota",
    "reached your daily limit",
    "reached the daily limit",
    "reached your monthly limit",
    "reached the monthly limit",
    "exceeded your usage limit",
    "exceeded the usage limit",
    "tier limit exceeded",
    "tier_limit_exceeded",
    "tier-limit-exceeded",
    "tier.limit.exceeded",
    "tierlimitexceeded",
    "tier limit reached",
    "tier_limit_reached",
    "tier-limit-reached",
    "tier.limit.reached",
    "tierlimitreached",
    // Wave 127 batch A: used-up / no-quota-
    // remaining / per-day-exceeded / cap sentences
    // and the named-limit typed codes beside their
    // exhausted/per-minute/tier-limit twins. The
    // codes are bounded by the detail format's
    // closing paren (a daily_limit parameter
    // complaint stays prose); in-stream the
    // vocabulary arm names them.
    "used up your quota",
    "used up the quota",
    "quota used up",
    "allowance used up",
    "no quota remaining",
    "quota remaining is zero",
    "tokens per day exceeded",
    "tokens_per_day_exceeded",
    "requests per day exceeded",
    "requests_per_day_exceeded",
    "usage cap reached",
    "monthly cap reached",
    "monthly cap exceeded",
    "daily cap reached",
    "daily cap exceeded",
    "code: daily_limit)",
    "code: monthly_limit)",
    "code: usage_limit)",
    "code: request_limit)",
    "code: free_limit)",
    // Wave 128 batch A: the has-been/is/was-exceeded
    // quota sentences (in-stream's bare `quota`
    // message arm booked them 429; pre-stream stopped
    // terminal on a 400 envelope), the no-quota-left
    // sentence beside no-quota-remaining, the
    // plan-limit-reached form beside plan limit
    // exceeded, and the monthly/token/quota/free/
    // plan/hourly/weekly named-quota typed codes
    // beside daily_quota (in-stream books them 429
    // by vocabulary substring; the detail twin
    // stopped terminal). Codes bounded by the
    // detail format's closing paren.
    "quota has been exceeded",
    "quota_has_been_exceeded",
    "quota is exceeded",
    "quota_is_exceeded",
    "quota was exceeded",
    "quota limit is exceeded",
    "no quota left",
    "no_quota_left",
    "no allowance left",
    "allowance is depleted",
    "plan limit reached",
    "plan limit is exceeded",
    "code: monthly_quota)",
    "code: token_quota)",
    "code: quota_limit)",
    "code: free_quota)",
    "code: plan_limit)",
    "code: hourly_limit)",
    "code: weekly_limit)",
    // Wave 129 batch A: the quota-for-today and
    // limit-for-today sentences (in-stream's bare
    // `quota` message arm booked the first 429;
    // pre-stream stopped terminal), the
    // exceeded-the-monthly-limit and
    // limit-used-up forms beside monthly limit
    // exceeded / quota used up, and the
    // daily-free-exhausted typed codes beside
    // free-tier-exhausted.
    "quota for today exhausted",
    "quota_for_today_exhausted",
    "limit for today reached",
    "limit_for_today_reached",
    "exceeded the monthly limit",
    "limit used up",
    "daily_free_exhausted",
    "daily-free-exhausted",
    // Wave 130 batch A: the reversed
    // insufficient-quota form (in-stream's bare
    // quota message arm booked it 429;
    // pre-stream stopped terminal) and the
    // no-allowance-remaining forms beside no
    // quota remaining.
    "quota insufficient",
    "quota_insufficient",
    "no allowance remaining",
    "allowance remaining is zero",
    // Wave 131 batch A: the exceeded-your/the-
    // quota and over-(your-)quota forms (in-
    // stream booked them 429 by its quota
    // message arm, the detail twin stopped
    // terminal beside quota exceeded), the
    // quota-has-been-reached form, and the
    // limit-reached-for-today/today forms
    // beside limit for today reached.
    "exceeded your quota",
    "exceeded the quota",
    "over quota",
    "over_quota",
    "over your quota",
    "quota has been reached",
    "limit reached for today",
    "limit_reached_for_today",
    "limit reached today",
    "daily_free",
    "daily-free",
    // Wave 132 batch A: the quota-is/has-been-
    // depleted and quota-was-reached forms
    // (in-stream booked them 429 by its quota
    // message arm, the detail twin stopped
    // terminal beside quota depleted) and the
    // quota_is_exhausted/is_depleted codes
    // beside quota exhausted.
    "quota is depleted",
    "quota has been depleted",
    "quota was reached",
    "quota_is_exhausted",
    "quota_is_depleted",
    // Wave 133 batch A: the exceeded-quota
    // (in-stream 429, pre-stream terminal
    // beside exceeded your quota), quota-
    // is-reached/hit, rate-limits-reached,
    // allowance-has-been-depleted, usage-
    // cap-is/has-been-reached and its
    // usage_cap_reached code (the message
    // twin books 429, the code stated
    // nothing), and usage-limits-exceeded
    // quota forms beside quota reached /
    // allowance depleted / usage cap
    // reached / usage limit exceeded.
    "exceeded quota",
    "exceeded_quota",
    "quota is reached",
    "quota is hit",
    "rate limits reached",
    "allowance has been depleted",
    "usage cap is reached",
    "usage cap has been reached",
    "usage_cap_reached",
    "usage limits exceeded",
    "quota remaining: 0",
    // Wave 134 batch A: the quota-cap-
    // reached (in-stream 429, pre-stream
    // terminal beside usage cap reached)
    // and exceeding-your/the-quota forms
    // beside exceeded your quota.
    "quota cap reached",
    "quota_cap_reached",
    "exceeding your quota",
    "exceeding the quota",
    "exceeding_your_quota",
    "quota remaining is 0",
];

/// Cooldown floor for a quota/free-allowance verdict or
/// key mark (wave 88 batch B2): an exhausted free
/// allowance is not a 60s fault, so it cools at least 10
/// minutes even when the wording states no wait. Capped
/// at the operator cooldown ceiling wherever applied; a
/// longer stated wait still floors above it.
pub const QUOTA_COOLDOWN_FLOOR_MS: u64 = 10 * 60_000;

/// Wording that scopes a quota/allowance fault to one
/// model: it wins over the account reading, because the
/// upstream stated the narrower fault.
fn is_model_scoped_wording(lower: &str) -> bool {
    const MODEL_SCOPED: &[&str] = &[
        "per-model",
        "per model",
        "model quota",
        "quota for this model",
        "quota for the model",
        "model's quota",
        "model allowance",
        "allowance for this model",
        "model token allowance",
        "token allowance for this model",
        "allowance reached for this model",
        "allowance exhausted for this model",
        "tokens per minute",
        "requests per minute",
        // Wave 111 batch A: hyphenated slug twins.
        "model-quota",
        "model-allowance",
        "tokens-per-minute",
        "requests-per-minute",
        // Wave 112 batch A: dotted slug twins, so a
        // stated per-model scope still wins over
        // the dotted account reading.
        "model.quota",
        "model.allowance",
        "tokens.per.minute",
        "requests.per.minute",
        // Wave 113 batch A: squashed per-model
        // scope still wins over the account reading.
        "modelquota",
        "modelallowance",
        "tokensperminute",
        "requestsperminute",
        // Wave 115 batch A: a stated per-model scope
        // still wins over the exceeded-allowance
        // account reading.
        "allowance exceeded for this model",
        "allowance_exceeded_for_this_model",
        "free tier exhausted for this model",
        "free_tier_exhausted_for_this_model",
        // Wave 125 batch A: the underscore spelling
        // of a stated per-model scope wins over the
        // account reading as its spaced/hyphenated/
        // dotted/squashed twins do (`model_allowance_
        // exhausted` skipped siblings and floored the
        // key at the quota scale), and the rpm/tpm
        // forms the config classifier already judges
        // model-scope state the same pacing scope.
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
        "token per minute",
        "token_per_minute",
        "token-per-minute",
        "token.per.minute",
        "tokenperminute",
        "requests_per_minute",
        "request per minute",
        "request_per_minute",
        "request-per-minute",
        "request.per.minute",
        "requestperminute",
        "tpm limit",
        "tpm_limit",
        "tpm-limit",
        "tpm.limit",
        "tpmlimit",
        "rpm limit",
        "rpm_limit",
        "rpm-limit",
        "rpm.limit",
        "rpmlimit",
        "model tpm",
        "model_tpm",
        "model-tpm",
        "model.tpm",
        "modeltpm",
        "model rpm",
        "model_rpm",
        "model-rpm",
        "model.rpm",
        "modelrpm",
    ];
    MODEL_SCOPED.iter().any(|needle| lower.contains(needle))
}

/// Account/billing-blocked wording (wave 92 batch A):
/// the classifier scopes this evidence to the provider
/// account, so the transport marks the tried pooled key
/// with it even on a non-rotating status — the key is
/// the account that stated it. This decides only the
/// key mark: sibling contact / rotation policy for a
/// pooled 402 stays exactly as it was (the driver's
/// sibling skip still judges [`is_clear_account_wording`]
/// alone). A stated per-model scope wins over the
/// account reading.
pub fn is_account_billing_wording(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    !is_model_scoped_wording(&lower)
        && ACCOUNT_BLOCKED_NEEDLES
            .iter()
            .any(|needle| lower.contains(needle))
}

/// Quota/free-allowance wording (wave 92 batch A): the
/// narrow quota evidence a 429 states when its wait is
/// an allowance window, not a pacing window — the key
/// mark honours a long stated wait past the observed
/// hint cap and floors at the quota cooldown. Generic
/// rate-limit wording is deliberately absent (that is
/// the pacing fault the observed cap exists for), and a
/// stated per-model scope keeps the pacing path.
pub fn is_quota_wording(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    !is_model_scoped_wording(&lower)
        && (lower.contains("quota exceeded")
            || QUOTA_NEEDLES.iter().any(|needle| lower.contains(needle)))
}

/// Generic rate-limit wording (wave 93 batch A): the
/// pacing verdict a 429 states, in typed
/// (`rate_limit_error`, `too_many_requests`) or text
/// spelling. Narrow phrases only: a 400 "rate limit
/// field must be a positive integer" is the client's
/// request, not a pacing verdict. Quota/free-allowance
/// wording is the separate [`is_quota_wording`]
/// verdict; a message can state both, and callers judge
/// quota first where the distinction matters (key-mark
/// floor, sibling skip).
pub fn is_rate_limit_wording(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "rate_limit",
        "rate limit exceeded",
        "rate limit reached",
        "rate limit hit",
        "rate limit error",
        "exceeded the rate limit",
        "exceeded rate limit",
        "hit the rate limit",
        "rate limited",
        "rate-limited",
        "too_many_requests",
        "too many requests",
        // Wave 105 batch A: the throttle spelling of
        // the same pacing verdict (AWS
        // `ThrottlingException` stated only as the
        // type read as a generic fault).
        "throttled",
        "throttlingexception",
        "throttling exception",
        // Wave 108 batch A: squashed camelCase typed
        // tokens.
        "ratelimitexceeded",
        "ratelimiterror",
        "toomanyrequests",
        // Wave 111 batch A: hyphenated slug twins.
        "rate-limit-exceeded",
        "rate-limit-reached",
        "rate-limit-hit",
        "rate-limit-error",
        "too-many-requests",
        "throttling-exception",
        // Wave 112 batch A: dotted slug twins.
        "rate.limit",
        "rate.limit.exceeded",
        "rate.limit.reached",
        "rate.limit.hit",
        "rate.limit.error",
        "too.many.requests",
        "throttling.exception",
        // Wave 113 batch A: squashed camelCase
        // typed tokens state the same pacing verdict.
        "ratelimitreached",
        // Wave 114 batch A: the bare hyphenated/
        // squashed rate code (its underscored/
        // dotted twins are needles above) and
        // the `throttling_error` family beside
        // `ThrottlingException`.
        "rate-limit",
        "ratelimit",
        "throttling error",
        "throttling_error",
        "throttling-error",
        "throttling.error",
        "throttlingerror",
        "ratelimithit",
        // Wave 115 batch A: `slow_down` is the pacing
        // instruction itself, beside `throttle_error`
        // and the concurrency-limit forms; Azure's
        // "rate limit is exceeded" / "exceeded token
        // rate limit" sentences matched no needle.
        "slow down",
        "slow_down",
        "slow-down",
        "slow.down",
        "slowdown",
        "throttle error",
        "throttle_error",
        "throttle-error",
        "throttle.error",
        "throttleerror",
        "too many concurrent requests",
        "too_many_concurrent_requests",
        "too-many-concurrent-requests",
        "too.many.concurrent.requests",
        "toomanyconcurrentrequests",
        "concurrency limit exceeded",
        "concurrency_limit_exceeded",
        "concurrency-limit-exceeded",
        "concurrency.limit.exceeded",
        "concurrencylimitexceeded",
        "rate limit is exceeded",
        "exceeded token rate limit",
        // Wave 116 batch A: standard typed codes
        // whose spaced twins already booked this
        // verdict read as a generic fault.
        "throttling_exception",
        "concurrent request limit",
        "concurrent_request_limit",
        "concurrent-request-limit",
        "concurrent.request.limit",
        "concurrentrequestlimit",
        "max concurrent requests",
        "max_concurrent_requests",
        "max-concurrent-requests",
        "max.concurrent.requests",
        "maxconcurrentrequests",
        "concurrency limit",
        "concurrency_limit",
        "concurrency-limit",
        "concurrency.limit",
        "concurrencylimit",
        "concurrent requests limit",
        "concurrent_requests_limit",
        "concurrent-requests-limit",
        "concurrent.requests.limit",
        "concurrentrequestslimit",
        // Wave 117 batch A: the per-minute token/
        // request limit forms state the same pacing
        // verdict as `rate_limit_exceeded`.
        "tpm limit exceeded",
        "tpm_limit_exceeded",
        "tpm-limit-exceeded",
        "tpm.limit.exceeded",
        "tpmlimitexceeded",
        "rpm limit exceeded",
        "rpm_limit_exceeded",
        "rpm-limit-exceeded",
        "rpm.limit.exceeded",
        "rpmlimitexceeded",
        "tpm limit reached",
        "tpm_limit_reached",
        "tpm-limit-reached",
        "tpm.limit.reached",
        "tpmlimitreached",
        "rpm limit reached",
        "rpm_limit_reached",
        "rpm-limit-reached",
        "rpm.limit.reached",
        "rpmlimitreached",
        "tokens per minute limit exceeded",
        "tokens_per_minute_limit_exceeded",
        "tokens-per-minute-limit-exceeded",
        "tokens.per.minute.limit.exceeded",
        "tokensperminutelimitexceeded",
        "requests per minute limit exceeded",
        "requests_per_minute_limit_exceeded",
        "requests-per-minute-limit-exceeded",
        "requests.per.minute.limit.exceeded",
        "requestsperminutelimitexceeded",
        "tokens per minute limit reached",
        "tokens_per_minute_limit_reached",
        "tokens-per-minute-limit-reached",
        "tokens.per.minute.limit.reached",
        "tokensperminutelimitreached",
        "requests per minute limit reached",
        "requests_per_minute_limit_reached",
        "requests-per-minute-limit-reached",
        "requests.per.minute.limit.reached",
        "requestsperminutelimitreached",
        "per minute limit exceeded",
        "per_minute_limit_exceeded",
        "per-minute-limit-exceeded",
        "per.minute.limit.exceeded",
        "perminutelimitexceeded",
        "per minute limit reached",
        "per_minute_limit_reached",
        "per-minute-limit-reached",
        "per.minute.limit.reached",
        "perminutelimitreached",
        // Wave 118 batch A: Azure's RequestRateTooLarge,
        // the request-limit, and the parallel/inflight
        // concurrency-limit forms state the same pacing
        // verdict as `rate_limit_exceeded`.
        "request rate too large",
        "request_rate_too_large",
        "request-rate-too-large",
        "request.rate.too.large",
        "requestratetoolarge",
        "request limit exceeded",
        "request_limit_exceeded",
        "request-limit-exceeded",
        "request.limit.exceeded",
        "requestlimitexceeded",
        "request limit reached",
        "request_limit_reached",
        "request-limit-reached",
        "request.limit.reached",
        "requestlimitreached",
        "parallel limit exceeded",
        "parallel_limit_exceeded",
        "parallel-limit-exceeded",
        "parallel.limit.exceeded",
        "parallellimitexceeded",
        "inflight limit exceeded",
        "inflight_limit_exceeded",
        "inflight-limit-exceeded",
        "inflight.limit.exceeded",
        "inflightlimitexceeded",
        "in flight limit exceeded",
        "in_flight_limit_exceeded",
        "in-flight-limit-exceeded",
        "in.flight.limit.exceeded",
        "inflightlimitexceeded",
        "max parallel requests",
        "max_parallel_requests",
        "max-parallel-requests",
        "max.parallel.requests",
        "maxparallelrequests",
        "too many parallel requests",
        "too_many_parallel_requests",
        "too-many-parallel-requests",
        "too.many.parallel.requests",
        "toomanyparallelrequests",
        // Wave 119 batch A: DashScope's bare
        // `Throttling` code (and its dotted
        // `Throttling.RateQuota`/`BurstRate` forms)
        // is the pacing verdict its
        // `throttling_error` twin already states.
        "throttling",
        // Wave 120 batch A: the bandwidth-limit and
        // connection-limit pacing verdicts state the
        // same window as `rate_limit_exceeded`.
        "bandwidth limit exceeded",
        "bandwidth_limit_exceeded",
        "bandwidth-limit-exceeded",
        "bandwidth.limit.exceeded",
        "bandwidthlimitexceeded",
        "bandwidth limit reached",
        "bandwidth_limit_reached",
        "bandwidth-limit-reached",
        "bandwidth.limit.reached",
        "bandwidthlimitreached",
        "bandwidth exceeded",
        "bandwidth_exceeded",
        "bandwidth-exceeded",
        "bandwidth.exceeded",
        "bandwidthexceeded",
        "connection limit exceeded",
        "connection_limit_exceeded",
        "connection-limit-exceeded",
        "connection.limit.exceeded",
        "connectionlimitexceeded",
        "connection limit reached",
        "connection_limit_reached",
        "connection-limit-reached",
        "connection.limit.reached",
        "connectionlimitreached",
        // Wave 121 batch A: the queue/concurrency
        // limit forms beside `concurrency_limit`.
        "queue limit exceeded",
        "queue_limit_exceeded",
        "queue-limit-exceeded",
        "queue.limit.exceeded",
        "queuelimitexceeded",
        "concurrent limit exceeded",
        "concurrent_limit_exceeded",
        "concurrent-limit-exceeded",
        "concurrent.limit.exceeded",
        "concurrentlimitexceeded",
        "max concurrency exceeded",
        "max_concurrency_exceeded",
        "max-concurrency-exceeded",
        "max.concurrency.exceeded",
        "maxconcurrencyexceeded",
        // Wave 122 batch A: concurrency/minute-limit pacing codes beside concurrency_limit.
        "concurrency exceeded",
        "concurrency_exceeded",
        "concurrency-exceeded",
        "concurrency.exceeded",
        "concurrencyexceeded",
        "minute limit exceeded",
        "minute_limit_exceeded",
        "minute-limit-exceeded",
        "minute.limit.exceeded",
        "minutelimitexceeded",
        // Wave 122 batch A: bare `throttle` is the pacing
        // verdict its throttled/throttling twins state
        // (in-stream `throttl` vocabulary already did).
        // Wave 123 batch A: requests/tokens/calls exceeded, tpm/rpm/rps, pending/parallel/max-requests, burst/throughput and api/call/session/stream limit pacing codes.
        "requests exceeded",
        "requests_exceeded",
        "requests-exceeded",
        "requests.exceeded",
        "requestsexceeded",
        "tokens exceeded",
        "tokens_exceeded",
        "tokens-exceeded",
        "tokens.exceeded",
        "tokensexceeded",
        "concurrent requests exceeded",
        "concurrent_requests_exceeded",
        "concurrent-requests-exceeded",
        "concurrent.requests.exceeded",
        "concurrentrequestsexceeded",
        "tpm exceeded",
        "tpm_exceeded",
        "tpm-exceeded",
        "tpm.exceeded",
        "tpmexceeded",
        "rpm exceeded",
        "rpm_exceeded",
        "rpm-exceeded",
        "rpm.exceeded",
        "rpmexceeded",
        "rps exceeded",
        "rps_exceeded",
        "rps-exceeded",
        "rps.exceeded",
        "rpsexceeded",
        "requests per second exceeded",
        "requests_per_second_exceeded",
        "requests-per-second-exceeded",
        "requests.per.second.exceeded",
        "requestspersecondexceeded",
        "too many pending requests",
        "too_many_pending_requests",
        "too-many-pending-requests",
        "too.many.pending.requests",
        "toomanypendingrequests",
        "pending requests exceeded",
        "pending_requests_exceeded",
        "pending-requests-exceeded",
        "pending.requests.exceeded",
        "pendingrequestsexceeded",
        "parallel requests exceeded",
        "parallel_requests_exceeded",
        "parallel-requests-exceeded",
        "parallel.requests.exceeded",
        "parallelrequestsexceeded",
        "simultaneous requests exceeded",
        "simultaneous_requests_exceeded",
        "simultaneous-requests-exceeded",
        "simultaneous.requests.exceeded",
        "simultaneousrequestsexceeded",
        "max requests exceeded",
        "max_requests_exceeded",
        "max-requests-exceeded",
        "max.requests.exceeded",
        "maxrequestsexceeded",
        "maximum requests exceeded",
        "maximum_requests_exceeded",
        "maximum-requests-exceeded",
        "maximum.requests.exceeded",
        "maximumrequestsexceeded",
        "calls exceeded",
        "calls_exceeded",
        "calls-exceeded",
        "calls.exceeded",
        "callsexceeded",
        "api calls exceeded",
        "api_calls_exceeded",
        "api-calls-exceeded",
        "api.calls.exceeded",
        "apicallsexceeded",
        "invocations exceeded",
        "invocations_exceeded",
        "invocations-exceeded",
        "invocations.exceeded",
        "invocationsexceeded",
        "connections exceeded",
        "connections_exceeded",
        "connections-exceeded",
        "connections.exceeded",
        "connectionsexceeded",
        "streams exceeded",
        "streams_exceeded",
        "streams-exceeded",
        "streams.exceeded",
        "streamsexceeded",
        "burst limit exceeded",
        "burst_limit_exceeded",
        "burst-limit-exceeded",
        "burst.limit.exceeded",
        "burstlimitexceeded",
        "throughput limit exceeded",
        "throughput_limit_exceeded",
        "throughput-limit-exceeded",
        "throughput.limit.exceeded",
        "throughputlimitexceeded",
        "velocity limit exceeded",
        "velocity_limit_exceeded",
        "velocity-limit-exceeded",
        "velocity.limit.exceeded",
        "velocitylimitexceeded",
        "api limit exceeded",
        "api_limit_exceeded",
        "api-limit-exceeded",
        "api.limit.exceeded",
        "apilimitexceeded",
        "call limit exceeded",
        "call_limit_exceeded",
        "call-limit-exceeded",
        "call.limit.exceeded",
        "calllimitexceeded",
        "invocation limit exceeded",
        "invocation_limit_exceeded",
        "invocation-limit-exceeded",
        "invocation.limit.exceeded",
        "invocationlimitexceeded",
        "execution limit exceeded",
        "execution_limit_exceeded",
        "execution-limit-exceeded",
        "execution.limit.exceeded",
        "executionlimitexceeded",
        "job limit exceeded",
        "job_limit_exceeded",
        "job-limit-exceeded",
        "job.limit.exceeded",
        "joblimitexceeded",
        "task limit exceeded",
        "task_limit_exceeded",
        "task-limit-exceeded",
        "task.limit.exceeded",
        "tasklimitexceeded",
        "session limit exceeded",
        "session_limit_exceeded",
        "session-limit-exceeded",
        "session.limit.exceeded",
        "sessionlimitexceeded",
        "socket limit exceeded",
        "socket_limit_exceeded",
        "socket-limit-exceeded",
        "socket.limit.exceeded",
        "socketlimitexceeded",
        "stream limit exceeded",
        "stream_limit_exceeded",
        "stream-limit-exceeded",
        "stream.limit.exceeded",
        "streamlimitexceeded",
        "channel limit exceeded",
        "channel_limit_exceeded",
        "channel-limit-exceeded",
        "channel.limit.exceeded",
        "channellimitexceeded",
        // Wave 124 batch A: the exceed-your-rate-limit
        // sentences (in-stream's bare `rate limit`
        // message arm booked them 429; pre-stream
        // stopped terminal) and Bedrock's
        // ProvisionedThroughputExceededException.
        "organization's rate limit",
        "organisation's rate limit",
        "per-minute rate limit",
        "per minute rate limit",
        "per-second rate limit",
        "per second rate limit",
        "exceed your rate limit",
        "exceeds your rate limit",
        "exceeded your rate limit",
        "provisionedthroughputexceeded",
        "provisioned throughput exceeded",
        "provisioned_throughput_exceeded",
        "throttle",
        // Wave 126 batch A: the per-minute exceeded
        // codes without the intervening `limit`
        // (requests_per_minute_exceeded stated no
        // pacing verdict in any layer, beside its
        // requests-per-minute-limit twin), the
        // too-many-concurrent code beside
        // too_many_concurrent_requests, and Azure's
        // request-rate-too-high sentence beside
        // request rate too large.
        "requests per minute exceeded",
        "requests_per_minute_exceeded",
        "requests-per-minute-exceeded",
        "requests.per.minute.exceeded",
        "requestsperminuteexceeded",
        "tokens per minute exceeded",
        "tokens_per_minute_exceeded",
        "tokens-per-minute-exceeded",
        "tokens.per.minute.exceeded",
        "tokensperminuteexceeded",
        "too many concurrent",
        "too_many_concurrent",
        "too-many-concurrent",
        "too.many.concurrent",
        "toomanyconcurrent",
        "request rate too high",
        "request_rate_too_high",
        "request-rate-too-high",
        "request.rate.too.high",
        "requestratetoohigh",
        // Wave 128 batch A: the request-rate/
        // frequency/too-frequent pacing sentences
        // and the bare frequency/burst/concurrent/
        // parallel/minute named-limit typed codes
        // beside their limit-exceeded twins (stated
        // only as the code they stopped terminal;
        // in-stream the vocabulary arm names them).
        // Codes bounded by the detail format's
        // closing paren, as the named-limit quota
        // codes are.
        "request rate exceeded",
        "rate exceeded",
        "rate_exceeded",
        "requests too frequent",
        "requests are too frequent",
        "frequency limit exceeded",
        "frequency exceeded",
        "frequency_exceeded",
        "parallel request limit",
        "parallel requests limit",
        "code: frequency_limit)",
        "code: burst_limit)",
        "code: concurrent_limit)",
        "code: parallel_limit)",
        "code: parallel_requests_limit)",
        "code: minute_limit)",
        "code: per_minute_limit)",
        // Wave 129 batch A: the frequency-too-high
        // and too-quickly/too-fast pacing sentences
        // beside requests too frequent / request
        // rate too high.
        "request frequency too high",
        "frequency too high",
        "sending requests too quickly",
        "requests too quickly",
        "requests too fast",
        // Wave 130 batch A: the hit/hitting/
        // reached rate-limit forms (in-stream
        // booked them 429 by its rate-limit
        // message arm; the detail twin stopped
        // terminal beside hit the rate limit /
        // rate limit hit), the plural limits-
        // exceeded forms, and the max-
        // concurrency-reached form beside
        // concurrency limit exceeded.
        "hit rate limit",
        "hitting rate limit",
        "reached rate limit",
        "rate limits exceeded",
        "quota limits exceeded",
        "max concurrency reached",
        "sending too quickly",
        // Wave 131 batch A: the exceeded-your/the-
        // limit, over-your-limit, and limit-has-
        // been/is-exceeded pacing forms beside
        // limit exceeded.
        "exceeded your limit",
        "exceeded the limit",
        "over your limit",
        "limit has been exceeded",
        // Wave 132 batch A: the rate-limit-has-
        // been-reached/hit and limit-has-been-
        // reached/was-exceeded/was-reached
        // pacing forms beside limit has been
        // exceeded (in-stream booked the rate-
        // limit forms 429 by its message arm,
        // the detail twin stopped terminal).
        "rate limit has been reached",
        "rate limit has been hit",
        "limit has been reached",
        "limit was exceeded",
        "limit was reached",
        "limit is exceeded",
        // Wave 133 batch A: the requests-
        // limit-exceeded/reached, limits-
        // exceeded/reached, limit-is-
        // reached/hit, limit-hit, exceeded-
        // limit, and hit/reached-the/your-
        // limit pacing forms beside request
        // limit exceeded / limit exceeded /
        // exceeded the limit.
        "requests limit exceeded",
        "requests limit reached",
        "limits exceeded",
        "limits_exceeded",
        "limits reached",
        "limit is reached",
        "limit is hit",
        "limit hit",
        "exceeded limit",
        "hit the limit",
        "hit your limit",
        "reached the limit",
        // Wave 134 batch A: the limit-was-hit,
        // limit-has-been-hit, hitting-the-
        // limit, exceeding-the-limit, and
        // over-the-limit pacing forms beside
        // limit hit / exceeded the limit /
        // over your limit.
        "limit was hit",
        "limit has been hit",
        "hitting the limit",
        "exceeding the limit",
        "exceeding_the_limit",
        "over the limit",
        "limit_was_hit",
        "over_the_limit",
        "reached your limit",
    ];
    let lower = text.to_ascii_lowercase();
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// Overload wording (wave 93 batch A): the typed/text
/// verdict a 529 states (`overloaded_error`, "the model
/// is overloaded"). Narrow phrases only: bare
/// "capacity" and a 400 "request overloaded with
/// parameters" are the client's request, not an
/// overloaded provider.
pub fn is_overloaded_wording(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "overloaded_error",
        "is overloaded",
        "are overloaded",
        "server overloaded",
        "model overloaded",
        "service overloaded",
        "upstream overloaded",
        "provider overloaded",
        "temporarily overloaded",
        "overloaded, try",
        "overloaded. try",
        "overloaded, please",
        "overloaded. please",
        // Wave 108 batch A: squashed typed token.
        "overloadederror",
        // Wave 109 batch A: machine-code underscore
        // twins of the spaced phrases above.
        "server_overloaded",
        "model_overloaded",
        "service_overloaded",
        "provider_overloaded",
        "upstream_overloaded",
        "engine_overloaded",
        "temporarily_overloaded",
        // Wave 111 batch A: hyphenated slug twins.
        "overloaded-error",
        "server-overloaded",
        "model-overloaded",
        "service-overloaded",
        "provider-overloaded",
        "upstream-overloaded",
        "engine-overloaded",
        "temporarily-overloaded",
        // Wave 112 batch A: dotted slug twins.
        "overloaded.error",
        "server.overloaded",
        "model.overloaded",
        "service.overloaded",
        "provider.overloaded",
        "upstream.overloaded",
        "engine.overloaded",
        "temporarily.overloaded",
        // Wave 113 batch A: squashed camelCase
        // typed tokens state the same verdict.
        "serveroverloaded",
        "modeloverloaded",
        "serviceoverloaded",
        "provideroverloaded",
        "upstreamoverloaded",
        "engineoverloaded",
        "temporarilyoverloaded",
        // Wave 115 batch A: the busy / insufficient-
        // capacity / model-unavailable / queue-full
        // forms state the same transient candidate
        // fault as `overloaded_error` (in-stream
        // already booked some as 503; on a 400
        // envelope they stopped the chain, and no
        // key/model verdict booked). Bare
        // `service_unavailable` stays generic: it
        // restates the 503 envelope (wave 96).
        "server busy",
        "server_busy",
        "server-busy",
        "server.busy",
        "serverbusy",
        "service busy",
        "service_busy",
        "service-busy",
        "service.busy",
        "servicebusy",
        "system busy",
        "system_busy",
        "system-busy",
        "system.busy",
        "systembusy",
        "model busy",
        "model_busy",
        "model-busy",
        "model.busy",
        "modelbusy",
        "engine busy",
        "engine_busy",
        "engine-busy",
        "engine.busy",
        "enginebusy",
        "insufficient capacity",
        "insufficient_capacity",
        "insufficient-capacity",
        "insufficient.capacity",
        "insufficientcapacity",
        "model unavailable",
        "model_unavailable",
        "model-unavailable",
        "model.unavailable",
        "modelunavailable",
        "model not available",
        "model_not_available",
        "model-not-available",
        "model.not.available",
        "modelnotavailable",
        "upstream unavailable",
        "upstream_unavailable",
        "upstream-unavailable",
        "upstream.unavailable",
        "upstreamunavailable",
        "provider unavailable",
        "provider_unavailable",
        "provider-unavailable",
        "provider.unavailable",
        "providerunavailable",
        "queue exceeded",
        "queue_exceeded",
        "queue-exceeded",
        "queue.exceeded",
        "queueexceeded",
        "queue full",
        "queue_full",
        "queue-full",
        "queue.full",
        "queuefull",
        "request queue full",
        "request_queue_full",
        "request-queue-full",
        "request.queue.full",
        "requestqueuefull",
        "no instances available",
        "no_instances_available",
        "no-instances-available",
        "no.instances.available",
        "noinstancesavailable",
        "no available providers",
        "no_available_providers",
        "no-available-providers",
        "no.available.providers",
        "noavailableproviders",
        "no available provider",
        "no_available_provider",
        "no-available-provider",
        "no.available.provider",
        "noavailableprovider",
        "high demand",
        "high_demand",
        "high-demand",
        "high.demand",
        "highdemand",
        "server is busy",
        "model is unavailable",
        "experiencing high demand",
        "temporarily unable to process your request",
        // Wave 116 batch A: standard typed codes
        // whose spaced twins already booked this
        // verdict read as a generic fault.
        "gateway overloaded",
        "gateway_overloaded",
        "gateway-overloaded",
        "gateway.overloaded",
        "gatewayoverloaded",
        "no_capacity",
        "no-capacity",
        "no.capacity",
        "nocapacity",
        "no capacity available",
        "no capacity remaining",
        "has no capacity",
        "at_capacity",
        "at-capacity",
        "at.capacity",
        "atcapacity",
        "server at capacity",
        "system at capacity",
        "is at capacity",
        "over_capacity",
        "over-capacity",
        "over.capacity",
        "overcapacity",
        "is over capacity",
        "too busy",
        "too_busy",
        "too-busy",
        "too.busy",
        "toobusy",
        "high_load",
        "high-load",
        "high.load",
        "highload",
        "under high load",
        "experiencing high load",
        "temporarily busy",
        "temporarily_busy",
        "temporarily-busy",
        "temporarily.busy",
        "temporarilybusy",
        // Wave 118 batch A: the maintenance/down forms
        // and OpenRouter's no-endpoints verdict state
        // the same transient candidate fault as
        // `model_unavailable`.
        "under maintenance",
        "under_maintenance",
        "under-maintenance",
        "under.maintenance",
        "undermaintenance",
        "scheduled maintenance",
        "scheduled_maintenance",
        "scheduled-maintenance",
        "scheduled.maintenance",
        "scheduledmaintenance",
        "maintenance mode",
        "maintenance_mode",
        "maintenance-mode",
        "maintenance.mode",
        "maintenancemode",
        "service maintenance",
        "service_maintenance",
        "service-maintenance",
        "service.maintenance",
        "servicemaintenance",
        "temporarily down",
        "temporarily_down",
        "temporarily-down",
        "temporarily.down",
        "temporarilydown",
        "service down",
        "service_down",
        "service-down",
        "service.down",
        "servicedown",
        "provider down",
        "provider_down",
        "provider-down",
        "provider.down",
        "providerdown",
        "upstream down",
        "upstream_down",
        "upstream-down",
        "upstream.down",
        "upstreamdown",
        "gateway down",
        "gateway_down",
        "gateway-down",
        "gateway.down",
        "gatewaydown",
        "no endpoints found",
        "no_endpoints_found",
        "no-endpoints-found",
        "no.endpoints.found",
        "noendpointsfound",
        "no endpoints available",
        "no_endpoints_available",
        "no-endpoints-available",
        "no.endpoints.available",
        "noendpointsavailable",
        "no endpoint available",
        "no_endpoint_available",
        "no-endpoint-available",
        "no.endpoint.available",
        "noendpointavailable",
        // Wave 119 batch A: the out-of-capacity
        // verdict states the same transient
        // candidate fault as `no_capacity`.
        "out of capacity",
        "out_of_capacity",
        "out-of-capacity",
        "out.of.capacity",
        "outofcapacity",
        // Wave 120 batch A: the typed
        // capacity-exceeded code (spaced context
        // capacity prose states no such verdict) and
        // the too-many-connections verdict state the
        // same transient candidate fault.
        "capacity_exceeded",
        "capacity-exceeded",
        "capacity.exceeded",
        "capacityexceeded",
        "too many connections",
        "too_many_connections",
        "too-many-connections",
        "too.many.connections",
        "toomanyconnections",
        // Wave 121 batch A: the capacity-limit /
        // no-server-capacity / all-servers-busy /
        // model-warming forms beside `capacity_
        // exceeded` / `no_capacity` / `server_busy` /
        // `model_loading`.
        "capacity limit exceeded",
        "capacity_limit_exceeded",
        "capacity-limit-exceeded",
        "capacity.limit.exceeded",
        "capacitylimitexceeded",
        "no server capacity",
        "no_server_capacity",
        "no-server-capacity",
        "no.server.capacity",
        "noservercapacity",
        "all servers busy",
        "all_servers_busy",
        "all-servers-busy",
        "all.servers.busy",
        "allserversbusy",
        "workers busy",
        "workers_busy",
        "workers-busy",
        "workers.busy",
        "workersbusy",
        "model warming up",
        "model_warming_up",
        "model-warming-up",
        "model.warming.up",
        "modelwarmingup",
        "model initializing",
        "model_initializing",
        "model-initializing",
        "model.initializing",
        "modelinitializing",
        // Wave 122 batch A: system/deployment overloaded, queue-overflow, capacity-unavailable, cold-start/model-warming codes.
        "system overloaded",
        "system_overloaded",
        "system-overloaded",
        "system.overloaded",
        "systemoverloaded",
        "deployment overloaded",
        "deployment_overloaded",
        "deployment-overloaded",
        "deployment.overloaded",
        "deploymentoverloaded",
        "queue overflow",
        "queue_overflow",
        "queue-overflow",
        "queue.overflow",
        "queueoverflow",
        "capacity unavailable",
        "capacity_unavailable",
        "capacity-unavailable",
        "capacity.unavailable",
        "capacityunavailable",
        "cold start",
        "cold_start",
        "cold-start",
        "cold.start",
        "coldstart",
        "model warming",
        "model_warming",
        "model-warming",
        "model.warming",
        // Wave 123 batch A: endpoint/platform overloaded, capacity-full/insufficient, queue-saturated, model-starting, no-workers/healthy, and *_busy overload codes.
        "endpoint overloaded",
        "endpoint_overloaded",
        "endpoint-overloaded",
        "endpoint.overloaded",
        "endpointoverloaded",
        "platform overloaded",
        "platform_overloaded",
        "platform-overloaded",
        "platform.overloaded",
        "platformoverloaded",
        "overloaded capacity",
        "overloaded_capacity",
        "overloaded-capacity",
        "overloaded.capacity",
        "overloadedcapacity",
        "capacity full",
        "capacity_full",
        "capacity-full",
        "capacity.full",
        "capacityfull",
        "capacity reached",
        "capacity_reached",
        "capacity-reached",
        "capacity.reached",
        "capacityreached",
        "no available capacity",
        "no_available_capacity",
        "no-available-capacity",
        "no.available.capacity",
        "noavailablecapacity",
        "capacity insufficient",
        "capacity_insufficient",
        "capacity-insufficient",
        "capacity.insufficient",
        "capacityinsufficient",
        "queue saturated",
        "queue_saturated",
        "queue-saturated",
        "queue.saturated",
        "queuesaturated",
        "model starting",
        "model_starting",
        "model-starting",
        "model.starting",
        "modelstarting",
        "no workers available",
        "no_workers_available",
        "no-workers-available",
        "no.workers.available",
        "noworkersavailable",
        "no available workers",
        "no_available_workers",
        "no-available-workers",
        "no.available.workers",
        "noavailableworkers",
        "no healthy upstream",
        "no_healthy_upstream",
        "no-healthy-upstream",
        "no.healthy.upstream",
        "nohealthyupstream",
        "no healthy instances",
        "no_healthy_instances",
        "no-healthy-instances",
        "no.healthy.instances",
        "nohealthyinstances",
        "deployment busy",
        "deployment_busy",
        "deployment-busy",
        "deployment.busy",
        "deploymentbusy",
        "endpoint busy",
        "endpoint_busy",
        "endpoint-busy",
        "endpoint.busy",
        "endpointbusy",
        "instance busy",
        "instance_busy",
        "instance-busy",
        "instance.busy",
        "instancebusy",
        "replica busy",
        "replica_busy",
        "replica-busy",
        "replica.busy",
        "replicabusy",
        "worker busy",
        "worker_busy",
        "worker-busy",
        "worker.busy",
        "workerbusy",
        "node busy",
        "node_busy",
        "node-busy",
        "node.busy",
        "nodebusy",
        "gateway busy",
        "gateway_busy",
        "gateway-busy",
        "gateway.busy",
        "gatewaybusy",
        "proxy busy",
        "proxy_busy",
        "proxy-busy",
        "proxy.busy",
        "proxybusy",
        "upstream busy",
        "upstream_busy",
        "upstream-busy",
        "upstream.busy",
        "upstreambusy",
        "backend busy",
        "backend_busy",
        "backend-busy",
        "backend.busy",
        "backendbusy",
        "downstream busy",
        "downstream_busy",
        "downstream-busy",
        "downstream.busy",
        "downstreambusy",
        "origin busy",
        "origin_busy",
        "origin-busy",
        "origin.busy",
        "originbusy",
        "cluster busy",
        "cluster_busy",
        "cluster-busy",
        "cluster.busy",
        "clusterbusy",
        "api down",
        "api_down",
        "api-down",
        "api.down",
        "apidown",
        "modelwarming",
        // Wave 124 batch A: the model-is-warming-up
        // sentence, no-providers-available, and
        // capacity_limit stated no overload verdict in
        // any layer.
        "is warming up",
        "warming up",
        "warming_up",
        "warming-up",
        "warming.up",
        "warmingup",
        "no providers available",
        "no_providers_available",
        "no-providers-available",
        "no.providers.available",
        "noprovidersavailable",
        "capacity limit",
        "capacity_limit",
        "capacity-limit",
        "capacity.limit",
        "capacitylimit",
        // Wave 126 batch A: the bare typed overloaded
        // code (in-stream books it 529 by vocabulary
        // substring; the detail twin stopped
        // terminal) and the is-busy sentences of the
        // model/server busy verdicts above (only
        // server is busy was listed). Bounded by the
        // detail format's closing paren: bare
        // `overloaded` stays prose in a message.
        "code: overloaded)",
        "model is busy",
        "engine is busy",
        "service is busy",
        "system is busy",
        "upstream is busy",
        "provider is busy",
        "gateway is busy",
        // Wave 127 batch A: no-capacity /
        // queue-is-full /
        // currently-busy sentences and the bare
        // overload / capacity typed codes beside
        // their capacity_exceeded / queue_full /
        // overloaded twins. Codes bounded by the
        // detail paren; in-stream the vocabulary
        // arm names them.
        "capacity_exceeded",
        "no capacity",
        "queue is full",
        "currently busy",
        "code: overload)",
        "code: capacity)",
        // Wave 128 batch A: the servers-busy /
        // engine-and-servers-overloaded sentences
        // (only the is/are-overloaded and
        // server-busy forms booked), the at/over/
        // full-capacity forms beside the typed
        // at_capacity code, and the maintenance
        // forms beside under/scheduled maintenance
        // (down-for-maintenance booked the generic
        // transient 502; the bare maintenance code
        // is bounded by the detail paren, in-stream
        // the vocabulary arm names it).
        "servers are busy",
        "servers busy",
        "servers_busy",
        "engine overloaded",
        "engine_is_overloaded",
        "servers overloaded",
        "over capacity",
        "at capacity",
        "at full capacity",
        "full capacity",
        "no free capacity",
        "down for maintenance",
        "maintenance in progress",
        "in_maintenance",
        "code: maintenance)",
        // Wave 129 batch A: the heavy-load overload
        // sentence beside high demand / servers
        // busy.
        "under heavy load",
        "heavy load",
        // Wave 130 batch A: the peak-demand /
        // high-load / heavy-traffic forms beside
        // high demand / heavy load, the worker/
        // backend-overloaded forms (in-stream
        // booked them 529 by its overloaded
        // message arm; pre-stream stopped
        // terminal beside engine/servers
        // overloaded), the workers-busy / no-
        // server-available / pool-exhausted
        // forms beside servers busy / no workers
        // available / queue full, and the model-
        // is-not-available form beside model not
        // available (the account-scoped guard
        // below still books its 403).
        "peak demand",
        "demand is high",
        "high load",
        "load is high",
        "heavy traffic",
        "worker overloaded",
        "workers overloaded",
        "backend overloaded",
        "workers are busy",
        "no server available",
        "pool exhausted",
        "connection pool exhausted",
        "model is not available",
        "heavy_load",
        // Wave 131 batch A: the currently/cluster/
        // node/instance/host/api/proxy/gpu-
        // overloaded forms (in-stream booked them
        // 529 by its overloaded message arm, the
        // detail twin stopped terminal beside
        // engine/worker/backend overloaded) and
        // the workers-unavailable / gpu-busy forms
        // beside workers are busy / engine busy.
        "currently overloaded",
        "cluster overloaded",
        "node overloaded",
        "instance overloaded",
        "host overloaded",
        "api overloaded",
        "proxy overloaded",
        "gpu overloaded",
        "workers unavailable",
        "workers are unavailable",
        "workers_unavailable",
        "gpu busy",
        "gpu is busy",
        // Wave 132 batch A: the backend/worker/
        // node/cluster/host/api/proxy-is-busy
        // forms beside engine is busy / backend
        // busy stated no verdict, so a 400
        // envelope stopped terminal.
        "backend is busy",
        "worker is busy",
        "node is busy",
        "cluster is busy",
        "host is busy",
        "api is busy",
        "proxy is busy",
        // Wave 133 batch A: the instance-
        // is-busy and host/api-busy forms
        // beside backend is busy / backend
        // busy.
        "instance is busy",
        "host busy",
        "api busy",
        // Wave 134 batch A: the system-under-
        // load and too-much-traffic overload
        // forms beside under heavy load /
        // high demand.
        "system under load",
        "too much traffic",
        "gpu_busy",
    ];
    let lower = text.to_ascii_lowercase();
    // Wave 129 batch A: "model not available for
    // your account" is the permission verdict, not
    // an overload: judged overloaded it cooled the
    // model on the pacing scale and siblings on
    // the same account re-burned, where the
    // not-available-in-your-region twin books 403.
    // A second overload needle beside it keeps the
    // overload verdict. Wave 130 batch A: the
    // is-form and the region/country forms state
    // the same permission verdict beside the new
    // model-is-not-available overload needle.
    if lower.contains("not available for your account")
        || lower.contains("not available for this account")
        || lower.contains("not available in your region")
        || lower.contains("not available in your country")
        || lower.contains("not available in region")
        || lower.contains("not available in country")
    {
        let rest = lower
            .replace("model is not available", "")
            .replace("model not available", "");
        return NEEDLES.iter().any(|needle| rest.contains(needle));
    }
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// Typed transient upstream verdict (wave 117 batch
/// A): the candidate fault a 502/504 states, typed
/// only as a machine code (`server_error`,
/// `api_error`, `model_not_ready`,
/// `deadline_exceeded`, `gateway_timeout`) on a
/// generic 400/409/422 envelope. Judged at the
/// envelope it stopped the chain as a terminal
/// client error, where the in-stream twin books
/// 502/504 and a bare 502/504 fails over. Code
/// spellings only (plus the Bedrock model-not-ready
/// and gRPC deadline sentences): a spaced "server
/// error" in prose is not a typed verdict, and a
/// bare `service_unavailable` on its own 503
/// envelope keeps the generic verdict (wave 96).
/// Returns the status the verdict stands for: 504
/// for the timeout shapes, 502 for the rest.
pub fn transient_upstream_status(text: &str) -> Option<u16> {
    const TIMEOUT: &[&str] = &[
        "deadline exceeded",
        "deadline_exceeded",
        "deadline-exceeded",
        "deadline.exceeded",
        "deadlineexceeded",
        "timeout error",
        "timeout_error",
        "timeout-error",
        "timeout.error",
        "timeouterror",
        "gateway timeout",
        "gateway_timeout",
        "gateway-timeout",
        "gateway.timeout",
        "gatewaytimeout",
        "upstream timeout",
        "upstream_timeout",
        "upstream-timeout",
        "upstream.timeout",
        "upstreamtimeout",
        "request timeout",
        "request_timeout",
        "request-timeout",
        "request.timeout",
        "requesttimeout",
        "connection timeout",
        "connection_timeout",
        "connection-timeout",
        "connection.timeout",
        "connectiontimeout",
        "network timeout",
        "network_timeout",
        "network-timeout",
        "network.timeout",
        "networktimeout",
        "connect timeout",
        "connect_timeout",
        "connect-timeout",
        "connect.timeout",
        "connecttimeout",
        "read timeout",
        "read_timeout",
        "read-timeout",
        "read.timeout",
        "readtimeout",
        // Wave 118 batch A: Bedrock's model-timeout
        // verdict is the timeout shape.
        "model timeout",
        "model_timeout",
        "model-timeout",
        "model.timeout",
        "modeltimeout",
        "model timeout exception",
        "model_timeout_exception",
        "model-timeout-exception",
        "model.timeout.exception",
        "modeltimeoutexception",
        // Wave 119 batch A: the timed-out spelling
        // (Cloudflare `connection_timed_out`, a
        // stated "request timed out") and the
        // pool/write timeout shapes are the timeout
        // verdict their `*_timeout` twins state.
        "timed out",
        "timed_out",
        "timed-out",
        "timed.out",
        "timedout",
        "pool timeout",
        "pool_timeout",
        "pool-timeout",
        "pool.timeout",
        "pooltimeout",
        "write timeout",
        "write_timeout",
        "write-timeout",
        "write.timeout",
        "writetimeout",
        "etimedout",
        // Wave 121 batch A: the provider/inference/
        // generation/queue timeout forms (in-stream
        // already booked any `timeout` vocabulary as
        // 504; pre-stream they stopped the chain).
        "provider timeout",
        "provider_timeout",
        "provider-timeout",
        "provider.timeout",
        "providertimeout",
        "inference timeout",
        "inference_timeout",
        "inference-timeout",
        "inference.timeout",
        "inferencetimeout",
        "generation timeout",
        "generation_timeout",
        "generation-timeout",
        "generation.timeout",
        "generationtimeout",
        "queue timeout",
        "queue_timeout",
        "queue-timeout",
        "queue.timeout",
        "queuetimeout",
        // Wave 122 batch A: remaining *_timeout forms (in-stream already booked any timeout vocabulary as 504).
        "processing timeout",
        "processing_timeout",
        "processing-timeout",
        "processing.timeout",
        "processingtimeout",
        "response timeout",
        "response_timeout",
        "response-timeout",
        "response.timeout",
        "responsetimeout",
        "server timeout",
        "server_timeout",
        "server-timeout",
        "server.timeout",
        "servertimeout",
        "idle timeout",
        "idle_timeout",
        "idle-timeout",
        "idle.timeout",
        "idletimeout",
        "stream timeout",
        "stream_timeout",
        "stream-timeout",
        "stream.timeout",
        "streamtimeout",
        "queue wait timeout",
        "queue_wait_timeout",
        "queue-wait-timeout",
        "queue.wait.timeout",
        "queuewaittimeout",
        "wait timeout",
        "wait_timeout",
        "wait-timeout",
        "wait.timeout",
        "waittimeout",
        "admission timeout",
        "admission_timeout",
        "admission-timeout",
        "admission.timeout",
        "admissiontimeout",
        "scheduling timeout",
        "scheduling_timeout",
        "scheduling-timeout",
        "scheduling.timeout",
        "schedulingtimeout",
        "capacity timeout",
        "capacity_timeout",
        "capacity-timeout",
        "capacity.timeout",
        "capacitytimeout",
        "proxy timeout",
        "proxy_timeout",
        "proxy-timeout",
        "proxy.timeout",
        "proxytimeout",
        "first token timeout",
        "first_token_timeout",
        "first-token-timeout",
        "first.token.timeout",
        "firsttokentimeout",
        "ttft timeout",
        "ttft_timeout",
        "ttft-timeout",
        "ttft.timeout",
        // Wave 123 batch A: operation/execution/completion/socket/dns/tls/handshake timeout codes beside proxy_timeout.
        "operation timeout",
        "operation_timeout",
        "operation-timeout",
        "operation.timeout",
        "operationtimeout",
        "execution timeout",
        "execution_timeout",
        "execution-timeout",
        "execution.timeout",
        "executiontimeout",
        "completion timeout",
        "completion_timeout",
        "completion-timeout",
        "completion.timeout",
        "completiontimeout",
        "socket timeout",
        "socket_timeout",
        "socket-timeout",
        "socket.timeout",
        "sockettimeout",
        "dns timeout",
        "dns_timeout",
        "dns-timeout",
        "dns.timeout",
        "dnstimeout",
        "tls timeout",
        "tls_timeout",
        "tls-timeout",
        "tls.timeout",
        "tlstimeout",
        "ssl timeout",
        "ssl_timeout",
        "ssl-timeout",
        "ssl.timeout",
        "ssltimeout",
        "handshake timeout",
        "handshake_timeout",
        "handshake-timeout",
        "handshake.timeout",
        "handshaketimeout",
        "upstream timed out",
        "upstream_timed_out",
        "upstream-timed-out",
        "upstream.timed.out",
        "upstreamtimedout",
        "ttfttimeout",
        // Wave 126 batch A: the bare typed deadline /
        // timeout codes (in-stream books them 504 by
        // vocabulary substring; the detail twin
        // stopped terminal). Bounded by the detail
        // format's closing paren: bare `timeout`
        // stays prose in a message.
        "code: deadline)",
        "code: timeout)",
    ];
    const TRANSIENT: &[&str] = &[
        "model not ready",
        "model is not ready",
        "temporarily unavailable",
        "server_error",
        "server-error",
        "server.error",
        "servererror",
        "api_error",
        "api-error",
        "api.error",
        "apierror",
        "internal_error",
        "internal-error",
        "internal.error",
        "internalerror",
        "internal_server_error",
        "internal-server-error",
        "internal.server.error",
        "internalservererror",
        "upstream_error",
        "upstream-error",
        "upstream.error",
        "upstreamerror",
        "bad_gateway",
        "bad-gateway",
        "bad.gateway",
        "badgateway",
        "connection_error",
        "connection-error",
        "connection.error",
        "connectionerror",
        "network_error",
        "network-error",
        "network.error",
        "networkerror",
        "model_not_ready",
        "model-not-ready",
        "model.not.ready",
        "modelnotready",
        "service_unavailable",
        "service-unavailable",
        "service.unavailable",
        "serviceunavailable",
        "temporarily_unavailable",
        "temporarily-unavailable",
        "temporarily.unavailable",
        "temporarilyunavailable",
        "service_unavailable_exception",
        "service-unavailable-exception",
        "service.unavailable.exception",
        "serviceunavailableexception",
        "model_not_ready_exception",
        "model-not-ready-exception",
        "model.not.ready.exception",
        "modelnotreadyexception",
        "internal_server_exception",
        "internal-server-exception",
        "internal.server.exception",
        "internalserverexception",
        // Wave 118 batch A: the provider/model transient
        // error codes and the gRPC unimplemented/data-
        // loss verdicts book the candidate fault.
        "provider error",
        "provider_error",
        "provider-error",
        "provider.error",
        "providererror",
        "upstream provider error",
        "upstream_provider_error",
        "upstream-provider-error",
        "upstream.provider.error",
        "upstreamprovidererror",
        "provider returned error",
        "provider_returned_error",
        "provider-returned-error",
        "provider.returned.error",
        "providerreturnederror",
        "model error",
        "model_error",
        "model-error",
        "model.error",
        "modelerror",
        "model error exception",
        "model_error_exception",
        "model-error-exception",
        "model.error.exception",
        "modelerrorexception",
        "unimplemented",
        "data loss",
        "data_loss",
        "data-loss",
        "data.loss",
        "dataloss",
        // Wave 119 batch A: Bedrock's model-stream
        // error, the unknown-error code, Cloudflare
        // origin verdicts, and the connection-
        // reset/refused/closed transport shapes (with
        // their Node errno spellings) book the same
        // candidate fault as `connection_error`.
        "model stream error",
        "model_stream_error",
        "model-stream-error",
        "model.stream.error",
        "modelstreamerror",
        "unknown error",
        "unknown_error",
        "unknown-error",
        "unknown.error",
        "unknownerror",
        "web server is down",
        "web_server_is_down",
        "web-server-is-down",
        "web.server.is.down",
        "webserverisdown",
        "origin is unreachable",
        "origin_is_unreachable",
        "origin-is-unreachable",
        "origin.is.unreachable",
        "originisunreachable",
        "ssl handshake failed",
        "ssl_handshake_failed",
        "ssl-handshake-failed",
        "ssl.handshake.failed",
        "sslhandshakefailed",
        "origin dns error",
        "origin_dns_error",
        "origin-dns-error",
        "origin.dns.error",
        "origindnserror",
        "connection reset",
        "connection_reset",
        "connection-reset",
        "connection.reset",
        "connectionreset",
        "connection refused",
        "connection_refused",
        "connection-refused",
        "connection.refused",
        "connectionrefused",
        "connection closed",
        "connection_closed",
        "connection-closed",
        "connection.closed",
        "connectionclosed",
        "broken pipe",
        "broken_pipe",
        "broken-pipe",
        "broken.pipe",
        "brokenpipe",
        "server disconnected",
        "server_disconnected",
        "server-disconnected",
        "server.disconnected",
        "serverdisconnected",
        "connect error",
        "connect_error",
        "connect-error",
        "connect.error",
        "connecterror",
        "econnreset",
        "econnrefused",
        "econnaborted",
        "epipe",
        "ehostunreach",
        "enetunreach",
        // Wave 120 batch A: the model-loading
        // verdict (Hugging Face's loading estimate
        // states the wait beside it) books the same
        // candidate fault as `model_not_ready`.
        "model loading",
        "model_loading",
        "model-loading",
        "model.loading",
        "modelloading",
        "model is loading",
        "model_is_loading",
        "model-is-loading",
        "model.is.loading",
        "modelisloading",
        "model is currently loading",
        "model_is_currently_loading",
        "model-is-currently-loading",
        "model.is.currently.loading",
        "modeliscurrentlyloading",
        "currently loading model",
        "currently_loading_model",
        "currently-loading-model",
        "currently.loading.model",
        "currentlyloadingmodel",
        // Wave 121 batch A: the gateway/tls/ssl
        // error and connection/dns failure forms
        // beside `bad_gateway` / `ssl_handshake_
        // failed` / `connection_error`.
        "gateway error",
        "gateway_error",
        "gateway-error",
        "gateway.error",
        "gatewayerror",
        "tls error",
        "tls_error",
        "tls-error",
        "tls.error",
        "tlserror",
        "ssl error",
        "ssl_error",
        "ssl-error",
        "ssl.error",
        "sslerror",
        "connection failed",
        "connection_failed",
        "connection-failed",
        "connection.failed",
        "connectionfailed",
        "connect failed",
        "connect_failed",
        "connect-failed",
        "connect.failed",
        "connectfailed",
        "dns resolution failed",
        "dns_resolution_failed",
        "dns-resolution-failed",
        "dns.resolution.failed",
        "dnsresolutionfailed",
        "name resolution failed",
        "name_resolution_failed",
        "name-resolution-failed",
        "name.resolution.failed",
        "nameresolutionfailed",
        "upstream read error",
        "upstream_read_error",
        "upstream-read-error",
        "upstream.read.error",
        "upstreamreaderror",
        "stream interrupted",
        "stream_interrupted",
        "stream-interrupted",
        "stream.interrupted",
        "streaminterrupted",
        // Wave 122 batch A: connection/certificate/handshake/dns/network/proxy/gateway/upstream/stream/outage/unavailable/not-ready transient codes beside connection_error.
        "connection lost",
        "connection_lost",
        "connection-lost",
        "connection.lost",
        "connectionlost",
        "connection interrupted",
        "connection_interrupted",
        "connection-interrupted",
        "connection.interrupted",
        "connectioninterrupted",
        "reset by peer",
        "reset_by_peer",
        "reset-by-peer",
        "reset.by.peer",
        "resetbypeer",
        "host unreachable",
        "host_unreachable",
        "host-unreachable",
        "host.unreachable",
        "hostunreachable",
        "certificate error",
        "certificate_error",
        "certificate-error",
        "certificate.error",
        "certificateerror",
        "certificate expired",
        "certificate_expired",
        "certificate-expired",
        "certificate.expired",
        "certificateexpired",
        "handshake failed",
        "handshake_failed",
        "handshake-failed",
        "handshake.failed",
        "handshakefailed",
        "handshake error",
        "handshake_error",
        "handshake-error",
        "handshake.error",
        "handshakeerror",
        "tls handshake failed",
        "tls_handshake_failed",
        "tls-handshake-failed",
        "tls.handshake.failed",
        "tlshandshakefailed",
        "dns error",
        "dns_error",
        "dns-error",
        "dns.error",
        "dnserror",
        "dns failure",
        "dns_failure",
        "dns-failure",
        "dns.failure",
        "dnsfailure",
        "dns lookup failed",
        "dns_lookup_failed",
        "dns-lookup-failed",
        "dns.lookup.failed",
        "dnslookupfailed",
        "unknown host",
        "unknown_host",
        "unknown-host",
        "unknown.host",
        "unknownhost",
        "network unreachable",
        "network_unreachable",
        "network-unreachable",
        "network.unreachable",
        "networkunreachable",
        "network failure",
        "network_failure",
        "network-failure",
        "network.failure",
        "networkfailure",
        "proxy error",
        "proxy_error",
        "proxy-error",
        "proxy.error",
        "proxyerror",
        "gateway failure",
        "gateway_failure",
        "gateway-failure",
        "gateway.failure",
        "gatewayfailure",
        "upstream disconnected",
        "upstream_disconnected",
        "upstream-disconnected",
        "upstream.disconnected",
        "upstreamdisconnected",
        "upstream closed",
        "upstream_closed",
        "upstream-closed",
        "upstream.closed",
        "upstreamclosed",
        "upstream reset",
        "upstream_reset",
        "upstream-reset",
        "upstream.reset",
        "upstreamreset",
        "upstream refused",
        "upstream_refused",
        "upstream-refused",
        "upstream.refused",
        "upstreamrefused",
        "backend error",
        "backend_error",
        "backend-error",
        "backend.error",
        "backenderror",
        "upstream failure",
        "upstream_failure",
        "upstream-failure",
        "upstream.failure",
        "upstreamfailure",
        "stream closed",
        "stream_closed",
        "stream-closed",
        "stream.closed",
        "streamclosed",
        "unexpected eof",
        "unexpected_eof",
        "unexpected-eof",
        "unexpected.eof",
        "unexpectedeof",
        "service outage",
        "service_outage",
        "service-outage",
        "service.outage",
        "serviceoutage",
        "partial outage",
        "partial_outage",
        "partial-outage",
        "partial.outage",
        "partialoutage",
        "system down",
        "system_down",
        "system-down",
        "system.down",
        "systemdown",
        "down for maintenance",
        "down_for_maintenance",
        "down-for-maintenance",
        "down.for.maintenance",
        "downformaintenance",
        "resource unavailable",
        "resource_unavailable",
        "resource-unavailable",
        "resource.unavailable",
        "resourceunavailable",
        "deployment unavailable",
        "deployment_unavailable",
        "deployment-unavailable",
        "deployment.unavailable",
        "deploymentunavailable",
        "endpoint unavailable",
        "endpoint_unavailable",
        "endpoint-unavailable",
        "endpoint.unavailable",
        "endpointunavailable",
        "backend unavailable",
        "backend_unavailable",
        "backend-unavailable",
        "backend.unavailable",
        "backendunavailable",
        "service not ready",
        "service_not_ready",
        "service-not-ready",
        "service.not.ready",
        "servicenotready",
        "backend not ready",
        "backend_not_ready",
        "backend-not-ready",
        "backend.not.ready",
        "backendnotready",
        "deployment not ready",
        "deployment_not_ready",
        "deployment-not-ready",
        "deployment.not.ready",
        // Wave 123 batch A: *_down/*_failure/*_unavailable, socket/system, connection-aborted/dropped, unreachable/resolver/handshake/certificate transient codes.
        "server down",
        "server_down",
        "server-down",
        "server.down",
        "serverdown",
        "model down",
        "model_down",
        "model-down",
        "model.down",
        "modeldown",
        "model offline",
        "model_offline",
        "model-offline",
        "model.offline",
        "modeloffline",
        "deployment down",
        "deployment_down",
        "deployment-down",
        "deployment.down",
        "deploymentdown",
        "endpoint down",
        "endpoint_down",
        "endpoint-down",
        "endpoint.down",
        "endpointdown",
        "instance down",
        "instance_down",
        "instance-down",
        "instance.down",
        "instancedown",
        "replica down",
        "replica_down",
        "replica-down",
        "replica.down",
        "replicadown",
        "worker down",
        "worker_down",
        "worker-down",
        "worker.down",
        "workerdown",
        "node down",
        "node_down",
        "node-down",
        "node.down",
        "nodedown",
        "platform down",
        "platform_down",
        "platform-down",
        "platform.down",
        "platformdown",
        "proxy down",
        "proxy_down",
        "proxy-down",
        "proxy.down",
        "proxydown",
        "backend down",
        "backend_down",
        "backend-down",
        "backend.down",
        "backenddown",
        "downstream down",
        "downstream_down",
        "downstream-down",
        "downstream.down",
        "downstreamdown",
        "origin down",
        "origin_down",
        "origin-down",
        "origin.down",
        "origindown",
        "host down",
        "host_down",
        "host-down",
        "host.down",
        "hostdown",
        "cluster down",
        "cluster_down",
        "cluster-down",
        "cluster.down",
        "clusterdown",
        "shard down",
        "shard_down",
        "shard-down",
        "shard.down",
        "sharddown",
        "socket error",
        "socket_error",
        "socket-error",
        "socket.error",
        "socketerror",
        "server failure",
        "server_failure",
        "server-failure",
        "server.failure",
        "serverfailure",
        "provider failure",
        "provider_failure",
        "provider-failure",
        "provider.failure",
        "providerfailure",
        "backend failure",
        "backend_failure",
        "backend-failure",
        "backend.failure",
        "backendfailure",
        "service failure",
        "service_failure",
        "service-failure",
        "service.failure",
        "servicefailure",
        "system error",
        "system_error",
        "system-error",
        "system.error",
        "systemerror",
        "system failure",
        "system_failure",
        "system-failure",
        "system.failure",
        "systemfailure",
        "upstream not available",
        "upstream_not_available",
        "upstream-not-available",
        "upstream.not.available",
        "upstreamnotavailable",
        "connection aborted",
        "connection_aborted",
        "connection-aborted",
        "connection.aborted",
        "connectionaborted",
        "connection dropped",
        "connection_dropped",
        "connection-dropped",
        "connection.dropped",
        "connectiondropped",
        "connection terminated",
        "connection_terminated",
        "connection-terminated",
        "connection.terminated",
        "connectionterminated",
        "destination unreachable",
        "destination_unreachable",
        "destination-unreachable",
        "destination.unreachable",
        "destinationunreachable",
        "route unreachable",
        "route_unreachable",
        "route-unreachable",
        "route.unreachable",
        "routeunreachable",
        "resolver error",
        "resolver_error",
        "resolver-error",
        "resolver.error",
        "resolvererror",
        "handshake failure",
        "handshake_failure",
        "handshake-failure",
        "handshake.failure",
        "handshakefailure",
        "certificate invalid",
        "certificate_invalid",
        "certificate-invalid",
        "certificate.invalid",
        "certificateinvalid",
        "certificate untrusted",
        "certificate_untrusted",
        "certificate-untrusted",
        "certificate.untrusted",
        "certificateuntrusted",
        "temporary unavailable",
        "temporary_unavailable",
        "temporary-unavailable",
        "temporary.unavailable",
        "temporaryunavailable",
        "instance unavailable",
        "instance_unavailable",
        "instance-unavailable",
        "instance.unavailable",
        "instanceunavailable",
        "replica unavailable",
        "replica_unavailable",
        "replica-unavailable",
        "replica.unavailable",
        "replicaunavailable",
        "worker unavailable",
        "worker_unavailable",
        "worker-unavailable",
        "worker.unavailable",
        "workerunavailable",
        "node unavailable",
        "node_unavailable",
        "node-unavailable",
        "node.unavailable",
        "nodeunavailable",
        "server unavailable",
        "server_unavailable",
        "server-unavailable",
        "server.unavailable",
        "serverunavailable",
        "platform unavailable",
        "platform_unavailable",
        "platform-unavailable",
        "platform.unavailable",
        "platformunavailable",
        "gateway unavailable",
        "gateway_unavailable",
        "gateway-unavailable",
        "gateway.unavailable",
        "gatewayunavailable",
        "proxy unavailable",
        "proxy_unavailable",
        "proxy-unavailable",
        "proxy.unavailable",
        "proxyunavailable",
        "downstream unavailable",
        "downstream_unavailable",
        "downstream-unavailable",
        "downstream.unavailable",
        "downstreamunavailable",
        "origin unavailable",
        "origin_unavailable",
        "origin-unavailable",
        "origin.unavailable",
        "originunavailable",
        "host unavailable",
        "host_unavailable",
        "host-unavailable",
        "host.unavailable",
        "hostunavailable",
        "cluster unavailable",
        "cluster_unavailable",
        "cluster-unavailable",
        "cluster.unavailable",
        "clusterunavailable",
        "shard unavailable",
        "shard_unavailable",
        "shard-unavailable",
        "shard.unavailable",
        "shardunavailable",
        "deploymentnotready",
        // Wave 124 batch A: upstream-connection-error,
        // engine-dead, service-degraded, and
        // try-again-later stated no transient verdict;
        // the gRPC UNAVAILABLE / ABORTED typed names
        // stopped terminal pre-stream where in-stream
        // books 503 / the generic 502.
        "upstream connection error",
        "upstream_connection_error",
        "upstream-connection-error",
        "upstream.connection.error",
        "upstreamconnectionerror",
        "engine is dead",
        "engine dead",
        "engine_dead",
        "engine-dead",
        "engine.dead",
        "enginedead",
        "enginedeaderror",
        "service degraded",
        "service is degraded",
        "service_degraded",
        "service-degraded",
        "service.degraded",
        "servicedegraded",
        "try again later",
        "try_again_later",
        "try-again-later",
        "try.again.later",
        "tryagainlater",
        "code: unavailable",
        "code: aborted",
        // Wave 125 batch A: the remaining gRPC
        // transient typed names and Bedrock's
        // conflict verdict stopped terminal
        // pre-stream where in-stream books the
        // generic 502 candidate fault.
        // Bounded by the detail format's closing
        // paren: `code: unknown_model` and
        // `code: unknown_model_parameter` are the
        // dead-model / client-parameter verdicts,
        // not the bare gRPC UNKNOWN transient.
        "code: cancelled)",
        "code: canceled)",
        "code: internal)",
        "code: unknown)",
        "conflict exception",
        "conflict_exception",
        "conflict-exception",
        "conflict.exception",
        "conflictexception",
        // Wave 126 batch A: the exact HTTP reason
        // phrases of the internal_server_error /
        // bad_gateway typed codes above stated no
        // transient verdict as a message, so a 400
        // envelope stopped terminal where in-stream
        // books the generic 502.
        "internal server error",
        "bad gateway",
        // Wave 127 batch A: the network-error
        // sentence and service_error typed code
        // beside their connection-error /
        // server_error twins.
        "network error",
        "network_error",
        "service_error",
        "service-error",
        "service.error",
        "serviceerror",
        // Wave 128 batch A: the stream-error and
        // internal-failure typed codes beside
        // server_failure, the socket-hang-up and
        // service-interrupted forms beside
        // connection reset / stream interrupted,
        // and retry-later beside try again later.
        // (Spaced generic error prose stays
        // generic: the count path pins a bare
        // internal-error 500 unrecorded.)
        "stream_error",
        "internal_failure",
        "socket hang up",
        "service interrupted",
        "retry later",
        "retry_later",
        // Wave 129 batch A: try-again-shortly beside
        // retry later / try again later, and the
        // service-is-down sentence beside service
        // interrupted.
        "try again shortly",
        "service is down",
        // Wave 130 batch A: the something-went-
        // wrong / unexpected-
        // error sentences beside network error /
        // unknown error / internal server error
        // stated no verdict, so a 400 envelope
        // stopped terminal where the in-stream
        // twin books the generic 502 failover.
        "something went wrong",
        "unexpected error",
        "unhandled error",
        "fatal error",
        "critical error",
        "connection to upstream failed",
        "service_is_down",
        // Wave 131 batch A: the socket/connection-
        // closed, failed/could-not/unable/cannot-
        // connect-to-upstream, empty/invalid/
        // malformed upstream-response, and
        // server-encountered/internal-error-
        // occurred transient sentences beside
        // connection closed / connection to
        // upstream failed / internal server error.
        "socket closed",
        "socket_closed",
        "connection was closed",
        "failed to connect to upstream",
        "could not connect to upstream",
        "unable to connect to upstream",
        "cannot connect to upstream",
        "empty response from upstream",
        "invalid response from upstream",
        "malformed response from upstream",
        "empty upstream response",
        "invalid upstream response",
        "malformed upstream response",
        "server encountered an error",
        // Wave 132 batch A: the error-connecting-
        // to and failed/unable/could-not/cannot-
        // reach transient sentences (in-stream
        // 502, pre-stream terminal beside failed
        // to connect to upstream) and the
        // connection-to-server-failed form beside
        // connection to upstream failed.
        "error connecting to upstream",
        "error connecting to server",
        "error connecting to provider",
        "failed to reach upstream",
        "failed to reach server",
        "failed to reach provider",
        "unable to reach upstream",
        "could not reach upstream",
        "cannot reach upstream",
        "connection to server failed",
        // Wave 133 batch A: the network-
        // is-unreachable/down, failed/
        // could-not/cannot-resolve-host,
        // name-resolution-error, upstream/
        // provider-request-failed, request-
        // to-upstream-failed, and internal/
        // server-error transient sentences
        // (in-stream 502, pre-stream
        // terminal beside network error /
        // dns resolution failed / upstream
        // connection failed. Bare internal/
        // server error stays generic: a 500
        // stating it records nothing.
        "network is unreachable",
        "network is down",
        "network down",
        "failed to resolve host",
        "failed to resolve hostname",
        "could not resolve host",
        "cannot resolve host",
        "name resolution error",
        "upstream request failed",
        "provider request failed",
        "request to upstream failed",
        "upstream request error",
        "provider request error",
        // Wave 134 batch A: the service-is-
        // unavailable, server/system/api-is-
        // down, stream-disconnected,
        // connection-error, failed-to-
        // establish-connection, unable/could-
        // not/cannot-connect, server-closed-
        // the-connection, no-response-from-
        // upstream, and upstream/server-did-
        // not-respond transient sentences
        // (in-stream 502, pre-stream terminal
        // beside service unavailable / network
        // is down / stream interrupted /
        // connection closed / could not
        // connect to upstream).
        "service is unavailable",
        "service_is_unavailable",
        "server is down",
        "system is down",
        "api is down",
        "server_is_down",
        "stream disconnected",
        "stream_disconnected",
        "connection error",
        "failed to establish connection",
        "unable to connect",
        "could not connect",
        "cannot connect",
        "server closed the connection",
        "no response from upstream",
        "upstream did not respond",
        "server did not respond",
        "internal error occurred",
    ];
    let lower = text.to_ascii_lowercase();
    if TIMEOUT.iter().any(|needle| lower.contains(needle)) {
        Some(504)
    } else if TRANSIENT.iter().any(|needle| lower.contains(needle)) {
        Some(502)
    } else {
        None
    }
}

/// Auth verdict wording (wave 93 batch A): the typed/
/// text verdict a 401 states (`authentication_error`,
/// `invalid_api_key`, "invalid api key", "unauthorized").
/// Account-blocked and quota wording are separate
/// verdicts judged by their own helpers; content-filter
/// wording is judged before this by callers.
pub fn is_auth_wording(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "authentication",
        "invalid_api_key",
        "unauthenticated",
        "invalid api key",
        "incorrect api key",
        "api key invalid",
        "api_key_invalid",
        "invalid credential",
        "unauthorized",
        // Wave 107 batch A: the not-authorized and
        // expired-key spellings of the same verdict.
        "not authorized",
        "api key expired",
        "expired api key",
        "api_key_expired",
        // Wave 108 batch A: Google's invalid-key
        // sentence, the missing-key forms, the
        // x-api-key / api-token / access-token
        // spellings, the OAuth invalid-client code,
        // and the squashed typed token.
        "api key not valid",
        "not a valid api key",
        "invalid x-api-key",
        "no api key provided",
        "didn't provide an api key",
        "did not provide an api key",
        "no api key supplied",
        "missing api key",
        "api key is missing",
        "invalid api token",
        "api token invalid",
        "invalid access token",
        "access token expired",
        "invalid_client",
        "invalidapikey",
        // Wave 109 batch A: machine-code twins of the
        // spaced phrases above, and the authorization/
        // authentication-required sentences.
        "incorrect_api_key",
        "invalid_credentials",
        "invalid_credential",
        "missing_api_key",
        "api_key_missing",
        "expired_api_key",
        "invalid_access_token",
        "access_token_expired",
        "invalid_api_token",
        "api_token_invalid",
        "authorization failed",
        "authorization_failed",
        "authentication required",
        "api key is invalid",
        // Wave 111 batch A: hyphenated slug twins.
        "incorrect-api-key",
        "invalid-credentials",
        "invalid-credential",
        "missing-api-key",
        "api-key-missing",
        "expired-api-key",
        "api-key-expired",
        "invalid-access-token",
        "access-token-expired",
        "invalid-api-token",
        "api-token-invalid",
        "authorization-failed",
        "invalid-api-key",
        "api-key-invalid",
        // Wave 112 batch A: dotted slug twins.
        "incorrect.api.key",
        "invalid.credentials",
        "invalid.credential",
        "missing.api.key",
        "api.key.missing",
        "expired.api.key",
        "api.key.expired",
        "invalid.access.token",
        "access.token.expired",
        "invalid.api.token",
        "api.token.invalid",
        "authorization.failed",
        "invalid.api.key",
        "api.key.invalid",
        // Wave 113 batch A: squashed camelCase
        // typed tokens state the same auth verdict.
        "incorrectapikey",
        "invalidcredentials",
        "invalidcredential",
        "missingapikey",
        "apikeymissing",
        "expiredapikey",
        "apikeyexpired",
        "invalidaccesstoken",
        "accesstokenexpired",
        "invalidapitoken",
        "apitokeninvalid",
        "authorizationfailed",
        // Wave 114 batch A: `authorization_error`
        // beside `authentication_error` /
        // `authorization_failed`, the OAuth
        // `invalid_token`/`token_expired` pair
        // (code spellings only for the former:
        // a spaced "invalid token" is tokenizer
        // wording), and a revoked key beside the
        // expired-key forms.
        "authorization error",
        "authorization_error",
        "authorization-error",
        "authorization.error",
        "authorizationerror",
        "invalid_token",
        "invalid-token",
        "invalid.token",
        "invalidtoken",
        "token expired",
        "token_expired",
        "token-expired",
        "token.expired",
        "tokenexpired",
        "expired token",
        "expired_token",
        "expired-token",
        "expired.token",
        "expiredtoken",
        "api key revoked",
        "api_key_revoked",
        "api-key-revoked",
        "api.key.revoked",
        "apikeyrevoked",
        "apikeynotvalid",
        // Wave 115 batch A: Azure's invalid subscription
        // key, the wrong/bad/revoked/disabled key forms,
        // the reversed token forms beside
        // `invalid_token`, and the underscore twins of
        // "not authorized" / "api key not valid" state
        // the same dead-credential verdict.
        "invalid subscription key",
        "invalid_subscription_key",
        "invalid-subscription-key",
        "invalid.subscription.key",
        "invalidsubscriptionkey",
        "subscription key invalid",
        "subscription_key_invalid",
        "subscription-key-invalid",
        "subscription.key.invalid",
        "subscriptionkeyinvalid",
        "wrong api key",
        "wrong_api_key",
        "wrong-api-key",
        "wrong.api.key",
        "wrongapikey",
        "bad api key",
        "bad_api_key",
        "bad-api-key",
        "bad.api.key",
        "badapikey",
        "token invalid",
        "token_invalid",
        "token-invalid",
        "token.invalid",
        "tokeninvalid",
        "token revoked",
        "token_revoked",
        "token-revoked",
        "token.revoked",
        "tokenrevoked",
        "access token revoked",
        "access_token_revoked",
        "access-token-revoked",
        "access.token.revoked",
        "accesstokenrevoked",
        "invalid bearer token",
        "invalid_bearer_token",
        "invalid-bearer-token",
        "invalid.bearer.token",
        "invalidbearertoken",
        "bearer token invalid",
        "bearer_token_invalid",
        "bearer-token-invalid",
        "bearer.token.invalid",
        "bearertokeninvalid",
        "api key disabled",
        "api_key_disabled",
        "api-key-disabled",
        "api.key.disabled",
        "apikeydisabled",
        "api key blocked",
        "api_key_blocked",
        "api-key-blocked",
        "api.key.blocked",
        "apikeyblocked",
        "api key suspended",
        "api_key_suspended",
        "api-key-suspended",
        "api.key.suspended",
        "apikeysuspended",
        "api key not found",
        "api_key_not_found",
        "api-key-not-found",
        "api.key.not.found",
        "apikeynotfound",
        "not_authorized",
        "not-authorized",
        "not.authorized",
        "notauthorized",
        "api_key_not_valid",
        "api-key-not-valid",
        "api.key.not.valid",
        "auth error",
        "auth_error",
        "auth-error",
        "auth.error",
        "autherror",
        "auth failed",
        "auth_failed",
        "auth-failed",
        "auth.failed",
        "authfailed",
        "credentials expired",
        "credentials_expired",
        "credentials-expired",
        "credentials.expired",
        "credentialsexpired",
        "credential expired",
        "credential_expired",
        "credential-expired",
        "credential.expired",
        "credentialexpired",
        "invalid access key",
        "invalid_access_key",
        "invalid-access-key",
        "invalid.access.key",
        "invalidaccesskey",
        "access key invalid",
        "access_key_invalid",
        "access-key-invalid",
        "access.key.invalid",
        "accesskeyinvalid",
        "missing authorization",
        "missing_authorization",
        "missing-authorization",
        "missing.authorization",
        "missingauthorization",
        "authorization missing",
        "authorization_missing",
        "authorization-missing",
        "authorization.missing",
        "authorizationmissing",
        "invalid authorization",
        "invalid_authorization",
        "invalid-authorization",
        "invalid.authorization",
        "invalidauthorization",
        // Wave 116 batch A: standard typed codes
        // whose spaced twins already booked this
        // verdict read as a generic fault.
        "auth failure",
        "auth_failure",
        "auth-failure",
        "auth.failure",
        "authfailure",
        "login required",
        "login_required",
        "login-required",
        "login.required",
        "loginrequired",
        "missing credentials",
        "missing_credentials",
        "missing-credentials",
        "missing.credentials",
        "missingcredentials",
        "credentials missing",
        "credentials_missing",
        "credentials-missing",
        "credentials.missing",
        "credentialsmissing",
        "missing credential",
        "missing_credential",
        "missing-credential",
        "missing.credential",
        "missingcredential",
        "credential missing",
        "credential_missing",
        "credential-missing",
        "credential.missing",
        "credentialmissing",
        "no api key",
        "no_api_key",
        "no-api-key",
        "no.api.key",
        "noapikey",
        "api key required",
        "api_key_required",
        "api-key-required",
        "api.key.required",
        "apikeyrequired",
        "expired access token",
        "expired_access_token",
        "expired-access-token",
        "expired.access.token",
        "expiredaccesstoken",
        "revoked api key",
        "revoked_api_key",
        "revoked-api-key",
        "revoked.api.key",
        "revokedapikey",
        "disabled api key",
        "disabled_api_key",
        "disabled-api-key",
        "disabled.api.key",
        "disabledapikey",
        "suspended api key",
        "suspended_api_key",
        "suspended-api-key",
        "suspended.api.key",
        "suspendedapikey",
        "blocked api key",
        "blocked_api_key",
        "blocked-api-key",
        "blocked.api.key",
        "blockedapikey",
        // Wave 117 batch A: the Anthropic x-api-key
        // code, the OAuth invalid-grant code, and the
        // invalid refresh-token forms state the same
        // dead-credential verdict.
        "invalid x api key",
        "invalid_x_api_key",
        "invalid-x-api-key",
        "invalid.x.api.key",
        "invalidxapikey",
        "invalid grant",
        "invalid_grant",
        "invalid-grant",
        "invalid.grant",
        "invalidgrant",
        "invalid refresh token",
        "invalid_refresh_token",
        "invalid-refresh-token",
        "invalid.refresh.token",
        "invalidrefreshtoken",
        "refresh token invalid",
        "refresh_token_invalid",
        "refresh-token-invalid",
        "refresh.token.invalid",
        "refreshtokeninvalid",
        // Wave 118 batch A: the expired/invalid session
        // forms state the same dead-credential verdict
        // as the expired-token forms above.
        "session expired",
        "session_expired",
        "session-expired",
        "session.expired",
        "sessionexpired",
        "expired session",
        "expired_session",
        "expired-session",
        "expired.session",
        "expiredsession",
        "invalid session",
        "invalid_session",
        "invalid-session",
        "invalid.session",
        "invalidsession",
        "session invalid",
        "session_invalid",
        "session-invalid",
        "session.invalid",
        "sessioninvalid",
        // Wave 120 batch A: Slack's not-authed and
        // Meta's OAuth-exception dead-credential
        // verdicts beside `invalid_token`.
        "not authed",
        "not_authed",
        "not-authed",
        "not.authed",
        "notauthed",
        "oauth exception",
        "oauth_exception",
        "oauth-exception",
        "oauth.exception",
        "oauthexception",
        "invalid oauth token",
        "invalid_oauth_token",
        "invalid-oauth-token",
        "invalid.oauth.token",
        "invalidoauthtoken",
        "oauth token expired",
        "oauth_token_expired",
        "oauth-token-expired",
        "oauth.token.expired",
        "oauthtokenexpired",
        // Wave 121 batch A: the authorization-
        // required, login-expired, and bare key
        // revoked/disabled/expired forms beside
        // `authentication_required` / `session_
        // expired` / `api_key_revoked`.
        "authorization required",
        "authorization_required",
        "authorization-required",
        "authorization.required",
        "authorizationrequired",
        "login expired",
        "login_expired",
        "login-expired",
        "login.expired",
        "loginexpired",
        "key revoked",
        "key_revoked",
        "key-revoked",
        "key.revoked",
        "keyrevoked",
        "key disabled",
        "key_disabled",
        "key-disabled",
        "key.disabled",
        "keydisabled",
        "key expired",
        "key_expired",
        "key-expired",
        "key.expired",
        "keyexpired",
        // Wave 122 batch A: invalid-key/credential, not-authenticated, sign-in/session/password auth codes.
        "invalid_key",
        "invalid-key",
        "invalid.key",
        "invalidkey",
        "key invalid",
        "key_invalid",
        "key-invalid",
        "key.invalid",
        "keyinvalid",
        "credential invalid",
        "credential_invalid",
        "credential-invalid",
        "credential.invalid",
        "credentialinvalid",
        "credentials invalid",
        "credentials_invalid",
        "credentials-invalid",
        "credentials.invalid",
        "credentialsinvalid",
        "not authenticated",
        "not_authenticated",
        "not-authenticated",
        "not.authenticated",
        "notauthenticated",
        "sign in required",
        "sign_in_required",
        "sign-in-required",
        "sign.in.required",
        "signinrequired",
        "session revoked",
        "session_revoked",
        "session-revoked",
        "session.revoked",
        "sessionrevoked",
        "password expired",
        "password_expired",
        "password-expired",
        "password.expired",
        // Wave 123 batch A: invalid-signature, key/credential/token blocked/suspended/revoked, authorization/auth expired/revoked, login/sign-in failed, password-invalid/change/reset auth codes.
        "invalid signature",
        "invalid_signature",
        "invalid-signature",
        "invalid.signature",
        "invalidsignature",
        "signature invalid",
        "signature_invalid",
        "signature-invalid",
        "signature.invalid",
        "signatureinvalid",
        "key blocked",
        "key_blocked",
        "key-blocked",
        "key.blocked",
        "keyblocked",
        "key banned",
        "key_banned",
        "key-banned",
        "key.banned",
        "keybanned",
        "key locked",
        "key_locked",
        "key-locked",
        "key.locked",
        "keylocked",
        "key frozen",
        "key_frozen",
        "key-frozen",
        "key.frozen",
        "keyfrozen",
        "key inactive",
        "key_inactive",
        "key-inactive",
        "key.inactive",
        "keyinactive",
        "key terminated",
        "key_terminated",
        "key-terminated",
        "key.terminated",
        "keyterminated",
        "credential blocked",
        "credential_blocked",
        "credential-blocked",
        "credential.blocked",
        "credentialblocked",
        "credential suspended",
        "credential_suspended",
        "credential-suspended",
        "credential.suspended",
        "credentialsuspended",
        "credential disabled",
        "credential_disabled",
        "credential-disabled",
        "credential.disabled",
        "credentialdisabled",
        "credential revoked",
        "credential_revoked",
        "credential-revoked",
        "credential.revoked",
        "credentialrevoked",
        "credentials blocked",
        "credentials_blocked",
        "credentials-blocked",
        "credentials.blocked",
        "credentialsblocked",
        "credentials suspended",
        "credentials_suspended",
        "credentials-suspended",
        "credentials.suspended",
        "credentialssuspended",
        "credentials disabled",
        "credentials_disabled",
        "credentials-disabled",
        "credentials.disabled",
        "credentialsdisabled",
        "credentials revoked",
        "credentials_revoked",
        "credentials-revoked",
        "credentials.revoked",
        "credentialsrevoked",
        "token blocked",
        "token_blocked",
        "token-blocked",
        "token.blocked",
        "tokenblocked",
        "token suspended",
        "token_suspended",
        "token-suspended",
        "token.suspended",
        "tokensuspended",
        "token disabled",
        "token_disabled",
        "token-disabled",
        "token.disabled",
        "tokendisabled",
        "token inactive",
        "token_inactive",
        "token-inactive",
        "token.inactive",
        "tokeninactive",
        "authorization expired",
        "authorization_expired",
        "authorization-expired",
        "authorization.expired",
        "authorizationexpired",
        "authorization revoked",
        "authorization_revoked",
        "authorization-revoked",
        "authorization.revoked",
        "authorizationrevoked",
        "authorization invalid",
        "authorization_invalid",
        "authorization-invalid",
        "authorization.invalid",
        "authorizationinvalid",
        "auth expired",
        "auth_expired",
        "auth-expired",
        "auth.expired",
        "authexpired",
        "auth revoked",
        "auth_revoked",
        "auth-revoked",
        "auth.revoked",
        "authrevoked",
        "auth invalid",
        "auth_invalid",
        "auth-invalid",
        "auth.invalid",
        "authinvalid",
        "auth blocked",
        "auth_blocked",
        "auth-blocked",
        "auth.blocked",
        "authblocked",
        "login blocked",
        "login_blocked",
        "login-blocked",
        "login.blocked",
        "loginblocked",
        "login suspended",
        "login_suspended",
        "login-suspended",
        "login.suspended",
        "loginsuspended",
        "login disabled",
        "login_disabled",
        "login-disabled",
        "login.disabled",
        "logindisabled",
        "login failed",
        "login_failed",
        "login-failed",
        "login.failed",
        "loginfailed",
        "sign in failed",
        "sign_in_failed",
        "sign-in-failed",
        "sign.in.failed",
        "signinfailed",
        "signin failed",
        "signin_failed",
        "signin-failed",
        "signin.failed",
        "signin required",
        "signin_required",
        "signin-required",
        "signin.required",
        "sign in blocked",
        "sign_in_blocked",
        "sign-in-blocked",
        "sign.in.blocked",
        "signinblocked",
        "password invalid",
        "password_invalid",
        "password-invalid",
        "password.invalid",
        "passwordinvalid",
        "password incorrect",
        "password_incorrect",
        "password-incorrect",
        "password.incorrect",
        "passwordincorrect",
        "password mismatch",
        "password_mismatch",
        "password-mismatch",
        "password.mismatch",
        "passwordmismatch",
        "password change required",
        "password_change_required",
        "password-change-required",
        "password.change.required",
        "passwordchangerequired",
        "password reset required",
        "password_reset_required",
        "password-reset-required",
        "password.reset.required",
        "passwordresetrequired",
        "passwordexpired",
        // Wave 124 batch A: the api-key-has-expired and
        // use-a-valid-api-key message spellings stated
        // no auth verdict in any layer.
        "api key has expired",
        "key has expired",
        "use a valid api key",
        "provide a valid api key",
        "valid api key is required",
        "valid api key required",
        // Wave 126 batch A: the has/have-expired
        // sentences of the token/credentials expired
        // verdicts (the intervening has/have defeated
        // the typed-code needles), stated only as the
        // message they stopped terminal and no key
        // rotated.
        "token has expired",
        "credentials have expired",
        "credential has expired",
        "session has expired",
        // Wave 127 batch A: is-invalid / has-been-
        // revoked / signature-expired sentences,
        // the British unauthorised spelling, and
        // the bare auth typed code beside their
        // invalid-api-key / api-key-revoked /
        // unauthorized / authentication twins.
        "key is invalid",
        "token is invalid",
        "credential is invalid",
        "key has been revoked",
        "token has been revoked",
        "credential has been revoked",
        "signature expired",
        "signature has expired",
        "unauthorised",
        "code: auth)",
        // Wave 128 batch A: the bad/unknown/
        // unrecognized/incorrect credential
        // sentences and codes beside invalid
        // credentials / wrong api key (stated only
        // as the message or code they stopped
        // terminal and no key rotated), the
        // missing-token and deactivated-key forms
        // beside missing api key / key disabled,
        // and the log-in sentences beside login
        // required.
        "bad credentials",
        "bad_credentials",
        "wrong credentials",
        "credentials are invalid",
        "api key incorrect",
        "api_key_incorrect",
        "key incorrect",
        "token incorrect",
        "unknown api key",
        "unknown_api_key",
        "unrecognized api key",
        "unrecognised api key",
        "key not recognized",
        "key not recognised",
        "key_not_recognized",
        "key unrecognized",
        "api key unrecognized",
        "unknown token",
        "unknown_token",
        "unrecognized token",
        "unrecognised token",
        "api key missing",
        "missing token",
        "missing_token",
        "token missing",
        "no token provided",
        "bad token",
        "bad_token",
        "invalid token",
        "revoked token",
        "revoked_token",
        "invalid password",
        "wrong password",
        "invalid login",
        "key deactivated",
        "key_deactivated",
        "key is deactivated",
        "token deactivated",
        "please log in",
        "please login",
        "log in required",
        // Wave 129 batch A: the failed-to-
        // authenticate, api-key-not-provided,
        // signature-verification-failed,
        // credentials-not-found / unknown-
        // credentials, hyphenated invalid-api-key,
        // and malformed-token sentences beside
        // authentication failed / no api key
        // provided / unknown api key / invalid
        // token (a 400 envelope stopped terminal,
        // no key rotated).
        "failed to authenticate",
        "api key not provided",
        "api_key_not_provided",
        "signature verification failed",
        "credentials not found",
        "unknown credentials",
        "unrecognized credentials",
        "unrecognised credentials",
        "invalid api-key",
        "malformed token",
        "token malformed",
        // Wave 130 batch A: the reversed invalid-
        // key form beside key invalid / invalid
        // api key, and the signature-mismatch /
        // hmac forms beside signature
        // verification failed, stated no verdict,
        // so a 400 envelope stopped terminal and
        // no key rotated.
        "invalid key",
        "signature mismatch",
        "signature does not match",
        "hmac verification failed",
        "hmac mismatch",
        "malformed_token",
        // Wave 131 batch A: the auth-required,
        // expired-credentials, key/token-not-
        // valid, api-key/token/key-is-expired,
        // and invalid-auth forms beside
        // authentication required / credentials
        // expired / api key not valid / api key
        // expired stated no verdict, so a 400
        // envelope stopped terminal and no key
        // rotated.
        "auth required",
        "auth_required",
        "auth is required",
        "expired credentials",
        "expired_credentials",
        "credentials are expired",
        "key not valid",
        "key_not_valid",
        "token not valid",
        "key is not valid",
        "token is not valid",
        "api key is expired",
        "token is expired",
        "key is expired",
        // Wave 132 batch A: the missing-bearer
        // form (the detail scrub states it
        // "missing bearer <redacted>", so the
        // bounded needle is the unscrubbed head)
        // and the authorization/auth-header
        // missing/invalid forms beside bearer
        // token missing / missing authorization
        // stated no verdict, so a 400 envelope
        // stopped terminal and no key rotated.
        "missing bearer",
        "authorization header missing",
        "authorization header is missing",
        "authorization header invalid",
        "auth header missing",
        "auth header invalid",
        "missing auth header",
        // Wave 133 batch A: the invalid-
        // apikey / apikey-invalid / invalid-
        // api_key spellings beside invalid
        // api key, the api-key-is-required,
        // auth/access-token-required,
        // credentials-required, login-is-
        // required, and sign-in/signin-
        // required forms beside api key
        // required / login required, and
        // not authorised beside not
        // authorized stated no verdict, so
        // a 400 envelope stopped terminal
        // and no key rotated.
        "invalid apikey",
        "invalid_apikey",
        "apikey invalid",
        "apikey is invalid",
        "invalid api_key",
        "api key is required",
        "auth token required",
        "access token required",
        "credentials required",
        "login is required",
        "sign-in required",
        "not authorised",
        "not_authorised",
        // Wave 133 batch A: the detail scrub
        // states "api key is required" as
        // "api key is [redacted]" (the value
        // after the label), so the scrubbed
        // form is the bounded needle the
        // pre-stream/config readers judge,
        // as missing bearer states its head.
        "api key is [redacted]",
        // Wave 134 batch A: the api-key/key/
        // token-was-revoked and expired-key
        // auth forms beside api key has been
        // revoked / expired token.
        "api key was revoked",
        "key was revoked",
        "token was revoked",
        "api_key_was_revoked",
        "expired key",
        "expired_key",
        "invalid auth",
    ];
    let lower = text.to_ascii_lowercase();
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// Permission verdict wording (wave 93 batch A): the
/// typed/text verdict a 403 states (`permission_error`,
/// `permission_denied`). Narrow phrase shapes only.
pub fn is_permission_wording(text: &str) -> bool {
    // Wave 105 batch A: the access-denied spelling of
    // the same verdict (`access_denied` /
    // `AccessDeniedException` stated only as the
    // code/type read as a generic fault).
    const NEEDLES: &[&str] = &[
        "permission_error",
        "permission_denied",
        "permission denied",
        "access denied",
        "access_denied",
        "accessdenied",
        // Wave 108 batch A: squashed typed token.
        "permissiondenied",
        // Wave 111 batch A: hyphenated slug twins.
        "permission-error",
        "permission-denied",
        "access-denied",
        // Wave 112 batch A: dotted slug twins.
        "permission.error",
        "permission.denied",
        "access.denied",
        // Wave 113 batch A: the squashed class-name
        // token states the same permission verdict.
        // Wave 114 batch A: the insufficient-
        // permissions and forbidden-error forms
        // beside `permission_denied` (bare
        // "forbidden" stays prose, not a needle).
        "insufficient permissions",
        "insufficient_permissions",
        "insufficient-permissions",
        "insufficient.permissions",
        "insufficientpermissions",
        "insufficient permission",
        "insufficient_permission",
        "insufficient-permission",
        "insufficient.permission",
        "insufficientpermission",
        "forbidden error",
        "forbidden_error",
        "forbidden-error",
        "forbidden.error",
        "forbiddenerror",
        "permissionerror",
        // Wave 115 batch A: the OAuth insufficient-scope
        // and forbidden-access forms beside
        // `permission_denied` (in-stream already booked
        // the forbidden forms as 403).
        "insufficient scope",
        "insufficient_scope",
        "insufficient-scope",
        "insufficient.scope",
        "insufficientscope",
        "not permitted",
        "not_permitted",
        "not-permitted",
        "not.permitted",
        "notpermitted",
        "access forbidden",
        "access_forbidden",
        "access-forbidden",
        "access.forbidden",
        "accessforbidden",
        "forbidden access",
        "forbidden_access",
        "forbidden-access",
        "forbidden.access",
        "forbiddenaccess",
        // Wave 116 batch A: standard typed codes
        // whose spaced twins already booked this
        // verdict read as a generic fault.
        "permission required",
        "permission_required",
        "permission-required",
        "permission.required",
        "permissionrequired",
        "authorization denied",
        "authorization_denied",
        "authorization-denied",
        "authorization.denied",
        "authorizationdenied",
        "no access to model",
        "no_access_to_model",
        "no-access-to-model",
        "no.access.to.model",
        "noaccesstomodel",
        // Wave 117 batch A: the model-not-allowed,
        // insufficient-privileges, and region/location
        // not-supported forms state the same permission
        // verdict (another chain member may serve).
        "model not allowed",
        "model_not_allowed",
        "model-not-allowed",
        "model.not.allowed",
        "modelnotallowed",
        "insufficient privileges",
        "insufficient_privileges",
        "insufficient-privileges",
        "insufficient.privileges",
        "insufficientprivileges",
        "unsupported region",
        "unsupported_region",
        "unsupported-region",
        "unsupported.region",
        "unsupportedregion",
        "unsupported country",
        "unsupported_country",
        "unsupported-country",
        "unsupported.country",
        "unsupportedcountry",
        "region not supported",
        "region_not_supported",
        "region-not-supported",
        "region.not.supported",
        "regionnotsupported",
        "country not supported",
        "country_not_supported",
        "country-not-supported",
        "country.not.supported",
        "countrynotsupported",
        "not allowed to access",
        "location is not supported",
        "user location is not supported",
        "not supported in your region",
        "not supported in your country",
        "not available in your region",
        "not available in your country",
        // Wave 118 batch A: Google's API-key-service-
        // blocked code, the model-access-denied /
        // access-not-granted forms, and the IP/region/
        // country/location block forms state the same
        // permission verdict (another chain member may
        // serve).
        "api key service blocked",
        "api_key_service_blocked",
        "api-key-service-blocked",
        "api.key.service.blocked",
        "apikeyserviceblocked",
        "model access denied",
        "model_access_denied",
        "model-access-denied",
        "model.access.denied",
        "modelaccessdenied",
        "access not granted",
        "access_not_granted",
        "access-not-granted",
        "access.not.granted",
        "accessnotgranted",
        "ip not allowed",
        "ip_not_allowed",
        "ip-not-allowed",
        "ip.not.allowed",
        "ipnotallowed",
        "ip blocked",
        "ip_blocked",
        "ip-blocked",
        "ip.blocked",
        "ipblocked",
        "ip address blocked",
        "ip_address_blocked",
        "ip-address-blocked",
        "ip.address.blocked",
        "ipaddressblocked",
        "region blocked",
        "region_blocked",
        "region-blocked",
        "region.blocked",
        "regionblocked",
        "country blocked",
        "country_blocked",
        "country-blocked",
        "country.blocked",
        "countryblocked",
        "geo blocked",
        "geo_blocked",
        "geo-blocked",
        "geo.blocked",
        "geoblocked",
        "unsupported location",
        "unsupported_location",
        "unsupported-location",
        "unsupported.location",
        "unsupportedlocation",
        "location not supported",
        "location_not_supported",
        "location-not-supported",
        "location.not.supported",
        "locationnotsupported",
        "region restricted",
        "region_restricted",
        "region-restricted",
        "region.restricted",
        "regionrestricted",
        "country restricted",
        "country_restricted",
        "country-restricted",
        "country.restricted",
        "countryrestricted",
        // Wave 119 batch A: Google's remaining
        // API-key restriction reasons beside
        // `api_key_service_blocked`, the
        // service/API-not-enabled project state,
        // the gated-model permission verdict, and
        // the user-location code spelling state the
        // same permission fault.
        "api key http referrer blocked",
        "api_key_http_referrer_blocked",
        "api-key-http-referrer-blocked",
        "api.key.http.referrer.blocked",
        "apikeyhttpreferrerblocked",
        "api key android app blocked",
        "api_key_android_app_blocked",
        "api-key-android-app-blocked",
        "api.key.android.app.blocked",
        "apikeyandroidappblocked",
        "api key ios app blocked",
        "api_key_ios_app_blocked",
        "api-key-ios-app-blocked",
        "api.key.ios.app.blocked",
        "apikeyiosappblocked",
        "service disabled",
        "service_disabled",
        "service-disabled",
        "service.disabled",
        "servicedisabled",
        "api disabled",
        "api_disabled",
        "api-disabled",
        "api.disabled",
        "apidisabled",
        "service not enabled",
        "service_not_enabled",
        "service-not-enabled",
        "service.not.enabled",
        "servicenotenabled",
        "api not enabled",
        "api_not_enabled",
        "api-not-enabled",
        "api.not.enabled",
        "apinotenabled",
        "gated repo",
        "gated_repo",
        "gated-repo",
        "gated.repo",
        "gatedrepo",
        "gated model",
        "gated_model",
        "gated-model",
        "gated.model",
        "gatedmodel",
        "user location not supported",
        "user_location_not_supported",
        "user-location-not-supported",
        "user.location.not.supported",
        "userlocationnotsupported",
        // Wave 120 batch A: the insufficient-access
        // and singular insufficient-privilege forms
        // beside `insufficient_privileges`.
        "insufficient access",
        "insufficient_access",
        "insufficient-access",
        "insufficient.access",
        "insufficientaccess",
        "insufficient privilege",
        "insufficient_privilege",
        "insufficient-privilege",
        "insufficient.privilege",
        "insufficientprivilege",
        // Wave 121 batch A: HubSpot/Slack missing-
        // scope, Firebase operation-not-allowed,
        // access-revoked, geo-restricted, and model-
        // forbidden forms beside `insufficient_scope`
        // / `geo_blocked` / `access_forbidden`
        // (in-stream already booked `model_forbidden`
        // as 403 via the forbidden substring).
        "missing scopes",
        "missing_scopes",
        "missing-scopes",
        "missing.scopes",
        "missingscopes",
        "missing scope",
        "missing_scope",
        "missing-scope",
        "missing.scope",
        "missingscope",
        "operation not allowed",
        "operation_not_allowed",
        "operation-not-allowed",
        "operation.not.allowed",
        "operationnotallowed",
        "access revoked",
        "access_revoked",
        "access-revoked",
        "access.revoked",
        "accessrevoked",
        "geo restricted",
        "geo_restricted",
        "geo-restricted",
        "geo.restricted",
        "georestricted",
        "model forbidden",
        "model_forbidden",
        "model-forbidden",
        "model.forbidden",
        "modelforbidden",
        // Wave 122 batch A: location/IP/allowlist/access/operation and verification permission codes.
        "location restricted",
        "location_restricted",
        "location-restricted",
        "location.restricted",
        "locationrestricted",
        "ip restricted",
        "ip_restricted",
        "ip-restricted",
        "ip.restricted",
        "iprestricted",
        "ip_denied",
        "ip-denied",
        "ip.denied",
        "ipdenied",
        "allowlist denied",
        "allowlist_denied",
        "allowlist-denied",
        "allowlist.denied",
        "allowlistdenied",
        "not in allowlist",
        "not_in_allowlist",
        "not-in-allowlist",
        "not.in.allowlist",
        "notinallowlist",
        "access blocked",
        "access_blocked",
        "access-blocked",
        "access.blocked",
        "accessblocked",
        "operation denied",
        "operation_denied",
        "operation-denied",
        "operation.denied",
        "operationdenied",
        "action not allowed",
        "action_not_allowed",
        "action-not-allowed",
        "action.not.allowed",
        "actionnotallowed",
        "email not verified",
        "email_not_verified",
        "email-not-verified",
        "email.not.verified",
        "emailnotverified",
        "verification required",
        "verification_required",
        "verification-required",
        "verification.required",
        "verificationrequired",
        "account verification required",
        "account_verification_required",
        "account-verification-required",
        "account.verification.required",
        "accountverificationrequired",
        "kyc required",
        "kyc_required",
        "kyc-required",
        "kyc.required",
        // Wave 123 batch A: phone/email-unverified, ip-banned/not-allowlisted, scope/role/admin/mfa/captcha required, bot/fraud/abuse, location/region permission codes.
        "phone not verified",
        "phone_not_verified",
        "phone-not-verified",
        "phone.not.verified",
        "phonenotverified",
        "phone unverified",
        "phone_unverified",
        "phone-unverified",
        "phone.unverified",
        "phoneunverified",
        "email unverified",
        "email_unverified",
        "email-unverified",
        "email.unverified",
        "emailunverified",
        "ip banned",
        "ip_banned",
        "ip-banned",
        "ip.banned",
        "ipbanned",
        "ip not whitelisted",
        "ip_not_whitelisted",
        "ip-not-whitelisted",
        "ip.not.whitelisted",
        "ipnotwhitelisted",
        "ip not allowlisted",
        "ip_not_allowlisted",
        "ip-not-allowlisted",
        "ip.not.allowlisted",
        "ipnotallowlisted",
        "not allowlisted",
        "not_allowlisted",
        "not-allowlisted",
        "not.allowlisted",
        "notallowlisted",
        "not whitelisted",
        "not_whitelisted",
        "not-whitelisted",
        "not.whitelisted",
        "notwhitelisted",
        "allowlist required",
        "allowlist_required",
        "allowlist-required",
        "allowlist.required",
        "allowlistrequired",
        "whitelist required",
        "whitelist_required",
        "whitelist-required",
        "whitelist.required",
        "whitelistrequired",
        "scope required",
        "scope_required",
        "scope-required",
        "scope.required",
        "scoperequired",
        "role required",
        "role_required",
        "role-required",
        "role.required",
        "rolerequired",
        "admin required",
        "admin_required",
        "admin-required",
        "admin.required",
        "adminrequired",
        "mfa required",
        "mfa_required",
        "mfa-required",
        "mfa.required",
        "mfarequired",
        "two factor required",
        "two_factor_required",
        "two-factor-required",
        "two.factor.required",
        "twofactorrequired",
        "otp required",
        "otp_required",
        "otp-required",
        "otp.required",
        "otprequired",
        "verification pending",
        "verification_pending",
        "verification-pending",
        "verification.pending",
        "verificationpending",
        "captcha required",
        "captcha_required",
        "captcha-required",
        "captcha.required",
        "captcharequired",
        "challenge required",
        "challenge_required",
        "challenge-required",
        "challenge.required",
        "challengerequired",
        "bot detected",
        "bot_detected",
        "bot-detected",
        "bot.detected",
        "botdetected",
        "suspicious activity",
        "suspicious_activity",
        "suspicious-activity",
        "suspicious.activity",
        "suspiciousactivity",
        "fraud detected",
        "fraud_detected",
        "fraud-detected",
        "fraud.detected",
        "frauddetected",
        "abuse detected",
        "abuse_detected",
        "abuse-detected",
        "abuse.detected",
        "abusedetected",
        "terms violation",
        "terms_violation",
        "terms-violation",
        "terms.violation",
        "termsviolation",
        "tos violation",
        "tos_violation",
        "tos-violation",
        "tos.violation",
        "tosviolation",
        "acceptable use violation",
        "acceptable_use_violation",
        "acceptable-use-violation",
        "acceptable.use.violation",
        "acceptableuseviolation",
        "location blocked",
        "location_blocked",
        "location-blocked",
        "location.blocked",
        "locationblocked",
        "not available in region",
        "not_available_in_region",
        "not-available-in-region",
        "not.available.in.region",
        "notavailableinregion",
        "not available in country",
        "not_available_in_country",
        "not-available-in-country",
        "not.available.in.country",
        "notavailableincountry",
        "region unsupported",
        "region_unsupported",
        "region-unsupported",
        "region.unsupported",
        "regionunsupported",
        "country unsupported",
        "country_unsupported",
        "country-unsupported",
        "country.unsupported",
        "countryunsupported",
        "auth denied",
        "auth_denied",
        "auth-denied",
        "auth.denied",
        "authdenied",
        "kycrequired",
        // Wave 126 batch A: the bare typed permission
        // / forbidden codes (in-stream books them 403
        // by vocabulary substring; the detail twin
        // stopped terminal). Bounded by the detail
        // format's closing paren: bare `forbidden`
        // stays prose in a message.
        "code: permission)",
        "code: forbidden)",
        // Wave 127 batch A: lacks/no-permission
        // sentences beside permission denied.
        "lacks permission",
        "lack permission",
        "no permission",
        "does not have permission",
        "doesn't have permission",
        "not have permission",
        // Wave 128 batch A: the ip-address and
        // model-access permission sentences beside
        // ip not allowed / model access denied.
        "ip address not allowed",
        "ip address denied",
        "no access to this model",
        "access to this model denied",
        "model access not allowed",
        "operation forbidden",
        // Wave 129 batch A: the not-available-on-
        // your-plan / plan-does-not-include,
        // access-to-model-denied, missing-
        // permission, scope-not-granted, feature-
        // not-enabled / not-enabled-for-your-
        // account, and beta-access-required
        // sentences beside model access not
        // allowed / insufficient permissions (a
        // 400 envelope stopped terminal; siblings
        // on the same plan re-burned).
        "not available on your plan",
        "not available on this plan",
        "plan does not include",
        "access to model denied",
        "access to this model denied",
        "access to the model denied",
        "missing permission",
        "scope not granted",
        "insufficient scope",
        "feature not enabled",
        "not enabled for your account",
        "beta access required",
        "not available for your account",
        // Wave 130 batch A: the not-on-the-
        // allowlist form beside allowlist
        // required, the account/organization-
        // not-verified forms beside verification
        // required, and the is-denied forms
        // beside access denied / permission
        // denied stated no verdict.
        "not on the allowlist",
        "account not verified",
        "organization not verified",
        "organisation not verified",
        "access is denied",
        "permission is denied",
        "not available for this account",
        // Wave 131 batch A: the access-not-allowed,
        // requires/permission-is-required, and
        // not-enabled-on-your-account forms beside
        // not allowed to access / permission
        // required / not enabled for your account.
        "access not allowed",
        "access_not_allowed",
        "access is not allowed",
        "requires permission",
        "permission is required",
        // Wave 132 batch A: the permissions-
        // denied and permission/access-was/has-
        // been-denied forms beside permission
        // denied / access is denied stated no
        // verdict, so a 400 envelope stopped
        // terminal and no key rotated.
        "permissions denied",
        "permission was denied",
        "access was denied",
        "access has been denied",
        "permission has been denied",
        // Wave 133 batch A: the request/
        // action-forbidden and request/
        // action/operation/access-is-
        // forbidden forms beside access
        // forbidden, the permissions-are-
        // required form beside permission
        // required, the action/operation/
        // request/access-not-permitted
        // forms beside access not allowed,
        // request not allowed beside
        // operation not allowed, and the
        // ip-is/has-been-blocked and ip-
        // banned forms beside ip blocked
        // stated no verdict, so a 400
        // envelope stopped terminal.
        "request forbidden",
        "action forbidden",
        "request is forbidden",
        "action is forbidden",
        "operation is forbidden",
        "access is forbidden",
        "permissions are required",
        "action not permitted",
        "operation not permitted",
        "request not permitted",
        "access not permitted",
        "request not allowed",
        "request_not_allowed",
        "ip is blocked",
        "ip has been blocked",
        "ip address has been blocked",
        "ip is banned",
        // Wave 134 batch A: the does-not-have-
        // access, not-available-in-this-
        // region, ip-address-is-blocked/
        // banned and ip-address-banned, email-
        // is-not-verified, verification-is-
        // required, requires-verification,
        // permissions-required, and account-
        // is-not-verified permission forms
        // beside no access to model / not
        // available in your region / ip
        // blocked / email not verified /
        // verification required / permission
        // required / account not verified.
        "does not have access",
        "do not have access",
        "does_not_have_access",
        "not available in this region",
        "ip address is blocked",
        "ip_address_is_blocked",
        "ip address banned",
        "ip address is banned",
        "email is not verified",
        "email_is_not_verified",
        "verification is required",
        "verification_is_required",
        "requires verification",
        "permissions required",
        "permissions_required",
        "account is not verified",
        "not enabled on your account",
    ];
    let lower = text.to_ascii_lowercase();
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// Auth/permission verdict stated on a pacing (429)
/// envelope (wave 106 batch A): the upstream stated
/// the credential fault in words, so the tried key
/// retires on the auth scale exactly as a typed
/// numeric 401 on the same envelope does, instead of
/// taking the short hinted pacing mark and reopening
/// inside the auth cooldown. Rate/quota/overload
/// wording beside it keeps the pacing verdict (the
/// upstream stated a window, not only a dead key),
/// and a content-only verdict marks no key.
pub fn is_auth_verdict_on_pacing_envelope(text: &str) -> bool {
    (is_auth_wording(text) || is_permission_wording(text))
        && !is_rate_limit_wording(text)
        && !is_quota_wording(text)
        && !is_clear_account_wording(text)
        && !is_account_billing_wording(text)
        && !is_overloaded_wording(text)
        && transient_upstream_status(text).is_none()
        && !is_content_filter_only_wording(text)
}

/// Narrow invalid/unknown-model-or-alias wording for an upstream
/// 400 (message plus `(code: …)` when the transport extracted
/// one). Shared core verdict (wave 95 batch A): the config
/// classifier and the driver's `count_tokens` verdict judge the
/// same wording, so the phrase list lives here, downward. Deliberately phrase-shaped, not
/// keyword-shaped: "invalid model parameter" or "model field is
/// required" are client errors and must not match.
///
/// Matching is token-bounded (wave 33 audit M1): a phrase that
/// merely *prefixes* a longer token — code
/// `invalid_model_parameter`, wording "unknown model
/// parameter" — is a client parameter error, not a gone model,
/// so a match needs a non-word boundary after it and must not
/// be followed by a parameter-shaped word. The named form
/// ("model `x` does not exist", "model x not found") matches
/// with the model name between `model` and the gone wording
/// (wave 33 audit L1).
pub fn is_invalid_model_wording(text: &str) -> bool {
    let lower = &text.to_ascii_lowercase();
    const PHRASES: &[&str] = &[
        "invalid model or alias",
        "invalid model:",
        "invalid model '",
        "invalid model \"",
        "invalid model id",
        "invalid model name",
        "unknown model",
        "unsupported model",
        "model not found",
        "no such model",
        "model does not exist",
        "model doesn't exist",
        "model is not supported",
        "model not supported",
        "invalid alias",
        "unknown alias",
        "alias not found",
        "deployment not found",
        "unknown deployment",
        "invalid deployment",
        // Wave 108 batch A: DeepSeek / OpenRouter /
        // Bedrock / Azure dead-model wording.
        "model not exist",
        "not a valid model",
        "model identifier is invalid",
        "invalid model identifier",
        "deployment does not exist",
        "deployment for this resource does not exist",
        // Wave 109 batch A: Groq's decommissioned
        // model and Azure's deployment code.
        "has been decommissioned",
        "model decommissioned",
        "model_decommissioned",
        "deployment_not_found",
        "deploymentnotfound",
        // Machine codes (error.code, appended by the driver).
        "invalid_model",
        "unknown_model",
        "model_not_found",
        "invalid_alias",
        "unknown_alias",
        // Wave 111 batch A: hyphenated slug twins.
        "invalid-model",
        "unknown-model",
        "model-not-found",
        "invalid-alias",
        "unknown-alias",
        "model-decommissioned",
        "deployment-not-found",
        // Wave 112 batch A: dotted slug twins.
        "invalid.model",
        "unknown.model",
        "model.not.found",
        "invalid.alias",
        "unknown.alias",
        "model.decommissioned",
        "deployment.not.found",
        // Wave 113 batch A: squashed camelCase
        // typed tokens state the same dead-model
        // verdict (bounded, so a squashed parameter
        // suffix still refuses).
        "invalidmodel",
        "unknownmodel",
        "modelnotfound",
        "invalidalias",
        "unknownalias",
        "modeldecommissioned",
        // Wave 114 batch A: the machine-code
        // twins of the spaced "model not
        // supported" phrase above.
        "model_not_supported",
        "model-not-supported",
        "model.not.supported",
        "modelnotsupported",
        "deploymentnotfound",
        // Wave 115 batch A: the not-deployed/enabled,
        // disabled, retired, and removed model forms
        // beside `model_not_found` (spaced deprecation
        // prose may still serve; the typed code joined
        // wave 120).
        "model not deployed",
        "model_not_deployed",
        "model-not-deployed",
        "model.not.deployed",
        "modelnotdeployed",
        "model not enabled",
        "model_not_enabled",
        "model-not-enabled",
        "model.not.enabled",
        "modelnotenabled",
        "model disabled",
        "model_disabled",
        "model-disabled",
        "model.disabled",
        "modeldisabled",
        "model retired",
        "model_retired",
        "model-retired",
        "model.retired",
        "modelretired",
        "model removed",
        "model_removed",
        "model-removed",
        "model.removed",
        "modelremoved",
        "model deleted",
        "model_deleted",
        "model-deleted",
        "model.deleted",
        "modeldeleted",
        "deployment disabled",
        "deployment_disabled",
        "deployment-disabled",
        "deployment.disabled",
        "deploymentdisabled",
        "no such deployment",
        "no_such_deployment",
        "no-such-deployment",
        "no.such.deployment",
        "nosuchdeployment",
        "model_is_not_supported",
        "model-is-not-supported",
        "model.is.not.supported",
        "modelisnotsupported",
        "endpoint not found",
        "endpoint_not_found",
        "endpoint-not-found",
        "endpoint.not.found",
        "endpointnotfound",
        // Wave 116 batch A: standard typed codes
        // whose spaced twins already booked this
        // verdict read as a generic fault.
        "unsupported_model",
        "unsupported-model",
        "unsupported.model",
        "unsupportedmodel",
        "model unsupported",
        "model_unsupported",
        "model-unsupported",
        "model.unsupported",
        "modelunsupported",
        "no_such_model",
        "no-such-model",
        "no.such.model",
        "nosuchmodel",
        "model_does_not_exist",
        "model-does-not-exist",
        "model.does.not.exist",
        "modeldoesnotexist",
        "unknown_deployment",
        "unknown-deployment",
        "unknown.deployment",
        "unknowndeployment",
        "invalid_deployment",
        "invalid-deployment",
        "invalid.deployment",
        "invaliddeployment",
        "deployment not available",
        "deployment_not_available",
        "deployment-not-available",
        "deployment.not.available",
        "deploymentnotavailable",
        "deployment inactive",
        "deployment_inactive",
        "deployment-inactive",
        "deployment.inactive",
        "deploymentinactive",
        "model not active",
        "model_not_active",
        "model-not-active",
        "model.not.active",
        "modelnotactive",
        "model inactive",
        "model_inactive",
        "model-inactive",
        "model.inactive",
        "modelinactive",
        "unknown endpoint",
        "unknown_endpoint",
        "unknown-endpoint",
        "unknown.endpoint",
        "unknownendpoint",
        "invalid endpoint",
        "invalid_endpoint",
        "invalid-endpoint",
        "invalid.endpoint",
        "invalidendpoint",
        // Wave 117 batch A: the legacy engine-not-
        // found dead-candidate code.
        "engine not found",
        "engine_not_found",
        "engine-not-found",
        "engine.not.found",
        "enginenotfound",
        // Wave 120 batch A: the typed deprecated /
        // sunset / end-of-life model codes and the
        // missing-repository code state the same
        // dead-candidate verdict as
        // `model_decommissioned` (code spellings
        // only: spaced deprecation prose may still
        // serve and stays unjudged).
        "model_deprecated",
        "model-deprecated",
        "model.deprecated",
        "modeldeprecated",
        "deprecated_model",
        "deprecated-model",
        "deprecated.model",
        "deprecatedmodel",
        "model_sunset",
        "model-sunset",
        "model.sunset",
        "modelsunset",
        "model_end_of_life",
        "model-end-of-life",
        "model.end.of.life",
        "modelendoflife",
        "repository_not_found",
        "repository-not-found",
        "repository.not.found",
        "repositorynotfound",
        "repo_not_found",
        "repo-not-found",
        "repo.not.found",
        "reponotfound",
        // Wave 125 batch A: the bare typed not-found
        // verdict and Bedrock's resource-not-found
        // state the dead-candidate fault in-stream
        // books as 404; pre-stream they stopped
        // terminal on a 400 envelope. Bounded, so an
        // auth/billing not-found (`api_key_not_found`,
        // `subscription_not_found`) keeps its verdict.
        "not_found",
        "not-found",
        "not.found",
        "notfound",
        "resource not found",
        "resource_not_found",
        "resource-not-found",
        "resource.not.found",
        "resourcenotfound",
        "resourcenotfoundexception",
        // Wave 129 batch A: the bare invalid-model
        // sentence beside invalid model: / invalid
        // model id (bounded, so invalid model
        // parameter still refuses), and the
        // no-longer-available / version-retired /
        // discontinued dead-model forms beside
        // model retired / model removed. Spaced
        // deprecation prose stays unjudged (wave
        // 120: it may still serve).
        "invalid model",
        "model no longer available",
        "model_no_longer_available",
        "model-no-longer-available",
        "model.no.longer.available",
        "modelnolongeravailable",
        "model version retired",
        "model_version_retired",
        "model-version-retired",
        "model discontinued",
        "model_discontinued",
        "model-discontinued",
        "model.discontinued",
        // Wave 130 batch A: the route-not-found
        // dead-candidate form beside endpoint
        // not found / deployment not found.
        "route not found",
        "route_not_found",
        "route-not-found",
        "modeldiscontinued",
        // Wave 131 batch A: the model-unknown,
        // model-name-invalid, and model-is-not-
        // enabled dead-candidate forms beside
        // unknown model / invalid model name /
        // model not enabled.
        "model unknown",
        "model is unknown",
        "model name invalid",
        "model name is invalid",
        // Wave 132 batch A: the model-is-
        // unsupported and no-model-found dead-
        // candidate forms beside model
        // unsupported / model not found.
        "model is unsupported",
        "no model found",
        // Wave 133 batch A: the model-has-
        // been/is-retired/discontinued,
        // model-is-no-longer-available,
        // model-no-longer-supported, and
        // deployment/endpoint-is-not-found
        // dead-candidate forms and the
        // unsupported_model code beside
        // model retired / model no longer
        // available / deployment not found
        // / unsupported model (the code
        // stated nothing where the message
        // books the candidate verdict).
        "model has been retired",
        "model is retired",
        "model_is_retired",
        "model has been discontinued",
        "model is discontinued",
        "model is no longer available",
        "model no longer supported",
        "model is no longer supported",
        "deployment is not found",
        "endpoint is not found",
        // Wave 134 batch A: the model-has-
        // been/was-removed and endpoint/route-
        // does-not-exist dead-candidate forms
        // beside model removed / deployment
        // does not exist.
        "model has been removed",
        "model was removed",
        "model_has_been_removed",
        "endpoint does not exist",
        "endpoint_does_not_exist",
        "route does not exist",
        "model is not enabled",
    ];
    if PHRASES.iter().any(|phrase| bounded_phrase(lower, phrase)) || named_model_gone(lower) {
        return true;
    }
    // Wave 108 batch A: a machine code carrying an
    // id/error suffix (`invalid_model_id`,
    // `model_not_found_error`) states the same
    // dead-model verdict; the bounded check refused
    // it on the suffix underscore, where a parameter
    // suffix (`invalid_model_parameter`) must still
    // refuse.
    const CODES: &[&str] = &[
        "invalid_model",
        "unknown_model",
        "model_not_found",
        "invalid_alias",
        "unknown_alias",
        // Wave 109 batch A: suffixed decommissioned /
        // deployment codes state the same verdict.
        "model_decommissioned",
        "model_not_supported",
        "deployment_not_found",
        // Wave 115 batch A: suffixed forms of the
        // not-deployed/disabled/endpoint codes.
        "model_not_deployed",
        "model_disabled",
        "endpoint_not_found",
        // Wave 116 batch A: suffixed forms of the
        // unsupported/unknown codes above.
        "unsupported_model",
        "no_such_model",
        "unknown_deployment",
        "model_inactive",
        "engine_not_found",
    ];
    if CODES.iter().any(|code| {
        ["_id", "_error", "_exception", "_code"]
            .iter()
            .any(|suffix| bounded_phrase(lower, &format!("{code}{suffix}")))
    }) {
        return true;
    }
    // Wave 112 batch A: the dotted code carrying a
    // dotted suffix (`invalid.model.id`,
    // `model.not.found.error`) states the same
    // dead-model verdict; a dotted parameter suffix
    // still refuses via the bounded check.
    const DOTTED_CODES: &[&str] = &[
        "invalid.model",
        "unknown.model",
        "model.not.found",
        "invalid.alias",
        "unknown.alias",
        "model.decommissioned",
        "model.not.supported",
        "deployment.not.found",
        "model.not.deployed",
        "model.disabled",
        "endpoint.not.found",
        "unsupported.model",
        "no.such.model",
        "unknown.deployment",
        "model.inactive",
        "engine.not.found",
    ];
    DOTTED_CODES.iter().any(|code| {
        [".id", ".error", ".exception", ".code"]
            .iter()
            .any(|suffix| bounded_phrase(lower, &format!("{code}{suffix}")))
    })
    // Wave 113 batch A: the squashed code carrying
    // a squashed suffix (`ModelNotFoundError`)
    // states the same verdict; a squashed
    // parameter suffix still refuses via the
    // bounded check.
    || [
        "invalidmodel",
        "unknownmodel",
        "modelnotfound",
        "invalidalias",
        "unknownalias",
        "modeldecommissioned",
        "modelnotsupported",
        "deploymentnotfound",
        "modelnotdeployed",
        "modeldisabled",
        "endpointnotfound",
        "unsupportedmodel",
        "nosuchmodel",
        "unknowndeployment",
        "modelinactive",
        "enginenotfound",
    ]
    .iter()
    .any(|code| {
        ["id", "error", "exception", "code"]
            .iter()
            .any(|suffix| bounded_phrase(lower, &format!("{code}{suffix}")))
    })
}

/// Words that turn a model phrase into a parameter error:
/// "unknown model parameter", "unsupported model field", …
const PARAMETER_WORDS: &[&str] = &["parameter", "param", "field", "property", "option"];

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `phrase` occurs in `lower` at a token boundary: no word byte
/// directly before it, none directly after a word-final phrase
/// (`invalid_model` inside `invalid_model_parameter` fails),
/// and the following word is not parameter-shaped ("unknown
/// model parameter" fails; "unknown model: x" passes).
pub fn bounded_phrase(lower: &str, phrase: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(phrase) {
        let start = from + pos;
        let end = start + phrase.len();
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok = phrase.bytes().last().is_none_or(|b| !is_word_byte(b))
            || end == bytes.len()
            || !is_word_byte(bytes[end])
            || verdict_suffix(&lower[end..]);
        if before_ok && after_ok && !followed_by_parameter_word(&lower[end..]) {
            return true;
        }
        from = start + 1;
    }
    false
}

/// The next word in `rest` (skipping separators) is
/// parameter-shaped. A separator that ends the clause
/// (`:`, `,`, quote, …) means the phrase stood alone.
fn followed_by_parameter_word(rest: &str) -> bool {
    // Wave 111 batch A: a hyphen continuation
    // (`invalid-model-parameter`) qualifies the
    // phrase exactly as the spaced form does.
    // Wave 112 batch A: a dot continuation
    // (`invalid.model.parameter`, `unknown
    // model.parameter`) qualifies it too; a
    // sentence boundary (`. Parameter`) strips to
    // a space-led tail and does not.
    let trimmed = rest
        .trim_start_matches([' ', '\t'])
        .strip_prefix(['-', '.'])
        .unwrap_or_else(|| rest.trim_start_matches([' ', '\t']));
    // Only a plain space-, hyphen-, or dot-separated continuation can
    // qualify the phrase ("model parameter"); other
    // punctuation ends it.
    if trimmed.len() == rest.len() {
        return false;
    }
    let rest = trimmed;
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    PARAMETER_WORDS.contains(&word.as_str())
}

/// "model `x` does not exist" / "model x not found" / "model x
/// is not supported": `model`, one name token (optionally
/// quoted), then gone wording. A parameter-shaped name token
/// ("model parameter is not supported") is a client error.
fn named_model_gone(lower: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "does not exist",
        "doesn't exist",
        "was not found",
        "not found",
        "is not supported",
        "not supported",
        "is unsupported",
    ];
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(pos) = lower[from..].find("model") {
        let start = from + pos;
        let after = start + "model".len();
        from = start + 1;
        if start > 0 && is_word_byte(bytes[start - 1]) {
            continue;
        }
        // Exactly "model" then a space: "models x not found"
        // and "model: x" are other shapes (the phrase list
        // covers the colon forms that name a gone model).
        let Some(rest) = lower[after..].strip_prefix(' ') else {
            continue;
        };
        let rest = rest.trim_start_matches([' ', '\t']);
        let rest = rest.strip_prefix(['`', '\'', '"']).unwrap_or(rest);
        let name_len = rest
            .find(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':'))
            })
            .unwrap_or(rest.len());
        let name = &rest[..name_len];
        if name.is_empty() || PARAMETER_WORDS.contains(&name) {
            continue;
        }
        let rest = rest[name_len..]
            .strip_prefix(['`', '\'', '"'])
            .unwrap_or(&rest[name_len..]);
        let Some(rest) = rest.strip_prefix(' ') else {
            continue;
        };
        let rest = rest.trim_start_matches([' ', '\t']);
        if SUFFIXES.iter().any(|suffix| {
            rest.strip_prefix(suffix).is_some_and(|tail| {
                tail.bytes().next().is_none_or(|b| !is_word_byte(b))
                    && !followed_by_parameter_word(tail)
            })
        }) {
            return true;
        }
    }
    false
}

/// The effective status of a pre-stream error stated on
/// a generic client-error envelope (wave 93 batch A
/// finding 1): a typed/text rate-limit, overload, auth,
/// or permission verdict on HTTP 400/409/422 stands for
/// the 429/529/401/403 the in-stream twin
/// ([`in_stream_error_status`]) maps it to, so the
/// classifier, retry table, terminal ranking, and
/// pool-less auth conversion judge the verdict the
/// upstream stated instead of stopping the chain as a
/// terminal client error. Quota/billing/account and
/// content-filter verdicts keep their envelope status:
/// the classifier's 400/409/422 arms already judge them
/// (and an explicit operator status rule still wins
/// there). Any other status, and a generic 400/409/422
/// stating none of these verdicts, is unchanged.
/// Typed numeric code/status differing from a generic
/// 400/409/422 envelope (wave 91 batch A; shared wave
/// 100 batch A so transport key marking judges the
/// same verdict as the driver): `error.code: 401` on
/// HTTP 400 is the auth verdict, not a terminal bad
/// request. Another generic 400/409/422 states nothing.
pub fn typed_numeric_status(body: &serde_json::Value) -> Option<u16> {
    fn stated(value: &serde_json::Value) -> Option<u16> {
        // Wave 107 batch A: the numeric verdict stated
        // as `status_code` / `http_status` /
        // `error_code`, or as a float code, is the
        // typed verdict `code` states.
        for field in [
            "code",
            "status",
            "error_code",
            "errorCode",
            "status_code",
            "statusCode",
            "http_status",
            "httpStatus",
            // Wave 108 batch A: remaining numeric
            // field spellings.
            "err_code",
            "http_code",
            "httpCode",
            // Wave 116 batch A: numeric twins of the
            // typed field spellings.
            "errCode",
            "error-code",
            "http_status_code",
            "httpStatusCode",
            "error_status",
            "errorStatus",
            "response_code",
            "responseCode",
            "failure_code",
            "failureCode",
            "fault_code",
            // Wave 117 batch A: numeric subcode fields.
            "errorcode",
            "error_subcode",
            "errorSubcode",
            "subcode",
            // Wave 118 batch A: SOAP faultcode and
            // camelCase status-text typed fields.
            "faultcode",
            "faultCode",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            "status_text",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba field spellings.
            "Code",
            "Type",
            // Wave 121 batch A: numeric twins of
            // the response-status typed fields.
            "http_response_code",
            "httpResponseCode",
            "response_status",
            "responseStatus",
            "err_type",
            "errType",
            "upstream_status",
            "upstreamStatus",
            "upstream_code",
            "upstreamCode",
            "provider_code",
            "providerCode",
            "provider_status",
            "providerStatus",
            "gateway_code",
            "gatewayCode",
            "reason_code",
            "reasonCode",
            "fault_type",
            "faultType",
            "exception_code",
            "exceptionCode",
            "exception_name",
            "exceptionName",
            "http_error_code",
            "httpErrorCode",
            "upstream_status_code",
            "upstreamStatusCode",
            "provider_status_code",
            "providerStatusCode",
            // Wave 123 batch A: kind/result-code/downstream/backend/service typed fields.
            "kind",
            "status_name",
            "statusName",
            "result_code",
            "resultCode",
            "return_code",
            "returnCode",
            "reason_type",
            "reasonType",
            "failure_type",
            "failureType",
            "failure_kind",
            "failureKind",
            "problem_type",
            "problemType",
            "issue_type",
            "issueType",
            "cause_type",
            "causeType",
            "upstream_type",
            "upstreamType",
            "provider_type",
            "providerType",
            "gateway_type",
            "gatewayType",
            "downstream_code",
            "downstreamCode",
            "downstream_status",
            "downstreamStatus",
            "backend_code",
            "backendCode",
            "service_code",
            "serviceCode",
            "api_code",
            "apiCode",
            "platform_code",
            "platformCode",
            "vendor_code",
            "vendorCode",
            "origin_code",
            "originCode",
            "original_code",
            "originalCode",
            "raw_code",
            "rawCode",
            "inner_code",
            "innerCode",
            "nested_code",
            "nestedCode",
            "sub_error_code",
            "subErrorCode",
            "child_error_code",
            "childErrorCode",
            "failure_status",
            "failureStatus",
            "fault_status",
            "faultStatus",
            "exception_status",
            "exceptionStatus",
            "error_slug",
            "errorSlug",
            "type_code",
            "typeCode",
            "type_name",
            "typeName",
            "code_name",
            "codeName",
            "code_type",
            "codeType",
            "status_type",
            "statusType",
            "status_kind",
            "statusKind",
            "result_status",
            "resultStatus",
            "result_type",
            "resultType",
            "failure_class",
            "failureClass",
            "fault_class",
            "faultClass",
            "exception_class",
            "exceptionClass",
            "cause_code",
            "causeCode",
            "service_status",
            "serviceStatus",
            "api_status",
            "apiStatus",
            "platform_status",
            "platformStatus",
            "vendor_status",
            // Wave 130 batch A: error-id/key/
            // state and slug typed fields state
            // the same verdict as error_code.
            "error_id",
            "errorId",
            "error_key",
            "errorKey",
            "error_state",
            "errorState",
            "state",
            "slug",
            "classification",
            "subtype",
            "sub_code",
            "subCode",
            "vendorStatus",
        ] {
            if let Some(code) = value.get(field).and_then(numeric_code_value) {
                if (400..=599).contains(&code) && !matches!(code, 400 | 409 | 422) {
                    return u16::try_from(code).ok();
                }
            }
        }
        None
    }
    fn nested(value: &serde_json::Value, depth: u32) -> Option<u16> {
        if depth > 4 {
            return None;
        }
        // Wave 108 batch A: a double-nested
        // `error.error`, `error` as an array, the
        // GraphQL `extensions` container, and a
        // top-level array state the verdict in their
        // entries/fields.
        // Wave 116 batch A: the Azure `innererror`
        // and the other standard containers state
        // the numeric verdict in their entries too.
        if let Some(entries) = value.as_array() {
            for entry in entries {
                if let Some(code) = stated(entry).or_else(|| nested(entry, depth + 1)) {
                    return Some(code);
                }
            }
        }
        for field in [
            "detail",
            "details",
            "errors",
            "error",
            "error_details",
            "error_chain",
            "errorChain",
            "errordetails",
            "innererror",
            "inner_error",
            "data",
            "result",
            "fault",
            "exception",
            "cause",
            "metadata",
            "extensions",
            "error_info",
            "info",
            "errorInfo",
            // Wave 118 batch A: camelCase and
            // root-cause container spellings.
            "innerError",
            "errorDetails",
            "errorDetail",
            "error_detail",
            "sub_error",
            "subError",
            "root_cause",
            "rootCause",
            "caused_by",
            "causedBy",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba envelope containers.
            "Response",
            "Error",
            // Wave 121 batch A: the Responses-API
            // `response.error` and gateway
            // `upstream_error`/`provider_error`
            // envelope containers state the verdict
            // in their entries, as `Response.Error`
            // already did.
            "response",
            "upstream_error",
            "upstreamError",
            "provider_error",
            "providerError",
            "raw_error",
            "rawError",
            "original_error",
            "originalError",
            "nested_error",
            "nestedError",
            "error_response",
            "errorResponse",
            "inner_exception",
            "innerException",
            "gateway_error",
            "gatewayError",
            "downstream_error",
            "downstreamError",
            // Wave 123 batch A: problem/failure/child-error/wrapped/response-error containers.
            "problem",
            "issue",
            "failure",
            "error_list",
            "errorList",
            "error_object",
            "errorObject",
            "error_body",
            "errorBody",
            "error_payload",
            "errorPayload",
            "error_data",
            "errorData",
            "error_result",
            "errorResult",
            "causes",
            // Wave 127 batch A: plural error
            // containers beside errors/causes.
            "exceptions",
            "failures",
            "problems",
            "issues",
            "faults",
            // Wave 128 batch A: diagnostics/violations/
            // reasons/messages containers and the
            // payload/body wrappers beside errors/causes.
            "diagnostics",
            "violations",
            "reasons",
            "messages",
            "payload",
            "body",
            "output",
            "envelope",
            "meta",
            // Wave 130 batch A: a stated wait
            // nested under a headers object paced
            // nothing beside the meta wrapper.
            "headers",
            "inner",
            "nested",
            "child_error",
            "childError",
            "suberror",
            "sub_errors",
            "subErrors",
            "wrapped_error",
            "wrappedError",
            "underlying_error",
            "underlyingError",
            "source_error",
            "sourceError",
            "base_error",
            "baseError",
            "parent_error",
            "parentError",
            "error_envelope",
            "errorEnvelope",
            "problem_detail",
            "problemDetail",
            "problem_details",
            "problemDetails",
            "root_error",
            "rootError",
            "outer_error",
            "outerError",
            "external_error",
            "externalError",
            "response_error",
            "responseError",
            "http_error",
            "httpError",
            "service_error",
            "serviceError",
            "api_error",
            "apiError",
            "platform_error",
            "platformError",
            "vendor_error",
            "vendorError",
            "upstream_response",
            "upstreamResponse",
            "provider_response",
            "providerResponse",
            "gateway_response",
            "gatewayResponse",
            "response_body",
            "responseBody",
        ] {
            match value.get(field) {
                Some(child @ serde_json::Value::Object(_)) => {
                    if let Some(code) = stated(child).or_else(|| nested(child, depth + 1)) {
                        return Some(code);
                    }
                }
                Some(serde_json::Value::Array(entries)) => {
                    for entry in entries {
                        if let Some(code) = stated(entry).or_else(|| nested(entry, depth + 1)) {
                            return Some(code);
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }
    let error = body.get("error").unwrap_or(body);
    // Direct fields first, exactly as before; then the
    // containers (wave 106 batch A: an `errors[]` /
    // `detail` numeric verdict stated only there was
    // judged at the envelope, where the detail and
    // in-stream readers already judge the container).
    stated(error)
        .or_else(|| stated(body))
        .or_else(|| nested(error, 0))
        .or_else(|| nested(body, 0))
}

pub fn pre_stream_effective_status(status: u16, detail: &str) -> u16 {
    // Wave 110 batch A: a candidate-scoped-only verdict
    // (content / dead model / context overflow) stands
    // for its own status on every envelope, as in-stream.
    if let Some(verdict) = candidate_scoped_verdict_status(status, detail) {
        return verdict;
    }
    // A content-only verdict on a 429/402/5xx envelope
    // stands for the 403 failover-without-cooldown
    // verdict (wave 97 batch A): judged at its envelope
    // status it cooled the model and rotated/cooled
    // every pooled key for a refusal every key states
    // identically. Quota/account wording beside it
    // keeps the envelope verdict.
    if (matches!(
        status,
        402 | 404 | 406 | 407 | 408 | 410 | 414 | 417 | 425 | 429 | 431
    ) || status >= 500)
        && is_content_filter_only_wording(detail)
    {
        // Wave 104 batch A: a content-only verdict on a
        // dead-candidate/timeout envelope is the same
        // request-scoped refusal; judged at the envelope
        // it booked a model cooldown and benched a
        // healthy model for other requests.
        return 403;
    }
    // Wave 103 batch A: the same wording verdict on a
    // candidate-fault envelope (404/410 dead catalog,
    // 405/413/415/421/424/426/451 candidate-scoped)
    // stands for its 429/529/401/403 too — judged at
    // the envelope it cooled one model (or nothing)
    // and no key rotated or retired, so siblings
    // re-burned the dead/limited key. A 402 envelope
    // keeps its billing verdict above (owner
    // decision); 401/403/429 keep their own.
    if !matches!(
        status,
        400 | 404
            | 405
            | 406
            | 407
            | 409
            | 410
            | 413
            | 414
            | 415
            | 417
            | 421
            | 422
            | 424
            | 425
            | 426
            | 431
            | 451
    ) || is_content_filter_only_wording(detail)
    {
        // Wave 111 batch A: content wording beside a
        // rate/auth/overload fault is not content-only
        // (waves 98/100); the second fault stands for
        // its status below, as mid-stream now judges.
        return status;
    }
    // Wave 120 batch A: a quota/billing verdict on
    // a client/candidate envelope stands for its
    // 429/402 exactly as the in-stream twin books
    // it — judged at the envelope the terminal
    // verdict was a generic client error — and the
    // arm order matches the in-stream vocabulary
    // order, so a transient code beside an auth/
    // permission/billing verdict no longer masks
    // the actionable fault.
    if is_rate_limit_wording(detail) || is_quota_wording(detail) {
        429
    } else if is_overloaded_wording(detail) {
        529
    } else if is_auth_wording(detail) {
        401
    } else if is_permission_wording(detail) {
        403
    } else if is_clear_account_wording(detail) || is_account_billing_wording(detail) {
        402
    } else if let Some(status) = transient_upstream_status(detail) {
        // Wave 117 batch A: see
        // `transient_upstream_status`.
        status
    } else {
        status
    }
}

/// Quota/account/billing wording (wave 93 batch A
/// finding 6): the allowance/account state itself, as
/// opposed to a pacing rate limit or a transient
/// overload. A same-candidate retry re-sends into the
/// same dead allowance, so this wording suppresses it
/// whatever the retry table says; generic rate-limit
/// and overload wording deliberately do not match.
pub fn is_quota_account_billing_wording(text: &str) -> bool {
    is_quota_wording(text)
        || is_clear_account_wording(text)
        || is_account_billing_wording(text)
        || text.to_ascii_lowercase().contains("billing")
}

/// Cooldown floor for a quota/account key mark (wave 92
/// batch A), mirroring the classifier verdicts: account/
/// billing-blocked evidence floors at the account
/// cooldown, quota/free-allowance evidence at the quota
/// floor. The operator cooldown ceiling still caps the
/// mark wherever it is applied.
pub fn key_cooldown_floor(text: &str) -> Duration {
    let lower = text.to_ascii_lowercase();
    // Only the account-blocked needles carry the account
    // cooldown in the classifier; billing/payment shapes
    // outside that list take the quota floor there, and
    // the key mark mirrors it rather than overcooling.
    let account = ACCOUNT_BLOCKED_NEEDLES
        .iter()
        .any(|needle| lower.contains(needle));
    if account {
        Duration::from_millis(ACCOUNT_BLOCKED_COOLDOWN_MS)
    } else {
        Duration::from_millis(QUOTA_COOLDOWN_FLOOR_MS)
    }
}

/// [`key_cooldown_floor`] judged with the status (wave
/// 93 batch A finding 4): a bare 402 is the billing
/// fault without the wording, and the classifier cools
/// it on the account-blocked scale, so the tried key's
/// mark floors there too. A 402 stating quota wording
/// keeps that wording's own floor (a stated quota wait
/// is honoured as stated, wave 91); payment/billing
/// wording is the account fault itself.
pub fn key_cooldown_floor_for_status(status: u16, text: &str) -> Duration {
    if status == 402 && !is_quota_wording(text) {
        Duration::from_millis(ACCOUNT_BLOCKED_COOLDOWN_MS).max(key_cooldown_floor(text))
    } else {
        key_cooldown_floor(text)
    }
}

/// Pool-less generic auth conversion (wave 92 batch A):
/// a generic 401/403 classified failover-without-cooldown
/// assumes the transport rotated past a dead key. With
/// an empty key pool (keyless or static-auth single
/// attempt) there is no key to retire, so the same
/// verdict burned an attempt on every request. Convert
/// it to a model-scope fallback cooling for the account
/// cooldown, floored by any stated wait (the operator
/// ceiling caps it at record time). Provider scope
/// stays reserved for clear account wording, which
/// already classifies as a provider fallback and passes
/// through unchanged; content-filter wording is exempt
/// (the request, not the credential, was refused). An
/// explicit operator rule classifying generic auth
/// otherwise also stands: only the failover-without-
/// cooldown verdict converts.
pub fn pool_less_generic_auth_outcome(
    outcome: Outcome,
    status: u16,
    detail: &str,
    retry_after: Option<Duration>,
) -> Outcome {
    if matches!(status, 401 | 403)
        && !is_content_filter_only_wording(detail)
        // Wave 110 batch A: a candidate-scoped-only
        // verdict is not a credential fault — an overflow
        // must not bench a healthy model on the account
        // scale, and a dead model books its own
        // dead-candidate verdict at the effective 400.
        && !is_dead_model_only_wording(detail)
        && !is_context_overflow_only_wording(detail)
        && matches!(outcome, Outcome::FailoverNoCooldown { .. })
    {
        Outcome::Fallback(
            Fallback::new(status).with_cooldown(
                Duration::from_millis(ACCOUNT_BLOCKED_COOLDOWN_MS)
                    .max(retry_after.unwrap_or(Duration::ZERO)),
            ),
        )
    } else {
        outcome
    }
}

/// Clear account wording (wave 91 batch A, H2): the
/// evidence names the account's quota/billing state
/// itself — `insufficient_quota`, a free allowance,
/// billing/payment — so every sibling model on the
/// provider shares it and the tried key is the account
/// that stated it. Deliberately narrower than the
/// classifier's provider-scope list: bare 402/5xx and
/// generic quota/rate-limit wording stay ambiguous for
/// the sibling skip, and a stated per-model scope wins
/// over the account reading. Shared by the transport
/// key mark and the driver's sibling skip; the wider
/// account/billing list ([`is_account_billing_wording`])
/// marks the tried key only (wave 92 batch A).
pub fn is_clear_account_wording(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "insufficient_quota",
        "insufficient quota",
        "free allowance",
        "free token allowance",
        "free-tier allowance",
        "free tier allowance",
        "allowance exhausted",
        "allowance has been exhausted",
        "allowance is exhausted",
        "allowance has been reached",
        "allowance reached",
        "daily allowance",
        "billing_error",
        "billing error",
        "payment_required",
        "payment required",
        "add credits",
        "add a payment method",
        "resource_exhausted",
        "resource exhausted",
        // Wave 107 batch A: the credit-balance and
        // current-quota account states every sibling
        // shares, like "add credits".
        "credit balance is too low",
        "credit balance too low",
        "exceeded your current quota",
        "exceeded the current quota",
        // Wave 108 batch A: the credits/spending-limit
        // account states every sibling shares, and the
        // squashed typed token.
        "used all available credits",
        "monthly spending limit",
        "spending limit reached",
        "requires more credits",
        "insufficientquota",
        "resourceexhausted",
        // Wave 109 batch A: machine-code underscore
        // twins of the allowance phrases above.
        "free_allowance",
        "free_token_allowance",
        "free_tier_allowance",
        "allowance_exhausted",
        "allowance_reached",
        "daily_allowance",
        // Wave 111 batch A: hyphenated slug twins.
        "insufficient-quota",
        "free-allowance",
        "free-token-allowance",
        "free-tier-allowance",
        "allowance-exhausted",
        "allowance-reached",
        "daily-allowance",
        "billing-error",
        "payment-required",
        "resource-exhausted",
        "credit-balance-too-low",
        "monthly-spending-limit",
        "spending-limit-reached",
        "requires-more-credits",
        // Wave 112 batch A: dotted slug twins.
        "insufficient.quota",
        "free.allowance",
        "free.token.allowance",
        "free.tier.allowance",
        "allowance.exhausted",
        "allowance.reached",
        "daily.allowance",
        "billing.error",
        "payment.required",
        "resource.exhausted",
        "credit.balance.too.low",
        "monthly.spending.limit",
        "spending.limit.reached",
        "requires.more.credits",
        // Wave 113 batch A: squashed camelCase
        // typed tokens state the same account state.
        "freeallowance",
        "freetokenallowance",
        "freetierallowance",
        "allowanceexhausted",
        "allowancereached",
        "dailyallowance",
        "billingerror",
        "paymentrequired",
        "creditbalancetoolow",
        "monthlyspendinglimit",
        "spendinglimitreached",
        // Wave 114 batch A: the depleted
        // allowance and failed/declined payment
        // account states every sibling shares,
        // as their exhausted/required twins do.
        "allowance depleted",
        "allowance_depleted",
        "allowance-depleted",
        "allowance.depleted",
        "allowancedepleted",
        "payment failed",
        "payment_failed",
        "payment-failed",
        "payment.failed",
        "paymentfailed",
        "payment declined",
        "payment_declined",
        "payment-declined",
        "payment.declined",
        "paymentdeclined",
        "requiresmorecredits",
        // Wave 115 batch A: the expired-subscription /
        // exceeded-budget account states every sibling
        // shares, and the underscore twins of the
        // credits/spending/add-credits phrases above
        // (the sibling skip judged the typed code
        // missing and re-burned the account).
        "subscription expired",
        "subscription_expired",
        "subscription-expired",
        "subscription.expired",
        "subscriptionexpired",
        "trial expired",
        "trial_expired",
        "trial-expired",
        "trial.expired",
        "trialexpired",
        "plan expired",
        "plan_expired",
        "plan-expired",
        "plan.expired",
        "planexpired",
        "subscription cancelled",
        "subscription_cancelled",
        "subscription-cancelled",
        "subscription.cancelled",
        "subscriptioncancelled",
        "subscription canceled",
        "subscription_canceled",
        "subscription-canceled",
        "subscription.canceled",
        "subscriptioncanceled",
        "subscription inactive",
        "subscription_inactive",
        "subscription-inactive",
        "subscription.inactive",
        "subscriptioninactive",
        "plan inactive",
        "plan_inactive",
        "plan-inactive",
        "plan.inactive",
        "planinactive",
        "trial ended",
        "trial_ended",
        "trial-ended",
        "trial.ended",
        "trialended",
        "budget exceeded",
        "budget_exceeded",
        "budget-exceeded",
        "budget.exceeded",
        "budgetexceeded",
        "spending limit exceeded",
        "spending_limit_exceeded",
        "spending-limit-exceeded",
        "spending.limit.exceeded",
        "spendinglimitexceeded",
        "credit limit exceeded",
        "credit_limit_exceeded",
        "credit-limit-exceeded",
        "credit.limit.exceeded",
        "creditlimitexceeded",
        "out of credits",
        "out_of_credits",
        "out-of-credits",
        "out.of.credits",
        "outofcredits",
        "no credits remaining",
        "no_credits_remaining",
        "no-credits-remaining",
        "no.credits.remaining",
        "nocreditsremaining",
        "used_all_available_credits",
        "used-all-available-credits",
        "used.all.available.credits",
        "usedallavailablecredits",
        "monthly_spending_limit",
        "spending_limit_reached",
        "requires_more_credits",
        "billing suspended",
        "billing_suspended",
        "billing-suspended",
        "billing.suspended",
        "billingsuspended",
        "negative balance",
        "negative_balance",
        "negative-balance",
        "negative.balance",
        "negativebalance",
        "allowance exceeded",
        "allowance_exceeded",
        "allowance-exceeded",
        "allowance.exceeded",
        "allowanceexceeded",
        "credit_balance_too_low",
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
        "subscription has expired",
        "trial has expired",
        "plan has expired",
        "free trial has expired",
        // Wave 116 batch A: standard typed codes
        // whose spaced twins already booked this
        // verdict read as a generic fault.
        "trial exhausted",
        "trial_exhausted",
        "trial-exhausted",
        "trial.exhausted",
        "trialexhausted",
        "free trial exhausted",
        "free_trial_exhausted",
        "free-trial-exhausted",
        "free.trial.exhausted",
        "freetrialexhausted",
        "credits ran out",
        "credits_ran_out",
        "credits-ran-out",
        "credits.ran.out",
        "creditsranout",
        "ran out of credits",
        "ran_out_of_credits",
        "ran-out-of-credits",
        "ran.out.of.credits",
        "ranoutofcredits",
        "payment method required",
        "payment_method_required",
        "payment-method-required",
        "payment.method.required",
        "paymentmethodrequired",
        "payment method missing",
        "payment_method_missing",
        "payment-method-missing",
        "payment.method.missing",
        "paymentmethodmissing",
        "no payment method",
        "no_payment_method",
        "no-payment-method",
        "no.payment.method",
        "nopaymentmethod",
        "billing not enabled",
        "billing_not_enabled",
        "billing-not-enabled",
        "billing.not.enabled",
        "billingnotenabled",
        "billing not setup",
        "billing_not_setup",
        "billing-not-setup",
        "billing.not.setup",
        "billingnotsetup",
        "free tier exhausted",
        "free_tier_exhausted",
        "free-tier-exhausted",
        "free.tier.exhausted",
        "freetierexhausted",
        // Wave 117 batch A: the billing hard limit,
        // missing/inactive subscription or billing,
        // and temporarily-blocked resource states
        // every sibling shares.
        "billing hard limit",
        "billing_hard_limit",
        "billing-hard-limit",
        "billing.hard.limit",
        "billinghardlimit",
        "hard limit reached",
        "hard_limit_reached",
        "hard-limit-reached",
        "hard.limit.reached",
        "hardlimitreached",
        "no active subscription",
        "no_active_subscription",
        "no-active-subscription",
        "no.active.subscription",
        "noactivesubscription",
        "subscription not active",
        "subscription_not_active",
        "subscription-not-active",
        "subscription.not.active",
        "subscriptionnotactive",
        "billing not active",
        "billing_not_active",
        "billing-not-active",
        "billing.not.active",
        "billingnotactive",
        "temporarily blocked",
        "temporarily_blocked",
        "temporarily-blocked",
        "temporarily.blocked",
        "temporarilyblocked",
        "hard limit has been reached",
        "subscription is not active",
        // Wave 118 batch A: the declined/expired payment,
        // missing-subscription/billing, expired-credit,
        // and exceeded-cap states every sibling shares.
        "card declined",
        "card_declined",
        "card-declined",
        "card.declined",
        "carddeclined",
        "card expired",
        "card_expired",
        "card-expired",
        "card.expired",
        "cardexpired",
        "payment method declined",
        "payment_method_declined",
        "payment-method-declined",
        "payment.method.declined",
        "paymentmethoddeclined",
        "payment method expired",
        "payment_method_expired",
        "payment-method-expired",
        "payment.method.expired",
        "paymentmethodexpired",
        "invalid payment method",
        "invalid_payment_method",
        "invalid-payment-method",
        "invalid.payment.method",
        "invalidpaymentmethod",
        "subscription not found",
        "subscription_not_found",
        "subscription-not-found",
        "subscription.not.found",
        "subscriptionnotfound",
        "no subscription",
        "no_subscription",
        "no-subscription",
        "no.subscription",
        "nosubscription",
        "subscription missing",
        "subscription_missing",
        "subscription-missing",
        "subscription.missing",
        "subscriptionmissing",
        "subscription required",
        "subscription_required",
        "subscription-required",
        "subscription.required",
        "subscriptionrequired",
        "billing required",
        "billing_required",
        "billing-required",
        "billing.required",
        "billingrequired",
        "credits expired",
        "credits_expired",
        "credits-expired",
        "credits.expired",
        "creditsexpired",
        "credit expired",
        "credit_expired",
        "credit-expired",
        "credit.expired",
        "creditexpired",
        "balance expired",
        "balance_expired",
        "balance-expired",
        "balance.expired",
        "balanceexpired",
        "prepaid balance exhausted",
        "prepaid_balance_exhausted",
        "prepaid-balance-exhausted",
        "prepaid.balance.exhausted",
        "prepaidbalanceexhausted",
        "cost limit exceeded",
        "cost_limit_exceeded",
        "cost-limit-exceeded",
        "cost.limit.exceeded",
        "costlimitexceeded",
        "cost limit reached",
        "cost_limit_reached",
        "cost-limit-reached",
        "cost.limit.reached",
        "costlimitreached",
        "usage cap exceeded",
        "usage_cap_exceeded",
        "usage-cap-exceeded",
        "usage.cap.exceeded",
        "usagecapexceeded",
        "spend cap exceeded",
        "spend_cap_exceeded",
        "spend-cap-exceeded",
        "spend.cap.exceeded",
        "spendcapexceeded",
        "spending cap exceeded",
        "spending_cap_exceeded",
        "spending-cap-exceeded",
        "spending.cap.exceeded",
        "spendingcapexceeded",
        "spending cap reached",
        "spending_cap_reached",
        "spending-cap-reached",
        "spending.cap.reached",
        "spendingcapreached",
        "budget limit exceeded",
        "budget_limit_exceeded",
        "budget-limit-exceeded",
        "budget.limit.exceeded",
        "budgetlimitexceeded",
        "budget limit reached",
        "budget_limit_reached",
        "budget-limit-reached",
        "budget.limit.reached",
        "budgetlimitreached",
        // Wave 119 batch A: the arrearage billing
        // state and exceeded-current-quota account
        // state every sibling shares, as their
        // billing/current-quota twins above.
        "arrearage",
        "in arrears",
        "account arrears",
        "account_arrears",
        "account-arrears",
        "account.arrears",
        "accountarrears",
        "exceeded current quota",
        "exceeded_current_quota",
        "exceeded-current-quota",
        "exceeded.current.quota",
        "exceededcurrentquota",
        // Wave 120 batch A: the plan-required,
        // service-quota, and free-quota account
        // states every sibling shares, as their
        // subscription/quota twins above.
        "plan required",
        "plan_required",
        "plan-required",
        "plan.required",
        "planrequired",
        "paid plan required",
        "paid_plan_required",
        "paid-plan-required",
        "paid.plan.required",
        "paidplanrequired",
        "plan upgrade required",
        "plan_upgrade_required",
        "plan-upgrade-required",
        "plan.upgrade.required",
        "planupgraderequired",
        "upgrade plan required",
        "upgrade_plan_required",
        "upgrade-plan-required",
        "upgrade.plan.required",
        "upgradeplanrequired",
        "premium plan required",
        "premium_plan_required",
        "premium-plan-required",
        "premium.plan.required",
        "premiumplanrequired",
        "upgrade your plan",
        "upgrade_your_plan",
        "upgrade-your-plan",
        "upgrade.your.plan",
        "upgradeyourplan",
        "requires a paid plan",
        "requires_a_paid_plan",
        "requires-a-paid-plan",
        "requires.a.paid.plan",
        "requiresapaidplan",
        "requires an upgraded plan",
        "requires_an_upgraded_plan",
        "requires-an-upgraded-plan",
        "requires.an.upgraded.plan",
        "requiresanupgradedplan",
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
        // Wave 121 batch A: the consumer-suspended
        // and out-of-balance account states every
        // sibling shares, as in ACCOUNT_BLOCKED_
        // NEEDLES above.
        "consumer suspended",
        "consumer_suspended",
        "consumer-suspended",
        "consumer.suspended",
        "consumersuspended",
        "consumer blocked",
        "consumer_blocked",
        "consumer-blocked",
        "consumer.blocked",
        "consumerblocked",
        "out of balance",
        "out_of_balance",
        "out-of-balance",
        "out.of.balance",
        "outofbalance",
        // Wave 122 batch A: clear-account twins of the
        // account-blocked codes (sibling skip).
        "funds exhausted",
        "funds_exhausted",
        "funds-exhausted",
        "funds.exhausted",
        "fundsexhausted",
        "no credits",
        "no_credits",
        "no-credits",
        "no.credits",
        "nocredits",
        "no balance",
        "no_balance",
        "no-balance",
        "no.balance",
        "nobalance",
        "zero balance",
        "zero_balance",
        "zero-balance",
        "zero.balance",
        "zerobalance",
        "out of funds",
        "out_of_funds",
        "out-of-funds",
        "out.of.funds",
        "outoffunds",
        "budget exhausted",
        "budget_exhausted",
        "budget-exhausted",
        "budget.exhausted",
        "budgetexhausted",
        "spend limit exceeded",
        "spend_limit_exceeded",
        "spend-limit-exceeded",
        "spend.limit.exceeded",
        // Wave 123 batch A: clear-account twins of the account-blocked and plan/seat/org limit codes (sibling skip).
        "spend limit reached",
        "spend_limit_reached",
        "spend-limit-reached",
        "spend.limit.reached",
        "spendlimitreached",
        "funds depleted",
        "funds_depleted",
        "funds-depleted",
        "funds.depleted",
        "fundsdepleted",
        "wallet empty",
        "wallet_empty",
        "wallet-empty",
        "wallet.empty",
        "walletempty",
        "wallet depleted",
        "wallet_depleted",
        "wallet-depleted",
        "wallet.depleted",
        "walletdepleted",
        "balance empty",
        "balance_empty",
        "balance-empty",
        "balance.empty",
        "balanceempty",
        "credits empty",
        "credits_empty",
        "credits-empty",
        "credits.empty",
        "creditsempty",
        "credit empty",
        "credit_empty",
        "credit-empty",
        "credit.empty",
        "creditempty",
        "money exhausted",
        "money_exhausted",
        "money-exhausted",
        "money.exhausted",
        "moneyexhausted",
        "prepaid exhausted",
        "prepaid_exhausted",
        "prepaid-exhausted",
        "prepaid.exhausted",
        "prepaidexhausted",
        "topup required",
        "topup_required",
        "topup-required",
        "topup.required",
        "topuprequired",
        "top up required",
        "top_up_required",
        "top-up-required",
        "top.up.required",
        "recharge required",
        "recharge_required",
        "recharge-required",
        "recharge.required",
        "rechargerequired",
        "refill required",
        "refill_required",
        "refill-required",
        "refill.required",
        "refillrequired",
        "renew subscription",
        "renew_subscription",
        "renew-subscription",
        "renew.subscription",
        "renewsubscription",
        "subscription suspended",
        "subscription_suspended",
        "subscription-suspended",
        "subscription.suspended",
        "subscriptionsuspended",
        "subscription blocked",
        "subscription_blocked",
        "subscription-blocked",
        "subscription.blocked",
        "subscriptionblocked",
        "plan cancelled",
        "plan_cancelled",
        "plan-cancelled",
        "plan.cancelled",
        "plancancelled",
        "plan suspended",
        "plan_suspended",
        "plan-suspended",
        "plan.suspended",
        "plansuspended",
        "plan blocked",
        "plan_blocked",
        "plan-blocked",
        "plan.blocked",
        "planblocked",
        "account deleted",
        "account_deleted",
        "account-deleted",
        "account.deleted",
        "accountdeleted",
        "account limited",
        "account_limited",
        "account-limited",
        "account.limited",
        "accountlimited",
        "account on hold",
        "account_on_hold",
        "account-on-hold",
        "account.on.hold",
        "accountonhold",
        "account under review",
        "account_under_review",
        "account-under-review",
        "account.under.review",
        "accountunderreview",
        "account frozen",
        "account_frozen",
        "account-frozen",
        "account.frozen",
        "accountfrozen",
        "tenant suspended",
        "tenant_suspended",
        "tenant-suspended",
        "tenant.suspended",
        "tenantsuspended",
        "tenant blocked",
        "tenant_blocked",
        "tenant-blocked",
        "tenant.blocked",
        "tenantblocked",
        "tenant disabled",
        "tenant_disabled",
        "tenant-disabled",
        "tenant.disabled",
        "tenantdisabled",
        "tenant inactive",
        "tenant_inactive",
        "tenant-inactive",
        "tenant.inactive",
        "tenantinactive",
        "customer blocked",
        "customer_blocked",
        "customer-blocked",
        "customer.blocked",
        "customerblocked",
        "customer suspended",
        "customer_suspended",
        "customer-suspended",
        "customer.suspended",
        "customersuspended",
        "customer disabled",
        "customer_disabled",
        "customer-disabled",
        "customer.disabled",
        "customerdisabled",
        "user restricted",
        "user_restricted",
        "user-restricted",
        "user.restricted",
        "userrestricted",
        "user locked",
        "user_locked",
        "user-locked",
        "user.locked",
        "userlocked",
        "user frozen",
        "user_frozen",
        "user-frozen",
        "user.frozen",
        "userfrozen",
        "user terminated",
        "user_terminated",
        "user-terminated",
        "user.terminated",
        "userterminated",
        "user deleted",
        "user_deleted",
        "user-deleted",
        "user.deleted",
        "userdeleted",
        "user closed",
        "user_closed",
        "user-closed",
        "user.closed",
        "userclosed",
        "billing limit exceeded",
        "billing_limit_exceeded",
        "billing-limit-exceeded",
        "billing.limit.exceeded",
        "billinglimitexceeded",
        "billing limit reached",
        "billing_limit_reached",
        "billing-limit-reached",
        "billing.limit.reached",
        "billinglimitreached",
        "payment limit exceeded",
        "payment_limit_exceeded",
        "payment-limit-exceeded",
        "payment.limit.exceeded",
        "paymentlimitexceeded",
        "spending exceeded",
        "spending_exceeded",
        "spending-exceeded",
        "spending.exceeded",
        "spendingexceeded",
        "spend exceeded",
        "spend_exceeded",
        "spend-exceeded",
        "spend.exceeded",
        "spendexceeded",
        "cost exceeded",
        "cost_exceeded",
        "cost-exceeded",
        "cost.exceeded",
        "costexceeded",
        "charges exceeded",
        "charges_exceeded",
        "charges-exceeded",
        "charges.exceeded",
        "chargesexceeded",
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
        "spendlimitexceeded",
        // Wave 124 batch A: the restricted-account
        // typed codes and the billing-not-active /
        // card-declined / trial-ended message spellings
        // are account states every sibling shares; the
        // sibling skip judged them missing and re-burned
        // the account.
        "organization restricted",
        "organization_restricted",
        "organization-restricted",
        "organization.restricted",
        "organizationrestricted",
        "organisation restricted",
        "organisation_restricted",
        "organisation-restricted",
        "organisation.restricted",
        "organisationrestricted",
        "account restricted",
        "account_restricted",
        "account-restricted",
        "account.restricted",
        "accountrestricted",
        "billing is not active",
        "organization has been restricted",
        "organisation has been restricted",
        "account has been restricted",
        "card was declined",
        "trial period has ended",
        "trial has ended",
        "trial ended",
        "trial_ended",
        "trial-ended",
        "trial.ended",
        "trialended",
        // Wave 126 batch A: the exhausted-your-quota
        // sentence is the account state exceeded your
        // current quota already states; the sibling
        // skip judged it missing and re-burned the
        // account.
        "exhausted your quota",
        "exhausted the quota",
        // Wave 127 batch A: used-up quota/credits
        // and not-enough/low-balance states are the
        // account state out-of-credits already
        // states; siblings skip and the key floors
        // alike.
        "used up your quota",
        "used up the quota",
        "quota used up",
        "credits used up",
        "used up your credits",
        "not enough credits",
        "not enough balance",
        "low balance",
        "balance low",
        "code: spend_limit)",
        "code: credit_limit)",
        "code: low_balance)",
        // Wave 128 batch A: the overdue/unpaid/
        // outstanding payment, spend/budget-cap,
        // billing/payment-issue, wallet/top-up, and
        // plan-limit-reached account states are the
        // account state out-of-credits already
        // states; siblings skip and the key floors
        // alike.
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
        // Wave 129 batch A: the credit-limit-reached
        // sentence and typed code (in-stream books
        // 402 by the credit_limit vocabulary; the
        // detail twin stopped terminal beside
        // credit limit exceeded), the empty-balance,
        // trial-period-expired, credits-run-out,
        // invoice-is-unpaid, and past-due account
        // states beside unpaid invoice / overdue
        // code beside upgrade your plan. Codes
        // bounded by the detail paren.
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
        // Wave 130 batch A: the reversed overdue/
        // unpaid/past-due, no-funds, empty-wallet,
        // subscription-ended, and membership-
        // expired account states above, and the
        // insufficient/depleted/exhausted balance
        // and inactive/locked/closed/terminated/
        // banned/blocked/suspended account states
        // that already booked 402 as billing
        // wording, stated no clear-account
        // verdict, so the sibling skip and the
        // quota-dead reopen never engaged and
        // siblings re-burned the account.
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
        "balance past due",
        // Wave 131 batch A: the balance/amount-due,
        // is-inactive/is-expired, low/running-low,
        // credits-left-zero, and payment-is-
        // required account states above, and the
        // balance-is-zero / insufficient-credit-
        // balance / organization-deactivated /
        // workspace-suspended states that already
        // booked 402 as billing wording, stated no
        // clear-account verdict, so the sibling
        // skip never engaged.
        "balance due",
        "balance_due",
        "amount due",
        "amount_due",
        "balance is due",
        "amount is due",
        "subscription is inactive",
        "plan is expired",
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
        // Wave 132 batch A: the account states
        // above, and the account/workspace/
        // organization-has-been-suspended/
        // disabled/deactivated/banned/blocked
        // and workspace-deactivated states that
        // already booked 402 as billing wording,
        // stated no clear-account verdict, so
        // the sibling skip never engaged.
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
        // Wave 133 batch A: the account
        // states above, and the balance-is-
        // insufficient, credit-depleted,
        // organization/workspace-is-
        // suspended, user-deactivated/
        // suspended/banned, account-not-
        // active, insufficient-credit,
        // card/payment-has-been-declined,
        // account-is-suspended/banned/
        // blocked, project-has-been-
        // suspended, billing-account-is-
        // suspended, user/organization/
        // workspace-inactive, and
        // allowance-has-been-depleted
        // states that already booked 402
        // (or the allowance 429) as
        // billing/quota wording, stated no
        // clear-account verdict, so the
        // sibling skip never engaged and
        // siblings re-burned the account.
        "low account balance",
        "low_account_balance",
        "credits low",
        "credits have been depleted",
        "credits_have_been_depleted",
        "credits have been exhausted",
        "funds have been depleted",
        "funds have been exhausted",
        "balance has been exhausted",
        "payment method has been declined",
        "charge has been declined",
        "invoice has not been paid",
        "balance outstanding",
        "credit insufficient",
        "credit is insufficient",
        "credits are insufficient",
        "no credit remaining",
        "budget has been exceeded",
        "budget is exceeded",
        "budget was exceeded",
        "suspended due to non-payment",
        "suspended due to nonpayment",
        "account is deactivated",
        "account is disabled",
        "organization is disabled",
        "organization is deactivated",
        "organization is blocked",
        "workspace is disabled",
        "workspace is deactivated",
        "workspace is banned",
        "workspace is blocked",
        "workspace is closed",
        "user is deactivated",
        "user is suspended",
        "user_is_suspended",
        "user is disabled",
        "user is blocked",
        "user is locked",
        "user has been deactivated",
        "user has been banned",
        "user has been disabled",
        "user has been blocked",
        "user has been locked",
        "user has been suspended",
        "project is suspended",
        "project is deactivated",
        "billing is suspended",
        "billing_is_suspended",
        "billing is disabled",
        "account is not active",
        "plan is not active",
        "membership is not active",
        "trial is not active",
        "membership not active",
        "trial not active",
        "user is inactive",
        "subscription has been expired",
        "trial has been expired",
        "plan has been expired",
        "account_is_suspended",
        "balance is insufficient",
        "account balance is too low",
        "credit depleted",
        "credit card has been declined",
        "organization is suspended",
        "workspace is suspended",
        "user deactivated",
        "user suspended",
        "user banned",
        "account not active",
        "account balance insufficient",
        "card has been declined",
        "payment has been declined",
        "account is suspended",
        "account is banned",
        "account is blocked",
        "organization is banned",
        "project has been suspended",
        "project deactivated",
        "billing account is suspended",
        "billing account has been suspended",
        "user inactive",
        "organization inactive",
        "workspace inactive",
        // Wave 134 batch A: the account states
        // above skip siblings as their twins
        // do; the charge-was-declined,
        // invoice-is-overdue, and payment-is-
        // overdue states already booked 402
        // but stated no clear-account verdict,
        // so the sibling skip never engaged.
        "account has expired",
        "account_has_expired",
        "organization has been terminated",
        "organization_has_been_terminated",
        "workspace has been terminated",
        "user has been terminated",
        "project has been terminated",
        "billing has been suspended",
        "billing_has_been_suspended",
        "billing has been disabled",
        "account was suspended",
        "account_was_suspended",
        "account was disabled",
        "account was banned",
        "account was blocked",
        "account was closed",
        "account was locked",
        "account was deactivated",
        "account was terminated",
        "organization was suspended",
        "workspace was suspended",
        "user was suspended",
        "user was banned",
        "subscription was cancelled",
        "subscription_was_cancelled",
        "subscription was canceled",
        "plan was cancelled",
        "trial was cancelled",
        "membership was cancelled",
        "payment method is declined",
        "payment_method_is_declined",
        "payment method was declined",
        "card is declined",
        "card_is_declined",
        "invoice is past due",
        "invoice_is_past_due",
        "bill is overdue",
        "bill is unpaid",
        "balance is running low",
        "balance_is_running_low",
        "funds running low",
        "credits are zero",
        "credits_are_zero",
        "wallet has been depleted",
        "wallet_has_been_depleted",
        "balance is negative",
        "balance_is_negative",
        "amount is overdue",
        "subscription is past due",
        "account is past due",
        "trial is over",
        "trial period ended",
        "subscription period ended",
        "charge was declined",
        "invoice is overdue",
        "payment is overdue",
        "allowance has been depleted",
    ];
    let lower = text.to_ascii_lowercase();
    !is_model_scoped_wording(&lower) && NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// Quota/account wording on an auth status (wave 91
/// batch A, M3): a 401/403 stating this is the account's
/// quota/billing/blocked state, not a dead credential —
/// the key cools by the hinted path (stated wait) and
/// no auth-failure transition fires. Broader than
/// [`is_clear_account_wording`] (credits/balance,
/// account-blocked, generic quota/rate-limit wording
/// all count: on 401/403 the rotation already happens,
/// only the mark and the event differ). Content-filter
/// wording is judged before this and never reaches it.
pub fn is_quota_account_wording(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "quota",
        "resource_exhausted",
        "resource exhausted",
        "free allowance",
        "allowance exhausted",
        "allowance reached",
        "daily limit reached",
        "usage limit reached",
        // Wave 110 batch A: the allowance-window
        // spellings `is_quota_wording` learned.
        "reached your usage limit",
        "usage limit exceeded",
        "daily limit exceeded",
        "monthly limit reached",
        "monthly limit exceeded",
        "rate limit",
        "rate_limit",
        "too many requests",
        "insufficient credits",
        "insufficient credit",
        "credits exhausted",
        "credit exhausted",
        "out of credits",
        "no credits remaining",
        "insufficient balance",
        "balance exhausted",
        "insufficient funds",
        "billing",
        "payment required",
        "payment_required",
        "add credits",
        "account blocked",
        "account_blocked",
        "account is blocked",
        "blocked on this account",
        "account suspended",
        "account_suspended",
        "account is suspended",
        "account disabled",
        "account_disabled",
        "account deactivated",
        "account banned",
        "inference blocked",
        "inference_blocked",
        "inference is blocked",
        "organization suspended",
        "organisation suspended",
        "workspace suspended",
        // Wave 105 batch A: underscore/throttle twins
        // of the same verdicts, as in
        // ACCOUNT_BLOCKED_NEEDLES.
        "insufficient_credits",
        "insufficient_credit",
        "credits_exhausted",
        "credit_exhausted",
        "insufficient_balance",
        "balance_exhausted",
        "insufficient_funds",
        "account_deactivated",
        "account_banned",
        "throttled",
        // Wave 107 batch A: the credit-balance
        // account state on an auth envelope.
        "credit balance is too low",
        "credit balance too low",
        // Wave 108 batch A: credits/spending-limit
        // account states and the squashed token.
        "used all available credits",
        "monthly spending limit",
        "spending limit reached",
        "requires more credits",
        "resourceexhausted",
        // Wave 111 batch A: hyphenated slug twins.
        "resource-exhausted",
        "free-allowance",
        "allowance-exhausted",
        "allowance-reached",
        "daily-limit-reached",
        "usage-limit-reached",
        "usage-limit-exceeded",
        "daily-limit-exceeded",
        "monthly-limit-reached",
        "monthly-limit-exceeded",
        "rate-limit",
        "too-many-requests",
        "insufficient-credits",
        "insufficient-credit",
        "credits-exhausted",
        "credit-exhausted",
        "insufficient-balance",
        "balance-exhausted",
        "insufficient-funds",
        "payment-required",
        "account-blocked",
        "account-suspended",
        "account-disabled",
        "account-deactivated",
        "account-banned",
        "inference-blocked",
        "organization-suspended",
        "organisation-suspended",
        "workspace-suspended",
        "credit-balance-too-low",
        "monthly-spending-limit",
        "spending-limit-reached",
        "requires-more-credits",
        // Wave 112 batch A: dotted slug twins.
        "resource.exhausted",
        "free.allowance",
        "allowance.exhausted",
        "allowance.reached",
        "daily.limit.reached",
        "usage.limit.reached",
        "usage.limit.exceeded",
        "daily.limit.exceeded",
        "monthly.limit.reached",
        "monthly.limit.exceeded",
        "rate.limit",
        "too.many.requests",
        "insufficient.credits",
        "insufficient.credit",
        "credits.exhausted",
        "credit.exhausted",
        "insufficient.balance",
        "balance.exhausted",
        "insufficient.funds",
        "payment.required",
        "account.blocked",
        "account.suspended",
        "account.disabled",
        "account.deactivated",
        "account.banned",
        "inference.blocked",
        "organization.suspended",
        "organisation.suspended",
        "workspace.suspended",
        "credit.balance.too.low",
        "monthly.spending.limit",
        "spending.limit.reached",
        "requires.more.credits",
        // Wave 113 batch A: squashed camelCase
        // typed tokens state the same account state
        // on an auth envelope.
        "freeallowance",
        "allowanceexhausted",
        "allowancereached",
        "dailylimitreached",
        "usagelimitreached",
        "usagelimitexceeded",
        "dailylimitexceeded",
        "monthlylimitreached",
        "monthlylimitexceeded",
        "ratelimit",
        "toomanyrequests",
        "insufficientcredits",
        "insufficientcredit",
        "creditsexhausted",
        "creditexhausted",
        "insufficientbalance",
        "balanceexhausted",
        "insufficientfunds",
        "paymentrequired",
        "accountblocked",
        "accountsuspended",
        "accountdisabled",
        "accountdeactivated",
        "accountbanned",
        "inferenceblocked",
        "organizationsuspended",
        "organisationsuspended",
        "workspacesuspended",
        "creditbalancetoolow",
        "monthlyspendinglimit",
        "spendinglimitreached",
        // Wave 114 batch A: the throttling-error
        // pacing verdict on an auth envelope, as
        // "throttled" already states.
        "throttling error",
        "throttling_error",
        "throttling-error",
        "throttling.error",
        "throttlingerror",
        "requiresmorecredits",
        // Wave 115 batch A: the slow-down / throttle
        // pacing verdict on an auth envelope, as
        // "throttled" already states.
        "slow down",
        "slow_down",
        "slow-down",
        "slow.down",
        "slowdown",
        "throttle error",
        "throttle_error",
        "throttle-error",
        "throttle.error",
        "throttleerror",
        // Wave 119 batch A: bare `throttling`, as
        // the rate-limit verdict judges it.
        "throttling",
        // Wave 120 batch A: the bandwidth/connection
        // pacing verdict on an auth envelope, as
        // `throttling` already states.
        "bandwidth limit exceeded",
        "bandwidth_limit_exceeded",
        "bandwidth-limit-exceeded",
        "bandwidth.limit.exceeded",
        "bandwidthlimitexceeded",
        "bandwidth limit reached",
        "bandwidth_limit_reached",
        "bandwidth-limit-reached",
        "bandwidth.limit.reached",
        "bandwidthlimitreached",
        "bandwidth exceeded",
        "bandwidth_exceeded",
        "bandwidth-exceeded",
        "bandwidth.exceeded",
        "bandwidthexceeded",
        "connection limit exceeded",
        "connection_limit_exceeded",
        "connection-limit-exceeded",
        "connection.limit.exceeded",
        "connectionlimitexceeded",
        "connection limit reached",
        "connection_limit_reached",
        "connection-limit-reached",
        "connection.limit.reached",
        "connectionlimitreached",
        // Wave 121 batch A: the queue/concurrency
        // pacing verdict on an auth envelope, as
        // `bandwidth_limit_exceeded` already states.
        "queue limit exceeded",
        "queue_limit_exceeded",
        "queue-limit-exceeded",
        "queue.limit.exceeded",
        "queuelimitexceeded",
        "concurrent limit exceeded",
        "concurrent_limit_exceeded",
        "concurrent-limit-exceeded",
        "concurrent.limit.exceeded",
        "concurrentlimitexceeded",
        "max concurrency exceeded",
        "max_concurrency_exceeded",
        "max-concurrency-exceeded",
        "max.concurrency.exceeded",
        // Wave 123 batch A: the pacing codes above on an auth envelope, as queue_limit_exceeded already states.
        "requests exceeded",
        "requests_exceeded",
        "requests-exceeded",
        "requests.exceeded",
        "requestsexceeded",
        "tokens exceeded",
        "tokens_exceeded",
        "tokens-exceeded",
        "tokens.exceeded",
        "tokensexceeded",
        "concurrent requests exceeded",
        "concurrent_requests_exceeded",
        "concurrent-requests-exceeded",
        "concurrent.requests.exceeded",
        "concurrentrequestsexceeded",
        "tpm exceeded",
        "tpm_exceeded",
        "tpm-exceeded",
        "tpm.exceeded",
        "tpmexceeded",
        "rpm exceeded",
        "rpm_exceeded",
        "rpm-exceeded",
        "rpm.exceeded",
        "rpmexceeded",
        "rps exceeded",
        "rps_exceeded",
        "rps-exceeded",
        "rps.exceeded",
        "rpsexceeded",
        "requests per second exceeded",
        "requests_per_second_exceeded",
        "requests-per-second-exceeded",
        "requests.per.second.exceeded",
        "requestspersecondexceeded",
        "too many pending requests",
        "too_many_pending_requests",
        "too-many-pending-requests",
        "too.many.pending.requests",
        "toomanypendingrequests",
        "pending requests exceeded",
        "pending_requests_exceeded",
        "pending-requests-exceeded",
        "pending.requests.exceeded",
        "pendingrequestsexceeded",
        "parallel requests exceeded",
        "parallel_requests_exceeded",
        "parallel-requests-exceeded",
        "parallel.requests.exceeded",
        "parallelrequestsexceeded",
        "simultaneous requests exceeded",
        "simultaneous_requests_exceeded",
        "simultaneous-requests-exceeded",
        "simultaneous.requests.exceeded",
        "simultaneousrequestsexceeded",
        "max requests exceeded",
        "max_requests_exceeded",
        "max-requests-exceeded",
        "max.requests.exceeded",
        "maxrequestsexceeded",
        "maximum requests exceeded",
        "maximum_requests_exceeded",
        "maximum-requests-exceeded",
        "maximum.requests.exceeded",
        "maximumrequestsexceeded",
        "calls exceeded",
        "calls_exceeded",
        "calls-exceeded",
        "calls.exceeded",
        "callsexceeded",
        "api calls exceeded",
        "api_calls_exceeded",
        "api-calls-exceeded",
        "api.calls.exceeded",
        "apicallsexceeded",
        "invocations exceeded",
        "invocations_exceeded",
        "invocations-exceeded",
        "invocations.exceeded",
        "invocationsexceeded",
        "connections exceeded",
        "connections_exceeded",
        "connections-exceeded",
        "connections.exceeded",
        "connectionsexceeded",
        "streams exceeded",
        "streams_exceeded",
        "streams-exceeded",
        "streams.exceeded",
        "streamsexceeded",
        "burst limit exceeded",
        "burst_limit_exceeded",
        "burst-limit-exceeded",
        "burst.limit.exceeded",
        "burstlimitexceeded",
        "throughput limit exceeded",
        "throughput_limit_exceeded",
        "throughput-limit-exceeded",
        "throughput.limit.exceeded",
        "throughputlimitexceeded",
        "velocity limit exceeded",
        "velocity_limit_exceeded",
        "velocity-limit-exceeded",
        "velocity.limit.exceeded",
        "velocitylimitexceeded",
        "api limit exceeded",
        "api_limit_exceeded",
        "api-limit-exceeded",
        "api.limit.exceeded",
        "apilimitexceeded",
        "call limit exceeded",
        "call_limit_exceeded",
        "call-limit-exceeded",
        "call.limit.exceeded",
        "calllimitexceeded",
        "invocation limit exceeded",
        "invocation_limit_exceeded",
        "invocation-limit-exceeded",
        "invocation.limit.exceeded",
        "invocationlimitexceeded",
        "execution limit exceeded",
        "execution_limit_exceeded",
        "execution-limit-exceeded",
        "execution.limit.exceeded",
        "executionlimitexceeded",
        "job limit exceeded",
        "job_limit_exceeded",
        "job-limit-exceeded",
        "job.limit.exceeded",
        "joblimitexceeded",
        "task limit exceeded",
        "task_limit_exceeded",
        "task-limit-exceeded",
        "task.limit.exceeded",
        "tasklimitexceeded",
        "session limit exceeded",
        "session_limit_exceeded",
        "session-limit-exceeded",
        "session.limit.exceeded",
        "sessionlimitexceeded",
        "socket limit exceeded",
        "socket_limit_exceeded",
        "socket-limit-exceeded",
        "socket.limit.exceeded",
        "socketlimitexceeded",
        "stream limit exceeded",
        "stream_limit_exceeded",
        "stream-limit-exceeded",
        "stream.limit.exceeded",
        "streamlimitexceeded",
        "channel limit exceeded",
        "channel_limit_exceeded",
        "channel-limit-exceeded",
        "channel.limit.exceeded",
        "channellimitexceeded",
        "maxconcurrencyexceeded",
    ];
    let lower = text.to_ascii_lowercase();
    // Wave 114 batch A: every account-blocked /
    // quota needle is this verdict by definition;
    // judging the mirrored lists directly ends the
    // drift where the underscore organisation /
    // free-allowance forms stated the account fault
    // everywhere except on an auth envelope.
    NEEDLES
        .iter()
        .chain(ACCOUNT_BLOCKED_NEEDLES.iter())
        .chain(QUOTA_NEEDLES.iter())
        .any(|needle| lower.contains(needle))
}

/// The classifier-facing detail text for an upstream
/// error body, shared by every layer that meets one
/// (wave 91 batch A, H1): the driver pre-stream, the
/// stream pump mid-stream, and the commit gate all judge
/// the same string, so a typed verdict cannot classify
/// one way in-stream and as a generic terminal 400
/// pre-stream. The message (`error.message`, a string
/// error/body, or a top-level `message`) carries every
/// distinct bounded machine token beside it —
/// `error.code` (string, or numeric when it differs
/// from the HTTP status), `error.type`, `error.status`,
/// and Google `error.details[]` reason/code/type —
/// appended as `(code: …)` when the message does not
/// already carry it: typed `content_filter` /
/// `insufficient_quota` / `RESOURCE_EXHAUSTED` stated
/// only there was dropped pre-stream and the generic
/// message read terminal. HTML error pages (auth walls,
/// CDN blocks) are replaced with a clean sentence: raw
/// markup in the client-facing message is useless and
/// leaks upstream page internals. A body with no
/// message renders compactly. Truncation keeps head and
/// tail (wave 91 batch A, L2): wording past the cap —
/// a quota verdict at the end of a long message — was
/// invisible to the classifier.
pub fn error_detail(body: &serde_json::Value, status: u16) -> String {
    fn truncate(s: &str) -> String {
        const MAX: usize = 300;
        const HEAD: usize = 180;
        let count = s.chars().count();
        if count <= MAX {
            s.to_string()
        } else {
            let head: String = s.chars().take(HEAD).collect();
            let tail: String = s.chars().skip(count - (MAX - HEAD - 1)).collect();
            format!("{head}…{tail}")
        }
    }
    // Scrub before truncating (wave 89 batch A): a key
    // straddling the cap would otherwise leave a partial
    // tail too short for the prefix rule to catch.
    let clean = |s: &str| -> String {
        if s.trim_start().starts_with('<') {
            format!("upstream returned a non-JSON error response (HTTP {status})")
        } else {
            truncate(&scrub_upstream_error_message(s))
        }
    };
    fn bounded_token(raw: &str) -> Option<String> {
        // Wave 106 batch A: AWS `__type`
        // (`com.amazonaws...#ThrottlingException`) and
        // Google `@type` (`type.googleapis.com/google.
        // rpc.QuotaFailure`) state the verdict in the
        // final segment; the whole value failed the
        // token charset and was dropped.
        let raw = raw.rsplit('#').next().unwrap_or(raw);
        let raw = raw.rsplit('/').next().unwrap_or(raw);
        let token = raw.trim();
        // The generic envelope type states no verdict.
        if token.is_empty()
            || token.eq_ignore_ascii_case("error")
            || token.chars().count() > 64
            || !token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
        {
            return None;
        }
        Some(token.to_string())
    }
    fn push_tokens(tokens: &mut Vec<String>, value: &serde_json::Value, status: u16) {
        for field in [
            "code",
            "type",
            "status",
            "reason",
            "error_code",
            "errorCode",
            "error_type",
            "errorType",
            // Wave 107 batch A: the status-field
            // spellings state the same typed verdict.
            "status_code",
            "statusCode",
            "http_status",
            "httpStatus",
            "__type",
            "@type",
            // Wave 108 batch A: the JS-style `name`
            // typed field and the remaining numeric
            // field spellings.
            "name",
            "err_code",
            "http_code",
            "httpCode",
            // Wave 116 batch A: the remaining typed
            // field spellings.
            "errCode",
            "error-code",
            "error_name",
            "errorName",
            "http_status_code",
            "httpStatusCode",
            "error_status",
            "errorStatus",
            "response_code",
            "responseCode",
            "failure_code",
            "failureCode",
            "fault_code",
            "status_text",
            "errorcode",
            "failure_reason",
            "failureReason",
            "error_reason",
            "errorReason",
            "error_subcode",
            "errorSubcode",
            "subcode",
            // Wave 118 batch A: SOAP faultcode and
            // camelCase status-text typed fields.
            "faultcode",
            "faultCode",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba field spellings.
            "Code",
            "Type",
            // Wave 120 batch A: HubSpot `category`
            // and Stripe `decline_code` typed fields.
            "category",
            "error_category",
            "errorCategory",
            "decline_code",
            "declineCode",
            // Wave 121 batch A: exception-type /
            // error-class typed fields state the
            // same verdict as `error_type`.
            "exception_type",
            "exceptionType",
            "error_class",
            "errorClass",
            "error_kind",
            "errorKind",
            "sub_status",
            "subStatus",
            "http_response_code",
            "httpResponseCode",
            "response_status",
            "responseStatus",
            "err_type",
            "errType",
            "upstream_status",
            "upstreamStatus",
            "upstream_code",
            "upstreamCode",
            "provider_code",
            "providerCode",
            "provider_status",
            "providerStatus",
            "gateway_code",
            "gatewayCode",
            "reason_code",
            "reasonCode",
            "fault_type",
            "faultType",
            "exception_code",
            "exceptionCode",
            "exception_name",
            "exceptionName",
            "http_error_code",
            "httpErrorCode",
            "upstream_status_code",
            "upstreamStatusCode",
            "provider_status_code",
            "providerStatusCode",
            // Wave 123 batch A: kind/result-code/downstream/backend/service typed fields.
            "kind",
            "status_name",
            "statusName",
            "result_code",
            "resultCode",
            "return_code",
            "returnCode",
            "reason_type",
            "reasonType",
            "failure_type",
            "failureType",
            "failure_kind",
            "failureKind",
            "problem_type",
            "problemType",
            "issue_type",
            "issueType",
            "cause_type",
            "causeType",
            "upstream_type",
            "upstreamType",
            "provider_type",
            "providerType",
            "gateway_type",
            "gatewayType",
            "downstream_code",
            "downstreamCode",
            "downstream_status",
            "downstreamStatus",
            "backend_code",
            "backendCode",
            "service_code",
            "serviceCode",
            "api_code",
            "apiCode",
            "platform_code",
            "platformCode",
            "vendor_code",
            "vendorCode",
            "origin_code",
            "originCode",
            "original_code",
            "originalCode",
            "raw_code",
            "rawCode",
            "inner_code",
            "innerCode",
            "nested_code",
            "nestedCode",
            "sub_error_code",
            "subErrorCode",
            "child_error_code",
            "childErrorCode",
            "failure_status",
            "failureStatus",
            "fault_status",
            "faultStatus",
            "exception_status",
            "exceptionStatus",
            "error_slug",
            "errorSlug",
            "type_code",
            "typeCode",
            "type_name",
            "typeName",
            "code_name",
            "codeName",
            "code_type",
            "codeType",
            "status_type",
            "statusType",
            "status_kind",
            "statusKind",
            "result_status",
            "resultStatus",
            "result_type",
            "resultType",
            "failure_class",
            "failureClass",
            "fault_class",
            "faultClass",
            "exception_class",
            "exceptionClass",
            "cause_code",
            "causeCode",
            "service_status",
            "serviceStatus",
            "api_status",
            "apiStatus",
            "platform_status",
            "platformStatus",
            "vendor_status",
            // Wave 130 batch A: error-id/key/
            // state and slug typed fields state
            // the same verdict as error_code.
            "error_id",
            "errorId",
            "error_key",
            "errorKey",
            "error_state",
            "errorState",
            "state",
            "slug",
            "classification",
            "subtype",
            "sub_code",
            "subCode",
            "vendorStatus",
        ] {
            match value.get(field) {
                Some(serde_json::Value::String(raw)) => {
                    // Wave 108 batch A: a status string
                    // carrying its reason phrase states
                    // the numeric verdict as a token.
                    if let Some(code) = numeric_code_value(&serde_json::Value::String(raw.clone()))
                    {
                        if (100..=999).contains(&code) && code != u64::from(status) {
                            let token = code.to_string();
                            if !tokens.contains(&token) {
                                tokens.push(token);
                            }
                            continue;
                        }
                    }
                    if let Some(token) = bounded_token(raw) {
                        // A string numeric code restating
                        // the HTTP status adds nothing.
                        if token.parse::<u16>().ok() != Some(status)
                            && !tokens.iter().any(|t| t.eq_ignore_ascii_case(&token))
                        {
                            tokens.push(token);
                        }
                    }
                }
                Some(number @ serde_json::Value::Number(_)) => {
                    // Wave 107 batch A: a float code
                    // (`429.0`) states the same verdict.
                    if let Some(code) = numeric_code_value(number) {
                        if (100..=999).contains(&code) && code != u64::from(status) {
                            let token = code.to_string();
                            if !tokens.contains(&token) {
                                tokens.push(token);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let detail_objects: Vec<&serde_json::Value> = match value.get("details") {
            Some(serde_json::Value::Array(details)) => details.iter().collect(),
            // Wave 105 batch A: `details` as one object
            // states the same typed verdict as the array.
            Some(detail @ serde_json::Value::Object(_)) => vec![detail],
            _ => Vec::new(),
        };
        for detail in detail_objects {
            for field in [
                "reason",
                "code",
                "type",
                "error_code",
                "errorCode",
                "__type",
                "@type",
                "errCode",
                "error_name",
                "errorName",
                "error_status",
                "errorStatus",
                // Wave 117 batch A: Apigee errorcode
                // and reason-shaped typed fields.
                "errorcode",
                "failure_reason",
                "failureReason",
                "error_reason",
                "errorReason",
                "error_subcode",
                "errorSubcode",
                "subcode",
                // Wave 118 batch A: SOAP faultcode and
                // camelCase status-text typed fields.
                "faultcode",
                "faultCode",
                "statusText",
                "desc",
                "content",
                "value",
                "label",
                "debug_message",
                "detail_text",
                "text_message",
                "Code",
                "Message",
                "detail_message",
                "detailMessage",
                "display_message",
                "displayMessage",
                "user_message",
                "userMessage",
                "developer_message",
                "developerMessage",
                "message_text",
                "messageText",
                "upstream_message",
                "upstreamMessage",
                "provider_message",
                "providerMessage",
                "error_detail",
                // Wave 123 batch A: reason/failure/summary/public/client message fields.
                "reason_message",
                "reasonMessage",
                "failure_message",
                "failureMessage",
                "fault_message",
                "faultMessage",
                "exception_message",
                "exceptionMessage",
                "cause_message",
                "causeMessage",
                "root_cause_message",
                "rootCauseMessage",
                "summary",
                "error_summary",
                "errorSummary",
                "short_message",
                "shortMessage",
                "long_message",
                "longMessage",
                "full_message",
                "fullMessage",
                "raw_message",
                "rawMessage",
                "original_message",
                "originalMessage",
                "nested_message",
                "nestedMessage",
                "inner_message",
                "innerMessage",
                "child_message",
                "childMessage",
                "public_message",
                "publicMessage",
                "client_message",
                "clientMessage",
                "friendly_message",
                "friendlyMessage",
                "human_message",
                "humanMessage",
                "readable_message",
                "readableMessage",
                "localized_message",
                "localizedMessage",
                "problem_message",
                "problemMessage",
                "issue_message",
                "issueMessage",
                "service_message",
                "serviceMessage",
                "api_message",
                "apiMessage",
                "platform_message",
                "platformMessage",
                "vendor_message",
                "vendorMessage",
                "result_message",
                "resultMessage",
                "response_message",
                "responseMessage",
                "status_detail",
                "statusDetail",
                "message_detail",
                "messageDetail",
                "message_body",
                "messageBody",
                "message_content",
                "messageContent",
                "explanation",
                "reason_text",
                "hint",
                "note",
                "err",
                "error_string",
                "msg_text",
                "status_text",
                "statusText",
                "desc",
                "content",
                "value",
                "label",
                "debug_message",
                "detail_text",
                "text_message",
                "text",
                "failure_reason",
                "error_reason",
                "reasonText",
                "error_explanation",
                "errorExplanation",
            ] {
                if let Some(token) = detail
                    .get(field)
                    .and_then(serde_json::Value::as_str)
                    .and_then(bounded_token)
                {
                    if !tokens.iter().any(|t| t.eq_ignore_ascii_case(&token)) {
                        tokens.push(token);
                    }
                }
            }
        }
        // Wave 105 batch A: the FastAPI `detail` object
        // and `errors[]` entries state the typed verdict
        // the same way (the stated-wait and content
        // readers judge both); a generic message beside
        // an `errors[]` quota code classified terminal
        // and stopped the chain.
        // Wave 116 batch A: the Azure `innererror`
        // and the other standard containers state it
        // in their entries too.
        for field in [
            "detail",
            "details",
            "errors",
            "error",
            "error_details",
            "error_chain",
            "errorChain",
            "errordetails",
            "innererror",
            "inner_error",
            "data",
            "result",
            "fault",
            "exception",
            "cause",
            "metadata",
            "extensions",
            "error_info",
            "info",
            "errorInfo",
            // Wave 118 batch A: camelCase and
            // root-cause container spellings.
            "innerError",
            "errorDetails",
            "errorDetail",
            "error_detail",
            "sub_error",
            "subError",
            "root_cause",
            "rootCause",
            "caused_by",
            "causedBy",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba envelope containers.
            "Response",
            "Error",
            // Wave 121 batch A: the Responses-API
            // `response.error` and gateway
            // `upstream_error`/`provider_error`
            // envelope containers state the verdict
            // in their entries, as `Response.Error`
            // already did.
            "response",
            "upstream_error",
            "upstreamError",
            "provider_error",
            "providerError",
            "raw_error",
            "rawError",
            "original_error",
            "originalError",
            "nested_error",
            "nestedError",
            "error_response",
            "errorResponse",
            "inner_exception",
            "innerException",
            "gateway_error",
            "gatewayError",
            "downstream_error",
            "downstreamError",
            // Wave 123 batch A: problem/failure/child-error/wrapped/response-error containers.
            "problem",
            "issue",
            "failure",
            "error_list",
            "errorList",
            "error_object",
            "errorObject",
            "error_body",
            "errorBody",
            "error_payload",
            "errorPayload",
            "error_data",
            "errorData",
            "error_result",
            "errorResult",
            "causes",
            // Wave 127 batch A: plural error
            // containers beside errors/causes.
            "exceptions",
            "failures",
            "problems",
            "issues",
            "faults",
            // Wave 128 batch A: diagnostics/violations/
            // reasons/messages containers and the
            // payload/body wrappers beside errors/causes.
            "diagnostics",
            "violations",
            "reasons",
            "messages",
            "payload",
            "body",
            "output",
            "envelope",
            "meta",
            // Wave 130 batch A: a stated wait
            // nested under a headers object paced
            // nothing beside the meta wrapper.
            "headers",
            "inner",
            "nested",
            "child_error",
            "childError",
            "suberror",
            "sub_errors",
            "subErrors",
            "wrapped_error",
            "wrappedError",
            "underlying_error",
            "underlyingError",
            "source_error",
            "sourceError",
            "base_error",
            "baseError",
            "parent_error",
            "parentError",
            "error_envelope",
            "errorEnvelope",
            "problem_detail",
            "problemDetail",
            "problem_details",
            "problemDetails",
            "root_error",
            "rootError",
            "outer_error",
            "outerError",
            "external_error",
            "externalError",
            "response_error",
            "responseError",
            "http_error",
            "httpError",
            "service_error",
            "serviceError",
            "api_error",
            "apiError",
            "platform_error",
            "platformError",
            "vendor_error",
            "vendorError",
            "upstream_response",
            "upstreamResponse",
            "provider_response",
            "providerResponse",
            "gateway_response",
            "gatewayResponse",
            "response_body",
            "responseBody",
        ] {
            match value.get(field) {
                Some(child @ serde_json::Value::Object(_)) => {
                    push_tokens(tokens, child, status);
                }
                Some(serde_json::Value::Array(entries)) => {
                    for entry in entries {
                        if entry.is_object() {
                            push_tokens(tokens, entry, status);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(entries) = value.as_array() {
            for entry in entries {
                if entry.is_object() {
                    push_tokens(tokens, entry, status);
                }
            }
        }
    }
    /// The message a value states, under any of the
    /// message-field spellings (wave 108 batch A:
    /// `error_message` / `errorMessage` /
    /// `error_description` beside `message`).
    fn message_of(value: &serde_json::Value) -> Option<&str> {
        [
            "message",
            "error_message",
            "errorMessage",
            "error_description",
            "errorDescription",
            // Wave 116 batch A: message-field spellings.
            "msg",
            "description",
            "title",
            "faultstring",
            "errmsg",
            "errMsg",
            "statusMessage",
            "status_message",
            "error_text",
            // Wave 118 batch A: camelCase message
            // field spellings.
            "errorText",
            "err_msg",
            "error_msg",
            "errMessage",
            "err_message",
            "errorMsg",
            "faultString",
            "fault_string",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba message spelling.
            "Message",
            "detail_message",
            "detailMessage",
            "display_message",
            "displayMessage",
            "user_message",
            "userMessage",
            "developer_message",
            "developerMessage",
            "message_text",
            "messageText",
            "upstream_message",
            "upstreamMessage",
            "provider_message",
            "providerMessage",
            "error_detail",
            // Wave 123 batch A: reason/failure/summary/public/client message fields.
            "reason_message",
            "reasonMessage",
            "failure_message",
            "failureMessage",
            "fault_message",
            "faultMessage",
            "exception_message",
            "exceptionMessage",
            "cause_message",
            "causeMessage",
            "root_cause_message",
            "rootCauseMessage",
            "summary",
            "error_summary",
            "errorSummary",
            "short_message",
            "shortMessage",
            "long_message",
            "longMessage",
            "full_message",
            "fullMessage",
            "raw_message",
            "rawMessage",
            "original_message",
            "originalMessage",
            "nested_message",
            "nestedMessage",
            "inner_message",
            "innerMessage",
            "child_message",
            "childMessage",
            "public_message",
            "publicMessage",
            "client_message",
            "clientMessage",
            "friendly_message",
            "friendlyMessage",
            "human_message",
            "humanMessage",
            "readable_message",
            "readableMessage",
            "localized_message",
            "localizedMessage",
            "problem_message",
            "problemMessage",
            "issue_message",
            "issueMessage",
            "service_message",
            "serviceMessage",
            "api_message",
            "apiMessage",
            "platform_message",
            "platformMessage",
            "vendor_message",
            "vendorMessage",
            "result_message",
            "resultMessage",
            "response_message",
            "responseMessage",
            "status_detail",
            "statusDetail",
            "message_detail",
            "messageDetail",
            "message_body",
            "messageBody",
            "message_content",
            "messageContent",
            "explanation",
            "reason_text",
            "hint",
            "note",
            "err",
            "error_string",
            "msg_text",
            "status_text",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            "text",
            "failure_reason",
            "error_reason",
            "reasonText",
            "error_explanation",
            "errorExplanation",
        ]
        .iter()
        .find_map(|field| {
            value
                .get(field)
                .and_then(serde_json::Value::as_str)
                .or_else(|| {
                    // Wave 121 batch A: OData message object.
                    value
                        .get(field)
                        .and_then(|message| message.get("value"))
                        .and_then(serde_json::Value::as_str)
                })
        })
    }
    /// Secondary verdict text beside the message: a
    /// `detail` string or an `errors[]` entry message
    /// at either level (wave 105 batch A).
    fn push_secondary<'a>(texts: &mut Vec<&'a str>, value: &'a serde_json::Value) {
        // Wave 108 batch A: a description/message
        // spelling beside the primary message (the
        // OAuth `error_description` beside a string
        // `error` code) is secondary verdict text.
        for field in [
            "error_description",
            "errorDescription",
            "error_message",
            "errorMessage",
            // Wave 116 batch A: message-field
            // spellings beside the primary message.
            "msg",
            "description",
            "title",
            "faultstring",
            "errmsg",
            "errMsg",
            "statusMessage",
            "status_message",
            "error_text",
            // Wave 118 batch A: camelCase message
            // field spellings.
            "errorText",
            "err_msg",
            "error_msg",
            "errMessage",
            "err_message",
            "errorMsg",
            "faultString",
            "fault_string",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba message spelling.
            "Message",
            "detail_message",
            "detailMessage",
            "display_message",
            "displayMessage",
            "user_message",
            "userMessage",
            "developer_message",
            "developerMessage",
            "message_text",
            "messageText",
            "upstream_message",
            "upstreamMessage",
            "provider_message",
            "providerMessage",
            "error_detail",
            // Wave 123 batch A: reason/failure/summary/public/client message fields.
            "reason_message",
            "reasonMessage",
            "failure_message",
            "failureMessage",
            "fault_message",
            "faultMessage",
            "exception_message",
            "exceptionMessage",
            "cause_message",
            "causeMessage",
            "root_cause_message",
            "rootCauseMessage",
            "summary",
            "error_summary",
            "errorSummary",
            "short_message",
            "shortMessage",
            "long_message",
            "longMessage",
            "full_message",
            "fullMessage",
            "raw_message",
            "rawMessage",
            "original_message",
            "originalMessage",
            "nested_message",
            "nestedMessage",
            "inner_message",
            "innerMessage",
            "child_message",
            "childMessage",
            "public_message",
            "publicMessage",
            "client_message",
            "clientMessage",
            "friendly_message",
            "friendlyMessage",
            "human_message",
            "humanMessage",
            "readable_message",
            "readableMessage",
            "localized_message",
            "localizedMessage",
            "problem_message",
            "problemMessage",
            "issue_message",
            "issueMessage",
            "service_message",
            "serviceMessage",
            "api_message",
            "apiMessage",
            "platform_message",
            "platformMessage",
            "vendor_message",
            "vendorMessage",
            "result_message",
            "resultMessage",
            "response_message",
            "responseMessage",
            "status_detail",
            "statusDetail",
            "message_detail",
            "messageDetail",
            "message_body",
            "messageBody",
            "message_content",
            "messageContent",
            "explanation",
            "reason_text",
            "hint",
            "note",
            "err",
            "error_string",
            "msg_text",
            "status_text",
            "statusText",
            "desc",
            "content",
            "value",
            "label",
            "debug_message",
            "detail_text",
            "text_message",
            "text",
            "failure_reason",
            "error_reason",
            "reasonText",
            "error_explanation",
            "errorExplanation",
        ] {
            if let Some(text) = value.get(field).and_then(serde_json::Value::as_str) {
                texts.push(text);
            }
        }
        // Wave 116 batch A: a prose `reason` beside
        // the message is secondary verdict text; a
        // code-shaped reason already rides as the
        // appended token.
        if let Some(text) = value.get("reason").and_then(serde_json::Value::as_str) {
            if text.contains(' ') {
                texts.push(text);
            }
        }
        // Wave 116 batch A: every standard
        // container states secondary verdict text
        // in its entries, as `detail`/`errors`/
        // `details`/`extensions` already did.
        for field in [
            "detail",
            "details",
            "errors",
            "error",
            "error_details",
            "error_chain",
            "errorChain",
            "errordetails",
            "innererror",
            "inner_error",
            "data",
            "result",
            "fault",
            "exception",
            "cause",
            "metadata",
            "extensions",
            "error_info",
            "info",
            "errorInfo",
            // Wave 118 batch A: camelCase and
            // root-cause container spellings.
            "innerError",
            "errorDetails",
            "errorDetail",
            "error_detail",
            "sub_error",
            "subError",
            "root_cause",
            "rootCause",
            "caused_by",
            "causedBy",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba envelope containers.
            "Response",
            "Error",
            // Wave 121 batch A: the Responses-API
            // `response.error` and gateway
            // `upstream_error`/`provider_error`
            // envelope containers state the verdict
            // in their entries, as `Response.Error`
            // already did.
            "response",
            "upstream_error",
            "upstreamError",
            "provider_error",
            "providerError",
            "raw_error",
            "rawError",
            "original_error",
            "originalError",
            "nested_error",
            "nestedError",
            "error_response",
            "errorResponse",
            "inner_exception",
            "innerException",
            "gateway_error",
            "gatewayError",
            "downstream_error",
            "downstreamError",
            // Wave 123 batch A: problem/failure/child-error/wrapped/response-error containers.
            "problem",
            "issue",
            "failure",
            "error_list",
            "errorList",
            "error_object",
            "errorObject",
            "error_body",
            "errorBody",
            "error_payload",
            "errorPayload",
            "error_data",
            "errorData",
            "error_result",
            "errorResult",
            "causes",
            // Wave 127 batch A: plural error
            // containers beside errors/causes.
            "exceptions",
            "failures",
            "problems",
            "issues",
            "faults",
            // Wave 128 batch A: diagnostics/violations/
            // reasons/messages containers and the
            // payload/body wrappers beside errors/causes.
            "diagnostics",
            "violations",
            "reasons",
            "messages",
            "payload",
            "body",
            "output",
            "envelope",
            "meta",
            // Wave 130 batch A: a stated wait
            // nested under a headers object paced
            // nothing beside the meta wrapper.
            "headers",
            "inner",
            "nested",
            "child_error",
            "childError",
            "suberror",
            "sub_errors",
            "subErrors",
            "wrapped_error",
            "wrappedError",
            "underlying_error",
            "underlyingError",
            "source_error",
            "sourceError",
            "base_error",
            "baseError",
            "parent_error",
            "parentError",
            "error_envelope",
            "errorEnvelope",
            "problem_detail",
            "problemDetail",
            "problem_details",
            "problemDetails",
            "root_error",
            "rootError",
            "outer_error",
            "outerError",
            "external_error",
            "externalError",
            "response_error",
            "responseError",
            "http_error",
            "httpError",
            "service_error",
            "serviceError",
            "api_error",
            "apiError",
            "platform_error",
            "platformError",
            "vendor_error",
            "vendorError",
            "upstream_response",
            "upstreamResponse",
            "provider_response",
            "providerResponse",
            "gateway_response",
            "gatewayResponse",
            "response_body",
            "responseBody",
        ] {
            match value.get(field) {
                Some(serde_json::Value::String(text))
                    // Wave 121 batch A: a string
                    // container states the verdict as
                    // its object/array twin does
                    // (`details: "insufficient_quota"`
                    // read as a generic fault).
                    if matches!(
                        field,
                        "detail"
                            | "details"
                            | "errors"
                            | "error"
                            | "error_details"
                            | "error_chain"
                            | "errorChain"
                            | "errordetails"
                            | "innererror"
                            | "inner_error"
                            | "data"
                            | "result"
                            | "fault"
                            | "exception"
                            | "cause"
                            | "metadata"
                            | "extensions"
                            | "error_info"
                            | "info"
                            | "errorInfo"
                            | "innerError"
                            | "errorDetails"
                            | "errorDetail"
                            | "error_detail"
                            | "sub_error"
                            | "subError"
                            | "root_cause"
                            | "rootCause"
                            | "caused_by"
                            | "causedBy"
                            | "Response"
                            | "Error"
                            | "response"
                            | "upstream_error"
                            | "upstreamError"
                            | "provider_error"
                            | "providerError"
                            | "raw_error"
                            | "rawError"
                            | "original_error"
                            | "originalError"
                            | "nested_error"
                            | "nestedError"
                            | "error_response"
                            | "errorResponse"
                            | "inner_exception"
                            | "innerException"
                            | "gateway_error"
                            | "gatewayError"
                            | "downstream_error"
                            | "downstreamError"
                            | "problem"
                            | "issue"
                            | "failure"
                            | "error_list"
                            | "errorList"
                            | "error_object"
                            | "errorObject"
                            | "error_body"
                            | "errorBody"
                            | "error_payload"
                            | "errorPayload"
                            | "error_data"
                            | "errorData"
                            | "error_result"
                            | "errorResult"
                            | "causes"
                            | "exceptions"
                            | "failures"
                            | "problems"
                            | "issues"
                            | "faults"
                            // Wave 128 batch A: diagnostics/violations/
                            // reasons/messages containers and the
                            // payload/body wrappers beside errors/causes.
                            | "diagnostics"
                            | "violations"
                            | "reasons"
                            | "messages"
                            | "payload"
                            | "body"
                            | "output"
                            | "envelope"
                            | "meta"
                            | "inner"
                            | "nested"
                            | "child_error"
                            | "childError"
                            | "suberror"
                            | "sub_errors"
                            | "subErrors"
                            | "wrapped_error"
                            | "wrappedError"
                            | "underlying_error"
                            | "underlyingError"
                            | "source_error"
                            | "sourceError"
                            | "base_error"
                            | "baseError"
                            | "parent_error"
                            | "parentError"
                            | "error_envelope"
                            | "errorEnvelope"
                            | "problem_detail"
                            | "problemDetail"
                            | "problem_details"
                            | "problemDetails"
                            | "root_error"
                            | "rootError"
                            | "outer_error"
                            | "outerError"
                            | "external_error"
                            | "externalError"
                            | "response_error"
                            | "responseError"
                            | "http_error"
                            | "httpError"
                            | "service_error"
                            | "serviceError"
                            | "api_error"
                            | "apiError"
                            | "platform_error"
                            | "platformError"
                            | "vendor_error"
                            | "vendorError"
                            | "upstream_response"
                            | "upstreamResponse"
                            | "provider_response"
                            | "providerResponse"
                            | "gateway_response"
                            | "gatewayResponse"
                            | "response_body"
                            | "responseBody"
                    ) =>
                {
                    texts.push(text);
                }
                Some(child @ serde_json::Value::Object(_)) => {
                    if let Some(text) = message_of(child) {
                        texts.push(text);
                    }
                    push_secondary(texts, child);
                }
                Some(serde_json::Value::Array(entries)) => {
                    for entry in entries {
                        match entry {
                            serde_json::Value::Object(_) => {
                                if let Some(text) = message_of(entry) {
                                    texts.push(text);
                                }
                                push_secondary(texts, entry);
                            }
                            serde_json::Value::String(text) => texts.push(text),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(entries) = value.as_array() {
            for entry in entries {
                match entry {
                    serde_json::Value::Object(_) => {
                        if let Some(text) = message_of(entry) {
                            texts.push(text);
                        }
                        push_secondary(texts, entry);
                    }
                    serde_json::Value::String(text) => texts.push(text),
                    _ => {}
                }
            }
        }
    }
    if let Some(text) = body.as_str() {
        return clean(text);
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut secondary: Vec<&str> = Vec::new();
    let message = match body.get("error") {
        Some(error @ serde_json::Value::Object(_)) => {
            push_tokens(&mut tokens, error, status);
            // Top-level `errors[]` / `detail` beside the
            // error object state the same verdict
            // (wave 105 batch A).
            push_tokens(&mut tokens, body, status);
            push_secondary(&mut secondary, error);
            push_secondary(&mut secondary, body);
            message_of(error).or_else(|| message_of(body))
        }
        Some(serde_json::Value::String(text)) => {
            push_tokens(&mut tokens, body, status);
            push_secondary(&mut secondary, body);
            Some(text.as_str())
        }
        _ => {
            push_tokens(&mut tokens, body, status);
            push_secondary(&mut secondary, body);
            message_of(body)
        }
    };
    // A verdict stated only in a container message
    // (`errors: {message: …}`, `detail: [{message:
    // …}]`) is the message, not raw JSON for the
    // client (wave 107 batch A).
    let message = message.or_else(|| secondary.first().copied());
    let Some(message) = message else {
        return truncate(&scrub_upstream_error_message(&body.to_string()));
    };
    let mut detail = clean(message);
    for text in secondary {
        let cleaned = clean(text);
        if !cleaned.is_empty()
            && !detail
                .to_ascii_lowercase()
                .contains(&cleaned.to_ascii_lowercase())
        {
            detail.push_str(": ");
            detail.push_str(&cleaned);
        }
    }
    let lower = detail.to_ascii_lowercase();
    for token in tokens {
        if !lower.contains(&token.to_ascii_lowercase()) {
            detail.push_str(&format!(" (code: {token})"));
        }
    }
    detail
}

/// The classifier-facing detail for an in-stream error
/// payload: [`error_detail`] on the error object itself,
/// so mid-stream and pre-stream judge identically.
pub fn in_stream_error_detail(error: &serde_json::Value, status: u16) -> String {
    error_detail(error, status)
}

#[cfg(test)]
mod in_stream_error_status_tests {
    use super::{
        in_stream_error_detail, in_stream_error_status, parse_stated_wait,
        scrub_upstream_error_message,
    };
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn typed_vocabulary_and_numeric_code_classify() {
        assert_eq!(
            in_stream_error_status(&json!({"type": "authentication_error"})),
            (401, None)
        );
        assert_eq!(
            in_stream_error_status(&json!({"type": "rate_limit_error", "retry_after": 120})),
            (429, Some(Duration::from_secs(120)))
        );
        assert_eq!(
            in_stream_error_status(&json!({"code": 529, "type": "api_error"})),
            (529, None)
        );
        assert_eq!(
            in_stream_error_status(&json!({"status": "RESOURCE_EXHAUSTED"})),
            (429, None)
        );
        assert_eq!(
            in_stream_error_status(&json!({"type": "api_error", "message": "boom"})),
            (502, None)
        );
    }

    #[test]
    fn typed_context_invalid_model_and_quota_vocabulary() {
        // Wave 89 batch B: typed in-stream vocabulary for
        // candidate-scoped shapes, and a numeric 400 must not
        // override a typed quota/billing verdict.
        for (error, want) in [
            (json!({"type": "context_length_exceeded"}), 400),
            (json!({"code": "context_length_exceeded"}), 400),
            (json!({"type": "invalid_model"}), 400),
            (json!({"code": "unknown_model"}), 400),
            (json!({"code": 400, "type": "insufficient_quota"}), 429),
            (json!({"code": 422, "type": "billing_error"}), 402),
            // Wave 93 batch A: typed rate/overload/auth
            // vocabulary under a generic numeric, parity
            // with the pre-stream effective status.
            (json!({"code": 400, "type": "rate_limit_error"}), 429),
            (json!({"code": 409, "type": "overloaded_error"}), 529),
            (json!({"code": 422, "type": "authentication_error"}), 401),
            (json!({"code": 400, "type": "invalid_api_key"}), 401),
            (json!({"code": 400, "type": "context_length_exceeded"}), 400),
            (json!({"code": 400, "type": "invalid_model"}), 400),
            // A specific numeric still wins over generic type.
            (json!({"code": 503, "type": "api_error"}), 503),
        ] {
            assert_eq!(in_stream_error_status(&error), (want, None), "{error}");
        }
    }

    #[test]
    fn string_shaped_error_classifies_by_its_wording() {
        // Wave 76 audit: a string error states no type/code,
        // so its wording is the only evidence; it used to
        // fall through to a generic 502.
        assert_eq!(
            in_stream_error_status(&json!("rate limit exceeded, retry later")),
            (429, None)
        );
        assert_eq!(
            in_stream_error_status(&json!("model exploded")),
            (502, None)
        );
    }

    #[test]
    fn upstream_error_credentials_scrub_wave89() {
        // Wave 89 batch A: an upstream echoing the presented
        // credential in its refusal relayed it verbatim to
        // the client and the logs. Every credential shape
        // goes; the quota wording the classifier judges
        // stays. Fixtures assembled from fragments.
        let key = format!("sk-{}", "abc123_def456-ghi789_jkl012-mno345");
        let cases: Vec<(String, &str)> = vec![
            (
                format!("quota exceeded for key {key}, retry in 60 seconds"),
                "quota exceeded for key [redacted], retry in 60 seconds",
            ),
            (
                "invalid Authorization: Bearer abc123.def456-ghi789".into(),
                "invalid Authorization: Bearer [redacted]",
            ),
            (
                "GET https://api.example/v1?key=abc123secret&model=m failed".into(),
                "GET https://api.example/v1?key=[redacted]&model=m failed",
            ),
            (
                "api_key=abc123secret rejected".into(),
                "api_key=[redacted] rejected",
            ),
            (
                "connect https://user:hunter2pass@api.example/v1 refused".into(),
                "connect https://[redacted]@api.example/v1 refused",
            ),
            (
                format!("token ghp_{} revoked", "abc123def456ghi789jkl012"),
                "token [redacted] revoked",
            ),
            // Wave 91 batch C defence in depth: provider
            // key prefixes the shape list missed.
            (
                format!("invalid key gsk_{}", "abc123def456ghi789jkl012mno345"),
                "invalid key [redacted]",
            ),
            (
                format!("invalid key nvapi-{}", "abc123def456ghi789jkl012mno345"),
                "invalid key [redacted]",
            ),
            (
                format!("invalid key xai-{}", "abc123def456ghi789jkl012mno345"),
                "invalid key [redacted]",
            ),
            (
                format!("invalid key pplx-{}", "abc123def456ghi789jkl012mno345"),
                "invalid key [redacted]",
            ),
            (
                format!("invalid key csk-{}", "abc123def456ghi789jkl012mno345"),
                "invalid key [redacted]",
            ),
            (
                format!("invalid key hf_{}", "abc123def456ghi789jkl012mno345"),
                "invalid key [redacted]",
            ),
            (
                format!("invalid key r8_{}", "abc123def456ghi789jkl012mno345"),
                "invalid key [redacted]",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(scrub_upstream_error_message(&input), want, "{input}");
        }
        // Wave 99 batch A: a bare JWT echoed in the
        // refusal (a sibling/rotated session credential,
        // not the presented secret the exact scrub knows)
        // relayed verbatim; the three-segment eyJ shape
        // is a credential wherever it stands.
        let jwt = format!(
            "{}.{}.{}",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4ifQ",
            "abc123def456ghi789jkl012mno345pqr678"
        );
        assert_eq!(
            scrub_upstream_error_message(&format!("invalid token {jwt} for this account")),
            "invalid token [redacted] for this account"
        );
        assert_eq!(
            scrub_upstream_error_message(&format!("session \"{jwt}\" expired")),
            "session \"[redacted]\" expired"
        );
        assert_eq!(
            scrub_upstream_error_message(&format!("invalid token {jwt}.")),
            "invalid token [redacted]."
        );
        // Prose and placeholders are not credentials.
        for clean in [
            "quota exceeded, retry in 60 seconds",
            "bearer token is invalid",
            "key=value pairs are not supported",
            "monkey=banana is not a query",
            "use sk-xxxxxxxxxxxxxxxxxxxx as a placeholder",
            "https://api.example/v1/models not found",
            // Two segments / a short eyJ word is not a JWT.
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0",
            "eyJunk is not a token",
        ] {
            assert_eq!(scrub_upstream_error_message(clean), clean, "{clean}");
        }
        // The in-stream detail scrubs the same way, quota
        // wording intact for the classifier.
        let detail = in_stream_error_detail(
            &json!({"message": format!("quota exceeded for {key}"), "code": "insufficient_quota"}),
            429,
        );
        assert_eq!(
            detail,
            "quota exceeded for [redacted] (code: insufficient_quota)"
        );
        assert!(!detail.contains("abc123"), "{detail}");
    }

    #[test]
    fn stated_wait_parses_narrow_retry_phrases_only() {
        use super::parse_stated_wait;
        let secs = |text: &str| parse_stated_wait(text).map(|d| d.as_secs());
        assert_eq!(
            secs("daily allowance exhausted, retry in 19618 seconds"),
            Some(19_618)
        );
        assert_eq!(secs("try again in 5 minutes"), Some(300));
        assert_eq!(secs("quota exceeded; retry after 2 hours"), Some(7_200));
        assert_eq!(secs("retry in about 30s"), Some(30));
        assert_eq!(secs("Retry in 1.5 hours."), Some(5_400));
        assert_eq!(secs("retry in 1 day"), Some(86_400));
        // Longest stated wait wins.
        assert_eq!(
            secs("retry in 5 minutes; window resets, retry in 2 hours"),
            Some(7_200)
        );
        // Absurd waits cap at 7 days.
        assert_eq!(secs("retry in 99999 days"), Some(7 * 86_400));
        for text in [
            "retry in 3 attempts",
            "retry later",
            "5 minutes remaining",
            "retry in 5 meters",
            "retry in 0 seconds",
            "the request took 5 seconds, retry",
            "",
        ] {
            assert_eq!(secs(text), None, "{text}");
        }
        // Wave 96 batch A: a bare number after a retry
        // verb is the Retry-After delay-seconds spelling
        // ("retry after 60", "retry-after: 60"); it used
        // to state no wait, so the key reopened inside
        // the stated window. A bare number followed by a
        // word still states nothing ("3 attempts" above).
        assert_eq!(secs("quota exceeded, retry after 60"), Some(60));
        assert_eq!(secs("retry-after: 90"), Some(90));
        assert_eq!(secs("try again in 45."), Some(45));
        assert_eq!(secs("retry in 60, please"), Some(60));
        // Wave 99 batch A: the same window stated with
        // these verbs stated no wait, so the key/model
        // reopened inside it.
        assert_eq!(secs("rate limited, wait 60 seconds"), Some(60));
        assert_eq!(secs("quota exceeded, available after 5 minutes"), Some(300));
        assert_eq!(secs("come back in 2 hours"), Some(7_200));
        assert_eq!(secs("please try in 30 seconds"), Some(30));
        // Wave 100 batch A: colon durations are
        // mm:ss / hh:mm:ss, not bare delay-seconds.
        assert_eq!(secs("retry in 1:30"), Some(90));
        assert_eq!(secs("retry after 1:30:00"), Some(5_400));
        assert_eq!(secs("retry after 12:30"), Some(750));
    }

    #[test]
    fn typed_content_filter_and_body_wait_in_stream_wave90() {
        // Wave 90 batch A (F2/F4): a typed content_filter
        // is the 403 failover verdict (not a generic 502
        // model cooldown), and a wait stated in the error
        // object's own fields rides along like retry_after.
        assert_eq!(
            in_stream_error_status(&json!({"type": "content_filter", "message": "blocked"})),
            (403, None)
        );
        assert_eq!(
            in_stream_error_status(&json!({"code": 400, "type": "content_policy_violation"})),
            (403, None)
        );
        assert_eq!(
            in_stream_error_status(
                &json!({"message": "your prompt was flagged by the content policy"})
            ),
            (403, None)
        );
        assert_eq!(
            in_stream_error_status(&json!({"type": "rate_limit_error", "retry_after_ms": 45_000})),
            (429, Some(Duration::from_secs(45)))
        );
        assert_eq!(
            in_stream_error_status(&json!({
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "details": [{"retryDelay": "57s"}]
            })),
            (429, Some(Duration::from_secs(57)))
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let (status, wait) = in_stream_error_status(&json!({
            "type": "rate_limit_error",
            "reset_at": now + 3600
        }));
        assert_eq!(status, 429);
        let wait = wait.expect("reset_at stated wait");
        assert!(
            wait > Duration::from_secs(3500) && wait <= Duration::from_secs(3600),
            "{wait:?}"
        );
    }

    #[test]
    fn body_stated_wait_parser_table_wave90() {
        // Wave 90 batch A (F4): every body-stated wait
        // shape, against a fixed clock
        // (2026-11-27T12:00:00Z).
        use super::body_stated_wait_at;
        const NOW: u64 = 1_795_780_800;
        let secs =
            |body: serde_json::Value| body_stated_wait_at(&body, NOW).map(|d| d.as_secs_f64());
        for (body, want) in [
            (json!({"error": {"retry_after": 3600}}), 3600.0),
            (json!({"error": {"retryAfter": "120"}}), 120.0),
            (json!({"retry_after": 90}), 90.0),
            (json!({"retryAfter": "45.5"}), 45.5),
            (json!({"error": {"retry_after_ms": 45_000}}), 45.0),
            (json!({"retryAfterMs": "1500"}), 1.5),
            (json!({"error": {"details": [{"retryDelay": "57s"}]}}), 57.0),
            (json!({"error": {"details": [{"retryDelay": "1.5s"}]}}), 1.5),
            (json!({"details": [{"retry_delay": "2m"}]}), 120.0),
            (json!({"error": {"reset_at": NOW + 600}}), 600.0),
            (json!({"resets_at": (NOW + 600) * 1000}), 600.0),
            (
                json!({"error": {"retry_at": (NOW + 600).to_string()}}),
                600.0,
            ),
            (
                json!({"error": {"reset_at": "2026-11-27T13:00:00Z"}}),
                3600.0,
            ),
            (
                json!({"error": {"reset_at": "2026-11-27T14:00:00+01:00"}}),
                3600.0,
            ),
            (
                json!({"error": {"message": "quota, retry in 5 minutes"}}),
                300.0,
            ),
            // Longest valid stated wait wins; garbage
            // beside it does not poison it.
            (
                json!({"error": {"retry_after": "soon", "retry_after_ms": 30_000, "reset_at": NOW + 600}}),
                600.0,
            ),
            // Wave 99 batch A: a FastAPI-style detail
            // object states the wait in its own fields /
            // message, at either level.
            (json!({"detail": {"retry_after": 900}}), 900.0),
            (
                json!({"detail": {"message": "quota, retry in 5 minutes"}}),
                300.0,
            ),
            (
                json!({"error": {"detail": {"retry_after_ms": 45_000}}}),
                45.0,
            ),
            // Absurd durations clamp at one day.
            (json!({"error": {"retry_after": 1e300}}), 86_400.0),
            (json!({"error": {"retry_after_ms": 1e300}}), 86_400.0),
        ] {
            assert_eq!(secs(body.clone()), Some(want), "{body}");
        }
        for body in [
            json!({"error": {"retry_after": -5}}),
            json!({"error": {"retry_after": 0}}),
            json!({"error": {"retry_after": "soon"}}),
            json!({"error": {"retry_after": true}}),
            json!({"error": {"retry_after_ms": -1000}}),
            json!({"error": {"details": [{"retryDelay": "-5s"}]}}),
            json!({"error": {"details": [{"retryDelay": "soon"}]}}),
            json!({"error": {"details": [{"retryDelay": "57"}]}}),
            // A bare `reset` is ambiguous: never read.
            json!({"reset": NOW + 600}),
            json!({"error": {"reset": NOW + 600}}),
            // Instants outside the sanity window.
            json!({"error": {"reset_at": NOW - 600}}),
            json!({"error": {"reset_at": NOW + 30 * 86_400}}),
            json!({"error": {"reset_at": 3600}}),
            json!({"error": {"reset_at": "tomorrow"}}),
            json!({"error": {"reset_at": "2026-02-31T12:00:00Z"}}),
            json!({"error": {"message": "slow down"}}),
            json!({}),
        ] {
            assert_eq!(secs(body.clone()), None, "{body}");
        }
    }

    #[test]
    fn content_filter_wording_narrow_wave90() {
        use super::{is_content_filter_error, is_content_filter_wording};
        for text in [
            "content_filter",
            "blocked (code: content_policy_violation)",
            "your prompt was flagged by the content policy",
            "blocked by the content filter",
            "moderation_blocked",
            "The response was filtered due to the prompt triggering the content management policy",
        ] {
            assert!(is_content_filter_wording(text), "{text}");
        }
        for text in [
            "invalid api key",
            "content filter parameter is invalid",
            "request failed (code: content_filter_parameter)",
            "account flagged for review",
            "forbidden",
            "",
        ] {
            assert!(!is_content_filter_wording(text), "{text}");
        }
        // Error fields only: an echoed prompt beside a
        // dead-key verdict is not a content verdict.
        assert!(!is_content_filter_error(&json!({
            "error": {"message": "invalid api key"},
            "prompt": "explain the content policy"
        })));
        assert!(is_content_filter_error(&json!({
            "choices": [{"error": {"code": "content_filter"}}]
        })));
        assert!(is_content_filter_error(&json!({
            "promptFeedback": {"blockReason": "SAFETY"}
        })));
        assert!(!is_content_filter_error(&json!({
            "promptFeedback": {"blockReason": "OTHER"}
        })));
    }

    #[test]
    fn error_detail_carries_type_status_numeric_and_tail_wave91() {
        // Wave 91 batch A (H1/L2): the classifier detail
        // dropped error.type / error.status / a numeric
        // code differing from the HTTP status, so a typed
        // content_filter / insufficient_quota /
        // RESOURCE_EXHAUSTED stated only there read as a
        // generic terminal 400. Wording past the 300-char
        // truncation was likewise invisible.
        for (error, status, needle) in [
            (
                json!({"message": "blocked", "type": "content_filter"}),
                400,
                "content_filter",
            ),
            (
                json!({"message": "request failed", "type": "insufficient_quota"}),
                400,
                "insufficient_quota",
            ),
            (
                json!({"code": 429, "message": "request failed", "status": "RESOURCE_EXHAUSTED"}),
                400,
                "RESOURCE_EXHAUSTED",
            ),
            (json!({"code": 429, "message": "slow down"}), 400, "429"),
        ] {
            let detail = in_stream_error_detail(&error, status);
            assert!(detail.contains(needle), "{detail} must carry {needle}");
        }
        // A numeric code restating the HTTP status adds
        // nothing.
        assert_eq!(
            in_stream_error_detail(&json!({"message": "bad", "code": 400}), 400),
            "bad"
        );
        // Tail wording survives truncation.
        let long = format!("{} insufficient_quota", "x".repeat(400));
        let detail = in_stream_error_detail(&json!({"message": long}), 400);
        assert!(detail.contains("insufficient_quota"), "{detail}");
        assert!(detail.chars().count() <= 320, "{detail}");
    }

    #[test]
    fn stated_wait_compound_comma_colon_and_epoch_wave91() {
        // Wave 91 batch A (L1): compound, comma-grouped,
        // and colon stated waits; an epoch-shaped
        // retry_after is an instant, not a duration to
        // clamp at one day.
        use super::{body_stated_wait_at, parse_stated_wait};
        let secs = |text: &str| parse_stated_wait(text).map(|d| d.as_secs());
        assert_eq!(secs("retry in 1 hour 30 minutes"), Some(5_400));
        assert_eq!(secs("retry in 1 hour, 30 minutes"), Some(5_400));
        assert_eq!(secs("retry in 1h30m"), Some(5_400));
        assert_eq!(secs("retry after: 5 minutes"), Some(300));
        assert_eq!(secs("retry in: 90 seconds"), Some(90));
        assert_eq!(secs("retry in 1,000 seconds"), Some(1_000));
        assert_eq!(secs("try again in 2 minutes 30 seconds"), Some(150));
        // Compound parsing stays narrow.
        assert_eq!(secs("retry in 1 hour of meetings"), Some(3_600));
        assert_eq!(secs("retry in 5 meters 30 seconds"), None);
        const NOW: u64 = 1_795_780_800;
        let body_secs =
            |body: serde_json::Value| body_stated_wait_at(&body, NOW).map(|d| d.as_secs());
        assert_eq!(
            body_secs(json!({"error": {"retry_after": NOW + 600}})),
            Some(600)
        );
        assert_eq!(
            body_secs(json!({"error": {"retry_after_ms": (NOW + 600) * 1000}})),
            Some(600)
        );
        assert_eq!(
            body_secs(json!({"error": {"retry_after": (NOW + 600).to_string()}})),
            Some(600)
        );
        // An epoch in the past / far future states no wait
        // (it must not clamp to a one-day cooldown).
        assert_eq!(
            body_secs(json!({"error": {"retry_after": NOW - 600}})),
            None
        );
        assert_eq!(
            body_secs(json!({"error": {"retry_after": NOW + 30 * 86_400}})),
            None
        );
        // A plain duration still reads as a duration.
        assert_eq!(
            body_secs(json!({"error": {"retry_after": 3600}})),
            Some(3600)
        );
    }
    #[test]
    fn stated_wait_and_content_parity_spellings_wave97() {
        // Wave 97 batch A: camelCase instant fields beside
        // the camelCase retryAfter already read, explicit
        // seconds fields, a choice-level error, and a
        // FastAPI-style detail string stated no wait, so
        // the key/model reopened inside the window.
        use super::{body_stated_wait_at, parse_stated_wait, pre_stream_effective_status};
        const NOW: u64 = 1_795_780_800;
        let secs = |body: serde_json::Value| body_stated_wait_at(&body, NOW).map(|d| d.as_secs());
        assert_eq!(secs(json!({"error": {"resetAt": NOW + 600}})), Some(600));
        assert_eq!(secs(json!({"resetsAt": NOW + 600})), Some(600));
        assert_eq!(secs(json!({"error": {"retryAt": NOW + 600}})), Some(600));
        assert_eq!(
            secs(json!({"error": {"retry_after_seconds": 90}})),
            Some(90)
        );
        assert_eq!(secs(json!({"retryAfterSeconds": "45"})), Some(45));
        assert_eq!(
            secs(json!({"choices": [{"error": {"retry_after": 120}}]})),
            Some(120)
        );
        assert_eq!(
            secs(json!({"detail": "quota exceeded, retry in 5 minutes"})),
            Some(300)
        );
        let wait = |text: &str| parse_stated_wait(text).map(|d| d.as_secs());
        assert_eq!(wait("quota resets in 2 hours"), Some(7_200));
        assert_eq!(wait("please wait 60 seconds"), Some(60));
        assert_eq!(wait("available again in 5 minutes"), Some(300));

        // A content-filter verdict riding a 429/402/5xx
        // envelope is the 403 failover-without-cooldown
        // verdict the in-stream twin states, not a pacing
        // or billing fault that cools the model and every
        // pooled key. Quota/account wording beside it
        // keeps its own verdict.
        for status in [402, 429, 500, 503] {
            assert_eq!(
                pre_stream_effective_status(status, "blocked by the content policy"),
                403,
                "{status}"
            );
        }
        assert_eq!(
            pre_stream_effective_status(429, "content policy: insufficient_quota"),
            429
        );
        assert_eq!(
            in_stream_error_status(&json!({
                "code": 429,
                "message": "your prompt was flagged by the content policy"
            })),
            (403, None)
        );

        // Credential echoes beyond Bearer/query-key: a
        // Basic token, a credential header echo, and a
        // token-named query value leaked verbatim.
        let basic = format!("dXNlcjpw{}", "YXNzd29yZA==");
        assert_eq!(
            scrub_upstream_error_message(&format!("invalid Authorization: Basic {basic}")),
            "invalid Authorization: Basic [redacted]"
        );
        assert_eq!(
            scrub_upstream_error_message("rejected x-api-key: abc123secret456"),
            "rejected x-api-key: [redacted]"
        );
        assert_eq!(
            scrub_upstream_error_message(
                "GET https://api.example/v1?access_token=abc123secret&model=m failed"
            ),
            "GET https://api.example/v1?access_token=[redacted]&model=m failed"
        );
    }

    #[test]
    fn body_stated_wait_field_and_verb_spellings_wave98() {
        // Wave 98 batch A: the same stated wait under
        // the `retry_in` / `cooldown_seconds` /
        // `wait_seconds` / `reset_in_seconds` field
        // spellings, or stated as "wait for …" /
        // "available in …" in the message, paced
        // nothing — the candidate reopened inside the
        // stated window and re-burned attempts.
        use super::{body_stated_wait_at, parse_stated_wait};
        const NOW: u64 = 1_795_780_800;
        let secs = |body: serde_json::Value| body_stated_wait_at(&body, NOW).map(|d| d.as_secs());
        for body in [
            json!({"error": {"retry_in_seconds": 90}}),
            json!({"retryInSeconds": 90}),
            json!({"error": {"retry_in": 90}}),
            json!({"error": {"cooldown_seconds": 90}}),
            json!({"error": {"wait_seconds": 90}}),
            json!({"error": {"reset_in_seconds": 90}}),
            json!({"error": {"resets_in_seconds": 90}}),
        ] {
            assert_eq!(secs(body.clone()), Some(90), "{body}");
        }
        for text in [
            "rate limited, wait for 2 minutes",
            "quota exhausted, available in 2 minutes",
            "please try again within 2 minutes",
        ] {
            assert_eq!(
                parse_stated_wait(text).map(|d| d.as_secs()),
                Some(120),
                "{text}"
            );
        }
    }

    #[test]
    fn credential_echo_json_quoted_and_scheme_forms_scrub_wave98() {
        // Wave 98 batch A: the shape scrubber only knew
        // `name: value` / `name=value` with an unquoted
        // value, so the JSON echo an upstream actually
        // sends (`"api_key": "…"`, a sibling/rotated key
        // the exact-secret scrub cannot know), a quoted
        // Bearer token, a non-Bearer auth scheme
        // (`Authorization: Token …` scrubbed only the
        // scheme word when it was long enough), and the
        // second cookie pair all leaked verbatim.
        for (input, want) in [
            (
                r#"rejected {"api_key": "abc123secret456"}"#,
                r#"rejected {"api_key": "[redacted]"}"#,
            ),
            (
                r#"rejected {"x-api-key":"abc123secret456"}"#,
                r#"rejected {"x-api-key":"[redacted]"}"#,
            ),
            (
                "rejected {'password': 'abc123secret456'}",
                "rejected {'password': '[redacted]'}",
            ),
            (
                "rejected api_key: abc123secret456",
                "rejected api_key: [redacted]",
            ),
            (
                "invalid Authorization: Token abc123secret456",
                "invalid Authorization: Token [redacted]",
            ),
            (
                "invalid Authorization: ApiKey abc123secret456",
                "invalid Authorization: ApiKey [redacted]",
            ),
            (
                "invalid Proxy-Authorization: Signature abc123secret456",
                "invalid Proxy-Authorization: Signature [redacted]",
            ),
            (
                "invalid Bearer \"abc123secret456\"",
                "invalid Bearer \"[redacted]\"",
            ),
            (
                "rejected Cookie: session=abc123secret; theme=darksecretvalue",
                "rejected Cookie: session=[redacted]; theme=[redacted]",
            ),
            // Prose stating no credential value stays.
            (
                "the api_key field is required",
                "the api_key field is required",
            ),
            (
                r#"{"token_type": "bearer", "expires_in": 3600}"#,
                r#"{"token_type": "bearer", "expires_in": 3600}"#,
            ),
            // Wave 100 batch A: camelCase credential
            // names lowercased to a spelling the scrubber
            // did not know, so sibling credentials leaked.
            (
                r#"rejected {"accessToken": "abc123secret456"}"#,
                r#"rejected {"accessToken": "[redacted]"}"#,
            ),
            (
                "GET https://api.example/v1?refreshToken=abc123secret456&x=1",
                "GET https://api.example/v1?refreshToken=[redacted]&x=1",
            ),
            (
                r#"rejected {"clientSecret":"abc123secret456","sessionId":"abc123secret456"}"#,
                r#"rejected {"clientSecret":"[redacted]","sessionId":"[redacted]"}"#,
            ),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
    }

    #[test]
    fn hyphenated_credential_names_and_set_cookie_scrub_wave101() {
        // Wave 101 batch A: the field scrubber knew the
        // underscore/camelCase spellings but not the
        // hyphenated header spellings of the same names,
        // and `Set-Cookie` never matched `cookie` (the
        // hyphen before it failed the token boundary), so
        // a sibling credential echoed in those shapes
        // leaked verbatim.
        for (input, want) in [
            (
                "rejected refresh-token: abc123secret456",
                "rejected refresh-token: [redacted]",
            ),
            (
                "rejected access-token: abc123secret456",
                "rejected access-token: [redacted]",
            ),
            (
                "rejected id-token: abc123secret456",
                "rejected id-token: [redacted]",
            ),
            (
                "rejected client-secret: abc123secret456",
                "rejected client-secret: [redacted]",
            ),
            (
                "rejected api-secret: abc123secret456",
                "rejected api-secret: [redacted]",
            ),
            (
                "rejected private-key: abc123secret456",
                "rejected private-key: [redacted]",
            ),
            (
                "rejected session-token: abc123secret456",
                "rejected session-token: [redacted]",
            ),
            (
                "rejected Set-Cookie: session=abc123secret; theme=darksecretvalue",
                "rejected Set-Cookie: session=[redacted]; theme=[redacted]",
            ),
            (
                "GET https://api.example/v1?refresh-token=abc123secret456&x=1",
                "GET https://api.example/v1?refresh-token=[redacted]&x=1",
            ),
            (
                "GET https://api.example/v1?access-token=abc123secret456&x=1",
                "GET https://api.example/v1?access-token=[redacted]&x=1",
            ),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
    }

    #[test]
    fn stated_wait_millisecond_units_wave101() {
        // Wave 101 batch A: a wait stated in milliseconds
        // ("retry in 90000ms") parsed as no wait at all —
        // the unit table had no ms/millisecond spelling,
        // and the bare-seconds scan rejected the tail —
        // so the candidate reopened inside the stated
        // window. The body-field duration parser already
        // knew `ms`; the message parser did not.
        for (input, want) in [
            ("retry in 90000ms", Duration::from_secs(90)),
            ("retry in 90000 milliseconds", Duration::from_secs(90)),
            ("try again in 1500 millisecond", Duration::from_millis(1500)),
            ("retry after 1m 30000ms", Duration::from_secs(90)),
            ("retry in 2 minutes 30000ms", Duration::from_secs(150)),
        ] {
            assert_eq!(parse_stated_wait(input), Some(want), "{input}");
        }
        // A millisecond-shaped non-unit states no wait.
        assert_eq!(parse_stated_wait("retry in 5 msectors"), None);
    }

    #[test]
    fn scrub_env_assignment_and_field_shapes_wave102() {
        // Wave 102 batch A: credential echoes in
        // env-assignment spelling (`OPENAI_API_KEY=…`,
        // the config-dump shape) leaked a custom value
        // verbatim — the `api_key` name match required a
        // token boundary the `_` prefix defeats, and only
        // known key prefixes were caught. The same held
        // for the `secret_key` / `access_key` / `x_api_key`
        // field spellings and a bare `token`/`secret`
        // field, none of which the field list named.
        for (input, want) in [
            (
                "config OPENAI_API_KEY=customsecret123 rejected",
                "config OPENAI_API_KEY=[redacted] rejected",
            ),
            (
                "export MY_SERVICE_TOKEN=customsecret123",
                "export MY_SERVICE_TOKEN=[redacted]",
            ),
            (
                "AWS_SECRET_ACCESS_KEY=customsecret123 leaked",
                "AWS_SECRET_ACCESS_KEY=[redacted] leaked",
            ),
            (
                r#"{"secret_key": "customsecret123"}"#,
                r#"{"secret_key": "[redacted]"}"#,
            ),
            (
                r#"{"access_key": "customsecret123"}"#,
                r#"{"access_key": "[redacted]"}"#,
            ),
            (
                "rejected x_api_key: customsecret123",
                "rejected x_api_key: [redacted]",
            ),
            (
                r#"{"token": "customsecret123", "quota": "exceeded"}"#,
                r#"{"token": "[redacted]", "quota": "exceeded"}"#,
            ),
            ("x-signature: customsecret123", "x-signature: [redacted]"),
            // A colon inside the credential value is part
            // of it; scrubbing only the head left the tail.
            (
                "api_key: abc123secret:def456secret rejected",
                "api_key: [redacted] rejected",
            ),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
        // Prose naming the variables states no value.
        for clean in [
            "set OPENAI_API_KEY in your environment",
            "the token field is required",
            "secret_key must be a string",
            "monkey=banana is not a query",
        ] {
            assert_eq!(scrub_upstream_error_message(clean), clean, "{clean}");
        }
        // The presented secret echoed percent-encoded
        // (a signed-URL refusal) is the same credential.
        assert_eq!(
            super::scrub_exact_secrets(
                "rejected key abc%2Fdef%2Bghi%3D for this account",
                &["abc/def+ghi=".to_string()],
            ),
            "rejected key [redacted] for this account"
        );
        assert_eq!(
            super::scrub_exact_secrets(
                "rejected key abc%2fdef%2bghi%3d for this account",
                &["abc/def+ghi=".to_string()],
            ),
            "rejected key [redacted] for this account"
        );
    }

    #[test]
    fn stated_wait_field_and_verb_dialects_wave102() {
        // Wave 102 batch A: the same stated wait under
        // spellings the parsers did not know reopened
        // the candidate inside the window — the
        // `retry-after` verb with a space or `=` instead
        // of a colon, camelCase `retryAfter` in message
        // text, millisecond body fields beside the
        // seconds fields they mirror, a top-level
        // `retry_delay`, and duration strings with long
        // units or the ISO-8601 `PT` shape.
        for (input, want) in [
            ("retry-after 90 seconds", Duration::from_secs(90)),
            ("retry_after=90", Duration::from_secs(90)),
            ("retryAfter: 90 seconds", Duration::from_secs(90)),
            ("retry in an hour", Duration::from_secs(3600)),
            ("try again in a minute", Duration::from_secs(60)),
        ] {
            assert_eq!(parse_stated_wait(input), Some(want), "{input}");
        }
        for (body, want) in [
            (
                json!({"error": {"message": "slow down", "retry_after_ms": 90000}}),
                Duration::from_secs(90),
            ),
            (
                json!({"error": {"message": "slow down", "wait_ms": 45000}}),
                Duration::from_secs(45),
            ),
            (
                json!({"error": {"message": "slow down", "cooldown_ms": 30000}}),
                Duration::from_secs(30),
            ),
            (
                json!({"error": {"message": "slow down", "retry_delay": "90s"}}),
                Duration::from_secs(90),
            ),
            (
                json!({"error": {"message": "slow down", "retry_delay_seconds": 90}}),
                Duration::from_secs(90),
            ),
            (
                json!({"error": {"message": "slow down", "retry_after": "90 seconds"}}),
                Duration::from_secs(90),
            ),
            (
                json!({"error": {"message": "slow down", "retry_after": "PT1M30S"}}),
                Duration::from_secs(90),
            ),
            (
                json!({"error": {"message": "slow down", "details": {"retryDelay": "57s"}}}),
                Duration::from_secs(57),
            ),
        ] {
            assert_eq!(super::body_stated_wait(&body), Some(want), "{body}");
        }
    }

    #[test]
    fn candidate_fault_envelope_wording_and_in_stream_message_verdicts_wave103() {
        // Wave 103 batch A: a rate/auth verdict stated
        // in words on a candidate-fault envelope (404
        // dead catalog, 405/413/415/421/424/426/451
        // candidate-scoped) kept the envelope status,
        // so no key rotated or retired and every
        // sibling re-burned the same dead/limited key,
        // where the typed numeric twin and the
        // 400/408/5xx wording twins already governed.
        for status in [404u16, 410, 405, 413, 415, 421, 424, 426, 451] {
            assert_eq!(
                super::pre_stream_effective_status(status, "rate limit exceeded"),
                429,
                "{status} rate wording"
            );
            assert_eq!(
                super::pre_stream_effective_status(status, "invalid api key"),
                401,
                "{status} auth wording"
            );
            assert_eq!(
                super::pre_stream_effective_status(status, "permission denied"),
                403,
                "{status} permission wording"
            );
            // Generic wording keeps the envelope verdict.
            assert_eq!(
                super::pre_stream_effective_status(status, "gone"),
                status,
                "{status} generic"
            );
        }
        // A 402 envelope keeps its billing verdict
        // (owner decision), wording or not.
        assert_eq!(
            super::pre_stream_effective_status(402, "invalid api key"),
            402
        );
        // Message-only in-stream verdicts: the typed
        // vocabulary mapped auth/permission/billing/
        // invalid-model, but the same verdict stated
        // only in the message read as a generic 502, so
        // the pump cooled the model briefly and never
        // retired the dead key.
        for (message, want) in [
            ("invalid api key", 401u16),
            ("unauthorized", 401),
            ("permission denied", 403),
            ("payment required: add credits", 402),
            ("model `x` does not exist", 400),
            ("rate limit exceeded", 429),
        ] {
            assert_eq!(
                in_stream_error_status(&json!({"message": message})).0,
                want,
                "{message}"
            );
        }
        // A parameter error naming the model field is
        // not a gone model, message-only included.
        assert_eq!(
            in_stream_error_status(&json!({"message": "unknown model parameter"})).0,
            502
        );
    }

    #[test]
    fn scrub_compound_and_camelcase_credential_names_wave103() {
        // Wave 103 batch A: camelCase field spellings
        // (`secretKey`, `accessKey`, `xApiKey`,
        // `bearerToken`) lowercased to compounds the
        // field list did not name, and env compounds
        // whose suffix is not the final segment
        // (`MY_SECRET_KEY`, `MY_SESSION_ID`) defeated
        // the suffix matches, so a custom sibling
        // credential in those shapes leaked verbatim.
        for (input, want) in [
            (
                r#"{"secretKey": "customsecret123"}"#,
                r#"{"secretKey": "[redacted]"}"#,
            ),
            (
                r#"{"accessKey": "customsecret123"}"#,
                r#"{"accessKey": "[redacted]"}"#,
            ),
            (
                r#"{"xApiKey": "customsecret123"}"#,
                r#"{"xApiKey": "[redacted]"}"#,
            ),
            (
                r#"{"bearerToken": "customsecret123"}"#,
                r#"{"bearerToken": "[redacted]"}"#,
            ),
            (
                r#"{"csrfToken": "customsecret123"}"#,
                r#"{"csrfToken": "[redacted]"}"#,
            ),
            (
                "export MY_SECRET_KEY=customsecret123",
                "export MY_SECRET_KEY=[redacted]",
            ),
            (
                "export MY_SESSION_ID=customsecret123",
                "export MY_SESSION_ID=[redacted]",
            ),
            (
                "export MY_AUTHORIZATION=customsecret123",
                "export MY_AUTHORIZATION=[redacted]",
            ),
            ("x-api-token: customsecret123", "x-api-token: [redacted]"),
            (
                "ocp-apim-subscription-key: customsecret123",
                "ocp-apim-subscription-key: [redacted]",
            ),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
        for clean in [
            "the secretKey field is required",
            "set MY_SECRET_KEY in your environment",
        ] {
            assert_eq!(scrub_upstream_error_message(clean), clean, "{clean}");
        }
    }

    #[test]
    fn stated_wait_week_word_number_and_field_dialects_wave103() {
        // Wave 103 batch A: the same stated wait under
        // spellings the parsers did not know reopened
        // the candidate inside the window — week units,
        // spelled-out counts, reset/retry-later verbs,
        // `*_secs` / `delay_ms` / `backoff_*` body
        // fields, and full ISO-8601 durations.
        for (input, want) in [
            ("retry in 1 week", Duration::from_secs(7 * 86_400)),
            // Past the parser cap, the 7-day ceiling applies.
            ("retry in 2 weeks", Duration::from_secs(7 * 86_400)),
            ("retry in five minutes", Duration::from_secs(300)),
            ("try again in thirty seconds", Duration::from_secs(30)),
            ("limit resets after 90 seconds", Duration::from_secs(90)),
            ("retry later in 90 seconds", Duration::from_secs(90)),
            ("check back in 5 minutes", Duration::from_secs(300)),
            ("please wait another 45 seconds", Duration::from_secs(45)),
            ("cooldown for 90 seconds", Duration::from_secs(90)),
        ] {
            assert_eq!(parse_stated_wait(input), Some(want), "{input}");
        }
        for (body, want) in [
            (
                json!({"error": {"message": "slow down", "retry_after_secs": 90}}),
                Duration::from_secs(90),
            ),
            (
                json!({"error": {"message": "slow down", "delay_ms": 45000}}),
                Duration::from_secs(45),
            ),
            (
                json!({"error": {"message": "slow down", "backoff_seconds": 30}}),
                Duration::from_secs(30),
            ),
            (
                json!({"error": {"message": "slow down", "reset_after_seconds": 120}}),
                Duration::from_secs(120),
            ),
            (
                json!({"error": {"message": "slow down", "retry_after": "P1DT2H"}}),
                Duration::from_secs(86_400),
            ),
            (
                json!({"error": {"message": "slow down", "retry_after": "1w"}}),
                Duration::from_secs(86_400),
            ),
        ] {
            assert_eq!(super::body_stated_wait(&body), Some(want), "{body}");
        }
    }

    #[test]
    fn scrub_hyphen_compound_and_scheme_field_shapes_wave104() {
        // Wave 104 batch A: hyphen-compound credential
        // names (`anthropic-api-key`, `openai-auth-token`)
        // defeated the token boundary exactly as the
        // underscore compounds did before wave 102, a
        // scheme word after a non-Authorization credential
        // field (`x-authorization: Token ...`) left the
        // credential after it standing, and signed-URL
        // query spellings (`?token=`, `?secret=`) leaked
        // where `?key=` already scrubbed.
        for (input, want) in [
            (
                "anthropic-api-key: customsecret123",
                "anthropic-api-key: [redacted]",
            ),
            (
                "openai-auth-token: customsecret123",
                "openai-auth-token: [redacted]",
            ),
            (
                "x-authorization: Token customsecret123",
                "x-authorization: Token [redacted]",
            ),
            (
                "auth-key: ApiKey customsecret123",
                "auth-key: ApiKey [redacted]",
            ),
            (
                "see https://api.example.test/v1?token=customsecret123&model=x",
                "see https://api.example.test/v1?token=[redacted]&model=x",
            ),
            (
                "see https://api.example.test/v1?secret=customsecret123",
                "see https://api.example.test/v1?secret=[redacted]",
            ),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
        for clean in [
            "the anthropic-api-key header is required",
            "token=abc is too short a name to judge",
        ] {
            assert_eq!(scrub_upstream_error_message(clean), clean, "{clean}");
        }
    }

    #[test]
    fn stated_wait_hyphen_fields_and_errors_array_wave104() {
        // Wave 104 batch A: the header spelling stated as
        // a body field (`retry-after`, `x-retry-after-ms`)
        // and a wait stated inside an `errors[]` entry
        // paced nothing, reopening the candidate inside
        // the stated window.
        for (body, want) in [
            (
                json!({"error": {"message": "slow down", "retry-after": 90}}),
                Duration::from_secs(90),
            ),
            (
                json!({"error": {"message": "slow down", "x-retry-after-ms": 45000}}),
                Duration::from_secs(45),
            ),
            (
                json!({"error": {"message": "slow down", "reset_after_ms": 120000}}),
                Duration::from_secs(120),
            ),
            (
                json!({"errors": [{"message": "slow down", "retry_after": 300}]}),
                Duration::from_secs(300),
            ),
            (
                json!({"error": {"errors": [{"message": "retry in 60 seconds"}]}}),
                Duration::from_secs(60),
            ),
        ] {
            assert_eq!(super::body_stated_wait(&body), Some(want), "{body}");
        }
    }

    #[test]
    fn content_and_wording_verdicts_on_candidate_envelopes_wave104() {
        // Wave 104 batch A: a content-only verdict on a
        // 404/408/410 envelope kept the envelope status,
        // so the classifier booked a dead-candidate model
        // cooldown for a request-scoped refusal; and an
        // in-stream numeric candidate code (404) carrying
        // typed/message rate or auth verdicts kept 404,
        // cooling the model instead of pacing/retiring
        // the key as the pre-stream twin does.
        for status in [404u16, 408, 410] {
            assert_eq!(
                super::pre_stream_effective_status(status, "content_filter: prompt was blocked"),
                403,
                "{status}: content-only is failover without cooldown"
            );
        }
        assert_eq!(
            super::in_stream_error_status(
                &json!({"code": 404, "message": "content_filter: prompt was blocked"})
            )
            .0,
            403
        );
        assert_eq!(
            super::in_stream_error_status(
                &json!({"code": 404, "type": "rate_limit_error", "message": "slow down"})
            )
            .0,
            429
        );
        assert_eq!(
            super::in_stream_error_status(
                &json!({"code": 410, "message": "invalid api key provided"})
            )
            .0,
            401
        );
        // Generic candidate faults keep their envelope.
        assert_eq!(
            super::pre_stream_effective_status(404, "model not found"),
            404
        );
        assert_eq!(
            super::in_stream_error_status(&json!({"code": 404, "message": "model not found"})).0,
            404
        );
    }

    #[test]
    fn typed_account_auth_and_throttle_vocabulary_wave105() {
        // Wave 105 batch A: typed verdict vocabulary the
        // message-wording helpers already judge read as a
        // generic 502 in-stream (`unauthorized`,
        // `access_denied`, `ThrottlingException`), and the
        // underscore account codes (`insufficient_balance`,
        // `credits_exhausted`) matched no account needle
        // (only the spaced spellings were listed), so the
        // model cooled briefly, no key retired/cooled on
        // the account scale, and siblings re-burned the
        // same dead account. Pre-stream twins judge the
        // same wording on a candidate envelope.
        for (error, want) in [
            (json!({"code": "unauthorized"}), 401),
            (json!({"code": "forbidden"}), 403),
            (json!({"code": "access_denied"}), 403),
            (json!({"type": "ThrottlingException"}), 429),
            (json!({"code": "throttled"}), 429),
            (json!({"code": "insufficient_balance"}), 402),
            (json!({"code": "insufficient_credits"}), 402),
            (json!({"code": "credits_exhausted"}), 402),
            (json!({"code": "account_suspended"}), 402),
            (json!({"code": 400, "type": "insufficient_balance"}), 402),
            (json!({"code": 404, "type": "unauthorized"}), 401),
            (json!({"code": 422, "type": "access_denied"}), 403),
        ] {
            assert_eq!(super::in_stream_error_status(&error).0, want, "{error}");
        }
        assert!(super::is_account_billing_wording(
            "insufficient_balance: top up"
        ));
        assert!(super::is_account_billing_wording("credits_exhausted"));
        assert_eq!(
            super::pre_stream_effective_status(400, "access denied for this key"),
            403
        );
        assert_eq!(
            super::pre_stream_effective_status(400, "request throttled, slow down"),
            429
        );
        // A generic verdict still reads generic.
        assert_eq!(
            super::in_stream_error_status(&json!({"code": "validation_error"})).0,
            502
        );
    }

    #[test]
    fn error_detail_errors_and_detail_containers_wave105() {
        // Wave 105 batch A: the stated wait learned the
        // `errors[]` / `detail` containers (waves 99/104),
        // but the classifier detail and the content-filter
        // verdict never did — a generic message beside an
        // `errors[]` quota code classified as a terminal
        // client error and stopped the chain, and a
        // content block stated only there cooled the model
        // as a provider fault.
        let detail = super::error_detail(
            &json!({
                "error": {"message": "Request failed"},
                "errors": [{"code": "insufficient_quota", "message": "no quota left"}],
            }),
            400,
        );
        assert!(detail.contains("insufficient_quota"), "{detail}");
        let detail = super::error_detail(
            &json!({"error": {"message": "Request failed", "detail": {"code": "rate_limit_exceeded"}}}),
            400,
        );
        assert!(detail.contains("rate_limit_exceeded"), "{detail}");
        let detail = super::error_detail(
            &json!({"error": {"message": "Request failed", "details": {"reason": "RESOURCE_EXHAUSTED"}}}),
            400,
        );
        assert!(detail.contains("RESOURCE_EXHAUSTED"), "{detail}");
        let detail = super::error_detail(
            &json!({"error": {"message": "Request failed", "detail": "insufficient quota for this account"}}),
            400,
        );
        assert!(detail.contains("insufficient quota"), "{detail}");
        assert!(super::is_content_filter_error(&json!({
            "errors": [{"code": "content_filter", "message": "prompt was blocked"}],
        })));
        assert!(super::is_content_filter_error(&json!({
            "detail": {"code": "content_filter"},
        })));
        assert!(super::is_content_filter_error(&json!({
            "error": {"message": "Request failed", "detail": "content policy violation"},
        })));
        // An echoed prompt in an unrelated field still
        // states no verdict.
        assert!(!super::is_content_filter_error(&json!({
            "error": {"message": "invalid api key"},
            "prompt": "explain the content policy",
        })));
    }

    #[test]
    fn scrub_camelcase_twins_and_pipe_token_wave105() {
        // Wave 105 batch A: camelCase twins of the
        // hyphenated credential names (`apiToken` beside
        // `api-token`, `subscriptionKey` beside
        // `subscription-key`) leaked the echoed value, and
        // a pipe-joined token (the Sanctum shape
        // `123|secret`) scrubbed only the short head
        // before the pipe, leaving the credential tail.
        for (input, want) in [
            ("apiToken: customsecret123", "apiToken: [redacted]"),
            ("authKey: customsecret123", "authKey: [redacted]"),
            ("privateToken: customsecret123", "privateToken: [redacted]"),
            (
                "subscriptionKey: customsecret123",
                "subscriptionKey: [redacted]",
            ),
            ("xApiToken: customsecret123", "xApiToken: [redacted]"),
            ("secretToken: customsecret123", "secretToken: [redacted]"),
            (
                "see https://api.example.test/v1?apiToken=customsecret123&model=x",
                "see https://api.example.test/v1?apiToken=[redacted]&model=x",
            ),
            (
                "Authorization: Bearer 123|customsecret123",
                "Authorization: Bearer [redacted]",
            ),
            ("x-api-key: 123|customsecret123", "x-api-key: [redacted]"),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
        for clean in ["the apiToken header is required", "authKey is missing"] {
            assert_eq!(scrub_upstream_error_message(clean), clean, "{clean}");
        }
    }

    #[test]
    fn envelope_typed_containers_and_field_spellings_wave106() {
        // Wave 106 batch A: `error_detail` and the
        // content verdict learned the `errors[]` /
        // `detail` / `details` containers (wave 105),
        // but the in-stream status verdict and the typed
        // numeric reader never did — a quota/auth verdict
        // stated only there read as a generic 502
        // mid-stream, so no key retired/cooled on the
        // account scale and siblings re-burned the dead
        // account. The AWS `__type`, Google
        // `details[].@type` / `reason`, and
        // `error_code`/`errorCode` field spellings state
        // the same typed verdict and were likewise
        // dropped from the classifier detail.
        for (error, want) in [
            (
                json!({"message": "Request failed", "errors": [{"code": "insufficient_quota"}]}),
                429,
            ),
            (
                json!({"message": "Request failed", "detail": {"type": "authentication_error"}}),
                401,
            ),
            (
                json!({"message": "Request failed", "details": [{"reason": "API_KEY_INVALID"}]}),
                401,
            ),
            (
                json!({"message": "Request failed", "details": [{"reason": "RATE_LIMIT_EXCEEDED"}]}),
                429,
            ),
            (
                json!({"message": "Request failed", "details": [{"@type": "type.googleapis.com/google.rpc.QuotaFailure"}]}),
                429,
            ),
            (
                json!({"__type": "com.amazonaws.bedrock#ThrottlingException", "message": "Request failed"}),
                429,
            ),
            (
                json!({"__type": "com.amazonaws.bedrock#AccessDeniedException", "message": "Request failed"}),
                403,
            ),
            (
                json!({"error_code": "insufficient_balance", "message": "Request failed"}),
                402,
            ),
            (
                json!({"errorCode": "rate_limit_exceeded", "message": "Request failed"}),
                429,
            ),
            (
                json!({"message": "Request failed", "errors": [{"message": "invalid api key"}]}),
                401,
            ),
        ] {
            assert_eq!(super::in_stream_error_status(&error).0, want, "{error}");
        }
        // The typed numeric reader judges the same
        // containers pre-stream.
        assert_eq!(
            super::typed_numeric_status(&json!({
                "error": {"message": "Request failed"},
                "errors": [{"code": 429, "message": "slow down"}],
            })),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({
                "error": {"message": "Request failed", "detail": {"code": 401}},
            })),
            Some(401)
        );
        // The classifier detail carries the field
        // spellings as bounded tokens.
        for (body, token) in [
            (
                json!({"__type": "com.amazonaws.bedrock#ThrottlingException", "message": "Request failed"}),
                "ThrottlingException",
            ),
            (
                json!({"error": {"message": "Request failed", "details": [{"@type": "type.googleapis.com/google.rpc.QuotaFailure"}]}}),
                "QuotaFailure",
            ),
            (
                json!({"error": {"message": "Request failed", "error_code": "insufficient_balance"}}),
                "insufficient_balance",
            ),
        ] {
            let detail = super::error_detail(&body, 400);
            assert!(detail.contains(token), "{detail}");
        }
        assert!(super::is_content_filter_error(&json!({
            "error": {"message": "Request failed", "error_code": "content_filter"},
        })));
        // A generic container verdict still reads generic.
        assert_eq!(
            super::in_stream_error_status(&json!({
                "message": "Request failed",
                "errors": [{"code": "validation_error"}],
            }))
            .0,
            502
        );
    }

    #[test]
    fn scrub_account_key_connection_string_and_at_tail_wave106() {
        // Wave 106 batch A: the Azure credential names
        // (`AccountKey` in a connection-string echo,
        // `masterKey`, `sharedAccessKey`) and the plain
        // `credentials` field leaked the echoed value,
        // and a credential value carrying `@` scrubbed
        // only the head before it (or nothing, when the
        // head was short), leaving the tail.
        for (input, want) in [
            (
                "DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=customsecret123;EndpointSuffix=core.windows.net",
                "DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=[redacted];EndpointSuffix=core.windows.net",
            ),
            ("masterKey: customsecret123", "masterKey: [redacted]"),
            ("service-key: customsecret123", "service-key: [redacted]"),
            ("sharedAccessKey: customsecret123", "sharedAccessKey: [redacted]"),
            ("credentials: customsecret123", "credentials: [redacted]"),
            ("password: hunter2@customsecret", "password: [redacted]"),
            (
                "Authorization: Bearer abc@customsecret123",
                "Authorization: Bearer [redacted]",
            ),
            (
                "see https://api.example.test/v1?accountKey=abc123&model=x",
                "see https://api.example.test/v1?accountKey=[redacted]&model=x",
            ),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
        for clean in [
            "the AccountKey header is required",
            "credentials are missing",
        ] {
            assert_eq!(scrub_upstream_error_message(clean), clean, "{clean}");
        }
    }

    #[test]
    fn rfc3339_stated_wait_spellings_wave106() {
        // Wave 106 batch A: an RFC 3339 reset stated
        // with a lowercase `t`/`z`, omitted seconds, or
        // a colon-less offset (`+0000` / `+00`) stated
        // no wait, where the canonical spelling paced
        // the key. 2026-11-27T12:00:00Z is epoch
        // 1795780800; each spelling below is +60s.
        for reset in [
            "2026-11-27t12:01:00z",
            "2026-11-27T12:01Z",
            "2026-11-27T12:01:00+0000",
            "2026-11-27T12:01:00+00",
            "2026-11-27T13:01:00+0100",
        ] {
            let body = json!({"error": {"message": "quota exceeded", "reset_at": reset}});
            assert_eq!(
                super::body_stated_wait_at(&body, 1_795_780_800),
                Some(Duration::from_secs(60)),
                "{reset}"
            );
        }
    }

    #[test]
    fn envelope_object_array_containers_and_typed_fields_wave107() {
        // Wave 107 batch A: `errors` as one object and
        // `detail` as an array state the same verdict as
        // their array/object twins, and a numeric verdict
        // stated as `status_code` / `http_status` /
        // `error_code` (or a float code) is the typed
        // verdict `code` states. Each shape below read as
        // a generic 502 / envelope status, so no key
        // retired or paced and siblings re-burned it.
        for (error, want) in [
            (
                json!({"errors": {"code": "insufficient_quota", "message": "nope"}}),
                429,
            ),
            (
                json!({"detail": [{"code": "invalid_api_key", "message": "nope"}]}),
                401,
            ),
            (json!({"status_code": 429, "message": "nope"}), 429),
            (json!({"http_status": 401, "message": "nope"}), 401),
            (json!({"error_code": 402, "message": "nope"}), 402),
            (json!({"code": 429.0, "message": "nope"}), 429),
            (json!({"code": "429.0", "message": "nope"}), 429),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        for (body, want) in [
            (json!({"errors": {"status_code": 429}}), Some(429)),
            (json!({"detail": [{"httpStatus": 401}]}), Some(401)),
            (json!({"error": {"error_code": 402}}), Some(402)),
            (json!({"error": {"code": 503.0}}), Some(503)),
        ] {
            assert_eq!(super::typed_numeric_status(&body), want, "{body}");
        }
        // The detail text carries the container verdict
        // and the stated wait rides the same containers.
        let body = json!({"errors": {"code": "insufficient_quota", "message": "slow down", "retry_after": 120}});
        assert!(
            super::error_detail(&body, 400).contains("insufficient_quota"),
            "{}",
            super::error_detail(&body, 400)
        );
        assert_eq!(
            super::body_stated_wait_at(&body, 1_795_780_800),
            Some(Duration::from_secs(120))
        );
        let body = json!({"detail": [{"message": "quota exceeded", "retry_after_ms": "60s"}]});
        assert_eq!(
            super::body_stated_wait_at(&body, 1_795_780_800),
            Some(Duration::from_secs(60))
        );
        // A Google-style details entry stating the wait
        // as `retry_after` (not only `retryDelay`) paces.
        let body = json!({"error": {"message": "quota", "details": [{"retry_after": 90}]}});
        assert_eq!(
            super::body_stated_wait_at(&body, 1_795_780_800),
            Some(Duration::from_secs(90))
        );
        // Content verdict in the same containers.
        assert!(super::is_content_filter_error(
            &json!({"errors": {"code": "content_filter", "message": "blocked"}})
        ));
        assert!(super::is_content_filter_error(
            &json!({"detail": [{"message": "content policy violation"}]})
        ));
    }

    #[test]
    fn account_quota_auth_wording_real_shapes_wave107() {
        // Wave 107 batch A: the canonical Anthropic
        // credit-balance refusal, OpenAI's current-quota
        // message stated without its typed code, the
        // has-been account forms, and expired/not-authorized
        // credential wording matched no needle: a 400
        // credit refusal stopped the chain terminally, and
        // the rest cooled one model with no key mark.
        assert!(super::is_account_billing_wording(
            "Your credit balance is too low to access the Anthropic API."
        ));
        assert!(super::is_clear_account_wording(
            "Your credit balance is too low to access the Anthropic API."
        ));
        assert!(super::is_quota_wording(
            "You exceeded your current quota, please check your plan and billing details."
        ));
        assert!(super::is_clear_account_wording(
            "You exceeded your current quota, please check your plan and billing details."
        ));
        for text in [
            "your account has been suspended",
            "the organization has been disabled",
            "workspace has been deactivated",
            "project has been banned",
        ] {
            assert!(super::is_account_billing_wording(text), "{text}");
        }
        for text in [
            "you are not authorized to use this model",
            "the api key expired",
            "expired api key provided",
        ] {
            assert!(super::is_auth_wording(text), "{text}");
        }
        // Narrowness: a parameter error stating none of
        // these verdicts stays generic.
        assert!(!super::is_auth_wording(
            "the authorized parameter is required"
        ));
        assert!(!super::is_quota_wording(
            "the quota parameter must be positive"
        ));
    }

    #[test]
    fn scrub_quoted_values_and_credential_shapes_wave107() {
        // Wave 107 batch A: a quoted credential value
        // carrying spaces scrubbed only its first word
        // (or nothing, under the length floor), and the
        // OAuth/PEM/access-key-id shapes leaked whole.
        for (input, want) in [
            (
                r#"{"password": "correct horse battery staple"}"#,
                r#"{"password": "[redacted]"}"#,
            ),
            (
                "password: 'correct horse battery' retry in 5 minutes",
                "password: '[redacted]' retry in 5 minutes",
            ),
            (
                "rejected ya29.a0AfH6SMBx7k9Q2wErTyUiOpAsDfGhJkLzXcVbNm1234567890",
                "rejected [redacted]",
            ),
            (
                "access_key_id=customvalue123&model=x",
                "access_key_id=[redacted]&model=x",
            ),
            (
                "see https://x.test/v1?oauth_token=abc123&model=x",
                "see https://x.test/v1?oauth_token=[redacted]&model=x",
            ),
            (
                "key -----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY----- end",
                "key [redacted] end",
            ),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
        // The exact presented secret echoed with mixed-case
        // or partial percent-encoding, JSON unicode
        // escapes, hex, or base64 is the same credential.
        let secret = vec!["k7/x+9q".to_string()];
        for echo in [
            "bad k7%2Fx%2b9q key",
            "bad k7%2fx+9q key",
            "bad k7\\u002fx+9q key",
            "bad 6b372f782b3971 key",
            "bad azcveCs5cQ== key",
        ] {
            let scrubbed = super::scrub_exact_secrets(echo, &secret);
            assert!(!scrubbed.contains("k7"), "{echo} -> {scrubbed}");
            assert!(scrubbed.contains("[redacted]"), "{echo} -> {scrubbed}");
        }
    }

    #[test]
    fn envelope_error_array_nested_and_typed_spellings_wave108() {
        // Wave 108 batch A: `error` as an array and a
        // double-nested `error.error` state the same
        // verdict as the plain error object, as do the
        // GraphQL `extensions.code` container, the
        // `http_code`/`httpCode` numeric spellings, a
        // status string carrying its reason phrase, the
        // JS-style `name` typed field, and the
        // `error_message`/`error_description` message
        // spellings. Each shape below read generic (502 /
        // envelope / raw JSON for the client), so no key
        // retired or paced and siblings re-burned it.
        for (error, want) in [
            (
                json!({"error": [{"code": "insufficient_quota", "message": "nope"}]}),
                429,
            ),
            (json!({"error": ["rate limit exceeded"]}), 429),
            (
                json!({"error": {"error": {"code": "invalid_api_key", "message": "nope"}}}),
                401,
            ),
            (
                json!({"errors": [{"message": "slow down", "extensions": {"code": 429}}]}),
                429,
            ),
            (json!({"http_code": 401, "message": "nope"}), 401),
            (
                json!({"code": "429 Too Many Requests", "message": "nope"}),
                429,
            ),
            (
                json!({"name": "RateLimitError", "message": "slow down"}),
                429,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        for (body, want) in [
            (json!({"error": [{"status": 401}]}), Some(401)),
            (json!({"error": {"error": {"http_code": 429}}}), Some(429)),
            (
                json!({"errors": [{"message": "x", "extensions": {"code": "429"}}]}),
                Some(429),
            ),
            (json!({"error": {"httpCode": 403}}), Some(403)),
            (json!({"error": {"code": "HTTP 429"}}), Some(429)),
        ] {
            assert_eq!(super::typed_numeric_status(&body), want, "{body}");
        }
        // The detail text is the nested/array message
        // with its typed token, never raw JSON.
        let detail = super::error_detail(
            &json!({"error": {"error": {"message": "slow down", "code": "insufficient_quota"}}}),
            400,
        );
        assert!(detail.contains("slow down"), "{detail}");
        assert!(detail.contains("insufficient_quota"), "{detail}");
        assert!(!detail.contains('{'), "{detail}");
        let detail = super::error_detail(
            &json!({"error": [{"message": "bad key", "code": "invalid_api_key"}]}),
            400,
        );
        assert!(detail.contains("bad key"), "{detail}");
        assert!(detail.contains("invalid_api_key"), "{detail}");
        // Message-field spellings beside `message`.
        for body in [
            json!({"error_message": "insufficient quota for this account"}),
            json!({"error": {"errorMessage": "insufficient quota for this account"}}),
            json!({"error": "invalid_client", "error_description": "client authentication failed"}),
        ] {
            let detail = super::error_detail(&body, 400);
            assert!(!detail.contains('{'), "{body} -> {detail}");
        }
        let detail = super::error_detail(
            &json!({"error": "invalid_client", "error_description": "client authentication failed"}),
            400,
        );
        assert!(detail.contains("invalid_client"), "{detail}");
        assert!(super::is_auth_wording(&detail), "{detail}");
        // Stated waits ride the same containers.
        for body in [
            json!({"error": [{"message": "quota", "retry_after": 120}]}),
            json!({"error": {"error": {"message": "quota", "retry_after": 120}}}),
            json!({"error_message": "quota exceeded, retry in 2 minutes"}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, 1_795_780_800),
                Some(Duration::from_secs(120)),
                "{body}"
            );
        }
        // Content verdicts in the same containers.
        assert!(super::is_content_filter_error(
            &json!({"error": [{"code": "content_filter", "message": "blocked"}]})
        ));
        assert!(super::is_content_filter_error(
            &json!({"error": {"error": {"message": "content policy violation"}}})
        ));
        assert!(super::is_content_filter_error(
            &json!({"errors": [{"message": "blocked", "extensions": {"code": "content_filter"}}]})
        ));
    }

    #[test]
    fn wording_real_shapes_wave108() {
        // Wave 108 batch A: canonical provider wording
        // and squashed camelCase typed tokens matched no
        // needle. Google's invalid-key sentence and the
        // missing-key forms read as a terminal 400 with
        // no rotation; DeepSeek/OpenRouter/Bedrock
        // dead-model wording stopped the chain; the xAI
        // credits/spending-limit and OpenRouter
        // more-credits account states cooled one model
        // with no sibling skip.
        for text in [
            "API key not valid. Please pass a valid API key.",
            "invalid x-api-key",
            "No API key provided. You need to provide your API key.",
            "You didn't provide an API key. You need to provide your API key.",
            "missing api key",
            "invalid api token",
            "the access token expired",
            "invalid_client",
            "InvalidApiKey",
        ] {
            assert!(super::is_auth_wording(text), "{text}");
        }
        for text in [
            "Model Not Exist",
            "foo/bar is not a valid model ID",
            "The provided model identifier is invalid.",
            "The API deployment for this resource does not exist.",
            "request failed (code: invalid_model_id)",
            "request failed (code: model_not_found_error)",
            "request failed (code: unknown_model_id)",
        ] {
            assert!(super::is_invalid_model_wording(text), "{text}");
        }
        // Narrowness: parameter errors stay client errors.
        for text in [
            "invalid model parameter",
            "unknown model parameter",
            "the model parameter is not supported",
            "request failed (code: invalid_model_parameter)",
        ] {
            assert!(!super::is_invalid_model_wording(text), "{text}");
        }
        for text in [
            "Your team has either used all available credits or reached its monthly spending limit.",
            "This request requires more credits, or fewer max_tokens.",
        ] {
            assert!(super::is_account_billing_wording(text), "{text}");
            assert!(super::is_clear_account_wording(text), "{text}");
        }
        // Squashed camelCase typed tokens state the same
        // verdicts as their underscored twins.
        assert!(super::is_quota_wording(
            "ResourceExhausted: worker limit reached"
        ));
        assert!(super::is_quota_wording(
            "request failed (code: InsufficientQuota)"
        ));
        assert!(super::is_clear_account_wording(
            "request failed (code: InsufficientQuota)"
        ));
        assert!(super::is_rate_limit_wording(
            "request failed (code: RateLimitExceeded)"
        ));
        assert!(super::is_permission_wording(
            "request failed (code: PermissionDenied)"
        ));
        assert!(super::is_overloaded_wording(
            "request failed (code: OverloadedError)"
        ));
        assert!(super::is_content_filter_wording(
            "request failed (code: ContentFilter)"
        ));
        for (error, want) in [
            (json!({"type": "RateLimitError", "message": "slow"}), 429),
            (json!({"code": "InvalidModel", "message": "gone"}), 400),
            (
                json!({"type": "ContextLengthExceeded", "message": "long"}),
                400,
            ),
            (json!({"code": "NotFound", "message": "gone"}), 404),
            (
                json!({"code": "ResourceExhausted", "message": "quota"}),
                429,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
    }

    #[test]
    fn scrub_signed_url_and_credential_shapes_wave108() {
        // Wave 108 batch A: signed-URL parameters
        // (`X-Amz-Signature`, Azure SAS `sig`,
        // `SharedAccessSignature`), credential-id fields
        // (`private_key_id`), the current Google `AQ.`
        // key shape, and credential values carrying
        // `&`/`^` leaked verbatim beside the presented
        // secret the exact scrub knows.
        for (input, want) in [
            (
                "GET https://b.s3.amazonaws.com/k?X-Amz-Credential=AKIAQWERTYUIOP123456%2F20261127&X-Amz-Signature=abc123signature456&x=1 failed",
                "GET https://b.s3.amazonaws.com/k?X-Amz-Credential=[redacted]&X-Amz-Signature=[redacted]&x=1 failed",
            ),
            (
                "GET https://acct.blob.core.windows.net/c?sv=2024-11-04&sig=abc123signature456&se=123 failed",
                "GET https://acct.blob.core.windows.net/c?sv=2024-11-04&sig=[redacted]&se=123 failed",
            ),
            (
                "Endpoint=sb://x.servicebus.windows.net/;SharedAccessKeyName=pol;SharedAccessSignature=abc123signature456",
                "Endpoint=sb://x.servicebus.windows.net/;SharedAccessKeyName=pol;SharedAccessSignature=[redacted]",
            ),
            (
                r#"{"private_key_id": "abc123secret456", "type": "service_account"}"#,
                r#"{"private_key_id": "[redacted]", "type": "service_account"}"#,
            ),
            (
                "api_key_id: abc123secret456",
                "api_key_id: [redacted]",
            ),
            (
                // Fixture assembled from fragments.
                concat!(
                    "rejected AQ",
                    ".Ab8RN6Kx7k9Q2wErTyUiOpAsDfGhJkLzXcVbNm1234567890ab"
                ),
                "rejected [redacted]",
            ),
            (
                "Authorization: Bearer abc&def123secret456",
                "Authorization: Bearer [redacted]",
            ),
            ("password: abc^def123secret456", "password: [redacted]"),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
        // The exact presented secret echoed as unpadded
        // base64url, HTML entities, or `\x` escapes is
        // the same credential.
        let secret = vec!["key??>>".to_string()];
        let scrubbed = super::scrub_exact_secrets("bad a2V5Pz8-Pg key", &secret);
        assert_eq!(scrubbed, "bad [redacted] key");
        let secret = vec!["k7x9q2".to_string()];
        for echo in ["bad &#107;7x9q2 key", "bad \\x6b7x9q2 key"] {
            let scrubbed = super::scrub_exact_secrets(echo, &secret);
            assert_eq!(scrubbed, "bad [redacted] key", "{echo}");
        }
    }

    #[test]
    fn stated_wait_field_dialects_wave108() {
        // Wave 108 batch A: the camelCase millisecond /
        // seconds field twins, the available-at instant
        // spellings, colon (TimeSpan) and comma/and
        // compound duration strings, and the back-off /
        // retry-delay / wait-time message verbs stated
        // no wait, so the key/model reopened inside the
        // stated window. NOW is 2026-11-27T12:00:00Z.
        const NOW: u64 = 1_795_780_800;
        for body in [
            json!({"error": {"retryInMs": 90_000}}),
            json!({"error": {"cooldownMs": 90_000}}),
            json!({"error": {"waitSeconds": 90}}),
            json!({"error": {"resetInSeconds": 90}}),
            json!({"error": {"available_at": NOW + 90}}),
            json!({"error": {"nextRetryAt": NOW + 90}}),
            json!({"error": {"retry_at_ms": (NOW + 90) * 1000}}),
            json!({"error": {"details": [{"retryDelay": "00:01:30"}]}}),
            json!({"error": {"retry_after": "1m, 30s"}}),
            json!({"error": {"retry_after": "1m and 30s"}}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, NOW),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
        for text in [
            "rate limited, back off for 90 seconds",
            "quota exceeded, retry_delay: 90",
            "quota exceeded, wait_time: 90 seconds",
            "quota exceeded, cooldown: 90 seconds",
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(90)),
                "{text}"
            );
        }
    }

    #[test]
    fn generic_numeric_and_container_wait_parity_wave109() {
        // Wave 109 batch A: a generic numeric verdict
        // (400/409/422) stated beside a specific one in a
        // nested container shadowed it in-stream, where
        // the pre-stream typed-numeric reader explicitly
        // skips the generic code; the failover stopped
        // as a terminal client error and no key paced or
        // retired. A stated wait in the GraphQL
        // `extensions` container, or nested under an
        // `errors[]`/`detail` entry, likewise paced
        // nothing where every other reader judges those
        // containers.
        for (error, want) in [
            (
                json!({"code": 400, "errors": [{"code": 429, "message": "slow"}]}),
                429,
            ),
            (
                json!({"code": 422, "error": {"code": 401, "message": "bad key"}}),
                401,
            ),
            (json!({"code": 409, "extensions": {"code": 503}}), 503),
            // A lone generic code still stands.
            (json!({"code": 400, "message": "bad params"}), 400),
            (
                json!({"code": 400, "errors": [{"code": 422, "message": "bad"}]}),
                400,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        const NOW: u64 = 1_795_780_800;
        for body in [
            json!({"errors": [{"message": "slow", "extensions": {"retry_after": 90}}]}),
            json!({"extensions": {"retry_after": 90}}),
            json!({"errors": [{"error": {"retry_after": 90}}]}),
            json!({"errors": [{"detail": {"retry_after": 90}}]}),
            json!({"detail": {"errors": [{"retry_after": 90}]}}),
            json!({"detail": {"extensions": {"retry_after": 90}}}),
            // Deep nesting the old queue reader reached.
            json!({"error": {"error": {"error": {"error": {"error": {"error":
                {"error": {"error": {"error": {"error": {"error": {"error":
                {"retry_after": 90}}}}}}}}}}}}}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, NOW),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
        // A verdict stated only in a `detail` object /
        // `extensions` message is the detail text, never
        // raw JSON for the client or classifier.
        for body in [
            json!({"detail": {"message": "quota exceeded for this account"}}),
            json!({"errors": [{"extensions": {"message": "quota exceeded"}}]}),
            json!({"error": {"details": [{"message": "quota exceeded"}]}}),
        ] {
            let detail = super::error_detail(&body, 429);
            assert!(detail.contains("quota exceeded"), "{body} -> {detail}");
            assert!(!detail.contains('{'), "{body} -> {detail}");
        }
        // Throttled/blocked-for stated waits.
        for text in [
            "rate limited, throttled for 90 seconds",
            "quota exceeded, blocked for 90 seconds",
            "service unavailable for 90 seconds",
            "please pause for 90 seconds",
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(90)),
                "{text}"
            );
        }
    }

    #[test]
    fn machine_code_wording_twins_wave109() {
        // Wave 109 batch A: the machine-code underscore
        // twins of already-recognized spaced quota/auth/
        // overload phrases matched no needle, so a 429
        // `quota_exhausted` took the short hinted pacing
        // mark instead of the quota floor/stated wait,
        // an auth code on a client envelope stopped the
        // chain, and Groq's decommissioned-model and
        // Azure's deployment-not-found codes read as
        // terminal client errors.
        for text in [
            "request failed (code: quota_exhausted)",
            "request failed (code: free_allowance)",
            "request failed (code: allowance_exhausted)",
            "request failed (code: daily_limit_reached)",
            "request failed (code: usage_limit_reached)",
        ] {
            assert!(super::is_quota_wording(text), "{text}");
        }
        for text in [
            "request failed (code: free_allowance)",
            "request failed (code: allowance_exhausted)",
            "request failed (code: daily_allowance)",
        ] {
            assert!(super::is_clear_account_wording(text), "{text}");
        }
        for text in [
            "request failed (code: incorrect_api_key)",
            "request failed (code: invalid_credentials)",
            "request failed (code: missing_api_key)",
            "request failed (code: expired_api_key)",
            "request failed (code: invalid_access_token)",
            "request failed (code: access_token_expired)",
            "authorization failed for this key",
            "authentication required",
            "the api key is invalid",
        ] {
            assert!(super::is_auth_wording(text), "{text}");
        }
        for text in [
            "request failed (code: server_overloaded)",
            "request failed (code: model_overloaded)",
            "request failed (code: service_overloaded)",
            "request failed (code: engine_overloaded)",
        ] {
            assert!(super::is_overloaded_wording(text), "{text}");
        }
        for text in [
            "request failed (code: model_decommissioned)",
            "The model `llama-x` has been decommissioned and is no longer supported.",
            "request failed (code: deployment_not_found)",
            "request failed (code: DeploymentNotFound)",
        ] {
            assert!(super::is_invalid_model_wording(text), "{text}");
        }
        for (error, want) in [
            (
                json!({"code": "AuthorizationFailed", "message": "nope"}),
                401,
            ),
            (
                json!({"code": "ModelDecommissioned", "message": "gone"}),
                400,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
    }

    #[test]
    fn scrub_query_compounds_and_named_entities_wave109() {
        // Wave 109 batch A: the exact presented secret
        // echoed with named HTML entities (`&amp;`)
        // survived where the numeric-entity spelling
        // already scrubbed. The query-compound shapes
        // beside it (`X-Amz-Security-Token`, camelCase
        // private-key names) already scrub via the
        // field list and stay as regression coverage.
        for (input, want) in [
            (
                "GET https://b.s3.amazonaws.com/k?X-Amz-Security-Token=abc123secret456&x=1 failed",
                "GET https://b.s3.amazonaws.com/k?X-Amz-Security-Token=[redacted]&x=1 failed",
            ),
            (
                "GET https://api.example/v1?foo-api-key=abc123secret456&x=1 failed",
                "GET https://api.example/v1?foo-api-key=[redacted]&x=1 failed",
            ),
            (
                "GET https://api.example/v1?privateKey=abc123secret456&x=1 failed",
                "GET https://api.example/v1?privateKey=[redacted]&x=1 failed",
            ),
            (
                "GET https://api.example/v1?personalAccessToken=abc123secret456&x=1 failed",
                "GET https://api.example/v1?personalAccessToken=[redacted]&x=1 failed",
            ),
        ] {
            assert_eq!(scrub_upstream_error_message(input), want, "{input}");
        }
        // An encoded opener byte is not the literal
        // byte it encodes (`%25` for `%`, `\\` for `\`).
        let secret = vec!["k7%x9q2".to_string()];
        assert_eq!(
            super::scrub_exact_secrets("bad k7%25x9q2 key", &secret),
            "bad [redacted] key"
        );
        let secret = vec![r"k7\x9q2".to_string()];
        assert_eq!(
            super::scrub_exact_secrets(r"bad k7\\x9q2 key", &secret),
            "bad [redacted] key"
        );
        let secret = vec!["k7&x<9q2".to_string()];
        for echo in ["bad k7&amp;x&lt;9q2 key", "bad k7&#38;x&#60;9q2 key"] {
            let scrubbed = super::scrub_exact_secrets(echo, &secret);
            assert_eq!(scrubbed, "bad [redacted] key", "{echo}");
        }
    }

    #[test]
    fn candidate_scoped_verdict_on_quota_auth_envelopes_wave110() {
        // Wave 110 batch A: a dead-model or
        // context-overflow verdict stated alone on a
        // 401/402/403/429/5xx envelope was judged at the
        // envelope — every pooled key rotated and
        // retired/paced for a candidate fault every key
        // states identically (the content-filter
        // exemption's sibling), a 402 cooled the whole
        // provider as billing, and a 401 failed over
        // cooling nothing so the dead model re-burned an
        // attempt on every request. The candidate-scoped
        // verdict is the 400 the classifier already
        // judges (dead-candidate cooldown / larger-window
        // failover); quota/auth/rate wording beside it
        // keeps the envelope verdict.
        for (status, detail, want) in [
            (401, "model not found: llama-x", 400),
            (403, "prompt is too long: 9000 tokens > 8000 maximum", 400),
            (429, "unknown model: llama-x", 400),
            (402, "model not found: llama-x", 400),
            (503, "context_length_exceeded", 400),
            (500, "invalid_model", 400),
            // Envelopes already stating the candidate
            // verdict keep their status.
            (404, "model not found: llama-x", 404),
            (413, "prompt is too long: 9000 tokens > 8000 maximum", 413),
            (400, "model not found: llama-x", 400),
            // A second stated fault keeps its verdict.
            (429, "model not found; rate limit exceeded", 429),
            (401, "invalid model; invalid api key", 401),
            (402, "model not found; insufficient_quota", 402),
            (403, "prompt is too long; permission denied", 403),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(status, detail),
                want,
                "{status} {detail}"
            );
        }
        for (error, want) in [
            (json!({"code": 401, "message": "model not found: x"}), 400),
            (
                json!({"code": 429, "message": "prompt is too long: 9 > 8"}),
                400,
            ),
            (json!({"code": 402, "type": "invalid_model"}), 400),
            (json!({"code": 503, "type": "context_length_exceeded"}), 400),
            (
                json!({"code": 429, "message": "model not found; rate limit exceeded"}),
                429,
            ),
            (
                json!({"code": 401, "type": "invalid_model", "message": "invalid api key"}),
                401,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        // Usage/daily/monthly limit phrasings state the
        // same allowance window as `usage limit reached`.
        for text in [
            "you have reached your usage limit",
            "usage limit exceeded for this account",
            "request failed (code: usage_limit_exceeded)",
            "daily limit exceeded, try tomorrow",
            "request failed (code: daily_limit_exceeded)",
            "monthly limit reached for this key",
            "monthly usage limit exceeded",
        ] {
            assert!(super::is_quota_wording(text), "{text}");
        }
        // Uppercase and semicolon-less HTML entities are
        // the same echo a browser decodes.
        let secret = vec!["k7&x<z9q2".to_string()];
        for echo in [
            "bad k7&AMP;x&LT;z9q2 key",
            "bad k7&ampx&ltz9q2 key",
            "bad k7&#38x&#60z9q2 key",
            "bad k7&#x26x&#x3cz9q2 key",
        ] {
            assert_eq!(
                super::scrub_exact_secrets(echo, &secret),
                "bad [redacted] key",
                "{echo}"
            );
        }
    }

    #[test]
    fn content_verdict_beside_second_fault_and_hyphen_twins_wave111() {
        // Wave 111 batch A: a content verdict beside a
        // quota/auth/rate/overload fault is not
        // content-only (waves 98/100) — but the
        // in-stream typed-vocabulary early return, the
        // message-content arm, and the pre-stream
        // content guard still judged the content
        // wording alone, so the second fault's key
        // neither paced nor retired and the model
        // cooled nothing (or as a generic fault),
        // where the same detail on a 401/429 envelope
        // books the second fault.
        for (error, want) in [
            (
                json!({"type": "content_filter", "message": "insufficient_quota"}),
                429,
            ),
            (
                json!({"type": "content_filter", "message": "invalid api key"}),
                401,
            ),
            (
                json!({"type": "content_filter", "message": "rate limit exceeded"}),
                429,
            ),
            (
                json!({"type": "content_filter", "message": "server overloaded"}),
                529,
            ),
            (
                json!({"message": "content policy violation: quota exceeded"}),
                429,
            ),
            (
                json!({"message": "content policy violation: invalid api key"}),
                401,
            ),
            (
                json!({"code": 400, "type": "content_filter", "message": "rate limit exceeded"}),
                429,
            ),
            (
                json!({"code": 404, "type": "content_filter", "message": "rate limit exceeded"}),
                429,
            ),
            // Content alone keeps its verdict.
            (json!({"type": "content_filter", "message": "blocked"}), 403),
            (json!({"message": "content policy violation"}), 403),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        for (status, detail, want) in [
            (400, "content policy violation: rate limit exceeded", 429),
            (400, "content policy violation: invalid api key", 401),
            (404, "content_filter: server overloaded", 529),
            (400, "content policy violation", 400),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(status, detail),
                want,
                "{status} {detail}"
            );
        }
        // Hyphenated machine-code twins of the spaced /
        // underscored verdicts (wave 109 brought the
        // underscore forms): stated only as a slug
        // code, each matched no needle and took the
        // envelope verdict instead.
        assert!(super::is_quota_wording(
            "request failed (code: insufficient-quota)"
        ));
        assert!(super::is_quota_wording(
            "request failed (code: quota-exceeded)"
        ));
        assert!(super::is_clear_account_wording(
            "request failed (code: insufficient-quota)"
        ));
        assert!(super::is_account_billing_wording(
            "request failed (code: account-suspended)"
        ));
        assert!(super::is_account_billing_wording(
            "request failed (code: insufficient-credits)"
        ));
        assert!(super::is_rate_limit_wording(
            "request failed (code: rate-limit-exceeded)"
        ));
        assert!(super::is_rate_limit_wording(
            "request failed (code: too-many-requests)"
        ));
        assert!(super::is_overloaded_wording(
            "request failed (code: server-overloaded)"
        ));
        assert!(super::is_auth_wording(
            "request failed (code: invalid-api-key)"
        ));
        assert!(super::is_permission_wording(
            "request failed (code: permission-denied)"
        ));
        assert!(super::is_invalid_model_wording(
            "request failed (code: model-not-found)"
        ));
        assert!(super::is_context_overflow_wording(
            "request failed (code: context-length-exceeded)"
        ));
        for (error, want) in [
            (json!({"type": "rate-limit-error"}), 429),
            (json!({"type": "invalid-api-key"}), 401),
            (json!({"type": "access-denied"}), 403),
            (json!({"type": "context-length-exceeded"}), 400),
            (json!({"type": "model-not-found"}), 400),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        // A hyphen parameter suffix is the client
        // parameter error the underscore suffix already
        // states, not the verdict it prefixes.
        assert!(!super::is_invalid_model_wording(
            "invalid-model-parameter is not supported"
        ));
        assert!(!super::is_content_filter_wording(
            "content-filter-parameter is not supported"
        ));
    }

    #[test]
    fn dotted_slug_twins_and_dot_parameter_suffix_wave112() {
        // Wave 112 batch A: dotted machine codes
        // (`insufficient.quota`, `rate.limit.exceeded`,
        // `invalid.api.key`) are the underscored /
        // hyphenated verdicts they spell (waves 109 /
        // 111), but matched no needle: pre-stream they
        // took the envelope verdict (a 400 stayed a
        // terminal client error, a 429 took the short
        // pacing mark at model scope), and mid-stream
        // the vocabulary canonicalized only hyphens,
        // so the typed verdict read as a generic 502
        // and the dead/limited key neither paced nor
        // retired. The detail reader already keeps a
        // dotted token whole (`(code: ...)`).
        assert!(super::is_quota_wording(
            "request failed (code: insufficient.quota)"
        ));
        assert!(super::is_quota_wording(
            "request failed (code: quota.exceeded)"
        ));
        assert!(super::is_clear_account_wording(
            "request failed (code: insufficient.quota)"
        ));
        assert!(super::is_account_billing_wording(
            "request failed (code: account.suspended)"
        ));
        assert!(super::is_account_billing_wording(
            "request failed (code: insufficient.credits)"
        ));
        assert!(super::is_rate_limit_wording(
            "request failed (code: rate.limit.exceeded)"
        ));
        assert!(super::is_rate_limit_wording(
            "request failed (code: too.many.requests)"
        ));
        assert!(super::is_overloaded_wording(
            "request failed (code: server.overloaded)"
        ));
        assert!(super::is_auth_wording(
            "request failed (code: invalid.api.key)"
        ));
        assert!(super::is_permission_wording(
            "request failed (code: permission.denied)"
        ));
        assert!(super::is_invalid_model_wording(
            "request failed (code: model.not.found)"
        ));
        assert!(super::is_context_overflow_wording(
            "request failed (code: context.length.exceeded)"
        ));
        assert!(super::is_content_filter_wording(
            "request failed (code: content.filter)"
        ));
        // A stated per-model scope still wins over
        // the account reading of the dotted code.
        assert!(!super::is_quota_wording(
            "request failed (code: model.quota.exceeded)"
        ));
        assert!(!super::is_clear_account_wording(
            "request failed (code: model.quota.exceeded)"
        ));
        // Content beside a dotted second fault is
        // not content-only (wave 111 parity).
        assert!(!super::is_content_filter_only_wording(
            "content.filter: insufficient.quota"
        ));
        for (status, detail, want) in [
            (400, "request failed (code: rate.limit.exceeded)", 429),
            (400, "request failed (code: invalid.api.key)", 401),
            (404, "request failed (code: server.overloaded)", 529),
            (422, "request failed (code: permission.denied)", 403),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(status, detail),
                want,
                "{status} {detail}"
            );
        }
        for (error, want) in [
            (json!({"type": "rate.limit.error"}), 429),
            (json!({"type": "invalid.api.key"}), 401),
            (json!({"type": "access.denied"}), 403),
            (json!({"type": "context.length.exceeded"}), 400),
            (json!({"type": "model.not.found"}), 400),
            (json!({"type": "content.filter"}), 403),
            (json!({"type": "account.suspended"}), 402),
            (
                json!({"type": "content.filter", "message": "insufficient.quota"}),
                429,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        // A dot parameter suffix is the client
        // parameter error the spaced / underscored /
        // hyphenated suffix already states, not the
        // verdict it prefixes; a sentence boundary
        // before a parameter word is not a suffix.
        assert!(!super::is_invalid_model_wording(
            "invalid.model.parameter is not supported"
        ));
        assert!(!super::is_invalid_model_wording(
            "unknown model.parameter is not supported"
        ));
        assert!(!super::is_content_filter_wording(
            "content.filter.parameter is not supported"
        ));
        assert!(!super::is_content_filter_wording(
            "content_filter.parameter is not supported"
        ));
        assert!(super::is_invalid_model_wording(
            "model not found. Parameter tuning cannot fix it"
        ));
    }

    #[test]
    fn squashed_camel_case_twins_and_candidate_statuses_wave113() {
        // Wave 113 batch A: squashed camelCase typed
        // tokens (`AccountSuspended`, `BillingError`,
        // `ModelNotFound`, `PermissionError`) are the
        // underscored verdicts they spell (wave 108
        // canonicalized a subset in-stream and added
        // a subset of squashed needles), but most
        // matched no needle in any layer: pre-stream
        // a 400 stating only the class name stayed a
        // terminal client error, a 429
        // `AllowanceExhausted` took the short pacing
        // mark at model scope so siblings re-burned
        // the exhausted allowance, and mid-stream
        // `AccountSuspended` read as a generic 502
        // (key neither paced nor retired) while
        // `ModelNotFound` booked a 404 dead-catalog
        // verdict instead of the candidate 400.
        assert!(super::is_quota_wording(
            "request failed (code: AllowanceExhausted)"
        ));
        assert!(super::is_quota_wording(
            "request failed (code: DailyLimitExceeded)"
        ));
        assert!(super::is_clear_account_wording(
            "request failed (code: BillingError)"
        ));
        assert!(super::is_clear_account_wording(
            "request failed (code: PaymentRequired)"
        ));
        assert!(super::is_account_billing_wording(
            "request failed (code: AccountSuspended)"
        ));
        assert!(super::is_account_billing_wording(
            "request failed (code: InsufficientCredits)"
        ));
        assert!(super::is_rate_limit_wording(
            "request failed (code: RateLimitReached)"
        ));
        assert!(super::is_overloaded_wording(
            "request failed (code: ServerOverloaded)"
        ));
        assert!(super::is_auth_wording(
            "request failed (code: AuthorizationFailed)"
        ));
        assert!(super::is_auth_wording(
            "request failed (code: MissingApiKey)"
        ));
        assert!(super::is_permission_wording(
            "request failed (code: PermissionError)"
        ));
        assert!(super::is_invalid_model_wording(
            "request failed (code: ModelNotFound)"
        ));
        assert!(super::is_invalid_model_wording(
            "request failed (code: ModelNotFoundError)"
        ));
        assert!(super::is_context_overflow_wording(
            "request failed (code: ContextLengthExceeded)"
        ));
        assert!(super::is_content_filter_wording(
            "request failed (code: SafetyFilter)"
        ));
        assert!(super::is_content_filter_wording(
            "request failed (code: ContentFilterError)"
        ));
        // A stated per-model squashed scope still
        // wins over the account reading.
        assert!(!super::is_quota_wording(
            "request failed (code: ModelQuotaExceeded)"
        ));
        assert!(!super::is_clear_account_wording(
            "request failed (code: ModelQuotaExceeded)"
        ));
        // Content beside a squashed billing fault
        // is not content-only (wave 111 parity).
        assert!(!super::is_content_filter_only_wording(
            "content filter: BillingError"
        ));
        // Candidate-scoped statuses the wave-92 set
        // missed (406/407/414/417/425/431: endpoint
        // format, proxy credentials, gateway size /
        // expectation / header limits, and the
        // explicitly retryable Too Early) stated a
        // wording verdict no layer judged: the chain
        // stopped terminally and no key rotated,
        // paced, or retired.
        for (status, detail, want) in [
            (400, "request failed (code: RateLimitReached)", 429),
            (407, "request failed: invalid api key", 401),
            (425, "request failed: rate limit exceeded", 429),
            (431, "request failed: server overloaded", 529),
            (406, "request failed: permission denied", 403),
            (425, "request failed: content policy violation", 403),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(status, detail),
                want,
                "{status} {detail}"
            );
        }
        for (error, want) in [
            (json!({"name": "AccountSuspended"}), 402),
            (json!({"name": "InsufficientCredits"}), 402),
            (json!({"name": "ModelNotFound"}), 400),
            (json!({"name": "SafetyFilter"}), 403),
            (json!({"code": 407, "message": "invalid api key"}), 401),
            (json!({"code": 425, "message": "rate limit exceeded"}), 429),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        // A squashed parameter suffix stays the
        // client parameter error it prefixes.
        assert!(!super::is_invalid_model_wording(
            "request failed (code: ModelNotFoundParameter)"
        ));
        assert!(!super::is_content_filter_wording(
            "request failed (code: ContentFilterParameter)"
        ));
    }

    #[test]
    fn standard_typed_verdict_codes_wave114() {
        // Wave 114 batch A: standard typed verdict
        // codes the needle lists never learned stated
        // only as `error.code`/`type`/`name` read as a
        // terminal 400 pre-stream and a generic 502
        // mid-stream, where their spaced twins book
        // the verdict: the bare hyphenated/squashed
        // rate code (its underscored/dotted twins are
        // needles, and the quota-account list already
        // judges both spellings), `throttling_error`
        // (in-stream already 429 via `throttl`),
        // `authorization_error` beside the covered
        // `authentication_error`/`authorization_failed`,
        // the OAuth `invalid_token`/`token_expired`
        // pair, a revoked key, `insufficient_permissions`
        // and `forbidden_error` beside `permission_denied`,
        // the bare organisation/workspace/project/user
        // blocked forms (only the has-been spaced forms
        // and the account forms were needles), a locked/
        // inactive/closed account, depleted credits/
        // balance/quota/allowance beside the exhausted
        // forms, a failed/declined payment beside
        // `payment_required`, the underscored
        // `model_not_supported` beside its spaced twin,
        // `prompt_too_long`/`input_too_long` beside
        // "prompt is too long", and `content_moderation`/
        // `content_blocked` beside "content moderation".
        for detail in [
            "request failed (code: rate-limit)",
            "request failed (code: RateLimit)",
            "request failed (code: throttling_error)",
            "request failed (code: ThrottlingError)",
        ] {
            assert!(super::is_rate_limit_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                429,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: authorization_error)",
            "request failed (code: AuthorizationError)",
            "request failed (code: invalid_token)",
            "request failed (code: token_expired)",
            "request failed (code: expired_token)",
            "request failed (code: api_key_revoked)",
            "request failed: api key revoked",
        ] {
            assert!(super::is_auth_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                401,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: insufficient_permissions)",
            "request failed (code: InsufficientPermissions)",
            "request failed (code: forbidden_error)",
            "request failed (code: ForbiddenError)",
        ] {
            assert!(super::is_permission_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                403,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: organization_disabled)",
            "request failed (code: organisation_blocked)",
            "request failed (code: workspace_disabled)",
            "request failed (code: project_suspended)",
            "request failed (code: user_disabled)",
            "request failed (code: account_locked)",
            "request failed (code: credits_depleted)",
            "request failed (code: balance_depleted)",
            "request failed (code: payment_failed)",
            "request failed (code: payment_declined)",
        ] {
            assert!(super::is_account_billing_wording(detail), "{detail}");
            // The same account state on an auth
            // envelope is the quota/account verdict,
            // not a dead credential (the underscore
            // organisation form was missing there too).
            assert!(super::is_quota_account_wording(detail), "{detail}");
        }
        assert!(super::is_quota_account_wording(
            "request failed (code: organization_suspended)"
        ));
        assert!(super::is_quota_wording(
            "request failed (code: quota_depleted)"
        ));
        assert!(super::is_quota_wording(
            "request failed (code: allowance_depleted)"
        ));
        assert!(super::is_clear_account_wording(
            "request failed (code: allowance_depleted)"
        ));
        assert!(super::is_clear_account_wording(
            "request failed (code: payment_failed)"
        ));
        // A stated per-model scope still wins over
        // the depleted-allowance account reading.
        assert!(!super::is_quota_wording("model quota: allowance_depleted"));
        assert!(super::is_invalid_model_wording(
            "request failed (code: model_not_supported)"
        ));
        assert!(super::is_invalid_model_wording(
            "request failed (code: ModelNotSupported)"
        ));
        // The parameter suffix stays a client error.
        assert!(!super::is_invalid_model_wording(
            "request failed (code: model_not_supported_parameter)"
        ));
        for detail in [
            "request failed (code: prompt_too_long)",
            "request failed (code: input_too_long)",
        ] {
            assert!(super::is_context_overflow_wording(detail), "{detail}");
        }
        for detail in [
            "request failed (code: content_moderation)",
            "request failed (code: content_blocked)",
            "request failed (code: ContentBlocked)",
        ] {
            assert!(super::is_content_filter_wording(detail), "{detail}");
            assert!(super::is_content_filter_only_wording(detail), "{detail}");
        }
        // Content beside a depleted allowance is
        // not content-only (wave 111 parity).
        assert!(!super::is_content_filter_only_wording(
            "content_blocked: allowance_depleted"
        ));
        for (error, want) in [
            (json!({"type": "RateLimit"}), 429),
            (json!({"type": "authorization_error"}), 401),
            (json!({"type": "invalid_token"}), 401),
            (json!({"type": "token_expired"}), 401),
            (json!({"type": "api_key_revoked"}), 401),
            (json!({"type": "insufficient_permissions"}), 403),
            (json!({"type": "organization_disabled"}), 402),
            (json!({"type": "project_suspended"}), 402),
            (json!({"type": "credits_depleted"}), 402),
            (json!({"type": "allowance_depleted"}), 429),
            (json!({"type": "model_not_supported"}), 400),
            (json!({"type": "prompt_too_long"}), 400),
            (json!({"type": "content_blocked"}), 403),
            (json!({"code": 400, "type": "authorization_error"}), 401),
            (json!({"code": 407, "message": "invalid_token"}), 401),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
    }

    #[test]
    fn deferred_and_standard_typed_verdict_codes_wave115() {
        // Wave 115 batch A: the wave-114 deferred
        // codes that state one unambiguous verdict,
        // plus the standard typed codes the needle
        // lists still missed, stated only as
        // `error.code`/`type` read as a terminal 400
        // pre-stream and a generic 502 mid-stream:
        // `slow_down` pacing, `server_busy` /
        // `insufficient_capacity` / `model_unavailable`
        // overload, `subscription_expired` /
        // `trial_expired` / `plan_expired` account,
        // `safety_violation` content, `usage_exceeded`
        // quota. The in-stream vocabulary arms were
        // also narrower than the pre-stream helpers
        // (`invalid_credentials`, `missing_api_key`,
        // `monthly_spending_limit` stated only as the
        // type read 502/400 where the detail twin
        // books 401/402), and spaced account phrases
        // lacked their underscore machine-code twins
        // (`out_of_credits`, `requires_more_credits`).
        for detail in [
            "request failed (code: slow_down)",
            "request failed (code: SlowDown)",
            "please slow down",
            "request failed (code: throttle_error)",
            "request failed (code: too_many_concurrent_requests)",
            "request failed (code: concurrency_limit_exceeded)",
            "Rate limit is exceeded. Try again in 60 seconds.",
            "Requests have exceeded token rate limit of your current pricing tier.",
        ] {
            assert!(super::is_rate_limit_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                429,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: server_busy)",
            "request failed (code: ServerBusy)",
            "request failed (code: service_busy)",
            "request failed (code: insufficient_capacity)",
            "request failed (code: InsufficientCapacity)",
            "request failed (code: model_unavailable)",
            "request failed (code: ModelUnavailable)",
            "request failed (code: model_not_available)",
            "request failed (code: queue_exceeded)",
            "request failed (code: queue_full)",
            "The model is currently experiencing high demand.",
            "No instances available for model",
            "No available providers for the requested model",
        ] {
            assert!(super::is_overloaded_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                529,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: invalid_subscription_key)",
            "Access denied due to invalid subscription key.",
            "request failed (code: wrong_api_key)",
            "request failed (code: token_invalid)",
            "request failed (code: token_revoked)",
            "request failed (code: invalid_bearer_token)",
            "request failed (code: api_key_disabled)",
            "request failed (code: api_key_not_found)",
            "request failed (code: not_authorized)",
            "request failed (code: api_key_not_valid)",
            "request failed (code: auth_error)",
            "request failed (code: credentials_expired)",
            "request failed (code: invalid_access_key)",
        ] {
            assert!(super::is_auth_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                401,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: insufficient_scope)",
            "request failed (code: not_permitted)",
            "request failed (code: access_forbidden)",
            "request failed (code: forbidden_access)",
        ] {
            assert!(super::is_permission_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                403,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: subscription_expired)",
            "request failed (code: SubscriptionExpired)",
            "request failed (code: trial_expired)",
            "request failed (code: plan_expired)",
            "request failed (code: subscription_cancelled)",
            "Your free trial has expired",
            "request failed (code: budget_exceeded)",
            "request failed (code: spending_limit_exceeded)",
            "request failed (code: out_of_credits)",
            "request failed (code: no_credits_remaining)",
            "request failed (code: used_all_available_credits)",
            "request failed (code: monthly_spending_limit)",
            "request failed (code: spending_limit_reached)",
            "request failed (code: requires_more_credits)",
            "request failed (code: billing_suspended)",
            "request failed (code: negative_balance)",
        ] {
            assert!(super::is_account_billing_wording(detail), "{detail}");
            assert!(super::is_quota_account_wording(detail), "{detail}");
            assert!(super::is_clear_account_wording(detail), "{detail}");
        }
        // The clear-account underscore twins the
        // sibling skip judged missing.
        for detail in [
            "request failed (code: credit_balance_too_low)",
            "request failed (code: add_credits)",
            "request failed (code: add_a_payment_method)",
        ] {
            assert!(super::is_clear_account_wording(detail), "{detail}");
        }
        for detail in [
            "request failed (code: usage_exceeded)",
            "request failed (code: UsageExceeded)",
            "request failed (code: quota_limit_exceeded)",
            "request failed (code: allowance_exceeded)",
            "request failed (code: monthly_usage_limit)",
        ] {
            assert!(super::is_quota_wording(detail), "{detail}");
        }
        assert!(super::is_clear_account_wording(
            "request failed (code: allowance_exceeded)"
        ));
        // A stated per-model scope still wins over
        // the exceeded-allowance account reading.
        assert!(!super::is_quota_wording(
            "allowance exceeded for this model"
        ));
        for detail in [
            "request failed (code: model_not_deployed)",
            "request failed (code: model_not_enabled)",
            "request failed (code: model_disabled)",
            "request failed (code: model_retired)",
            "request failed (code: model_removed)",
            "request failed (code: no_such_deployment)",
            "request failed (code: model_is_not_supported)",
            "request failed (code: endpoint_not_found)",
        ] {
            assert!(super::is_invalid_model_wording(detail), "{detail}");
        }
        // The parameter suffix stays a client error.
        assert!(!super::is_invalid_model_wording(
            "request failed (code: model_disabled_parameter)"
        ));
        for detail in [
            "request failed (code: safety_violation)",
            "request failed (code: SafetyViolation)",
            "request failed (code: safety_policy_violation)",
            "request failed (code: usage_policy_violation)",
            "request failed (code: content_violation)",
            "request failed (code: unsafe_content)",
            "request failed (code: content_rejected)",
            "request failed (code: guardrail_blocked)",
            "request failed (code: prompt_blocked)",
            "request failed (code: content_flagged)",
            "request failed (code: content_filtering)",
            "request failed (code: disallowed_content)",
        ] {
            assert!(super::is_content_filter_wording(detail), "{detail}");
            assert!(super::is_content_filter_only_wording(detail), "{detail}");
        }
        // Bare `policy_violation` states no content
        // verdict: an account usage-policy block
        // states it too (deferred, wave 114/115).
        assert!(!super::is_content_filter_wording(
            "request failed (code: policy_violation)"
        ));
        for detail in [
            "request failed (code: context_exceeded)",
            "request failed (code: maximum_context_length)",
            "request failed (code: prompt_is_too_long)",
            "request failed (code: message_too_long)",
            "request failed (code: conversation_too_long)",
        ] {
            assert!(super::is_context_overflow_wording(detail), "{detail}");
        }
        for (error, want) in [
            (json!({"type": "slow_down"}), 429),
            (json!({"type": "server_busy"}), 529),
            (json!({"type": "insufficient_capacity"}), 529),
            (json!({"type": "model_unavailable"}), 529),
            (json!({"type": "subscription_expired"}), 402),
            (json!({"type": "trial_expired"}), 402),
            (json!({"type": "usage_exceeded"}), 429),
            (json!({"type": "safety_violation"}), 403),
            (json!({"type": "invalid_credentials"}), 401),
            (json!({"type": "missing_api_key"}), 401),
            (json!({"type": "expired_api_key"}), 401),
            (json!({"type": "invalid_client"}), 401),
            (json!({"type": "incorrect_api_key"}), 401),
            (json!({"type": "api_key_not_found"}), 401),
            (json!({"type": "monthly_spending_limit"}), 402),
            (json!({"type": "out_of_credits"}), 402),
            (json!({"type": "requires_more_credits"}), 402),
            (json!({"type": "budget_exceeded"}), 402),
            (json!({"type": "model_disabled"}), 400),
            (json!({"type": "message_too_long"}), 400),
            (json!({"code": 400, "type": "invalid_credentials"}), 401),
            (json!({"code": 400, "type": "server_busy"}), 529),
            (json!({"code": 400, "type": "subscription_expired"}), 402),
            (json!({"code": 400, "type": "usage_exceeded"}), 429),
            (json!({"message": "allowance depleted"}), 429),
            (json!({"message": "server is busy, please try again"}), 529),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
    }

    #[test]
    fn standard_typed_verdict_containers_and_waits_wave116() {
        // Wave 116 batch A: standard typed codes whose
        // spaced twins already booked a verdict read as
        // a generic 502 mid-stream / terminal 400
        // pre-stream (no key rotated, paced, or
        // retired), the Azure `innererror` and other
        // standard containers/field spellings stated
        // the verdict where no reader judged it, and
        // stated waits in softened / field / ISO
        // spellings paced nothing.
        for detail in [
            "request failed (code: throttling_exception)",
            "request failed (code: concurrent_request_limit)",
            "request failed (code: max_concurrent_requests)",
            "request failed (code: concurrency_limit)",
        ] {
            assert!(super::is_rate_limit_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                429,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: auth_failure)",
            "request failed (code: login_required)",
            "request failed (code: missing_credentials)",
            "request failed (code: credentials_missing)",
            "request failed (code: no_api_key)",
            "request failed (code: api_key_required)",
            "request failed (code: expired_access_token)",
            "request failed (code: revoked_api_key)",
            "request failed (code: disabled_api_key)",
            "request failed (code: suspended_api_key)",
        ] {
            assert!(super::is_auth_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                401,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: permission_required)",
            "request failed (code: authorization_denied)",
            "request failed (code: no_access_to_model)",
        ] {
            assert!(super::is_permission_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                403,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: gateway_overloaded)",
            "request failed (code: no_capacity)",
            "request failed (code: at_capacity)",
            "request failed (code: over_capacity)",
            "request failed (code: too_busy)",
            "request failed (code: high_load)",
            "request failed (code: temporarily_busy)",
        ] {
            assert!(super::is_overloaded_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                529,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: account_expired)",
            "request failed (code: account_not_active)",
            "request failed (code: org_suspended)",
            "request failed (code: organization_inactive)",
            "request failed (code: trial_exhausted)",
            "request failed (code: free_trial_exhausted)",
            "request failed (code: credits_ran_out)",
            "request failed (code: payment_method_required)",
            "request failed (code: no_payment_method)",
            "request failed (code: billing_not_enabled)",
        ] {
            assert!(super::is_account_billing_wording(detail), "{detail}");
            assert!(super::is_quota_account_wording(detail), "{detail}");
        }
        for detail in [
            "request failed (code: trial_exhausted)",
            "request failed (code: free_trial_exhausted)",
            "request failed (code: credits_ran_out)",
            "request failed (code: payment_method_required)",
            "request failed (code: payment_method_missing)",
            "request failed (code: no_payment_method)",
            "request failed (code: billing_not_enabled)",
            "request failed (code: free_tier_exhausted)",
        ] {
            assert!(super::is_clear_account_wording(detail), "{detail}");
        }
        assert!(super::is_quota_wording(
            "request failed (code: free_tier_exhausted)"
        ));
        for detail in [
            "request failed (code: unsupported_model)",
            "request failed (code: model_unsupported)",
            "request failed (code: no_such_model)",
            "request failed (code: model_does_not_exist)",
            "request failed (code: unknown_deployment)",
            "request failed (code: invalid_deployment)",
            "request failed (code: deployment_not_available)",
            "request failed (code: model_not_active)",
            "request failed (code: model_inactive)",
            "request failed (code: unknown_endpoint)",
        ] {
            assert!(super::is_invalid_model_wording(detail), "{detail}");
        }
        assert!(!super::is_invalid_model_wording(
            "request failed (code: unsupported_model_parameter)"
        ));
        for detail in [
            "request failed (code: context_limit_exceeded)",
            "request failed (code: max_context_exceeded)",
            "request failed (code: input_length_exceeded)",
            "request failed (code: max_input_length_exceeded)",
            "request failed (code: input_token_limit_exceeded)",
        ] {
            assert!(super::is_context_overflow_wording(detail), "{detail}");
        }
        for detail in [
            "request failed (code: response_blocked)",
            "request failed (code: safety_rejected)",
            "request failed (code: blocked_content)",
            "request failed (code: moderation_rejected)",
            "request failed (code: flagged_content)",
        ] {
            assert!(super::is_content_filter_wording(detail), "{detail}");
            assert!(super::is_content_filter_only_wording(detail), "{detail}");
        }
        for (error, want) in [
            (json!({"type": "throttling_exception"}), 429),
            (json!({"type": "login_required"}), 401),
            (json!({"type": "permission_required"}), 403),
            (json!({"type": "gateway_overloaded"}), 529),
            (json!({"type": "account_expired"}), 402),
            (json!({"type": "free_tier_exhausted"}), 429),
            (json!({"type": "unsupported_model"}), 400),
            (json!({"type": "context_limit_exceeded"}), 400),
            (json!({"type": "response_blocked"}), 403),
            // Standard containers state the verdict in
            // their entries, as `errors[]` already did.
            (
                json!({"error": {"innererror": {"code": "insufficient_quota"}}}),
                429,
            ),
            (
                json!({"error": {"inner_error": {"code": "invalid_api_key"}}}),
                401,
            ),
            (
                json!({"data": {"error": {"code": "rate_limit_error"}}}),
                429,
            ),
            (
                json!({"result": {"error": {"code": "insufficient_quota"}}}),
                429,
            ),
            (json!({"fault": {"code": "insufficient_quota"}}), 429),
            (json!({"exception": {"type": "rate_limit_error"}}), 429),
            (
                json!({"error": {"cause": {"code": "invalid_api_key"}}}),
                401,
            ),
            (
                json!({"error_details": [{"code": "insufficient_quota"}]}),
                429,
            ),
            (
                json!({"error": {"metadata": {"code": "insufficient_quota"}}}),
                429,
            ),
            // Field spellings state the same typed verdict.
            (json!({"error": {"errCode": "insufficient_quota"}}), 429),
            (json!({"error": {"error-code": "insufficient_quota"}}), 429),
            (json!({"error": {"error_name": "insufficient_quota"}}), 429),
            (json!({"error": {"errorName": "rate_limit_error"}}), 429),
            (json!({"error": {"http_status_code": 429}}), 429),
            (json!({"error": {"error_status": 401}}), 401),
            (json!({"error": {"errorStatus": "RESOURCE_EXHAUSTED"}}), 429),
            (json!({"error": {"response_code": 429}}), 429),
            // Message-field spellings carry the verdict
            // and its stated wait.
            (
                json!({"error": {"msg": "quota exceeded, retry in 60 seconds"}}),
                429,
            ),
            (json!({"error": {"description": "invalid api key"}}), 401),
            (json!({"error": {"title": "Too Many Requests"}}), 429),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        // The detail and typed-numeric readers judge
        // the same containers/fields (pre-stream parity).
        let body =
            json!({"error": {"code": "bad_request", "innererror": {"code": "insufficient_quota"}}});
        assert!(
            super::error_detail(&body, 400).contains("insufficient_quota"),
            "{}",
            super::error_detail(&body, 400)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({"data": {"error": {"http_status_code": 429}}})),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({"error": {"innererror": {"code": 401}}})),
            Some(401)
        );
        // Stated waits in the same containers, the
        // protobuf Duration object, and a `reason`
        // message.
        for (body, want) in [
            (json!({"error": {"innererror": {"retry_after": 60}}}), 60),
            (json!({"data": {"retry_after": 60}}), 60),
            (json!({"fault": {"retry_after": 60}}), 60),
            (json!({"error": {"metadata": {"retry_after": 60}}}), 60),
            (json!({"error": {"msg": "retry in 60 seconds"}}), 60),
            (
                json!({"error": {"reason": "quota exceeded, retry in 60 seconds"}}),
                60,
            ),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(want)),
                "{body}"
            );
        }
        assert_eq!(
            super::body_stated_wait(
                &json!({"error": {"retry_delay": {"seconds": 60, "nanos": 500_000_000}}})
            ),
            Some(Duration::from_millis(60_500))
        );
        for (text, want) in [
            ("retry in at least 60 seconds", 60),
            ("retry after at least 5 minutes", 300),
            ("wait at least 30 seconds", 30),
            ("retry in around 60 seconds", 60),
            ("retry in roughly 60 seconds", 60),
            ("do not retry for 60 seconds", 60),
            ("don't retry for 5 minutes", 300),
            ("no retries for 60 seconds", 60),
            ("retry_after_seconds=60", 60),
            ("retry_in_seconds: 60", 60),
            ("wait_seconds: 60", 60),
            ("cooldown_seconds: 60", 60),
            ("backoff: 60 seconds", 60),
            ("back-off for 60 seconds", 60),
            ("retry in 1_000 seconds", 1000),
            ("retry in +60 seconds", 60),
            ("retry in half an hour", 1800),
            ("retry after PT5M", 300),
            ("retry_delay: PT1M30S", 90),
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(want)),
                "{text}"
            );
        }
        // Credential shapes the scrubber leaked: the
        // AWS secret-access-key field, a Slack
        // rotation token, and a Google refresh token.
        for input in [
            "secret_access_key = wJalrXUtnFEMIK7MDENGbPxRfiCYzAbCdEfGh",
            "aws_secret_access_key: wJalrXUtnFEMIK7MDENGbPxRfiCYzAbCdEfGh",
            "token xoxe-abcdefghij0123456789klmnop",
            "refresh 1//0gabcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJ",
        ] {
            let scrubbed = scrub_upstream_error_message(input);
            assert!(scrubbed.contains("[redacted]"), "{input} -> {scrubbed}");
            assert!(
                !scrubbed.contains("wJalrXUtn")
                    && !scrubbed.contains("abcdefghij0123")
                    && !scrubbed.contains("0gabcdefghij"),
                "{input} -> {scrubbed}"
            );
        }
    }

    #[test]
    fn standard_typed_verdict_containers_and_waits_wave117() {
        // Wave 117 batch A: standard provider verdict
        // codes stated only as `error.code` on a generic
        // envelope read as a terminal client error or a
        // generic fault (OpenAI billing hard limit,
        // OpenRouter key limit, Anthropic invalid
        // x-api-key, OAuth invalid_grant, Bedrock model
        // not ready, gRPC deadline, typed server/api/
        // gateway errors), the Apigee faultstring/
        // errorcode and errmsg/statusMessage/error_info
        // shapes stated the verdict where no reader
        // judged it, range/half/word-count stated waits
        // paced nothing, and query-form hyphen compound
        // credentials plus GOCSPX/SendGrid/Resend/
        // Supabase/Databricks/Slack-webhook/Telegram
        // shapes leaked through the scrubber.
        for detail in [
            "request failed (code: tpm_limit_exceeded)",
            "request failed (code: rpm_limit_exceeded)",
            "tokens per minute limit exceeded",
            "requests per minute limit reached",
        ] {
            assert!(super::is_rate_limit_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                429,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: invalid_x_api_key)",
            "request failed (code: invalid_grant)",
            "invalid refresh token",
        ] {
            assert!(super::is_auth_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                401,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: model_not_allowed)",
            "request failed (code: insufficient_privileges)",
            "not allowed to access this model",
            "User location is not supported for the API use",
            "request failed (code: unsupported_region)",
        ] {
            assert!(super::is_permission_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                403,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: billing_hard_limit_reached)",
            "Billing hard limit has been reached",
            "request failed (code: no_active_subscription)",
            "request failed (code: subscription_not_active)",
            "request failed (code: billing_not_active)",
            "Your resource is temporarily blocked because we detected unusual behavior",
        ] {
            assert!(super::is_account_billing_wording(detail), "{detail}");
            assert!(super::is_clear_account_wording(detail), "{detail}");
            assert!(super::is_quota_account_wording(detail), "{detail}");
        }
        // The OpenRouter per-key limit is the tried
        // key's quota window, not clear account state:
        // sibling keys keep their own limit.
        let key_limit = "Key limit exceeded (daily limit)";
        assert!(super::is_quota_wording(key_limit), "{key_limit}");
        assert!(!super::is_clear_account_wording(key_limit), "{key_limit}");
        assert!(super::is_invalid_model_wording(
            "request failed (code: engine_not_found)"
        ));
        // Typed transient upstream verdicts on a generic
        // envelope are candidate faults (502, or 504 for
        // the timeout shapes), never a terminal client
        // error; the in-stream twin already books them
        // as 502/503/504.
        for (detail, want) in [
            ("request failed (code: server_error)", 502),
            ("request failed (code: api_error)", 502),
            ("request failed (code: internal_error)", 502),
            ("request failed (code: internal_server_error)", 502),
            ("request failed (code: upstream_error)", 502),
            ("request failed (code: bad_gateway)", 502),
            ("request failed (code: connection_error)", 502),
            ("request failed (code: network_error)", 502),
            ("request failed (code: model_not_ready)", 502),
            ("ModelNotReadyException: model is not ready", 502),
            ("request failed (code: service_unavailable)", 502),
            ("request failed (code: temporarily_unavailable)", 502),
            ("ServiceUnavailableException", 502),
            ("request failed (code: deadline_exceeded)", 504),
            ("request failed (code: timeout_error)", 504),
            ("request failed (code: gateway_timeout)", 504),
            ("request failed (code: upstream_timeout)", 504),
            ("request failed (code: request_timeout)", 504),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                want,
                "{detail}"
            );
        }
        for (error, want) in [
            (json!({"type": "billing_hard_limit_reached"}), 402),
            (json!({"type": "key_limit_exceeded"}), 429),
            (json!({"type": "invalid_x_api_key"}), 401),
            (json!({"type": "invalid_grant"}), 401),
            (json!({"type": "model_not_allowed"}), 403),
            (json!({"type": "no_active_subscription"}), 402),
            (json!({"type": "temporarily_blocked"}), 402),
            (json!({"type": "engine_not_found"}), 400),
            (json!({"type": "tpm_limit_exceeded"}), 429),
            // A generic numeric beside the typed
            // transient verdict states nothing.
            (json!({"code": 400, "type": "server_error"}), 502),
            (json!({"code": 400, "type": "api_error"}), 502),
            (json!({"code": 422, "type": "model_not_ready"}), 502),
            (json!({"code": 400, "type": "deadline_exceeded"}), 504),
            (json!({"code": 400, "type": "timeout_error"}), 504),
            (json!({"code": 400, "type": "gateway_timeout"}), 504),
            // Apigee fault shape: faultstring message,
            // detail.errorcode typed verdict.
            (
                json!({"fault": {"faultstring": "Rate limit exceeded", "detail": {"errorcode": "policies.ratelimit.QuotaViolation"}}}),
                429,
            ),
            (
                json!({"fault": {"faultstring": "Invalid API key", "detail": {"errorcode": "oauth.v2.InvalidApiKey"}}}),
                401,
            ),
            // Message/typed field spellings and the
            // error_info container state the verdict.
            (json!({"error": {"errmsg": "invalid api key"}}), 401),
            (json!({"error": {"errMsg": "quota exceeded"}}), 429),
            (json!({"error": {"statusMessage": "invalid api key"}}), 401),
            (json!({"error": {"error_text": "quota exceeded"}}), 429),
            (
                json!({"error": {"error_info": {"code": "insufficient_quota"}}}),
                429,
            ),
            (
                json!({"error": {"errorInfo": {"code": "invalid_api_key"}}}),
                401,
            ),
            (json!({"error": {"errorcode": "insufficient_quota"}}), 429),
            (
                json!({"error": {"failure_reason": "insufficient_quota"}}),
                429,
            ),
            (json!({"error": {"error_reason": "invalid_api_key"}}), 401),
            (json!({"error": {"error_subcode": 429}}), 429),
            (json!({"error": {"subcode": 401}}), 401),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        // The detail, typed-numeric, content, and
        // stated-wait readers judge the same shapes.
        let body = json!({"fault": {"faultstring": "quota exceeded, retry in 60 seconds", "detail": {"errorcode": "insufficient_quota"}}});
        assert!(
            super::error_detail(&body, 400).contains("insufficient_quota"),
            "{}",
            super::error_detail(&body, 400)
        );
        assert_eq!(
            super::body_stated_wait(&body),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            super::typed_numeric_status(&json!({"error": {"error_subcode": 429}})),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({"error": {"error_info": {"code": 401}}})),
            Some(401)
        );
        assert!(super::is_content_filter_error(&json!({
            "fault": {"faultstring": "blocked", "detail": {"errorcode": "content_filter"}}
        })));
        for (text, want) in [
            ("retry in 15-30 seconds", 30),
            ("retry in 15 to 30 seconds", 30),
            ("try again in 1-2 minutes", 120),
            ("retry in half hour", 1800),
            ("retry in quarter of an hour", 900),
            ("retry in thirteen minutes", 780),
            ("retry in a couple of minutes", 120),
            ("retrying after 60 seconds", 60),
            ("try later in 60 seconds", 60),
            ("check back after 5 minutes", 300),
            ("resubmit in 60 seconds", 60),
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(want)),
                "{text}"
            );
        }
        for input in [
            "see https://api.example.com/v1?x-api-key=abc123secret456def&model=x",
            "see https://api.example.com/v1?anthropic-api-key=abc123secret456def",
            "see https://api.example.com/v1?x-auth-token=abc123secret456def",
            "see https://api.example.com/v1?bearer-token=abc123secret456def",
            "see https://api.example.com/v1?X-Amz-Security-Token=abc123secret456def",
            "see https://api.example.com/v1?secret-access-key=abc123secret456def",
            "client_secret GOCSPX-abcdefghij0123456789klmnop",
            "key re_abcdefghij0123456789klmnop",
            "key sbp_abcdefghij0123456789klmnopqrstuv",
            "key sb_secret_abcdefghij0123456789klmnop",
            "key dapiabcdefghij0123456789klmnopqrst",
            "hook https://hooks.slack.com/services/T0123ABCD/B0123ABCD/abcdefghij0123456789kl",
            "bot 123456789:AAEabcdefghij0123456789klmnopqrstuv",
        ] {
            let scrubbed = scrub_upstream_error_message(input);
            assert!(scrubbed.contains("[redacted]"), "{input} -> {scrubbed}");
            assert!(
                !scrubbed.contains("abc123secret456") && !scrubbed.contains("abcdefghij0123"),
                "{input} -> {scrubbed}"
            );
        }
        // Split so the fake shape is not itself a
        // contiguous credential-shaped string in the
        // source (push protection flags it).
        let sendgrid = format!(
            "key {}.{}.{}",
            "SG", "abcdefghij0123456789kl", "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG"
        );
        let scrubbed = scrub_upstream_error_message(&sendgrid);
        assert!(scrubbed.contains("[redacted]"), "{scrubbed}");
        assert!(!scrubbed.contains("abcdefghij0123"), "{scrubbed}");
    }

    #[test]
    fn standard_typed_verdict_containers_and_waits_wave118() {
        // Wave 118 batch A: standard provider verdict
        // codes stated only as `error.code` on a generic
        // envelope read as a terminal client error or a
        // generic fault (Azure RequestRateTooLarge,
        // Google API_KEY_SERVICE_BLOCKED, hourly/weekly
        // allowance windows, restricted/terminated
        // accounts, declined/expired payment methods,
        // missing subscriptions, cost/usage caps,
        // maintenance/no-endpoint overload, provider/
        // model transient errors), the SOAP faultcode
        // and camelCase message/container spellings
        // stated the verdict where no reader judged it,
        // unit-carrying range and stacked-softener
        // stated waits understated the window, and
        // Fireworks/Jina/Voyage/Pinecone/LangSmith/
        // GitLab/Twilio shapes plus subscription-key
        // query credentials leaked through the scrubber.
        for detail in [
            "request failed (code: request_rate_too_large)",
            "request failed (code: RequestRateTooLarge)",
            "request rate too large",
            "request failed (code: request_limit_exceeded)",
            "request failed (code: request_limit_reached)",
            "request failed (code: parallel_limit_exceeded)",
            "request failed (code: inflight_limit_exceeded)",
            "request failed (code: max_parallel_requests)",
            "request failed (code: too_many_parallel_requests)",
        ] {
            assert!(super::is_rate_limit_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                429,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: hourly_limit_exceeded)",
            "request failed (code: hourly_limit_reached)",
            "request failed (code: weekly_limit_exceeded)",
            "request failed (code: weekly_limit_reached)",
            "request failed (code: hourly_quota)",
            "request failed (code: weekly_quota)",
            "request failed (code: quota_limit_reached)",
        ] {
            assert!(super::is_quota_wording(detail), "{detail}");
        }
        for detail in [
            "request failed (code: session_expired)",
            "request failed (code: expired_session)",
            "request failed (code: invalid_session)",
            "request failed (code: session_invalid)",
        ] {
            assert!(super::is_auth_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                401,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: api_key_service_blocked)",
            "request failed (code: ApiKeyServiceBlocked)",
            "request failed (code: model_access_denied)",
            "request failed (code: access_not_granted)",
            "request failed (code: ip_not_allowed)",
            "request failed (code: ip_blocked)",
            "request failed (code: region_blocked)",
            "request failed (code: country_blocked)",
            "request failed (code: geo_blocked)",
            "request failed (code: unsupported_location)",
            "request failed (code: location_not_supported)",
            "request failed (code: region_restricted)",
        ] {
            assert!(super::is_permission_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                403,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: account_restricted)",
            "request failed (code: organization_restricted)",
            "request failed (code: org_restricted)",
            "request failed (code: account_terminated)",
            "request failed (code: access_terminated)",
        ] {
            assert!(super::is_account_billing_wording(detail), "{detail}");
            assert!(super::is_quota_account_wording(detail), "{detail}");
        }
        for detail in [
            "request failed (code: card_declined)",
            "request failed (code: card_expired)",
            "request failed (code: payment_method_declined)",
            "request failed (code: payment_method_expired)",
            "request failed (code: invalid_payment_method)",
            "request failed (code: subscription_not_found)",
            "request failed (code: SubscriptionNotFound)",
            "request failed (code: no_subscription)",
            "request failed (code: subscription_missing)",
            "request failed (code: subscription_required)",
            "request failed (code: billing_required)",
            "request failed (code: credits_expired)",
            "request failed (code: balance_expired)",
            "request failed (code: prepaid_balance_exhausted)",
            "request failed (code: cost_limit_exceeded)",
            "request failed (code: cost_limit_reached)",
            "request failed (code: usage_cap_exceeded)",
            "request failed (code: spend_cap_exceeded)",
            "request failed (code: spending_cap_reached)",
            "request failed (code: budget_limit_exceeded)",
            "request failed (code: budget_limit_reached)",
        ] {
            assert!(super::is_account_billing_wording(detail), "{detail}");
            assert!(super::is_clear_account_wording(detail), "{detail}");
            assert!(super::is_quota_account_wording(detail), "{detail}");
        }
        for detail in [
            "request failed (code: under_maintenance)",
            "request failed (code: scheduled_maintenance)",
            "request failed (code: maintenance_mode)",
            "request failed (code: service_maintenance)",
            "request failed (code: temporarily_down)",
            "request failed (code: provider_down)",
            "request failed (code: upstream_down)",
            "No endpoints found for this model",
            "request failed (code: no_endpoints_available)",
        ] {
            assert!(super::is_overloaded_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                529,
                "{detail}"
            );
        }
        for (detail, want) in [
            ("request failed (code: provider_error)", 502),
            ("request failed (code: upstream_provider_error)", 502),
            ("Provider returned error", 502),
            ("request failed (code: provider_returned_error)", 502),
            ("request failed (code: model_error)", 502),
            ("ModelErrorException", 502),
            ("request failed (code: unimplemented)", 502),
            ("request failed (code: data_loss)", 502),
            ("request failed (code: model_timeout)", 504),
            ("ModelTimeoutException", 504),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                want,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: moderation_error)",
            "request failed (code: input_flagged)",
            "request failed (code: flagged_input)",
        ] {
            assert!(super::is_content_filter_wording(detail), "{detail}");
            assert!(super::is_content_filter_only_wording(detail), "{detail}");
        }
        for (error, want) in [
            (json!({"type": "request_rate_too_large"}), 429),
            (json!({"type": "RequestRateTooLarge"}), 429),
            (json!({"type": "hourly_limit_exceeded"}), 429),
            (json!({"type": "session_expired"}), 401),
            (json!({"type": "api_key_service_blocked"}), 403),
            (json!({"type": "account_restricted"}), 402),
            (json!({"type": "card_declined"}), 402),
            (json!({"type": "subscription_not_found"}), 402),
            (json!({"type": "under_maintenance"}), 529),
            (json!({"code": 400, "type": "provider_error"}), 502),
            (json!({"code": 400, "type": "model_timeout"}), 504),
            (json!({"type": "moderation_error"}), 403),
            // SOAP/Apigee faultcode beside faultstring.
            (
                json!({"fault": {"faultstring": "slow", "faultcode": "insufficient_quota"}}),
                429,
            ),
            (json!({"error": {"faultCode": "invalid_api_key"}}), 401),
            (json!({"error": {"statusText": "invalid_api_key"}}), 401),
            (json!({"error": {"errorText": "quota exceeded"}}), 429),
            (json!({"error": {"err_msg": "invalid api key"}}), 401),
            (json!({"error": {"errMessage": "quota exceeded"}}), 429),
            (json!({"error": {"errorMsg": "invalid api key"}}), 401),
            (json!({"error": {"faultString": "quota exceeded"}}), 429),
            (json!({"error": {"fault_string": "invalid api key"}}), 401),
            (
                json!({"error": {"innerError": {"code": "insufficient_quota"}}}),
                429,
            ),
            (
                json!({"error": {"errorDetails": {"code": "invalid_api_key"}}}),
                401,
            ),
            (
                json!({"error": {"errorDetail": {"code": "insufficient_quota"}}}),
                429,
            ),
            (
                json!({"error": {"sub_error": {"code": "invalid_api_key"}}}),
                401,
            ),
            (
                json!({"error": {"root_cause": {"code": "insufficient_quota"}}}),
                429,
            ),
            (
                json!({"error": {"rootCause": {"code": "invalid_api_key"}}}),
                401,
            ),
            (
                json!({"error": {"caused_by": {"code": "insufficient_quota"}}}),
                429,
            ),
            (
                json!({"error": {"causedBy": {"code": "invalid_api_key"}}}),
                401,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        // The detail, typed-numeric, content, and
        // stated-wait readers judge the same shapes.
        let body = json!({"fault": {"faultstring": "quota exceeded, retry in 60 seconds", "faultcode": "insufficient_quota"}});
        assert!(
            super::error_detail(&body, 400).contains("insufficient_quota"),
            "{}",
            super::error_detail(&body, 400)
        );
        assert_eq!(
            super::body_stated_wait(&body),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            super::typed_numeric_status(&json!({"error": {"faultcode": 429}})),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({"error": {"innerError": {"code": 401}}})),
            Some(401)
        );
        assert!(super::is_content_filter_error(&json!({
            "fault": {"faultstring": "blocked", "faultcode": "content_filter"}
        })));
        assert!(super::is_content_filter_error(&json!({
            "error": {"failureCode": "content_filter"}
        })));
        assert!(super::is_content_filter_error(&json!({
            "error": {"responseCode": "content_filter"}
        })));
        assert!(super::is_content_filter_error(&json!({
            "error": {"statusText": "content_filter"}
        })));
        assert!(super::is_content_filter_error(&json!({
            "error": {"root_cause": {"code": "content_filter"}}
        })));
        // Minute/hour stated-wait fields and the
        // reset-in/try-again-in spellings.
        for (body, want) in [
            (json!({"error": {"retry_after_minutes": 2}}), 120),
            (json!({"error": {"retryAfterMinutes": 2}}), 120),
            (json!({"error": {"wait_minutes": 3}}), 180),
            (json!({"error": {"cooldown_minutes": 1}}), 60),
            (json!({"error": {"reset_in": 90}}), 90),
            (json!({"error": {"resets_in": 90}}), 90),
            (json!({"error": {"try_again_in": 90}}), 90),
            (json!({"error": {"tryAgainIn": 90}}), 90),
            (json!({"error": {"root_cause": {"retry_after": 45}}}), 45),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(want)),
                "{body}"
            );
        }
        for (text, want) in [
            ("retry in 15 seconds to 30 seconds", 30),
            ("retry in 1 minute to 2 minutes", 120),
            ("retry in 15\u{2013}30 seconds", 30),
            ("retry in at least about 60 seconds", 60),
            ("retry in roughly another 5 minutes", 300),
            ("next retry in 60 seconds", 60),
            ("next attempt in 60 seconds", 60),
            ("attempt again in 60 seconds", 60),
            ("trying again in 60 seconds", 60),
            ("resend in 60 seconds", 60),
            ("quota will reset in 5 minutes", 300),
            ("becomes available in 60 seconds", 60),
            ("cooldown ends in 60 seconds", 60),
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(want)),
                "{text}"
            );
        }
        for input in [
            "key fw_abcdefghij0123456789klmnop",
            "key jina_abcdefghij0123456789klmnop",
            "key pa-abcdefghij0123456789klmnop",
            "key pcsk_abcdefghij0123456789klmnop",
            "key lsv2_pt_abcdefghij0123456789klmnop",
            "key lsv2_sk_abcdefghij0123456789klmnop",
            "key glrt-abcdefghij0123456789klmnop",
            "key gldt-abcdefghij0123456789klmnop",
            "see https://api.example.com/v1?subscription-key=abc123secret456def",
            "see https://api.example.com/v1?ocp-apim-subscription-key=abc123secret456def",
            "see https://api.example.com/v1?auth-key=abc123secret456def",
            "see https://api.example.com/v1?api-token=abc123secret456def",
            "see https://api.example.com/v1?private_key=abc123secret456def",
            "see https://api.example.com/v1?connection-string=abc123secret456def",
        ] {
            let scrubbed = scrub_upstream_error_message(input);
            assert!(scrubbed.contains("[redacted]"), "{input} -> {scrubbed}");
            assert!(
                !scrubbed.contains("abc123secret456") && !scrubbed.contains("abcdefghij0123"),
                "{input} -> {scrubbed}"
            );
        }
        // Split so the fake shape is not itself a
        // contiguous credential-shaped string in the
        // source (push protection flags it).
        let twilio = format!("key {}{}", "SK", "0123456789abcdef0123456789abcdef");
        let scrubbed = scrub_upstream_error_message(&twilio);
        assert!(scrubbed.contains("[redacted]"), "{scrubbed}");
        assert!(!scrubbed.contains("0123456789abcdef"), "{scrubbed}");
    }

    #[test]
    fn standard_typed_verdict_containers_and_waits_wave119() {
        // Wave 119 batch A: standard provider verdict
        // codes stated only as `error.code` on a generic
        // envelope read as a terminal client error or a
        // generic fault (DashScope bare `Throttling` and
        // allocation quota, Moonshot
        // `exceeded_current_quota_error`, DashScope
        // `Arrearage` billing and `DataInspectionFailed`
        // content, OpenAI `project_archived`, Google
        // API-key restriction reasons beside
        // `api_key_service_blocked` and `SERVICE_DISABLED`,
        // gated-model permission, out-of-capacity
        // overload, Bedrock model-stream and Cloudflare
        // origin transient errors, timed-out and
        // connection-reset/refused transport verdicts),
        // the capitalised Tencent/Alibaba
        // `Response.Error.Code`/`Message` envelope stated
        // the verdict where no reader judged it, Gemini
        // SPII/image-recitation block reasons read as no
        // content verdict, hour-unit stated-wait fields
        // paced nothing beside their minute twins, and
        // ElevenLabs/Linear/Notion/Figma/Docker/Grafana/
        // Sentry/Postman/Tavily/Atlassian key shapes
        // leaked through the scrubber.
        for detail in [
            "request failed (code: throttling)",
            "request failed (code: Throttling.RateQuota)",
            "request failed (code: Throttling.BurstRate)",
        ] {
            assert!(super::is_rate_limit_wording(detail), "{detail}");
            assert!(super::is_quota_account_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                429,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: exceeded_current_quota_error)",
            "request failed (code: exceeded_current_quota)",
            "request failed (code: allocation_quota)",
            "request failed (code: Throttling.AllocationQuota)",
        ] {
            assert!(super::is_quota_wording(detail), "{detail}");
        }
        assert!(super::is_clear_account_wording(
            "request failed (code: exceeded_current_quota_error)"
        ));
        for detail in ["request failed (code: Arrearage)", "account in arrears"] {
            assert!(super::is_account_billing_wording(detail), "{detail}");
            assert!(super::is_clear_account_wording(detail), "{detail}");
            assert!(super::is_quota_account_wording(detail), "{detail}");
        }
        assert!(super::is_account_billing_wording(
            "request failed (code: project_archived)"
        ));
        assert!(super::is_quota_account_wording(
            "request failed (code: project_archived)"
        ));
        for detail in [
            "request failed (code: api_key_http_referrer_blocked)",
            "request failed (code: ApiKeyHttpReferrerBlocked)",
            "request failed (code: api_key_android_app_blocked)",
            "request failed (code: api_key_ios_app_blocked)",
            "request failed (code: service_disabled)",
            "request failed (code: api_not_enabled)",
            "request failed (code: gated_repo)",
            "request failed (code: gated_model)",
            "request failed (code: user_location_not_supported)",
        ] {
            assert!(super::is_permission_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                403,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: out_of_capacity)",
            "out of capacity, try again later",
        ] {
            assert!(super::is_overloaded_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                529,
                "{detail}"
            );
        }
        for (detail, want) in [
            ("request failed (code: model_stream_error)", 502),
            ("ModelStreamErrorException", 502),
            ("request failed (code: unknown_error)", 502),
            ("request failed (code: web_server_is_down)", 502),
            ("request failed (code: origin_is_unreachable)", 502),
            ("request failed (code: ssl_handshake_failed)", 502),
            ("request failed (code: origin_dns_error)", 502),
            ("request failed (code: connection_reset)", 502),
            ("connection reset by peer", 502),
            ("connection refused", 502),
            ("request failed (code: econnreset)", 502),
            ("server disconnected without sending a response", 502),
            ("request failed (code: connect_error)", 502),
            ("request failed (code: connection_timed_out)", 504),
            ("request timed out", 504),
            ("request failed (code: timed_out)", 504),
            ("request failed (code: pool_timeout)", 504),
            ("request failed (code: write_timeout)", 504),
            ("request failed (code: etimedout)", 504),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                want,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: data_inspection_failed)",
            "request failed (code: DataInspectionFailed)",
        ] {
            assert!(super::is_content_filter_wording(detail), "{detail}");
            assert!(super::is_content_filter_only_wording(detail), "{detail}");
        }
        assert!(super::is_content_filter_error(&json!({
            "promptFeedback": {"blockReason": "SPII"}
        })));
        assert!(super::is_content_filter_error(&json!({
            "promptFeedback": {"blockReason": "IMAGE_RECITATION"}
        })));
        for (error, want) in [
            (json!({"type": "throttling"}), 429),
            (json!({"type": "exceeded_current_quota_error"}), 429),
            (json!({"type": "Arrearage"}), 402),
            (json!({"type": "project_archived"}), 402),
            (json!({"type": "api_key_http_referrer_blocked"}), 403),
            (json!({"type": "service_disabled"}), 403),
            (json!({"type": "gated_repo"}), 403),
            (json!({"type": "out_of_capacity"}), 529),
            (json!({"code": 400, "type": "model_stream_error"}), 502),
            (json!({"code": 400, "type": "connection_timed_out"}), 504),
            (json!({"type": "data_inspection_failed"}), 403),
            // Capitalised Tencent/Alibaba envelope.
            (
                json!({"Response": {"Error": {"Code": "insufficient_quota", "Message": "quota exceeded"}}}),
                429,
            ),
            (
                json!({"Response": {"Error": {"Code": "invalid_api_key", "Message": "bad key"}}}),
                401,
            ),
            (
                json!({"Code": "rate_limit_exceeded", "Message": "slow"}),
                429,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        // The detail, typed-numeric, content, and
        // stated-wait readers judge the capitalised
        // envelope the same way.
        let body = json!({"Response": {"Error": {"Code": "insufficient_quota", "Message": "quota exceeded, retry in 60 seconds"}}});
        assert!(
            super::error_detail(&body, 400).contains("insufficient_quota"),
            "{}",
            super::error_detail(&body, 400)
        );
        assert_eq!(
            super::body_stated_wait(&body),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            super::typed_numeric_status(&json!({"Response": {"Error": {"Code": 429}}})),
            Some(429)
        );
        assert!(super::is_content_filter_error(&json!({
            "Response": {"Error": {"Code": "content_filter", "Message": "blocked"}}
        })));
        // Hour-unit stated-wait fields beside the
        // minute twins.
        for (body, want) in [
            (json!({"error": {"retry_after_hours": 2}}), 7200),
            (json!({"error": {"retryAfterHours": 1}}), 3600),
            (json!({"error": {"wait_hours": 1}}), 3600),
            (json!({"error": {"cooldown_hours": 1}}), 3600),
            (json!({"error": {"reset_in_hours": 1}}), 3600),
            (json!({"error": {"try_again_in_hours": 1}}), 3600),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(want)),
                "{body}"
            );
        }
        for (text, want) in [
            ("check again in 60 seconds", 60),
            ("try back in 60 seconds", 60),
            ("hold on for 60 seconds", 60),
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(want)),
                "{text}"
            );
        }
        // Split so the fake shapes are not themselves
        // contiguous credential-shaped strings in the
        // source (push protection flags them).
        for prefix in [
            "sk_",
            "lin_api_",
            "ntn_",
            "figd_",
            "dckr_pat_",
            "glsa_",
            "sntrys_",
            "PMAK-",
            "tvly-",
            "ATATT3xFfGF0",
        ] {
            let input = format!("key {prefix}{}", "abcdefghij0123456789klmnop");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(scrubbed.contains("[redacted]"), "{input} -> {scrubbed}");
            assert!(
                !scrubbed.contains("abcdefghij0123"),
                "{input} -> {scrubbed}"
            );
        }
    }
    #[test]
    fn deferred_verdicts_and_quota_parity_wave120() {
        // Wave 120 batch A: the clearly-correct slice
        // of the wave-119 deferred forms (typed
        // `capacity_exceeded` overload beside
        // `out_of_capacity`, `bandwidth_limit_exceeded`
        // pacing, plan-required account state beside
        // `subscription_required`, and the typed
        // deprecated/sunset model codes beside
        // `model_decommissioned`) read as a terminal
        // client error or a generic fault; a quota/
        // billing verdict on a client envelope kept
        // the envelope status pre-stream where the
        // in-stream twin books 429/402 (and a transient
        // code beside an auth verdict masked it);
        // standard service-quota/free-quota, content-
        // filtered, access, connection, and model-
        // loading codes stated no verdict; HubSpot
        // `category` / Stripe `decline_code` envelopes
        // stated it where no reader judged it; day-unit
        // and estimated-time stated waits paced
        // nothing; and standard key prefixes leaked
        // through the scrubber. Bare `upgrade_required`
        // stays deferred (the 426 protocol verdict
        // states it too), as does spaced context
        // capacity prose.
        for detail in [
            "request failed (code: capacity_exceeded)",
            "request failed (code: CapacityExceeded)",
            "request failed (code: too_many_connections)",
        ] {
            assert!(super::is_overloaded_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                529,
                "{detail}"
            );
        }
        assert!(!super::is_overloaded_wording(
            "context capacity exceeded for this request"
        ));
        for detail in [
            "request failed (code: bandwidth_limit_exceeded)",
            "bandwidth limit exceeded",
            "request failed (code: connection_limit_exceeded)",
        ] {
            assert!(super::is_rate_limit_wording(detail), "{detail}");
            assert!(super::is_quota_account_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                429,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: plan_required)",
            "request failed (code: paid_plan_required)",
            "request failed (code: plan_upgrade_required)",
            "upgrade your plan to use this model",
        ] {
            assert!(super::is_account_billing_wording(detail), "{detail}");
            assert!(super::is_clear_account_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                402,
                "{detail}"
            );
        }
        assert!(!super::is_account_billing_wording(
            "request failed (code: upgrade_required)"
        ));
        for detail in [
            "request failed (code: model_deprecated)",
            "request failed (code: ModelDeprecated)",
            "request failed (code: model_sunset)",
            "request failed (code: model_end_of_life)",
            "request failed (code: repository_not_found)",
        ] {
            assert!(super::is_invalid_model_wording(detail), "{detail}");
            assert!(super::is_dead_model_only_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(503, detail),
                400,
                "{detail}"
            );
        }
        for detail in [
            "request failed (code: service_quota_exceeded)",
            "request failed (code: ServiceQuotaExceededException)",
            "request failed (code: free_quota_exhausted)",
            "free quota exhausted",
        ] {
            assert!(super::is_quota_wording(detail), "{detail}");
            assert!(super::is_clear_account_wording(detail), "{detail}");
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                429,
                "{detail}"
            );
        }
        // Quota/billing effective-status parity with
        // the in-stream twin, and the transient code
        // no longer masks the auth/permission/billing
        // verdict beside it.
        for (status, detail, want) in [
            (400u16, "quota exceeded", 429u16),
            (404, "daily limit reached", 429),
            (400, "billing_error: payment required", 402),
            (409, "insufficient_quota; billing_error", 429),
            (400, "server_error; invalid api key", 401),
            (400, "server_error; permission denied", 403),
            (400, "server_error; billing_error", 402),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(status, detail),
                want,
                "{status} {detail}"
            );
        }
        for detail in [
            "request failed (code: content_filtered)",
            "content was filtered",
        ] {
            assert!(super::is_content_filter_wording(detail), "{detail}");
            assert!(super::is_content_filter_only_wording(detail), "{detail}");
        }
        assert!(super::is_content_filter_error(&json!({
            "candidates": [{"finishReason": "SAFETY"}]
        })));
        assert!(super::is_content_filter_error(&json!({
            "candidates": [{"finishReason": "RECITATION"}]
        })));
        assert!(super::is_content_filter_error(&json!({
            "choices": [{"finish_reason": "content_filter"}]
        })));
        for (detail, want) in [
            ("request failed (code: insufficient_access)", 403u16),
            ("request failed (code: insufficient_privilege)", 403),
            ("request failed (code: not_authed)", 401),
            ("request failed (code: OAuthException)", 401),
            ("request failed (code: model_loading)", 502),
            ("model is currently loading", 502),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                want,
                "{detail}"
            );
        }
        for (error, want) in [
            (json!({"type": "capacity_exceeded"}), 529u16),
            (json!({"type": "bandwidth_limit_exceeded"}), 429),
            (json!({"type": "plan_required"}), 402),
            (json!({"type": "model_deprecated"}), 400),
            (json!({"type": "service_quota_exceeded"}), 429),
            (json!({"type": "content_filtered"}), 403),
            (json!({"category": "RATE_LIMITS", "message": "slow"}), 429),
            (
                json!({"error": {"decline_code": "insufficient_funds", "message": "declined"}}),
                402,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
        }
        assert!(
            super::error_detail(&json!({"category": "RATE_LIMITS", "message": "slow"}), 400)
                .contains("RATE_LIMITS")
        );
        assert!(super::is_content_filter_error(&json!({
            "category": "content_filter", "message": "blocked"
        })));
        for (body, want) in [
            (json!({"estimated_time": 20}), 20u64),
            (json!({"error": {"estimatedTime": 30}}), 30),
            (json!({"error": {"retry_after_days": 1}}), 86_400),
            (json!({"error": {"available_in_seconds": 60}}), 60),
            (json!({"error": {"next_retry_in": 45}}), 45),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(want)),
                "{body}"
            );
        }
        for (text, want) in [
            ("back in 60 seconds", 60u64),
            ("return after 60 seconds", 60),
            ("try once more in 60 seconds", 60),
            ("retry in twenty-five minutes", 1500),
            ("retry in between 15 and 30 seconds", 30),
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(want)),
                "{text}"
            );
        }
        // Split so the fake shapes are not themselves
        // contiguous credential-shaped strings in the
        // source (push protection flags them).
        for prefix in [
            "rk_test_",
            "cfat_",
            "cfut_",
            "nfp_",
            "pscale_tkn_",
            "glcbt-",
            "glptt-",
            "ops_",
            "sntryu_",
            "figu_",
            "KGAT_",
            "rpa_",
            "ak-",
            "as-",
        ] {
            let input = format!("key {prefix}{}", "abcdefghij0123456789klmnop");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(scrubbed.contains("[redacted]"), "{input} -> {scrubbed}");
            assert!(
                !scrubbed.contains("abcdefghij0123"),
                "{input} -> {scrubbed}"
            );
        }
        // AWS access-key id prefixes beside AKIA/ASIA.
        for prefix in ["ABIA", "ACCA", "AGPA", "AIDA", "AROA"] {
            let input = format!("key {prefix}{} end", "0123456789ABCDEF");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(scrubbed.contains("[redacted]"), "{input} -> {scrubbed}");
            assert!(
                !scrubbed.contains("0123456789ABCDEF"),
                "{input} -> {scrubbed}"
            );
        }
    }

    #[test]
    fn typed_candidate_numeric_and_standard_codes_wave121() {
        // Wave 121 batch A: a typed candidate numeric
        // code (404/410/…) beside a quota/auth verdict
        // governed pre-stream and in transport key
        // accounting, where the in-stream twin books
        // the wording verdict (429/401) — the driver
        // and count twins now judge the wording over
        // the typed candidate code exactly as
        // `pre_stream_effective_status` states it, and
        // the transport rotates/marks for it. Standard
        // missing-scope / operation-not-allowed /
        // consumer-suspended / gateway-error /
        // queue-and-concurrency-limit / token-balance /
        // expired-card / authorization-required /
        // login-expired / geo-restricted /
        // model-forbidden / provider-timeout /
        // capacity-limit / connection-failed codes
        // stated no verdict; suffixed dead-model /
        // overflow / content codes (`model_deprecated_
        // error`, `prompt_too_long_error`,
        // `content_filtered_error`) fell off the
        // bounded phrase check; the Responses-API
        // `response.error` and gateway `upstream_error`
        // containers, string container forms, and
        // exception-type/error-class typed fields
        // stated the verdict where no reader judged
        // it; cooldown-until / window-reset stated
        // waits paced nothing; and Square/Brevo/Fly/
        // Heroku/Facebook key prefixes leaked through
        // the scrubber. Bare `upgrade_required` and
        // spaced deprecation prose stay deferred.
        for (error, want) in [
            (
                json!({"error": {"code": 404, "type": "insufficient_quota", "message": "quota exceeded"}}),
                429u16,
            ),
            (
                json!({"error": {"code": 410, "type": "invalid_api_key", "message": "bad key"}}),
                401,
            ),
            (
                json!({"error": {"code": 503, "type": "insufficient_quota", "message": "quota exceeded"}}),
                503,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "{error}");
            let detail = super::error_detail(&error, 503);
            let typed = super::typed_numeric_status(&error).unwrap();
            assert_eq!(
                super::pre_stream_effective_status(typed, &detail),
                want,
                "{error} detail {detail}"
            );
        }
        for (detail, want) in [
            ("request failed (code: missing_scopes)", 403u16),
            ("request failed (code: MISSING_SCOPES)", 403),
            ("request failed (code: operation_not_allowed)", 403),
            ("request failed (code: consumer_suspended)", 402),
            ("request failed (code: consumer_blocked)", 402),
            ("request failed (code: gateway_error)", 502),
            ("request failed (code: tls_error)", 502),
            ("request failed (code: queue_limit_exceeded)", 429),
            ("request failed (code: concurrent_limit_exceeded)", 429),
            ("request failed (code: max_concurrency_exceeded)", 429),
            ("request failed (code: insufficient_token_balance)", 402),
            ("request failed (code: out_of_balance)", 402),
            ("request failed (code: expired_card)", 402),
            ("request failed (code: authorization_required)", 401),
            ("request failed (code: login_expired)", 401),
            ("request failed (code: key_revoked)", 401),
            ("request failed (code: access_revoked)", 403),
            ("request failed (code: geo_restricted)", 403),
            ("request failed (code: model_forbidden)", 403),
            ("request failed (code: provider_timeout)", 504),
            ("request failed (code: inference_timeout)", 504),
            ("request failed (code: capacity_limit_exceeded)", 529),
            ("request failed (code: no_server_capacity)", 529),
            ("request failed (code: all_servers_busy)", 529),
            ("request failed (code: model_warming_up)", 529),
            ("request failed (code: connection_failed)", 502),
            ("request failed (code: dns_resolution_failed)", 502),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                want,
                "{detail}"
            );
            assert_eq!(
                super::pre_stream_effective_status(404, detail),
                want,
                "{detail}"
            );
        }
        assert!(super::is_clear_account_wording(
            "request failed (code: consumer_suspended)"
        ));
        assert!(super::is_clear_account_wording(
            "request failed (code: out_of_balance)"
        ));
        for detail in [
            "request failed (code: model_deprecated_error)",
            "request failed (code: model_sunset_exception)",
            "request failed (code: model_retired_error)",
            "request failed (code: repository_not_found_error)",
        ] {
            assert!(super::is_dead_model_only_wording(detail), "{detail}");
        }
        assert!(super::is_context_overflow_only_wording(
            "request failed (code: prompt_too_long_error)"
        ));
        assert!(super::is_context_overflow_only_wording(
            "request failed (code: context_length_exceeded_error)"
        ));
        assert!(super::is_content_filter_only_wording(
            "request failed (code: content_filtered_error)"
        ));
        assert!(!super::is_dead_model_only_wording(
            "request failed (code: model_deprecated_parameter)"
        ));
        // Envelope containers and typed fields every
        // reader judges alike.
        for (body, want) in [
            (
                json!({"response": {"error": {"code": "rate_limit_exceeded", "message": "slow"}}}),
                429u16,
            ),
            (
                json!({"upstream_error": {"type": "insufficient_quota", "message": "quota exceeded"}}),
                429,
            ),
            (
                json!({"provider_error": {"type": "invalid_api_key", "message": "bad key"}}),
                401,
            ),
            (json!({"details": "insufficient_quota"}), 429),
            (json!({"errors": "rate limit exceeded"}), 429),
            (json!({"exception": "invalid_api_key"}), 401),
            (
                json!({"exception_type": "insufficient_quota", "message": "quota exceeded"}),
                429,
            ),
            (
                json!({"error_class": "invalid_api_key", "message": "bad key"}),
                401,
            ),
            (
                json!({"error": {"code": "insufficient_quota", "message": {"lang": "en", "value": "quota exceeded"}}}),
                429,
            ),
        ] {
            assert_eq!(in_stream_error_status(&body).0, want, "{body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "{body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        assert_eq!(
            super::typed_numeric_status(&json!({
                "response": {"error": {"code": 429, "message": "slow"}}
            })),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({
                "http_response_code": 429, "message": "slow"
            })),
            Some(429)
        );
        assert!(super::is_content_filter_error(&json!({
            "response": {"error": {"code": "content_filtered", "message": "blocked"}}
        })));
        assert!(super::is_content_filter_error(&json!({
            "details": "content_filtered"
        })));
        // Stated waits: instant and remaining fields,
        // and the retry-once-more verb.
        let now = 1_800_000_000u64;
        for body in [
            json!({"error": {"message": "slow", "cooldown_until": now + 60}}),
            json!({"error": {"message": "slow", "retry_after_at": now + 60}}),
            json!({"error": {"message": "slow", "next_available_at": now + 60}}),
            json!({"error": {"message": "slow", "blocked_until": now + 60}}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, now),
                Some(Duration::from_secs(60)),
                "{body}"
            );
        }
        for body in [
            json!({"error": {"message": "slow", "window_reset_in": 60}}),
            json!({"error": {"message": "slow", "cooldown_remaining_seconds": 60}}),
            json!({"error": {"message": "slow", "remaining_cooldown_seconds": 60}}),
            json!({"response": {"error": {"message": "slow", "retry_after": 60}}}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, now),
                Some(Duration::from_secs(60)),
                "{body}"
            );
        }
        assert_eq!(
            parse_stated_wait("retry once more in 60 seconds"),
            Some(Duration::from_secs(60))
        );
        // Split so the fake shapes are not themselves
        // contiguous credential-shaped strings in the
        // source (push protection flags them).
        for prefix in ["sq0atp-", "sq0csp-", "xkeysib-", "fo1_", "fm1_", "HRKU-"] {
            let input = format!("key {prefix}{}", "abcdefghij0123456789klmnop");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(scrubbed.contains("[redacted]"), "{input} -> {scrubbed}");
            assert!(
                !scrubbed.contains("abcdefghij0123"),
                "{input} -> {scrubbed}"
            );
        }
        let input = format!("key {}{}", "EAACEdEose0cBA", "abcdefghij0123456789klmnop");
        let scrubbed = scrub_upstream_error_message(&input);
        assert!(scrubbed.contains("[redacted]"), "{input} -> {scrubbed}");
        assert!(
            !scrubbed.contains("abcdefghij0123"),
            "{input} -> {scrubbed}"
        );
        let scrubbed = scrub_upstream_error_message("pwd=hunter2hunter2 end");
        assert!(!scrubbed.contains("hunter2"), "{scrubbed}");
    }

    #[test]
    fn standard_codes_containers_and_waits_wave122() {
        // Wave 122 batch A: standard typed codes the
        // in-stream vocabulary already booked (bare
        // `throttle`, `system_overloaded`,
        // `capacity_unavailable`, the `*_timeout`
        // family, `out_of_quota`) stated no verdict
        // pre-stream, so the walk stopped terminal
        // and no key rotated or cooled; the reverse
        // `timed_out` booked 504 pre-stream and a
        // generic 502 in-stream. The remaining
        // standard auth / permission / billing /
        // connection codes stated no verdict in any
        // layer. The `error_response` /
        // `inner_exception` / `gateway_error`
        // containers, err-type / upstream-status
        // typed fields, and detail/display message
        // fields stated the verdict where no reader
        // judged it; try-again / limit-reset stated
        // waits paced nothing; and Stripe publishable
        // prefixes and pass-phrase / consumer-key /
        // auth-code labels leaked through the
        // scrubber. Bare `upgrade_required`,
        // `limit_exceeded`, and HTTP-name candidate
        // codes stay deferred.
        for (detail, want) in [
            ("request failed (code: throttle)", 429u16),
            ("request failed (code: concurrency_exceeded)", 429),
            ("request failed (code: minute_limit_exceeded)", 429),
            ("request failed (code: out_of_quota)", 429),
            ("request failed (code: free_limit_reached)", 429),
            ("request failed (code: trial_limit_reached)", 429),
            ("request failed (code: spend_limit_exceeded)", 402),
            ("request failed (code: budget_exhausted)", 402),
            ("request failed (code: funds_exhausted)", 402),
            ("request failed (code: no_credits)", 402),
            ("request failed (code: no_balance)", 402),
            ("request failed (code: zero_balance)", 402),
            ("request failed (code: out_of_funds)", 402),
            ("request failed (code: system_overloaded)", 529),
            ("request failed (code: deployment_overloaded)", 529),
            ("request failed (code: queue_overflow)", 529),
            ("request failed (code: capacity_unavailable)", 529),
            ("request failed (code: cold_start)", 529),
            ("request failed (code: model_warming)", 529),
            ("request failed (code: invalid_key)", 401),
            ("request failed (code: key_invalid)", 401),
            ("request failed (code: credentials_invalid)", 401),
            ("request failed (code: not_authenticated)", 401),
            ("request failed (code: sign_in_required)", 401),
            ("request failed (code: session_revoked)", 401),
            ("request failed (code: password_expired)", 401),
            ("request failed (code: location_restricted)", 403),
            ("request failed (code: ip_restricted)", 403),
            ("request failed (code: ip_denied)", 403),
            ("request failed (code: allowlist_denied)", 403),
            ("request failed (code: access_blocked)", 403),
            ("request failed (code: operation_denied)", 403),
            ("request failed (code: action_not_allowed)", 403),
            ("request failed (code: email_not_verified)", 403),
            ("request failed (code: verification_required)", 403),
            ("request failed (code: processing_timeout)", 504),
            ("request failed (code: response_timeout)", 504),
            ("request failed (code: server_timeout)", 504),
            ("request failed (code: idle_timeout)", 504),
            ("request failed (code: stream_timeout)", 504),
            ("request failed (code: queue_wait_timeout)", 504),
            ("request failed (code: proxy_timeout)", 504),
            ("request failed (code: connection_lost)", 502),
            ("request failed (code: connection_interrupted)", 502),
            ("request failed (code: reset_by_peer)", 502),
            ("request failed (code: host_unreachable)", 502),
            ("request failed (code: certificate_expired)", 502),
            ("request failed (code: tls_handshake_failed)", 502),
            ("request failed (code: dns_error)", 502),
            ("request failed (code: dns_lookup_failed)", 502),
            ("request failed (code: unknown_host)", 502),
            ("request failed (code: network_unreachable)", 502),
            ("request failed (code: proxy_error)", 502),
            ("request failed (code: gateway_failure)", 502),
            ("request failed (code: upstream_disconnected)", 502),
            ("request failed (code: backend_error)", 502),
            ("request failed (code: unexpected_eof)", 502),
            ("request failed (code: service_outage)", 502),
            ("request failed (code: resource_unavailable)", 502),
            ("request failed (code: backend_unavailable)", 502),
            ("request failed (code: service_not_ready)", 502),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                want,
                "{detail}"
            );
            assert_eq!(
                super::pre_stream_effective_status(404, detail),
                want,
                "{detail}"
            );
        }
        assert!(super::is_clear_account_wording(
            "request failed (code: no_credits)"
        ));
        assert!(super::is_clear_account_wording(
            "request failed (code: out_of_funds)"
        ));
        assert!(super::is_content_filter_only_wording(
            "request failed (code: harmful_content)"
        ));
        assert!(super::is_content_filter_only_wording(
            "request failed (code: safety_blocked)"
        ));
        // The in-stream twin books the same verdicts,
        // including the reverse `timed_out` spelling.
        for (body, want) in [
            (
                json!({"error": {"code": "timed_out", "message": "x"}}),
                504u16,
            ),
            (json!({"error": {"code": "throttle", "message": "x"}}), 429),
            (
                json!({"error": {"code": "invalid_key", "message": "x"}}),
                401,
            ),
            (
                json!({"error": {"code": "no_credits", "message": "x"}}),
                402,
            ),
            (
                json!({"error": {"code": "connection_lost", "message": "x"}}),
                502,
            ),
        ] {
            assert_eq!(in_stream_error_status(&body).0, want, "{body}");
        }
        // Envelope containers and typed/message fields
        // every reader judges alike.
        for (body, want) in [
            (
                json!({"error_response": {"code": "insufficient_quota", "message": "quota exceeded"}}),
                429u16,
            ),
            (
                json!({"inner_exception": {"code": "invalid_api_key", "message": "bad key"}}),
                401,
            ),
            (
                json!({"gateway_error": {"type": "insufficient_quota", "message": "quota exceeded"}}),
                429,
            ),
            (
                json!({"downstream_error": {"type": "invalid_api_key", "message": "bad key"}}),
                401,
            ),
            (json!({"error_response": "insufficient_quota"}), 429),
            (
                json!({"err_type": "insufficient_quota", "message": "quota exceeded"}),
                429,
            ),
            (
                json!({"upstream_status": "invalid_api_key", "message": "bad key"}),
                401,
            ),
            (
                json!({"provider_code": "insufficient_quota", "message": "quota exceeded"}),
                429,
            ),
            (
                json!({"error": {"detail_message": "insufficient quota for this account"}}),
                429,
            ),
            (
                json!({"error": {"display_message": "insufficient quota for this account"}}),
                429,
            ),
            (
                json!({"error": {"upstream_message": "insufficient quota for this account"}}),
                429,
            ),
        ] {
            assert_eq!(in_stream_error_status(&body).0, want, "{body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "{body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        assert_eq!(
            super::typed_numeric_status(&json!({
                "error_response": {"code": 429, "message": "slow"}
            })),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({
                "http_error_code": 429, "message": "slow"
            })),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({
                "upstream_status_code": 401, "message": "bad key"
            })),
            Some(401)
        );
        assert!(super::is_content_filter_error(&json!({
            "gateway_error": {"code": "content_filtered", "message": "blocked"}
        })));
        // Stated waits: remaining and instant fields,
        // and the next-window / unblocked verbs.
        let now = 1_800_000_000u64;
        for body in [
            json!({"error": {"message": "slow", "try_again_in_seconds": 60}}),
            json!({"error": {"message": "slow", "wait_time_seconds": 60}}),
            json!({"error": {"message": "slow", "seconds_until_retry": 60}}),
            json!({"error": {"message": "slow", "limit_reset_in_seconds": 60}}),
            json!({"error": {"message": "slow", "quota_reset_in_seconds": 60}}),
            json!({"error": {"message": "slow", "retry_in_millis": 60_000}}),
            json!({"error": {"message": "slow", "limit_reset_at": now + 60}}),
            json!({"error": {"message": "slow", "window_reset_at": now + 60}}),
            json!({"error": {"message": "slow", "unblocked_at": now + 60}}),
            json!({"error": {"message": "slow", "cooldown_ends_at": now + 60}}),
            json!({"error_response": {"message": "slow", "retry_after": 60}}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, now),
                Some(Duration::from_secs(60)),
                "{body}"
            );
        }
        for text in [
            "next window in 60 seconds",
            "unblocked in 60 seconds",
            "cooldown of 60 seconds",
            "please retry once in 60 seconds",
            "backoff 60 seconds",
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(60)),
                "{text}"
            );
        }
        // Split so the fake shapes are not themselves
        // contiguous credential-shaped strings in the
        // source (push protection flags them).
        for prefix in ["pk_live_", "pk_test_"] {
            let input = format!("key {prefix}{}", "abcdefghij0123456789klmnop");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(scrubbed.contains("[redacted]"), "{input} -> {scrubbed}");
            assert!(
                !scrubbed.contains("abcdefghij0123"),
                "{input} -> {scrubbed}"
            );
        }
        for label in [
            "pass_phrase",
            "consumer_key",
            "auth_code",
            "authorization_code",
            "license_key",
            "seed_phrase",
            "password_hash",
            "verification_code",
        ] {
            let input = format!("error {label}={} end", "abcdefghij0123456789klmnop");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(
                !scrubbed.contains("abcdefghij0123"),
                "{input} -> {scrubbed}"
            );
        }
    }

    #[test]
    fn standard_codes_containers_and_waits_wave123() {
        // Wave 123 batch A: parity breaks and standard
        // codes stating no verdict in any layer. The
        // in-stream vocabulary booked `quota_reached`
        // (quota substring), the `*_unavailable` family
        // (unavailable substring), the `*_timeout`
        // family (timeout substring), and
        // `billing/payment_limit_*` (billing/payment
        // substring) while pre-stream stopped terminal
        // on a 400/404 envelope and no key rotated,
        // cooled, or skipped siblings; the reverse
        // `upstream_timed_out` and every transient code
        // stated only in an in-stream message booked a
        // generic 502 where pre-stream books 504/502.
        // The remaining pacing/quota/account/auth/
        // permission/overload/transient/content codes
        // stated no verdict anywhere. The problem/
        // failure/child-error containers, kind/
        // result-code/downstream typed fields, and
        // reason/failure/summary message fields stated
        // the verdict where no reader judged it;
        // next-attempt / reset-seconds / banned-until
        // stated waits paced nothing; and session/
        // master/service-key, session-cookie, and
        // otp/recovery/backup-code labels leaked
        // through the scrubber (a 6-digit code stated
        // with a colon leaked even under the known
        // mfa/verification-code labels). Bare
        // `upgrade_required`, `limit_exceeded`, gRPC
        // FAILED_PRECONDITION, and `stream_error`
        // stay deferred.
        for (code, want) in [
            ("requests_exceeded", 429u16),
            ("tokens_exceeded", 429),
            ("concurrent_requests_exceeded", 429),
            ("tpm_exceeded", 429),
            ("rpm_exceeded", 429),
            ("rps_exceeded", 429),
            ("requests_per_second_exceeded", 429),
            ("too_many_pending_requests", 429),
            ("parallel_requests_exceeded", 429),
            ("max_requests_exceeded", 429),
            ("api_calls_exceeded", 429),
            ("burst_limit_exceeded", 429),
            ("throughput_limit_exceeded", 429),
            ("api_limit_exceeded", 429),
            ("call_limit_exceeded", 429),
            ("session_limit_exceeded", 429),
            ("stream_limit_exceeded", 429),
            ("quota_reached", 429),
            ("free_limit_exceeded", 429),
            ("plan_limit_exceeded", 429),
            ("annual_limit_exceeded", 429),
            ("daily_calls_exceeded", 429),
            ("monthly_tokens_exceeded", 429),
            ("seat_limit_exceeded", 429),
            ("organization_limit_exceeded", 429),
            ("spend_limit_reached", 402),
            ("funds_depleted", 402),
            ("wallet_empty", 402),
            ("balance_empty", 402),
            ("credits_empty", 402),
            ("top_up_required", 402),
            ("recharge_required", 402),
            ("subscription_suspended", 402),
            ("plan_suspended", 402),
            ("account_frozen", 402),
            ("account_on_hold", 402),
            ("tenant_suspended", 402),
            ("customer_suspended", 402),
            ("user_locked", 402),
            ("billing_limit_exceeded", 402),
            ("payment_limit_exceeded", 402),
            ("spending_exceeded", 402),
            ("invalid_signature", 401),
            ("signature_invalid", 401),
            ("key_blocked", 401),
            ("key_banned", 401),
            ("credential_revoked", 401),
            ("credentials_suspended", 401),
            ("token_blocked", 401),
            ("authorization_revoked", 401),
            ("auth_expired", 401),
            ("login_failed", 401),
            ("sign_in_failed", 401),
            ("signin_required", 401),
            ("password_invalid", 401),
            ("password_change_required", 401),
            ("phone_not_verified", 403),
            ("email_unverified", 403),
            ("ip_banned", 403),
            ("ip_not_allowlisted", 403),
            ("not_whitelisted", 403),
            ("scope_required", 403),
            ("role_required", 403),
            ("mfa_required", 403),
            ("captcha_required", 403),
            ("bot_detected", 403),
            ("suspicious_activity", 403),
            ("location_blocked", 403),
            ("not_available_in_region", 403),
            ("region_unsupported", 403),
            ("endpoint_overloaded", 529),
            ("platform_overloaded", 529),
            ("capacity_full", 529),
            ("insufficient_capacity", 529),
            ("queue_saturated", 529),
            ("model_starting", 529),
            ("no_workers_available", 529),
            ("no_healthy_upstream", 529),
            ("deployment_busy", 529),
            ("upstream_busy", 529),
            ("server_down", 502),
            ("model_down", 502),
            ("instance_down", 502),
            ("node_down", 502),
            ("api_down", 529),
            ("socket_error", 502),
            ("server_failure", 502),
            ("provider_failure", 502),
            ("system_error", 502),
            ("upstream_not_available", 502),
            ("connection_aborted", 502),
            ("destination_unreachable", 502),
            ("resolver_error", 502),
            ("handshake_failure", 502),
            ("certificate_invalid", 502),
            ("temporary_unavailable", 502),
            ("instance_unavailable", 502),
            ("worker_unavailable", 502),
            ("server_unavailable", 502),
            ("gateway_unavailable", 502),
            ("operation_timeout", 504),
            ("execution_timeout", 504),
            ("completion_timeout", 504),
            ("socket_timeout", 504),
            ("dns_timeout", 504),
            ("handshake_timeout", 504),
        ] {
            let detail = format!("request failed (code: {code})");
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "{detail}"
            );
            assert_eq!(
                super::pre_stream_effective_status(404, &detail),
                want,
                "{detail}"
            );
            // The in-stream twin books the same verdict
            // (the `*_unavailable` family keeps its 503
            // in-stream spelling of the transient fault).
            let in_want = if code.ends_with("_unavailable") || code == "temporary_unavailable" {
                503
            } else {
                want
            };
            assert_eq!(
                in_stream_error_status(&json!({"error": {"code": code, "message": "x"}})).0,
                in_want,
                "{code}"
            );
            assert_eq!(
                in_stream_error_status(&json!({"error": {"message": detail}})).0,
                want,
                "{code} message"
            );
        }
        for code in [
            "plan_limit_exceeded",
            "organization_limit_exceeded",
            "spend_limit_reached",
            "wallet_empty",
            "top_up_required",
            "subscription_suspended",
            "account_frozen",
            "tenant_suspended",
            "billing_limit_exceeded",
        ] {
            assert!(
                super::is_clear_account_wording(&format!("request failed (code: {code})")),
                "{code}"
            );
        }
        for code in [
            "prompt_flagged",
            "content_policy_blocked",
            "moderation_flagged",
            "content_moderated",
            "prompt_rejected",
            "input_rejected",
            "output_flagged",
            "response_rejected",
            "generation_blocked",
            "completion_rejected",
            "request_flagged",
            "unsafe_prompt",
            "harmful_prompt",
            "blocked_by_content_filter",
        ] {
            assert!(
                super::is_content_filter_only_wording(&format!("request failed (code: {code})")),
                "{code}"
            );
        }
        // Transient verdicts stated only in an
        // in-stream message book their pre-stream twin.
        for (message, want) in [
            ("upstream_timed_out", 504u16),
            ("gateway_timeout", 504),
            ("connection_lost", 502),
            ("backend_unavailable", 502),
            ("server_error", 502),
        ] {
            assert_eq!(
                in_stream_error_status(&json!({"error": {"message": message}})).0,
                want,
                "{message}"
            );
        }
        // Envelope containers and typed/message fields
        // every reader judges alike.
        for (body, want) in [
            (
                json!({"problem": {"code": "insufficient_quota", "message": "quota exceeded"}}),
                429u16,
            ),
            (
                json!({"failure": {"code": "invalid_api_key", "message": "bad key"}}),
                401,
            ),
            (
                json!({"child_error": {"type": "insufficient_quota", "message": "quota exceeded"}}),
                429,
            ),
            (
                json!({"wrapped_error": {"type": "invalid_api_key", "message": "bad key"}}),
                401,
            ),
            (
                json!({"response_error": {"code": "insufficient_quota", "message": "quota exceeded"}}),
                429,
            ),
            (json!({"problem": "insufficient_quota"}), 429),
            (
                json!({"kind": "insufficient_quota", "message": "quota exceeded"}),
                429,
            ),
            (
                json!({"result_code": "invalid_api_key", "message": "bad key"}),
                401,
            ),
            (
                json!({"downstream_code": "insufficient_quota", "message": "quota exceeded"}),
                429,
            ),
            (
                json!({"error": {"reason_message": "insufficient quota for this account"}}),
                429,
            ),
            (
                json!({"error": {"summary": "insufficient quota for this account"}}),
                429,
            ),
            (
                json!({"error": {"failure_message": "invalid api key"}}),
                401,
            ),
        ] {
            assert_eq!(in_stream_error_status(&body).0, want, "{body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "{body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        assert_eq!(
            super::typed_numeric_status(&json!({
                "problem": {"code": 429, "message": "slow"}
            })),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({
                "result_code": 429, "message": "slow"
            })),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({
                "downstream_status": 401, "message": "bad key"
            })),
            Some(401)
        );
        assert!(super::is_content_filter_error(&json!({
            "problem": {"code": "content_filtered", "message": "blocked"}
        })));
        // Stated waits: remaining, millisecond, and
        // instant fields, and the suspended-for verb.
        let now = 1_800_000_000u64;
        for body in [
            json!({"error": {"message": "slow", "next_attempt_in": 60}}),
            json!({"error": {"message": "slow", "quota_reset_seconds": 60}}),
            json!({"error": {"message": "slow", "rate_limit_reset_seconds": 60}}),
            json!({"error": {"message": "slow", "pause_seconds": 60}}),
            json!({"error": {"message": "slow", "blocked_for_seconds": 60}}),
            json!({"error": {"message": "slow", "seconds_to_retry": 60}}),
            json!({"error": {"message": "slow", "quota_reset_in": 60}}),
            json!({"error": {"message": "slow", "cooldown_remaining_ms": 60_000}}),
            json!({"error": {"message": "slow", "banned_until": now + 60}}),
            json!({"error": {"message": "slow", "rate_limit_reset_at": now + 60}}),
            json!({"error": {"message": "slow", "retry_not_before": now + 60}}),
            json!({"error": {"message": "slow", "allowance_reset_at": now + 60}}),
            json!({"problem": {"message": "slow", "retry_after": 60}}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, now),
                Some(Duration::from_secs(60)),
                "{body}"
            );
        }
        for text in [
            "suspended for 60 seconds",
            "locked for 60 seconds",
            "banned for 60 seconds",
            "hold for 60 seconds",
            "cool down for 60 seconds",
            "try once in 60 seconds",
            "resumes in 60 seconds",
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(60)),
                "{text}"
            );
        }
        for label in [
            "session_key",
            "master_key",
            "service_key",
            "account_key",
            "decryption_key",
            "admin_key",
            "webhook_key",
            "ssh_key",
            "session_cookie",
            "recovery_code",
            "backup_code",
            "activation_code",
            "pairing_code",
            "device_code",
        ] {
            let input = format!("error {label}={} end", "abcdefghij0123456789klmnop");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(
                !scrubbed.contains("abcdefghij0123"),
                "{input} -> {scrubbed}"
            );
        }
        // A short one-time code stated with a colon is
        // the credential, under known and new labels.
        for label in ["otp", "totp", "pin_code", "mfa_code", "verification_code"] {
            let input = format!("error {label}: 482916 end");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(!scrubbed.contains("482916"), "{input} -> {scrubbed}");
        }
    }
    #[test]
    fn message_twins_error_msg_and_scrub_wave124() {
        // Wave 124 batch A: message spellings of verdicts
        // whose typed codes already booked them stopped
        // terminal on a 400 envelope (no key rotated,
        // cooled, or skipped siblings) while the
        // in-stream twin booked the verdict: the
        // exceed-your-rate-limit sentences (in-stream's
        // bare `rate limit` message arm), quota
        // is-exhausted / resets, billing-is-not-active,
        // organization-has-been-restricted (also missing
        // from the clear-account sibling-skip list),
        // card-was-declined, trial-period-has-ended, api
        // key has expired, use-a-valid-api-key, model is
        // warming up, no providers available,
        // capacity_limit, upstream connection error,
        // engine dead, service degraded, try-again-later,
        // Bedrock ProvisionedThroughputExceededException,
        // LiteLLM ContentPolicyViolationError, and the
        // gRPC UNAVAILABLE / ABORTED typed names. The
        // Baidu `error_msg` message field stated the
        // verdict where no reader judged it (detail
        // dumped the raw JSON body, in-stream booked a
        // generic 502, a stated wait in it paced
        // nothing) beside its covered `err_msg` /
        // `errorMsg` twins. Wait-time / retry-wait /
        // wait-for / block / reset seconds, retry-ms, and
        // not-before stated waits paced nothing. The
        // `secret_access` label and the Tencent AKID /
        // Volcengine AKLT / Baidu ALTAK key prefixes
        // leaked through the scrubber.
        for (detail, want) in [
            (
                "This request would exceed your organization's rate limit",
                429u16,
            ),
            (
                "Number of request tokens has exceeded your per-minute rate limit",
                429,
            ),
            (
                "request failed (code: ProvisionedThroughputExceededException)",
                429,
            ),
            ("your quota is exhausted", 429),
            ("quota resets at midnight UTC", 429),
            ("Billing is not active for this account", 402),
            ("organization has been restricted", 402),
            ("Your card was declined", 402),
            ("trial period has ended", 402),
            ("API key has expired", 401),
            ("Please use a valid API key", 401),
            ("model is warming up", 529),
            ("request failed (code: no_providers_available)", 529),
            ("No providers available for this model", 529),
            ("request failed (code: capacity_limit)", 529),
            ("upstream connection error", 502),
            ("request failed (code: upstream_connection_error)", 502),
            ("The engine is dead", 502),
            ("request failed (code: EngineDeadError)", 502),
            ("request failed (code: engine_dead)", 502),
            ("request failed (code: service_degraded)", 502),
            ("service is degraded", 502),
            ("request failed (code: try_again_later)", 502),
            ("request failed (code: UNAVAILABLE)", 502),
            ("request failed (code: ABORTED)", 502),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                want,
                "pre-stream {detail}"
            );
        }
        for (error, want) in [
            (
                json!({"code": "ProvisionedThroughputExceededException", "message": "slow"}),
                429u16,
            ),
            (
                json!({"code": "no_providers_available", "message": "none"}),
                529,
            ),
            (
                json!({"message": "No providers available for this model"}),
                529,
            ),
            (json!({"code": "capacity_limit", "message": "full"}), 529),
            (json!({"message": "model is warming up"}), 529),
            (json!({"code": "EngineDeadError", "message": "dead"}), 502),
            (json!({"message": "upstream connection error"}), 502),
            (
                json!({"code": "ContentPolicyViolationError", "message": "blocked"}),
                403,
            ),
            (json!({"error_msg": "quota exceeded"}), 429),
            (
                json!({"error_msg": "Open api qps request limit reached"}),
                429,
            ),
        ] {
            assert_eq!(in_stream_error_status(&error).0, want, "in-stream {error}");
        }
        // Content-policy-violation is the content verdict
        // on a pacing envelope too, not a pacing fault.
        assert_eq!(
            super::pre_stream_effective_status(
                429,
                "request failed (code: ContentPolicyViolationError)"
            ),
            403
        );
        // Account states every sibling shares skip
        // siblings, message and typed spellings alike.
        for detail in [
            "Billing is not active for this account",
            "organization has been restricted",
            "request failed (code: organization_restricted)",
            "request failed (code: account_restricted)",
            "Your card was declined",
            "trial period has ended",
        ] {
            assert!(
                super::is_clear_account_wording(detail),
                "clear-account {detail}"
            );
        }
        // `error_msg` states the detail and the wait its
        // `err_msg` twin states, never a raw JSON dump.
        let body = json!({"error_code": 18, "error_msg": "rate limited, retry in 30 seconds"});
        let detail = super::error_detail(&body, 400);
        assert_eq!(detail, "rate limited, retry in 30 seconds");
        assert_eq!(
            super::body_stated_wait_at(&body, 1_767_225_600),
            Some(Duration::from_secs(30))
        );
        let now = 1_767_225_600u64;
        for (body, want) in [
            (json!({"error": {"message": "x", "wait_time": 5}}), 5u64),
            (json!({"error": {"message": "x", "waitTime": 5}}), 5),
            (json!({"error": {"message": "x", "retry_wait": 5}}), 5),
            (json!({"error": {"message": "x", "wait_for_seconds": 5}}), 5),
            (json!({"error": {"message": "x", "block_seconds": 5}}), 5),
            (json!({"error": {"message": "x", "reset_seconds": 5}}), 5),
            (
                json!({"error": {"message": "x", "not_before": now + 60}}),
                60,
            ),
            (
                json!({"error": {"message": "x", "notBefore": now + 60}}),
                60,
            ),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, now),
                Some(Duration::from_secs(want)),
                "{body}"
            );
        }
        assert_eq!(
            super::body_stated_wait_at(&json!({"error": {"message": "x", "retry_ms": 5000}}), now),
            Some(Duration::from_secs(5))
        );
        // Key-shaped fixtures are assembled at runtime
        // so no credential-shaped literal sits in source.
        let tail = "q8mNvK2xR7tYwZ4pL9sD3fG6hJ1kM5nB";
        for input in [
            format!("error secret_access={tail} end"),
            format!("error secret-access: {tail} end"),
            format!("key AKID{} end", &tail[..28]),
            format!("key AKLT{tail} end"),
            format!("key ALTAK-{} end", &tail[..26]),
            format!("key bce-v3/ALTAK-{}/{} end", &tail[..20], &tail[16..]),
        ] {
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(
                !scrubbed.contains("q8mNvK2xR7tYwZ4p"),
                "{input} -> {scrubbed}"
            );
            assert!(
                !scrubbed.contains("L9sD3fG6hJ1kM5nB"),
                "{input} -> {scrubbed}"
            );
        }
    }
    #[test]
    fn camel_fields_model_scope_and_scrub_wave125() {
        // Wave 125 batch A: camelCase twins of the
        // wave-122 message fields (detail/display/user/
        // developer/upstream/provider message,
        // errorDescription), the snake twins of
        // statusMessage/errMessage, and the camel twins
        // of the error/failure-reason and error-subcode
        // typed fields stated the verdict where no
        // reader judged it (detail dumped the raw JSON
        // body, in-stream booked a generic 502), beside
        // their covered twins. The Cloudflare
        // error_chain and SAP errordetails containers
        // and an object-shaped error_detail container
        // stated it the same way. Camel twins of the
        // stated-wait remaining/instant fields paced
        // nothing. A stated per-model scope in
        // underscore spelling (model_allowance,
        // tokens_per_minute, tpm_limit) did not win
        // over the account reading its spaced twin
        // wins over, so siblings were skipped and the
        // key floored at the quota scale for a pacing
        // fault. Typed not_found / resource_not_found /
        // ResourceNotFoundException stopped terminal
        // pre-stream where in-stream books the
        // dead-candidate 404, and the gRPC CANCELLED /
        // INTERNAL / UNKNOWN typed names and Bedrock
        // ConflictException stopped terminal where
        // in-stream books the generic 502. The wave-123
        // camelCase scrub labels (sessionKey, pinCode,
        // ...) never matched the lowercased text they
        // scan, so those labels leaked whole, as did
        // the Render/WooCommerce/Vercel/Langfuse/
        // Hugging Face/Square/Bitbucket/GitLab-agent
        // key prefixes bare.
        for (body, want) in [
            (
                json!({"error": {"detailMessage": "insufficient quota for this account"}}),
                429u16,
            ),
            (
                json!({"error": {"displayMessage": "insufficient quota for this account"}}),
                429,
            ),
            (json!({"error": {"userMessage": "invalid api key"}}), 401),
            (
                json!({"error": {"developerMessage": "insufficient quota for this account"}}),
                429,
            ),
            (
                json!({"error": {"upstreamMessage": "insufficient quota for this account"}}),
                429,
            ),
            (
                json!({"error": {"providerMessage": "invalid api key"}}),
                401,
            ),
            (
                json!({"error": {"errorDescription": "insufficient quota for this account"}}),
                429,
            ),
            (
                json!({"error": {"status_message": "insufficient quota for this account"}}),
                429,
            ),
            (json!({"error": {"err_message": "invalid api key"}}), 401),
            (
                json!({"errorReason": "insufficient_quota", "message": "quota exceeded"}),
                429,
            ),
            (
                json!({"failureReason": "invalid_api_key", "message": "bad key"}),
                401,
            ),
            (
                json!({"errorSubcode": "insufficient_quota", "message": "quota exceeded"}),
                429,
            ),
            (
                json!({"error_chain": [{"code": "insufficient_quota", "message": "quota exceeded"}]}),
                429,
            ),
            (
                json!({"errorChain": {"code": "invalid_api_key", "message": "bad key"}}),
                401,
            ),
            (
                json!({"errordetails": [{"code": "insufficient_quota", "message": "quota exceeded"}]}),
                429,
            ),
            (
                json!({"error_detail": {"code": "insufficient_quota", "message": "quota exceeded"}}),
                429,
            ),
        ] {
            assert_eq!(in_stream_error_status(&body).0, want, "in-stream {body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        assert_eq!(
            super::typed_numeric_status(&json!({
                "error_detail": {"code": 429, "message": "slow"}
            })),
            Some(429)
        );
        assert_eq!(
            super::typed_numeric_status(&json!({
                "error_chain": [{"code": 401, "message": "bad key"}]
            })),
            Some(401)
        );
        assert!(super::is_content_filter_error(&json!({
            "error_chain": [{"code": "content_filtered", "message": "blocked"}]
        })));
    }

    #[test]
    fn camel_stated_wait_twins_wave125() {
        // Camel stated-wait twins pace as their snake
        // twins do.
        let now = 1_767_225_600u64;
        for body in [
            json!({"error": {"message": "x", "retryWaitSeconds": 60}}),
            json!({"error": {"message": "x", "secondsUntilRetry": 60}}),
            json!({"error": {"message": "x", "secondsToWait": 60}}),
            json!({"error": {"message": "x", "limitResetInSeconds": 60}}),
            json!({"error": {"message": "x", "quotaResetInSeconds": 60}}),
            json!({"error": {"message": "x", "windowResetSeconds": 60}}),
            json!({"error": {"message": "x", "windowResetInSeconds": 60}}),
            json!({"error": {"message": "x", "resetIn": 60}}),
            json!({"error": {"message": "x", "resetsIn": 60}}),
            json!({"error": {"message": "x", "resetAfter": 60}}),
            json!({"error": {"message": "x", "waitMillis": 60_000}}),
            json!({"error": {"message": "x", "cooldownMillis": 60_000}}),
            json!({"error": {"message": "x", "cooldownEndsAt": now + 60}}),
            json!({"error": {"message": "x", "cooldownEndAt": now + 60}}),
            json!({"error": {"message": "x", "limitResetAt": now + 60}}),
            json!({"error": {"message": "x", "quotaResetAt": now + 60}}),
            json!({"error": {"message": "x", "windowResetAt": now + 60}}),
            json!({"error": {"message": "x", "unblockedAt": now + 60}}),
            json!({"error": {"message": "x", "throttledUntil": now + 60}}),
            json!({"error": {"message": "x", "limitedUntil": now + 60}}),
            json!({"error": {"message": "x", "nextAttemptAt": now + 60}}),
            json!({"error": {"message": "x", "resumeAt": now + 60}}),
            json!({"error": {"message": "x", "resumesAt": now + 60}}),
            json!({"error": {"message": "x", "resetTime": now + 60}}),
            json!({"error": {"message": "x", "retryTime": now + 60}}),
            json!({"error_chain": [{"message": "x", "retry_after": 60}]}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, now),
                Some(Duration::from_secs(60)),
                "{body}"
            );
        }
    }

    #[test]
    fn model_scope_underscore_wave125() {
        // A stated per-model scope wins over the
        // account reading in underscore spelling and
        // in the rpm/tpm forms, as the spaced twin
        // already does.
        for detail in [
            "model_allowance_exhausted",
            "model allowance exhausted",
            "insufficient_quota: tokens_per_minute limit",
            "insufficient_quota: tpm_limit exceeded",
            "insufficient_quota: model_tpm exceeded",
            "insufficient_quota: per_model limit",
            "allowance_exhausted_for_this_model",
        ] {
            assert!(
                !super::is_clear_account_wording(detail),
                "clear-account {detail}"
            );
            assert!(!super::is_quota_wording(detail), "quota {detail}");
        }
    }

    #[test]
    fn typed_not_found_and_grpc_wave125() {
        // Dead-candidate and transient typed names
        // fail over pre-stream as in-stream books
        // them; an auth/billing not-found keeps its
        // own verdict.
        for (detail, want) in [
            ("request failed (code: not_found)", 400u16),
            ("request failed (code: resource_not_found)", 400),
            ("request failed (code: ResourceNotFoundException)", 400),
            ("request failed (code: CANCELLED)", 502),
            ("request failed (code: CANCELED)", 502),
            ("request failed (code: INTERNAL)", 502),
            ("request failed (code: UNKNOWN)", 502),
            ("request failed (code: ConflictException)", 502),
            ("request failed (code: conflict_exception)", 502),
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                want,
                "pre-stream {detail}"
            );
            assert!(
                super::is_dead_model_only_wording(detail)
                    || super::transient_upstream_status(detail).is_some(),
                "candidate verdict {detail}"
            );
        }
        assert!(!super::is_dead_model_only_wording(
            "request failed (code: api_key_not_found)"
        ));
        assert!(!super::is_dead_model_only_wording(
            "request failed (code: subscription_not_found)"
        ));
        // The bare gRPC names are bounded: a
        // suffixed code keeps its own verdict.
        assert_eq!(
            super::transient_upstream_status("request failed (code: unknown_model_parameter)"),
            None
        );
        assert_eq!(
            super::transient_upstream_status("request failed (code: unknown_model)"),
            None
        );
        // In-stream, the bare typed not-found
        // keeps its 404.
        assert_eq!(
            super::in_stream_error_status(
                &serde_json::json!({"code": "NotFound", "message": "gone"})
            )
            .0,
            404
        );
    }

    #[test]
    fn camel_scrub_labels_and_prefixes_wave125() {
        // CamelCase scrub labels and the remaining
        // standard key prefixes do not leak. Fixtures
        // are assembled at runtime so no
        // credential-shaped literal sits in source.
        let tail = "q8mNvK2xR7tYwZ4pL9sD3fG6hJ1kM5nB";
        for label in [
            "sessionKey",
            "decryptionKey",
            "rootKey",
            "adminKey",
            "webhookKey",
            "sshKey",
            "sessionCookie",
            "pinCode",
            "recoveryCode",
            "backupCode",
            "securityCode",
            "confirmationCode",
            "activationCode",
            "pairingCode",
            "deviceCode",
            "userCode",
            "grantCode",
            "exchangeCode",
            "oneTimeCode",
            "twoFactorCode",
        ] {
            let input = format!("error {label}={tail} end");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(
                !scrubbed.contains("q8mNvK2xR7tYwZ4p"),
                "{input} -> {scrubbed}"
            );
        }
        for prefix in [
            "rnd_", "ck_", "cs_", "vck_", "pk-lf-", "api_org_", "EAAA", "ATBB", "glagent-",
        ] {
            let input = format!("key {prefix}{tail} end");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(
                !scrubbed.contains("q8mNvK2xR7tYwZ4p"),
                "{input} -> {scrubbed}"
            );
        }
    }

    #[test]
    fn bare_typed_code_verdicts_wave126() {
        // Wave 126 batch A: bare typed codes the
        // in-stream vocabulary books by substring
        // (quota, allowance, overloaded, permission,
        // forbidden, billing, payment, deadline,
        // timeout) stated no verdict in the pre-stream
        // detail twin, so on a 400 envelope they
        // stopped the chain terminal, no key rotated
        // or cooled, and the terminal rank hid them
        // behind a later generic failure. Bounded by
        // the detail format's closing paren, as the
        // wave-124/125 gRPC names are: the bare words
        // stay prose in a message.
        for (code, want) in [
            ("quota", 429u16),
            ("quota_error", 429),
            ("allowance", 429),
            ("overloaded", 529),
            ("permission", 403),
            ("forbidden", 403),
            ("billing", 402),
            ("payment", 402),
            ("payment_error", 402),
            ("deadline", 504),
            ("timeout", 504),
            ("spending_limit", 402),
            ("requests_per_minute_exceeded", 429),
            ("tokens_per_minute_exceeded", 429),
            ("too_many_concurrent", 429),
            ("tier_limit_exceeded", 429),
        ] {
            let body = json!({"error": {"code": code, "message": "request failed"}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {code} detail {detail}"
            );
        }
        // The bare words alone in prose state no
        // verdict: a parameter complaint naming the
        // field is the client's request.
        for detail in [
            "quota field must be a positive integer",
            "forbidden characters in the prompt",
            "payment field is required",
            "timeout parameter out of range",
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                400,
                "prose {detail}"
            );
        }
    }

    #[test]
    fn verbal_verdict_sentences_wave126() {
        // Wave 126 batch A: the reversed / is-form
        // sentences of verdicts whose canonical forms
        // already book (quota exhausted, daily limit
        // reached, usage limit exceeded, insufficient
        // balance, token expired, organization
        // suspended, model busy, internal_server_error)
        // stated no verdict in either layer, so a 400
        // envelope stopped terminal and in-stream
        // booked a generic 502 that cooled the model
        // on the transient scale and marked no key.
        for (message, want) in [
            ("You have exhausted your quota", 429u16),
            ("exhausted the quota for this account", 429),
            ("You have reached your daily limit", 429),
            ("reached the monthly limit", 429),
            ("You exceeded your usage limit", 429),
            ("requests per minute exceeded", 429),
            ("tokens per minute exceeded", 429),
            ("request rate too high", 429),
            ("Your balance is insufficient", 402),
            ("balance too low", 402),
            ("balance is zero", 402),
            ("organization is suspended", 402),
            ("org is suspended", 402),
            ("token has expired", 401),
            ("credentials have expired", 401),
            ("model is busy", 529),
            ("engine is busy", 529),
            ("Internal server error", 502),
            ("Bad gateway", 502),
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {message} detail {detail}"
            );
        }
        // The account sentences skip siblings and
        // floor the key as their canonical twins do.
        assert!(super::is_clear_account_wording(
            "You have exhausted your quota"
        ));
        assert!(super::is_account_billing_wording(
            "Your balance is insufficient"
        ));
        assert!(super::is_quota_wording("You have exhausted your quota"));
    }

    #[test]
    fn info_container_and_wait_dialects_wave126() {
        // Wave 126 batch A: a verdict stated only
        // inside an `info` container read as a generic
        // 502 in-stream (the detail raw dump booked it
        // pre-stream by accident), beside the covered
        // `error_info` twin. The available_in_ms /
        // throttle_ms stated-wait fields and the
        // millisecond field spellings stated in message
        // text paced nothing, where their retry_after
        // twins floor the cooldown; the delay / wait
        // time / window-opens verbs and the hyphenated
        // unit stated the same wait unpaced.
        for body in [
            json!({"error": {"info": {"message": "quota exceeded"}}}),
            json!({"error": {"info": {"code": "insufficient_quota", "message": "slow"}}}),
            json!({"info": {"message": "invalid api key"}}),
        ] {
            let want = if body.to_string().contains("invalid") {
                401
            } else {
                429
            };
            assert_eq!(in_stream_error_status(&body).0, want, "in-stream {body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        for body in [
            json!({"error": {"message": "slow", "available_in_ms": 90_000}}),
            json!({"error": {"message": "slow", "availableInMs": 90_000}}),
            json!({"error": {"message": "slow", "throttle_ms": 90_000}}),
            json!({"error": {"message": "slow", "throttled_ms": 90_000}}),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
        for text in [
            "retry_after_ms=90000",
            "retry_after_ms: 90000",
            "retryAfterMs=90000",
            "wait_ms=90000",
            "cooldown_ms: 90000",
            "delay: 90 seconds",
            "delay 90 seconds",
            "wait time 90 seconds",
            "estimated wait: 90 seconds",
            "window opens in 90 seconds",
            "retry in 90-second",
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(90)),
                "{text}"
            );
        }
    }

    #[test]
    fn scrub_spaced_api_key_and_ltai_wave126() {
        // Wave 126 batch A: the spaced `api key`
        // label leaked its value whole beside the
        // covered api_key/apikey twins, as did
        // Alibaba's LTAI access-key id beside the
        // AKID/AKLT/ALTAK shapes. Fixtures are
        // assembled at runtime.
        let tail = "q8mNvK2xR7tYwZ4pL9sD3fG6hJ1kM5nB";
        for input in [
            format!("error api key: {tail} end"),
            format!("error api key={tail} end"),
            format!("error api key is {tail} end"),
            format!("key LTAI{tail} end"),
        ] {
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(
                !scrubbed.contains("q8mNvK2xR7tYwZ4p"),
                "{input} -> {scrubbed}"
            );
        }
    }
    #[test]
    fn used_up_and_named_limit_verdicts_wave127() {
        // Wave 127 batch A: used-up / no-quota-
        // remaining / per-day / cap sentences and
        // the named-limit, spend/credit-limit,
        // low-balance, overload/capacity, and auth
        // typed codes stated no verdict (or only
        // the in-stream generic 502) beside their
        // exhausted/per-minute/spending-limit/
        // overloaded/authentication twins, so a 400
        // envelope stopped terminal, no key rotated
        // or cooled, and siblings re-burned the
        // account. Each shape proven failing
        // pre-fix by differential probe.
        for (message, want) in [
            ("You have used up your quota", 429u16),
            ("quota used up", 429),
            ("allowance used up", 429),
            ("no quota remaining", 429),
            ("tokens per day exceeded", 429),
            ("requests per day exceeded", 429),
            ("usage cap reached", 429),
            ("monthly cap exceeded", 429),
            ("credits used up", 402),
            ("credits have expired", 402),
            ("not enough credits", 402),
            ("not enough balance", 402),
            ("low balance", 402),
            ("balance low", 402),
            ("account is banned", 402),
            ("no capacity", 529),
            ("queue is full", 529),
            ("currently busy", 529),
            ("key is invalid", 401),
            ("token is invalid", 401),
            ("key has been revoked", 401),
            ("signature expired", 401),
            ("unauthorised", 401),
            ("lacks permission", 403),
            ("no permission", 403),
            ("network error", 502),
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {message} detail {detail}"
            );
        }
        for (code, want) in [
            ("daily_limit", 429u16),
            ("monthly_limit", 429),
            ("usage_limit", 429),
            ("request_limit", 429),
            ("free_limit", 429),
            ("spend_limit", 402),
            ("credit_limit", 402),
            ("low_balance", 402),
            ("overload", 529),
            ("capacity", 529),
            ("auth", 401),
            ("service_error", 502),
        ] {
            let body = json!({"error": {"code": code, "message": "request failed"}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {code} detail {detail}"
            );
        }
        // The account sentences skip siblings and
        // floor the key as their canonical twins do.
        assert!(super::is_clear_account_wording(
            "You have used up your quota"
        ));
        assert!(super::is_clear_account_wording("not enough credits"));
        assert!(super::is_quota_wording("You have used up your quota"));
        // A named-limit parameter complaint stays
        // the client's request.
        assert_eq!(
            super::pre_stream_effective_status(400, "daily_limit parameter out of range"),
            400
        );
    }

    #[test]
    fn plural_containers_and_details_wait_wave127() {
        // Wave 127 batch A: plural error containers
        // (exceptions/failures/problems/issues/
        // faults) were missed by every container
        // list beside errors/causes, so their
        // verdict read generic in-stream and the
        // detail raw-dumped JSON; a numeric
        // status_text stated no in-stream verdict
        // beside statusText; and a details entry
        // stated its wait in only a subset of the
        // field families its error-container twin
        // reads, so available_in /
        // retry_after_minutes / throttle_ms inside
        // details paced nothing. The throttle /
        // available-after / reset-in wait fields
        // and the unlocks-after / spaced-count /
        // trailing-plus wait spellings paced
        // nothing beside their twins.
        for body in [
            json!({"exceptions": [{"code": "insufficient_quota", "message": "slow"}]}),
            json!({"failures": [{"message": "quota exceeded"}]}),
            json!({"problems": [{"message": "invalid api key"}]}),
            json!({"issues": [{"message": "quota exceeded"}]}),
            json!({"faults": [{"message": "quota exceeded"}]}),
            json!({"error": {"exceptions": [{"message": "quota exceeded"}]}}),
        ] {
            let want = if body.to_string().contains("invalid") {
                401
            } else {
                429
            };
            assert_eq!(in_stream_error_status(&body).0, want, "in-stream {body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        for body in [
            json!({"error": {"status_text": 429, "message": "slow"}}),
            json!({"error": {"status_text": "429", "message": "slow"}}),
        ] {
            assert_eq!(in_stream_error_status(&body["error"]).0, 429, "{body}");
        }
        for body in [
            json!({"error": {"details": [{"available_in": 90}]}}),
            json!({"error": {"details": [{"retry_after_minutes": 2}]}}),
            json!({"error": {"details": [{"throttle_ms": 90_000}]}}),
            json!({"error": {"details": [{"estimated_time": 90}]}}),
            json!({"error": {"details": {"available_in": 90}}}),
            json!({"error": {"message": "slow", "throttle_seconds": 90}}),
            json!({"error": {"message": "slow", "available_after_seconds": 90}}),
            json!({"error": {"message": "slow", "available_after_ms": 90_000}}),
            json!({"error": {"message": "slow", "wait_for_ms": 90_000}}),
            json!({"error": {"message": "slow", "quota_reset_in_ms": 90_000}}),
            json!({"error": {"message": "slow", "limit_reset_in_ms": 90_000}}),
            json!({"error": {"message": "slow", "window_reset_in_ms": 90_000}}),
            json!({"error": {"message": "slow", "cooldown_for_seconds": 90}}),
            json!({"error": {"message": "slow", "next_available_in": 90}}),
        ] {
            let want = if body.to_string().contains("retry_after_minutes") {
                120
            } else {
                90
            };
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(want)),
                "{body}"
            );
        }
        // The bare details retryDelay string keeps
        // its duration-only reading.
        assert_eq!(
            super::body_stated_wait(&json!({"error": {"details": [{"retryDelay": "57"}]}})),
            None
        );
        for (text, want) in [
            ("unlocks after 90 seconds", 90u64),
            ("reopens after 90 seconds", 90),
            ("resumes after 90 seconds", 90),
            ("refreshes after 90 seconds", 90),
            ("retry in forty five seconds", 45),
            ("retry in 90+ seconds", 90),
            ("available_after_ms=90000", 90),
            ("quota_reset_in_ms: 90000", 90),
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(want)),
                "{text}"
            );
        }
    }

    #[test]
    fn scrub_spaced_credential_labels_wave127() {
        // Wave 127 batch A: spaced credential
        // labels beyond wave 126's api key leaked
        // their value whole beside their
        // private_key/access_token twins, in colon
        // and is forms alike. Fixtures are
        // assembled at runtime.
        let tail = "q8mNvK2xR7tYwZ4pL9sD3fG6hJ1kM5nB";
        for label in [
            "private key",
            "secret key",
            "access key",
            "subscription key",
            "master key",
            "signing key",
            "auth key",
            "verification code",
            "recovery code",
            "pass phrase",
            "app secret",
            "shared secret",
        ] {
            for input in [
                format!("error {label}: {tail} end"),
                format!("error {label} is {tail} end"),
            ] {
                let scrubbed = scrub_upstream_error_message(&input);
                assert!(
                    !scrubbed.contains("q8mNvK2xR7tYwZ4p"),
                    "{input} -> {scrubbed}"
                );
            }
        }
    }

    #[test]
    fn overdue_and_named_code_verdicts_wave128() {
        // Wave 128 batch A: overdue/unpaid/
        // outstanding payment, has-been-exceeded
        // quota, no-quota-left, plan-limit-reached,
        // frequency/too-frequent pacing, servers-
        // busy / engine-overloaded / at-capacity /
        // maintenance, spaced internal/server/
        // upstream-error, bad/unknown/unrecognized
        // credential, ip-address/model-access
        // permission, and response-filtered
        // sentences and the monthly/token/quota/
        // free/plan/hourly/weekly named-quota,
        // frequency/burst/concurrent/parallel/
        // minute named-limit, spend/budget-cap,
        // billing/payment-issue, and maintenance
        // typed codes stated no verdict (or only
        // the in-stream generic 502) beside their
        // exhausted/insufficient/limit-exceeded/
        // overloaded/server_error/invalid-credentials
        // twins, so a 400 envelope stopped terminal,
        // no key rotated or cooled, and siblings
        // re-burned the account. Each shape proven
        // failing pre-fix by differential probe.
        for (message, want) in [
            ("quota has been exceeded", 429u16),
            ("quota is exceeded", 429),
            ("no quota left", 429),
            ("no allowance left", 429),
            ("allowance is depleted", 429),
            ("plan limit reached", 429),
            ("plan limit is exceeded", 429),
            ("payment overdue", 402),
            ("overdue payment", 402),
            ("invoice overdue", 402),
            ("unpaid invoice", 402),
            ("unpaid balance", 402),
            ("outstanding balance", 402),
            ("outstanding invoice", 402),
            ("balance overdue", 402),
            ("spend cap reached", 402),
            ("budget cap reached", 402),
            ("credits are expired", 402),
            ("credit is expired", 402),
            ("billing issue", 402),
            ("payment issue", 402),
            ("wallet exhausted", 402),
            ("insufficient wallet balance", 402),
            ("top up your account", 402),
            ("please top up", 402),
            ("request rate exceeded", 429),
            ("rate exceeded", 429),
            ("requests too frequent", 429),
            ("frequency limit exceeded", 429),
            ("frequency exceeded", 429),
            ("parallel request limit", 429),
            ("servers are busy", 529),
            ("servers busy", 529),
            ("engine overloaded", 529),
            ("servers overloaded", 529),
            ("over capacity", 529),
            ("at capacity", 529),
            ("at full capacity", 529),
            ("no free capacity", 529),
            ("down for maintenance", 529),
            ("maintenance in progress", 529),
            ("socket hang up", 502),
            ("service interrupted", 502),
            ("retry later", 502),
            ("bad credentials", 401),
            ("wrong credentials", 401),
            ("credentials are invalid", 401),
            ("api key incorrect", 401),
            ("unknown api key", 401),
            ("unrecognized api key", 401),
            ("key not recognized", 401),
            ("unknown token", 401),
            ("api key missing", 401),
            ("missing token", 401),
            ("no token provided", 401),
            ("bad token", 401),
            ("invalid token", 401),
            ("revoked token", 401),
            ("invalid password", 401),
            ("wrong password", 401),
            ("invalid login", 401),
            ("key deactivated", 401),
            ("key is deactivated", 401),
            ("please log in", 401),
            ("log in required", 401),
            ("ip address not allowed", 403),
            ("ip address denied", 403),
            ("no access to this model", 403),
            ("model access not allowed", 403),
            ("operation forbidden", 403),
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {message} detail {detail}"
            );
        }
        for (code, want) in [
            ("monthly_quota", 429u16),
            ("token_quota", 429),
            ("quota_limit", 429),
            ("free_quota", 429),
            ("plan_limit", 429),
            ("hourly_limit", 429),
            ("weekly_limit", 429),
            ("frequency_limit", 429),
            ("burst_limit", 429),
            ("concurrent_limit", 429),
            ("parallel_limit", 429),
            ("parallel_requests_limit", 429),
            ("minute_limit", 429),
            ("per_minute_limit", 429),
            ("quota_is_exceeded", 429),
            ("no_quota_left", 429),
            ("payment_overdue", 402),
            ("overdue_payment", 402),
            ("unpaid_invoice", 402),
            ("outstanding_balance", 402),
            ("spending_cap", 402),
            ("spend_cap", 402),
            ("budget_cap", 402),
            ("billing_issue", 402),
            ("payment_issue", 402),
            ("promo_expired", 402),
            ("insufficient_wallet_balance", 402),
            ("maintenance", 529),
            ("in_maintenance", 529),
            ("servers_busy", 529),
            ("engine_is_overloaded", 529),
            ("internal_failure", 502),
            ("stream_error", 502),
            ("bad_credentials", 401),
            ("unknown_api_key", 401),
            ("key_not_recognized", 401),
            ("unknown_token", 401),
            ("missing_token", 401),
            ("bad_token", 401),
            ("revoked_token", 401),
            ("api_key_incorrect", 401),
            ("key_deactivated", 401),
        ] {
            let body = json!({"error": {"code": code, "message": "request failed"}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {code} detail {detail}"
            );
        }
        // The account sentences skip siblings and
        // floor the key as their canonical twins do.
        assert!(super::is_clear_account_wording("payment overdue"));
        assert!(super::is_clear_account_wording("unpaid invoice"));
        assert!(super::is_clear_account_wording("spend cap reached"));
        assert!(super::is_clear_account_wording("plan limit reached"));
        assert!(super::is_quota_wording("quota has been exceeded"));
        // The filtered-response verdict is the
        // content-only failover verdict in-stream.
        for message in [
            "response filtered",
            "response was filtered",
            "output filtered",
            "completion filtered",
            "generation filtered",
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(in_stream_error_status(&body["error"]).0, 403, "{message}");
            assert!(super::is_content_filter_only_wording(message), "{message}");
        }
        // Named-limit parameter complaints and
        // generic parameter prose stay the client's
        // request.
        for detail in [
            "burst_limit parameter out of range",
            "frequency_limit parameter out of range",
            "quota field must be a positive integer",
            "rate limit field must be a positive integer",
        ] {
            assert_eq!(
                super::pre_stream_effective_status(400, detail),
                400,
                "{detail}"
            );
        }
    }

    #[test]
    fn diagnostics_containers_reason_text_and_wait_wave128() {
        // Wave 128 batch A: diagnostics/violations/
        // reasons/messages containers and the
        // payload/body wrappers were missed by every
        // container list beside errors/causes, so
        // their verdict read generic in-stream and
        // the detail raw-dumped JSON, and a
        // reason_text message field stated no
        // verdict beside explanation. The refill/
        // replenish wait verbs, the seconds
        // stated-wait fields spelled in message
        // text, and the throttle_delay body field
        // paced nothing beside their twins.
        for body in [
            json!({"diagnostics": [{"code": "insufficient_quota", "message": "slow"}]}),
            json!({"violations": [{"message": "quota exceeded"}]}),
            json!({"reasons": [{"message": "invalid api key"}]}),
            json!({"messages": [{"message": "quota exceeded"}]}),
            json!({"error": {"diagnostics": [{"message": "quota exceeded"}]}}),
            json!({"payload": {"error": {"code": "insufficient_quota", "message": "slow"}}}),
            json!({"body": {"error": {"code": "insufficient_quota", "message": "slow"}}}),
            json!({"error": {"reason_text": "quota exceeded"}}),
            json!({"error": {"reasonText": "quota exceeded"}}),
        ] {
            let want = if body.to_string().contains("invalid") {
                401
            } else {
                429
            };
            assert_eq!(in_stream_error_status(&body).0, want, "in-stream {body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        for (text, want) in [
            ("refills in 90 seconds", 90u64),
            ("replenishes in 90 seconds", 90),
            ("refills after 90 seconds", 90),
            ("retry_in=90", 90),
            ("delay_seconds=90", 90),
            ("backoff_seconds: 90", 90),
            ("reset_seconds=90", 90),
            ("resets_in=90", 90),
            ("next_retry_in=90", 90),
            ("retry_delay_seconds=90", 90),
            ("throttle_delay=90", 90),
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(want)),
                "{text}"
            );
        }
        for body in [
            json!({"error": {"message": "slow", "throttle_delay": 90}}),
            json!({"error": {"details": [{"throttle_delay": 90}]}}),
            json!({"error": {"message": "slow", "throttleDelay": 90}}),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
    }

    #[test]
    fn scrub_spaced_labels_and_is_form_wave128() {
        // Wave 128 batch A: the remaining spaced
        // credential labels leaked their value whole
        // beside their private_key/access_token
        // twins, and a single-word label in the is
        // form (`the password is <value>`) leaked
        // beside the spaced-label twin. Prose is
        // forms stay intact. Fixtures are assembled
        // at runtime.
        let tail = "q8mNvK2xR7tYwZ4pL9sD3fG6hJ1kM5nB";
        for label in [
            "otp code",
            "one-time code",
            "pgp key",
            "activation key",
            "product key",
            "seed phrase",
            "mnemonic phrase",
            "wallet seed",
            "tenant key",
            "project key",
            "org key",
            "gateway key",
            "provider key",
            "developer key",
            "app key",
            "client key",
            "shared key",
            "saml assertion",
            "database password",
            "admin password",
            "account password",
            "totp secret",
            "master secret",
            "secret token",
            "session cookie",
            "jwt token",
            "oauth token",
            "one-time password",
        ] {
            for input in [
                format!("error {label}: {tail} end"),
                format!("error {label} is {tail} end"),
            ] {
                let scrubbed = scrub_upstream_error_message(&input);
                assert!(
                    !scrubbed.contains("q8mNvK2xR7tYwZ4p"),
                    "{input} -> {scrubbed}"
                );
            }
        }
        for label in [
            "password",
            "credential",
            "credentials",
            "cookie",
            "jwt",
            "token",
            "secret",
        ] {
            let input = format!("error the {label} is {tail} end");
            let scrubbed = scrub_upstream_error_message(&input);
            assert!(
                !scrubbed.contains("q8mNvK2xR7tYwZ4p"),
                "{input} -> {scrubbed}"
            );
        }
        for prose in [
            "password is incorrect",
            "token is invalid",
            "credential is invalid",
            "secret is required",
            "cookie is missing",
        ] {
            assert_eq!(scrub_upstream_error_message(prose), prose, "{prose}");
        }
    }

    #[test]
    fn credit_limit_past_due_and_friends_wave129() {
        // Wave 129 batch A: credit-limit-reached
        // (sentence and typed code; in-stream booked
        // 402 by the credit_limit vocabulary, the
        // detail twin stopped terminal beside credit
        // limit exceeded), empty-balance,
        // trial-period-expired, credits-run-out,
        // invoice-is-unpaid, and past-due account
        // quota/limit-for-today, exceeded-the-
        // monthly-limit, limit-used-up, and
        // daily-free-exhausted quota forms,
        // frequency-too-high / too-quickly pacing,
        // heavy-load overload, try-again-shortly /
        // service-is-down transient, failed-to-
        // authenticate / api-key-not-provided /
        // signature-verification / unknown-
        // credentials / invalid-api-key /
        // malformed-token auth, plan-inclusion /
        // access-denied / missing-permission /
        // scope / not-enabled / beta-access /
        // not-available-for-your-account permission
        // (the last booked overload 529), and the
        // bare invalid-model / no-longer-available /
        // version-retired / discontinued dead-model
        // and exceeds-context overflow forms stated no
        // verdict or the wrong one beside their
        // twins, so a 400 envelope stopped terminal,
        // no key rotated or cooled, and siblings
        // re-burned the account. Each shape proven
        // failing pre-fix by differential probe.
        for (message, want) in [
            ("credit limit reached", 402u16),
            ("balance is empty", 402),
            ("empty balance", 402),
            ("trial period expired", 402),
            ("credits have run out", 402),
            ("invoice is unpaid", 402),
            ("account past due", 402),
            ("past due balance", 402),
            ("quota for today exhausted", 429),
            ("limit for today reached", 429),
            ("exceeded the monthly limit", 429),
            ("limit used up", 429),
            ("request frequency too high", 429),
            ("sending requests too quickly", 429),
            ("requests too fast", 429),
            ("under heavy load", 529),
            ("heavy load", 529),
            ("try again shortly", 502),
            ("service is down", 502),
            ("failed to authenticate", 401),
            ("api key not provided", 401),
            ("signature verification failed", 401),
            ("credentials not found", 401),
            ("unknown credentials", 401),
            ("invalid api-key", 401),
            ("malformed token", 401),
            ("token malformed", 401),
            ("not available on your plan", 403),
            ("plan does not include this model", 403),
            ("access to model denied", 403),
            ("missing permission", 403),
            ("scope not granted", 403),
            ("feature not enabled", 403),
            ("not enabled for your account", 403),
            ("beta access required", 403),
            ("model not available for your account", 403),
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {message} detail {detail}"
            );
        }
        for (code, want) in [
            ("credit_limit_reached", 402u16),
            ("daily-free-exhausted", 429),
            ("daily_free_exhausted", 429),
        ] {
            let body = json!({"error": {"message": "error", "code": code}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {code} detail {detail}"
            );
        }
        // Dead-model / overflow forms book the
        // candidate-scoped 400 on both surfaces.
        for message in [
            "invalid model",
            "model no longer available",
            "model version retired",
            "model discontinued",
            "input exceeds context",
            "prompt exceeds context window",
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                400,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::candidate_scoped_verdict_status(400, &detail),
                Some(400),
                "candidate {message} detail {detail}"
            );
        }
        // The account sentences skip siblings as
        // their canonical twins do.
        for message in [
            "credit limit reached",
            "balance is empty",
            "trial period expired",
            "credits have run out",
            "invoice is unpaid",
            "account past due",
        ] {
            assert!(super::is_clear_account_wording(message), "clear {message}");
        }
        // Parameter complaints and spaced
        // deprecation prose stay the client's /
        // unjudged.
        assert_eq!(
            super::pre_stream_effective_status(400, "invalid model parameter"),
            400
        );
        assert!(!super::is_invalid_model_wording("invalid model parameter"));
        assert!(!super::is_invalid_model_wording("model deprecated"));
    }

    #[test]
    fn output_meta_wrappers_hint_text_and_wait_wave129() {
        // Wave 129 batch A: the output/meta
        // wrappers and the hint/text message fields
        // were missed by every container/field list
        // beside payload/body and reason_text, so
        // their verdict read generic in-stream and
        // the detail raw-dumped JSON; a
        // failure_reason/error_reason sentence
        // stated no verdict beside its typed-code
        // twin. The remaining seconds/millisecond
        // stated-wait fields spelled in message
        // text, the bare delay/wait/cooldown/
        // backoff/available-after/wait-for/
        // pause-for body fields, and the unlock /
        // rate-limit-reset epoch fields paced
        // nothing beside their twins.
        for body in [
            json!({"output": {"error": {"message": "quota exceeded"}}}),
            json!({"meta": {"error": {"message": "quota exceeded"}}}),
            json!({"error": {"output": {"message": "quota exceeded"}}}),
            json!({"hint": "quota exceeded"}),
            json!({"text": "quota exceeded"}),
            json!({"failure_reason": "quota exceeded"}),
            json!({"error_reason": "quota exceeded"}),
            json!({"error": {"hint": "invalid api key"}}),
        ] {
            let want = if body.to_string().contains("invalid") {
                401
            } else {
                429
            };
            assert_eq!(in_stream_error_status(&body).0, want, "in-stream {body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        for text in [
            "wait_time_seconds=90",
            "cooldown_remaining: 90",
            "retry_after_sec=90",
            "delay_sec=90",
            "throttle_seconds=90",
            "reset_in_seconds=90",
            "available_in_seconds=90",
            "next_retry_seconds=90",
            "wait_for_seconds=90",
            "seconds_remaining=90",
            "retry_in_sec=90",
            "available_in=90",
            "reset_in=90",
            "wait=90",
            "delay=90",
            "retry_delay_ms=90000",
            "next_retry_ms=90000",
            "reset_ms=90000",
            "throttle_delay_ms=90000",
        ] {
            assert_eq!(
                parse_stated_wait(text),
                Some(Duration::from_secs(90)),
                "{text}"
            );
        }
        for body in [
            json!({"error": {"message": "slow", "delay": 90}}),
            json!({"error": {"message": "slow", "wait": 90}}),
            json!({"error": {"message": "slow", "cooldown": 90}}),
            json!({"error": {"message": "slow", "backoff": 90}}),
            json!({"error": {"message": "slow", "available_after": 90}}),
            json!({"error": {"message": "slow", "wait_for": 90}}),
            json!({"error": {"message": "slow", "pause_for": 90}}),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
        const NOW: u64 = 1_800_000_000;
        for body in [
            json!({"error": {"message": "slow", "unlock_at": NOW + 90}}),
            json!({"error": {"message": "slow", "rate_limit_reset": NOW + 90}}),
            json!({"error": {"message": "slow", "x-ratelimit-reset": NOW + 90}}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, NOW),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
    }

    #[test]
    fn scrub_spaced_labels_wave129() {
        // Wave 129 batch A: the spaced database-url
        // / connection-string / auth-header /
        // basic-auth / session-id / storage-key /
        // auth-code / login-code / magic-link /
        // signed-url labels and the dsn/passcode/pin
        // labels leaked whole beside their
        // connection-string/session_id/auth_code
        // twins, in colon, is, equals, and quoted
        // forms alike.
        let tail = "q8mNvK2xR7tYwZ4p";
        for label in [
            "database url",
            "connection string",
            "dsn",
            "passcode",
            "auth header",
            "basic auth",
            "session id",
            "storage key",
            "pin",
            "auth code",
            "login code",
            "magic link",
            "signed url",
            "presigned url",
            "database_url",
            "connection_string",
            "storage_key",
            "login_code",
        ] {
            for input in [
                format!("error {label}: {tail} end"),
                format!("error {label} is {tail} end"),
                format!("error {label}={tail} end"),
                format!("error \"{label}\": \"{tail}\" end"),
            ] {
                let scrubbed = scrub_upstream_error_message(&input);
                assert!(!scrubbed.contains(tail), "{input} -> {scrubbed}");
            }
        }
        for prose in ["pin is incorrect", "passcode is invalid"] {
            assert_eq!(scrub_upstream_error_message(prose), prose, "{prose}");
        }
    }

    #[test]
    fn overdue_invoice_no_funds_and_friends_wave130() {
        // Wave 130 batch A: the reversed overdue/
        // unpaid/past-due invoice and bill forms
        // beside invoice overdue / unpaid invoice /
        // account past due, the no-funds and
        // reversed insufficient-funds/credits forms
        // beside insufficient funds, the empty-
        // wallet form beside wallet empty / empty
        // balance, the subscription-ended and
        // membership-expired forms beside trial
        // ended / subscription expired, the hit/
        // hitting/reached rate-limit forms
        // (in-stream booked them 429 by its
        // rate-limit message arm; the detail twin
        // stopped terminal beside hit the rate
        // limit), the peak-demand / high-load /
        // heavy-traffic and worker/backend-
        // overloaded forms (in-stream 529, pre-stream
        // terminal beside engine overloaded), the
        // something-went-wrong transient sentences
        // beside network error /
        // unknown error, the reversed invalid-key
        // and signature-mismatch/hmac auth forms,
        // the not-on-the-allowlist and not-verified
        // permission forms, and the exceeds-maximum-
        // length / exceeded-context overflow and
        // route-not-found dead-candidate forms
        // stated no verdict or the wrong one beside
        // their twins, so a 400 envelope stopped
        // terminal, no key rotated or cooled, and
        // siblings re-burned the account. The
        // insufficient/depleted/exhausted balance
        // and inactive/locked/closed/terminated/
        // banned/blocked/suspended account states
        // already booked 402 as billing wording but
        // stated no clear-account verdict, so the
        // sibling skip never engaged. Each shape
        // proven failing pre-fix by differential
        // probe (400 terminal / generic 502 /
        // 529-for-403 / clear=false).
        for (message, want) in [
            ("overdue invoice", 402u16),
            ("past due invoice", 402),
            ("invoice past due", 402),
            ("bill overdue", 402),
            ("overdue bill", 402),
            ("unpaid bill", 402),
            ("invoice unpaid", 402),
            ("payment past due", 402),
            ("past due payment", 402),
            ("no funds", 402),
            ("no funds remaining", 402),
            ("funds insufficient", 402),
            ("funds are insufficient", 402),
            ("credits insufficient", 402),
            ("credits are depleted", 402),
            ("empty wallet", 402),
            ("wallet is empty", 402),
            ("subscription ended", 402),
            ("subscription has ended", 402),
            ("membership expired", 402),
            ("membership has expired", 402),
            ("balance is depleted", 402),
            ("funds are depleted", 402),
            ("account is inactive", 402),
            ("account is locked", 402),
            ("account is closed", 402),
            ("credits remaining is zero", 402),
            ("balance remaining is zero", 402),
            ("hit rate limit", 429),
            ("hitting rate limit", 429),
            ("reached rate limit", 429),
            ("rate limits exceeded", 429),
            ("quota limits exceeded", 429),
            ("quota insufficient", 429),
            ("no allowance remaining", 429),
            ("allowance remaining is zero", 429),
            ("max concurrency reached", 429),
            ("peak demand", 529),
            ("demand is high", 529),
            ("high load", 529),
            ("load is high", 529),
            ("heavy traffic", 529),
            ("worker overloaded", 529),
            ("workers overloaded", 529),
            ("backend overloaded", 529),
            ("workers are busy", 529),
            ("no server available", 529),
            ("pool exhausted", 529),
            ("connection pool exhausted", 529),
            ("model is not available", 529),
            ("something went wrong", 502),
            ("unexpected error", 502),
            ("unhandled error", 502),
            ("fatal error", 502),
            ("critical error", 502),
            ("connection to upstream failed", 502),
            ("invalid key", 401),
            ("signature mismatch", 401),
            ("signature does not match", 401),
            ("hmac verification failed", 401),
            ("hmac mismatch", 401),
            ("not on the allowlist", 403),
            ("account not verified", 403),
            ("organization not verified", 403),
            ("access is denied", 403),
            ("permission is denied", 403),
            // The account/region-scoped is-form keeps
            // its 403 beside the new overload needle.
            ("model is not available for your account", 403),
            ("model is not available in your region", 403),
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {message} detail {detail}"
            );
        }
        for (code, want) in [
            ("overdue_invoice", 402u16),
            ("past_due_invoice", 402),
            ("no_funds_remaining", 402),
            ("subscription_ended", 402),
            ("membership_expired", 402),
            ("quota_insufficient", 429),
        ] {
            let body = json!({"error": {"message": "error", "code": code}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {code} detail {detail}"
            );
        }
        // Overflow / dead-candidate forms book the
        // candidate-scoped 400 on both surfaces.
        for message in [
            "exceeds maximum length",
            "maximum length exceeded",
            "exceeded context",
            "exceeds the context",
            "input exceeds the maximum",
            "route not found",
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                400,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::candidate_scoped_verdict_status(400, &detail),
                Some(400),
                "candidate {message} detail {detail}"
            );
        }
        // The account sentences skip siblings as
        // their canonical twins do, including the
        // billing states that booked 402 without a
        // clear-account verdict.
        for message in [
            "overdue invoice",
            "no funds",
            "empty wallet",
            "subscription ended",
            "membership expired",
            "insufficient balance",
            "balance too low",
            "credits depleted",
            "insufficient funds",
            "balance depleted",
            "balance exhausted",
            "credits exhausted",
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
            "free credits exhausted",
        ] {
            assert!(super::is_clear_account_wording(message), "clear {message}");
        }
        // Parameter complaints and bare-word prose
        // stay the client's / unjudged.
        assert_eq!(
            super::pre_stream_effective_status(400, "invalid model parameter"),
            400
        );
        assert_eq!(
            super::pre_stream_effective_status(400, "forbidden characters in the prompt"),
            400
        );
    }

    #[test]
    fn note_err_envelope_and_wait_wave130() {
        // Wave 130 batch A: the note/err/
        // error_string/msg_text message fields and
        // the status_text/statusText sentence were
        // missed by every container/field list
        // beside hint/text, so their verdict read
        // generic in-stream and the detail
        // raw-dumped JSON; the envelope wrapper was
        // missed beside output/meta; the error-id/
        // key/state and slug typed fields stated no
        // verdict beside error_code. The bare
        // throttle/sleep/pause wait fields, the
        // x-rate-limit-reset / next-available /
        // unlocks-at epoch fields, and
        // a wait nested under a headers object
        // paced nothing beside their twins.
        for body in [
            json!({"error": {"note": "quota exceeded"}}),
            json!({"error": {"err": "quota exceeded"}}),
            json!({"error": {"error_string": "quota exceeded"}}),
            json!({"error": {"msg_text": "quota exceeded"}}),
            json!({"error": {"statusText": "quota exceeded"}}),
            json!({"error": {"status_text": "quota exceeded"}}),
            json!({"envelope": {"error": {"message": "quota exceeded"}}}),
            json!({"error": {"error_id": "quota_exceeded", "message": "error"}}),
            json!({"error": {"error_key": "quota_exceeded", "message": "error"}}),
            json!({"error": {"error_state": "quota_exceeded", "message": "error"}}),
            json!({"error": {"state": "quota_exceeded", "message": "error"}}),
            json!({"error": {"slug": "quota_exceeded", "message": "error"}}),
            json!({"error": {"note": "invalid api key"}}),
        ] {
            let want = if body.to_string().contains("invalid") {
                401
            } else {
                429
            };
            assert_eq!(in_stream_error_status(&body).0, want, "in-stream {body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        for body in [
            json!({"error": {"message": "slow", "throttle": 90}}),
            json!({"error": {"message": "slow", "sleep": 90}}),
            json!({"error": {"message": "slow", "sleep_for": 90}}),
            json!({"error": {"message": "slow", "pause": 90}}),
            json!({"error": {"message": "slow", "headers": {"retry-after": 90}}}),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
        const NOW: u64 = 1_800_000_000;
        for body in [
            json!({"error": {"message": "slow", "x-rate-limit-reset": NOW + 90}}),
            json!({"error": {"message": "slow", "next_available": NOW + 90}}),
            json!({"error": {"message": "slow", "unlocks_at": NOW + 90}}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, NOW),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
    }

    #[test]
    fn scrub_card_labels_wave130() {
        // Wave 130 batch A: the cvv/cvc, card-
        // number/credit-card, iban/ssn, and
        // 2fa/totp-code labels leaked whole beside
        // security code / verification code / otp,
        // in colon, is, equals, and quoted forms
        // alike, with cvv/cvc under the short-code
        // floor so cvv-is-incorrect prose stays
        // intact.
        let tail = "q8mNvK2xR7tYwZ4p";
        for label in [
            "cvv",
            "cvc",
            "card number",
            "card_number",
            "credit card",
            "credit-card",
            "credit_card",
            "iban",
            "ssn",
            "2fa code",
            "2fa_code",
            "totp code",
            "totp_code",
        ] {
            for input in [
                format!("error {label}: {tail} end"),
                format!("error {label} is {tail} end"),
                format!("error {label}={tail} end"),
                format!("error \"{label}\": \"{tail}\" end"),
            ] {
                let scrubbed = scrub_upstream_error_message(&input);
                assert!(!scrubbed.contains(tail), "{input} -> {scrubbed}");
            }
        }
        // A 3-digit card code is the credential.
        assert_eq!(
            scrub_upstream_error_message("error cvv: 123 end"),
            "error cvv: [redacted] end"
        );
        assert_eq!(
            scrub_upstream_error_message("error \"cvv\": \"123\" end"),
            "error \"cvv\": \"[redacted]\" end"
        );
        for prose in ["cvv is incorrect", "cvc is invalid"] {
            assert_eq!(scrub_upstream_error_message(prose), prose, "{prose}");
        }
    }

    #[test]
    fn balance_due_low_balance_and_friends_wave131() {
        // Wave 131 batch A: the balance/amount-due,
        // subscription/plan/membership/trial
        // is-inactive/is-expired, balance/credits/
        // funds low and running-low, credits-left/
        // remaining-credits zero, payment-is-
        // required, wallet-depleted, and balance-
        // has-been-depleted account states beside
        // outstanding balance / subscription
        // cancelled / plan expired / balance too
        // low / credits remaining is zero /
        // payment required, the exceeded-your/the-
        // quota and over-(your-)quota forms
        // (in-stream booked them 429 by its quota
        // message arm; the detail twin stopped
        // terminal beside quota exceeded), the
        // quota-has-been-reached and
        // limit-reached-for-today forms, the
        // exceeded-your/the-limit pacing forms,
        // the currently/cluster/node/instance/host/
        // api/proxy/gpu-overloaded forms
        // (in-stream 529, pre-stream terminal
        // beside engine/worker/backend overloaded)
        // and workers-unavailable / gpu-busy, the
        // socket/connection-closed, connect-to-
        // upstream, upstream-response, and
        // server-encountered transient sentences,
        // the auth-required / expired-credentials /
        // key-token-not-valid / is-expired auth
        // forms, and the access-not-allowed /
        // requires-permission /
        // not-enabled-on-your-account permission
        // forms stated no verdict or the wrong one
        // beside their twins, so a 400 envelope
        // stopped terminal, no key rotated or
        // cooled, and siblings re-burned the
        // account. The balance-is-zero /
        // insufficient-credit-balance /
        // organization-deactivated /
        // workspace-suspended states already booked
        // 402 as billing wording but stated no
        // clear-account verdict, so the sibling
        // skip never engaged. Each shape proven
        // failing pre-fix by differential probe
        // (400 terminal / generic 502 / clear=false).
        for (message, want) in [
            ("balance due", 402u16),
            ("amount due", 402),
            ("balance is due", 402),
            ("amount is due", 402),
            ("subscription is inactive", 402),
            ("subscription inactive", 402),
            ("plan is expired", 402),
            ("plan has expired", 402),
            ("membership is expired", 402),
            ("trial is expired", 402),
            ("balance is low", 402),
            ("credits are low", 402),
            ("funds are low", 402),
            ("balance running low", 402),
            ("credits running low", 402),
            ("low credits", 402),
            ("low funds", 402),
            ("funds low", 402),
            ("credits left is zero", 402),
            ("remaining credits is zero", 402),
            ("payment is required", 402),
            ("wallet is depleted", 402),
            ("balance has been depleted", 402),
            ("exceeded your quota", 429),
            ("exceeded the quota", 429),
            ("over quota", 429),
            ("over your quota", 429),
            ("quota has been reached", 429),
            ("limit reached for today", 429),
            ("limit reached today", 429),
            ("exceeded your limit", 429),
            ("exceeded the limit", 429),
            ("over your limit", 429),
            ("limit has been exceeded", 429),
            ("limit is exceeded", 429),
            ("currently overloaded", 529),
            ("cluster overloaded", 529),
            ("node overloaded", 529),
            ("instance overloaded", 529),
            ("host overloaded", 529),
            ("api overloaded", 529),
            ("proxy overloaded", 529),
            ("gpu overloaded", 529),
            ("workers unavailable", 529),
            ("workers are unavailable", 529),
            ("gpu busy", 529),
            ("gpu is busy", 529),
            ("socket closed", 502),
            ("connection was closed", 502),
            ("failed to connect to upstream", 502),
            ("could not connect to upstream", 502),
            ("unable to connect to upstream", 502),
            ("cannot connect to upstream", 502),
            ("empty response from upstream", 502),
            ("invalid response from upstream", 502),
            ("malformed response from upstream", 502),
            ("empty upstream response", 502),
            ("invalid upstream response", 502),
            ("malformed upstream response", 502),
            ("server encountered an error", 502),
            ("internal error occurred", 502),
            ("auth required", 401),
            ("auth is required", 401),
            ("expired credentials", 401),
            ("credentials are expired", 401),
            ("key not valid", 401),
            ("token not valid", 401),
            ("key is not valid", 401),
            ("token is not valid", 401),
            ("api key is expired", 401),
            ("token is expired", 401),
            ("key is expired", 401),
            ("invalid auth", 401),
            ("access not allowed", 403),
            ("access is not allowed", 403),
            ("requires permission", 403),
            ("permission is required", 403),
            ("not enabled on your account", 403),
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {message} detail {detail}"
            );
        }
        for (code, want) in [
            ("balance_due", 402u16),
            ("amount_due", 402),
            ("subscription_inactive", 402),
            ("balance_low", 402),
            ("low_balance", 402),
            ("over_quota", 429),
            ("limit_reached_for_today", 429),
            ("workers_unavailable", 529),
            ("gpu_busy", 529),
            ("socket_closed", 502),
            ("auth_required", 401),
            ("expired_credentials", 401),
            ("key_not_valid", 401),
            ("access_not_allowed", 403),
        ] {
            let body = json!({"error": {"message": "error", "code": code}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {code} detail {detail}"
            );
        }
        // Overflow / dead-candidate forms book the
        // candidate-scoped 400 on both surfaces.
        for message in [
            "input length exceeds",
            "exceeds the maximum context",
            "exceeds maximum context",
            "maximum context exceeded",
            "length exceeds maximum",
            "context is too long",
            "model unknown",
            "model is unknown",
            "model name invalid",
            "model name is invalid",
            "model is not enabled",
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                400,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::candidate_scoped_verdict_status(400, &detail),
                Some(400),
                "candidate {message} detail {detail}"
            );
        }
        // The account sentences skip siblings as
        // their canonical twins do, including the
        // billing states that booked 402 without a
        // clear-account verdict.
        for message in [
            "balance due",
            "amount due",
            "subscription is inactive",
            "plan is expired",
            "balance is low",
            "credits are low",
            "payment is required",
            "wallet is depleted",
            "account balance is zero",
            "balance is zero",
            "wallet balance is zero",
            "insufficient credit balance",
            "organization deactivated",
            "workspace suspended",
        ] {
            assert!(super::is_clear_account_wording(message), "clear {message}");
        }
        // Parameter complaints and bare-word prose
        // stay the client's / unjudged, and the
        // settled model-not-enabled dead-candidate
        // verdict stands.
        assert_eq!(
            super::pre_stream_effective_status(400, "invalid model parameter"),
            400
        );
        assert_eq!(
            super::pre_stream_effective_status(400, "forbidden characters in the prompt"),
            400
        );
        assert_eq!(
            super::candidate_scoped_verdict_status(400, "model not enabled"),
            Some(400)
        );
    }

    #[test]
    fn desc_content_classification_and_wait_wave131() {
        // Wave 131 batch A: the desc/content/value/
        // label/debug_message/detail_text/
        // text_message message fields were missed
        // by every container/field list beside
        // description/info/title/summary, so their
        // verdict read generic in-stream and the
        // detail raw-dumped JSON, and the
        // classification/subtype/sub_code typed
        // fields stated no verdict beside kind/
        // category. The resets-after and
        // unlock-after/in seconds fields and the
        // unblocks-at instant paced nothing beside
        // reset_after / unlocks_at.
        for body in [
            json!({"error": {"desc": "quota exceeded"}}),
            json!({"error": {"content": "quota exceeded"}}),
            json!({"error": {"value": "quota exceeded"}}),
            json!({"error": {"label": "quota exceeded"}}),
            json!({"error": {"debug_message": "quota exceeded"}}),
            json!({"error": {"detail_text": "quota exceeded"}}),
            json!({"error": {"text_message": "quota exceeded"}}),
            json!({"error": {"classification": "quota_exceeded", "message": "error"}}),
            json!({"error": {"subtype": "quota_exceeded", "message": "error"}}),
            json!({"error": {"sub_code": "quota_exceeded", "message": "error"}}),
            json!({"error": {"subCode": "quota_exceeded", "message": "error"}}),
            json!({"error": {"desc": "invalid api key"}}),
        ] {
            let want = if body.to_string().contains("invalid") {
                401
            } else {
                429
            };
            assert_eq!(in_stream_error_status(&body).0, want, "in-stream {body}");
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {body} detail {detail}"
            );
            assert!(!detail.starts_with('{'), "{body} detail {detail}");
        }
        for body in [
            json!({"error": {"message": "slow", "resets_after": 90}}),
            json!({"error": {"message": "slow", "resetsAfter": 90}}),
            json!({"error": {"message": "slow", "resets_after_seconds": 90}}),
            json!({"error": {"message": "slow", "unlock_after": 90}}),
            json!({"error": {"message": "slow", "unlock_in": 90}}),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
        const NOW: u64 = 1_800_000_000;
        for body in [
            json!({"error": {"message": "slow", "unblocks_at": NOW + 90}}),
            json!({"error": {"message": "slow", "unblocksAt": NOW + 90}}),
        ] {
            assert_eq!(
                super::body_stated_wait_at(&body, NOW),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
    }

    #[test]
    fn scrub_password_hash_labels_wave131() {
        // Wave 131 batch A: the password-hash/
        // digest, otp-code, bare 2fa,
        // authenticator-code, security/secret-
        // answer, and recovery/backup-key labels
        // leaked whole beside password_hash / otp
        // code / 2fa code / verification code, in
        // colon, is, equals, and quoted forms
        // alike, with bare 2fa under the short-code
        // floor so 2fa-is-incorrect prose stays
        // intact.
        let tail = "q8mNvK2xR7tYwZ4p";
        for label in [
            "password hash",
            "password digest",
            "otp_code",
            "otp-code",
            "2fa",
            "authenticator code",
            "authenticator_code",
            "security answer",
            "security_answer",
            "secret answer",
            "secret_answer",
            "recovery key",
            "recovery_key",
            "backup key",
            "backup_key",
        ] {
            for input in [
                format!("error {label}: {tail} end"),
                format!("error {label} is {tail} end"),
                format!("error {label}={tail} end"),
                format!("error \"{label}\": \"{tail}\" end"),
            ] {
                let scrubbed = scrub_upstream_error_message(&input);
                assert!(!scrubbed.contains(tail), "{input} -> {scrubbed}");
            }
        }
        // A 6-digit 2fa code is the credential.
        assert_eq!(
            scrub_upstream_error_message("error 2fa: 123456 end"),
            "error 2fa: [redacted] end"
        );
        for prose in ["2fa is incorrect", "totp is incorrect"] {
            assert_eq!(scrub_upstream_error_message(prose), prose, "{prose}");
        }
    }

    #[test]
    fn charge_failed_has_been_cancelled_and_friends_wave132() {
        // Wave 132 batch A: the charge-failed/
        // declined, payment-was/has-failed/
        // declined, card-has-been-declined, and
        // billing-failed account states beside
        // payment failed / card declined, the
        // account-has-been-closed/terminated/
        // locked, account-is-terminated,
        // organization/workspace-closed/
        // terminated, subscription/plan/
        // membership/trial-has-been-cancelled,
        // plan-has-ended, subscription/plan-is-
        // cancelled/ended, and plan/membership/
        // trial-is-inactive states beside account
        // closed / subscription cancelled / plan
        // inactive, the quota-is/has-been-
        // depleted and quota-was-reached forms
        // (in-stream booked them 429 by its quota
        // message arm, the detail twin stopped
        // terminal beside quota depleted), the
        // rate-limit-has-been-reached/hit and
        // limit-has-been-reached/was-exceeded/
        // was-reached pacing forms beside limit
        // has been exceeded, the backend/worker/
        // node/cluster/host/api/proxy-is-busy
        // forms beside engine is busy / backend
        // busy, the error-connecting-to and
        // failed/unable/could-not/cannot-reach
        // transient sentences (in-stream 502,
        // pre-stream terminal beside failed to
        // connect to upstream), the missing-
        // bearer and authorization/auth-header
        // missing/invalid auth forms beside
        // bearer token missing / missing
        // authorization, and the permissions-
        // denied and permission/access-was/has-
        // been-denied permission forms beside
        // permission denied stated no verdict or
        // the wrong one beside their twins, so a
        // 400 envelope stopped terminal, no key
        // rotated or cooled, and siblings
        // re-burned the account. The account/
        // workspace/organization-has-been-
        // suspended/disabled/deactivated/banned/
        // blocked and workspace-deactivated
        // states already booked 402 as billing
        // wording but stated no clear-account
        // verdict, so the sibling skip never
        // engaged. Each shape proven failing
        // pre-fix by differential probe (400
        // terminal / generic 502 / clear=false).
        for (message, want) in [
            ("charge failed", 402u16),
            ("charge declined", 402),
            ("charge was declined", 402),
            ("payment was declined", 402),
            ("payment has been declined", 402),
            ("payment was failed", 402),
            ("payment has failed", 402),
            ("card has been declined", 402),
            ("billing failed", 402),
            ("billing has failed", 402),
            ("account has been closed", 402),
            ("account has been terminated", 402),
            ("account has been locked", 402),
            ("account is terminated", 402),
            ("organization closed", 402),
            ("organization terminated", 402),
            ("workspace closed", 402),
            ("workspace terminated", 402),
            ("subscription has been cancelled", 402),
            ("subscription has been canceled", 402),
            ("plan has been cancelled", 402),
            ("plan has been canceled", 402),
            ("membership has been cancelled", 402),
            ("trial has been cancelled", 402),
            ("plan has ended", 402),
            ("subscription is cancelled", 402),
            ("subscription is canceled", 402),
            ("subscription is ended", 402),
            ("plan is cancelled", 402),
            ("plan is ended", 402),
            ("plan is inactive", 402),
            ("membership is inactive", 402),
            ("trial is inactive", 402),
            ("quota is depleted", 429),
            ("quota has been depleted", 429),
            ("quota was reached", 429),
            ("rate limit has been reached", 429),
            ("rate limit has been hit", 429),
            ("limit has been reached", 429),
            ("limit was exceeded", 429),
            ("limit was reached", 429),
            ("backend is busy", 529),
            ("worker is busy", 529),
            ("node is busy", 529),
            ("cluster is busy", 529),
            ("host is busy", 529),
            ("api is busy", 529),
            ("proxy is busy", 529),
            ("error connecting to upstream", 502),
            ("error connecting to server", 502),
            ("error connecting to provider", 502),
            ("failed to reach upstream", 502),
            ("failed to reach server", 502),
            ("failed to reach provider", 502),
            ("unable to reach upstream", 502),
            ("could not reach upstream", 502),
            ("cannot reach upstream", 502),
            ("connection to server failed", 502),
            ("missing bearer token", 401),
            ("authorization header missing", 401),
            ("authorization header is missing", 401),
            ("authorization header invalid", 401),
            ("auth header missing", 401),
            ("auth header invalid", 401),
            ("missing auth header", 401),
            ("permissions denied", 403),
            ("permission was denied", 403),
            ("access was denied", 403),
            ("access has been denied", 403),
            ("permission has been denied", 403),
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {message} detail {detail}"
            );
        }
        for (code, want) in [
            ("charge_failed", 402u16),
            ("billing_failed", 402),
            ("account_has_been_suspended", 402),
            ("quota_is_exhausted", 429),
            ("quota_is_depleted", 429),
        ] {
            let body = json!({"error": {"message": "error", "code": code}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {code} detail {detail}"
            );
        }
        // Overflow / dead-candidate forms book the
        // candidate-scoped 400 on both surfaces.
        for message in [
            "model is unsupported",
            "no model found",
            "prompt length exceeds",
            "prompt length is too long",
            "input length is too long",
            "context length is too long",
            "context length too long",
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                400,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::candidate_scoped_verdict_status(400, &detail),
                Some(400),
                "candidate {message} detail {detail}"
            );
        }
        // The account sentences skip siblings as
        // their canonical twins do, including the
        // billing states that booked 402 without a
        // clear-account verdict.
        for message in [
            "charge failed",
            "billing failed",
            "account has been closed",
            "account has been suspended",
            "account has been disabled",
            "account has been deactivated",
            "account has been banned",
            "account has been blocked",
            "workspace has been suspended",
            "organization has been suspended",
            "workspace deactivated",
            "subscription has been cancelled",
            "plan has ended",
            "plan is inactive",
        ] {
            assert!(super::is_clear_account_wording(message), "clear {message}");
        }
        // Parameter complaints and bare-word prose
        // stay the client's / unjudged.
        assert_eq!(
            super::pre_stream_effective_status(400, "invalid model parameter"),
            400
        );
        assert_eq!(
            super::pre_stream_effective_status(400, "billing address is invalid"),
            400
        );
        assert_eq!(
            super::pre_stream_effective_status(400, "charge parameter is invalid"),
            400
        );
    }

    #[test]
    fn reset_after_wait_wave132() {
        // Wave 132 batch A: the reset-after
        // seconds fields (the Discord
        // x-ratelimit-reset-after spelling and
        // its rate-limit twins) and the
        // unlock-after-seconds / unlocks-in /
        // unblock-after / unblocks-in seconds
        // fields paced nothing beside
        // resets_after / unlock_in.
        for body in [
            json!({"error": {"message": "slow", "x-ratelimit-reset-after": 90}}),
            json!({"error": {"message": "slow", "x-rate-limit-reset-after": 90}}),
            json!({"error": {"message": "slow", "ratelimit-reset-after": 90}}),
            json!({"error": {"message": "slow", "rate-limit-reset-after": 90}}),
            json!({"error": {"message": "slow", "unlock_after_seconds": 90}}),
            json!({"error": {"message": "slow", "unlocks_in": 90}}),
            json!({"error": {"message": "slow", "unblock_after": 90}}),
            json!({"error": {"message": "slow", "unblocks_in": 90}}),
        ] {
            assert_eq!(
                super::body_stated_wait(&body),
                Some(Duration::from_secs(90)),
                "{body}"
            );
        }
    }

    #[test]
    fn scrub_account_number_labels_wave132() {
        // Wave 132 batch A: the account/routing/
        // passport-number, bank-account, sort-
        // code, and tax/national-id labels leaked
        // whole beside iban / ssn / card number,
        // in colon, is, equals, and quoted forms
        // alike.
        let tail = "q8mNvK2xR7tYwZ4p";
        for label in [
            "account number",
            "account_number",
            "routing number",
            "routing_number",
            "passport number",
            "passport_number",
            "bank account",
            "bank_account",
            "sort code",
            "sort_code",
            "tax id",
            "tax_id",
            "national id",
            "national_id",
        ] {
            for input in [
                format!("error {label}: {tail} end"),
                format!("error {label} is {tail} end"),
                format!("error {label}={tail} end"),
                format!("error \"{label}\": \"{tail}\" end"),
            ] {
                let scrubbed = scrub_upstream_error_message(&input);
                assert!(!scrubbed.contains(tail), "{input} -> {scrubbed}");
            }
        }
        for prose in ["account number is invalid", "tax id is invalid"] {
            assert_eq!(scrub_upstream_error_message(prose), prose, "{prose}");
        }
    }

    #[test]
    fn low_account_balance_is_suspended_and_friends_wave133() {
        // Wave 133 batch A: the low-account-
        // balance / credits-low, credits/funds/
        // balance-have-been-depleted/exhausted,
        // payment-method/charge-has-been-
        // declined, invoice-has-not-been-paid,
        // balance-outstanding, credit-
        // insufficient, budget-has-been/is/was-
        // exceeded, suspended-due-to-non-
        // payment, account/organization/
        // workspace/user/project/billing-is-
        // suspended/disabled/deactivated/
        // banned/blocked/closed/locked,
        // user-has-been-suspended/disabled/
        // deactivated/banned/blocked/locked,
        // plan/membership/trial/account-is-not-
        // active, membership/trial-not-active,
        // user-is-inactive, and subscription/
        // trial/plan-has-been-expired account
        // states beside low balance / credits
        // depleted / payment declined / unpaid
        // invoice / outstanding balance /
        // insufficient credit / budget exceeded
        // / account suspended / user suspended
        // / subscription not active / trial
        // expired, the exceeded-quota (in-stream
        // 429, pre-stream terminal beside
        // exceeded your quota), quota-is-
        // reached/hit, rate-limits-reached,
        // allowance-has-been-depleted, usage-
        // cap-is/has-been-reached, usage-limits-
        // exceeded, and quota-remaining-zero
        // quota forms, the requests-limit-
        // exceeded/reached, limits-exceeded/
        // reached, limit-is-reached/hit, limit-
        // hit, exceeded-limit, and hit/reached-
        // the/your-limit pacing forms, the
        // instance-is-busy and instance/host/
        // api-busy overload forms, the network-
        // is-unreachable/down, resolve-host,
        // name-resolution-error, upstream/
        // provider-request-failed/error
        // transient sentences (in-stream 502,
        // pre-stream
        // terminal), the invalid-apikey /
        // apikey-invalid / invalid-api_key,
        // api-key-is-required (the detail scrub
        // states it "api key is [redacted]"),
        // auth/access-token-required,
        // credentials-required, login-is-
        // required, sign-in/signin-required,
        // and not-authorised auth forms, and
        // the request/action-forbidden, is-
        // forbidden, permissions-are-required,
        // not-permitted, request-not-allowed,
        // and ip-blocked/banned permission
        // forms stated no verdict or the wrong
        // one beside their twins, so a 400
        // envelope stopped terminal, no key
        // rotated or cooled, and siblings
        // re-burned the account. The balance-
        // is-insufficient, credit-depleted,
        // organization/workspace-is-suspended,
        // user-deactivated/suspended/banned,
        // account-not-active, card/payment-
        // has-been-
        // declined, account-is-suspended/
        // banned/blocked, project-has-been-
        // suspended, billing-account-is-
        // suspended, user/organization/
        // workspace-inactive, and allowance-
        // has-been-depleted states already
        // booked 402/429 but stated no clear-
        // account verdict, so the sibling skip
        // never engaged. A typed
        // unsupported_model / invalid_model
        // code beside a generic "error" message
        // stated the phantom transient phrase
        // "model error" across the vocabulary/
        // message join, defeating the dead-
        // model-only verdict in-stream (generic
        // 502) where pre-stream books the
        // candidate 400. Each shape proven
        // failing pre-fix by differential probe
        // (400 terminal / generic 502 /
        // clear=false).
        for (message, want) in [
            ("low account balance", 402u16),
            ("credits low", 402),
            ("credits have been depleted", 402),
            ("credits have been exhausted", 402),
            ("funds have been depleted", 402),
            ("funds have been exhausted", 402),
            ("balance has been exhausted", 402),
            ("payment method has been declined", 402),
            ("charge has been declined", 402),
            ("invoice has not been paid", 402),
            ("balance outstanding", 402),
            ("credit insufficient", 402),
            ("credit is insufficient", 402),
            ("credits are insufficient", 402),
            ("no credit remaining", 402),
            ("budget has been exceeded", 402),
            ("budget is exceeded", 402),
            ("budget was exceeded", 402),
            ("suspended due to non-payment", 402),
            ("suspended due to nonpayment", 402),
            ("account is deactivated", 402),
            ("account is disabled", 402),
            ("organization is disabled", 402),
            ("organization is deactivated", 402),
            ("organization is blocked", 402),
            ("workspace is disabled", 402),
            ("workspace is deactivated", 402),
            ("workspace is banned", 402),
            ("workspace is blocked", 402),
            ("workspace is closed", 402),
            ("user is deactivated", 402),
            ("user is suspended", 402),
            ("user is disabled", 402),
            ("user is blocked", 402),
            ("user is locked", 402),
            ("user has been deactivated", 402),
            ("user has been banned", 402),
            ("user has been disabled", 402),
            ("user has been blocked", 402),
            ("user has been locked", 402),
            ("user has been suspended", 402),
            ("project is suspended", 402),
            ("project is deactivated", 402),
            ("billing is suspended", 402),
            ("billing is disabled", 402),
            ("account is not active", 402),
            ("plan is not active", 402),
            ("membership is not active", 402),
            ("trial is not active", 402),
            ("membership not active", 402),
            ("trial not active", 402),
            ("user is inactive", 402),
            ("subscription has been expired", 402),
            ("trial has been expired", 402),
            ("plan has been expired", 402),
            ("exceeded quota", 429),
            ("quota is reached", 429),
            ("quota is hit", 429),
            ("rate limits reached", 429),
            ("allowance has been depleted", 429),
            ("usage cap is reached", 429),
            ("usage cap has been reached", 429),
            ("usage limits exceeded", 429),
            ("quota remaining: 0", 429),
            ("requests limit exceeded", 429),
            ("requests limit reached", 429),
            ("limits exceeded", 429),
            ("limits reached", 429),
            ("limit is reached", 429),
            ("limit is hit", 429),
            ("limit hit", 429),
            ("exceeded limit", 429),
            ("hit the limit", 429),
            ("hit your limit", 429),
            ("reached the limit", 429),
            ("reached your limit", 429),
            ("instance is busy", 529),
            ("instance busy", 529),
            ("host busy", 529),
            ("api busy", 529),
            ("network is unreachable", 502),
            ("network is down", 502),
            ("network down", 502),
            ("failed to resolve host", 502),
            ("failed to resolve hostname", 502),
            ("could not resolve host", 502),
            ("cannot resolve host", 502),
            ("name resolution error", 502),
            ("upstream request failed", 502),
            ("provider request failed", 502),
            ("request to upstream failed", 502),
            ("upstream request error", 502),
            ("provider request error", 502),
            ("invalid apikey", 401),
            ("apikey invalid", 401),
            ("apikey is invalid", 401),
            ("invalid api_key", 401),
            ("api key is required", 401),
            ("auth token required", 401),
            ("access token required", 401),
            ("credentials required", 401),
            ("login is required", 401),
            ("sign-in required", 401),
            ("signin required", 401),
            ("not authorised", 401),
            ("request forbidden", 403),
            ("action forbidden", 403),
            ("request is forbidden", 403),
            ("action is forbidden", 403),
            ("operation is forbidden", 403),
            ("access is forbidden", 403),
            ("permissions are required", 403),
            ("action not permitted", 403),
            ("operation not permitted", 403),
            ("request not permitted", 403),
            ("access not permitted", 403),
            ("request not allowed", 403),
            ("ip is blocked", 403),
            ("ip has been blocked", 403),
            ("ip address has been blocked", 403),
            ("ip is banned", 403),
            ("ip banned", 403),
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {message} detail {detail}"
            );
        }
        for (code, want) in [
            ("low_account_balance", 402u16),
            ("credits_have_been_depleted", 402),
            ("billing_is_suspended", 402),
            ("account_is_suspended", 402),
            ("user_is_suspended", 402),
            ("usage_cap_reached", 429),
            ("exceeded_quota", 429),
            ("limits_exceeded", 429),
            ("invalid_apikey", 401),
            ("not_authorised", 401),
            ("request_not_allowed", 403),
        ] {
            let body = json!({"error": {"message": "error", "code": code}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {code} detail {detail}"
            );
        }
        // Overflow / dead-candidate forms book the
        // candidate-scoped 400 on both surfaces,
        // including a typed dead-model code beside
        // a generic "error" message (no phantom
        // "model error" transient phrase across
        // the vocabulary/message join).
        for message in [
            "model has been retired",
            "model is retired",
            "model has been discontinued",
            "model is discontinued",
            "model is no longer available",
            "model no longer supported",
            "model is no longer supported",
            "deployment is not found",
            "endpoint is not found",
            "messages too long",
            "messages are too long",
            "message is too long",
            "exceeds the maximum length",
            "exceeds max length",
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                400,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::candidate_scoped_verdict_status(400, &detail),
                Some(400),
                "candidate {message} detail {detail}"
            );
        }
        for code in ["unsupported_model", "invalid_model", "unknown_model"] {
            let body = json!({"error": {"message": "error", "code": code}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                400,
                "in-stream {code} beside generic error"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::candidate_scoped_verdict_status(400, &detail),
                Some(400),
                "candidate {code} detail {detail}"
            );
        }
        // The account sentences skip siblings as
        // their canonical twins do, including the
        // billing states that booked 402 without a
        // clear-account verdict.
        for message in [
            "low account balance",
            "credits have been depleted",
            "billing is suspended",
            "account is deactivated",
            "user is suspended",
            "user has been banned",
            "account is not active",
            "balance is insufficient",
            "account balance is too low",
            "credit depleted",
            "credit card has been declined",
            "organization is suspended",
            "workspace is suspended",
            "user deactivated",
            "user suspended",
            "user banned",
            "account not active",
            "account balance insufficient",
            "card has been declined",
            "payment has been declined",
            "account is suspended",
            "account is banned",
            "account is blocked",
            "organization is banned",
            "project has been suspended",
            "project deactivated",
            "billing account is suspended",
            "user inactive",
            "organization inactive",
            "workspace inactive",
            "allowance has been depleted",
        ] {
            assert!(super::is_clear_account_wording(message), "clear {message}");
        }
        // Parameter complaints and bare-word prose
        // stay the client's / unjudged.
        assert_eq!(
            super::pre_stream_effective_status(400, "invalid model parameter"),
            400
        );
        assert_eq!(
            super::pre_stream_effective_status(400, "limit parameter is invalid"),
            400
        );
        assert_eq!(
            super::pre_stream_effective_status(400, "billing address is invalid"),
            400
        );
    }

    #[test]
    fn scrub_license_birth_wallet_labels_wave133() {
        // Wave 133 batch A: the driver-license,
        // license-number, social-security-
        // number, date-of-birth, iban-number,
        // swift-code, wallet-address, and
        // recovery-phrase labels beside ssn /
        // iban / seed phrase leaked whole, in
        // colon, is, equals, and quoted forms
        // alike.
        let tail = "q8mNvK2xR7tYwZ4p";
        for label in [
            "driver license",
            "drivers license",
            "license number",
            "social security number",
            "social_security_number",
            "date of birth",
            "birth date",
            "dob",
            "iban number",
            "swift code",
            "wallet address",
            "recovery phrase",
        ] {
            for input in [
                format!("error {label}: {tail} end"),
                format!("error {label} is {tail} end"),
                format!("error {label}={tail} end"),
                format!("error \"{label}\": \"{tail}\" end"),
            ] {
                let scrubbed = scrub_upstream_error_message(&input);
                assert!(!scrubbed.contains(tail), "{input} -> {scrubbed}");
            }
        }
        for prose in ["date of birth is invalid", "license number is invalid"] {
            assert_eq!(scrub_upstream_error_message(prose), prose, "{prose}");
        }
    }

    #[test]
    fn account_has_expired_was_suspended_and_friends_wave134() {
        // Wave 134 batch A: the account-has-
        // expired, organization/workspace/user/
        // project-has-been-terminated, billing-
        // has-been-suspended/disabled, account-
        // was-suspended/disabled/banned/blocked/
        // closed/locked/deactivated/terminated,
        // organization/workspace/user-was-
        // suspended, user-was-banned,
        // subscription/plan/trial/membership-
        // was-cancelled/canceled, payment-
        // method-is/was-declined, card-is-
        // declined, invoice-is-past-due, bill-
        // is-overdue/unpaid, balance-is-running-
        // low, funds-running-low, credits-are-
        // zero, wallet-has-been-depleted,
        // balance-is-negative, amount-is-
        // overdue, subscription/account-is-past-
        // due, trial-is-over, and trial/
        // subscription-period-ended account
        // states beside subscription has
        // expired / account has been terminated
        // / billing is suspended / account
        // suspended / subscription cancelled /
        // payment method declined / card
        // declined / invoice overdue / balance
        // running low / credits zero / wallet
        // depleted / negative balance / amount
        // due / account past due / trial ended,
        // the quota-cap-reached (in-stream 429,
        // pre-stream terminal beside usage cap
        // reached) and exceeding-your/the-quota
        // quota forms, the limit-was-hit,
        // limit-has-been-hit, hitting-the-limit,
        // exceeding-the-limit, and over-the-
        // limit pacing forms, the system-under-
        // load and too-much-traffic overload
        // forms, the service-is-unavailable,
        // server/system/api-is-down, stream-
        // disconnected, connection-error,
        // failed-to-establish-connection,
        // unable/could-not/cannot-connect,
        // server-closed-the-connection, no-
        // response-from-upstream, and upstream/
        // server-did-not-respond transient
        // sentences (in-stream 502, pre-stream
        // terminal), the api-key/key/token-was-
        // revoked and expired-key auth forms,
        // and the does/do-not-have-access, not-
        // available-in-this-region, ip-address-
        // is-blocked/banned, email-is-not-
        // verified, verification-is-required,
        // requires-verification, permissions-
        // required, and account-is-not-verified
        // permission forms stated no verdict or
        // the wrong one beside their twins, so
        // a 400 envelope stopped terminal, no
        // key rotated or cooled, and siblings
        // re-burned the account. The charge-
        // was-declined, invoice-is-overdue, and
        // payment-is-overdue states already
        // booked 402 but stated no clear-
        // account verdict, so the sibling skip
        // never engaged. Each shape proven
        // failing pre-fix by differential probe
        // (400 terminal / generic 502 /
        // clear=false).
        for (message, want) in [
            ("account has expired", 402u16),
            ("organization has been terminated", 402),
            ("workspace has been terminated", 402),
            ("user has been terminated", 402),
            ("project has been terminated", 402),
            ("billing has been suspended", 402),
            ("billing has been disabled", 402),
            ("account was suspended", 402),
            ("account was disabled", 402),
            ("account was banned", 402),
            ("account was blocked", 402),
            ("account was closed", 402),
            ("account was locked", 402),
            ("account was deactivated", 402),
            ("account was terminated", 402),
            ("organization was suspended", 402),
            ("workspace was suspended", 402),
            ("user was suspended", 402),
            ("user was banned", 402),
            ("subscription was cancelled", 402),
            ("subscription was canceled", 402),
            ("plan was cancelled", 402),
            ("trial was cancelled", 402),
            ("membership was cancelled", 402),
            ("payment method is declined", 402),
            ("payment method was declined", 402),
            ("card is declined", 402),
            ("invoice is past due", 402),
            ("bill is overdue", 402),
            ("bill is unpaid", 402),
            ("balance is running low", 402),
            ("funds running low", 402),
            ("credits are zero", 402),
            ("wallet has been depleted", 402),
            ("balance is negative", 402),
            ("amount is overdue", 402),
            ("subscription is past due", 402),
            ("account is past due", 402),
            ("trial is over", 402),
            ("trial period ended", 402),
            ("subscription period ended", 402),
            ("quota cap reached", 429),
            ("exceeding your quota", 429),
            ("exceeding the quota", 429),
            ("limit was hit", 429),
            ("limit has been hit", 429),
            ("hitting the limit", 429),
            ("exceeding the limit", 429),
            ("over the limit", 429),
            ("system under load", 529),
            ("too much traffic", 529),
            ("service is unavailable", 502),
            ("server is down", 502),
            ("system is down", 502),
            ("api is down", 502),
            ("stream disconnected", 502),
            ("connection error", 502),
            ("failed to establish connection", 502),
            ("unable to connect", 502),
            ("could not connect", 502),
            ("cannot connect", 502),
            ("server closed the connection", 502),
            ("no response from upstream", 502),
            ("upstream did not respond", 502),
            ("server did not respond", 502),
            ("api key was revoked", 401),
            ("key was revoked", 401),
            ("token was revoked", 401),
            ("expired key", 401),
            ("does not have access", 403),
            ("you do not have access", 403),
            ("not available in this region", 403),
            ("ip address is blocked", 403),
            ("ip address banned", 403),
            ("ip address is banned", 403),
            ("email is not verified", 403),
            ("verification is required", 403),
            ("requires verification", 403),
            ("permissions required", 403),
            ("account is not verified", 403),
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {message} detail {detail}"
            );
        }
        for (code, want) in [
            ("account_has_expired", 402u16),
            ("account_was_suspended", 402),
            ("organization_has_been_terminated", 402),
            ("billing_has_been_suspended", 402),
            ("subscription_was_cancelled", 402),
            ("payment_method_is_declined", 402),
            ("card_is_declined", 402),
            ("invoice_is_past_due", 402),
            ("balance_is_running_low", 402),
            ("credits_are_zero", 402),
            ("wallet_has_been_depleted", 402),
            ("quota_cap_reached", 429),
            ("limit_was_hit", 429),
            ("exceeding_the_limit", 429),
            ("exceeding_your_quota", 429),
            ("over_the_limit", 429),
            ("server_is_down", 502),
            ("stream_disconnected", 502),
            ("api_key_was_revoked", 401),
            ("expired_key", 401),
            ("does_not_have_access", 403),
            ("ip_address_is_blocked", 403),
            ("email_is_not_verified", 403),
            ("verification_is_required", 403),
            ("permissions_required", 403),
        ] {
            let body = json!({"error": {"message": "error", "code": code}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                want,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::pre_stream_effective_status(400, &detail),
                want,
                "pre-stream {code} detail {detail}"
            );
        }
        // Overflow / dead-candidate forms book the
        // candidate-scoped 400 on both surfaces.
        for message in [
            "model has been removed",
            "model was removed",
            "endpoint does not exist",
            "route does not exist",
            "request is too long",
            "conversation is too long",
            "history too long",
            "exceeds the model's context",
            "longer than the maximum context",
            "input tokens exceed",
        ] {
            let body = json!({"error": {"message": message}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                400,
                "in-stream {message}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::candidate_scoped_verdict_status(400, &detail),
                Some(400),
                "candidate {message} detail {detail}"
            );
        }
        for code in [
            "model_has_been_removed",
            "endpoint_does_not_exist",
            "request_is_too_long",
            "conversation_is_too_long",
        ] {
            let body = json!({"error": {"message": "error", "code": code}});
            assert_eq!(
                in_stream_error_status(&body["error"]).0,
                400,
                "in-stream {code}"
            );
            let detail = super::error_detail(&body, 400);
            assert_eq!(
                super::candidate_scoped_verdict_status(400, &detail),
                Some(400),
                "candidate {code} detail {detail}"
            );
        }
        // The account sentences skip siblings as
        // their canonical twins do, including the
        // states that booked 402 without a
        // clear-account verdict.
        for message in [
            "account has expired",
            "organization has been terminated",
            "billing has been suspended",
            "account was suspended",
            "user was banned",
            "subscription was cancelled",
            "payment method is declined",
            "card is declined",
            "invoice is past due",
            "bill is overdue",
            "balance is running low",
            "credits are zero",
            "wallet has been depleted",
            "balance is negative",
            "amount is overdue",
            "account is past due",
            "trial is over",
            "trial period ended",
            "charge was declined",
            "invoice is overdue",
            "payment is overdue",
        ] {
            assert!(super::is_clear_account_wording(message), "clear {message}");
        }
        // Parameter complaints stay the client's.
        assert_eq!(
            super::pre_stream_effective_status(400, "invalid model parameter"),
            400
        );
        assert_eq!(
            super::pre_stream_effective_status(400, "limit parameter is invalid"),
            400
        );
    }

    #[test]
    fn scrub_pin_maiden_expiry_labels_wave134() {
        // Wave 134 batch A: the pin-number,
        // maiden-name, cvv2/cvc2, expiry/
        // expiration-date, card-expiry, seed-
        // words, private-seed, and secret/
        // backup-phrase labels beside pin code
        // / cvv / seed phrase / recovery
        // phrase leaked whole, in colon, is,
        // equals, and quoted forms alike.
        let tail = "q8mNvK2xR7tYwZ4p";
        for label in [
            "pin number",
            "maiden name",
            "mother's maiden name",
            "cvv2",
            "cvc2",
            "expiry date",
            "expiration date",
            "card expiry",
            "seed words",
            "private seed",
            "secret phrase",
            "backup phrase",
        ] {
            for input in [
                format!("error {label}: {tail} end"),
                format!("error {label} is {tail} end"),
                format!("error {label}={tail} end"),
                format!("error \"{label}\": \"{tail}\" end"),
            ] {
                let scrubbed = scrub_upstream_error_message(&input);
                assert!(!scrubbed.contains(tail), "{input} -> {scrubbed}");
            }
        }
        for prose in [
            "pin number is invalid",
            "expiry date is invalid",
            "maiden name is invalid",
        ] {
            assert_eq!(scrub_upstream_error_message(prose), prose, "{prose}");
        }
    }
}
