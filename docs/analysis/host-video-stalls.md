# Host video stalls, desktop checks and redirected logs

## What the traces establish

Two unpaused 4K60 runs on `c8e2d75` had a long interval between the encoded
picture and the completed write. Both were normal delta frames. The client's
presentation gaps were about 517 and 1,700 ms respectively. The next
capture timestamp was already late on the host.

| Workload | Sequence | Encode ms | Encoded to sent ms | Queue + send ms | Next capture delta ms | ACK delivery ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPU load | 1610 | 12.438 | 512.157 | 4.702 | 520.419 | 12 |
| Scene changes | 1148 | 10.777 | 1679.210 | 5.602 | 1684.728 | 15 |
| Earlier controller (C00) | 1453 | 7.760 | 1555.114 | 6.132 | 1557.053 | 20 |

In the 33-run retest, all 79,657 sends matched a unique picture by capture
timestamp within their run. Only the first two intervals reached 500 ms.
The 198 ms maximum for `ea5531e` applies only to the five single-pause
runs in that retest.

A wider search of 69 host logs subtracted queue and send times from
each matched interval and looked for residuals above 250 ms followed
by another write. It found zero among 27,077 matches on `4210911` (six
logs), one among 87,955 on `ea5531e` (28 logs) and two among 68,725 on
`c8e2d75` (35 logs). The earlier C00 frame in epoch 6 spent 0.087 ms
queued and 6.045 ms sending. This symptom predates strategy D. Workloads
and durations differed, so the counts cannot establish relative risk.

The sender can yield to overdue frames for 150 ms. It can reset the
accounting origin after yielding or credit earlier pacing, so the per-frame
queue number alone cannot rule out waiting. The host windows reported
through the client also record the maximum **before** this adjustment.
That maximum was 1.973 ms in the window containing 1610 and 0.208 ms
at 1148. Both previous frames had already been acknowledged. The logged
rates of 384 and 194.62 Mbps would serialize the payloads in roughly
5.4 and 5.7 ms even without credit for the first chunk. At 60 fps
the AMF capacity wait is bounded by two frame periods and half the
original deadline. The 650 ms wait applies only to the Linux software
chain. Opening the stream, pacing and writing share a timeout. The
sender releases the gate across these waits. The AMF submit and output
loops check a shared 350 ms deadline and request a 50 ms query timeout.
These limits cannot preempt a blocked driver call, lock or descheduled
thread. The measured encode times put the long interval after those
frames returned.

## Waiting for the stream gate

At `1fb4b88` the frame callback still took the shared gate **before**
starting the queue clock. Health checks, input checks and media restart
could hold it across `OpenInputDesktop`, `GetUserObjectInformationW`
and `CloseDesktop`. These calls have no host deadline. A long call
could delay submission, sender bookkeeping and the next capture while
leaving short queue and write durations. The logs lack lock timings.

Desktop checks now snapshot the binding and drop the gate. A separate
mutex serializes checks of that binding. Rebinding even the same desktop
creates a new mutex. After reacquiring the gate, a stale result grants
no input and cannot revoke the replacement. A mismatch or query failure
on the current binding still retires it. Input must be eligible both
before and after the check. Secure boundaries revoke immediately.

The producer's keyframe request also runs outside the gate. Remaining
work inside includes local QUIC stats and stream reset, tracker updates,
short internal locks, nonblocking channels and a release callback required
to be nonblocking. There is no file write or wait for network delivery
in that section. Lock contention and descheduling remain possible. The
Windows calls can still delay their own callers, including capture's
separate desktop validation and the session control loop.

## Why logging matters

The original CLI formatted events on the caller and wrote synchronously to
stderr. Formatting timestamps precede the write. A slow write before
`Queued::at` delays both publication and the next capture iteration. A
writer can also hold the shared stderr lock while another logger waits,
including inside the stream gate shared by the producer and sender.
The test build had additional per-frame traces. Their exact insertion
points are unavailable in the baseline source.

The scene-change run has independent evidence. The audio sender logged
at 16:00:12.095621 UTC and reset its window **after** logging. Its next
report came 6,308.815 ms later, yet 1,017 packets at 203.3 packets/s
account for only about 5,002.46 ms. The difference of about 1,306 ms
places the reset near 16:00:13.402, just before video resumed. Of 228
successive report pairs this was the only difference above 20 ms. This
estimate includes scheduling and rate rounding. The GPU-load run had
no audio report inside its gap.

The launcher redirected stderr and synchronously appended window
samples to the same network volume. The monitor also checked files on
that volume. Its only interval above one second was 1,588 ms during
the scene-change incident. It sampled during the GPU-load incident.
A process-local lock cannot block an independent script. Shared storage
latency or a system scheduling interruption could affect both. The
audio report and monitor samples argue against a continuous whole-machine
freeze spanning either entire interval. The sustained disk retries were
on another volume on the same storage server. They provide no direct
evidence of a slow log write. There are no per-write timings, and the
historical trigger remains unconfirmed.

## Regression check and follow-up

`slow_logs_do_not_stall_capture_and_send` exercises the real stream gate
and bounded frame channel with a synthetic frame and a simulated 5 ms
send. It compares synchronous and background writers with 500 and 1,700 ms
delays. The synchronous case stalls the producer before the queue clock
starts. The background case lets both threads progress during the delay.
A second test fills the queue while the sink is blocked and checks loss
reporting after recovery. Only the logging worker writes tracing output.
It buffers at most 1,024 records of up to 64 KiB each and reports discarded
records as `host_log dropped`. Shutdown allows 250 ms for draining.

`a_slow_desktop_query_does_not_block_capture_or_send` injects the same
500 and 1,700 ms delays into a desktop check. Three capture callbacks
and frame submissions traverse the real gate and channel, with simulated
send admission and completion, before the query returns. Separate tests
cover stale success and failure, input retirement and presentation races.

For a Windows retest use local storage for the executable, logs and
independent monitor. Set `RUST_LOG=info,video_timing=trace` for a short
run of the unmodified build. All timings share one monotonic clock in
microseconds and are disabled by default.

- Join `encode_return` to `enqueue` by capture timestamp. Compare the next
  `capture_start` on that stream. Check `desktop_query` by site for the
  query interval and, for gate callers, when waiting for the probe began.
- Join `enqueue`, `dequeue`, `send_admission` and `send_return` by epoch
  and sequence. Admission precedes the paced QUIC write. A return with
  `attempted=false` means the sender skipped the write.
- Overlay `gate_wait` intervals of at least 1 ms by producer, control or
  sender site. The logging worker prints `host_log slow_write` with both
  endpoints after a successful record write of at least 20 ms.

Correlate with scheduling, storage I/O and GPU events. An incomplete
operation or a blocked sink may leave no final marker. Check for dropped
records. Repeat with tracing disabled and compare AMF, forced MFT and NVENC.
