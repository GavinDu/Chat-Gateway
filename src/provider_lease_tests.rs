use super::*;
use crate::provider_guard::DailyCapReachedError;

/// One gateway process: its own view of the limits and its own leases.
struct Gateway {
    leases: ProviderLeases,
    limits: AccountLimits,
}

fn gateway(dir: &Path) -> Gateway {
    let limits = AccountLimits::new(ProviderGuard::default(), ProviderSessionRegistry::default());
    Gateway {
        leases: ProviderLeases::open(dir),
        limits,
    }
}

impl Gateway {
    async fn join(&self, timeout_ms: u64) -> anyhow::Result<ProviderUse> {
        let place = self.leases.place(Instant::now());
        self.leases
            .join(
                "chatgpt",
                Duration::from_millis(timeout_ms),
                Purpose::Chat(&place),
                &self.limits,
            )
            .await
    }

    fn keep(&self, pages: Arc<Pages>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(
            self.leases
                .clone()
                .keep(self.limits.clone(), vec!["chatgpt".into()], pages),
        )
    }

    async fn send(&self, cap: u32) -> anyhow::Result<()> {
        self.limits
            .guard
            .wait_for_request_slot("chatgpt", 1, cap)
            .await?;
        self.leases.save("chatgpt", &self.limits);
        Ok(())
    }
}

#[derive(Default)]
struct Pages {
    closed: std::sync::atomic::AtomicUsize,
    opened: std::sync::atomic::AtomicUsize,
    stuck: AtomicBool,
}

#[async_trait::async_trait]
impl ProviderPages for Pages {
    async fn close_page(&self, _: &str) -> anyhow::Result<()> {
        anyhow::ensure!(!self.stuck.load(Ordering::Acquire), "page is stuck");
        self.closed.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    async fn open_page(&self, _: &str) -> anyhow::Result<()> {
        self.opened.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    fn stopping(&self) -> bool {
        false
    }
}

fn temp() -> PathBuf {
    std::env::temp_dir().join(format!("cg-leases-{}", uuid::Uuid::new_v4()))
}

fn is_busy<T: std::fmt::Debug>(result: anyhow::Result<T>) -> bool {
    result
        .unwrap_err()
        .downcast_ref::<ProviderBusyError>()
        .is_some()
}

#[tokio::test]
async fn two_versions_never_use_one_provider_at_the_same_time() {
    let dir = temp();
    let (old, new) = (gateway(&dir), gateway(&dir));
    let pages = Arc::new(Pages::default());
    old.keep(pages.clone());

    let turn = old.join(50).await.unwrap();
    // The old version's turn is still running: the new one sees "busy".
    assert!(is_busy(new.join(700).await));
    assert_eq!(pages.closed.load(Ordering::Acquire), 0);
    assert!(!new.leases.holds("chatgpt"));

    // It ends: the new version gets the provider once the old page is closed.
    drop(turn);
    let turn = new.join(5_000).await.unwrap();
    assert!(turn.taken_over);
    assert_eq!(pages.closed.load(Ordering::Acquire), 1);
    assert!(!old.leases.holds("chatgpt"));
    assert!(is_busy(old.join(100).await));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_page_that_does_not_close_keeps_the_lease() {
    let dir = temp();
    let (old, new) = (gateway(&dir), gateway(&dir));
    let pages = Arc::new(Pages::default());
    pages.stuck.store(true, Ordering::Release);
    drop(old.join(50).await.unwrap());
    old.keep(pages);
    assert!(is_busy(new.join(1_200).await));
    assert!(old.leases.holds("chatgpt"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_daily_cap_counts_across_versions_and_restarts() {
    let dir = temp();
    let old = gateway(&dir);
    drop(old.join(50).await.unwrap());
    old.send(3).await.unwrap();
    old.send(3).await.unwrap();
    // A crash: nothing is handed over, the lock just disappears.
    drop(old);

    let new = gateway(&dir);
    let _turn = new.join(1_000).await.unwrap();
    new.send(3).await.unwrap();
    assert!(new
        .send(3)
        .await
        .unwrap_err()
        .downcast_ref::<DailyCapReachedError>()
        .is_some());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn pacing_continues_from_the_previous_versions_last_send() {
    let dir = temp();
    let old = gateway(&dir);
    drop(old.join(50).await.unwrap());
    old.limits
        .guard
        .wait_for_request_slot("chatgpt", 1_000, 10)
        .await
        .unwrap();
    old.leases.release_all(&old.limits);

    let new = gateway(&dir);
    let _turn = new.join(1_000).await.unwrap();
    let started = Instant::now();
    new.limits
        .guard
        .wait_for_request_slot("chatgpt", 1_000, 10)
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(700));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_idle_provider_is_not_written_again_and_again() {
    let dir = temp();
    let gateway = gateway(&dir);
    drop(gateway.join(50).await.unwrap());
    gateway.send(20).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let saved = || {
        gateway.leases.save("chatgpt", &gateway.limits);
        std::fs::metadata(dir.join("chatgpt.json"))
            .unwrap()
            .modified()
            .unwrap()
    };
    let first = saved();
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(saved(), first);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_block_cooldown_follows_the_account_until_a_success() {
    use crate::chat_backend::{GatewayError, GatewayErrorKind};
    let dir = temp();
    let old = gateway(&dir);
    drop(old.join(50).await.unwrap());
    old.limits.sessions.record_post_admission_failure(
        "chatgpt",
        &GatewayError::typed(GatewayErrorKind::ProviderBlocked, "blocked", true),
    );
    old.leases.release_all(&old.limits);

    let new = gateway(&dir);
    drop(new.join(1_000).await.unwrap());
    assert!(!new.limits.sessions.is_available("chatgpt"));
    let wait = new.limits.sessions.time_until_routable("chatgpt").unwrap();
    assert!(wait > Duration::from_secs(25 * 60), "{wait:?}");

    // Seen lifted by one version, lifted for the other.
    new.limits.sessions.record_success("chatgpt");
    new.leases.release_all(&new.limits);
    drop(old.join(1_000).await.unwrap());
    assert!(old.limits.sessions.is_available("chatgpt"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_ordinary_failure_is_not_held_against_the_next_version() {
    let dir = temp();
    let old = gateway(&dir);
    drop(old.join(50).await.unwrap());
    old.limits.sessions.record_probe_failure("chatgpt");
    old.leases.release_all(&old.limits);
    let new = gateway(&dir);
    drop(new.join(1_000).await.unwrap());
    assert!(new.limits.sessions.is_available("chatgpt"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn challenge_pauses_of_two_versions_do_not_erase_each_other() {
    let dir = temp();
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("pauses.json");
    let (a, b) = (ProviderGuard::default(), ProviderGuard::default());
    a.attach_pause_file(file.clone());
    b.attach_pause_file(file.clone());
    a.disable_provider("qwen", "challenge");
    b.disable_provider("mistral", "challenge");
    let restarted = ProviderGuard::default();
    restarted.attach_pause_file(file);
    assert!(restarted.provider_disabled_reason("qwen").is_some());
    assert!(restarted.provider_disabled_reason("mistral").is_some());

    a.reset_challenge("qwen").unwrap();
    restarted.reload_pause("qwen");
    assert!(restarted.provider_disabled_reason("qwen").is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_serving_version_warms_a_provider_when_the_old_one_exits() {
    let dir = temp();
    let (old, new) = (gateway(&dir), gateway(&dir));
    assert!(old.leases.hold_if_free("chatgpt", &old.limits));
    let pages = Arc::new(Pages::default());
    new.keep(pages.clone());
    tokio::time::sleep(Duration::from_millis(600)).await;
    old.leases.release_all(&old.limits);
    // Not serving yet: it must not take a provider just because it is free.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!new.leases.holds("chatgpt"));

    new.leases
        .inner
        .as_ref()
        .unwrap()
        .serving
        .store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(new.leases.holds("chatgpt"));
    assert_eq!(pages.opened.load(Ordering::Acquire), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_older_request_goes_first_even_when_the_holder_is_never_idle() {
    let dir = temp();
    let (old, new) = (gateway(&dir), gateway(&dir));
    new.keep(Arc::new(Pages::default()));
    old.keep(Arc::new(Pages::default()));
    let running = new.join(50).await.unwrap();
    // A request the replaced version accepted a minute ago wants the provider.
    let waiting = tokio::spawn(async move {
        let place = old.leases.place(Instant::now() - Duration::from_secs(60));
        let mut joined = None;
        // Short waits with pauses between them, like the chat handler's.
        for _ in 0..20 {
            let wait = Duration::from_millis(150);
            let purpose = Purpose::Chat(&place);
            if let Ok(provider_use) = old.leases.join("chatgpt", wait, purpose, &old.limits).await {
                joined = Some(provider_use);
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        joined.map(|provider_use| (provider_use, old))
    });
    tokio::time::sleep(Duration::from_millis(600)).await;
    // Newer requests line up behind it; work inside the running one does not.
    assert!(is_busy(new.join(300).await));
    drop(
        new.leases
            .join(
                "chatgpt",
                Duration::from_millis(50),
                Purpose::Change,
                &new.limits,
            )
            .await
            .unwrap(),
    );
    drop(running);
    let (provider_use, old) = waiting.await.unwrap().unwrap();
    assert!(provider_use.taken_over);
    assert!(old.leases.holds("chatgpt"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_cancelled_wait_leaves_no_request_behind() {
    let dir = temp();
    let (old, new) = (gateway(&dir), gateway(&dir));
    let _turn = old.join(50).await.unwrap();
    let waited = tokio::time::timeout(Duration::from_millis(300), new.join(10_000)).await;
    assert!(waited.is_err());
    assert!(old
        .leases
        .inner
        .as_ref()
        .unwrap()
        .peer_waiting_since("chatgpt")
        .is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn without_a_data_directory_every_provider_is_free() {
    let leases = ProviderLeases::default();
    assert!(!leases.enabled());
    assert!(leases.holds("chatgpt"));
    assert!(leases.held().is_empty());
}

#[cfg(unix)]
#[test]
fn lease_files_are_private_and_hold_only_numbers() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp();
    let gateway = gateway(&dir);
    assert!(gateway.leases.hold_if_free("chatgpt", &gateway.limits));
    gateway.leases.save("chatgpt", &gateway.limits);
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
        let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{:?}", entry.file_name());
    }
    let saved = std::fs::read_to_string(dir.join("chatgpt.json")).unwrap();
    assert_eq!(
        saved,
        r#"{"limits":null,"block_streak":0,"blocked_until_ms":null}"#
    );
    std::fs::remove_dir_all(dir).unwrap();
}
