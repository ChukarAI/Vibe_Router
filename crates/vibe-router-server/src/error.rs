//! Router errors to OpenAI-shaped HTTP responses.
//!
//! One function, one place: no handler ever invents a status code or an
//! error body shape. Every response carries the OpenAI envelope
//! (`error.message` / `type` / `code`) so clients that switch to Vibe Router
//! from another gateway see the format they already parse.
//!
//! The one addition is `Retry-After` when we genuinely know a cooldown
//! expiry — an honest, numeric hint beats a generic 503.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use vibe_router_core::RouterError;

/// Convert a router error into the client response.
pub fn into_response(err: &RouterError) -> Response {
    let status = StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut resp = (status, Json(err.to_json())).into_response();
    // RFC 7235 §3.1: a 401 must carry the challenge.
    // Wave 102 batch C: every surface answered 401 with
    // no `WWW-Authenticate`, so a generic HTTP client
    // could not tell which scheme the key rides in.
    if status == StatusCode::UNAUTHORIZED {
        resp.headers_mut().insert(
            axum::http::header::WWW_AUTHENTICATE,
            axum::http::HeaderValue::from_static("Bearer realm=\"vibe-router\""),
        );
    }
    if let Some(secs) = err.retry_after_secs() {
        if let Ok(v) = axum::http::HeaderValue::from_str(&secs.to_string()) {
            resp.headers_mut()
                .insert(axum::http::header::RETRY_AFTER, v);
        }
    }
    resp
}

/// Extension trait so handlers can write `?`-style expressions.
pub trait RouterErrorExt {
    fn into_http(self) -> Response;
}

impl RouterErrorExt for RouterError {
    fn into_http(self) -> Response {
        into_response(&self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_for_every_error_variant() {
        let cases = [
            (RouterError::BadRequest("x".into()), 400),
            (RouterError::Unauthorized("x".into()), 401),
            (RouterError::Forbidden("x".into()), 403),
            (
                RouterError::ModelNotFound {
                    requested: "m".into(),
                    detail: "d".into(),
                },
                404,
            ),
            (
                RouterError::RateLimited {
                    requested: "m".into(),
                    retry_after_secs: None,
                    detail: "d".into(),
                    upstream: Box::default(),
                },
                429,
            ),
            (
                RouterError::BadGateway {
                    provider: "p".into(),
                    detail: "d".into(),
                },
                502,
            ),
            (
                RouterError::AllUnavailable {
                    requested: "m".into(),
                    detail: "d".into(),
                    retry_after_secs: None,
                    upstream: Box::default(),
                },
                503,
            ),
            (
                RouterError::Timeout {
                    requested: "m".into(),
                    detail: "d".into(),
                    retry_after_secs: None,
                    upstream: Box::default(),
                },
                504,
            ),
            (RouterError::Overloaded { limit: 32 }, 503),
            (RouterError::ClientConcurrencyLimit { limit: 2 }, 503),
            (
                RouterError::ClientRateLimited {
                    limit: 60,
                    retry_after_secs: Some(30),
                },
                429,
            ),
            (RouterError::Internal("x".into()), 500),
        ];
        for (err, want) in cases {
            assert_eq!(err.status(), want, "status for {err:?}");
            let resp = into_response(&err);
            assert_eq!(resp.status().as_u16(), want, "http status for {err:?}");
        }
    }

    /// Wave 102 batch C: a 401 must carry
    /// `WWW-Authenticate` (RFC 7235 §3.1 requires the
    /// challenge on every 401). The live first-touch
    /// probe showed 401s on every surface with no
    /// challenge header, so a generic HTTP client could
    /// not tell which scheme the key rides in.
    #[test]
    fn unauthorized_carries_www_authenticate_wave102() {
        let resp = into_response(&RouterError::Unauthorized("x".into()));
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let challenge = resp
            .headers()
            .get(axum::http::header::WWW_AUTHENTICATE)
            .expect("401 carries WWW-Authenticate")
            .to_str()
            .unwrap();
        assert!(challenge.starts_with("Bearer"), "{challenge}");
        // No challenge on non-401 errors: it would invite
        // a credential retry the status does not ask for.
        let resp = into_response(&RouterError::BadRequest("x".into()));
        assert!(
            resp.headers()
                .get(axum::http::header::WWW_AUTHENTICATE)
                .is_none(),
            "400 carries no challenge"
        );
    }

    #[test]
    fn envelope_shape_is_openai() {
        let err = RouterError::ModelNotFound {
            requested: "ghost/m".into(),
            detail: "no such provider".into(),
        };
        let v = err.to_json();
        assert_eq!(v["error"]["type"], "invalid_request_error");
        assert_eq!(v["error"]["code"], "model_not_found");
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.contains("ghost/m"), "{msg}");
    }

    #[test]
    fn rate_limit_sets_retry_after() {
        let err = RouterError::RateLimited {
            requested: "m".into(),
            retry_after_secs: Some(7),
            detail: "d".into(),
            upstream: Box::default(),
        };
        let resp = into_response(&err);
        assert_eq!(resp.status().as_u16(), 429);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::RETRY_AFTER)
                .map(|v| v.to_str().unwrap()),
            Some("7")
        );
    }

    #[test]
    fn budget_exceeded_sets_retry_after_to_utc_midnight() {
        let err = RouterError::BudgetExceeded {
            requested: "m".into(),
            detail: "cap reached".into(),
            retry_after_secs: None,
        };
        let resp = into_response(&err);
        assert_eq!(resp.status().as_u16(), 429);
        let secs: u32 = resp
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .expect("budget 429 advertises the UTC reset")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=86_400).contains(&secs), "retry-after {secs}");
    }

    #[test]
    fn overloaded_is_503_with_retry_after_1() {
        // Saturation is not a rate limit (429) and not a down
        // candidate: 503, code `overloaded`, fixed 1s hint.
        let err = RouterError::Overloaded { limit: 1 };
        let resp = into_response(&err);
        assert_eq!(resp.status().as_u16(), 503);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::RETRY_AFTER)
                .map(|v| v.to_str().unwrap()),
            Some("1")
        );
        let v = err.to_json();
        assert_eq!(v["error"]["code"], "overloaded");
        assert_eq!(v["error"]["type"], "server_error");
    }

    #[test]
    fn client_limit_errors_have_distinct_codes_and_retry_after() {
        let err = RouterError::ClientConcurrencyLimit { limit: 2 };
        let resp = into_response(&err);
        assert_eq!(resp.status().as_u16(), 503);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::RETRY_AFTER)
                .map(|v| v.to_str().unwrap()),
            Some("1")
        );
        assert_eq!(err.to_json()["error"]["code"], "client_concurrency_limit");

        let err = RouterError::ClientRateLimited {
            limit: 60,
            retry_after_secs: Some(30),
        };
        let resp = into_response(&err);
        assert_eq!(resp.status().as_u16(), 429);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::RETRY_AFTER)
                .map(|v| v.to_str().unwrap()),
            Some("30")
        );
        assert_eq!(err.to_json()["error"]["code"], "client_rate_limit_exceeded");
        assert_eq!(err.to_json()["error"]["type"], "rate_limit_error");
    }

    #[test]
    fn no_retry_after_when_unknown() {
        let err = RouterError::RateLimited {
            requested: "m".into(),
            retry_after_secs: None,
            detail: "d".into(),
            upstream: Box::default(),
        };
        let resp = into_response(&err);
        assert!(resp
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .is_none());
    }

    #[test]
    fn upstream_passthrough_keeps_provider_status() {
        let err = RouterError::Upstream {
            status: 400,
            message: "context length exceeded".into(),
            retry_after_secs: None,
            upstream: Box::default(),
        };
        assert_eq!(into_response(&err).status().as_u16(), 400);
        assert_eq!(err.to_json()["error"]["message"], "context length exceeded");
    }
}
