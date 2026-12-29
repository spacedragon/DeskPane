MIT OR Apache-2.0 `noq` 1.7.0 and `noq-proto` 1.7.0 from crates.io (n0-computer/noq, tag `noq-v1.7.0`).
DeskPane adopts the MIT license option; `LICENSE-MIT` and `LICENSE-APACHE` are kept unchanged in both crates.

## Changes

Maintenance bounds checks and non-panicking handle cleanup:

- `noq-proto/src/frame.rs`:
  - Add `fit_ack_blocks` and `encoder_fitting` helpers to bound encoded ACK range counts to the available packet buffer.
  - Account for actual `error_code` and `frame_type` encoded widths (plus reason length varint width) in `ConnectionClose::encode` and `ApplicationClose::encode` via `fit_close_reason_len`.
- `noq-proto/src/connection/qlog.rs`:
  - Limit `AckEncoder` and `PathAckEncoder` qlog events to the ranges actually encoded.
- `noq-proto/src/connection/ack_frequency.rs`:
  - Add size helper used before writing `ACK_FREQUENCY` frames.
- `noq-proto/src/connection/mod.rs`:
  - Check remaining packet space before writing `ACK`, `PATH_ACK`, `ACK_FREQUENCY`, and one-byte control frames (`HANDSHAKE_DONE`, `PING`, `IMMEDIATE_ACK`).
  - Reserve space for a pending `CONNECTION_CLOSE` frame before writing acknowledgements. Defer acknowledgements that do not fit to the next packet; when a single acknowledgement still exceeds the available space, truncate it to the newest ranges that fit (omitted older ranges are not proactively re-sent).
  - Regression tests in `noq-proto/src/frame.rs`, `noq-proto/src/connection/qlog.rs`, `noq-proto/src/connection/mod.rs`, and `noq-proto/src/tests/multipath.rs`:
    `close_frames_fit_and_decode_across_field_widths`, `truncated_ack_qlog_matches_decoded_frame`,
    `ack_encoder_fitting_exact_across_limits`, `due_acks_drain_across_packets_without_spinning`,
    `close_packet_reserves_space_with_many_ack_ranges`, and `full_packet_defers_control_and_ack_frequency_frames`.
- `noq/src/mutex.rs`:
  - Add `try_lock_unpoisoned` helper (both `lock_tracking` and default implementations). Keep `lock()` panicking on poisoned mutexes so corrupted state is never reused.
- `noq/src/connection.rs`, `noq/src/send_stream.rs`, `noq/src/recv_stream.rs`, `noq/src/path.rs`:
  - Update `Drop` / `on_drop` paths (`ConnectionRef`, `OnClosed`, `SendStream`, `RecvStream`, `PathRef`) to use `try_lock_and_wake` / `try_lock_without_waking`, logging once per connection via `tracing::error!` when a lock is poisoned and returning without panicking during unwinding.
  - Regression tests in `noq/src/tests.rs`: `drops_after_poison_do_not_panic` and `recv_stream_drop_all_data_read_after_poison_does_not_panic`.

`noq` and `noq-proto` must always be patched together across `host`, `client-gpui`, and `client-web`.

## Removing This Patch

Remove this directory when an upstream release of `noq` and `noq-proto` includes equivalent bounds checks for ACK/frame encoding, `CONNECTION_CLOSE` space reservation, and non-panicking handle drops. If only part is included upstream, carry the remaining changes onto the newer release.

1. Adapt and run the regression tests listed above against the new upstream release (they rely on local test helpers such as `test_fill_pending_acks`, `poison_for_test`, and `encoder_fitting`) to verify they pass without local changes.
2. Remove the `noq` and `noq-proto` lines from `[patch.crates-io]` in `host/Cargo.toml`, `client-gpui/Cargo.toml`, and `client-web/Cargo.toml`.
3. Delete `third_party/noq/` and remove its references from `.github/workflows/ci.yml`, `.github/workflows/deploy-web.yml`, and `host/crates/deskpane-host/build_info.rs`.
4. Run `cargo update -p noq -p noq-proto` in `host`, `client-gpui`, and `client-web`, confirming each `Cargo.lock` restores `source` and `checksum` on matching versions.
5. Restore `INTRO` in `scripts/third-party-notices.py` and regenerate `THIRD-PARTY-NOTICES.txt`.

## Maintenance Notes

- Patch entries suppress newer compatible crates.io releases as long as the patched version satisfies version requirements; check upstream releases periodically.
- If a dependency update (such as `iroh`) requires a newer semver-incompatible `noq` version, Cargo emits a warning and falls back to crates.io, recording `[[patch.unused]]` in `Cargo.lock`. CI checks all three lockfiles to catch this.
