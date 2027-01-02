//! Bounded idle-page ownership and exclusive leases for mutable browser driving.
use crate::providers::Provider;
use anyhow::Result;
use obscura_core::{Browser, Page};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    ops::{Deref, DerefMut},
    rc::{Rc, Weak},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};

pub(super) type SharedPages = Rc<RefCell<ProviderPageCache>>;

/// Historical receipt of a completed snapshot replay on this cached page.
/// This is not a fingerprint, live cookie generation, or account verdict.
#[derive(Clone, Copy)]
pub(super) struct SnapshotReplayObservation {
    pub(super) id: uuid::Uuid,
    pub(super) observed_at: Instant,
}

/// Keep the entire source BrowserContext alive with a staged provider Page.
/// In the pinned engine Page alone is not an owned credential context: its
/// cookies, origin storage and provider socket bridge belong to the Browser.
/// Field order intentionally drops Page before the optional Browser owner.
#[derive(Clone)]
pub(super) struct CachedProviderPage {
    page: Rc<Page>,
    browser_owner: Option<Rc<Browser>>,
    observation_id: uuid::Uuid,
    snapshot_replay: Option<SnapshotReplayObservation>,
    created_at: Instant,
    last_used_at: Instant,
    reuse_count: u64,
    in_page_reuses: u64,
    last_account_check_at: Option<Instant>,
    seen_conversation_ids: Vec<String>,
    /// Set after a completed reply whose user and assistant turn counts were
    /// both zero. A later leftover=0 cannot prove the transcript cleared.
    turn_probe_blind: bool,
}

impl CachedProviderPage {
    fn fresh(
        page: Rc<Page>,
        browser_owner: Option<Rc<Browser>>,
        observation_id: uuid::Uuid,
        snapshot_replay: Option<SnapshotReplayObservation>,
    ) -> Self {
        let now = Instant::now();
        Self {
            page,
            browser_owner,
            observation_id,
            snapshot_replay,
            created_at: now,
            last_used_at: now,
            reuse_count: 0,
            in_page_reuses: 0,
            last_account_check_at: None,
            seen_conversation_ids: Vec::new(),
            turn_probe_blind: false,
        }
    }

    pub(super) fn created_at(&self) -> Instant {
        self.created_at
    }

    pub(super) fn last_used_at(&self) -> Instant {
        self.last_used_at
    }

    pub(super) fn reuse_count(&self) -> u64 {
        self.reuse_count
    }
}

impl std::ops::Deref for CachedProviderPage {
    type Target = Page;

    fn deref(&self) -> &Self::Target {
        &self.page
    }
}

pub(super) struct ProviderPageCache {
    pages: HashMap<Provider, CachedProviderPage>,
    bootstrap_403: HashMap<Provider, Arc<AtomicBool>>,
    order: VecDeque<Provider>,
    capacity: usize,
    // A lease may be cancelled after logout or page replacement. Only the
    // exact entry generation it took may be restored on Drop.
    epochs: HashMap<Provider, u64>,
    next_epoch: u64,
    // Weak ownership only: aliases cannot extend a browser's lifetime.
    browser_observations: Vec<(Weak<Browser>, uuid::Uuid)>,
    // Non-secret worker-local tombstones: an evicted isolated Page must never
    // fall back into the shared Browser when a provider is requested again.
    // Full same-generation private rehydration is the separate #1471 gate.
    isolated_once: HashSet<Provider>,
}

impl ProviderPageCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            pages: HashMap::new(),
            bootstrap_403: HashMap::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
            epochs: HashMap::new(),
            next_epoch: 0,
            browser_observations: Vec::new(),
            isolated_once: HashSet::new(),
        }
    }
    fn browser_observation_id(&mut self, browser: &Rc<Browser>) -> uuid::Uuid {
        self.browser_observations
            .retain(|(owner, _)| owner.strong_count() != 0);
        let weak = Rc::downgrade(browser);
        if let Some((_, id)) = self
            .browser_observations
            .iter()
            .find(|(owner, _)| Weak::ptr_eq(owner, &weak))
        {
            return *id;
        }
        let id = uuid::Uuid::new_v4();
        self.browser_observations.push((weak, id));
        id
    }

    pub(super) fn insert(&mut self, provider: Provider, page: Rc<Page>) {
        self.insert_with_bootstrap_status(provider, page, None);
    }
    pub(super) fn insert_with_bootstrap_status(
        &mut self,
        provider: Provider,
        page: Rc<Page>,
        script_403: Option<Arc<AtomicBool>>,
    ) {
        self.insert_entry(
            provider,
            CachedProviderPage::fresh(page, None, uuid::Uuid::new_v4(), None),
            script_403,
        );
    }

    /// Call only after the exact replacement page has completed snapshot replay.
    /// No receipt is created for a cold page, failed replay or manual login.
    pub(super) fn record_snapshot_replay(&mut self, provider: Provider) {
        if !matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
            return;
        }
        if let Some(entry) = self.pages.get_mut(&provider) {
            entry.snapshot_replay = Some(SnapshotReplayObservation {
                id: uuid::Uuid::new_v4(),
                observed_at: Instant::now(),
            });
        }
    }

    /// Ownership-only entry point for a previously verified staged context.
    /// This does not import or promote credentials; production activation is
    /// separately generation-fenced by #1463 before it may call this method.
    #[allow(dead_code)]
    pub(super) fn insert_owned(
        &mut self,
        provider: Provider,
        page: Page,
        browser_owner: Rc<Browser>,
        script_403: Option<Arc<AtomicBool>>,
    ) {
        if matches!(provider, Provider::ChatGPT | Provider::MetaAI) {
            self.isolated_once.insert(provider);
        }
        self.insert_entry(
            provider,
            CachedProviderPage::fresh(
                Rc::new(page),
                Some(browser_owner),
                uuid::Uuid::new_v4(),
                None,
            ),
            script_403,
        );
    }

    /// Shared-jar replay is unsafe once this worker has admitted an isolated
    /// context, even when its one-Page LRU has since evicted the Page. Do not
    /// mistake a cold cache for permission to rewrite the global cookie jar.
    pub(super) fn require_legacy_shared_replay_safe(&self, provider: Provider) -> Result<()> {
        if self.isolated_once.contains(&provider) {
            anyhow::bail!("isolated_context_rehydration_required");
        }
        Ok(())
    }

    /// A private owner was already admitted in this worker: retaining a
    /// freshly opened legacy shared-Browser login Page after explicit unlink
    /// would bypass the cold-path fence on the next send. Discard the cleanup
    /// Page and leave the provider cold until a generation-fenced re-login.
    pub(super) fn finish_unlink(
        &mut self,
        provider: Provider,
        cleaned_global_page: Rc<Page>,
        script_403: Option<Arc<AtomicBool>>,
    ) {
        if self.isolated_once.contains(&provider) {
            self.remove(&provider);
        } else {
            self.insert_with_bootstrap_status(provider, cleaned_global_page, script_403);
        }
    }

    /// Detect accidental owned-to-unowned downgrades even if another worker
    /// path inserts a Page before ensure_provider_page checks the cold cache.
    /// Existing owned Pages remain usable; only stale shared contexts fail.
    pub(super) fn require_cached_context_safe(&self, provider: Provider) -> Result<()> {
        if self.isolated_once.contains(&provider)
            && self
                .pages
                .get(&provider)
                .is_some_and(|entry| entry.browser_owner.is_none())
        {
            anyhow::bail!("isolated_context_rehydration_required");
        }
        Ok(())
    }

    fn insert_entry(
        &mut self,
        provider: Provider,
        entry: CachedProviderPage,
        script_403: Option<Arc<AtomicBool>>,
    ) {
        // Drop the old Page before its Browser owner; a socket/stream attached
        // to an evicted Page cannot outlive its staged credential context.
        self.remove(&provider);
        while self.pages.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.remove(&oldest);
            }
        }
        self.order.push_back(provider);
        self.next_epoch = self
            .next_epoch
            .checked_add(1)
            .expect("provider page epoch exhausted");
        self.epochs.insert(provider, self.next_epoch);
        self.pages.insert(provider, entry);
        if let Some(observed) = script_403 {
            self.bootstrap_403.insert(provider, observed);
        }
    }
    pub(super) fn remove(&mut self, provider: &Provider) -> Option<CachedProviderPage> {
        self.order.retain(|value| value != provider);
        self.bootstrap_403.remove(provider);
        // Leave an epoch tombstone even when the Page is checked out in a
        // lease. Its delayed destructor must never undo explicit unlink.
        self.epochs.remove(provider);
        self.pages.remove(provider)
    }

    /// Drop a cached page that exceeded reuse, age or idle limits. Returns
    /// the reason when a page was removed so the next ensure opens cold.
    pub(super) fn recycle_if_needed(
        &mut self,
        provider: Provider,
        policy: &crate::config::WarmPagesConfig,
    ) -> Option<&'static str> {
        self.recycle_if_needed_at(provider, policy, Instant::now())
    }

    pub(super) fn recycle_if_needed_at(
        &mut self,
        provider: Provider,
        policy: &crate::config::WarmPagesConfig,
        now: Instant,
    ) -> Option<&'static str> {
        let entry = self.pages.get(&provider)?;
        let reason = policy.recycle_reason(
            entry.reuse_count(),
            now.saturating_duration_since(entry.created_at()),
            now.saturating_duration_since(entry.last_used_at()),
        )?;
        self.remove(&provider);
        Some(reason)
    }

    pub(super) fn cached_page_stats(&self, provider: Provider) -> Option<(uuid::Uuid, u64, u64)> {
        let entry = self.pages.get(&provider)?;
        Some((
            entry.observation_id,
            entry.created_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
            entry.reuse_count(),
        ))
    }
}
impl Deref for ProviderPageCache {
    type Target = HashMap<Provider, CachedProviderPage>;
    fn deref(&self) -> &Self::Target {
        &self.pages
    }
}

/// Remove the idle page while its provider lock is held. No RefCell borrow
/// crosses await. Drop restores ownership by default, unless an in-flight
/// send has fenced the page against reuse or the lease generation is stale.
pub(super) struct PageLease {
    page: Option<Page>,
    browser_owner: Option<Rc<Browser>>,
    pages: SharedPages,
    provider: Provider,
    bootstrap_403: Option<Arc<AtomicBool>>,
    epoch: u64,
    observation_id: uuid::Uuid,
    snapshot_replay: Option<SnapshotReplayObservation>,
    created_at: Instant,
    reuse_count: u64,
    in_page_reuses: u64,
    last_account_check_at: Option<Instant>,
    seen_conversation_ids: Vec<String>,
    turn_probe_blind: bool,
    return_to_cache: bool,
}
impl PageLease {
    pub(super) fn take(pages: &SharedPages, provider: Provider) -> Result<Self> {
        let (cached, observed, epoch) = {
            let mut cache = pages.borrow_mut();
            cache.require_cached_context_safe(provider)?;
            let cached = cache
                .pages
                .remove(&provider)
                .ok_or_else(|| anyhow::anyhow!("provider page is not available"))?;
            cache.order.retain(|entry| *entry != provider);
            let observed = cache.bootstrap_403.remove(&provider);
            let epoch = cache
                .epochs
                .get(&provider)
                .copied()
                .ok_or_else(|| anyhow::anyhow!("provider page generation is not available"))?;
            (cached, observed, epoch)
        };
        let CachedProviderPage {
            page,
            browser_owner,
            observation_id,
            snapshot_replay,
            created_at,
            last_used_at: _,
            reuse_count,
            in_page_reuses,
            last_account_check_at,
            seen_conversation_ids,
            turn_probe_blind,
        } = cached;
        match Rc::try_unwrap(page) {
            Ok(page) => Ok(Self {
                page: Some(page),
                browser_owner,
                pages: pages.clone(),
                provider,
                bootstrap_403: observed,
                epoch,
                observation_id,
                snapshot_replay,
                created_at,
                reuse_count,
                in_page_reuses,
                last_account_check_at,
                seen_conversation_ids,
                turn_probe_blind,
                return_to_cache: true,
            }),
            Err(page) => {
                pages.borrow_mut().insert_entry(
                    provider,
                    CachedProviderPage {
                        page,
                        browser_owner,
                        observation_id,
                        snapshot_replay,
                        created_at,
                        last_used_at: Instant::now(),
                        reuse_count,
                        in_page_reuses,
                        last_account_check_at,
                        seen_conversation_ids,
                        turn_probe_blind,
                    },
                    observed,
                );
                anyhow::bail!("provider page is still borrowed")
            }
        }
    }
    /// An incomplete send may leave live JS/native resources behind. Retire
    /// this exact Page if its owner future returns early or is dropped.
    pub(super) fn retire_on_drop(&mut self) {
        self.return_to_cache = false;
    }

    /// Called only after the worker forwards a successful terminal result.
    pub(super) fn permit_reuse(&mut self) {
        self.return_to_cache = true;
    }

    /// Stable for this cached page across ordinary lease return. Distinct from
    /// the lease fencing epoch, which is intentionally advanced on reinsertion.
    pub(super) fn observation_id(&self) -> uuid::Uuid {
        self.observation_id
    }

    /// Host-only generation for the exact cached entry taken by this lease.
    pub(super) fn lease_generation(&self) -> u64 {
        self.epoch
    }

    pub(super) fn snapshot_replay(&self) -> Option<SnapshotReplayObservation> {
        self.snapshot_replay
    }

    pub(super) fn reuse_count(&self) -> u64 {
        self.reuse_count
    }

    pub(super) fn in_page_reuses(&self) -> u64 {
        self.in_page_reuses
    }

    pub(super) fn note_in_page_reuse(&mut self) {
        self.in_page_reuses = self.in_page_reuses.saturating_add(1);
    }

    pub(super) fn reset_in_page_reuses(&mut self) {
        self.in_page_reuses = 0;
    }

    pub(super) fn page_age_ms(&self) -> u64 {
        self.created_at.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    pub(super) fn note_account_check(&mut self) {
        self.last_account_check_at = Some(Instant::now());
    }

    pub(super) fn seen_conversation_ids(&self) -> &[String] {
        &self.seen_conversation_ids
    }

    pub(super) fn last_conversation_id(&self) -> Option<String> {
        self.seen_conversation_ids.last().cloned()
    }

    pub(super) fn remember_conversation_id(&mut self, id: &str) {
        if id.is_empty() || self.seen_conversation_ids.iter().any(|seen| seen == id) {
            return;
        }
        self.seen_conversation_ids.push(id.to_owned());
        if self.seen_conversation_ids.len() > 32 {
            self.seen_conversation_ids.remove(0);
        }
    }

    pub(super) fn turn_probe_blind(&self) -> bool {
        self.turn_probe_blind
    }

    pub(super) fn note_turn_probe(&mut self, user_turns: u64, assistant_turns: u64) {
        self.turn_probe_blind = user_turns == 0 && assistant_turns == 0;
    }

    pub(super) fn account_check_fresh(&self, ttl: std::time::Duration) -> bool {
        ttl > std::time::Duration::ZERO
            && self
                .last_account_check_at
                .is_some_and(|checked| checked.elapsed() < ttl)
    }

    /// Alias the actual Browser owner selected for this lease. This identifies
    /// the owner object, not a provider account or a credential snapshot.
    pub(super) fn browser_observation_id(&self, shared: &Rc<Browser>) -> uuid::Uuid {
        self.pages
            .borrow_mut()
            .browser_observation_id(self.browser_owner.as_ref().unwrap_or(shared))
    }

    /// Match session persistence to the Browser whose cookie jar backs this
    /// exact leased Page. Existing unowned pages still use the unchanged
    /// shared worker Browser. A future isolated Page must never save cookies
    /// from the unrelated legacy jar.
    pub(super) fn browser_for_session_save(&self, shared: &Rc<Browser>) -> Rc<Browser> {
        Rc::clone(self.browser_owner.as_ref().unwrap_or(shared))
    }

    /// Direct response-observer evidence: Mistral first-party script HTTP 403 or
    /// Meta AI first-party document HTTP 403. This stays page-scoped and is
    /// discarded on replacement or eviction, never across providers.
    pub(super) fn observed_bootstrap_403(&self) -> bool {
        self.bootstrap_403
            .as_ref()
            .is_some_and(|observed| observed.load(Ordering::Relaxed))
    }
    pub(super) fn clear_bootstrap_403_before_navigation(&self) {
        if let Some(observed) = &self.bootstrap_403 {
            observed.store(false, Ordering::Relaxed);
        }
    }
}
impl Deref for PageLease {
    type Target = Page;
    fn deref(&self) -> &Page {
        self.page.as_ref().expect("lease owns page until drop")
    }
}
impl DerefMut for PageLease {
    fn deref_mut(&mut self) -> &mut Page {
        self.page.as_mut().expect("lease owns page until drop")
    }
}
impl Drop for PageLease {
    fn drop(&mut self) {
        if let Some(page) = self.page.take() {
            let mut cache = self.pages.borrow_mut();
            // Retire only our own generation. A late destructor must never
            // remove a replacement page or erase an isolated-context fence.
            if !self.return_to_cache {
                if cache.epochs.get(&self.provider) == Some(&self.epoch) {
                    cache.remove(&self.provider);
                }
                drop(cache);
                drop(page);
                return;
            }
            // A newer provider may fill the bounded cache while this Page is
            // leased. Its late Drop must not evict that newer active entry.
            if cache.epochs.get(&self.provider) == Some(&self.epoch)
                && cache.pages.len() < cache.capacity
            {
                cache.insert_entry(
                    self.provider,
                    CachedProviderPage {
                        page: Rc::new(page),
                        browser_owner: self.browser_owner.take(),
                        observation_id: self.observation_id,
                        snapshot_replay: self.snapshot_replay,
                        created_at: self.created_at,
                        last_used_at: Instant::now(),
                        reuse_count: self.reuse_count.saturating_add(1),
                        in_page_reuses: self.in_page_reuses,
                        last_account_check_at: self.last_account_check_at,
                        seen_conversation_ids: self.seen_conversation_ids.clone(),
                        turn_probe_blind: self.turn_probe_blind,
                    },
                    self.bootstrap_403.take(),
                );
            }
            // Otherwise this was a stale lease after logout/replacement.
            // Drop Page and its previous Browser owner, never resurrect it.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn incomplete_send_retires_only_its_own_page_and_success_allows_reuse() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(2)));
        let chatgpt = browser.new_page().await.unwrap();
        let meta = browser.new_page().await.unwrap();
        pages
            .borrow_mut()
            .insert(Provider::ChatGPT, Rc::new(chatgpt));
        pages.borrow_mut().insert(Provider::MetaAI, Rc::new(meta));
        let mut lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        let original = lease.observation_id();
        lease.retire_on_drop();
        drop(lease);
        assert!(!pages.borrow().contains_key(&Provider::ChatGPT));
        assert!(pages.borrow().contains_key(&Provider::MetaAI));
        assert!(!pages.borrow().epochs.contains_key(&Provider::ChatGPT));

        let replacement = browser.new_page().await.unwrap();
        pages
            .borrow_mut()
            .insert(Provider::ChatGPT, Rc::new(replacement));
        let mut lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        let replacement_id = lease.observation_id();
        assert_ne!(original, replacement_id);
        lease.retire_on_drop();
        lease.permit_reuse();
        drop(lease);
        assert_eq!(
            PageLease::take(&pages, Provider::ChatGPT)
                .unwrap()
                .observation_id(),
            replacement_id
        );
    }

    #[tokio::test]
    async fn retired_stale_lease_does_not_evict_replacement() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let old = browser.new_page().await.unwrap();
        pages.borrow_mut().insert(Provider::ChatGPT, Rc::new(old));
        let mut lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        let original = lease.observation_id();
        lease.retire_on_drop();
        let replacement = browser.new_page().await.unwrap();
        pages
            .borrow_mut()
            .insert(Provider::ChatGPT, Rc::new(replacement));
        drop(lease);
        let replacement = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        assert_ne!(replacement.observation_id(), original);
    }

    #[tokio::test]
    async fn retiring_private_page_preserves_no_shared_fallback_fence() {
        let private = Rc::new(
            obscura_core::Browser::builder()
                .stealth(false)
                .build()
                .unwrap(),
        );
        let weak = Rc::downgrade(&private);
        let page = private.new_page().await.unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        pages
            .borrow_mut()
            .insert_owned(Provider::ChatGPT, page, private, None);
        let mut lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        lease.retire_on_drop();
        drop(lease);
        assert!(weak.upgrade().is_none());
        assert!(!pages.borrow().contains_key(&Provider::ChatGPT));
        assert_eq!(
            pages
                .borrow()
                .require_legacy_shared_replay_safe(Provider::ChatGPT)
                .unwrap_err()
                .to_string(),
            "isolated_context_rehydration_required"
        );
    }

    #[tokio::test]
    async fn dropping_inflight_send_future_retires_page_without_gc() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let page = browser.new_page().await.unwrap();
        pages.borrow_mut().insert(Provider::ChatGPT, Rc::new(page));
        let mut lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        let mut work = Box::pin(async move {
            lease.retire_on_drop();
            std::future::pending::<()>().await;
            lease.permit_reuse();
        });
        assert!(futures_util::poll!(&mut work).is_pending());
        drop(work);
        assert!(!pages.borrow().contains_key(&Provider::ChatGPT));
    }

    #[tokio::test]
    async fn unlink_of_isolated_owner_drops_private_and_cleanup_pages_without_global_fallback() {
        let global = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        global
            .cookies()
            .set("SID=global-keep; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        let owned = Rc::new(
            obscura_core::Browser::builder()
                .stealth(false)
                .build()
                .unwrap(),
        );
        let weak = Rc::downgrade(&owned);
        let page = owned.new_page().await.unwrap();
        let cache = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        cache
            .borrow_mut()
            .insert_owned(Provider::ChatGPT, page, owned.clone(), None);
        drop(owned);
        let cleaned = Rc::new(global.new_page().await.unwrap());
        cache
            .borrow_mut()
            .finish_unlink(Provider::ChatGPT, cleaned, None);
        assert!(weak.upgrade().is_none());
        assert!(!cache.borrow().contains_key(&Provider::ChatGPT));
        assert_eq!(
            super::super::worker::ensure_provider_page(&global, &cache, Provider::ChatGPT)
                .await
                .unwrap_err()
                .to_string(),
            "isolated_context_rehydration_required"
        );
        assert_eq!(global.cookies().get_all()[0].value, "global-keep");
        // Another provider can still use the single idle cache slot.
        let meta = global.new_page().await.unwrap();
        cache.borrow_mut().insert(Provider::MetaAI, Rc::new(meta));
        assert!(cache.borrow().contains_key(&Provider::MetaAI));
    }

    #[tokio::test]
    async fn stale_owned_marker_rejects_accidentally_inserted_global_page_on_every_lease() {
        let global = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let private = Rc::new(
            obscura_core::Browser::builder()
                .stealth(false)
                .build()
                .unwrap(),
        );
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let owned_page = private.new_page().await.unwrap();
        pages
            .borrow_mut()
            .insert_owned(Provider::MetaAI, owned_page, private, None);
        // Simulate a future incorrect code path: the cache itself must not
        // allow the unowned Page to be driven just because it is non-cold.
        // Do not hold RefCell borrow while a pinned Obscura page is created.
        let erroneous_global_page = global.new_page().await.unwrap();
        pages
            .borrow_mut()
            .insert(Provider::MetaAI, Rc::new(erroneous_global_page));
        assert_eq!(
            pages
                .borrow()
                .require_cached_context_safe(Provider::MetaAI)
                .unwrap_err()
                .to_string(),
            "isolated_context_rehydration_required"
        );
        assert!(PageLease::take(&pages, Provider::MetaAI).is_err());
        assert!(pages.borrow().contains_key(&Provider::MetaAI));
        assert!(
            super::super::worker::ensure_provider_page(&global, &pages, Provider::MetaAI)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn never_isolated_logout_keeps_legacy_login_page() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let page = Rc::new(browser.new_page().await.unwrap());
        pages
            .borrow_mut()
            .finish_unlink(Provider::Claude, page.clone(), None);
        drop(page);
        assert!(pages.borrow().contains_key(&Provider::Claude));
        let lease = PageLease::take(&pages, Provider::Claude).unwrap();
        drop(lease);
        assert!(pages.borrow().contains_key(&Provider::Claude));
    }

    #[tokio::test]
    async fn evicted_isolated_page_never_reenters_global_cookie_jar() {
        let global = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        global
            .cookies()
            .set(
                "SID=global-untouched; Secure; Path=/",
                "https://chatgpt.com/",
            )
            .unwrap();
        let private_a = Rc::new(
            obscura_core::Browser::builder()
                .stealth(false)
                .build()
                .unwrap(),
        );
        private_a
            .cookies()
            .set("SID=private-a; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        let private_b = Rc::new(
            obscura_core::Browser::builder()
                .stealth(false)
                .build()
                .unwrap(),
        );
        private_b
            .cookies()
            .set("SID=private-b; Secure; Path=/", "https://meta.ai/")
            .unwrap();
        let a = private_a.new_page().await.unwrap();
        let b = private_b.new_page().await.unwrap();
        let a_weak = Rc::downgrade(&private_a);
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        pages
            .borrow_mut()
            .insert_owned(Provider::ChatGPT, a, private_a.clone(), None);
        drop(private_a);
        pages
            .borrow_mut()
            .insert_owned(Provider::MetaAI, b, private_b.clone(), None);
        assert!(a_weak.upgrade().is_none(), "A's evicted Browser is dropped");
        assert!(pages.borrow().get(&Provider::ChatGPT).is_none());
        assert!(pages
            .borrow()
            .require_legacy_shared_replay_safe(Provider::ChatGPT)
            .is_err());
        let error = super::super::worker::ensure_provider_page(&global, &pages, Provider::ChatGPT)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "isolated_context_rehydration_required");
        assert_eq!(global.cookies().get_all()[0].value, "global-untouched");
        assert_eq!(private_b.cookies().get_all()[0].value, "private-b");
        assert!(pages.borrow().contains_key(&Provider::MetaAI));
        // Fresh legacy cold provider remains eligible; no other adapter is
        // marked isolated by the two active providers' private context.
        assert!(pages
            .borrow()
            .require_legacy_shared_replay_safe(Provider::Claude)
            .is_ok());
    }

    #[tokio::test]
    async fn stale_lease_drop_does_not_erase_private_replay_tombstone() {
        let browser = Rc::new(
            obscura_core::Browser::builder()
                .stealth(false)
                .build()
                .unwrap(),
        );
        let page = browser.new_page().await.unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        pages
            .borrow_mut()
            .insert_owned(Provider::ChatGPT, page, browser, None);
        let lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        // Explicit cache invalidation during a lease prevents its late Drop
        // from resurrecting an owned context or permitting global replay.
        pages.borrow_mut().remove(&Provider::ChatGPT);
        drop(lease);
        assert!(!pages.borrow().contains_key(&Provider::ChatGPT));
        assert!(pages
            .borrow()
            .require_legacy_shared_replay_safe(Provider::ChatGPT)
            .is_err());
        // A brand-new worker cache has no historical owner until one is
        // admitted; it must not infer login success from this empty marker.
        assert!(ProviderPageCache::new(1)
            .require_legacy_shared_replay_safe(Provider::ChatGPT)
            .is_ok());
    }

    #[tokio::test]
    async fn session_save_browser_tracks_exact_owned_page_not_global_cookie_jar() {
        let shared = Rc::new(
            obscura_core::Browser::builder()
                .stealth(false)
                .build()
                .unwrap(),
        );
        shared
            .cookies()
            .set("SID=global-only; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        let cfg: crate::config::AppConfig =
            serde_yaml::from_str("obscura:\n  stealth: false\nproviders: []\n").unwrap();
        let isolated =
            Rc::new(super::super::browser_factory::build_disposable_browser(&cfg).unwrap());
        isolated
            .cookies()
            .set("SID=isolated-only; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        let owned_page =
            super::super::browser_factory::new_provider_page(&isolated, Provider::ChatGPT)
                .await
                .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(2)));
        pages
            .borrow_mut()
            .insert_owned(Provider::ChatGPT, owned_page, isolated.clone(), None);
        let lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        let selected = lease.browser_for_session_save(&shared);
        assert!(Rc::ptr_eq(&selected, &isolated));
        assert!(!Rc::ptr_eq(&selected, &shared));
        assert_eq!(selected.cookies().get_all()[0].value, "isolated-only");
        assert_eq!(shared.cookies().get_all()[0].value, "global-only");
        drop(lease);
        drop(selected);

        let legacy = shared.new_page().await.unwrap();
        pages.borrow_mut().insert(Provider::MetaAI, Rc::new(legacy));
        let legacy_lease = PageLease::take(&pages, Provider::MetaAI).unwrap();
        let selected_legacy = legacy_lease.browser_for_session_save(&shared);
        assert!(Rc::ptr_eq(&selected_legacy, &shared));
        assert_eq!(selected_legacy.cookies().get_all()[0].value, "global-only");
    }

    #[tokio::test]
    async fn script_error_evidence_follows_only_its_original_page_and_lease() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(2)));
        let first = Rc::new(browser.new_page().await.unwrap());
        let evidence = Arc::new(AtomicBool::new(true));
        pages
            .borrow_mut()
            .insert_with_bootstrap_status(Provider::Mistral, first, Some(evidence));
        let lease = PageLease::take(&pages, Provider::Mistral).unwrap();
        assert!(lease.observed_bootstrap_403());
        lease.clear_bootstrap_403_before_navigation();
        assert!(!lease.observed_bootstrap_403());
        drop(lease);
        assert!(!PageLease::take(&pages, Provider::Mistral)
            .unwrap()
            .observed_bootstrap_403());

        // Replacing a browser page must discard the old network status.
        let fresh = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::Mistral, fresh);
        let replaced = PageLease::take(&pages, Provider::Mistral).unwrap();
        assert!(!replaced.observed_bootstrap_403());
    }

    #[tokio::test]
    async fn script_error_evidence_does_not_survive_cache_eviction() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let first = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert_with_bootstrap_status(
            Provider::Mistral,
            first,
            Some(Arc::new(AtomicBool::new(true))),
        );
        let second = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::ChatGPT, second);
        let replacement = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::Mistral, replacement);
        let lease = PageLease::take(&pages, Provider::Mistral).unwrap();
        assert!(!lease.observed_bootstrap_403());
    }

    #[tokio::test]
    async fn metaai_document_denial_evidence_is_page_scoped_and_cleared_on_navigation() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(2)));
        let first = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert_with_bootstrap_status(
            Provider::MetaAI,
            first,
            Some(Arc::new(AtomicBool::new(true))),
        );
        let evidence = PageLease::take(&pages, Provider::MetaAI).unwrap();
        assert!(evidence.observed_bootstrap_403());
        evidence.clear_bootstrap_403_before_navigation();
        assert!(!evidence.observed_bootstrap_403());
        drop(evidence);
        let fresh = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::MetaAI, fresh);
        let replacement = PageLease::take(&pages, Provider::MetaAI).unwrap();
        assert!(!replacement.observed_bootstrap_403());
    }

    #[tokio::test]
    async fn isolated_browser_owner_survives_lease_and_drops_on_eviction() {
        let cfg: crate::config::AppConfig =
            serde_yaml::from_str("obscura:\n  stealth: false\nproviders: []\n").unwrap();
        let browser =
            Rc::new(super::super::browser_factory::build_disposable_browser(&cfg).unwrap());
        let weak = Rc::downgrade(&browser);
        browser
            .cookies()
            .set("SID=stage-only; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        let mut page =
            super::super::browser_factory::new_provider_page(&browser, Provider::ChatGPT)
                .await
                .unwrap();
        page.goto("data:text/html,<body>staged owner</body>")
            .await
            .unwrap();
        let cache = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        cache
            .borrow_mut()
            .insert_owned(Provider::ChatGPT, page, browser.clone(), None);
        drop(browser);
        assert!(
            weak.upgrade().is_some(),
            "cache must own the staged Browser"
        );
        let mut lease = PageLease::take(&cache, Provider::ChatGPT).unwrap();
        assert!(weak.upgrade().is_some(), "leased Page retains its Browser");
        lease
            .goto("data:text/html,<body>leased</body>")
            .await
            .unwrap();
        assert_eq!(
            lease.evaluate("document.body.textContent"),
            serde_json::json!("leased")
        );
        drop(lease); // Cooperative cancellation or normal exit restores the same owner.
        assert!(weak.upgrade().is_some());
        assert_eq!(
            cache
                .borrow()
                .get(&Provider::ChatGPT)
                .unwrap()
                .evaluate("document.body.textContent"),
            serde_json::json!("leased")
        );
        let other = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let other_page = other.new_page().await.unwrap();
        cache
            .borrow_mut()
            .insert(Provider::MetaAI, Rc::new(other_page));
        assert!(
            weak.upgrade().is_none(),
            "eviction drops staged Browser and Page"
        );
    }

    #[tokio::test]
    async fn stale_owned_page_lease_cannot_resurrect_after_provider_removal() {
        let cfg: crate::config::AppConfig =
            serde_yaml::from_str("obscura:\n  stealth: false\nproviders: []\n").unwrap();
        let browser =
            Rc::new(super::super::browser_factory::build_disposable_browser(&cfg).unwrap());
        let weak = Rc::downgrade(&browser);
        let page = super::super::browser_factory::new_provider_page(&browser, Provider::ChatGPT)
            .await
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        pages
            .borrow_mut()
            .insert_owned(Provider::ChatGPT, page, browser.clone(), None);
        drop(browser);
        let lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        // Explicit unlink while a Page is checked out leaves a tombstone.
        pages.borrow_mut().remove(&Provider::ChatGPT);
        drop(lease);
        assert!(!pages.borrow().contains_key(&Provider::ChatGPT));
        assert!(weak.upgrade().is_none(), "stale stage owner must be freed");
    }

    #[tokio::test]
    async fn late_owned_lease_cannot_evict_newer_provider_at_capacity() {
        let cfg: crate::config::AppConfig =
            serde_yaml::from_str("obscura:\n  stealth: false\nproviders: []\n").unwrap();
        let browser =
            Rc::new(super::super::browser_factory::build_disposable_browser(&cfg).unwrap());
        let weak = Rc::downgrade(&browser);
        let page = super::super::browser_factory::new_provider_page(&browser, Provider::ChatGPT)
            .await
            .unwrap();
        let cache = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        cache
            .borrow_mut()
            .insert_owned(Provider::ChatGPT, page, browser.clone(), None);
        drop(browser);
        let lease = PageLease::take(&cache, Provider::ChatGPT).unwrap();
        let other = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let other_page = other.new_page().await.unwrap();
        cache
            .borrow_mut()
            .insert(Provider::MetaAI, Rc::new(other_page));
        drop(lease);
        assert_eq!(cache.borrow().len(), 1);
        assert!(cache.borrow().contains_key(&Provider::MetaAI));
        assert!(!cache.borrow().contains_key(&Provider::ChatGPT));
        assert!(
            weak.upgrade().is_none(),
            "stale stage cannot evict newer Page"
        );
    }

    #[tokio::test]
    async fn borrowed_owned_page_fails_lease_without_losing_context_or_evidence() {
        let cfg: crate::config::AppConfig =
            serde_yaml::from_str("obscura:\n  stealth: false\nproviders: []\n").unwrap();
        let browser =
            Rc::new(super::super::browser_factory::build_disposable_browser(&cfg).unwrap());
        let weak = Rc::downgrade(&browser);
        let page = super::super::browser_factory::new_provider_page(&browser, Provider::MetaAI)
            .await
            .unwrap();
        let cache = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        cache.borrow_mut().insert_owned(
            Provider::MetaAI,
            page,
            browser.clone(),
            Some(Arc::new(AtomicBool::new(true))),
        );
        drop(browser);
        let borrowed = cache.borrow().get(&Provider::MetaAI).unwrap().clone();
        assert!(PageLease::take(&cache, Provider::MetaAI).is_err());
        assert!(cache.borrow().contains_key(&Provider::MetaAI));
        assert!(weak.upgrade().is_some());
        drop(borrowed);
        let lease = PageLease::take(&cache, Provider::MetaAI).unwrap();
        assert!(lease.observed_bootstrap_403());
        drop(lease);
        assert!(weak.upgrade().is_some());
        cache.borrow_mut().remove(&Provider::MetaAI);
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test]
    async fn page_observation_id_survives_lease_return_but_not_replacement() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let first_page = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::ChatGPT, first_page);
        let first = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        let original_id = first.observation_id();
        drop(first);
        let next = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        assert_eq!(next.observation_id(), original_id);
        drop(next);
        let replacement_page = Rc::new(browser.new_page().await.unwrap());
        pages
            .borrow_mut()
            .insert(Provider::ChatGPT, replacement_page);
        let replacement = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        assert_ne!(replacement.observation_id(), original_id);
    }

    #[tokio::test]
    async fn snapshot_replay_receipt_follows_only_its_original_page() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let first = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::ChatGPT, first);
        let cold = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        assert!(cold.snapshot_replay().is_none());
        drop(cold);
        pages.borrow_mut().record_snapshot_replay(Provider::ChatGPT);
        let replayed = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        let receipt = replayed.snapshot_replay().unwrap();
        drop(replayed);
        let reused = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        assert_eq!(reused.snapshot_replay().unwrap().id, receipt.id);
        assert_eq!(
            reused.snapshot_replay().unwrap().observed_at,
            receipt.observed_at
        );
        drop(reused);
        let replacement = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::ChatGPT, replacement);
        let cold = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        assert!(cold.snapshot_replay().is_none());
    }

    #[test]
    fn browser_observation_aliases_do_not_extend_owner_lifetime() {
        let mut cache = ProviderPageCache::new(1);
        let shared = Rc::new(Browser::builder().stealth(false).build().unwrap());
        let private = Rc::new(Browser::builder().stealth(false).build().unwrap());
        let shared_id = cache.browser_observation_id(&shared);
        let private_id = cache.browser_observation_id(&private);
        assert_ne!(shared_id, private_id);
        assert_eq!(shared_id, cache.browser_observation_id(&shared));
        assert_eq!(private_id, cache.browser_observation_id(&private));
        assert_eq!(Rc::strong_count(&private), 1);
        drop(private);
        assert_eq!(shared_id, cache.browser_observation_id(&shared));
        assert_eq!(cache.browser_observations.len(), 1);
    }

    #[tokio::test]
    async fn eviction_releases_old_pages_and_lease_returns_after_cancellation() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(2)));
        let first = Rc::new(browser.new_page().await.unwrap());
        let weak = Rc::downgrade(&first);
        pages.borrow_mut().insert(Provider::ChatGPT, first);
        let second = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::Grok, second);
        let third = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::Mistral, third);
        assert!(
            weak.upgrade().is_none(),
            "evicted pages must not remain alive"
        );
        assert_eq!(pages.borrow().len(), 2);
        let mut lease = PageLease::take(&pages, Provider::Grok).unwrap();
        lease
            .goto("data:text/html,<textarea></textarea>")
            .await
            .unwrap();
        assert!(!pages.borrow().contains_key(&Provider::Grok));
        drop(lease);
        assert!(pages
            .borrow()
            .get(&Provider::Grok)
            .unwrap()
            .query_selector("textarea")
            .is_some());
        assert_eq!(pages.borrow().len(), 2);
    }

    fn recycle_policy(
        max_reuses: u64,
        max_age_secs: u64,
        idle_ttl_secs: u64,
    ) -> crate::config::WarmPagesConfig {
        crate::config::WarmPagesConfig {
            max_reuses_per_page: max_reuses,
            max_page_age_secs: max_age_secs,
            idle_ttl_secs,
            ..crate::config::WarmPagesConfig::default()
        }
    }

    #[tokio::test]
    async fn cached_page_recycles_after_max_reuses_and_preserves_generation_fence() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let page = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::ChatGPT, page);
        let policy = recycle_policy(2, 0, 0);
        for _ in 0..2 {
            let lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
            drop(lease);
        }
        assert_eq!(
            pages
                .borrow()
                .cached_page_stats(Provider::ChatGPT)
                .unwrap()
                .2,
            2
        );
        assert_eq!(
            pages
                .borrow_mut()
                .recycle_if_needed(Provider::ChatGPT, &policy),
            Some("max_reuses")
        );
        assert!(!pages.borrow().contains_key(&Provider::ChatGPT));
        let replacement = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::ChatGPT, replacement);
        let lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
        assert_eq!(lease.reuse_count(), 0);
    }

    #[tokio::test]
    async fn cached_page_recycles_after_max_age_or_idle_ttl() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let page = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::MetaAI, page);
        let created = pages.borrow().get(&Provider::MetaAI).unwrap().created_at();
        assert_eq!(
            pages.borrow_mut().recycle_if_needed_at(
                Provider::MetaAI,
                &recycle_policy(0, 60, 0),
                created + std::time::Duration::from_secs(59),
            ),
            None
        );
        assert_eq!(
            pages.borrow_mut().recycle_if_needed_at(
                Provider::MetaAI,
                &recycle_policy(0, 60, 0),
                created + std::time::Duration::from_secs(60),
            ),
            Some("max_age")
        );

        let page = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::Gemini, page);
        let last_used = pages
            .borrow()
            .get(&Provider::Gemini)
            .unwrap()
            .last_used_at();
        assert_eq!(
            pages.borrow_mut().recycle_if_needed_at(
                Provider::Gemini,
                &recycle_policy(0, 0, 30),
                last_used + std::time::Duration::from_secs(30),
            ),
            Some("idle_ttl")
        );
        assert!(!pages.borrow().contains_key(&Provider::Gemini));
    }

    #[tokio::test]
    async fn in_page_reuse_cap_resets_after_a_full_navigation() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let page = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::ChatGPT, page);
        let cap = 3u64;
        let mut pattern = Vec::new();
        for _ in 0..7 {
            let mut lease = PageLease::take(&pages, Provider::ChatGPT).unwrap();
            if lease.in_page_reuses() >= cap {
                lease.reset_in_page_reuses();
                pattern.push("navigate");
            } else {
                lease.note_in_page_reuse();
                pattern.push("in_page");
            }
            drop(lease);
        }
        assert_eq!(
            pattern,
            ["in_page", "in_page", "in_page", "navigate", "in_page", "in_page", "in_page"]
        );
    }

    #[tokio::test]
    async fn recycled_lease_return_keeps_created_at_and_reuse_count() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let pages = Rc::new(RefCell::new(ProviderPageCache::new(1)));
        let page = Rc::new(browser.new_page().await.unwrap());
        pages.borrow_mut().insert(Provider::Lumo, page);
        let created = pages.borrow().get(&Provider::Lumo).unwrap().created_at();
        let lease = PageLease::take(&pages, Provider::Lumo).unwrap();
        drop(lease);
        let cached = pages.borrow();
        let entry = cached.get(&Provider::Lumo).unwrap();
        assert_eq!(entry.created_at(), created);
        assert_eq!(entry.reuse_count(), 1);
    }
}
