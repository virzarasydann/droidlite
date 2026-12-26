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
    frame_seq: Arc<AtomicU64>,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    state: Arc<Mutex<StreamState>>,
    control_tx: Arc<Mutex<Option<TcpStream>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ScrcpyStreamHandle {
    pub fn connect(port: u16, decoder_factory: DecoderFactory) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let frame_seq = Arc::new(AtomicU64::new(0));
        let latest_frame = Arc::new(Mutex::new(None));
        let state = Arc::new(Mutex::new(StreamState::Connecting));
        let control_tx = Arc::new(Mutex::new(None));

        let r = Arc::clone(&running);
        let seq = Arc::clone(&frame_seq);
        let latest = Arc::clone(&latest_frame);
        let st = Arc::clone(&state);
        let ctrl = Arc::clone(&control_tx);

        let worker = thread::spawn(move || {
            let mut attempt: u32 = 0;
            while r.load(Ordering::Relaxed) {
                match run_stream_session(port, &decoder_factory, &r, &seq, &latest, &st, &ctrl) {
                    Ok(()) => {
                        attempt = 0;
                    }
                    Err(reason) => {
                        if let Ok(mut guard) = ctrl.lock() {
                            *guard = None;
                        }
                        if !r.load(Ordering::Relaxed) {
                            break;
                        }
                        attempt = attempt.saturating_add(1);
                        if let Ok(mut guard) = st.lock() {
                            *guard = StreamState::Reconnecting { attempt, reason };
                        }
                        let backoff_ms = (250u64.saturating_mul(u64::from(attempt.min(8)))).min(2000);
                        let deadline = Instant::now() + Duration::from_millis(backoff_ms);
                        while r.load(Ordering::Relaxed) && Instant::now() < deadline {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            }
        });

        Self {
            running,
            frame_seq,
            latest_frame,
            state,
            control_tx,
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
        stream
            .write_all(bytes)
            .and_then(|_| stream.flush())
            .map_err(|e| DisplayError::Io(format!("Failed sending control message: {e}")))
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

    pub fn push_external_frame(&self, frame: VideoFrame, source: &str) {
        let fw = frame.width;
        let fh = frame.height;
        if let Ok(mut slot) = self.latest_frame.lock() {
            *slot = Some(frame);
        }
        self.frame_seq.fetch_add(1, Ordering::Release);
        if let Ok(mut st) = self.state.lock() {
            let prev_fps = match *st {
                StreamState::Live { fps, .. } => fps,
                _ => 0.0,
            };
            *st = StreamState::Live {
                device_name: source.to_string(),
                width: fw,
                height: fh,
                fps: prev_fps.max(1.0),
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

fn run_stream_session(
    port: u16,
    decoder_factory: &DecoderFactory,
    running: &Arc<AtomicBool>,
    frame_seq: &Arc<AtomicU64>,
    latest_frame: &Arc<Mutex<Option<VideoFrame>>>,
    state: &Arc<Mutex<StreamState>>,
    control_tx: &Arc<Mutex<Option<TcpStream>>>,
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
    if let Ok(mut st) = state.lock() {
        *st = StreamState::Live {
            device_name: device_name.clone(),
            width: header.width,
            height: header.height,
            fps: 0.0,
            decoder: decoder.active_name().to_string(),
        };
    }

    let _ = video.set_read_timeout(Some(Duration::from_millis(500)));

    let mut cached_config: Option<Vec<u8>> = None;
    let mut fps_window_start = Instant::now();
    let mut fps_frames: u32 = 0;
    let mut pkt_hdr = [0u8; 12];

    while running.load(Ordering::Relaxed) {
        match read_exact_loop(&mut video, &mut pkt_hdr, running) {
            Ok(()) => {}
            Err(e) => {
                // Drain any frame the background decoder finished asynchronously before returning.
                if let Ok(Some(frame)) = decoder.decode(&[]) {
                    if let Ok(mut slot) = latest_frame.lock() {
                        *slot = Some(frame);
                    }
                    frame_seq.fetch_add(1, Ordering::Release);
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
            cached_config = Some(payload.clone());
            let _ = decoder.decode(&payload);
            continue;
        }

        if let Some(cfg) = cached_config.take() {
            let _ = decoder.decode(&cfg);
        }

        if let Ok(Some(frame)) = decoder.decode(&payload) {
            let fw = frame.width;
            let fh = frame.height;
            if let Ok(mut slot) = latest_frame.lock() {
                *slot = Some(frame);
            }
            frame_seq.fetch_add(1, Ordering::Release);
            fps_frames += 1;
            let elapsed = fps_window_start.elapsed().as_secs_f32();
            if elapsed >= 0.25 {
                let fps = fps_frames as f32 / elapsed;
                fps_window_start = Instant::now();
                fps_frames = 0;
                if let Ok(mut st) = state.lock() {
                    *st = StreamState::Live {
                        device_name: device_name.clone(),
                        width: fw,
                        height: fh,
                        fps,
                        decoder: decoder.active_name().to_string(),
                    };
                }
            }
        }
    }

    Ok(())
}

fn read_exact_loop(
    stream: &mut TcpStream,
    buf: &mut [u8],
    running: &Arc<AtomicBool>,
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
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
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
