//! Content-free observations for one ChatGPT browser attempt. This records
//! partial scope lifetimes on cancellation; it never certifies a successful send.
use crate::{
    chat_backend::AttemptCorrelation,
    metaai_timing::Step,
    provider_state::{ExecutionEpoch, ProviderSessionRegistry},
    providers::common::ResponseProbe,
};
#[path = "native_receipts.rs"]
mod native_receipts;
pub(crate) use native_receipts::ReceiptLayer;
use serde::Serialize;
#[cfg(test)]
use std::cell::RefCell;
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

tokio::task_local! { static ACTIVE: Arc<Context>; }

/// Shared by one gateway's tracing layer and browser attempts. Weak entries
/// let native events join across tasks without keeping an attempt alive.
#[derive(Clone, Default)]
pub(crate) struct ReceiptRegistry(Arc<Mutex<BTreeMap<u128, Weak<Context>>>>);

impl ReceiptRegistry {
    fn record(&self, receipt: native_receipts::ReceiptEvent) {
        let Some(token) = receipt.token else {
            return;
        };
        let owner = self
            .0
            .lock()
            .ok()
            .and_then(|active| active.get(&token).and_then(Weak::upgrade));
        let Some(owner) = owner else {
            return;
        };
        let Ok(mut s) = owner.state.try_lock() else {
            Context::bump(&owner.dropped_updates);
            return;
        };
        if !owner.finished.load(Ordering::Acquire)
            && !owner.dispatch_collision.load(Ordering::Acquire)
            && !s.page_binding_conflict
            && !s.native_dispatch_token_conflict
            && s.native_dispatch_token == Some(token)
            && s.page_binding.as_ref().is_some_and(PageBinding::is_current)
        {
            s.native_receipts.record(receipt);
        }
    }
}

const MAX_RECEIPT_ATTEMPTS: usize = 64;
const MAX_US: u64 = 1_800_000_000;
const MAX_COUNT: u64 = 1_000_000;
fn elapsed(start: Instant) -> u64 {
    start.elapsed().as_micros().min(MAX_US as u128) as u64
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Queue,
    PageRestore,
    Navigation,
    AccountReadiness,
    ComposerReady,
    ModelSelection,
    EntryGuards,
    Baseline,
    Submission,
    FirstContent,
    AfterContent,
    SessionSnapshot,
}
impl Stage {
    fn label(self) -> &'static str {
        match self {
            Self::Queue => "operation_admission",
            Self::PageRestore => "page_restore",
            Self::Navigation => "navigation",
            Self::AccountReadiness => "account_readiness",
            Self::ComposerReady => "composer_ready",
            Self::ModelSelection => "model_selection",
            Self::EntryGuards => "entry_guards",
            Self::Baseline => "baseline",
            Self::Submission => "submission",
            Self::FirstContent => "first_content",
            Self::AfterContent => "after_content",
            Self::SessionSnapshot => "session_snapshot",
        }
    }
}
#[derive(Clone, Default, Serialize)]
struct Timing {
    count: u64,
    sum_us: u64,
    max_us: u64,
}
impl Timing {
    fn add(&mut self, us: u64) {
        self.count = self.count.saturating_add(1).min(MAX_COUNT);
        self.sum_us = self.sum_us.saturating_add(us).min(MAX_US);
        self.max_us = self.max_us.max(us.min(MAX_US));
    }
}
// Host-issued identity, not a provider thread or account identifier. Capture
// the exact lease once; never re-label an old attempt using the current page.
struct PageBinding {
    correlation: Option<AttemptCorrelation>,
    worker_id: uuid::Uuid,
    page_id: uuid::Uuid,
    lease_generation: u64,
    execution_epoch: Option<ExecutionEpoch>,
    registry: ProviderSessionRegistry,
}
impl PageBinding {
    fn is_current(&self) -> bool {
        self.execution_epoch
            .is_some_and(|epoch| self.registry.execution_epoch("chatgpt") == Some(epoch))
    }

    fn report(&self) -> serde_json::Value {
        let epoch_status = match self.execution_epoch {
            None => "not_available",
            Some(epoch) => match self.registry.execution_epoch("chatgpt") {
                Some(current) if current == epoch => "current",
                Some(_) => "stale",
                None => "not_available",
            },
        };
        serde_json::json!({
            "worker_id": self.worker_id.to_string(),
            "page_id": self.page_id.to_string(),
            "lease_generation": self.lease_generation,
            "request_id": self.correlation.map(|ids| ids.request_id.to_string()),
            "attempt_id": self.correlation.map(|ids| ids.attempt_id.to_string()),
            "execution_epoch_at_report": epoch_status,
        })
    }
}

struct Observation {
    sequence: Option<u64>,
    page_binding: Option<PageBinding>,
    page_binding_conflict: bool,
    native_dispatch_token: Option<u128>,
    native_dispatch_token_conflict: bool,
    native_receipts: native_receipts::Aggregate,
    command_queue_us: u64,
    consumer_cancelled: bool,
    content_evidence: &'static str,
    started: Instant,
    stage: Stage,
    stage_started: Instant,
    phases: BTreeMap<&'static str, Timing>,
    steps: BTreeMap<&'static str, Timing>,
    pending: BTreeMap<u64, (&'static str, Instant)>,
    next_id: u64,
    baseline: Option<Sample>,
    recent: VecDeque<Sample>,
    polls: u64,
    poll_streaming_seen: bool,
    poll_affordance_seen: bool,
    poll_nonbaseline_text_seen: bool,
    max_poll_response_count: usize,
    max_poll_populated_count: usize,
    first_content_seen: bool,
    terminal_attempted: bool,
    submission_returned: bool,
}
impl Observation {
    fn new(sequence: Option<u64>) -> Self {
        let now = Instant::now();
        Self {
            sequence,
            page_binding: None,
            page_binding_conflict: false,
            native_dispatch_token: None,
            native_dispatch_token_conflict: false,
            native_receipts: native_receipts::Aggregate::default(),
            command_queue_us: 0,
            consumer_cancelled: false,
            content_evidence: "none",
            started: now,
            stage: Stage::Queue,
            stage_started: now,
            phases: BTreeMap::new(),
            steps: BTreeMap::new(),
            pending: BTreeMap::new(),
            next_id: 0,
            baseline: None,
            recent: VecDeque::new(),
            polls: 0,
            poll_streaming_seen: false,
            poll_affordance_seen: false,
            poll_nonbaseline_text_seen: false,
            max_poll_response_count: 0,
            max_poll_populated_count: 0,
            first_content_seen: false,
            terminal_attempted: false,
            submission_returned: false,
        }
    }
    fn transition(&mut self, stage: Stage) {
        if self.stage == stage {
            return;
        }
        self.phases
            .entry(self.stage.label())
            .or_default()
            .add(elapsed(self.stage_started));
        self.stage = stage;
        self.stage_started = Instant::now();
    }
    fn report(&self, returned: bool, registry_collision: bool) -> serde_json::Value {
        let mut phases = self.phases.clone();
        phases
            .entry(self.stage.label())
            .or_default()
            .add(elapsed(self.stage_started));
        let mut steps = self.steps.clone();
        for (label, start) in self.pending.values() {
            steps.entry(label).or_default().add(elapsed(*start));
        }
        let binding_status = if self.page_binding_conflict {
            "conflicting_binding"
        } else if self.page_binding.is_some() {
            "bound"
        } else {
            "not_bound"
        };
        let dispatch_conflict = self.native_dispatch_token_conflict || registry_collision;
        let dispatch_status = if dispatch_conflict {
            "conflicting_token"
        } else if self.native_dispatch_token.is_some() {
            "bound"
        } else {
            "not_bound"
        };
        let receipt_binding_current = !self.page_binding_conflict
            && !dispatch_conflict
            && self
                .page_binding
                .as_ref()
                .is_some_and(PageBinding::is_current);
        let receipts = (receipt_binding_current && !self.native_receipts.is_empty())
            .then_some(&self.native_receipts);
        let native_status = if receipts.is_some() {
            "joined"
        } else {
            "not_joined"
        };
        let javascript_status = if receipts.is_some_and(|r| r.js_branch_observed()) {
            "native_branch_result_joined"
        } else {
            "not_joined"
        };
        serde_json::json!({"schema_version":1,"provider":"chatgpt","sequence":self.sequence,"page_binding_status":binding_status,
            "page_binding":if self.page_binding_conflict { None } else { self.page_binding.as_ref().map(PageBinding::report) },"sequence_available":self.sequence.is_some(),"command_queue_us":self.command_queue_us,"consumer_cancelled":self.consumer_cancelled,"scope":"browser_attempt","future_returned":returned,
            "last_stage":self.stage.label(),"elapsed_us":elapsed(self.started),"phases":phases,"steps":steps,
            "baseline":self.baseline,"recent_samples":self.recent,"polls":self.polls,
            "poll_streaming_seen":self.poll_streaming_seen,"poll_affordance_seen":self.poll_affordance_seen,
            "poll_nonbaseline_text_seen":self.poll_nonbaseline_text_seen,"max_poll_response_count":self.max_poll_response_count,"max_poll_populated_count":self.max_poll_populated_count,
            "submission_returned":self.submission_returned,"first_content_seen":self.first_content_seen,
            "terminal_attempted":self.terminal_attempted,"content_evidence":self.content_evidence,"timing_semantics":"scope_lifetime_including_cancellation",
            "native_dispatch_token_status":dispatch_status,
            "native_dispatch_token":self.native_dispatch_token.filter(|_| !dispatch_conflict).map(|token| format!("{token:032x}")),
            "native_stream_receipts":native_status,"javascript_stream_receipts":javascript_status,"websocket_receipts":"not_joined",
            "native_stream_summary":receipts})
    }
}
struct Context {
    state: Mutex<Observation>,
    sequence: Option<u64>,
    dropped_steps: AtomicU64,
    dropped_updates: AtomicU64,
    receipts: ReceiptRegistry,
    receipt_registration: OnceLock<u128>,
    dispatch_collision: AtomicBool,
    finished: AtomicBool,
}
impl Context {
    fn new(sequence: Option<u64>, receipts: ReceiptRegistry) -> Self {
        let state = Observation::new(sequence);
        let sequence = state.sequence;
        Self {
            state: Mutex::new(state),
            sequence,
            dropped_steps: AtomicU64::new(0),
            dropped_updates: AtomicU64::new(0),
            receipts,
            receipt_registration: OnceLock::new(),
            dispatch_collision: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        }
    }
    fn bump(counter: &AtomicU64) {
        let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            (value < MAX_COUNT).then_some(value + 1)
        });
    }
}

fn update(f: impl FnOnce(&mut Observation)) {
    let _ = ACTIVE.try_with(|state| {
        if let Ok(mut data) = state.state.try_lock() {
            f(&mut data);
        } else {
            Context::bump(&state.dropped_updates);
        }
    });
}
pub(crate) fn bind_page(
    correlation: Option<AttemptCorrelation>,
    worker_id: uuid::Uuid,
    page_id: uuid::Uuid,
    lease_generation: u64,
    execution_epoch: Option<ExecutionEpoch>,
    registry: ProviderSessionRegistry,
) {
    update(|s| {
        if s.page_binding.is_some() {
            s.page_binding_conflict = true;
            return;
        }
        s.page_binding = Some(PageBinding {
            correlation,
            worker_id,
            page_id,
            lease_generation,
            execution_epoch,
            registry,
        });
    });
}

/// A dispatch token is only a log join key. Its presence does not mean that
/// a native request occurred or that a receipt was delivered into this report.
pub(crate) fn native_dispatch_token(token: u128) {
    let _ = ACTIVE.try_with(|owner| {
        let Ok(mut s) = owner.state.try_lock() else {
            Context::bump(&owner.dropped_updates);
            return;
        };
        if s.native_dispatch_token_conflict || owner.dispatch_collision.load(Ordering::Acquire) {
            return;
        }
        match s.native_dispatch_token {
            Some(existing) if existing == token => return,
            Some(_) => {
                s.native_dispatch_token = None;
                s.native_dispatch_token_conflict = true;
                return;
            }
            None => s.native_dispatch_token = Some(token),
        }
        let Ok(mut attempts) = owner.receipts.0.lock() else {
            Context::bump(&owner.dropped_updates);
            return;
        };
        if let Some(previous) = attempts.get(&token).and_then(Weak::upgrade) {
            // Invalidate both owners even if the other observation is borrowed.
            previous.dispatch_collision.store(true, Ordering::Release);
            s.native_dispatch_token = None;
            s.native_dispatch_token_conflict = true;
            return;
        }
        attempts.retain(|_, owner| owner.strong_count() != 0);
        if attempts.len() >= MAX_RECEIPT_ATTEMPTS || owner.receipt_registration.set(token).is_err()
        {
            Context::bump(&owner.dropped_updates);
            return;
        }
        attempts.insert(token, Arc::downgrade(owner));
    });
}

pub(crate) fn command_queue(duration: Duration) {
    update(|s| s.command_queue_us = duration.as_micros().min(MAX_US as u128) as u64);
}
pub(crate) fn consumer_cancelled() {
    update(|s| s.consumer_cancelled = true);
}
pub(crate) fn stage(stage: Stage) {
    update(|s| s.transition(stage));
}
pub(crate) fn baseline(probe: &ResponseProbe) {
    update(|s| s.baseline = Some(sample(probe, None)));
}
pub(crate) fn poll(probe: &ResponseProbe, baseline: Option<&str>) {
    update(|s| {
        s.polls = s.polls.saturating_add(1).min(MAX_COUNT);
        if s.recent.len() == 8 {
            s.recent.pop_front();
        }
        let point = sample(probe, baseline);
        s.poll_streaming_seen |= point.streaming;
        s.poll_affordance_seen |= point.post_answer_affordance;
        s.poll_nonbaseline_text_seen |= point.text_present && !point.matches_baseline;
        s.max_poll_response_count = s.max_poll_response_count.max(point.count);
        s.max_poll_populated_count = s.max_poll_populated_count.max(point.populated_count);
        s.recent.push_back(point);
    });
}
pub(crate) fn first_content() {
    update(|s| {
        s.first_content_seen = true;
        s.content_evidence = "fresh_delta";
    });
}
pub(crate) fn verified_identical_reply() {
    update(|s| {
        s.first_content_seen = true;
        s.content_evidence = "verified_identical_reply";
    });
}
pub(crate) fn terminal_attempted() {
    update(|s| s.terminal_attempted = true);
}
pub(crate) fn submission_returned() {
    update(|s| s.submission_returned = true);
}

pub(crate) struct StepGuard {
    state: Arc<Context>,
    id: u64,
}
pub(crate) fn start_step(step: Step) -> Option<StepGuard> {
    ACTIVE
        .try_with(|state| {
            let mut s = match state.state.try_lock() {
                Ok(s) => s,
                Err(_) => {
                    Context::bump(&state.dropped_updates);
                    return None;
                }
            };
            if s.pending.len() >= 64 {
                Context::bump(&state.dropped_steps);
                return None;
            }
            s.next_id = match s.next_id.checked_add(1) {
                Some(id) => id,
                None => {
                    Context::bump(&state.dropped_steps);
                    return None;
                }
            };
            let id = s.next_id;
            s.pending.insert(id, (step.label(), Instant::now()));
            Some(StepGuard {
                state: state.clone(),
                id,
            })
        })
        .ok()
        .flatten()
}
impl Drop for StepGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = self.state.state.try_lock() {
            if let Some((label, start)) = s.pending.remove(&self.id) {
                s.steps.entry(label).or_default().add(elapsed(start));
            }
        } else {
            Context::bump(&self.state.dropped_updates);
        }
    }
}
struct Reporter {
    state: Arc<Context>,
    returned: bool,
    sink: Rc<dyn Fn(serde_json::Value)>,
}
impl Drop for Reporter {
    fn drop(&mut self) {
        // Unregister before publishing the report, even on cancellation.
        self.state.finished.store(true, Ordering::Release);
        if let Some(token) = self.state.receipt_registration.get() {
            let _ = self
                .state
                .receipts
                .0
                .lock()
                .map(|mut attempts| attempts.remove(token));
        }
        let incomplete = self.state.sequence.is_none()
            || self.state.dropped_steps.load(Ordering::Relaxed) > 0
            || self.state.dropped_updates.load(Ordering::Relaxed) > 0;
        let registry_collision = self.state.dispatch_collision.load(Ordering::Acquire);
        let mut report = match self.state.state.try_lock() {
            Ok(s) => {
                let mut report = s.report(self.returned, registry_collision);
                if s.page_binding_conflict
                    || s.native_dispatch_token_conflict
                    || registry_collision
                    || s.native_receipts.rejected_events > 0
                    || (!s.native_receipts.is_empty() && report["native_stream_summary"].is_null())
                {
                    report["observation_incomplete"] = true.into();
                }
                report
            }
            Err(_) => {
                serde_json::json!({"schema_version":1,"provider":"chatgpt","scope":"browser_attempt","sequence":self.state.sequence,"sequence_available":self.state.sequence.is_some(),
                "future_returned":self.returned,"observation_incomplete":true,"reporting_error":"state_borrowed"})
            }
        };
        if report.get("observation_incomplete").is_none() {
            report["observation_incomplete"] = incomplete.into();
        }
        report["dropped_steps"] = self.state.dropped_steps.load(Ordering::Relaxed).into();
        report["dropped_updates"] = self.state.dropped_updates.load(Ordering::Relaxed).into();
        (self.sink)(report);
    }
}
#[cfg(test)]
async fn with_sequence<F: Future>(
    sequence: Option<u64>,
    future: F,
    sink: Rc<dyn Fn(serde_json::Value)>,
) -> F::Output {
    with_receipt_registry(sequence, ReceiptRegistry::default(), future, sink).await
}

async fn with_receipt_registry<F: Future>(
    sequence: Option<u64>,
    receipts: ReceiptRegistry,
    future: F,
    sink: Rc<dyn Fn(serde_json::Value)>,
) -> F::Output {
    let state = Arc::new(Context::new(sequence, receipts));
    let mut reporter = Reporter {
        state: state.clone(),
        returned: false,
        sink,
    };
    let output = ACTIVE.scope(state, future).await;
    reporter.returned = true;
    output
}
#[cfg(test)]
pub(crate) async fn with_native_receipt_fixture<F: Future>(
    token: u128,
    future: F,
) -> serde_json::Value {
    use tracing_subscriber::prelude::*;

    let reports = Rc::new(RefCell::new(Vec::new()));
    let sink = reports.clone();
    let registry = ProviderSessionRegistry::default();
    // Retain a single registered dispatcher across concurrent engine fixtures.
    // Dropping per-fixture subscribers churns tracing's global callsite cache.
    // Distinct dispatch tokens still isolate each attempt in the registry.
    static FIXTURE_DISPATCH: OnceLock<(ReceiptRegistry, tracing::Dispatch)> = OnceLock::new();
    let (receipts, dispatch) = FIXTURE_DISPATCH.get_or_init(|| {
        let receipts = ReceiptRegistry::default();
        let subscriber = tracing_subscriber::registry().with(ReceiptLayer(receipts.clone()));
        (receipts, tracing::Dispatch::new(subscriber))
    });
    // These fixtures use a current-thread runtime; include local engine tasks.
    let _subscriber = tracing::dispatcher::set_default(dispatch);
    with_receipt_registry(
        Some(1),
        receipts.clone(),
        async {
            bind_page(
                None,
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                1,
                registry.execution_epoch("chatgpt"),
                registry,
            );
            native_dispatch_token(token);
            future.await;
        },
        Rc::new(move |report| sink.borrow_mut().push(report)),
    )
    .await;
    let report = reports.borrow_mut().pop().expect("fixture attempt report");
    report
}

#[cfg(test)]
pub(crate) fn native_receipt_fixture_snapshot() -> serde_json::Value {
    ACTIVE.with(|context| {
        context
            .state
            .lock()
            .unwrap()
            .report(false, context.dispatch_collision.load(Ordering::Acquire))
    })
}

#[cfg(test)]
async fn with_sink<F: Future>(future: F, sink: Rc<dyn Fn(serde_json::Value)>) -> F::Output {
    with_sequence(Some(1), future, sink).await
}
pub(crate) async fn scope<F: Future>(
    metrics: crate::metrics::MetricsRegistry,
    future: F,
) -> F::Output {
    with_receipt_registry(
        metrics.next_chatgpt_attempt_sequence(),
        metrics.chatgpt_receipts.clone(),
        future,
        Rc::new(|report| {
            tracing::info!(observation = %report, "ChatGPT browser attempt observation (content-free)");
        }),
    )
    .await
}

#[derive(Clone, Default, Serialize, Debug)]
pub(super) struct Sample {
    count: usize,
    populated_count: usize,
    text_bytes: usize,
    text_present: bool,
    matches_baseline: bool,
    streaming: bool,
    post_answer_affordance: bool,
    challenge: bool,
}
pub(super) fn sample(probe: &ResponseProbe, baseline: Option<&str>) -> Sample {
    Sample {
        count: probe.count.min(4096),
        populated_count: probe.populated_count.min(4096),
        text_bytes: probe
            .text
            .as_ref()
            .map(|t| t.len().min(1048576))
            .unwrap_or(0),
        text_present: probe.text.as_ref().map(|t| !t.is_empty()).unwrap_or(false),
        matches_baseline: matches!(baseline,Some(b) if probe.text.as_deref()==Some(b)),
        streaming: probe.streaming,
        post_answer_affordance: probe.post_answer_affordance,
        challenge: probe.challenge,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metaai_timing::Timer;
    use std::time::Duration;
    #[tokio::test]
    async fn page_binding_retains_identity_when_execution_epoch_rotates() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        let registry = ProviderSessionRegistry::default();
        let epoch = registry.execution_epoch("chatgpt");
        let request_id = uuid::Uuid::new_v4();
        let attempt_id = uuid::Uuid::new_v4();
        let worker_id = uuid::Uuid::new_v4();
        let page_id = uuid::Uuid::new_v4();
        with_sink(
            async {
                bind_page(
                    Some(AttemptCorrelation {
                        request_id,
                        attempt_id,
                    }),
                    worker_id,
                    page_id,
                    7,
                    epoch,
                    registry.clone(),
                );
                registry.rotate_execution_epoch("chatgpt");
            },
            Rc::new(move |report| sink.borrow_mut().push(report)),
        )
        .await;
        let reports = reports.borrow();
        let report = &reports[0];
        assert_eq!(report["page_binding_status"], "bound");
        let binding = &report["page_binding"];
        assert_eq!(binding["request_id"], request_id.to_string());
        assert_eq!(binding["attempt_id"], attempt_id.to_string());
        assert_eq!(binding["worker_id"], worker_id.to_string());
        assert_eq!(binding["page_id"], page_id.to_string());
        assert_eq!(binding["lease_generation"], 7);
        assert_eq!(binding["execution_epoch_at_report"], "stale");
        assert_eq!(report["native_stream_receipts"], "not_joined");
        assert_eq!(report["websocket_receipts"], "not_joined");
    }

    #[tokio::test]
    async fn parallel_page_bindings_are_isolated_and_missing_epoch_is_explicit() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let a = reports.clone();
        let b = reports.clone();
        let registry = ProviderSessionRegistry::default();
        let worker = uuid::Uuid::new_v4();
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        tokio::join!(
            with_sequence(
                Some(1),
                async {
                    bind_page(
                        None,
                        worker,
                        first,
                        1,
                        registry.execution_epoch("chatgpt"),
                        registry.clone(),
                    );
                    tokio::task::yield_now().await;
                },
                Rc::new(move |report| a.borrow_mut().push(report)),
            ),
            with_sequence(
                Some(2),
                async {
                    bind_page(None, worker, second, 2, None, registry.clone());
                    tokio::task::yield_now().await;
                },
                Rc::new(move |report| b.borrow_mut().push(report)),
            ),
        );
        let reports = reports.borrow();
        for report in reports.iter() {
            let binding = &report["page_binding"];
            assert!(binding["request_id"].is_null());
            assert!(binding["attempt_id"].is_null());
            if report["sequence"] == 1 {
                assert_eq!(binding["page_id"], first.to_string());
                assert_eq!(binding["execution_epoch_at_report"], "current");
            } else {
                assert_eq!(report["sequence"], 2);
                assert_eq!(binding["page_id"], second.to_string());
                assert_eq!(binding["execution_epoch_at_report"], "not_available");
            }
        }
        assert_eq!(reports.len(), 2);
    }

    #[tokio::test]
    async fn native_dispatch_token_is_log_join_key_not_receipt_evidence() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        with_sink(
            async { native_dispatch_token(42) },
            Rc::new(move |report| sink.borrow_mut().push(report)),
        )
        .await;
        let reports = reports.borrow();
        assert_eq!(
            reports[0]["native_dispatch_token"],
            "0000000000000000000000000000002a"
        );
        assert_eq!(reports[0]["native_stream_receipts"], "not_joined");
    }

    fn emit_native_fixture(
        receipts: &ReceiptRegistry,
        token: u128,
        sequence: u64,
        stage: &str,
        bytes: u64,
    ) {
        use tracing_subscriber::prelude::*;
        let subscriber = tracing_subscriber::registry().with(ReceiptLayer(receipts.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "chat_gateway::native_stream_receipt",
                scope = "native_resource_dispatch_bound",
                dispatch_token = ?Some(format!("{token:032x}")),
                stream_sequence = sequence, document_generation = 3u64,
                transport = "reqwest", status = 200u16, content_type = "event_stream",
                stage, offset_us = 5u64, reads = 1u64, bytes,
                outstanding_reads = 0u64, peak_outstanding_reads = 1u64,
                rejected_reads = 0u64, cancellation_source = "not_observed",
                "fixture");
        });
    }

    #[tokio::test]
    async fn native_receipt_events_join_only_current_attempt_and_bounded_resource() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        let registry = ProviderSessionRegistry::default();
        let token = uuid::Uuid::new_v4().as_u128();
        let receipts = ReceiptRegistry::default();
        with_receipt_registry(
            Some(1),
            receipts.clone(),
            async {
                bind_page(
                    None,
                    uuid::Uuid::new_v4(),
                    uuid::Uuid::new_v4(),
                    1,
                    registry.execution_epoch("chatgpt"),
                    registry.clone(),
                );
                native_dispatch_token(token);
                emit_native_fixture(&receipts, token ^ 1, 2, "headers_observed", 0);
                emit_native_fixture(&receipts, token, 1, "headers_observed", 0);
                emit_native_fixture(&receipts, token, 1, "first_nonempty_native_result", 42);
                emit_native_fixture(&receipts, token, 1, "first_nonempty_js_branch_result", 42);
                emit_native_fixture(&receipts, token, 1, "first_nonempty_js_branch_result", 999);
                for sequence in 3..=18 {
                    emit_native_fixture(&receipts, token, sequence, "headers_observed", 0);
                }
            },
            Rc::new(move |report| sink.borrow_mut().push(report)),
        )
        .await;
        let reports = reports.borrow();
        let report = &reports[0];
        assert_eq!(report["native_stream_receipts"], "joined");
        assert_eq!(
            report["javascript_stream_receipts"],
            "native_branch_result_joined"
        );
        let summary = &report["native_stream_summary"];
        let streams = summary["streams"].as_object().unwrap();
        assert_eq!(streams.len(), 16);
        assert!(!streams.contains_key("2"));
        assert_eq!(streams["1"]["bytes"], 42);
        assert_eq!(summary["rejected_events"], 1);
        assert_eq!(report["observation_incomplete"], true);
        assert_eq!(report["websocket_receipts"], "not_joined");
    }

    #[tokio::test]
    async fn receipt_registry_joins_local_tasks_and_unregisters_finished_attempt() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        let registry = ProviderSessionRegistry::default();
        let token = uuid::Uuid::new_v4().as_u128();
        let receipts = ReceiptRegistry::default();
        tokio::task::LocalSet::new()
            .run_until(with_receipt_registry(
                Some(1),
                receipts.clone(),
                async {
                    bind_page(
                        None,
                        uuid::Uuid::new_v4(),
                        uuid::Uuid::new_v4(),
                        1,
                        registry.execution_epoch("chatgpt"),
                        registry,
                    );
                    native_dispatch_token(token);
                    let task_receipts = receipts.clone();
                    tokio::task::spawn_local(async move {
                        assert!(ACTIVE.try_with(|_| ()).is_err());
                        emit_native_fixture(&task_receipts, token, 1, "headers_observed", 0);
                    })
                    .await
                    .unwrap();
                },
                Rc::new(move |report| sink.borrow_mut().push(report)),
            ))
            .await;
        assert_eq!(reports.borrow()[0]["native_stream_receipts"], "joined");
        assert!(!receipts.0.lock().unwrap().contains_key(&token));
        emit_native_fixture(&receipts, token, 1, "clean_eof", 42);
    }

    #[tokio::test]
    async fn native_receipts_are_suppressed_after_epoch_rotation() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        let registry = ProviderSessionRegistry::default();
        let token = uuid::Uuid::new_v4().as_u128();
        let receipts = ReceiptRegistry::default();
        with_receipt_registry(
            Some(1),
            receipts.clone(),
            async {
                bind_page(
                    None,
                    uuid::Uuid::new_v4(),
                    uuid::Uuid::new_v4(),
                    1,
                    registry.execution_epoch("chatgpt"),
                    registry.clone(),
                );
                native_dispatch_token(token);
                emit_native_fixture(&receipts, token, 1, "headers_observed", 0);
                registry.rotate_execution_epoch("chatgpt");
                emit_native_fixture(&receipts, token, 1, "clean_eof", 42);
            },
            Rc::new(move |report| sink.borrow_mut().push(report)),
        )
        .await;
        let reports = reports.borrow();
        assert_eq!(reports[0]["native_stream_receipts"], "not_joined");
        assert!(reports[0]["native_stream_summary"].is_null());
        assert_eq!(reports[0]["observation_incomplete"], true);
    }

    #[tokio::test]
    async fn native_dispatch_token_conflict_is_sticky_and_attempt_local() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let first = reports.clone();
        let second = reports.clone();
        let receipts = ReceiptRegistry::default();
        tokio::join!(
            with_receipt_registry(
                Some(1),
                receipts.clone(),
                async {
                    native_dispatch_token(42);
                    native_dispatch_token(99);
                    tokio::task::yield_now().await;
                    native_dispatch_token(42);
                },
                Rc::new(move |report| first.borrow_mut().push(report)),
            ),
            with_receipt_registry(
                Some(2),
                receipts.clone(),
                async {
                    native_dispatch_token(7);
                    tokio::task::yield_now().await;
                    native_dispatch_token(7);
                },
                Rc::new(move |report| second.borrow_mut().push(report)),
            ),
        );
        let reports = reports.borrow();
        assert_eq!(reports.len(), 2);
        for report in reports.iter() {
            assert_eq!(report["native_stream_receipts"], "not_joined");
            if report["sequence"] == 1 {
                assert_eq!(report["native_dispatch_token_status"], "conflicting_token");
                assert!(report["native_dispatch_token"].is_null());
                assert_eq!(report["observation_incomplete"], true);
            } else {
                assert_eq!(report["sequence"], 2);
                assert_eq!(report["native_dispatch_token_status"], "bound");
                assert_eq!(
                    report["native_dispatch_token"],
                    "00000000000000000000000000000007"
                );
                assert_eq!(report["observation_incomplete"], false);
            }
        }
    }

    #[tokio::test]
    async fn colliding_receipt_tokens_invalidate_only_owners_in_the_same_gateway() {
        let first_gateway = ReceiptRegistry::default();
        let second_gateway = ReceiptRegistry::default();
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink: Rc<dyn Fn(serde_json::Value)> = Rc::new({
            let reports = reports.clone();
            move |report| reports.borrow_mut().push(report)
        });
        let first_registered = tokio::sync::Notify::new();
        let collision_observed = tokio::sync::Notify::new();
        tokio::join!(
            with_receipt_registry(
                Some(1),
                first_gateway.clone(),
                async {
                    native_dispatch_token(42);
                    first_registered.notify_one();
                    collision_observed.notified().await;
                },
                sink.clone(),
            ),
            with_receipt_registry(
                Some(2),
                first_gateway.clone(),
                async {
                    first_registered.notified().await;
                    native_dispatch_token(42);
                    collision_observed.notify_one();
                },
                sink.clone(),
            ),
            with_receipt_registry(
                Some(3),
                second_gateway.clone(),
                async { native_dispatch_token(42) },
                sink,
            ),
        );
        assert_eq!(reports.borrow().len(), 3);
        for report in reports.borrow().iter() {
            if report["sequence"] == 3 {
                assert_eq!(report["native_dispatch_token_status"], "bound");
            } else {
                assert_eq!(report["native_dispatch_token_status"], "conflicting_token");
                assert!(report["native_dispatch_token"].is_null());
                assert_eq!(report["native_stream_receipts"], "not_joined");
                assert_eq!(report["observation_incomplete"], true);
            }
        }
        assert!(first_gateway.0.lock().unwrap().is_empty());
        assert!(second_gateway.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn duplicate_binding_is_rejected_without_relabeling_attempt() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        let registry = ProviderSessionRegistry::default();
        with_sink(
            async {
                for generation in [1, 2] {
                    bind_page(
                        None,
                        uuid::Uuid::new_v4(),
                        uuid::Uuid::new_v4(),
                        generation,
                        registry.execution_epoch("chatgpt"),
                        registry.clone(),
                    );
                }
            },
            Rc::new(move |report| sink.borrow_mut().push(report)),
        )
        .await;
        let reports = reports.borrow();
        assert_eq!(reports[0]["page_binding_status"], "conflicting_binding");
        assert!(reports[0]["page_binding"].is_null());
        assert_eq!(reports[0]["observation_incomplete"], true);
    }

    #[test]
    fn stream_receipts_are_explicitly_unjoined_without_attempt_binding() {
        let report = Observation::new(Some(1)).report(false, false);
        assert_eq!(report["page_binding_status"], "not_bound");
        assert!(report["page_binding"].is_null());
        assert!(report["native_dispatch_token"].is_null());
        assert_eq!(report["native_dispatch_token_status"], "not_bound");
        for field in [
            "native_stream_receipts",
            "javascript_stream_receipts",
            "websocket_receipts",
        ] {
            assert_eq!(report[field], "not_joined");
        }
        assert_eq!(report["future_returned"], false);
        assert_eq!(report["first_content_seen"], false);
    }

    #[test]
    fn sample_privacy_and_bounds() {
        let p = ResponseProbe {
            text: Some("secret".to_string()),
            url: "https://secret.example/x".to_string(),
            count: 9999,
            populated_count: 5000,
            ..ResponseProbe::default()
        };
        let s = sample(&p, None);
        let j = serde_json::to_string(&s).unwrap();
        assert!(!j.contains("secret"));
        assert!(!j.contains("secret.example"));
        assert_eq!(s.count, 4096);
        assert_eq!(s.populated_count, 4096);
        assert_eq!(s.text_bytes, 6);
        assert!(s.text_present);
        assert!(!s.matches_baseline);
        let n = sample(&ResponseProbe::default(), None);
        assert!(!n.matches_baseline);
        assert!(!n.text_present);
        let e = sample(
            &ResponseProbe {
                text: Some("x".to_string()),
                ..ResponseProbe::default()
            },
            Some("x"),
        );
        assert!(e.matches_baseline);
    }

    #[tokio::test]
    async fn outer_deadline_retains_active_stage_steps_and_redacted_probe() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        let result = tokio::time::timeout(
            Duration::from_millis(15),
            with_sink(
                async {
                    stage(Stage::Submission);
                    {
                        let _step = Timer::start(Step::InputFill);
                        tokio::task::yield_now().await;
                    }
                    submission_returned();
                    stage(Stage::FirstContent);
                    let p = ResponseProbe {
                        text: Some("private text".to_owned()),
                        url: "https://chatgpt.com/c/private".to_owned(),
                        count: 1,
                        populated_count: 1,
                        ..Default::default()
                    };
                    baseline(&p);
                    poll(&p, Some("private text"));
                    let _step = Timer::start(Step::FirstContentSettle);
                    std::future::pending::<()>().await;
                },
                Rc::new(move |report| sink.borrow_mut().push(report)),
            ),
        )
        .await;
        assert!(result.is_err());
        let reports = reports.borrow();
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert_eq!(r["future_returned"], false);
        assert_eq!(r["last_stage"], "first_content");
        assert_eq!(r["submission_returned"], true);
        assert_eq!(r["first_content_seen"], false);
        assert_eq!(r["steps"]["input_fill"]["count"], 1);
        assert_eq!(r["steps"]["first_content_settle"]["count"], 1);
        assert!(
            r["steps"]["first_content_settle"]["sum_us"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(r["recent_samples"][0]["matches_baseline"], true);
        assert!(!r.to_string().contains("private"));
        assert!(!r.to_string().contains("https:"));
    }
    #[tokio::test]
    async fn parallel_attempts_and_metaai_metrics_remain_isolated() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let a = reports.clone();
        let b = reports.clone();
        let metrics = crate::metrics::MetricsRegistry::default();
        tokio::join!(
            with_sink(
                async {
                    stage(Stage::Submission);
                    let _s = Timer::start(Step::Submission);
                    tokio::task::yield_now().await;
                    first_content();
                    terminal_attempted();
                },
                Rc::new(move |r| a.borrow_mut().push(r))
            ),
            with_sink(
                async {
                    stage(Stage::Navigation);
                    let _s = Timer::start(Step::Navigation);
                    tokio::task::yield_now().await;
                },
                Rc::new(move |r| b.borrow_mut().push(r))
            ),
            crate::metaai_timing::scope(metrics.clone(), async {
                let _s = Timer::start(Step::ModelSelection);
                tokio::task::yield_now().await;
            })
        );
        let reports = reports.borrow();
        assert_eq!(reports.len(), 2);
        let submitted = reports
            .iter()
            .find(|r| r["last_stage"] == "submission")
            .unwrap();
        assert_eq!(submitted["future_returned"], true);
        assert_eq!(submitted["first_content_seen"], true);
        assert_eq!(submitted["terminal_attempted"], true);
        assert!(submitted["steps"].get("navigation").is_none());
        assert!(submitted["steps"].get("model_selection").is_none());
        let navigating = reports
            .iter()
            .find(|r| r["last_stage"] == "navigation")
            .unwrap();
        assert_eq!(navigating["first_content_seen"], false);
        let rendered = metrics.render_with_provider_states(&[]);
        assert!(rendered.contains("stage=\"model_selection\""));
        assert!(!rendered.contains("stage=\"submission\""));
        assert!(!rendered.contains("stage=\"navigation\""));
    }
    #[test]
    fn sample_and_all_timing_values_are_bounded() {
        let mut s = Observation::new(Some(1));
        s.steps.entry("submission").or_default().add(u64::MAX);
        // Snapshot caps durations even for hostile test-supplied measurements.
        assert_eq!(s.steps["submission"].sum_us, MAX_US);
        let huge = ResponseProbe {
            text: Some("x".repeat(1_048_577)),
            ..Default::default()
        };
        assert_eq!(sample(&huge, None).text_bytes, 1_048_576);
    }
    #[tokio::test]
    async fn poll_ring_retains_only_eight_bounded_samples() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        with_sink(
            async {
                command_queue(Duration::from_secs(2000));
                for count in 0..100 {
                    poll(
                        &ResponseProbe {
                            count,
                            populated_count: usize::MAX,
                            ..Default::default()
                        },
                        None,
                    );
                }
                consumer_cancelled();
            },
            Rc::new(move |r| sink.borrow_mut().push(r)),
        )
        .await;
        let reports = reports.borrow();
        let r = &reports[0];
        assert_eq!(r["polls"], 100);
        assert_eq!(r["recent_samples"].as_array().unwrap().len(), 8);
        assert_eq!(r["recent_samples"][0]["count"], 92);
        assert_eq!(r["recent_samples"][7]["count"], 99);
        assert_eq!(r["recent_samples"][7]["populated_count"], 4096);
        assert_eq!(r["consumer_cancelled"], true);
        assert_eq!(r["command_queue_us"], MAX_US);
    }
    #[test]
    fn bounded_and_borrow_conflicts_are_reported_without_panics() {
        let state = Arc::new(Context::new(Some(1), ReceiptRegistry::default()));
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        let reporter = Reporter {
            state: state.clone(),
            returned: false,
            sink: Rc::new(move |r| sink.borrow_mut().push(r)),
        };
        let held = state.state.lock().unwrap();
        drop(reporter);
        drop(held);
        let reports = reports.borrow();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0]["observation_incomplete"], true);
        assert_eq!(reports[0]["reporting_error"], "state_borrowed");
    }
    #[tokio::test]
    async fn observer_limits_and_reentrant_updates_are_explicit() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        with_sink(
            async {
                let mut guards = Vec::new();
                for _ in 0..65 {
                    guards.push(start_step(Step::Submission));
                }
                ACTIVE.with(|state| {
                    let _held = state.state.lock().unwrap();
                    first_content();
                });
                drop(guards);
            },
            Rc::new(move |r| sink.borrow_mut().push(r)),
        )
        .await;
        let reports = reports.borrow();
        let r = &reports[0];
        assert_eq!(r["dropped_steps"], 1);
        assert_eq!(r["dropped_updates"], 1);
        assert_eq!(r["observation_incomplete"], true);
        assert_eq!(r["first_content_seen"], false);
    }
    #[tokio::test]
    async fn guarded_identical_reply_has_explicit_evidence_category() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        with_sink(
            async {
                verified_identical_reply();
            },
            Rc::new(move |r| sink.borrow_mut().push(r)),
        )
        .await;
        assert_eq!(reports.borrow()[0]["first_content_seen"], true);
        assert_eq!(
            reports.borrow()[0]["content_evidence"],
            "verified_identical_reply"
        );
    }
    #[tokio::test]
    async fn cancelled_inner_send_must_not_look_like_successful_worker() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink_reports = reports.clone();
        let sink: Rc<dyn Fn(serde_json::Value)> =
            Rc::new(move |v| sink_reports.borrow_mut().push(v));
        with_sink(
            async {
                stage(Stage::FirstContent);
                let result = tokio::time::timeout(Duration::from_millis(5), async {
                    let _timer = Timer::start(Step::FirstContentSettle);
                    std::future::pending::<()>().await;
                })
                .await;
                assert!(result.is_err());
                consumer_cancelled();
                tokio::task::yield_now().await;
            },
            sink,
        )
        .await;
        let reports = reports.borrow();
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert_eq!(r["future_returned"], true);
        assert_eq!(r["consumer_cancelled"], true);
        assert_eq!(r["terminal_attempted"], false);
        assert_eq!(r["first_content_seen"], false);
        assert_eq!(r["last_stage"], "first_content");
        assert_eq!(r["steps"]["first_content_settle"]["count"], 1);
    }
    #[tokio::test]
    async fn unavailable_runtime_sequence_is_explicitly_incomplete() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        with_sequence(None, async {}, Rc::new(move |r| sink.borrow_mut().push(r))).await;
        let reports = reports.borrow();
        let r = &reports[0];
        assert!(r["sequence"].is_null());
        assert_eq!(r["sequence_available"], false);
        assert_eq!(r["observation_incomplete"], true);
    }
    #[tokio::test]
    async fn poll_aggregates_survive_ring_eviction_without_retaining_text() {
        let reports = Rc::new(RefCell::new(Vec::new()));
        let sink = reports.clone();
        with_sink(
            async {
                poll(
                    &ResponseProbe {
                        text: Some("synthetic-private".to_owned()),
                        count: 4000,
                        populated_count: 3000,
                        streaming: true,
                        post_answer_affordance: true,
                        ..Default::default()
                    },
                    None,
                );
                for _ in 0..10 {
                    poll(&ResponseProbe::default(), None);
                }
            },
            Rc::new(move |r| sink.borrow_mut().push(r)),
        )
        .await;
        let reports = reports.borrow();
        let r = &reports[0];
        assert_eq!(r["recent_samples"][0]["text_present"], false);
        assert_eq!(r["max_poll_response_count"], 4000);
        assert_eq!(r["max_poll_populated_count"], 3000);
        assert_eq!(r["poll_streaming_seen"], true);
        assert_eq!(r["poll_affordance_seen"], true);
        assert_eq!(r["poll_nonbaseline_text_seen"], true);
        assert!(!r.to_string().contains("synthetic-private"));
    }
}
