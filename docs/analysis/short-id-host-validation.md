# Phase 3 Host integration

This report records the phase 3 results. See [Pairing](../pairing.md) for current instructions.

Review [#92](https://github.com/spacedragon/DeskPane/pull/92) and [#94](https://github.com/spacedragon/DeskPane/pull/94) together. The second draft completes the cancellation, reconciliation and media lifetime work. Do not ship the first draft on its own. This report covers the combined tree with the [approved design](../design/short-id-pairing.md), the updated Host core and the directory smoke test isolation from #91.

## Wiring checklist

Paths below are relative to `host/crates/deskpane-host/src`. Integration test names refer to `short_id/tests.rs` unless a module is named. Core tests live in `deskpane-host-core/src/tests.rs` and its directory module. Protocol tests cover the shared libraries. The tests in each row exercise the behavior described, with any additional inspection or hardware requirement called out below.

| Item | Implementation | Evidence |
| --- | --- | --- |
| 1 | `iroh_server.rs` binds the Host endpoint. `short_id::exchange` binds the local key, authenticated peer and exporter in that order. `read` rejects lengths outside 1–2048 before allocation. | `locate_exhaustion_and_frame_limit`, protocol `connection_fields`, `bounds` |
| 2 | `exchange` requires a selected, verified private IPv4 neighbor through `approval::verified`. Everything else uses the outside budget. | `tls_locate_to_quic_and_outside_budget`, `local_directory_and_number_retry`, core `entry_and_budgets`. Physical routing still needs a LAN test. |
| 3 | `exchange` parses and checks admission before either answer, then verifies and finishes. Pending retries wait before begin. | `quic_retry_before_finish_and_during_disk_commit`, core `browser_save_and_request_binding` |
| 4 | `serve` bounds the entire exchange to 30 seconds. Cancellation drops the local exchange. The disk writer has its own lifetime. | `tls_locate_to_quic_and_outside_budget`, core `regression_reclaim_exchange` |
| 5 | `exchange` passes the last usable number. The shared library builds dummy responses. Only a valid proof can reach the used-code result. | `quic_two_clients_and_code_replacement`, protocol `wrong_and_dummy_replies` |
| 6 | `waiting_for_save` defers retry. `Outcome::Wait` re-enters admission until the original deadline. Unknown retry invalidates the old attempt in core. | `quic_retry_before_finish_and_during_disk_commit`, `quic_device_key_survives_unconfirmed_second_pairing`, core `retry_ends_waiting_proof` |
| 7 | `pairing::CodeGuard` serializes core transitions. Host policy uses the state lock before the core lock. Proof work, media shutdown, HTTP and storage run outside the core lock. `maintain` ticks every 500 ms. | `quic_guest_arrives_during_save`, `quic_failed_save_and_pending_revoke`, core `concurrency_and_rolling_minute` |
| 8 | `HostRuntime::new` registers loaded pairings before listeners start. | `quic_restart_forgets_visits` |
| 9 | `policy::pair_inner` transfers the save guard into the actual blocking write. A known pre-rename failure returns no token. Lost results invalidate the code and start reconciliation. | `quic_failed_save_and_pending_revoke`, `lost_commit_reconciles_exact_record_or_removes_it` |
| 10 | `policy::Saves`, `pair_inner`, `persist_in_turn` and `reconcile` serialize storage. The writer reserves the identity. Recovery compares the entire previous record and asks core to authorize restoration. Other results are removed. Retries retain the original withdrawal identity. | `lost_commit_reconciles_exact_record_or_removes_it`, `stale_removal_after_watcher_and_repair`, core `disk_restoration_rechecks_locked_state`, session `approval_must_survive_store_commit_and_credential_handoff` |
| 11 | `short_id::client` persists kind on the first save. `config::trust_pairings` defaults old records to app and clears browser permissions. `session.rs` gates independent sessions, virtual displays, clipboard, gamepad and updates. | `browser_scope_and_host_diagnostics`, `quic_guest_audio_policy`, config `earlier_versions_keep_every_pairing_and_their_switches_end_with_them` |
| 12 | `revoke_code` and `cli.rs` distinguish pending save/check from completion. `policy.rs` locks out withdrawn credentials until durable removal. The watcher retries failed writes. | `quic_failed_save_and_pending_revoke`, `stale_removal_after_watcher_and_repair`, core `revoke_sees_a_check_in_progress` |
| 13 | `session.rs` watches transport loss and drops the session even during a blocked write. EOF and failed writes start both clocks before synchronous teardown. | `write_failure_starts_cleanup_before_key_release`, `clean_eof_starts_cleanup_before_producer_stop`, `quic_cancelled_takeovers_release_only_after_cleanup`, core `sleep_jump_and_each_gap` |
| 14 | `PairingCodes::stop` targets the matching lease. `CodeGuard` drains disk checks at both lock boundaries. Policy, revoke, resume and takeover stop affected leases. | `managed_guest_blocks_pipe_and_console`, `paired_cleanup_blocks_pairing_without_reporting_a_guest`, `pause_forgets_guest_before_same_endpoint_returns`, `resume_stops_input_and_expires_disconnected_visits`, core `regression_forced_cleanup` |
| 15 | `SessionSlotGuard::drop` releases input, stops producers and waits for video, audio and WebRTC senders before closed. `maintain` warns after 15 seconds without forcing release. | `quic_input_takeover` and `rtc_input_takeover` hold the real video sender at exit and issue 16 stale stops. Both check the tracked count and key release. |
| 16 | `short_id::acquire` polls the reservation and transport. `Reservation::drop` releases abandoned slots. Cleanup checks the reservation owner before handoff. | `quic_cancelled_takeovers_release_only_after_cleanup` covers removal, disable, disconnect, five-second expiry and stale close. `quic_racing_devices_and_guest_reconnect` covers two different devices clicking together, repeated guest attempts, a stale click and simultaneous arrival on a free desktop. |
| 17 | `session.rs` checks the lease at input application for QUIC, SCTP and gamepad. Screen startup follows admission. | `quic_input_takeover`, `rtc_input_takeover`, core `takeover_races_and_stale_cleanup` |
| 18 | `PairingCodes::open`, `create_code` and guest admission guard both long-term formats through cleanup. Nearby approval checks desktop occupancy at review and handoff. | `managed_guest_blocks_pipe_and_console`, `quic_guest_arrives_during_save`, session `nearby_approval_keeps_unused_short_code` |
| 19 | `short_id::sleep_ms` compares uptime including and excluding suspend. `maintain` passes the previous tick to resumed. Wall time alone cannot signal wake. | `resume_stops_input_and_expires_disconnected_visits`, core `sleep_jump_and_each_gap`. Actual suspend detection needs hardware. |
| 20 | Code and transport diagnostics omit secret payloads and attempts. `HostState::temporary` is excluded from persistence. The console displays a requested code once. | `browser_scope_and_host_diagnostics` captures Host tracing and checks sensitive values and message labels. `quic_restart_forgets_visits` checks serialized state. |
| 21 | `directory::client` disables retries and redirects, with a 20-second timeout. `put` caps bodies at 4096 bytes and preserves the edge delay after truncation. | `oversized_reply_preserves_delay` covers missing and supplied delays plus interrupted bodies. |
| 22 | `Directory::start` restores or defaults, scopes snapshots by normalized URL and endpoint, persists after re-enable, before sending and after completion, and treats uncertain results as unavailable. | `local_directory_and_number_retry`, core `ambiguous_change_recovers_by_put_even_after_restart` |
| 23 | An idle-only request slot prevents queued clicks. `finish_change` reports failure, limit or success. The number cache refreshes before notification. Only an ambiguous rotation suspends the last number. A failed pre-send save cancels a click and preserves PUT backoff. Staleness is a warning. | `unsent_change_keeps_number_but_lost_reply_hides_it`, `one_click_gets_one_answer_even_on_clock_or_conflict`, `local_directory_and_number_retry`, core `randomized_clicks_are_single_use_and_puts_survive` |
| 24 | Relay-off prevents reporter startup and writes a disabled marker. Missing routes pass None. A restored marker signals re-enable once. Only a durably acknowledged ordinary PUT clears it. | `only_explicit_reenable_reports_again`, `background_directory` inside the local relay test, core `reenable_put_survives_restart` |
| 25 | `server.rs` passes the canonical source IP. `short_id::initial` caps requests per source, selects the matching address family's UDP port and retains key and port on pass exhaustion. | `locate_uses_only_the_tls_peer_address_family`, `locate_exhaustion_and_frame_limit`, `tls_locate_to_quic_and_outside_budget` |
| 26 | Deferred to phase 8. In phase 3 only QUIC supported the new code exchange. TLS carried locate requests and a pairing request that has since been retired. | `tls_locate_to_quic_and_outside_budget` |
| 27 | The client finish and Host result both use protocol name cleanup. | `quic_retry_and_takeover`, protocol `sanitize_before_client_finish`, `cleaned_host_names_fit_the_result_frame` |
| 28 | `display_name` prefixes iroh names with kind and eight key characters. Device and guest JSON include kind and the full identifier. Legacy TLS identifiers have no verified iroh key. | `browser_scope_and_host_diagnostics`, `console_ends_only_named_guest` |

## Reproduction and limits

Run Rust commands from `host` with `CARGO_BUILD_JOBS=4` or less and `DESKPANE_LOOPBACK_ONLY=1`. Use isolated temporary state and mock backends. Run the directory test with local dependencies installed in `deploy/directory`, the `local-relay` example from `client-web` and the Host library test executable. Pass their absolute paths to `node deploy/directory/tests/host-loopback.mjs` from the repository root. This helper owns the relay and Miniflare lifetime. It never needs a cloud account.

The background test starts with reporting disabled, restarts against the local Worker, reads and verifies the signed lookup record, connects through the relay, changes the number, checks that the old lookup fails and retries the original grant. The loopback relay speaks HTTP. Test code translates just its scheme to HTTPS for directory records and back for transport. A second fixture deliberately resets the local quota counter to exercise the server limit. No public directory was contacted.

The standalone control switch allows existing and reconnecting paired viewers while disabling input, matching the existing pause behavior. Managed remote access shutdown ends the desktop. Old session keys retain their previous reconnect and replacement policy. The new five-minute rule and explicit takeover use code guests. A rollback that discards client kind requires removing paired browsers first.

Real QUIC covers client competition, interrupted handoffs and all four cancellation outcomes. The shared core exercises the remaining orderings in design section 5.4 with a controlled clock. The two media tests exercise late input on both transports. They do not replay every ordering twice. Nearby approval uses a simulated valid route. The service test invokes the request handler in process. Real LAN discovery and neighbor classification, VPN and forwarding behavior, OS suspend and resume, native audio and display teardown, Windows service pipe and elevated desktop behavior, and macOS permissions need separate hardware acceptance. CI compilation does not establish these behaviors.

## Initial Linux validation results

| Run | Result |
| --- | --- |
| Host library selection covering sessions, policy, temporary access, local requests, CLI, migration, short IDs, directory and WebRTC | 153 passed, including the opt-in isolated WebRTC test |
| Local Worker and live iroh relay, including number change and retry | 1 passed in 7.63 seconds |
| Selected existing TLS and iroh integration tests using mock desktops | 3 TLS and 6 iroh passed |
| Code, protocol and Host core packages including doctests | 119 passed, 1 optional timing benchmark ignored |
| Isolated directory smoke suite with the fix from #91 | 17 passed |
| Strict all-target Clippy for Host, Host core and code | Passed |
| Client dependency checks | GPUI test compilation and browser all-target Clippy passed with locked dependencies |

The 37-test focused Host run overlaps the 153-test selection. Counts exclude CI. Local runs used at most four compilation jobs. The directory smoke failure on an earlier revision came from the shared lookup quota. The isolated suite passed after merging the upstream fix.

## Review regressions

The following cases failed on the earlier implementation. The input tests exercise both transport paths with a synthetic desktop. The local directory test uses two independent Worker instances, a fixed directory clock and a live loopback relay.

| Regression | Check |
| --- | --- |
| The heartbeat ends a visit before the resume observer runs | Core `review_resume_after_disconnect` anchors the gap at the last tick. `resume_never_backdates_a_guest_before_admission` and `admission_between_tick_and_sleep_still_counts_sleep` bound the gap by admission while counting sleep for existing guests. |
| A standalone viewer reconnects with input paused | `review_pause_allows_paired_viewers` checks disabled control in Welcome. `control_on_restores_input_for_a_paired_viewer` checks suppressed input while paused and restored input on the same connection after `control on`. Managed shutdown retains its separate access gate. |
| Route selection is incomplete | Up to eight discoveries can wait four seconds for selection and neighbor verification. `non_lan_discovery_returns_without_charging` checks immediate rejection of a selected loopback route without spending an attempt. |
| An unknown Hello queues behind storage | `review_unknown_hello_skips_disk` stalls a real write and requires rejection before releasing it. External additions become visible through the policy watcher. |
| A rejected request discloses the Host | In phase 3, `review_rejection_hides_host` checked both identity fields on rejected pairing and session key requests. It now covers session keys. `invalid_codes_and_unauthenticated_messages_never_grant_access` checks rejection of the retired request. |
| A duplicate withdrawal replaces the pending operation | Policy `review_repeated_withdrawal_waits_for_disk` verifies the stored value. `stale_removal_after_watcher_and_repair` independently protects replacement credentials. |
| A failed handoff leaves a core pairing | `review_undelivered_approval_leaves_no_pairing` drops the receiver and checks the core index. |
| Input holds the pairing lock | `quic_input_takeover` and `rtc_input_takeover` probe the mutex inside key injection, stall the sender, submit late input and verify exactly one press and release. The gamepad branch uses the same short check. |
| Cleanup stalls | `review_stalled_cleanup_is_visible` waits 17 seconds, checks `desktop_restart_required` and long-term blocking, then verifies recovery after cleanup. |
| Generate appears to succeed during a visit | `managed_guest_blocks_pipe_and_console` checks both the foreground error and the translated diagnostic in a service reply. `mixed_guests_show_active_visit_and_end_all` checks the active visitor and the scope of the panel action. |
| Ordinary renewal loses a usable mapping | Core `review_renewal_keeps_last_number` and Host `local_directory_and_number_retry` check directory selection across restarts, live lookup and fresh QUIC grants during a 503 and after recovery. |
| A bad request blocks all future renewals or an extreme retry header blocks the process | Core `review_bad_request_expires_at_renewal` and `review_retry_after_is_bounded` cover the next weekly opportunity and the one-day cap. |

Linux CI runs the two opt-in tests through `host-loopback.mjs`. Each child must report exactly one successful test by name. `host-runner.test.mjs` covers zero matches, a different test, normal output, early exit, EOF and missing startup output.

The local pipe still has strict legacy readers. A future versioned panel request should carry client kind explicitly so the panel can distinguish browser restrictions from an older service and localize type labels without parsing display names. The current labels retain the key prefix. Exhausted location budgets close the request without a new wire response. A failed disk verification during access shutdown still requires pairing again. Hardware acceptance includes slow Windows input hooks and prompt removal of a virtual display during a busy disconnect.
