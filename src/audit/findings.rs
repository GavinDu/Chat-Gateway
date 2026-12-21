//! Findings engine (#1971, phase 1): every unanswered request and every failed
//! provider attempt is classified into a content-free fingerprint and
//! aggregated, so recurring problems can be detected from the gateway's own
//! records without reading any prompt or response.
//!
//! A signature holds only fixed-vocabulary fields (path, status, outcome,
//! HTTP status, error code, provider, stage, reason). Anything outside the
//! safe token alphabet is replaced by `other`, so a finding can be shown or
//! filed publicly. Findings outlive the evicted request records they
//! summarize; their own table is bounded by [`MAX_FINDINGS`].
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS findings (
    fingerprint TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    signature TEXT NOT NULL,
    occurrences INTEGER NOT NULL,
    first_seen_ms INTEGER NOT NULL,
    last_seen_ms INTEGER NOT NULL,
    samples TEXT NOT NULL,
    detail TEXT
);
CREATE INDEX IF NOT EXISTS findings_last_seen ON findings(last_seen_ms);
";

/// Most recent request ids kept per finding as evidence pointers.
const MAX_SAMPLES: usize = 5;
/// Distinct fingerprints kept; the least recently seen are dropped first.
pub(super) const MAX_FINDINGS: i64 = 10_000;

/// Finding kinds: [`record_request`] raises the first two, telemetry
/// detectors the third.
pub(super) const KINDS: [&str; 3] = ["request", "attempt", "telemetry"];

/// Databases created before telemetry findings lack `detail`.
pub(super) fn migrate(connection: &Connection) -> rusqlite::Result<()> {
    let has_detail = connection
        .prepare("SELECT 1 FROM pragma_table_info('findings') WHERE name = 'detail'")?
        .exists([])?;
    if !has_detail {
        connection.execute_batch("ALTER TABLE findings ADD COLUMN detail TEXT")?;
    }
    Ok(())
}

/// Replace every string in a signature with its fixed-vocabulary token, so
/// callers outside this module cannot store content in a finding.
pub(super) fn sanitize(signature: &Value) -> Value {
    match signature {
        Value::String(text) => token(Some(text)),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), sanitize(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(sanitize).collect()),
        other => other.clone(),
    }
}

/// Numbers only: telemetry detail must not carry text either.
fn numeric_detail(detail: &Value) -> Value {
    match detail {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(_, value)| value.is_number())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        _ => Value::Null,
    }
}

/// Record one telemetry finding raised by a detector.
pub(super) fn record_telemetry(
    connection: &Connection,
    signature: &Value,
    detail: &Value,
    at_ms: i64,
) -> rusqlite::Result<()> {
    let signature = sanitize(signature);
    upsert(connection, "telemetry", &signature, None, at_ms)?;
    connection.execute(
        "UPDATE findings SET detail = ?2 WHERE fingerprint = ?1",
        params![
            fingerprint("telemetry", &signature),
            numeric_detail(detail).to_string()
        ],
    )?;
    Ok(())
}

/// A fixed-vocabulary token, or `other` when the value could carry content.
fn token(value: Option<&str>) -> Value {
    match value {
        None => Value::Null,
        Some(value)
            if !value.is_empty()
                && value.len() <= 64
                && value.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'_' | b'-' | b'.')
                }) =>
        {
            Value::String(value.to_owned())
        }
        Some(_) => Value::String("other".to_owned()),
    }
}

/// Paths are gateway routes; keep the static route shape. A segment that is
/// not a plain lowercase word (ids, titles, anything with digits) is `:id`.
fn path_token(path: &str) -> Value {
    let route: Vec<&str> = path
        .split('?')
        .next()
        .unwrap_or_default()
        .split('/')
        .map(|segment| {
            let word = segment.len() <= 64
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || matches!(byte, b'_' | b'-' | b'.'));
            if segment == "v1" || word {
                segment
            } else {
                ":id"
            }
        })
        .collect();
    Value::String(route.join("/"))
}

pub(super) fn fingerprint(kind: &str, signature: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(kind.as_bytes());
    hasher.update([0]);
    hasher.update(signature.to_string().as_bytes());
    let digest = hasher.finalize();
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Error codes the client received (`error.code`, else `error.type`).
fn error_code(errors: &[Value]) -> Option<String> {
    errors.iter().find_map(|error| {
        error
            .get("code")
            .or_else(|| error.get("type"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
}

fn upsert(
    connection: &Connection,
    kind: &str,
    signature: &Value,
    request_id: Option<&str>,
    at_ms: i64,
) -> rusqlite::Result<()> {
    let fingerprint = fingerprint(kind, signature);
    let samples: Option<String> = connection
        .query_row(
            "SELECT samples FROM findings WHERE fingerprint = ?1",
            params![fingerprint],
            |row| row.get(0),
        )
        .optional()?;
    let mut samples: Vec<String> = samples
        .and_then(|samples| serde_json::from_str(&samples).ok())
        .unwrap_or_default();
    if let Some(request_id) = request_id {
        samples.retain(|sample| sample != request_id);
        samples.insert(0, request_id.to_owned());
        samples.truncate(MAX_SAMPLES);
    }
    let samples = Value::from(samples).to_string();
    connection.execute(
        "INSERT INTO findings (fingerprint, kind, signature, occurrences, first_seen_ms, \
         last_seen_ms, samples) VALUES (?1, ?2, ?3, 1, ?4, ?4, ?5) \
         ON CONFLICT(fingerprint) DO UPDATE SET occurrences = occurrences + 1, \
         last_seen_ms = MAX(last_seen_ms, ?4), samples = ?5",
        params![fingerprint, kind, signature.to_string(), at_ms, samples],
    )?;
    Ok(())
}

/// Classify one closed request. Returns how many findings of each kind
/// (`[request, attempt]`) it contributed.
pub(super) fn record_request(
    connection: &Connection,
    request_id: &str,
) -> rusqlite::Result<[u64; 2]> {
    let row = connection
        .query_row(
            "SELECT path, status, answered, outcome, http_status, response_body, \
             COALESCE(finished_at_ms, started_at_ms) FROM requests WHERE request_id = ?1",
            params![request_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<bool>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<Vec<u8>>>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((path, status, answered, outcome, http_status, body, at_ms)) = row else {
        return Ok([0, 0]);
    };
    let mut counts = [0, 0];
    if answered != Some(true) {
        let (_, errors) = super::reconstruct_response(&super::body_text(body));
        let signature = json!({
            "path": path_token(&path),
            "status": token(Some(&status)),
            "outcome": token(outcome.as_deref()),
            "http_status": http_status,
            "error_code": token(error_code(&errors).as_deref()),
        });
        upsert(connection, "request", &signature, Some(request_id), at_ms)?;
        counts[0] = 1;
    }
    // Every failed attempt, including ones a later provider recovered from:
    // failover hides them from the client but they are still problems.
    let mut statement = connection.prepare(
        "SELECT provider, attrs FROM spans WHERE request_id = ?1 AND name = 'attempt_failed' \
         ORDER BY seq",
    )?;
    let attempts = statement
        .query_map(params![request_id], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut seen = std::collections::HashSet::new();
    for (provider, attrs) in attempts {
        let attrs: Value = serde_json::from_str(&attrs).unwrap_or(Value::Null);
        let signature = json!({
            "provider": token(provider.as_deref()),
            "stage": token(attrs.get("stage").and_then(Value::as_str)),
            "reason": token(attrs.get("reason").and_then(Value::as_str)),
        });
        // One occurrence per request for each distinct attempt failure.
        if seen.insert(signature.to_string()) {
            upsert(connection, "attempt", &signature, Some(request_id), at_ms)?;
            counts[1] += 1;
        }
    }
    Ok(counts)
}

/// `PRAGMA user_version` of an audit database whose closed records have all
/// been classified.
const CLASSIFIED_VERSION: i64 = 1;

/// Classify the closed records written before the findings engine existed,
/// once per database. Returns the number of records classified.
pub(super) fn backfill(connection: &Connection) -> rusqlite::Result<usize> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version >= CLASSIFIED_VERSION {
        return Ok(0);
    }
    let transaction = connection.unchecked_transaction()?;
    let ids = transaction
        .prepare(
            "SELECT request_id FROM requests WHERE status != 'in_flight' ORDER BY started_at_ms",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in &ids {
        record_request(&transaction, id)?;
    }
    transaction.pragma_update(None, "user_version", CLASSIFIED_VERSION)?;
    transaction.commit()?;
    Ok(ids.len())
}

/// Keep the newest [`MAX_FINDINGS`] fingerprints.
pub(super) fn sweep(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute(
        "DELETE FROM findings WHERE fingerprint IN (SELECT fingerprint FROM findings \
         ORDER BY last_seen_ms DESC, fingerprint LIMIT -1 OFFSET ?1)",
        params![MAX_FINDINGS],
    )?;
    Ok(())
}

/// One finding by fingerprint, in the same shape as [`list`].
pub(super) fn get(connection: &Connection, fingerprint: &str) -> rusqlite::Result<Option<Value>> {
    let all = list(
        connection,
        &FindingsQuery {
            kind: None,
            since_ms: None,
            limit: Some(1000),
        },
    )?;
    Ok(all["findings"]
        .as_array()
        .and_then(|findings| findings.iter().find(|f| f["fingerprint"] == fingerprint))
        .cloned())
}

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct FindingsQuery {
    kind: Option<String>,
    since_ms: Option<i64>,
    limit: Option<u32>,
}

/// Findings, most recently seen first.
pub(super) fn list(connection: &Connection, query: &FindingsQuery) -> rusqlite::Result<Value> {
    let limit = i64::from(query.limit.unwrap_or(100).clamp(1, 1000));
    let mut statement = connection.prepare(
        "SELECT fingerprint, kind, signature, occurrences, first_seen_ms, last_seen_ms, samples, \
         detail FROM findings WHERE (?1 IS NULL OR kind = ?1) AND (?2 IS NULL OR last_seen_ms >= ?2) \
         ORDER BY last_seen_ms DESC, fingerprint LIMIT ?3",
    )?;
    let findings = statement
        .query_map(params![query.kind, query.since_ms, limit], |row| {
            let signature: String = row.get(2)?;
            let samples: String = row.get(6)?;
            let detail: Option<String> = row.get(7)?;
            Ok(json!({
                "fingerprint": row.get::<_, String>(0)?,
                "kind": row.get::<_, String>(1)?,
                "signature": serde_json::from_str::<Value>(&signature).unwrap_or(Value::Null),
                "occurrences": row.get::<_, i64>(3)?,
                "first_seen_ms": row.get::<_, i64>(4)?,
                "last_seen_ms": row.get::<_, i64>(5)?,
                "sample_request_ids": serde_json::from_str::<Value>(&samples).unwrap_or(Value::Null),
                "detail": detail
                    .and_then(|detail| serde_json::from_str::<Value>(&detail).ok())
                    .unwrap_or(Value::Null),
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({ "findings": findings }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_keep_only_fixed_vocabulary() {
        assert_eq!(
            token(Some("first_stream_event")),
            json!("first_stream_event")
        );
        assert_eq!(token(Some("gpt-4.1")), json!("gpt-4.1"));
        assert_eq!(token(Some("This response couldn't load")), json!("other"));
        assert_eq!(token(Some("Provider_Failure")), json!("other"));
        assert_eq!(token(Some(&"a".repeat(65))), json!("other"));
        assert_eq!(token(None), Value::Null);
        assert_eq!(
            path_token("/v1/chat/completions?x=1"),
            json!("/v1/chat/completions")
        );
        assert_eq!(
            path_token("/v1/conversations/Secret Title"),
            json!("/v1/conversations/:id")
        );
        assert_eq!(
            path_token("/v1/conversations/3f2a9c1e-77aa"),
            json!("/v1/conversations/:id")
        );
    }

    #[test]
    fn fingerprints_are_stable_and_kind_scoped() {
        let signature = json!({"provider": "metaai", "stage": "s", "reason": "r"});
        assert_eq!(
            fingerprint("attempt", &signature),
            fingerprint("attempt", &signature)
        );
        assert_ne!(
            fingerprint("attempt", &signature),
            fingerprint("request", &signature)
        );
        assert_eq!(fingerprint("attempt", &signature).len(), 16);
    }
}
