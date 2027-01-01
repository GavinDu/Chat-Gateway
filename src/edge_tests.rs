use super::*;
use axum::routing::{get, post};
use std::sync::atomic::AtomicBool;
use tokio::net::TcpListener;

fn temp() -> PathBuf {
    std::env::temp_dir().join(format!("cg-edge-{}", uuid::Uuid::new_v4()))
}

async fn listen(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// A gateway version that streams `chunks` pieces of its name.
async fn version(name: &'static str, chunks: usize) -> String {
    listen(
        Router::new()
            .route("/v1/models", get(move || async move { name }))
            .route(
                CHAT_PATH,
                post(move || async move {
                    Body::from_stream(async_stream::stream! {
                        for _ in 0..chunks {
                            yield Ok::<_, std::io::Error>(name);
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    })
                }),
            ),
    )
    .await
}

fn switch(edge: &Edge, name: &str, url: &str) -> serde_json::Value {
    edge.control(Control::Switch {
        name: name.into(),
        url: url.into(),
    })
    .unwrap()
}

fn status(edge: &Edge) -> serde_json::Value {
    edge.control(Control::Status).unwrap()
}

async fn front(hold_ms: u64) -> (PathBuf, Arc<Edge>, String) {
    let dir = temp();
    let edge = Edge::open(&dir, Duration::from_millis(hold_ms)).unwrap();
    let url = listen(router(edge.clone())).await;
    (dir, edge, url)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn a_switch_moves_the_next_request_on_an_open_connection_and_lets_streams_finish() {
    let (dir, edge, url) = front(0).await;
    let (old, new) = (version("old", 30).await, version("new", 2).await);
    switch(&edge, "v1", &old);

    // One pooled connection; the stream has a second one.
    let client = client();
    let text = |path: &str| {
        let request = client.get(format!("{url}{path}"));
        async move { request.send().await.unwrap().text().await.unwrap() }
    };
    assert_eq!(text("/v1/models").await, "old");
    let stream = client
        .post(format!("{url}{CHAT_PATH}"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(stream.headers()[SERVED_BY], "v1");
    assert_eq!(status(&edge)["versions"]["v1"]["in_flight"], 1);

    let after = switch(&edge, "v2", &new);
    assert_eq!(after["active"], "v2");
    assert_eq!(after["versions"]["v1"]["in_flight"], 1);
    assert_eq!(text("/v1/models").await, "new");
    assert!(edge.control(Control::Forget { name: "v1".into() }).is_err());

    assert_eq!(stream.text().await.unwrap(), "old".repeat(30));
    let done = status(&edge);
    assert_eq!(done["versions"]["v1"]["in_flight"], 0);
    assert_eq!(done["versions"]["v1"]["chat_ok"], 1);
    assert_eq!(done["versions"]["v1"]["lost"], 0);
    edge.control(Control::Forget { name: "v1".into() }).unwrap();
    assert!(status(&edge)["versions"]["v1"].is_null());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_client_that_leaves_frees_the_version() {
    let (dir, edge, url) = front(0).await;
    switch(&edge, "v1", &version("old", 1_000).await);
    let response = client()
        .post(format!("{url}{CHAT_PATH}"))
        .send()
        .await
        .unwrap();
    assert_eq!(status(&edge)["versions"]["v1"]["in_flight"], 1);
    drop(response);
    for _ in 0..50 {
        if status(&edge)["versions"]["v1"]["in_flight"] == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status(&edge)["versions"]["v1"]["in_flight"], 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_request_waits_for_a_version_that_is_not_listening_yet() {
    let (dir, edge, url) = front(5_000).await;
    let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = reserved.local_addr().unwrap();
    drop(reserved);
    switch(&edge, "v1", &format!("http://{addr}"));
    let pending = tokio::spawn(client().post(format!("{url}{CHAT_PATH}")).body("x").send());
    // Health answers at once instead of hiding the outage.
    let health = client().get(format!("{url}/health")).send().await.unwrap();
    assert_eq!(health.status(), 503);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let listener = TcpListener::bind(addr).await.unwrap();
    let app = Router::new().route(CHAT_PATH, post(|body: String| async move { body }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.text().await.unwrap(), "x");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn without_a_version_the_client_is_told_that_nothing_was_processed() {
    let (dir, _edge, url) = front(150).await;
    let response = client()
        .post(format!("{url}{CHAT_PATH}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert!(response.headers().contains_key("retry-after"));
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "gateway_unavailable");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_version_that_dies_on_a_chat_request_is_never_sent_it_again() {
    use tokio::io::AsyncReadExt;
    let (dir, edge, url) = front(2_000).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received = Arc::new(AtomicU64::new(0));
    let counter = received.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0u8; 4096];
            if socket.read(&mut bytes).await.unwrap_or(0) > 0 {
                counter.fetch_add(1, Ordering::AcqRel);
            }
        }
    });
    switch(&edge, "v1", &format!("http://{addr}"));
    let response = client()
        .post(format!("{url}{CHAT_PATH}"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 424);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "provider_delivery_unknown");
    assert_eq!(received.load(Ordering::Acquire), 1);
    assert_eq!(status(&edge)["versions"]["v1"]["lost"], 1);

    // A read is safe to repeat: it is answered by the version that takes over.
    let read = tokio::spawn(client().get(format!("{url}/v1/models")).send());
    tokio::time::sleep(Duration::from_millis(250)).await;
    switch(&edge, "v2", &version("new", 1).await);
    assert_eq!(read.await.unwrap().unwrap().text().await.unwrap(), "new");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn host_origin_and_status_pass_through_but_connection_headers_do_not() {
    let (dir, edge, url) = front(0).await;
    let seen = Arc::new(std::sync::Mutex::new(HeaderMap::new()));
    let (sink, reached) = (seen.clone(), Arc::new(AtomicBool::new(false)));
    let flag = reached.clone();
    let backend = listen(
        Router::new().fallback(move |headers: HeaderMap| async move {
            *sink.lock().unwrap() = headers;
            flag.store(true, Ordering::Release);
            (
                StatusCode::IM_A_TEAPOT,
                [("x-request-id", "r1"), ("keep-alive", "timeout=9")],
                "body",
            )
        }),
    )
    .await;
    switch(&edge, "v1", &backend);
    let response = client()
        .put(format!("{url}/relay/v1/session/chatgpt?a=b%20c"))
        .header("host", "127.0.0.1:8080")
        .header("origin", "chrome-extension://abc")
        .header("connection", "x-private")
        .header("x-private", "1")
        .header("proxy-authorization", "secret")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 418);
    assert_eq!(response.headers()["x-request-id"], "r1");
    assert!(!response.headers().contains_key("keep-alive"));
    assert!(reached.load(Ordering::Acquire));
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen["host"], "127.0.0.1:8080");
    assert_eq!(seen.get_all("host").iter().count(), 1);
    assert_eq!(seen["origin"], "chrome-extension://abc");
    assert_eq!(seen["content-length"], "2");
    assert!(!seen.contains_key("x-private"));
    assert!(!seen.contains_key("proxy-authorization"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_active_version_survives_a_restart_of_the_front_door() {
    let (dir, edge, _url) = front(0).await;
    switch(&edge, "v1", "http://chat-gateway-v1:8080");
    switch(&edge, "v2", "http://chat-gateway-v2:8080");
    let reopened = Edge::open(&dir, Duration::ZERO).unwrap();
    let after = status(&reopened);
    assert_eq!(after["active"], "v2");
    assert_eq!(after["generation"], 2);
    assert_eq!(
        after["versions"]["v1"]["url"],
        "http://chat-gateway-v1:8080"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn commands_arrive_over_a_private_socket_and_bad_ones_change_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp();
    let addr = {
        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        free.local_addr().unwrap()
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served_dir = dir.clone();
    let server = tokio::spawn(async move {
        let shutdown = async {
            let _ = stopped.await;
        };
        run(&served_dir, addr, shutdown, Duration::from_secs(1)).await
    });
    let ready = async {
        loop {
            if let Ok(answer) = control(&dir, r#"{"do":"status"}"#).await {
                break answer;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let answer = tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap();
    assert!(answer["active"].is_null());
    let mode = std::fs::metadata(control_socket(&dir))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    for refused in [
        "nonsense",
        r#"{"do":"switch","name":"v1","url":"https://example.com:443"}"#,
        r#"{"do":"switch","name":"v1","url":"http://host:80/path"}"#,
        r#"{"do":"switch","name":"../v1","url":"http://host:80"}"#,
        r#"{"do":"switch","name":"v1","url":"http://user@host:80"}"#,
    ] {
        let answer = control(&dir, refused).await.unwrap();
        assert_eq!(answer["ok"], false, "{refused}");
    }
    let answer = control(
        &dir,
        r#"{"do":"switch","name":"v1","url":"http://host:80"}"#,
    )
    .await
    .unwrap();
    assert_eq!(answer["active"], "v1");
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
