//! Model discovery and provider-availability filtering.
#[cfg(test)]
use crate::config;
use crate::{
    app_state::{AppState, AuthKeyContext, ProviderEligibilityMode},
    config::AppConfig,
};
use axum::{
    extract::{Extension, State},
    response::IntoResponse,
    Json,
};
use std::{collections::HashMap, sync::Arc};

/// Chat accepts `model: "auto"` to route across enabled providers.
const AUTO_MODEL_ID: &str = "auto";
/// Owner reported for gateway routing aliases. Not a provider adapter id.
const GATEWAY_MODEL_OWNER: &str = "chat-gateway";

fn is_gateway_routing_alias(model: &serde_json::Value) -> bool {
    model.get("owned_by").and_then(serde_json::Value::as_str) == Some(GATEWAY_MODEL_OWNER)
}

fn auto_model_entry() -> serde_json::Value {
    serde_json::json!({
        "id": AUTO_MODEL_ID,
        "object": "model",
        "owned_by": GATEWAY_MODEL_OWNER
    })
}

/// Routing can land on any enabled provider, including ones whose tool
/// support is still unverified, so `auto` does not claim a single adapter's
/// evidence.
fn auto_capabilities_json() -> serde_json::Value {
    serde_json::json!({
        "client_tools": "unknown",
        "client_tools_evidence": "auto routes across enabled providers and fails over; client tools depend on the provider that answers",
        "input": ["text"],
        "output": ["text"]
    })
}

fn build_model_list(cfg: &AppConfig, cache: &HashMap<String, Vec<String>>) -> serde_json::Value {
    let enabled = cfg
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .map(|provider| provider.name.as_str())
        .collect::<std::collections::HashSet<_>>();
    let mut data = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // List the routing alias first so clients that pick from /v1/models can
    // choose it. A configured alias named "auto" is the same chat id.
    if !enabled.is_empty() && seen.insert(AUTO_MODEL_ID.to_owned()) {
        data.push(auto_model_entry());
    }

    for provider in cfg.providers.iter().filter(|provider| provider.enabled) {
        for model in &provider.models {
            if seen.insert(model.clone()) {
                data.push(serde_json::json!({
                    "id": model,
                    "object": "model",
                    "owned_by": provider.name
                }));
            }
        }
    }

    for (provider, models) in cache {
        if !enabled.contains(provider.as_str()) {
            continue;
        }
        for model in models {
            if seen.insert(model.clone()) {
                data.push(serde_json::json!({
                    "id": model,
                    "object": "model",
                    "owned_by": provider,
                    "discovered": true
                }));
            }
        }
    }
    serde_json::json!({ "object": "list", "data": data })
}

fn retain_model_owners(model_list: &mut serde_json::Value, available: impl Fn(&str) -> bool) {
    if let Some(models) = model_list
        .get_mut("data")
        .and_then(serde_json::Value::as_array_mut)
    {
        models.retain(|model| {
            // `auto` is owned by the gateway, not by a provider adapter.
            // Availability is decided afterwards from the providers that
            // remain eligible.
            is_gateway_routing_alias(model)
                || model
                    .get("owned_by")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(&available)
        });
    }
}

fn retain_allowed_owners(model_list: &mut serde_json::Value, allowed: &[String]) {
    if let Some(models) = model_list
        .get_mut("data")
        .and_then(serde_json::Value::as_array_mut)
    {
        models.retain(|model| {
            is_gateway_routing_alias(model)
                || model
                    .get("owned_by")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|provider| allowed.iter().any(|item| item == provider))
        });
    }
}

fn routing_alias_usable(
    cfg: &AppConfig,
    allowlist: Option<&[String]>,
    available: impl Fn(&str) -> bool,
) -> bool {
    cfg.providers.iter().any(|provider| {
        provider.enabled
            && available(&provider.name)
            && allowlist
                .map(|allowed| allowed.iter().any(|item| item == &provider.name))
                .unwrap_or(true)
    })
}

fn retain_routing_alias_when_usable(model_list: &mut serde_json::Value, usable: bool) {
    if usable {
        return;
    }
    if let Some(models) = model_list
        .get_mut("data")
        .and_then(serde_json::Value::as_array_mut)
    {
        models.retain(|model| !is_gateway_routing_alias(model));
    }
}

/// State what each model's provider can do, with the evidence for it.
fn add_capabilities(model_list: &mut serde_json::Value, chatgpt_uses_oauth: bool) {
    let Some(models) = model_list
        .get_mut("data")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for model in models {
        if model.get("id").and_then(serde_json::Value::as_str) == Some(AUTO_MODEL_ID)
            && is_gateway_routing_alias(model)
        {
            model["x_gateway_capabilities"] = auto_capabilities_json();
            continue;
        }
        let owner = model.get("owned_by").and_then(serde_json::Value::as_str);
        let by_account = chatgpt_uses_oauth && owner == Some("chatgpt");
        let capabilities = owner.and_then(crate::providers::capabilities_json);
        if let Some(mut capabilities) = capabilities {
            if by_account {
                // The evidence is for the website; it says nothing about
                // the models behind account sign-in.
                capabilities["client_tools"] = "unknown".into();
                capabilities["client_tools_evidence"] =
                    "account sign-in transport: no live evidence yet".into();
            }
            model["x_gateway_capabilities"] = capabilities;
        }
    }
}

pub(crate) async fn models(
    State(state): State<Arc<AppState>>,
    auth_context: Option<Extension<AuthKeyContext>>,
) -> impl IntoResponse {
    let cache = state.models_cache.read().await;
    let mut model_list = build_model_list(&state.cfg, &cache);
    retain_model_owners(&mut model_list, |provider| {
        state.provider_eligible(provider, ProviderEligibilityMode::ReadOnly)
    });
    let allowlist = auth_context
        .as_ref()
        .and_then(|Extension(context)| context.provider_allowlist.as_deref());
    if let Some(allowed) = allowlist {
        retain_allowed_owners(&mut model_list, allowed);
    }
    retain_routing_alias_when_usable(
        &mut model_list,
        routing_alias_usable(&state.cfg, allowlist, |provider| {
            state.provider_eligible(provider, ProviderEligibilityMode::ReadOnly)
        }),
    );
    add_capabilities(
        &mut model_list,
        state
            .cfg
            .provider("chatgpt")
            .is_some_and(|provider| provider.uses_oauth()),
    );
    Json(model_list)
}

#[cfg(test)]
mod model_list_tests {
    use super::*;

    fn provider(name: &str, enabled: bool, models: &[&str]) -> config::ProviderConfig {
        config::ProviderConfig {
            transport: crate::config::ProviderTransport::Browser,
            oauth_model: None,
            name: name.to_owned(),
            enabled,
            priority: 1,
            timeout_seconds: 30,
            completion_idle_ms: 15_000,
            queue_timeout_seconds: 30,
            session_pool_size: 1,
            min_request_interval_ms: 5_000,
            daily_request_cap: 100,
            cap_probe_ceiling: None,
            routing_share: 1,
            failover_after_unconfirmed: false,
            observation: Default::default(),
            max_prompt_chars: None,
            models: models.iter().map(|model| (*model).to_owned()).collect(),
            selectors: config::ProviderSelectorOverrides::default(),
        }
    }

    #[test]
    fn model_list_omits_providers_that_are_not_currently_routable() {
        let mut list = serde_json::json!({
            "object": "list",
            "data": [
                { "id": "chatgpt-model", "owned_by": "chatgpt" },
                { "id": "claude-model", "owned_by": "claude" },
                { "id": "unowned-model" }
            ]
        });
        retain_model_owners(&mut list, |provider| provider == "chatgpt");
        assert_eq!(list["data"].as_array().unwrap().len(), 1);
        assert_eq!(list["data"][0]["id"], "chatgpt-model");
    }

    #[test]
    fn model_list_states_capabilities_by_evidence() {
        let mut list = serde_json::json!({
            "object": "list",
            "data": [
                { "id": "model-a", "owned_by": "chatgpt" },
                { "id": "model-b", "owned_by": "metaai" },
                { "id": "model-c", "owned_by": "not-an-adapter" }
            ]
        });
        add_capabilities(&mut list, false);
        let tools = |index: usize| &list["data"][index]["x_gateway_capabilities"]["client_tools"];
        assert_eq!(tools(0), "supported");
        assert_eq!(tools(1), "unknown");
        assert!(list["data"][2].get("x_gateway_capabilities").is_none());
        // Website evidence does not carry over to account sign-in.
        add_capabilities(&mut list, true);
        assert_eq!(
            list["data"][0]["x_gateway_capabilities"]["client_tools"],
            "unknown"
        );
    }

    #[test]
    fn excludes_configured_and_discovered_models_for_disabled_providers() {
        let cfg = AppConfig {
            server: config::ServerConfig::default(),
            memory: config::MemoryConfig::default(),
            obscura: config::ObscuraConfig::default(),
            auth: config::AuthConfig::default(),
            audit: Default::default(),
            providers: vec![
                provider("chatgpt", true, &["gpt-live"]),
                provider("claude", false, &["claude-disabled"]),
            ],
        };
        let cache = HashMap::from([
            ("chatgpt".to_owned(), vec!["gpt-discovered".to_owned()]),
            ("claude".to_owned(), vec!["claude-cached".to_owned()]),
        ]);

        let value = build_model_list(&cfg, &cache);
        let ids = value["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["auto", "gpt-live", "gpt-discovered"]);
        assert_eq!(value["data"][0]["owned_by"], "chat-gateway");
    }

    #[test]
    fn configured_ids_win_over_duplicate_discovered_ids() {
        let cfg = AppConfig {
            server: config::ServerConfig::default(),
            memory: config::MemoryConfig::default(),
            obscura: config::ObscuraConfig::default(),
            auth: config::AuthConfig::default(),
            audit: Default::default(),
            providers: vec![provider("chatgpt", true, &["gpt-live"])],
        };
        let cache = HashMap::from([(
            "chatgpt".to_owned(),
            vec!["gpt-live".to_owned(), "gpt-extra".to_owned()],
        )]);

        let value = build_model_list(&cfg, &cache);
        let data = value["data"].as_array().unwrap();
        assert_eq!(data.len(), 3);
        assert_eq!(data[0]["id"], "auto");
        assert_eq!(data[1]["owned_by"], "chatgpt");
        assert!(data[1].get("discovered").is_none());
        assert_eq!(data[2]["id"], "gpt-extra");
        assert_eq!(data[2]["discovered"], true);
    }

    #[test]
    fn model_list_includes_auto_first_when_a_provider_is_enabled() {
        let cfg = AppConfig {
            server: config::ServerConfig::default(),
            memory: config::MemoryConfig::default(),
            obscura: config::ObscuraConfig::default(),
            auth: config::AuthConfig::default(),
            audit: Default::default(),
            providers: vec![
                provider("chatgpt", true, &["gpt-live"]),
                provider("claude", false, &["claude-disabled"]),
            ],
        };
        let value = build_model_list(&cfg, &HashMap::new());
        let data = value["data"].as_array().unwrap();
        assert_eq!(data[0]["id"], "auto");
        assert_eq!(data[0]["owned_by"], "chat-gateway");
        assert_eq!(data[0]["object"], "model");
        assert_eq!(data[1]["id"], "gpt-live");
    }

    #[test]
    fn model_list_omits_auto_when_no_provider_is_enabled() {
        let cfg = AppConfig {
            server: config::ServerConfig::default(),
            memory: config::MemoryConfig::default(),
            obscura: config::ObscuraConfig::default(),
            auth: config::AuthConfig::default(),
            audit: Default::default(),
            providers: vec![provider("chatgpt", false, &["gpt-live"])],
        };
        let value = build_model_list(&cfg, &HashMap::new());
        assert!(value["data"].as_array().unwrap().is_empty());
    }

    #[test]
    fn availability_filter_keeps_auto_when_a_provider_owner_remains() {
        let mut list = serde_json::json!({
            "object": "list",
            "data": [
                { "id": "auto", "owned_by": "chat-gateway" },
                { "id": "chatgpt-model", "owned_by": "chatgpt" },
                { "id": "claude-model", "owned_by": "claude" }
            ]
        });
        retain_model_owners(&mut list, |provider| provider == "chatgpt");
        let ids = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["auto", "chatgpt-model"]);
    }

    #[test]
    fn auto_is_dropped_when_no_provider_is_available() {
        let cfg = AppConfig {
            server: config::ServerConfig::default(),
            memory: config::MemoryConfig::default(),
            obscura: config::ObscuraConfig::default(),
            auth: config::AuthConfig::default(),
            audit: Default::default(),
            providers: vec![provider("chatgpt", true, &["gpt-live"])],
        };
        let mut list = build_model_list(&cfg, &HashMap::new());
        retain_model_owners(&mut list, |_| false);
        retain_routing_alias_when_usable(&mut list, routing_alias_usable(&cfg, None, |_| false));
        assert!(list["data"].as_array().unwrap().is_empty());
    }

    #[test]
    fn auto_survives_when_an_available_provider_has_no_listed_models() {
        let cfg = AppConfig {
            server: config::ServerConfig::default(),
            memory: config::MemoryConfig::default(),
            obscura: config::ObscuraConfig::default(),
            auth: config::AuthConfig::default(),
            audit: Default::default(),
            providers: vec![provider("chatgpt", true, &[])],
        };
        let mut list = build_model_list(&cfg, &HashMap::new());
        retain_model_owners(&mut list, |provider| provider == "chatgpt");
        retain_routing_alias_when_usable(
            &mut list,
            routing_alias_usable(&cfg, None, |provider| provider == "chatgpt"),
        );
        let data = list["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "auto");
    }

    #[test]
    fn allowlist_keeps_auto_when_an_allowed_provider_remains() {
        let mut list = serde_json::json!({
            "object": "list",
            "data": [
                { "id": "auto", "owned_by": "chat-gateway" },
                { "id": "chatgpt-model", "owned_by": "chatgpt" },
                { "id": "claude-model", "owned_by": "claude" }
            ]
        });
        retain_allowed_owners(&mut list, &["chatgpt".to_owned()]);
        let ids = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["auto", "chatgpt-model"]);
    }

    #[test]
    fn auto_is_dropped_when_the_allowlist_matches_no_available_provider() {
        let cfg = AppConfig {
            server: config::ServerConfig::default(),
            memory: config::MemoryConfig::default(),
            obscura: config::ObscuraConfig::default(),
            auth: config::AuthConfig::default(),
            audit: Default::default(),
            providers: vec![
                provider("chatgpt", true, &["gpt-live"]),
                provider("claude", true, &["claude-live"]),
            ],
        };
        let allowed = ["claude".to_owned()];
        let mut list = build_model_list(&cfg, &HashMap::new());
        retain_model_owners(&mut list, |provider| provider == "chatgpt");
        retain_allowed_owners(&mut list, &allowed);
        retain_routing_alias_when_usable(
            &mut list,
            routing_alias_usable(&cfg, Some(&allowed), |provider| provider == "chatgpt"),
        );
        assert!(list["data"].as_array().unwrap().is_empty());
    }

    #[test]
    fn auto_capabilities_follow_routing_evidence() {
        let mut list = serde_json::json!({
            "object": "list",
            "data": [
                { "id": "auto", "owned_by": "chat-gateway" },
                { "id": "model-a", "owned_by": "chatgpt" }
            ]
        });
        add_capabilities(&mut list, false);
        let auto = &list["data"][0]["x_gateway_capabilities"];
        assert_eq!(auto["client_tools"], "unknown");
        assert_eq!(
            auto["client_tools_evidence"],
            "auto routes across enabled providers and fails over; client tools depend on the provider that answers"
        );
        assert_eq!(auto["input"], serde_json::json!(["text"]));
        assert_eq!(auto["output"], serde_json::json!(["text"]));
        add_capabilities(&mut list, true);
        assert_eq!(
            list["data"][0]["x_gateway_capabilities"]["client_tools"],
            "unknown"
        );
    }
}
