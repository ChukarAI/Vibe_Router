//! Configuration errors.

use thiserror::Error;

#[derive(Debug, Clone, Error)]
pub enum ConfigError {
    #[error("cannot read config `{path}`: {reason}")]
    Read { path: String, reason: String },

    #[error("cannot parse config `{path}`: {reason}")]
    Parse { path: String, reason: String },

    #[error("invalid config: {0}")]
    Invalid(String),

    #[error("combo `{combo}` refers to unknown model `{model}`")]
    UnknownModel { combo: String, model: String },
}

impl ConfigError {
    pub fn read(path: &str, source: impl std::fmt::Display) -> Self {
        ConfigError::Read {
            path: sanitize_error_text(path),
            reason: sanitize_error_reason(&source.to_string()),
        }
    }

    pub fn parse(path: &str, source: impl std::fmt::Display) -> Self {
        ConfigError::Parse {
            path: sanitize_error_text(path),
            reason: sanitize_error_reason(&redact_parse_reason(&source.to_string())),
        }
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        // Validation messages echo operator values
        // (host, origin, combo, URL; wave 122 batch
        // C): a control-carrying value injected fake
        // lines / terminal escapes into the startup
        // log, the wave-121 path class one layer in.
        // Sanitise at construction so every present
        // and future echo is inert.
        ConfigError::Invalid(sanitize_error_text(&msg.into()))
    }

    pub fn unknown_model(combo: &str, model: &str) -> Self {
        ConfigError::UnknownModel {
            combo: sanitize_error_text(combo),
            model: sanitize_error_text(model),
        }
    }
}

pub type ConfigResult<T> = Result<T, ConfigError>;

/// Operator-supplied text echoed in startup errors
/// (wave 121 batch C for paths, wave 122 batch C for
/// values): a newline/ESC in the file name or a
/// config value injected fake lines / terminal
/// escapes into the log. Control and bidi/zero-width
/// format characters display as `?`, matching the
/// CLI's terminal sanitizer.
pub(crate) fn sanitize_error_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
            {
                '?'
            } else {
                c
            }
        })
        .collect()
}

/// The multiline twin for parse/read reasons, whose
/// own newlines and tabs are the diagnostic frame:
/// everything else control/bidi displays as `?`.
fn sanitize_error_reason(text: &str) -> String {
    text.chars()
        .map(|c| {
            if (c.is_control() && c != '\n' && c != '\t')
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
            {
                '?'
            } else {
                c
            }
        })
        .collect()
}

impl From<toml::de::Error> for ConfigError {
    fn from(e: toml::de::Error) -> Self {
        ConfigError::Parse {
            path: "<unknown>".into(),
            reason: sanitize_error_reason(&redact_parse_reason(&e.to_string())),
        }
    }
}

/// True when a TOML key names secret material (or a container
/// that routinely carries it: provider `headers`, any `*_url`
/// with embedded userinfo/query credentials). Matching is on
/// the key spelling only, never the value.
fn secret_bearing_key(key: &str) -> bool {
    let key = key.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
    [
        "key",
        "secret",
        "password",
        "passwd",
        "token",
        "auth",
        "credential",
        "headers",
        "url",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

/// Replace the contents of every quoted span in `line` with
/// `<redacted>`, keeping the quote characters and all other
/// structure. Backslash escapes inside double quotes are
/// honoured so an escaped quote does not end the span early.
fn mask_quoted(line: &str, single: bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' || (single && c == '\'') {
            out.push(c);
            let mut escaped = false;
            let mut closed = false;
            for inner in chars.by_ref() {
                if inner == c && !escaped {
                    closed = true;
                    break;
                }
                escaped = c == '"' && inner == '\\' && !escaped;
            }
            out.push_str("<redacted>");
            if closed {
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Redact a TOML parse error before it reaches a terminal or
/// log (wave 84 batch C): the raw error echoes the offending
/// source line, so a syntax error on an `api_keys` /
/// `admin_keys` / provider-secret line printed the literal
/// key, and a type error echoed it again in the message
/// (`invalid type: string "..."`). Line/column, the snippet
/// frame, and the diagnostic wording survive; values do not:
///
/// * an assignment whose key names secret material has its
///   whole value replaced (quoted or not);
/// * quoted spans on snippet lines are masked (a multi-line
///   array's continuation line names no key);
/// * double-quoted spans in message lines are masked (the
///   serde type-error echo). Single-quoted field names in
///   messages (`unknown field 'host'`) are not values and
///   stay readable.
fn redact_parse_reason(reason: &str) -> String {
    reason
        .lines()
        .map(|line| {
            // Snippet lines look like `2 | api_keys = [...]`
            // (the caret line is `  | ^^^`).
            let snippet = line.split_once('|').filter(|(head, _)| {
                head.trim().chars().all(|c| c.is_ascii_digit()) && !head.trim().is_empty()
            });
            if let Some((head, rest)) = snippet {
                if let Some((key, _value)) = rest.split_once('=') {
                    if secret_bearing_key(key) {
                        return format!("{head}|{key}= <redacted>");
                    }
                }
                return format!("{head}|{}", mask_quoted(rest, true));
            }
            mask_quoted(line, false)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_paths_never_echo_control_characters_wave121() {
        // Wave 121 batch C: a config path carrying a
        // newline/ESC was echoed raw in read/parse
        // errors, injecting fake lines / terminal
        // escapes into the startup log (the CLI
        // config-not-found twin).
        for err in [
            ConfigError::read("x\nPASS fake.toml", "boom"),
            ConfigError::parse("x\u{1b}[31m.toml", "boom"),
        ] {
            let text = err.to_string();
            assert!(!text.contains("\nPASS fake"), "{text:?}");
            assert!(!text.contains('\u{1b}'), "{text:?}");
        }
    }

    #[test]
    fn parse_errors_never_echo_secret_values_wave84() {
        // Syntax error on the secret line itself: the snippet
        // keeps line/column and the key name, never the value.
        let raw = "TOML parse error at line 2, column 33\n  |\n\
                   2 | api_keys = [\"FAKE-SECRET-ONE\" \n  |                                 ^\n\
                   invalid array\nexpected `]`";
        let redacted = redact_parse_reason(raw);
        assert!(!redacted.contains("FAKE-SECRET-ONE"), "{redacted}");
        assert!(redacted.contains("line 2, column 33"), "{redacted}");
        assert!(redacted.contains("api_keys"), "{redacted}");
        assert!(redacted.contains("<redacted>"), "{redacted}");
        assert!(redacted.contains("invalid array"), "{redacted}");

        // Type error: value echoed in both snippet and message.
        let raw = "TOML parse error at line 2, column 12\n  |\n\
                   2 | admin_keys = \"FAKE-SECRET-TWO\"\n  |            ^^^^^^^^^^^^^^^^^\n\
                   invalid type: string \"FAKE-SECRET-TWO\", expected a sequence";
        let redacted = redact_parse_reason(raw);
        assert!(!redacted.contains("FAKE-SECRET-TWO"), "{redacted}");
        assert!(redacted.contains("expected a sequence"), "{redacted}");

        // Provider secret / webhook / headers / url assignments
        // and a bare continuation line of a multi-line array.
        for line in [
            "3 | secret = \"FAKE-A\"",
            "3 | secrets = ['FAKE-B']",
            "3 | webhook_secret = \"FAKE-C\"",
            "3 | password = \"FAKE-D\"",
            "3 | headers = [[\"x-a\", \"FAKE-E\"]]",
            "3 | base_url = \"https://user:FAKE-F@x.test/v1\"",
            "3 |   \"FAKE-G\",",
            "3 | auth = { secret = \"FAKE-H\" }",
        ] {
            let redacted = redact_parse_reason(line);
            assert!(!redacted.contains("FAKE-"), "{line} -> {redacted}");
        }

        // Non-secret diagnostics stay readable: field names in
        // single quotes and the caret frame survive.
        let raw = "TOML parse error at line 1, column 1\n  |\n\
                   1 | bogus = 1\n  | ^^^^^\nunknown field `bogus`";
        let redacted = redact_parse_reason(raw);
        assert!(redacted.contains("bogus = 1"), "{redacted}");
        assert!(redacted.contains("unknown field `bogus`"), "{redacted}");
    }
}
