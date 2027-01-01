#!/usr/bin/env python3
"""Run only the Mac clipboard and synthetic media fixtures, offline and guarded.

Use --check-only to build and inspect all five test binaries without executing
any. With no arguments each allowlisted test runs separately in a fresh home.
"""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

CLIENT = Path(__file__).resolve().parents[1] / "client-gpui"
BUILD = CLIENT / "target" / "build-isolated"
# Test executable, exact libtest name, number of protected processes (including parent).
IMAGES = "ui::controller::images::tests::"
OWNERS = "model::clipboard_owner::tests::"
CASES = {
    **{name: ("deskpane_gpui", "ui::controller::clipboard_access::tests::" + name, 1) for name in (
        "sync_reopened_during_a_host_pause",
        "sync_does_not_override_control_or_a_full_queue",
        "view_only_outlasts_the_host_pause",
        "backlogged_control_does_not_revoke_fresh_text",
        "a_backlogged_answer_cannot_claim_new_control",
    )},
    "text-control": ("deskpane_gpui", "ui::controller::clipboard_access::tests::session::text_requires_control_in_both_directions", 1),
    "text-awaiting-picture": ("deskpane_gpui", "ui::controller::clipboard_access::tests::session::waiting_for_a_picture_does_not_authorize_backlogged_text", 1),
    "image-first-control": ("deskpane_gpui", IMAGES + "transition::first_control_reply_keeps_the_first_image", 1),
    "control-queue-full": ("deskpane_gpui", IMAGES + "transition::full_control_queue_cannot_start_a_turn", 1),
    "text-hidden-picture": ("deskpane_gpui", IMAGES + "transition::hidden_picture_keeps_only_existing_text_control", 1),
    "text-late-hidden": ("deskpane_gpui", IMAGES + "media::late_hidden_picture_cannot_revive_revoked_text", 1),
    "text-hidden-reopen": ("deskpane_gpui", IMAGES + "media::sync_reopens_while_controlled_picture_is_hidden", 1),
    "text-retake-picture": ("deskpane_gpui", IMAGES + "media::retaking_control_requires_a_new_picture_after_revocation", 1),
    "text-source-failure": ("deskpane_gpui", IMAGES + "media::hidden_network_control_ends_before_a_failed_card_start", 1),
    "text-visible-resume": ("deskpane_gpui", IMAGES + "media::a_visible_controller_confirms_again_before_text_resumes", 1),
    "text-legacy-control": ("deskpane_gpui", "ui::controller::clipboard_access::tests::session::only_non_reporting_peers_retain_implicit_text_control", 1),
    "image-limit-side": ("deskpane_gpui", IMAGES + "limits::image_offers_limit_each_side_independently", 1),
    "image-limit-pixels": ("deskpane_gpui", IMAGES + "limits::image_offers_limit_the_pixel_count_with_both_sides_in_range", 1),
    "image-limit-bytes": ("deskpane_gpui", IMAGES + "limits::image_offers_limit_encoded_bytes_for_a_single_pixel", 1),
    "image-refuse-oversized": ("deskpane_gpui", IMAGES + "controller::refusal::oversized_image_never_pastes_old_text", 1),
    "image-refuse-invalid": ("deskpane_gpui", IMAGES + "controller::refusal::invalid_image_never_pastes_old_text", 1),
    "image-refuse-busy": ("deskpane_gpui", IMAGES + "controller::refusal::busy_host_never_pastes_old_text", 1),
    "image-enter-command-v": ("deskpane_gpui", IMAGES + "controller::refusal::enter_cancels_a_pending_command_v", 1),
    "image-click-control-v": ("deskpane_gpui", IMAGES + "controller::refusal::click_cancels_a_pending_control_v", 1),
    "image-click-shift-insert": ("deskpane_gpui", IMAGES + "controller::refusal::click_cancels_a_pending_shift_insert", 1),
    "image-expired-control-v": ("deskpane_gpui", IMAGES + "controller::refusal::an_expired_control_v_ignores_the_late_image_ack", 1),
    "image-expired-settle": ("deskpane_gpui", IMAGES + "controller::refusal::expired_image_paste_refuses_via_settle_paste_and_documents_uncanceled_upload", 1),
    "image-release-command-v": ("deskpane_gpui", IMAGES + "controller::refusal::command_v_releases_once_after_matching_image_ack", 1),
    "image-release-shift-insert": ("deskpane_gpui", IMAGES + "controller::refusal::shift_insert_releases_once_after_matching_image_ack", 1),
    "image-release-held": ("deskpane_gpui", IMAGES + "controller::refusal::held_modifiers_release_paste_cleanly_on_matching_image_ack", 1),
    "image-repaste-in-flight": ("deskpane_gpui", IMAGES + "controller::refusal::repaste_after_cancel_while_upload_in_flight_waits_for_image", 1),
    "image-paste-after-late": ("deskpane_gpui", IMAGES + "controller::refusal::direct_paste_after_late_image_write_never_pastes_stale_content", 1),
    **{"image-newest-" + key: ("deskpane_gpui", IMAGES + "controller::refusal::newest::" + name, 1) for key, name in (
        ("host-text", "host_text_copied_during_the_conversion_wins"),
        ("host-image", "host_image_copied_during_the_conversion_wins"),
        ("host-files", "host_files_copied_during_the_conversion_win"),
        ("host-accepted", "a_host_copy_wins_over_an_accepted_upload"),
        ("local", "a_local_copy_wins_over_an_accepted_upload"),
        ("next-paste", "an_image_that_outlives_its_paste_serves_the_next_one"),
        ("paste-ends", "a_paste_ends_with_the_image_that_gave_way"),
        ("paste-refused", "a_paste_ends_with_the_upload_that_the_host_refused"),
        ("paste-again", "pasting_again_inserts_what_replaced_the_upload"),
        ("echo", "an_echo_or_a_repetition_does_not_end_an_image"),
        ("crossing", "an_earlier_host_copy_that_arrives_later_wins_like_text"),
        ("offered", "an_offered_image_still_replaces_what_the_host_sent_before"),
        ("text-files", "copies_of_text_and_files_cross_as_before"),
    )},
    **{"image-withdraw-" + key: ("deskpane_gpui", "transport::client::images::tests::" + name, 1) for key, name in (
        ("order", "an_image_is_withdrawn_only_before_its_offer_left"),
        ("last-moment", "an_unwanted_image_is_not_offered_at_the_last_moment"),
    )},
    "controller-images": ("deskpane_gpui", IMAGES + "controller::the_controller_carries_images", 2),
    "owner-processes": ("deskpane_gpui", OWNERS + "processes_never_share_the_clipboard", 3),
    **{name: ("deskpane_gpui", IMAGES + name, 1) for name in (
        "first_focus_keeps_new_copies_off_the_old_host",
        "images_go_both_ways_once",
        "sync_continues_while_the_window_is_in_the_background",
        "an_image_copied_before_the_host_said_yes_is_not_lost",
        "the_newest_copy_wins",
        "nothing_survives_the_end_of_permission",
        "an_image_never_reaches_another_session",
        "images_that_cannot_be_sent_never_paste_something_older",
        "without_images_text_works_as_before",
        "a_copy_goes_only_to_the_session_that_was_used_last",
        "a_late_image_never_crosses_over_to_another_session",
        "copies_made_while_access_is_paused_are_never_sent_later",
    )},
    **{name: ("deskpane_gpui", OWNERS + name, 1) for name in (
        "the_session_that_the_user_turned_to_owns_the_clipboard",
        "busy_focus_preserves_the_claim",
        "a_delayed_focus_cannot_replace_a_newer_event",
        "being_in_front_is_not_enough",
        "nobody_takes_over_in_the_middle_of_something",
        "a_session_that_waited_for_the_lock_does_not_take_back_a_newer_claim",
        "permission_that_ends_while_waiting_for_the_lock_takes_nothing",
        "each_board_has_its_own_owner",
    )},
    **{name: ("deskpane_gpui", "model::clipboard::tests::" + name, 1) for name in (
        "an_older_text_is_not_pasted_after_access_returned",
        "a_copy_made_while_sync_was_off_is_not_replaced_by_an_older_one",
        "a_late_answer_does_not_release_a_paste_after_access_returned",
        "only_another_host_or_a_new_copy_ends_what_an_outage_left_behind",
        "a_paste_waits_while_nobody_can_tell_what_was_copied",
    )},
    **{name: ("deskpane_gpui", "transport::client::handover::" + name, 1) for name in (
        "a_waiting_copy_does_not_outlive_the_turn",
        "the_user_interface_can_end_a_turn_before_the_queue_moves",
        "no_more_pixels_leave_after_the_turn",
        "a_copy_that_waits_for_the_network_does_not_outlive_the_turn",
        "a_takeover_is_before_or_after_the_bytes_never_between",
        "a_copy_waits_for_the_lock_but_not_for_long",
        "a_busy_reader_allows_input_heartbeats_and_close",
        "a_busy_reader_processes_withdrawal_before_a_copy",
        "a_slow_owner_can_finish_without_losing_the_stream",
    )},
    **{name: ("deskpane_gpui", "transport::client::text_grant::" + name, 1) for name in (
        "received_text_cannot_borrow_a_later_grant",
        "text_from_before_the_host_ended_control_never_leaves",
        "queued_text_does_not_outlive_its_grant",
        "sync_has_to_be_turned_on_on_the_wire",
        "a_legacy_host_gets_no_policy_messages",
        "taking_from_the_queue_checks_the_grant",
        "a_policy_change_waiting_behind_a_write_retires_unsent_text",
    )},
    # Keep the existing case key for the cross-platform withdrawal test.
    "clipboard_withdrawal_waits_for_an_in_flight_native_write_only": (
        "deskpane_gpui", "transport::client::text_grant::clipboard_withdrawal_and_a_dispatched_write", 1,
    ),
    **{name: ("deskpane_gpui", "transport::client::shutdown::" + name, 1) for name in (
        "blocked_desktop_shutdown",
        "failed_or_stalled_write_cannot_hold_a_closing_session",
        "outbound_file_offers_require_the_current_connections_confirmation",
    )},
    **{name: ("deskpane_gpui", "transport::client::clipboard_limit::" + name, 1) for name in (
        "a_frame_over_the_limit_ends_the_session",
        "an_oversize_copy_is_refused_and_the_session_goes_on",
    )},
    **{name: ("deskpane_gpui", "transport::client::file_clipboard::" + name, 1) for name in (
        "file_clipboard_wire",
        "service_gate_disconnect_revokes_the_grant",
    )},
    **{name: ("deskpane_gpui", "transport::client::file_handover::" + name, 1) for name in (
        "copied_files_that_are_sent_stop_with_the_turn",
        "copied_files_that_are_fetched_stop_with_the_turn",
        "an_old_refusal_does_not_end_a_new_offer_of_files",
    )},
    "still": ("deskpane_gpui", "bridge::macos::tests::macos_444f_still_roundtrip", 1),
    "paste": ("deskpane_gpui", "ui::controller::paste_tests::confirmations_reach_the_controller_before_the_next_poll", 2),
    "host-update-staging": ("deskpane_gpui", "ui::controller::remote_clipboard_tests::recovery::host_update_retries_after_a_delayed_stop", 1),
    "host-update-expiry": ("deskpane_gpui", "ui::controller::remote_clipboard_tests::recovery::host_update_expiry_discards_late_welcome_routes_and_commit", 1),
    "host-update": ("deskpane_gpui", "ui::controller::remote_clipboard_tests::recovery::host_update_reconnects_and_detects_rollback", 1),
    "recovery": ("deskpane_gpui", "ui::controller::remote_clipboard_tests::recovery::a_partial_copy_ends_only_its_session", 1),
    "text-in-flight": ("deskpane_gpui", "ui::controller::remote_clipboard_tests::recovery::text_policy::submitted_text_is_refused_after_global_withdrawal", 1),
    "text-coalesced": ("deskpane_gpui", "ui::controller::remote_clipboard_tests::recovery::text_policy::one_new_generation_retires_queued_and_unseen_text", 1),
    "image-quic": ("deskpane_gpui", "ui::controller::remote_clipboard_tests::recovery::image_quic::fresh_images_after_reopening", 1),
    "remote": ("deskpane_gpui", "ui::controller::remote_clipboard_tests::a_private_pasteboard_syncs_with_a_host_over_quic", 3),
    "handoff": ("deskpane_gpui", "ui::controller::handed_over_host_tests::the_agreed_order_works_with_a_handed_over_host", 2),
    "early": ("deskpane_gpui", "ui::controller::handed_over_host_tests::an_early_end_leaves_the_observation_incomplete", 2),
    "deny": ("mac_clipboard", "rejects_invalid_private_board", 1),
    "text": ("mac_clipboard", "local_copies_work_without_a_session", 2),
    "files": ("mac_clipboard", "files_never_replace_a_newer_copy", 2),
    "image": ("mac_clipboard_image", "images_keep_their_pixels_and_never_replace_a_newer_copy", 2),
    "no-devices": ("pcm", "decoder_never_falls_back_to_local_devices", 1),
    "pcm": ("pcm", "pcm_quic_to_player_reorder_loss_and_stream_fence", 1),
    "pair": ("iroh", "ticket_pair_save_reconnect_and_control", 1),
    "opus": ("iroh", "end_to_end_iroh_datagram_opus_decodes_via_native_bridge", 1),
    "video": ("iroh", "end_to_end_iroh_uni_stream_video_decodes_via_real_videotoolbox_to_420f_slot", 1),
    **{name: ("deskpane_gpui", "transport::client::delivery_tests::" + name, 1) for name in (
        "rejected_cursor_change_ends_delivery_even_after_a_rapid_reversal",
        "device_off_leaves_room_for_release_policy_and_cancel",
        "earlier_enable_cannot_undo_a_later_close",
        "stalled_writer_delivers_off_before_resume",
        "undeliverable_controls_end_the_blocked_session",
        "a_second_close_cannot_be_lost_behind_a_saturated_reopen",
        "protecting_a_toggle_cannot_cost_a_queued_key_release",
        "a_full_control_fifo_cannot_promise_a_257th_frame",
        "a_key_up_stays_safe_after_the_toggle_leaves",
        "a_key_up_or_withdrawal_may_replace_a_mouse_move",
        "a_key_up_survives_a_stalled_frame_after_the_withdrawal",
        "a_refused_change_does_not_cost_files_and_images",
        "a_controller_whose_picture_returns_must_be_heard",
        "a_shortcut_or_click_arrives_whole_or_ends_the_session",
        "only_replaceable_input_makes_room",
        "busy_input_outlasts_any_stall_that_the_heartbeat_allows",
    )},
    **{name: ("deskpane_gpui", IMAGES + "media::queue::" + name, 1) for name in (
        "ready_cannot_overtake_device_off",
        "ready_cannot_evict_device_off",
        "delivered_off_survives_rejected_enable",
        "device_off_survives_a_full_queue_and_failed_reopen",
        "an_enable_that_cannot_leave_turns_the_switch_back",
        "turning_sync_off_always_counts",
        "toggling_twice_cannot_replay_a_superseded_copy",
        "device_off_preserves_input_release",
        "the_host_lets_go_of_a_key_after_device_off_left",
        "an_unsendable_key_up_ends_the_session_and_releases_it",
        "the_host_never_types_a_part_of_a_shortcut",
        "a_new_picture_confirms_control_or_ends_the_session",
        "a_refused_click_can_be_repeated",
    )},
    **{name: ("deskpane_gpui", IMAGES + "media::connection::display_control::" + name, 1) for name in (
        "live_cursor_transitions_leave_held_keys_and_the_picture_alone",
        "desktop_cursor_follows_presented_pixels_across_auto_scene_changes",
        "a_viewer_needs_a_presented_picture_and_a_new_click_to_take_over",
        "a_paused_controller_can_cancel_before_the_host_resumes",
        "a_desktop_joining_a_paused_host_can_cancel_before_resume",
        "first_connection_without_a_grant_offers_one_explicit_takeover",
        "automatic_redial_cannot_reclaim_control_from_an_application",
        "a_full_decode_cycle_without_a_draw_cannot_renew_an_expired_receipt",
        "queued_health_cannot_renew_an_old_picture_after_wrap",
        "display_edits_apply_saved_replace_only_to_a_resumed_extension_once",
        "display_edits_require_the_desktop_grant_during_application_handoff",
        "display_edits_cancel_requests_on_both_sides_of_the_host_queue",
    )},
    **{name: ("deskpane_gpui", IMAGES + "media::connection::" + name, 1) for name in (
        "desktop_exit_stops_media_and_releases_input_before_display_removal",
        "closing_an_unconfirmed_virtual_display_removes_only_that_request",
        "remote_cursor_owner_survives_late_blur_desktop_exit_and_reactivation",
        "cursor_handoff_rejects_an_outside_hide_and_consumes_restore_before_reentry",
        "cursor_handoffs_between_desktop_and_app_keep_the_displayed_mode",
        "automatic_redial_keeps_a_hotplugged_card_cursor_independent_of_network_video",
        "display_edits_long_errors_keep_the_switch_clickable",
        "display_edits_retry_first_replace_after_a_failed_rollback",
        "display_edits_reopen_after_pending_physical_restoration",
        "display_edits_keep_only_the_latest_mode_and_layout",
        "display_edits_hold_a_close_through_an_idless_failure",
        "display_edits_accept_headless_extend_when_a_monitor_returns_during_setup",
        "display_edits_wait_for_the_requested_layout_or_a_real_fallback",
        "display_edits_cannot_swallow_a_close_even_when_a_change_fails",
        "decoder_pressure_across_same_stream_repairs_changes_the_wire_policy",
        "immediate_reentry_waits_for_the_same_host_slot",
        "reconnecting_repeats_a_local_close_before_control",
        "automatic_redial_stops_after_one_refusal_in_an_open_window",
        "automatic_redial_backs_off_and_stops_after_four_link_failures",
        "a_close_that_could_not_be_saved_survives_a_reconnect",
        "a_close_that_met_a_busy_file_survives_a_reconnect",
        "a_failed_unpair_reads_the_list_again",
        "a_late_failure_ends_only_the_connection_it_came_from",
        "a_save_settles_only_the_closes_that_it_wrote",
    )},
    **{name: ("deskpane_gpui", IMAGES + "media::" + name, 1) for name in (
        "delayed_user_toggle_then_hide_cannot_confirm_a_new_permission",
        "delayed_ready_then_hide_cannot_confirm_a_second_resume",
        "a_backlogged_resume_cannot_borrow_the_readers_newer_epoch",
        "a_dropped_resume_needs_a_successfully_queued_visible_retry",
    )},
    "mixed_control_lock_preserves_other_formats_but_never_carries_text": (
        "deskpane_gpui", "transport::client::text_grant::mixed_control_lock_preserves_other_formats_but_never_carries_text", 1,
    ),
    "only_current_visible_control_reopens_text_after_an_initial_pause": (
        "deskpane_gpui",
        "ui::controller::clipboard_access::tests::session::only_current_visible_control_reopens_text_after_an_initial_pause", 1,
    ),
    **{name: ("deskpane_gpui", IMAGES + "mixed::" + name, 1) for name in (
        "a_locked_old_host_gets_images_and_files_while_text_stays_unread",
        "a_pause_during_a_look_stops_the_read_on_old_and_new_hosts",
        "negotiated_text_resumes_on_the_same_stream_with_one_read_per_copy",
        "new_text_behind_a_lock_holds_up_one_paste_for_each_shortcut",
        "images_and_files_behind_a_text_lock_are_pasted_at_once",
    )},
    **{name: ("deskpane_gpui", "model::clipboard::tests::" + name, 1) for name in (
        "locked_text_is_never_read_while_images_still_leave",
        "text_is_not_read_after_permission_ended_and_a_paste_does_not_pass",
        "an_image_on_its_way_still_holds_up_the_paste_after_the_notice",
        "a_waiting_paste_hears_only_about_the_copy_it_waited_for",
        "without_access_only_the_count_or_a_return_to_the_window_tells",
        "files_the_host_knows_hold_up_no_paste_until_it_refuses_them",
    )},
    **{name: ("deskpane_gpui", "model::clipboard::tests::" + name, 1) for name in (
        "permission_lost_and_regained_while_unfocused_starts_over",
        "a_copy_syncs_after_losing_focus_but_not_after_losing_permission",
        "only_a_confirmed_write_counts_as_synced",
        "a_paste_waits_for_the_confirmation_of_its_own_copy",
        "a_copy_that_was_not_delivered_keeps_older_text_from_being_pasted",
        "a_busy_clipboard_is_read_again_and_given_up_in_the_end",
        "an_unchanged_count_does_not_hide_a_copy_that_is_still_being_read",
        "a_host_without_sync_keeps_its_own_clipboard_usable",
    )},
    **{name: ("deskpane_gpui", "model::paste::tests::" + name, 1) for name in (
        "an_unchanged_copy_is_pasted_once_when_confirmed",
        "a_confirmation_does_not_paste_when_the_user_already_copied_something_else",
        "a_confirmation_does_not_paste_after_access_ended",
        "a_paste_that_is_refused_or_late_is_over",
        "a_paste_waits_for_a_copy_that_is_still_being_read",
    )},
    "copy-crosses-notice": (
        "deskpane_gpui",
        "ui::controller::remote_clipboard_tests::recovery::image_quic::a_copy_that_crosses_the_notice_is_refused_and_never_pastes_the_older_one", 1,
    ),
    "undelivered-text-only": (
        "deskpane_gpui",
        "ui::controller::images::tests::mixed::undelivered::a_host_that_shares_only_text_does_not_lose_sight_of_a_copy", 1,
    ),
    "undelivered-image": (
        "deskpane_gpui",
        "ui::controller::images::tests::mixed::undelivered::a_failed_image_stays_refused_when_access_starts_over", 1,
    ),
    "undelivered-fetched-files": (
        "deskpane_gpui",
        "ui::controller::images::tests::mixed::undelivered::files_fetched_from_the_host_are_not_taken_for_a_new_copy", 1,
    ),
    "undelivered-late-read": (
        "deskpane_gpui",
        "ui::controller::images::tests::mixed::undelivered::text_that_is_read_while_the_host_ends_control_never_leaves", 1,
    ),
    "undelivered-quick-pause": (
        "deskpane_gpui",
        "ui::controller::images::tests::mixed::undelivered::a_paste_stops_while_the_window_has_yet_to_hear_of_a_pause", 1,
    ),
    "undelivered-offer": (
        "deskpane_gpui",
        "ui::controller::images::tests::mixed::undelivered::an_offer_of_files_counts_only_if_it_was_queued_and_not_refused", 1,
    ),
    "undelivered-unanswered": (
        "deskpane_gpui",
        "ui::controller::images::tests::mixed::undelivered::an_unanswered_offer_of_files_does_not_outlive_the_connection", 1,
    ),
    "undelivered-states": ("deskpane_gpui", "model::clipboard::tests::states::no_short_sequence_pastes_something_older_or_blocks_for_good", 1),
    "undelivered-reasons": ("deskpane_gpui", "model::clipboard::tests::states::no_detour_weakens_the_reason_of_a_failed_image", 1),
    "undelivered-unread": ("deskpane_gpui", "ui::controller::images::tests::mixed::undelivered::a_copy_that_was_never_read_holds_up_one_paste_only", 1),
    "undelivered-files-synced": ("deskpane_gpui", "ui::controller::images::tests::mixed::undelivered::an_offer_of_files_holds_up_no_paste_while_text_is_shared", 1),
    "undelivered-first-turn": ("deskpane_gpui", "ui::controller::images::tests::mixed::undelivered::a_first_turn_after_another_session_misses_nothing", 1),
    "undelivered-daily": ("deskpane_gpui", "model::clipboard::tests::states::a_plain_text_copy_is_never_held_up_for_good", 1),
}


def build():
    env = {k: v for k, v in os.environ.items() if not k.startswith(("DESKPANE_", "DYLD_"))}
    env.update(DESKPANE_BUILD_ISOLATED_TESTS="1", CARGO_PROFILE_DEV_DEBUG="0",
               CARGO_TARGET_DIR=str(CLIENT / "target" / "isolated-tests"),
               CARGO_BUILD_BUILD_DIR=str(BUILD))
    cmd = ["cargo", "test", "--locked", "--offline", "--no-run", "--message-format=json",
           "--lib", "--test", "mac_clipboard", "--test", "mac_clipboard_image", "--test", "iroh", "--test", "pcm"]
    result = subprocess.run(cmd, env=env, cwd=CLIENT, stdout=subprocess.PIPE, text=True)
    binaries = {}
    for line in result.stdout.splitlines():
        entry = json.loads(line)
        if entry["reason"] == "compiler-message":
            print(entry["message"]["rendered"], file=sys.stderr)
        if entry["reason"] == "compiler-artifact" and entry["profile"]["test"] and entry["executable"]:
            binaries[entry["target"]["name"]] = Path(entry["executable"])
    result.check_returncode()
    for name in sorted({case[0] for case in CASES.values()}):
        exe = binaries[name]
        symbols = subprocess.check_output(["nm", "-u", exe], text=True).splitlines()
        blocked = {"_dp_mac_create", "_dp_mac_supports_hevc_444_decode"}
        if "_dp_mac_test_guard" not in symbols or blocked.intersection(symbols):
            raise RuntimeError(f"{name} lacks the guard or imports the production bridge")
        load = subprocess.check_output(["otool", "-l", exe], text=True)
        paths = re.findall(r"^\s*path (.+) \(offset \d+\)$", load, re.M)
        if len(paths) != 1 or not paths[0].endswith("/isolated-swift/release"):
            raise RuntimeError(f"unexpected bridge search path for {name}: {paths}")
        lib = (Path(paths[0]) / "libDeskPaneMacBridge.dylib").resolve(strict=True)
        if BUILD.resolve() not in lib.parents or "_dp_mac_test_guard" not in subprocess.check_output(
                ["nm", "-gU", lib], text=True).split():
            raise RuntimeError(f"missing Swift protection in {lib}")
        if "_VTIsHardwareDecodeSupported" in subprocess.check_output(["nm", "-u", lib], text=True).split():
            raise RuntimeError(f"unexpected hardware probe in {lib}")
        print(f"Checked {name}", flush=True)
    return binaries


def run(binaries, key, board=None):
    name, case, expected = CASES[key]
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="deskpane-") as tmp:
        root = Path(tmp)
        profile, guards = root / "profile", root / "guards"
        profile.mkdir(mode=0o700)
        guards.mkdir(mode=0o700)
        # No inherited handoff, Host command, address, ticket, profile, pasteboard,
        # proxy, shell startup files or dynamic library overrides.
        env = dict(PATH="/usr/bin:/bin:/usr/sbin:/sbin", HOME=tmp, TMPDIR=tmp,
                   LANG="en_US.UTF-8", DESKPANE_LOOPBACK_ONLY="1",
                   DESKPANE_PROFILE_DIR=str(profile), DESKPANE_GUARD_DIR=str(guards))
        if board is not None:
            env["DESKPANE_PASTEBOARD"] = board
        result = subprocess.run([binaries[name], "--exact", case, "--test-threads=1"],
                                env=env, cwd=root, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                text=True, timeout=260)
        markers = [p for p in guards.iterdir() if p.name.isdigit() and p.read_bytes() == b"guarded"]
        if result.returncode or "test result: ok. 1 passed;" not in result.stdout or len(markers) != expected:
            raise RuntimeError(f"{case}: {len(markers)}/{expected} guarded processes\n{result.stdout}")
        if key == "recovery":
            timing = (profile / "recovery-ms").read_text()
            if not re.fullmatch(r"[0-9]+ [0-9]+ [0-9]+", timing):
                raise RuntimeError("missing recovery timings")
            print(f"Observed ms (default wait, automatic dial, automatic connection) = {timing}")
        if key == "image-quic":
            rows = (profile / "image-quic").read_text().splitlines()
            if len(rows) != 4 or not all(re.fullmatch(r"[0-9]+( [0-9]+){8}", row) for row in rows):
                raise RuntimeError("missing image observations")
            print("Image QUIC: old lease, new lease, baseline, policies, image states, "
                  "closed wait ms, no replay ms, PNG bytes, no echo ms")
            for label, row in zip(("host stepped", "client stepped", "host rapid", "client rapid"), rows):
                print(f"{label} = {row}")
            download = (profile / "image-download").read_text()
            if not re.fullmatch(r"[0-9]+( [0-9]+){8}", download):
                raise RuntimeError("missing download observations")
            print("Downloads (old/new lease, initial/held/fresh PNG bytes, "
                  f"initial quiet/off/no replay/fresh quiet ms) = {download}")
        label = f"{key} (board={board!r})" if key == "deny" else key
        print(f"Passed {label}, guarded processes = {expected}", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check-only", action="store_true")
    parser.add_argument("cases", nargs="*", help=", ".join(CASES))
    args = parser.parse_args()
    if sys.platform != "darwin" or set(args.cases) - CASES.keys():
        parser.error("requires macOS and allowlisted case names")
    tests = build()
    if not args.check_only:
        for key in args.cases or CASES:
            if key == "deny":
                for board in (None, "", "NSGeneralPboard", "com.deskpane.test.", "com.deskpane.test.invalid"):
                    run(tests, key, board)
            else:
                run(tests, key)
