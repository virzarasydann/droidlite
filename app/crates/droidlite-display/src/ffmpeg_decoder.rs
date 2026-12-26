use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::decoder::{DecoderChain, H264Decoder, SoftwareFallbackDecoder, VideoFrame};
use crate::DisplayError;

pub fn find_ffmpeg_binary() -> Option<PathBuf> {
    let name = if cfg!(target_os = "windows") {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [dir.join(name), dir.join("tools").join(name)] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if cfg!(target_os = "windows") {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let p = PathBuf::from(local).join("DroidLite").join("tools").join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        for win_path in [r"C:\ffmpeg\bin\ffmpeg.exe", r"C:\Program Files\ffmpeg\bin\ffmpeg.exe"] {
            let p = PathBuf::from(win_path);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub struct FfmpegPipeDecoder {
    ffmpeg_bin: PathBuf,
    width: u32,
    height: u32,
    use_hwaccel: bool,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    latest: Arc<Mutex<Option<VideoFrame>>>,
    reader_thread: Option<JoinHandle<()>>,
    failed: bool,
}

impl FfmpegPipeDecoder {
    pub fn new(ffmpeg_bin: PathBuf, width: u32, height: u32, use_hwaccel: bool) -> Self {
        Self {
            ffmpeg_bin,
            width: width.max(2),
            height: height.max(2),
            use_hwaccel,
            child: None,
            stdin: None,
            latest: Arc::new(Mutex::new(None)),
            reader_thread: None,
            failed: false,
        }
    }

    fn ensure_started(&mut self) -> Result<(), DisplayError> {
        if self.failed {
            return Err(DisplayError::DecoderFailed(
                "ffmpeg decoder previously failed".to_string(),
            ));
        }
        if self.child.is_some() {
            if let Some(child) = self.child.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    self.failed = true;
                    return Err(DisplayError::DecoderFailed(format!(
                        "ffmpeg exited early with {status}"
                    )));
                }
            }
            return Ok(());
        }

        let mut cmd = Command::new(&self.ffmpeg_bin);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        cmd.args(["-hide_banner", "-loglevel", "error"]);
        if self.use_hwaccel {
            cmd.args(["-hwaccel", "auto"]);
        }
        cmd.args([
            "-threads",
            "1",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-f",
            "h264",
            "-i",
            "pipe:0",
            "-vf",
            &format!("scale={}:{}", self.width, self.height),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-flush_packets",
            "1",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(|e| {
            self.failed = true;
            DisplayError::DecoderFailed(format!("Failed to spawn ffmpeg: {e}"))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            self.failed = true;
            DisplayError::DecoderFailed("ffmpeg stdin pipe missing".to_string())
        })?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            self.failed = true;
            DisplayError::DecoderFailed("ffmpeg stdout pipe missing".to_string())
        })?;

        let w = self.width;
        let h = self.height;
        let frame_bytes = (w as usize) * (h as usize) * 4;
        let latest = Arc::clone(&self.latest);
        let handle = thread::spawn(move || {
            let mut buf = vec![0u8; frame_bytes];
            loop {
                match stdout.read_exact(&mut buf) {
                    Ok(()) => {
                        let frame = VideoFrame {
                            width: w,
                            height: h,
                            rgba: buf.clone(),
                        };
                        if let Ok(mut slot) = latest.lock() {
                            // Latest-frame drop-oldest policy keeps display latency near zero.
                            *slot = Some(frame);
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        self.stdin = Some(stdin);
        self.reader_thread = Some(handle);
        self.child = Some(child);
        Ok(())
    }

    fn shutdown(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

impl H264Decoder for FfmpegPipeDecoder {
    fn name(&self) -> &'static str {
        if self.use_hwaccel {
            "ffmpeg-hwaccel"
        } else {
            "ffmpeg-software"
        }
    }

    fn decode(&mut self, nal: &[u8]) -> Result<Option<VideoFrame>, DisplayError> {
        self.ensure_started()?;
        if !nal.is_empty() {
            if let Some(stdin) = self.stdin.as_mut() {
                if let Err(e) = stdin.write_all(nal).and_then(|_| stdin.flush()) {
                    self.failed = true;
                    self.shutdown();
                    return Err(DisplayError::DecoderFailed(format!(
                        "Failed writing H.264 NAL to ffmpeg: {e}"
                    )));
                }
            }
        }
        if let Some(frame) = self.latest.lock().ok().and_then(|mut slot| slot.take()) {
            return Ok(Some(frame));
        }
        if let Some(child) = self.child.as_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                self.failed = true;
                return Err(DisplayError::DecoderFailed(format!(
                    "ffmpeg exited with {status}"
                )));
            }
        }
        Ok(None)
    }
}

impl Drop for FfmpegPipeDecoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn build_default_decoder_chain(width: u32, height: u32) -> DecoderChain {
    let mut decoders: Vec<Box<dyn H264Decoder>> = Vec::new();
    if let Some(ffmpeg) = find_ffmpeg_binary() {
        // Software-first avoids Windows D3D11VA/Linux VAAPI hwaccel surface-download stalls.
        decoders.push(Box::new(FfmpegPipeDecoder::new(
            ffmpeg, width, height, false,
        )));
    }
    decoders.push(Box::new(SoftwareFallbackDecoder));
    DecoderChain::new(decoders).expect("decoder chain always has software fallback")
}
