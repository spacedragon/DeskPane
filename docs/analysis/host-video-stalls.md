# Host video stalls and redirected logs

## What the traces establish

Two unpaused 4K60 runs had a long interval between the encoded picture
and the completed write. Both were normal delta frames. The client's
presentation gaps were about 517 and 1,700 ms respectively. The next
capture timestamp was already late on the host.

| Workload | Sequence | Encode ms | Encoded to sent ms | Queue + send ms | Next capture delta ms | ACK delivery ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| GPU load | 1610 | 12.438 | 512.157 | 4.702 | 520.419 | 12 |
| Scene changes | 1148 | 10.777 | 1679.210 | 5.602 | 1684.728 | 15 |

All 79,657 sends matched a unique picture by capture timestamp within
their run. Only these two intervals reached 500 ms. A subsequent picture
was available for 68,720 sends in 28 candidate runs and 10,932 in five
earlier runs. The earlier build peaked at 198 ms and was tested only
with single receiver pauses, so this comparison cannot establish a
regression.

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
freeze spanning either entire interval. Disk retries were ongoing, with
no verified volume mapping or per-write timings. The historical trigger
remains unconfirmed.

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

For a Windows retest, use local storage for the executable and an independent
monitor. Enable `RUST_LOG=info,video_timing=trace` for short runs. Join
`encode_return` to `enqueue` by capture timestamp and then to
`send_admission` and `send_return` by epoch and sequence. Compare the
next `capture_start` on the same stream. These events use a common
monotonic microsecond clock. The logging worker measures each write and
prints `host_log slow_write` with both endpoints after a write of at
least 20 ms. Correlate with thread scheduling, storage I/O and GPU
events. A blocked or disconnected sink may lose the final diagnostics.
Repeat with tracing disabled and compare AMF, forced MFT and NVENC.
