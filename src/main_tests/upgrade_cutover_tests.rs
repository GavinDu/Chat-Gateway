//! Two complete gateway versions on one data directory behind the front
//! door, with clients that never stop sending (#2316). Only the provider and
//! its browser page are stand-ins; routing, limits, leases, SQLite memory,
//! audit and HTTP are the production code.
use super::*;
use crate::chat_backend::{ChatBackend, ChatEvent, GatewayError};
use std::{
    path::{Path as FsPath, PathBuf},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};
use tokio::sync::mpsc;

/// The provider account as the provider sees it: one turn at a time.
#[derive(Default)]
struct Account {
    running: AtomicU32,
    most_at_once: AtomicU32,
    turns: AtomicU32,
}

struct SlowProvider {
    account: Arc<Account>,
    version: &'static str,
    chunks: u32,
}

struct Turn(Arc<Account>);

impl Turn {
    fn start(account: &Arc<Account>) -> Self {
        let now = account.running.fetch_add(1, Ordering::SeqCst) + 1;
        account.most_at_once.fetch_max(now, Ordering::SeqCst);
        account.turns.fetch_add(1, Ordering::SeqCst);
        Self(account.clone())
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl ChatBackend for SlowProvider {
    async fn models(&self, _: ProviderId) -> Result<Vec<String>, GatewayError> {
        Ok(vec!["fake-model".into()])
    }

    async fn send_stream(
        &self,
        _: BackendRequest,
    ) -> Result<mpsc::Receiver<Result<ChatEvent, GatewayError>>, GatewayError> {
        let (tx, rx) = mpsc::channel(4);
        let turn = Turn::start(&self.account);
        let (version, chunks) = (self.version, self.chunks);
        tokio::spawn(async move {
            for index in 0..=chunks {
                let done = index == chunks;
                let event = ChatEvent {
                    content: if done {
                        String::new()
                    } else {
                        format!("{version} ")
                    },
                    done,
                    provider_tool_calls: 0,
                };
                if done {
                    // The provider is finished before the gateway hears so.
                    drop(turn);
                    let _ = tx.send(Ok(event)).await;
                    return;
                }
                if tx.send(Ok(event)).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        });
        Ok(rx)
    }
}

struct Version {
    state: Arc<AppState>,
    url: String,
    server: tokio::task::JoinHandle<()>,
}

async fn start_version(
    data: &FsPath,
    account: &Arc<Account>,
    version: &'static str,
    chunks: u32,
    daily_cap: u32,
) -> Version {
    let mut provider = real_chat_router_scripted_backend_tests::configured_provider("chatgpt", 0);
    provider.timeout_seconds = 30;
    provider.daily_request_cap = daily_cap;
    let cfg = Arc::new(AppConfig {
        server: config::ServerConfig {
            response_reference: false,
            ..config::ServerConfig::default()
        },
        memory: config::MemoryConfig::default(),
        obscura: config::ObscuraConfig::default(),
        auth: config::AuthConfig::default(),
        audit: Default::default(),
        providers: vec![provider],
    });
    let pool = ObscuraPool::for_scripted_backend_tests_with_leases(
        cfg.clone(),
        &data.join("provider-leases"),
    );
    pool.start_lease_keeper();
    let memory = Arc::new(
        UnifiedMemory::open_path_for_test(&data.join("conversations.sqlite3"), None, 8_000)
            .unwrap(),
    );
    let (relay, _) = relay::RelayState::new().unwrap();
    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        pool: pool.clone(),
        chat_service: ChatService::new(Arc::new(SlowProvider {
            account: account.clone(),
            version,
            chunks,
        })),
        chat_store: memory.clone(),
        memory,
        router: ProviderRouter::new(cfg.clone()),
        models_cache: Default::default(),
        relay: Arc::new(relay),
        embedded_login: Default::default(),
        provider_guard: pool.provider_guard(),
        provider_sessions: pool.provider_sessions(),
        metrics: pool.metrics(),
        audit: audit::AuditStore::open(&cfg.audit, &data.join("audit.sqlite3")).unwrap(),
        refusal_memory: refusal_memory::RefusalMemory::new(0),
        tool_turn_memory: tool_turn_memory::ToolTurnMemory::new(0),
        diagnose_limiter: crate::provider_diagnose::DiagnoseLimiter::new(),
    });
    let app = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(
            state.audit.clone(),
            audit::middleware,
        ))
        .layer(middleware::from_fn(attach_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Version { state, url, server }
}

struct FrontDoor {
    dir: PathBuf,
    url: String,
}

impl FrontDoor {
    async fn start(dir: PathBuf) -> Self {
        let addr = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let served = dir.clone();
        tokio::spawn(async move {
            edge::run(&served, addr, std::future::pending(), Duration::ZERO)
                .await
                .unwrap();
        });
        let door = Self {
            dir,
            url: format!("http://{addr}"),
        };
        while edge::control(&door.dir, r#"{"do":"status"}"#)
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        door
    }

    async fn switch(&self, name: &str, version: &Version) -> serde_json::Value {
        let command = serde_json::json!({"do": "switch", "name": name, "url": version.url});
        edge::control(&self.dir, &command.to_string())
            .await
            .unwrap()
    }

    async fn open_requests(&self, name: &str) -> u64 {
        let status = edge::control(&self.dir, r#"{"do":"status"}"#)
            .await
            .unwrap();
        status["versions"][name]["in_flight"].as_u64().unwrap()
    }
}

#[derive(Debug)]
struct Answer {
    status: u16,
    version: String,
    content: String,
    finished: bool,
}

async fn ask(url: &str, client: &reqwest::Client, conversation: &str) -> Answer {
    let response = client
        .post(format!("{url}/v1/chat/completions"))
        .header("x-conversation-id", conversation)
        .json(&serde_json::json!({
            "model": "chatgpt/fake-model",
            "stream": true,
            "messages": [{"role": "user", "content": "synthetic prompt"}],
        }))
        .send()
        .await
        .expect("the front door always answers");
    let status = response.status().as_u16();
    let version = response.headers()[edge::SERVED_BY]
        .to_str()
        .unwrap()
        .to_owned();
    let body = response.text().await.expect("the stream is not cut");
    let content = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .filter_map(|event| {
            event["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect::<String>();
    Answer {
        status,
        version,
        content,
        finished: body.contains("data: [DONE]"),
    }
}

fn temp() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cg-cutover-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("data")).unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_request_is_answered_through_a_switch_and_the_account_sees_one_turn_at_a_time() {
    let dir = temp();
    let data = dir.join("data");
    let account = Arc::new(Account::default());
    let door = FrontDoor::start(dir.join("edge")).await;
    let old = start_version(&data, &account, "v1", 10, 1_000).await;
    door.switch("v1", &old).await;

    let stop = Arc::new(AtomicBool::new(false));
    let clients: Vec<_> = (0..4)
        .map(|client| {
            let (url, stop) = (door.url.clone(), stop.clone());
            tokio::spawn(async move {
                let http = reqwest::Client::builder().no_proxy().build().unwrap();
                let mut answers = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    let conversation = format!("cutover_client_{client}");
                    answers.push(ask(&url, &http, &conversation).await);
                }
                answers
            })
        })
        .collect();

    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let new = start_version(&data, &account, "v2", 10, 1_000).await;
    let at_switch = door.switch("v2", &new).await;
    assert!(
        at_switch["versions"]["v1"]["in_flight"].as_u64().unwrap() > 0,
        "the switch happens while requests are running"
    );
    // The old version finishes what it has and gets nothing new.
    let deadline = Instant::now() + Duration::from_secs(20);
    while door.open_requests("v1").await > 0 {
        assert!(Instant::now() < deadline, "the old version never drained");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    old.server.abort();
    old.state
        .pool
        .leases()
        .release_all(&old.state.pool.limits());
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    stop.store(true, Ordering::Release);

    let mut by_version = HashMap::<String, usize>::new();
    for client in clients {
        let answers = client.await.unwrap();
        // Once a client reached the new version it never goes back.
        let first_new = answers.iter().position(|a| a.version == "v2").unwrap();
        assert!(answers[first_new..].iter().all(|a| a.version == "v2"));
        for answer in answers {
            assert_eq!(answer.status, 200, "{answer:?}");
            assert!(answer.finished, "{answer:?}");
            assert_eq!(
                answer.content,
                format!("{} ", answer.version).repeat(10),
                "an answer comes whole and from one version"
            );
            *by_version.entry(answer.version).or_default() += 1;
        }
    }
    assert!(
        by_version["v1"] > 0 && by_version["v2"] > 0,
        "{by_version:?}"
    );
    assert_eq!(account.most_at_once.load(Ordering::SeqCst), 1);

    // Nothing was written off, and the day's count continued across versions.
    new.state.audit.flush();
    let audit = rusqlite::Connection::open(data.join("audit.sqlite3")).unwrap();
    let abandoned: i64 = audit
        .query_row(
            "SELECT count(*) FROM requests WHERE status = 'abandoned'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(abandoned, 0);
    let (counted, _, _) = new
        .state
        .provider_guard
        .cap_status("chatgpt", 1_000)
        .unwrap();
    // A request that is counted and then finds the page busy stays counted.
    assert!(counted >= account.turns.load(Ordering::SeqCst));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_versions_together_stay_within_the_daily_cap() {
    let dir = temp();
    let data = dir.join("data");
    let account = Arc::new(Account::default());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let door = FrontDoor::start(dir.join("edge")).await;
    let old = start_version(&data, &account, "v1", 1, 5).await;
    door.switch("v1", &old).await;
    for turn in 0..3 {
        let answer = ask(&door.url, &http, &format!("cap_old_{turn}")).await;
        assert_eq!(answer.status, 200);
    }
    let new = start_version(&data, &account, "v2", 1, 5).await;
    door.switch("v2", &new).await;
    for turn in 0..2 {
        let answer = ask(&door.url, &http, &format!("cap_new_{turn}")).await;
        assert_eq!((answer.status, &*answer.version), (200, "v2"));
    }
    // And back again, as in a rollback: still the same account.
    door.switch("v1", &old).await;
    let over = ask(&door.url, &http, "cap_over").await;
    assert_ne!(over.status, 200);
    assert_eq!(account.turns.load(Ordering::SeqCst), 5);
    std::fs::remove_dir_all(dir).unwrap();
}
