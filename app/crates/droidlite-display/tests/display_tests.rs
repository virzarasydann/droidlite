use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use droidlite_display::{
    build_default_decoder_chain, build_scrcpy_launch_args, enable_accel_button_rect,
    encode_control_message, encode_scrcpy_v2_control, find_ffmpeg_binary, hit_test_action_button,
    hit_test_enable_accel_button, hit_test_toolbar, hit_test_update_banner, map_pointer_to_guest,
    parse_raw_screencap, parse_scrcpy_video_header, render::render_ui_frame, render::Canvas,
    should_redraw_frame, toolbar_button_event, toolbar_button_release_event, validate_dropped_apk,
    viewer::action_button_rect, ControlMessage, DecoderChain, DisplayConfig, DisplayError,
    H264Decoder, ScrcpyStreamHandle, SetupPhase, StreamState, ToolbarButton, TouchAction,
    UpdateBannerAction, UpdateNotification, VideoFrame, ViewerEvent, ViewerStatusInfo,
};

struct FailingHardwareDecoder;

impl H264Decoder for FailingHardwareDecoder {
    fn name(&self) -> &'static str {
        "hardware-vaapi"
    }

    fn decode(&mut self, _nal: &[u8]) -> Result<Option<VideoFrame>, DisplayError> {
        Err(DisplayError::DecoderFailed("no hardware decoder".to_string()))
    }
}

struct OkSoftwareDecoder;

impl H264Decoder for OkSoftwareDecoder {
    fn name(&self) -> &'static str {
        "software-fallback"
    }

    fn decode(&mut self, _nal: &[u8]) -> Result<Option<VideoFrame>, DisplayError> {
        Ok(Some(VideoFrame {
            width: 2,
            height: 2,
            rgba: vec![0; 16],
        }))
    }
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("droidlite-display-{label}-{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn scrcpy_launch_args_bound_resolution_and_bitrate_for_cpu_safety() {
    let cfg = DisplayConfig::default();
    let args = build_scrcpy_launch_args(&cfg);
    assert!(args.iter().any(|a| a.starts_with("video_bit_rate=")));
    assert!(args.iter().any(|a| a == "max_size=1280"));
    assert!(args.iter().any(|a| a == "max_fps=30"));
    assert!(args.iter().any(|a| a == "tunnel_forward=true"));
    assert!(args.iter().any(|a| a == "audio=false"));
}

#[test]
fn parse_scrcpy_video_header_reads_codec_and_dimensions() {
    let mut header = Vec::new();
    header.extend_from_slice(&0x68323634u32.to_be_bytes());
    header.extend_from_slice(&720u32.to_be_bytes());
    header.extend_from_slice(&1280u32.to_be_bytes());
    let parsed = parse_scrcpy_video_header(&header).unwrap();
    assert_eq!(parsed.codec_id, 0x68323634);
    assert_eq!(parsed.width, 720);
    assert_eq!(parsed.height, 1280);

    assert!(matches!(
        parse_scrcpy_video_header(&[0; 8]),
        Err(DisplayError::InvalidHeader(_))
    ));
}

#[test]
fn encode_control_message_encodes_all_variants() {
    let touch = encode_control_message(&ControlMessage::Touch {
        action: TouchAction::Down,
        x: 100,
        y: 200,
        width: 720,
        height: 1280,
    });
    assert_eq!(touch[0], 0);
    assert_eq!(touch[1], 0);

    let back = encode_control_message(&ControlMessage::Keycode {
        keycode: 4,
        down: true,
    });
    assert_eq!(back[0], 1);
    assert_eq!(u32::from_be_bytes([back[2], back[3], back[4], back[5]]), 4);

    let home = encode_control_message(&ControlMessage::Keycode {
        keycode: 3,
        down: true,
    });
    assert_eq!(u32::from_be_bytes([home[2], home[3], home[4], home[5]]), 3);

    let recents = encode_control_message(&ControlMessage::Keycode {
        keycode: 187,
        down: true,
    });
    assert_eq!(u32::from_be_bytes([recents[2], recents[3], recents[4], recents[5]]), 187);

    let scroll = encode_control_message(&ControlMessage::Scroll {
        x: 50,
        y: 60,
        width: 720,
        height: 1280,
        dx: 0,
        dy: -1,
    });
    assert_eq!(scroll[0], 2);

    let text = "halo 世界";
    let clip = encode_control_message(&ControlMessage::SetClipboard {
        text: text.to_string(),
        paste: true,
    });
    assert_eq!(clip[0], 3);
    assert_eq!(clip[1], 1);
    let len = u32::from_be_bytes([clip[2], clip[3], clip[4], clip[5]]) as usize;
    assert_eq!(len, text.len());
    assert_eq!(&clip[6..], text.as_bytes());

    let rotate = encode_control_message(&ControlMessage::Rotate);
    assert_eq!(rotate, vec![4]);
}

#[test]
fn decoder_chain_falls_back_to_software_when_hardware_fails() {
    let mut chain = DecoderChain::new(vec![
        Box::new(FailingHardwareDecoder),
        Box::new(OkSoftwareDecoder),
    ])
    .unwrap();
    let frame = chain.decode(&[0, 0, 0, 1]).unwrap();
    assert!(frame.is_some());
    assert_eq!(chain.active_name(), "software-fallback");
}

#[test]
fn validate_dropped_apk_accepts_apk_case_insensitive_and_rejects_non_apk_or_dir() {
    let dir = unique_temp_dir("apk-drop");
    assert!(validate_dropped_apk(Path::new("app.apk")).is_ok());
    assert!(validate_dropped_apk(Path::new("App Spasi 日本語.APK")).is_ok());
    assert!(matches!(
        validate_dropped_apk(Path::new("notes.txt")),
        Err(DisplayError::InvalidApk(_))
    ));
    assert!(matches!(
        validate_dropped_apk(&dir),
        Err(DisplayError::InvalidApk(_))
    ));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn map_pointer_to_guest_handles_letterbox_portrait_and_landscape() {
    // Portrait guest (720x1280) inside wide window (800x648 -> video area 800x600)
    assert_eq!(map_pointer_to_guest((10.0, 300.0), (800, 648), (720, 1280)), None);
    assert_eq!(
        map_pointer_to_guest((400.0, 300.0), (800, 648), (720, 1280)),
        Some((360, 640))
    );
    // Landscape guest (1280x720) inside tall window (400x848 -> video area 400x800)
    assert_eq!(map_pointer_to_guest((200.0, 10.0), (400, 848), (1280, 720)), None);
    assert_eq!(
        map_pointer_to_guest((200.0, 400.0), (400, 848), (1280, 720)),
        Some((640, 360))
    );
}

#[test]
fn toolbar_hit_test_maps_back_home_recents_and_rotate() {
    let win = (400, 800);
    let y = 780.0;
    assert_eq!(hit_test_toolbar((50.0, y), win), Some(ToolbarButton::Back));
    assert_eq!(hit_test_toolbar((150.0, y), win), Some(ToolbarButton::Home));
    assert_eq!(hit_test_toolbar((250.0, y), win), Some(ToolbarButton::Recents));
    assert_eq!(hit_test_toolbar((350.0, y), win), Some(ToolbarButton::Rotate));
    assert_eq!(hit_test_toolbar((200.0, 100.0), win), None);

    assert_eq!(
        toolbar_button_event(ToolbarButton::Back),
        ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 4,
            down: true
        })
    );
    assert_eq!(
        toolbar_button_event(ToolbarButton::Home),
        ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 3,
            down: true
        })
    );
    assert_eq!(
        toolbar_button_event(ToolbarButton::Recents),
        ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 187,
            down: true
        })
    );
    assert_eq!(
        toolbar_button_event(ToolbarButton::Rotate),
        ViewerEvent::Control(ControlMessage::Rotate)
    );
}

#[test]
fn flutter_smooth_display_config_caps_guest_software_encoder_load() {
    let cfg = DisplayConfig::for_flutter_smooth(
        "emulator-5554".to_string(),
        27183,
        PathBuf::from("scrcpy-server.jar"),
    );
    assert_eq!(cfg.max_size, 720);
    assert_eq!(cfg.bit_rate, 1_500_000);
    assert_eq!(cfg.max_fps, 24);
}

#[test]
fn toolbar_button_release_event_emits_key_up_for_nav_keys_only() {
    assert_eq!(
        toolbar_button_release_event(ToolbarButton::Back),
        Some(ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 4,
            down: false,
        }))
    );
    assert_eq!(
        toolbar_button_release_event(ToolbarButton::Home),
        Some(ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 3,
            down: false,
        }))
    );
    assert_eq!(
        toolbar_button_release_event(ToolbarButton::Recents),
        Some(ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 187,
            down: false,
        }))
    );
    assert_eq!(toolbar_button_release_event(ToolbarButton::Rotate), None);
}

#[test]
fn should_redraw_frame_skips_idle_live_frames_and_redraws_on_events_or_capture() {
    // Idle live stream: skip redundant 60Hz CPU software canvas rasterization.
    assert!(!should_redraw_frame(false, false, false, true, false));
    // New decoded video frame: redraw immediately.
    assert!(should_redraw_frame(false, false, true, true, false));
    // Local UI interaction / resize / toast / status change: redraw immediately.
    assert!(should_redraw_frame(false, true, false, true, false));
    // Standby dashboard during setup spinner: redraw for spinner animation.
    assert!(should_redraw_frame(false, false, false, false, true));
    // Screenshot capture mode: always redraw until target frame count.
    assert!(should_redraw_frame(true, false, false, true, false));
    // Idle standby dashboard (no spinner, no dirty): skip redundant redraws.
    assert!(!should_redraw_frame(false, false, false, false, false));
}

#[test]
fn viewer_status_info_equality_detects_any_rendered_field_change() {
    let base = ViewerStatusInfo::default();
    let mut accel = base.clone();
    accel.accel_ready = !base.accel_ready;
    assert_ne!(base, accel);

    let mut hint = base.clone();
    hint.setup_hint = "updated hint".to_string();
    assert_ne!(base, hint);

    let mut res = base.clone();
    res.host_resources_label = "4096 MB RAM".to_string();
    assert_ne!(base, res);

    assert_eq!(base, base.clone());
}

#[test]
fn broken_control_socket_clears_is_control_connected_on_send_error() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let keep_video = Arc::new(AtomicBool::new(true));
    let keep_video_srv = Arc::clone(&keep_video);

    let server = thread::spawn(move || {
        let (mut video, _) = listener.accept().unwrap();
        let (ctrl, _) = listener.accept().unwrap();
        // Close the control socket immediately while keeping video open.
        drop(ctrl);

        let _ = video.write_all(&[0u8]);
        let mut dev_name = [0u8; 64];
        dev_name[..9].copy_from_slice(b"DroidLite");
        let _ = video.write_all(&dev_name);
        let mut hdr = [0u8; 12];
        hdr[0..4].copy_from_slice(&0x68323634u32.to_be_bytes());
        hdr[4..8].copy_from_slice(&160u32.to_be_bytes());
        hdr[8..12].copy_from_slice(&120u32.to_be_bytes());
        let _ = video.write_all(&hdr);
        let _ = video.flush();

        let until = Instant::now() + Duration::from_secs(3);
        while keep_video_srv.load(Ordering::Relaxed) && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
    });

    let stream = ScrcpyStreamHandle::connect(
        port,
        Box::new(|w, h| build_default_decoder_chain(w, h)),
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !stream.is_control_connected() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(stream.is_control_connected());

    // First send may hit TCP FIN or buffer; repeat briefly until kernel returns BrokenPipe/ECONNRESET.
    let mut failed = false;
    for _ in 0..50 {
        if stream
            .send_control(&ControlMessage::SetClipboard {
                text: "x".repeat(4096),
                paste: false,
            })
            .is_err()
        {
            failed = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(failed, "expected write to closed control socket to fail");
    assert!(
        !stream.is_control_connected(),
        "is_control_connected must be false after send_raw error"
    );

    keep_video.store(false, Ordering::Relaxed);
    stream.stop();
    let _ = server.join();
}

#[test]
fn scrcpy_v2_control_encoder_matches_wire_format() {
    let key = encode_scrcpy_v2_control(&ControlMessage::Keycode {
        keycode: 4,
        down: true,
    });
    assert_eq!(key.len(), 14);
    assert_eq!(key[0], 0);
    assert_eq!(key[1], 0);
    assert_eq!(u32::from_be_bytes([key[2], key[3], key[4], key[5]]), 4);

    let touch = encode_scrcpy_v2_control(&ControlMessage::Touch {
        action: TouchAction::Down,
        x: 100,
        y: 200,
        width: 720,
        height: 1280,
    });
    assert_eq!(touch.len(), 32);
    assert_eq!(touch[0], 2);
    assert_eq!(touch[1], 0);

    let scroll = encode_scrcpy_v2_control(&ControlMessage::Scroll {
        x: 50,
        y: 60,
        width: 720,
        height: 1280,
        dx: 0,
        dy: -2,
    });
    assert_eq!(scroll.len(), 21);
    assert_eq!(scroll[0], 3);

    let rotate = encode_scrcpy_v2_control(&ControlMessage::Rotate);
    assert_eq!(rotate, vec![11]);
}

#[test]
fn live_h264_scrcpy_stream_decodes_real_frame_and_receives_control_messages() {
    let Some(ffmpeg) = find_ffmpeg_binary() else {
        return;
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    // Synthesize a real H.264 Annex-B mint-green clip with ffmpeg.
    let gen = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=#20c880:s=160x120:r=30:d=0.5",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "1",
            "-f",
            "h264",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg must run");
    assert!(gen.status.success(), "ffmpeg encode failed");
    assert!(!gen.stdout.is_empty(), "empty h264 bitstream");
    let h264_bytes = gen.stdout;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (ctrl_tx, ctrl_rx) = std::sync::mpsc::channel::<Vec<u8>>();

    let server = thread::spawn(move || {
        let (mut video, _) = listener.accept().unwrap();
        let _ = video.set_nodelay(true);
        // Dummy byte + 64-byte device name + 12-byte video header (h264, 160x120)
        video.write_all(&[0u8]).unwrap();
        let mut dev_name = [0u8; 64];
        dev_name[..9].copy_from_slice(b"DroidLite");
        video.write_all(&dev_name).unwrap();
        let mut hdr = [0u8; 12];
        hdr[0..4].copy_from_slice(&0x68323634u32.to_be_bytes());
        hdr[4..8].copy_from_slice(&160u32.to_be_bytes());
        hdr[8..12].copy_from_slice(&120u32.to_be_bytes());
        video.write_all(&hdr).unwrap();
        video.flush().unwrap();

        let (mut ctrl, _) = listener.accept().unwrap();
        let _ = ctrl.set_read_timeout(Some(Duration::from_secs(3)));

        // Repeatedly emit packet so ffmpeg flushes decoded frames promptly.
        for _ in 0..8 {
            let mut pkt = [0u8; 12];
            pkt[0..8].copy_from_slice(&0u64.to_be_bytes());
            pkt[8..12].copy_from_slice(&(h264_bytes.len() as u32).to_be_bytes());
            if video.write_all(&pkt).is_err() || video.write_all(&h264_bytes).is_err() {
                break;
            }
            let _ = video.flush();
            thread::sleep(Duration::from_millis(60));
        }

        // Read back Touch (32) + Scroll (21) + Rotate (1) = 54 bytes
        let mut ctrl_buf = vec![0u8; 54];
        if ctrl.read_exact(&mut ctrl_buf).is_ok() {
            let _ = ctrl_tx.send(ctrl_buf);
        }
    });

    let stream = ScrcpyStreamHandle::connect(
        port,
        Box::new(|w, h| build_default_decoder_chain(w, h)),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_frame = None;
    while Instant::now() < deadline {
        if let Some((_seq, frame)) = stream.take_if_newer(0) {
            got_frame = Some(frame);
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    let frame = got_frame.expect("expected decoded H.264 video frame from scrcpy stream");
    assert_eq!(frame.width, 160);
    assert_eq!(frame.height, 120);
    // Check center pixel is green-dominant (#20c880).
    let center = ((60 * 160) + 80) * 4;
    let r = frame.rgba[center];
    let g = frame.rgba[center + 1];
    let b = frame.rgba[center + 2];
    assert!(g > r && g > b && g > 120, "unexpected center RGB ({r}, {g}, {b})");

    stream
        .send_control(&ControlMessage::Touch {
            action: TouchAction::Down,
            x: 80,
            y: 60,
            width: 160,
            height: 120,
        })
        .unwrap();
    stream
        .send_control(&ControlMessage::Scroll {
            x: 80,
            y: 60,
            width: 160,
            height: 120,
            dx: 0,
            dy: -1,
        })
        .unwrap();
    stream.send_control(&ControlMessage::Rotate).unwrap();

    let received = ctrl_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(received[0], 2); // touch
    assert_eq!(received[32], 3); // scroll
    assert_eq!(received[53], 11); // rotate

    assert!(stream.is_control_connected());
    stream.stop();
    assert!(!stream.is_control_connected());
    let _ = server.join();
}

#[test]
fn update_banner_hit_test_detects_install_and_dismiss_buttons() {
    let note = UpdateNotification::Available {
        latest_version: "0.2.0".to_string(),
        summary: "Faster sync".to_string(),
    };
    let win = (440, 820);
    assert_eq!(
        hit_test_update_banner((360.0, 66.0), win, &note),
        Some(UpdateBannerAction::Install)
    );
    assert_eq!(
        hit_test_update_banner((410.0, 66.0), win, &note),
        Some(UpdateBannerAction::Dismiss)
    );
    assert_eq!(hit_test_update_banner((200.0, 200.0), win, &note), None);
    assert_eq!(
        hit_test_update_banner((360.0, 66.0), win, &UpdateNotification::None),
        None
    );
}

#[test]
fn render_ui_frame_draws_update_notification_banner_without_panic() {
    let mut canvas = Canvas::new(440, 820);
    let status = ViewerStatusInfo::default();
    let note = UpdateNotification::Available {
        latest_version: "0.2.0".to_string(),
        summary: "Release notes".to_string(),
    };
    render_ui_frame(
        &mut canvas,
        &status,
        (720, 1280),
        None,
        None,
        None,
        1,
        false,
        None,
        &StreamState::Standby,
        &note,
    );
    // Verify the banner rendered non-black border pixels at y=44.
    let idx = ((45 * 440) + 100) * 4;
    assert!(canvas.pixels[idx + 1] > 100);
}

#[test]
fn action_button_hit_test_matches_rendered_button_rect() {
    let win = (440, 820);
    let guest = (720, 1280);
    let (bx, by, bw, bh) = action_button_rect(win, guest, false);
    let cx = (bx + bw / 2) as f32;
    let cy = (by + bh / 2) as f32;
    assert_eq!(hit_test_action_button((cx, cy), win, guest, true), Some(true));
    assert_eq!(hit_test_action_button((cx, cy), win, guest, false), None);
    assert_eq!(hit_test_action_button((10.0, 10.0), win, guest, true), None);
}

#[test]
fn push_log_caps_buffer_and_keeps_newest_lines() {
    let mut st = ViewerStatusInfo::default();
    st.push_log("   ");
    assert!(st.setup_logs.is_empty());
    for i in 0..30 {
        st.push_log(format!("[INFO] line {i}"));
    }
    assert_eq!(st.setup_logs.len(), 24);
    assert_eq!(st.setup_logs.first().unwrap(), "[INFO] line 6");
    assert_eq!(st.setup_logs.last().unwrap(), "[INFO] line 29");

    st.push_or_update_progress_log("[PROG] 20%", true);
    st.push_or_update_progress_log("[PROG] 47%", true);
    assert_eq!(st.setup_logs.len(), 24);
    assert_eq!(st.setup_logs.last().unwrap(), "[PROG] 47%");
}

#[test]
fn render_ui_frame_renders_realtime_log_panel_in_running_and_action_required_phases() {
    let mut canvas = Canvas::new(440, 820);
    let mut status = ViewerStatusInfo::default();
    status.setup_phase = SetupPhase::Running {
        step: 2,
        total: 4,
        progress_pct: Some(47),
        current_action: "Installing QEMU via winget".to_string(),
        download_target: Some(
            r"C:\Users\Dev\AppData\Local\DroidLite\tools\scrcpy-server.jar".to_string(),
        ),
    };
    status.push_log("[1/4] scrcpy ready");
    status.push_log("[2/4] installing qemu...");
    status.push_or_update_progress_log("[PROG] 47% - 47.0%", true);
    render_ui_frame(
        &mut canvas,
        &status,
        (720, 1280),
        None,
        None,
        None,
        8,
        false,
        None,
        &StreamState::Standby,
        &UpdateNotification::None,
    );
    let (bx, by, _bw, bh) = action_button_rect((440, 820), (720, 1280), false);
    // Ensure action button renders cyan fill while running (sample left padding away from centered text).
    let btn_idx = (((by + bh / 2) as usize) * 440 + ((bx + 12) as usize)) * 4;
    assert!(canvas.pixels[btn_idx + 2] > 180);

    status.setup_phase = SetupPhase::ActionRequired {
        next_step: "Install Android 13 x86_64 image".to_string(),
    };
    status.push_log("[NEXT] Install Android 13 image");
    render_ui_frame(
        &mut canvas,
        &status,
        (720, 1280),
        None,
        None,
        None,
        16,
        false,
        None,
        &StreamState::Standby,
        &UpdateNotification::None,
    );
}

#[test]
fn enable_accel_button_hit_test_detects_card1_button() {
    let win = (420, 700);
    let guest = (720, 1280);
    let (ax, ay, aw, ah) = enable_accel_button_rect(win, guest);
    let cx = (ax + aw / 2) as f32;
    let cy = (ay + ah / 2) as f32;
    assert_eq!(hit_test_enable_accel_button((cx, cy), win, guest, true), Some(true));
    assert_eq!(hit_test_enable_accel_button((cx, cy), win, guest, false), None);
    assert_eq!(hit_test_enable_accel_button((10.0, 10.0), win, guest, true), None);
}

#[test]
fn scrcpy_stream_does_not_deadlock_when_server_accepts_control_before_sending_metadata() {
    let Some(ffmpeg) = find_ffmpeg_binary() else {
        return;
    };
    use std::io::Write;
    use std::net::TcpListener;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    let gen = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=#38bdf8:s=160x120:r=30:d=0.4",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "1",
            "-f",
            "h264",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(gen.status.success());
    let h264_bytes = gen.stdout;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        // Real scrcpy-server v2.7 order: accept video, THEN accept control, THEN write metadata!
        let (mut video, _) = listener.accept().unwrap();
        let (_ctrl, _) = listener.accept().unwrap();
        video.write_all(&[0u8]).unwrap();
        let mut dev_name = [0u8; 64];
        dev_name[..9].copy_from_slice(b"DroidLite");
        video.write_all(&dev_name).unwrap();
        let mut hdr = [0u8; 12];
        hdr[0..4].copy_from_slice(&0x68323634u32.to_be_bytes());
        hdr[4..8].copy_from_slice(&160u32.to_be_bytes());
        hdr[8..12].copy_from_slice(&120u32.to_be_bytes());
        video.write_all(&hdr).unwrap();
        for _ in 0..6 {
            let mut pkt = [0u8; 12];
            pkt[8..12].copy_from_slice(&(h264_bytes.len() as u32).to_be_bytes());
            if video.write_all(&pkt).is_err() || video.write_all(&h264_bytes).is_err() {
                break;
            }
            let _ = video.flush();
            thread::sleep(Duration::from_millis(50));
        }
    });

    let stream = ScrcpyStreamHandle::connect(
        port,
        Box::new(|w, h| build_default_decoder_chain(w, h)),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got = false;
    while Instant::now() < deadline {
        if stream.has_video_frames() {
            got = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(got, "stream deadlocked waiting for metadata before control accept");
    stream.stop();
    let _ = server.join();
}

#[test]
fn parse_raw_screencap_parses_12_and_16_byte_android_headers() {
    let mut legacy = Vec::new();
    legacy.extend_from_slice(&2u32.to_le_bytes());
    legacy.extend_from_slice(&2u32.to_le_bytes());
    legacy.extend_from_slice(&1u32.to_le_bytes());
    legacy.extend_from_slice(&[10, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255]);
    let f1 = parse_raw_screencap(&legacy).unwrap();
    assert_eq!((f1.width, f1.height), (2, 2));
    assert_eq!(&f1.rgba[0..4], &[10, 20, 30, 255]);

    let mut modern = Vec::new();
    modern.extend_from_slice(&2u32.to_le_bytes());
    modern.extend_from_slice(&2u32.to_le_bytes());
    modern.extend_from_slice(&1u32.to_le_bytes());
    modern.extend_from_slice(&0u32.to_le_bytes()); // Android 10+ colorspace field
    modern.extend_from_slice(&[40, 200, 120, 255, 40, 200, 120, 255, 40, 200, 120, 255, 40, 200, 120, 255]);
    let f2 = parse_raw_screencap(&modern).unwrap();
    assert_eq!((f2.width, f2.height), (2, 2));
    assert_eq!(&f2.rgba[0..4], &[40, 200, 120, 255]);
}

#[test]
fn single_static_h264_keyframe_delivers_frame_without_more_packets() {
    let Some(ffmpeg) = find_ffmpeg_binary() else {
        return;
    };
    use std::io::Write;
    use std::net::TcpListener;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    let gen = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=#20c880:s=160x120:r=30",
            "-frames:v",
            "1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-f",
            "h264",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg must run");
    assert!(gen.status.success(), "ffmpeg single-frame encode failed");
    assert!(!gen.stdout.is_empty(), "empty single-frame h264 bitstream");
    let h264_bytes = gen.stdout;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let keep_open = Arc::new(AtomicBool::new(true));
    let keep_open_srv = Arc::clone(&keep_open);

    let server = thread::spawn(move || {
        let (mut video, _) = listener.accept().unwrap();
        let _ = video.set_nodelay(true);
        let (_ctrl, _) = listener.accept().unwrap();

        video.write_all(&[0u8]).unwrap();
        let mut dev_name = [0u8; 64];
        dev_name[..9].copy_from_slice(b"DroidLite");
        video.write_all(&dev_name).unwrap();
        let mut hdr = [0u8; 12];
        hdr[0..4].copy_from_slice(&0x68323634u32.to_be_bytes());
        hdr[4..8].copy_from_slice(&160u32.to_be_bytes());
        hdr[8..12].copy_from_slice(&120u32.to_be_bytes());
        video.write_all(&hdr).unwrap();

        // Send ONLY ONE single IDR keyframe packet, then hold the socket open and idle.
        let mut pkt = [0u8; 12];
        pkt[8..12].copy_from_slice(&(h264_bytes.len() as u32).to_be_bytes());
        video.write_all(&pkt).unwrap();
        video.write_all(&h264_bytes).unwrap();
        video.flush().unwrap();

        let hold_until = Instant::now() + Duration::from_secs(3);
        while keep_open_srv.load(Ordering::Relaxed) && Instant::now() < hold_until {
            thread::sleep(Duration::from_millis(25));
        }
    });

    let stream = ScrcpyStreamHandle::connect(
        port,
        Box::new(|w, h| build_default_decoder_chain(w, h)),
    );

    let deadline = Instant::now() + Duration::from_millis(2500);
    let mut got_frame = None;
    while Instant::now() < deadline {
        if let Some((_seq, frame)) = stream.take_if_newer(0) {
            got_frame = Some(frame);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    let frame = got_frame.expect("single static H.264 IDR packet must decode without more packets");
    assert_eq!((frame.width, frame.height), (160, 120));
    assert!(stream.is_h264_live(), "h264_live must be true after decoding H.264 frame");

    keep_open.store(false, Ordering::Relaxed);
    stream.stop();
    let _ = server.join();
}

#[test]
fn external_fallback_never_overrides_live_h264_and_computes_real_fps() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    // Part 1: external fallback frames do not set h264_live and report real FPS (not hardcoded 1.0).
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stream = ScrcpyStreamHandle::connect(
        port,
        Box::new(|w, h| build_default_decoder_chain(w, h)),
    );
    let ext_frame = VideoFrame {
        width: 2,
        height: 2,
        rgba: vec![255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255],
    };
    stream.push_external_frame(ext_frame.clone(), "adb-live");
    assert!(!stream.is_h264_live(), "external fallback must not set h264_live");
    match stream.state() {
        StreamState::Live { fps, decoder, .. } => {
            assert_eq!(decoder, "adb-live");
            assert_eq!(fps, 0.0, "first external frame must not hardcode 1.0 FPS");
        }
        other => panic!("expected Live state, got {other:?}"),
    }
    thread::sleep(Duration::from_millis(520));
    stream.push_external_frame(ext_frame.clone(), "adb-live");
    match stream.state() {
        StreamState::Live { fps, decoder, .. } => {
            assert_eq!(decoder, "adb-live");
            assert!(fps > 2.0, "expected real rolling FPS > 2.0, got {fps}");
        }
        other => panic!("expected Live state, got {other:?}"),
    }
    stream.stop();
    drop(stream);

    // Part 2: once real H.264 is live, push_external_frame must be ignored.
    let Some(ffmpeg) = find_ffmpeg_binary() else {
        return;
    };
    let gen = std::process::Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=#20c880:s=160x120:r=30",
            "-frames:v",
            "1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-f",
            "h264",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg must run");
    assert!(gen.status.success());
    let h264_bytes = gen.stdout;

    let listener2 = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port2 = listener2.local_addr().unwrap().port();
    let keep_open = Arc::new(AtomicBool::new(true));
    let keep_open_srv = Arc::clone(&keep_open);
    let server = thread::spawn(move || {
        let (mut video, _) = listener2.accept().unwrap();
        let (_ctrl, _) = listener2.accept().unwrap();
        video.write_all(&[0u8]).unwrap();
        let mut dev_name = [0u8; 64];
        dev_name[..9].copy_from_slice(b"DroidLite");
        video.write_all(&dev_name).unwrap();
        let mut hdr = [0u8; 12];
        hdr[0..4].copy_from_slice(&0x68323634u32.to_be_bytes());
        hdr[4..8].copy_from_slice(&160u32.to_be_bytes());
        hdr[8..12].copy_from_slice(&120u32.to_be_bytes());
        video.write_all(&hdr).unwrap();
        let mut pkt = [0u8; 12];
        pkt[8..12].copy_from_slice(&(h264_bytes.len() as u32).to_be_bytes());
        video.write_all(&pkt).unwrap();
        video.write_all(&h264_bytes).unwrap();
        video.flush().unwrap();
        let hold_until = Instant::now() + Duration::from_secs(3);
        while keep_open_srv.load(Ordering::Relaxed) && Instant::now() < hold_until {
            thread::sleep(Duration::from_millis(25));
        }
    });

    let stream = ScrcpyStreamHandle::connect(
        port2,
        Box::new(|w, h| build_default_decoder_chain(w, h)),
    );
    let deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < deadline && !stream.is_h264_live() {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(stream.is_h264_live());
    let (seq_before, _, _) = stream.snapshot();
    stream.push_external_frame(ext_frame, "adb-live");
    let (seq_after, frame_after, st_after) = stream.snapshot();
    assert_eq!(seq_after, seq_before, "fallback must not advance seq once H.264 is live");
    assert_eq!(frame_after.unwrap().width, 160);
    match st_after {
        StreamState::Live { decoder, .. } => assert_ne!(decoder, "adb-live"),
        other => panic!("expected Live H.264 state, got {other:?}"),
    }
    keep_open.store(false, Ordering::Relaxed);
    stream.stop();
    let _ = server.join();
}
