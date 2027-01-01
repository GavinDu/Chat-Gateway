//! The front door: owns the published port and forwards every request to the
//! gateway version that is active (#2316, #2317).
//!
//! `chat-gateway-rs --edge` is the same binary in another role. It has no
//! provider, session or conversation code path; it keeps running while the
//! versions behind it change. Routing is per request, not per connection, so
//! a client that holds a connection open reaches the new version with its
//! next request. A request stays on the version that received it until its
//! last byte, and the front door counts those, so an upgrade knows exactly
//! when the old version is done.
//!
//! It is steered over a Unix socket in its own state directory
//! (`--edge-ctl`), never over the published port.

use crate::api::api_error;
use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use futures_util::StreamExt;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};

/// Above the gateway's own 1 MiB limit, so the gateway decides what is too
/// large; the front door only bounds its memory.
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
/// How long a request that reached no version waits for one. Nothing was
/// sent, so waiting and trying again cannot deliver a prompt twice.
const HOLD: Duration = Duration::from_secs(60);
const HOLD_STEP: Duration = Duration::from_millis(100);
const CHAT_PATH: &str = "/v1/chat/completions";
pub(crate) const SERVED_BY: &str = "x-gateway-served-by";

/// One gateway version and what it did since the front door knows it.
#[derive(Debug)]
struct Target {
    name: String,
    url: String,
    in_flight: AtomicU64,
    requests: AtomicU64,
    chat_ok: AtomicU64,
    chat_failed: AtomicU64,
    internal_errors: AtomicU64,
    /// Requests whose connection broke after they were sent.
    lost: AtomicU64,
}

impl Target {
    fn new(name: String, url: String) -> Arc<Self> {
        Arc::new(Self {
            name,
            url,
            in_flight: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            chat_ok: AtomicU64::new(0),
            chat_failed: AtomicU64::new(0),
            internal_errors: AtomicU64::new(0),
            lost: AtomicU64::new(0),
        })
    }

    fn report(&self) -> serde_json::Value {
        let read = |counter: &AtomicU64| counter.load(Ordering::Acquire);
        serde_json::json!({
            "url": self.url,
            "in_flight": read(&self.in_flight),
            "requests": read(&self.requests),
            "chat_ok": read(&self.chat_ok),
            "chat_failed": read(&self.chat_failed),
            "internal_errors": read(&self.internal_errors),
            "lost": read(&self.lost),
        })
    }
}

/// Counts one request on its version until the last byte went out or the
/// client left.
struct InFlight(Arc<Target>);

impl InFlight {
    fn start(target: &Arc<Target>) -> Self {
        target.in_flight.fetch_add(1, Ordering::AcqRel);
        Self(target.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
struct Routes {
    active: Option<Arc<Target>>,
    targets: BTreeMap<String, Arc<Target>>,
    generation: u64,
}

/// What survives a restart of the front door.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct SavedRoutes {
    active: Option<String>,
    targets: BTreeMap<String, String>,
    generation: u64,
}

pub(crate) struct Edge {
    routes: RwLock<Routes>,
    state_file: PathBuf,
    client: reqwest::Client,
    hold: Duration,
}

#[derive(serde::Deserialize)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Status,
    /// Send every new request to this version.
    Switch {
        name: String,
        url: String,
    },
    /// Drop a version that has nothing left to finish.
    Forget {
        name: String,
    },
}

impl Edge {
    fn open(dir: &Path, hold: Duration) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(dir)?;
        let state_file = dir.join("routes.json");
        let saved: SavedRoutes = match std::fs::read(&state_file) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => SavedRoutes::default(),
            Err(error) => return Err(error.into()),
        };
        let targets: BTreeMap<String, Arc<Target>> = saved
            .targets
            .into_iter()
            .map(|(name, url)| (name.clone(), Target::new(name, url)))
            .collect();
        Ok(Arc::new(Self {
            routes: RwLock::new(Routes {
                active: saved.active.and_then(|name| targets.get(&name).cloned()),
                targets,
                generation: saved.generation,
            }),
            state_file,
            // Straight to the version: no proxy, no redirects, no timeout (a
            // turn may take minutes; the client and the gateway own limits).
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .tcp_nodelay(true)
                // A stopped container's address may not answer at all.
                .connect_timeout(Duration::from_secs(2))
                .build()?,
            hold,
        }))
    }

    /// The active version, already counting the caller's request. Both happen
    /// under one lock: once a switch returns, the old version's count can only
    /// go down.
    fn admit(&self) -> Option<InFlight> {
        let routes = self.routes.read().ok()?;
        routes.active.as_ref().map(InFlight::start)
    }

    fn control(&self, command: Control) -> anyhow::Result<serde_json::Value> {
        let mut routes = self
            .routes
            .write()
            .map_err(|_| anyhow::anyhow!("routes are unavailable"))?;
        match command {
            Control::Status => {}
            Control::Switch { name, url } => {
                anyhow::ensure!(valid_name(&name), "invalid version name");
                anyhow::ensure!(valid_url(&url), "invalid version url");
                let target = match routes.targets.get(&name) {
                    Some(known) if known.url == url => known.clone(),
                    Some(_) => anyhow::bail!("version is known under another url"),
                    None => Target::new(name.clone(), url),
                };
                // Saved first: a restart must not bring the old version back.
                let mut targets = routes.targets.clone();
                targets.insert(name, target.clone());
                let generation = routes.generation + 1;
                self.save(&target.name, &targets, generation)?;
                routes.targets = targets;
                routes.generation = generation;
                tracing::info!(version = %target.name, generation, "new requests switched");
                routes.active = Some(target);
            }
            Control::Forget { name } => {
                let active = routes.active.as_ref().map(|target| target.name.clone());
                anyhow::ensure!(active.as_deref() != Some(&*name), "version is active");
                if let Some(target) = routes.targets.get(&name) {
                    anyhow::ensure!(
                        target.in_flight.load(Ordering::Acquire) == 0,
                        "version still has requests"
                    );
                    let mut targets = routes.targets.clone();
                    targets.remove(&name);
                    self.save(
                        active.as_deref().unwrap_or_default(),
                        &targets,
                        routes.generation,
                    )?;
                    routes.targets = targets;
                }
            }
        }
        Ok(serde_json::json!({
            "ok": true,
            "active": routes.active.as_ref().map(|target| &target.name),
            "generation": routes.generation,
            "versions": routes
                .targets
                .iter()
                .map(|(name, target)| (name.clone(), target.report()))
                .collect::<BTreeMap<_, _>>(),
        }))
    }

    fn save(
        &self,
        active: &str,
        targets: &BTreeMap<String, Arc<Target>>,
        generation: u64,
    ) -> anyhow::Result<()> {
        let saved = SavedRoutes {
            active: Some(active.to_owned()).filter(|name| !name.is_empty()),
            targets: targets
                .iter()
                .map(|(name, target)| (name.clone(), target.url.clone()))
                .collect(),
            generation,
        };
        let tmp = self.state_file.with_extension("json.tmp");
        let mut file = std::fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut file, &serde_json::to_vec(&saved)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &self.state_file)?;
        Ok(())
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// `http://host:port` and nothing else.
fn valid_url(url: &str) -> bool {
    url.strip_prefix("http://")
        .and_then(|authority| authority.split_once(':'))
        .is_some_and(|(host, port)| valid_name(host) && port.parse::<u16>().is_ok_and(|p| p > 0))
}

/// Headers about one connection, which must not cross to the other (RFC 9110).
fn strip_connection_headers(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "expect",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

async fn forward(State(edge): State<Arc<Edge>>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    if parts.headers.contains_key(header::UPGRADE) {
        return api_error(
            StatusCode::NOT_IMPLEMENTED,
            "invalid_request_error",
            "upgrade_not_supported",
            "this installation does not forward connection upgrades",
        );
    }
    let Ok(body) = axum::body::to_bytes(body, MAX_REQUEST_BYTES).await else {
        return api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request_error",
            "request_too_large",
            "the request body is too large or was cut off",
        );
    };
    strip_connection_headers(&mut parts.headers);
    let path = parts
        .uri
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .to_owned();
    let chat = parts.method == Method::POST && parts.uri.path() == CHAT_PATH;
    // Health checks ask about now; everything else may wait for a version.
    let hold = if matches!(parts.uri.path(), "/health" | "/ready") {
        Duration::ZERO
    } else {
        edge.hold
    };
    let deadline = tokio::time::Instant::now() + hold;
    loop {
        if let Some(in_flight) = edge.admit() {
            let target = in_flight.0.clone();
            let sent = edge
                .client
                .request(parts.method.clone(), format!("{}{path}", target.url))
                .headers(parts.headers.clone())
                .body(body.clone())
                .send()
                .await;
            match sent {
                Ok(response) => return relay_response(response, in_flight, chat),
                // No connection, so the version saw nothing of the request.
                Err(error) if error.is_connect() => {}
                Err(_) => {
                    target.requests.fetch_add(1, Ordering::AcqRel);
                    target.lost.fetch_add(1, Ordering::AcqRel);
                    tracing::warn!(version = %target.name, "connection lost before a response");
                    // Reading again changes nothing, so a read may wait for
                    // the version that takes over.
                    if !reads_only(&parts.method) {
                        return lost();
                    }
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            let mut response = api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "gateway_unavailable",
                "no gateway version is reachable; the request was not processed",
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            return response;
        }
        tokio::time::sleep(HOLD_STEP).await;
    }
}

fn reads_only(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// The version may have acted on the request. Clients retry a 502 by
/// themselves, which could deliver a prompt twice, so this ends like the
/// gateway's own unknown delivery (#1870).
fn lost() -> Response {
    api_error(
        StatusCode::FAILED_DEPENDENCY,
        "server_error",
        "provider_delivery_unknown",
        "the gateway version stopped before it answered; the request may have been \
         delivered, so check before sending it again",
    )
}

fn relay_response(upstream: reqwest::Response, in_flight: InFlight, chat: bool) -> Response {
    let target = in_flight.0.clone();
    let status = upstream.status();
    target.requests.fetch_add(1, Ordering::AcqRel);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        target.internal_errors.fetch_add(1, Ordering::AcqRel);
    }
    if chat && status.is_success() {
        target.chat_ok.fetch_add(1, Ordering::AcqRel);
    } else if chat && status.is_server_error() {
        target.chat_failed.fetch_add(1, Ordering::AcqRel);
    }
    let mut headers = upstream.headers().clone();
    strip_connection_headers(&mut headers);
    if let Ok(name) = HeaderValue::from_str(&target.name) {
        headers.insert(SERVED_BY, name);
    }
    let body = upstream.bytes_stream().map(move |chunk| {
        if chunk.is_err() {
            in_flight.0.lost.fetch_add(1, Ordering::AcqRel);
        }
        chunk
    });
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response.into_response()
}

fn router(edge: Arc<Edge>) -> Router {
    Router::new().fallback(forward).with_state(edge)
}

/// One JSON command per connection, one JSON answer.
#[cfg(unix)]
async fn serve_control(edge: Arc<Edge>, listener: tokio::net::UnixListener) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let edge = edge.clone();
        tokio::spawn(async move {
            let (read, mut write) = stream.split();
            let mut line = String::new();
            let received = tokio::time::timeout(
                Duration::from_secs(5),
                BufReader::new(read.take(4096)).read_line(&mut line),
            )
            .await;
            let answer = match received {
                Ok(Ok(_)) => serde_json::from_str(&line)
                    .map_err(anyhow::Error::from)
                    .and_then(|command| edge.control(command)),
                _ => Err(anyhow::anyhow!("no command received")),
            }
            .unwrap_or_else(|error| serde_json::json!({"ok": false, "error": error.to_string()}));
            let _ = write.write_all(format!("{answer}\n").as_bytes()).await;
        });
    }
}

#[cfg(unix)]
pub(crate) async fn run(
    dir: &Path,
    addr: std::net::SocketAddr,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    drain: Duration,
) -> anyhow::Result<()> {
    let edge = Edge::open(dir, HOLD)?;
    let socket = control_socket(dir);
    let _ = std::fs::remove_file(&socket);
    let control = tokio::net::UnixListener::bind(&socket)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    }
    tokio::spawn(serve_control(edge.clone(), control));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("Chat Gateway front door listening on {addr}");
    let (stopping, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, router(edge))
        .tcp_nodelay(true)
        .with_graceful_shutdown(async move {
            shutdown.await;
            let _ = stopping.send(());
        });
    tokio::select! {
        result = std::future::IntoFuture::into_future(server) => result?,
        _ = async { let _ = stopped.await; tokio::time::sleep(drain).await } => {
            tracing::warn!("front door stopped with requests still open");
        }
    }
    Ok(())
}

fn control_socket(dir: &Path) -> PathBuf {
    dir.join("control.sock")
}

/// Client side of the control socket; returns the front door's answer.
#[cfg(unix)]
pub(crate) async fn control(dir: &Path, command: &str) -> anyhow::Result<serde_json::Value> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let exchange = async {
        let mut stream = tokio::net::UnixStream::connect(control_socket(dir)).await?;
        stream
            .write_all(format!("{}\n", command.trim()).as_bytes())
            .await?;
        let mut answer = String::new();
        stream.take(1024 * 1024).read_to_string(&mut answer).await?;
        anyhow::Ok(serde_json::from_str(&answer)?)
    };
    tokio::time::timeout(Duration::from_secs(10), exchange).await?
}

/// `GET` one local health or read-only URL of a version on the private
/// network, for an upgrade script that cannot reach that network itself.
pub(crate) async fn probe(url: &str) -> anyhow::Result<serde_json::Value> {
    let path_at = url
        .strip_prefix("http://")
        .and_then(|rest| rest.find('/'))
        .map(|at| at + "http://".len())
        .ok_or_else(|| anyhow::anyhow!("expected http://host:port/path"))?;
    anyhow::ensure!(valid_url(&url[..path_at]), "invalid version url");
    let port = url[..path_at].rsplit(':').next().unwrap_or_default();
    let response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()?
        .get(url)
        // Versions answer local callers only; this is the operator's own call.
        .header(header::HOST, format!("127.0.0.1:{port}"))
        .send()
        .await?;
    let status = response.status().as_u16();
    let bytes = response.bytes().await?;
    anyhow::ensure!(bytes.len() <= 1024 * 1024, "answer is too large");
    Ok(serde_json::json!({
        "status": status,
        "body": serde_json::from_slice::<serde_json::Value>(&bytes).ok(),
    }))
}

#[cfg(all(test, unix))]
#[path = "edge_tests.rs"]
mod tests;
