//! Bounded, content-free aggregation of the pinned native receipt events.
//! Only events emitted inside the original task-local attempt can be joined.
use serde::Serialize;
use std::collections::BTreeMap;
use tracing::{
    field::{Field, Visit},
    Event, Subscriber,
};
use tracing_subscriber::{layer::Context, Layer};

pub(super) const TARGET: &str = "chat_gateway::native_stream_receipt";
const MAX_STREAMS: usize = 16;
const MAX_COUNT: u64 = 1_000_000;
const MAX_US: u64 = 1_800_000_000;
const MAX_BYTES: u64 = 1 << 40;

#[derive(Default)]
pub(super) struct ReceiptEvent {
    pub(super) token: Option<u128>,
    sequence: u64,
    generation: Option<u64>,
    transport: Option<&'static str>,
    stage: Option<&'static str>,
    bound: bool,
    event_stream: bool,
    status: u64,
    offset_us: u64,
    reads: u64,
    bytes: u64,
    outstanding: u64,
    peak: u64,
    rejected: u64,
    cancellation: Option<&'static str>,
}

impl Visit for ReceiptEvent {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() != "dispatch_token" {
            return;
        }
        // The pinned emitter uses ?Option<String>, with exactly 32 hex digits.
        let raw = format!("{value:?}");
        self.token = raw
            .strip_prefix("Some(\"")
            .and_then(|v| v.strip_suffix("\")"))
            .filter(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|v| u128::from_str_radix(v, 16).ok());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "scope" => self.bound = value == "native_resource_dispatch_bound",
            "content_type" => self.event_stream = value == "event_stream",
            "transport" => {
                self.transport = match value {
                    "reqwest" => Some("reqwest"),
                    "wreq" => Some("wreq"),
                    _ => None,
                };
            }
            "stage" => {
                self.stage = match value {
                    "headers_observed" => Some("headers_observed"),
                    "resource_allocated" => Some("resource_allocated"),
                    "first_read_start" => Some("first_read_start"),
                    "first_nonempty_native_result" => Some("first_nonempty_native_result"),
                    "first_nonempty_js_branch_result" => Some("first_nonempty_js_branch_result"),
                    "js_cancellation_observed" => Some("js_cancellation_observed"),
                    "clean_eof" => Some("clean_eof"),
                    "cancelled" => Some("cancelled"),
                    "completion_error" => Some("completion_error"),
                    "read_error" => Some("read_error"),
                    "read_future_dropped" => Some("read_future_dropped"),
                    "allocation_error" => Some("allocation_error"),
                    "resource_dropped_without_terminal" => {
                        Some("resource_dropped_without_terminal")
                    }
                    "close_requested" => Some("close_requested"),
                    "resource_dropped" => Some("resource_dropped"),
                    _ => None,
                };
            }
            "cancellation_source" => {
                self.cancellation = match value {
                    "abort_signal_delivered" => Some("abort_signal_delivered"),
                    "last_branch_released" => Some("last_branch_released"),
                    _ => None,
                };
            }
            _ => {}
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "stream_sequence" => self.sequence = value,
            "document_generation" => self.generation = Some(value),
            "status" => self.status = value,
            "offset_us" => self.offset_us = value.min(MAX_US),
            "reads" => self.reads = value.min(MAX_COUNT),
            "bytes" => self.bytes = value.min(MAX_BYTES),
            "outstanding_reads" => self.outstanding = value.min(MAX_COUNT),
            "peak_outstanding_reads" => self.peak = value.min(MAX_COUNT),
            "rejected_reads" => self.rejected = value.min(MAX_COUNT),
            _ => {}
        }
    }
}

#[derive(Serialize)]
struct Stream {
    document_generation: u64,
    transport: &'static str,
    status: u64,
    stage_offsets_us: BTreeMap<&'static str, u64>,
    last_offset_us: u64,
    terminal_status: &'static str,
    resource_dropped: bool,
    reads: u64,
    bytes: u64,
    outstanding_reads: u64,
    peak_outstanding_reads: u64,
    rejected_reads: u64,
    cancellation_source: Option<&'static str>,
}

#[derive(Default, Serialize)]
pub(super) struct Aggregate {
    streams: BTreeMap<u64, Stream>,
    pub(super) rejected_events: u64,
}

impl Aggregate {
    pub(super) fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    pub(super) fn js_branch_observed(&self) -> bool {
        self.streams.values().any(|stream| {
            stream
                .stage_offsets_us
                .contains_key("first_nonempty_js_branch_result")
        })
    }

    fn reject(&mut self) {
        self.rejected_events = self.rejected_events.saturating_add(1).min(MAX_COUNT);
    }

    pub(super) fn record(&mut self, event: ReceiptEvent) {
        let (Some(generation), Some(transport), Some(stage)) =
            (event.generation, event.transport, event.stage)
        else {
            self.reject();
            return;
        };
        if !event.bound
            || !event.event_stream
            || !(1..=4096).contains(&event.sequence)
            || !(100..=599).contains(&event.status)
        {
            self.reject();
            return;
        }
        // Only an observed header event can establish a resource identity.
        if !self.streams.contains_key(&event.sequence)
            && (stage != "headers_observed" || self.streams.len() >= MAX_STREAMS)
        {
            self.reject();
            return;
        }
        let stream = self
            .streams
            .entry(event.sequence)
            .or_insert_with(|| Stream {
                document_generation: generation,
                transport,
                status: event.status,
                stage_offsets_us: BTreeMap::new(),
                last_offset_us: 0,
                terminal_status: "not_observed",
                resource_dropped: false,
                reads: 0,
                bytes: 0,
                outstanding_reads: 0,
                peak_outstanding_reads: 0,
                rejected_reads: 0,
                cancellation_source: None,
            });
        if stream.document_generation != generation
            || stream.transport != transport
            || stream.status != event.status
        {
            self.reject();
            return;
        }
        if stream.stage_offsets_us.contains_key(stage) {
            return;
        }
        let terminal = matches!(
            stage,
            "clean_eof"
                | "cancelled"
                | "completion_error"
                | "read_error"
                | "read_future_dropped"
                | "allocation_error"
                | "resource_dropped_without_terminal"
        );
        // A close request is not a terminal result. Once a terminal result
        // exists, only cleanup stages may follow; do not rewrite its outcome.
        if stream.resource_dropped
            || event.offset_us < stream.last_offset_us
            || (stream.terminal_status != "not_observed"
                && !matches!(stage, "close_requested" | "resource_dropped"))
        {
            self.reject();
            return;
        }
        if terminal {
            stream.terminal_status = stage;
        }
        if stage == "resource_dropped" {
            stream.resource_dropped = true;
        }
        stream.last_offset_us = event.offset_us;
        stream.stage_offsets_us.insert(stage, event.offset_us);
        stream.reads = stream.reads.max(event.reads);
        stream.bytes = stream.bytes.max(event.bytes);
        stream.outstanding_reads = event.outstanding;
        stream.peak_outstanding_reads = stream.peak_outstanding_reads.max(event.peak);
        stream.rejected_reads = stream.rejected_reads.max(event.rejected);
        if event.cancellation.is_some() {
            stream.cancellation_source = event.cancellation;
        }
    }
}

pub(crate) struct ReceiptLayer(pub(crate) super::ReceiptRegistry);

impl<S: Subscriber> Layer<S> for ReceiptLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == TARGET {
            let mut receipt = ReceiptEvent::default();
            event.record(&mut receipt);
            self.0.record(receipt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(stage: &'static str, offset_us: u64) -> ReceiptEvent {
        ReceiptEvent {
            token: Some(1),
            sequence: 1,
            generation: Some(2),
            transport: Some("reqwest"),
            stage: Some(stage),
            bound: true,
            event_stream: true,
            status: 200,
            offset_us,
            ..ReceiptEvent::default()
        }
    }

    #[test]
    fn terminal_result_is_distinct_from_close_and_cannot_be_rewritten() {
        let mut aggregate = Aggregate::default();
        aggregate.record(event("headers_observed", 1));
        aggregate.record(event("resource_allocated", 2));
        aggregate.record(event("close_requested", 3));
        assert_eq!(aggregate.streams[&1].terminal_status, "not_observed");
        aggregate.record(event("cancelled", 4));
        aggregate.record(event("clean_eof", 5));
        aggregate.record(event("resource_dropped", 6));
        aggregate.record(event("first_nonempty_js_branch_result", 7));
        let stream = &aggregate.streams[&1];
        assert_eq!(stream.terminal_status, "cancelled");
        assert!(stream.resource_dropped);
        assert!(!aggregate.js_branch_observed());
        assert_eq!(aggregate.rejected_events, 2);
    }

    #[test]
    fn backward_offsets_and_conflicting_resource_identity_are_rejected() {
        let mut aggregate = Aggregate::default();
        aggregate.record(event("headers_observed", 3));
        aggregate.record(event("first_read_start", 2));
        let mut foreign = event("resource_allocated", 4);
        foreign.generation = Some(9);
        aggregate.record(foreign);
        assert_eq!(aggregate.rejected_events, 2);
        assert_eq!(aggregate.streams[&1].stage_offsets_us.len(), 1);
        assert_eq!(aggregate.streams[&1].terminal_status, "not_observed");
    }
}
