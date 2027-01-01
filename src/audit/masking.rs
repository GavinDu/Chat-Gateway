//! Masks secrets in audit answers (#2332).
//!
//! A record holds what a client really sent: a password pasted into a prompt,
//! a key printed by a tool, a cookie in a captured response. A reader that is
//! itself an agent passes what it reads on to an outside provider, so every
//! audit answer is masked unless the caller holds an admin key. The stored
//! record is not changed.
//!
//! Masking goes by shape (known key formats, private key blocks, credentials
//! in URLs) and by name (`password=`, `"access_token":`, `Cookie:`). A secret
//! with neither, or one split over several captured pieces, is not found; see
//! docs/REQUEST_AUDIT.md.
use regex::{Captures, Regex};
use serde_json::Value;

pub(super) const MASK: &str = "[masked]";
/// Stands in for a streamed body: a secret split over its pieces could not
/// be recognised there, and `response_text` holds the same answer in one
/// piece.
const STREAM_NOTE: &str = "[streamed in pieces; read response_text instead]";

/// Names whose value is a secret. `token` only as the last word, so counts
/// such as `max_tokens` stay readable.
const SECRET_NAME: &str = r"(?:[A-Za-z0-9_.-]*(?:passwords?|passwd|passphrase|passcode|pwd|secrets?|credentials?|api[_-]?keys?|access[_-]?keys?|private[_-]?keys?|secret[_-]?keys?|encryption[_-]?keys?|vault[_-]?keys?|signing[_-]?keys?|recovery[_-]?codes?)(?:[_-][A-Za-z0-9_-]*)?|[A-Za-z0-9_.-]*token|[A-Za-z0-9_.-]*cookies?|(?:proxy[_-]?)?authorization|session[_-]?key|otp|pin)";

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("constant masking pattern")
}

/// The compiled patterns, owned by the audit store that uses them.
pub(super) struct Masker {
    name_only: Regex,
    private_key: Regex,
    /// The rest of a header line; in text inside JSON the line ends at the
    /// escaped line break or the quote.
    header_line: Regex,
    url_credentials: Regex,
    bearer: Regex,
    known_key: Regex,
    /// `name = "value"`, `"name": "value"`, `\"name\": \"value\"`,
    /// `name=value`. A quoted value reaches to its closing quote, or to the
    /// end when the text was cut before it.
    named: Regex,
    flag: Regex,
    curl_user: Regex,
    spoken: Regex,
}

/// Values that name no secret, kept so code and schemas stay readable.
fn is_placeholder(value: &str) -> bool {
    matches!(
        value
            .trim_end_matches([')', ']', '}', ':', '.'])
            .to_ascii_lowercase()
            .as_str(),
        "" | "true" | "false" | "null" | "none" | "undefined" | "str" | "string" | "bool"
    ) || value.starts_with('$')
        || value.starts_with(MASK)
        || value.starts_with("[redacted")
}

impl Masker {
    pub(super) fn new() -> Self {
        Self {
            name_only: pattern(&format!("(?i)^{SECRET_NAME}$")),
            private_key: pattern(
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|\z)",
            ),
            header_line: pattern(
                r#"(?i)\b((?:set-)?cookie|(?:proxy-)?authorization)(["']?\s*:\s*["']?)[^\r\n"'\\]+"#,
            ),
            url_credentials: pattern(r#"(?i)\b([a-z][a-z0-9+.-]*://[^\s/:@"']*):([^\s/@"']+)@"#),
            bearer: pattern(r"(?i)\b(bearer|basic)(\s+)([A-Za-z0-9._~+/=-]{12,})"),
            known_key: pattern(concat!(
                r"\b(?:",
                r"sk-[A-Za-z0-9_-]{16,}",
                r"|[srp]k_(?:live|test)_[A-Za-z0-9]{10,}",
                r"|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}",
                r"|glpat-[A-Za-z0-9_-]{16,}",
                r"|xox[a-z]-[A-Za-z0-9-]{10,}|xapp-[A-Za-z0-9-]{10,}",
                r"|(?:AKIA|ASIA)[0-9A-Z]{16}",
                r"|AIza[A-Za-z0-9_-]{30,}|ya29\.[A-Za-z0-9_-]{20,}",
                r"|hf_[A-Za-z0-9]{20,}|npm_[A-Za-z0-9]{30,}|pypi-[A-Za-z0-9_-]{30,}",
                r"|lin_api_[A-Za-z0-9]{20,}|ntn_[A-Za-z0-9]{20,}|tvly-[A-Za-z0-9_-]{16,}",
                r"|cg_[0-9a-f]{40,}",
                r"|[0-9]{8,10}:[A-Za-z0-9_-]{35}",
                r"|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}(?:\.[A-Za-z0-9_-]*)*",
                r")"
            )),
            named: pattern(&format!(
                r#"(?i)\b({SECRET_NAME})((?:\\*["'])?\s*(?:=>|:=|[:=])\s*)(\\+"[^"]*(?:"|\z)|"(?:[^"\\]|\\.)*(?:"|\z)|'[^'\r\n]*(?:'|\z)|[^\s"',;&\\]+)"#
            )),
            flag: pattern(
                r#"(?i)(--[a-z-]*(?:password|passphrase|token|secret|api-key)[= ]+)("[^"]*"|'[^']*'|[^\s"']+)"#,
            ),
            curl_user: pattern(
                r#"(?i)(\bcurl\b[^\r\n]*?\s(?:-u|--user)[ =]+["']?[^\s:"']+:)[^\s"']+"#,
            ),
            spoken: pattern(
                r#"(?i)\b(password|passphrase|passcode|pin|api key|secret key)(\s+(?:is|was)\s+)["']?[^\s"']+["']?"#,
            ),
        }
    }

    pub(super) fn mask_text(&self, text: &str) -> String {
        let text = self.private_key.replace_all(text, MASK);
        let text = self
            .header_line
            .replace_all(&text, format!("${{1}}${{2}}{MASK}"));
        let text = self
            .url_credentials
            .replace_all(&text, format!("${{1}}:{MASK}@"));
        let text = self.bearer.replace_all(&text, |found: &Captures<'_>| {
            // "Basic authentication" is prose; a credential has a digit or is long.
            let value = &found[3];
            if value.len() >= 24 || value.bytes().any(|byte| byte.is_ascii_digit()) {
                format!("{}{}{MASK}", &found[1], &found[2])
            } else {
                found[0].to_owned()
            }
        });
        let text = self.known_key.replace_all(&text, MASK);
        let text = self.named.replace_all(&text, |found: &Captures<'_>| {
            let value = &found[3];
            let open: String = value
                .chars()
                .take_while(|c| matches!(c, '\\' | '"' | '\''))
                .collect();
            let inner = value.trim_matches(|c| matches!(c, '\\' | '"' | '\''));
            if is_placeholder(inner) {
                return found[0].to_owned();
            }
            let close = if value.len() > open.len() && value.ends_with(['"', '\'']) {
                open.as_str()
            } else {
                ""
            };
            format!("{}{}{open}{MASK}{close}", &found[1], &found[2])
        });
        let text = self.flag.replace_all(&text, format!("${{1}}{MASK}"));
        let text = self.curl_user.replace_all(&text, format!("${{1}}{MASK}"));
        self.spoken
            .replace_all(&text, format!("${{1}}${{2}}{MASK}"))
            .into_owned()
    }

    /// Every scalar below a secret name, such as the cookies of a captured page.
    fn mask_all(&self, value: &mut Value) {
        match value {
            Value::String(text) if is_placeholder(text) => {}
            Value::String(_) | Value::Number(_) => *value = Value::from(MASK),
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask_all(item)),
            // A tool's parameter named "password" is described by a schema, which
            // holds no secret.
            Value::Object(map) if map.get("type").is_some_and(Value::is_string) => {
                map.values_mut().for_each(|item| self.mask_value(item))
            }
            Value::Object(map) => map.values_mut().for_each(|item| self.mask_all(item)),
            Value::Null | Value::Bool(_) => {}
        }
    }

    /// Mask an audit answer in place.
    pub(super) fn mask_value(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                let masked = self.mask_text(text);
                if masked != *text {
                    *text = masked;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask_value(item)),
            Value::Object(map) => {
                // {"name": "authorization", "value": "..."}
                let named = ["name", "key"].iter().any(|key| {
                    map.get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|name| self.name_only.is_match(name))
                });
                for (key, item) in map.iter_mut() {
                    if key == "response_body"
                        && item.as_str().is_some_and(|body| body.contains("data:"))
                    {
                        *item = Value::from(STREAM_NOTE);
                    } else if self.name_only.is_match(key) || (named && key == "value") {
                        self.mask_all(item);
                    } else {
                        self.mask_value(item);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secrets_are_masked_by_shape_and_by_name() {
        // Put together here so that no key-shaped text stands in the source.
        let long = "a1B2c3D4e5".repeat(4);
        for (text, secret) in [
            (format!("key sk-{long} ok"), format!("sk-{long}")),
            (format!("gh{}_{long}", "p"), long.clone()),
            (format!("use AKIA{}", "ABCD1234EFGH5678"), "ABCD1234".into()),
            (format!("bot 123456789:{}", &long[..35]), long[..35].into()),
            (format!("eyJ{long}.{long}.{long}"), long.clone()),
            (format!("Authorization: Bearer {long}"), long.clone()),
            (format!("-H 'authorization: Basic {long}'"), long.clone()),
            ("Cookie: sid=abc; theme=dark\nnext".into(), "sid=abc".into()),
            ("postgres://me:hunter2@db/x".into(), "hunter2".into()),
            ("DB_PASSWORD=hunter2".into(), "hunter2".into()),
            ("password: 'correct horse'".into(), "horse".into()),
            (r#"{"password": "a\"b c"}"#.into(), "b c".into()),
            (
                r#"{\"client_secret\": \"two words\"}"#.into(),
                "words".into(),
            ),
            (r#""accessToken":"cut off he"#.into(), "cut off".into()),
            ("mysql --password hunter2".into(), "hunter2".into()),
            ("curl -s -u me:hunter2 http://x".into(), "hunter2".into()),
            ("my password is hunter2, ok".into(), "hunter2".into()),
            (
                format!("-----BEGIN RSA PRIVATE KEY-----\n{long}\n"),
                long.clone(),
            ),
        ] {
            let masked = Masker::new().mask_text(&text);
            assert!(!masked.contains(&secret), "{text} -> {masked}");
            assert!(masked.contains(MASK), "{text} -> {masked}");
            assert_eq!(
                Masker::new().mask_text(&masked),
                masked,
                "masking is stable"
            );
        }
    }

    #[test]
    fn ordinary_record_text_stays_readable() {
        for text in [
            "max_tokens: 4096, prompt_tokens=12",
            "Basic authentication is off",
            "def login(password: str, token: str) -> bool",
            "export API_KEY=$API_KEY",
            "see http://127.0.0.1:8080/v1/models",
            "the task-list and disk-usage checks passed",
            "tokens per second: 41",
        ] {
            assert_eq!(Masker::new().mask_text(text), text);
        }
    }

    #[test]
    fn structured_records_are_masked_below_secret_names() {
        let mut record = json!({
            "request_id": "r-1",
            "request_body": {
                "messages": [{"role": "user", "content": "password=hunter2"}],
                "tools": [{"function": {"parameters": {"properties": {
                    "password": {"type": "string", "description": "Login password"}}}}}],
                "max_tokens": 512,
            },
            "response_body": "data: {\"choices\":[]}\n\n",
            "response_text": "whole answer",
            "raw_capture": {"chatgpt": [{
                "accessToken": "abc", "cookies": [{"name": "sid", "value": "v1"}],
                "headers": [{"name": "Authorization", "value": "v2"}], "status": 200,
            }]},
        });
        Masker::new().mask_value(&mut record);
        let text = record.to_string();
        for secret in ["hunter2", "\"abc\"", "v1", "v2"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert_eq!(record["request_body"]["max_tokens"], 512);
        assert!(text.contains("Login password"));
        assert_eq!(record["response_body"], STREAM_NOTE);
        assert_eq!(record["response_text"], "whole answer");
        assert_eq!(record["raw_capture"]["chatgpt"][0]["status"], 200);
    }
}
