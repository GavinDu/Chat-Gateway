//! Browser-thread event-loop lag (#1833).
//!
//! Every provider page lives on one current-thread runtime and `LocalSet`
//! (Obscura pages are `!Send`). Synchronous work on that thread, such as a
//! long `page.evaluate`, a heavy page script or V8 GC, delays every provider's
//! polling at once. This monitor ticks on the same `LocalSet` and records how
//! late each tick ran, so that head-of-line blocking is measured, not guessed.
//! It records durations only: no provider, page, URL or content.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior};

use crate::metrics::MetricsRegistry;

/// Tick period: small enough to see sub-second stalls, cheap at rest.
pub(super) const LOOP_LAG_TICK: Duration = Duration::from_millis(100);
/// Lag at or above this is counted as a stall and logged.
pub(super) const LOOP_STALL_WARN: Duration = Duration::from_secs(1);

/// How often the stall sampler checks the monitor's last tick.
const SAMPLER_PERIOD: Duration = Duration::from_millis(250);

/// The browser worker thread the sampler inspects (replaced on restart).
static BROWSER_THREAD: std::sync::Mutex<Option<std::thread::ThreadId>> =
    std::sync::Mutex::new(None);

/// Milliseconds since `sampler_epoch()` of the monitor's last tick; 0 = none.
static LAST_TICK_MS: AtomicU64 = AtomicU64::new(0);

fn sampler_epoch() -> std::time::Instant {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    *EPOCH.get_or_init(std::time::Instant::now)
}

fn now_ms() -> u64 {
    u64::try_from(sampler_epoch().elapsed().as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

/// Start (once per process) a thread that notices a stall while it is still
/// in progress and logs what the browser thread is doing (#1912): the
/// synchronous engine op and the executing script frames. The monitor can
/// only report a stall after it ended, when the culprit is gone.
/// Call on the browser worker thread.
pub(super) fn spawn_stall_sampler(stall: Duration) {
    if let Ok(mut thread) = BROWSER_THREAD.lock() {
        *thread = Some(std::thread::current().id());
    }
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("browser-stall-sampler".into())
            .spawn(move || {
                let mut sampled_tick = 0;
                loop {
                    std::thread::sleep(SAMPLER_PERIOD);
                    let Some(thread) = BROWSER_THREAD.lock().ok().and_then(|thread| *thread) else {
                        continue;
                    };
                    let last = LAST_TICK_MS.load(Ordering::Relaxed);
                    if let Some(behind) =
                        stall_in_progress(last, now_ms(), &mut sampled_tick, stall)
                    {
                        tracing::warn!(
                            stalled_ms = u64::try_from(behind.as_millis()).unwrap_or(u64::MAX),
                            "browser thread stall in progress; sampling"
                        );
                        obscura_js::cdp_watchdog::log_stall_snapshot(thread, behind);
                    }
                }
            });
    });
}

/// One sample per stall: returns how long the monitor has been silent when
/// that exceeds `stall` and this silence has not been sampled yet.
fn stall_in_progress(
    last: u64,
    now: u64,
    sampled_tick: &mut u64,
    stall: Duration,
) -> Option<Duration> {
    if last == 0 || last == *sampled_tick {
        return None;
    }
    let behind = Duration::from_millis(now.saturating_sub(last));
    if behind < stall {
        return None;
    }
    *sampled_tick = last;
    Some(behind)
}

/// Runs until the owning `LocalSet` is dropped.
pub(super) async fn monitor_loop_lag(metrics: MetricsRegistry, tick: Duration, stall: Duration) {
    let mut ticker = tokio::time::interval(tick);
    // After a stall, resume the cadence from now instead of firing a burst of
    // catch-up ticks that would each report the same stall again.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let scheduled = ticker.tick().await;
        LAST_TICK_MS.store(now_ms(), Ordering::Relaxed);
        let lag = Instant::now().saturating_duration_since(scheduled);
        let stalled = lag >= stall;
        metrics
            .record_browser_loop_lag(u64::try_from(lag.as_micros()).unwrap_or(u64::MAX), stalled);
        if stalled {
            tracing::warn!(
                lag_ms = u64::try_from(lag.as_millis()).unwrap_or(u64::MAX),
                "browser thread event loop stalled; all provider pages were blocked"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    fn lag_count_and_stalls(metrics: &MetricsRegistry) -> (u64, u64, f64) {
        let text = metrics.render_with_provider_states(&[]);
        let value = |prefix: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(prefix))
                .unwrap()
                .trim()
                .to_owned()
        };
        (
            value("gateway_browser_loop_lag_seconds_count ")
                .parse()
                .unwrap(),
            value("gateway_browser_loop_stalls_total ").parse().unwrap(),
            value("gateway_browser_loop_lag_max_seconds ")
                .parse()
                .unwrap(),
        )
    }

    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn capture_logs(captured: &Captured) -> tracing::subscriber::DefaultGuard {
        let writer = captured.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        )
    }

    #[test]
    fn one_sample_per_stall_only_after_the_threshold() {
        let mut sampled = 0;
        let stall = Duration::from_millis(1_000);
        assert_eq!(
            stall_in_progress(0, 5_000, &mut sampled, stall),
            None,
            "no tick yet"
        );
        assert_eq!(
            stall_in_progress(4_500, 5_000, &mut sampled, stall),
            None,
            "fresh tick"
        );
        assert_eq!(
            stall_in_progress(3_500, 5_000, &mut sampled, stall),
            Some(Duration::from_millis(1_500))
        );
        assert_eq!(
            stall_in_progress(3_500, 6_000, &mut sampled, stall),
            None,
            "same stall once"
        );
        assert_eq!(
            stall_in_progress(7_000, 8_200, &mut sampled, stall),
            Some(Duration::from_millis(1_200)),
            "a later stall is sampled again"
        );
    }

    /// While a page script blocks the thread, a snapshot from another thread
    /// names the executing function and script, without stopping it; with
    /// no JavaScript running it says so instead.
    #[tokio::test(flavor = "current_thread")]
    async fn stall_snapshot_names_the_blocking_script_frames() {
        let captured = Captured::default();
        let _guard = capture_logs(&captured);
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,%3Chtml%3E%3Cbody%3E%3C/body%3E%3C/html%3E")
            .await
            .unwrap();

        let browser_thread = std::thread::current().id();
        let sampler_logs = captured.clone();
        let sampler = std::thread::spawn(move || {
            let _guard = capture_logs(&sampler_logs);
            std::thread::sleep(Duration::from_millis(250));
            obscura_js::cdp_watchdog::log_stall_snapshot(
                browser_thread,
                Duration::from_millis(250),
            );
        });
        let finished = page.evaluate(
            "(function cgSyntheticBusyLoop() { const t = Date.now(); while (Date.now() - t < 800) {} return 7; })()",
        );
        sampler.join().unwrap();
        assert_eq!(
            finished.as_f64(),
            Some(7.0),
            "the snapshot never stops the script"
        );
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let stack = text
            .lines()
            .find(|line| line.contains("browser stall stack"))
            .unwrap_or_else(|| panic!("no stack line: {text}"));
        assert!(stack.contains("cgSyntheticBusyLoop@"), "{stack}");

        captured.0.lock().unwrap().clear();
        let sampler_logs = captured.clone();
        let sampler = std::thread::spawn(move || {
            let _guard = capture_logs(&sampler_logs);
            std::thread::sleep(Duration::from_millis(100));
            obscura_js::cdp_watchdog::log_stall_snapshot(
                browser_thread,
                Duration::from_millis(100),
            );
        });
        // Host code blocking the thread, no JavaScript running.
        std::thread::sleep(Duration::from_millis(400));
        sampler.join().unwrap();
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("no JavaScript executing"), "{text}");
        assert!(!text.contains("browser stall stack"), "{text}");
        // The isolate services its queued interrupt later, outside the window.
        let _ = page.evaluate("1");
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(
            !text.contains("browser stall stack"),
            "late interrupt stays silent: {text}"
        );
    }

    /// A blocking script on one page delays another page's due poll, and the
    /// monitor attributes that delay as loop lag.
    #[tokio::test(flavor = "current_thread")]
    async fn blocking_script_on_one_page_is_seen_as_loop_lag_for_others() {
        let metrics = MetricsRegistry::default();
        tokio::task::LocalSet::new()
            .run_until(async {
                let browser = obscura_core::Browser::builder()
                    .stealth(false)
                    .build()
                    .unwrap();
                let mut busy = browser.new_page().await.unwrap();
                let mut other = browser.new_page().await.unwrap();
                let blank = "data:text/html,%3Chtml%3E%3Cbody%3E%3C/body%3E%3C/html%3E";
                busy.goto(blank).await.unwrap();
                other.goto(blank).await.unwrap();

                let monitor = tokio::task::spawn_local(monitor_loop_lag(
                    metrics.clone(),
                    Duration::from_millis(20),
                    Duration::from_millis(250),
                ));
                // The other page's poll, due every 20 ms; record its worst gap.
                let worst_poll_gap = Rc::new(Cell::new(Duration::ZERO));
                let gap = worst_poll_gap.clone();
                let poller = tokio::task::spawn_local(async move {
                    let mut last = Instant::now();
                    loop {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let _ = other.evaluate("document.body.childElementCount");
                        let now = Instant::now();
                        gap.set(gap.get().max(now - last));
                        last = now;
                    }
                });

                tokio::time::sleep(Duration::from_millis(120)).await;
                // CI machines may pause the thread on their own; compare deltas.
                let (_, stalls_before, _) = lag_count_and_stalls(&metrics);

                // Synchronous 400 ms page script on the shared thread.
                let started = std::time::Instant::now();
                let _ = busy.evaluate("const t = Date.now(); while (Date.now() - t < 400) {} 1");
                assert!(started.elapsed() >= Duration::from_millis(390));
                tokio::time::sleep(Duration::from_millis(120)).await;

                let (count, stalls, max) = lag_count_and_stalls(&metrics);
                assert!(count >= 5, "monitor ticks were recorded: {count}");
                assert!(stalls > stalls_before, "the blocking script is a stall");
                assert!(max >= 0.35, "max lag reflects the blocking script: {max}");
                assert!(
                    worst_poll_gap.get() >= Duration::from_millis(350),
                    "the other page's poll was blocked too: {:?}",
                    worst_poll_gap.get()
                );
                monitor.abort();
                poller.abort();
            })
            .await;
    }
}
