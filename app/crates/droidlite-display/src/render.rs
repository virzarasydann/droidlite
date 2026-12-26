use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;

use winit::window::Window;

use crate::decoder::VideoFrame;
use crate::stream::StreamState;
use crate::viewer::{
    action_button_rect, card1_top_y, enable_accel_button_rect, viewport_rect, SetupPhase,
    ToolbarButton, UpdateNotification, ViewerStatusInfo, TOOLBAR_HEIGHT_PX,
};
use crate::DisplayError;

#[derive(Clone, Copy)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

// Color palette: deep graphite Android studio surface with mint-teal primary accent.
const BG_WINDOW: Color = Color::rgb(13, 17, 23);
const BG_BEZEL: Color = Color::rgb(17, 22, 30);
const BG_SCREEN_TOP: Color = Color::rgb(18, 25, 36);
const BG_SCREEN_BOT: Color = Color::rgb(11, 16, 24);
const BG_STATUS_BAR: Color = Color::rgb(10, 14, 21);
const BG_CARD: Color = Color::rgb(23, 31, 44);
const BG_CARD_ALT: Color = Color::rgb(19, 27, 39);
const BG_TOOLBAR: Color = Color::rgb(16, 21, 29);
const BG_TOOLBAR_HOVER: Color = Color::rgb(31, 42, 58);
const BORDER_SUBTLE: Color = Color::rgb(42, 56, 76);
const BORDER_ACCENT: Color = Color::rgb(45, 212, 161);
const TEXT_PRIMARY: Color = Color::rgb(236, 242, 249);
const TEXT_SECONDARY: Color = Color::rgb(148, 165, 189);
const TEXT_MUTED: Color = Color::rgb(104, 121, 145);
const ACCENT_MINT: Color = Color::rgb(52, 211, 153);
const ACCENT_CYAN: Color = Color::rgb(56, 189, 248);
const ACCENT_AMBER: Color = Color::rgb(251, 191, 36);
const ACCENT_ROSE: Color = Color::rgb(251, 113, 133);

pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; (width * height * 4) as usize],
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width != w || self.height != h {
            self.width = w;
            self.height = h;
            self.pixels.resize((w * h * 4) as usize, 0);
        }
    }

    pub fn fill(&mut self, c: Color) {
        for chunk in self.pixels.chunks_exact_mut(4) {
            chunk[0] = c.r;
            chunk[1] = c.g;
            chunk[2] = c.b;
            chunk[3] = c.a;
        }
    }

    pub fn fill_vertical_gradient(&mut self, x: i32, y: i32, w: i32, h: i32, top: Color, bot: Color) {
        let x0 = x.max(0) as u32;
        let y0 = y.max(0) as u32;
        let x1 = (x + w).min(self.width as i32).max(0) as u32;
        let y1 = (y + h).min(self.height as i32).max(0) as u32;
        let denom = (y1.saturating_sub(y0)).max(1) as f32;
        for py in y0..y1 {
            let t = (py - y0) as f32 / denom;
            let c = Color::rgb(
                lerp_u8(top.r, bot.r, t),
                lerp_u8(top.g, bot.g, t),
                lerp_u8(top.b, bot.b, t),
            );
            for px in x0..x1 {
                self.set_pixel(px, py, c);
            }
        }
    }

    #[inline]
    pub fn set_pixel(&mut self, x: u32, y: u32, c: Color) {
        if x >= self.width || y >= self.height {
            return;
        }
        let idx = ((y * self.width + x) * 4) as usize;
        if c.a == 255 {
            self.pixels[idx] = c.r;
            self.pixels[idx + 1] = c.g;
            self.pixels[idx + 2] = c.b;
            self.pixels[idx + 3] = 255;
        } else if c.a > 0 {
            let a = c.a as f32 / 255.0;
            let inv = 1.0 - a;
            self.pixels[idx] = (c.r as f32 * a + self.pixels[idx] as f32 * inv) as u8;
            self.pixels[idx + 1] = (c.g as f32 * a + self.pixels[idx + 1] as f32 * inv) as u8;
            self.pixels[idx + 2] = (c.b as f32 * a + self.pixels[idx + 2] as f32 * inv) as u8;
            self.pixels[idx + 3] = 255;
        }
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Color) {
        let x0 = x.max(0) as u32;
        let y0 = y.max(0) as u32;
        let x1 = (x + w).min(self.width as i32).max(0) as u32;
        let y1 = (y + h).min(self.height as i32).max(0) as u32;
        for py in y0..y1 {
            for px in x0..x1 {
                self.set_pixel(px, py, c);
            }
        }
    }

    pub fn fill_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, c: Color) {
        if w <= 0 || h <= 0 {
            return;
        }
        let rad = r.clamp(0, (w.min(h)) / 2);
        let r2 = (rad * rad) as f32;
        for dy in 0..h {
            let py = y + dy;
            if py < 0 || py >= self.height as i32 {
                continue;
            }
            for dx in 0..w {
                let px = x + dx;
                if px < 0 || px >= self.width as i32 {
                    continue;
                }
                let cx = if dx < rad {
                    rad - 1 - dx
                } else if dx >= w - rad {
                    dx - (w - rad)
                } else {
                    0
                };
                let cy = if dy < rad {
                    rad - 1 - dy
                } else if dy >= h - rad {
                    dy - (h - rad)
                } else {
                    0
                };
                if cx == 0 || cy == 0 || ((cx * cx + cy * cy) as f32) <= r2 {
                    self.set_pixel(px as u32, py as u32, c);
                }
            }
        }
    }

    pub fn stroke_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, t: i32, c: Color) {
        self.fill_rounded_rect(x, y, w, t, r.min(t), c);
        self.fill_rounded_rect(x, y + h - t, w, t, r.min(t), c);
        self.fill_rounded_rect(x, y, t, h, r.min(t), c);
        self.fill_rounded_rect(x + w - t, y, t, h, r.min(t), c);
    }

    pub fn fill_circle(&mut self, cx: i32, cy: i32, r: i32, c: Color) {
        let r2 = r * r;
        for dy in -r..=r {
            let py = cy + dy;
            if py < 0 || py >= self.height as i32 {
                continue;
            }
            for dx in -r..=r {
                let px = cx + dx;
                if px < 0 || px >= self.width as i32 {
                    continue;
                }
                if dx * dx + dy * dy <= r2 {
                    self.set_pixel(px as u32, py as u32, c);
                }
            }
        }
    }

    pub fn stroke_circle(&mut self, cx: i32, cy: i32, r: i32, thickness: i32, c: Color) {
        let outer = r * r;
        let inner = (r - thickness).max(0) * (r - thickness).max(0);
        for dy in -r..=r {
            let py = cy + dy;
            if py < 0 || py >= self.height as i32 {
                continue;
            }
            for dx in -r..=r {
                let px = cx + dx;
                if px < 0 || px >= self.width as i32 {
                    continue;
                }
                let d = dx * dx + dy * dy;
                if d <= outer && d >= inner {
                    self.set_pixel(px as u32, py as u32, c);
                }
            }
        }
    }

    pub fn draw_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, thickness: i32, c: Color) {
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
        let half = thickness / 2;
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let px = x0 as f32 + (x1 - x0) as f32 * t;
            let py = y0 as f32 + (y1 - y0) as f32 * t;
            self.fill_rect(px.round() as i32 - half, py.round() as i32 - half, thickness, thickness, c);
        }
    }

    pub fn draw_text(&mut self, x: i32, y: i32, text: &str, scale: i32, c: Color) {
        let mut cursor_x = x;
        let step = 6 * scale;
        for ch in text.chars() {
            if ch == '\n' {
                cursor_x = x;
                continue;
            }
            let glyph = glyph_5x7(ch);
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if (bits >> (4 - col)) & 1 == 1 {
                        self.fill_rect(
                            cursor_x + col * scale,
                            y + (row as i32) * scale,
                            scale,
                            scale,
                            c,
                        );
                    }
                }
            }
            cursor_x += step;
        }
    }

    pub fn draw_text_clipped(&mut self, x: i32, y: i32, max_w: i32, text: &str, scale: i32, c: Color) {
        let max_chars = (max_w / (6 * scale).max(1)).max(0) as usize;
        if text.chars().count() <= max_chars {
            self.draw_text(x, y, text, scale, c);
            return;
        }
        if max_chars <= 2 {
            return;
        }
        let mut clipped: String = text.chars().take(max_chars - 2).collect();
        clipped.push_str("..");
        self.draw_text(x, y, &clipped, scale, c);
    }

    pub fn text_width(text: &str, scale: i32) -> i32 {
        let len = text.chars().count() as i32;
        if len == 0 {
            0
        } else {
            len * 6 * scale - scale
        }
    }
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t).clamp(0.0, 255.0) as u8
}

#[allow(clippy::too_many_arguments)]
pub fn render_ui_frame(
    canvas: &mut Canvas,
    status: &ViewerStatusInfo,
    guest_size: (u32, u32),
    hovered_btn: Option<ToolbarButton>,
    active_btn: Option<ToolbarButton>,
    toast: Option<&str>,
    frame_idx: u64,
    landscape: bool,
    live_frame: Option<&VideoFrame>,
    stream_state: &StreamState,
    update_notification: &UpdateNotification,
) {
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    let tb_h = TOOLBAR_HEIGHT_PX as i32;

    canvas.fill(BG_WINDOW);

    // Compute fitted phone viewport rectangle matching viewer hit-testing exactly.
    let (sx, sy, sw, sh) = viewport_rect((canvas.width, canvas.height), guest_size);

    // Phone bezel & subtle glow border.
    canvas.fill_rounded_rect(sx - 4, sy - 4, sw + 8, sh + 8, 16, BG_BEZEL);
    canvas.stroke_rounded_rect(sx - 4, sy - 4, sw + 8, sh + 8, 16, 2, BORDER_SUBTLE);

    if let Some(frame) = live_frame {
        blit_rgba_scaled(canvas, frame, sx, sy, sw, sh);
        // Subtle live FPS pill in top-right corner of the video frame.
        let (badge, dot_color) = match stream_state {
            StreamState::Live { fps, decoder, .. } if decoder == "adb-live" => {
                let lbl = if *fps > 0.5 {
                    format!("FALLBACK {:.0} FPS", fps)
                } else {
                    "FALLBACK".to_string()
                };
                (lbl, ACCENT_AMBER)
            }
            StreamState::Live { fps, .. } => {
                let lbl = if *fps > 0.5 {
                    format!("LIVE {:.0} FPS", fps)
                } else {
                    "LIVE H.264".to_string()
                };
                (lbl, ACCENT_MINT)
            }
            _ => ("LIVE H.264".to_string(), ACCENT_MINT),
        };
        let bw = Canvas::text_width(&badge, 1) + 18;
        let bx = (sx + sw - bw - 8).max(sx + 6);
        let by = sy + 8;
        canvas.fill_rounded_rect(bx, by, bw, 18, 9, Color::rgba(10, 14, 21, 210));
        canvas.fill_circle(bx + 8, by + 9, 3, dot_color);
        canvas.draw_text(bx + 14, by + 6, &badge, 1, TEXT_PRIMARY);

        if let Some(msg) = toast {
            let toast_w = (sw - 24).max(100);
            let toast_h = 26;
            let tx = sx + (sw - toast_w) / 2;
            let ty = sy + sh - toast_h - 10;
            canvas.fill_rounded_rect(tx, ty, toast_w, toast_h, 8, Color::rgba(14, 42, 36, 230));
            canvas.stroke_rounded_rect(tx, ty, toast_w, toast_h, 8, 1, ACCENT_MINT);
            canvas.draw_text_clipped(tx + 10, ty + 9, toast_w - 20, msg, 1, TEXT_PRIMARY);
        }

        draw_update_banner(canvas, w, update_notification);
        draw_bottom_toolbar(canvas, w, h, tb_h, hovered_btn, active_btn);
        return;
    }

    // Guest screen background gradient.
    canvas.fill_vertical_gradient(sx, sy, sw, sh, BG_SCREEN_TOP, BG_SCREEN_BOT);

    // Top Android status bar.
    let bar_h = 28;
    canvas.fill_rect(sx, sy, sw, bar_h, BG_STATUS_BAR);
    let top_status = format!("AOSP 13  x86_64  v{}", status.app_version);
    canvas.draw_text_clipped(sx + 12, sy + 9, sw - 78, &top_status, 1, TEXT_SECONDARY);

    // virt_wifi signal bars + battery icon.
    let icon_x = sx + sw - 54;
    for i in 0..4 {
        let bh = 4 + i * 2;
        canvas.fill_rect(icon_x + i * 5, sy + 18 - bh, 3, bh, ACCENT_MINT);
    }
    canvas.stroke_rounded_rect(icon_x + 26, sy + 9, 18, 10, 2, 1, TEXT_SECONDARY);
    canvas.fill_rect(icon_x + 28, sy + 11, 13, 6, ACCENT_MINT);
    canvas.fill_rect(icon_x + 44, sy + 12, 2, 4, TEXT_SECONDARY);

    // Inner layout adapts cleanly between portrait and landscape (fits 768p laptops).
    let inner_x = sx + 16;
    let inner_w = (sw - 32).max(100);
    let mut cy = sy + bar_h + if landscape { 10 } else { 14 };

    // DroidLite emblem + header.
    let emblem_size = if landscape { 30 } else { 36 };
    canvas.fill_rounded_rect(inner_x, cy, emblem_size, emblem_size, 10, Color::rgb(18, 56, 48));
    canvas.stroke_rounded_rect(inner_x, cy, emblem_size, emblem_size, 10, 2, ACCENT_MINT);
    let ex = inner_x + emblem_size / 2;
    let ey = cy + emblem_size / 2 + 2;
    canvas.fill_circle(ex, ey, emblem_size / 4, ACCENT_MINT);
    canvas.fill_rect(ex - emblem_size / 4, ey, emblem_size / 2, emblem_size / 4, Color::rgb(18, 56, 48));
    canvas.fill_rect(ex - emblem_size / 4, ey, emblem_size / 2, emblem_size / 5, ACCENT_MINT);
    canvas.fill_circle(ex - 4, ey - 3, 2, BG_SCREEN_TOP);
    canvas.fill_circle(ex + 4, ey - 3, 2, BG_SCREEN_TOP);

    let title_x = inner_x + emblem_size + 12;
    canvas.draw_text(title_x, cy + 3, "DROIDLITE", 2, TEXT_PRIMARY);
    canvas.draw_text_clipped(
        title_x,
        cy + 22,
        inner_w - emblem_size - 14,
        "No GApps · Light Dev VM",
        1,
        TEXT_MUTED,
    );

    // Animated pulse pill showing real VM readiness (never misleading green when VM isn't running).
    let pulse_on = (frame_idx / 24) % 2 == 0;
    let (pill_text, pill_color) = if status.vm_running {
        (
            "VM LIVE",
            if pulse_on { ACCENT_MINT } else { Color::rgb(34, 155, 114) },
        )
    } else if status.accel_ready && status.qemu_ready && status.image_ready {
        (
            "READY",
            if pulse_on { ACCENT_CYAN } else { Color::rgb(35, 130, 185) },
        )
    } else {
        (
            "SETUP NEEDED",
            if pulse_on { ACCENT_AMBER } else { Color::rgb(185, 140, 24) },
        )
    };
    let pill_w = Canvas::text_width(pill_text, 1) + 22;
    let pill_x = inner_x + inner_w - pill_w;
    if pill_x > title_x + 110 {
        canvas.fill_rounded_rect(pill_x, cy + 6, pill_w, 20, 10, Color::rgb(26, 36, 50));
        canvas.fill_circle(pill_x + 9, cy + 16, 3, pill_color);
        canvas.draw_text(pill_x + 16, cy + 12, pill_text, 1, TEXT_PRIMARY);
    }

    cy += emblem_size + if landscape { 10 } else { 12 };

    // Hero divider line.
    canvas.fill_rect(inner_x, cy, inner_w, 1, BORDER_SUBTLE);
    cy = card1_top_y((canvas.width, canvas.height), guest_size);

    let vm_engine_line = format!(
        "QEMU {}   IMAGE {}",
        if status.qemu_ready { "OK" } else { "MISSING" },
        if status.image_ready { "OK" } else { "MISSING" },
    );

    // 4 telemetry/readiness cards (1 column in portrait, 2x2 grid in landscape).
    let cards: [(&str, &str, &str, Color); 4] = [
        (
            "HYPERVISOR & HOST",
            &status.hypervisor_label,
            &status.host_resources_label,
            if status.accel_ready { ACCENT_MINT } else { ACCENT_AMBER },
        ),
        (
            "VM ENGINE & IMAGE",
            &vm_engine_line,
            &status.display_gpu_label,
            if status.qemu_ready && status.image_ready {
                ACCENT_MINT
            } else {
                ACCENT_ROSE
            },
        ),
        (
            "ADB & FLUTTER BRIDGE",
            &status.adb_label,
            &status.flutter_label,
            if status.vm_running && status.adb_ready {
                ACCENT_MINT
            } else {
                ACCENT_AMBER
            },
        ),
        (
            "STREAM & VM STATUS",
            &status.stream_label,
            &status.vm_state_label,
            if status.vm_running {
                ACCENT_MINT
            } else if status.ffmpeg_ready && status.scrcpy_ready {
                ACCENT_CYAN
            } else {
                ACCENT_AMBER
            },
        ),
    ];

    let (btn_x, btn_y, btn_w, btn_h) =
        action_button_rect((canvas.width, canvas.height), guest_size, landscape);
    let drop_h = if landscape { 30 } else { 36 };
    let drop_y = sy + sh - drop_h - if landscape { 8 } else { 22 };

    if landscape {
        let gap = 6;
        let card_w = (inner_w - gap) / 2;
        let card_h = ((btn_y - cy - 72) / 2).clamp(44, 62);
        for (idx, (kicker, line1, line2, dot)) in cards.iter().enumerate() {
            let col = (idx % 2) as i32;
            let row = (idx / 2) as i32;
            let cx = inner_x + col * (card_w + gap);
            let ry = cy + row * (card_h + gap);
            draw_info_card(canvas, cx, ry, card_w, card_h, kicker, line1, line2, *dot, idx % 2 == 0);
        }
        let log_y = cy + card_h * 2 + gap + 6;
        let log_h = btn_y - log_y - 6;
        if log_h >= 42 {
            draw_realtime_log_panel(canvas, inner_x, log_y, inner_w, log_h, status, frame_idx);
        }
    } else {
        let gap = 6;
        let reserved_log_h = 132;
        let max_cards_h = (btn_y - cy - reserved_log_h - gap * 3).max(180);
        let card_h = (max_cards_h / 4).clamp(45, 58);
        for (idx, (kicker, line1, line2, dot)) in cards.iter().enumerate() {
            draw_info_card(
                canvas,
                inner_x,
                cy,
                inner_w,
                card_h,
                kicker,
                line1,
                line2,
                *dot,
                idx % 2 == 0,
            );
            cy += card_h + gap;
        }
        let log_y = cy + 2;
        let log_h = (btn_y - log_y - 8).max(88);
        draw_realtime_log_panel(canvas, inner_x, log_y, inner_w, log_h, status, frame_idx);
    }

    // Dedicated always-visible ENABLE KVM / ENABLE WHPX pill inside Card 1 when accel is off.
    if !status.accel_ready {
        let (ax, ay, aw, ah) = enable_accel_button_rect((canvas.width, canvas.height), guest_size);
        let accel_label = if status.is_windows {
            "ENABLE WHPX"
        } else {
            "ENABLE KVM"
        };
        canvas.fill_rounded_rect(ax, ay, aw, ah, 6, ACCENT_AMBER);
        let tw = Canvas::text_width(accel_label, 1);
        canvas.draw_text_clipped(
            ax + ((aw - tw) / 2).max(4),
            ay + (ah / 2) - 4,
            aw - 8,
            accel_label,
            1,
            BG_STATUS_BAR,
        );
    }

    // Primary interactive button: keeps ENABLE KVM / ENABLE WHPX visible even in ActionRequired.
    if !status.vm_running {
        let all_vm_ready = status.qemu_ready && status.image_ready;
        let accel_cta = if status.is_windows {
            "ENABLE WHPX & AUTO SETUP"
        } else {
            "ENABLE KVM & AUTO SETUP"
        };
        let (btn_bg, btn_text) = match &status.setup_phase {
            SetupPhase::Running {
                step,
                total,
                progress_pct: Some(pct),
                ..
            } => (
                ACCENT_CYAN,
                format!("DOWNLOADING {pct}% (STEP {step}/{total})"),
            ),
            SetupPhase::Running { step, total, .. } => (
                ACCENT_CYAN,
                format!("STEP {step}/{total} RUNNING - PLEASE WAIT"),
            ),
            SetupPhase::CompletedReady => (ACCENT_MINT, "VM LIVE".to_string()),
            SetupPhase::Idle | SetupPhase::ActionRequired { .. } if !status.accel_ready => {
                (ACCENT_AMBER, accel_cta.to_string())
            }
            SetupPhase::ActionRequired { .. } => {
                (ACCENT_AMBER, "RETRY SETUP / CHECK AGAIN".to_string())
            }
            SetupPhase::Idle if all_vm_ready => (ACCENT_MINT, "START ANDROID VM".to_string()),
            SetupPhase::Idle => (ACCENT_AMBER, "AUTO SETUP MISSING TOOLS".to_string()),
        };
        canvas.fill_rounded_rect(btn_x, btn_y, btn_w, btn_h, 8, btn_bg);
        let bw_txt = Canvas::text_width(&btn_text, 1);
        canvas.draw_text_clipped(
            btn_x + ((btn_w - bw_txt) / 2).max(8),
            btn_y + (btn_h / 2) - 4,
            btn_w - 16,
            &btn_text,
            1,
            BG_STATUS_BAR,
        );
    }

    // APK Drop Zone banner.
    canvas.fill_rounded_rect(inner_x, drop_y, inner_w, drop_h, 10, Color::rgb(17, 29, 41));
    canvas.stroke_rounded_rect(inner_x, drop_y, inner_w, drop_h, 10, 1, BORDER_ACCENT);
    let drop_msg = "DROP .APK FILE TO INSTALL";
    let dm_w = Canvas::text_width(drop_msg, 1);
    canvas.draw_text_clipped(
        inner_x + ((inner_w - dm_w) / 2).max(10),
        drop_y + (drop_h / 2) - 4,
        inner_w - 20,
        drop_msg,
        1,
        ACCENT_MINT,
    );

    // Optional toast notification at bottom of guest screen.
    if let Some(msg) = toast {
        let toast_h = 24;
        let toast_y = sy + sh - toast_h - 4;
        canvas.fill_rounded_rect(inner_x, toast_y, inner_w, toast_h, 8, Color::rgb(14, 42, 36));
        canvas.stroke_rounded_rect(inner_x, toast_y, inner_w, toast_h, 8, 1, ACCENT_MINT);
        canvas.draw_text_clipped(inner_x + 10, toast_y + 8, inner_w - 20, msg, 1, TEXT_PRIMARY);
    } else if !landscape {
        let (foot, foot_color) = match &status.setup_phase {
            SetupPhase::ActionRequired { next_step } => (next_step.as_str(), ACCENT_AMBER),
            SetupPhase::Running { current_action, .. } => (current_action.as_str(), ACCENT_CYAN),
            _ => (status.setup_hint.as_str(), TEXT_MUTED),
        };
        let fw = Canvas::text_width(foot, 1);
        canvas.draw_text_clipped(
            sx + ((sw - fw) / 2).max(8),
            sy + sh - 18,
            sw - 16,
            foot,
            1,
            foot_color,
        );
    }

    // Floating GitHub Releases update reminder banner (above dashboard when available).
    draw_update_banner(canvas, w, update_notification);

    // Bottom minimal 48px chrome toolbar (Back, Home, Recents, Rotate).
    draw_bottom_toolbar(canvas, w, h, tb_h, hovered_btn, active_btn);
}

fn draw_update_banner(canvas: &mut Canvas, w: i32, note: &UpdateNotification) {
    if matches!(note, UpdateNotification::None) || w < 220 {
        return;
    }
    let bx = 20;
    let by = 44;
    let bw = w - 40;
    let bh = 44;

    let (bg, border, dot, text, show_install) = match note {
        UpdateNotification::Available { latest_version, .. } => (
            Color::rgb(17, 41, 36),
            ACCENT_MINT,
            ACCENT_AMBER,
            format!("UPDATE v{latest_version} AVAILABLE"),
            true,
        ),
        UpdateNotification::Downloading { version } => (
            Color::rgb(18, 34, 52),
            ACCENT_CYAN,
            ACCENT_CYAN,
            format!("DOWNLOADING v{version}..."),
            false,
        ),
        UpdateNotification::InstalledRestartReady { version } => (
            Color::rgb(17, 46, 36),
            ACCENT_MINT,
            ACCENT_MINT,
            format!("v{version} READY - RESTART APP"),
            false,
        ),
        UpdateNotification::Error(msg) => (
            Color::rgb(46, 22, 28),
            ACCENT_ROSE,
            ACCENT_ROSE,
            format!("UPDATE ERR: {msg}"),
            false,
        ),
        UpdateNotification::None => return,
    };

    canvas.fill_rounded_rect(bx, by, bw, bh, 10, bg);
    canvas.stroke_rounded_rect(bx, by, bw, bh, 10, 2, border);
    canvas.fill_circle(bx + 14, by + bh / 2, 4, dot);

    let right_reserve = if show_install { 112 } else { 36 };
    canvas.draw_text_clipped(bx + 26, by + 18, bw - right_reserve - 28, &text, 1, TEXT_PRIMARY);

    if show_install {
        let inst_x = w - 116;
        let inst_w = 70;
        canvas.fill_rounded_rect(inst_x, by + 10, inst_w, 24, 6, ACCENT_MINT);
        let lw = Canvas::text_width("INSTALL", 1);
        canvas.draw_text(
            inst_x + (inst_w - lw) / 2,
            by + 18,
            "INSTALL",
            1,
            BG_STATUS_BAR,
        );
    }

    let close_x = w - 42;
    canvas.fill_rounded_rect(close_x, by + 10, 22, 24, 6, Color::rgb(30, 42, 56));
    canvas.draw_text(close_x + 8, by + 18, "X", 1, TEXT_SECONDARY);
}

fn draw_bottom_toolbar(
    canvas: &mut Canvas,
    w: i32,
    h: i32,
    tb_h: i32,
    hovered_btn: Option<ToolbarButton>,
    active_btn: Option<ToolbarButton>,
) {
    let tb_y = h - tb_h;
    canvas.fill_rect(0, tb_y, w, tb_h, BG_TOOLBAR);
    canvas.fill_rect(0, tb_y, w, 1, BORDER_SUBTLE);

    let buttons = [
        (ToolbarButton::Back, "BACK"),
        (ToolbarButton::Home, "HOME"),
        (ToolbarButton::Recents, "RECENTS"),
        (ToolbarButton::Rotate, "ROTATE"),
    ];
    let col_w = w / 4;
    for (i, (btn, label)) in buttons.iter().enumerate() {
        let bx = (i as i32) * col_w;
        let bw = if i == 3 { w - bx } else { col_w };
        let is_active = active_btn == Some(*btn);
        let is_hover = hovered_btn == Some(*btn);
        if is_active {
            canvas.fill_rounded_rect(bx + 6, tb_y + 5, bw - 12, tb_h - 10, 8, Color::rgb(22, 68, 57));
        } else if is_hover {
            canvas.fill_rounded_rect(bx + 6, tb_y + 5, bw - 12, tb_h - 10, 8, BG_TOOLBAR_HOVER);
        }
        let ic_x = bx + bw / 2;
        let ic_y = tb_y + 18;
        let fg = if is_active || is_hover { ACCENT_MINT } else { TEXT_PRIMARY };
        match btn {
            ToolbarButton::Back => {
                canvas.draw_line(ic_x + 5, ic_y - 6, ic_x - 5, ic_y, 2, fg);
                canvas.draw_line(ic_x - 5, ic_y, ic_x + 5, ic_y + 6, 2, fg);
            }
            ToolbarButton::Home => {
                canvas.stroke_circle(ic_x, ic_y, 6, 2, fg);
            }
            ToolbarButton::Recents => {
                canvas.stroke_rounded_rect(ic_x - 6, ic_y - 6, 12, 12, 2, 2, fg);
            }
            ToolbarButton::Rotate => {
                canvas.stroke_circle(ic_x, ic_y, 6, 2, fg);
                canvas.fill_rect(ic_x + 2, ic_y - 7, 5, 5, BG_TOOLBAR);
                canvas.draw_line(ic_x + 1, ic_y - 6, ic_x + 6, ic_y - 2, 2, fg);
                canvas.draw_line(ic_x + 6, ic_y - 2, ic_x + 2, ic_y, 2, fg);
            }
        }
        let lw = Canvas::text_width(label, 1);
        canvas.draw_text(bx + (bw - lw) / 2, tb_y + 32, label, 1, TEXT_SECONDARY);
    }
}

fn blit_rgba_scaled(canvas: &mut Canvas, frame: &VideoFrame, dst_x: i32, dst_y: i32, dst_w: i32, dst_h: i32) {
    if dst_w <= 0 || dst_h <= 0 || frame.width == 0 || frame.height == 0 {
        return;
    }
    let src_w = frame.width as usize;
    let src_h = frame.height as usize;
    let expected = src_w * src_h * 4;
    if frame.rgba.len() < expected {
        return;
    }
    let cw = canvas.width as usize;
    let ch = canvas.height as usize;
    let x_start = dst_x.max(0);
    let y_start = dst_y.max(0);
    let x_end = (dst_x + dst_w).min(cw as i32);
    let y_end = (dst_y + dst_h).min(ch as i32);
    if x_start >= x_end || y_start >= y_end {
        return;
    }
    let src = &frame.rgba[..expected];
    let dst = &mut canvas.pixels;

    if src_w == dst_w as usize && src_h == dst_h as usize && dst_x >= 0 && x_end <= cw as i32 {
        let copy_len = (x_end - x_start) as usize * 4;
        let sx_off = (x_start - dst_x) as usize * 4;
        let dx_off = x_start as usize * 4;
        for dy in y_start..y_end {
            let src_row = (dy - dst_y) as usize * src_w * 4 + sx_off;
            let dst_row = dy as usize * cw * 4 + dx_off;
            dst[dst_row..dst_row + copy_len].copy_from_slice(&src[src_row..src_row + copy_len]);
        }
        return;
    }

    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let x_offsets: Vec<usize> = (x_start..x_end)
        .map(|dx| (((dx - dst_x) as usize) * src_w / dw) * 4)
        .collect();
    let dx_start_byte = x_start as usize * 4;

    for dy in y_start..y_end {
        let sy = ((dy - dst_y) as usize) * src_h / dh;
        let src_row = sy * src_w * 4;
        let dst_row = (dy as usize) * cw * 4 + dx_start_byte;
        let dst_slice = &mut dst[dst_row..dst_row + x_offsets.len() * 4];
        for (i, &sx_off) in x_offsets.iter().enumerate() {
            let s_idx = src_row + sx_off;
            let d_idx = i * 4;
            dst_slice[d_idx] = src[s_idx];
            dst_slice[d_idx + 1] = src[s_idx + 1];
            dst_slice[d_idx + 2] = src[s_idx + 2];
            dst_slice[d_idx + 3] = 255;
        }
    }
}

fn draw_realtime_log_panel(
    canvas: &mut Canvas,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    status: &ViewerStatusInfo,
    frame_idx: u64,
) {
    let (border, badge_color, badge_text) = match &status.setup_phase {
        SetupPhase::Running {
            step,
            total,
            progress_pct,
            ..
        } => {
            let spinners = ['|', '/', '-', '\\'];
            let sp = spinners[((frame_idx / 8) as usize) % spinners.len()];
            let label = match progress_pct {
                Some(pct) => format!("{sp} {pct}% ({step}/{total})"),
                None => format!("{sp} STEP {step}/{total}"),
            };
            (ACCENT_CYAN, ACCENT_CYAN, label)
        }
        SetupPhase::CompletedReady => (ACCENT_MINT, ACCENT_MINT, "DONE - LIVE".to_string()),
        SetupPhase::ActionRequired { .. } => {
            (ACCENT_AMBER, ACCENT_AMBER, "ACTION NEEDED".to_string())
        }
        SetupPhase::Idle => (BORDER_SUBTLE, TEXT_MUTED, "IDLE".to_string()),
    };

    canvas.fill_rounded_rect(x, y, w, h, 8, BG_STATUS_BAR);
    canvas.stroke_rounded_rect(x, y, w, h, 8, 1, border);

    // Header strip inside console.
    canvas.fill_circle(x + 12, y + 11, 3, badge_color);
    canvas.draw_text(x + 20, y + 8, "REALTIME LOG", 1, TEXT_PRIMARY);
    let bw = Canvas::text_width(&badge_text, 1);
    canvas.draw_text(x + w - bw - 10, y + 8, &badge_text, 1, badge_color);

    // Progress bar when setup/boot is running (uses real download % when available).
    if let SetupPhase::Running {
        step,
        total,
        progress_pct,
        ..
    } = &status.setup_phase
    {
        let bar_x = x + 8;
        let bar_y = y + 20;
        let bar_w = (w - 16).max(20);
        let pct = match progress_pct {
            Some(p) => (*p as f32 / 100.0).clamp(0.02, 1.0),
            None => (*step as f32 / (*total).max(1) as f32).clamp(0.08, 1.0),
        };
        canvas.fill_rect(bar_x, bar_y, bar_w, 3, Color::rgb(26, 36, 50));
        canvas.fill_rect(
            bar_x,
            bar_y,
            (bar_w as f32 * pct).round() as i32,
            3,
            ACCENT_CYAN,
        );
    } else {
        canvas.fill_rect(x + 8, y + 21, (w - 16).max(20), 1, Color::rgb(28, 38, 52));
    }

    // Active or default download destination strip directly under progress bar.
    let (dest_line, dest_color) = match &status.setup_phase {
        SetupPhase::Running {
            download_target: Some(target),
            ..
        } => (format!("TO: {target}"), ACCENT_CYAN),
        _ => (
            format!("DEFAULT DIR: {}", status.default_download_dir),
            TEXT_SECONDARY,
        ),
    };
    canvas.draw_text_clipped(x + 10, y + 26, w - 20, &dest_line, 1, dest_color);
    canvas.fill_rect(x + 8, y + 36, (w - 16).max(20), 1, Color::rgb(24, 34, 48));

    let body_y = y + 41;
    let line_h = 13;
    let max_lines = ((h - 46) / line_h).max(2) as usize;

    let tools_line = format!("[DIR] TOOLS: {}/tools", status.default_download_dir);
    let image_line = format!("[DIR] IMAGE: {}/base", status.default_download_dir);
    let default_lines = [
        tools_line.as_str(),
        image_line.as_str(),
        "[INFO] CLICK BUTTON BELOW TO AUTO SETUP",
    ];

    if status.setup_logs.is_empty() {
        for (i, line) in default_lines.iter().take(max_lines).enumerate() {
            let color = if line.starts_with("[DIR]") {
                ACCENT_CYAN
            } else {
                TEXT_MUTED
            };
            canvas.draw_text_clipped(
                x + 10,
                body_y + (i as i32) * line_h,
                w - 20,
                line,
                1,
                color,
            );
        }
        return;
    }

    let start = status.setup_logs.len().saturating_sub(max_lines);
    for (i, line) in status.setup_logs[start..].iter().enumerate() {
        let upper = line.to_ascii_uppercase();
        let color = if upper.starts_with("[OK]") || upper.starts_with("[DONE]") {
            ACCENT_MINT
        } else if upper.starts_with("[ERR]") {
            ACCENT_ROSE
        } else if upper.starts_with("[WARN]") || upper.starts_with("[NEXT]") {
            ACCENT_AMBER
        } else if upper.starts_with("[1/")
            || upper.starts_with("[2/")
            || upper.starts_with("[3/")
            || upper.starts_with("[4/")
            || upper.starts_with("[5/")
            || upper.starts_with("[RUN]")
            || upper.starts_with("[WAIT]")
            || upper.starts_with("[TO]")
            || upper.starts_with("[DIR]")
            || upper.starts_with("[PROG]")
        {
            ACCENT_CYAN
        } else {
            TEXT_SECONDARY
        };
        canvas.draw_text_clipped(
            x + 10,
            body_y + (i as i32) * line_h,
            w - 20,
            line,
            1,
            color,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_info_card(
    canvas: &mut Canvas,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    kicker: &str,
    line1: &str,
    line2: &str,
    dot_color: Color,
    primary_tint: bool,
) {
    let bg = if primary_tint { BG_CARD } else { BG_CARD_ALT };
    canvas.fill_rounded_rect(x, y, w, h, 10, bg);
    canvas.stroke_rounded_rect(x, y, w, h, 10, 1, BORDER_SUBTLE);
    canvas.fill_circle(x + 14, y + 15, 3, dot_color);
    canvas.draw_text_clipped(x + 24, y + 12, w - 34, kicker, 1, TEXT_MUTED);
    let mid_y = y + (h / 2) - 2;
    canvas.draw_text_clipped(x + 12, mid_y, w - 24, line1, 1, TEXT_PRIMARY);
    let bot_y = (mid_y + 12).min(y + h - 11);
    canvas.draw_text_clipped(x + 12, bot_y, w - 24, line2, 1, TEXT_SECONDARY);
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01111, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b01111],
        'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01111, 0b10000, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        ',' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00100, 0b00100, 0b01000],
        ':' => [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '@' => [0b01110, 0b10001, 0b10111, 0b10101, 0b10111, 0b10000, 0b01110],
        '&' => [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
        '·' => [0b00000, 0b00000, 0b00000, 0b00100, 0b00000, 0b00000, 0b00000],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        '=' => [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
        '!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
        '?' => [0b01110, 0b10001, 0b00010, 0b00100, 0b00100, 0b00000, 0b00100],
        '[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        ']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        '%' => [0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011],
        '\\' => [0b10000, 0b01000, 0b01000, 0b00100, 0b00010, 0b00010, 0b00001],
        '|' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        '>' => [0b10000, 0b01000, 0b00100, 0b00010, 0b00100, 0b01000, 0b10000],
        '<' => [0b00001, 0b00010, 0b00100, 0b01000, 0b00100, 0b00010, 0b00001],
        '~' => [0b00000, 0b01001, 0b10110, 0b00000, 0b00000, 0b00000, 0b00000],
        '#' => [0b01010, 0b11111, 0b01010, 0b01010, 0b11111, 0b01010, 0b00000],
        ';' => [0b00000, 0b00100, 0b00000, 0b00000, 0b00100, 0b00100, 0b01000],
        '\'' => [0b00100, 0b00100, 0b01000, 0b00000, 0b00000, 0b00000, 0b00000],
        ' ' => [0; 7],
        _ => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    }
}

const SHADER_WGSL: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(3.0, 1.0),
        vec2<f32>(-1.0, 1.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 2.0),
        vec2<f32>(2.0, 0.0),
        vec2<f32>(0.0, 0.0),
    );
    var out: VsOut;
    out.pos = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

@group(0) @binding(0) var frame_tex: texture_2d<f32>;
@group(0) @binding(1) var frame_sampler: sampler;

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(frame_tex, frame_sampler, in.uv);
}
"#;

pub struct WgpuRenderer<'w> {
    surface: wgpu::Surface<'w>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    frame_tex: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    tex_size: (u32, u32),
}

impl<'w> WgpuRenderer<'w> {
    pub fn new(window: &'w Window, width: u32, height: u32) -> Result<Self, DisplayError> {
        let w = width.max(1);
        let h = height.max(1);
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let surface = instance
            .create_surface(window)
            .map_err(|e| DisplayError::Io(format!("Failed to create wgpu surface: {e}")))?;

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .or_else(|| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: true,
            }))
        })
        .ok_or_else(|| DisplayError::Io("No compatible wgpu adapter found".to_string()))?;

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("droidlite-device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                    .using_resolution(adapter.limits()),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
            },
            None,
        ))
        .map_err(|e| DisplayError::Io(format!("Failed to request wgpu device: {e}")))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| *f == wgpu::TextureFormat::Bgra8Unorm || *f == wgpu::TextureFormat::Rgba8Unorm)
            .unwrap_or(caps.formats[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: w,
            height: h,
            present_mode: caps.present_modes[0],
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("droidlite-blit-shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER_WGSL.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("droidlite-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("droidlite-pipeline-layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("droidlite-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let (frame_tex, bind_group) =
            create_frame_texture(&device, &bind_group_layout, &sampler, w, h);

        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            bind_group_layout,
            sampler,
            frame_tex,
            bind_group,
            tex_size: (w, h),
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if w != self.config.width || h != self.config.height {
            self.config.width = w;
            self.config.height = h;
            self.surface.configure(&self.device, &self.config);
        }
    }

    pub fn render(&mut self, canvas: &Canvas) -> Result<(), DisplayError> {
        if self.tex_size != (canvas.width, canvas.height) {
            let (tex, bg) = create_frame_texture(
                &self.device,
                &self.bind_group_layout,
                &self.sampler,
                canvas.width,
                canvas.height,
            );
            self.frame_tex = tex;
            self.bind_group = bg;
            self.tex_size = (canvas.width, canvas.height);
        }

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.frame_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &canvas.pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(canvas.width * 4),
                rows_per_image: Some(canvas.height),
            },
            wgpu::Extent3d {
                width: canvas.width,
                height: canvas.height,
                depth_or_array_layers: 1,
            },
        );

        let frame = match self.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return Ok(());
            }
            Err(e) => return Err(DisplayError::Io(format!("Surface error: {e}"))),
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("droidlite-encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("droidlite-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit(std::iter::once(encoder.finish()));
        frame.present();
        Ok(())
    }

    pub fn capture_png(&self, canvas: &Canvas, path: &Path) -> Result<(), DisplayError> {
        let w = canvas.width.max(1);
        let h = canvas.height.max(1);
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let unpadded_row = w * 4;
        let padded_row = unpadded_row.div_ceil(align) * align;

        let capture_tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("droidlite-capture-tex"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let capture_view = capture_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("droidlite-capture-buf"),
            size: (padded_row as u64) * (h as u64),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("droidlite-capture-encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("droidlite-capture-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &capture_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &capture_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(std::iter::once(encoder.finish()));

        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        self.device.poll(wgpu::Maintain::Wait);
        rx.recv()
            .map_err(|e| DisplayError::Io(format!("Capture map channel failed: {e}")))?
            .map_err(|e| DisplayError::Io(format!("Capture buffer map failed: {e}")))?;

        let mapped = slice.get_mapped_range();
        let is_bgra = self.config.format == wgpu::TextureFormat::Bgra8Unorm;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for row in 0..h {
            let start = (row * padded_row) as usize;
            let row_slice = &mapped[start..start + unpadded_row as usize];
            if is_bgra {
                for px in row_slice.chunks_exact(4) {
                    rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
                }
            } else {
                for px in row_slice.chunks_exact(4) {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
        }
        drop(mapped);
        readback.unmap();

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    DisplayError::Io(format!("Failed to create {}: {e}", parent.display()))
                })?;
            }
        }
        let file = File::create(path)
            .map_err(|e| DisplayError::Io(format!("Failed to create {}: {e}", path.display())))?;
        let mut encoder = png::Encoder::new(BufWriter::new(file), w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| DisplayError::Io(format!("PNG header error: {e}")))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| DisplayError::Io(format!("PNG write error: {e}")))?;
        Ok(())
    }
}

fn create_frame_texture(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::BindGroup) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("droidlite-frame-tex"),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("droidlite-bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    (tex, bg)
}
