//! Provider-reported rate limits, observed from upstream response headers.
//!
//! A pure, allocation-light parser: it knows the header dialects spoken by
//! OpenAI / OpenRouter / Groq (generic `x-ratelimit-*`), Anthropic
//! (`anthropic-ratelimit-*`, RFC 3339 reset timestamps), and the standard
//! `Retry-After` hint, and normalizes them into one [`ObservedLimit`].
//!
//! Safety: every derived cooldown is clamped to
//! [`MAX_OBSERVED_COOLDOWN_MS`] (10 minutes), so a malformed or hostile
//! upstream header can never permanently brick a key or a provider. A
//! response whose headers carry nothing recognizable parses to `None` and
//! has zero behavioral impact.

use serde::{Deserialize, Serialize};

/// Hard ceiling for any header-derived cooldown: 10 minutes.
pub const MAX_OBSERVED_COOLDOWN_MS: u64 = 600_000;

/// Rate-limit state reported by an upstream provider on one response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedLimit {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_requests: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_requests: Option<u64>,
    /// Token-window limit (wave 95 batch A), when the
    /// provider states a combined token limit. Anthropic
    /// input/output sub-window limits are not combined
    /// into this figure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_tokens: Option<u64>,
    /// Token-window remaining: the most constrained
    /// stated token window (combined, input, or output),
    /// so an exhausted sub-window reads as 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_tokens: Option<u64>,
    /// Milliseconds until the provider says the request window resets,
    /// derived from its reset header and clamped to
    /// [`MAX_OBSERVED_COOLDOWN_MS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_after_ms: Option<u64>,
    /// Milliseconds until the token window resets: the
    /// longest stated token-window reset, clamped the
    /// same way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_tokens_after_ms: Option<u64>,
    /// Milliseconds from a `Retry-After` header, clamped the same way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    /// True when the stated reset hint exceeded
    /// [`MAX_OBSERVED_COOLDOWN_MS`] and `reset_after_ms` was
    /// clamped down to it: the real reset is at least that far
    /// out, so a countdown to the clamped value would promise a
    /// reset earlier than the provider stated. Omitted when
    /// false (the common case) so existing consumers see the
    /// old shape; `#[serde(default)]` keeps observations
    /// serialized before this field existed readable.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reset_clamped: bool,
    /// [`Self::reset_clamped`] for the token window.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reset_tokens_clamped: bool,
    /// When this observation was taken (Unix epoch milliseconds).
    pub observed_at_ms: u64,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// A limit/remaining count: an integer, or the
/// integral-float spelling (`0.0`) some gateways state
/// (wave 109 batch A: it parsed as no count, so an
/// exhausted window read as window left).
fn parse_count(value: &str) -> Option<u64> {
    if let Ok(parsed) = value.parse::<u64>() {
        return Some(parsed);
    }
    let parsed: f64 = value.parse().ok()?;
    (parsed.is_finite() && parsed >= 0.0 && parsed.fract() == 0.0 && parsed <= u64::MAX as f64)
        .then_some(parsed as u64)
}

impl ObservedLimit {
    /// Age of this observation at `now_ms` (saturating: a clock
    /// reading before `observed_at_ms` reports 0, never wraps).
    pub fn age_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.observed_at_ms)
    }

    /// Milliseconds from `now_ms` until the stated window
    /// reset, when a reset hint was reported. `None` when the
    /// provider stated no reset (unknown, not zero); `Some(0)`
    /// once the stated reset has passed. When
    /// [`Self::reset_clamped`] is set this counts down the
    /// clamped horizon, which is a floor on the real wait —
    /// consumers must not present it as the reset instant.
    pub fn reset_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.reset_after_ms
            .max(self.reset_tokens_after_ms)
            .map(|reset| {
                self.observed_at_ms
                    .saturating_add(reset)
                    .saturating_sub(now_ms)
            })
    }

    /// The cooldown the upstream is asking for, if it stated one:
    /// the longest stated wait wins (wave 94 batch A: a short
    /// positive `Retry-After` suppressed the longer window
    /// reset and reopened the key inside the window).
    /// `Retry-After: 0` ("retry now") likewise must not
    /// suppress a valid reset hint — with `remaining == 0`
    /// the reset is the pacing information. The token
    /// window counts the same as the request window
    /// (wave 95 batch A): the longest stated wait across
    /// both windows and `Retry-After` wins.
    pub fn cooldown_hint_ms(&self) -> Option<u64> {
        self.retry_after_ms
            .max(self.reset_after_ms)
            .max(self.reset_tokens_after_ms)
    }

    /// True when this observation's stated window has passed:
    /// `observed_at_ms + max(reset_after_ms, retry_after_ms)
    /// <= now_ms`. Both hints count — a retry-only observation
    /// used to never expire, advertising `remaining == 0`
    /// forever. An observation with neither hint has no
    /// knowable expiry and never expires by this rule — the
    /// limit/remaining figures are still the latest word until
    /// a newer observation replaces them.
    pub fn is_expired(&self, now_ms: u64) -> bool {
        match (
            self.reset_after_ms,
            self.reset_tokens_after_ms,
            self.retry_after_ms,
        ) {
            (None, None, None) => false,
            (reset, reset_tokens, retry) => {
                let horizon = reset
                    .unwrap_or(0)
                    .max(reset_tokens.unwrap_or(0))
                    .max(retry.unwrap_or(0));
                self.observed_at_ms.saturating_add(horizon) <= now_ms
            }
        }
    }

    /// Parse an `ObservedLimit` from response headers. Header names are
    /// matched case-insensitively. Returns `None` when no recognized header
    /// parses cleanly.
    pub fn from_headers<'a>(
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        now_ms: u64,
    ) -> Option<Self> {
        let mut limit_requests: Option<u64> = None;
        let mut remaining_requests: Option<u64> = None;
        let mut limit_tokens: Option<u64> = None;
        let mut remaining_tokens: Option<u64> = None;
        // Reset / retry-after values are parsed eagerly; a
        // garbage header must not poison a valid duplicate
        // or generic fallback, and duplicate stated waits
        // take the longest (wave 95 batch A: the first
        // parseable value won, so a short duplicate
        // reopened the key inside the longer stated
        // window).
        let mut reset_ms: Option<u64> = None;
        let mut reset_generic_ms: Option<u64> = None;
        let mut reset_tokens_ms: Option<u64> = None;
        let mut retry_ms: Option<u64> = None;

        // Dialect-specific slots first, generic fallbacks second: iterate
        // once, filling the most specific empty slot for each quantity.
        let mut limit_generic = None;
        let mut remaining_generic: Option<u64> = None;

        for (name, value) in headers {
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            match name.to_ascii_lowercase().as_str() {
                "x-ratelimit-limit-requests"
                | "x-rate-limit-limit-requests"
                | "anthropic-ratelimit-requests-limit"
                // Wave 104 batch A: window-first order.
                | "x-ratelimit-requests-limit"
                | "x-rate-limit-requests-limit"
                // Wave 108 batch A: Cerebras-style
                // window-suffixed spellings.
                | "x-ratelimit-limit-requests-day"
                | "x-ratelimit-limit-requests-minute"
                // Wave 118 batch A: no-`x-` windowed
                // spellings and the hour window suffix.
                | "ratelimit-limit-requests"
                | "rate-limit-limit-requests"
                | "x-ratelimit-limit-requests-hour" => {
                    // Most constrained stated limit wins,
                    // like remaining (wave 108 batch A:
                    // input/output token limits state two
                    // windows in one slot).
                    if let Some(parsed) = parse_count(value) {
                        limit_requests =
                            Some(limit_requests.map_or(parsed, |cur| cur.min(parsed)));
                    }
                }
                "x-ratelimit-limit" | "x-rate-limit-limit" | "ratelimit-limit" => {
                    limit_generic = limit_generic.or_else(|| parse_count(value));
                }
                "x-ratelimit-remaining-requests"
                | "x-rate-limit-remaining-requests"
                | "anthropic-ratelimit-requests-remaining"
                | "x-ratelimit-requests-remaining"
                | "x-rate-limit-requests-remaining"
                | "x-ratelimit-remaining-requests-day"
                | "x-ratelimit-remaining-requests-minute"
                | "ratelimit-remaining-requests"
                | "rate-limit-remaining-requests"
                | "x-ratelimit-remaining-requests-hour" => {
                    // Most constrained stated remaining wins
                    // (wave 96 batch A), like the token
                    // windows below: a duplicate `0` beside a
                    // stale positive is an exhausted window,
                    // and first-wins read it as window left.
                    if let Some(parsed) = parse_count(value) {
                        remaining_requests =
                            Some(remaining_requests.map_or(parsed, |cur| cur.min(parsed)));
                    }
                }
                "x-ratelimit-remaining" | "x-rate-limit-remaining" | "ratelimit-remaining" => {
                    if let Some(parsed) = parse_count(value) {
                        remaining_generic =
                            Some(remaining_generic.map_or(parsed, |cur| cur.min(parsed)));
                    }
                }
                "x-ratelimit-limit-tokens"
                | "x-rate-limit-limit-tokens"
                | "anthropic-ratelimit-tokens-limit"
                | "x-ratelimit-tokens-limit"
                | "x-rate-limit-tokens-limit"
                // Wave 108 batch A: Anthropic input/output
                // token limits (remaining/reset already
                // read them) and window-suffixed twins.
                | "anthropic-ratelimit-input-tokens-limit"
                | "anthropic-ratelimit-output-tokens-limit"
                | "x-ratelimit-limit-tokens-minute"
                | "x-ratelimit-limit-tokens-day"
                | "ratelimit-limit-tokens"
                | "rate-limit-limit-tokens"
                | "x-ratelimit-limit-tokens-hour" => {
                    if let Some(parsed) = parse_count(value) {
                        limit_tokens =
                            Some(limit_tokens.map_or(parsed, |cur| cur.min(parsed)));
                    }
                }
                "x-ratelimit-remaining-tokens"
                | "x-rate-limit-remaining-tokens"
                | "anthropic-ratelimit-tokens-remaining"
                | "anthropic-ratelimit-input-tokens-remaining"
                | "anthropic-ratelimit-output-tokens-remaining"
                | "x-ratelimit-tokens-remaining"
                | "x-rate-limit-tokens-remaining"
                | "x-ratelimit-remaining-tokens-minute"
                | "x-ratelimit-remaining-tokens-day"
                | "ratelimit-remaining-tokens"
                | "rate-limit-remaining-tokens"
                | "x-ratelimit-remaining-tokens-hour" => {
                    // Most constrained stated token window.
                    if let Some(parsed) = parse_count(value) {
                        remaining_tokens =
                            Some(remaining_tokens.map_or(parsed, |cur| cur.min(parsed)));
                    }
                }
                "x-ratelimit-reset-requests"
                | "x-rate-limit-reset-requests"
                | "anthropic-ratelimit-requests-reset"
                | "x-ratelimit-requests-reset"
                | "x-rate-limit-requests-reset"
                | "x-ratelimit-reset-after"
                | "ratelimit-reset-after"
                // Wave 103 batch A: hyphenated twin.
                | "x-rate-limit-reset-after"
                // Wave 108 batch A: window-suffixed twins.
                | "x-ratelimit-reset-requests-day"
                | "x-ratelimit-reset-requests-minute"
                | "ratelimit-reset-requests"
                | "rate-limit-reset-requests"
                | "x-ratelimit-reset-requests-hour" => {
                    reset_ms = reset_ms.max(parse_reset_ms(value, now_ms));
                }
                "x-ratelimit-reset" | "x-rate-limit-reset" | "ratelimit-reset" => {
                    reset_generic_ms = reset_generic_ms.max(parse_reset_ms(value, now_ms));
                }
                "x-ratelimit-reset-tokens"
                | "x-rate-limit-reset-tokens"
                | "anthropic-ratelimit-tokens-reset"
                | "x-ratelimit-tokens-reset"
                | "x-rate-limit-tokens-reset"
                | "anthropic-ratelimit-input-tokens-reset"
                | "anthropic-ratelimit-output-tokens-reset"
                | "x-ratelimit-reset-tokens-minute"
                | "x-ratelimit-reset-tokens-day"
                | "ratelimit-reset-tokens"
                | "rate-limit-reset-tokens"
                | "x-ratelimit-reset-tokens-hour" => {
                    reset_tokens_ms = reset_tokens_ms.max(parse_reset_ms(value, now_ms));
                }
                // Wave 103 batch A: the `x-` prefixed
                // spellings state the same wait.
                "retry-after" | "x-retry-after" | "retry-after-seconds"
                | "x-retry-after-seconds" => {
                    retry_ms = retry_ms.max(parse_retry_after_ms(value, now_ms));
                }
                // Millisecond spelling (wave 98 batch A):
                // the same stated wait, longest wins
                // across both spellings.
                "retry-after-ms" | "x-retry-after-ms" => {
                    retry_ms = retry_ms.max(parse_retry_after_ms_value(value, now_ms));
                }
                // Combined standard header (wave 103
                // batch A): `RateLimit: limit=100,
                // remaining=0, reset=45` states the same
                // window as the split spellings; the
                // most constrained remaining and the
                // longest reset win, as everywhere here.
                "ratelimit" => {
                    // Wave 104 batch A: the structured
                    // draft spelling states the same
                    // window as parameters
                    // (`"default";r=0;t=45`: r=remaining,
                    // t=reset seconds).
                    for pair in value.split([';', ',']) {
                        let Some((key, raw)) = pair.split_once('=') else {
                            continue;
                        };
                        let raw = raw.trim();
                        match key.trim().to_ascii_lowercase().as_str() {
                            "limit" => {
                                limit_generic =
                                    limit_generic.or_else(|| parse_count(raw));
                            }
                            "remaining" | "r" => {
                                if let Some(parsed) = parse_count(raw) {
                                    remaining_generic = Some(
                                        remaining_generic.map_or(parsed, |cur| cur.min(parsed)),
                                    );
                                }
                            }
                            "reset" | "t" => {
                                reset_generic_ms =
                                    reset_generic_ms.max(parse_reset_ms(raw, now_ms));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }

        let limit_requests = limit_requests.or(limit_generic);
        // Specific and generic remaining are the same
        // quantity stated twice: the most constrained
        // wins (wave 96 batch A), never specific-shadows-
        // generic.
        let remaining_requests = match (remaining_requests, remaining_generic) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // Longest stated wait wins across the specific and
        // generic reset pair too (wave 95 batch A): a
        // specific reset that already passed parses to 0
        // and must not shadow a valid generic reset, and a
        // longer generic window must not be suppressed by
        // a shorter specific one. A lone zero is preserved
        // as stated.
        let reset_raw_ms = reset_ms.max(reset_generic_ms);
        // Remember the clamp: the dashboard must not count down
        // to a reset the provider placed further out than the
        // 10-minute ceiling (see `reset_clamped`).
        let reset_clamped = reset_raw_ms.is_some_and(|ms| ms > MAX_OBSERVED_COOLDOWN_MS);
        let reset_after_ms = reset_raw_ms.map(|ms| ms.min(MAX_OBSERVED_COOLDOWN_MS));
        let reset_tokens_clamped = reset_tokens_ms.is_some_and(|ms| ms > MAX_OBSERVED_COOLDOWN_MS);
        let reset_tokens_after_ms = reset_tokens_ms.map(|ms| ms.min(MAX_OBSERVED_COOLDOWN_MS));
        let retry_after_ms = retry_ms.map(|ms| ms.min(MAX_OBSERVED_COOLDOWN_MS));

        if limit_requests.is_none()
            && remaining_requests.is_none()
            && limit_tokens.is_none()
            && remaining_tokens.is_none()
            && reset_after_ms.is_none()
            && reset_tokens_after_ms.is_none()
            && retry_after_ms.is_none()
        {
            return None;
        }
        Some(Self {
            limit_requests,
            remaining_requests,
            limit_tokens,
            remaining_tokens,
            reset_after_ms,
            reset_tokens_after_ms,
            retry_after_ms,
            reset_clamped,
            reset_tokens_clamped,
            observed_at_ms: now_ms,
        })
    }
}

/// Parse a `Retry-After` value into milliseconds from `now_ms`,
/// unclamped: the cooldown path clamps to
/// [`MAX_OBSERVED_COOLDOWN_MS`] so a hostile header cannot
/// brick a key, but the wait an upstream stated for the
/// *client* is preserved as stated (the error layer caps the
/// advertised header at one day).
/// either delay-seconds (`"45"`, or the fractional
/// `"0.5"` some gateways state — wave 93 batch A, ceiled
/// to whole milliseconds so the wait never under-runs)
/// or an HTTP-date in IMF-fixdate form
/// (`"Fri, 27 Nov 2026 12:01:05 GMT"`, RFC 9110) — the
/// date form used to be ignored entirely, dropping the
/// upstream's stated wait. A date in the past is `Some(0)`
/// ("retry now"), not absent.
pub fn parse_retry_after_ms(raw: &str, now_ms: u64) -> Option<u64> {
    let v = raw.trim();
    // Wave 106 batch A: an epoch-shaped value (seconds
    // or milliseconds by magnitude) is an instant, as
    // the body `retry_after` field already reads it —
    // taken as delay-seconds it advertised a wait of
    // billions of seconds to the client. A plain
    // decimal shape only; a past epoch is "retry now".
    let plain_decimal = !v.is_empty()
        && v.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && v.matches('.').count() <= 1;
    if plain_decimal {
        if let Ok(n) = v.parse::<f64>() {
            if n >= 1_000_000_000_000.0 {
                return Some((n.ceil() as u64).saturating_sub(now_ms));
            }
            if n >= 1_000_000_000.0 {
                return Some(((n * 1000.0).ceil() as u64).saturating_sub(now_ms));
            }
        }
    }
    if let Ok(secs) = v.parse::<u64>() {
        return Some(secs.saturating_mul(1000));
    }
    // Exponent delay-seconds (`1e2` — wave 109 batch
    // A): the body/reset/ms readers already accept
    // the spelling; here it stated no wait at all.
    if v.bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
        && v.bytes().any(|b| matches!(b, b'e' | b'E'))
    {
        if let Ok(secs) = v.parse::<f64>() {
            if secs.is_finite() && secs >= 0.0 {
                return Some((secs * 1000.0).ceil() as u64);
            }
        }
        return None;
    }
    if let Some(ms) = parse_fractional_seconds_ms(v) {
        return Some(ms);
    }
    // Duration-suffixed spelling (`60s`, `1m30s`,
    // `500ms` — wave 98 batch A): gateways reuse the
    // reset-header duration shape on Retry-After, and
    // ignoring it stated no wait at all.
    if let Some(ms) = parse_duration_ms(v) {
        return Some(ms);
    }
    // An RFC 3339 instant states the same wait (wave
    // 105 batch A): the reset headers already parse
    // that shape, a `Retry-After` stated that way
    // paced nothing.
    if let Some(epoch_ms) = parse_rfc3339_ms(v) {
        return Some(epoch_ms.saturating_sub(now_ms));
    }
    // RFC 9110: a recipient must parse all three
    // HTTP-date spellings (wave 97 batch A). IMF-fixdate
    // is the sender's form; RFC 850 and asctime still
    // arrive from older gateways, and ignoring them
    // stated no wait at all.
    parse_imf_fixdate_ms(v)
        .or_else(|| parse_rfc850_ms(v, now_ms))
        .or_else(|| parse_asctime_ms(v))
        .map(|epoch_ms| epoch_ms.saturating_sub(now_ms))
}

/// A `retry-after-ms` value: milliseconds, fractional
/// ceiled so the wait never under-runs. Wave 107
/// batch A: an epoch-shaped value (seconds or
/// milliseconds by magnitude, as the body
/// `retry_after_ms` field already reads it) is an
/// instant, not a duration of billions of seconds,
/// and a duration-suffixed spelling (`60s`,
/// `60000ms`) states the same wait.
pub fn parse_retry_after_ms_value(raw: &str, now_ms: u64) -> Option<u64> {
    let v = raw.trim();
    let n: f64 = match v.parse() {
        Ok(n) => n,
        Err(_) => return parse_duration_ms(v),
    };
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    if (1_000_000_000.0..100_000_000_000_000.0).contains(&n) {
        let epoch_ms = if n >= 1_000_000_000_000.0 {
            n.ceil() as u64
        } else {
            (n * 1000.0).ceil() as u64
        };
        return Some(epoch_ms.saturating_sub(now_ms));
    }
    Some(n.ceil() as u64)
}

/// Month number from its English abbreviation.
fn month_number(name: &str) -> Option<i64> {
    match name {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

/// Epoch milliseconds for a validated civil date/time
/// (GMT), or `None` when the day does not exist.
fn civil_epoch_ms(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
) -> Option<u64> {
    if day < 1 || day > days_in_month(year, month) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let epoch_ms = (((days * 24 + hour) * 60 + minute) * 60 + second) * 1000;
    (epoch_ms >= 0).then_some(epoch_ms as u64)
}

/// RFC 850 date (`Friday, 27-Nov-26 13:00:00 GMT`).
/// The two-digit year reads as the most recent year
/// with those digits that is not more than 50 years
/// in the future (RFC 9110 recipient rule).
fn parse_rfc850_ms(v: &str, now_ms: u64) -> Option<u64> {
    let (weekday, rest) = v.split_once(", ")?;
    if !matches!(
        weekday,
        "Monday" | "Tuesday" | "Wednesday" | "Thursday" | "Friday" | "Saturday" | "Sunday"
    ) {
        return None;
    }
    let b = rest.as_bytes();
    // "27-Nov-26 13:00:00 GMT" is exactly 22 bytes.
    if b.len() != 22
        || b.get(2) != Some(&b'-')
        || b.get(6) != Some(&b'-')
        || b.get(9) != Some(&b' ')
        || b.get(12) != Some(&b':')
        || b.get(15) != Some(&b':')
        || b.get(18) != Some(&b' ')
        || &rest[19..22] != "GMT"
    {
        return None;
    }
    let num = |from: usize, len: usize| -> Option<i64> { rest.get(from..from + len)?.parse().ok() };
    let day = num(0, 2)?;
    let month = month_number(&rest[3..6])?;
    let year2 = num(7, 2)?;
    let (hour, minute, second) = (num(10, 2)?, num(13, 2)?, num(16, 2)?);
    let mut year = 2000 + year2;
    let epoch = civil_epoch_ms(year, month, day, hour, minute, second)?;
    // More than 50 years ahead: the previous century.
    if epoch > now_ms.saturating_add(50 * 366 * 86_400_000) {
        year -= 100;
        return civil_epoch_ms(year, month, day, hour, minute, second);
    }
    Some(epoch)
}

/// asctime date (`Fri Nov 27 13:00:00 2026`); the day
/// may be space-padded, so fields split on whitespace.
fn parse_asctime_ms(v: &str) -> Option<u64> {
    let fields: Vec<&str> = v.split_whitespace().collect();
    let [weekday, month, day, time, year] = fields.as_slice() else {
        return None;
    };
    if !matches!(
        *weekday,
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    ) || day.len() > 2
        || year.len() != 4
    {
        return None;
    }
    let (hour, rest) = time.split_once(':')?;
    let (minute, second) = rest.split_once(':')?;
    civil_epoch_ms(
        year.parse().ok()?,
        month_number(month)?,
        day.parse().ok()?,
        hour.parse().ok()?,
        minute.parse().ok()?,
        second.parse().ok()?,
    )
}

/// Fractional delay-seconds (`"0.5"`, `"1.25"`, `".5"`)
/// to milliseconds, ceiled: exact integer arithmetic,
/// no float rounding at the boundary. The whole string
/// must be digits with one decimal point and at least
/// one digit; a sign, exponent, or second point is not
/// a stated wait.
fn parse_fractional_seconds_ms(v: &str) -> Option<u64> {
    let (whole, frac) = v.split_once('.')?;
    if frac.contains('.')
        || (whole.is_empty() && frac.is_empty())
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole_ms = if whole.is_empty() {
        0
    } else {
        whole.parse::<u64>().ok()?.saturating_mul(1000)
    };
    // First three fractional digits are whole
    // milliseconds; any nonzero digit past them ceils
    // one more.
    let mut frac_ms: u64 = 0;
    for (i, b) in frac.bytes().enumerate() {
        let digit = u64::from(b - b'0');
        match i {
            0 => frac_ms += digit * 100,
            1 => frac_ms += digit * 10,
            2 => frac_ms += digit,
            _ => {
                if digit > 0 {
                    frac_ms += 1;
                    break;
                }
            }
        }
    }
    Some(whole_ms.saturating_add(frac_ms))
}

/// Parse an IMF-fixdate (`Fri, 27 Nov 2026 12:01:05 GMT`) into
/// Unix epoch milliseconds. Strict shape: day-name, comma,
/// 2-digit day, month name, 4-digit year, `HH:MM:SS`, `GMT`.
/// The day must exist in the month; the weekday name must be a
/// real one (its agreement with the date is not checked —
/// senders get it wrong and the date is the information).
fn parse_imf_fixdate_ms(v: &str) -> Option<u64> {
    let b = v.as_bytes();
    // "Fri, 27 Nov 2026 12:01:05 GMT" is exactly 29 bytes.
    if b.len() != 29
        || b.get(3) != Some(&b',')
        || b.get(4) != Some(&b' ')
        || b.get(7) != Some(&b' ')
        || b.get(11) != Some(&b' ')
        || b.get(16) != Some(&b' ')
        || b.get(19) != Some(&b':')
        || b.get(22) != Some(&b':')
        || b.get(25) != Some(&b' ')
        || &v[26..29] != "GMT"
    {
        return None;
    }
    if !matches!(
        &v[0..3],
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    ) {
        return None;
    }
    let month = match &v[8..11] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let num = |from: usize, len: usize| -> Option<i64> { v.get(from..from + len)?.parse().ok() };
    let day = num(5, 2)?;
    let year = num(12, 4)?;
    let hour = num(17, 2)?;
    let minute = num(20, 2)?;
    let second = num(23, 2)?;
    if day < 1 || day > days_in_month(year, month) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let epoch_ms = (((days * 24 + hour) * 60 + minute) * 60 + second) * 1000;
    if epoch_ms < 0 {
        return None;
    }
    Some(epoch_ms as u64)
}

/// Days in `month` of `year` (proleptic Gregorian, leap years
/// included); 0 for an out-of-range month.
fn days_in_month(year: i64, month: i64) -> i64 {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parse a rate-limit *reset* value into milliseconds from `now_ms`.
/// Accepts compound durations (`"1m30s"`), plain seconds (`"30"`, `"1.5"`),
/// Unix epoch seconds / milliseconds, and RFC 3339 UTC timestamps.
fn parse_reset_ms(raw: &str, now_ms: u64) -> Option<u64> {
    let v = raw.trim();
    if v.is_empty() {
        return None;
    }
    // The space-separated RFC 3339 spelling states the
    // same instant (wave 105 batch A): the parser
    // accepts it, the `T` gate here refused it.
    if let Some(epoch_ms) = parse_rfc3339_ms(v) {
        return Some(epoch_ms.saturating_sub(now_ms));
    }
    // HTTP-date reset (wave 98 batch A): Retry-After
    // dates parsed, the same date on a reset header
    // stated no wait.
    if let Some(epoch_ms) = parse_imf_fixdate_ms(v)
        .or_else(|| parse_rfc850_ms(v, now_ms))
        .or_else(|| parse_asctime_ms(v))
    {
        return Some(epoch_ms.saturating_sub(now_ms));
    }
    if let Some(ms) = parse_duration_ms(v) {
        return Some(ms);
    }
    // Numeric: epoch timestamps are distinguished from plain seconds by
    // magnitude (epoch seconds >= 1e9, epoch ms >= 1e12).
    let n: f64 = v.parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    // Ceiling, never rounding/truncation (wave 97 batch
    // A): a fractional epoch or delay must not reopen
    // the key inside the stated wait, exactly as the
    // fractional Retry-After rule already ceilings.
    if n >= 1_000_000_000_000.0 {
        Some((n.ceil() as u64).saturating_sub(now_ms))
    } else if n >= 1_000_000_000.0 {
        Some(((n * 1000.0).ceil() as u64).saturating_sub(now_ms))
    } else {
        Some((n * 1000.0).ceil() as u64)
    }
}

/// Parse a compound duration string (`"250ms"`, `"1.5s"`, `"1m30s"`,
/// `"2h1m5s"`) into milliseconds. Returns `None` unless the whole string is
/// one or more `<number><unit>` components.
fn parse_duration_ms(v: &str) -> Option<u64> {
    // Colon duration (wave 108 batch A): the TimeSpan
    // spelling (`00:01:30`, `1:30`) states the same
    // wait the message-text colon shape already reads.
    let trimmed = v.trim();
    if trimmed.contains(':')
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'.'))
    {
        let parts: Vec<&str> = trimmed.split(':').collect();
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
                return Some((total * 1000.0).ceil() as u64);
            }
        }
        return None;
    }
    // ISO-8601 duration shape (wave 102 batch A):
    // `PT1M30S` states the same wait as `1m30s`.
    // Wave 103 batch A: the full shape too (`P1DT2H`,
    // `P1W`); a date-side `M`/`Y` is a month/year,
    // not a stated wait, and refuses.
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
    let mut total: f64 = 0.0;
    let mut components = 0u32;
    while i < bytes.len() {
        // Number part (integer or decimal).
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
        // Unit part: longest match wins ("ms" before
        // "m"), long spellings beside the short ones
        // (wave 102 batch A: `90 seconds` / `1 minute
        // 30 seconds` stated no wait), a space may
        // separate count from unit, and the unit must
        // end at a token boundary. The day unit is
        // wave 97 batch A: a daily window reset stated
        // `1d` paced nothing.
        let unit_rest = v[i..].trim_start_matches(' ');
        let skipped = v[i..].len() - unit_rest.len();
        const UNITS: &[(&str, f64)] = &[
            ("milliseconds", 1.0),
            ("millisecond", 1.0),
            ("seconds", 1000.0),
            ("second", 1000.0),
            ("minutes", 60_000.0),
            ("minute", 60_000.0),
            ("hours", 3_600_000.0),
            ("hour", 3_600_000.0),
            ("days", 86_400_000.0),
            ("day", 86_400_000.0),
            ("weeks", 604_800_000.0),
            ("week", 604_800_000.0),
            ("secs", 1000.0),
            ("sec", 1000.0),
            ("mins", 60_000.0),
            ("min", 60_000.0),
            ("hrs", 3_600_000.0),
            ("hr", 3_600_000.0),
            ("ms", 1.0),
            ("s", 1000.0),
            ("m", 60_000.0),
            ("h", 3_600_000.0),
            ("d", 86_400_000.0),
            ("w", 604_800_000.0),
        ];
        let mut matched = None;
        for (unit, unit_ms) in UNITS {
            if let Some(tail) = unit_rest.strip_prefix(unit) {
                if tail
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                {
                    continue;
                }
                matched = Some((*unit_ms, skipped + unit.len()));
                break;
            }
        }
        let (unit_ms, len) = matched?;
        i += len;
        total += num * unit_ms;
        components += 1;
        // Tolerate spaces between components ("1m 30s").
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        // Wave 108 batch A: a comma or `and` joins
        // compound components (`1m, 30s`).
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
    Some(total.ceil() as u64)
}

/// Parse an RFC 3339 / ISO-8601 timestamp (`2026-11-27T12:01:05Z`, optional
/// fractional seconds, `Z` or `±HH:MM` offset) into Unix epoch milliseconds.
/// Pure arithmetic (days-from-civil); no date crate.
fn parse_rfc3339_ms(v: &str) -> Option<u64> {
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
    // The day must exist in the month (leap years included): `days_from_civil`
    // would otherwise silently roll e.g. Feb 31 into Mar 3 and accept it.
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut frac_ms: i64 = 0;
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        let mut scale = 100i64;
        while let Some(c) = b.get(idx) {
            if !c.is_ascii_digit() {
                break;
            }
            if scale >= 1 {
                frac_ms += i64::from(c - b'0') * scale;
                scale /= 10;
            }
            idx += 1;
        }
        if idx == start {
            return None;
        }
    }
    // Zone: Z or ±HH:MM.
    let offset_ms: i64 = match b.get(idx) {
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
            let mag = (oh * 3600 + om * 60) * 1000;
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
    let days = days_from_civil(year, month, day);
    let epoch_ms = (((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + frac_ms - offset_ms;
    if epoch_ms < 0 {
        return None;
    }
    Some(epoch_ms as u64)
}

/// Days since 1970-01-01 for a proleptic Gregorian date
/// (Howard Hinnant's days-from-civil algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-27T12:00:00Z in epoch milliseconds.
    const NOW: u64 = 1_795_780_800_000;

    fn parse(headers: Vec<(&str, &str)>) -> Option<ObservedLimit> {
        ObservedLimit::from_headers(headers, NOW)
    }

    #[test]
    fn openai_duration_strings() {
        let o = parse(vec![
            ("x-ratelimit-limit-requests", "500"),
            ("x-ratelimit-remaining-requests", "499"),
            ("x-ratelimit-reset-requests", "250ms"),
        ])
        .unwrap();
        assert_eq!(o.limit_requests, Some(500));
        assert_eq!(o.remaining_requests, Some(499));
        assert_eq!(o.reset_after_ms, Some(250));
        assert_eq!(o.observed_at_ms, NOW);

        let o = parse(vec![("x-ratelimit-reset-requests", "1m30s")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(90_000));

        let o = parse(vec![("x-ratelimit-reset-requests", "1.5s")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(1500));
    }

    #[test]
    fn generic_numeric_seconds_and_fallbacks() {
        // Generic header names work as fallbacks for the -requests variants.
        let o = parse(vec![
            ("x-ratelimit-limit", "100"),
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "30"),
        ])
        .unwrap();
        assert_eq!(o.limit_requests, Some(100));
        assert_eq!(o.remaining_requests, Some(0));
        assert_eq!(o.reset_after_ms, Some(30_000));

        // The -requests variant wins over the generic fallback.
        let o = parse(vec![
            ("x-ratelimit-limit", "100"),
            ("x-ratelimit-limit-requests", "500"),
        ])
        .unwrap();
        assert_eq!(o.limit_requests, Some(500));
    }

    #[test]
    fn epoch_timestamps_distinguished_from_seconds() {
        // Epoch seconds: NOW is 1795780800 s; +60 s.
        let o = parse(vec![("x-ratelimit-reset-requests", "1795780860")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(60_000));
        // Epoch milliseconds: NOW + 45 s.
        let o = parse(vec![("x-ratelimit-reset-requests", "1795780845000")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(45_000));
        // A past epoch clamps to zero, not a negative duration.
        let o = parse(vec![("x-ratelimit-reset-requests", "1795780700")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(0));
    }

    #[test]
    fn anthropic_rfc3339_reset() {
        let o = parse(vec![
            ("anthropic-ratelimit-requests-limit", "1000"),
            ("anthropic-ratelimit-requests-remaining", "999"),
            ("anthropic-ratelimit-requests-reset", "2026-11-27T12:01:05Z"),
        ])
        .unwrap();
        assert_eq!(o.limit_requests, Some(1000));
        assert_eq!(o.remaining_requests, Some(999));
        assert_eq!(o.reset_after_ms, Some(65_000));

        // Fractional seconds.
        let o = parse(vec![(
            "anthropic-ratelimit-requests-reset",
            "2026-11-27T12:00:01.500Z",
        )])
        .unwrap();
        assert_eq!(o.reset_after_ms, Some(1500));

        // A +01:00 offset denotes the same instant as 12:01:05Z.
        let o = parse(vec![(
            "anthropic-ratelimit-requests-reset",
            "2026-11-27T13:01:05+01:00",
        )])
        .unwrap();
        assert_eq!(o.reset_after_ms, Some(65_000));
    }

    #[test]
    fn retry_after_seconds() {
        let o = parse(vec![("Retry-After", "45")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(45_000));
        assert_eq!(o.cooldown_hint_ms(), Some(45_000));
        // HTTP-date form parses too (see retry_after_http_date_form);
        // a past date is "retry now".
        let o = parse(vec![("Retry-After", "Wed, 21 Oct 2015 07:28:00 GMT")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(0));
    }

    #[test]
    fn retry_after_ms_epoch_and_duration_wave107() {
        // Wave 107 batch A: an epoch-shaped
        // `retry-after-ms` (the millisecond twin of the
        // wave-106 epoch `Retry-After`) read as a
        // duration of billions of seconds, and a
        // duration-suffixed value stated no wait.
        // NOW is 1_795_780_800_000; +60s in both
        // epoch spellings.
        for value in ["1795780860000", "1795780860", "60000ms", "60s"] {
            let o = parse(vec![("retry-after-ms", value)]).unwrap();
            assert_eq!(o.retry_after_ms, Some(60_000), "{value}");
        }
        // A plain millisecond duration is unchanged.
        let o = parse(vec![("retry-after-ms", "45000")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(45_000));
    }

    #[test]
    fn cooldowns_clamped_to_ten_minutes() {
        let o = parse(vec![("x-ratelimit-reset-requests", "2h1m5s")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(MAX_OBSERVED_COOLDOWN_MS));
        let o = parse(vec![("retry-after", "3600")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(MAX_OBSERVED_COOLDOWN_MS));
        let o = parse(vec![("x-ratelimit-reset-requests", "99999999999")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(MAX_OBSERVED_COOLDOWN_MS));
    }

    #[test]
    fn reset_clamped_marks_only_over_ceiling_reset_hints() {
        // Over the 10-minute ceiling: clamped value + the flag,
        // serialized so the dashboard can say ">=10m hint capped"
        // instead of counting down to a reset that is not coming.
        let o = parse(vec![("x-ratelimit-reset-requests", "2h")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(MAX_OBSERVED_COOLDOWN_MS));
        assert!(o.reset_clamped);
        let v = serde_json::to_value(&o).unwrap();
        assert_eq!(v["reset_clamped"], true);
        // Exactly at the ceiling is not a clamp.
        let o = parse(vec![("x-ratelimit-reset-requests", "600")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(MAX_OBSERVED_COOLDOWN_MS));
        assert!(!o.reset_clamped);
        // Under it: no flag, and the field is omitted on the wire.
        let o = parse(vec![("x-ratelimit-reset-requests", "30")]).unwrap();
        assert!(!o.reset_clamped);
        let v = serde_json::to_value(&o).unwrap();
        assert!(v.get("reset_clamped").is_none(), "{v}");
        // A clamped Retry-After alone does not set it: the flag
        // describes the reset hint specifically.
        let o = parse(vec![("retry-after", "3600")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(MAX_OBSERVED_COOLDOWN_MS));
        assert!(!o.reset_clamped);
        // The generic fallback carrying the over-ceiling hint
        // sets it too (the chosen hint is what counts).
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "soon"),
            ("x-ratelimit-reset", "3600"),
        ])
        .unwrap();
        assert!(o.reset_clamped);
        // Pre-field serialized observations still deserialize.
        let old: ObservedLimit = serde_json::from_value(serde_json::json!({
            "remaining_requests": 3,
            "observed_at_ms": NOW,
        }))
        .unwrap();
        assert!(!old.reset_clamped);
    }

    #[test]
    fn reset_in_and_age_are_server_computed_from_observation() {
        let o = parse(vec![
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "90"),
        ])
        .unwrap();
        assert_eq!(o.age_ms(NOW), 0);
        assert_eq!(o.age_ms(NOW + 5_000), 5_000);
        assert_eq!(o.reset_in_ms(NOW), Some(90_000));
        assert_eq!(o.reset_in_ms(NOW + 30_000), Some(60_000));
        assert_eq!(o.reset_in_ms(NOW + 120_000), Some(0), "reset passed");
        // No reset hint: unknown, never a fabricated zero.
        let o = parse(vec![("x-ratelimit-remaining-requests", "7")]).unwrap();
        assert_eq!(o.reset_in_ms(NOW), None);
        // Clock skew saturates instead of wrapping.
        assert_eq!(o.age_ms(NOW - 1_000), 0);
    }

    #[test]
    fn case_insensitive_names() {
        let o = parse(vec![
            ("X-RateLimit-Remaining-Requests", "7"),
            ("RETRY-AFTER", "3"),
        ])
        .unwrap();
        assert_eq!(o.remaining_requests, Some(7));
        assert_eq!(o.retry_after_ms, Some(3000));
    }

    #[test]
    fn malformed_and_empty_headers_yield_none() {
        assert!(parse(vec![]).is_none());
        assert!(parse(vec![("content-type", "application/json")]).is_none());
        assert!(parse(vec![("x-ratelimit-reset-requests", "soon")]).is_none());
        assert!(parse(vec![("x-ratelimit-remaining-requests", "-1")]).is_none());
        assert!(parse(vec![("x-ratelimit-remaining-requests", "")]).is_none());
        assert!(parse(vec![(
            "anthropic-ratelimit-requests-reset",
            "2026-13-40T99:99:99Z"
        )])
        .is_none());
    }

    #[test]
    fn duplicate_headers_fall_back_when_first_value_is_garbage() {
        // A garbage specific reset must not poison the valid generic one.
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "soon"),
            ("x-ratelimit-reset", "30"),
        ])
        .unwrap();
        assert_eq!(o.reset_after_ms, Some(30_000));
        // Same for Retry-After: a garbage first value is ignored, the
        // numeric duplicate wins.
        let o = parse(vec![("retry-after", "soon"), ("retry-after", "45")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(45_000));
    }

    #[test]
    fn rfc3339_rejects_impossible_dates_and_offsets() {
        for bad in [
            "2027-02-31T12:00:00Z",
            "2027-04-31T12:00:00Z",
            "2027-02-29T12:00:00Z", // 2027 is not a leap year
            "2026-11-27T12:01:05+25:00",
            "2026-11-27T12:01:05+01:99",
        ] {
            assert!(
                parse(vec![("anthropic-ratelimit-requests-reset", bad)]).is_none(),
                "{bad} must not parse"
            );
        }
        // Leap day in a leap year is still fine.
        let o = parse(vec![(
            "anthropic-ratelimit-requests-reset",
            "2028-02-29T12:00:00Z",
        )])
        .unwrap();
        assert!(o.reset_after_ms.is_some());
    }

    #[test]
    fn expiry_after_observed_at_plus_reset() {
        let o = parse(vec![
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "30"),
        ])
        .unwrap();
        assert!(!o.is_expired(NOW));
        assert!(!o.is_expired(NOW + 29_999));
        assert!(o.is_expired(NOW + 30_000), "window has reset");
        // No stated reset: no knowable expiry.
        let o = parse(vec![("x-ratelimit-remaining-requests", "0")]).unwrap();
        assert!(!o.is_expired(NOW + 86_400_000));
    }

    #[test]
    fn serialization_omits_absent_fields() {
        let o = parse(vec![("x-ratelimit-remaining-requests", "0")]).unwrap();
        let v = serde_json::to_value(&o).unwrap();
        assert_eq!(v["remaining_requests"], 0);
        assert!(v.get("limit_requests").is_none());
        assert!(v.get("reset_after_ms").is_none());
        assert_eq!(v["observed_at_ms"], NOW);
    }

    #[test]
    fn retry_after_http_date_form() {
        // IMF-fixdate is the other legal Retry-After form
        // (RFC 9110): NOW is Fri, 27 Nov 2026 12:00:00 GMT.
        let o = parse(vec![("Retry-After", "Fri, 27 Nov 2026 12:01:05 GMT")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(65_000));
        assert_eq!(o.cooldown_hint_ms(), Some(65_000));
        // A date in the past means "retry now": zero, not absent.
        let o = parse(vec![("Retry-After", "Fri, 27 Nov 2026 11:59:00 GMT")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(0));
        // Far-future dates clamp like numeric hints.
        let o = parse(vec![("Retry-After", "Fri, 27 Nov 2027 12:00:00 GMT")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(MAX_OBSERVED_COOLDOWN_MS));
        // Malformed dates do not parse.
        for bad in [
            "Fri, 27 Foo 2026 12:01:05 GMT",
            "Fri, 32 Nov 2026 12:01:05 GMT",
            "Fri, 27 Nov 2026 25:01:05 GMT",
            "Xxx, 27 Nov 2026 12:01:05 GMT",
            "Fri, 27 Nov 2026 12:01:05 UTC",
        ] {
            assert!(parse(vec![("Retry-After", bad)]).is_none(), "{bad}");
        }
    }

    #[test]
    fn retry_only_observation_expires() {
        // Expiry used to look only at reset_after_ms: a
        // retry-only observation (remaining stuck at 0, say)
        // never expired and was advertised forever.
        let o = parse(vec![
            ("x-ratelimit-remaining-requests", "0"),
            ("retry-after", "30"),
        ])
        .unwrap();
        assert!(!o.is_expired(NOW + 29_999));
        assert!(o.is_expired(NOW + 30_000), "retry hint has passed");
        // With both hints, the observation lives until the later
        // of the two has passed.
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "30"),
            ("retry-after", "60"),
        ])
        .unwrap();
        assert!(!o.is_expired(NOW + 45_000), "retry hint still in future");
        assert!(o.is_expired(NOW + 60_000));
    }

    #[test]
    fn zero_retry_after_does_not_suppress_a_valid_reset_hint() {
        // remaining=0 + Retry-After: 0 + a real reset hint: the
        // pacing hint is the reset, not the zero.
        let o = parse(vec![
            ("x-ratelimit-remaining-requests", "0"),
            ("retry-after", "0"),
            ("x-ratelimit-reset-requests", "30"),
        ])
        .unwrap();
        assert_eq!(o.cooldown_hint_ms(), Some(30_000));
        // A longer Retry-After still wins over the reset hint.
        let o = parse(vec![
            ("retry-after", "45"),
            ("x-ratelimit-reset-requests", "30"),
        ])
        .unwrap();
        assert_eq!(o.cooldown_hint_ms(), Some(45_000));
    }

    #[test]
    fn short_retry_after_does_not_suppress_longer_reset_wave94() {
        // Wave 94 batch A: a short positive Retry-After
        // suppressed the longer stated window reset, so
        // the key reopened inside the window. Longest
        // stated wait wins, either way round.
        let o = parse(vec![
            ("retry-after", "5"),
            ("x-ratelimit-reset-requests", "90"),
        ])
        .unwrap();
        assert_eq!(o.cooldown_hint_ms(), Some(90_000));
        let o = parse(vec![
            ("retry-after", "90"),
            ("x-ratelimit-reset-requests", "5"),
        ])
        .unwrap();
        assert_eq!(o.cooldown_hint_ms(), Some(90_000));
    }

    #[test]
    fn past_epoch_specific_reset_does_not_suppress_generic_reset() {
        // The specific reset is a past epoch (parses to 0); the
        // generic reset carries the real window. The zero must
        // not shadow it.
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "1795780700"),
            ("x-ratelimit-reset", "30"),
        ])
        .unwrap();
        assert_eq!(o.reset_after_ms, Some(30_000));
        // Wave 95 batch A: the longer generic reset wins
        // over a shorter specific one (longest stated
        // wait); before, the positive specific suppressed
        // it and reopened inside the generic window.
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "10"),
            ("x-ratelimit-reset", "30"),
        ])
        .unwrap();
        assert_eq!(o.reset_after_ms, Some(30_000));
    }

    #[test]
    fn fractional_retry_after_seconds_parse_ceiled_wave93() {
        // Wave 93 batch A finding 10: a fractional
        // Retry-After (`0.5`) some gateways state was
        // ignored entirely. Parse it, ceiling to whole
        // milliseconds so the wait never under-runs.
        assert_eq!(parse_retry_after_ms("0.5", 0), Some(500));
        assert_eq!(parse_retry_after_ms("1.25", 0), Some(1_250));
        assert_eq!(parse_retry_after_ms("0.0001", 0), Some(1));
        assert_eq!(parse_retry_after_ms("2.0009", 0), Some(2_001));
        assert_eq!(parse_retry_after_ms(".5", 0), Some(500));
        assert_eq!(parse_retry_after_ms("45", 0), Some(45_000));
        assert_eq!(parse_retry_after_ms("-0.5", 0), None);
        assert_eq!(parse_retry_after_ms("1.5.2", 0), None);
        assert_eq!(parse_retry_after_ms("soon", 0), None);
        let o = parse(vec![("retry-after", "0.5")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(500));
        assert_eq!(o.cooldown_hint_ms(), Some(500));
    }

    #[test]
    fn token_window_headers_parse_and_hint_wave95() {
        // Wave 95 batch A: only the request window was
        // parsed, so a token-window exhaustion (the
        // binding limit on most free tiers) stated in
        // headers paced nothing and a token-only 429
        // cooled on the short default. Generic and
        // Anthropic token windows parse; the cooldown
        // hint is the longest window stated.
        let o = parse(vec![
            ("x-ratelimit-limit-tokens", "100000"),
            ("x-ratelimit-remaining-tokens", "0"),
            ("x-ratelimit-reset-tokens", "90s"),
        ])
        .expect("token-only observation parses");
        assert_eq!(o.cooldown_hint_ms(), Some(90_000));
        let v = serde_json::to_value(&o).unwrap();
        assert_eq!(v["limit_tokens"], 100_000, "{v}");
        assert_eq!(v["remaining_tokens"], 0, "{v}");
        assert_eq!(v["reset_tokens_after_ms"], 90_000, "{v}");
        assert!(!o.is_expired(NOW + 89_999));
        assert!(o.is_expired(NOW + 90_000), "token window reset expires it");

        // Anthropic combined + input/output token windows:
        // remaining is the most constrained stated, reset
        // the longest stated.
        let o = parse(vec![
            ("anthropic-ratelimit-tokens-limit", "80000"),
            ("anthropic-ratelimit-tokens-remaining", "5000"),
            ("anthropic-ratelimit-tokens-reset", "2026-11-27T12:00:30Z"),
            ("anthropic-ratelimit-input-tokens-remaining", "0"),
            (
                "anthropic-ratelimit-input-tokens-reset",
                "2026-11-27T12:01:30Z",
            ),
            ("anthropic-ratelimit-output-tokens-remaining", "900"),
            (
                "anthropic-ratelimit-output-tokens-reset",
                "2026-11-27T12:00:45Z",
            ),
        ])
        .expect("anthropic token observation parses");
        assert_eq!(o.cooldown_hint_ms(), Some(90_000));
        let v = serde_json::to_value(&o).unwrap();
        assert_eq!(v["remaining_tokens"], 0, "{v}");
        assert_eq!(v["reset_tokens_after_ms"], 90_000, "{v}");

        // Both windows stated: the hint is the max, either
        // way round.
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "10"),
            ("x-ratelimit-reset-tokens", "90"),
        ])
        .unwrap();
        assert_eq!(o.cooldown_hint_ms(), Some(90_000));
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "90"),
            ("x-ratelimit-reset-tokens", "10"),
            ("retry-after", "30"),
        ])
        .unwrap();
        assert_eq!(o.cooldown_hint_ms(), Some(90_000));
        // Token reset clamps like every header hint.
        let o = parse(vec![("x-ratelimit-reset-tokens", "2h")]).unwrap();
        assert_eq!(o.cooldown_hint_ms(), Some(MAX_OBSERVED_COOLDOWN_MS));
    }

    #[test]
    fn duplicate_stated_waits_take_longest_wave95() {
        // Wave 95 batch A: duplicate stated waits took
        // the first parseable value, so a short duplicate
        // reopened the key inside the longer stated
        // window. Longest stated wait wins for duplicate
        // Retry-After, duplicate resets, and the
        // specific-vs-generic reset pair.
        let o = parse(vec![("retry-after", "5"), ("retry-after", "90")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(90_000));
        let o = parse(vec![("retry-after", "90"), ("retry-after", "5")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(90_000));
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "5"),
            ("x-ratelimit-reset-requests", "90"),
        ])
        .unwrap();
        assert_eq!(o.reset_after_ms, Some(90_000));
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "10"),
            ("x-ratelimit-reset", "30"),
        ])
        .unwrap();
        assert_eq!(o.reset_after_ms, Some(30_000), "max(specific, generic)");
        let o = parse(vec![
            ("x-ratelimit-reset-requests", "30"),
            ("x-ratelimit-reset", "10"),
        ])
        .unwrap();
        assert_eq!(o.reset_after_ms, Some(30_000));
        let o = parse(vec![
            ("x-ratelimit-reset-tokens", "5"),
            ("x-ratelimit-reset-tokens", "90"),
        ])
        .unwrap();
        assert_eq!(o.cooldown_hint_ms(), Some(90_000));
        // A garbage duplicate still does not poison a
        // valid one.
        let o = parse(vec![("retry-after", "soon"), ("retry-after", "45")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(45_000));
    }

    #[test]
    fn duplicate_remaining_requests_most_constrained_wins_wave96() {
        // Wave 96 batch A: duplicate stated waits took
        // the longest (wave 95) and token remaining took
        // the minimum, but request remaining took the
        // first parseable value, so a duplicate/generic
        // `remaining: 0` beside a stale positive read as
        // window left and proactive pacing never fired.
        // The most constrained stated remaining wins,
        // specific and generic alike; garbage does not
        // poison a valid value.
        for headers in [
            vec![
                ("x-ratelimit-remaining-requests", "499"),
                ("x-ratelimit-remaining-requests", "0"),
            ],
            vec![
                ("x-ratelimit-remaining-requests", "0"),
                ("x-ratelimit-remaining-requests", "499"),
            ],
            vec![
                ("x-ratelimit-remaining-requests", "499"),
                ("x-ratelimit-remaining", "0"),
            ],
            vec![
                ("anthropic-ratelimit-requests-remaining", "12"),
                ("x-ratelimit-remaining", "3"),
            ],
        ] {
            let o = parse(headers.clone()).unwrap();
            assert_eq!(
                o.remaining_requests,
                Some(if headers[0].1 == "12" { 3 } else { 0 }),
                "{headers:?}"
            );
        }
        let o = parse(vec![
            ("x-ratelimit-remaining-requests", "soon"),
            ("x-ratelimit-remaining-requests", "7"),
        ])
        .unwrap();
        assert_eq!(o.remaining_requests, Some(7));
    }
    #[test]
    fn retry_after_http_date_spellings_and_reset_units_wave97() {
        // Wave 97 batch A: RFC 9110 recipients must parse
        // all three HTTP-date spellings; only IMF-fixdate
        // parsed, so an RFC 850 / asctime Retry-After
        // stated no wait and the key reopened at once.
        // NOW is 2026-11-27T12:00:00Z; each date states
        // 13:00:00 GMT, a one-hour wait.
        for raw in [
            "Fri, 27 Nov 2026 13:00:00 GMT",
            "Friday, 27-Nov-26 13:00:00 GMT",
            "Fri Nov 27 13:00:00 2026",
        ] {
            assert_eq!(parse_retry_after_ms(raw, NOW), Some(3_600_000), "{raw}");
        }
        assert_eq!(
            parse_retry_after_ms("Friday, 27-Nov-26 11:00:00 GMT", NOW),
            Some(0),
            "past date is retry-now, not absent"
        );
        assert_eq!(
            parse_retry_after_ms("Friday, 31-Feb-26 13:00:00 GMT", NOW),
            None
        );
        // Reset durations: the day unit the body parser
        // already knows, and fractional values ceiling
        // instead of rounding/truncating under the
        // stated wait.
        let o = parse(vec![("x-ratelimit-reset-requests", "1d")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(MAX_OBSERVED_COOLDOWN_MS));
        assert!(o.reset_clamped);
        let o = parse(vec![("x-ratelimit-reset-requests", "0.0004s")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(1), "fractional reset ceils");
        let epoch = (NOW / 1000 + 60).to_string() + ".5";
        let o = parse(vec![("x-ratelimit-reset-requests", epoch.as_str())]).unwrap();
        assert_eq!(
            o.reset_after_ms,
            Some(60_500),
            "fractional epoch keeps its half second"
        );
    }

    #[test]
    fn stated_wait_header_dialects_wave98() {
        // Wave 98 batch A: stated waits in the other
        // header dialects paced nothing — a duration-
        // suffixed Retry-After (`60s`, the reset-header
        // spelling gateways reuse), an HTTP-date reset
        // (Retry-After dates parse, reset dates did
        // not), the IETF `RateLimit-*` names, Discord's
        // `x-ratelimit-reset-after`, and `retry-after-ms`
        // were all ignored, so the key reopened inside
        // the stated window.
        assert_eq!(parse_retry_after_ms("60s", NOW), Some(60_000));
        assert_eq!(parse_retry_after_ms("1m30s", NOW), Some(90_000));
        assert_eq!(parse_retry_after_ms("500ms", NOW), Some(500));
        let o = parse(vec![(
            "x-ratelimit-reset-requests",
            "Fri, 27 Nov 2026 12:01:05 GMT",
        )])
        .unwrap();
        assert_eq!(o.reset_after_ms, Some(65_000), "HTTP-date reset");
        let o = parse(vec![
            ("ratelimit-limit", "100"),
            ("ratelimit-remaining", "0"),
            ("ratelimit-reset", "45"),
        ])
        .unwrap();
        assert_eq!(o.limit_requests, Some(100));
        assert_eq!(o.remaining_requests, Some(0));
        assert_eq!(o.cooldown_hint_ms(), Some(45_000));
        let o = parse(vec![
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset-after", "12.5"),
        ])
        .unwrap();
        assert_eq!(o.cooldown_hint_ms(), Some(12_500));
        let o = parse(vec![("retry-after-ms", "2500")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(2_500));
        // Longest stated wait still wins across dialects.
        let o = parse(vec![("retry-after", "5"), ("retry-after-ms", "90000")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(90_000));
    }

    #[test]
    fn header_dialects_long_units_and_hyphenated_names_wave102() {
        // Wave 102 batch A: the `x-rate-limit-*`
        // hyphenated header family stated the same
        // window the `x-ratelimit-*` family does and
        // paced nothing, and a duration stated with
        // long units (`90 seconds`, `1 minute 30
        // seconds`) or the ISO-8601 `PT` shape parsed
        // as no wait on Retry-After and reset headers
        // alike, reopening the key inside the window.
        let o = parse(vec![
            ("x-rate-limit-limit", "100"),
            ("x-rate-limit-remaining", "0"),
            ("x-rate-limit-reset", "45"),
        ])
        .unwrap();
        assert_eq!(o.limit_requests, Some(100));
        assert_eq!(o.remaining_requests, Some(0));
        assert_eq!(o.cooldown_hint_ms(), Some(45_000));
        for raw in ["90 seconds", "1 minute 30 seconds", "PT1M30S", "90s"] {
            assert_eq!(parse_retry_after_ms(raw, NOW), Some(90_000), "{raw}");
            let o = parse(vec![("x-ratelimit-reset-requests", raw)]).unwrap();
            assert_eq!(o.reset_after_ms, Some(90_000), "{raw}");
        }
    }

    #[test]
    fn combined_ratelimit_and_x_retry_after_headers_wave103() {
        // Wave 103 batch A: the combined standard
        // `RateLimit` header (`limit=…, remaining=…,
        // reset=…`), the `x-retry-after` spelling, and
        // week/full-ISO-8601 duration waits stated the
        // same window and paced nothing, reopening the
        // key inside it.
        let o = parse(vec![("ratelimit", "limit=100, remaining=0, reset=45")]).unwrap();
        assert_eq!(o.limit_requests, Some(100));
        assert_eq!(o.remaining_requests, Some(0));
        assert_eq!(o.cooldown_hint_ms(), Some(45_000));
        let o = parse(vec![("x-retry-after", "90")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(90_000));
        let o = parse(vec![("x-retry-after-ms", "2500")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(2_500));
        let o = parse(vec![("x-rate-limit-reset-after", "45")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(45_000));
        for raw in ["1w", "P1DT2H"] {
            assert!(
                parse_retry_after_ms(raw, NOW).is_some_and(|ms| ms > 86_400_000),
                "{raw} states a wait past a day"
            );
        }
    }

    #[test]
    fn ratelimit_draft_and_retry_after_seconds_headers_wave104() {
        // Wave 104 batch A: the structured `RateLimit`
        // draft spelling (`"default";r=0;t=45`), the
        // `retry-after-seconds` header, and the
        // requests/tokens-first header order
        // (`x-ratelimit-requests-remaining`) stated the
        // same window and paced nothing.
        let o = parse(vec![("ratelimit", "\"default\";r=0;t=45")]).unwrap();
        assert_eq!(o.remaining_requests, Some(0));
        assert_eq!(o.cooldown_hint_ms(), Some(45_000));
        let o = parse(vec![("retry-after-seconds", "90")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(90_000));
        let o = parse(vec![
            ("x-ratelimit-requests-limit", "100"),
            ("x-ratelimit-requests-remaining", "0"),
            ("x-ratelimit-requests-reset", "45"),
            ("x-ratelimit-tokens-remaining", "0"),
            ("x-ratelimit-tokens-reset", "60"),
        ])
        .unwrap();
        assert_eq!(o.limit_requests, Some(100));
        assert_eq!(o.remaining_requests, Some(0));
        assert_eq!(o.remaining_tokens, Some(0));
        assert_eq!(o.cooldown_hint_ms(), Some(60_000));
    }

    #[test]
    fn rfc3339_retry_after_and_space_reset_headers_wave105() {
        // Wave 105 batch A: a `Retry-After` stated as an
        // RFC 3339 instant (the reset headers already
        // parse that shape) stated no wait, and a reset
        // stated in the space-separated RFC 3339 spelling
        // the body instant parser accepts was gated out
        // by the `T` check, reopening inside the window.
        // NOW is 2026-11-27T12:00:00Z.
        assert_eq!(
            parse_retry_after_ms("2026-11-27T12:01:05Z", NOW),
            Some(65_000)
        );
        assert_eq!(
            parse_retry_after_ms("2026-11-27T13:01:05+01:00", NOW),
            Some(65_000)
        );
        let o = parse(vec![("retry-after", "2026-11-27T12:01:05Z")]).unwrap();
        assert_eq!(o.retry_after_ms, Some(65_000));
        let o = parse(vec![("x-ratelimit-reset-requests", "2026-11-27 12:01:05Z")]).unwrap();
        assert_eq!(o.reset_after_ms, Some(65_000));
        // A past instant is "retry now", not absent.
        assert_eq!(parse_retry_after_ms("2026-11-27T11:59:00Z", NOW), Some(0));
        // Garbage still states nothing.
        assert_eq!(parse_retry_after_ms("2026-13-27T12:01:05Z", NOW), None);
    }

    #[test]
    fn retry_after_epoch_and_rfc3339_spellings_wave106() {
        // Wave 106 batch A: an epoch-shaped `Retry-After`
        // (seconds or milliseconds by magnitude, as the
        // body `retry_after` field already reads) was
        // taken as a delay of billions of seconds, and
        // an RFC 3339 instant with a lowercase `t`/`z`,
        // omitted seconds, or a colon-less offset stated
        // no wait at all. NOW is 2026-11-27T12:00:00Z.
        assert_eq!(
            parse_retry_after_ms(&(NOW / 1000 + 60).to_string(), NOW),
            Some(60_000)
        );
        assert_eq!(
            parse_retry_after_ms(&(NOW + 60_000).to_string(), NOW),
            Some(60_000)
        );
        // A past epoch is "retry now", not a huge delay.
        assert_eq!(
            parse_retry_after_ms(&(NOW / 1000 - 60).to_string(), NOW),
            Some(0)
        );
        for raw in [
            "2026-11-27t12:01:00z",
            "2026-11-27T12:01Z",
            "2026-11-27T12:01:00+0000",
            "2026-11-27T12:01:00+00",
        ] {
            assert_eq!(parse_retry_after_ms(raw, NOW), Some(60_000), "{raw}");
        }
        // A plain delay-seconds value is unchanged.
        assert_eq!(parse_retry_after_ms("45", NOW), Some(45_000));
    }

    #[test]
    fn window_suffixed_and_colon_duration_headers_wave108() {
        // Wave 108 batch A: Cerebras-style window-suffixed
        // headers (`-requests-day`, `-tokens-minute`) and
        // the Anthropic input/output token limit spellings
        // paced nothing, and a colon (TimeSpan) duration
        // on Retry-After / a reset header stated no wait
        // where the message-text colon shape already did.
        let o = parse(vec![
            ("x-ratelimit-limit-requests-day", "1000"),
            ("x-ratelimit-remaining-requests-day", "0"),
            ("x-ratelimit-reset-requests-day", "90"),
            ("x-ratelimit-limit-tokens-minute", "60000"),
            ("x-ratelimit-remaining-tokens-minute", "0"),
            ("x-ratelimit-reset-tokens-minute", "45"),
        ])
        .expect("window-suffixed headers parse");
        assert_eq!(o.limit_requests, Some(1000));
        assert_eq!(o.remaining_requests, Some(0));
        assert_eq!(o.reset_after_ms, Some(90_000));
        assert_eq!(o.limit_tokens, Some(60_000));
        assert_eq!(o.remaining_tokens, Some(0));
        assert_eq!(o.reset_tokens_after_ms, Some(45_000));
        let o = parse(vec![
            ("anthropic-ratelimit-input-tokens-limit", "50000"),
            ("anthropic-ratelimit-output-tokens-limit", "10000"),
        ])
        .expect("anthropic token limit headers parse");
        assert_eq!(o.limit_tokens, Some(10_000));
        assert_eq!(parse_retry_after_ms("00:01:30", NOW), Some(90_000));
        let o = parse(vec![("x-ratelimit-reset", "0:01:30")]).expect("colon reset parses");
        assert_eq!(o.reset_after_ms, Some(90_000));
    }

    #[test]
    fn retry_after_exponent_and_float_counts_wave109() {
        // Wave 109 batch A: a `Retry-After` stated in
        // exponent form (`1e2`, as the body/reset/ms
        // readers already accept) stated no wait, and
        // integral-float limit/remaining counts
        // (`0.0`) paced nothing, so an exhausted window
        // read as window left.
        assert_eq!(parse_retry_after_ms("1e2", NOW), Some(100_000));
        assert_eq!(parse_retry_after_ms("1.5e1", NOW), Some(15_000));
        let o = parse(vec![
            ("x-ratelimit-limit-requests", "100.0"),
            ("x-ratelimit-remaining-requests", "0.0"),
            ("x-ratelimit-reset-requests", "90"),
        ])
        .expect("float counts parse");
        assert_eq!(o.limit_requests, Some(100));
        assert_eq!(o.remaining_requests, Some(0));
        assert_eq!(o.reset_after_ms, Some(90_000));
    }

    #[test]
    fn ratelimit_header_dialects_wave118() {
        // Wave 118 batch A: the no-`x-` windowed
        // ratelimit spellings stated the same window
        // the generic no-`x-` forms already read, and
        // the hour window suffix beside day/minute
        // paced nothing.
        let o = parse(vec![
            ("ratelimit-limit-requests", "500"),
            ("ratelimit-remaining-requests", "0"),
            ("ratelimit-reset-requests", "90"),
        ])
        .expect("no-x windowed headers parse");
        assert_eq!(o.limit_requests, Some(500));
        assert_eq!(o.remaining_requests, Some(0));
        assert_eq!(o.reset_after_ms, Some(90_000));
        let o = parse(vec![
            ("rate-limit-limit-tokens", "1000"),
            ("rate-limit-remaining-tokens", "0"),
            ("rate-limit-reset-tokens", "45"),
        ])
        .expect("hyphenated no-x token headers parse");
        assert_eq!(o.limit_tokens, Some(1000));
        assert_eq!(o.remaining_tokens, Some(0));
        assert_eq!(o.reset_tokens_after_ms, Some(45_000));
        let o = parse(vec![("x-ratelimit-reset-requests-hour", "120")])
            .expect("hour window reset parses");
        assert_eq!(o.reset_after_ms, Some(120_000));
        let o = parse(vec![("x-ratelimit-reset-tokens-hour", "60")])
            .expect("hour token window reset parses");
        assert_eq!(o.reset_tokens_after_ms, Some(60_000));
    }
}
