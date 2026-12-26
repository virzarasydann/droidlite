pub mod clipboard;
pub mod decoder;
pub mod ffmpeg_decoder;
pub mod input;
pub mod render;
pub mod scrcpy;
pub mod stream;
pub mod viewer;

pub use clipboard::{get_host_clipboard, set_host_clipboard};
pub use decoder::{DecoderChain, H264Decoder, SoftwareFallbackDecoder, VideoFrame};
pub use ffmpeg_decoder::{build_default_decoder_chain, find_ffmpeg_binary, FfmpegPipeDecoder};
pub use input::{
    encode_control_message, encode_scrcpy_v2_control, encode_scrcpy_v2_text, ControlMessage,
    TouchAction,
};
pub use scrcpy::{
    build_scrcpy_launch_args, find_scrcpy_server_jar, parse_scrcpy_video_header,
    start_scrcpy_session, DisplayConfig, ScrcpyServerProcess, ScrcpySession, VideoStreamHeader,
};
pub use stream::{parse_raw_screencap, DecoderFactory, ScrcpyStreamHandle, StreamState};
pub use viewer::{
    enable_accel_button_rect, hit_test_action_button, hit_test_enable_accel_button,
    hit_test_toolbar, hit_test_update_banner, map_pointer_to_guest, run_viewer,
    run_viewer_with_options, should_redraw_frame, toolbar_button_event,
    toolbar_button_release_event, validate_dropped_apk, SetupPhase,
    ToolbarButton, UpdateBannerAction, UpdateNotification, ViewerEvent, ViewerOptions,
    ViewerStatusInfo, TOOLBAR_HEIGHT_PX,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum DisplayError {
    #[error("Invalid video stream header: {0}")]
    InvalidHeader(String),
    #[error("Invalid APK drop: {0}")]
    InvalidApk(String),
    #[error("Decoder failed: {0}")]
    DecoderFailed(String),
    #[error("Display I/O error: {0}")]
    Io(String),
}
