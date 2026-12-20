use base64::{engine::general_purpose::STANDARD, Engine as _};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

pub const W: usize = 720;
pub const H: usize = 400;

#[derive(Clone, Copy)]
pub struct Theme {
    pub name: &'static str,
    pub accent: [u8; 3],
}

pub const THEMES: [Theme; 5] = [
    Theme {
        name: "CRIMSON",
        accent: [238, 84, 92],
    },
    Theme {
        name: "AMBER",
        accent: [246, 166, 76],
    },
    Theme {
        name: "ARCH",
        accent: [76, 188, 250],
    },
    Theme {
        name: "JADE",
        accent: [82, 218, 168],
    },
    Theme {
        name: "GOLD",
        accent: [236, 194, 92],
    },
];

pub fn pick_theme_for_key(key: &str) -> Theme {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in key.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    THEMES[(hash as usize) % THEMES.len()]
}

const PARTICLE_COUNT: usize = 3200;
const TRIG_LUT_LEN: usize = 4096; // توان ۲ برای دسترسی سریع بدون شاخه

// مدهای تشدید کلادنی (n, m) برای تقارن‌های تمیز و مینیمال اطراف کاور
const CHLADNI_MODES: [(f32, f32); 7] = [
    (1.0, 2.0),
    (2.0, 3.0),
    (1.0, 3.0),
    (2.0, 5.0),
    (3.0, 4.0),
    (3.0, 5.0),
    (2.0, 4.0),
];

/// دقیقاً سازگار با ساختار فعلی vinyl (بدون نیاز به تغییر در main.rs)
pub struct AudioVisualState {
    pub time: f32,
    pub is_playing: bool,
    pub bass: f32,
    pub mid: f32,
    pub high: f32,
    pub volume: f32,
    pub progress: f32,
}

#[derive(Clone, Copy, Default)]
struct RectPx {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

#[derive(Clone, Copy)]
struct Particle {
    x: f32, // [-aspect, +aspect]
    y: f32, // [-1.0, +1.0]
    vx: f32,
    vy: f32,
    seed: f32,
}

pub struct StatNoiseRenderer {
    pub width: usize,
    pub height: usize,
    cover_rect: RectPx,

    bg_cache: Vec<u8>, // پس‌زمینه شفاف + سایه نرم + قاب مرکزی (فقط یک‌بار ساخته می‌شود)
    rgba_buf: Vec<u8>, // خروجی نهایی RGBA8

    expanded_cover: bool,
    has_cover: bool,
    primary: (u8, u8, u8),
    secondary: (u8, u8, u8),

    // مقادیر هموارشده + تشخیص ضربه و موج انرژی تمام‌طیف (بیس + مید + های)
    s_bass: f32,
    prev_bass: f32,
    s_mid: f32,
    prev_mid: f32,
    s_high: f32,
    prev_high: f32,
    s_energy: f32,
    prev_energy: f32,
    surge: f32,
    s_vol: f32,
    mode_cursor: f32,

    particles: Vec<Particle>,
    trig_lut: Vec<(f32, f32)>, // (sin, cos)
    rng: u64,
}

impl StatNoiseRenderer {
    pub fn new(width: usize, height: usize) -> Self {
        let mut trig_lut = Vec::with_capacity(TRIG_LUT_LEN);
        for i in 0..TRIG_LUT_LEN {
            let a = (i as f32 / TRIG_LUT_LEN as f32) * TAU;
            trig_lut.push((a.sin(), a.cos()));
        }

        let mut rng: u64 = 0xD1B5_4A32_D192_ED03;
        let mut particles = Vec::with_capacity(PARTICLE_COUNT);
        for _ in 0..PARTICLE_COUNT {
            particles.push(Particle {
                x: (next_f32(&mut rng) * 2.0 - 1.0) * 1.6,
                y: next_f32(&mut rng) * 2.0 - 1.0,
                vx: 0.0,
                vy: 0.0,
                seed: next_f32(&mut rng),
            });
        }

        let mut r = Self {
            width: 0,
            height: 0,
            cover_rect: RectPx::default(),
            bg_cache: Vec::new(),
            rgba_buf: Vec::new(),
            expanded_cover: false,
            has_cover: false,
            primary: (168, 194, 212),
            secondary: (224, 232, 238),
            s_bass: 0.08,
            prev_bass: 0.08,
            s_mid: 0.08,
            prev_mid: 0.08,
            s_high: 0.05,
            prev_high: 0.05,
            s_energy: 0.07,
            prev_energy: 0.07,
            surge: 0.0,
            s_vol: 0.8,
            mode_cursor: 0.0,
            particles,
            trig_lut,
            rng,
        };
        r.resize(width, height);
        r
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        let len = width * height * 4;
        self.bg_cache.resize(len, 0);
        self.rgba_buf.resize(len, 0);
        self.cover_rect = compute_cover_rect(width, height, self.expanded_cover);
        self.bake_background();
        self.scatter_particles();
    }

    /// در حالت خاموش بودن ذرات، کاور بزرگ‌تر و استانداردتر وسط کادر قرار می‌گیرد
    pub fn set_cover_expanded(&mut self, expanded: bool) {
        if self.expanded_cover == expanded {
            return;
        }
        self.expanded_cover = expanded;
        if self.width > 0 && self.height > 0 {
            self.cover_rect = compute_cover_rect(self.width, self.height, expanded);
            self.bake_background();
            self.scatter_particles();
        }
    }

    pub fn cover_rect(&self) -> (usize, usize, usize, usize) {
        (
            self.cover_rect.x,
            self.cover_rect.y,
            self.cover_rect.w,
            self.cover_rect.h,
        )
    }

    pub fn set_cover(&mut self, rgba: &[u8], width: usize, height: usize) {
        if width == 0 || height == 0 || rgba.len() < width * height * 4 {
            self.clear_cover();
            return;
        }
        let (p, s) = extract_palette(rgba, width, height);
        self.primary = p;
        self.secondary = s;
        self.has_cover = true;
        self.bake_background();
    }

    pub fn clear_cover(&mut self) {
        self.has_cover = false;
        self.primary = (168, 194, 212);
        self.secondary = (224, 232, 238);
        self.bake_background();
    }

    /// فریم ایستا (پس‌زمینه شفاف + سایه + قاب + جایگزین بدون کاور) بدون محاسبه یا حرکت ذرات
    pub fn render_static(&self) -> &[u8] {
        &self.bg_cache
    }

    /// رندر فریم جدید با پس‌زمینه شفاف (RGBA8) و ابر ذرات کلادنی اطراف کاور
    pub fn render(&mut self, s: &AudioVisualState) -> &[u8] {
        if self.width < 32 || self.height < 32 {
            return &self.rgba_buf;
        }

        // ۱) کپی سریع بک‌گراند شفاف + کاور مرکزی (یک memcpy ساده)
        self.rgba_buf.copy_from_slice(&self.bg_cache);

        // ۲) هموارسازی سیگنال صوتی + تشخیص ضربه تمام‌طیف (بیس + مید/گیتار + های)
        let t_bass = if s.is_playing {
            s.bass.clamp(0.0, 1.0)
        } else {
            0.02
        };
        let t_mid = if s.is_playing {
            s.mid.clamp(0.0, 1.0)
        } else {
            0.02
        };
        let t_high = if s.is_playing {
            s.high.clamp(0.0, 1.0)
        } else {
            0.01
        };

        self.prev_bass = self.s_bass;
        self.prev_mid = self.s_mid;
        self.prev_high = self.s_high;
        self.prev_energy = self.s_energy;

        // هموارسازی متعادل: در موسیقی ملایم خطوط کاملاً منظم و دقیق، روی ضربه‌های واقعی واکنش کنترل‌شده
        let b_alpha = if t_bass > self.s_bass { 0.30 } else { 0.16 };
        let m_alpha = if t_mid > self.s_mid { 0.28 } else { 0.15 };
        let h_alpha = if t_high > self.s_high { 0.32 } else { 0.18 };

        self.s_bass += (t_bass - self.s_bass) * b_alpha;
        self.s_mid += (t_mid - self.s_mid) * m_alpha;
        self.s_high += (t_high - self.s_high) * h_alpha;
        self.s_vol += (s.volume.clamp(0.0, 1.0) - self.s_vol) * 0.26;

        let energy = self.s_bass * 0.42 + self.s_mid * 0.38 + self.s_high * 0.20;
        self.s_energy = energy;

        let d_bass = (self.s_bass - self.prev_bass).max(0.0);
        let d_mid = (self.s_mid - self.prev_mid).max(0.0);
        let d_high = (self.s_high - self.prev_high).max(0.0);
        let d_energy = (energy - self.prev_energy).max(0.0);

        // آستانه نرم برای surge تا فقط جهش‌های واقعی (مثل ورود گیتار/کیک) واکنش بدهند نه نویز عادی
        let raw_surge = if s.is_playing {
            let flux = d_bass * 1.8 + d_mid * 2.2 + d_high * 1.2 + d_energy * 2.6;
            ((flux - 0.09).max(0.0) * 1.9).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if raw_surge > self.surge {
            self.surge = self.surge * 0.40 + raw_surge * 0.60;
        } else {
            self.surge *= 0.78;
        }
        let surge = self.surge;

        // ۳) تعیین مد هارمونیک فعلی (ترکیب نرم دو الگوی کلادنی با تغییر فرکانس و پیشرفت ترک)
        let target_mode = (s.progress * 5.0 + s.time * 0.035 + self.s_mid * 0.90).max(0.0);
        self.mode_cursor += (target_mode - self.mode_cursor) * (0.075 + surge * 0.06);

        let m_len = CHLADNI_MODES.len();
        let idx0 = (self.mode_cursor.floor() as usize) % m_len;
        let idx1 = (idx0 + 1) % m_len;
        let frac = smoothstep01(self.mode_cursor.fract());

        let (n0, m0) = CHLADNI_MODES[idx0];
        let (n1, m1) = CHLADNI_MODES[idx1];

        let w = self.width;
        let h = self.height;
        let half_h = h as f32 * 0.5;
        let cx = w as f32 * 0.5;
        let cy = half_h;
        let aspect = w as f32 / h as f32;
        let inv_aspect = 1.0 / aspect;

        // محدوده پیکسلی و نرمال‌شده کاور مرکزی
        let cov = self.cover_rect;
        let cov_x0 = cov.x as i32;
        let cov_y0 = cov.y as i32;
        let cov_x1 = (cov.x + cov.w) as i32;
        let cov_y1 = (cov.y + cov.h) as i32;
        let cov_r = cov.h as f32 / h as f32; // نصف ضلع کاور در فضای نرمال‌شده

        // ضریب مقیاس مکانی (تنفس ظریف با بیس و ضربه)
        let field_scale = 1.52 - self.s_bass * 0.10 - surge * 0.04;
        let a0 = n0 * field_scale;
        let b0 = m0 * field_scale;
        let a1 = n1 * field_scale;
        let b1 = m1 * field_scale;

        // جذب قوی‌تر به خطوط گره تا الگوی کلادنی همیشه تمیز و خوانا بماند
        let base_pull = if s.is_playing {
            0.0072 + self.s_mid * 0.0046
        } else {
            0.0020
        };
        let pull = base_pull * (1.0 - surge * 0.38).max(0.45);

        // لرزش استاندارد و کنترل‌شده (بدون پخش‌شدگی بیش‌ازحد)
        let nodal_burst = if s.is_playing {
            0.00075 + self.s_high * 0.0022 + surge * 0.011
        } else {
            0.00035
        };
        let antinode_vib = if s.is_playing {
            0.0024 + self.s_bass * 0.011 + self.s_mid * 0.009 + surge * 0.016
        } else {
            0.0008
        };
        let damping = if s.is_playing { 0.76 } else { 0.72 };
        let kick_radial = (d_bass * 0.016 + d_mid * 0.014 + surge * 0.010).min(0.028);

        let vol_vis = 0.44 + self.s_vol * 0.56;
        let pause_dim = if s.is_playing { 1.0 } else { 0.56 };
        let (pr, pg, pb) = self.primary;
        let (sr, sg, sb) = self.secondary;

        let mut rng = self.rng;
        let lut = &self.trig_lut;

        // ۴) به‌روزرسانی و رسم ذرات شن صوتی با اینرسی و ساب‌پیکسل بلورین
        for p in &mut self.particles {
            // محاسبه مقدار و گرادیان موج ایستای ترکیبی در نقطه (x, y)
            let (c0, gx0, gy0) = chladni_eval(lut, p.x, p.y, a0, b0);
            let (c1, gx1, gy1) = chladni_eval(lut, p.x, p.y, a1, b1);

            let c = c0 + (c1 - c0) * frac;
            let gx = gx0 + (gx1 - gx0) * frac;
            let gy = gy0 + (gy1 - gy0) * frac;

            let abs_c = c.abs();

            // نیروی جذب به سمت خطوط گره (C = 0)
            let mut ax = (-c * gx * pull).clamp(-0.018, 0.018);
            let mut ay = (-c * gy * pull).clamp(-0.018, 0.018);

            // پاشش تصادفی: هم روی خطوط گره (موقع surge/گیتار) و هم در نواحی پرانرژی
            let grain_amp = nodal_burst + abs_c * antinode_vib;
            let rx_n = next_f32(&mut rng) * 2.0 - 1.0;
            let ry_n = next_f32(&mut rng) * 2.0 - 1.0;
            ax += rx_n * grain_amp;
            ay += ry_n * grain_amp;

            // اگر ذره خیلی داخل مرکز کاور افتاد، به آرامی به بیرون هدایت می‌شود
            let r2 = p.x * p.x + p.y * p.y;
            let max_c = p.x.abs().max(p.y.abs());
            if max_c < cov_r * 0.96 {
                let r_inv = 1.0 / r2.sqrt().max(0.06);
                ax += p.x * r_inv * 0.016;
                ay += p.y * r_inv * 0.016;
            }

            // موج ضربه‌ای شعاعی + چرخش خیلی خفیف هنگام ورود گیتار یا بیس سنگین
            if kick_radial > 0.004 {
                let r_inv = 1.0 / r2.sqrt().max(0.22);
                let nx = p.x * r_inv;
                let ny = p.y * r_inv;
                // ناهمگونی نرم بین ذرات تا پاشش طبیعی و ارگانیک باشد نه یک حلقه خشک
                let spread = 0.55 + p.seed * 0.90;
                ax += nx * kick_radial * spread;
                ay += ny * kick_radial * spread;
            }

            p.vx = (p.vx + ax) * damping;
            p.vy = (p.vy + ay) * damping;
            p.vx = p.vx.clamp(-0.065, 0.065);
            p.vy = p.vy.clamp(-0.065, 0.065);

            p.x += p.vx;
            p.y += p.vy;

            // ری‌اسپاون آرام در مرزهای مستطیلی کادر (نه بیضی) برای پوشش کامل و استاندارد صفحه
            let nx = p.x * inv_aspect; // [-1, 1] افقی
            let ny = p.y; // [-1, 1] عمودی
            if nx.abs() > 0.985 || ny.abs() > 0.985 || next_f32(&mut rng) < 0.0040 {
                let (rx, ry) = respawn_around_cover(&mut rng, aspect, cov_r);
                p.x = rx;
                p.y = ry;
                p.vx = 0.0;
                p.vy = 0.0;
                continue;
            }

            let fx = cx + p.x * half_h;
            let fy = cy + p.y * half_h;
            let px = fx.floor() as i32;
            let py = fy.floor() as i32;

            // ذراتی که پشت کاور مرکزی هستند رسم نمی‌شوند تا کاور کاملاً تمیز بماند
            if px >= cov_x0 && px < cov_x1 && py >= cov_y0 && py < cov_y1 {
                continue;
            }

            // محو شدن بسیار ملایم فقط در نزدیکی لبه‌های مستطیلی تصویر
            let fade_x = 1.0 - smoothstep(0.90, 0.995, nx.abs());
            let fade_y = 1.0 - smoothstep(0.90, 0.995, ny.abs());
            let edge_fade = (fade_x * fade_y).clamp(0.0, 1.0);
            if edge_fade < 0.02 {
                continue;
            }

            // نزدیکی به خط گره -> ظرافت و روشنایی بیشتر؛ دورتر یا هنگام پخش‌شدگی -> غبار محو و نرم
            let nodal = (1.0 - (abs_c * 1.45).min(1.0)).powi(2);
            let speed_mag = (p.vx * p.vx + p.vy * p.vy).sqrt();
            let motion_glow = (speed_mag * 6.0).min(0.28);
            let sparkle = if p.seed > 0.84 {
                self.s_high * 0.28 + surge * 0.16
            } else {
                0.0
            };

            let alpha_f = (0.09 + nodal * 0.56 + motion_glow + sparkle)
                * edge_fade
                * vol_vis
                * pause_dim
                * (0.76 + p.seed * 0.34);
            let alpha = (alpha_f * 235.0).clamp(0.0, 225.0);
            if alpha < 6.0 {
                continue;
            }

            // ترکیب نرم بین رنگ اصلی کاور (غبار بیرونی) و رنگ روشن‌تر (هسته خطوط ریاضی)
            let t_col = (nodal * 0.72 + motion_glow * 0.45 + p.seed * 0.18).clamp(0.0, 1.0);
            let r = lerp_u8(pr, sr, t_col);
            let g = lerp_u8(pg, sg, t_col);
            let b = lerp_u8(pb, sb, t_col);

            // رسم ساب‌پیکسل ۲×۲ با وزن دوخطی (بسیار نرم‌تر و ظریف‌تر از پیکسل خشک + هاله ضخیم)
            splat_subpixel(&mut self.rgba_buf, w, h, fx, fy, r, g, b, alpha);
        }

        self.rng = rng;
        &self.rgba_buf
    }

    fn scatter_particles(&mut self) {
        if self.height == 0 {
            return;
        }
        let aspect = self.width as f32 / self.height as f32;
        let cov_r = self.cover_rect.h as f32 / self.height as f32;
        let mut rng = self.rng;
        for p in &mut self.particles {
            let (rx, ry) = respawn_around_cover(&mut rng, aspect, cov_r);
            p.x = rx;
            p.y = ry;
            p.vx = 0.0;
            p.vy = 0.0;
        }
        self.rng = rng;
    }

    /// ساخت پس‌زمینه کاملاً شفاف + سایه لطیف زیر کاور + کاور HD مرکزی
    fn bake_background(&mut self) {
        if self.width < 16 || self.height < 16 {
            return;
        }
        // تمام صفحه کاملاً شفاف (alpha = 0) تا هیچ کادری توی ترمینال نیفتد
        self.bg_cache.fill(0);

        let w = self.width;
        let h = self.height;
        let cov = self.cover_rect;

        // ۱) سایه نرم و هاله خیلی محوِ هم‌رنگ کاور درست پشت لبه‌های کاور (18px)
        let pad = 18usize;
        let x0 = cov.x.saturating_sub(pad);
        let y0 = cov.y.saturating_sub(pad);
        let x1 = (cov.x + cov.w + pad).min(w);
        let y1 = (cov.y + cov.h + pad).min(h);
        let (pr, pg, pb) = self.primary;

        for py in y0..y1 {
            let dy = if py < cov.y {
                (cov.y - py) as f32
            } else if py >= cov.y + cov.h {
                (py - (cov.y + cov.h) + 1) as f32
            } else {
                0.0
            };

            for px in x0..x1 {
                let dx = if px < cov.x {
                    (cov.x - px) as f32
                } else if px >= cov.x + cov.w {
                    (px - (cov.x + cov.w) + 1) as f32
                } else {
                    0.0
                };

                if dx == 0.0 && dy == 0.0 {
                    continue;
                }
                let dist = (dx * dx + dy * dy).sqrt();
                if dist < pad as f32 {
                    let f = 1.0 - dist / pad as f32;
                    let a = (f * f * 92.0) as u8;
                    let idx = (py * w + px) * 4;
                    // سایه تیره بسیار ظریف با ته‌رنگِ مات کاور
                    self.bg_cache[idx] = pr / 7;
                    self.bg_cache[idx + 1] = pg / 7;
                    self.bg_cache[idx + 2] = pb / 7;
                    self.bg_cache[idx + 3] = a;
                }
            }
        }

        // ۲) رسم کاور مربعی HD یا جایگزین مینیمال بدون کاور
        if self.has_cover {
            // لایه‌ی شفاف روی محل کاور: تصویر اصلی کاور با رزولوشن واقعی خودش توسط Kitty روی این ناحیه کشیده می‌شود
            for py in cov.y..(cov.y + cov.h).min(h) {
                let row = py * w;
                for px in cov.x..(cov.x + cov.w).min(w) {
                    let idx = (row + px) * 4;
                    self.bg_cache[idx] = 0;
                    self.bg_cache[idx + 1] = 0;
                    self.bg_cache[idx + 2] = 0;
                    self.bg_cache[idx + 3] = 0;
                }
            }
        } else {
            draw_minimal_placeholder(&mut self.bg_cache, w, h, cov, self.primary);
        }

        // ۳) یک خط مویی ۱ پیکسلی خیلی محو دور کاور تا حتی کاورهای تمام‌مشکی تمیز دیده شوند
        stroke_hairline(&mut self.bg_cache, w, h, cov, self.secondary, 68);
    }
}

// ======================= ریاضیات کلادنی و نمونه‌برداری =======================

/// ارزیابی سریع C(x,y) و گرادیانش (∂C/∂x, ∂C/∂y) با جدول مثلثاتی
#[inline(always)]
fn chladni_eval(lut: &[(f32, f32)], x: f32, y: f32, a: f32, b: f32) -> (f32, f32, f32) {
    let (sax, cax) = sin_cos_lut(lut, a * x);
    let (sby, cby) = sin_cos_lut(lut, b * y);
    let (sbx, cbx) = sin_cos_lut(lut, b * x);
    let (say, cay) = sin_cos_lut(lut, a * y);

    let c = cax * cby - cbx * cay;
    let dcdx = -a * sax * cby + b * sbx * cay;
    let dcdy = -b * cax * sby + a * cbx * say;
    (c, dcdx, dcdy)
}

#[inline(always)]
fn sin_cos_lut(lut: &[(f32, f32)], angle: f32) -> (f32, f32) {
    const SCALE: f32 = TRIG_LUT_LEN as f32 / TAU;
    let i = (angle * SCALE).floor() as i32;
    lut[(i as usize) & (TRIG_LUT_LEN - 1)]
}

#[inline]
fn respawn_around_cover(rng: &mut u64, aspect: f32, cov_r: f32) -> (f32, f32) {
    // نمونه‌گیری یکنواخت در کل صفحه مستطیلی (نه بیضی) تا ذرات تمام کادر را پر کنند
    for _ in 0..8 {
        let u = next_f32(rng) * 2.0 - 1.0;
        let v = next_f32(rng) * 2.0 - 1.0;
        let x = u * aspect * 0.96;
        let y = v * 0.95;
        if x.abs() > cov_r * 0.96 || y.abs() > cov_r * 0.96 {
            return (x, y);
        }
    }
    let side = if next_f32(rng) < 0.5 { -1.0 } else { 1.0 };
    let x = side * (cov_r + next_f32(rng) * (aspect * 0.90 - cov_r).max(0.15));
    let y = (next_f32(rng) * 2.0 - 1.0) * 0.88;
    (x, y)
}

fn compute_cover_rect(w: usize, h: usize, expanded: bool) -> RectPx {
    // با روشن بودن ذرات: ۶۰٪ ارتفاع تا اطرافش فضای کافی برای الگوی کلادنی باشد.
    // با خاموش بودن ذرات: ۸۸٪ ارتفاع تا کاور فضای خالی را به شکل متعادل پر کند.
    let pct = if expanded { 88 } else { 60 };
    let side = ((w.min(h) * pct) / 100).max(24);
    RectPx {
        x: (w.saturating_sub(side)) / 2,
        y: (h.saturating_sub(side)) / 2,
        w: side,
        h: side,
    }
}

// ======================= کاور و استخراج پالت رنگی =======================

/// جایگزین بسیار مینیمال برای زمانی که فایل صوتی کاور ندارد
fn draw_minimal_placeholder(
    buf: &mut [u8],
    w: usize,
    h: usize,
    rect: RectPx,
    accent: (u8, u8, u8),
) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let max_r = rect.w.min(rect.h) as f32 * 0.5;

    for dy in 0..rect.h {
        let py = rect.y + dy;
        if py >= h {
            break;
        }
        for dx in 0..rect.w {
            let px = rect.x + dx;
            if px >= w {
                break;
            }
            let d = (((px as f32 - cx).powi(2) + (py as f32 - cy).powi(2)).sqrt() / max_r).min(1.0);
            let v = (1.0 - d * 0.45) * 20.0;
            let idx = (py * w + px) * 4;
            buf[idx] = (v * 0.85) as u8;
            buf[idx + 1] = (v * 0.95) as u8;
            buf[idx + 2] = (v * 1.10) as u8;
            buf[idx + 3] = 255;
        }
    }

    // یک حلقه نقطه‌ای بسیار ظریف در مرکز کاور خالی
    let ring_r = max_r * 0.34;
    for i in 0..48 {
        let a = (i as f32 / 48.0) * TAU;
        let px = (cx + a.cos() * ring_r) as i32;
        let py = (cy + a.sin() * ring_r) as i32;
        blend_rgba(buf, w, h, px, py, accent.0, accent.1, accent.2, 130);
    }
}

/// استخراج دو رنگ هماهنگ و مات از کاور (رنگ اصلی + رنگ روشن‌تر برای نقاط روی خطوط گره)
fn extract_palette(rgba: &[u8], w: usize, h: usize) -> ((u8, u8, u8), (u8, u8, u8)) {
    let stride = ((w * h) / 450).max(1);
    let (mut sr, mut sg, mut sb, mut count) = (0u64, 0u64, 0u64, 0u64);
    let (mut lr, mut lg, mut lb, mut lcount) = (0u64, 0u64, 0u64, 0u64);

    for i in (0..(w * h)).step_by(stride) {
        let idx = i * 4;
        let (r, g, b) = (rgba[idx], rgba[idx + 1], rgba[idx + 2]);
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        if max_c > 45 && (max_c - min_c) > 18 {
            sr += r as u64;
            sg += g as u64;
            sb += b as u64;
            count += 1;
        }
        if max_c > 110 {
            lr += r as u64;
            lg += g as u64;
            lb += b as u64;
            lcount += 1;
        }
    }

    let primary = if count > 0 {
        let mut r = (sr / count) as f32;
        let mut g = (sg / count) as f32;
        let mut b = (sb / count) as f32;
        let luma = 0.299 * r + 0.587 * g + 0.114 * b;
        if luma < 120.0 && luma > 1.0 {
            let boost = (135.0 / luma).min(2.1);
            r = (r * boost).min(225.0);
            g = (g * boost).min(225.0);
            b = (b * boost).min(225.0);
        }
        (r as u8, g as u8, b as u8)
    } else {
        (168, 194, 212)
    };

    let secondary = if lcount > 0 {
        let r = ((lr / lcount) as f32 * 0.55 + 235.0 * 0.45).min(245.0) as u8;
        let g = ((lg / lcount) as f32 * 0.55 + 238.0 * 0.45).min(245.0) as u8;
        let b = ((lb / lcount) as f32 * 0.55 + 242.0 * 0.45).min(245.0) as u8;
        (r, g, b)
    } else {
        (
            lerp_u8(primary.0, 240, 0.55),
            lerp_u8(primary.1, 242, 0.55),
            lerp_u8(primary.2, 245, 0.55),
        )
    };

    (primary, secondary)
}

// ======================= توابع پایه پیکسلی (Alpha-Clean) =======================

fn stroke_hairline(buf: &mut [u8], w: usize, h: usize, r: RectPx, col: (u8, u8, u8), a: u8) {
    if r.w < 2 || r.h < 2 {
        return;
    }
    let x0 = r.x as i32;
    let y0 = r.y as i32;
    let x1 = (r.x + r.w - 1) as i32;
    let y1 = (r.y + r.h - 1) as i32;
    for x in x0..=x1 {
        blend_rgba(buf, w, h, x, y0, col.0, col.1, col.2, a);
        blend_rgba(buf, w, h, x, y1, col.0, col.1, col.2, a);
    }
    for y in (y0 + 1)..y1 {
        blend_rgba(buf, w, h, x0, y, col.0, col.1, col.2, a);
        blend_rgba(buf, w, h, x1, y, col.0, col.1, col.2, a);
    }
}

/// رسم نرم ساب‌پیکسل ۲×۲ با وزن دوخطی برای ظاهر ظریف و بدون دندانه‌ی شن‌های صوتی
#[inline(always)]
fn splat_subpixel(
    buf: &mut [u8],
    w: usize,
    h: usize,
    fx: f32,
    fy: f32,
    r: u8,
    g: u8,
    b: u8,
    alpha: f32,
) {
    let x0 = fx.floor();
    let y0 = fy.floor();
    let tx = fx - x0;
    let ty = fy - y0;
    let ix = x0 as i32;
    let iy = y0 as i32;

    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;

    let a00 = (alpha * w00) as u8;
    let a10 = (alpha * w10) as u8;
    let a01 = (alpha * w01) as u8;
    let a11 = (alpha * w11) as u8;

    if a00 >= 3 {
        blend_rgba(buf, w, h, ix, iy, r, g, b, a00);
    }
    if a10 >= 3 {
        blend_rgba(buf, w, h, ix + 1, iy, r, g, b, a10);
    }
    if a01 >= 3 {
        blend_rgba(buf, w, h, ix, iy + 1, r, g, b, a01);
    }
    if a11 >= 3 {
        blend_rgba(buf, w, h, ix + 1, iy + 1, r, g, b, a11);
    }
}

/// ترکیب صحیح Straight-RGBA روی پس‌زمینه شفاف (بدون هاله تیره در Kitty)
#[inline(always)]
fn blend_rgba(buf: &mut [u8], w: usize, h: usize, x: i32, y: i32, sr: u8, sg: u8, sb: u8, sa: u8) {
    if sa == 0 || x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
        return;
    }
    let idx = (y as usize * w + x as usize) * 4;
    let da = buf[idx + 3] as u32;
    if da == 0 {
        buf[idx] = sr;
        buf[idx + 1] = sg;
        buf[idx + 2] = sb;
        buf[idx + 3] = sa;
        return;
    }
    let sa32 = sa as u32;
    let inv_sa = 255 - sa32;
    let da_scaled = (da * inv_sa) / 255;
    let out_a = sa32 + da_scaled;
    if out_a == 0 {
        return;
    }
    buf[idx] = ((sr as u32 * sa32 + buf[idx] as u32 * da_scaled) / out_a).min(255) as u8;
    buf[idx + 1] = ((sg as u32 * sa32 + buf[idx + 1] as u32 * da_scaled) / out_a).min(255) as u8;
    buf[idx + 2] = ((sb as u32 * sa32 + buf[idx + 2] as u32 * da_scaled) / out_a).min(255) as u8;
    buf[idx + 3] = out_a.min(255) as u8;
}

#[inline(always)]
fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t) as u8
}

#[inline(always)]
fn smoothstep01(t: f32) -> f32 {
    let x = t.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

#[inline(always)]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline(always)]
fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

#[inline(always)]
fn next_f32(state: &mut u64) -> f32 {
    ((xorshift64(state) >> 40) as f32) / 16_777_216.0
}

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
