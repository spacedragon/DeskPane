use std::time::{Duration, Instant};

use deskpane_gpui::{
    model::{
        frame_rate::FrameRate,
        stats_overlay::{StatsDetail, StatsSnapshot},
        store::{ClientPrefsData, ClientPrefsStore},
    },
    sync::{
        AudioClockObservation, AvSyncEngine, BASE_AUDIO_TARGET_LATENCY_MS, EffectiveSyncMode,
        MAX_MEDIA_AUDIO_EXTRA_MS, MAX_MEDIA_VIDEO_HOLD_MS, ModeClassifier, SharedQpcUnwrapper,
        SyncModePolicy, SyncValidity, VideoPacingQueue,
    },
};

/// Deterministic pseudo-random jitter generator (xorshift64) so every benchmark is 100% reproducible.
struct DetRng(u64);

impl DetRng {
    fn next_f64(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        ((x >> 11) as f64) / ((1u64 << 53) as f64)
    }

    /// Returns symmetric jitter in `[-amp, +amp]`.
    fn jitter(&mut self, amp: f64) -> f64 {
        (self.next_f64() * 2.0 - 1.0) * amp
    }
}

struct FlashPulseReport {
    mean_offset_ms: f64,
    p95_abs_offset_ms: f64,
    mean_video_hold_ms: f64,
    mean_audio_extra_ms: f64,
    uncertainty_ms: f64,
}

/// Simulates a reproducible synthetic flash/pulse stream (60 fps video flashes paired with 5 ms
/// audio pulses at identical Host QPC timestamps) through `SharedQpcUnwrapper` + `AvSyncEngine` +
/// `VideoPacingQueue`.
fn run_synthetic_flash_pulse(
    policy: SyncModePolicy,
    video_base_latency_ms: f64,
    audio_base_latency_ms: f64,
    audio_hw_latency_ms: f64,
    video_jitter_ms: f64,
    audio_jitter_ms: f64,
    duration_secs: u64,
) -> FlashPulseReport {
    let qpc = SharedQpcUnwrapper::new();
    let mut engine = AvSyncEngine::new(policy);
    let mut pacer = VideoPacingQueue::<(u32, u64)>::default();
    let mut rng = DetRng(0x5A17_CAFE_1234_9876);

    let t0 = Instant::now();
    engine.on_connected(t0);
    engine.set_video_active(true);

    // Start near 32-bit wrap boundary to exercise wraparound inside every flash/pulse run too.
    let qpc_start_raw: u32 = 0xFFFF_0000;
    let base_mac_ns: u64 = 100_000_000_000;
    let frame_period_us: u64 = 16_667;
    let total_frames = (duration_secs * 1_000_000) / frame_period_us;

    let mut simulated_ring_ms = BASE_AUDIO_TARGET_LATENCY_MS;
    let mut flash_offsets_ms = Vec::new();
    let mut flash_video_holds_ms = Vec::new();
    let mut flash_audio_extras_ms = Vec::new();
    let mut last_unc_ms = 0.0;

    for idx in 0..total_frames {
        let host_elapsed_us = idx * frame_period_us;
        let raw_ts = qpc_start_raw.wrapping_add(host_elapsed_us as u32);
        let unwrapped_v = qpc.unwrap(raw_ts).unwrap();
        // Interleave an audio packet unwrap on the same shared timeline
        let unwrapped_a = qpc.unwrap(raw_ts.wrapping_sub(2_000)).unwrap();

        let now = t0 + Duration::from_micros(host_elapsed_us);
        let target_ring = BASE_AUDIO_TARGET_LATENCY_MS + engine.applied_audio_extra_ms();
        // Simulated SPSC ring buffer PI convergence (critically damped, smooth)
        simulated_ring_ms += (target_ring - simulated_ring_ms) * 0.05;

        let hold_ms = engine.applied_video_hold_ms();
        pacer.push((idx as u32, unwrapped_v), 1, now, hold_ms);

        // Simulate frame release at `now + hold_ms`
        let release_now = now + Duration::from_secs_f64(hold_ms / 1000.0);
        let ((_, presented_host_us), actual_hold_ms) = pacer.pop_due(release_now).unwrap();

        let v_lat_ms = (video_base_latency_ms + rng.jitter(video_jitter_ms)).max(2.0);
        let a_extra_ring_ms = simulated_ring_ms - BASE_AUDIO_TARGET_LATENCY_MS;
        let a_lat_ms = (audio_base_latency_ms + a_extra_ring_ms + rng.jitter(audio_jitter_ms)).max(5.0);

        let v_present_mac_ns =
            base_mac_ns + host_elapsed_us * 1_000 + ((v_lat_ms + actual_hold_ms) * 1_000_000.0) as u64;
        // Audio observation anchored at `unwrapped_a` (2 ms earlier on Host QPC)
        let a_emit_mac_ns =
            base_mac_ns + (host_elapsed_us.saturating_sub(2_000)) * 1_000 + (a_lat_ms * 1_000_000.0) as u64;

        let audio_obs = AudioClockObservation {
            valid: true,
            is_active: true,
            is_muted: false,
            has_active_signal: true,
            generation: 1,
            host_ts_us: unwrapped_a,
            mac_host_time_ns: a_emit_mac_ns,
            ring_latency_ms: simulated_ring_ms,
            hw_output_latency_ms: audio_hw_latency_ms,
            drift_ppm: 0.0,
            input_peak_dbfs: -12.0,
            underrun_count: 0,
            overrun_count: 0,
            rx_packets: idx * 3,
            lost_packets: 0,
        };

        engine.on_video_presented(1, presented_host_us, v_present_mac_ns, actual_hold_ms, audio_obs, release_now);

        // Sample flash/pulse pairs every 500 ms (30 frames) after steady-state warmup (first 5 s for audio ramp)
        if idx >= 360 && idx % 30 == 0 {
            let snap = engine.snapshot(release_now, v_present_mac_ns);
            assert_eq!(snap.validity, SyncValidity::Locked);
            // Measure true synthetic flash-vs-pulse physical emission difference:
            // Flash was captured at `host_elapsed_us`, displayed at `v_present_mac_ns`.
            // Simultaneous pulse was captured at `host_elapsed_us`, emitted at `base_mac_ns + host_elapsed_us*1000 + a_lat_ms*1e6`.
            let true_flash_pulse_offset_ms = (v_lat_ms + actual_hold_ms) - a_lat_ms;
            flash_offsets_ms.push(true_flash_pulse_offset_ms);
            flash_video_holds_ms.push(actual_hold_ms);
            flash_audio_extras_ms.push(a_extra_ring_ms.max(0.0));
            last_unc_ms = snap.uncertainty_ms.unwrap();
        }
    }

    let n = flash_offsets_ms.len() as f64;
    let mean_offset_ms = flash_offsets_ms.iter().sum::<f64>() / n;
    let mut abs_sorted: Vec<f64> = flash_offsets_ms.iter().map(|v| v.abs()).collect();
    abs_sorted.sort_by(|a, b| a.total_cmp(b));
    let p95_idx = ((abs_sorted.len() as f64 * 0.95).ceil() as usize).saturating_sub(1);
    let p95_abs_offset_ms = abs_sorted[p95_idx.min(abs_sorted.len() - 1)];
    let mean_video_hold_ms = flash_video_holds_ms.iter().sum::<f64>() / n;
    let mean_audio_extra_ms = flash_audio_extras_ms.iter().sum::<f64>() / n;

    FlashPulseReport {
        mean_offset_ms,
        p95_abs_offset_ms,
        mean_video_hold_ms,
        mean_audio_extra_ms,
        uncertainty_ms: last_unc_ms,
    }
}

#[test]
fn synthetic_flash_pulse_quantifies_game_vs_media_offset_and_extra_latency() {
    // Scenario A: Built-in speakers / LAN (video 28 ms, audio 52 ms -> video naturally 24 ms ahead)
    let a_game = run_synthetic_flash_pulse(SyncModePolicy::Game, 28.0, 52.0, 8.0, 4.0, 2.0, 14);
    let a_media = run_synthetic_flash_pulse(SyncModePolicy::Media, 28.0, 52.0, 8.0, 4.0, 2.0, 14);
    assert!(a_game.mean_offset_ms < -20.0 && a_game.mean_video_hold_ms == 0.0);
    assert!(
        a_media.mean_offset_ms.abs() < 4.0 && a_media.p95_abs_offset_ms < 8.0,
        "Scenario A Media offset too large: mean={:.2} p95={:.2}",
        a_media.mean_offset_ms,
        a_media.p95_abs_offset_ms
    );
    assert!(a_media.mean_video_hold_ms > 18.0 && a_media.mean_video_hold_ms <= 30.0);
    assert!(a_media.mean_audio_extra_ms < 0.5);

    // Scenario B: Bluetooth headphones (video 28 ms, audio 198 ms -> video 170 ms ahead, capped at 150 ms)
    let b_game = run_synthetic_flash_pulse(SyncModePolicy::Game, 28.0, 198.0, 154.0, 4.0, 2.0, 14);
    let b_media = run_synthetic_flash_pulse(SyncModePolicy::Media, 28.0, 198.0, 154.0, 4.0, 2.0, 14);
    assert!(b_game.mean_offset_ms < -160.0 && b_game.mean_video_hold_ms == 0.0);
    assert!((b_media.mean_video_hold_ms - MAX_MEDIA_VIDEO_HOLD_MS).abs() < 2.0);
    assert!(b_media.mean_offset_ms.abs() < 25.0); // Reduced from -170 ms to ~-20 ms within 150 ms cap

    // Scenario C: Heavy 4K / Wi-Fi video behind audio (video 68 ms, audio 42 ms -> video +26 ms behind)
    let c_game = run_synthetic_flash_pulse(SyncModePolicy::Game, 68.0, 42.0, 6.0, 5.0, 2.0, 18);
    let c_media = run_synthetic_flash_pulse(SyncModePolicy::Media, 68.0, 42.0, 6.0, 5.0, 2.0, 18);
    assert!(c_game.mean_offset_ms > 20.0 && c_game.mean_audio_extra_ms < 0.5);
    assert!(
        c_media.mean_offset_ms.abs() < 5.0 && c_media.p95_abs_offset_ms < 10.0,
        "Scenario C Media offset too large: mean={:.2} p95={:.2} extra_a={:.2}",
        c_media.mean_offset_ms,
        c_media.p95_abs_offset_ms,
        c_media.mean_audio_extra_ms
    );
    assert!(c_media.mean_audio_extra_ms > 18.0 && c_media.mean_audio_extra_ms <= MAX_MEDIA_AUDIO_EXTRA_MS);
    assert!(c_media.mean_video_hold_ms < 0.5);

    eprintln!(
        "[flash-pulse] LAN-Speaker  Game: off={:+.1}ms(p95={:.1}) +V={:.1}ms +A={:.1}ms | Media: off={:+.1}ms(p95={:.1},±{:.0}) +V={:.1}ms +A={:.1}ms",
        a_game.mean_offset_ms, a_game.p95_abs_offset_ms, a_game.mean_video_hold_ms, a_game.mean_audio_extra_ms,
        a_media.mean_offset_ms, a_media.p95_abs_offset_ms, a_media.uncertainty_ms, a_media.mean_video_hold_ms, a_media.mean_audio_extra_ms
    );
    eprintln!(
        "[flash-pulse] Bluetooth    Game: off={:+.1}ms(p95={:.1}) +V={:.1}ms +A={:.1}ms | Media: off={:+.1}ms(p95={:.1},±{:.0}) +V={:.1}ms +A={:.1}ms",
        b_game.mean_offset_ms, b_game.p95_abs_offset_ms, b_game.mean_video_hold_ms, b_game.mean_audio_extra_ms,
        b_media.mean_offset_ms, b_media.p95_abs_offset_ms, b_media.uncertainty_ms, b_media.mean_video_hold_ms, b_media.mean_audio_extra_ms
    );
    eprintln!(
        "[flash-pulse] WiFi-4K-Lag  Game: off={:+.1}ms(p95={:.1}) +V={:.1}ms +A={:.1}ms | Media: off={:+.1}ms(p95={:.1},±{:.0}) +V={:.1}ms +A={:.1}ms",
        c_game.mean_offset_ms, c_game.p95_abs_offset_ms, c_game.mean_video_hold_ms, c_game.mean_audio_extra_ms,
        c_media.mean_offset_ms, c_media.p95_abs_offset_ms, c_media.uncertainty_ms, c_media.mean_video_hold_ms, c_media.mean_audio_extra_ms
    );
}

#[test]
fn long_duration_drift_across_multiple_32bit_qpc_wraparounds_stays_locked() {
    let qpc = SharedQpcUnwrapper::new();
    let mut engine = AvSyncEngine::new(SyncModePolicy::Media);
    let t0 = Instant::now();
    engine.on_connected(t0);
    engine.set_video_active(true);

    // Simulate 2.5 hours (9000 s) crossing TWO full 4294.967 s 32-bit QPC wraparounds
    // with +80 ppm clock skew between Windows QPC and macOS mach_absolute_time.
    // Note: since BOTH audio and video share the same Host QPC and same Mac mach clock,
    // clock frequency skew cancels out of `(M_v - M_a) - (H_v - H_a)` as long as wraparound
    // and audio ring PI compensation stay aligned!
    let base_raw = 0xFFFF_8000u32;
    let base_mac_ns = 500_000_000_000u64;
    let mut max_abs_residual_after_warmup = 0.0f64;

    // Sample every 100 ms across 9000 s = 90,000 steps (fast in release/debug, < 50 ms runtime)
    for step in 0..90_000u64 {
        let host_us = step * 100_000;
        let raw_v = base_raw.wrapping_add(host_us as u32);
        let raw_a = raw_v.wrapping_sub(5_000);
        let h_v = qpc.unwrap(raw_v).unwrap();
        let h_a = qpc.unwrap(raw_a).unwrap();
        assert_eq!(h_v - h_a, 5_000);

        // Apply +80 ppm Mac-vs-Host clock drift on both streams identically
        let mac_elapsed_ns = ((host_us as f64) * 1.000_080 * 1_000.0) as u64;
        let now = t0 + Duration::from_micros(host_us);
        let hold_ms = engine.applied_video_hold_ms();

        let v_mac_ns = base_mac_ns + mac_elapsed_ns + ((30.0 + hold_ms) * 1_000_000.0) as u64;
        let a_mac_ns = base_mac_ns + mac_elapsed_ns - 5_000_000 + (62.0 * 1_000_000.0) as u64;

        let audio_obs = AudioClockObservation {
            valid: true,
            is_active: true,
            is_muted: false,
            has_active_signal: true,
            generation: 1,
            host_ts_us: h_a,
            mac_host_time_ns: a_mac_ns,
            ring_latency_ms: BASE_AUDIO_TARGET_LATENCY_MS,
            hw_output_latency_ms: 8.0,
            drift_ppm: 80.0,
            input_peak_dbfs: -15.0,
            underrun_count: 0,
            overrun_count: 0,
            rx_packets: step * 20,
            lost_packets: 0,
        };
        engine.on_video_presented(1, h_v, v_mac_ns, hold_ms, audio_obs, now);

        if step > 40 {
            let snap = engine.snapshot(now, v_mac_ns);
            assert_eq!(snap.validity, SyncValidity::Locked);
            let off = snap.offset_ms.unwrap();
            max_abs_residual_after_warmup = max_abs_residual_after_warmup.max(off.abs());
        }
    }

    assert!(qpc.wrap_count() >= 2, "expected >=2 32-bit wraparounds, got {}", qpc.wrap_count());
    assert_eq!(qpc.discontinuities(), 0);
    assert!(
        max_abs_residual_after_warmup < 2.0,
        "2.5h drift max residual exceeded 2 ms: {max_abs_residual_after_warmup:.3} ms"
    );
    eprintln!(
        "[long-drift] 2.5h (9000s) wraps={} discontinuities={} max_abs_residual={:.3}ms",
        qpc.wrap_count(),
        qpc.discontinuities(),
        max_abs_residual_after_warmup
    );
}

#[test]
fn burst_input_auto_mode_and_manual_override_end_to_end() {
    let mut cls = ModeClassifier::new(SyncModePolicy::Auto);
    let mut engine = AvSyncEngine::new(SyncModePolicy::Auto);
    let mut pacer = VideoPacingQueue::<u32>::default();
    let t0 = Instant::now();
    engine.on_connected(t0);
    engine.set_video_active(true);

    // Phase A: 9s steady 60fps movie + active audio -> promotes Auto(Office) -> Auto(Media)
    for step in 0..45u64 {
        let now = t0 + Duration::from_millis(step * 200);
        for f in 0..12u64 {
            cls.on_video_frame(now + Duration::from_millis(f * 16));
        }
        let m = cls.evaluate(now + Duration::from_millis(199), true, true, true);
        engine.set_effective_mode(m, now + Duration::from_millis(199));
    }
    assert_eq!(cls.effective_mode(), EffectiveSyncMode::Media);
    assert_eq!(engine.effective_mode(), EffectiveSyncMode::Media);

    // Enqueue 3 paced video frames in Media mode
    let t_media = t0 + Duration::from_secs(9);
    for seq in 1..=3u32 {
        pacer.push(seq, 1, t_media + Duration::from_millis(seq as u64 * 16), 45.0);
    }
    assert_eq!(pacer.len(), 3);

    // Phase B: A short shortcut does not interrupt Media. Explicit game lock flushes the pacer.
    let t_burst = t_media + Duration::from_millis(60);
    cls.on_key_activity(true, false, t_burst);
    assert_eq!(cls.on_pointer_button(true, t_burst + Duration::from_millis(10)), EffectiveSyncMode::Media);
    let m = cls.set_relative_mouse_mode(true, t_burst + Duration::from_millis(20));
    assert_eq!(m, EffectiveSyncMode::Game);
    engine.set_effective_mode(m, t_burst + Duration::from_millis(20));
    assert_eq!(engine.applied_video_hold_ms(), 0.0);
    let (latest_seq, _) = pacer.flush_to_latest(t_burst + Duration::from_millis(20)).unwrap();
    assert_eq!(latest_seq, 3);
    assert!(pacer.is_empty());

    // Phase C: Manual override persists in ClientPrefsStore and overrides classifier
    let tmp = tempfile::tempdir().unwrap();
    let store = ClientPrefsStore::new(tmp.path().join("client_prefs.json"));
    assert_eq!(store.load().sync_mode_policy, SyncModePolicy::Auto);
    store
        .save(&ClientPrefsData {
            sync_mode_policy: SyncModePolicy::Media,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(store.load().sync_mode_policy, SyncModePolicy::Media);

    let locked = cls.set_policy(SyncModePolicy::Media);
    assert_eq!(locked, EffectiveSyncMode::Media);
    assert_eq!(
        cls.set_relative_mouse_mode(true, t_burst + Duration::from_millis(100)),
        EffectiveSyncMode::Media
    );
}

#[test]
fn auto_office_drops_media_delay_on_scroll_and_reconnect() {
    let t = Instant::now();
    let mut cls = ModeClassifier::new(SyncModePolicy::Auto);
    let mut engine = AvSyncEngine::new(SyncModePolicy::Auto);
    engine.on_connected(t);
    engine.set_video_active(true);
    assert_eq!(engine.effective_mode(), EffectiveSyncMode::Office);
    for i in 1..=600u64 {
        let now = t + Duration::from_millis(i * 16);
        cls.on_video_frame(now);
        engine.set_effective_mode(cls.evaluate(now, true, true, true), now);
        let host_us = i * 16_000;
        let base = 10_000_000_000 + host_us * 1_000;
        let hold = engine.applied_video_hold_ms();
        let audio = AudioClockObservation {
            valid: true,
            is_active: true,
            has_active_signal: true,
            generation: 1,
            host_ts_us: host_us,
            mac_host_time_ns: base + 60_000_000,
            ring_latency_ms: BASE_AUDIO_TARGET_LATENCY_MS,
            hw_output_latency_ms: 8.0,
            ..Default::default()
        };
        let presented = base + 30_000_000 + (hold * 1e6) as u64;
        engine.on_video_presented(1, host_us, presented, hold, audio, now);
    }
    assert_eq!(engine.effective_mode(), EffectiveSyncMode::Media);
    assert!(engine.applied_video_hold_ms() > 10.0);
    for i in 0..15 {
        let now = t + Duration::from_millis(9_600 + i * 100);
        engine.set_effective_mode(cls.on_scroll(now), now);
    }
    assert_eq!(engine.effective_mode(), EffectiveSyncMode::Office);
    assert_eq!(engine.applied_video_hold_ms(), 0.0);
    engine.on_disconnected();
    cls.reset_session();
    engine.on_connected(t + Duration::from_secs(12));
    assert_eq!(cls.effective_mode(), EffectiveSyncMode::Office);
    assert_eq!(engine.applied_video_hold_ms(), 0.0);
}

#[test]
fn interruption_recovery_device_switch_mute_occlusion_and_mft_zero() {
    let qpc = SharedQpcUnwrapper::new();
    let mut engine = AvSyncEngine::new(SyncModePolicy::Media);
    let mut pacer = VideoPacingQueue::<u32>::default();
    let t0 = Instant::now();
    engine.on_connected(t0);
    engine.set_video_active(true);

    let base_mac_ns = 50_000_000_000u64;
    let mk_audio = |audio_gen: u64, host_us: u64, mac_ns: u64, hw_ms: f64, muted: bool| AudioClockObservation {
        valid: true,
        is_active: true,
        is_muted: muted,
        has_active_signal: true,
        generation: audio_gen,
        host_ts_us: host_us,
        mac_host_time_ns: mac_ns,
        ring_latency_ms: BASE_AUDIO_TARGET_LATENCY_MS,
        hw_output_latency_ms: hw_ms,
        drift_ppm: 0.0,
        input_peak_dbfs: -18.0,
        underrun_count: 0,
        overrun_count: 0,
        rx_packets: 200,
        lost_packets: 0,
    };

    // 1. Lock on speakers (audio 50 ms, video 30 ms -> hold ~20 ms)
    for i in 0..30u64 {
        let dt_ms = i * 16;
        let now = t0 + Duration::from_millis(dt_ms);
        let h = qpc.unwrap(10_000_000 + (dt_ms * 1_000) as u32).unwrap();
        let hold = engine.applied_video_hold_ms();
        let v_ns = base_mac_ns + ((dt_ms as f64 + 30.0 + hold) * 1e6) as u64;
        let a_ns = base_mac_ns + ((dt_ms as f64 + 50.0) * 1e6) as u64;
        engine.on_video_presented(1, h, v_ns, hold, mk_audio(1, h, a_ns, 8.0, false), now);
    }
    let s1 = engine.snapshot(t0 + Duration::from_millis(480), base_mac_ns + 530_000_000);
    assert_eq!(s1.validity, SyncValidity::Locked);
    assert!(s1.video_hold_ms > 10.0);

    // 2. MFT zero timestamp (unknown) is rejected without corrupting lock
    let t_zero = t0 + Duration::from_millis(500);
    assert_eq!(qpc.unwrap(0), None);
    let a_zero = mk_audio(1, qpc.unwrap(10_500_000).unwrap(), base_mac_ns + 550_000_000, 8.0, false);
    engine.on_video_presented(1, 0, base_mac_ns + 530_000_000, 0.0, a_zero, t_zero);
    assert_eq!(engine.snapshot(t_zero, base_mac_ns + 550_000_000).validity, SyncValidity::Locked);

    // 3. Audio output device switch (generation 1 -> 2, speakers 8 ms -> Bluetooth 150 ms)
    let t_sw = t0 + Duration::from_millis(550);
    let h_sw = qpc.unwrap(10_550_000).unwrap();
    engine.tick(t_sw, base_mac_ns + 700_000_000, mk_audio(2, h_sw, base_mac_ns + 700_000_000, 150.0, false));
    assert_eq!(engine.snapshot(t_sw, base_mac_ns + 700_000_000).validity, SyncValidity::DeviceSwitching);
    assert_eq!(engine.snapshot(t_sw, base_mac_ns + 700_000_000).offset_ms, None);

    // After re-locking on Bluetooth (audio 180 ms, video 30 ms), hold climbs smoothly toward 150 ms cap
    for i in 0..200u64 {
        let dt_ms = 600 + i * 16;
        let now = t0 + Duration::from_millis(dt_ms);
        let h = qpc.unwrap(10_000_000 + (dt_ms * 1_000) as u32).unwrap();
        let hold = engine.applied_video_hold_ms();
        let v_ns = base_mac_ns + ((dt_ms as f64 + 30.0 + hold) * 1e6) as u64;
        let a_ns = base_mac_ns + ((dt_ms as f64 + 180.0) * 1e6) as u64;
        engine.on_video_presented(1, h, v_ns, hold, mk_audio(2, h, a_ns, 150.0, false), now);
    }
    let s_bt = engine.snapshot(t0 + Duration::from_millis(3_800), base_mac_ns + 3_980_000_000);
    assert_eq!(s_bt.validity, SyncValidity::Locked);
    assert!(s_bt.video_hold_ms > 100.0 && s_bt.video_hold_ms <= MAX_MEDIA_VIDEO_HOLD_MS);

    // 4. Mute -> AudioMuted, offset None; Unmute -> resumes
    let t_mute = t0 + Duration::from_millis(3_900);
    let h_m = qpc.unwrap(13_900_000).unwrap();
    engine.tick(t_mute, base_mac_ns + 4_080_000_000, mk_audio(2, h_m, base_mac_ns + 4_080_000_000, 150.0, true));
    assert_eq!(engine.snapshot(t_mute, base_mac_ns + 4_080_000_000).validity, SyncValidity::AudioMuted);
    assert_eq!(engine.snapshot(t_mute, base_mac_ns + 4_080_000_000).offset_ms, None);

    // 5. Protected desktop + epoch change flushes stale video frames cleanly
    pacer.push(10, 1, t_mute, 50.0);
    engine.set_protected_desktop(true);
    pacer.clear();
    assert_eq!(engine.snapshot(t_mute, base_mac_ns + 4_080_000_000).validity, SyncValidity::ProtectedDesktop);
    assert_eq!(engine.applied_video_hold_ms(), 0.0);
    assert!(pacer.is_empty());

    // 6. Occlusion hide/show
    engine.set_protected_desktop(false);
    engine.set_window_hidden(true);
    assert_eq!(engine.snapshot(t_mute, base_mac_ns + 4_080_000_000).validity, SyncValidity::WindowHidden);
    engine.set_window_hidden(false);

    // 7. Reconnect resets cleanly
    engine.on_disconnected();
    assert_eq!(engine.snapshot(t_mute, base_mac_ns + 4_080_000_000).validity, SyncValidity::Disconnected);
    assert_eq!(engine.snapshot(t_mute, base_mac_ns + 4_080_000_000).offset_ms, None);
}

#[test]
fn chinese_ui_and_stats_labels_never_expose_underlying_library_names() {
    let forbidden = [
        "iroh",
        "quic",
        "metal",
        "videotoolbox",
        "coreaudio",
        "auhal",
        "gpui",
        "mousiki",
        "wasapi",
        "dxgi",
        "opus",
        "nvenc",
        "mft",
    ];
    let policies = [SyncModePolicy::Auto, SyncModePolicy::Game, SyncModePolicy::Media];
    let validities = [
        SyncValidity::Locked,
        SyncValidity::Measuring,
        SyncValidity::NoAudio,
        SyncValidity::NoVideo,
        SyncValidity::StaticVideo,
        SyncValidity::AudioMuted,
        SyncValidity::AudioStale,
        SyncValidity::DeviceSwitching,
        SyncValidity::ProtectedDesktop,
        SyncValidity::WindowHidden,
        SyncValidity::Disconnected,
    ];
    for p in policies {
        let lower = p.label().to_ascii_lowercase();
        for bad in forbidden {
            assert!(!lower.contains(bad), "policy label leaked '{bad}': {}", p.label());
        }
    }
    for v in validities {
        let lower = v.label().to_ascii_lowercase();
        for bad in forbidden {
            assert!(!lower.contains(bad), "validity label leaked '{bad}': {}", v.label());
        }
        let mut snap = deskpane_gpui::sync::AvSyncSnapshot::default();
        snap.validity = v;
        if v.is_valid() {
            snap.offset_ms = Some(3.5);
            snap.uncertainty_ms = Some(7.0);
        }
        let line = StatsSnapshot { sampled: true, av_sync: snap, ..Default::default() }
            .items(StatsDetail::Detailed)
            .join("\n");
        let line_low = line.to_ascii_lowercase();
        for bad in forbidden {
            assert!(!line_low.contains(bad), "overlay line leaked '{bad}': {line}");
        }
        if !v.is_valid() {
            assert!(line.contains("Offset —"), "invalid state must never show 0 ms: {line}");
        }
    }
}

#[test]
fn per_host_ceiling_survives_restart_and_does_not_leak() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ClientPrefsStore::new(tmp.path().join("prefs.json"));
    let mut prefs = store.load();
    prefs.video_limits_mbps.insert("first".into(), 6);
    prefs.video_limits_mbps.insert("second".into(), 12);
    prefs.frame_rates.insert("second".into(), FrameRate::Double);
    store.save(&prefs).unwrap();
    let mut loaded = store.load();
    assert_eq!(loaded.frame_rates.get("first"), None);
    assert_eq!(loaded.frame_rates.get("second"), Some(&FrameRate::Double));
    // Preferences of an older version have no frame rate.
    assert!(serde_json::from_str::<ClientPrefsData>("{}").unwrap().frame_rates.is_empty());
    assert_eq!(loaded.video_limits_mbps.get("first"), Some(&6));
    loaded.video_limits_mbps.remove("first");
    store.save(&loaded).unwrap();
    let restored = store.load();
    assert_eq!(restored.video_limits_mbps.get("second"), Some(&12));
    assert_eq!(restored.video_limits_mbps.get("first"), None);
}

#[test]
fn media_uses_distinct_ticks_and_never_replays_stale_backlog() {
    let mut queue = VideoPacingQueue::default();
    let t = Instant::now();
    queue.push(1, 1, t, 20.);
    queue.push(2, 1, t, 20.);
    assert!(queue.pop_for_display(t).is_none());
    assert_eq!(queue.pop_for_display(t + Duration::from_millis(17)).unwrap().0, 1);
    assert_eq!(queue.pop_for_display(t + Duration::from_millis(34)).unwrap().0, 2);
    for i in 3..=8 {
        queue.push(i, 1, t, 20.);
    }
    assert_eq!(queue.pop_for_display(t + Duration::from_millis(200)).unwrap().0, 8);
    assert!(queue.is_empty());
}

#[test]
fn media_60hz_audio_alignment_and_long_target_do_not_starve() {
    let start = Instant::now();
    for phase_us in [0, 4_000, 8_000, 12_000, 16_000] {
        for target in [20., 150.] {
            let mut queue = VideoPacingQueue::default();
            let mut presented = 0;
            for tick in 0..620 {
                let t = start + Duration::from_secs_f64(tick as f64 / 60.);
                if tick < 600 {
                    queue.push(tick, 1, t, target);
                }
                if let Some((seq, held)) = queue.pop_for_display(t + Duration::from_micros(phase_us)) {
                    assert_eq!(seq, presented);
                    // Model an audio pulse arriving target ms after each frame.
                    if target == 20. {
                        assert!((held - target).abs() <= 8.34);
                    }
                    assert!(held <= 158.34);
                    presented += 1;
                }
            }
            assert_eq!(presented, 600);
            assert_eq!(queue.dropped_overflow(), 0);
        }
    }
}

/// Streams at `fps` through the media queue of a display at `hz`. Returns the
/// shown frames with their hold, and the longest queue.
fn play(fps: f64, hz: u32, hold: f64, frames: u32, jitter_us: u64) -> (Vec<(u32, f64, f64)>, usize) {
    let start = Instant::now();
    let refresh = Duration::from_secs(1) / hz;
    let mut queue = VideoPacingQueue::default();
    queue.set_refresh(refresh);
    let mut shown = Vec::new();
    let (mut next, mut longest, mut random) = (0, 0, 1u64);
    let secs = f64::from(frames) / fps + 0.5;
    for tick in 0..(secs * f64::from(hz)) as u32 {
        let now = start + Duration::from_secs_f64(f64::from(tick) / f64::from(hz) + 0.003);
        while next < frames {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let late = Duration::from_micros((random >> 33) % (jitter_us + 1));
            let at = start + Duration::from_secs_f64(f64::from(next) / fps) + late;
            if at > now {
                break;
            }
            queue.push(next, 1, at, hold);
            next += 1;
            longest = longest.max(queue.len());
        }
        if let Some((seq, held)) = queue.pop_for_display(now) {
            shown.push((seq, (now - start).as_secs_f64(), held));
        }
    }
    assert!(queue.is_empty());
    (shown, longest)
}

#[test]
fn media_above_the_refresh_rate_stays_even_in_sync_and_bounded() {
    println!("| stream fps | display Hz | hold ms | shown fps | hold error ms | frame step | longest queue |");
    for (fps, hz) in [(90., 60), (120., 60), (180., 120), (240., 120), (288., 144), (120., 120), (60., 120)] {
        for hold in [20., 80., 150.] {
            let frames = (fps * 10.) as u32;
            let (shown, longest) = play(fps, hz, hold, frames, 500);
            // The rate is known after a few frames. Skip the first half second.
            let steady: Vec<_> = shown.iter().filter(|s| (0.5..9.5).contains(&s.1)).collect();
            let rate = steady.len() as f64 / 9.;
            let tick = 1e3 / f64::from(hz);
            let error = steady.iter().map(|s| (s.2 - hold).abs()).fold(0., f64::max);
            let steps: Vec<_> = steady.windows(2).map(|w| w[1].0 - w[0].0).collect();
            let (low, high) = (steps.iter().min().unwrap(), steps.iter().max().unwrap());
            println!("| {fps} | {hz} | {hold} | {rate:.1} | {error:.1} | {low}-{high} | {longest} |");
            assert!((rate - fps.min(f64::from(hz))).abs() < 1.5, "{fps}/{hz}/{hold}: {rate}");
            assert!(error <= tick * 1.5 + 1., "{fps}/{hz}/{hold}: {error}");
            assert!(*low >= 1 && f64::from(*high) <= (fps / f64::from(hz)).ceil() + 1.);
            assert!(longest <= hz as usize * 3 / 20 + 9);
            // The last picture of a movement is the one that stays.
            assert_eq!(shown.last().unwrap().0, frames - 1);
        }
    }
}

#[test]
fn game_mode_above_the_refresh_rate_shows_the_newest_frame_without_a_queue() {
    let t = Instant::now();
    let mut queue = VideoPacingQueue::default();
    for i in 0..64 {
        queue.push(i, 1, t + Duration::from_micros(i * 8_333), 40.);
    }
    // A switch from media drops everything that was held.
    assert_eq!(queue.flush_to_latest(t + Duration::from_millis(540)).unwrap().0, 63);
    assert!(queue.is_empty());
    queue.push(64, 1, t + Duration::from_millis(541), 40.);
    queue.retain_epoch(2);
    assert!(queue.is_empty());
}

#[test]
fn a_host_that_detects_scenes_overrides_local_signals_but_not_manual_locks() {
    use deskpane_protocol::Scene;
    let t0 = Instant::now();
    let mut cls = ModeClassifier::new(SyncModePolicy::Auto);
    let mut engine = AvSyncEngine::new(SyncModePolicy::Auto);
    let mut pacer: VideoPacingQueue<u64> = VideoPacingQueue::default();
    cls.use_host(true);
    engine.on_connected(t0);
    engine.set_video_active(true);

    // Pointer lock plus a steady movie: Auto would pick Game or Media on its own.
    assert_eq!(cls.set_relative_mouse_mode(true, t0), EffectiveSyncMode::Office);
    cls.set_relative_mouse_mode(false, t0);
    let mut now = t0;
    for step in 0..45u64 {
        now = t0 + Duration::from_millis(step * 200);
        for f in 0..12u64 {
            cls.on_video_frame(now + Duration::from_millis(f * 16));
        }
        assert_eq!(cls.evaluate(now, true, true, true), EffectiveSyncMode::Office);
    }

    engine.set_effective_mode(cls.from_host(Scene::Media), now);
    assert_eq!(engine.effective_mode(), EffectiveSyncMode::Media);
    for i in 0..3 {
        pacer.push(i, 1, now + Duration::from_millis(i * 16), 25.0);
    }
    assert_eq!(pacer.len(), 3);
    // Silence and pointer activity do not end it, the Host does.
    assert_eq!(cls.evaluate(now, false, false, false), EffectiveSyncMode::Media);
    // Neither does sustained typing or dragging, which ends a locally detected movie.
    for i in 0..30 {
        now += Duration::from_millis(100);
        assert_eq!(cls.on_key_activity(true, false, now), EffectiveSyncMode::Media);
        assert_eq!(cls.on_pointer_button(true, now), EffectiveSyncMode::Media);
        let x = if i % 2 == 0 { 0.1 } else { 0.9 };
        assert_eq!(cls.on_pointer_move(x, 0.5, true, now), EffectiveSyncMode::Media);
        assert_eq!(cls.on_scroll(now), EffectiveSyncMode::Media);
    }
    engine.set_effective_mode(cls.from_host(Scene::Game), now);
    assert_eq!(engine.applied_video_hold_ms(), 0.0);
    assert_eq!(pacer.flush_to_latest(now).unwrap().0, 2);

    // A manual lock wins. Back in Auto, wait for the next report.
    assert_eq!(cls.set_policy(SyncModePolicy::Media), EffectiveSyncMode::Media);
    assert_eq!(cls.manual(), Some(Scene::Media));
    assert_eq!(cls.from_host(Scene::Office), EffectiveSyncMode::Media);
    assert_eq!(cls.set_policy(SyncModePolicy::Auto), EffectiveSyncMode::Office);
    assert_eq!(cls.manual(), None);
    assert_eq!(cls.from_host(Scene::Game), EffectiveSyncMode::Game);
    cls.reset_session();
    assert_eq!(cls.effective_mode(), EffectiveSyncMode::Office);

    // An older or Linux Host never reports scenes. Local detection applies again.
    cls.use_host(false);
    assert_eq!(cls.from_host(Scene::Media), EffectiveSyncMode::Office);
    assert_eq!(cls.set_relative_mouse_mode(true, now), EffectiveSyncMode::Game);
}
