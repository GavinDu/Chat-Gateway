//! Opt-in raw provider traffic capture for owner-directed debugging.
//!
//! Disabled unless `CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_DIR` names a directory.
//! When enabled, every provider page appends its observed HTTP responses
//! (full buffered bodies for documents and fetch/XHR) and ChatGPT WebSocket
//! frames to an owner-only (0600) JSONL file in that directory. This is
//! deliberately raw: bodies can contain account details and conversation
//! text. Credential-bearing header values are redacted; nothing is logged to
//! stdout. Bodies are capped per record and the file is capped in total.
use crate::providers::Provider;
use serde_json::{json, Value};
use std::{collections::HashMap, io::Write, path::PathBuf, sync::Arc};

pub(crate) const RAW_CAPTURE_DIR_ENV: &str = "CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_DIR";
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Page-owned capture file. Each provider page (and its WebSocket bridge)
/// opens its own file, so no process-global state exists and a capture is
/// naturally scoped to the page that produced it.
pub(crate) struct RawCaptureSink {
    provider: &'static str,
    inner: std::sync::Mutex<SinkFile>,
}

struct SinkFile {
    file: std::fs::File,
    written: u64,
    exhausted: bool,
}

/// Requested capture directory, read from immutable process configuration.
fn capture_dir() -> Option<PathBuf> {
    let dir = std::env::var(RAW_CAPTURE_DIR_ENV).ok()?;
    let dir = PathBuf::from(dir.trim());
    (!dir.as_os_str().is_empty()).then_some(dir)
}

impl RawCaptureSink {
    /// Open a new owner-only capture file when capture is enabled.
    pub(crate) fn open(provider: &'static str, scope: &str) -> Option<Arc<Self>> {
        let dir = capture_dir()?;
        match open_capture_file(&dir, provider, scope) {
            Ok((file, path)) => {
                tracing::warn!(
                    provider,
                    scope,
                    path = %path.display(),
                    "provider raw capture ENABLED: raw provider responses are being written to disk"
                );
                Some(Arc::new(Self {
                    provider,
                    inner: std::sync::Mutex::new(SinkFile {
                        file,
                        written: 0,
                        exhausted: false,
                    }),
                }))
            }
            Err(error) => {
                tracing::warn!(%error, "provider raw capture requested but its file could not be opened");
                None
            }
        }
    }

    fn write_record(&self, record: &Value) {
        let Ok(mut line) = serde_json::to_vec(record) else {
            return;
        };
        line.push(b'\n');
        let Ok(mut sink) = self.inner.lock() else {
            return;
        };
        if sink.exhausted {
            return;
        }
        if sink.written.saturating_add(line.len() as u64) > MAX_FILE_BYTES {
            sink.exhausted = true;
            let _ = sink
                .file
                .write_all(b"{\"type\":\"capture_limit_reached\"}\n");
            tracing::warn!(
                provider = self.provider,
                "provider raw capture file limit reached; capture stopped"
            );
            return;
        }
        if sink.file.write_all(&line).is_ok() {
            sink.written = sink.written.saturating_add(line.len() as u64);
        }
    }

    /// Record one page DOM snapshot (opt-in raw capture only).
    fn record_dom_snapshot(&self, reason: &str, snapshot: &Value) {
        self.write_record(&serde_json::json!({
            "type": "dom_snapshot",
            "ts": timestamp(),
            "provider": self.provider,
            "reason": reason,
            "snapshot": snapshot,
        }));
    }

    /// Record one bridged WebSocket frame. `direction` is "send" or "recv".
    pub(crate) fn record_ws_frame(
        &self,
        direction: &str,
        text: Option<&str>,
        binary: Option<&[u8]>,
    ) {
        use base64::{engine::general_purpose::STANDARD, Engine};
        self.write_record(&json!({
            "type": "websocket",
            "ts": timestamp(),
            "provider": self.provider,
            "direction": direction,
            "text": text,
            "binary_base64": binary.map(|bytes| STANDARD.encode(bytes)),
        }));
    }
}

fn open_capture_file(
    dir: &std::path::Path,
    provider: &str,
    scope: &str,
) -> std::io::Result<(std::fs::File, PathBuf)> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!(
        "provider-raw-{provider}-{scope}-{stamp}-{}.jsonl",
        uuid::Uuid::new_v4().simple()
    ));
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .append(true)
        .mode(0o600)
        .open(&path)?;
    Ok((file, path))
}

/// Header names whose values can carry credentials or session identity.
fn is_sensitive_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "cookie" | "set-cookie" | "authorization" | "proxy-authorization"
    ) || [
        "token",
        "auth",
        "secret",
        "session",
        "csrf",
        "api-key",
        "apikey",
        "signature",
    ]
    .iter()
    .any(|marker| name.contains(marker))
}

fn redact_headers(headers: &HashMap<String, String>) -> Value {
    let mut sorted: Vec<_> = headers.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    Value::Object(
        sorted
            .into_iter()
            .map(|(name, value)| {
                let value = if is_sensitive_header(name) {
                    format!("[redacted {} bytes]", value.len())
                } else {
                    value.clone()
                };
                (name.clone(), Value::String(value))
            })
            .collect(),
    )
}

/// Body as UTF-8 text when valid, otherwise base64; capped.
fn body_fields(body: &[u8]) -> (Value, Value, bool) {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let truncated = body.len() > MAX_BODY_BYTES;
    let slice = &body[..body.len().min(MAX_BODY_BYTES)];
    match std::str::from_utf8(slice) {
        Ok(text) => (Value::String(text.to_owned()), Value::Null, truncated),
        // A cap can split a UTF-8 sequence; keep the valid prefix as text.
        Err(error) if truncated && error.error_len().is_none() => (
            Value::String(String::from_utf8_lossy(&slice[..error.valid_up_to()]).into_owned()),
            Value::Null,
            truncated,
        ),
        Err(_) => (
            Value::Null,
            Value::String(STANDARD.encode(slice)),
            truncated,
        ),
    }
}

fn timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", now.as_secs(), now.subsec_millis())
}

fn keeps_body(resource_type: obscura_core::ResourceType) -> bool {
    matches!(
        resource_type,
        obscura_core::ResourceType::Document
            | obscura_core::ResourceType::Fetch
            | obscura_core::ResourceType::Xhr
            | obscura_core::ResourceType::Other
    )
}

fn http_record(
    provider: &str,
    info: &obscura_core::RequestInfo,
    response: &obscura_core::Response,
) -> Value {
    let keep = keeps_body(info.resource_type);
    let (body, body_base64, truncated) = if keep {
        body_fields(&response.body)
    } else {
        (Value::Null, Value::Null, false)
    };
    json!({
        "type": "http",
        "ts": timestamp(),
        "provider": provider,
        "resource_type": format!("{:?}", info.resource_type).to_ascii_lowercase(),
        "method": info.method,
        "request_url": info.url.as_str(),
        "request_headers": redact_headers(&info.headers),
        "status": response.status,
        "response_url": response.url.as_str(),
        "redirected_from": response.redirected_from.iter().map(|u| u.as_str()).collect::<Vec<_>>(),
        "response_headers": redact_headers(&response.headers),
        "body_bytes": response.body.len(),
        "body_captured": keep,
        "body_truncated": truncated,
        "body": body,
        "body_base64": body_base64,
    })
}

/// When raw capture is enabled, write the page's serialized DOM and the
/// stylesheet rules readable from it, so a provider page that hung in layout
/// (#1864) can be replayed offline. Same opt-in, owner-only files and size
/// caps as all raw capture; never enabled by default and never committed.
pub(crate) fn capture_dom_snapshot(page: &obscura_core::Page, provider: Provider, reason: &str) {
    if capture_dir().is_none() {
        return;
    }
    let Some(sink) = RawCaptureSink::open(provider.name(), "dom") else {
        return;
    };
    // Separate small evaluations: one failing piece (a throwing rule, an
    // oversized value) must not null the whole snapshot.
    let meta = page.evaluate(
        r#"(() => { try {
            return { url: location.href, viewport: [window.innerWidth, window.innerHeight],
                     htmlChars: document.documentElement ? document.documentElement.outerHTML.length : 0,
                     sheets: (document.styleSheets || []).length };
        } catch (e) { return { error: String(e) }; } })()"#,
    );
    sink.record_dom_snapshot(
        reason,
        &serde_json::json!({ "part": "meta", "value": meta }),
    );
    const SLICE: u64 = 4 * 1024 * 1024;
    let html_chars = meta
        .get("htmlChars")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(64 * 1024 * 1024);
    let mut offset = 0u64;
    while offset < html_chars {
        let slice = page.evaluate(&format!(
            "(() => {{ try {{ return document.documentElement.outerHTML.slice({offset}, {end}); }} catch (e) {{ return 'ERROR: ' + e; }} }})()",
            end = offset + SLICE
        ));
        sink.record_dom_snapshot(
            reason,
            &serde_json::json!({ "part": "html", "offset": offset, "value": slice }),
        );
        offset += SLICE;
    }
    let sheets = meta
        .get("sheets")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(512);
    for index in 0..sheets {
        let sheet = page.evaluate(&format!(
            r#"(() => {{
                const sheet = document.styleSheets[{index}];
                if (!sheet) return null;
                let rules = [], errors = 0;
                try {{
                    for (const rule of Array.from(sheet.cssRules || [])) {{
                        try {{ rules.push(rule.cssText); }} catch (_) {{ errors++; }}
                    }}
                }} catch (e) {{ return {{ href: sheet.href || null, error: String(e) }}; }}
                return {{ href: sheet.href || null, errors, rules: rules.join('\n') }};
            }})()"#
        ));
        sink.record_dom_snapshot(
            reason,
            &serde_json::json!({ "part": "css", "index": index, "value": sheet }),
        );
    }
}

pub(super) fn attach(page: &mut obscura_core::Page, provider: Provider) {
    let Some(sink) = RawCaptureSink::open(provider.name(), "http") else {
        return;
    };
    page.on_response(Arc::new(move |info, response| {
        sink.write_record(&http_record(sink.provider, info, response));
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_headers_are_redacted_and_others_kept() {
        let headers: HashMap<String, String> = [
            ("Cookie", "a=secret"),
            ("set-cookie", "b=secret"),
            ("Authorization", "Bearer secret"),
            ("x-openai-session-token", "secret"),
            ("OAI-Device-Auth", "secret"),
            ("x-csrf-token", "secret"),
            ("content-type", "text/event-stream"),
            ("x-request-id", "req-1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let redacted = redact_headers(&headers).to_string();
        assert!(!redacted.contains("secret"), "{redacted}");
        assert!(redacted.contains("text/event-stream"));
        assert!(redacted.contains("req-1"));
        assert!(redacted.contains("[redacted 8 bytes]"));
    }

    #[test]
    fn bodies_are_text_when_utf8_base64_otherwise_and_capped() {
        let (text, b64, truncated) = body_fields(b"data: {\"x\":1}\n\n");
        assert_eq!(text, Value::String("data: {\"x\":1}\n\n".into()));
        assert!(b64.is_null() && !truncated);
        let (text, b64, _) = body_fields(&[0xff, 0x00, 0x01]);
        assert!(text.is_null());
        assert_eq!(b64, Value::String("/wAB".into()));
        let mut big = vec![b'a'; MAX_BODY_BYTES - 1];
        big.extend_from_slice("é".as_bytes()); // straddles the cap
        let (text, _, truncated) = body_fields(&big);
        assert!(truncated);
        assert_eq!(text.as_str().map(str::len), Some(MAX_BODY_BYTES - 1));
    }

    #[test]
    fn only_documents_and_api_requests_keep_bodies() {
        use obscura_core::ResourceType::*;
        for kept in [Document, Fetch, Xhr, Other] {
            assert!(keeps_body(kept));
        }
        for skipped in [Script, Stylesheet, Image, Font] {
            assert!(!keeps_body(skipped));
        }
    }

    #[test]
    fn capture_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("cg-raw-capture-{}", uuid::Uuid::new_v4()));
        let (_file, path) = open_capture_file(&dir, "chatgpt", "http").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
