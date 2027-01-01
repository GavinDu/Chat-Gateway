//! Provider failure notices fail over, then an isolated diagnose session
//! asks the original provider to explain the notice.
use super::real_chat_router_scripted_backend_tests::{
    fixture_with_audit, fixture_with_memory, fixture_with_server_config,
};
use super::*;
use crate::chat_backend::{
    test_support::{ScriptedBackend, ScriptedSend},
    ChatEvent, ChatRequest, GatewayError, GatewayErrorKind,
};
use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
    response::Response,
    Router,
};
use std::sync::Arc;
use tower::ServiceExt;

fn response_events(content: &str) -> ScriptedSend {
    ScriptedSend::Events(vec![
        Ok(ChatEvent {
            content: content.to_owned(),
            done: false,
            provider_tool_calls: 0,
        }),
        Ok(ChatEvent {
            content: String::new(),
            done: true,
            provider_tool_calls: 0,
        }),
    ])
}

fn diagnose_server() -> config::ServerConfig {
    config::ServerConfig {
        availability_wait_seconds: 0,
        provider_diagnose: config::ProviderDiagnoseConfig {
            enabled: true,
            min_interval_seconds: 0,
            ..config::ProviderDiagnoseConfig::default()
        },
        ..config::ServerConfig::default()
    }
}

async fn send_prompt(
    app: Router,
    stream: bool,
    model: &str,
    conversation: &str,
    prompt: &str,
) -> Response {
    app.oneshot(
        Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::CONTENT_TYPE, "application/json")
            .header("X-Conversation-Id", conversation)
            .body(Body::from(
                serde_json::json!({
                    "model": model,
                    "stream": stream,
                    "messages": [{"role":"user","content":prompt}]
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn wait_for_requests(backend: &ScriptedBackend, count: usize) -> Vec<ChatRequest> {
    for _ in 0..50 {
        let requests = backend.observed_requests().await;
        if requests.len() >= count {
            return requests;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    backend.observed_requests().await
}

#[tokio::test]
async fn provider_error_text_fails_over_and_diagnose_asks_the_original_provider() {
    let memory = Arc::new(UnifiedMemory::new(8_000));
    let notice = "This response couldn't load";
    let (app, state, backend) = fixture_with_server_config(
        &["chatgpt", "metaai"],
        vec![
            response_events(notice),
            response_events("answer from metaai"),
            response_events("the page failed to render the reply"),
        ],
        None,
        memory.clone(),
        memory.clone(),
        diagnose_server(),
    );
    let response = send_prompt(
        app,
        false,
        "auto",
        "diag_failover_001",
        "write a short greeting",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 65_536).await.unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let answer = payload["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    assert_eq!(answer, "answer from metaai");
    assert!(!answer.contains(notice));

    let requests = wait_for_requests(&backend, 3).await;
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(requests[0].provider.as_str(), "chatgpt");
    assert!(requests[0].prompt.contains("write a short greeting"));
    assert_eq!(requests[1].provider.as_str(), "metaai");
    assert!(requests[1].prompt.contains("write a short greeting"));
    assert_eq!(requests[2].provider.as_str(), "chatgpt");
    assert_eq!(requests[2].prompt, format!("explain the {notice}"));
    assert!(!requests[2].has_history);
    assert!(requests[2].thread_url.is_none());

    let history = memory
        .conversation_messages_for_owner("local", "diag_failover_001")
        .unwrap();
    let stored: String = history
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(stored.contains("write a short greeting"));
    assert!(stored.contains("answer from metaai"));
    assert!(!stored.contains("explain the"));
    assert!(!stored.contains("the page failed to render the reply"));
    assert!(!stored.contains(notice));

    let metrics = state.metrics.render_with_provider_states(&[]);
    assert!(
        metrics.contains(
            "gateway_chat_input_requests_total{kind=\"unspecified\",transport=\"json\"} 1"
        ),
        "{metrics}"
    );
    assert!(
        !metrics.contains("kind=\"provider_diagnose\""),
        "diagnose traffic must stay out of chat metrics: {metrics}"
    );
}

#[tokio::test]
async fn streamed_provider_error_text_fails_over_without_reaching_the_client() {
    let memory = Arc::new(UnifiedMemory::new(8_000));
    let notice = "Something went wrong. Please try again.";
    let (app, _, backend) = fixture_with_server_config(
        &["metaai", "chatgpt"],
        vec![
            response_events(notice),
            response_events("streamed recovery"),
            response_events("meta ai hit a temporary error"),
        ],
        None,
        memory.clone(),
        memory,
        diagnose_server(),
    );
    let response = send_prompt(app, true, "auto", "diag_stream_001", "hello").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 65_536).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("streamed recovery"), "{text}");
    assert!(!text.contains(notice), "{text}");
    let requests = wait_for_requests(&backend, 3).await;
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(requests[2].provider.as_str(), "metaai");
    assert_eq!(requests[2].prompt, format!("explain the {notice}"));
}

#[tokio::test]
async fn diagnose_records_the_explanation_and_stays_out_of_the_client_audit_answer() {
    let dir = std::env::temp_dir().join(format!("cg-diagnose-{}", uuid::Uuid::new_v4()));
    let audit = crate::audit::AuditStore::open(
        &crate::audit::AuditConfig::default(),
        &dir.join("audit.sqlite3"),
    )
    .unwrap();
    let memory = Arc::new(UnifiedMemory::new(8_000));
    let notice = "This response couldn't load";
    let (app, state, _) = fixture_with_audit(
        &["chatgpt", "claude"],
        vec![
            response_events(notice),
            response_events("claude answered"),
            response_events("renderer crashed"),
        ],
        None,
        memory.clone(),
        memory,
        diagnose_server(),
        audit,
    );
    let response = send_prompt(app, false, "auto", "diag_audit_001", "prompt").await;
    assert_eq!(response.status(), StatusCode::OK);
    let id = response
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = to_bytes(response.into_body(), 65_536).await.unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        payload["choices"][0]["message"]["content"],
        "claude answered"
    );

    let mut diagnose_record = None;
    for _ in 0..50 {
        if let Some(list) = state.audit.requests_for_test() {
            if let Some(found) = list["requests"].as_array().and_then(|rows| {
                rows.iter()
                    .find(|row| row["request_kind"] == "provider_diagnose")
            }) {
                diagnose_record = state
                    .audit
                    .record_for_test(found["request_id"].as_str().unwrap());
                if diagnose_record
                    .as_ref()
                    .is_some_and(|record| record["request"]["status"] != "in_flight")
                {
                    break;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let diagnose = diagnose_record.expect("diagnose audit record");
    assert_eq!(diagnose["request"]["request_kind"], "provider_diagnose");
    assert_eq!(diagnose["request"]["path"], "/internal/provider-diagnose");
    let spans = diagnose["spans"].as_array().unwrap();
    assert!(spans.iter().any(|span| {
        span["name"] == "attempt_dispatched"
            && span["attrs"]["prompt"]
                .as_str()
                .is_some_and(|prompt| prompt == format!("explain the {notice}"))
    }));
    assert!(spans.iter().any(|span| {
        span["name"] == "provider_diagnose" && span["attrs"]["explanation"] == "renderer crashed"
    }));

    if !id.is_empty() {
        let client = state.audit.record_for_test(&id).expect("client audit");
        assert_eq!(client["request"]["response_text"], "claude answered");
        assert!(client["spans"]
            .as_array()
            .unwrap()
            .iter()
            .any(|span| { span["name"] == "provider_error_notice" }));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn diagnose_is_not_started_for_login_challenge_or_missing_composer() {
    for (kind, message) in [
        (
            GatewayErrorKind::SessionExpired,
            "provider session expired; re-login required",
        ),
        (
            GatewayErrorKind::Challenge,
            "provider challenge requires manual review",
        ),
        (
            GatewayErrorKind::SendNotReady,
            "provider composer did not accept the prompt",
        ),
    ] {
        let memory = Arc::new(UnifiedMemory::new(8_000));
        let (app, _, backend) = fixture_with_server_config(
            &["chatgpt", "metaai"],
            vec![
                ScriptedSend::Events(vec![Err(GatewayError::typed(kind, message, false))]),
                response_events("recovered"),
            ],
            None,
            memory.clone(),
            memory,
            diagnose_server(),
        );
        let response = send_prompt(app, false, "auto", "diag_skip_001", "hello").await;
        assert_eq!(response.status(), StatusCode::OK, "{kind:?}");
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let requests = backend.observed_requests().await;
        assert_eq!(requests.len(), 2, "{kind:?} {requests:?}");
        assert!(
            requests
                .iter()
                .all(|request| !request.prompt.starts_with("explain the ")),
            "{kind:?} {requests:?}"
        );
    }
}

#[tokio::test]
async fn a_real_answer_that_quotes_a_notice_is_kept() {
    let memory = Arc::new(UnifiedMemory::new(8_000));
    let quoted = "The UI said: This response couldn't load, then it recovered.";
    let (app, _, backend) =
        fixture_with_memory(&["chatgpt"], vec![response_events(quoted)], None, memory);
    let response = send_prompt(app, false, "chatgpt/fake-model", "diag_quote_001", "hello").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 65_536).await.unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["choices"][0]["message"]["content"], quoted);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(backend.observed_requests().await.len(), 1);
}
