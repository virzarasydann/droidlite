use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use winit::dpi::LogicalSize;
use winit::event::{ElementState, Event, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowAttributes};

use crate::clipboard::get_host_clipboard;
use crate::decoder::{DecoderChain, VideoFrame};
use crate::input::{ControlMessage, TouchAction};
use crate::render::{render_ui_frame, Canvas, WgpuRenderer};
use crate::stream::{ScrcpyStreamHandle, StreamState};
use crate::{DisplayConfig, DisplayError};

pub const TOOLBAR_HEIGHT_PX: u32 = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarButton {
    Back,
    Home,
    Recents,
    Rotate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateBannerAction {
    Install,
    Dismiss,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateNotification {
    #[default]
    None,
    Available {
        latest_version: String,
        summary: String,
    },
    Downloading {
        version: String,
    },
    InstalledRestartReady {
        version: String,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerEvent {
    Control(ControlMessage),
    DropApk(PathBuf),
    InstallUpdate,
    RunSetupOrStart,
    EnableAccelOnly,
    CloseRequested,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SetupPhase {
    #[default]
    Idle,
    Running {
        step: u8,
        total: u8,
        progress_pct: Option<u8>,
        current_action: String,
        download_target: Option<String>,
    },
    CompletedReady,
    ActionRequired {
        next_step: String,
    },
}

#[derive(Debug, Clone)]
pub struct ViewerStatusInfo {
    pub app_version: String,
    pub is_windows: bool,
    pub accel_ready: bool,
    pub qemu_ready: bool,
    pub image_ready: bool,
    pub vm_running: bool,
    pub adb_ready: bool,
    pub ffmpeg_ready: bool,
    pub scrcpy_ready: bool,
    pub hypervisor_label: String,
    pub host_resources_label: String,
    pub instance_label: String,
    pub display_gpu_label: String,
    pub adb_label: String,
    pub flutter_label: String,
    pub stream_label: String,
    pub vm_state_label: String,
    pub setup_hint: String,
    pub default_download_dir: String,
    pub setup_phase: SetupPhase,
    pub setup_logs: Vec<String>,
}

const MAX_SETUP_LOGS: usize = 24;

impl ViewerStatusInfo {
    pub fn push_log(&mut self, line: impl Into<String>) {
        let trimmed = line.into().trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.setup_logs.push(trimmed);
        if self.setup_logs.len() > MAX_SETUP_LOGS {
            let drain = self.setup_logs.len() - MAX_SETUP_LOGS;
            self.setup_logs.drain(0..drain);
        }
    }

    pub fn push_or_update_progress_log(&mut self, line: impl Into<String>, is_progress: bool) {
        let trimmed = line.into().trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        if is_progress {
            if let Some(last) = self.setup_logs.last_mut() {
                if last.starts_with("[PROG]") {
                    *last = trimmed;
                    return;
                }
            }
        }
        self.push_log(trimmed);
    }
}

impl Default for ViewerStatusInfo {
    fn default() -> Self {
        let default_download_dir = if cfg!(target_os = "windows") {
            r"%LOCALAPPDATA%\DroidLite".to_string()
        } else {
            "~/.local/share/droidlite".to_string()
        };
        Self {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            is_windows: cfg!(target_os = "windows"),
            accel_ready: false,
            qemu_ready: false,
            image_ready: false,
            vm_running: false,
            adb_ready: false,
            ffmpeg_ready: false,
            scrcpy_ready: false,
            hypervisor_label: "WHPX/KVM not detected".to_string(),
            host_resources_label: "RAM/disk standby".to_string(),
            instance_label: "default · 2 vCPU · 1536 MB".to_string(),
            display_gpu_label: "720x1280@320 · hardware3d".to_string(),
            adb_label: "127.0.0.1:5555 · not connected".to_string(),
            flutter_label: "flutter CLI optional".to_string(),
            stream_label: "60 FPS H.264 standby".to_string(),
            vm_state_label: "Need QEMU + Android image".to_string(),
            setup_hint: "Click Auto Setup to install missing tools".to_string(),
            default_download_dir,
            setup_phase: SetupPhase::Idle,
            setup_logs: Vec::new(),
        }
    }
}

pub fn viewport_rect(win_size: (u32, u32), guest_size: (u32, u32)) -> (i32, i32, i32, i32) {
    let w = win_size.0 as i32;
    let h = win_size.1 as i32;
    let tb_h = TOOLBAR_HEIGHT_PX as i32;
    let video_area_h = (h - tb_h).max(100);
    let pad = 12;
    let avail_w = (w - pad * 2).max(40) as f32;
    let avail_h = (video_area_h - pad * 2).max(40) as f32;
    let gw = guest_size.0.max(1) as f32;
    let gh = guest_size.1.max(1) as f32;
    let fit = (avail_w / gw).min(avail_h / gh);
    let sw = (gw * fit).round() as i32;
    let sh = (gh * fit).round() as i32;
    let sx = (w - sw) / 2;
    let sy = (video_area_h - sh) / 2;
    (sx, sy, sw, sh)
}

pub fn card1_top_y(win_size: (u32, u32), guest_size: (u32, u32)) -> i32 {
    let landscape = guest_size.0 > guest_size.1;
    let (_sx, sy, _sw, _sh) = viewport_rect(win_size, guest_size);
    let bar_h = 28;
    let emblem_size = if landscape { 30 } else { 36 };
    let after_header = sy + bar_h + if landscape { 10 } else { 14 } + emblem_size + if landscape { 10 } else { 12 };
    after_header + if landscape { 8 } else { 10 }
}

pub fn enable_accel_button_rect(
    win_size: (u32, u32),
    guest_size: (u32, u32),
) -> (i32, i32, i32, i32) {
    let landscape = guest_size.0 > guest_size.1;
    let (sx, _sy, sw, _sh) = viewport_rect(win_size, guest_size);
    let inner_x = sx + 16;
    let inner_w = (sw - 32).max(100);
    let card_w = if landscape { (inner_w - 8) / 2 } else { inner_w };
    let cy = card1_top_y(win_size, guest_size);
    let btn_w = 88.min(card_w - 16).max(64);
    let btn_h = 20;
    (inner_x + card_w - btn_w - 8, cy + 8, btn_w, btn_h)
}

pub fn hit_test_enable_accel_button(
    win_pos: (f32, f32),
    win_size: (u32, u32),
    guest_size: (u32, u32),
    visible: bool,
) -> Option<bool> {
    if !visible {
        return None;
    }
    let (bx, by, bw, bh) = enable_accel_button_rect(win_size, guest_size);
    let (x, y) = win_pos;
    if x >= bx as f32 && x <= (bx + bw) as f32 && y >= by as f32 && y <= (by + bh) as f32 {
        Some(true)
    } else {
        None
    }
}

pub fn action_button_rect(
    win_size: (u32, u32),
    guest_size: (u32, u32),
    landscape: bool,
) -> (i32, i32, i32, i32) {
    let (sx, sy, sw, sh) = viewport_rect(win_size, guest_size);
    let inner_x = sx + 16;
    let inner_w = (sw - 32).max(100);
    let drop_h = if landscape { 30 } else { 36 };
    let drop_y = sy + sh - drop_h - if landscape { 8 } else { 22 };
    let btn_h = 30;
    let btn_y = drop_y - btn_h - 6;
    (inner_x, btn_y, inner_w, btn_h)
}

pub fn hit_test_action_button(
    win_pos: (f32, f32),
    win_size: (u32, u32),
    guest_size: (u32, u32),
    visible: bool,
) -> Option<bool> {
    if !visible {
        return None;
    }
    let landscape = guest_size.0 > guest_size.1;
    let (bx, by, bw, bh) = action_button_rect(win_size, guest_size, landscape);
    let (x, y) = win_pos;
    if x >= bx as f32 && x <= (bx + bw) as f32 && y >= by as f32 && y <= (by + bh) as f32 {
        Some(true)
    } else {
        None
    }
}

#[derive(Clone)]
pub struct ViewerOptions {
    pub screenshot_path: Option<PathBuf>,
    pub screenshot_frames: u64,
    pub status: ViewerStatusInfo,
    pub stream: Option<Arc<ScrcpyStreamHandle>>,
    pub stream_slot: Option<Arc<Mutex<Option<Arc<ScrcpyStreamHandle>>>>>,
    pub live_status: Option<Arc<Mutex<ViewerStatusInfo>>>,
    pub update_notification: Option<Arc<Mutex<UpdateNotification>>>,
}

impl Default for ViewerOptions {
    fn default() -> Self {
        Self {
            screenshot_path: None,
            screenshot_frames: 120,
            status: ViewerStatusInfo::default(),
            stream: None,
            stream_slot: None,
            live_status: None,
            update_notification: None,
        }
    }
}

pub fn hit_test_update_banner(
    win_pos: (f32, f32),
    win_size: (u32, u32),
    notification: &UpdateNotification,
) -> Option<UpdateBannerAction> {
    if matches!(notification, UpdateNotification::None) || win_size.0 < 220 {
        return None;
    }
    let (x, y) = win_pos;
    if !(44.0..=88.0).contains(&y) {
        return None;
    }
    let w = win_size.0 as f32;
    if x >= w - 42.0 && x <= w - 20.0 {
        return Some(UpdateBannerAction::Dismiss);
    }
    if matches!(notification, UpdateNotification::Available { .. })
        && x >= w - 116.0
        && x <= w - 46.0
    {
        return Some(UpdateBannerAction::Install);
    }
    None
}

pub fn validate_dropped_apk(path: &Path) -> Result<PathBuf, DisplayError> {
    if path.is_dir() {
        return Err(DisplayError::InvalidApk(format!(
            "Dropped path is a directory, not an .apk file: {}",
            path.display()
        )));
    }
    let is_apk = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("apk"));
    if !is_apk {
        return Err(DisplayError::InvalidApk(format!(
            "Only .apk files can be dropped for install, got: {}",
            path.display()
        )));
    }
    Ok(path.to_path_buf())
}

pub fn hit_test_toolbar(win_pos: (f32, f32), win_size: (u32, u32)) -> Option<ToolbarButton> {
    let (win_w, win_h) = win_size;
    if win_w == 0 || win_h < TOOLBAR_HEIGHT_PX {
        return None;
    }
    let (x, y) = win_pos;
    let toolbar_top = (win_h - TOOLBAR_HEIGHT_PX) as f32;
    if x < 0.0 || x >= win_w as f32 || y < toolbar_top || y >= win_h as f32 {
        return None;
    }
    let quarter = win_w as f32 / 4.0;
    let index = (x / quarter).floor() as i32;
    match index {
        0 => Some(ToolbarButton::Back),
        1 => Some(ToolbarButton::Home),
        2 => Some(ToolbarButton::Recents),
        3 => Some(ToolbarButton::Rotate),
        _ => None,
    }
}

pub fn toolbar_button_event(btn: ToolbarButton) -> ViewerEvent {
    match btn {
        ToolbarButton::Back => ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 4,
            down: true,
        }),
        ToolbarButton::Home => ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 3,
            down: true,
        }),
        ToolbarButton::Recents => ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 187,
            down: true,
        }),
        ToolbarButton::Rotate => ViewerEvent::Control(ControlMessage::Rotate),
    }
}

pub fn toolbar_button_release_event(btn: ToolbarButton) -> Option<ViewerEvent> {
    match btn {
        ToolbarButton::Back => Some(ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 4,
            down: false,
        })),
        ToolbarButton::Home => Some(ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 3,
            down: false,
        })),
        ToolbarButton::Recents => Some(ViewerEvent::Control(ControlMessage::Keycode {
            keycode: 187,
            down: false,
        })),
        ToolbarButton::Rotate => None,
    }
}

pub fn map_pointer_to_guest(
    win_pos: (f32, f32),
    win_size: (u32, u32),
    guest_size: (u32, u32),
) -> Option<(u32, u32)> {
    let (win_w, win_h) = win_size;
    let (guest_w, guest_h) = guest_size;
    if win_w == 0 || win_h <= TOOLBAR_HEIGHT_PX || guest_w == 0 || guest_h == 0 {
        return None;
    }

    let area_w = win_w as f32;
    let area_h = (win_h - TOOLBAR_HEIGHT_PX) as f32;
    let scale = (area_w / guest_w as f32).min(area_h / guest_h as f32);
    let draw_w = guest_w as f32 * scale;
    let draw_h = guest_h as f32 * scale;
    let off_x = (area_w - draw_w) / 2.0;
    let off_y = (area_h - draw_h) / 2.0;

    let (px, py) = win_pos;
    if px < off_x || px > off_x + draw_w || py < off_y || py > off_y + draw_h {
        return None;
    }

    let norm_x = ((px - off_x) / draw_w).clamp(0.0, 1.0);
    let norm_y = ((py - off_y) / draw_h).clamp(0.0, 1.0);
    let gx = (norm_x * guest_w as f32).round().min(guest_w as f32) as u32;
    let gy = (norm_y * guest_h as f32).round().min(guest_h as f32) as u32;
    Some((gx, gy))
}

pub fn should_redraw_frame(
    capture_mode: bool,
    dirty: bool,
    has_new_video_frame: bool,
    has_live_frame: bool,
    is_setup_running: bool,
) -> bool {
    capture_mode || dirty || has_new_video_frame || (!has_live_frame && is_setup_running)
}

pub fn run_viewer(
    cfg: DisplayConfig,
    decoder: DecoderChain,
    on_event: Box<dyn FnMut(ViewerEvent) + Send>,
) -> Result<(), DisplayError> {
    run_viewer_with_options(cfg, decoder, ViewerOptions::default(), on_event)
}

pub fn run_viewer_with_options(
    _cfg: DisplayConfig,
    _decoder: DecoderChain,
    options: ViewerOptions,
    mut on_event: Box<dyn FnMut(ViewerEvent) + Send>,
) -> Result<(), DisplayError> {
    let mut builder = EventLoop::builder();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        if options.screenshot_path.is_some() {
            builder.with_activate_ignoring_other_apps(false);
        }
    }
    let event_loop = builder
        .build()
        .map_err(|e| DisplayError::Io(format!("Failed to create event loop: {e}")))?;
    event_loop.set_control_flow(ControlFlow::Poll);

    let capture_mode = options.screenshot_path.is_some();
    let mut attrs = WindowAttributes::default()
        .with_title("DroidLite — AOSP 13 x86_64")
        .with_inner_size(LogicalSize::new(420.0, 700.0));
    if capture_mode {
        attrs = attrs.with_active(false);
        #[cfg(target_os = "windows")]
        {
            use winit::window::WindowLevel;
            attrs = attrs.with_window_level(WindowLevel::AlwaysOnBottom);
        }
    }

    #[allow(deprecated)]
    let window: &'static Window = Box::leak(Box::new(
        event_loop
            .create_window(attrs)
            .map_err(|e| DisplayError::Io(format!("Failed to create window: {e}")))?,
    ));

    let init_size = window.inner_size();
    let mut renderer = WgpuRenderer::new(window, init_size.width, init_size.height)?;
    let mut canvas = Canvas::new(init_size.width.max(1), init_size.height.max(1));

    let mut guest_size = (720u32, 1280u32);
    let mut landscape = false;
    let mut cursor_pos = (0.0f32, 0.0f32);
    let mut pointer_down = false;
    let mut modifiers = ModifiersState::empty();
    let mut hovered_btn = None;
    let mut active_btn = None;
    let mut toast: Option<String> = None;
    let mut frame_idx: u64 = 0;
    let mut current_live_frame: Option<VideoFrame> = None;
    let mut last_frame_seq: u64 = 0;
    let mut dirty = true;
    let mut last_stream_state = StreamState::Standby;
    let mut last_update_note = UpdateNotification::None;
    let mut last_status_sig: (bool, String, String, usize, Option<String>, SetupPhase) = (
        false,
        String::new(),
        String::new(),
        0,
        None,
        SetupPhase::Idle,
    );
    let first_err: Arc<Mutex<Option<DisplayError>>> = Arc::new(Mutex::new(None));
    let first_err_cb = Arc::clone(&first_err);
    let screenshot_path = options.screenshot_path.clone();
    let screenshot_frames = options.screenshot_frames.max(1);
    let mut status = options.status.clone();
    let live_status_opt = options.live_status.clone();
    let update_note_opt = options.update_notification.clone();
    let stream_slot_opt = options.stream_slot.clone();
    let mut stream_opt = options.stream.clone();

    let dispatch_control = |msg: ControlMessage, stream_ref: &Option<Arc<ScrcpyStreamHandle>>| {
        if let Some(stream) = stream_ref {
            let _ = stream.send_control(&msg);
        }
        msg
    };

    #[allow(deprecated)]
    let loop_res = event_loop.run(move |event, elwt| match event {
        Event::WindowEvent { event, .. } => match event {
            WindowEvent::CloseRequested => {
                on_event(ViewerEvent::CloseRequested);
                elwt.exit();
            }
            WindowEvent::Resized(new_size) => {
                renderer.resize(new_size.width, new_size.height);
                canvas.resize(new_size.width, new_size.height);
                dirty = true;
                window.request_redraw();
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                modifiers = new_mods.state();
            }
            WindowEvent::CursorMoved { position, .. } => {
                cursor_pos = (position.x as f32, position.y as f32);
                let size = window.inner_size();
                let win_size = (size.width, size.height);
                let new_hover = hit_test_toolbar(cursor_pos, win_size);
                if new_hover != hovered_btn {
                    hovered_btn = new_hover;
                    dirty = true;
                }
                if pointer_down {
                    if let Some((gx, gy)) = map_pointer_to_guest(cursor_pos, win_size, guest_size) {
                        let msg = dispatch_control(
                            ControlMessage::Touch {
                                action: TouchAction::Move,
                                x: gx,
                                y: gy,
                                width: guest_size.0 as u16,
                                height: guest_size.1 as u16,
                            },
                            &stream_opt,
                        );
                        on_event(ViewerEvent::Control(msg));
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let size = window.inner_size();
                let win_size = (size.width, size.height);
                if let Some((gx, gy)) = map_pointer_to_guest(cursor_pos, win_size, guest_size) {
                    let (dx, dy) = match delta {
                        MouseScrollDelta::LineDelta(x, y) => {
                            ((x * 1.0).round() as i16, (y * 1.0).round() as i16)
                        }
                        MouseScrollDelta::PixelDelta(pos) => (
                            (pos.x / 20.0).round().clamp(-16.0, 16.0) as i16,
                            (pos.y / 20.0).round().clamp(-16.0, 16.0) as i16,
                        ),
                    };
                    if dx != 0 || dy != 0 {
                        let msg = dispatch_control(
                            ControlMessage::Scroll {
                                x: gx,
                                y: gy,
                                width: guest_size.0 as u16,
                                height: guest_size.1 as u16,
                                dx,
                                dy,
                            },
                            &stream_opt,
                        );
                        on_event(ViewerEvent::Control(msg));
                    }
                }
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                dirty = true;
                let size = window.inner_size();
                let win_size = (size.width, size.height);
                match state {
                    ElementState::Pressed => {
                        if let Some(ref note_arc) = update_note_opt {
                            let current_note = note_arc
                                .lock()
                                .map(|n| n.clone())
                                .unwrap_or(UpdateNotification::None);
                            if let Some(action) =
                                hit_test_update_banner(cursor_pos, win_size, &current_note)
                            {
                                match action {
                                    UpdateBannerAction::Install => {
                                        if let UpdateNotification::Available {
                                            latest_version, ..
                                        } = current_note
                                        {
                                            if let Ok(mut slot) = note_arc.lock() {
                                                *slot = UpdateNotification::Downloading {
                                                    version: latest_version,
                                                };
                                            }
                                            on_event(ViewerEvent::InstallUpdate);
                                        }
                                    }
                                    UpdateBannerAction::Dismiss => {
                                        if let Ok(mut slot) = note_arc.lock() {
                                            *slot = UpdateNotification::None;
                                        }
                                    }
                                }
                                return;
                            }
                        }
                        if let Some(btn) = hit_test_toolbar(cursor_pos, win_size) {
                            active_btn = Some(btn);
                            if btn == ToolbarButton::Rotate {
                                landscape = !landscape;
                                guest_size = if landscape { (1280, 720) } else { (720, 1280) };
                                toast = Some(format!(
                                    "Rotated: {}x{}",
                                    guest_size.0, guest_size.1
                                ));
                            } else {
                                toast = Some(format!("Key: {btn:?}"));
                            }
                            let ev = toolbar_button_event(btn);
                            if let ViewerEvent::Control(ref msg) = ev {
                                if let Some(stream) = &stream_opt {
                                    let _ = stream.send_control(msg);
                                }
                            }
                            on_event(ev);
                            if let Some(rel_ev) = toolbar_button_release_event(btn) {
                                if let ViewerEvent::Control(ref msg) = rel_ev {
                                    if let Some(stream) = &stream_opt {
                                        let _ = stream.send_control(msg);
                                    }
                                }
                                on_event(rel_ev);
                            }
                        } else if current_live_frame.is_none()
                            && hit_test_enable_accel_button(
                                cursor_pos,
                                win_size,
                                guest_size,
                                !status.accel_ready,
                            ) == Some(true)
                        {
                            if matches!(status.setup_phase, SetupPhase::Running { .. }) {
                                toast = Some("ALREADY RUNNING - PLEASE WAIT".to_string());
                            } else {
                                toast = Some("CHECKING / ENABLING KVM/WHPX...".to_string());
                                on_event(ViewerEvent::EnableAccelOnly);
                            }
                        } else if current_live_frame.is_none()
                            && hit_test_action_button(
                                cursor_pos,
                                win_size,
                                guest_size,
                                !status.vm_running,
                            ) == Some(true)
                        {
                            if matches!(status.setup_phase, SetupPhase::Running { .. }) {
                                toast = Some("SETUP ALREADY RUNNING - PLEASE WAIT".to_string());
                            } else {
                                toast = Some("STARTING REALTIME SETUP...".to_string());
                                on_event(ViewerEvent::RunSetupOrStart);
                            }
                        } else if let Some((gx, gy)) =
                            map_pointer_to_guest(cursor_pos, win_size, guest_size)
                        {
                            pointer_down = true;
                            toast = Some(format!("Tap ({gx}, {gy})"));
                            let msg = dispatch_control(
                                ControlMessage::Touch {
                                    action: TouchAction::Down,
                                    x: gx,
                                    y: gy,
                                    width: guest_size.0 as u16,
                                    height: guest_size.1 as u16,
                                },
                                &stream_opt,
                            );
                            on_event(ViewerEvent::Control(msg));
                        }
                    }
                    ElementState::Released => {
                        active_btn = None;
                        if pointer_down {
                            pointer_down = false;
                            if let Some((gx, gy)) =
                                map_pointer_to_guest(cursor_pos, win_size, guest_size)
                            {
                                let msg = dispatch_control(
                                    ControlMessage::Touch {
                                        action: TouchAction::Up,
                                        x: gx,
                                        y: gy,
                                        width: guest_size.0 as u16,
                                        height: guest_size.1 as u16,
                                    },
                                    &stream_opt,
                                );
                                on_event(ViewerEvent::Control(msg));
                            }
                        }
                    }
                }
            }
            WindowEvent::KeyboardInput { event: key_ev, .. } => {
                dirty = true;
                let pressed = key_ev.state == ElementState::Pressed;
                let ctrl = modifiers.control_key() || modifiers.super_key();
                if pressed && ctrl {
                    if let Key::Character(ref ch) = key_ev.logical_key {
                        if ch.eq_ignore_ascii_case("v") {
                            if let Some(clip) = get_host_clipboard() {
                                toast = Some("Clipboard pasted".to_string());
                                let msg = dispatch_control(
                                    ControlMessage::SetClipboard {
                                        text: clip,
                                        paste: true,
                                    },
                                    &stream_opt,
                                );
                                on_event(ViewerEvent::Control(msg));
                                return;
                            }
                        }
                    }
                }
                let mapped_keycode = match key_ev.logical_key {
                    Key::Named(NamedKey::Escape) => Some((4u32, "Back")),
                    Key::Named(NamedKey::Home) => Some((3u32, "Home")),
                    Key::Named(NamedKey::Backspace) => Some((67u32, "Backspace")),
                    Key::Named(NamedKey::Enter) => Some((66u32, "Enter")),
                    Key::Named(NamedKey::Tab) => Some((61u32, "Tab")),
                    Key::Named(NamedKey::ArrowUp) => Some((19u32, "Up")),
                    Key::Named(NamedKey::ArrowDown) => Some((20u32, "Down")),
                    Key::Named(NamedKey::ArrowLeft) => Some((21u32, "Left")),
                    Key::Named(NamedKey::ArrowRight) => Some((22u32, "Right")),
                    _ => None,
                };
                if let Some((keycode, label)) = mapped_keycode {
                    if pressed && matches!(keycode, 3 | 4) {
                        toast = Some(format!("Key: {label}"));
                    }
                    let msg = dispatch_control(
                        ControlMessage::Keycode {
                            keycode,
                            down: pressed,
                        },
                        &stream_opt,
                    );
                    on_event(ViewerEvent::Control(msg));
                } else if pressed && !ctrl {
                    if let Some(txt) = key_ev.text.as_deref() {
                        if !txt.is_empty() && !txt.chars().all(|c| c.is_control()) {
                            if let Some(stream) = &stream_opt {
                                let _ = stream.send_text(txt);
                            }
                        }
                    }
                }
            }
            WindowEvent::DroppedFile(path) => {
                dirty = true;
                match validate_dropped_apk(&path) {
                    Ok(valid) => {
                        toast = Some(format!(
                            "APK queued: {}",
                            valid.file_name().and_then(|n| n.to_str()).unwrap_or("app.apk")
                        ));
                        on_event(ViewerEvent::DropApk(valid));
                    }
                    Err(e) => {
                        toast = Some(format!("Rejected: {}", e));
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(ref live_arc) = live_status_opt {
                    if let Ok(guard) = live_arc.lock() {
                        status = guard.clone();
                    }
                }
                if stream_opt.is_none() {
                    if let Some(ref slot) = stream_slot_opt {
                        if let Ok(guard) = slot.lock() {
                            if let Some(ref handle) = *guard {
                                stream_opt = Some(Arc::clone(handle));
                            }
                        }
                    }
                }
                let update_note = update_note_opt
                    .as_ref()
                    .and_then(|n| n.lock().ok().map(|g| g.clone()))
                    .unwrap_or(UpdateNotification::None);
                let mut has_new_video_frame = false;
                let stream_state = if let Some(stream) = &stream_opt {
                    if let Some((seq, frame)) = stream.take_if_newer(last_frame_seq) {
                        last_frame_seq = seq;
                        guest_size = (frame.width.max(1), frame.height.max(1));
                        landscape = guest_size.0 > guest_size.1;
                        current_live_frame = Some(frame);
                        has_new_video_frame = true;
                    }
                    stream.state()
                } else {
                    StreamState::Standby
                };

                let status_sig = (
                    status.vm_running,
                    status.vm_state_label.clone(),
                    status.adb_label.clone(),
                    status.setup_logs.len(),
                    status.setup_logs.last().cloned(),
                    status.setup_phase.clone(),
                );
                if stream_state != last_stream_state
                    || update_note != last_update_note
                    || status_sig != last_status_sig
                {
                    dirty = true;
                }
                let is_setup_running = matches!(status.setup_phase, SetupPhase::Running { .. });
                if !should_redraw_frame(
                    capture_mode,
                    dirty,
                    has_new_video_frame,
                    current_live_frame.is_some(),
                    is_setup_running,
                ) {
                    return;
                }

                render_ui_frame(
                    &mut canvas,
                    &status,
                    guest_size,
                    hovered_btn,
                    active_btn,
                    toast.as_deref(),
                    frame_idx,
                    landscape,
                    current_live_frame.as_ref(),
                    &stream_state,
                    &update_note,
                );
                last_stream_state = stream_state;
                last_update_note = update_note;
                last_status_sig = status_sig;
                dirty = false;
                if let Err(e) = renderer.render(&canvas) {
                    if let Ok(mut slot) = first_err_cb.lock() {
                        *slot = Some(e);
                    }
                    elwt.exit();
                    return;
                }
                frame_idx += 1;
                if let Some(ref target_path) = screenshot_path {
                    if frame_idx >= screenshot_frames {
                        if let Err(e) = renderer.capture_png(&canvas, target_path) {
                            if let Ok(mut slot) = first_err_cb.lock() {
                                *slot = Some(e);
                            }
                        }
                        elwt.exit();
                    }
                }
            }
            _ => {}
        },
        Event::AboutToWait => {
            if capture_mode {
                elwt.set_control_flow(ControlFlow::Poll);
            } else {
                elwt.set_control_flow(ControlFlow::WaitUntil(
                    Instant::now() + Duration::from_millis(16),
                ));
            }
            window.request_redraw();
        }
        _ => {}
    });

    if let Ok(mut slot) = first_err.lock() {
        if let Some(err) = slot.take() {
            return Err(err);
        }
    }
    loop_res.map_err(|e| DisplayError::Io(format!("Event loop error: {e}")))
}
