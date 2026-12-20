use base64::{engine::general_purpose::STANDARD, Engine as _};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

pub use vinyl_core::visual::{AudioVisualState, StatNoiseRenderer, H, W};
/// انتقال فریم خام RGBA8 با POSIX shared memory به Kitty (بدون Base64 و بدون zlib)
struct ShmTransmitter {
    enabled: bool,
    seq: u64,
    recent: VecDeque<PathBuf>,
}

impl ShmTransmitter {
    fn new() -> Self {
        let kitty_env = std::env::var_os("KITTY_WINDOW_ID").is_some()
            || std::env::var("TERM")
                .map(|t| t.contains("kitty"))
                .unwrap_or(false);
        let shm_ok = std::path::Path::new("/dev/shm").is_dir();
        let disabled = std::env::var_os("VINYL_NO_SHM").is_some();
        Self {
            enabled: !disabled && kitty_env && shm_ok,
            seq: 0,
            recent: VecDeque::new(),
        }
    }

    /// بافر RGBA را در یک شیء تازه‌ی /dev/shm می‌نویسد و نام POSIX آن را برمی‌گرداند.
    /// Kitty خودش پس از خواندن، شیء را unlink می‌کند.
    fn write_frame(&mut self, buf: &[u8]) -> Option<String> {
        if !self.enabled {
            return None;
        }

        for _ in 0..4 {
            self.seq = self.seq.wrapping_add(1);
            let name = format!("/vinyl_{}_{}", std::process::id(), self.seq);
            let path = PathBuf::from(format!("/dev/shm/{}", &name[1..]));
            let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => {
                    self.enabled = false;
                    return None;
                }
            };

            if file.write_all(buf).is_err() {
                drop(file);
                let _ = fs::remove_file(&path);
                self.enabled = false;
                return None;
            }
            drop(file);

            self.recent.push_back(path);
            // اگر ترمینال فریم را مصرف نکرده باشد (مثلاً اجرا در pty تست)، حافظه را آزاد نگه می‌داریم.
            while self.recent.len() > 16 {
                if let Some(old) = self.recent.pop_front() {
                    let _ = fs::remove_file(old);
                }
            }
            return Some(name);
        }

        self.enabled = false;
        None
    }
}

impl Drop for ShmTransmitter {
    fn drop(&mut self) {
        for path in self.recent.drain(..) {
            let _ = fs::remove_file(path);
        }
    }
}

/// ارسال فریم RGBA8 خام به Kitty Graphics Protocol
/// کاور اصلی با رزولوشن کامل (۵۱۲×۵۱۲) روی یک image ID ثابت و مستقل با z=-1
/// ارسال می‌شود تا در هر فریم فقط ذرات کلادنی کم‌حجم (۵۶۰×۳۱۰) آپدیت شوند و کیفیت کاور کاملاً اصلی بماند.
pub struct KittyRenderer {
    stat: StatNoiseRenderer,
    img_ids: [u32; 2],
    cover_img_id: u32,
    cover_dirty: bool,
    cover_data: Option<(Vec<u8>, usize, usize)>,
    last_cover_placement: Option<(u16, u16, u16, u16, f32, f32)>,
    cover_shown: bool,
    static_shown: bool,
    img_slot: usize,
    pub prev_img_id: Option<u32>,
    shm: ShmTransmitter,
}

impl KittyRenderer {
    pub fn new() -> Self {
        Self {
            stat: StatNoiseRenderer::new(W, H),
            img_ids: [201, 202],
            cover_img_id: 203,
            cover_dirty: false,
            cover_data: None,
            last_cover_placement: None,
            cover_shown: false,
            static_shown: false,
            img_slot: 0,
            prev_img_id: None,
            shm: ShmTransmitter::new(),
        }
    }

    pub fn invalidate_cover_placement(&mut self) {
        self.last_cover_placement = None;
        self.cover_shown = false;
        self.static_shown = false;
    }

    pub fn set_vis_expanded(&mut self, expanded: bool) {
        if self.cover_data.is_some() {
            self.cover_dirty = true;
        }
        self.last_cover_placement = None;
        self.static_shown = false;
        self.stat.set_cover_expanded(expanded);
    }

    pub fn set_cover(&mut self, rgba: &[u8], width: usize, height: usize) {
        self.stat.set_cover(rgba, width, height);
        if width > 0 && height > 0 && rgba.len() >= width * height * 4 {
            self.cover_data = Some((rgba[..width * height * 4].to_vec(), width, height));
            self.cover_dirty = true;
            self.last_cover_placement = None;
            self.static_shown = false;
        } else {
            self.clear_cover();
        }
    }

    pub fn clear_cover(&mut self) {
        self.stat.clear_cover();
        self.cover_data = None;
        self.cover_dirty = false;
        self.last_cover_placement = None;
        self.static_shown = false;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_kitty_frame(
        &mut self,
        state: &AudioVisualState,
        row_1idx: u16,
        col_1idx: u16,
        cell_cols: u16,
        cell_rows: u16,
        cw: f32,
        ch: f32,
        animate_particles: bool,
    ) -> String {
        // وقتی ذرات خاموش‌اند و لایه ایستا قبلاً ارسال شده، هیچ بافری رندر یا ارسال نمی‌شود
        if !animate_particles && self.static_shown {
            return String::new();
        }

        let img_w = self.stat.width;
        let img_h = self.stat.height;
        let (rx, ry, rw, rh) = self.stat.cover_rect();
        let buf = if animate_particles {
            self.stat.render(state)
        } else {
            self.stat.render_static()
        };

        let cur_id = self.img_ids[self.img_slot];
        self.img_slot ^= 1;
        let prev = self.prev_img_id;
        self.prev_img_id = Some(cur_id);

        let mut out = String::with_capacity(512);

        // ۱) ارسال لایه اصلی کاور با رزولوشن واقعی ۵۱۲×۵۱۲ (فقط وقتی کاور یا موقعیت/سایز تغییر کرده باشد)
        if let Some((ref cov_buf, cov_w, cov_h)) = self.cover_data {
            let placement = (row_1idx, col_1idx, cell_cols, cell_rows, cw, ch);
            let need_send = self.cover_dirty
                || !self.cover_shown
                || self.last_cover_placement != Some(placement);
            if need_send {
                // محاسبه دقیق موقعیت کاور مرکزی در همان فضای رندرر
                let box_w_px = cell_cols as f32 * cw;
                let box_h_px = cell_rows as f32 * ch;
                let sx = box_w_px / img_w.max(1) as f32;
                let sy = box_h_px / img_h.max(1) as f32;

                let cov_x_px = rx as f32 * sx;
                let cov_y_px = ry as f32 * sy;
                let cov_w_px = rw as f32 * sx;
                let cov_h_px = rh as f32 * sy;

                let c_col_off = (cov_x_px / cw).floor() as u16;
                let c_row_off = (cov_y_px / ch).floor() as u16;
                let x_rem = (cov_x_px - c_col_off as f32 * cw).round().max(0.0) as u32;
                let y_rem = (cov_y_px - c_row_off as f32 * ch).round().max(0.0) as u32;

                let c_cols = ((x_rem as f32 + cov_w_px) / cw).ceil().max(1.0) as u16;
                let c_rows = ((y_rem as f32 + cov_h_px) / ch).ceil().max(1.0) as u16;
                let cov_row = row_1idx + c_row_off;
                let cov_col = col_1idx + c_col_off;

                out.push_str(&format!("\x1b[{cov_row};{cov_col}H"));
                let cid = self.cover_img_id;

                if self.cover_dirty || !self.cover_shown {
                    // حذف تصویر قبلی کاور و ارسال دوباره با کیفیت کامل
                    out.push_str(&format!("\x1b_Ga=d,d=I,i={cid},q=2\x1b\\"));
                    if let Some(name) = self.shm.write_frame(cov_buf) {
                        let name_b64 = STANDARD.encode(name.as_bytes());
                        out.push_str(&format!(
                            "\x1b_Ga=T,t=s,f=32,i={cid},s={cov_w},v={cov_h},X={x_rem},Y={y_rem},c={c_cols},r={c_rows},z=0,C=1,q=2;{name_b64}\x1b\\"
                        ));
                    } else {
                        out.push_str(&encode_direct_frame_opts(
                            cov_buf, cov_w, cov_h, cid, c_cols, c_rows, x_rem, y_rem, 0,
                        ));
                    }
                    self.cover_dirty = false;
                } else {
                    // کاور تغییر نکرده، فقط جابه‌جایی/تغییر اندازه بدون ارسال دوباره پیکسل‌ها
                    out.push_str(&format!(
                        "\x1b_Ga=p,i={cid},X={x_rem},Y={y_rem},c={c_cols},r={c_rows},z=0,C=1,q=2\x1b\\"
                    ));
                }
                self.cover_shown = true;
                self.last_cover_placement = Some(placement);
            }
        } else if self.cover_shown {
            let cid = self.cover_img_id;
            out.push_str(&format!("\x1b_Ga=d,d=I,i={cid},q=2\x1b\\"));
            self.cover_shown = false;
            self.last_cover_placement = None;
        }

        // ۲) ارسال لایه ذرات کلادنی و سایه روی کاور (z=1) با محل شفاف وسط
        // در حالت خاموشی ذرات، فقط یک فریم ایستا (سایه/قاب/جایگزین) یک بار ارسال می‌شود
        out.push_str(&format!("\x1b[{row_1idx};{col_1idx}H"));
        if let Some(name) = self.shm.write_frame(buf) {
            let name_b64 = STANDARD.encode(name.as_bytes());
            out.push_str(&format!(
                "\x1b_Ga=T,t=s,f=32,i={cur_id},s={img_w},v={img_h},c={cell_cols},r={cell_rows},z=1,C=1,q=2;{name_b64}\x1b\\"
            ));
        } else {
            out.push_str(&encode_direct_frame_opts(
                buf, img_w, img_h, cur_id, cell_cols, cell_rows, 0, 0, 1,
            ));
        }

        if let Some(pid) = prev {
            if pid != cur_id {
                out.push_str(&format!("\x1b_Ga=d,d=I,i={pid},q=2\x1b\\"));
            }
        }
        self.static_shown = !animate_particles;
        out
    }

    pub fn delete_prev(&mut self) -> String {
        let mut out = String::new();
        if let Some(pid) = self.prev_img_id.take() {
            out.push_str(&format!("\x1b_Ga=d,d=I,i={pid},q=2\x1b\\"));
        }
        if self.cover_shown {
            let cid = self.cover_img_id;
            out.push_str(&format!("\x1b_Ga=d,d=I,i={cid},q=2\x1b\\"));
            self.cover_shown = false;
            self.last_cover_placement = None;
        }
        self.static_shown = false;
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_direct_frame_opts(
    buf: &[u8],
    img_w: usize,
    img_h: usize,
    cur_id: u32,
    cell_cols: u16,
    cell_rows: u16,
    x_off: u32,
    y_off: u32,
    z_index: i32,
) -> String {
    let mut enc = ZlibEncoder::new(Vec::with_capacity(64 * 1024), Compression::fast());
    let _ = enc.write_all(buf);
    let compressed = enc.finish().unwrap_or_default();
    let b64 = STANDARD.encode(&compressed);

    let mut out = String::with_capacity(b64.len() + 256);
    let bytes = b64.as_bytes();
    let chunks: Vec<&[u8]> = bytes.chunks(4096).collect();
    let last_i = chunks.len().saturating_sub(1);
    for (idx, chunk) in chunks.iter().enumerate() {
        let m = if idx < last_i { 1 } else { 0 };
        let s = std::str::from_utf8(chunk).unwrap_or("");
        if idx == 0 {
            out.push_str(&format!(
                "\x1b_Ga=T,t=d,f=32,o=z,i={cur_id},s={img_w},v={img_h},X={x_off},Y={y_off},c={cell_cols},r={cell_rows},z={z_index},C=1,q=2,m={m};{s}\x1b\\"
            ));
        } else {
            out.push_str(&format!("\x1b_Gm={m};{s}\x1b\\"));
        }
    }
    out
}

pub fn kitty_delete_all() -> &'static str {
    "\x1b_Ga=d,d=A,q=2\x1b\\"
}
