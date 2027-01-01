use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Extension, Path, Query, State},
    http::HeaderMap,
    http::{header, Request, StatusCode},
    middleware::{self, Next},
    response::Response,
    response::{
        sse::{Event, Sse},
        Html, IntoResponse,
    },
    routing::{get, post},
    Json, Router,
};
use clap::Parser;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Instant};
use tokio::sync::RwLock;

mod api;
mod app;
mod app_state;
mod audit;
mod browser;
pub mod chat_backend;
mod chat_handler;
mod chat_render;
mod chat_request;
mod chat_service;
mod chatgpt_oauth;
mod cli;
mod config;
mod context;
mod conversation_harness;
pub mod conversation_ir;
mod credential_diagnosis;
mod data_snapshot;
mod diagnostics;
mod edge;
mod embedded_login;
mod first_output;
mod login;
mod memory;
mod memory_api;
mod memory_egress;
mod metaai_timing;
mod metrics;
mod provider_diagnose;
mod provider_error_notice;
mod provider_guard;
mod provider_lease;
mod provider_state;
mod providers;
mod refusal_memory;
mod relay;
mod request_security;
mod response_ref;
mod router;
mod routing_weights;
mod session;
mod telemetry_detectors;
mod tool_calls;
mod tool_compaction;
mod tool_turn_memory;
mod translation_policy;
mod turn_outcome;

#[cfg(test)]
use api::{add_gateway_headers, validate_chat_req, ChatReq};
use api::{api_error, estimate_tokens};
use app::shutdown_signal;
use app_state::{AppState, AuthKeyContext};
use browser::pool::ObscuraPool;
use chat_backend::{BackendRequest, ProviderId};
#[cfg(test)]
use chat_request::oversized_chat_body_error;
use chat_request::valid_conversation_id;
#[cfg(test)]
use chat_service::{completed_chat_outcome, FirstEvent};
use chat_service::{first_event, record_attempt_error, ChatService};
use cli::Cli;
use config::AppConfig;
#[cfg(test)]
use memory::ConversationStore;
use memory::{ChatConversationStore, ChatMessage, ProviderThread, UnifiedMemory};
use request_security::{
    local_request_authority_is_safe, login_origin_is_same_authority, remote_gateway_origin,
    remote_request_is_allowed, validate_remote_gateway_config, RemoteProxyTrust,
};
use router::ProviderRouter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use tracing_subscriber::prelude::*;

    let metrics = metrics::MetricsRegistry::default();
    let log_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,obscura_browser::page=error,obscura::console=error".into());
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(log_filter))
        .with(
            providers::chatgpt::attempt_diagnostics::ReceiptLayer(metrics.chatgpt_receipts.clone())
                .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                    metadata.target() == "chat_gateway::native_stream_receipt"
                })),
        )
        .init();

    let cli = Cli::parse();
    if let Some(path) = cli.diagnose_credential_evidence.as_deref() {
        // Offline evidence only: no gateway, browser, vault or network startup.
        println!("{}", credential_diagnosis::diagnose_file(path)?);
        return Ok(());
    }
    if let Some(url) = cli.probe.as_deref() {
        println!("{}", edge::probe(url).await?);
        return Ok(());
    }
    #[cfg(unix)]
    {
        let dir = std::env::var_os("CHAT_GATEWAY_EDGE_DIR")
            .map_or_else(|| std::path::PathBuf::from("edge"), Into::into);
        if let Some(command) = cli.edge_ctl.as_deref() {
            let answer = edge::control(&dir, command).await?;
            println!("{answer}");
            anyhow::ensure!(answer["ok"] == true, "the front door refused the command");
            return Ok(());
        }
        if cli.edge {
            let port = match std::env::var("PORT") {
                Ok(port) => port.parse()?,
                Err(_) => 8080,
            };
            let docker_local_bind =
                std::env::var("CHAT_GATEWAY_DOCKER_LOCAL_BIND").is_ok_and(|value| value == "1");
            let addr = server_bind_addr(port, docker_local_bind);
            return edge::run(&dir, addr, app::termination_signal(), app::drain_timeout()).await;
        }
    }
    if let Some(target) = cli.snapshot_data.as_deref() {
        return data_snapshot::write(
            &memory::default_database_path(),
            &audit::default_path(),
            target,
        );
    }
    if cli.chatgpt_connect {
        return chatgpt_oauth::connect(
            cli.chatgpt_callback_port,
            &cli.chatgpt_profile,
            cli.chatgpt_enable_plan,
        )
        .await;
    }
    if cli.chatgpt_logout {
        return chatgpt_oauth::logout(&cli.chatgpt_profile).await;
    }
    if cli.chatgpt_auth_status {
        return chatgpt_oauth::status().await;
    }
    let remote_proxy_trust = validate_remote_gateway_config()?;
    if cli.show_memory_egress_policy {
        let policy = memory_egress::MemoryEgressPolicy::from_env()
            .map_err(|_| anyhow::anyhow!("provider memory egress policy is invalid"))?;
        let allowed = policy.allowed_provider_ids();
        println!("personal_long_term_memory_default=deny");
        for provider in providers::Provider::all() {
            let provider_id = provider.name();
            let decision = if allowed.iter().any(|entry| entry == provider_id) {
                "allow"
            } else {
                "deny"
            };
            println!("{provider_id}={decision}");
        }
        return Ok(());
    }
    if let Some(name) = cli.create_api_key.as_deref() {
        if name.trim().is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            anyhow::bail!("key name must contain only ASCII letters, digits, '_' or '-'");
        }
        let secret = format!(
            "cg_{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let hash = hash_api_key(&secret);
        println!("API key secret (shown once; store it securely): {secret}");
        println!("Add this entry under auth.keys in config.yaml:");
        println!("  - name: {name}");
        println!("    secret_hash: \"{hash}\"");
        println!("    scopes: [chat]");
        return Ok(());
    }
    if cli.vault_list {
        for entry in session::list_vault_sessions()? {
            println!("{}\t{}", entry.provider, entry.status);
        }
        return Ok(());
    }
    if let Some(provider) = cli.vault_delete_provider.as_deref() {
        let removed = session::delete_session_snapshot(provider)?;
        println!("provider={provider} removed={removed}");
        return Ok(());
    }
    if let Some(backup_dir) = cli.vault_restore_backup.as_deref() {
        let restored = session::restore_vault_backup(backup_dir)?;
        println!("Restored {restored} encrypted provider vault record(s) from {backup_dir}.");
        println!("Keep CHAT_GATEWAY_VAULT_KEY set to the old key until a fresh rotation succeeds.");
        return Ok(());
    }
    if cli.vault_rotate_key {
        let encoded =
            zeroize::Zeroizing::new(std::env::var("CHAT_GATEWAY_VAULT_NEW_KEY").map_err(|_| {
                anyhow::anyhow!("CHAT_GATEWAY_VAULT_NEW_KEY is required for vault key rotation")
            })?);
        let new_key = session::parse_vault_key(&encoded).map_err(|_| {
            anyhow::anyhow!("CHAT_GATEWAY_VAULT_NEW_KEY must be exactly 64 hexadecimal characters")
        })?;
        let (rotated, backup_dir) = session::rotate_vault_key(&new_key)?;
        if rotated == 0 {
            println!("No encrypted provider vault records found; nothing rotated.");
        } else {
            println!("Rotated {rotated} encrypted provider vault record(s).");
            println!("Encrypted recovery copies retained at: {backup_dir}");
            println!(
                "Update CHAT_GATEWAY_VAULT_KEY to the new key before restarting Chat Gateway."
            );
            println!(
                "Keep the old key and recovery copies until restart restoration has been verified."
            );
        }
        return Ok(());
    }
    if cli.json && !cli.all && cli.test_adapter.is_none() {
        anyhow::bail!("--json requires --all or --test-adapter <provider>");
    }
    let cfg = Arc::new(AppConfig::load(&cli.config)?);
    session::validate_encrypted_store_configuration()?;
    if cfg.providers.iter().any(|p| p.enabled && p.uses_oauth())
        && std::env::var("CHAT_GATEWAY_SESSION_STORE").as_deref() != Ok("vault")
    {
        anyhow::bail!("ChatGPT OAuth requires CHAT_GATEWAY_SESSION_STORE=vault");
    }
    if cfg.auth.keys.is_empty() {
        tracing::warn!("API-key authentication is disabled; the listener remains loopback-only");
    }

    // Provider leases, account limits and challenge pauses (#2223, #2319)
    // are kept beside the audit store.
    let audit_path = audit::default_path();
    let state_dir = audit_path.parent().filter(|dir| dir.is_dir());
    let pool = ObscuraPool::new(cfg.clone(), metrics, state_dir).await?;
    pool.warm_all().await?;

    if cli.all || cli.test_adapter.is_some() {
        let names = if cli.all {
            cfg.providers
                .iter()
                .filter(|provider| provider.enabled)
                .map(|provider| provider.name.clone())
                .collect::<Vec<_>>()
        } else {
            vec![cli.test_adapter.clone().expect("checked above")]
        };
        let registry = providers::build_registry(&cfg);
        let diagnostic_backend = chatgpt_oauth::RoutedBackend::new(&cfg, pool.clone())?;
        let mut results = Vec::with_capacity(names.len());

        for provider in names {
            let mut errors = Vec::new();
            let queue_ms = match pool.acquire(&provider).await {
                Ok(permit) => {
                    let queue_ms = permit.queue_ms;
                    drop(permit);
                    Some(queue_ms)
                }
                Err(error) => {
                    errors.push(format!("provider acquisition failed: {error}"));
                    None
                }
            };

            if cfg.provider(&provider).is_some_and(|p| p.uses_oauth()) {
                use crate::chat_backend::ChatBackend;
                let models = diagnostic_backend
                    .models(ProviderId::new(&provider).expect("known provider"))
                    .await;
                let mut healthy = false;
                if models.is_ok() {
                    let events = diagnostic_backend
                        .send_stream(BackendRequest {
                            provider: ProviderId::new(&provider).expect("known provider"),
                            prompt: "Reply with exactly OK".into(),
                            model: "chatgpt".into(),
                            has_history: false,
                            thread_url: None,
                        })
                        .await;
                    match events {
                        Ok(mut events) => {
                            // The backend applies the provider timeout itself.
                            let mut text = String::new();
                            while let Some(event) = events.recv().await {
                                match event {
                                    Ok(event) => {
                                        text.push_str(&event.content);
                                        healthy = event.done && !text.is_empty();
                                    }
                                    Err(error) => {
                                        healthy = false;
                                        errors.push(error.to_string());
                                        break;
                                    }
                                }
                            }
                        }
                        Err(error) => errors.push(error.to_string()),
                    }
                }
                let models = match models {
                    Ok(models) => Some(models),
                    Err(error) => {
                        errors.push(error.to_string());
                        None
                    }
                };
                results.push(diagnostics::AdapterDiagnostic {
                    provider,
                    queue_ms,
                    report: None,
                    models,
                    selectors: None,
                    errors,
                    healthy,
                });
                continue;
            }
            let report = if queue_ms.is_some() {
                match pool.test_adapter(&provider).await {
                    Ok(report) => Some(report),
                    Err(error) => {
                        errors.push(format!("live adapter test failed: {error}"));
                        None
                    }
                }
            } else {
                None
            };

            let (models, discovery_error) = match pool.discover(&provider).await {
                Ok(models) => (Some(models), None),
                Err(error) => (None, Some(error.to_string())),
            };
            if let Some(error) = &discovery_error {
                errors.push(format!("model discovery failed: {error}"));
            }

            let selectors = providers::Provider::from_name(&provider)
                .and_then(|provider_id| registry.get(&provider_id))
                .map(|adapter| format!("{:?}", adapter.selectors()));
            let healthy = errors.is_empty()
                && report
                    .as_ref()
                    .is_some_and(diagnostics::adapter_report_is_healthy);

            results.push(diagnostics::AdapterDiagnostic {
                provider,
                queue_ms,
                report,
                models,
                selectors,
                errors,
                healthy,
            });
        }

        let all_healthy = results.iter().all(|result| result.healthy);
        if cli.json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "ok": all_healthy,
                    "results": results,
                }))?
            );
        } else {
            for result in &results {
                println!(
                    "test-adapter '{}': healthy={} queue_ms={:?}",
                    result.provider, result.healthy, result.queue_ms
                );
                if let Some(report) = &result.report {
                    println!(
                        "  phases: session_ok={} input_found={} send_clicked={} response_token={}",
                        report.session_ok,
                        report.input_found,
                        report.send_clicked,
                        report.response_token
                    );
                    for error in &report.errors {
                        println!("  error: {error}");
                    }
                }
                for error in &result.errors {
                    println!("  error: {error}");
                }
                if let Some(models) = &result.models {
                    println!("  discovered models: {models:?}");
                }
                if let Some(selectors) = &result.selectors {
                    println!("  selectors: {selectors}");
                }
            }
        }

        if !all_healthy {
            anyhow::bail!("one or more adapter diagnostics failed");
        }
        return Ok(());
    }

    let (relay_state, legacy_pairing_code) = relay::RelayState::new()?;
    if remote_gateway_origin()?.is_some() {
        println!("Private remote relay pairing code (single use, expires in 10 minutes): {legacy_pairing_code}");
    } else if relay::local_relay_enabled() {
        println!("Browser relay: local-only mode (no pairing code or install token).");
    } else {
        println!("Browser relay: connect from the extension and approve locally.");
    }
    let memory = Arc::new(UnifiedMemory::from_env(cfg.memory.max_tokens)?);
    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        pool: pool.clone(),
        chat_service: ChatService::new(Arc::new(chatgpt_oauth::RoutedBackend::new(
            &cfg,
            pool.clone(),
        )?)),
        chat_store: memory.clone(),
        memory,
        router: ProviderRouter::new(cfg.clone()),
        models_cache: Arc::new(RwLock::new(HashMap::new())),
        relay: Arc::new(relay_state),
        embedded_login: Arc::new(embedded_login::EmbeddedLoginRuntime::default()),
        provider_guard: pool.provider_guard(),
        provider_sessions: pool.provider_sessions(),
        metrics: pool.metrics(),
        audit: audit::AuditStore::open(&cfg.audit, &audit::default_path())?,
        refusal_memory: refusal_memory::RefusalMemory::new(cfg.server.refusal_memory_seconds),
        tool_turn_memory: tool_turn_memory::ToolTurnMemory::new(cfg.server.refusal_memory_seconds),
        diagnose_limiter: provider_diagnose::DiagnoseLimiter::new(),
    });

    pool.start_lease_keeper();
    app::start_background_workers(&state);

    let app = Router::new()
        .route("/health", get(api::health::health))
        .route("/ready", get(api::health::readiness))
        .route("/metrics", get(api::ops::metrics_endpoint))
        .route(
            "/v1/admin/memory-egress-policy",
            get(api::ops::memory_egress_policy_status),
        )
        .route(
            "/v1/admin/provider-status",
            get(api::health::provider_status),
        )
        .route("/v1/admin/scorecard", get(api::health::scorecard))
        .route(
            "/v1/admin/providers/:provider/reset",
            post(reset_provider_for_retry),
        )
        .route("/v1/models", get(api::models::models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/audit/requests", get(audit::list_handler))
        .route("/v1/audit/requests/:id", get(audit::get_handler))
        .route("/v1/audit/ledger/:key", get(audit::ledger_handler))
        .route("/v1/audit/findings", get(audit::findings_handler))
        .route(
            "/v1/audit/findings/:fingerprint",
            get(audit::finding_handler),
        )
        .route("/v1/conversations", get(list_conversations))
        .route(
            "/v1/memory/settings",
            get(memory_api::get_long_term_memory_settings)
                .put(memory_api::put_long_term_memory_settings),
        )
        .route(
            "/v1/memory/items",
            get(memory_api::list_long_term_memory_items)
                .put(memory_api::save_long_term_memory_item)
                .delete(memory_api::delete_all_long_term_memory_items),
        )
        .route(
            "/v1/memory/export",
            get(memory_api::export_long_term_memory_items),
        )
        .route(
            "/v1/memory/items/:item_id",
            axum::routing::delete(memory_api::delete_long_term_memory_item),
        )
        .route(
            "/v1/conversations/:conversation_id/provider-threads/:provider",
            get(get_provider_thread).put(upsert_provider_thread),
        )
        .route(
            "/v1/conversations/:conversation_id/export.md",
            get(export_conversation_markdown),
        )
        .route(
            "/v1/conversations/:conversation_id",
            get(export_conversation).delete(delete_conversation),
        )
        .route("/login", get(login_page))
        .route("/login/browser.js", get(embedded_login::javascript))
        .route(
            "/login/api/:provider/browser/ticket",
            post(embedded_login::ticket),
        )
        .route(
            "/login/api/:provider/browser/session",
            axum::routing::delete(embedded_login::revoke),
        )
        .route(
            "/login/api/:provider/browser/stream",
            get(embedded_login::stream),
        )
        .route("/login/api/status", get(login_status))
        .route("/login/api/:provider/start", post(login_start))
        .route("/login/api/:provider/cancel", post(login_cancel))
        .route("/login/api/:provider/complete", post(login_complete))
        .route("/login/api/:provider/view", get(login_view))
        .route("/login/api/:provider/act", post(login_act))
        .route("/relay/v1/pair", post(relay::pair))
        .route("/relay/v1/connect/request", post(relay::connect_request))
        .route("/relay/v1/connect/poll", post(relay::connect_poll))
        .route(
            "/relay/approve/:id",
            get(relay::approval_page).post(relay::approve_connection),
        )
        // Local operator administration, not a provider or extension endpoint.
        .route(
            "/relay/v1/pairing-code/rotate",
            post(relay::rotate_pairing_code),
        )
        .route("/relay/v1/mode", get(relay::relay_mode))
        .route("/relay/v1/status", get(relay::status).post(relay::status))
        // Explicit authorized extension request only, never polled by status.
        .route(
            "/relay/v1/account-verification/:provider",
            post(relay::verify_first_party_account),
        )
        .route(
            "/relay/v1/diagnostics",
            get(relay::status).post(relay::status),
        )
        .route(
            "/relay/v1/session/:provider",
            post(relay::import_session).delete(relay::unlink),
        )
        .route("/relay/v1/unpair", post(relay::unpair))
        .route("/relay/v1/*path", axum::routing::options(relay::preflight))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(
            state.cfg.auth.clone(),
            authenticate_api_key,
        ))
        // Request-chain audit (#1935): outside auth so rejections are
        // recorded too, inside request-id assignment so records join logs.
        .layer(middleware::from_fn_with_state(
            state.audit.clone(),
            audit::middleware,
        ))
        // Semantic message limits run after JSON parsing; cap the raw body too
        // so an oversized payload cannot consume unbounded memory before
        // request validation has a chance to reject it.
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn(protect_login_api))
        .layer(Extension(remote_proxy_trust))
        // Keep request IDs on both successful responses and middleware rejections.
        .layer(middleware::from_fn(attach_request_id))
        .layer(Extension(state.metrics.clone()));

    // Security default: the gateway exposes browser/session control routes and must not listen on public interfaces by default.
    // Remote access should be added only with explicit authentication and TLS.
    // Docker mode is an explicit opt-in used only by the local run script,
    // which publishes this port on host loopback (127.0.0.1). The default
    // process bind remains loopback-only.
    let docker_local_bind =
        std::env::var("CHAT_GATEWAY_DOCKER_LOCAL_BIND").is_ok_and(|value| value == "1");
    let addr = server_bind_addr(cfg.server.port, docker_local_bind);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("Chat Gateway v2 Obscura Native listening on {}", addr);
    // Bound graceful draining so a stuck stream cannot prevent shutdown forever.
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
    let state_for_shutdown = state.clone();
    let shutdown = async move {
        shutdown_signal(state_for_shutdown).await;
        let _ = shutdown_tx.send(());
    };
    let mut server = Box::pin(std::future::IntoFuture::into_future(
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown),
    ));
    tokio::select! {
        result = &mut server => result?,
        _ = &mut shutdown_rx => {
            let grace = app::drain_timeout();
            match tokio::time::timeout(grace, &mut server).await {
                Ok(result) => result?,
                Err(_) => tracing::warn!(
                    seconds = grace.as_secs(),
                    "graceful shutdown exceeded its limit; forcing shutdown"
                ),
            }
        }
    }
    // HTTP requests have drained or the grace period expired; stop the browser worker before flushing storage.
    state.pool.shutdown().await?;
    state.memory.clone().checkpoint_blocking().await?;
    drop(state);
    Ok(())
}

/// Login delegate UI (see src/login.rs): relay-based provider login.
/// The gateway never presents its own credential form and never stores
/// credentials — relayed text lives in memory only for the action that
/// types it, and only cookies/localStorage are persisted on Complete.
/// The login relay can read and persist provider session material. Keep the HTTP
/// listener loopback-only by default; remote binding requires validated opt-in configuration.
fn server_bind_addr(port: u16, docker_local_bind: bool) -> SocketAddr {
    if docker_local_bind || std::env::var("CHAT_GATEWAY_REMOTE_ORIGIN").is_ok() {
        SocketAddr::from(([0, 0, 0, 0], port))
    } else {
        SocketAddr::from(([127, 0, 0, 1], port))
    }
}

/// Protect browser-control endpoints against cross-origin requests (CSRF).
/// Non-browser clients without an Origin header remain usable, while browser
/// requests must have an Origin authority identical to the request Host.
async fn protect_login_api(req: Request<Body>, next: Next) -> Response {
    protect_login_api_for_origin(req, next, remote_gateway_origin().ok().flatten()).await
}

async fn protect_login_api_for_origin(
    mut req: Request<Body>,
    next: Next,
    remote_origin: Option<(String, String)>,
) -> Response {
    let headers = req.headers();
    let path = req.uri().path();
    let is_login_control = path == "/login" || path.starts_with("/login/api/");
    let is_login_api = path.starts_with("/login/api/");
    let is_relay_api = path.starts_with("/relay/v1/");
    let is_pairing_admin = path == "/relay/v1/pairing-code/rotate";
    let origin_present = headers.contains_key(axum::http::header::ORIGIN);
    let fetch_site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok());

    let origin_is_safe = if is_pairing_admin {
        !origin_present && remote_origin.is_none()
    } else if is_relay_api {
        relay::relay_request_origin_is_allowed(path, headers)
    } else if let Some((expected_origin, _)) = remote_origin.as_ref() {
        !origin_present
            || headers
                .get(axum::http::header::ORIGIN)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|origin| origin == expected_origin.as_str())
    } else {
        !origin_present || login_origin_is_same_authority(headers)
    };

    let authority_is_safe = if let Some((origin, authority)) = remote_origin.as_ref() {
        req.extensions()
            .get::<Option<RemoteProxyTrust>>()
            .and_then(Option::as_ref)
            .is_some_and(|trust| {
                trust.allows(
                    headers,
                    req.extensions()
                        .get::<ConnectInfo<SocketAddr>>()
                        .map(|peer| peer.0),
                )
            })
            && remote_request_is_allowed(
                headers,
                origin,
                authority,
                is_relay_api && relay::relay_request_origin_is_allowed(path, headers),
            )
    } else {
        local_request_authority_is_safe(headers)
    };

    if !authority_is_safe
        || !origin_is_safe
        || (is_login_api && fetch_site == Some("cross-site"))
        || (remote_origin.is_some() && is_login_control)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": {
                    "message": "request authority or origin rejected",
                    "type": "security_error",
                    "code": if remote_origin.is_some() { "unsafe_gateway_request" } else { "unsafe_local_request" }
                }
            })),
        )
            .into_response();
    }

    let allowed_relay_origin =
        if is_relay_api && relay::relay_request_origin_is_allowed(path, headers) {
            headers.get(axum::http::header::ORIGIN).cloned()
        } else {
            None
        };
    // Consume the edge credential at the boundary, before handlers/logging.
    req.headers_mut().remove("x-chat-gateway-proxy-key");
    let mut response = next.run(req).await;
    if let Some(origin) = allowed_relay_origin {
        response
            .headers_mut()
            .insert(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        response.headers_mut().insert(
            axum::http::header::VARY,
            axum::http::HeaderValue::from_static("Origin"),
        );
    }
    response
}

async fn login_page() -> impl IntoResponse {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'self'; base-uri 'none'; form-action 'none'",
            ),
        ],
        Html(login::LOGIN_HTML),
    )
}

fn login_err(msg: String) -> axum::response::Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": msg })),
    )
        .into_response()
}

async fn login_status(State(state): State<Arc<AppState>>) -> axum::response::Response {
    let active = match state.pool.login_status_all().await {
        Ok(active) => active,
        Err(_error) => {
            tracing::error!("login status lookup failed");
            return login_status_read_error();
        }
    };
    let by_name: HashMap<String, browser::pool::LoginActiveInfo> = active
        .into_iter()
        .map(|a| (a.provider.clone(), a))
        .collect();
    let mut providers = Vec::new();
    for p in providers::Provider::all() {
        let name = p.name();
        let enabled = state.cfg.provider(name).map(|c| c.enabled).unwrap_or(false);
        let (session_present, session_ts) = match session::load_session_file(name) {
            Ok(Some(file)) => (true, Some(file.ts.clone())),
            Ok(None) => (false, None),
            Err(_error) => {
                tracing::error!(provider = name, "persisted login session read failed");
                return login_status_read_error();
            }
        };
        let active_login = by_name.get(name);
        providers.push(serde_json::json!({
            "name": name,
            "enabled": enabled,
            "login_url": p.login_url(),
            "session_present": session_present,
            "session_ts": session_ts,
            "login_active": active_login.is_some(),
            "current_url": active_login.map(|x| x.url.clone()),
            "title": active_login.map(|x| x.title.clone()),
            "logged_in": active_login.and_then(|x| x.logged_in),
            "input_found": active_login.map(|x| x.input_found),
            "state": active_login.map(|x| x.state.clone()),
        }));
    }
    Json(serde_json::json!({ "providers": providers })).into_response()
}

fn login_status_read_error() -> axum::response::Response {
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "login_status_read_failed",
        "login status could not be read safely",
    )
}
async fn login_start(
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
) -> impl IntoResponse {
    match state.pool.login_start(&provider).await {
        Ok(url) => Json(serde_json::json!({ "ok": true, "provider": provider, "url": url }))
            .into_response(),
        Err(e) => login_err(e.to_string()),
    }
}

async fn login_cancel(
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
) -> impl IntoResponse {
    match state.pool.login_cancel(&provider).await {
        Ok(()) => Json(serde_json::json!({ "ok": true, "provider": provider })).into_response(),
        Err(e) => login_err(e.to_string()),
    }
}

async fn login_complete(
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
) -> impl IntoResponse {
    match state.pool.login_complete(&provider).await {
        Ok(r) => {
            // Successful human re-authentication must make the provider routable
            // again; otherwise needs_login is sticky because routing skips sends.
            // Active providers publish readiness inside the worker's
            // mutation gates; deferred adapters retain legacy behavior.
            if !matches!(provider.as_str(), "chatgpt" | "metaai") {
                state.provider_sessions.record_success(&provider);
            }
            Json(serde_json::json!({
                "ok": true, "provider": provider,
                "session_path": r.session_path,
                "warm_swapped": r.warm_swapped,
                "warning": r.warning,
            }))
            .into_response()
        }
        Err(e) => login_err(e.to_string()),
    }
}
async fn login_view(
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
) -> impl IntoResponse {
    match state.pool.login_view(&provider).await {
        Ok(v) => Json(serde_json::to_value(v).unwrap_or(serde_json::json!({}))).into_response(),
        Err(e) => login_err(e.to_string()),
    }
}

#[derive(serde::Deserialize, Default)]
struct LoginActReq {
    action: String,
    #[serde(default)]
    selector: Option<String>,
    // Relayed text: used only to drive human_type; never logged or
    // echoed back in any response (see login.rs).
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    index: Option<usize>,
}

/// Validate relayed actions at the HTTP boundary, before browser-thread dispatch.
/// Navigation needs the provider-specific allowlist in addition to the generic
/// URL safety checks performed by LoginAction::validate().
fn validate_login_action_for_provider(
    provider: &str,
    action: &login::LoginAction,
) -> anyhow::Result<()> {
    action.validate()?;
    if let login::LoginAction::Navigate { url } = action {
        login::validate_navigation_url_for_provider(provider, url)?;
    }
    Ok(())
}

#[cfg(test)]
mod corrupt_message_history_regression_tests {
    use super::*;

    #[tokio::test]
    async fn dropping_messages_table_after_startup_fails_closed_without_sql_details() {
        let dir =
            std::env::temp_dir().join(format!("gateway-corrupt-history-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("memory.sqlite3");
        let memory = UnifiedMemory::open_path_for_test(&db, None, 8000).unwrap();
        memory
            .store_turn(
                "conversation-123".into(),
                vec![ChatMessage {
                    role: "user".into(),
                    content: "first".into(),
                }],
                ChatMessage {
                    role: "assistant".into(),
                    content: "answer".into(),
                },
                "chatgpt".into(),
                "tab-123".into(),
            )
            .unwrap();

        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("DROP TABLE messages;")
            .unwrap();

        let response = match read_conversation_context(
            &memory,
            Some("conversation-123"),
            &[ChatMessage {
                role: "user".into(),
                content: "follow-up".into(),
            }],
        ) {
            Err(_) => conversation_context_read_error(Some("conversation-123")),
            Ok(_) => panic!("corrupt message history must fail closed"),
        };
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "memory_read_failed");
        assert_eq!(body["error"]["type"], "server_error");
        assert_eq!(
            body["error"]["message"],
            "conversation history could not be read safely"
        );
        assert!(!body.to_string().contains("DROP TABLE"));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod request_body_error_tests {
    use super::*;

    #[tokio::test]
    async fn oversized_body_error_uses_stable_openai_envelope() {
        let response = oversized_chat_body_error();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "application/json"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["code"], "request_too_large");
    }
}

#[cfg(test)]
mod login_status_error_tests {
    use super::*;

    #[tokio::test]
    async fn login_status_read_failure_returns_sanitized_structured_error() {
        let response = login_status_read_error();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["type"], "server_error");
        assert_eq!(body["error"]["code"], "login_status_read_failed");
        assert_eq!(
            body["error"]["message"],
            "login status could not be read safely"
        );
    }
}

#[cfg(test)]
mod login_action_validation_tests {
    use super::*;

    #[test]
    fn login_action_rejects_unrelated_navigation_before_dispatch() {
        let action = login::LoginAction::Navigate {
            url: "https://attacker.example.org/collect".to_owned(),
        };
        assert!(validate_login_action_for_provider("chatgpt", &action).is_err());
    }

    #[test]
    fn login_action_allows_provider_and_common_sso_destinations() {
        let provider = login::LoginAction::Navigate {
            url: "https://chatgpt.com/".to_owned(),
        };
        let sso = login::LoginAction::Navigate {
            url: "https://accounts.google.com/o/oauth2/".to_owned(),
        };
        assert!(validate_login_action_for_provider("chatgpt", &provider).is_ok());
        assert!(validate_login_action_for_provider("chatgpt", &sso).is_ok());
    }

    #[test]
    fn login_action_rejects_another_provider_domain() {
        let action = login::LoginAction::Navigate {
            url: "https://claude.ai/".to_owned(),
        };
        assert!(validate_login_action_for_provider("chatgpt", &action).is_err());
    }
}

/// Convert an untrusted HTTP payload into a complete action before any browser
/// dispatch. Missing fields are errors, never defaults that could trigger an
/// unintended click or type operation.
fn parse_login_action(req: LoginActReq) -> anyhow::Result<login::LoginAction> {
    fn required_selector(selector: Option<String>, field: &str) -> anyhow::Result<String> {
        let selector = selector.ok_or_else(|| anyhow::anyhow!("{field} is required"))?;
        if selector.trim().is_empty() {
            anyhow::bail!("{field} must not be blank");
        }
        Ok(selector)
    }

    match req.action.as_str() {
        "click" => Ok(login::LoginAction::Click {
            selector: required_selector(req.selector, "selector")?,
        }),
        "click_button" => Ok(login::LoginAction::ClickButton {
            index: req
                .index
                .ok_or_else(|| anyhow::anyhow!("index is required"))?,
        }),
        "type" => Ok(login::LoginAction::Type {
            selector: required_selector(req.selector, "selector")?,
            text: req
                .text
                .ok_or_else(|| anyhow::anyhow!("text is required"))?,
        }),
        "enter" => Ok(login::LoginAction::Enter {
            selector: required_selector(req.selector, "selector")?,
        }),
        "navigate" => {
            let url = req.url.ok_or_else(|| anyhow::anyhow!("url is required"))?;
            if url.trim().is_empty() {
                anyhow::bail!("url must not be blank");
            }
            Ok(login::LoginAction::Navigate { url })
        }
        other => anyhow::bail!("unknown login action: {other}"),
    }
}

fn legacy_login_relay_enabled_from(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

fn legacy_login_relay_enabled() -> bool {
    legacy_login_relay_enabled_from(
        std::env::var("CHAT_GATEWAY_LEGACY_LOGIN_RELAY")
            .ok()
            .as_deref(),
    )
}

async fn login_act(
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
    Json(req): Json<LoginActReq>,
) -> impl IntoResponse {
    let action = match parse_login_action(req) {
        Ok(action) => action,
        Err(error) => return login_err(error.to_string()),
    };
    if matches!(&action, login::LoginAction::Type { .. }) && !legacy_login_relay_enabled() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "legacy text relay is disabled; use the browser extension or explicitly set CHAT_GATEWAY_LEGACY_LOGIN_RELAY=1 for trusted local development"
            })),
        ).into_response();
    }
    if let Err(error) = validate_login_action_for_provider(&provider, &action) {
        return login_err(error.to_string());
    }
    match state.pool.login_act(&provider, action).await {
        // Deliberately no echo of the request: the detail strings never
        // contain relayed text.
        Ok(detail) => Json(serde_json::json!({ "ok": true, "detail": detail })).into_response(),
        Err(e) => login_err(e.to_string()),
    }
}

#[cfg(test)]
mod login_action_payload_tests {
    use super::*;

    fn parse(value: serde_json::Value) -> anyhow::Result<login::LoginAction> {
        parse_login_action(serde_json::from_value(value)?)
    }

    #[test]
    fn rejects_missing_or_blank_selectors() {
        for payload in [
            serde_json::json!({"action":"click"}),
            serde_json::json!({"action":"click","selector":""}),
            serde_json::json!({"action":"click","selector":"   "}),
            serde_json::json!({"action":"type","text":"secret"}),
            serde_json::json!({"action":"enter","selector":""}),
        ] {
            assert!(parse(payload).is_err());
        }
    }

    #[test]
    fn rejects_missing_navigation_url_and_button_index() {
        for payload in [
            serde_json::json!({"action":"navigate"}),
            serde_json::json!({"action":"navigate","url":" "}),
            serde_json::json!({"action":"click_button"}),
        ] {
            assert!(parse(payload).is_err());
        }
    }

    #[test]
    fn rejects_missing_type_text_and_unknown_actions() {
        assert!(parse(serde_json::json!({"action":"type","selector":"#email"})).is_err());
        assert!(parse(serde_json::json!({"action":"hover"})).is_err());
    }

    #[test]
    fn accepts_complete_action_payloads_without_changing_values() {
        assert!(matches!(
            parse(serde_json::json!({"action":"click","selector":"#continue"})).unwrap(),
            login::LoginAction::Click { selector } if selector == "#continue"
        ));
        assert!(matches!(
            parse(serde_json::json!({"action":"click_button","index":0})).unwrap(),
            login::LoginAction::ClickButton { index: 0 }
        ));
        assert!(matches!(
            parse(serde_json::json!({"action":"navigate","url":"https://chatgpt.com/"})).unwrap(),
            login::LoginAction::Navigate { url } if url == "https://chatgpt.com/"
        ));
    }
}

/// Readiness probe for process supervisors and local deployment wrappers.
/// Startup validates configuration and warms the browser pool before binding.
/// Readiness requires at least one enabled provider whose session is not known
/// to be expired; providers marked `needs_login` do not count as routable.
/// Return the effective memory-egress policy without exposing memory values.
/// A manual operator retry releases challenge/session circuit breakers but does
/// not assert that a provider login is healthy. Requires a configured admin key.
async fn reset_provider_for_retry(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(provider): axum::extract::Path<String>,
) -> Response {
    if state.cfg.provider(&provider).is_none() {
        return api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "provider_not_found",
            "provider does not exist",
        );
    }
    // The reset must reach the version that uses the provider, and no other
    // version may write its older view afterwards.
    let Ok(_use) = state.pool.join_for_change(&provider).await else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "provider_busy",
            "another gateway version is finishing with this provider; retry",
        );
    };
    if state.provider_guard.reset_challenge(&provider).is_err()
        || state.provider_sessions.reset_for_retry(&provider).is_err()
    {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "provider_reset_failed",
            "provider state could not be reset safely",
        );
    }
    tracing::info!(provider = %provider, "operator reset provider for retry");
    Json(serde_json::json!({
        "provider": provider,
        "session_state": "unknown",
        "challenge_disabled": false,
    }))
    .into_response()
}

/// Stable request logging policy, independent of request bodies and credentials.
/// HTTP metrics are recorded for every request regardless of the log level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpRequestLogLevel {
    Debug,
    Warn,
    Info,
}

fn http_request_log_level(route: &str, status: StatusCode) -> HttpRequestLogLevel {
    if matches!(route, "/relay/v1/status" | "/relay/v1/diagnostics") && status.is_success() {
        HttpRequestLogLevel::Debug
    } else if status.is_client_error() || status.is_server_error() {
        HttpRequestLogLevel::Warn
    } else {
        HttpRequestLogLevel::Info
    }
}

#[cfg(test)]
mod relay_http_log_level_tests {
    use super::{http_request_log_level, HttpRequestLogLevel};
    use axum::http::StatusCode;

    #[test]
    fn successful_relay_status_reads_are_quiet_without_hiding_failures() {
        for route in ["/relay/v1/status", "/relay/v1/diagnostics"] {
            assert_eq!(
                http_request_log_level(route, StatusCode::OK),
                HttpRequestLogLevel::Debug
            );
            assert_eq!(
                http_request_log_level(route, StatusCode::NO_CONTENT),
                HttpRequestLogLevel::Debug
            );
            assert_eq!(
                http_request_log_level(route, StatusCode::UNAUTHORIZED),
                HttpRequestLogLevel::Warn
            );
            assert_eq!(
                http_request_log_level(route, StatusCode::INTERNAL_SERVER_ERROR),
                HttpRequestLogLevel::Warn
            );
            assert_eq!(
                http_request_log_level(route, StatusCode::TEMPORARY_REDIRECT),
                HttpRequestLogLevel::Info
            );
        }
    }

    #[test]
    fn chat_and_mutation_requests_preserve_existing_failure_visibility() {
        assert_eq!(
            http_request_log_level("/v1/chat/completions", StatusCode::OK),
            HttpRequestLogLevel::Info
        );
        assert_eq!(
            http_request_log_level("/relay/v1/session/:provider", StatusCode::OK),
            HttpRequestLogLevel::Info
        );
        assert_eq!(
            http_request_log_level("/relay/v1/session/:provider", StatusCode::BAD_REQUEST),
            HttpRequestLogLevel::Warn
        );
        assert_eq!(
            http_request_log_level("/relay/v1/session/:provider", StatusCode::GATEWAY_TIMEOUT),
            HttpRequestLogLevel::Warn
        );
    }
}

/// Client-supplied idempotency key for cross-retry correlation. The gateway
/// stays stateless (no dedup or replay): a valid key is normalized, logged,
/// and echoed so retries sharing one key can be grouped in logs and evidence.
/// Anything outside the bounded charset is ignored, never logged or forwarded.
pub(crate) fn normalize_idempotency_key(value: &str) -> Option<String> {
    let key = value.trim();
    if !(8..=128).contains(&key.len()) || !key.is_ascii() {
        return None;
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    Some(key.to_owned())
}

/// Add a gateway-generated request ID to every response, including security
/// middleware rejections, so callers can correlate failures with server logs
/// without trusting arbitrary client-supplied IDs. A valid client
/// `Idempotency-Key` (or `X-Idempotency-Key` alias) is echoed back as
/// `x-idempotency-key` for the same purpose.
async fn attach_request_id(mut req: Request<Body>, next: Next) -> Response {
    let request_id = uuid::Uuid::new_v4().to_string();
    let idempotency_key = req
        .headers()
        .get("idempotency-key")
        .or_else(|| req.headers().get("x-idempotency-key"))
        .and_then(|value| value.to_str().ok())
        .and_then(normalize_idempotency_key);
    if let Some(key) = idempotency_key.as_deref() {
        if let Ok(value) = axum::http::HeaderValue::from_str(key) {
            req.headers_mut().insert("x-idempotency-key", value);
        }
    }
    let method = req.method().to_string();
    let route = metrics::normalize_route(req.uri().path());
    let metrics_registry = req.extensions().get::<metrics::MetricsRegistry>().cloned();
    let is_chat_completion = req.uri().path() == "/v1/chat/completions";
    if let Ok(value) = axum::http::HeaderValue::from_str(&request_id) {
        req.headers_mut().insert("x-request-id", value);
    }
    let started = Instant::now();
    let mut response = next.run(req).await;
    let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    if let Some(registry) = metrics_registry {
        registry.record_http_request(&route, response.status().as_u16(), duration_ms);
    }
    // Keep successful read-only dashboard polls out of INFO while preserving
    // per-request HTTP metrics and WARN visibility for errors.
    match http_request_log_level(&route, response.status()) {
        HttpRequestLogLevel::Debug => tracing::debug!(
            request_id = %request_id,
            idempotency_key = ?idempotency_key,
            method = %method,
            route = %route,
            status = response.status().as_u16(),
            duration_ms,
            "relay status request handled"
        ),
        HttpRequestLogLevel::Warn => tracing::warn!(
            request_id = %request_id,
            idempotency_key = ?idempotency_key,
            method = %method,
            route = %route,
            status = response.status().as_u16(),
            duration_ms,
            "http request failed"
        ),
        HttpRequestLogLevel::Info => tracing::info!(
            request_id = %request_id,
            idempotency_key = ?idempotency_key,
            method = %method,
            route = %route,
            status = response.status().as_u16(),
            duration_ms,
            "http request handled"
        ),
    }

    // Axum's DefaultBodyLimit rejection happens before the Bytes handler is
    // invoked. Normalize that framework rejection to the same stable error
    // envelope used by the chat endpoint, while preserving HTTP 413.
    if is_chat_completion && response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        response = api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request_error",
            "request_too_large",
            "request body exceeds the 1 MiB limit",
        );
    }

    if let Ok(value) = axum::http::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    if let Some(key) = idempotency_key.as_deref() {
        if let Ok(value) = axum::http::HeaderValue::from_str(key) {
            response.headers_mut().insert("x-idempotency-key", value);
        }
    }
    response
}

#[cfg(test)]
mod idempotency_key_tests {
    use super::normalize_idempotency_key;

    #[test]
    fn valid_keys_are_preserved_verbatim() {
        for key in [
            "123e4567-e89b-42d3-a456-426614174000",
            "opencode-retry-0001",
            "session.42_attempt-7",
        ] {
            assert_eq!(normalize_idempotency_key(key).as_deref(), Some(key));
        }
    }

    #[test]
    fn invalid_keys_are_ignored_not_logged_or_forwarded() {
        for key in [
            "",
            "short",
            &"k".repeat(129),
            "has space inside",
            "semi;colon",
            "quote\"break",
            "back\\slash",
            "unicode-é-key",
            "bearer secret-token",
        ] {
            assert_eq!(normalize_idempotency_key(key), None, "key: {key}");
        }
        assert_eq!(
            normalize_idempotency_key("  padded-ok-key-123  ").as_deref(),
            Some("padded-ok-key-123")
        );
    }
}

fn hash_api_key(secret: &str) -> String {
    Sha256::digest(secret.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (a, b)| difference | (*a ^ *b))
        == 0
}

#[derive(Debug, PartialEq, Eq)]
enum AuthFailure {
    MissingOrInvalid,
    InsufficientScope,
}

fn authorize_api_request(
    auth: &config::AuthConfig,
    authorization: Option<&str>,
    path: &str,
    method: &axum::http::Method,
) -> Result<Option<AuthKeyContext>, AuthFailure> {
    if path.starts_with("/relay/v1/") || path.starts_with("/relay/approve/") {
        // Relay handlers enforce a separate extension-origin + install-token protocol.
        return Ok(None);
    }
    if auth.keys.is_empty() || path == "/health" {
        return Ok(None);
    }
    let header = authorization.ok_or(AuthFailure::MissingOrInvalid)?;
    let (scheme, secret) = header
        .split_once(' ')
        .ok_or(AuthFailure::MissingOrInvalid)?;
    if !scheme.eq_ignore_ascii_case("bearer") || secret.is_empty() || secret.contains(' ') {
        return Err(AuthFailure::MissingOrInvalid);
    }
    let digest = hash_api_key(secret);
    let key = auth
        .keys
        .iter()
        .find(|key| {
            constant_time_eq(
                key.secret_hash.to_ascii_lowercase().as_bytes(),
                digest.as_bytes(),
            )
        })
        .ok_or(AuthFailure::MissingOrInvalid)?;

    let admin_route = path.starts_with("/login")
        || path.starts_with("/relay/")
        || path == "/metrics"
        || path.starts_with("/v1/admin/")
        || path.starts_with("/v1/memory/")
        || path.starts_with("/v1/audit/")
        || path == "/v1/conversations"
        || path.contains("/provider-threads/")
        || (path.starts_with("/v1/conversations/")
            && (*method == axum::http::Method::GET || *method == axum::http::Method::DELETE));
    // Reading the records, metrics and scorecard, and nothing else (#2332).
    let audit_read = *method == axum::http::Method::GET
        && (path == "/metrics" || path == "/v1/admin/scorecard" || path.starts_with("/v1/audit/"));
    let holds = |wanted: &str| key.scopes.iter().any(|scope| scope == wanted);
    let allowed = if admin_route {
        holds("admin") || (audit_read && holds("audit"))
    } else {
        holds("chat")
    };
    if !allowed {
        return Err(AuthFailure::InsufficientScope);
    }
    Ok(Some(AuthKeyContext {
        key_id: format!("key:{}", key.name),
        admin: holds("admin"),
        provider_allowlist: key.provider_allowlist.clone(),
        tool_allowlist: key.tool_allowlist.clone(),
    }))
}

async fn authenticate_api_key(
    State(auth): State<config::AuthConfig>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    if (req.uri().path().starts_with("/login/api/")
        || req.uri().path().starts_with("/v1/admin/providers/"))
        && auth.keys.is_empty()
    {
        return api_error(
            StatusCode::FORBIDDEN,
            "authentication_error",
            "owner_authorization_required",
            "provider and browser controls require a configured admin API key",
        );
    }
    // The shell contains no private data. Browser WebSockets cannot set a
    // Bearer header: their handler instead consumes an admin-issued, expiring,
    // provider-bound, single-use capability, and requires a same-origin Origin.
    // protect_login_api still enforces local authority and rejects remote mode.
    if embedded_login::uses_separate_authorization(req.method(), req.uri().path()) {
        return next.run(req).await;
    }
    // An intermediary may select a different value when Authorization is
    // repeated. Never authenticate against an ambiguous header set, even
    // when both values happen to be identical.
    if req
        .headers()
        .get_all(axum::http::header::AUTHORIZATION)
        .iter()
        .count()
        > 1
    {
        return api_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "exactly one Bearer API key header is permitted",
        );
    }
    let authorization = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let path = req.uri().path();
    if remote_gateway_origin().ok().flatten().is_some()
        && path != "/health"
        && !path.starts_with("/relay/v1/")
    {
        let expected = std::env::var("CHAT_GATEWAY_API_KEY").unwrap_or_default();
        let supplied = authorization
            .and_then(|header| header.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, secret)| hash_api_key(secret));
        let expected_hash = hash_api_key(&expected);
        if supplied
            .as_deref()
            .is_none_or(|digest| !constant_time_eq(digest.as_bytes(), expected_hash.as_bytes()))
        {
            return api_error(
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "invalid_api_key",
                "a valid remote gateway Bearer credential is required",
            );
        }
    }
    match authorize_api_request(&auth, authorization, req.uri().path(), req.method()) {
        Ok(Some(context)) => {
            req.extensions_mut().insert(context);
            next.run(req).await
        }
        Ok(None) => next.run(req).await,
        Err(AuthFailure::MissingOrInvalid) => api_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
            "a valid Bearer API key is required",
        ),
        Err(AuthFailure::InsufficientScope) => api_error(
            StatusCode::FORBIDDEN,
            "authentication_error",
            "insufficient_scope",
            "the API key does not have the required scope",
        ),
    }
}

#[cfg(test)]
mod embedded_owner_auth_tests {
    use super::*;
    use tower::ServiceExt;

    #[tokio::test]
    async fn operator_provider_reset_is_forbidden_without_admin_key_configuration() {
        let app = Router::new()
            .route(
                "/v1/admin/providers/:provider/reset",
                post(|| async { StatusCode::OK }),
            )
            .layer(middleware::from_fn_with_state(
                config::AuthConfig::default(),
                authenticate_api_key,
            ));
        let request = Request::builder()
            .method(axum::http::Method::POST)
            .uri("/v1/admin/providers/chatgpt/reset")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(request).await.unwrap().status(),
            StatusCode::FORBIDDEN,
        );
    }

    #[tokio::test]
    async fn duplicate_api_authorization_is_rejected_before_auth_policy() {
        let app = Router::new()
            .route("/health", get(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(
                config::AuthConfig::default(),
                authenticate_api_key,
            ));

        let mut ambiguous = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        ambiguous.headers_mut().append(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer synthetic-token"),
        );
        ambiguous.headers_mut().append(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer synthetic-token"),
        );
        assert_eq!(
            app.clone().oneshot(ambiguous).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
        );

        // No other authentication behavior changes for a single header.
        let mut unambiguous = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        unambiguous.headers_mut().insert(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer synthetic-token"),
        );
        assert_eq!(
            app.oneshot(unambiguous).await.unwrap().status(),
            StatusCode::OK,
        );
    }

    #[tokio::test]
    async fn anonymous_mode_cannot_control_either_login_backend() {
        let app = Router::new()
            .route("/login", get(|| async { "public shell" }))
            .route("/login/api/status", get(|| async { "private" }))
            .route(
                "/login/api/chatgpt/browser/stream",
                get(|| async { "private" }),
            )
            .layer(middleware::from_fn_with_state(
                config::AuthConfig::default(),
                authenticate_api_key,
            ));
        for path in ["/login/api/status", "/login/api/chatgpt/browser/stream"] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        let shell = app
            .oneshot(
                Request::builder()
                    .uri("/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(shell.status(), StatusCode::OK);
    }
}

#[cfg(test)]
fn delete_conversation_response(memory: &UnifiedMemory, conversation_id: &str) -> Response {
    delete_conversation_response_for_owner(memory, "local", conversation_id)
}

#[cfg(test)]
fn delete_conversation_response_for_owner(
    memory: &UnifiedMemory,
    owner_key_id: &str,
    conversation_id: &str,
) -> Response {
    if !valid_conversation_id(conversation_id) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_conversation_id",
            "conversation ID must be 8-128 ASCII letters, digits, '_' or '-'",
        );
    }
    match memory.delete_conversation_for_owner(owner_key_id, conversation_id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "conversation_not_found",
            "conversation does not exist",
        ),
        Err(_error) => {
            tracing::error!(conversation_id = %conversation_id, "conversation deletion failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "conversation could not be deleted durably",
            )
        }
    }
}

#[cfg(test)]
fn export_conversation_response(memory: &UnifiedMemory, conversation_id: &str) -> Response {
    export_conversation_response_for_owner(memory, "local", conversation_id)
}

#[cfg(test)]
fn export_conversation_response_for_owner(
    memory: &UnifiedMemory,
    owner_key_id: &str,
    conversation_id: &str,
) -> Response {
    if !valid_conversation_id(conversation_id) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_conversation_id",
            "conversation ID must be 8-128 ASCII letters, digits, '_' or '-'",
        );
    }
    match memory.export_conversation_for_owner(owner_key_id, conversation_id) {
        Ok(Some(conversation)) => Json(conversation).into_response(),
        Ok(None) => api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "conversation_not_found",
            "conversation does not exist",
        ),
        Err(_error) => {
            tracing::error!(conversation_id = %conversation_id, "conversation export failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "conversation could not be exported safely",
            )
        }
    }
}

#[derive(Debug, serde::Deserialize)]
struct ConversationListQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn list_conversations(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ConversationListQuery>,
    auth_context: Option<Extension<AuthKeyContext>>,
) -> Response {
    let owner_key_id = auth_context
        .as_ref()
        .map(|Extension(context)| context.key_id.as_str())
        .unwrap_or("local");
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let offset = query.offset.unwrap_or(0);
    match state
        .chat_store
        .clone()
        .list_conversations_async(owner_key_id.to_owned(), limit, offset)
        .await
    {
        Ok(conversations) => Json(serde_json::json!({
            "data": conversations,
            "limit": limit,
            "offset": offset,
        }))
        .into_response(),
        Err(_error) => {
            tracing::error!("conversation list failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "conversations could not be listed safely",
            )
        }
    }
}

/// Never render provider-thread failures into logs: browser failures may contain
/// bearer-bearing page URLs and storage failures may contain private owner paths.
/// Only a stable source-owned category is retained at this structured boundary.
fn provider_thread_failure_log_category(_error: &anyhow::Error) -> &'static str {
    "provider_thread_operation_failed"
}

#[cfg(test)]
mod provider_thread_log_redaction_tests {
    use super::provider_thread_failure_log_category;

    #[test]
    fn provider_thread_log_category_ignores_wrapped_secret_bearing_errors() {
        for raw in [
            "sqlite /Users/owner/private/memory.db SQL=INSERT INTO threads",
            "https://chatgpt.com/c/secret?token=opaque&cookie=private",
            "provider session bearer secret in query or error chain",
        ] {
            let error = anyhow::anyhow!("{raw}")
                .context("wrapped private conversation and account details");
            assert_eq!(
                provider_thread_failure_log_category(&error),
                "provider_thread_operation_failed"
            );
        }
    }
}

async fn get_provider_thread(
    State(state): State<Arc<AppState>>,
    Path((conversation_id, provider)): Path<(String, String)>,
    auth_context: Option<Extension<AuthKeyContext>>,
) -> Response {
    let owner_key_id = auth_context
        .as_ref()
        .map(|Extension(context)| context.key_id.as_str())
        .unwrap_or("local");
    if !valid_conversation_id(&conversation_id) || !valid_provider_name(&provider) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_provider_thread_key",
            "conversation ID or provider is invalid",
        );
    }
    match state
        .chat_store
        .clone()
        .get_provider_thread_async(
            owner_key_id.to_owned(),
            conversation_id.clone(),
            provider.clone(),
        )
        .await
    {
        Ok(Some(thread)) => Json(thread).into_response(),
        Ok(None) => api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "provider_thread_not_found",
            "no provider thread is stored for this conversation and provider",
        ),
        Err(error) => {
            tracing::error!(
                failure_category = provider_thread_failure_log_category(&error),
                "provider thread lookup failed"
            );
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_read_failed",
                "provider thread could not be read safely",
            )
        }
    }
}

async fn upsert_provider_thread(
    State(state): State<Arc<AppState>>,
    Path((conversation_id, provider)): Path<(String, String)>,
    auth_context: Option<Extension<AuthKeyContext>>,
    Json(mut thread): Json<ProviderThread>,
) -> Response {
    let owner_key_id = auth_context
        .as_ref()
        .map(|Extension(context)| context.key_id.as_str())
        .unwrap_or("local");
    if !valid_conversation_id(&conversation_id)
        || !valid_provider_name(&provider)
        || thread.conversation_id != conversation_id
        || thread.provider != provider
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "provider_thread_path_mismatch",
            "body conversation_id and provider must match the valid request path",
        );
    }
    if !valid_provider_thread_url(&provider, &thread.thread_url) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_provider_thread_url",
            "thread_url must be an HTTPS URL on the expected provider domain",
        );
    }
    // An imported mapping is not proof that the remote thread contains the
    // canonical transcript. Only gateway-owned completion may set a marker.
    // In particular, a PUT must never re-arm a marker consumed by a Delta.
    thread.synced_through_message_id = None;
    thread.updated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64;
    match state
        .chat_store
        .clone()
        .upsert_provider_thread_async(owner_key_id.to_owned(), thread.clone())
        .await
    {
        Ok(()) => Json(thread).into_response(),
        Err(error) => {
            tracing::error!(
                failure_category = provider_thread_failure_log_category(&error),
                "provider thread persistence failed"
            );
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "provider thread could not be stored safely",
            )
        }
    }
}

fn transcript_marker(messages: &[ChatMessage]) -> String {
    memory::transcript_marker(messages)
}

async fn persist_provider_thread(
    state: &AppState,
    owner_key_id: &str,
    conversation_id: &str,
    provider: &str,
    model: &str,
    receipt: memory::CommitReceipt,
    observation: chat_backend::RemoteThreadObservation,
) {
    let Some(thread_url) = observation
        .into_url_for(provider)
        .filter(|url| is_reopenable_provider_thread_url(provider, url))
    else {
        return;
    };
    let thread = ProviderThread {
        conversation_id: conversation_id.to_owned(),
        provider: provider.to_owned(),
        thread_url,
        synced_through_message_id: Some(receipt.marker().to_owned()),
        model: Some(model.to_owned()),
        updated_at: chrono::Utc::now().timestamp(),
    };
    match state
        .chat_store
        .clone()
        .publish_provider_thread_if_current_async(owner_key_id.to_owned(), thread, receipt)
        .await
    {
        Ok(true) => {}
        Ok(false) => tracing::debug!("provider thread synchronization claim is no longer current"),
        Err(error) => tracing::warn!(
            failure_category = provider_thread_failure_log_category(&error),
            "provider thread mapping could not be persisted"
        ),
    }
}

async fn persist_completed_turn(
    state: &AppState,
    turn: memory::SnapshotTurn,
    model: &str,
    observation: Option<chat_backend::RemoteThreadObservation>,
) -> anyhow::Result<()> {
    let owner_key_id = turn.owner_key_id.clone();
    let conversation_id = turn.conversation_id.clone();
    let provider = turn.provider.clone();
    let receipt = state
        .chat_store
        .clone()
        .persist_turn_from_snapshot(turn)
        .await?;
    if let (Some(receipt), Some(observation)) = (receipt, observation) {
        persist_provider_thread(
            state,
            &owner_key_id,
            &conversation_id,
            &provider,
            model,
            receipt,
            observation,
        )
        .await;
    }
    Ok(())
}

#[cfg(test)]
mod attempt_thread_publication_tests {
    use super::*;

    #[tokio::test]
    async fn canonical_turn_does_not_certify_unobserved_or_wrong_provider_thread() {
        let (_, state) =
            super::real_chat_router_scripted_backend_tests::fixture(&["chatgpt"], vec![], None);
        for (id, observation, expected) in [
            ("no-proof", None, false),
            (
                "wrong-provider",
                Some(chat_backend::RemoteThreadObservation::new(
                    "claude".to_owned(),
                    "https://chatgpt.com/c/synthetic-thread".to_owned(),
                )),
                false,
            ),
            (
                "observed",
                Some(chat_backend::RemoteThreadObservation::new(
                    "chatgpt".to_owned(),
                    "https://chatgpt.com/c/synthetic-thread".to_owned(),
                )),
                true,
            ),
        ] {
            persist_completed_turn(
                &state,
                memory::SnapshotTurn {
                    owner_key_id: "local".to_owned(),
                    conversation_id: id.to_owned(),
                    user_msgs: vec![ChatMessage {
                        role: "user".to_owned(),
                        content: "synthetic question".to_owned(),
                    }],
                    assistant_msg: ChatMessage {
                        role: "assistant".to_owned(),
                        content: "synthetic answer".to_owned(),
                    },
                    provider: "chatgpt".to_owned(),
                    expected_marker: transcript_marker(&[]),
                    expected_identity: memory::AdmissionIdentity::Generated,
                },
                "fake-model",
                observation,
            )
            .await
            .unwrap();
            assert_eq!(
                state
                    .memory
                    .export_conversation_for_owner("local", id)
                    .unwrap()
                    .unwrap()
                    .messages
                    .len(),
                2
            );
            let mapping = state.memory.get_provider_thread(id, "chatgpt").unwrap();
            assert_eq!(mapping.is_some(), expected);
            if let Some(mapping) = mapping {
                assert!(mapping.synced_through_message_id.is_some());
            }
        }
    }
}

fn is_reopenable_provider_thread_url(provider: &str, value: &str) -> bool {
    let Some(provider_kind) = providers::Provider::from_name(provider) else {
        return false;
    };
    if !providers::supports_url_addressable_threads(provider_kind)
        || !valid_provider_thread_url(provider, value)
    {
        return false;
    }
    let Some((_, location)) = value["https://".len()..].split_once('/') else {
        return false;
    };
    let location = format!("/{location}");
    // A generic prefix like /c/ is not a remote conversation identity.
    // Treat only an exact, nonempty ID segment as safely reopenable; a URL
    // without an ID may redirect back into another warm provider thread.
    let path = location
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/');
    // A persisted URL is untrusted storage input. Do not treat dot segments,
    // encoded separators or encoded query delimiters as a provider thread ID:
    // browser URL normalization could navigate somewhere other than the
    // expected conversation while Delta-mode assumes the prior thread.
    let valid_thread_segment = |id: &str| {
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    let has_thread_id = |prefix: &str| path.strip_prefix(prefix).is_some_and(valid_thread_segment);
    match provider {
        "chatgpt" => {
            has_thread_id("/c/")
                || path
                    .strip_prefix("/g/")
                    .and_then(|path| path.split_once("/c/"))
                    .is_some_and(|(gpt, thread)| {
                        valid_thread_segment(gpt) && valid_thread_segment(thread)
                    })
        }
        "claude" => has_thread_id("/chat/"),
        "gemini" => location.starts_with("/app/") && location.len() > "/app/".len(),
        "grok" => {
            location.starts_with("/c/")
                || location.starts_with("/chat/")
                || location.contains("?conversation=")
        }
        "qwen" => location.starts_with("/c/") && location.len() > "/c/".len(),
        "mistral" => location.starts_with("/chat/") && location.len() > "/chat/".len(),
        "perplexity" => location.starts_with("/search/") || location.starts_with("/page/"),
        _ => false,
    }
}

fn valid_provider_name(provider: &str) -> bool {
    matches!(
        provider,
        "chatgpt" | "claude" | "gemini" | "grok" | "qwen" | "mistral" | "perplexity" | "metaai"
    )
}

fn valid_provider_thread_url(provider: &str, value: &str) -> bool {
    if value.len() > 4096 || !value.starts_with("https://") || value.contains('@') {
        return false;
    }
    let authority = value["https://".len()..]
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if authority.is_empty() || authority.contains(':') {
        return false;
    }
    let allowed_hosts: &[&str] = match provider {
        "chatgpt" => &["chatgpt.com", "chat.openai.com"],
        "claude" => &["claude.ai"],
        "gemini" => &["gemini.google.com"],
        "grok" => &["grok.com", "x.com"],
        "qwen" => &["chat.qwen.ai", "qwen.ai"],
        "mistral" => &["chat.mistral.ai", "lechat.mistral.ai"],
        "perplexity" => &["perplexity.ai"],
        "metaai" => &["meta.ai"],
        _ => &[],
    };
    allowed_hosts.contains(&authority.as_str())
}

async fn export_conversation(
    State(state): State<Arc<AppState>>,
    Path(conversation_id): Path<String>,
    auth_context: Option<Extension<AuthKeyContext>>,
) -> Response {
    let owner_key_id = auth_context
        .as_ref()
        .map(|Extension(context)| context.key_id.as_str())
        .unwrap_or("local");
    if !valid_conversation_id(&conversation_id) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_conversation_id",
            "conversation ID must be 8-128 ASCII letters, digits, '_' or '-'",
        );
    }
    match state
        .chat_store
        .clone()
        .export_conversation_async(owner_key_id.to_owned(), conversation_id.clone())
        .await
    {
        Ok(Some(conversation)) => Json(conversation).into_response(),
        Ok(None) => api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "conversation_not_found",
            "conversation does not exist",
        ),
        Err(_error) => {
            tracing::error!(conversation_id = %conversation_id, "conversation export failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "conversation could not be exported safely",
            )
        }
    }
}

async fn export_conversation_markdown(
    State(state): State<Arc<AppState>>,
    Path(conversation_id): Path<String>,
    auth_context: Option<Extension<AuthKeyContext>>,
) -> Response {
    let owner_key_id = auth_context
        .as_ref()
        .map(|Extension(context)| context.key_id.as_str())
        .unwrap_or("local");
    if !valid_conversation_id(&conversation_id) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_conversation_id",
            "conversation ID must be 8-128 ASCII letters, digits, '_' or '-'",
        );
    }
    match state
        .chat_store
        .clone()
        .export_conversation_async(owner_key_id.to_owned(), conversation_id.clone())
        .await
    {
        Ok(Some(conversation)) => {
            let mut markdown = format!("# Conversation {}\n\n", conversation.id);
            if let Some(provider) = conversation.provider.as_deref() {
                markdown.push_str(&format!("- Provider: {provider}\n"));
            }
            markdown.push('\n');
            for (index, message) in conversation.messages.iter().enumerate() {
                markdown.push_str(&format!(
                    "## {} — {}\n\n{}\n\n",
                    index + 1,
                    message.role,
                    message.content
                ));
            }
            (
                [(
                    axum::http::header::CONTENT_TYPE,
                    "text/markdown; charset=utf-8",
                )],
                markdown,
            )
                .into_response()
        }
        Ok(None) => api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "conversation_not_found",
            "conversation does not exist",
        ),
        Err(_error) => {
            tracing::error!(conversation_id = %conversation_id, "conversation Markdown export failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "conversation could not be exported safely",
            )
        }
    }
}

#[cfg(test)]
fn export_conversation_markdown_response(
    memory: &UnifiedMemory,
    conversation_id: &str,
) -> Response {
    export_conversation_markdown_response_for_owner(memory, "local", conversation_id)
}

#[cfg(test)]
fn export_conversation_markdown_response_for_owner(
    memory: &UnifiedMemory,
    owner_key_id: &str,
    conversation_id: &str,
) -> Response {
    if !valid_conversation_id(conversation_id) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_conversation_id",
            "conversation ID must be 8-128 ASCII letters, digits, '_' or '-'",
        );
    }
    match memory.export_conversation_for_owner(owner_key_id, conversation_id) {
        Ok(Some(conversation)) => {
            let mut markdown = format!("# Conversation {}\n\n", conversation.id);
            if let Some(provider) = conversation.provider.as_deref() {
                markdown.push_str(&format!("- Provider: {provider}\n"));
            }
            markdown.push('\n');
            for (index, message) in conversation.messages.iter().enumerate() {
                markdown.push_str(&format!(
                    "## {} — {}\n\n{}\n\n",
                    index + 1,
                    message.role,
                    message.content
                ));
            }
            (
                [(
                    axum::http::header::CONTENT_TYPE,
                    "text/markdown; charset=utf-8",
                )],
                markdown,
            )
                .into_response()
        }
        Ok(None) => api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "conversation_not_found",
            "conversation does not exist",
        ),
        Err(_error) => {
            tracing::error!(conversation_id = %conversation_id, "conversation Markdown export failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "conversation could not be exported safely",
            )
        }
    }
}

async fn delete_conversation(
    State(state): State<Arc<AppState>>,
    Path(conversation_id): Path<String>,
    auth_context: Option<Extension<AuthKeyContext>>,
) -> Response {
    let owner_key_id = auth_context
        .as_ref()
        .map(|Extension(context)| context.key_id.as_str())
        .unwrap_or("local");
    if !valid_conversation_id(&conversation_id) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_conversation_id",
            "conversation ID must be 8-128 ASCII letters, digits, '_' or '-'",
        );
    }
    match state
        .chat_store
        .clone()
        .delete_conversation_async(owner_key_id.to_owned(), conversation_id.clone())
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "conversation_not_found",
            "conversation does not exist",
        ),
        Err(_error) => {
            tracing::error!(conversation_id = %conversation_id, "conversation deletion failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "conversation could not be deleted durably",
            )
        }
    }
}

/// Conversation IDs are echoed into response IDs and tab affinity. Restrict
/// them to bounded ASCII so formatting and byte slicing cannot panic on a
/// malicious multibyte header value.
fn conversation_context_read_error(conversation_id: Option<&str>) -> Response {
    tracing::error!(conversation_id = ?conversation_id, "conversation context read failed");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "memory_read_failed",
        "conversation history could not be read safely",
    )
}

#[cfg(test)]
fn read_conversation_context(
    memory: &UnifiedMemory,
    conversation_id: Option<&str>,
    messages: &[ChatMessage],
) -> anyhow::Result<(String, Vec<ChatMessage>, bool)> {
    memory.build_context_for_owner_with_history("local", conversation_id, messages)
}

async fn read_conversation_context_with_transcript_for_owner(
    memory: Arc<dyn ChatConversationStore>,
    owner_key_id: String,
    conversation_id: Option<String>,
    messages: Vec<ChatMessage>,
    token_budget: usize,
) -> anyhow::Result<memory::ContextSnapshot> {
    memory
        .build_context_snapshot_async(owner_key_id, conversation_id, messages, token_budget)
        .await
}

fn budget_personal_memory_items(
    items: Vec<memory::LongTermMemoryItem>,
    token_budget: usize,
) -> (Vec<memory_egress::PersonalMemoryItem>, usize) {
    let mut used = 0usize;
    let mut selected = Vec::new();
    // Retrieval is capped at 20 items. Re-render the bounded candidate set
    // so the estimator accounts for the exact envelope and escaped fields.
    for item in items {
        selected.push(memory_egress::PersonalMemoryItem {
            id: item.id,
            content: format!("{}: {}", item.memory_key, item.value),
        });
        let rendered = memory_egress::render_personal_memory(&selected);
        let cost = context::estimate_message_tokens(&rendered);
        if cost <= token_budget {
            used = cost;
        } else {
            selected.pop();
        }
    }
    (selected, used)
}

async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    auth_context: Option<Extension<AuthKeyContext>>,
    body: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> Response {
    chat_handler::run(state, headers, auth_context, body).await
}

fn unavailable_provider_response(
    _last_upstream_error: Option<&str>,
    retry_after_secs: Option<u64>,
    pool_trail: Option<&str>,
    reference: Option<&str>,
) -> Response {
    // Name every provider that held a permit for this request, with its
    // terminal stage and reason, so clients and operators can see the
    // failover path. Provider names are configuration, never credentials
    // or account data; stage/reason use only fixed safe categories.
    let mut message = "all configured providers failed; check provider session status".to_owned();
    if let Some(trail) = pool_trail {
        message =
            format!("all configured providers failed ({trail}); check provider session status");
    }
    if let Some(reference) = reference {
        message = format!("{message} [ref {reference}]");
    }
    // Pool exhaustion with a known recovery horizon is rate limiting, not a
    // backend failure: 429 makes OpenAI-compatible clients honor the
    // Retry-After hint (their 5xx path has no retry-after extraction), so a
    // retry lands after the cooldown instead of hot-looping against it.
    // Without a recovery horizon (login-gated), keep the 502: waiting cannot
    // help and must not be invited.
    let status = if retry_after_secs.is_some() {
        axum::http::StatusCode::TOO_MANY_REQUESTS
    } else {
        axum::http::StatusCode::BAD_GATEWAY
    };
    let mut response = api_error(status, "provider_error", "provider_unavailable", &message);
    // Tell OpenAI-compatible clients when to come back instead of letting
    // them hot-loop. The value is advisory: the earliest pool cooldown
    // observed at failure time, so a retry then has the best chance of
    // admission. No header means waiting cannot help (login required).
    if let Some(secs) = retry_after_secs {
        if let Ok(value) = axum::http::HeaderValue::from_str(&secs.min(600).to_string()) {
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, value);
        }
    }
    response
}

#[cfg(test)]
mod provider_failure_redaction_tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn exhausted_provider_response_does_not_echo_upstream_details() {
        let raw_upstream_error = "cookie=session-secret; Authorization: Bearer sensitive-token";
        // The public response must never serialize an arbitrary upstream
        // error, even if it resembles a credential or cookie.
        let response = unavailable_provider_response(Some(raw_upstream_error), None, None, None);
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"]["code"], "provider_unavailable");
        assert_eq!(
            json["error"]["message"],
            "all configured providers failed; check provider session status"
        );
        assert!(!String::from_utf8_lossy(&body).contains("session-secret"));
        assert!(!String::from_utf8_lossy(&body).contains("sensitive-token"));
    }
}

#[cfg(test)]
mod api_contract_tests {
    use super::*;

    #[test]
    fn rejects_empty_model_and_messages() {
        let empty_model: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "  ",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap();
        assert_eq!(
            validate_chat_req(&empty_model).unwrap_err().0,
            "model_required"
        );

        let empty_messages: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": []
        }))
        .unwrap();
        assert_eq!(
            validate_chat_req(&empty_messages).unwrap_err().0,
            "messages_required"
        );
    }

    #[test]
    fn rejects_unsupported_roles_and_temperature() {
        let invalid_role: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [{"role": "function", "content": "hello"}]
        }))
        .unwrap();
        assert_eq!(
            validate_chat_req(&invalid_role).unwrap_err().0,
            "invalid_message_role"
        );

        let temperature: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.2
        }))
        .unwrap();
        assert_eq!(
            validate_chat_req(&temperature).unwrap_err().0,
            "unsupported_parameter"
        );
    }

    #[test]
    fn rejects_excessive_message_count_and_content_size() {
        let too_many: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": (0..257).map(|_| serde_json::json!({"role":"user","content":"x"})).collect::<Vec<_>>()
        })).unwrap();
        assert_eq!(
            validate_chat_req(&too_many).unwrap_err().0,
            "too_many_messages"
        );

        let too_large: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [{"role":"user","content":"x".repeat(128 * 1024 + 1)}]
        }))
        .unwrap();
        assert_eq!(
            validate_chat_req(&too_large).unwrap_err().0,
            "message_too_large"
        );
    }

    #[test]
    fn oversized_history_message_is_accepted_when_the_newest_fits() {
        // OpenCode compaction resends the whole history (#1928); an old turn
        // over 128 KiB is cut by the memory budget, not pasted.
        let req: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [
                {"role":"system","content":"be concise"},
                {"role":"user","content":"x".repeat(200 * 1024)},
                {"role":"assistant","content":"ok"},
                {"role":"user","content":"Summarize the conversation."}
            ]
        }))
        .unwrap();
        assert!(validate_chat_req(&req).is_ok());
        let newest_too_large: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [
                {"role":"user","content":"short"},
                {"role":"user","content":"x".repeat(128 * 1024 + 1)}
            ]
        }))
        .unwrap();
        assert_eq!(
            validate_chat_req(&newest_too_large).unwrap_err().0,
            "message_too_large"
        );
    }

    #[test]
    fn rejects_total_content_over_limit_even_when_each_message_is_valid() {
        let req: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [
                {"role":"user","content":"x".repeat(100 * 1024)},
                {"role":"assistant","content":"y".repeat(100 * 1024)},
                {"role":"user","content":"z".repeat(100 * 1024)},
                {"role":"assistant","content":"w".repeat(100 * 1024)},
                {"role":"user","content":"q".repeat(100 * 1024)},
                {"role":"assistant","content":"r".repeat(100 * 1024)}
            ]
        }))
        .unwrap();
        assert_eq!(
            validate_chat_req(&req).unwrap_err().0,
            "request_content_too_large"
        );
    }

    #[test]
    fn accepts_supported_roles_and_no_unsupported_parameters() {
        let req: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [
                {"role": "system", "content": "be concise"},
                {"role": "developer", "content": "follow policy"},
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
                {"role": "tool", "content": "result"}
            ]
        }))
        .unwrap();
        assert!(validate_chat_req(&req).is_ok());
    }

    #[test]
    fn accepts_minimal_openai_chat_request() {
        let parsed: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .expect("minimal request should deserialize");
        assert_eq!(parsed.model, "auto");
        assert_eq!(parsed.messages.len(), 1);
        assert!(!parsed.stream);
        assert!(parsed.temperature.is_none());
    }

    #[test]
    fn accepts_the_parameters_every_standard_client_sends() {
        // Captured from an unmodified OpenCode 2.5 (#1999).
        let parse = |extra: serde_json::Value| {
            let mut body = serde_json::json!({
                "model": "auto",
                "messages": [{"role": "user", "content": "hello"}],
                "stream": true
            });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<ChatReq>(body).unwrap()
        };
        let req = parse(serde_json::json!({
            "stream_options": {"include_usage": true}, "max_completion_tokens": 4096
        }));
        assert!(validate_chat_req(&req).is_ok());
        assert!(req.include_usage());
        assert_eq!(req.ignored_parameters(), vec!["max_completion_tokens"]);
        assert!(!parse(serde_json::json!({})).include_usage());

        for (extra, code) in [
            (
                serde_json::json!({"stream": false, "stream_options": {"include_usage": true}}),
                "invalid_stream_options",
            ),
            (serde_json::json!({"max_tokens": 0}), "invalid_max_tokens"),
        ] {
            assert_eq!(validate_chat_req(&parse(extra)).unwrap_err().0, code);
        }
    }

    #[test]
    fn explicitly_rejects_unsupported_stream_options() {
        let req = serde_json::from_value::<ChatReq>(serde_json::json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true,
            "stream_options": {"include_obfuscation": true}
        }))
        .expect("stream_options is validated after parsing");
        let error = validate_chat_req(&req).unwrap_err();
        assert_eq!(error.0, "unsupported_parameter");
        assert!(error.1.contains("stream_options"));
    }

    #[test]
    fn reports_unknown_request_fields_as_unsupported_parameters() {
        let req = serde_json::from_value::<ChatReq>(serde_json::json!({
            "model": "auto",
            "messages": [{"role": "user", "content": "hello"}],
            "logit_bias": {},
            "top_p": 0.5
        }))
        .expect("unknown parameters should be captured for validation");
        let error = validate_chat_req(&req).unwrap_err();
        assert_eq!(error.0, "unsupported_parameter");
        // `tools` is supported since #1980; other unknown fields still fail.
        assert!(error.1.contains("logit_bias"));
        assert!(error.1.contains("top_p"));
    }

    #[test]
    fn structured_api_errors_have_openai_error_envelope() {
        let response = api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "model_not_found",
            "model does not exist",
        );
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn rejects_malformed_messages_before_provider_execution() {
        let missing_messages = serde_json::from_value::<ChatReq>(serde_json::json!({
            "model": "auto"
        }));
        assert!(missing_messages.is_err());

        let missing_model = serde_json::from_value::<ChatReq>(serde_json::json!({
            "messages": [{"role": "user", "content": "hello"}]
        }));
        assert!(missing_model.is_err());
    }
}

#[cfg(test)]
mod conversation_id_tests {
    use super::*;

    #[test]
    fn accepts_generated_uuid_and_safe_ids() {
        assert!(valid_conversation_id(
            "8c1d8e2a-1e2a-4f7c-93f8-84c5c39a8b12"
        ));
        assert!(valid_conversation_id("conversation_123"));
    }

    #[test]
    fn rejects_short_unicode_and_unsafe_ids() {
        assert!(!valid_conversation_id("short"));
        assert!(!valid_conversation_id("conversation-é"));
        assert!(!valid_conversation_id("conversation/123"));
        assert!(!valid_conversation_id(&"a".repeat(129)));
    }
}

#[cfg(test)]
mod http_api_regression_tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use std::{path::PathBuf, sync::Arc};
    use tower::ServiceExt;

    async fn export_endpoint(
        State(memory): State<Arc<UnifiedMemory>>,
        Path(conversation_id): Path<String>,
    ) -> Response {
        export_conversation_response(&memory, &conversation_id)
    }

    async fn export_markdown_endpoint(
        State(memory): State<Arc<UnifiedMemory>>,
        Path(conversation_id): Path<String>,
    ) -> Response {
        export_conversation_markdown_response(&memory, &conversation_id)
    }

    async fn list_endpoint(
        State(memory): State<Arc<UnifiedMemory>>,
        Query(query): Query<ConversationListQuery>,
    ) -> Response {
        let limit = query.limit.unwrap_or(50).clamp(1, 100);
        let offset = query.offset.unwrap_or(0);
        match memory
            .clone()
            .list_conversations_async("local".to_owned(), limit, offset)
            .await
        {
            Ok(conversations) => Json(serde_json::json!({
                "data": conversations,
                "limit": limit,
                "offset": offset,
            }))
            .into_response(),
            Err(_) => api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "memory_persistence_failed",
                "conversations could not be listed safely",
            ),
        }
    }

    async fn delete_endpoint(
        State(memory): State<Arc<UnifiedMemory>>,
        Path(conversation_id): Path<String>,
    ) -> Response {
        delete_conversation_response(&memory, &conversation_id)
    }

    fn test_db(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "chat-gateway-http-{label}-{}.sqlite3",
            uuid::Uuid::new_v4()
        ))
    }

    fn app(memory: Arc<UnifiedMemory>) -> Router {
        Router::new()
            .route(
                "/ready",
                get(|| async { api::health::readiness_response(1, true, 0) }),
            )
            .route("/v1/conversations", get(list_endpoint))
            .route(
                "/v1/conversations/:conversation_id/export.md",
                get(export_markdown_endpoint),
            )
            .route(
                "/v1/conversations/:conversation_id",
                get(export_endpoint).delete(delete_endpoint),
            )
            .with_state(memory)
            .layer(DefaultBodyLimit::max(1024 * 1024))
            .layer(middleware::from_fn(attach_request_id))
    }

    fn real_chat_app() -> Router {
        let (router, _) =
            super::real_chat_router_scripted_backend_tests::fixture(&["chatgpt"], vec![], None);
        router.layer(middleware::from_fn(attach_request_id))
    }

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn http_conversation_list_returns_paged_metadata_without_messages() {
        let memory = Arc::new(UnifiedMemory::new(8000));
        for (id, text) in [("list_http_a", "alpha"), ("list_http_b", "bravo")] {
            memory
                .store_turn(
                    id.to_owned(),
                    vec![ChatMessage {
                        role: "user".into(),
                        content: text.into(),
                    }],
                    ChatMessage {
                        role: "assistant".into(),
                        content: "answer".into(),
                    },
                    "chatgpt".into(),
                    "tab".into(),
                )
                .unwrap();
        }
        let response = app(memory)
            .oneshot(
                Request::builder()
                    .uri("/v1/conversations?limit=1&offset=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["limit"], 1);
        assert_eq!(body["offset"], 1);
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
        assert_eq!(body["data"][0]["id"], "list_http_b");
        assert_eq!(body["data"][0]["message_count"], 2);
        assert!(body["data"][0].get("messages").is_none());
    }

    #[tokio::test]
    async fn http_markdown_export_returns_markdown_content_type_and_messages() {
        let memory = Arc::new(UnifiedMemory::new(8000));
        memory
            .store_turn(
                "conversation_md_export".into(),
                vec![ChatMessage {
                    role: "user".into(),
                    content: "hello markdown".into(),
                }],
                ChatMessage {
                    role: "assistant".into(),
                    content: "answer".into(),
                },
                "chatgpt".into(),
                "tab".into(),
            )
            .unwrap();
        let response = app(memory)
            .oneshot(
                Request::builder()
                    .uri("/v1/conversations/conversation_md_export/export.md")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "text/markdown; charset=utf-8"
        );
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(body.contains("# Conversation conversation_md_export"));
        assert!(body.contains("hello markdown"));
        assert!(body.contains("## 2 — assistant"));
    }

    #[tokio::test]
    async fn http_memory_read_failure_returns_structured_error_without_provider_call() {
        let memory = Arc::new(UnifiedMemory::new(8000));
        memory.drop_conversations_table_for_test().unwrap();
        let (app, _, backend) = super::real_chat_router_scripted_backend_tests::fixture_with_memory(
            &["chatgpt"],
            vec![],
            None,
            memory,
        );
        let app = app.layer(middleware::from_fn(attach_request_id));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .header("X-Conversation-Id", "conversation_123")
                    .body(Body::from(
                        r#"{"model":"auto","messages":[{"role":"user","content":"hello"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.headers().contains_key("x-request-id"));
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "memory_read_failed");
        assert!(backend.observed_requests().await.is_empty());
    }

    #[tokio::test]
    async fn http_readiness_and_request_id_contract() {
        let memory = Arc::new(UnifiedMemory::new(8000));
        let response = app(memory)
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let request_id = response
            .headers()
            .get("x-request-id")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(uuid::Uuid::parse_str(request_id).is_ok());
        assert_eq!(json_body(response).await["status"], "ready");

        let response = app(Arc::new(UnifiedMemory::new(8000)))
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .header("host", "127.0.0.1:8080")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.headers().contains_key("x-request-id"));
    }

    #[tokio::test]
    async fn http_chat_validation_returns_structured_openai_errors_without_provider_access() {
        let response = real_chat_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model":"auto","messages":[{"role":"user","content":"hi"}],"logit_bias":{}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().contains_key("x-request-id"));
        let body = json_body(response).await;
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["code"], "unsupported_parameter");

        let response = real_chat_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .body(Body::from("{ malformed"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_body(response).await["error"]["code"], "invalid_json");
    }

    #[tokio::test]
    async fn http_chat_refuses_non_text_parts_before_json_or_sse_provider_dispatch() {
        let cases = [
            (
                serde_json::json!({
                    "type": "image_url",
                    "image_url": {"url": "https://private.example/secret-image.png"}
                }),
                "image_url",
            ),
            (
                serde_json::json!({
                    "type": "file",
                    "file": {"filename": "private-notes.txt", "file_data": "PRIVATE_ATTACHMENT"}
                }),
                "file",
            ),
            (
                serde_json::json!({
                    "type": "input_audio",
                    "input_audio": {"data": "PRIVATE_AUDIO", "format": "wav"}
                }),
                "input_audio",
            ),
            (
                serde_json::json!({"type": "future_binary_part", "payload": "PRIVATE_PAYLOAD"}),
                "future_binary_part",
            ),
        ];

        // The same request boundary must reject attachments before provider
        // dispatch for both OpenAI JSON and SSE clients. Put the part in a
        // later message and after a valid text part to verify exact indexing.
        for stream in [false, true] {
            for (part, part_type) in &cases {
                let (app, _, backend) =
                    super::real_chat_router_scripted_backend_tests::fixture_with_memory(
                        &["chatgpt"],
                        vec![],
                        None,
                        Arc::new(UnifiedMemory::new(8000)),
                    );
                let payload = serde_json::json!({
                    "model": "auto",
                    "stream": stream,
                    "messages": [
                        {"role": "user", "content": "prior context"},
                        {"role": "user", "content": [
                            {"type": "text", "text": "latest request"},
                            part
                        ]}
                    ]
                });
                let response = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/v1/chat/completions")
                            .header("content-type", "application/json")
                            .body(Body::from(payload.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();

                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                let body = json_body(response).await;
                assert_eq!(body["error"]["type"], "invalid_request_error");
                assert_eq!(body["error"]["code"], "invalid_json");
                let message = body["error"]["message"].as_str().unwrap();
                assert!(
                    message.contains("messages[1].content[1]"),
                    "missing exact content-part index: {message}"
                );
                assert!(
                    message.contains(part_type),
                    "missing refused part type {part_type}: {message}"
                );
                let serialized = body.to_string();
                assert!(!serialized.contains("private.example"));
                assert!(!serialized.contains("PRIVATE_ATTACHMENT"));
                assert!(!serialized.contains("PRIVATE_AUDIO"));
                assert!(!serialized.contains("PRIVATE_PAYLOAD"));
                assert!(
                    backend.observed_requests().await.is_empty(),
                    "invalid attachment request reached provider dispatch"
                );
            }
        }
    }

    #[tokio::test]
    async fn oversized_chat_body_keeps_structured_error_and_request_id() {
        let oversized = "x".repeat(1024 * 1024 + 1);
        let response = real_chat_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .body(Body::from(oversized))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(response.headers().contains_key("x-request-id"));
        let body = json_body(response).await;
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["code"], "request_too_large");
        assert_eq!(
            body["error"]["message"],
            "request body exceeds the 1 MiB limit"
        );
    }

    #[tokio::test]
    async fn http_export_returns_complete_conversation_and_missing_is_not_found() {
        let memory = Arc::new(UnifiedMemory::new(8000));
        memory
            .store_turn(
                "conversation_export_1".into(),
                vec![ChatMessage {
                    role: "user".into(),
                    content: "export prompt".into(),
                }],
                ChatMessage {
                    role: "assistant".into(),
                    content: "export answer".into(),
                },
                "chatgpt".into(),
                "tab-export".into(),
            )
            .unwrap();

        let response = app(memory.clone())
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/conversations/conversation_export_1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("x-request-id"));
        let body = json_body(response).await;
        assert_eq!(body["id"], "conversation_export_1");
        assert_eq!(body["provider"], "chatgpt");
        assert!(body.get("tab_id").is_none());
        assert_eq!(body["messages"][0]["content"], "export prompt");
        assert_eq!(body["messages"][1]["content"], "export answer");

        let missing = app(memory)
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/conversations/conversation_export_missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body = json_body(missing).await;
        assert_eq!(body["error"]["code"], "conversation_not_found");
    }

    #[tokio::test]
    async fn http_delete_is_durable_across_database_restart() {
        let path = test_db("delete");
        let memory = Arc::new(UnifiedMemory::open_path_for_test(&path, None, 8000).unwrap());
        memory
            .store_turn(
                "conversation_http_1".into(),
                vec![ChatMessage {
                    role: "user".into(),
                    content: "private prompt".into(),
                }],
                ChatMessage {
                    role: "assistant".into(),
                    content: "private answer".into(),
                },
                "chatgpt".into(),
                "tab-http".into(),
            )
            .unwrap();
        let response = app(memory.clone())
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v1/conversations/conversation_http_1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(response.headers().contains_key("x-request-id"));
        drop(memory);

        let restored = UnifiedMemory::open_path_for_test(&path, None, 8000).unwrap();
        assert!(!restored.has_history("conversation_http_1").unwrap());
        drop(restored);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite3-journal"));
    }

    #[tokio::test]
    async fn http_delete_rejects_invalid_and_missing_conversation_ids() {
        let memory = Arc::new(UnifiedMemory::new(8000));
        let response = app(memory.clone())
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v1/conversations/short")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_body(response).await["error"]["code"],
            "invalid_conversation_id"
        );

        let response = app(memory)
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v1/conversations/conversation_missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            json_body(response).await["error"]["code"],
            "conversation_not_found"
        );
    }
}

#[cfg(all(test, unix))]
#[path = "main_tests/upgrade_cutover_tests.rs"]
mod upgrade_cutover_tests;

#[cfg(test)]
#[path = "main_tests/login_security_middleware_http_tests.rs"]
mod login_security_middleware_http_tests;

#[cfg(test)]
mod api_key_auth_tests {
    use super::*;
    use crate::config::{ApiKeyConfig, AuthConfig};

    fn auth(scopes: &[&str]) -> AuthConfig {
        AuthConfig {
            keys: vec![ApiKeyConfig {
                name: "test-client".into(),
                secret_hash: hash_api_key("test-secret"),
                scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
                provider_allowlist: Some(vec!["chatgpt".into()]),
                tool_allowlist: None,
            }],
        }
    }

    #[test]
    fn authenticated_owner_id_is_stable_and_does_not_expose_the_secret() {
        let context = authorize_api_request(
            &auth(&["chat"]),
            Some("Bearer test-secret"),
            "/v1/models",
            &axum::http::Method::GET,
        )
        .unwrap()
        .unwrap();
        assert_eq!(context.key_id, "key:test-client");
        assert!(!context.key_id.contains("test-secret"));
    }

    #[test]
    fn authentication_is_optional_only_when_no_keys_are_configured() {
        assert!(authorize_api_request(
            &AuthConfig::default(),
            None,
            "/v1/models",
            &axum::http::Method::GET
        )
        .is_ok());
        assert!(authorize_api_request(
            &AuthConfig::default(),
            None,
            "/health",
            &axum::http::Method::GET
        )
        .is_ok());
        assert_eq!(
            authorize_api_request(
                &auth(&["chat"]),
                None,
                "/v1/models",
                &axum::http::Method::GET
            ),
            Err(AuthFailure::MissingOrInvalid)
        );
    }

    #[test]
    fn bearer_secret_is_verified_by_hash_and_scope() {
        let config = auth(&["chat"]);
        assert_eq!(
            authorize_api_request(
                &config,
                Some("Bearer wrong"),
                "/v1/models",
                &axum::http::Method::GET
            ),
            Err(AuthFailure::MissingOrInvalid)
        );
        assert!(authorize_api_request(
            &config,
            Some("Bearer test-secret"),
            "/v1/models",
            &axum::http::Method::GET
        )
        .is_ok());
        let context = authorize_api_request(
            &config,
            Some("Bearer test-secret"),
            "/v1/models",
            &axum::http::Method::GET,
        )
        .unwrap()
        .unwrap();
        assert_eq!(context.provider_allowlist, Some(vec!["chatgpt".to_owned()]));
        assert_eq!(
            authorize_api_request(
                &config,
                Some("Bearer test-secret"),
                "/login/api/status",
                &axum::http::Method::GET
            ),
            Err(AuthFailure::InsufficientScope)
        );
        assert_eq!(
            authorize_api_request(
                &config,
                Some("Bearer test-secret"),
                "/v1/conversations/conversation_1",
                &axum::http::Method::DELETE
            ),
            Err(AuthFailure::InsufficientScope)
        );
        assert_eq!(
            authorize_api_request(
                &config,
                Some("Bearer test-secret"),
                "/v1/conversations/conversation_1",
                &axum::http::Method::GET
            ),
            Err(AuthFailure::InsufficientScope)
        );
        assert_eq!(
            authorize_api_request(
                &config,
                Some("Bearer test-secret"),
                "/v1/conversations",
                &axum::http::Method::GET
            ),
            Err(AuthFailure::InsufficientScope)
        );
        assert_eq!(
            authorize_api_request(
                &config,
                Some("Bearer test-secret"),
                "/v1/admin/memory-egress-policy",
                &axum::http::Method::GET
            ),
            Err(AuthFailure::InsufficientScope)
        );
    }

    #[test]
    fn audit_scope_reads_every_record_and_changes_nothing() {
        use axum::http::Method;
        let allowed = |path: &str, method: Method| {
            authorize_api_request(
                &auth(&["chat", "audit"]),
                Some("Bearer test-secret"),
                path,
                &method,
            )
        };
        for path in [
            "/metrics",
            "/v1/admin/scorecard",
            "/v1/audit/requests",
            "/v1/audit/requests/r-1",
            "/v1/audit/findings",
            "/v1/audit/findings/f-1",
            "/v1/audit/ledger/s-1",
        ] {
            let context = allowed(path, Method::GET).unwrap().unwrap();
            assert!(!context.admin, "{path}: secrets stay masked");
            for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
                assert_eq!(
                    allowed(path, method),
                    Err(AuthFailure::InsufficientScope),
                    "{path}"
                );
            }
        }
        for path in [
            "/login/api/status",
            "/relay/pairing",
            "/v1/admin/provider-status",
            "/v1/admin/providers/chatgpt/reset",
            "/v1/admin/memory-egress-policy",
            "/v1/memory/items",
            "/v1/conversations",
        ] {
            for method in [Method::GET, Method::POST] {
                assert_eq!(
                    allowed(path, method),
                    Err(AuthFailure::InsufficientScope),
                    "{path}"
                );
            }
        }
        // The scope does not include sending requests, and chat does not
        // include reading records.
        for (scope, path) in [("audit", "/v1/models"), ("chat", "/v1/audit/requests")] {
            assert_eq!(
                authorize_api_request(
                    &auth(&[scope]),
                    Some("Bearer test-secret"),
                    path,
                    &Method::GET
                ),
                Err(AuthFailure::InsufficientScope)
            );
        }
    }

    #[test]
    fn operator_reset_route_requires_admin_scope() {
        let path = "/v1/admin/providers/chatgpt/reset";
        assert_eq!(
            authorize_api_request(
                &auth(&["chat"]),
                Some("Bearer test-secret"),
                path,
                &axum::http::Method::POST,
            ),
            Err(AuthFailure::InsufficientScope)
        );
        assert!(authorize_api_request(
            &auth(&["admin"]),
            Some("Bearer test-secret"),
            path,
            &axum::http::Method::POST,
        )
        .is_ok());
    }

    #[test]
    fn admin_key_can_access_admin_routes_and_health_needs_no_key() {
        let config = auth(&["admin"]);
        assert!(authorize_api_request(
            &config,
            Some("Bearer test-secret"),
            "/login/api/status",
            &axum::http::Method::GET
        )
        .is_ok());
        assert!(authorize_api_request(
            &config,
            Some("Bearer test-secret"),
            "/v1/conversations/conversation_1",
            &axum::http::Method::GET
        )
        .is_ok());
        assert!(authorize_api_request(
            &config,
            Some("Bearer test-secret"),
            "/v1/conversations",
            &axum::http::Method::GET
        )
        .is_ok());
        assert!(authorize_api_request(
            &config,
            Some("Bearer test-secret"),
            "/v1/admin/memory-egress-policy",
            &axum::http::Method::GET
        )
        .is_ok());
        assert!(authorize_api_request(
            &config,
            Some("Bearer test-secret"),
            "/v1/conversations/conversation_1",
            &axum::http::Method::DELETE
        )
        .is_ok());
        assert!(authorize_api_request(&config, None, "/health", &axum::http::Method::GET).is_ok());
    }

    #[tokio::test]
    async fn http_middleware_rejects_missing_keys_and_enforces_admin_scope() {
        use tower::ServiceExt;

        let app = Router::new()
            .route("/v1/models", get(|| async { StatusCode::OK }))
            .route("/login/api/status", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn_with_state(
                auth(&["chat"]),
                authenticate_api_key,
            ));

        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let chat = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/models")
                    .header(axum::http::header::AUTHORIZATION, "Bearer test-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(chat.status(), StatusCode::OK);

        let admin = app
            .oneshot(
                Request::builder()
                    .uri("/login/api/status")
                    .header(axum::http::header::AUTHORIZATION, "Bearer test-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(admin.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn bearer_scheme_is_case_insensitive_but_token_format_is_strict() {
        let config = auth(&["chat"]);
        assert!(authorize_api_request(
            &config,
            Some("bearer test-secret"),
            "/v1/models",
            &axum::http::Method::GET
        )
        .is_ok());
        assert_eq!(
            authorize_api_request(
                &config,
                Some("Bearer test-secret extra"),
                "/v1/models",
                &axum::http::Method::GET
            ),
            Err(AuthFailure::MissingOrInvalid)
        );
    }
}

#[cfg(test)]
mod provider_thread_sync_marker_tests {
    use super::transcript_marker;
    use crate::memory::ChatMessage;

    #[test]
    fn transcript_fingerprint_is_stable_and_changes_when_history_changes() {
        let first = vec![ChatMessage {
            role: "user".to_owned(),
            content: "first question".to_owned(),
        }];
        assert_eq!(transcript_marker(&first), transcript_marker(&first));

        let edited = vec![ChatMessage {
            role: "user".to_owned(),
            content: "different question".to_owned(),
        }];
        assert_ne!(transcript_marker(&first), transcript_marker(&edited));

        let extended = vec![
            first[0].clone(),
            ChatMessage {
                role: "assistant".to_owned(),
                content: "answer".to_owned(),
            },
        ];
        assert_ne!(transcript_marker(&first), transcript_marker(&extended));
    }
}

#[cfg(test)]
mod provider_thread_url_tests {
    use super::{is_reopenable_provider_thread_url, valid_provider_thread_url};

    #[test]
    fn provider_thread_urls_require_https_and_provider_owned_hosts() {
        assert!(valid_provider_thread_url(
            "chatgpt",
            "https://chatgpt.com/c/123"
        ));
        assert!(valid_provider_thread_url(
            "claude",
            "https://claude.ai/chat/123"
        ));
        assert!(is_reopenable_provider_thread_url(
            "chatgpt",
            "https://chatgpt.com/c/123"
        ));
        assert!(!is_reopenable_provider_thread_url(
            "chatgpt",
            "https://chatgpt.com/"
        ));
        assert!(!is_reopenable_provider_thread_url(
            "claude",
            "https://claude.ai/"
        ));
        assert!(!valid_provider_thread_url(
            "chatgpt",
            "http://chatgpt.com/c/123"
        ));
        assert!(!valid_provider_thread_url(
            "chatgpt",
            "https://chatgpt.com.attacker.invalid/c/123"
        ));
        assert!(!valid_provider_thread_url(
            "chatgpt",
            "https://attacker.invalid/c/123"
        ));
        assert!(!valid_provider_thread_url(
            "chatgpt",
            "https://user@chatgpt.com/c/123"
        ));
        assert!(!valid_provider_thread_url(
            "unknown",
            "https://chatgpt.com/c/123"
        ));
        assert!(!valid_provider_thread_url(
            "chatgpt",
            "https://chatgpt.com:8443/c/123"
        ));
    }

    #[test]
    fn reopenable_thread_urls_match_the_supported_provider_paths() {
        let supported = [
            ("chatgpt", "https://chatgpt.com/c/123"),
            ("chatgpt", "https://chatgpt.com/c/123/?model=default"),
            ("chatgpt", "https://chatgpt.com/g/g-123/c/thread-456"),
            ("claude", "https://claude.ai/chat/123"),
            ("claude", "https://claude.ai/chat/123?source=sidebar"),
        ];
        for (provider, url) in supported {
            assert!(
                is_reopenable_provider_thread_url(provider, url),
                "expected {provider} thread URL to be reopenable: {url}"
            );
        }

        // Only ChatGPT and Claude have a reviewed URL-resume contract so far.
        // A URL shape alone does not prove a provider can reopen the right thread;
        // all other adapters remain on bounded transcript replay until verified.
        assert!(!is_reopenable_provider_thread_url(
            "metaai",
            "https://meta.ai/c/123"
        ));
    }

    #[test]
    fn reopenable_thread_urls_reject_landing_pages_and_foreign_hosts() {
        let invalid = [
            ("chatgpt", "https://chatgpt.com/"),
            ("claude", "https://claude.ai/"),
            ("gemini", "https://gemini.google.com/"),
            ("grok", "https://grok.com/"),
            ("qwen", "https://chat.qwen.ai/"),
            ("mistral", "https://chat.mistral.ai/"),
            ("perplexity", "https://perplexity.ai/"),
            ("chatgpt", "https://chatgpt.com.attacker.invalid/c/123"),
            ("claude", "https://attacker.invalid/chat/123"),
            ("chatgpt", "https://chatgpt.com/c/"),
            ("chatgpt", "https://chatgpt.com/c/?source=sidebar"),
            ("chatgpt", "https://chatgpt.com/c/#fragment"),
            ("chatgpt", "https://chatgpt.com/c/123/extra"),
            ("chatgpt", "https://chatgpt.com/c/.."),
            ("chatgpt", "https://chatgpt.com/c/%2e%2e"),
            ("chatgpt", "https://chatgpt.com/c/%2fprivate"),
            ("chatgpt", "https://chatgpt.com/c/thread%3Fother"),
            ("chatgpt", "https://chatgpt.com/g/../c/thread-123"),
            ("chatgpt", "https://chatgpt.com/g/g-123/c/%2f"),
            ("claude", "https://claude.ai/chat/.."),
            ("claude", "https://claude.ai/chat/%2e%2e"),
            ("claude", "https://claude.ai/chat/thread%2fother"),
            ("chatgpt", "https://chatgpt.com/g/g-123/c/"),
            ("chatgpt", "https://chatgpt.com/g//c/thread-123"),
            ("chatgpt", "https://chatgpt.com/g/g-123/c/thread-123/extra"),
            ("claude", "https://claude.ai/chat/"),
            ("claude", "https://claude.ai/chat/?source=sidebar"),
            ("claude", "https://claude.ai/chat/123/extra"),
        ];
        for (provider, url) in invalid {
            assert!(
                !is_reopenable_provider_thread_url(provider, url),
                "unexpectedly accepted {provider} thread URL: {url}"
            );
        }
    }
}

#[cfg(test)]
mod initial_stream_chunk_tests {
    use crate::chat_service::usable_initial_stream_chunk;

    #[test]
    fn only_nonempty_content_can_start_a_stream() {
        assert!(usable_initial_stream_chunk("first token", false));
        assert!(!usable_initial_stream_chunk("", false));
        assert!(!usable_initial_stream_chunk("", true));
        assert!(usable_initial_stream_chunk("content marked done", true));
    }
}

#[cfg(test)]
mod legacy_login_relay_flag_tests {
    use super::legacy_login_relay_enabled_from;

    #[test]
    fn legacy_login_relay_is_disabled_by_default() {
        assert!(!legacy_login_relay_enabled_from(None));
        assert!(!legacy_login_relay_enabled_from(Some("")));
        assert!(!legacy_login_relay_enabled_from(Some("false")));
        assert!(!legacy_login_relay_enabled_from(Some("0")));
    }

    #[test]
    fn legacy_login_relay_requires_explicit_truthy_opt_in() {
        assert!(legacy_login_relay_enabled_from(Some("1")));
        assert!(legacy_login_relay_enabled_from(Some("true")));
        assert!(legacy_login_relay_enabled_from(Some(" YES ")));
    }
}

#[cfg(test)]
mod usage_estimate_tests {
    use super::{add_gateway_headers, estimate_tokens};

    #[test]
    fn token_estimate_is_stable_and_handles_empty_text() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
    }

    #[test]
    fn provider_headers_identify_the_actual_route() {
        let mut headers = axum::http::HeaderMap::new();
        add_gateway_headers(&mut headers, "claude", "claude-sonnet");
        assert_eq!(headers["X-Gateway-Provider"], "claude");
        assert_eq!(headers["X-Gateway-Model"], "claude-sonnet");
    }

    #[test]
    fn provider_headers_reject_invalid_header_values() {
        let mut headers = axum::http::HeaderMap::new();
        add_gateway_headers(&mut headers, "claude\r\nX-Injected: yes", "model");
        assert!(!headers.contains_key("X-Gateway-Provider"));
        assert_eq!(headers["X-Gateway-Model"], "model");
    }
}

#[cfg(test)]
mod openai_compatibility_metadata_tests {
    use super::{add_gateway_headers, estimate_tokens};

    #[test]
    fn estimated_token_count_is_nonzero_for_nonempty_unicode_text() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("hello"), 2);
        assert_eq!(estimate_tokens("你好"), 2);
    }

    #[test]
    fn gateway_headers_report_selected_provider_and_model() {
        let mut headers = axum::http::HeaderMap::new();
        add_gateway_headers(&mut headers, "chatgpt", "gpt-4o");
        assert_eq!(headers.get("X-Gateway-Provider").unwrap(), "chatgpt");
        assert_eq!(headers.get("X-Gateway-Model").unwrap(), "gpt-4o");
    }

    #[test]
    fn invalid_gateway_header_values_are_omitted() {
        let mut headers = axum::http::HeaderMap::new();
        add_gateway_headers(&mut headers, "bad\nprovider", "bad\nmodel");
        assert!(!headers.contains_key("X-Gateway-Provider"));
        assert!(!headers.contains_key("X-Gateway-Model"));
    }
}
#[cfg(test)]
mod first_event_tests {
    use super::{first_event, record_attempt_error, FirstEvent};
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn first_event_surfaces_session_expiry_before_any_chunk() {
        let provider = "test-first-event-session-expiry";
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.send(Err(crate::chat_backend::GatewayError::session_expired(
            "session_expired: please sign in",
        )))
        .await
        .unwrap();
        drop(tx);

        let event = first_event(&mut rx, Duration::from_millis(100)).await;
        let FirstEvent::Error(error) = event else {
            panic!("expected first-event error");
        };
        let provider_sessions = crate::provider_state::ProviderSessionRegistry::default();
        let metrics_registry = crate::metrics::MetricsRegistry::default();
        record_attempt_error(
            &provider_sessions,
            &metrics_registry,
            &mut crate::chat_service::AttemptDiagnostics::new(
                uuid::Uuid::new_v4().to_string(),
                provider.to_owned(),
                Instant::now(),
                crate::chat_service::AttemptTransport::Sse,
            ),
            Some(&error),
            0,
            Instant::now(),
            Instant::now(),
        );

        assert_eq!(
            provider_sessions.status(provider).state,
            crate::provider_state::ProviderSessionState::NeedsLogin
        );
        let metrics = metrics_registry.render_with_provider_states(&[]);
        assert!(metrics.contains(&format!(
            "gateway_provider_requests_total{{provider=\"{provider}\",outcome=\"error\"}} 1"
        )));
    }

    #[test]
    fn first_attempt_auth_state_follows_error_kind_not_provider_text() {
        let provider = "test-first-event-typed-provider-failure";
        let registry = crate::provider_state::ProviderSessionRegistry::default();
        let metrics = crate::metrics::MetricsRegistry::default();
        let upstream = crate::chat_backend::GatewayError::provider_failure(
            "session expired; please sign in; cookie=synthetic-secret",
        );
        record_attempt_error(
            &registry,
            &metrics,
            &mut crate::chat_service::AttemptDiagnostics::new(
                uuid::Uuid::new_v4().to_string(),
                provider.to_owned(),
                Instant::now(),
                crate::chat_service::AttemptTransport::Sse,
            ),
            Some(&upstream),
            0,
            Instant::now(),
            Instant::now(),
        );
        assert_eq!(
            registry.status(provider).state,
            crate::provider_state::ProviderSessionState::Degraded,
            "an ordinary typed failure must not force login from untrusted text"
        );

        let untouched = "test-first-event-non-provider-error";
        let caller_error = crate::chat_backend::GatewayError::typed(
            crate::chat_backend::GatewayErrorKind::InvalidRequest,
            "session expired; please sign in",
            false,
        );
        record_attempt_error(
            &registry,
            &metrics,
            &mut crate::chat_service::AttemptDiagnostics::new(
                uuid::Uuid::new_v4().to_string(),
                untouched.to_owned(),
                Instant::now(),
                crate::chat_service::AttemptTransport::Sse,
            ),
            Some(&caller_error),
            0,
            Instant::now(),
            Instant::now(),
        );
        assert_eq!(
            registry.status(untouched).state,
            crate::provider_state::ProviderSessionState::Unknown
        );
    }

    #[tokio::test]
    async fn first_event_distinguishes_closed_and_timed_out_streams() {
        let (tx, mut closed_rx) = tokio::sync::mpsc::channel(1);
        drop(tx);
        assert!(matches!(
            first_event(&mut closed_rx, Duration::from_millis(100)).await,
            FirstEvent::Closed
        ));

        let (_tx, mut idle_rx) = tokio::sync::mpsc::channel(1);
        assert!(matches!(
            first_event(&mut idle_rx, Duration::from_millis(1)).await,
            FirstEvent::Timeout
        ));
    }
}

#[cfg(test)]
mod long_term_memory_retrieval_tests {
    use super::*;

    #[test]
    fn retrieval_honors_zero_limit_and_ranks_confidence_deterministically() {
        let memory = UnifiedMemory::new(8000);
        memory
            .set_long_term_memory_enabled("owner-a", true)
            .unwrap();
        memory
            .save_long_term_memory_item("owner-a", "low", "lower confidence", None, 0.2, None)
            .unwrap();
        memory
            .save_long_term_memory_item("owner-a", "high", "higher confidence", None, 0.9, None)
            .unwrap();

        assert!(memory
            .retrieve_long_term_memory_items("owner-a", 0)
            .unwrap()
            .is_empty());

        let items = memory
            .retrieve_long_term_memory_items("owner-a", 2)
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].memory_key, "high");
        assert_eq!(items[1].memory_key, "low");
    }
}

#[cfg(test)]
mod long_term_memory_export_tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn export_is_versioned_owner_scoped_json_attachment() {
        let memory = UnifiedMemory::new(8000);
        memory
            .set_long_term_memory_enabled("owner-a", true)
            .unwrap();
        memory
            .save_long_term_memory_item("owner-a", "timezone", "America/New_York", None, 0.9, None)
            .unwrap();
        memory
            .set_long_term_memory_enabled("owner-b", true)
            .unwrap();
        memory
            .save_long_term_memory_item("owner-b", "timezone", "Europe/London", None, 1.0, None)
            .unwrap();

        let items = memory.list_long_term_memory_items("owner-a").unwrap();
        let response = memory_api::long_term_memory_export_response(true, items);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"long-term-memory.json\""
        );
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let export: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(export["format_version"], 1);
        assert_eq!(export["enabled"], true);
        assert_eq!(export["data"].as_array().unwrap().len(), 1);
        assert_eq!(export["data"][0]["memory_key"], "timezone");
        assert_eq!(export["data"][0]["value"], "America/New_York");
    }
}

#[cfg(test)]
mod personal_memory_budget_tests {
    use super::*;

    fn item(id: &str, value: &str) -> memory::LongTermMemoryItem {
        memory::LongTermMemoryItem {
            id: id.into(),
            memory_key: "key".into(),
            value: value.into(),
            source_conversation_id: None,
            confidence: 1.0,
            created_at: 1,
            updated_at: 1,
            expires_at: None,
        }
    }

    #[test]
    fn personal_memory_budget_matches_rendered_suffix_and_exact_boundaries() {
        let items = vec![item("id<&\"", "&\"'<>世界"), item("second", "Unicode 🦀")];
        let (all, cost) = budget_personal_memory_items(items.clone(), usize::MAX);
        assert_eq!(all.len(), 2);
        let suffix = memory_egress::render_personal_memory(&all);
        assert_eq!(cost, context::estimate_message_tokens(&suffix));
        assert!(suffix.contains("&amp;&quot;&apos;&lt;&gt;世界"));
        assert!(suffix.contains("id&lt;&amp;&quot;"));
        let (exact, used) = budget_personal_memory_items(items.clone(), cost);
        assert_eq!(exact, all);
        assert_eq!(used, cost);
        let (smaller, used) = budget_personal_memory_items(items, cost - 1);
        assert_eq!(smaller.len(), 1);
        assert_eq!(
            used,
            context::estimate_message_tokens(&memory_egress::render_personal_memory(&smaller))
        );
        let policy = memory_egress::MemoryEgressPolicy::from_allowlist("chatgpt").unwrap();
        let original = "latest user request";
        let mut prompt = original.to_owned();
        policy
            .append_personal_memory_to_prompt("chatgpt", &mut prompt, &all)
            .unwrap();
        assert_eq!(prompt, format!("{original}{suffix}"));
        let mut denied = original.to_owned();
        policy
            .append_personal_memory_to_prompt("claude", &mut denied, &all)
            .unwrap();
        assert_eq!(denied, original);
    }

    #[test]
    fn escaping_expansion_and_framing_are_budgeted_before_selection() {
        let escaped = item("id", &"&\"".repeat(200));
        let (selected, used) = budget_personal_memory_items(vec![escaped], 512);
        assert!(selected.is_empty());
        assert_eq!(used, 0);
        let (selected, used) = budget_personal_memory_items(vec![item("id", "x")], 1);
        assert!(selected.is_empty());
        assert_eq!(used, 0);
    }

    #[test]
    fn personal_memory_selection_never_exceeds_its_reserved_token_budget() {
        let items = vec![
            memory::LongTermMemoryItem {
                id: "small".into(),
                memory_key: "timezone".into(),
                value: "America/New_York".into(),
                source_conversation_id: None,
                confidence: 1.0,
                created_at: 1,
                updated_at: 1,
                expires_at: None,
            },
            memory::LongTermMemoryItem {
                id: "large".into(),
                memory_key: "long-note".into(),
                value: "x".repeat(20_000),
                source_conversation_id: None,
                confidence: 0.9,
                created_at: 1,
                updated_at: 1,
                expires_at: None,
            },
        ];
        let (selected, used) = budget_personal_memory_items(items, 32);
        assert!(used <= 32);
        assert!(selected.iter().all(|item| item.id != "large"));
        let (none, used) = budget_personal_memory_items(
            vec![memory::LongTermMemoryItem {
                id: "small".into(),
                memory_key: "timezone".into(),
                value: "America/New_York".into(),
                source_conversation_id: None,
                confidence: 1.0,
                created_at: 1,
                updated_at: 1,
                expires_at: None,
            }],
            0,
        );
        assert!(none.is_empty());
        assert_eq!(used, 0);
    }
}

#[cfg(test)]
mod gateway_completion_outcome_tests {
    use super::completed_chat_outcome;

    #[test]
    fn gateway_success_requires_stream_and_persistence_success() {
        assert_eq!(completed_chat_outcome(false, false), "success");
        assert_eq!(completed_chat_outcome(true, false), "error");
        assert_eq!(completed_chat_outcome(false, true), "error");
        assert_eq!(completed_chat_outcome(true, true), "error");
    }
}

#[cfg(test)]
#[path = "main_tests/real_chat_router_scripted_backend_tests.rs"]
mod real_chat_router_scripted_backend_tests;

#[cfg(test)]
#[path = "main_tests/hermes_agent_tests.rs"]
mod hermes_agent_tests;

#[cfg(test)]
#[path = "main_tests/provider_diagnose_tests.rs"]
mod provider_diagnose_tests;
