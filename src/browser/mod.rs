mod chatgpt_websocket;
mod network_tap;
pub mod pool;
pub(crate) mod pool_policy;
mod raw_capture;
pub(crate) use raw_capture::{capture_dom_snapshot, capture_excerpt};
