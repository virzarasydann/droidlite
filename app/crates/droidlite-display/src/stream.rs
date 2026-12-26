use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::decoder::{DecoderChain, VideoFrame};
use crate::input::{encode_scrcpy_v2_control, encode_scrcpy_v2_text, ControlMessage};
use crate::scrcpy::parse_scrcpy_video_header;
use crate::DisplayError;

const MAX_PACKET_SIZE: usize = 32 * 1024 * 1024;
const SCRCPY_PACKET_FLAG_CONFIG: u64 = 1u64 << 63;
const H264_AUD_NAL: [u8; 6] = [0x00, 0x00, 0x00, 0x01, 0x09, 0xF0];

#[derive(Debug, Clone, PartialEq)]
pub enum StreamState {
    Standby,
    Connecting,
    Live {
        device_name: String,
        width: u32,
        height: u32,
        fps: f32,
        decoder: String,
    },
    Reconnecting {
        attempt: u32,
        reason: String,
    },
}

pub type DecoderFactory = Box<dyn Fn(u32, u32) -> DecoderChain + Send>;

pub struct ScrcpyStreamHandle {
    running: Arc<AtomicBool>,
    h264_live: Arc<AtomicBool>,
    frame_seq: Arc<AtomicU64>,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    state: Arc<Mutex<StreamState>>,
    control_tx: Arc<Mutex<Option<TcpStream>>>,
    ext_fps: Arc<Mutex<(Instant, u32, f32)>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ScrcpyStreamHandle {
    pub fn connect(port: u16, decoder_factory: DecoderFactory) -> Self {
        Self::connect_with_logs(port, decoder_factory, |_| {})
    }

    pub fn connect_with_logs(
        port: u16,
        decoder_factory: DecoderFactory,
        on_log: impl Fn(String) + Send + Sync + 'static,
    ) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let h264_live = Arc::new(AtomicBool::new(false));
        let frame_seq = Arc::new(AtomicU64::new(0));
        let latest_frame = Arc::new(Mutex::new(None));
        let state = Arc::new(Mutex::new(StreamState::Connecting));
        let control_tx = Arc::new(Mutex::new(None));
        let ext_fps = Arc::new(Mutex::new((Instant::now(), 0u32, 0.0f32)));

        let r = Arc::clone(&running);
        let h264 = Arc::clone(&h264_live);
        let seq = Arc::clone(&frame_seq);
        let latest = Arc::clone(&latest_frame);
        let st = Arc::clone(&state);
        let ctrl = Arc::clone(&control_tx);
        let log_cb: Arc<dyn Fn(String) + Send + Sync> = Arc::new(on_log);

        let worker = thread::spawn(move || {
            let mut attempt: u32 = 0;
            while r.load(Ordering::Relaxed) {
                match run_stream_session(
                    port,
                    &decoder_factory,
                    &r,
                    &h264,
                    &seq,
                    &latest,
                    &st,
                    &ctrl,
                    &log_cb,
                ) {
                    Ok(()) => {
                        attempt = 0;
                    }
                    Err(reason) => {
                        let was_h264_live = h264.swap(false, Ordering::AcqRel);
                        if was_h264_live {
                            attempt = 0;
                        }
                        if let Ok(mut guard) = ctrl.lock() {
                            *guard = None;
                        }
                        if !r.load(Ordering::Relaxed) {
                            break;
                        }
                        attempt = attempt.saturating_add(1);
                        if attempt == 1 || attempt % 5 == 0 {
                            log_cb(format!("[STREAM] RECONNECT #{attempt}: {reason}"));
                        }
                        if let Ok(mut guard) = st.lock() {
                            *guard = StreamState::Reconnecting { attempt, reason };
                        }
                        let backoff_ms = if attempt <= 6 {
                            150
                        } else {
                            (250u64.saturating_mul(u64::from(attempt.min(8)))).min(2000)
                        };
                        let deadline = Instant::now() + Duration::from_millis(backoff_ms);
                        while r.load(Ordering::Relaxed) && Instant::now() < deadline {
                            thread::sleep(Duration::from_millis(30));
                        }
                    }
                }
            }
        });

        Self {
            running,
            h264_live,
            frame_seq,
            latest_frame,
            state,
            control_tx,
            ext_fps,
            worker: Mutex::new(Some(worker)),
        }
    }

    pub fn send_control(&self, msg: &ControlMessage) -> Result<(), DisplayError> {
        let payload = encode_scrcpy_v2_control(msg);
        self.send_raw(&payload)
    }

    pub fn send_text(&self, text: &str) -> Result<(), DisplayError> {
        let payload = encode_scrcpy_v2_text(text);
        self.send_raw(&payload)
    }

    fn send_raw(&self, bytes: &[u8]) -> Result<(), DisplayError> {
        let mut guard = self
            .control_tx
            .lock()
            .map_err(|_| DisplayError::Io("Control mutex poisoned".to_string()))?;
        let Some(stream) = guard.as_mut() else {
            return Err(DisplayError::Io("Control stream not connected".to_string()));
        };
        if let Err(e) = stream.write_all(bytes).and_then(|_| stream.flush()) {
            *guard = None;
            return Err(DisplayError::Io(format!(
                "Failed sending control message: {e}"
            )));
        }
        Ok(())
    }

    pub fn take_if_newer(&self, last_seq: u64) -> Option<(u64, VideoFrame)> {
        let cur = self.frame_seq.load(Ordering::Acquire);
        if cur <= last_seq {
            return None;
        }
        let frame = self.latest_frame.lock().ok()?.clone()?;
        Some((cur, frame))
    }

    pub fn snapshot(&self) -> (u64, Option<VideoFrame>, StreamState) {
        let cur = self.frame_seq.load(Ordering::Acquire);
        let frame = self.latest_frame.lock().ok().and_then(|g| g.clone());
        let st = self
            .state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(StreamState::Standby);
        (cur, frame, st)
    }

    pub fn state(&self) -> StreamState {
        self.state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(StreamState::Standby)
    }

    pub fn has_video_frames(&self) -> bool {
        self.frame_seq.load(Ordering::Acquire) > 0
    }

    pub fn is_h264_live(&self) -> bool {
        self.h264_live.load(Ordering::Acquire)
    }

    pub fn is_control_connected(&self) -> bool {
        self.control_tx.lock().ok().is_some_and(|g| g.is_some())
    }

    pub fn push_external_frame(&self, frame: VideoFrame, source: &str) {
        if self.h264_live.load(Ordering::Acquire) {
            return;
        }
        let fw = frame.width;
        let fh = frame.height;
        if let Ok(mut slot) = self.latest_frame.lock() {
            *slot = Some(frame);
        }
        self.frame_seq.fetch_add(1, Ordering::Release);
        let computed_fps = if let Ok(mut tracker) = self.ext_fps.lock() {
            tracker.1 = tracker.1.saturating_add(1);
            let elapsed = tracker.0.elapsed().as_secs_f32();
            if elapsed >= 0.5 {
                let fps = tracker.1 as f32 / elapsed;
                tracker.0 = Instant::now();
                tracker.1 = 0;
                tracker.2 = fps;
            }
            tracker.2
        } else {
            0.0
        };
        if let Ok(mut st) = self.state.lock() {
            *st = StreamState::Live {
                device_name: source.to_string(),
                width: fw,
                height: fh,
                fps: computed_fps,
                decoder: source.to_string(),
            };
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = self.control_tx.lock() {
            if let Some(stream) = guard.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }
}

impl Drop for ScrcpyStreamHandle {
    fn drop(&mut self) {
        self.stop();
        if let Ok(mut slot) = self.worker.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_h264_frame(
    frame: VideoFrame,
    device_name: &str,
    decoder_name: &str,
    h264_live: &Arc<AtomicBool>,
    frame_seq: &Arc<AtomicU64>,
    latest_frame: &Arc<Mutex<Option<VideoFrame>>>,
    state: &Arc<Mutex<StreamState>>,
    fps_window_start: &mut Instant,
    fps_frames: &mut u32,
) {
    let fw = frame.width;
    let fh = frame.height;
    let was_live = h264_live.swap(true, Ordering::AcqRel);
    if let Ok(mut slot) = latest_frame.lock() {
        *slot = Some(frame);
    }
    frame_seq.fetch_add(1, Ordering::Release);
    *fps_frames += 1;
    let elapsed = fps_window_start.elapsed().as_secs_f32();
    if !was_live || elapsed >= 0.25 {
        let fps = if elapsed > 0.001 && *fps_frames > 1 {
            *fps_frames as f32 / elapsed
        } else {
            0.0
        };
        if elapsed >= 0.25 {
            *fps_window_start = Instant::now();
            *fps_frames = 0;
        }
        if let Ok(mut st) = state.lock() {
            *st = StreamState::Live {
                device_name: device_name.to_string(),
                width: fw,
                height: fh,
                fps,
                decoder: decoder_name.to_string(),
            };
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_stream_session(
    port: u16,
    decoder_factory: &DecoderFactory,
    running: &Arc<AtomicBool>,
    h264_live: &Arc<AtomicBool>,
    frame_seq: &Arc<AtomicU64>,
    latest_frame: &Arc<Mutex<Option<VideoFrame>>>,
    state: &Arc<Mutex<StreamState>>,
    control_tx: &Arc<Mutex<Option<TcpStream>>>,
    on_log: &Arc<dyn Fn(String) + Send + Sync>,
) -> Result<(), String> {
    let addr = ("127.0.0.1", port);
    // scrcpy-server v2.7 accepts BOTH video and control sockets BEFORE sending dummy byte,
    // 64-byte device name, and 12-byte video header. Connecting control immediately prevents deadlock.
    let mut video = TcpStream::connect(addr).map_err(|e| format!("video connect failed: {e}"))?;
    let _ = video.set_nodelay(true);
    let _ = video.set_read_timeout(Some(Duration::from_millis(1500)));

    let ctrl_stream =
        TcpStream::connect(addr).map_err(|e| format!("control connect failed: {e}"))?;
    let _ = ctrl_stream.set_nodelay(true);
    if let Ok(mut guard) = control_tx.lock() {
        *guard = Some(ctrl_stream);
    }

    // scrcpy tunnel_forward sends one dummy byte before device metadata.
    let mut dummy = [0u8; 1];
    read_exact_loop(&mut video, &mut dummy, running).map_err(|e| format!("dummy byte: {e}"))?;

    let mut name_buf = [0u8; 64];
    read_exact_loop(&mut video, &mut name_buf, running).map_err(|e| format!("device name: {e}"))?;
    let device_name = String::from_utf8_lossy(&name_buf)
        .trim_end_matches('\0')
        .to_string();

    let mut header_buf = [0u8; 12];
    read_exact_loop(&mut video, &mut header_buf, running).map_err(|e| format!("video header: {e}"))?;
    let header = parse_scrcpy_video_header(&header_buf).map_err(|e| e.to_string())?;

    let mut decoder = decoder_factory(header.width, header.height);
    on_log(format!(
        "[STREAM] H.264 LIVE {}x{} ({})",
        header.width,
        header.height,
        decoder.active_name()
    ));
    if let Ok(mut st) = state.lock() {
        *st = StreamState::Live {
            device_name: device_name.clone(),
            width: header.width,
            height: header.height,
            fps: 0.0,
            decoder: decoder.active_name().to_string(),
        };
    }

    // Short read timeout lets the loop drain async FFmpeg frames even when Android's screen is static.
    let _ = video.set_read_timeout(Some(Duration::from_millis(16)));

    let mut sps_pps_config: Option<Vec<u8>> = None;
    let mut pipeline_primed = false;
    let mut fps_window_start = Instant::now();
    let mut fps_frames: u32 = 0;
    let mut pkt_hdr = [0u8; 12];

    while running.load(Ordering::Relaxed) {
        match read_exact_with_idle(&mut video, &mut pkt_hdr, running, || {
            if let Ok(Some(frame)) = decoder.decode(&[]) {
                publish_h264_frame(
                    frame,
                    &device_name,
                    decoder.active_name(),
                    h264_live,
                    frame_seq,
                    latest_frame,
                    state,
                    &mut fps_window_start,
                    &mut fps_frames,
                );
            }
        }) {
            Ok(()) => {}
            Err(e) => {
                // Drain any frame the background decoder finished asynchronously before returning.
                if let Ok(Some(frame)) = decoder.decode(&[]) {
                    publish_h264_frame(
                        frame,
                        &device_name,
                        decoder.active_name(),
                        h264_live,
                        frame_seq,
                        latest_frame,
                        state,
                        &mut fps_window_start,
                        &mut fps_frames,
                    );
                }
                return Err(format!("stream ended: {e}"));
            }
        }
        let pts_flags = u64::from_be_bytes(pkt_hdr[0..8].try_into().unwrap());
        let pkt_size = u32::from_be_bytes(pkt_hdr[8..12].try_into().unwrap()) as usize;
        if pkt_size == 0 || pkt_size > MAX_PACKET_SIZE {
            return Err(format!("invalid packet size {pkt_size}"));
        }
        let mut payload = vec![0u8; pkt_size];
        read_exact_loop(&mut video, &mut payload, running)
            .map_err(|e| format!("packet body: {e}"))?;

        if (pts_flags & SCRCPY_PACKET_FLAG_CONFIG) != 0 {
            sps_pps_config = Some(payload.clone());
            let _ = decoder.decode(&payload);
            continue;
        }

        // Trailing AUD NAL forces FFmpeg's raw h264_parser to dispatch each frame immediately.
        payload.extend_from_slice(&H264_AUD_NAL);

        if let Ok(Some(frame)) = decoder.decode(&payload) {
            pipeline_primed = true;
            publish_h264_frame(
                frame,
                &device_name,
                decoder.active_name(),
                h264_live,
                frame_seq,
                latest_frame,
                state,
                &mut fps_window_start,
                &mut fps_frames,
            );
        } else if !pipeline_primed {
            // Prime FFmpeg's initial raw h264 probe with 4 repeats of the identical first IDR unit
            // so even a static Android screen renders right away without waiting for more frames.
            pipeline_primed = true;
            let mut prime_unit = Vec::with_capacity(
                sps_pps_config.as_ref().map_or(0, Vec::len) + payload.len(),
            );
            if let Some(ref cfg) = sps_pps_config {
                prime_unit.extend_from_slice(cfg);
            }
            prime_unit.extend_from_slice(&payload);
            for _ in 0..4 {
                let _ = decoder.decode(&prime_unit);
            }
            for _ in 0..25 {
                thread::sleep(Duration::from_millis(10));
                if let Ok(Some(frame)) = decoder.decode(&[]) {
                    publish_h264_frame(
                        frame,
                        &device_name,
                        decoder.active_name(),
                        h264_live,
                        frame_seq,
                        latest_frame,
                        state,
                        &mut fps_window_start,
                        &mut fps_frames,
                    );
                    fps_window_start = Instant::now();
                    fps_frames = 0;
                    break;
                }
            }
        }
    }

    Ok(())
}

fn read_exact_with_idle(
    stream: &mut TcpStream,
    buf: &mut [u8],
    running: &Arc<AtomicBool>,
    mut on_idle: impl FnMut(),
) -> Result<(), String> {
    let mut offset = 0;
    while offset < buf.len() {
        if !running.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        match stream.read(&mut buf[offset..]) {
            Ok(0) => return Err("EOF".to_string()),
            Ok(n) => offset += n,
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if offset == 0 {
                    on_idle();
                }
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

fn read_exact_loop(
    stream: &mut TcpStream,
    buf: &mut [u8],
    running: &Arc<AtomicBool>,
) -> Result<(), String> {
    read_exact_with_idle(stream, buf, running, || {})
}

/// Parses Android's raw `adb exec-out screencap` binary output (12-byte legacy or 16-byte Android 10+ header).
pub fn parse_raw_screencap(bytes: &[u8]) -> Option<VideoFrame> {
    if bytes.len() < 16 {
        return None;
    }
    let width = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let format = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    // Pixel format 1 = RGBA_8888 (standard Android screencap output).
    if format != 1 || width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    let header_len = if bytes.len() == 16 + expected {
        16
    } else if bytes.len() == 12 + expected {
        12
    } else if bytes.len() > 16 + expected {
        16
    } else {
        return None;
    };
    let rgba = bytes[header_len..header_len + expected].to_vec();
    Some(VideoFrame {
        width,
        height,
        rgba,
    })
}
