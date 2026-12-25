# Multimodal support matrix

Status of content handling per browser-backed adapter, for epic #1815. It
separates what is **implemented**, **fixture-tested** (synthetic fixtures in
CI), **live-verified** (recorded live run), **unsupported** (explicit,
typed refusal) and **not tested**. A synthetic fixture passing in CI is not
live acceptance.

## Declared adapter modalities

These rows mirror `input_modalities` / `output_modalities` in
`src/providers/mod.rs` (`ADAPTERS`). The unit test
`providers::support_matrix_tests::declared_modalities_match_adapter_contracts`
fails when they drift. The router (`src/router.rs`) removes any adapter whose
declaration does not cover every required modality before priority,
round-robin and affinity ordering; unknown adapters fail closed.

<!-- adapter-modalities:begin -->
| Adapter | Input | Output |
| --- | --- | --- |
| qwen | text | text |
| metaai | text | text |
| claude | text | text |
| chatgpt | text | text |
| gemini | text | text |
| grok | text | text |
| manus | text | text |
| mistral | text | text |
| perplexity | text | text |
| lumo | text | text |
<!-- adapter-modalities:end -->

Every adapter uses `TypingStrategy::SharedComposer`, which types text only.
No adapter declares image, file, audio or video support, and none may until
live evidence shows the provider accepts and acknowledges that content.

## Capability status

| Capability | Status | Evidence / tracking |
| --- | --- | --- |
| Text input: string `content` | Implemented; fixture-tested | `src/api.rs` tests |
| Text input: arrays of `{"type":"text"}` parts | Implemented; fixture-tested. Parts are joined with `\n`. | #1816 |
| Image, file, audio, video and unknown input parts | **Unsupported.** HTTP 400 naming `messages[i].content[j]`, before provider dispatch, for JSON and SSE. Payloads, URLs and file names are not echoed. | #1819, #1821, #1822 |
| Image attachment through a provider's browser composer | **Not tested.** Evidence spike only; no gateway files API. | #1826 |
| Text output | Implemented; fixture-tested. Live evidence: the request audit ([REQUEST_AUDIT.md](REQUEST_AUDIT.md)) and `e2e/cases/`. | — |
| Image-only assistant output | **Unsupported.** Typed, non-retryable `unsupported_output`; image URLs and alt text never leave the page. Mixed text-and-image replies keep their text. | #1820, #1823 |
| Audio/video output, realtime sessions | **Unsupported**; deferred pending a backend decision. | #1827, #1828, #146 |
| Code-block whitespace (newlines, indentation) | Implemented in the pinned Obscura engine (`innerText` honors computed `white-space`); fixture-tested. | #1832, #1840 |
| Hidden code inside a reply | Counted for diagnostics, never extracted as response text; fixture-tested. | #1816 |
| Code-block content from Meta AI | **Not live-verified.** A 2026-12-10 live run dropped the code block (`e2e/cases/2026-12-10-code-block-truncation-verdict`). Source-stream capture awaits a sanitized synthetic capture. | #1817 |
| Original Markdown syntax (headings, list markers, fences) | **Unsupported.** Replies are rendered text; Markdown is not reconstructed from the DOM. | #1818 |

## Typed content contract

`src/chat_backend/multimodal.rs` defines `ContentPart` (`text`, `image`,
`file`) and `MediaSource` (`https_url`, `inline`, `gateway_file`). It is the
gateway-internal contract for future modality work; the HTTP API does not
yet parse requests into it. Its guarantees, all unit-tested:

- Unknown part types (including `audio`/`video`), unknown fields and unknown
  source kinds fail deserialization instead of being ignored.
- HTTPS-only URLs without credentials or fragments; non-empty inline media up
  to 10 MiB; opaque gateway file ids.
- MIME types are validated as `type/subtype` tokens, case-insensitively.
- File names are labels, not paths: no separators, `.`/`..`, control
  characters, or invisible bidi/zero-width formatting characters.
- `Debug` output redacts URLs, payload bytes, file ids, file names and text.
