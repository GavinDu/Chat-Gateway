use crate::chat_backend::multimodal::Modality;
use crate::config::AppConfig;
use crate::memory::{ConversationStore, UnifiedMemory};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

/// Provider priority + failover routing. Explicit model names must resolve;
/// only "auto" opts into routing across all enabled providers.
#[derive(Clone)]
pub struct ProviderRouter {
    cfg: Arc<AppConfig>,
    /// Round-robin offset shared by all clones: each resolution advances the
    /// starting provider so sustained load spreads across the pool instead
    /// of hammering the rank head. Only used when
    /// `server.pool_strategy == "round_robin"`.
    rotation: Arc<AtomicUsize>,
}

/// Retain candidates only when their declared adapter contract covers the
/// complete request. A missing/unknown adapter is intentionally rejected.
fn filter_compatible_candidates<F>(
    candidates: &mut Vec<String>,
    required_input: &[Modality],
    required_output: &[Modality],
    mut capabilities_for: F,
) where
    F: FnMut(&str) -> Option<(&'static [Modality], &'static [Modality])>,
{
    candidates.retain(|candidate| {
        let Some((input, output)) = capabilities_for(candidate) else {
            return false;
        };
        required_input
            .iter()
            .all(|modality| input.contains(modality))
            && required_output
                .iter()
                .all(|modality| output.contains(modality))
    });
}

impl ProviderRouter {
    pub fn new(cfg: Arc<AppConfig>) -> Self {
        Self {
            cfg,
            rotation: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Resolve an explicit model to providers that advertise that exact model.
    /// A provider can be pinned with "provider/model". Unknown model names
    /// return an empty list instead of silently routing to an unrelated model.
    #[allow(dead_code)]
    pub fn resolve(
        &self,
        model: &str,
        conversation_id: Option<&str>,
        memory: &UnifiedMemory,
    ) -> anyhow::Result<Vec<String>> {
        self.resolve_for_owner("local", model, conversation_id, memory)
    }

    pub fn resolve_for_owner(
        &self,
        owner_key_id: &str,
        model: &str,
        conversation_id: Option<&str>,
        memory: &UnifiedMemory,
    ) -> anyhow::Result<Vec<String>> {
        self.resolve_for_owner_with_modalities(
            owner_key_id,
            model,
            conversation_id,
            memory,
            &[Modality::Text],
            &[Modality::Text],
        )
    }

    /// Resolve only adapters that preserve every required input and output
    /// modality. Capability filtering happens before round-robin and affinity,
    /// so an incompatible sticky provider can never be promoted.
    pub fn resolve_for_owner_with_modalities(
        &self,
        owner_key_id: &str,
        model: &str,
        conversation_id: Option<&str>,
        memory: &UnifiedMemory,
        required_input: &[Modality],
        required_output: &[Modality],
    ) -> anyhow::Result<Vec<String>> {
        let candidates = self.resolve_without_affinity(model, required_input, required_output);
        self.with_affinity(owner_key_id, candidates, conversation_id, memory)
    }

    fn with_affinity(
        &self,
        owner_key_id: &str,
        mut candidates: Vec<String>,
        conversation_id: Option<&str>,
        memory: &UnifiedMemory,
    ) -> anyhow::Result<Vec<String>> {
        if let Some(conversation_id) = conversation_id {
            if let Some(previous_provider) =
                memory.get_provider_for_owner(owner_key_id, conversation_id)?
            {
                if let Some(position) = candidates
                    .iter()
                    .position(|candidate| candidate == &previous_provider)
                {
                    let first = candidates.remove(position);
                    candidates.insert(0, first);
                }
            }
        }
        Ok(candidates)
    }

    /// Resolve providers using the async conversation-store contract so
    /// affinity metadata reads never block a Tokio request worker.
    pub async fn resolve_for_owner_async<T>(
        &self,
        owner_key_id: &str,
        model: &str,
        conversation_id: Option<&str>,
        memory: std::sync::Arc<T>,
    ) -> anyhow::Result<Vec<String>>
    where
        T: ConversationStore + ?Sized + 'static,
    {
        self.resolve_for_owner_with_modalities_async(
            owner_key_id,
            model,
            conversation_id,
            memory,
            &[Modality::Text],
            &[Modality::Text],
        )
        .await
    }

    /// Async counterpart to the modality-aware resolver; it preserves the
    /// non-blocking conversation-affinity read contract.
    pub async fn resolve_for_owner_with_modalities_async<T>(
        &self,
        owner_key_id: &str,
        model: &str,
        conversation_id: Option<&str>,
        memory: std::sync::Arc<T>,
        required_input: &[Modality],
        required_output: &[Modality],
    ) -> anyhow::Result<Vec<String>>
    where
        T: ConversationStore + ?Sized + 'static,
    {
        let candidates = self.resolve_without_affinity(model, required_input, required_output);
        self.with_affinity_async(owner_key_id, candidates, conversation_id, memory)
            .await
    }

    fn resolve_without_affinity(
        &self,
        model: &str,
        required_input: &[Modality],
        required_output: &[Modality],
    ) -> Vec<String> {
        let model_lc = model.trim().to_lowercase();
        let mut candidates: Vec<String> = if model_lc == "auto" {
            self.enabled_in_priority_order()
        } else {
            let (pinned_provider, requested_model) = match model_lc.split_once('/') {
                Some((provider, requested)) if !provider.is_empty() && !requested.is_empty() => {
                    (Some(provider), requested)
                }
                _ => (None, model_lc.as_str()),
            };
            self.cfg
                .providers
                .iter()
                .filter(|provider| provider.enabled)
                .filter(|provider| {
                    pinned_provider
                        .map(|name| provider.name.eq_ignore_ascii_case(name))
                        .unwrap_or(true)
                })
                .filter(|provider| {
                    provider
                        .models
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(requested_model))
                })
                .map(|provider| provider.name.clone())
                .collect()
        };
        // Unknown adapters fail closed. All required modalities must be
        // explicitly advertised in the adapter contract; model names are
        // never used as a capability heuristic.
        filter_compatible_candidates(&mut candidates, required_input, required_output, |name| {
            crate::providers::ADAPTERS
                .iter()
                .find(|spec| spec.id.eq_ignore_ascii_case(name))
                .map(|spec| (spec.input_modalities, spec.output_modalities))
        });
        // Round-robin rotates the starting provider across resolutions so
        // sustained load spreads over the pool instead of hammering the rank
        // head on every request. Affinity still moves a pinned conversation
        // to the front afterwards; admission still skips unroutable entries.
        if self.cfg.server.pool_strategy == "round_robin" && candidates.len() > 1 {
            let shift = self.rotation.fetch_add(1, Ordering::Relaxed) % candidates.len();
            candidates.rotate_left(shift);
        }
        candidates
    }

    async fn with_affinity_async<T>(
        &self,
        owner_key_id: &str,
        mut candidates: Vec<String>,
        conversation_id: Option<&str>,
        memory: std::sync::Arc<T>,
    ) -> anyhow::Result<Vec<String>>
    where
        T: ConversationStore + ?Sized + 'static,
    {
        if let Some(conversation_id) = conversation_id {
            if let Some(previous_provider) = memory
                .get_provider_for_owner_async(owner_key_id.to_owned(), conversation_id.to_owned())
                .await?
            {
                if let Some(position) = candidates
                    .iter()
                    .position(|candidate| candidate == &previous_provider)
                {
                    let first = candidates.remove(position);
                    candidates.insert(0, first);
                }
            }
        }
        Ok(candidates)
    }

    fn enabled_in_priority_order(&self) -> Vec<String> {
        self.cfg
            .providers
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.name.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        AppConfig, AuthConfig, MemoryConfig, ObscuraConfig, ProviderConfig, ServerConfig,
    };

    fn router() -> ProviderRouter {
        router_with_strategy("priority")
    }

    fn router_with_strategy(strategy: &str) -> ProviderRouter {
        let server = ServerConfig {
            pool_strategy: strategy.to_owned(),
            ..ServerConfig::default()
        };
        let cfg = AppConfig {
            server,
            memory: MemoryConfig::default(),
            obscura: ObscuraConfig::default(),
            auth: AuthConfig::default(),
            audit: Default::default(),
            providers: vec![
                ProviderConfig {
                    transport: crate::config::ProviderTransport::Browser,
                    oauth_model: None,
                    name: "claude".into(),
                    enabled: true,
                    priority: 1,
                    timeout_seconds: 30,
                    queue_timeout_seconds: 30,
                    session_pool_size: 1,
                    min_request_interval_ms: 5_000,
                    daily_request_cap: 100,
                    models: vec!["sonnet".into()],
                    completion_idle_ms: 15_000,
                    selectors: crate::config::ProviderSelectorOverrides::default(),
                },
                ProviderConfig {
                    transport: crate::config::ProviderTransport::Browser,
                    oauth_model: None,
                    name: "chatgpt".into(),
                    enabled: true,
                    priority: 2,
                    timeout_seconds: 30,
                    queue_timeout_seconds: 30,
                    session_pool_size: 1,
                    min_request_interval_ms: 5_000,
                    daily_request_cap: 100,
                    models: vec!["gpt-4o".into()],
                    completion_idle_ms: 15_000,
                    selectors: crate::config::ProviderSelectorOverrides::default(),
                },
            ],
        };
        ProviderRouter::new(Arc::new(cfg))
    }

    #[test]
    fn adapter_contracts_fail_closed_for_unsupported_and_unknown_modalities() {
        use crate::providers::ADAPTERS;
        for adapter in ADAPTERS {
            assert_eq!(
                adapter.input_modalities,
                &[Modality::Text],
                "{}",
                adapter.id
            );
            assert_eq!(
                adapter.output_modalities,
                &[Modality::Text],
                "{}",
                adapter.id
            );
        }
        let mut candidates = vec!["chatgpt".to_owned(), "not-registered".to_owned()];
        filter_compatible_candidates(
            &mut candidates,
            &[Modality::Image],
            &[Modality::Text],
            |name| {
                ADAPTERS
                    .iter()
                    .find(|adapter| adapter.id.eq_ignore_ascii_case(name))
                    .map(|adapter| (adapter.input_modalities, adapter.output_modalities))
            },
        );
        assert!(candidates.is_empty());
    }

    #[test]
    fn modality_filter_requires_all_inputs_and_outputs() {
        const TEXT: &[Modality] = &[Modality::Text];
        const TEXT_IMAGE: &[Modality] = &[Modality::Text, Modality::Image];
        const TEXT_IMAGE_OUTPUT: &[Modality] = &[Modality::Text, Modality::Image];
        let mut candidates = vec![
            "text-only".to_owned(),
            "image-capable".to_owned(),
            "missing-contract".to_owned(),
        ];
        filter_compatible_candidates(
            &mut candidates,
            &[Modality::Text, Modality::Image],
            &[Modality::Text, Modality::Image],
            |name| match name {
                "text-only" => Some((TEXT, TEXT)),
                "image-capable" => Some((TEXT_IMAGE, TEXT_IMAGE_OUTPUT)),
                _ => None,
            },
        );
        assert_eq!(candidates, vec!["image-capable"]);
    }

    #[test]
    fn incompatible_candidates_are_removed_before_affinity_and_rotation() {
        const TEXT: &[Modality] = &[Modality::Text];
        const IMAGE_TEXT: &[Modality] = &[Modality::Image, Modality::Text];
        let mut candidates = vec![
            "text-a".to_owned(),
            "image-b".to_owned(),
            "text-c".to_owned(),
        ];
        filter_compatible_candidates(
            &mut candidates,
            &[Modality::Image],
            &[Modality::Text],
            |name| match name {
                "text-a" | "text-c" => Some((TEXT, TEXT)),
                "image-b" => Some((IMAGE_TEXT, TEXT)),
                _ => None,
            },
        );
        assert_eq!(candidates, vec!["image-b"]);
        candidates.rotate_left(1);
        assert_eq!(candidates, vec!["image-b"]);
    }

    #[test]
    fn image_requirement_excludes_text_only_pinned_provider() {
        let r = router();
        let memory = UnifiedMemory::new(1000);
        assert!(r
            .resolve_for_owner_with_modalities(
                "local",
                "chatgpt/gpt-4o",
                None,
                &memory,
                &[Modality::Image],
                &[Modality::Text],
            )
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn incompatible_stored_affinity_is_not_promoted() {
        use crate::memory::ChatMessage;

        let router = router();
        let memory = Arc::new(UnifiedMemory::new(1000));
        memory
            .clone()
            .persist_turn(
                "owner-a".into(),
                "conversation-image-history".into(),
                vec![ChatMessage {
                    role: "user".into(),
                    content: "prior image request".into(),
                }],
                ChatMessage {
                    role: "assistant".into(),
                    content: "text response".into(),
                },
                "chatgpt".into(),
                None,
            )
            .await
            .unwrap();

        let candidates = router
            .resolve_for_owner_with_modalities_async(
                "owner-a",
                "auto",
                Some("conversation-image-history"),
                memory,
                &[Modality::Image],
                &[Modality::Text],
            )
            .await
            .unwrap();

        assert!(
            candidates.is_empty(),
            "stored text-only affinity must not reintroduce an incompatible provider"
        );
    }

    #[tokio::test]
    async fn async_modality_resolution_fails_closed_for_text_only_adapters() {
        let router = router();
        let memory = Arc::new(UnifiedMemory::new(1000));

        let candidates = router
            .resolve_for_owner_with_modalities_async(
                "owner-a",
                "auto",
                None,
                memory,
                &[Modality::Text, Modality::Image],
                &[Modality::Text],
            )
            .await
            .unwrap();

        assert!(candidates.is_empty());
    }

    #[test]
    fn unknown_model_does_not_fall_back_to_unrelated_provider() {
        let r = router();
        let memory = UnifiedMemory::new(1000);
        assert!(r
            .resolve("made-up-model", None, &memory)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn provider_can_be_pinned() {
        let r = router();
        let memory = UnifiedMemory::new(1000);
        assert_eq!(
            r.resolve("chatgpt/gpt-4o", None, &memory).unwrap(),
            vec!["chatgpt"]
        );
        assert!(r
            .resolve("claude/gpt-4o", None, &memory)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn async_resolution_uses_conversation_affinity_without_blocking_api() {
        use crate::memory::ChatMessage;
        let router = router();
        let memory = Arc::new(UnifiedMemory::new(1000));
        memory
            .clone()
            .persist_turn(
                "owner-a".into(),
                "conversation-123".into(),
                vec![ChatMessage {
                    role: "user".into(),
                    content: "hello".into(),
                }],
                ChatMessage {
                    role: "assistant".into(),
                    content: "world".into(),
                },
                "chatgpt".into(),
                None,
            )
            .await
            .unwrap();

        let candidates = router
            .resolve_for_owner_async("owner-a", "auto", Some("conversation-123"), memory)
            .await
            .unwrap();
        assert_eq!(candidates, vec!["chatgpt", "claude"]);
    }

    #[tokio::test]
    async fn async_resolution_keeps_owner_affinity_isolated() {
        let router = router();
        let memory = Arc::new(UnifiedMemory::new(1000));
        memory
            .clone()
            .persist_turn(
                "owner-a".into(),
                "conversation-123".into(),
                vec![crate::memory::ChatMessage {
                    role: "user".into(),
                    content: "hello".into(),
                }],
                crate::memory::ChatMessage {
                    role: "assistant".into(),
                    content: "world".into(),
                },
                "chatgpt".into(),
                None,
            )
            .await
            .unwrap();

        let owner_b_candidates = router
            .resolve_for_owner_async("owner-b", "auto", Some("conversation-123"), memory)
            .await
            .unwrap();
        assert_eq!(owner_b_candidates, vec!["claude", "chatgpt"]);
    }

    #[test]
    fn auto_uses_enabled_priority_order() {
        let r = router();
        let memory = UnifiedMemory::new(1000);
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["claude", "chatgpt"]
        );
        // The default strategy never rotates: repeated resolutions keep the
        // rank head first.
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["claude", "chatgpt"]
        );
    }

    #[test]
    fn round_robin_rotates_the_starting_provider() {
        let r = router_with_strategy("round_robin");
        let memory = UnifiedMemory::new(1000);
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["claude", "chatgpt"]
        );
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["chatgpt", "claude"]
        );
        assert_eq!(
            r.resolve("auto", None, &memory).unwrap(),
            vec!["claude", "chatgpt"]
        );
    }

    #[test]
    fn round_robin_leaves_pinned_singletons_alone() {
        let r = router_with_strategy("round_robin");
        let memory = UnifiedMemory::new(1000);
        // One candidate cannot rotate; pinned requests are unaffected.
        assert_eq!(
            r.resolve("chatgpt/gpt-4o", None, &memory).unwrap(),
            vec!["chatgpt"]
        );
        assert_eq!(
            r.resolve("chatgpt/gpt-4o", None, &memory).unwrap(),
            vec!["chatgpt"]
        );
    }
}
