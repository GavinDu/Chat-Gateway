//! Opt-in raw provider traffic capture for owner-directed debugging.
//!
//! Disabled unless `CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_DIR` names a directory.
//! When enabled, every provider page appends its observed HTTP responses
//! (full buffered bodies for documents and fetch/XHR) and ChatGPT WebSocket
//! frames to an owner-only (0600) JSONL file in that directory. This is
//! deliberately raw: bodies can contain account details and conversation
//! text. Credential-bearing header values are redacted; nothing is logged to
//! stdout. Bodies are capped per record. The directory is a ring (#1967):
//! each page writes 64 MiB segments, and once the directory holds more than
//! `CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES` (default 1 GiB) the oldest
//! segments are deleted.
use crate::providers::Provider;
use serde_json::{json, Value};
use std::{collections::HashMap, io::Write, path::PathBuf, sync::Arc};

pub(crate) const RAW_CAPTURE_DIR_ENV: &str = "CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_DIR";
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const RAW_CAPTURE_MAX_BYTES_ENV: &str = "CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES";
/// Default total size of the capture directory.
const DEFAULT_MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
/// A page starts a new file after this many bytes, so the ring can delete
/// whole closed segments instead of truncating a file still being written.
const SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
const FILE_PREFIX: &str = "provider-raw-";

/// Page-owned capture file. Each provider page (and its WebSocket bridge)
/// opens its own file, so no process-global state exists and a capture is
/// naturally scoped to the page that produced it.
pub(crate) struct RawCaptureSink {
    provider: &'static str,
    scope: String,
    ring: CaptureRing,
    inner: std::sync::Mutex<SinkFile>,
}

struct SinkFile {
    file: std::fs::File,
    path: PathBuf,
    written: u64,
}

/// Capture directory and its total size bound.
#[derive(Clone)]
struct CaptureRing {
    dir: PathBuf,
    max_total_bytes: u64,
    segment_bytes: u64,
}

impl CaptureRing {
    /// Delete the oldest capture segments (by modification time) until the
    /// directory holds at most `max_total_bytes`. `current` is never deleted.
    fn prune(&self, current: &std::path::Path) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(FILE_PREFIX) && name.ends_with(".jsonl"))
            })
            .filter_map(|entry| {
                let metadata = entry.metadata().ok()?;
                metadata.is_file().then(|| {
                    (
                        metadata.modified().unwrap_or(std::time::UNIX_EPOCH),
                        metadata.len(),
                        entry.path(),
                    )
                })
            })
            .collect();
        let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
        files.sort();
        for (_, len, path) in files {
            if total <= self.max_total_bytes {
                break;
            }
            if path == current {
                continue;
            }
            match std::fs::remove_file(&path) {
                // A file another page's pruner removed first is gone either
                // way, so it counts toward the bound (#1969). Without this,
                // concurrent pruners each delete a full excess.
                Ok(()) => total = total.saturating_sub(len),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    total = total.saturating_sub(len)
                }
                Err(_) => {}
            }
        }
    }
}

/// Shorten every string in a captured record to `max_bytes` (on a char
/// boundary), so an excerpt stays small.
fn truncate_strings(value: &mut Value, max_bytes: usize) {
    match value {
        Value::String(text) if text.len() > max_bytes => {
            let mut end = max_bytes;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.push_str("…[truncated]");
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| truncate_strings(item, max_bytes)),
        Value::Object(map) => map
            .values_mut()
            .for_each(|item| truncate_strings(item, max_bytes)),
        _ => {}
    }
}

fn record_ms(record: &Value) -> Option<i64> {
    let ts = record.get("ts")?.as_str()?;
    let (secs, millis) = ts.split_once('.').unwrap_or((ts, "0"));
    Some(secs.parse::<i64>().ok()? * 1000 + millis.parse::<i64>().ok()?)
}

/// Raw-capture records one provider wrote within `[from_ms, to_ms]`, oldest
/// first, at most `limit`, each string shortened to `max_field_bytes`
/// (#1971 evidence bundles). Empty when raw capture is disabled.
pub(crate) fn capture_excerpt(
    provider: &str,
    from_ms: i64,
    to_ms: i64,
    limit: usize,
    max_field_bytes: usize,
) -> Vec<Value> {
    capture_dir()
        .map(|dir| excerpt_in(&dir, provider, from_ms, to_ms, limit, max_field_bytes))
        .unwrap_or_default()
}

fn excerpt_in(
    dir: &std::path::Path,
    provider: &str,
    from_ms: i64,
    to_ms: i64,
    limit: usize,
    max_field_bytes: usize,
) -> Vec<Value> {
    use std::io::BufRead;
    let prefix = format!("{FILE_PREFIX}{provider}-");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    // A segment is a candidate when it was still written after the window
    // opened and was created before the window closed.
    let mut files: Vec<(u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let rest = name.strip_prefix(&prefix)?;
            // <scope>-<created secs>-<uuid>.jsonl
            let created: u64 = rest.split('-').nth(1)?.parse().ok()?;
            let modified_ms = entry
                .metadata()
                .ok()?
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis() as i64;
            (modified_ms >= from_ms && (created as i64) * 1000 <= to_ms)
                .then(|| (created, entry.path()))
        })
        .collect();
    files.sort();
    let mut records = Vec::new();
    for (_, path) in files {
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            let Ok(mut record) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if !record_ms(&record).is_some_and(|ms| (from_ms..=to_ms).contains(&ms)) {
                continue;
            }
            truncate_strings(&mut record, max_field_bytes);
            records.push(record);
        }
    }
    records.sort_by_key(|record| record_ms(record).unwrap_or_default());
    records.truncate(limit);
    records
}

/// Requested total size of the capture directory.
fn capture_max_total_bytes() -> u64 {
    std::env::var(RAW_CAPTURE_MAX_BYTES_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|bytes| *bytes > 0)
        .unwrap_or(DEFAULT_MAX_TOTAL_BYTES)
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
        let max_total_bytes = capture_max_total_bytes();
        let ring = CaptureRing {
            dir: dir.clone(),
            max_total_bytes,
            segment_bytes: SEGMENT_BYTES.min(max_total_bytes),
        };
        Self::open_in(provider, scope, ring)
    }

    fn open_in(provider: &'static str, scope: &str, ring: CaptureRing) -> Option<Arc<Self>> {
        match open_capture_file(&ring.dir, provider, scope) {
            Ok((file, path)) => {
                ring.prune(&path);
                tracing::warn!(
                    provider,
                    scope,
                    path = %path.display(),
                    "provider raw capture ENABLED: raw provider responses are being written to disk"
                );
                Some(Arc::new(Self {
                    provider,
                    scope: scope.to_owned(),
                    ring,
                    inner: std::sync::Mutex::new(SinkFile {
                        file,
                        path,
                        written: 0,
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
        if sink.written > 0
            && sink.written.saturating_add(line.len() as u64) > self.ring.segment_bytes
        {
            // Start the next segment, then trim the ring to its bound.
            match open_capture_file(&self.ring.dir, self.provider, &self.scope) {
                Ok((file, path)) => {
                    *sink = SinkFile {
                        file,
                        path,
                        written: 0,
                    };
                    self.ring.prune(&sink.path);
                }
                Err(error) => {
                    tracing::warn!(%error, provider = self.provider, "provider raw capture segment could not be opened");
                    return;
                }
            }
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
/// Structure-only snapshot: tags and attributes, with text nodes removed.
/// Written only when raw capture is enabled.
pub(crate) fn capture_structure_snapshot(
    page: &obscura_core::Page,
    provider: Provider,
    reason: &str,
) {
    if capture_dir().is_none() {
        return;
    }
    let Some(sink) = RawCaptureSink::open(provider.name(), "dom") else {
        return;
    };
    let structure = page.evaluate(
        r#"(() => {
            const redact = (name, value) => {
                const text = String(value || '');
                if (/email|uuid|account-id|user-id|conversation|transcript-key|turn-key|message-id/i.test(name)) return '<id>';
                if (/[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/i.test(text)) return '<id>';
                if (/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i.test(text)) return '<id>';
                if (name === 'href' && /\/c\/|conversation|thread/i.test(text)) return '<id>';
                return text.slice(0, 180);
            };
            const walk = (node, depth) => {
                if (!node || depth > 80) return null;
                if (node.nodeType === 3) return null;
                if (node.nodeType !== 1) return null;
                if (node.matches && node.matches('nav, [data-testid="sidebar"], #sidebar')) return { tag: node.tagName, attrs: { pruned: 'sidebar' }, children: [] };
                const attrs = {};
                for (const attr of Array.from(node.attributes || [])) {
                    if (/^(value|placeholder|title|alt)$/i.test(attr.name)) continue;
                    attrs[attr.name] = redact(attr.name, attr.value);
                }
                const children = [];
                for (const child of Array.from(node.children || [])) {
                    const next = walk(child, depth + 1);
                    if (next) children.push(next);
                    if (children.length > 400) break;
                }
                return { tag: node.tagName, attrs, children };
            };
            try {
                return JSON.stringify({ path: location.pathname, tree: walk(document.documentElement, 0) });
            } catch (e) {
                return JSON.stringify({ error: String(e) });
            }
        })()"#,
    );
    let structure = structure
        .as_str()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .unwrap_or(structure);
    sink.record_dom_snapshot(
        reason,
        &serde_json::json!({ "part": "structure", "value": structure }),
    );
}

/// Content-free metadata for an in-page send. Never records bodies or text.
pub(crate) fn capture_send_metadata(provider: Provider, meta: &serde_json::Value) {
    if capture_dir().is_none() {
        return;
    }
    let Some(sink) = RawCaptureSink::open(provider.name(), "http") else {
        return;
    };
    sink.record_dom_snapshot(
        "in_page_send",
        &serde_json::json!({ "part": "send_metadata", "value": meta }),
    );
}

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
    fn capture_directory_is_a_ring_of_whole_segments() {
        let dir = std::env::temp_dir().join(format!("cg-raw-ring-{}", uuid::Uuid::new_v4()));
        let ring = CaptureRing {
            dir: dir.clone(),
            max_total_bytes: 4096,
            segment_bytes: 1024,
        };
        // A segment some other page left behind, older than everything here.
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join(format!("{FILE_PREFIX}chatgpt-http-0-stale.jsonl"));
        std::fs::write(&stale, vec![b'x'; 3000]).unwrap();
        let unrelated = dir.join("notes.txt");
        std::fs::write(&unrelated, vec![b'n'; 9000]).unwrap();
        let sink = RawCaptureSink::open_in("chatgpt", "http", ring).unwrap();
        for index in 0..40 {
            sink.write_record(&json!({ "seq": index, "pad": "p".repeat(200) }));
        }
        let segments: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(FILE_PREFIX))
            .collect();
        let total: u64 = segments
            .iter()
            .map(|entry| entry.metadata().unwrap().len())
            .sum();
        assert!(!stale.exists(), "oldest segment is evicted first");
        assert!(unrelated.exists(), "only capture segments are managed");
        assert!(segments.len() > 1, "pages rotate into new segments");
        assert!(
            total <= 4096 + 1024,
            "ring bound plus one open segment: {total}"
        );
        let current = sink.inner.lock().unwrap().path.clone();
        let last = std::fs::read_to_string(current).unwrap();
        assert!(last.contains("\"seq\":39"), "newest records are kept");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_pruners_remove_only_the_excess() {
        let dir = std::env::temp_dir().join(format!("cg-raw-race-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // 20 segments of 1000 bytes with distinct ages; the bound keeps 12.
        for index in 0..20u64 {
            let path = dir.join(format!("{FILE_PREFIX}chatgpt-http-{index:02}.jsonl"));
            std::fs::write(&path, vec![b'x'; 1000]).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + index),
            )
            .unwrap();
        }
        let ring = CaptureRing {
            dir: dir.clone(),
            max_total_bytes: 12_000,
            segment_bytes: 1000,
        };
        let current = dir.join("not-a-segment");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let ring = ring.clone();
                let current = current.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    ring.prune(&current)
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let remaining: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(remaining.len(), 12, "{remaining:?}");
        for index in 8..20 {
            assert!(remaining.contains(&format!("{FILE_PREFIX}chatgpt-http-{index:02}.jsonl")));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn excerpts_select_one_provider_and_window_and_shorten_bodies() {
        let dir = std::env::temp_dir().join(format!("cg-raw-excerpt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, records: &[Value]| {
            let lines: Vec<String> = records.iter().map(Value::to_string).collect();
            std::fs::write(dir.join(name), lines.join("\n") + "\n").unwrap();
        };
        // Created at t=1000 s; records at 1000.5, 1002.0 and 1009.0 s.
        write(
            &format!("{FILE_PREFIX}chatgpt-http-1000-a.jsonl"),
            &[
                json!({"ts": "1000.500", "type": "http", "body": "early"}),
                json!({"ts": "1002.000", "type": "http", "body": "x".repeat(100)}),
                json!({"ts": "1009.000", "type": "http", "body": "late"}),
            ],
        );
        write(
            &format!("{FILE_PREFIX}chatgpt-websocket-1001-b.jsonl"),
            &[json!({"ts": "1003.250", "type": "websocket", "text": "frame"})],
        );
        write(
            &format!("{FILE_PREFIX}metaai-http-1001-c.jsonl"),
            &[json!({"ts": "1002.500", "type": "http", "body": "other provider"})],
        );
        let excerpt = excerpt_in(&dir, "chatgpt", 1_001_000, 1_004_000, 10, 16);
        let kinds: Vec<_> = excerpt.iter().map(|record| record["ts"].clone()).collect();
        assert_eq!(kinds, vec![json!("1002.000"), json!("1003.250")]);
        assert_eq!(
            excerpt[0]["body"],
            json!(format!("{}…[truncated]", "x".repeat(16)))
        );
        assert_eq!(
            excerpt_in(&dir, "chatgpt", 1_001_000, 1_004_000, 1, 16).len(),
            1
        );
        assert!(excerpt_in(&dir, "grok", 0, i64::MAX, 10, 16).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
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
