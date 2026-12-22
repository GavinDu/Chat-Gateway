//! Private, page-scoped transport for ChatGPT's WebSocket client.
//!
//! The pinned Obscura WebSocket opens synthetically and discards send(). This
//! bridge fulfills private same-origin fetches in-process; it opens no listener,
//! writes no credentials, and forwards only validated first-party WSS requests.
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{SinkExt, StreamExt};
use obscura_core::{Browser, InterceptResolution, Page};
use serde_json::{json, Value};
use std::{collections::HashMap, net::IpAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch, Mutex},
};
use tokio_tungstenite::{
    tungstenite::{
        client::IntoClientRequest,
        protocol::{CloseFrame, WebSocketConfig},
        Message,
    },
    WebSocketStream,
};

const BRIDGE_PATH: &str = "/.well-known/chat-gateway-websocket";
const MAX_COMMAND: usize = 1_048_576;
const MAX_SOCKETS: usize = 16;
// Bridge commands, including slow DNS/TLS opens and 5-second read polls,
// cannot spawn an unbounded number of per-page tasks.
const MAX_INFLIGHT_COMMANDS: usize = 64;
const MAX_DELIVERY_RECEIPTS: u64 = 256;

struct DeliveryReceipt {
    nonce: uuid::Uuid,
    sequence: u64,
}

struct DeliveryDiagnostics {
    page_scope: uuid::Uuid,
    issued: std::sync::atomic::AtomicU64,
}

impl Default for DeliveryDiagnostics {
    fn default() -> Self {
        Self {
            page_scope: uuid::Uuid::new_v4(),
            issued: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl DeliveryDiagnostics {
    fn issue(&self) -> Option<DeliveryReceipt> {
        use std::sync::atomic::Ordering::Relaxed;
        let previous = self
            .issued
            .try_update(Relaxed, Relaxed, |n| {
                (n < MAX_DELIVERY_RECEIPTS).then_some(n + 1)
            })
            .ok()?;
        Some(DeliveryReceipt {
            nonce: uuid::Uuid::new_v4(),
            sequence: previous + 1,
        })
    }

    fn observe(&self, receipt: &DeliveryReceipt, stage: &'static str) {
        tracing::info!(
            target: "chat_gateway::websocket_delivery_receipt",
            scope = "page_local_unjoined",
            page_scope = %self.page_scope,
            observation_sequence = receipt.sequence,
            stage,
            "ChatGPT page-local WebSocket observation (content-free)"
        );
    }
}

struct SocketHandle {
    outgoing: mpsc::Sender<Message>,
    incoming: Arc<Mutex<mpsc::Receiver<Value>>>,
    // The map entry is the sole sender. Its removal cancels all waiters,
    // even when they still own a cloned incoming/outgoing channel.
    lifetime: watch::Sender<()>,
    pending_delivery: Option<DeliveryReceipt>,
}
#[derive(Default)]
struct State {
    sockets: Mutex<HashMap<u64, SocketHandle>>,
    next_id: std::sync::atomic::AtomicU64,
    generation: std::sync::atomic::AtomicU64,
    closed: std::sync::atomic::AtomicBool,
    delivery_diagnostics: Option<DeliveryDiagnostics>,
    /// Owner-directed raw frame capture for this page's bridge, if enabled.
    raw_capture: Option<Arc<super::raw_capture::RawCaptureSink>>,
    /// This bridge serves Meta AI (refusal frames are recognized only there).
    metaai: bool,
}

impl State {
    async fn acknowledge_delivery(&self, id: u64, supplied: Option<&str>) -> bool {
        let Some(diagnostics) = &self.delivery_diagnostics else {
            return false;
        };
        let mut sockets = self.sockets.lock().await;
        let Some(socket) = sockets.get_mut(&id) else {
            return false;
        };
        // A stale or foreign token cannot consume the current receipt. An
        // ordinary next read without a receipt still marks it unacknowledged.
        let Some(expected) = socket.pending_delivery.take_if(|expected| {
            supplied.is_none_or(|value| uuid::Uuid::parse_str(value).ok() == Some(expected.nonce))
        }) else {
            return false;
        };
        let acknowledged = supplied.is_some();
        diagnostics.observe(
            &expected,
            if acknowledged {
                "js_message_dispatch_returned"
            } else {
                "unacknowledged"
            },
        );
        acknowledged
    }

    async fn open_generation(&self) -> Option<u64> {
        let sockets = self.sockets.lock().await;
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) || sockets.len() >= MAX_SOCKETS {
            return None;
        }
        Some(self.generation.load(std::sync::atomic::Ordering::SeqCst))
    }

    async fn shutdown(&self) {
        let mut sockets = self.sockets.lock().await;
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        sockets.clear();
    }
}

// A read can wait across a reset/release while holding its old receiver.
// Retain exact socket ownership, not just a numeric ID or current generation.
struct SocketReadLease {
    id: u64,
    generation: u64,
    incoming: Arc<Mutex<mpsc::Receiver<Value>>>,
    lifetime: watch::Receiver<()>,
}

impl SocketReadLease {
    async fn acquire(state: &State, id: u64) -> Option<Self> {
        let sockets = state.sockets.lock().await;
        let socket = sockets.get(&id)?;
        Some(Self {
            id,
            generation: state.generation.load(std::sync::atomic::Ordering::SeqCst),
            incoming: Arc::clone(&socket.incoming),
            lifetime: socket.lifetime.subscribe(),
        })
    }

    async fn read(mut self, state: &State) -> Option<Value> {
        let mut packet = tokio::select! {
            biased;
            _ = self.lifetime.changed() => return None,
            packet = async {
                let mut reader = self.incoming.lock().await;
                match tokio::time::timeout(Duration::from_secs(5), reader.recv()).await {
                    Ok(Some(packet)) => packet,
                    Ok(None) => json!({"type":"close","code":1006,"reason":"","clean":false}),
                    Err(_) => json!({"type":"idle"}),
                }
            } => packet,
        };
        // A stale read result is not a packet for the replacement generation.
        // Hold the same mutex as reset/release when checking the ownership.
        let mut sockets = state.sockets.lock().await;
        if state.generation.load(std::sync::atomic::Ordering::SeqCst) != self.generation {
            return None;
        }
        let socket = sockets.get_mut(&self.id)?;
        if !Arc::ptr_eq(&socket.incoming, &self.incoming) {
            return None;
        }
        if let Some(diagnostics) = &state.delivery_diagnostics {
            if matches!(packet["type"].as_str(), Some("text" | "binary")) {
                // Selecting another data packet supersedes the pending
                // receipt even after the diagnostic budget is exhausted.
                if let Some(previous) = socket.pending_delivery.take() {
                    diagnostics.observe(&previous, "unacknowledged");
                }
                if let Some(receipt) = diagnostics.issue() {
                    packet["delivery_receipt"] = json!(receipt.nonce.to_string());
                    diagnostics.observe(&receipt, "native_packet_selected");
                    socket.pending_delivery = Some(receipt);
                }
            }
        }
        Some(packet)
    }
}

fn allowed_target(target: &str) -> Option<(String, String)> {
    if target.len() > 4096 || target.contains('#') {
        return None;
    }
    let uri = target.parse::<axum::http::Uri>().ok()?;
    let authority = uri.authority()?;
    let host = uri.host()?.to_ascii_lowercase();
    // port_u16() returns None for malformed or out-of-range ports; compare
    // raw authority against the exact host and the sole permitted :443 suffix.
    // This also rejects credentials, IP literals and malformed delimiters.
    let raw_authority = authority.as_str().to_ascii_lowercase();
    if uri.scheme_str() != Some("wss")
        || (raw_authority != host && raw_authority != format!("{host}:443"))
        || !(host == "chatgpt.com" || host.ends_with(".chatgpt.com"))
        || host.len() > 253
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return None;
    }
    // CookieStore applies its normal secure/path/domain/HttpOnly policy.
    let cookie_url = format!("https://{}{}", authority, uri.path());
    Some((host, cookie_url))
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !v.is_loopback()
                && !v.is_private()
                && !v.is_link_local()
                && !v.is_unspecified()
                && !v.is_multicast()
                && !v.is_broadcast()
                && !v.is_documentation()
                && o[0] != 0
                && !(o[0] == 100 && (64..=127).contains(&o[1]))
                && !(o[0] == 198 && (o[1] == 18 || o[1] == 19))
                // Special-use and obsolete transition ranges must never
                // become a local-network credential delivery path.
                && !(o[0] == 192 && o[1] == 0 && o[2] == 0)
                && !(o[0] == 192 && o[1] == 88 && o[2] == 99)
                && o[0] < 240
        }
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return public_ip(IpAddr::V4(v4));
            }
            // Admit only unicast 2000::/3, excluding non-routed or special
            // transition/documentation ranges. IPv4-mapped values above use
            // IPv4's stricter public-only policy.
            (v.segments()[0] & 0xe000) == 0x2000
                && !v.is_multicast()
                && !v.is_unique_local()
                && !v.is_unicast_link_local()
                && !(v.segments()[0] == 0x2001 && v.segments()[1] == 0)
                && !(v.segments()[0] == 0x2001 && v.segments()[1] == 0x0db8)
                && !(v.segments()[0] == 0x2001 && (v.segments()[1] & 0xfff0) == 0x0010)
                && v.segments()[0] != 0x2002
        }
    }
}

fn allowed_target_for_origin(origin: &str, target: &str) -> Option<(String, String)> {
    if matches!(origin, "https://chatgpt.com" | "https://www.chatgpt.com") {
        return allowed_target(target);
    }
    if !matches!(origin, "https://meta.ai" | "https://www.meta.ai")
        || target.len() > 4096
        || target.contains('#')
    {
        return None;
    }
    let uri = target.parse::<axum::http::Uri>().ok()?;
    let authority = uri.authority()?.as_str();
    if uri.scheme_str() != Some("wss")
        || !matches!(authority, "gateway.meta.ai" | "gateway.meta.ai:443")
        || uri.path() != "/ws/clippy"
    {
        return None;
    }
    Some((
        "gateway.meta.ai".into(),
        "https://gateway.meta.ai/ws/clippy".into(),
    ))
}

fn bridge_origin(url: &str, metaai: bool) -> Option<&'static str> {
    if metaai {
        return match url {
            "https://meta.ai/.well-known/chat-gateway-websocket" => Some("https://meta.ai"),
            "https://www.meta.ai/.well-known/chat-gateway-websocket" => Some("https://www.meta.ai"),
            _ => None,
        };
    }
    if url == format!("https://chatgpt.com{BRIDGE_PATH}") {
        Some("https://chatgpt.com")
    } else if url == format!("https://www.chatgpt.com{BRIDGE_PATH}") {
        Some("https://www.chatgpt.com")
    } else {
        None
    }
}

async fn register_socket<S>(
    state: &Arc<State>,
    socket: WebSocketStream<S>,
    generation: u64,
) -> Option<u64>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut sockets = state.sockets.lock().await;
    if state.closed.load(std::sync::atomic::Ordering::SeqCst)
        || sockets.len() >= MAX_SOCKETS
        || state.generation.load(std::sync::atomic::Ordering::SeqCst) != generation
    {
        return None;
    }
    let id = state
        .next_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        + 1;
    let (outgoing, outgoing_rx) = mpsc::channel::<Message>(16);
    let (incoming_tx, incoming_rx) = mpsc::channel::<Value>(8);
    let (lifetime, shutdown) = watch::channel(());
    sockets.insert(
        id,
        SocketHandle {
            outgoing,
            incoming: Arc::new(Mutex::new(incoming_rx)),
            lifetime,
            pending_delivery: None,
        },
    );
    drop(sockets);
    tokio::spawn(run_until_socket_released(
        shutdown,
        drive_socket(
            socket,
            outgoing_rx,
            incoming_tx,
            state.raw_capture.clone(),
            state.metaai,
        ),
    ));
    Some(id)
}

// Cancel the entire I/O future, not merely the top-level read select.
// This covers a blocked write, pong, incoming queue send or close handshake.
async fn run_until_socket_released(
    mut shutdown: watch::Receiver<()>,
    work: impl std::future::Future<Output = ()>,
) {
    tokio::select! {
        biased;
        _ = shutdown.changed() => {},
        _ = work => {},
    }
}

/// Meta AI's gateway stream frames are an 8-byte header (type `0x0d`)
/// followed by one protobuf message in field 1. A provider refusal can carry
/// either a field-10 sub-message holding non-empty error text, or a field-1
/// sub-message holding non-empty text in field 1 with field 2 set to 1 and no
/// answer content in turn field 4 (the withdrawn-reply shape). Structure only:
/// the text itself is never inspected or logged, so localized messages are
/// detected the same way.
fn is_metaai_refusal_frame(frame: &[u8]) -> bool {
    let Some(turn) = metaai_turn(frame) else {
        return false;
    };

    let typed_refusal = pb_field(turn, 10)
        .and_then(|error| pb_field(error, 1))
        .is_some_and(|text| !text.is_empty());
    let withdrawn_reply = pb_field(turn, 1).is_some_and(|withdrawal| {
        pb_varint_field(withdrawal, 2) == Some(1)
            && pb_field(withdrawal, 1).is_some_and(|text| !text.is_empty())
            && pb_field(turn, 4).is_none()
    });

    typed_refusal || withdrawn_reply
}

/// Meta AI answer frames carry, under turn field 4, the provider's own
/// cumulative Markdown for the reply so far (field 2), next to a per-frame
/// delta and a rendering view model. The frame's top-level field 4 is the
/// response id. The rendered page loses structure (code tokens, list
/// markers, table cells), so this Markdown is the authoritative reply text.
/// Returns `(response_id, markdown)`; nothing is logged.
#[cfg(test)]
fn metaai_answer_markdown(frame: &[u8]) -> Option<(String, String)> {
    let update = metaai_answer_update(frame)?;
    Some((update.id, update.markdown?))
}

/// One Meta AI answer frame: the response id, the cumulative Markdown when
/// the frame carries it, and whether the frame marks the end of the reply
/// stream (top-level field 8 or 3 set to 1; live: field 8 arrives right
/// after the last content delta, field 3 with the final full response).
#[derive(Debug, Clone, PartialEq, Eq)]
struct MetaAiAnswerUpdate {
    id: String,
    markdown: Option<String>,
    done: bool,
    /// The final frame of a reply that holds no answer (#2035).
    empty: bool,
}

fn metaai_answer_update(frame: &[u8]) -> Option<MetaAiAnswerUpdate> {
    let turn = metaai_turn(frame)?;
    let content = pb_field(turn, 4)?;
    let id = pb_field(&frame[8..], 4)
        .and_then(|id| std::str::from_utf8(id).ok())
        .filter(|id| !id.is_empty())?
        .to_owned();
    let markdown = pb_field(content, 2)
        .and_then(|text| std::str::from_utf8(text).ok())
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let done =
        pb_varint_field(&frame[8..], 8) == Some(1) || pb_varint_field(&frame[8..], 3) == Some(1);
    let empty = markdown.is_none()
        && pb_varint_field(&frame[8..], 3) == Some(1)
        && pb_field(content, 10).is_some_and(metaai_layout_has_no_answer);
    (markdown.is_some() || done).then_some(MetaAiAnswerUpdate {
        id,
        markdown,
        done,
        empty,
    })
}

/// Whether a finished reply's layout shows nothing but its thinking status
/// or suggested follow-ups. Meta AI ends about one turn in fifteen like this;
/// without this check the gateway waited 300 s for text that never came, or
/// returned the page's "Show thinking" label (#2035). Any other section, such
/// as an image, counts as an answer, and so does a layout that is not
/// understood.
fn metaai_layout_has_no_answer(layout: &[u8]) -> bool {
    let Ok(layout) = serde_json::from_slice::<Value>(layout) else {
        return false;
    };
    let Some(sections) = layout.get("sections").and_then(Value::as_array) else {
        return false;
    };
    sections.iter().all(|section| {
        matches!(
            section
                .pointer("/view_model/primitive/__typename")
                .and_then(Value::as_str),
            Some("GenAIBotThinkingStatusPrimitive" | "GenAIClippyFollowUpPrimitive")
        )
    })
}

/// Varint field `number` inside `message`, if present.
fn pb_varint_field(message: &[u8], number: u64) -> Option<u64> {
    let mut at = 0;
    while at < message.len() {
        let key = pb_varint(message, &mut at)?;
        match key & 7 {
            0 => {
                let value = pb_varint(message, &mut at)?;
                if key >> 3 == number {
                    return Some(value);
                }
            }
            1 => at = at.checked_add(8)?,
            5 => at = at.checked_add(4)?,
            2 => {
                let len = usize::try_from(pb_varint(message, &mut at)?).ok()?;
                at = at.checked_add(len)?;
            }
            _ => return None,
        }
    }
    None
}

/// ChatGPT's notification socket sends `{"type":"message","topic_id":
/// "conversations","payload":{"type":"conversation-turn-complete",...}}`
/// when a turn finishes server-side. Structure only; nothing is logged.
fn is_chatgpt_turn_complete(text: &str) -> bool {
    if !text.contains("conversation-turn-complete") {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let messages: Vec<&Value> = match &value {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    messages.iter().any(|message| {
        message.get("topic_id").and_then(Value::as_str) == Some("conversations")
            && message
                .get("payload")
                .and_then(|payload| payload.get("type"))
                .and_then(Value::as_str)
                == Some("conversation-turn-complete")
    })
}

/// The turn message (field 1) after Meta AI's 8-byte frame header (type `0x0d`).
fn metaai_turn(frame: &[u8]) -> Option<&[u8]> {
    if frame.len() < 9 || frame[0] != 0x0d {
        return None;
    }
    pb_field(&frame[8..], 1)
}

fn pb_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// Length-delimited protobuf field `number` inside `message`, if present.
fn pb_field(message: &[u8], number: u64) -> Option<&[u8]> {
    let mut at = 0;
    while at < message.len() {
        let key = pb_varint(message, &mut at)?;
        match key & 7 {
            0 => {
                pb_varint(message, &mut at)?;
            }
            1 => at = at.checked_add(8)?,
            5 => at = at.checked_add(4)?,
            2 => {
                let len = usize::try_from(pb_varint(message, &mut at)?).ok()?;
                let end = at.checked_add(len)?;
                let value = message.get(at..end)?;
                if key >> 3 == number {
                    return Some(value);
                }
                at = end;
            }
            _ => return None,
        }
    }
    None
}

async fn drive_socket<S>(
    socket: WebSocketStream<S>,
    mut outgoing_rx: mpsc::Receiver<Message>,
    incoming_tx: mpsc::Sender<Value>,
    raw_capture: Option<Arc<super::raw_capture::RawCaptureSink>>,
    metaai: bool,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut write, mut read) = socket.split();
    loop {
        tokio::select! {
            command = outgoing_rx.recv() => {
                let Some(command) = command else { break };
                tracing::debug!(provider="chatgpt", frame_bytes=command.len(), "ChatGPT WebSocket sending frame");
                if let Some(capture) = &raw_capture {
                    match &command {
                        Message::Text(text) => capture.record_ws_frame("send", Some(text), None),
                        Message::Binary(bytes) => capture.record_ws_frame("send", None, Some(bytes)),
                        _ => {}
                    }
                }
                if !matches!(tokio::time::timeout(Duration::from_secs(10), write.send(command)).await, Ok(Ok(()))) {
                    let _ = incoming_tx.try_send(json!({"type":"close","code":1006,"reason":"","clean":false}));
                    break;
                }
            }
            frame = read.next() => {
                let packet = match frame {
                    Some(Ok(Message::Text(text))) => {
                        let json_error=serde_json::from_str::<Value>(&text).ok().is_some_and(|v|v.get("error").is_some() || v["type"]=="error");
                        tracing::debug!(provider="chatgpt", frame_bytes=text.len(), json_error, "ChatGPT WebSocket received text");
                        if let Some(capture) = &raw_capture { capture.record_ws_frame("recv", Some(&text), None); }
                        // ChatGPT's conversations topic announces a finished
                        // turn; flag it (no content) as an explicit done signal.
                        if !metaai && is_chatgpt_turn_complete(&text) {
                            json!({"type":"text","data":text,"turn_complete":true})
                        } else {
                            json!({"type":"text","data":text})
                        }
                    },
                    Some(Ok(Message::Binary(bytes))) => {
                        tracing::debug!(provider="chatgpt", frame_bytes=bytes.len(), "ChatGPT WebSocket received binary");
                        if let Some(capture) = &raw_capture { capture.record_ws_frame("recv", None, Some(&bytes)); }
                        if metaai && is_metaai_refusal_frame(&bytes) {
                            tracing::warn!(provider="metaai", frame_bytes=bytes.len(), "Meta AI declined the turn (stream refusal frame)");
                            json!({"type":"binary","data":STANDARD.encode(bytes),"provider_refusal":true})
                        } else if let Some(update) = metaai.then(|| metaai_answer_update(&bytes)).flatten() {
                            json!({"type":"binary","data":STANDARD.encode(bytes),"stream_reply":{"id":update.id,"text":update.markdown,"done":update.done,"empty":update.empty}})
                        } else {
                            json!({"type":"binary","data":STANDARD.encode(bytes)})
                        }
                    },
                    Some(Ok(Message::Close(frame))) => {
                        let (code, reason) = frame.map(|f|(u16::from(f.code), f.reason.into_owned())).unwrap_or((1000,String::new()));
                        let _ = incoming_tx.try_send(json!({"type":"close","code":code,"reason":reason,"clean":true}));
                        break;
                    }
                    Some(Ok(Message::Ping(bytes))) => {
                        if write.send(Message::Pong(bytes)).await.is_err() { break; }
                        continue;
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => continue,
                    _ => {
                        let _ = incoming_tx.try_send(json!({"type":"close","code":1006,"reason":"","clean":false}));
                        break;
                    }
                };
                // Bound both queues; never buffer unlimited provider data.
                if !matches!(tokio::time::timeout(Duration::from_secs(15), incoming_tx.send(packet)).await, Ok(Ok(()))) {
                    tracing::warn!(provider="chatgpt", category="websocket_receive_stalled", "ChatGPT transport receiver stalled");
                    let _ = write.close().await;
                    break;
                }
            }
        }
    }
}

async fn command(
    state: &Arc<State>,
    cookies: &obscura_core::CookieStore,
    origin: &str,
    input: Value,
) -> Value {
    let fail = || json!({"ok":false});
    let provider = match origin {
        "https://chatgpt.com" | "https://www.chatgpt.com" => "chatgpt",
        "https://meta.ai" | "https://www.meta.ai" => "metaai",
        _ => return fail(),
    };
    match input["op"].as_str().unwrap_or("") {
        "reset" => {
            let mut sockets = state.sockets.lock().await;
            state
                .generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            sockets.clear();
            json!({"ok":true})
        }
        "open" => {
            let Some(target) = input["url"].as_str() else {
                return fail();
            };
            let Some((host, cookie_url)) = allowed_target_for_origin(origin, target) else {
                return fail();
            };
            let Some(ua) = input["ua"].as_str().filter(|s| s.len() <= 1024) else {
                return fail();
            };
            let Some(generation) = state.open_generation().await else {
                return fail();
            };
            let attempt = async {
                let addresses: Vec<_> = tokio::net::lookup_host((host.as_str(), 443))
                    .await
                    .ok()?
                    .collect();
                if addresses.is_empty() || addresses.iter().any(|a| !public_ip(a.ip())) {
                    return None;
                }
                // Race a bounded set of addresses so an unreachable IPv6
                // route cannot consume the SPA's socket-open deadline before
                // a working IPv4 route is tried (or vice versa).
                let mut addresses = addresses;
                addresses.sort_by_key(|address| address.is_ipv6());
                let mut attempts: futures_util::stream::FuturesUnordered<_> = addresses
                    .into_iter()
                    .take(16)
                    .enumerate()
                    .map(|(index, address)| async move {
                        tokio::time::sleep(Duration::from_millis(150 * index as u64)).await;
                        tokio::time::timeout(
                            Duration::from_secs(3),
                            tokio::net::TcpStream::connect(address),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok)
                    })
                    .collect();
                let mut tcp = None;
                while let Some(result) = attempts.next().await {
                    if result.is_some() {
                        tcp = result;
                        break;
                    }
                }
                drop(attempts);
                let tcp = tcp?;
                let mut request = target.into_client_request().ok()?;
                let headers = request.headers_mut();
                headers.insert("Origin", origin.parse().ok()?);
                headers.insert("User-Agent", ua.parse().ok()?);
                let values = cookies.get_for_url(&cookie_url).ok()?;
                let cookie = values
                    .iter()
                    .map(|c| format!("{}={}", c.name, c.value))
                    .collect::<Vec<_>>()
                    .join("; ");
                if !cookie.is_empty() {
                    headers.insert("Cookie", cookie.parse().ok()?);
                }
                let protocols: Vec<&str> = input["protocols"]
                    .as_array()?
                    .iter()
                    .map(Value::as_str)
                    .collect::<Option<_>>()?;
                if protocols.len() > 16 || protocols.iter().any(|s| s.len() > 256) {
                    return None;
                }
                if !protocols.is_empty() {
                    headers.insert("Sec-WebSocket-Protocol", protocols.join(", ").parse().ok()?);
                }
                let config = WebSocketConfig {
                    max_message_size: Some(4 * MAX_COMMAND),
                    max_frame_size: Some(4 * MAX_COMMAND),
                    ..Default::default()
                };
                let (socket, response) = match tokio_tungstenite::client_async_tls_with_config(
                    request,
                    tcp,
                    Some(config),
                    None,
                )
                .await
                {
                    Ok(result) => result,
                    Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                        tracing::warn!(
                            provider,
                            status = response.status().as_u16(),
                            "Provider WebSocket handshake rejected"
                        );
                        return None;
                    }
                    Err(_) => return None,
                };
                tracing::info!(
                    provider,
                    host = host.as_str(),
                    "Provider WebSocket connected"
                );
                let protocol = response
                    .headers()
                    .get("Sec-WebSocket-Protocol")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let id = register_socket(state, socket, generation).await?;
                Some(json!({"ok":true,"id":id,"protocol":protocol}))
            };
            match tokio::time::timeout(Duration::from_secs(15), attempt).await {
                Ok(Some(value)) => value,
                _ => {
                    tracing::warn!(
                        provider,
                        category = "websocket_connect_failed",
                        "Provider transport connection failed"
                    );
                    fail()
                }
            }
        }
        "read" => {
            let Some(id) = input["id"].as_u64() else {
                return fail();
            };
            state
                .acknowledge_delivery(id, input["delivery_receipt"].as_str())
                .await;
            let Some(reader) = SocketReadLease::acquire(state, id).await else {
                return fail();
            };
            let Some(packet) = reader.read(state).await else {
                return fail();
            };
            json!({"ok":true,"packet":packet})
        }
        "send" => {
            let Some(id) = input["id"].as_u64() else {
                return fail();
            };
            let Some(data) = input["data"].as_str().filter(|v| v.len() <= MAX_COMMAND) else {
                return fail();
            };
            let frame = if input["binary"].as_bool() == Some(true) {
                let Ok(bytes) = STANDARD.decode(data) else {
                    return fail();
                };
                Message::Binary(bytes)
            } else {
                Message::Text(data.to_owned())
            };
            let sender = state
                .sockets
                .lock()
                .await
                .get(&id)
                .map(|s| s.outgoing.clone());
            json!({"ok":sender.is_some_and(|s|s.try_send(frame).is_ok())})
        }
        "close" => {
            let Some(id) = input["id"].as_u64() else {
                return fail();
            };
            // Reject out-of-range JSON integers before conversion. A narrowing
            // cast would turn 65536 + 1000 into a seemingly valid close code.
            let Some(code) = input["code"]
                .as_u64()
                .map_or(Some(1000), |raw| u16::try_from(raw).ok())
            else {
                return fail();
            };
            if code != 1000 && !(3000..=4999).contains(&code) {
                return fail();
            }
            let reason = input["reason"].as_str().unwrap_or("");
            if reason.len() > 123 {
                return fail();
            }
            if let Some(sender) = state
                .sockets
                .lock()
                .await
                .get(&id)
                .map(|s| s.outgoing.clone())
            {
                let _ = sender.try_send(Message::Close(Some(CloseFrame {
                    code: code.into(),
                    reason: reason.to_owned().into(),
                })));
            }
            json!({"ok":true})
        }
        "release" => {
            if let Some(id) = input["id"].as_u64() {
                state.sockets.lock().await.remove(&id);
            }
            json!({"ok":true})
        }
        _ => fail(),
    }
}

pub(super) fn attach(browser: &Browser, page: &mut Page) {
    attach_for_site(browser, page, false);
}

/// Meta AI's observed DGW endpoint needs a real socket as well. Reuse the
/// bounded page-scoped bridge with an exact, disjoint target policy.
pub(super) fn attach_metaai(browser: &Browser, page: &mut Page) {
    attach_for_site(browser, page, true);
}

fn attach_for_site(browser: &Browser, page: &mut Page, metaai: bool) {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let config = json!({"token":token,"path":BRIDGE_PATH});
    let mut source =
        include_str!("chatgpt_websocket.js").replace("__BRIDGE_CONFIG__", &config.to_string());
    if metaai {
        source = source.replace(
            "['chatgpt.com', 'www.chatgpt.com']",
            "['meta.ai', 'www.meta.ai']",
        );
    }
    page.add_preload_script(&source);
    let mut requests = page.enable_interception();
    let cookies = Arc::new(browser.cookies());
    let state = Arc::new(State {
        delivery_diagnostics: (!metaai
            && super::network_tap::provider_network_tap_enabled(
                crate::providers::Provider::ChatGPT,
            ))
        .then(DeliveryDiagnostics::default),
        raw_capture: super::raw_capture::RawCaptureSink::open(
            if metaai { "metaai" } else { "chatgpt" },
            "websocket",
        ),
        metaai,
        ..State::default()
    });
    let command_capacity = Arc::new(tokio::sync::Semaphore::new(MAX_INFLIGHT_COMMANDS));
    tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            let Some(origin) = bridge_origin(&request.url, metaai) else {
                let _ = request.resolver.send(InterceptResolution::Continue {
                    url: None,
                    method: None,
                    headers: None,
                    body: None,
                });
                continue;
            };
            let supplied = request
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-chat-gateway-ws-token"))
                .map(|(_, v)| v);
            let encoded = request
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-chat-gateway-ws-command"))
                .map(|(_, v)| v);
            let parsed = supplied
                .filter(|s| *s == &token)
                .and(encoded)
                .filter(|s| s.len() <= MAX_COMMAND * 2)
                .and_then(|s| STANDARD.decode(s).ok())
                .filter(|v| v.len() <= MAX_COMMAND)
                .and_then(|v| serde_json::from_slice::<Value>(&v).ok());
            // Non-blocking admission protects the gateway from unbounded
            // concurrent intercepted commands while the page renders.
            let Ok(permit) = command_capacity.clone().try_acquire_owned() else {
                let _ = request.resolver.send(InterceptResolution::Fulfill {
                    status: 503,
                    headers: HashMap::from([
                        ("content-type".into(), "application/json".into()),
                        ("cache-control".into(), "no-store".into()),
                    ]),
                    body: r#"{"ok":false}"#.to_string(),
                    body_base64: String::new(),
                });
                continue;
            };
            let state = state.clone();
            let cookies = cookies.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let output = if let Some(input) = parsed {
                    command(&state, &cookies, origin, input).await
                } else {
                    json!({"ok":false})
                };
                let opened_id = output.get("id").and_then(Value::as_u64);
                if request
                    .resolver
                    .send(InterceptResolution::Fulfill {
                        status: 200,
                        headers: HashMap::from([
                            ("content-type".into(), "application/json".into()),
                            ("cache-control".into(), "no-store".into()),
                        ]),
                        body: output.to_string(),
                        body_base64: String::new(),
                    })
                    .is_err()
                {
                    // A navigation can cancel an open while its TLS handshake
                    // is finishing. Do not retain a socket nobody can read.
                    if let Some(id) = opened_id {
                        state.sockets.lock().await.remove(&id);
                    }
                }
            });
        }
        state.shutdown().await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn fixture_read_socket(state: &State, id: u64) -> mpsc::Sender<Value> {
        let (outgoing, _) = mpsc::channel(1);
        let (sender, receiver) = mpsc::channel(1);
        let (lifetime, _) = watch::channel(());
        state.sockets.lock().await.insert(
            id,
            SocketHandle {
                outgoing,
                incoming: Arc::new(Mutex::new(receiver)),
                lifetime,
                pending_delivery: None,
            },
        );
        sender
    }

    #[tokio::test]
    async fn delivery_receipts_are_single_use_and_bound_to_original_socket() {
        let state = State {
            delivery_diagnostics: Some(DeliveryDiagnostics::default()),
            ..State::default()
        };
        let sender = fixture_read_socket(&state, 1).await;
        let other = fixture_read_socket(&state, 2).await;
        sender
            .send(json!({"type":"text","data":"fixture"}))
            .await
            .unwrap();
        let packet = SocketReadLease::acquire(&state, 1)
            .await
            .unwrap()
            .read(&state)
            .await
            .unwrap();
        let receipt = packet["delivery_receipt"].as_str().unwrap();
        assert!(!state.acknowledge_delivery(2, Some(receipt)).await);
        assert!(state.acknowledge_delivery(1, Some(receipt)).await);
        assert!(!state.acknowledge_delivery(1, Some(receipt)).await);
        other
            .send(json!({"type":"binary","data":"Zg=="}))
            .await
            .unwrap();
        let packet = SocketReadLease::acquire(&state, 2)
            .await
            .unwrap()
            .read(&state)
            .await
            .unwrap();
        let other_receipt = packet["delivery_receipt"].as_str().unwrap();
        assert_ne!(receipt, other_receipt);
        state.sockets.lock().await.remove(&2);
        assert!(!state.acknowledge_delivery(2, Some(other_receipt)).await);
    }

    #[tokio::test]
    async fn foreign_receipt_cannot_discard_pending_acknowledgment() {
        let state = State {
            delivery_diagnostics: Some(DeliveryDiagnostics::default()),
            ..State::default()
        };
        let mut packets = Vec::new();
        for id in [1, 2] {
            let sender = fixture_read_socket(&state, id).await;
            sender
                .send(json!({"type":"text","data":"fixture"}))
                .await
                .unwrap();
            let packet = SocketReadLease::acquire(&state, id)
                .await
                .unwrap()
                .read(&state)
                .await
                .unwrap();
            packets.push(packet);
        }

        let first = packets[0]["delivery_receipt"].as_str().unwrap();
        let second = packets[1]["delivery_receipt"].as_str().unwrap();
        assert!(!state.acknowledge_delivery(2, Some(first)).await);
        assert!(state.acknowledge_delivery(2, Some(second)).await);
        assert!(!state.acknowledge_delivery(1, Some(second)).await);
        assert!(state.acknowledge_delivery(1, Some(first)).await);
    }

    #[tokio::test]
    async fn superseded_receipt_cannot_acknowledge_or_discard_current_packet() {
        let state = State {
            delivery_diagnostics: Some(DeliveryDiagnostics::default()),
            ..State::default()
        };
        let sender = fixture_read_socket(&state, 1).await;
        let mut receipts = Vec::new();
        for data in ["old-packet", "current-packet"] {
            sender
                .send(json!({"type":"text","data":data}))
                .await
                .unwrap();
            let packet = SocketReadLease::acquire(&state, 1)
                .await
                .unwrap()
                .read(&state)
                .await
                .unwrap();
            assert_eq!(packet["data"], data);
            receipts.push(packet["delivery_receipt"].as_str().unwrap().to_owned());
        }
        assert_ne!(receipts[0], receipts[1]);
        assert!(!state.acknowledge_delivery(1, Some(&receipts[0])).await);
        assert!(state.acknowledge_delivery(1, Some(&receipts[1])).await);
        assert!(!state.acknowledge_delivery(1, Some(&receipts[1])).await);
    }

    #[tokio::test]
    async fn reset_discards_queued_packets_and_fences_late_receipt_acknowledgments() {
        let state = Arc::new(State {
            delivery_diagnostics: Some(DeliveryDiagnostics::default()),
            ..State::default()
        });
        let browser = Browser::builder().stealth(false).build().unwrap();
        let cookies = browser.cookies();
        let old = fixture_read_socket(&state, 1).await;
        old.send(json!({"type":"text","data":"selected-old"}))
            .await
            .unwrap();
        let selected = SocketReadLease::acquire(&state, 1)
            .await
            .unwrap()
            .read(&state)
            .await
            .unwrap();
        let old_receipt = selected["delivery_receipt"].as_str().unwrap();
        old.send(json!({"type":"text","data":"queued-old"}))
            .await
            .unwrap();
        let queued = SocketReadLease::acquire(&state, 1).await.unwrap();

        let reset = command(
            &state,
            &cookies,
            "https://chatgpt.com",
            json!({"op":"reset"}),
        )
        .await;
        assert_eq!(reset["ok"], true);
        assert!(queued.read(&state).await.is_none());
        assert!(!state.acknowledge_delivery(1, Some(old_receipt)).await);

        let current = fixture_read_socket(&state, 2).await;
        current
            .send(json!({"type":"text","data":"current"}))
            .await
            .unwrap();
        let packet = SocketReadLease::acquire(&state, 2)
            .await
            .unwrap()
            .read(&state)
            .await
            .unwrap();
        let current_receipt = packet["delivery_receipt"].as_str().unwrap();
        assert_eq!(packet["data"], "current");
        assert_ne!(old_receipt, current_receipt);
        assert!(!state.acknowledge_delivery(2, Some(old_receipt)).await);
        assert!(state.acknowledge_delivery(2, Some(current_receipt)).await);
        assert!(!state.acknowledge_delivery(2, Some(current_receipt)).await);
    }

    #[test]
    fn delivery_receipt_budget_is_bounded_per_page() {
        let diagnostics = DeliveryDiagnostics::default();
        for sequence in 1..=MAX_DELIVERY_RECEIPTS {
            assert_eq!(diagnostics.issue().unwrap().sequence, sequence);
        }
        assert!(diagnostics.issue().is_none());
        assert_eq!(
            diagnostics
                .issued
                .load(std::sync::atomic::Ordering::Relaxed),
            MAX_DELIVERY_RECEIPTS
        );
    }

    #[tokio::test]
    async fn exhausted_receipt_budget_still_supersedes_old_pending_delivery() {
        let state = State {
            delivery_diagnostics: Some(DeliveryDiagnostics::default()),
            ..State::default()
        };
        let diagnostics = state.delivery_diagnostics.as_ref().unwrap();
        for _ in 1..MAX_DELIVERY_RECEIPTS {
            assert!(diagnostics.issue().is_some());
        }
        let sender = fixture_read_socket(&state, 1).await;
        sender
            .send(json!({"type":"text","data":"last-observed"}))
            .await
            .unwrap();
        let last = SocketReadLease::acquire(&state, 1)
            .await
            .unwrap()
            .read(&state)
            .await
            .unwrap();
        let receipt = last["delivery_receipt"].as_str().unwrap();
        assert_eq!(last["data"], "last-observed");
        assert!(state.sockets.lock().await[&1].pending_delivery.is_some());

        let unobserved = json!({"type":"binary","data":"Zg=="});
        sender.send(unobserved.clone()).await.unwrap();
        let packet = SocketReadLease::acquire(&state, 1)
            .await
            .unwrap()
            .read(&state)
            .await
            .unwrap();
        assert_eq!(packet, unobserved);
        assert!(state.sockets.lock().await[&1].pending_delivery.is_none());
        assert!(!state.acknowledge_delivery(1, Some(receipt)).await);
        assert!(diagnostics.issue().is_none());
    }

    #[tokio::test]
    async fn delivery_receipts_are_absent_without_diagnostics() {
        let state = State::default();
        let sender = fixture_read_socket(&state, 1).await;
        sender
            .send(json!({"type":"text","data":"fixture"}))
            .await
            .unwrap();
        let packet = SocketReadLease::acquire(&state, 1)
            .await
            .unwrap()
            .read(&state)
            .await
            .unwrap();
        assert!(packet.get("delivery_receipt").is_none());
    }

    #[tokio::test]
    async fn pending_socket_read_cannot_return_old_packet_after_reset() {
        let state = Arc::new(State::default());
        let sender = fixture_read_socket(&state, 1).await;
        let lease = SocketReadLease::acquire(&state, 1).await.unwrap();
        let mut pending = Box::pin(lease.read(&state));
        assert!(futures_util::poll!(&mut pending).is_pending());
        let browser = Browser::builder().stealth(false).build().unwrap();
        let cookies = browser.cookies();
        assert_eq!(
            command(
                &state,
                &cookies,
                "https://chatgpt.com",
                json!({"op":"reset"}),
            )
            .await["ok"],
            true
        );
        let replacement = fixture_read_socket(&state, 2).await;
        sender
            .send(json!({"type":"text","data":"old"}))
            .await
            .unwrap();
        assert!(pending.await.is_none());
        replacement
            .send(json!({"type":"text","data":"fresh"}))
            .await
            .unwrap();
        let reply = command(
            &state,
            &cookies,
            "https://chatgpt.com",
            json!({"op":"read","id":2}),
        )
        .await;
        assert_eq!(reply["packet"]["data"], "fresh");
    }

    #[tokio::test]
    async fn pending_socket_read_cannot_return_old_packet_after_release() {
        let state = Arc::new(State::default());
        let sender = fixture_read_socket(&state, 1).await;
        let lease = SocketReadLease::acquire(&state, 1).await.unwrap();
        let mut pending = Box::pin(lease.read(&state));
        assert!(futures_util::poll!(&mut pending).is_pending());
        let browser = Browser::builder().stealth(false).build().unwrap();
        let cookies = browser.cookies();
        assert_eq!(
            command(
                &state,
                &cookies,
                "https://chatgpt.com",
                json!({"op":"release","id":1}),
            )
            .await["ok"],
            true
        );
        sender
            .send(json!({"type":"text","data":"old"}))
            .await
            .unwrap();
        assert!(pending.await.is_none());
        assert!(SocketReadLease::acquire(&state, 1).await.is_none());
    }

    #[tokio::test]
    async fn releasing_socket_wakes_read_waiting_on_receiver_lock() {
        let state = State::default();
        let sender = fixture_read_socket(&state, 1).await;
        let first = SocketReadLease::acquire(&state, 1).await.unwrap();
        let second = SocketReadLease::acquire(&state, 1).await.unwrap();
        let mut first = Box::pin(first.read(&state));
        let mut second = Box::pin(second.read(&state));
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        state.sockets.lock().await.remove(&1);
        // Keep the sender alive and send no packet. Both waits must cancel
        // without the normal five-second read deadline or a peer response.
        assert!(futures_util::poll!(&mut second).is_ready());
        assert!(futures_util::poll!(&mut first).is_ready());
        assert!(sender.is_closed());
    }

    #[tokio::test]
    async fn owner_drop_cancels_blocked_socket_io_future() {
        struct Dropped(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let (lifetime, shutdown) = watch::channel(());
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = Arc::clone(&dropped);
        let mut work = Box::pin(run_until_socket_released(shutdown, async move {
            let _guard = Dropped(observed);
            std::future::pending::<()>().await;
        }));
        assert!(futures_util::poll!(&mut work).is_pending());
        drop(lifetime);
        assert!(futures_util::poll!(&mut work).is_ready());
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn release_drops_real_socket_even_with_retained_read_receiver() {
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (client, peer) = tokio::io::duplex(65536);
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let state = Arc::new(State::default());
        let id = register_socket(&state, socket, 0).await.unwrap();
        let lease = SocketReadLease::acquire(&state, id).await.unwrap();
        // Retain the receiver across removal. Fill the bounded incoming
        // queue so transport work can be blocked independently of the map.
        for index in 0..10 {
            peer.send(Message::Text(format!("frame-{index}")))
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            while lease.incoming.lock().await.len() < 8 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        state.sockets.lock().await.remove(&id);
        let end = tokio::time::timeout(Duration::from_secs(1), peer.next())
            .await
            .expect("owner release must drop transport without waiting for queue timeout");
        assert!(end.is_none() || end.is_some_and(|frame| frame.is_err()));
        assert!(lease.read(&state).await.is_none());
    }

    #[tokio::test]
    async fn page_shutdown_rejects_late_socket_registration_even_at_current_generation() {
        use tokio_tungstenite::tungstenite::protocol::Role;

        let state = Arc::new(State::default());
        let admitted = state.open_generation().await.unwrap();
        let sender = fixture_read_socket(&state, 1).await;
        state.shutdown().await;
        assert!(sender.is_closed());
        assert!(state.open_generation().await.is_none());
        let current = state.generation.load(std::sync::atomic::Ordering::SeqCst);
        for generation in [admitted, current] {
            let (client, _peer) = tokio::io::duplex(1024);
            let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
            assert!(register_socket(&state, socket, generation).await.is_none());
        }
        assert!(state.sockets.lock().await.is_empty());
    }

    #[test]
    fn bridge_command_capacity_is_bounded_and_recovers_after_drop() {
        let limiter = Arc::new(tokio::sync::Semaphore::new(MAX_INFLIGHT_COMMANDS));
        let permits = (0..MAX_INFLIGHT_COMMANDS)
            .map(|_| limiter.clone().try_acquire_owned().unwrap())
            .collect::<Vec<_>>();
        assert!(limiter.clone().try_acquire_owned().is_err());
        drop(permits);
        assert!(limiter.try_acquire_owned().is_ok());
    }

    #[test]
    fn targets_reject_other_origins_credentials_ports_and_plaintext() {
        for url in [
            "wss://ws.chatgpt.com/subscribe?token=fixture",
            "wss://chatgpt.com/socket",
        ] {
            assert!(allowed_target(url).is_some());
        }
        for url in [
            "ws://ws.chatgpt.com/socket",
            "wss://chatgpt.com.attacker.invalid/socket",
            "wss://user@ws.chatgpt.com/socket",
            "wss://127.0.0.1/socket",
            "wss://ws.chatgpt.com:444/socket",
            "wss://ws.chatgpt.com:65536/socket",
            "wss://ws..chatgpt.com/socket",
            "wss://-bad.chatgpt.com/socket",
            "wss://ws.chatgpt.com/socket#fragment",
        ] {
            assert!(allowed_target(url).is_none(), "{url}");
        }
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "192.0.0.1",
            "192.88.99.1",
            "2001:db8::1",
            "2002::1",
            "2001::1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()));
        }
        assert!(public_ip("1.1.1.1".parse().unwrap()));
        assert!(public_ip("2001:4860:4860::8888".parse().unwrap()));
    }

    #[tokio::test]
    async fn invalid_large_close_code_does_not_wrap_into_valid_status() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let state = Arc::new(State::default());
        let cookies = browser.cookies();
        let result = command(
            &state,
            &cookies,
            "https://chatgpt.com",
            json!({"op":"close","id":7,"code":66536}),
        )
        .await;
        assert_eq!(result["ok"], false);
    }

    #[tokio::test]
    async fn native_browser_dispatches_each_received_message_once() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body>transport fixture</body></html>")
            .await
            .unwrap();
        page.evaluate(r#"(() => {globalThis.fixturePackets=[];globalThis.fixtureTake=null;
            globalThis.fixtureAck=0;
            const push = packet => {if(fixtureTake){const take=fixtureTake;fixtureTake=null;take(packet);}else fixturePackets.push(packet);};
            globalThis.fetch=async (_url,options)=>{
                const cmd=JSON.parse(atob(options.headers['X-Chat-Gateway-WS-Command']));
                let result={ok:true};
                if(cmd.op==='open')result={ok:true,id:1,protocol:''};
                if(cmd.op==='send')push({type:'text',data:cmd.data,delivery_receipt:'fixture-receipt'});
                if(cmd.op==='close')push({type:'close',code:1000,reason:'',clean:true});
                if(cmd.op==='read'){
                    if(cmd.delivery_receipt==='fixture-receipt' && fixtureMessages===1)fixtureAck++;
                    result={ok:true,packet:fixturePackets.length?fixturePackets.shift():await new Promise(resolve=>fixtureTake=resolve)};
                }
                return {ok:true,json:async()=>result};
            };})()"#);
        let source = include_str!("chatgpt_websocket.js")
            .replace(
                "if (location.protocol !== 'https:' || !['chatgpt.com', 'www.chatgpt.com'].includes(location.hostname) || (location.port && location.port !== '443')) return;",
                "",
            )
            .replace(
                "__BRIDGE_CONFIG__",
                r#"{"path":"/fixture","token":"fixture"}"#,
            );
        page.evaluate(&source);
        page.evaluate(
            r#"(() => {globalThis.fixtureMessages=0;globalThis.fixtureClosed=false;
            const socket=new WebSocket('wss://ws.chatgpt.com/fixture');
            socket.onopen=()=>socket.send('fixture');
            socket.onmessage=e=>{fixtureMessages++;globalThis.fixtureData=e.data;socket.close();};
            socket.onclose=()=>fixtureClosed=true;})()"#,
        );
        page.settle(300).await;
        assert_eq!(page.evaluate("fixtureMessages").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("fixtureAck").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("fixtureData").as_str(), Some("fixture"));
        assert_eq!(page.evaluate("fixtureClosed").as_bool(), Some(true));
    }

    #[tokio::test]
    async fn late_send_settlement_cannot_reopen_closed_socket_buffer_or_queue() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<html><body>send fixture</body></html>")
            .await
            .unwrap();
        page.evaluate(r#"(() => {
            globalThis.fixtureSends=0;
            globalThis.fixtureCloses=0;
            globalThis.fixtureReleases=0;
            globalThis.fixtureSendFinish=null;
            globalThis.fixtureReadFinish=null;
            globalThis.fetch=async (_url,options)=>{
                const cmd=JSON.parse(atob(options.headers['X-Chat-Gateway-WS-Command']));
                let result={ok:true};
                if(cmd.op==='open')result={ok:true,id:1,protocol:''};
                if(cmd.op==='send'){
                    fixtureSends++;
                    if(fixtureSends===1)await new Promise(resolve=>fixtureSendFinish=resolve);
                }
                if(cmd.op==='read')result={ok:true,packet:await new Promise(resolve=>fixtureReadFinish=resolve)};
                if(cmd.op==='close')fixtureCloses++;
                if(cmd.op==='release')fixtureReleases++;
                return {ok:true,json:async()=>result};
            };})()"#);
        let source = include_str!("chatgpt_websocket.js")
            .replace(
                "if (location.protocol !== 'https:' || !['chatgpt.com', 'www.chatgpt.com'].includes(location.hostname) || (location.port && location.port !== '443')) return;",
                "",
            )
            .replace(
                "__BRIDGE_CONFIG__",
                r#"{"path":"/fixture","token":"fixture"}"#,
            );
        page.evaluate(&source);
        page.evaluate(
            r#"(() => {
            globalThis.fixtureSocket=new WebSocket('wss://ws.chatgpt.com/fixture');
            fixtureSocket.onopen=()=>{
                fixtureSocket.send('first');
                fixtureSocket.send('second');
                fixtureSocket.close();
            };})()"#,
        );
        page.settle(300).await;
        assert_eq!(page.evaluate("fixtureSends").as_f64(), Some(1.0));
        assert_eq!(
            page.evaluate("fixtureSocket.bufferedAmount").as_f64(),
            Some(11.0)
        );
        assert_eq!(
            page.evaluate("fixtureSocket.readyState").as_f64(),
            Some(2.0)
        );
        page.evaluate("fixtureReadFinish({type:'close',code:1000,reason:'',clean:true})");
        page.settle(300).await;
        assert_eq!(
            page.evaluate("fixtureSocket.readyState").as_f64(),
            Some(3.0)
        );
        assert_eq!(
            page.evaluate("fixtureSocket.bufferedAmount").as_f64(),
            Some(0.0)
        );
        page.evaluate("fixtureSendFinish()");
        page.settle(300).await;
        assert_eq!(
            page.evaluate("fixtureSocket.bufferedAmount").as_f64(),
            Some(0.0)
        );
        assert_eq!(page.evaluate("fixtureSends").as_f64(), Some(1.0));
        assert_eq!(page.evaluate("fixtureCloses").as_f64(), Some(0.0));
        assert_eq!(page.evaluate("fixtureReleases").as_f64(), Some(1.0));
    }

    #[tokio::test]
    async fn burst_frames_are_backpressured_without_being_dropped() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            for index in 0..64 {
                socket
                    .send(Message::Text(format!("frame-{index}")))
                    .await
                    .unwrap();
            }
            while let Some(Ok(_)) = socket.next().await {}
        });
        let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let state = Arc::new(State::default());
        let id = register_socket(&state, socket, 0).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let browser = Browser::builder().stealth(false).build().unwrap();
        let cookies = browser.cookies();
        for index in 0..64 {
            let reply = command(
                &state,
                &cookies,
                "https://chatgpt.com",
                json!({"op":"read","id":id}),
            )
            .await;
            assert_eq!(reply["packet"]["data"], format!("frame-{index}"));
        }
        command(
            &state,
            &cookies,
            "https://chatgpt.com",
            json!({"op":"reset"}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn real_socket_forwards_text_binary_and_releases_on_reset() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
                socket.send(message).await.unwrap();
            }
        });
        let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let state = Arc::new(State::default());
        let id = register_socket(&state, socket, 0).await.unwrap();
        let browser = Browser::builder().stealth(false).build().unwrap();
        let cookies = browser.cookies();
        for (binary, data) in [(false, "fixture"), (true, "AAEC/w==")] {
            assert_eq!(
                command(
                    &state,
                    &cookies,
                    "https://chatgpt.com",
                    json!({"op":"send","id":id,"binary":binary,"data":data})
                )
                .await["ok"],
                true
            );
            let reply = command(
                &state,
                &cookies,
                "https://chatgpt.com",
                json!({"op":"read","id":id}),
            )
            .await;
            assert_eq!(reply["packet"]["data"], data);
        }
        command(
            &state,
            &cookies,
            "https://chatgpt.com",
            json!({"op":"reset"}),
        )
        .await;
        assert!(state.sockets.lock().await.is_empty());
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn page_generation_reset_fences_late_socket_and_never_recycles_ids() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            // Keep all synthetic peer sockets alive until client-side
            // generation checks finish, independent of their close behavior.
            let mut peers = Vec::new();
            for _ in 0..4 {
                let (tcp, _) = listener.accept().await.unwrap();
                peers.push(tokio_tungstenite::accept_async(tcp).await.unwrap());
            }
            let _ = finish_rx.await;
            drop(peers);
        });
        let state = Arc::new(State::default());
        let browser = Browser::builder().stealth(false).build().unwrap();
        let cookies = browser.cookies();

        let (first, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let old_generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
        let first_id = register_socket(&state, first, old_generation)
            .await
            .unwrap();
        let (second, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let second_id = register_socket(&state, second, old_generation)
            .await
            .unwrap();
        assert!(second_id > first_id);

        let reset = command(
            &state,
            &cookies,
            "https://chatgpt.com",
            json!({"op":"reset"}),
        )
        .await;
        assert_eq!(reset["ok"], true);
        assert!(state.sockets.lock().await.is_empty());

        // A delayed TLS handshake that started before reset must not take
        // ownership of the new page generation, even with a valid socket.
        let (stale, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        assert!(register_socket(&state, stale, old_generation)
            .await
            .is_none());

        let current_generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
        assert!(current_generation > old_generation);
        let (current, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let current_id = register_socket(&state, current, current_generation)
            .await
            .unwrap();
        assert!(current_id > second_id, "socket ids must never ABA-reuse");
        assert_eq!(state.sockets.lock().await.len(), 1);
        for old_id in [first_id, second_id] {
            assert_eq!(
                command(
                    &state,
                    &cookies,
                    "https://chatgpt.com",
                    json!({"op":"send","id":old_id,"data":"old","binary":false}),
                )
                .await["ok"],
                false
            );
        }
        // Releasing an old identifier cannot affect the newly registered
        // socket or retroactively deliver old-generation frames.
        command(
            &state,
            &cookies,
            "https://chatgpt.com",
            json!({"op":"release","id":first_id}),
        )
        .await;
        assert_eq!(state.sockets.lock().await.len(), 1);
        command(
            &state,
            &cookies,
            "https://chatgpt.com",
            json!({"op":"reset"}),
        )
        .await;
        assert!(state.sockets.lock().await.is_empty());
        let _ = finish_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[cfg(test)]
mod metaai_target_policy_tests {
    use super::*;
    #[test]
    fn metaai_socket_targets_are_exact_and_disjoint_from_chatgpt() {
        for origin in ["https://meta.ai", "https://www.meta.ai"] {
            for target in [
                "wss://gateway.meta.ai/ws/clippy",
                "wss://gateway.meta.ai:443/ws/clippy?opaque=fixture",
            ] {
                assert!(allowed_target_for_origin(origin, target).is_some());
                assert!(allowed_target_for_origin("https://chatgpt.com", target).is_none());
            }
            for target in [
                "wss://gateway.meta.ai/ws",
                "wss://gateway.meta.ai/ws/clippy/",
                "wss://gateway.meta.ai/ws/other",
                "wss://ws.chatgpt.com/socket",
                "ws://gateway.meta.ai/ws/clippy",
                "wss://gateway.meta.ai:8086/ws",
                "wss://gateway.meta.ai:65536/ws",
                "wss://user@gateway.meta.ai/ws/clippy",
                "wss://gateway.meta.ai.attacker.test/ws",
                "wss://other.meta.ai/ws",
                "wss://gateway.meta.ai/admin",
                "wss://gateway.meta.ai/ws/clippy#secret",
                "wss://127.0.0.1/ws",
            ] {
                assert!(
                    allowed_target_for_origin(origin, target).is_none(),
                    "{target}"
                );
            }
        }
        assert!(allowed_target_for_origin(
            "https://attacker.test",
            "wss://gateway.meta.ai/ws/clippy"
        )
        .is_none());
    }
    #[test]
    fn a_page_bridge_cannot_be_reused_by_the_other_provider() {
        assert!(bridge_origin(
            "https://www.meta.ai/.well-known/chat-gateway-websocket",
            true
        )
        .is_some());
        assert!(bridge_origin(
            "https://www.meta.ai/.well-known/chat-gateway-websocket",
            false
        )
        .is_none());
        assert!(bridge_origin(
            "https://chatgpt.com/.well-known/chat-gateway-websocket",
            true
        )
        .is_none());
        assert!(bridge_origin(
            "https://www.meta.ai:8443/.well-known/chat-gateway-websocket",
            true
        )
        .is_none());
    }
}

#[cfg(test)]
mod metaai_refusal_frame_tests {
    use super::{is_metaai_refusal_frame, metaai_answer_markdown, metaai_answer_update};

    fn frame(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x0d, 0, 0, payload.len() as u8, 0, 0, 1, 0];
        out.extend_from_slice(payload);
        out
    }

    fn len_field(number: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![(number << 3) | 2, value.len() as u8];
        out.extend_from_slice(value);
        out
    }

    /// Shape of the live refusal: field 1 > field 10 > field 1 (text),
    /// followed by request UUID fields. Synthetic text only.
    #[test]
    fn refusal_frame_is_recognized_structurally() {
        let error = [len_field(1, b"SYNTHETIC-REFUSAL"), len_field(4, b"uuid-a")].concat();
        let turn = len_field(10, &error);
        assert!(is_metaai_refusal_frame(&frame(&len_field(1, &turn))));
    }

    #[test]
    fn withdrawn_reply_frame_is_recognized_as_refusal() {
        let withdrawal = [len_field(1, b"SYNTHETIC-WITHDRAWAL"), varint_field(2, 1)].concat();
        let turn = len_field(1, &withdrawal);
        assert!(is_metaai_refusal_frame(&frame(&len_field(1, &turn))));
        // The end marker (top-level field 3 = 1) does not change the shape.
        let payload = [len_field(1, &turn), varint_field(3, 1)].concat();
        assert!(is_metaai_refusal_frame(&frame(&payload)));
    }

    #[test]
    fn answer_control_and_malformed_frames_are_not_refusals() {
        // Ordinary delta/cumulative answer frame: field 1 > fields 4/1/2.
        let answer = [len_field(
            4,
            &[len_field(1, b"delta"), len_field(2, b"cumulative")].concat(),
        )]
        .concat();
        assert!(!is_metaai_refusal_frame(&frame(&len_field(1, &answer))));
        // Control and ack frames.
        assert!(!is_metaai_refusal_frame(
            b"\x0f\x00\x00\x0c\x00\x00{\"code\":200}"
        ));
        assert!(!is_metaai_refusal_frame(&[0x0c, 0, 0, 2, 0, 0, 0, 0]));
        assert!(!is_metaai_refusal_frame(b"\n"));
        // Truncated length must not panic or match.
        assert!(!is_metaai_refusal_frame(&frame(&[0x0a, 0x7f, 0x52])));
        // Empty error text is not a refusal.
        let empty = len_field(10, &len_field(1, b""));
        assert!(!is_metaai_refusal_frame(&frame(&len_field(1, &empty))));
        // A turn field 1 without field 2 == 1 is not a withdrawn reply.
        let no_marker = len_field(1, &len_field(1, b"SYNTHETIC-WITHDRAWAL"));
        assert!(!is_metaai_refusal_frame(&frame(&len_field(1, &no_marker))));
        // Field 2 == 1 with an answer (turn field 4) is not a refusal.
        let answer = [len_field(
            4,
            &[len_field(1, b"delta"), len_field(2, b"cumulative")].concat(),
        )]
        .concat();
        let withdrawn_with_answer = [
            len_field(
                1,
                &[len_field(1, b"SYNTHETIC-WITHDRAWAL"), varint_field(2, 1)].concat(),
            ),
            answer,
        ]
        .concat();
        assert!(!is_metaai_refusal_frame(&frame(&len_field(
            1,
            &withdrawn_with_answer
        ))));
    }

    /// Live answer layout: field 1 (turn) > field 4 (content) > field 1
    /// (delta) / field 2 (cumulative Markdown) / field 10 (view model),
    /// with the response id in top-level field 4. Synthetic text only.
    fn answer_frame(id: &[u8], cumulative: &[u8]) -> Vec<u8> {
        let content = [
            len_field(1, b"delta"),
            len_field(2, cumulative),
            len_field(10, b"{\"seq\":1}"),
        ]
        .concat();
        let turn = len_field(4, &content);
        frame(
            &[
                len_field(1, &turn),
                len_field(4, id),
                len_field(5, b"msg-id"),
            ]
            .concat(),
        )
    }

    #[test]
    fn answer_frame_yields_response_id_and_cumulative_markdown() {
        let markdown = b"```python\ndef f():\n    return 1\n```\n- **a**\n| A | B |";
        assert_eq!(
            metaai_answer_markdown(&answer_frame(b"resp-1", markdown)),
            Some((
                "resp-1".to_owned(),
                String::from_utf8(markdown.to_vec()).unwrap()
            ))
        );
    }

    #[test]
    fn refusal_control_and_incomplete_frames_carry_no_answer_markdown() {
        let error = len_field(10, &len_field(1, b"SYNTHETIC-REFUSAL"));
        assert_eq!(metaai_answer_markdown(&frame(&len_field(1, &error))), None);
        let withdrawal = len_field(
            1,
            &[len_field(1, b"SYNTHETIC-WITHDRAWAL"), varint_field(2, 1)].concat(),
        );
        assert_eq!(
            metaai_answer_markdown(&frame(&len_field(1, &withdrawal))),
            None
        );
        assert_eq!(metaai_answer_markdown(&answer_frame(b"", b"text")), None);
        assert_eq!(metaai_answer_markdown(&answer_frame(b"resp-1", b"")), None);
        assert_eq!(metaai_answer_markdown(&[0x0c, 0, 0, 2, 0, 0, 0, 0]), None);
        assert_eq!(metaai_answer_markdown(&frame(&[0x0a, 0x7f, 0x52])), None);
        assert_eq!(
            metaai_answer_markdown(&answer_frame(b"resp-1", b"\xff\xfe")),
            None
        );
    }

    fn varint_field(number: u8, value: u8) -> Vec<u8> {
        vec![number << 3, value]
    }

    #[test]
    fn end_of_stream_frames_mark_the_reply_done() {
        let content = len_field(4, &[len_field(2, b"final")].concat());
        let base = [len_field(1, &content), len_field(4, b"resp-1")].concat();
        let streaming = metaai_answer_update(&frame(&base)).unwrap();
        assert!(!streaming.done);
        let field8 =
            metaai_answer_update(&frame(&[base.clone(), varint_field(8, 1)].concat())).unwrap();
        assert!(field8.done);
        assert_eq!(field8.markdown.as_deref(), Some("final"));
        let field3 = metaai_answer_update(&frame(&[base, varint_field(3, 1)].concat())).unwrap();
        assert!(field3.done);
        // A done marker without text still reports completion.
        let empty_content = len_field(4, &len_field(1, b"delta"));
        let bare = [
            len_field(1, &empty_content),
            len_field(4, b"resp-1"),
            varint_field(8, 1),
        ]
        .concat();
        let bare = metaai_answer_update(&frame(&bare)).unwrap();
        assert!(bare.done && bare.markdown.is_none());
    }

    #[test]
    fn a_finished_reply_without_an_answer_is_recognized() {
        let update = |layout: &str, text: &str, last: bool| {
            // Lengths above 127 need a second varint byte.
            let field = |number: u8, value: &[u8]| {
                let mut out = vec![
                    (number << 3) | 2,
                    (value.len() & 0x7f) as u8 | 0x80,
                    (value.len() >> 7) as u8,
                ];
                out.extend_from_slice(value);
                out
            };
            let mut content = field(10, layout.as_bytes());
            if !text.is_empty() {
                content = [field(2, text.as_bytes()), content].concat();
            }
            let mut payload = [field(1, &field(4, &content)), field(4, b"resp-1")].concat();
            payload.extend(varint_field(if last { 3 } else { 8 }, 1));
            metaai_answer_update(&frame(&payload)).unwrap()
        };
        let layout = |kinds: &[&str]| {
            let sections: Vec<_> = kinds
                .iter()
                .map(|kind| serde_json::json!({"view_model": {"primitive": {"__typename": kind}}}))
                .collect();
            serde_json::json!({"response_id": "resp-1", "sections": sections}).to_string()
        };
        let thinking = "GenAIBotThinkingStatusPrimitive";
        assert!(update(&layout(&[]), "", true).empty);
        assert!(update(&layout(&[thinking]), "", true).empty);
        // An answer, an image, a frame before the last one or an unknown
        // layout never counts as empty.
        assert!(!update(&layout(&[thinking]), "text", true).empty);
        assert!(!update(&layout(&[thinking, "GenAIImagePrimitive"]), "", true).empty);
        assert!(!update(&layout(&[]), "", false).empty);
        assert!(!update("not json", "", true).empty);
        assert!(!update("{}", "", true).empty);
    }

    #[test]
    fn chatgpt_turn_complete_notifications_are_recognized() {
        use super::is_chatgpt_turn_complete;
        assert!(is_chatgpt_turn_complete(
            r#"[{"type":"message","topic_id":"conversations","payload":{"type":"conversation-turn-complete","payload":{"conversation_id":"c","current_message_id":"m"}}}]"#
        ));
        assert!(!is_chatgpt_turn_complete(
            r#"[{"type":"message","topic_id":"conversations","payload":{"type":"conversation-created","payload":{}}}]"#
        ));
        assert!(!is_chatgpt_turn_complete(
            r#"[{"type":"message","topic_id":"other","payload":{"type":"conversation-turn-complete"}}]"#
        ));
        assert!(!is_chatgpt_turn_complete(
            "conversation-turn-complete not json"
        ));
    }
}
