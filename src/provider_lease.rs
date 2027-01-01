//! One gateway version at a time per provider (#2319, #2320).
//!
//! During an upgrade two gateway processes run on the same data directory:
//! the version being replaced finishes its requests while the new version
//! takes new ones. A provider account still allows one page, one daily cap
//! and one pacing clock, so a process uses a provider only while it holds an
//! exclusive lock on `provider-leases/<provider>.lock`. The kernel drops the
//! lock when a process dies, so a crash cannot strand a provider.
//!
//! The holder keeps the lock between requests (its page stays warm) and gives
//! it up when it is idle and another process asks for it. The asking process
//! sees the provider as busy meanwhile, which is how a request already waits
//! for the single page today. Between two processes the older request goes
//! first, so the requests a replaced version still has are not overtaken by
//! the stream of new ones. The account's limits travel in
//! `provider-leases/<provider>.json`; they also survive a plain restart.
//!
//! Everything here is off, and every call succeeds at once, when the gateway
//! has no data directory (tests, one-off diagnostics without storage).

use crate::{
    browser::pool::ProviderBusyError,
    provider_guard::{ProviderGuard, ProviderLimits},
    provider_state::ProviderSessionRegistry,
};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const POLL: Duration = Duration::from_millis(100);
/// How often the holder looks for processes that want its providers.
const KEEPER_TICK: Duration = Duration::from_millis(250);
/// A request's last facts (health, limits) land just after its page is free.
const SETTLE: Duration = Duration::from_millis(300);
/// A request for a provider is refreshed while its process waits; older ones
/// belong to a process that gave up or died.
const WANTED_FRESH_MS: i64 = 3_000;
/// What a process wants a provider for.
#[derive(Clone, Copy)]
pub(crate) enum Purpose<'a> {
    /// A client's request; it goes behind older requests of other processes.
    Chat(&'a Place),
    /// A session or operator change. It can be part of a use that is already
    /// running here, so it never waits for that use to end.
    Change,
}

/// One client request's place in line, by the time it started. It is kept
/// between attempts, so newer requests of the other process cannot overtake
/// a request while it backs off, and it ends with the request.
pub(crate) struct Place {
    leases: ProviderLeases,
    since_ms: i64,
    wanted: Mutex<HashSet<String>>,
}

impl Place {
    fn want(&self, provider: &str) {
        let mut wanted = self
            .wanted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if wanted.insert(provider.to_owned()) {
            self.leases.start_waiting(provider, self.since_ms);
        }
    }

    /// The request got its turn on the provider.
    pub(crate) fn served(&self, provider: &str) {
        let mut wanted = self
            .wanted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if wanted.remove(provider) {
            self.leases.stop_waiting(provider, self.since_ms);
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let wanted = std::mem::take(
            self.wanted
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for provider in wanted {
            self.leases.stop_waiting(&provider, self.since_ms);
        }
    }
}

/// The account limits one process hands to the next.
#[derive(Clone)]
pub(crate) struct AccountLimits {
    guard: ProviderGuard,
    sessions: ProviderSessionRegistry,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedLimits {
    limits: Option<ProviderLimits>,
    block_streak: u32,
    blocked_until_ms: Option<i64>,
}

impl AccountLimits {
    pub(crate) fn new(guard: ProviderGuard, sessions: ProviderSessionRegistry) -> Self {
        Self { guard, sessions }
    }

    fn export(&self, provider: &str) -> Vec<u8> {
        let (block_streak, blocked_until_ms) = self.sessions.export_block(provider);
        serde_json::to_vec(&SavedLimits {
            limits: self.guard.export_limits(provider),
            block_streak,
            blocked_until_ms,
        })
        .unwrap_or_default()
    }

    fn import(&self, provider: &str, saved: &[u8]) {
        let Ok(saved) = serde_json::from_slice::<SavedLimits>(saved) else {
            tracing::warn!(provider, "saved provider limits are unreadable; ignored");
            return;
        };
        if let Some(limits) = &saved.limits {
            self.guard.import_limits(provider, limits);
        }
        self.sessions
            .import_block(provider, saved.block_streak, saved.blocked_until_ms);
    }
}

#[derive(Default)]
struct Slot {
    /// Held exactly while this process may use the provider.
    lock: Option<File>,
    users: usize,
    idle_since: Option<Instant>,
    /// The page is being closed; nobody may start using the provider.
    releasing: bool,
    /// When the oldest request that waits in another process started.
    peer_since_ms: Option<i64>,
    /// Start times of this process's requests that still want the provider.
    waiting_since_ms: Vec<i64>,
    /// Last limits written, to skip unchanged writes.
    saved: Vec<u8>,
    page_requested: bool,
    /// The limits changed since a request last looked at them.
    limits_imported: bool,
}

impl Slot {
    fn oldest_waiting_ms(&self) -> Option<i64> {
        self.waiting_since_ms.iter().copied().min()
    }
}

struct Inner {
    dir: PathBuf,
    instance: String,
    slots: Mutex<HashMap<String, Slot>>,
    /// Set by the first chat request: only a serving version warms pages.
    serving: AtomicBool,
}

#[derive(Clone, Default)]
pub(crate) struct ProviderLeases {
    inner: Option<Arc<Inner>>,
}

impl std::fmt::Debug for ProviderLeases {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderLeases")
            .field("enabled", &self.enabled())
            .finish()
    }
}

/// Permission to use one provider; the process may hand the provider over
/// once every use has been dropped.
#[derive(Debug)]
pub(crate) struct ProviderUse {
    leases: ProviderLeases,
    provider: String,
    /// First use since this process took the provider over: what it believed
    /// about the provider's limits has been replaced.
    pub(crate) taken_over: bool,
}

impl Drop for ProviderUse {
    fn drop(&mut self) {
        self.leases.with_slot(&self.provider, |slot| {
            slot.users = slot.users.saturating_sub(1);
            if slot.users == 0 {
                slot.idle_since = Some(Instant::now());
            }
        });
    }
}

/// The pages behind the leases. The browser pool implements it.
#[async_trait::async_trait]
pub(crate) trait ProviderPages: Send + Sync {
    /// Close the provider's page. `Ok` means it can no longer act.
    async fn close_page(&self, provider: &str) -> anyhow::Result<()>;
    async fn open_page(&self, provider: &str) -> anyhow::Result<()>;
    fn stopping(&self) -> bool;
}

enum Entry {
    Ready(bool),
    Wait,
}

impl ProviderLeases {
    /// Keep leases in `dir` (created when missing). Falls back to "off" with
    /// a warning when the file system cannot lock files between processes.
    pub(crate) fn open(dir: &Path) -> Self {
        let usable = std::fs::create_dir_all(dir)
            .and_then(|()| restrict(dir, 0o700))
            .and_then(|()| locks_exclude_each_other(&dir.join(".probe.lock")));
        match usable {
            Ok(true) => Self {
                inner: Some(Arc::new(Inner {
                    dir: dir.to_owned(),
                    instance: uuid::Uuid::new_v4().simple().to_string(),
                    slots: Mutex::default(),
                    serving: AtomicBool::new(false),
                })),
            },
            _ => {
                tracing::warn!(
                    "provider leases are off: the data directory cannot lock files; \
                     do not run two gateway versions on it"
                );
                Self::default()
            }
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Providers this process may use now, for `/health`.
    pub(crate) fn held(&self) -> Vec<String> {
        let Some(inner) = &self.inner else {
            return Vec::new();
        };
        let mut held: Vec<String> = inner
            .slots()
            .iter()
            .filter(|(_, slot)| slot.lock.is_some())
            .map(|(provider, _)| provider.clone())
            .collect();
        held.sort();
        held
    }

    /// True when this process may act on the provider without asking.
    pub(crate) fn holds(&self, provider: &str) -> bool {
        self.inner.as_ref().is_none_or(|inner| {
            inner
                .slots()
                .get(provider)
                .is_some_and(|slot| slot.lock.is_some() && !slot.releasing)
        })
    }

    /// Take a free provider without asking its holder for it.
    pub(crate) fn hold_if_free(&self, provider: &str, limits: &AccountLimits) -> bool {
        let Some(inner) = &self.inner else {
            return true;
        };
        let mut slots = inner.slots();
        let slot = slots.entry(provider.to_owned()).or_default();
        if slot.releasing {
            return false;
        }
        slot.lock.is_some()
            || (inner.peer_waiting_since(provider).is_none() && inner.take(provider, slot, limits))
    }

    /// Wait until this process may use `provider`, or fail as busy.
    pub(crate) async fn join(
        &self,
        provider: &str,
        timeout: Duration,
        purpose: Purpose<'_>,
        limits: &AccountLimits,
    ) -> anyhow::Result<ProviderUse> {
        let ready = |taken_over| ProviderUse {
            leases: self.clone(),
            provider: provider.to_owned(),
            taken_over,
        };
        let Some(inner) = &self.inner else {
            return Ok(ready(false));
        };
        let change;
        let (place, since_ms) = match purpose {
            Purpose::Chat(place) => {
                inner.serving.store(true, Ordering::Release);
                (place, place.since_ms)
            }
            Purpose::Change => {
                change = self.place(Instant::now());
                (&change, change.since_ms)
            }
        };
        place.want(provider);
        if let Entry::Ready(taken_over) = inner.enter(provider, purpose, since_ms, limits) {
            return Ok(ready(taken_over));
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            inner.ask_for(provider);
            if tokio::time::Instant::now() >= deadline {
                return Err(anyhow::Error::new(ProviderBusyError));
            }
            tokio::time::sleep(POLL).await;
            if let Entry::Ready(taken_over) = inner.enter(provider, purpose, since_ms, limits) {
                return Ok(ready(taken_over));
            }
        }
    }

    /// Write the provider's limits if they changed. Called after a request
    /// was counted and before it is sent, so a crash cannot forget it.
    pub(crate) fn save(&self, provider: &str, limits: &AccountLimits) {
        if let Some(inner) = &self.inner {
            if let Some(slot) = inner.slots().get_mut(provider) {
                inner.save(provider, slot, limits);
            }
        }
    }

    /// Give up every provider; the process is about to exit.
    pub(crate) fn release_all(&self, limits: &AccountLimits) {
        if let Some(inner) = &self.inner {
            for (provider, slot) in inner.slots().iter_mut() {
                inner.save(provider, slot, limits);
                slot.lock = None;
            }
        }
    }

    /// Hand providers over to processes that ask, and persist limits. Ends
    /// when the pool stops.
    pub(crate) async fn keep(
        self,
        limits: AccountLimits,
        warm: Vec<String>,
        pages: Arc<dyn ProviderPages>,
    ) {
        let Some(inner) = self.inner.clone() else {
            return;
        };
        loop {
            tokio::time::sleep(KEEPER_TICK).await;
            if pages.stopping() {
                return;
            }
            for provider in inner.to_hand_over(&limits) {
                let closed =
                    tokio::time::timeout(Duration::from_secs(30), pages.close_page(&provider))
                        .await;
                inner.finish_hand_over(&provider, matches!(closed, Ok(Ok(()))), &limits);
            }
            if !inner.serving.load(Ordering::Acquire) {
                continue;
            }
            for provider in &warm {
                if self.hold_if_free(provider, &limits) && inner.claim_page_request(provider) {
                    // A cold page opens with the next request instead.
                    let _ = pages.open_page(provider).await;
                }
            }
        }
    }

    /// Pages opened at startup need no second request.
    pub(crate) fn page_opened(&self, provider: &str) {
        self.with_slot(provider, |slot| slot.page_requested = true);
    }

    /// A client request that started at `request_started`.
    pub(crate) fn place(&self, request_started: Instant) -> Place {
        let ago = request_started.elapsed().as_millis();
        Place {
            leases: self.clone(),
            since_ms: unix_ms().saturating_sub(ago.min(i64::MAX as u128) as i64),
            wanted: Mutex::default(),
        }
    }

    fn start_waiting(&self, provider: &str, since_ms: i64) {
        if let Some(inner) = &self.inner {
            inner
                .slots()
                .entry(provider.to_owned())
                .or_default()
                .waiting_since_ms
                .push(since_ms);
        }
    }

    fn stop_waiting(&self, provider: &str, since_ms: i64) {
        let Some(inner) = &self.inner else { return };
        let mut slots = inner.slots();
        let Some(slot) = slots.get_mut(provider) else {
            return;
        };
        if let Some(at) = slot
            .waiting_since_ms
            .iter()
            .position(|since| *since == since_ms)
        {
            slot.waiting_since_ms.swap_remove(at);
        }
        if slot.waiting_since_ms.is_empty() {
            let _ = std::fs::remove_file(inner.wanted_path(provider));
        } else {
            inner.write_wanted(provider, slot);
        }
    }

    fn with_slot(&self, provider: &str, change: impl FnOnce(&mut Slot)) {
        if let Some(inner) = &self.inner {
            if let Some(slot) = inner.slots().get_mut(provider) {
                change(slot);
            }
        }
    }
}

impl Inner {
    fn slots(&self) -> std::sync::MutexGuard<'_, HashMap<String, Slot>> {
        // The map stays consistent across a panic in another thread: every
        // change below is a single assignment.
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn enter(
        &self,
        provider: &str,
        purpose: Purpose<'_>,
        since_ms: i64,
        limits: &AccountLimits,
    ) -> Entry {
        let mut slots = self.slots();
        let slot = slots.entry(provider.to_owned()).or_default();
        if slot.releasing {
            return Entry::Wait;
        }
        if slot.lock.is_some() {
            let older_elsewhere = slot.peer_since_ms.is_some_and(|theirs| theirs < since_ms);
            if older_elsewhere && matches!(purpose, Purpose::Chat(_)) {
                return Entry::Wait;
            }
            slot.users += 1;
            return Entry::Ready(std::mem::take(&mut slot.limits_imported));
        }
        let ours = slot
            .oldest_waiting_ms()
            .map_or(since_ms, |oldest| oldest.min(since_ms));
        if self
            .peer_waiting_since(provider)
            .is_some_and(|theirs| theirs < ours)
            || !self.take(provider, slot, limits)
        {
            return Entry::Wait;
        }
        slot.users += 1;
        Entry::Ready(std::mem::take(&mut slot.limits_imported))
    }

    fn take(&self, provider: &str, slot: &mut Slot, limits: &AccountLimits) -> bool {
        let Ok(file) = open_private(&self.dir.join(format!("{provider}.lock"))) else {
            return false;
        };
        if fs2::FileExt::try_lock_exclusive(&file).is_err() {
            return false;
        }
        if let Ok(saved) = std::fs::read(self.dir.join(format!("{provider}.json"))) {
            limits.import(provider, &saved);
            slot.saved = saved;
        }
        limits.guard.reload_pause(provider);
        slot.lock = Some(file);
        slot.peer_since_ms = None;
        slot.limits_imported = true;
        let _ = std::fs::remove_file(self.wanted_path(provider));
        slot.page_requested = false;
        slot.idle_since = Some(Instant::now());
        tracing::info!(provider, "provider lease taken");
        true
    }

    fn save(&self, provider: &str, slot: &mut Slot, limits: &AccountLimits) {
        if slot.lock.is_none() {
            return;
        }
        let current = limits.export(provider);
        if current == slot.saved || current.is_empty() {
            return;
        }
        let path = self.dir.join(format!("{provider}.json"));
        let tmp = self.dir.join(format!("{provider}.json.tmp"));
        let written = open_private(&tmp)
            .and_then(|mut file| {
                file.set_len(0)?;
                std::io::Write::write_all(&mut file, &current)
            })
            .and_then(|()| std::fs::rename(&tmp, &path));
        match written {
            Ok(()) => slot.saved = current,
            Err(_) => tracing::warn!(provider, "provider limits could not be saved"),
        }
    }

    /// Providers that are idle here and wanted elsewhere, marked as releasing.
    fn to_hand_over(&self, limits: &AccountLimits) -> Vec<String> {
        let mut ready = Vec::new();
        for (provider, slot) in self.slots().iter_mut() {
            if slot.releasing {
                continue;
            }
            if slot.lock.is_none() {
                // Requests that back off between two attempts still want it.
                self.write_wanted(provider, slot);
                continue;
            }
            self.save(provider, slot, limits);
            slot.peer_since_ms = self.peer_waiting_since(provider);
            let Some(theirs) = slot.peer_since_ms else {
                continue;
            };
            // An older request of this process is about to ask again.
            if slot.oldest_waiting_ms().is_some_and(|ours| ours <= theirs) {
                continue;
            }
            let idle = slot.users == 0 && slot.idle_since.is_none_or(|at| at.elapsed() >= SETTLE);
            if idle {
                slot.releasing = true;
                ready.push(provider.clone());
            }
        }
        ready
    }

    /// Without a closed page the lease stays: two pages on one account are
    /// worse than a wait. The next tick tries again.
    fn finish_hand_over(&self, provider: &str, closed: bool, limits: &AccountLimits) {
        if let Some(slot) = self.slots().get_mut(provider) {
            if closed {
                self.save(provider, slot, limits);
                slot.lock = None;
                slot.peer_since_ms = None;
                tracing::info!(provider, "provider lease handed over");
            } else {
                tracing::warn!(provider, "provider page did not close; lease kept");
            }
            slot.releasing = false;
        }
    }

    fn claim_page_request(&self, provider: &str) -> bool {
        self.slots().get_mut(provider).is_some_and(|slot| {
            slot.lock.is_some() && !std::mem::replace(&mut slot.page_requested, true)
        })
    }

    fn wanted_path(&self, provider: &str) -> PathBuf {
        self.dir
            .join(format!("{provider}.wanted-{}", self.instance))
    }

    fn ask_for(&self, provider: &str) {
        if let Some(slot) = self.slots().get(provider) {
            self.write_wanted(provider, slot);
        }
    }

    /// Two numbers: since when the oldest request waits, and until when this
    /// process means it.
    fn write_wanted(&self, provider: &str, slot: &Slot) {
        // Once the lock is ours there is nothing left to ask for.
        let Some(since) = slot.oldest_waiting_ms().filter(|_| slot.lock.is_none()) else {
            return;
        };
        let until = unix_ms() + WANTED_FRESH_MS;
        let _ = open_private(&self.wanted_path(provider)).and_then(|mut file| {
            std::io::Write::write_all(&mut file, format!("{since:020} {until:020}").as_bytes())
        });
    }

    /// When the longest-waiting other process started to wait, if any does.
    fn peer_waiting_since(&self, provider: &str) -> Option<i64> {
        let prefix = format!("{provider}.wanted-");
        let now = unix_ms();
        std::fs::read_dir(&self.dir)
            .ok()?
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix(&prefix))
                    .is_some_and(|instance| instance != self.instance)
            })
            .filter_map(|entry| {
                let text = std::fs::read_to_string(entry.path()).ok()?;
                let (since, until) = text.split_once(' ')?;
                let (since, until): (i64, i64) = (since.parse().ok()?, until.parse().ok()?);
                if now.saturating_sub(until) > 60_000 {
                    // Left by a process that is long gone.
                    let _ = std::fs::remove_file(entry.path());
                }
                (now <= until).then_some(since)
            })
            .min()
    }
}

/// Providers whose page should be open while this process serves.
pub(crate) fn warm_providers(cfg: &crate::config::AppConfig) -> Vec<String> {
    let mut seen = HashSet::new();
    cfg.providers
        .iter()
        .filter(|provider| provider.enabled && !provider.uses_oauth())
        .map(|provider| provider.name.clone())
        .filter(|name| seen.insert(name.clone()))
        .take(cfg.obscura.max_cached_provider_pages)
        .collect()
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().min(i64::MAX as u128) as i64
        })
}

fn restrict(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn open_private(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Two handles on one file must exclude each other, as two processes would.
fn locks_exclude_each_other(path: &Path) -> std::io::Result<bool> {
    let first = open_private(path)?;
    // Another process may be probing at this moment; its lock proves the same.
    if let Err(error) = fs2::FileExt::try_lock_exclusive(&first) {
        return Ok(error.kind() == ErrorKind::WouldBlock);
    }
    let second = open_private(path)?;
    Ok(fs2::FileExt::try_lock_exclusive(&second)
        .is_err_and(|error| error.kind() == ErrorKind::WouldBlock))
}

#[cfg(test)]
#[path = "provider_lease_tests.rs"]
mod tests;
