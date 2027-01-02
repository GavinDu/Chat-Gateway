# Conversation execution invariants

The gateway's product guarantees, stated as invariants and proved by named
deterministic tests. CI runs every test below (they are part of the normal
`cargo test` suite) and `scripts/check_invariants.py` fails the build when a
listed test no longer exists, so an invariant cannot lose its proof by a
rename or deletion. A new invariant needs at least one test here before any
feature that relies on it.

Each row is `| invariant | test | what it proves |`. Test names are unique
function names under `src/`.

## 1. Conversation integrity: history is not lost, fabricated or reordered

| Invariant | Test | Proves |
|---|---|---|
| conversation-integrity | `real_router_metaai_multiple_content_events_commit_exactly_one_turn` | One answer commits exactly one turn. |
| conversation-integrity | `real_router_partial_json_error_never_commits_transcript` | A failed answer leaves history unchanged. |
| conversation-integrity | `real_router_stream_error_sends_error_event_without_committing_turn` | A broken stream commits nothing. |
| conversation-integrity | `commit_receipt_rejects_valid_write_side_transcript_mutation` | A commit must match the transcript that was planned. |
| conversation-integrity | `real_router_interleaved_conversations_never_send_other_threads_context` | Conversations never leak into each other. |
| conversation-integrity | `separate_connections_observe_commits_instead_of_stale_caches` | No stale cached history can be served. |
| conversation-integrity | `provider_error_text_fails_over_and_diagnose_asks_the_original_provider` | Diagnose traffic never enters the client conversation or memory. |

## 2. Execution integrity: one owner, no fabricated tool execution

| Invariant | Test | Proves |
|---|---|---|
| execution-integrity | `history_and_tool_output_cannot_forge_authority_or_tools` | Tool output and history cannot grant tools or authority. |
| execution-integrity | `a_dropped_or_broken_tool_turn_publishes_nothing` | Only complete, valid tool calls reach the client. |
| execution-integrity | `provider_side_tool_activity_is_visible_and_never_a_client_call` | Provider-internal tools never become client tool calls. |
| execution-integrity | `parallel_calls_and_out_of_order_results_run_over_several_rounds` | Tool results stay associated with their calls. |
| execution-integrity | `fenced_store_cancelled_commit_and_claim_are_durable` | A turn has one durable owner even when cancelled. |
| execution-integrity | `claim_revalidates_canonical_bytes_and_consumed_mapping` | A provider thread is claimed once, against the current transcript. |
| execution-integrity | `publication_revalidates_canonical_bytes_and_actual_mapping` | A late result cannot publish over a newer one. |
| execution-integrity | `page_generation_reset_fences_late_socket_and_never_recycles_ids` | A late browser response cannot reach a newer attempt. |
| execution-integrity | `failed_refresh_never_promotes_and_stale_failure_cannot_publish` | A stale worker outcome cannot overwrite current state. |

## 3. Safe retry: an ambiguous delivery is never silently replayed

| Invariant | Test | Proves |
|---|---|---|
| safe-retry | `real_router_unknown_delivery_never_fails_over_or_invites_a_retry` | An unconfirmed send ends the request with no failover and no retry hint. |
| safe-retry | `only_post_admission_timeouts_end_the_request_as_delivery_unknown` | Only a possibly delivered send is treated as ambiguous. |
| safe-retry | `real_router_empty_or_closed_first_content_can_fail_over_without_partial_commit` | A send known not to be answered can fail over, committing nothing. |
| safe-retry | `real_router_refused_request_is_not_retried_and_returns_400` | A refused request is not re-sent. |
| safe-retry | `provider_error_text_fails_over_and_diagnose_asks_the_original_provider` | Provider error text is not delivered as the answer; another provider answers, and diagnose uses a separate session. |

## 4. Operational resilience: provider blocks survive restarts

| Invariant | Test | Proves |
|---|---|---|
| resilience | `a_challenge_pause_survives_a_restart_until_the_owner_resets_it` | A challenge pause is never lost on restart. |
| resilience | `the_daily_cap_counts_across_versions_and_restarts` | A restart or second version cannot exceed a daily cap. |
| resilience | `a_block_cooldown_follows_the_account_until_a_success` | A provider's block is honoured by the next version. |
| resilience | `two_versions_never_use_one_provider_at_the_same_time` | One provider account serves one version at a time. |
| resilience | `every_request_is_answered_through_a_switch_and_the_account_sees_one_turn_at_a_time` | A switch of versions loses no request. |
| resilience | `a_version_that_dies_on_a_chat_request_is_never_sent_it_again` | The front door never repeats a prompt. |

## 5. Observability: every accepted request has a traceable ending

| Invariant | Test | Proves |
|---|---|---|
| observability | `every_accepted_audited_chat_request_has_a_terminal_outcome` | An accepted chat request closes with a derived terminal class. |
| observability | `routing_decision_and_first_content_timing_are_content_free` | Routing, first-content and browser-setup evidence is on the request and holds no prompt text. |
| observability | `notice_failover_keeps_routing_timing_and_terminal_evidence` | A provider error notice fails over, and the request still records routing, first-content timing for the answering provider, and a terminal class. |
| observability | `terminal_class_separates_timeouts_from_other_failures` | A timeout trail is classified `timed_out` without changing stored status. |
