//! Browser-thread event-loop lag (#1833).
//!
//! Every provider page lives on one current-thread runtime and `LocalSet`
//! (Obscura pages are `!Send`). Synchronous work on that thread, such as a
//! long `page.evaluate`, a heavy page script or V8 GC, delays every provider's
//! polling at once. This monitor ticks on the same `LocalSet` and records how
//! late each tick ran, so that head-of-line blocking is measured, not guessed.
//! It records durations only: no provider, page, URL or content.

use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior};

use crate::metrics::MetricsRegistry;

/// Tick period: small enough to see sub-second stalls, cheap at rest.
pub(super) const LOOP_LAG_TICK: Duration = Duration::from_millis(100);
/// Lag at or above this is counted as a stall and logged.
pub(super) const LOOP_STALL_WARN: Duration = Duration::from_secs(1);

/// Runs until the owning `LocalSet` is dropped.
pub(super) async fn monitor_loop_lag(metrics: MetricsRegistry, tick: Duration, stall: Duration) {
    let mut ticker = tokio::time::interval(tick);
    // After a stall, resume the cadence from now instead of firing a burst of
    // catch-up ticks that would each report the same stall again.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let scheduled = ticker.tick().await;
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
