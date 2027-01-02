use std::path::PathBuf;

use deskpane_protocol::{
    decode_frame, encode_frame, map_normalized_to_virtual_desktop, ClipboardUpdate, DisplayInfo,
    FrameError, InputEvent, InputEventMessage, KeyCode, MessageBody, MouseButton, Ping,
    PrioritizedOutboundQueue, WireMessage, MAX_CLIPBOARD_TEXT_BYTES, MAX_FRAME_BYTES,
    PROTOCOL_VERSION,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct VectorFile {
    protocol_version: u16,
    max_frame_bytes: usize,
    max_clipboard_text_bytes: usize,
    vectors: Vec<TestVector>,
}

#[derive(Deserialize)]
struct TestVector {
    name: String,
    json: String,
}

fn vectors_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../protocol/test-vectors/v1-messages.json")
}

#[test]
fn shared_test_vectors_roundtrip_and_frame() {
    let raw = std::fs::read_to_string(vectors_path()).expect("read shared test vectors");
    let file: VectorFile = serde_json::from_str(&raw).expect("parse vector file");
    assert_eq!(file.protocol_version, PROTOCOL_VERSION);
    assert_eq!(file.max_frame_bytes, MAX_FRAME_BYTES);
    assert_eq!(file.max_clipboard_text_bytes, MAX_CLIPBOARD_TEXT_BYTES);
    assert!(!file.vectors.is_empty());

    for vec in file.vectors {
        let parsed: WireMessage =
            serde_json::from_str(&vec.json).unwrap_or_else(|e| panic!("vector {}: {}", vec.name, e));
        parsed
            .validate()
            .unwrap_or_else(|e| panic!("vector {} validation failed: {}", vec.name, e));

        let frame = encode_frame(&parsed).expect("encode frame");
        let decoded = decode_frame(&frame).expect("decode frame");
        assert_eq!(parsed, decoded, "roundtrip mismatch for vector {}", vec.name);

        // Compare canonical JSON value equality.
        let expected_val: serde_json::Value = serde_json::from_str(&vec.json).unwrap();
        let actual_val: serde_json::Value = serde_json::to_value(&decoded).unwrap();
        assert_eq!(expected_val, actual_val, "JSON mismatch for {}", vec.name);
    }
}

#[test]
fn clipboard_limit_enforced() {
    let ok = WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: "u1".into(),
        source_device_id: "mac-1".into(),
        host_seq: None,
        text: "a".repeat(MAX_CLIPBOARD_TEXT_BYTES),
    }));
    assert!(encode_frame(&ok).is_ok());

    let too_big = WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: "u2".into(),
        source_device_id: "mac-1".into(),
        host_seq: None,
        text: "a".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1),
    }));
    assert!(matches!(encode_frame(&too_big), Err(FrameError::Validation(_))));
}

#[test]
fn multi_monitor_coordinate_mapping_handles_negative_and_secondary_origins() {
    let left_secondary = DisplayInfo {
        id: "LEFT".into(),
        name: "Left 4K".into(),
        x: -3840,
        y: 0,
        width: 3840,
        height: 2160,
        dpi_scale: 1.5,
        is_primary: false,
    };
    let primary = DisplayInfo {
        id: "PRIMARY".into(),
        name: "Main 2K".into(),
        x: 0,
        y: 0,
        width: 2560,
        height: 1440,
        dpi_scale: 1.0,
        is_primary: true,
    };
    let displays = vec![left_secondary.clone(), primary.clone()];

    let top_left = map_normalized_to_virtual_desktop(0.0, 0.0, &left_secondary, &displays).unwrap();
    assert_eq!(top_left.desktop_x, -3840);
    assert_eq!(top_left.desktop_y, 0);
    assert_eq!(top_left.win32_abs_x, 0);
    assert_eq!(top_left.win32_abs_y, 0);

    let bottom_right =
        map_normalized_to_virtual_desktop(1.0, 1.0, &left_secondary, &displays).unwrap();
    assert_eq!(bottom_right.desktop_x, -1);
    assert_eq!(bottom_right.desktop_y, 2159);
    assert_eq!(bottom_right.win32_abs_y, 65535);

    // Clamps out-of-range coordinates safely.
    let clamped = map_normalized_to_virtual_desktop(1.5, -0.5, &primary, &displays).unwrap();
    assert_eq!(clamped.desktop_x, 2559);
    assert_eq!(clamped.desktop_y, 0);
}

#[test]
fn prioritized_queue_prioritizes_control_and_input_and_coalesces_mouse_moves() {
    let mut q = PrioritizedOutboundQueue::new(8);

    // Enqueue clipboard first.
    q.push(WireMessage::v1(MessageBody::ClipboardUpdate(
        ClipboardUpdate {
            update_id: "c1".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "hello".into(),
        },
    )));

    // Enqueue 3 consecutive mouse moves -> should coalesce to the latest one.
    for i in 1..=3 {
        q.push(WireMessage::v1(MessageBody::InputEvent(
            InputEventMessage::display(
                i,
                InputEvent::MouseMoveAbs {
                    x: i as f64 * 0.1,
                    y: 0.5,
                },
            ),
        )));
    }
    // Enqueue mouse button press (must stay after coalesced move).
    q.push(WireMessage::v1(MessageBody::InputEvent(
        InputEventMessage::display(
            4,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        ),
    )));
    // Enqueue control ping -> must dequeue first!
    q.push(WireMessage::v1(MessageBody::Ping(Ping {
        seq: 1,
        sent_at_ms: 100,
    })));

    assert_eq!(q.len(), 4); // 1 ping + 1 coalesced move + 1 click + 1 clipboard

    assert!(matches!(q.pop().unwrap().body, MessageBody::Ping(_)));
    match q.pop().unwrap().body {
        MessageBody::InputEvent(m) => assert_eq!(m.seq, 3),
        other => panic!("expected coalesced mouse move, got {:?}", other),
    }
    match q.pop().unwrap().body {
        MessageBody::InputEvent(m) => assert_eq!(m.seq, 4),
        other => panic!("expected mouse click, got {:?}", other),
    }
    assert!(matches!(
        q.pop().unwrap().body,
        MessageBody::ClipboardUpdate(_)
    ));
}

#[test]
fn keycode_win32_mapping_sanity() {
    assert_eq!(KeyCode::KeyC.to_win32_vk(), 0x43);
    assert_eq!(KeyCode::ControlLeft.to_win32_vk(), 0xA2);
    assert!(KeyCode::ArrowUp.is_win32_extended());
    assert!(!KeyCode::KeyC.is_win32_extended());
}

#[test]
fn media_datagram_header_roundtrip_and_stream_id_layout() {
    use deskpane_protocol::{
        MediaDatagramHeader, MediaHeaderError, MediaKind, BROADCAST_STREAM_ID,
        DEFAULT_DISPLAY_STREAM_ID, MEDIA_FLAG_BT601_FULL_RANGE, MEDIA_FLAG_END_OF_FRAME,
        MEDIA_FLAG_IS_IDR, MEDIA_HEADER_LEN, VideoCodec,
    };

    // Exact 16-byte layout check with stream_id = 0 (M1 full display).
    let hdr = MediaDatagramHeader::video_uni_frame(
        DEFAULT_DISPLAY_STREAM_ID,
        0x1234,
        0xDEAD_BEEF,
        VideoCodec::Hevc,
        1024,
        true,
        true,
    );
    let raw = hdr.encode();
    assert_eq!(raw.len(), MEDIA_HEADER_LEN);
    assert_eq!(raw[0], MediaKind::VideoFrameShard as u8);
    assert_eq!(
        raw[1],
        MEDIA_FLAG_END_OF_FRAME | MEDIA_FLAG_IS_IDR | MEDIA_FLAG_BT601_FULL_RANGE
    );
    assert_eq!(&raw[2..4], &0x1234u16.to_be_bytes());
    assert_eq!(&raw[4..8], &0xDEAD_BEEFu32.to_be_bytes());
    assert_eq!(raw[8], 0);
    assert_eq!(raw[9], 1);
    assert_eq!(raw[10], 0);
    assert_eq!(raw[11], VideoCodec::Hevc.to_wire_byte());
    assert_eq!(&raw[12..14], &1024u16.to_be_bytes());
    assert_eq!(&raw[14..16], &0u16.to_be_bytes());

    let decoded = MediaDatagramHeader::decode(&raw).unwrap();
    assert_eq!(decoded, hdr);
    assert!(decoded.is_idr());
    assert!(decoded.is_end_of_frame());
    assert!(decoded.is_bt601_full_range());
    assert_eq!(decoded.video_codec(), Some(VideoCodec::Hevc));

    // Per-window stream_id (M4 reservation) and large >64 KiB Uni-Stream frame (payload_len = 0).
    let big_payload = vec![0xABu8; 70_000];
    let big_hdr = MediaDatagramHeader::video_uni_frame(
        42,
        7,
        999_000,
        VideoCodec::H264,
        big_payload.len(),
        false,
        false,
    );
    assert_eq!(big_hdr.payload_len, 0);
    assert_eq!(big_hdr.stream_id, 42);
    let pkt = big_hdr.encode_packet(&big_payload).unwrap();
    let (dec_hdr, dec_payload) = MediaDatagramHeader::decode_packet(&pkt).unwrap();
    assert_eq!(dec_hdr, big_hdr);
    assert_eq!(dec_payload.len(), 70_000);

    // Broadcast audio datagram header.
    let audio_hdr = MediaDatagramHeader {
        kind: MediaKind::OpusAudio,
        flags: 0,
        frame_seq: 9,
        capture_ts_us: 12345,
        shard_idx: 0,
        data_shards: 1,
        parity_shards: 0,
        codec_mode: 0,
        payload_len: 120,
        stream_id: BROADCAST_STREAM_ID,
    };
    let audio_pkt = audio_hdr.encode_packet(&[1u8; 120]).unwrap();
    let (dec_audio, payload) = MediaDatagramHeader::decode_packet(&audio_pkt).unwrap();
    assert_eq!(dec_audio.stream_id, BROADCAST_STREAM_ID);
    assert_eq!(payload.len(), 120);

    // Error cases.
    assert_eq!(
        MediaDatagramHeader::decode(&[0u8; 15]),
        Err(MediaHeaderError::TooShort(15))
    );
    let mut bad_kind = raw;
    bad_kind[0] = 0xFF;
    assert_eq!(
        MediaDatagramHeader::decode(&bad_kind),
        Err(MediaHeaderError::UnknownKind(0xFF))
    );
    assert!(matches!(
        hdr.encode_packet(&[0u8; 10]),
        Err(MediaHeaderError::PayloadLengthMismatch {
            declared: 1024,
            actual: 10
        })
    ));
}

#[test]
fn streaming_and_single_window_protocol_reservations_roundtrip_and_backcompat() {
    use deskpane_protocol::{
        AudioCaptureMode, CaptureTarget, InputTarget, RequestIdr, StartStream, StopStream,
        StreamCursorMode, VideoCodec, VideoEncoderAttempt, VideoEncoderDiagnostics,
        VideoStreamState, VideoStreamStatus,
    };

    // 1. StartStream Display & Window targets.
    let start_disp = WireMessage::v1(MessageBody::StartStream(StartStream {
        policy: None,
        stream_id: 0,
        target: CaptureTarget::Display {
            display_id: "DISPLAY1".into(),
        },
        codec_prefs: vec![VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1],
        max_width: 3840,
        max_height: 2160,
        scale_factor: 2.0,
        max_fps: 60,
        cursor_mode: StreamCursorMode::RemoteOnly,
    }));
    let frame = encode_frame(&start_disp).unwrap();
    assert_eq!(decode_frame(&frame).unwrap(), start_disp);

    let start_win = WireMessage::v1(MessageBody::StartStream(StartStream {
        policy: None,
        stream_id: 3,
        target: CaptureTarget::Window {
            hwnd: 0x0012_3456,
            pid: 9876,
            include_popups: true,
        },
        codec_prefs: vec![VideoCodec::Hevc],
        max_width: 1920,
        max_height: 1080,
        scale_factor: 2.0,
        max_fps: 60,
        cursor_mode: StreamCursorMode::LocalSynced,
    }));
    assert_eq!(
        decode_frame(&encode_frame(&start_win).unwrap()).unwrap(),
        start_win
    );

    for cursor_mode in [StreamCursorMode::LocalSynced, StreamCursorMode::RemoteOnly] {
        let change = WireMessage::v1(MessageBody::SetCursorMode { stream_id: 3, cursor_mode });
        assert_eq!(decode_frame(&encode_frame(&change).unwrap()).unwrap(), change);
    }

    // 1b. Cursor mode defaults: game mode and viewers always draw the Host
    // cursor (viewers send no pointer positions); a controlling non-game
    // stream uses LocalSynced only when the Host negotiated suppression,
    // otherwise it falls back to RemoteOnly rather than showing no cursor.
    assert_eq!(
        StreamCursorMode::default_for(true, true, true),
        StreamCursorMode::RemoteOnly
    );
    assert_eq!(
        StreamCursorMode::default_for(true, false, true),
        StreamCursorMode::RemoteOnly
    );
    assert_eq!(
        StreamCursorMode::default_for(false, false, true),
        StreamCursorMode::RemoteOnly
    );
    assert_eq!(
        StreamCursorMode::default_for(false, true, true),
        StreamCursorMode::LocalSynced
    );
    assert_eq!(
        StreamCursorMode::default_for(false, true, false),
        StreamCursorMode::RemoteOnly
    );
    assert!(StreamCursorMode::RemoteOnly.draws_host_cursor());
    assert!(!StreamCursorMode::LocalSynced.draws_host_cursor());
    // The wire default stays RemoteOnly for streams from older clients.
    assert_eq!(StreamCursorMode::default(), StreamCursorMode::RemoteOnly);

    // 1c. `local_synced_cursor` is opt-in: absent (older peers) means false,
    // and a negotiated value round-trips through the wire.
    let legacy: deskpane_protocol::Capabilities = serde_json::from_str(
        r#"{"keyboard":true,"mouse_absolute":true,"mouse_relative":false,"clipboard_text":true}"#,
    )
    .unwrap();
    assert!(!legacy.local_synced_cursor);
    let negotiated = deskpane_protocol::Capabilities {
        local_synced_cursor: true,
        ..Default::default()
    };
    let roundtripped: deskpane_protocol::Capabilities =
        serde_json::from_str(&serde_json::to_string(&negotiated).unwrap()).unwrap();
    assert!(roundtripped.local_synced_cursor);
    // Unset capability is omitted from JSON, keeping older peers compatible.
    assert!(!serde_json::to_string(&deskpane_protocol::Capabilities::default())
        .unwrap()
        .contains("local_synced_cursor"));

    // 2. StopStream, RequestIdr, VideoStreamStatus, AudioCaptureMode.
    for msg in [
        WireMessage::v1(MessageBody::StopStream(StopStream { stream_id: 0 })),
        WireMessage::v1(MessageBody::RequestIdr(RequestIdr {
            epoch: None, decoded_ltr: None,
            stream_id: 0,
            reason: "packet_loss".into(),
        })),
        WireMessage::v1(MessageBody::VideoStreamStatus(VideoStreamStatus {
            media_restart: false,
            window_epoch: None,
            stream_id: 0,
            state: VideoStreamState::SecureDesktopProtected,
            codec: Some(VideoCodec::Hevc),
            encoder_name: Some("NVENC".into()),
            width: Some(3840),
            height: Some(2160),
            fps: Some(60),
            reason: Some("uac_desktop_protected".into()),
            chroma: None,
            chroma_reason: None,
            encoder_diagnostics: None,
            cursor_mode: None,
        })),
        WireMessage::v1(MessageBody::AudioCaptureMode(
            AudioCaptureMode::SelectedWindows {
                pids: vec![1234, 5678],
            },
        )),
    ] {
        let encoded = encode_frame(&msg).unwrap();
        assert_eq!(decode_frame(&encoded).unwrap(), msg);
    }

    // 3. VideoStreamStatus optional encoder_diagnostics backward compatibility.
    let legacy_json = r#"{"version":1,"type":"video_stream_status","payload":{"stream_id":0,"state":"running","codec":"hevc","encoder_name":"NVENC"}}"#;
    let legacy_msg: WireMessage = serde_json::from_str(legacy_json).unwrap();
    let WireMessage {
        body: MessageBody::VideoStreamStatus(legacy_status),
        ..
    } = legacy_msg
    else {
        panic!("expected VideoStreamStatus");
    };
    assert!(legacy_status.encoder_diagnostics.is_none());
    let reencoded = serde_json::to_string(&WireMessage::v1(MessageBody::VideoStreamStatus(
        legacy_status,
    )))
    .unwrap();
    assert!(!reencoded.contains("encoder_diagnostics"));

    let diag_msg = WireMessage::v1(MessageBody::VideoStreamStatus(VideoStreamStatus {
        media_restart: false,
        window_epoch: None,
        stream_id: 0,
        state: VideoStreamState::Running,
        codec: Some(VideoCodec::Hevc),
        encoder_name: Some("MFT-HW".into()),
        width: Some(2560),
        height: Some(1440),
        fps: Some(60),
        reason: None,
        chroma: Some(deskpane_protocol::VideoChroma::Yuv420),
        chroma_reason: None,
        cursor_mode: Some(deskpane_protocol::StreamCursorMode::RemoteOnly),
        encoder_diagnostics: Some(VideoEncoderDiagnostics {
            backend: Some("MFT-HW".into()),
            preference: "auto".into(),
            pixel_format: "nv12".into(),
            fallback_used: true,
            recovery_retry_used: true,
            last_failure: Some(VideoEncoderAttempt {
                backend: "NVENC".into(),
                codec: Some(VideoCodec::Hevc),
                stage: "encode".into(),
                reason: "timeout".into(),
                code: None,
                diagnostic_id: "deskpane:encoder_timeout".into(),
            }),
            attempts: vec![VideoEncoderAttempt {
                backend: "NVENC".into(),
                codec: Some(VideoCodec::Hevc),
                stage: "cooldown".into(),
                reason: "in_cooldown".into(),
                code: Some(60),
                diagnostic_id: "deskpane:encoder_in_cooldown".into(),
            }],
        }),
    }));
    let diag_encoded = encode_frame(&diag_msg).unwrap();
    assert_eq!(decode_frame(&diag_encoded).unwrap(), diag_msg);

    // 4. InputEventMessage window target roundtrip while keeping v1 display JSON untouched.
    let win_input = WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
        video_epoch: None,
        seq: 55,
        event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
        target: InputTarget::Window { stream_id: 2 },
    }));
    let encoded_win = encode_frame(&win_input).unwrap();
    assert_eq!(decode_frame(&encoded_win).unwrap(), win_input);

    // Legacy v1 JSON without `target` field still deserializes to Display { display_id: None }.
    let legacy_json = r#"{"version":1,"type":"input_event","payload":{"seq":10,"event":{"kind":"mouse_move_abs","x":0.1,"y":0.2}}}"#;
    let parsed: WireMessage = serde_json::from_str(legacy_json).unwrap();
    match parsed.body {
        MessageBody::InputEvent(msg) => assert_eq!(msg.target, InputTarget::default()),
        other => panic!("unexpected body: {other:?}"),
    }
}

#[test]
fn audio_streaming_protocol_and_datagram_header_roundtrip() {
    use deskpane_protocol::{
        AudioCaptureMode, AudioCodec, AudioStreamState, AudioStreamStatus, MediaDatagramHeader,
        MediaKind, StartAudioStream, StopAudioStream, AUDIO_CHANNELS, AUDIO_DEFAULT_BITRATE_BPS,
        AUDIO_FRAME_DURATION_MS, AUDIO_SAMPLE_RATE_HZ, BROADCAST_STREAM_ID, MEDIA_HEADER_LEN,
    };

    let start = WireMessage::v1(MessageBody::StartAudioStream(
        StartAudioStream::default_low_latency(),
    ));
    let encoded = encode_frame(&start).unwrap();
    assert_eq!(decode_frame(&encoded).unwrap(), start);

    // Minimal JSON with all optional fields omitted fills in M2 48kHz/2ch/5ms/128kbps defaults.
    let minimal_start: WireMessage =
        serde_json::from_str(r#"{"version":1,"type":"start_audio_stream","payload":{}}"#).unwrap();
    assert_eq!(minimal_start, start);

    // ProcessLoopback M4 reservation & SystemWide alias roundtrip.
    let proc_mode = WireMessage::v1(MessageBody::AudioCaptureMode(
        AudioCaptureMode::ProcessLoopback { pid: 4242 },
    ));
    assert_eq!(
        decode_frame(&encode_frame(&proc_mode).unwrap()).unwrap(),
        proc_mode
    );
    let alias_mode: AudioCaptureMode = serde_json::from_str(r#"{"mode":"system_wide"}"#).unwrap();
    assert_eq!(alias_mode, AudioCaptureMode::SystemAll);

    let status = WireMessage::v1(MessageBody::AudioStreamStatus(AudioStreamStatus {
        generation: 0,
        first_seq: Some(0),
        stream_id: BROADCAST_STREAM_ID,
        state: AudioStreamState::Running,
        codec: Some(AudioCodec::Opus),
        sample_rate: Some(AUDIO_SAMPLE_RATE_HZ),
        channels: Some(AUDIO_CHANNELS),
        frame_duration_ms: Some(AUDIO_FRAME_DURATION_MS),
        bitrate_bps: Some(AUDIO_DEFAULT_BITRATE_BPS),
        device_name: Some("Speakers (Parallels Audio)".into()),
        reason: None,
    }));
    assert_eq!(
        decode_frame(&encode_frame(&status).unwrap()).unwrap(),
        status
    );

    let legacy: AudioStreamStatus = serde_json::from_str(r#"{"state":"running"}"#).unwrap();
    assert_eq!(legacy.first_seq, None);

    let stop = WireMessage::v1(MessageBody::StopAudioStream(StopAudioStream {
        stream_id: BROADCAST_STREAM_ID,
    }));
    assert_eq!(decode_frame(&encode_frame(&stop).unwrap()).unwrap(), stop);

    // 16-byte Opus audio datagram packet encode/decode.
    let payload = [0xFCu8, 0x11, 0x22, 0x33, 0x44, 0x55];
    let hdr = MediaDatagramHeader::audio_opus_datagram(
        BROADCAST_STREAM_ID,
        77,
        1_234_567,
        payload.len(),
    );
    let pkt = hdr.encode_packet(&payload).unwrap();
    assert_eq!(pkt.len(), MEDIA_HEADER_LEN + payload.len());
    let (decoded_hdr, decoded_payload) = MediaDatagramHeader::decode_packet(&pkt).unwrap();
    assert_eq!(decoded_hdr, hdr);
    assert_eq!(decoded_hdr.kind, MediaKind::OpusAudio);
    assert_eq!(decoded_hdr.audio_codec(), Some(AudioCodec::Opus));
    assert_eq!(decoded_hdr.stream_id, BROADCAST_STREAM_ID);
    assert_eq!(decoded_hdr.frame_seq, 77);
    assert_eq!(decoded_hdr.capture_ts_us, 1_234_567);
    assert_eq!(decoded_payload, &payload);
}

#[test]
fn embedded_cursor_survives_desktop_and_window_packet_roundtrips() {
    use deskpane_protocol::{MediaDatagramHeader, VideoCodec};
    for stream in [0, 1, 65534] {
        let mut h = MediaDatagramHeader::video_uni_frame(stream, 42, 37, VideoCodec::Hevc, 1, false, true);
        assert!(!h.has_embedded_cursor());
        h.set_video_epoch(7);
        h.set_embedded_cursor();
        h.set_ltr(true, false);
        let decoded = MediaDatagramHeader::decode(&h.encode()).unwrap();
        assert!(decoded.has_embedded_cursor() && !decoded.has_redundant_prev_audio());
        assert!(decoded.marks_ltr() && !decoded.uses_ltr());
        assert_eq!(decoded.video_epoch(), Some(7));
    }
}

#[test]
fn negotiated_video_generation_roundtrip_does_not_change_legacy_headers() {
    use deskpane_protocol::{MediaDatagramHeader, VideoCodec};
    let mut h = MediaDatagramHeader::video_uni_frame(0, 65535, 37, VideoCodec::Hevc, 41, true, true);
    assert_eq!(h.video_epoch(), None);
    h.set_video_epoch(0xabcdef);
    let decoded = MediaDatagramHeader::decode(&h.encode()).unwrap();
    assert_eq!(decoded.video_epoch(), Some(0xabcdef));
    assert!(decoded.is_idr() && decoded.is_bt601_full_range());
    assert_eq!(decoded.capture_ts_us, 37);
}

#[test]
fn limit_negotiation_and_validation() {
    use deskpane_protocol::{VideoPolicy, Capabilities};
    let legacy = serde_json::to_string(&Capabilities::default()).unwrap();
    assert!(
        !legacy.contains("video_policy")
            && !legacy.contains("video_max_mbps")
            && !legacy.contains("video_start_mbps")
            && !legacy.contains("adaptive_encoding")
    );
    assert!(!serde_json::from_str::<Capabilities>(&legacy).unwrap().adaptive_encoding);
    assert!(!legacy.contains("adaptive_encoding_steps"));
    let adaptive = Capabilities { adaptive_encoding: true, adaptive_encoding_steps: true, ..Default::default() };
    let json = serde_json::to_string(&adaptive).unwrap();
    let current = serde_json::from_str::<Capabilities>(&json).unwrap();
    assert!(current.adaptive_encoding && current.adaptive_encoding_steps);
    use deskpane_protocol::messages::coding_step;
    assert_eq!(coding_step((3840, 2160), 1440), Some((2560, 1440)));
    assert_eq!(coding_step((1440, 2560), 1080), Some((1080, 1920)));
    assert_eq!(coding_step((1280, 800), 1080), None);
    assert!(!serde_json::from_str::<Capabilities>(&legacy).unwrap().video_policy);
    for game in [true, false] {
        for max_mbps in [None, Some(2), Some(45), Some(0), Some(1), Some(46), Some(240), Some(u16::MAX)] {
            let msg = WireMessage::v1(MessageBody::SetVideoPolicy(VideoPolicy { game, max_mbps, ..Default::default() }));
            if matches!(max_mbps, None | Some(2..)) {
                assert_eq!(decode_frame(&encode_frame(&msg).unwrap()).unwrap(), msg);
            } else {
                assert!(encode_frame(&msg).is_err());
            }
        }
    }
    let auto_start = WireMessage::v1(MessageBody::SetVideoPolicy(VideoPolicy {
        game: true,
        max_mbps: None,
        start_mbps: Some(89),
        ..Default::default()
    }));
    assert_eq!(decode_frame(&encode_frame(&auto_start).unwrap()).unwrap(), auto_start);
    let invalid_start = WireMessage::v1(MessageBody::SetVideoPolicy(VideoPolicy {
        game: true,
        max_mbps: None,
        start_mbps: Some(1),
        ..Default::default()
    }));
    assert!(encode_frame(&invalid_start).is_err());
    // Default VideoPolicy omits start_mbps on the wire for older Hosts.
    assert!(!serde_json::to_string(&VideoPolicy::default()).unwrap().contains("start_mbps"));
}

#[test]
fn terminal_messages_round_trip_and_enforce_limits() {
    use deskpane_protocol::{
        encode_terminal_bytes, Hello, SessionRequest, TerminalInput, TerminalOutput,
        TerminalResize, TerminalResume, TERMINAL_MAX_INPUT_BYTES, TERMINAL_MAX_OUTPUT_CHUNK_BYTES,
    };
    let input = |bytes: &[u8]| {
        WireMessage::v1(MessageBody::TerminalInput(TerminalInput {
            data: encode_terminal_bytes(bytes),
        }))
    };
    let largest = input(&[b'x'; TERMINAL_MAX_INPUT_BYTES]);
    assert_eq!(
        decode_frame(&encode_frame(&largest).unwrap()).unwrap(),
        largest
    );
    assert!(input(&[b'x'; TERMINAL_MAX_INPUT_BYTES + 1])
        .validate()
        .is_err());
    assert!(input(b"").validate().is_err());
    let not_base64 = TerminalInput { data: "%".into() };
    assert!(WireMessage::v1(MessageBody::TerminalInput(not_base64))
        .validate()
        .is_err());

    // The largest output chunk has to fit into one frame.
    let output = WireMessage::v1(MessageBody::TerminalOutput(TerminalOutput {
        session_id: "session".into(),
        seq: u64::MAX,
        data: encode_terminal_bytes(&[0xFF; TERMINAL_MAX_OUTPUT_CHUNK_BYTES]),
        replay: true,
        truncated: true,
    }));
    assert_eq!(
        decode_frame(&encode_frame(&output).unwrap()).unwrap(),
        output
    );

    for (cols, rows, valid) in [
        (1, 1, true),
        (500, 200, true),
        (0, 24, false),
        (80, 201, false),
    ] {
        let resize = WireMessage::v1(MessageBody::TerminalResize(TerminalResize { cols, rows }));
        assert_eq!(resize.validate().is_ok(), valid, "{cols}x{rows}");
        let hello = WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac".into(),
            client_name: "Mac".into(),
            auth_token: "token".into(),
            capabilities: Default::default(),
            session: Some(SessionRequest::Terminal {
                cols,
                rows,
                resume: Some(TerminalResume {
                    session_id: "session".into(),
                    after_output_seq: 3,
                }),
            }),
        }));
        assert_eq!(hello.validate().is_ok(), valid, "{cols}x{rows}");
    }
}

#[test]
fn hello_and_welcome_from_before_terminals_still_decode() {
    let hello = r#"{"version":1,"type":"hello","payload":{"client_id":"a","client_name":"b","auth_token":"c","capabilities":{"keyboard":true,"mouse_absolute":true,"mouse_relative":false,"clipboard_text":true}}}"#;
    let MessageBody::Hello(hello) = serde_json::from_str::<WireMessage>(hello).unwrap().body else {
        panic!("not a hello");
    };
    assert!(hello.session.is_none());
    assert!(!hello.capabilities.terminal);
    // Nothing new is sent to a Host unless a terminal is requested.
    let text = serde_json::to_string(&WireMessage::v1(MessageBody::Hello(hello))).unwrap();
    assert!(!text.contains("\"session\""), "{text}");
    let welcome = r#"{"version":1,"type":"welcome","payload":{"session_id":"s","host_id":"h","host_name":"Host","capabilities":{"keyboard":true,"mouse_absolute":true,"mouse_relative":false,"clipboard_text":true},"heartbeat_interval_ms":1000,"heartbeat_timeout_ms":5000,"control_enabled":true,"clipboard_enabled":false,"selected_display":null,"displays":[]}}"#;
    let MessageBody::Welcome(welcome) = serde_json::from_str::<WireMessage>(welcome).unwrap().body
    else {
        panic!("not a welcome");
    };
    assert!(welcome.terminal.is_none());
    assert!(!welcome.capabilities.terminal);
    let text = serde_json::to_string(&WireMessage::v1(MessageBody::Welcome(welcome))).unwrap();
    assert!(!text.contains("\"terminal\""), "{text}");
}

#[test]
fn power_session_and_physical_interfaces_are_optional_and_roundtrip() {
    use deskpane_protocol::{
        Capabilities, Hello, PairResponse, PhysicalInterface, PhysicalInterfaceKind, PowerAction,
        PowerResult, SessionRequest, Welcome,
    };
    let interfaces = vec![PhysicalInterface {
        name: "Ethernet".into(),
        mac_address: "aa:bb:cc:dd:ee:ff".into(),
        kind: PhysicalInterfaceKind::Ethernet,
    }];
    let hello = Hello {
        client_id: "c".into(),
        client_name: "Client".into(),
        auth_token: "t".into(),
        capabilities: Capabilities { power: true, ..Default::default() },
        session: Some(SessionRequest::Power { action: PowerAction::Shutdown }),
    };
    let framed = encode_frame(&WireMessage::v1(MessageBody::Hello(hello.clone()))).unwrap();
    let decoded = decode_frame(&framed).unwrap();
    assert_eq!(decoded, WireMessage::v1(MessageBody::Hello(hello.clone())));
    assert_eq!(serde_json::to_value(&hello.session).unwrap()["kind"], "power");
    assert_eq!(serde_json::to_value(&hello.session).unwrap()["action"], "shutdown");
    assert!(!serde_json::to_string(&Capabilities::default()).unwrap().contains("\"power\":false"));
    let result = WireMessage::v1(MessageBody::PowerResult(PowerResult {
        accepted: false,
        reason: Some("power_permission_denied".into()),
    }));
    assert_eq!(decode_frame(&encode_frame(&result).unwrap()).unwrap(), result);
    // PairResponse and Welcome carry the interfaces only when present.
    let pair = PairResponse {
        approved: true,
        host_id: "h".into(),
        host_name: "Host".into(),
        auth_token: Some("t".into()),
        reason: None,
        physical_interfaces: Some(interfaces.clone()),
    };
    assert_eq!(serde_json::from_str::<PairResponse>(&serde_json::to_string(&pair).unwrap()).unwrap(), pair);
    let legacy_pair = r#"{"approved":true,"host_id":"h","host_name":"Host","auth_token":"t","reason":null}"#;
    assert!(serde_json::from_str::<PairResponse>(legacy_pair).unwrap().physical_interfaces.is_none());
    let welcome = Welcome {
        route_ticket: None,
        session_id: "s".into(),
        host_id: "h".into(),
        host_name: "Host".into(),
        capabilities: Capabilities::default(),
        heartbeat_interval_ms: 2000,
        heartbeat_timeout_ms: 6000,
        control_enabled: true,
        clipboard_enabled: false,
        selected_display: None,
        displays: vec![],
        terminal: None,
        file_transfer: None,
        app_catalog: None,
        remote_app: None,
        physical_interfaces: Some(interfaces),
    };
    assert_eq!(serde_json::from_str::<Welcome>(&serde_json::to_string(&welcome).unwrap()).unwrap(), welcome);
}

#[test]
fn opt_in_scene_and_pcm_messages_are_bounded_and_legacy_safe() {
    use deskpane_protocol::{AudioCodec, Capabilities, Scene, StartAudioStream};
    let legacy = serde_json::to_value(Capabilities::default()).unwrap();
    assert!(legacy.get("pcm_s16le").is_none() && legacy.get("host_scene").is_none());
    let decoded: Capabilities = serde_json::from_value(legacy).unwrap();
    assert!(!decoded.pcm_s16le && !decoded.host_scene);
    for body in [
        MessageBody::SceneLock(None),
        MessageBody::SceneLock(Some(Scene::Media)),
        MessageBody::SceneChanged(Scene::Office),
        MessageBody::SceneChanged(Scene::Game),
        MessageBody::PcmAvailable(true),
        MessageBody::StartAudioStream(StartAudioStream {
            codec: AudioCodec::PcmS16le,
            bitrate_bps: 1_536_000,
            ..Default::default()
        }),
    ] {
        let msg = WireMessage::v1(body);
        let wire = deskpane_protocol::encode_frame(&msg).unwrap();
        assert_eq!(deskpane_protocol::decode_frame(&wire).unwrap(), msg);
    }
    let mut h = deskpane_protocol::MediaDatagramHeader::audio_datagram(AudioCodec::PcmS16le, 2, 65535, u32::MAX, 960);
    assert!(h.valid_audio(960));
    assert_eq!((h.encode()[0], h.encode()[11]), (5, 2));
    h.codec_mode = 1;
    assert!(!h.valid_audio(960));
    h.codec_mode = 2;
    h.data_shards = 2;
    assert!(!h.valid_audio(960));
}

mod virtual_display {
    use deskpane_protocol::{
        ActualDisplayMode, Capabilities, DisplayMode, MessageBody, VirtualDisplayLayout, VirtualDisplayRequest,
        VirtualDisplayState, VirtualDisplayStatus, WireMessage,
    };

    fn roundtrip(json: &str) -> WireMessage {
        let parsed: WireMessage = serde_json::from_str(json).unwrap();
        parsed.validate().unwrap();
        let back: serde_json::Value = serde_json::to_value(&parsed).unwrap();
        assert_eq!(back, serde_json::from_str::<serde_json::Value>(json).unwrap());
        parsed
    }

    #[test]
    fn request_and_status_have_a_stable_wire_form() {
        let create = roundtrip(
            r#"{"version":1,"type":"virtual_display","payload":{"mode":{"width":3440,"height":1440,"refresh_hz":100},"layout":"extend"}}"#,
        );
        assert_eq!(
            create.body,
            MessageBody::VirtualDisplay(VirtualDisplayRequest {
                exit: false,
                mode: Some(DisplayMode::new(3440, 1440, 100)),
                layout: VirtualDisplayLayout::Extend,
            })
        );
        let remove = roundtrip(r#"{"version":1,"type":"virtual_display","payload":{"mode":null,"layout":"replace"}}"#);
        assert_eq!(
            remove.body,
            MessageBody::VirtualDisplay(VirtualDisplayRequest { exit: false, mode: None, layout: VirtualDisplayLayout::Replace })
        );
        let exit = roundtrip(r#"{"version":1,"type":"virtual_display","payload":{"mode":null,"layout":"extend","exit":true}}"#);
        assert!(matches!(exit.body, MessageBody::VirtualDisplay(VirtualDisplayRequest { exit: true, mode: None, .. })));
        let mirror = roundtrip(r#"{"version":1,"type":"virtual_display","payload":{"mode":null,"layout":"mirror"}}"#);
        assert_ne!(mirror.body, remove.body);
        let replace_only = roundtrip(r#"{"version":1,"type":"virtual_display","payload":{"mode":null,"layout":"replace_only"}}"#);
        assert_eq!(
            replace_only.body,
            MessageBody::VirtualDisplay(VirtualDisplayRequest { exit: false, mode: None, layout: VirtualDisplayLayout::ReplaceOnly })
        );
        // Without a layout, the display replaces the main display.
        let plain: WireMessage = serde_json::from_str(r#"{"version":1,"type":"virtual_display","payload":{"mode":null}}"#).unwrap();
        assert_eq!(plain.body, remove.body);
        let status = roundtrip(
            r#"{"version":1,"type":"virtual_display_status","payload":{"state":"active","requested":{"width":2560,"height":1440,"refresh_hz":120},"actual":{"width":2560,"height":1440,"refresh_millihz":120000},"display_id":"DISPLAY57","modes":[{"width":1920,"height":1080,"refresh_hz":60}],"layout":"extend","alone":true}}"#,
        );
        let MessageBody::VirtualDisplayStatus(VirtualDisplayStatus { state, actual: Some(actual), requested: Some(requested), layout, alone, .. }) = status.body else {
            panic!("status")
        };
        assert_eq!(state, VirtualDisplayState::Active);
        assert!(actual.matches(&requested));
        assert_eq!((layout, alone), (Some(VirtualDisplayLayout::Extend), true));
        let fallback = roundtrip(
            r#"{"version":1,"type":"virtual_display_status","payload":{"state":"active","requested_layout":"replace_only","layout":"extend"}}"#,
        );
        assert!(matches!(fallback.body, MessageBody::VirtualDisplayStatus(VirtualDisplayStatus {
            requested_layout: Some(VirtualDisplayLayout::ReplaceOnly), layout: Some(VirtualDisplayLayout::Extend), ..
        })));
        // Older clients never see the capability, newer ones default to false.
        let caps: Capabilities = serde_json::from_str(
            r#"{"keyboard":true,"mouse_absolute":true,"mouse_relative":false,"clipboard_text":true}"#,
        )
        .unwrap();
        assert!(!caps.virtual_display);
        assert!(!serde_json::to_string(&caps).unwrap().contains("virtual_display"));
    }

    #[test]
    fn the_four_reference_modes_are_valid_and_parse() {
        for (text, mode) in [
            ("1920x1080@60", DisplayMode::new(1920, 1080, 60)),
            ("2560 × 1440 @ 120 Hz", DisplayMode::new(2560, 1440, 120)),
            ("3440x1440@100", DisplayMode::new(3440, 1440, 100)),
            ("3840X2160@60hz", DisplayMode::new(3840, 2160, 60)),
        ] {
            assert_eq!(DisplayMode::parse(text), Some(mode), "{text}");
            assert!(mode.validate().is_ok());
        }
    }

    #[test]
    fn out_of_range_modes_are_rejected_before_they_reach_the_host() {
        for mode in [
            DisplayMode::new(0, 1080, 60),
            DisplayMode::new(1921, 1080, 60),
            DisplayMode::new(1920, 1080, 0),
            DisplayMode::new(1920, 1080, 241),
            DisplayMode::new(8192, 4320, 60),
            DisplayMode::new(7680, 4320, 120),
        ] {
            assert!(mode.validate().is_err(), "{mode}");
            let msg = WireMessage::v1(MessageBody::VirtualDisplay(VirtualDisplayRequest { exit: false, mode: Some(mode), layout: VirtualDisplayLayout::Extend }));
            assert!(msg.validate().is_err(), "{mode}");
        }
        for text in ["", "1920x1080", "1920@60", "axb@c", "1920x1080@60.5", "-1920x1080@60"] {
            assert_eq!(DisplayMode::parse(text), None, "{text}");
        }
    }

    #[test]
    fn readback_distinguishes_fractional_refresh_rates() {
        let requested = DisplayMode::new(1920, 1080, 60);
        let exact = ActualDisplayMode { width: 1920, height: 1080, refresh_millihz: 60_000 };
        let ntsc = ActualDisplayMode { width: 1920, height: 1080, refresh_millihz: 59_940 };
        let other = ActualDisplayMode { width: 1920, height: 1080, refresh_millihz: 59_000 };
        assert!(exact.matches(&requested));
        assert!(ntsc.matches(&requested));
        assert!(!other.matches(&requested));
        assert!(!ActualDisplayMode { width: 2560, ..exact }.matches(&requested));
    }
}

#[test]
fn gamepad_snapshots_roundtrip_and_survive_release_all_input() {
    use deskpane_protocol::{
        GamepadMessage, GamepadState, InputEvent, InputEventMessage, KeyCode, ReleaseAllInput,
    };
    let mut queue = PrioritizedOutboundQueue::new(8);
    let held = GamepadState {
        buttons: 0xf7ff,
        sticks: [i16::MIN, 0, i16::MAX, -1],
        triggers: [0, 255],
    };
    let pad_held = WireMessage::v1(MessageBody::Gamepad(GamepadMessage {
        video_epoch: Some(5),
        state: Some(held),
    }));
    let pad_unplug = WireMessage::v1(MessageBody::Gamepad(GamepadMessage {
        video_epoch: Some(5),
        state: None,
    }));
    for msg in [&pad_held, &pad_unplug] {
        assert_eq!(&decode_frame(&encode_frame(msg).unwrap()).unwrap(), msg);
    }

    let key_down = WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
        1,
        InputEvent::Key {
            key: KeyCode::KeyW,
            pressed: true,
            repeat: false,
        },
    )));
    let key_up = WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
        2,
        InputEvent::Key {
            key: KeyCode::KeyW,
            pressed: false,
            repeat: false,
        },
    )));

    assert!(queue.push(key_down));
    assert!(queue.push(pad_held.clone()));
    assert!(queue.push(key_up));
    assert!(queue.push(pad_unplug.clone()));

    let release = WireMessage::v1(MessageBody::ReleaseAllInput(ReleaseAllInput {
        reason: "control_center".into(),
    }));
    assert!(queue.push(release.clone()));
    assert_eq!(queue.dropped_count(), 2);
    assert_eq!(queue.pop(), Some(release));
    assert_eq!(queue.pop(), Some(pad_held));
    assert_eq!(queue.pop(), Some(pad_unplug));
    assert_eq!(queue.pop(), None);
}

#[test]
fn office_chroma_444_fields_are_optional_and_backward_compatible() {
    use deskpane_protocol::{
        Capabilities, VideoChroma, VideoCodec, VideoPolicy, VideoStreamState, VideoStreamStatus,
    };

    // Default capabilities and policy omit office_chroma_444 on the wire.
    let legacy_caps = serde_json::to_string(&Capabilities::default()).unwrap();
    assert!(!legacy_caps.contains("office_chroma_444"));
    assert!(!serde_json::from_str::<Capabilities>(&legacy_caps)
        .unwrap()
        .office_chroma_444);

    let legacy_policy = serde_json::to_string(&VideoPolicy::default()).unwrap();
    assert!(!legacy_policy.contains("office_chroma_444"));
    assert!(!serde_json::from_str::<VideoPolicy>(&legacy_policy)
        .unwrap()
        .office_chroma_444);

    // Explicit 4:4:4 negotiation and status round-trip cleanly.
    let caps = Capabilities {
        office_chroma_444: true,
        ..Capabilities::default()
    };
    let caps_json = serde_json::to_string(&caps).unwrap();
    assert!(caps_json.contains("\"office_chroma_444\":true"));
    assert_eq!(serde_json::from_str::<Capabilities>(&caps_json).unwrap(), caps);

    let policy = WireMessage::v1(MessageBody::SetVideoPolicy(VideoPolicy {
        game: false,
        max_mbps: Some(50),
        max_fps: Some(60),
        office_chroma_444: true,
        ..Default::default()
    }));
    assert_eq!(decode_frame(&encode_frame(&policy).unwrap()).unwrap(), policy);

    let status_444 = WireMessage::v1(MessageBody::VideoStreamStatus(VideoStreamStatus {
        media_restart: false,
        window_epoch: None,
        stream_id: 0,
        state: VideoStreamState::Running,
        codec: Some(VideoCodec::Hevc),
        encoder_name: Some("NVENC".into()),
        width: Some(2560),
        height: Some(1440),
        fps: Some(60),
        reason: None,
        encoder_diagnostics: None,
        cursor_mode: None,
        chroma: Some(VideoChroma::Yuv444),
        chroma_reason: None,
    }));
    assert_eq!(
        decode_frame(&encode_frame(&status_444).unwrap()).unwrap(),
        status_444
    );

    let status_fallback = WireMessage::v1(MessageBody::VideoStreamStatus(VideoStreamStatus {
        media_restart: false,
        window_epoch: None,
        stream_id: 0,
        state: VideoStreamState::Running,
        codec: Some(VideoCodec::Hevc),
        encoder_name: Some("NVENC".into()),
        width: Some(2560),
        height: Some(1440),
        fps: Some(60),
        reason: None,
        encoder_diagnostics: None,
        cursor_mode: None,
        chroma: Some(VideoChroma::Yuv420),
        chroma_reason: Some("deskpane:chroma_game_mode".into()),
    }));
    assert_eq!(
        decode_frame(&encode_frame(&status_fallback).unwrap()).unwrap(),
        status_fallback
    );

    // Legacy VideoStreamStatus without chroma fields still deserializes cleanly.
    let legacy_status = r#"{"version":1,"type":"video_stream_status","payload":{"stream_id":0,"state":"running","codec":"hevc"}}"#;
    let parsed: WireMessage = serde_json::from_str(legacy_status).unwrap();
    match parsed.body {
        MessageBody::VideoStreamStatus(st) => {
            assert_eq!(st.chroma, None);
            assert_eq!(st.chroma_reason, None);
        }
        other => panic!("unexpected body: {other:?}"),
    }
    assert_eq!(VideoChroma::Yuv420.label(), "4:2:0");
    assert_eq!(VideoChroma::Yuv444.label(), "4:4:4");
}

#[test]
fn reserved_encoder_diagnostics_and_future_fields_stay_compatible() {
    use deskpane_protocol::{Capabilities, VideoChroma, VideoCodec, VideoPolicy, VideoStreamState};

    // Encoder diagnostics
    // must coexist cleanly with chroma and chroma_reason without breaking deserialization.
    let status_with_diag = r#"{
        "version": 1,
        "type": "video_stream_status",
        "payload": {
            "stream_id": 0,
            "state": "running",
            "codec": "hevc",
            "encoder_name": "NVENC",
            "width": 2560,
            "height": 1440,
            "fps": 60,
            "chroma": "yuv444",
            "encoder_diagnostics": {
                "backend": "NVENC",
                "preference": "auto",
                "pixel_format": "ayuv",
                "supported_formats": ["nv12", "ayuv"],
                "fallback_count": 0
            }
        }
    }"#;
    let parsed: WireMessage = serde_json::from_str(status_with_diag).unwrap();
    match parsed.body {
        MessageBody::VideoStreamStatus(st) => {
            assert_eq!(st.state, VideoStreamState::Running);
            assert_eq!(st.codec, Some(VideoCodec::Hevc));
            assert_eq!(st.chroma, Some(VideoChroma::Yuv444));
            assert_eq!(st.encoder_diagnostics.unwrap().pixel_format, "ayuv");
            assert_eq!(st.chroma_reason, None);
        }
        other => panic!("unexpected body: {other:?}"),
    }

    // Future capability and policy fields (e.g. encoder_diagnostics, pixel_format) must be ignored cleanly.
    let future_caps = r#"{
        "keyboard": true,
        "mouse_absolute": true,
        "mouse_relative": false,
        "clipboard_text": true,
        "office_chroma_444": true,
        "encoder_diagnostics": true,
        "supported_formats": ["nv12", "ayuv"]
    }"#;
    let caps: Capabilities = serde_json::from_str(future_caps).unwrap();
    assert!(caps.office_chroma_444);

    let future_policy = r#"{
        "game": false,
        "max_mbps": 80,
        "max_fps": 60,
        "office_chroma_444": true,
        "pixel_format": "ayuv"
    }"#;
    let policy: VideoPolicy = serde_json::from_str(future_policy).unwrap();
    assert!(policy.office_chroma_444);
    assert!(!policy.game);
    assert_eq!(policy.max_mbps, Some(80));
}

#[test]
fn recovery_trigger_is_optional_and_tolerates_new_causes() {
    use deskpane_protocol::messages::{HostWindow, RecoveryCause, RecoveryTrigger};
    let old = serde_json::to_value(HostWindow::default()).unwrap();
    assert!(old.get("recovery_trigger").is_none());
    assert!(old.get("delta_spike").is_none());
    let mut window: HostWindow = serde_json::from_value(old).unwrap();
    window.delta_spike = Some(deskpane_protocol::messages::DeltaSpike {
        seq: 949, bytes: 2_377_094, count: 1, cuts: 1, preflight_cut: true,
        capture_gap_us: Some(-5), ..Default::default()
    });
    window.recovery_trigger = Some(RecoveryTrigger {
        cause: RecoveryCause::OversizeDelta,
        epoch: 54,
        seq: 949,
        bytes: 2_377_094,
        limit: 1_048_560,
        target_bps: 160_000_000,
        in_flight_bytes: 0,
        delta_window_bytes: Some(1_040_000),
        additional: 0,
    });
    let mut json = serde_json::to_value(window).unwrap();
    assert_eq!(json["recovery_trigger"]["cause"], "oversize_delta");
    assert_eq!(serde_json::from_value::<HostWindow>(json.clone()).unwrap(), window);
    json["recovery_trigger"]["cause"] = "future".into();
    let future: HostWindow = serde_json::from_value(json).unwrap();
    assert_eq!(future.recovery_trigger.unwrap().cause, RecoveryCause::Other);
}

#[test]
fn file_transfer_and_file_clipboard_protocol_roundtrip_limits_and_backcompat() {
    use deskpane_protocol::{
        encode_file_chunk_bytes, validate_relative_transfer_path, Capabilities, ConflictDecision,
        ConflictPolicy, ConflictResolution, FileClipboardAck, FileClipboardFetch,
        FileClipboardItem, FileClipboardUpdate, FileTransferAccept, FileTransferAck,
        FileTransferCancel, FileTransferChunk, FileTransferComplete, FileTransferConflictResolve,
        FileTransferDirection, FileTransferEntryPlan, FileTransferListDirRequest,
        FileTransferManifest, FileTransferManifestEntry, FileTransferMkdirRequest,
        FileTransferStart, Hello, MessagePriority, SessionRequest, FILE_TRANSFER_MAX_CHUNK_BYTES,
    };

    // Legacy Capabilities JSON omits new optional flags and decodes cleanly to false.
    let legacy_caps = serde_json::to_string(&Capabilities::default()).unwrap();
    assert!(!legacy_caps.contains("file_transfer"));
    assert!(!legacy_caps.contains("file_clipboard"));
    let parsed_caps: Capabilities = serde_json::from_str(&legacy_caps).unwrap();
    assert!(!parsed_caps.file_transfer && !parsed_caps.file_clipboard);

    // Path validation accepts UTF-8 Chinese paths and rejects traversal / reserved Windows names.
    assert!(validate_relative_transfer_path("测试目录/中文报告 (最终版).pdf").is_ok());
    for bad in [
        "",
        "../secret.txt",
        "a/../../b",
        "/abs/path",
        r"win\backslash.txt",
        "C:/Windows/win.ini",
        "dir/CON.txt",
        "dir/NUL",
        "dir/trailing.",
        "dir/trailing ",
    ] {
        assert!(validate_relative_transfer_path(bad).is_err(), "{bad:?}");
    }

    let valid_sha = "a".repeat(64);
    let max_chunk = WireMessage::v1(MessageBody::FileTransferChunk(FileTransferChunk {
        transfer_id: "tx-1".into(),
        entry_id: 1,
        offset: 0,
        data_b64: encode_file_chunk_bytes(&vec![0x5Au8; FILE_TRANSFER_MAX_CHUNK_BYTES]),
        chunk_sha256: valid_sha.clone(),
        eof: true,
        file_sha256: Some(valid_sha.clone()),
    }));
    assert_eq!(
        decode_frame(&encode_frame(&max_chunk).unwrap()).unwrap(),
        max_chunk
    );

    // Over-sized chunk (> 48 KiB) is rejected by validation before encoding.
    let oversized_chunk = WireMessage::v1(MessageBody::FileTransferChunk(FileTransferChunk {
        transfer_id: "tx-1".into(),
        entry_id: 1,
        offset: 0,
        data_b64: encode_file_chunk_bytes(&vec![0x5Au8; FILE_TRANSFER_MAX_CHUNK_BYTES + 1]),
        chunk_sha256: valid_sha.clone(),
        eof: false,
        file_sha256: None,
    }));
    assert!(oversized_chunk.validate().is_err());

    // Roundtrip all core file transfer & file clipboard messages.
    let messages = vec![
        WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac-1".into(),
            client_name: "Mac".into(),
            auth_token: "tok".into(),
            capabilities: Capabilities {
                file_transfer: true,
                file_clipboard: true,
                ..Default::default()
            },
            session: Some(SessionRequest::FileTransfer {
                root_hint: Some("/downloads".into()),
            }),
        })),
        WireMessage::v1(MessageBody::FileTransferListDir(
            FileTransferListDirRequest {
                request_id: "r1".into(),
                path: Some("测试目录".into()),
            },
        )),
        WireMessage::v1(MessageBody::FileTransferMkdir(FileTransferMkdirRequest {
            request_id: "r2".into(),
            parent_dir: "/tmp".into(),
            name: "新建文件夹".into(),
        })),
        WireMessage::v1(MessageBody::FileTransferStart(FileTransferStart {
            transfer_id: "tx-1".into(),
            direction: FileTransferDirection::Upload,
            source_path: String::new(),
            dest_dir: "/tmp".into(),
            conflict_policy: ConflictPolicy::Ask,
            resume_token: Some("res-1".into()),
            entries: vec![FileTransferManifestEntry {
                entry_id: 1,
                relative_path: "测试目录/文档.txt".into(),
                is_dir: false,
                size_bytes: 123,
                modified_unix_ms: Some(1_700_000_000_000),
                sha256: Some(valid_sha.clone()),
            }],
        })),
        WireMessage::v1(MessageBody::FileTransferManifest(FileTransferManifest {
            transfer_id: "tx-2".into(),
            entries: vec![FileTransferManifestEntry {
                entry_id: 1,
                relative_path: "数据.bin".into(),
                is_dir: false,
                size_bytes: 4096,
                modified_unix_ms: None,
                sha256: None,
            }],
            total_bytes: 4096,
        })),
        WireMessage::v1(MessageBody::FileTransferAccept(FileTransferAccept {
            transfer_id: "tx-1".into(),
            accepted: true,
            resolved_entries: vec![FileTransferEntryPlan {
                entry_id: 1,
                action: ConflictResolution::Resume,
                resolved_relative_path: "测试目录/文档.txt".into(),
                resume_offset: 1024,
                resume_prefix_sha256: Some(valid_sha.clone()),
            }],
            error_code: None,
            error_message: None,
        })),
        WireMessage::v1(MessageBody::FileTransferConflictResolve(
            FileTransferConflictResolve {
                transfer_id: "tx-1".into(),
                entry_id: 1,
                decision: ConflictDecision::KeepBoth,
                apply_to_all: false,
            },
        )),
        WireMessage::v1(MessageBody::FileTransferAck(FileTransferAck {
            transfer_id: "tx-1".into(),
            entry_id: 1,
            acked_offset: 123,
            completed: true,
            verified_sha256: Some(valid_sha.clone()),
            error_code: None,
            error_message: None,
        })),
        WireMessage::v1(MessageBody::FileTransferCancel(FileTransferCancel {
            transfer_id: "tx-1".into(),
            reason: "user_cancelled".into(),
        })),
        WireMessage::v1(MessageBody::FileTransferComplete(FileTransferComplete {
            transfer_id: "tx-1".into(),
            success: true,
            transferred_files: 1,
            skipped_files: 0,
            total_bytes: 123,
            error_message: None,
        })),
        WireMessage::v1(MessageBody::FileClipboardUpdate(FileClipboardUpdate {
            update_id: "u-1".into(),
            source_device_id: "mac-1".into(),
            host_seq: Some(1),
            items: vec![FileClipboardItem {
                item_id: 1,
                name: "演示文稿.pptx".into(),
                is_dir: false,
                size_bytes: 8192,
            }],
            total_bytes: 8192,
        })),
        WireMessage::v1(MessageBody::FileClipboardAck(FileClipboardAck {
            update_id: "u-1".into(),
            host_seq: 1,
            applied: true,
            reason: None,
        })),
        WireMessage::v1(MessageBody::FileClipboardFetch(FileClipboardFetch {
            update_id: "u-1".into(),
            transfer_id: "tx-clip".into(),
            dest_dir: "/tmp".into(),
            conflict_policy: ConflictPolicy::KeepBoth,
        })),
    ];
    for msg in messages {
        let wire = encode_frame(&msg).unwrap();
        assert_eq!(decode_frame(&wire).unwrap(), msg);
    }

    // Priority hierarchy: Control (including Cancel) > Input > Clipboard > FileTransfer.
    let cancel_msg = WireMessage::v1(MessageBody::FileTransferCancel(FileTransferCancel {
        transfer_id: "tx-1".into(),
        reason: "stop".into(),
    }));
    assert_eq!(
        MessagePriority::for_message(&cancel_msg),
        MessagePriority::Control
    );
    assert_eq!(
        MessagePriority::for_message(&max_chunk),
        MessagePriority::FileTransfer
    );

    let mut q = PrioritizedOutboundQueue::new(16);
    q.push(max_chunk.clone());
    q.push(WireMessage::v1(MessageBody::ClipboardUpdate(
        ClipboardUpdate {
            update_id: "c1".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "hi".into(),
        },
    )));
    q.push(WireMessage::v1(MessageBody::InputEvent(
        InputEventMessage::display(
            1,
            InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
        ),
    )));
    q.push(cancel_msg.clone());

    assert!(matches!(q.pop().unwrap().body, MessageBody::FileTransferCancel(_)));
    assert!(matches!(q.pop().unwrap().body, MessageBody::InputEvent(_)));
    assert!(matches!(q.pop().unwrap().body, MessageBody::ClipboardUpdate(_)));
    assert!(matches!(q.pop().unwrap().body, MessageBody::FileTransferChunk(_)));
}

#[test]
fn clipboard_image_messages_are_small_optional_and_bounded() {
    use deskpane_protocol::*;
    // Older peers neither send nor see the capability.
    let old = serde_json::to_value(Capabilities::default()).unwrap();
    assert!(old.get("clipboard_image").is_none());
    assert!(!serde_json::from_value::<Capabilities>(old).unwrap().clipboard_image);

    let offer = ClipboardImageOffer {
        update_id: "image-1".into(),
        source_device_id: "mac".into(),
        host_seq: None,
        width: 7680,
        height: 4320,
        size_bytes: CLIPBOARD_IMAGE_MAX_BYTES,
        sha256: "ab".repeat(32),
    };
    let ack = ClipboardImageAck {
        update_id: "image-1".into(),
        host_seq: 4,
        stage: ClipboardImageStage::Rejected,
        reason: Some("superseded".into()),
    };
    for body in [
        MessageBody::ClipboardImageState { revision: 3, enabled: true },
        MessageBody::ClipboardImageOffer(offer.clone()),
        MessageBody::ClipboardImageAck(ack),
    ] {
        let msg = WireMessage::v1(body);
        assert_eq!(MessagePriority::for_message(&msg), MessagePriority::Clipboard);
        let frame = encode_frame(&msg).unwrap();
        assert!(frame.len() < 1024);
        assert_eq!(decode_frame(&frame).unwrap(), msg);
    }

    let refuse = |change: fn(&mut ClipboardImageOffer)| {
        let mut bad = offer.clone();
        change(&mut bad);
        assert!(encode_frame(&WireMessage::v1(MessageBody::ClipboardImageOffer(bad))).is_err());
    };
    refuse(|o| o.size_bytes = 0);
    refuse(|o| o.size_bytes += 1);
    refuse(|o| o.width = 0);
    refuse(|o| o.height += 1);
    refuse(|o| (o.width, o.height) = (CLIPBOARD_IMAGE_MAX_SIDE + 1, 1));
    refuse(|o| (o.width, o.height) = (u32::MAX, u32::MAX));
    refuse(|o| o.sha256 = "short".into());
    refuse(|o| o.update_id.clear());
    refuse(|o| o.update_id = "x".repeat(200));

    let session = SessionRequest::ClipboardImage {
        update_id: "image-1".into(),
        direction: ClipboardImageDirection::Upload,
    };
    assert_eq!(
        serde_json::to_value(&session).unwrap(),
        serde_json::json!({ "kind": "clipboard_image", "update_id": "image-1", "direction": "upload" })
    );
}

#[test]
fn a_queue_without_input_makes_room_as_before() {
    use deskpane_protocol::FileTransferCancel;
    // A Host sends no input and no device toggle through this queue.
    let ping = |seq| WireMessage::v1(MessageBody::Ping(Ping { seq, sent_at_ms: 0 }));
    let text = |id: &str| {
        WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: id.into(),
            source_device_id: "host".into(),
            host_seq: Some(1),
            text: "synthetic".into(),
        }))
    };
    let file = |id: &str| {
        WireMessage::v1(MessageBody::FileTransferAck(deskpane_protocol::FileTransferAck {
            transfer_id: id.into(),
            entry_id: 0,
            acked_offset: 0,
            completed: false,
            verified_sha256: None,
            error_code: None,
            error_message: None,
        }))
    };
    let mut q = PrioritizedOutboundQueue::new(4);
    for msg in [file("f1"), text("t1"), text("t2"), ping(1)] {
        assert!(q.push(msg));
    }
    assert!(!q.push(file("f2")), "a file never makes room for itself");
    assert!(q.push(ping(2)), "files go first");
    assert!(q.push(text("t3")), "then the oldest copy");
    assert!(q.push(ping(3)));
    assert!(q.push(ping(4)));
    assert!(!q.push(text("t4")) && !q.push(ping(5)));
    let cancel = WireMessage::v1(MessageBody::FileTransferCancel(FileTransferCancel {
        transfer_id: "f1".into(),
        reason: "stop".into(),
    }));
    assert!(!q.push(cancel));
    assert_eq!(q.dropped_count(), 8);
    for seq in 1..=4 {
        assert_eq!(q.pop(), Some(ping(seq)));
    }
    assert_eq!(q.pop(), None);
}

#[test]
fn text_control_epoch_is_optional_on_v1_frames() {
    #[derive(Deserialize)]
    struct OldControl {
        active: bool,
        reason: String,
    }
    #[derive(Deserialize)]
    struct OldCapabilities {
        clipboard_text: bool,
    }
    for epoch in [None, Some(0), Some(1), Some(u64::MAX)] {
        let caps = deskpane_protocol::Capabilities { text_control_epoch: epoch, ..Default::default() };
        let value = serde_json::to_value(&caps).unwrap();
        assert_eq!(value.get("text_control_epoch").is_some(), epoch.is_some());
        assert!(serde_json::from_value::<OldCapabilities>(value.clone()).unwrap().clipboard_text);
        assert_eq!(serde_json::from_value::<deskpane_protocol::Capabilities>(value).unwrap(), caps);
        let msg = WireMessage::v1(MessageBody::ControlState(deskpane_protocol::ControlState {
            active: epoch != Some(0), reason: "fixture".into(), text_control_epoch: epoch,
        }));
        let frame = encode_frame(&msg).unwrap();
        assert_eq!(decode_frame(&frame).unwrap(), msg);
        let value: serde_json::Value = serde_json::from_slice(&frame[4..]).unwrap();
        let payload = &value["payload"];
        assert_eq!(payload.get("text_control_epoch").is_some(), epoch.is_some());
        let old: OldControl = serde_json::from_value(payload.clone()).unwrap();
        assert_eq!(old.active, epoch != Some(0));
        assert_eq!(old.reason, "fixture");
    }
}

#[test]
fn host_window_source_updates_are_optional_and_distinct_from_capture() {
    use deskpane_protocol::messages::HostWindow;
    let old = HostWindow { captured: 30, sent: 29, duration_ms: 1000, ..Default::default() };
    let json = serde_json::to_value(old).unwrap();
    assert!(json.get("source_updates").is_none());
    assert_eq!(serde_json::from_value::<HostWindow>(json).unwrap(), old);
    for count in [0, 120] {
        let new = HostWindow { source_updates: Some(count), ..old };
        let json = serde_json::to_value(new).unwrap();
        assert_eq!(json["source_updates"], count);
        #[derive(serde::Deserialize)]
        struct LegacyCounters {
            captured: u32,
            sent: u32,
        }
        let legacy: LegacyCounters = serde_json::from_value(json.clone()).unwrap();
        assert_eq!((legacy.captured, legacy.sent), (30, 29));
        assert_eq!(serde_json::from_value::<HostWindow>(json).unwrap(), new);
    }
}

#[test]
fn remote_app_protocol_roundtrip_validation_and_backward_compat() {
    use deskpane_protocol::{
        map_normalized_to_window_virtual_desktop, AppCatalogWelcome, Capabilities, Hello,
        RemoteAppAudioIsolation, RemoteAppEntry, RemoteAppFocus, RemoteAppLifecycleState,
        RemoteAppQuit, RemoteAppResize, RemoteAppStateUpdate, RemoteAppTarget, RemoteAppWelcome,
        RemoteWindowInfo, RemoteWindowRect, SessionRequest, Welcome,
    };

    // Default capabilities omit remote_apps and remote_app_audio for legacy compatibility.
    let default_caps = serde_json::to_value(Capabilities::default()).unwrap();
    assert!(default_caps.get("remote_apps").is_none());
    assert!(default_caps.get("remote_app_audio").is_none());

    // Valid opaque IDs pass; arbitrary paths / commands / shell injection are rejected at wire validation.
    let valid_launch = WireMessage::v1(MessageBody::Hello(Hello {
        client_id: "mac-1".into(),
        client_name: "Mac".into(),
        auth_token: "tok".into(),
        capabilities: Capabilities {
            remote_apps: true,
            remote_app_audio: true,
            video_stream: true,
            audio_stream: true,
            ..Default::default()
        },
        session: Some(SessionRequest::RemoteApp {
            target: RemoteAppTarget::Launch {
                app_id: "app:notepad_01ab".into(),
            },
            stream_id: Some(7),
        }),
    }));
    let encoded = encode_frame(&valid_launch).unwrap();
    assert_eq!(decode_frame(&encoded).unwrap(), valid_launch);

    for bad_id in [
        "",
        "C:\\Windows\\System32\\cmd.exe",
        "/bin/sh -c id",
        "../evil",
        "notepad.exe /A",
        "app;calc",
    ] {
        let bad = WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac-1".into(),
            client_name: "Mac".into(),
            auth_token: "tok".into(),
            capabilities: Capabilities::default(),
            session: Some(SessionRequest::RemoteApp {
                target: RemoteAppTarget::Launch {
                    app_id: bad_id.into(),
                },
                stream_id: Some(1),
            }),
        }));
        assert!(
            matches!(encode_frame(&bad), Err(FrameError::Validation(_))),
            "disallowed app_id must fail validation: {bad_id:?}"
        );
    }

    // Stream ID 0 (display) and 65535 (broadcast) are rejected for single-app sessions.
    for bad_stream in [0u16, u16::MAX] {
        let bad_resize = WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
            stream_id: bad_stream,
            width: 1280,
            height: 720,
        }));
        assert!(matches!(
            encode_frame(&bad_resize),
            Err(FrameError::Validation(_))
        ));
    }

    // Welcome with remote_app / app_catalog roundtrips and omits optional fields when None.
    let win = RemoteWindowInfo {
        window_id: "win:00010a20:4242:99".into(),
        hwnd: 0x00010a20,
        pid: 4242,
        app_id: Some("app:notepad_01ab".into()),
        app_name: "Notepad".into(),
        title: "notes.txt - Notepad".into(),
        x: -1200,
        y: 120,
        width: 960,
        height: 640,
        dpi_scale: 1.5,
        minimized: false,
        elevated: false,
        protected: false,
        attachable: true,
        unavailable_reason: None,
        composite_rect: Some(RemoteWindowRect {
            x: -1200,
            y: 120,
            width: 1040,
            height: 700,
        }),
    };
    let catalog_welcome = Welcome {
        route_ticket: None,
        session_id: "cat-1".into(),
        host_id: "host-1".into(),
        host_name: "WinHost".into(),
        capabilities: Capabilities {
            remote_apps: true,
            ..Default::default()
        },
        heartbeat_interval_ms: 2000,
        heartbeat_timeout_ms: 6000,
        control_enabled: true,
        clipboard_enabled: false,
        selected_display: None,
        displays: vec![],
        terminal: None,
        file_transfer: None,
        app_catalog: Some(Box::new(AppCatalogWelcome {
            session_id: "cat-1".into(),
            apps: vec![RemoteAppEntry {
                app_id: "app:notepad_01ab".into(),
                name: "Notepad".into(),
                publisher: Some("Microsoft".into()),
                category: Some("Accessories".into()),
                launchable: true,
            }],
            windows: vec![win.clone()],
        })),
        remote_app: None,
        physical_interfaces: None,
    };
    let msg = WireMessage::v1(MessageBody::Welcome(catalog_welcome));
    let raw = encode_frame(&msg).unwrap();
    assert_eq!(decode_frame(&raw).unwrap(), msg);

    for body in [
        MessageBody::ListRemoteApps,
        MessageBody::RemoteAppFocus(RemoteAppFocus {
            stream_id: 3,
            restore: true,
        }),
        MessageBody::RemoteAppResize(RemoteAppResize {
            stream_id: 3,
            width: 1024,
            height: 768,
        }),
        MessageBody::RemoteAppQuit(RemoteAppQuit {
            stream_id: 3,
            confirm: true,
        }),
        MessageBody::RemoteAppTakeover,
        MessageBody::RemoteAppState(RemoteAppStateUpdate {
            stream_id: 3,
            state: RemoteAppLifecycleState::Active,
            window: Some(win.clone()),
            audio_isolation: RemoteAppAudioIsolation::Unavailable {
                reason: "deskpane:app_audio_shared_process".into(),
            },
            read_only: false,
            focused: true,
            reason: None,
        }),
    ] {
        let m = WireMessage::v1(body);
        assert_eq!(
            deskpane_protocol::MessagePriority::for_message(&m),
            deskpane_protocol::MessagePriority::Control
        );
        let framed = encode_frame(&m).unwrap();
        assert_eq!(decode_frame(&framed).unwrap(), m);
    }

    // RemoteAppWelcome roundtrip.
    let app_welcome = RemoteAppWelcome {
        session_id: "app-s1".into(),
        stream_id: 3,
        window: win.clone(),
        audio_isolation: RemoteAppAudioIsolation::Available { pid: 4242 },
        disabled_features: vec!["deskpane:app_disabled_clipboard".into()],
        read_only: false,
    };
    let val = serde_json::to_value(&app_welcome).unwrap();
    assert_eq!(
        serde_json::from_value::<RemoteAppWelcome>(val).unwrap(),
        app_welcome
    );

    // Coordinate mapping strictly clamps inside the bound window across negative multi-monitor coordinates.
    let displays = vec![
        DisplayInfo {
            id: "LEFT".into(),
            name: "Left".into(),
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: 1.5,
            is_primary: false,
        },
        DisplayInfo {
            id: "MAIN".into(),
            name: "Main".into(),
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            dpi_scale: 1.0,
            is_primary: true,
        },
    ];
    let rect = win.effective_rect();
    let tl = map_normalized_to_window_virtual_desktop(0.0, 0.0, rect, &displays).unwrap();
    assert_eq!((tl.desktop_x, tl.desktop_y), (-1200, 120));
    let br = map_normalized_to_window_virtual_desktop(2.0, 2.0, rect, &displays).unwrap();
    assert_eq!(
        (br.desktop_x, br.desktop_y),
        (rect.x + rect.width as i32 - 1, rect.y + rect.height as i32 - 1)
    );
}

#[test]
fn a_snapshot_is_only_a_blurred_field_and_its_request_is_unknown_to_older_hosts() {
    use deskpane_protocol::{DesktopSnapshot, FrostedPreview, SessionRequest};
    let request = serde_json::to_value(SessionRequest::Snapshot).unwrap();
    assert_eq!(request, serde_json::json!({ "kind": "snapshot" }));
    // Older Hosts have no such variant. Any unknown kind fails to parse, so
    // they never fall back to a desktop session.
    assert!(serde_json::from_str::<SessionRequest>(r#"{"kind":"future"}"#).is_err());

    let preview = FrostedPreview::from_bgra(128, 80, 512, &[90; 128 * 80 * 4]).unwrap();
    let message = WireMessage::v1(MessageBody::DesktopSnapshot(DesktopSnapshot {
        preview,
        image: None,
    }));
    let json = serde_json::to_string(&message).unwrap();
    assert!(json.len() < 500 && json.contains(&preview.encode()));
    assert!(!json.contains("\"image\""), "legacy snapshots omit image field");
    assert_eq!(serde_json::from_str::<WireMessage>(&json).unwrap(), message);
    // A picture file or an unknown format is no answer at all.
    for other in ["/9j/4AAQSkZJRg==", &preview.encode().replace("frost1:", "frost2:")] {
        let json = json.replace(&preview.encode(), other);
        assert!(serde_json::from_str::<WireMessage>(&json).is_err());
    }
}

#[test]
fn preview_image_and_remote_app_snapshots_are_backward_compatible_and_bounded() {
    use deskpane_protocol::{
        Capabilities, DesktopSnapshot, FrostedPreview, PreviewImage, RemoteAppSnapshot,
        RemoteAppSnapshotRequest, REMOTE_APP_MAX_SNAPSHOT_WINDOWS,
        REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES,
    };

    // Older peers omit desktop_preview_image and remote_app_snapshots.
    let legacy_caps: Capabilities = serde_json::from_value(serde_json::json!({
        "keyboard": true,
        "mouse_absolute": true,
        "mouse_relative": false,
        "clipboard_text": true
    }))
    .unwrap();
    assert!(!legacy_caps.desktop_preview_image);
    assert!(!legacy_caps.remote_app_snapshots);

    // Older DesktopSnapshot JSON without `image` still parses cleanly.
    let preview = FrostedPreview::from_bgra(128, 80, 512, &[90; 128 * 80 * 4]).unwrap();
    let legacy_snap: WireMessage = serde_json::from_value(serde_json::json!({
        "version": 1,
        "type": "desktop_snapshot",
        "payload": { "preview": preview.encode() }
    }))
    .unwrap();
    assert_eq!(
        legacy_snap.body,
        MessageBody::DesktopSnapshot(DesktopSnapshot {
            preview,
            image: None,
        })
    );

    // Valid PNG header + bounded dimensions round-trip cleanly.
    let fake_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    let image = PreviewImage::from_png_bytes(280, 180, fake_png).unwrap();
    let desktop_with_image = WireMessage::v1(MessageBody::DesktopSnapshot(DesktopSnapshot {
        preview,
        image: Some(image.clone()),
    }));
    let encoded = encode_frame(&desktop_with_image).unwrap();
    assert_eq!(decode_frame(&encoded).unwrap(), desktop_with_image);

    // Non-PNG bytes or oversized dimensions are rejected.
    assert!(PreviewImage::from_png_bytes(280, 180, b"\xff\xd8\xff\xe0jpeg").is_err());
    assert!(PreviewImage::from_png_bytes(481, 300, fake_png).is_err());
    assert!(PreviewImage::from_png_bytes(31, 180, fake_png).is_err());

    // Remote app snapshot request enforces window count and opaque ID validation.
    let valid_req = WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
        RemoteAppSnapshotRequest {
            window_ids: (0..REMOTE_APP_MAX_SNAPSHOT_WINDOWS)
                .map(|i| format!("win:000010{i:02}:4100:1"))
                .collect(),
        },
    ));
    assert!(valid_req.validate().is_ok());

    let too_many = WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
        RemoteAppSnapshotRequest {
            window_ids: (0..=REMOTE_APP_MAX_SNAPSHOT_WINDOWS)
                .map(|i| format!("win:000010{i:02}:4100:1"))
                .collect(),
        },
    ));
    assert!(too_many.validate().is_err());

    let bad_id = WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
        RemoteAppSnapshotRequest {
            window_ids: vec!["../escape".into()],
        },
    ));
    assert!(bad_id.validate().is_err());

    // Remote app snapshot enforces tighter dimensions & PNG byte limit than desktop preview.
    let ok_app_snap = WireMessage::v1(MessageBody::RemoteAppSnapshot(RemoteAppSnapshot {
        window_id: "win:00001000:4100:1".into(),
        image: Some(image),
    }));
    assert!(ok_app_snap.validate().is_ok());

    let too_wide_app_snap = WireMessage::v1(MessageBody::RemoteAppSnapshot(RemoteAppSnapshot {
        window_id: "win:00001000:4100:1".into(),
        image: Some(PreviewImage::from_png_bytes(480, 300, fake_png).unwrap()),
    }));
    assert!(too_wide_app_snap.validate().is_err());

    let mut huge_png = fake_png.to_vec();
    huge_png.resize(REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES + 1, 0);
    let too_big_app_snap = WireMessage::v1(MessageBody::RemoteAppSnapshot(RemoteAppSnapshot {
        window_id: "win:00001000:4100:1".into(),
        image: Some(PreviewImage::from_png_bytes(280, 180, &huge_png).unwrap()),
    }));
    assert!(too_big_app_snap.validate().is_err());
}

#[test]
fn window_epoch_round_trips_with_legacy_video_status_readers() {
    use deskpane_protocol::VideoStreamState;
    #[derive(serde::Deserialize, serde::Serialize)]
    struct LegacyRunning {
        stream_id: u16,
        state: VideoStreamState,
        width: u32,
        height: u32,
    }
    let legacy = serde_json::json!({
        "version": 1, "type": "video_stream_status",
        "payload": {"stream_id": 52, "state": "running", "width": 960, "height": 640}
    });
    let mut current: WireMessage = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(&current).unwrap(), legacy);
    let MessageBody::VideoStreamStatus(status) = &mut current.body else { panic!() };
    assert_eq!(status.window_epoch, None);
    status.window_epoch = Some(42);
    let mut encoded = serde_json::to_value(&current).unwrap();
    assert_eq!(encoded["payload"]["window_epoch"], 42);
    assert_eq!(serde_json::from_value::<WireMessage>(encoded.clone()).unwrap(), current);

    // Read a new payload with the pre-epoch shape and send it back.
    let old: LegacyRunning = serde_json::from_value(encoded["payload"].take()).unwrap();
    encoded["payload"] = serde_json::to_value(old).unwrap();
    let received: WireMessage = serde_json::from_value(encoded).unwrap();
    assert_eq!(serde_json::to_value(received).unwrap(), legacy);
}
