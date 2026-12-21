# Host OpenCode persistent process fixture

The real installed host OpenCode CLI (v2.1.1, macOS ARM64) ran as a private ACP process with disposable configuration and state. Only a synthetic loopback OpenAI-compatible fixture was allowed. Three turns ended normally in the same process. The stub observed system or developer instructions on each request and earlier synthetic context on the follow-up and recall requests. The three expected client responses matched. No provider credentials or live completions were used.

Run the included Python fixture on a host with OpenCode v2.1.1 installed at the documented executable path. The fixture suppresses command output containing protocol bodies and reports only transition status, boolean checks, and bounded counters. OpenCode against a live provider was blocked by the stop condition in the provider baseline.
