# Candidate native receipt acceptance

PR #1778 candidate `ab73c4b60e2868b5227367ff73b212c9eb5a773f`, run `20261204T230441Z`. The exact clean candidate checkout ran in an offline Linux ARM64 Rust companion with a separate Cargo target. The MCP sandbox independently checked the clean source SHA.

`cargo fmt --all -- --check` passed. The requested filters passed 4 native-dispatch, 5 native-receipt, and 2 gated real-transport assertions. Reqwest and wreq both delivered content before the loopback fixture allowed upstream EOF. Stale/foreign binding is fenced; receipts lacking ownership proof remain unjoined. No local changes were needed for F. The result provides no authenticated provider verdict or WebSocket-to-attempt correlation.
