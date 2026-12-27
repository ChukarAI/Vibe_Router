//! Errors shaped for the OpenAI-compatible surface, plus the classification
//! vocabulary every failure resolves into.
//!
//! Every failure mode is classified into an [`Outcome`] with its cooldown
//! attached, so the routing loop carries exactly one value from the
//! classifier to the health record — no intermediate struct, no drift between
//! "what we decided" and "what we stored".

use std::time::Duration;

/// A client-supplied string echoed into an error message,
/// bounded (wave 77 batch B): at most 64 chars, control
/// characters neutralised, with an ellipsis marker when
/// anything was cut — a giant key / slug / field name must
/// not mint a giant error body. Short strings pass
/// through unchanged (bar control characters).
pub fn capped_echo(value: &str) -> String {
    let mut out: String = value
        .chars()
        .take(64)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if value.chars().count() > 64 {
        out.push('…');
    }
    out
}

/// The upstream's own stated error classification, bounded
/// (wave 81 batch A): `error.code` (a code-shaped string, or
/// a numeric code as Gemini states it), `error.param`, and
/// `error.type` (else a string `error.status`, Gemini's
/// spelling). These used to be destroyed terminally, so a
/// 429 `insufficient_quota` read as a plain rate limit and a
/// 400 never named the rejected parameter. Garbage, markup,
/// and overlong values are dropped here, so every consumer
/// can echo what survives without re-validating.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpstreamErrorFields {
    /// Stated `error.code`: a bounded code-shaped string or
    /// an integer, kept as its JSON value so a numeric code
    /// stays numeric on the client envelope.
    pub code: Option<serde_json::Value>,
    /// Stated `error.param`: the rejected field name,
    /// charset- and length-bounded.
    pub param: Option<String>,
    /// Stated `error.type`, else a string `error.status`.
    pub err_type: Option<String>,
}

impl UpstreamErrorFields {
    /// Extract the bounded fields from an upstream error
    /// body (`{"error": {...}}`); anything else is empty.
    /// Wave 106 batch A: the top level and the
    /// `errors[]` / `detail` / `details` containers
    /// state the same fields, exactly as every other
    /// error reader judges them; the first bounded
    /// statement of each field wins.
    pub fn from_body(body: &serde_json::Value) -> Self {
        fn merge(fields: &mut UpstreamErrorFields, other: UpstreamErrorFields) {
            if fields.code.is_none() {
                fields.code = other.code;
            }
            if fields.param.is_none() {
                fields.param = other.param;
            }
            if fields.err_type.is_none() {
                fields.err_type = other.err_type;
            }
        }
        fn containers(fields: &mut UpstreamErrorFields, value: &serde_json::Value, depth: u32) {
            if depth > 4 {
                return;
            }
            // Wave 116 batch A: the Azure
            // `innererror` and the other standard
            // containers state the fields in their
            // entries, as every other reader judges.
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
                        merge(fields, UpstreamErrorFields::from_error_value(child));
                        containers(fields, child, depth + 1);
                    }
                    Some(serde_json::Value::Array(entries)) => {
                        for entry in entries {
                            merge(fields, UpstreamErrorFields::from_error_value(entry));
                            containers(fields, entry, depth + 1);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(entries) = value.as_array() {
                for entry in entries {
                    merge(fields, UpstreamErrorFields::from_error_value(entry));
                    containers(fields, entry, depth + 1);
                }
            }
        }
        let mut fields = match body.get("error") {
            Some(error) => Self::from_error_value(error),
            None => Self::default(),
        };
        merge(&mut fields, Self::from_error_value(body));
        if let Some(error) = body.get("error") {
            containers(&mut fields, error, 0);
        }
        containers(&mut fields, body, 0);
        fields
    }

    /// Extract the bounded fields from the `error` value
    /// itself (the in-stream converters hold that shape).
    pub fn from_error_value(error: &serde_json::Value) -> Self {
        // Wave 106 batch A: `error_code`/`errorCode` and
        // `error_type`/`errorType`/`__type`/`@type` state
        // the same code/type; a namespaced type states
        // its verdict in the final segment.
        let code = [
            "code",
            "error_code",
            "errorCode",
            // Wave 107 batch A: the status-field
            // spellings state the same code.
            "status_code",
            "statusCode",
            "http_status",
            "httpStatus",
            // Wave 109 batch A: the remaining numeric
            // field spellings.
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
            // Wave 117 batch A: Apigee errorcode and
            // subcode/reason typed field spellings.
            "errorcode",
            "error_subcode",
            "errorSubcode",
            "subcode",
            "failure_reason",
            "failureReason",
            "error_reason",
            "errorReason",
            // Wave 118 batch A: SOAP faultcode and
            // camelCase status-text typed fields.
            "faultcode",
            "faultCode",
            "statusText",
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
            "vendorStatus",
        ]
        .iter()
        .find_map(|key| match error.get(key) {
            Some(serde_json::Value::String(code)) => bounded_token(code, 64, |c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')
            })
            .map(serde_json::Value::String),
            Some(value @ serde_json::Value::Number(n)) if n.is_i64() || n.is_u64() => {
                Some(value.clone())
            }
            // A float code (`429.0`) states the
            // integer code.
            Some(serde_json::Value::Number(n)) => n
                .as_f64()
                .filter(|f| f.is_finite() && f.fract() == 0.0 && (0.0..=9999.0).contains(f))
                .map(|f| serde_json::Value::from(f as u64)),
            _ => None,
        });
        // Wave 118 batch A: param-name spellings.
        let param = [
            "param",
            "parameter",
            "param_name",
            "parameter_name",
            "field_name",
        ]
        .iter()
        .find_map(|key| error.get(key).and_then(serde_json::Value::as_str))
        .and_then(|param| {
            bounded_token(param, 128, |c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '[' | ']' | '-')
            })
        });
        let err_type = [
            "type",
            "status",
            "error_type",
            "errorType",
            "status_code",
            "statusCode",
            "http_status",
            "httpStatus",
            "__type",
            "@type",
            // Wave 109 batch A: the JS-style `name`
            // typed field and Google's `reason`.
            "name",
            "reason",
            // Wave 116 batch A: typed field spellings.
            "error_name",
            "errorName",
            "error_status",
            "errorStatus",
            "status_text",
            // Wave 117 batch A: see the code fields.
            "errorcode",
            "failure_reason",
            "failureReason",
            "error_reason",
            "errorReason",
            // Wave 118 batch A: see the code fields.
            "faultcode",
            "faultCode",
            "statusText",
            // Wave 119 batch A: capitalised
            // Tencent/Alibaba field spellings.
            "Code",
            "Type",
        ]
        .iter()
        .filter_map(|key| error.get(key).and_then(serde_json::Value::as_str))
        .find_map(|t| {
            let t = t.rsplit('#').next().unwrap_or(t);
            let t = t.rsplit('/').next().unwrap_or(t);
            // The generic envelope type states no
            // verdict and must not shadow a typed
            // `name`/`reason` beside it (wave 109
            // batch A).
            if t.eq_ignore_ascii_case("error") {
                return None;
            }
            bounded_token(t, 64, |c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')
            })
        });
        Self {
            code,
            param,
            err_type,
        }
    }

    /// The stated code as a string: a string code as-is, a
    /// numeric code stringified. Already bounded by
    /// extraction, so consumers can store/echo it directly.
    pub fn stated_code(&self) -> Option<String> {
        match &self.code {
            Some(serde_json::Value::String(code)) => Some(code.clone()),
            Some(serde_json::Value::Number(code)) => Some(code.to_string()),
            _ => None,
        }
    }

    /// The usage-row error code for this stated code
    /// (wave 82 batch B): `upstream:<stated>`. The prefix
    /// is load-bearing — the bare stated code could spoof
    /// a local non-upstream code (`daily_budget_exceeded`,
    /// `model_not_found`, …) and erase the upstream's own
    /// failure from measured aggregates, whose exclusion
    /// list matches local codes exactly.
    pub fn usage_error_code(&self) -> Option<String> {
        self.stated_code().map(|code| format!("upstream:{code}"))
    }

    /// Nothing stated survived bounding.
    pub fn is_empty(&self) -> bool {
        self.code.is_none() && self.param.is_none() && self.err_type.is_none()
    }
}

/// A stated token that is safe to echo: trimmed, non-empty,
/// at most `max` chars, every char in the caller's charset.
/// Anything else (markup, spaces, overlong) is `None`, so
/// the caller falls back to its own default.
fn bounded_token(value: &str, max: usize, allowed: impl Fn(char) -> bool) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > max || !value.chars().all(allowed) {
        None
    } else {
        Some(value.to_string())
    }
}

/// Every error the router can surface to a client or log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouterError {
    /// 400 — the request as written cannot be served.
    BadRequest(String),
    /// 400 — a stated field failed local validation
    /// (wave 93 batch C): the OpenAI envelope's `param`
    /// names that field instead of a blanket null, the
    /// way the Responses surface already did.
    BadRequestParam { message: String, param: String },
    /// 401 — missing or invalid API key.
    Unauthorized(String),
    /// 403 — valid key, not permitted.
    Forbidden(String),
    /// 404 — the model string resolved to nothing.
    ModelNotFound { requested: String, detail: String },
    /// 429 — every candidate is rate-limited (a full RPM window
    /// or an upstream 429). Candidates merely cooling down or
    /// behind an open circuit are [`Self::AllUnavailable`]
    /// (503), not a rate limit: retry policies keyed on
    /// 429-vs-503 must be able to tell "slow down" from "down".
    RateLimited {
        requested: String,
        retry_after_secs: Option<u32>,
        detail: String,
        /// The terminal upstream's stated code/param/type
        /// (wave 81 batch A); empty when the limit is local
        /// or the upstream stated nothing usable. Boxed: the
        /// fields would push every `RouterResult` past
        /// clippy's large-err bound.
        upstream: Box<UpstreamErrorFields>,
    },
    /// 429 — the configured daily spend cap is reached and no
    /// known-free candidate can serve the request. Distinct from
    /// [`Self::RateLimited`]: waiting seconds will not help, the
    /// budget resets at the UTC day boundary (or the cap is raised).
    BudgetExceeded {
        requested: String,
        detail: String,
        /// Earlier reopen of a blocked candidate that could serve
        /// once it reopens (e.g. a cooling known-free member):
        /// advertised instead of the UTC-midnight reset when it
        /// is sooner. `None` = the budget reset is the reopen.
        retry_after_secs: Option<u32>,
    },
    /// 502 — an upstream returned something we could not parse.
    BadGateway { provider: String, detail: String },
    /// 503 — all candidates failed or were blocked (cooldown,
    /// open circuit, busy canary) and none is a client error.
    /// `retry_after_secs` carries the earliest known reopen when
    /// blocking, not failure, is what stopped the chain.
    AllUnavailable {
        requested: String,
        detail: String,
        retry_after_secs: Option<u32>,
        /// The terminal upstream's stated code/param/type
        /// (wave 81 batch A); empty for local blocks.
        upstream: Box<UpstreamErrorFields>,
    },
    /// 504 — every candidate exceeded its timeout budget.
    Timeout {
        requested: String,
        detail: String,
        /// The upstream's stated `Retry-After` wait in seconds
        /// when the terminal 504 carried one (wave 48 audit:
        /// it was dropped here, unlike the 429/402/503 arms).
        retry_after_secs: Option<u32>,
        /// The terminal upstream's stated code/param/type
        /// (wave 81 batch A); empty for a plain timeout.
        upstream: Box<UpstreamErrorFields>,
    },
    /// 503 — the global concurrency gate is saturated: either
    /// the concurrent-request cap
    /// (`server.max_concurrent_requests`) or the concurrent
    /// request-body byte budget
    /// (`server.max_concurrent_body_mb`). `limit` carries the
    /// count cap either way. Distinct
    /// from [`Self::RateLimited`] (429: a model's quota window)
    /// and [`Self::AllUnavailable`] (503: candidates down): the
    /// router itself is full, the request was rejected before its
    /// body was read, and retrying shortly is the whole remedy —
    /// hence the fixed 1s `Retry-After`.
    Overloaded { limit: usize },
    /// 503 — the presenting client API key is at its own
    /// per-key concurrency cap (`limits.per_api_key`), count or
    /// byte dimension. Distinct from [`Self::Overloaded`]
    /// (the global gate: the router is full for everyone):
    /// other keys still serve, and the remedy is this key
    /// finishing or slowing its own in-flight requests.
    /// `limit` carries the per-key count cap when one is set,
    /// else the byte budget in MiB.
    ClientConcurrencyLimit { limit: usize },
    /// 429 — the presenting client API key exhausted its
    /// per-key fixed-window requests-per-minute cap
    /// (`limits.per_api_key.requests_per_minute`). Distinct
    /// from [`Self::RateLimited`] (a model's upstream quota):
    /// other keys and models are unaffected.
    ClientRateLimited {
        limit: u32,
        retry_after_secs: Option<u32>,
    },
    /// 403 — every candidate was excluded by the effective
    /// data-policy requirement (operator floor, possibly
    /// tightened per request): unknown declarations are
    /// ineligible, and there is no silent fallback to a
    /// provider the requirement excludes. `detail` counts the
    /// exclusions by reason (unknown/trains/retention/region).
    DataPolicy { requested: String, detail: String },
    /// 403 — every candidate was excluded by the effective
    /// price ceiling (operator floor, possibly tightened per
    /// request): over-ceiling and unknown-price candidates
    /// are ineligible, and there is no silent fallback to a
    /// candidate the ceiling excludes — failover must never
    /// silently escalate cost. `detail` names the ceiling
    /// and counts exclusions by reason
    /// (over_ceiling/unknown_price). 403 like
    /// [`Self::DataPolicy`]: the request is well-formed, a
    /// routing constraint excludes every candidate.
    PriceCeiling { requested: String, detail: String },
    /// 500 — an internal invariant was violated.
    Internal(String),
    /// An upstream 4xx that is the *client's* problem: passed through with
    /// the upstream's status and message, since re-writing it here would
    /// hide what the provider actually said.
    Upstream {
        status: u16,
        message: String,
        /// The upstream's stated `Retry-After` wait in seconds,
        /// when it sent one: preserved on the client response
        /// instead of being dropped with the envelope rewrite.
        retry_after_secs: Option<u32>,
        /// The upstream's stated code/param/type (wave 81
        /// batch A), echoed on the client envelope.
        upstream: Box<UpstreamErrorFields>,
    },
}

impl RouterError {
    /// The HTTP status a handler should send.
    pub fn status(&self) -> u16 {
        match self {
            RouterError::BadRequest(_) | RouterError::BadRequestParam { .. } => 400,
            RouterError::Unauthorized(_) => 401,
            RouterError::Forbidden(_) => 403,
            RouterError::ModelNotFound { .. } => 404,
            RouterError::RateLimited { .. } => 429,
            RouterError::BudgetExceeded { .. } => 429,
            RouterError::BadGateway { .. } => 502,
            RouterError::AllUnavailable { .. } => 503,
            RouterError::Timeout { .. } => 504,
            RouterError::Overloaded { .. } => 503,
            RouterError::ClientConcurrencyLimit { .. } => 503,
            RouterError::ClientRateLimited { .. } => 429,
            RouterError::DataPolicy { .. } => 403,
            RouterError::PriceCeiling { .. } => 403,
            RouterError::Internal(_) => 500,
            RouterError::Upstream { status, .. } => *status,
        }
    }

    /// The terminal upstream's stated error fields, when
    /// this variant can carry them (wave 81 batch A).
    pub fn upstream_fields(&self) -> Option<&UpstreamErrorFields> {
        match self {
            RouterError::RateLimited { upstream, .. }
            | RouterError::AllUnavailable { upstream, .. }
            | RouterError::Timeout { upstream, .. }
            | RouterError::Upstream { upstream, .. } => Some(upstream),
            _ => None,
        }
    }

    /// The OpenAI error `type` field for this error: the
    /// upstream's stated type when it survived bounding
    /// (a 401 `authentication_error` must not flatten to
    /// `invalid_request_error`), else the router default.
    pub fn error_type(&self) -> &str {
        if let Some(err_type) = self
            .upstream_fields()
            .and_then(|fields| fields.err_type.as_deref())
        {
            return err_type;
        }
        match self {
            RouterError::BadRequest(_) | RouterError::BadRequestParam { .. } => {
                "invalid_request_error"
            }
            RouterError::Unauthorized(_) => "authentication_error",
            RouterError::Forbidden(_) => "permission_error",
            RouterError::ModelNotFound { .. } => "invalid_request_error",
            RouterError::RateLimited { .. } => "rate_limit_error",
            RouterError::BudgetExceeded { .. } => "rate_limit_error",
            RouterError::BadGateway { .. } => "server_error",
            RouterError::AllUnavailable { .. } => "server_error",
            RouterError::Overloaded { .. } => "server_error",
            RouterError::ClientConcurrencyLimit { .. } => "server_error",
            RouterError::ClientRateLimited { .. } => "rate_limit_error",
            RouterError::Timeout { .. } => "server_error",
            RouterError::DataPolicy { .. } => "permission_error",
            RouterError::PriceCeiling { .. } => "permission_error",
            RouterError::Internal(_) => "server_error",
            RouterError::Upstream { status, .. } => {
                if *status >= 500 {
                    "server_error"
                } else {
                    "invalid_request_error"
                }
            }
        }
    }

    /// The OpenAI error `code` field for this error.
    pub fn code(&self) -> &'static str {
        match self {
            RouterError::BadRequest(_) | RouterError::BadRequestParam { .. } => "bad_request",
            RouterError::Unauthorized(_) => "invalid_api_key",
            RouterError::Forbidden(_) => "permission_denied",
            RouterError::ModelNotFound { .. } => "model_not_found",
            RouterError::RateLimited { .. } => "rate_limit_exceeded",
            RouterError::BudgetExceeded { .. } => "daily_budget_exceeded",
            RouterError::BadGateway { .. } => "bad_gateway",
            RouterError::AllUnavailable { .. } => "service_unavailable",
            RouterError::Overloaded { .. } => "overloaded",
            RouterError::ClientConcurrencyLimit { .. } => "client_concurrency_limit",
            RouterError::ClientRateLimited { .. } => "client_rate_limit_exceeded",
            RouterError::Timeout { .. } => "gateway_timeout",
            RouterError::DataPolicy { .. } => "data_policy",
            RouterError::PriceCeiling { .. } => "price_ceiling",
            RouterError::Internal(_) => "internal_server_error",
            RouterError::Upstream { .. } => "upstream_error",
        }
    }

    /// The client envelope's `code`: the upstream's stated
    /// code (string or numeric) when present, else the
    /// router default from [`Self::code`].
    pub fn code_value(&self) -> serde_json::Value {
        match self
            .upstream_fields()
            .and_then(|fields| fields.code.clone())
        {
            Some(code) => code,
            None => serde_json::Value::String(self.code().to_string()),
        }
    }

    /// The usage-row error code for this error (wave 82
    /// batch B): `upstream:<stated>` when the terminal
    /// upstream stated a code (see
    /// [`UpstreamErrorFields::usage_error_code`]), else
    /// the router's own [`Self::code`]. Booking sites use
    /// this, never `code()` alone: that destroyed the
    /// stated classification (`insufficient_quota` booked
    /// as a plain `rate_limit_exceeded`).
    pub fn usage_error_code(&self) -> String {
        self.upstream_fields()
            .and_then(|fields| fields.usage_error_code())
            .unwrap_or_else(|| self.code().to_string())
    }

    /// The upstream's stated rejected parameter, when it
    /// survived bounding.
    pub fn param(&self) -> Option<&str> {
        if let RouterError::BadRequestParam { param, .. } = self {
            return Some(param);
        }
        self.upstream_fields()
            .and_then(|fields| fields.param.as_deref())
    }

    /// Human-readable message, safe to hand back to the client.
    pub fn message(&self) -> String {
        match self {
            RouterError::BadRequest(m) => m.clone(),
            RouterError::BadRequestParam { message, .. } => message.clone(),
            RouterError::Unauthorized(m) => m.clone(),
            RouterError::Forbidden(m) => m.clone(),
            RouterError::ModelNotFound { requested, detail } => {
                format!("Model `{requested}` not found: {detail}")
            }
            RouterError::RateLimited {
                requested, detail, ..
            } => format!("Model `{requested}` is rate-limited: {detail}"),
            RouterError::BudgetExceeded {
                requested, detail, ..
            } => {
                format!("Daily budget exceeded for `{requested}`: {detail}")
            }
            RouterError::BadGateway { provider, detail } => {
                format!("Upstream provider `{provider}` returned an invalid response: {detail}")
            }
            RouterError::AllUnavailable {
                requested, detail, ..
            } => {
                format!("No candidate for `{requested}` could serve the request: {detail}")
            }
            RouterError::Timeout {
                requested, detail, ..
            } => {
                format!("Request for `{requested}` timed out: {detail}")
            }
            RouterError::Overloaded { limit } => format!(
                "Server is at its concurrency limit ({limit} concurrent \
                 requests max, request-body byte budget included); retry shortly"
            ),
            RouterError::ClientConcurrencyLimit { limit } => format!(
                "Your API key is at its per-key concurrency limit ({limit}); \
                 other keys are unaffected — retry shortly"
            ),
            RouterError::ClientRateLimited { limit, .. } => format!(
                "Your API key exceeded its per-key rate limit \
                 ({limit} requests per minute); other keys are unaffected"
            ),
            RouterError::DataPolicy { requested, detail } => {
                format!("No candidate for `{requested}` satisfies the data-policy requirement: {detail}")
            }
            RouterError::PriceCeiling { requested, detail } => {
                format!("No candidate for `{requested}` satisfies the price ceiling: {detail}")
            }
            RouterError::Internal(m) => m.clone(),
            RouterError::Upstream { message, .. } => message.clone(),
        }
    }

    /// `Retry-After` seconds this error advertises, if any.
    ///
    /// Always clamped to `1..=86400`: a stored 0 would tell clients
    /// to retry instantly into the same wall, and an unbounded
    /// upstream-derived figure (near `u32::MAX`) is not a hint any
    /// client can act on. One day matches the budget reset horizon.
    pub fn retry_after_secs(&self) -> Option<u32> {
        match self {
            RouterError::RateLimited {
                retry_after_secs, ..
            }
            | RouterError::AllUnavailable {
                retry_after_secs, ..
            }
            | RouterError::Upstream {
                retry_after_secs, ..
            }
            | RouterError::Timeout {
                retry_after_secs, ..
            } => retry_after_secs.map(|s| s.clamp(1, 86_400)),
            // The daily budget resets at the UTC day boundary, so
            // the honest hint is the time until the next UTC
            // midnight — a client retrying sooner can only fail
            // the same way (unless the cap is raised).
            // Saturation drains as in-flight requests finish; 1s
            // is the honest fixed hint (no queue to estimate).
            RouterError::Overloaded { .. } => Some(1),
            // Per-key saturation drains as this key's in-flight
            // requests finish; same honest fixed 1s hint.
            RouterError::ClientConcurrencyLimit { .. } => Some(1),
            RouterError::ClientRateLimited {
                retry_after_secs, ..
            } => retry_after_secs.map(|s| s.clamp(1, 86_400)),
            RouterError::BudgetExceeded {
                retry_after_secs, ..
            } => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let midnight = secs_until_utc_midnight(now);
                Some(retry_after_secs.map_or(midnight, |s| s.min(midnight).max(1)))
            }
            _ => None,
        }
    }

    /// Serialize into the OpenAI error envelope.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "error": {
                "message": self.message(),
                "type": self.error_type(),
                "code": self.code_value(),
                "param": self.param(),
            }
        })
    }
}

/// Seconds from `now_unix` until the next UTC midnight, in
/// `1..=86400` (exactly midnight advertises a full day: the
/// budget that just reset cannot be the one that failed).
fn secs_until_utc_midnight(now_unix: u64) -> u32 {
    (86_400 - (now_unix % 86_400)) as u32
}

impl std::fmt::Display for RouterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.status(), self.message())
    }
}

impl std::error::Error for RouterError {}

/// Result alias used across crates.
pub type RouterResult<T> = Result<T, RouterError>;

/// The result of attempting one candidate — the single value that flows from
/// the classifier into health accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 2xx, response delivered. Resets the model's failure state.
    Success,
    /// Step aside and try the next candidate. Carries the cooldown decision
    /// so `vibe-router-health` stores what was decided, unchanged.
    Fallback(Fallback),
    /// Request-scoped error: the provider is fine, hand this back.
    ClientError { status: u16 },
    /// Account-scoped error (dead key, 401/403): step aside and
    /// try the next candidate, but do NOT cool this candidate —
    /// the fault is the credential the transport already rotated
    /// past, and cooling the whole model would lock out its
    /// healthy keys. Distinct from [`Outcome::ClientError`],
    /// which stops the chain because the *request* is bad.
    FailoverNoCooldown { status: u16 },
    /// Candidate-scoped context overflow: the request exceeds
    /// this candidate's context window (400/413 wording), so a
    /// candidate with a larger stated window may serve it.
    /// Fail over preferring larger windows; do NOT cool this
    /// candidate — it is healthy for smaller requests, and
    /// the fault is neither the provider's nor, while a larger
    /// window remains in the chain, the client's. Distinct
    /// from [`Outcome::ClientError`], which stops the chain
    /// because no other candidate could serve the request
    /// either.
    ContextOverflow { status: u16 },
    /// No usable response within the timeout budget.
    TimedOut,
}

/// How widely a fallback cooldown applies (wave 89 batch B).
///
/// `Model` (the default) cools only the candidate that failed:
/// a model-specific rate limit, a dead catalog entry, a
/// content refusal. `Provider` is reserved for clear
/// account/provider quota evidence (free allowance exhausted,
/// account/org/project quota, inference/account blocked or
/// suspended, insufficient credits/balance, billing disabled,
/// bare 402): every sibling model on that provider shares the
/// dead account, so health cools the provider and the driver
/// skips siblings in the same walk instead of burning the
/// attempt cap contacting each one. Provider scope is gated
/// to pool-less candidates at record time (see the driver):
/// a pooled provider rotates keys/accounts inside one attempt,
/// so one key's quota verdict must not cool the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CooldownScope {
    #[default]
    Model,
    Provider,
}

/// Why a candidate should step aside, and for how long.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fallback {
    pub status: u16,
    /// Whether the cooldown cools this model only or the
    /// whole provider account (see [`CooldownScope`]).
    pub scope: CooldownScope,
    /// `None` means "no rule-specific duration; the health store applies its
    /// transient default".
    pub cooldown: Option<Duration>,
    /// `Some(n)` stores the new exponential-backoff level; `None` means "do
    /// not touch the stored level".
    pub backoff_level: Option<u32>,
}

impl Fallback {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            scope: CooldownScope::Model,
            cooldown: None,
            backoff_level: None,
        }
    }

    pub fn with_cooldown(mut self, d: Duration) -> Self {
        self.cooldown = Some(d);
        self
    }

    pub fn with_backoff(mut self, level: u32) -> Self {
        self.backoff_level = Some(level);
        self
    }

    pub fn with_scope(mut self, scope: CooldownScope) -> Self {
        self.scope = scope;
        self
    }

    /// True when this verdict cools the whole provider
    /// account, not just the candidate model.
    pub fn is_provider_scope(&self) -> bool {
        self.scope == CooldownScope::Provider
    }
}

impl Outcome {
    pub fn fallback(status: u16) -> Self {
        Outcome::Fallback(Fallback::new(status))
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Outcome::Success)
    }

    /// True when this is a provider-scope fallback verdict
    /// (see [`CooldownScope::Provider`]).
    pub fn is_provider_scope_fallback(&self) -> bool {
        matches!(self, Outcome::Fallback(f) if f.is_provider_scope())
    }

    /// Downgrade a provider-scope fallback to model scope:
    /// the pooled-provider gate (key rotation may still find
    /// a healthy account, so the provider must not cool).
    /// Every other verdict is unchanged.
    pub fn downgrade_to_model_scope(self) -> Self {
        match self {
            Outcome::Fallback(f) if f.is_provider_scope() => {
                Outcome::Fallback(f.with_scope(CooldownScope::Model))
            }
            other => other,
        }
    }

    /// The status code to surface if nothing else works.
    pub fn status(&self) -> u16 {
        match self {
            Outcome::Success => 200,
            Outcome::Fallback(f) => f.status,
            Outcome::ClientError { status } => *status,
            Outcome::FailoverNoCooldown { status } => *status,
            Outcome::ContextOverflow { status } => *status,
            Outcome::TimedOut => 504,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_is_clamped_to_sane_range() {
        let zero = RouterError::RateLimited {
            requested: "m".into(),
            retry_after_secs: Some(0),
            detail: "d".into(),
            upstream: Box::default(),
        };
        assert_eq!(zero.retry_after_secs(), Some(1));
        let huge = RouterError::AllUnavailable {
            requested: "m".into(),
            detail: "d".into(),
            retry_after_secs: Some(u32::MAX),
            upstream: Box::default(),
        };
        assert_eq!(huge.retry_after_secs(), Some(86_400));
        let normal = RouterError::RateLimited {
            requested: "m".into(),
            retry_after_secs: Some(30),
            detail: "d".into(),
            upstream: Box::default(),
        };
        assert_eq!(normal.retry_after_secs(), Some(30));
        let none = RouterError::RateLimited {
            requested: "m".into(),
            retry_after_secs: None,
            detail: "d".into(),
            upstream: Box::default(),
        };
        assert_eq!(none.retry_after_secs(), None);
    }

    #[test]
    fn upstream_error_fields_are_bounded() {
        // Wave 81 batch A: stated fields survive only in
        // bounded, echo-safe shape.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({"error": {
            "code": 429, "status": "RESOURCE_EXHAUSTED",
            "param": "messages[0].content"}}));
        assert_eq!(fields.code, Some(serde_json::json!(429)));
        assert_eq!(fields.err_type.as_deref(), Some("RESOURCE_EXHAUSTED"));
        assert_eq!(fields.param.as_deref(), Some("messages[0].content"));
        for body in [
            serde_json::json!({"error": {"code": "<b>x</b>", "type": "a b",
                "param": "a/b"}}),
            serde_json::json!({"error": {"code": "x".repeat(65),
                "param": "y".repeat(129)}}),
            serde_json::json!({"error": {"code": 1.5}}),
            serde_json::json!({"error": "boom"}),
            serde_json::json!({}),
        ] {
            assert!(UpstreamErrorFields::from_body(&body).is_empty(), "{body}");
        }
    }

    #[test]
    fn upstream_error_fields_containers_and_spellings_wave106() {
        // Wave 106 batch A: terminal fidelity read only
        // `error.code`/`type`/`status`, so a verdict
        // stated at the top level, in `errors[]` /
        // `detail`, or as `error_code` / `__type` lost
        // its stated code/type on the terminal body and
        // usage row, where every other reader judges
        // those containers/spellings.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "code": "insufficient_quota", "type": "billing_error",
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_quota"));
        assert_eq!(fields.err_type.as_deref(), Some("billing_error"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": {"message": "Request failed"},
            "errors": [{"code": "rate_limit_exceeded", "type": "rate_limit_error"}],
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(fields.err_type.as_deref(), Some("rate_limit_error"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": {"message": "Request failed", "error_code": "insufficient_balance"},
        }));
        assert_eq!(
            fields.stated_code().as_deref(),
            Some("insufficient_balance")
        );
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "__type": "com.amazonaws.bedrock#ThrottlingException", "message": "slow down",
        }));
        assert_eq!(fields.err_type.as_deref(), Some("ThrottlingException"));
        // Bounded shape still governs every spelling.
        assert!(UpstreamErrorFields::from_body(&serde_json::json!({
            "errors": [{"code": "<b>x</b>"}],
        }))
        .is_empty());
    }

    #[test]
    fn upstream_error_fields_object_array_containers_wave107() {
        // Wave 107 batch A: `errors` as one object,
        // `detail` as an array, and a numeric verdict
        // stated as `status_code` / a float code lost
        // the stated code/type terminally, where the
        // classifier readers judge those shapes.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "errors": {"code": "insufficient_quota", "type": "billing_error"},
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_quota"));
        assert_eq!(fields.err_type.as_deref(), Some("billing_error"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "detail": [{"code": "rate_limit_exceeded"}],
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("rate_limit_exceeded"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": {"message": "nope", "status_code": 429.0},
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("429"));
    }

    #[test]
    fn usage_error_code_prefixes_the_stated_code() {
        // Wave 82 batch B: stated string/numeric codes book
        // prefixed; no stated code keeps the router code.
        let rate_limited = |body: serde_json::Value| RouterError::RateLimited {
            requested: "m".into(),
            retry_after_secs: None,
            detail: "d".into(),
            upstream: Box::new(UpstreamErrorFields::from_body(&body)),
        };
        assert_eq!(
            rate_limited(serde_json::json!({"error": {"code": "insufficient_quota"}}))
                .usage_error_code(),
            "upstream:insufficient_quota"
        );
        assert_eq!(
            rate_limited(serde_json::json!({"error": {"code": "daily_budget_exceeded"}}))
                .usage_error_code(),
            "upstream:daily_budget_exceeded",
            "a hostile stated code cannot spoof the local exclusion"
        );
        assert_eq!(
            rate_limited(serde_json::json!({"error": {"code": 429}})).usage_error_code(),
            "upstream:429"
        );
        assert_eq!(
            rate_limited(serde_json::json!({"error": {"message": "slow down"}})).usage_error_code(),
            "rate_limit_exceeded"
        );
        assert_eq!(
            RouterError::DataPolicy {
                requested: "m".into(),
                detail: "d".into(),
            }
            .usage_error_code(),
            "data_policy",
            "local refusals keep their exact local code"
        );
    }

    #[test]
    fn forbidden_is_a_permission_error_not_quota() {
        let err = RouterError::Forbidden("nope".into());
        assert_eq!(err.status(), 403);
        assert_eq!(err.error_type(), "permission_error");
        assert_eq!(err.code(), "permission_denied");
    }

    #[test]
    fn error_fields_container_and_spelling_parity_wave109() {
        // Wave 109 batch A: the typed envelope fields
        // lagged every other error reader — a code/type
        // stated only in GraphQL `extensions`, an
        // `error` array, or a double-nested `error.error`
        // was destroyed terminally, as were the
        // `err_code`/`http_code` numeric spellings and
        // the JS-style `name` typed field.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "errors": [{"message": "slow", "extensions": {"code": "insufficient_quota", "type": "billing_error"}}]
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_quota"));
        assert_eq!(fields.err_type.as_deref(), Some("billing_error"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": [{"code": "invalid_api_key", "type": "authentication_error"}]
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("invalid_api_key"));
        assert_eq!(fields.err_type.as_deref(), Some("authentication_error"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": {"error": {"err_code": 429, "type": "error", "name": "RateLimitError"}}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("429"));
        assert_eq!(fields.err_type.as_deref(), Some("RateLimitError"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": {"http_code": 401, "reason": "invalid_api_key"}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("401"));
        assert_eq!(fields.err_type.as_deref(), Some("invalid_api_key"));
    }

    #[test]
    fn error_fields_container_and_spelling_parity_wave118() {
        // Wave 118 batch A: the SOAP faultcode and
        // camelCase container spellings stated the
        // code/type where the upstream-fields reader
        // judged nothing, and the param-name spellings
        // destroyed the rejected field name.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "fault": {"faultstring": "slow", "faultcode": "insufficient_quota"}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_quota"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": {"innerError": {"code": "invalid_api_key", "statusText": "authentication_error"}}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("invalid_api_key"));
        assert_eq!(fields.err_type.as_deref(), Some("authentication_error"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": {"root_cause": {"code": "insufficient_quota", "param_name": "temperature"}}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_quota"));
        assert_eq!(fields.param.as_deref(), Some("temperature"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": {"code": "invalid_request", "field_name": "messages"}
        }));
        assert_eq!(fields.param.as_deref(), Some("messages"));
    }

    #[test]
    fn error_fields_capitalised_envelope_parity_wave119() {
        // Wave 119 batch A: the capitalised
        // Tencent/Alibaba `Response.Error.Code` envelope
        // (and the top-level `Code` spelling) stated the
        // code/type where the upstream-fields reader
        // judged nothing, as every other error reader
        // judged it.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "Response": {"Error": {"Code": "insufficient_quota", "Message": "quota exceeded"}}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_quota"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "Code": "invalid_api_key", "Message": "bad key"
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("invalid_api_key"));
    }
    #[test]
    fn error_fields_category_and_decline_code_wave120() {
        // Wave 120 batch A: HubSpot's `category` and
        // Stripe's `decline_code` stated the typed
        // verdict where the upstream-fields reader
        // judged nothing, as every other error reader
        // judged it.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "status": "error", "category": "RATE_LIMITS", "message": "slow"
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("RATE_LIMITS"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error": {"decline_code": "insufficient_funds", "message": "declined"}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_funds"));
    }

    #[test]
    fn error_fields_response_and_exception_type_wave121() {
        // Wave 121 batch A: the Responses-API
        // `response.error` and gateway `upstream_error`
        // containers, and the exception-type /
        // error-class typed fields, stated the code
        // where the upstream-fields reader judged
        // nothing, as every other error reader judged
        // them.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "response": {"error": {"code": "rate_limit_exceeded", "message": "slow"}}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("rate_limit_exceeded"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "upstream_error": {"type": "insufficient_quota", "message": "quota exceeded"}
        }));
        assert_eq!(fields.err_type.as_deref(), Some("insufficient_quota"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "exception_type": "insufficient_quota", "message": "quota exceeded"
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_quota"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error_class": "invalid_api_key", "message": "bad key"
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("invalid_api_key"));
    }

    #[test]
    fn error_fields_error_response_and_err_type_wave122() {
        // Wave 122 batch A: the `error_response` /
        // `inner_exception` / `gateway_error`
        // containers and the err-type /
        // upstream-status typed fields stated the
        // code where the upstream-fields reader
        // judged nothing, as every other error
        // reader judged them.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "error_response": {"code": "rate_limit_exceeded", "message": "slow"}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("rate_limit_exceeded"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "inner_exception": {"code": "invalid_api_key", "message": "bad key"}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("invalid_api_key"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "gateway_error": {"type": "insufficient_quota", "message": "quota exceeded"}
        }));
        assert_eq!(fields.err_type.as_deref(), Some("insufficient_quota"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "err_type": "insufficient_quota", "message": "quota exceeded"
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_quota"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "upstream_status": "invalid_api_key", "message": "bad key"
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("invalid_api_key"));
    }

    #[test]
    fn error_fields_problem_container_and_kind_wave123() {
        // Wave 123 batch A: the `problem` / `failure` /
        // `child_error` containers and the kind /
        // result-code / downstream-code typed fields
        // stated the code where the upstream-fields
        // reader judged nothing, as every other error
        // reader judged them.
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "problem": {"code": "rate_limit_exceeded", "message": "slow"}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("rate_limit_exceeded"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "child_error": {"code": "invalid_api_key", "message": "bad key"}
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("invalid_api_key"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "kind": "insufficient_quota", "message": "quota exceeded"
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("insufficient_quota"));
        let fields = UpstreamErrorFields::from_body(&serde_json::json!({
            "downstream_code": "invalid_api_key", "message": "bad key"
        }));
        assert_eq!(fields.stated_code().as_deref(), Some("invalid_api_key"));
    }
    #[test]
    fn error_fields_camel_and_chain_wave125() {
        // Wave 125 batch A: the error_chain /
        // errordetails containers, an object-shaped
        // error_detail container, and the camel twins
        // of the error/failure-reason typed fields
        // stated the code where the upstream-fields
        // reader judged nothing, as every other error
        // reader judged their twins.
        for (body, want) in [
            (
                serde_json::json!({"error_chain": [{"code": "insufficient_quota"}]}),
                "insufficient_quota",
            ),
            (
                serde_json::json!({"errordetails": [{"code": "invalid_api_key"}]}),
                "invalid_api_key",
            ),
            (
                serde_json::json!({"error_detail": {"code": "insufficient_quota"}}),
                "insufficient_quota",
            ),
            (
                serde_json::json!({"errorReason": "insufficient_quota", "message": "x"}),
                "insufficient_quota",
            ),
            (
                serde_json::json!({"failureReason": "invalid_api_key", "message": "x"}),
                "invalid_api_key",
            ),
        ] {
            let fields = UpstreamErrorFields::from_body(&body);
            assert_eq!(fields.stated_code().as_deref(), Some(want), "{body}");
        }
    }
}
