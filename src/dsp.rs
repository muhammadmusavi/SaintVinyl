use serde_json::{Map, Value};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const SR: usize = 48_000;
const IR_VERSION: &str = "v3";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioFxPreset {
    Off,
    Abyss,
    Velvet,
    Cathedral,
    Aether,
    Nocturne,
}

impl AudioFxPreset {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Abyss,
            Self::Abyss => Self::Velvet,
            Self::Velvet => Self::Cathedral,
            Self::Cathedral => Self::Aether,
            Self::Aether => Self::Nocturne,
            Self::Nocturne => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::Abyss => "ABYSS",
            Self::Velvet => "VELVET",
            Self::Cathedral => "CATHEDRAL",
            Self::Aether => "AETHER",
            Self::Nocturne => "NOCTURNE",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Off => "Bypass (Dry)",
            Self::Abyss => "8ch Hadamard FDN • Deep Dark Space",
            Self::Velvet => "Dark Velvet Noise • Silky Studio Depth",
            Self::Cathedral => "Dattorro Figure-8 Tank • Vast Hall",
            Self::Aether => "Blooming Householder • Ethereal Cloud",
            Self::Nocturne => "Binaural Crossfeed • Warm Midnight Room",
        }
    }

    fn slug(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Abyss => Some("abyss"),
            Self::Velvet => Some("velvet"),
            Self::Cathedral => Some("cathedral"),
            Self::Aether => Some("aether"),
            Self::Nocturne => Some("nocturne"),
        }
    }
}

/// سه مدل آکوستیک ثابت برای هر پریست؛ بر اساس تراکم و دینامیک هر ترک انتخاب می‌شود
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcousticProfile {
    Tight,
    Balanced,
    Expansive,
}

impl AcousticProfile {
    pub fn slug(self) -> &'static str {
        match self {
            Self::Tight => "tight",
            Self::Balanced => "balanced",
            Self::Expansive => "expansive",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tight => "Tight",
            Self::Balanced => "Balanced",
            Self::Expansive => "Expansive",
        }
    }

    pub fn short_tag(self) -> &'static str {
        match self {
            Self::Tight => "T",
            Self::Balanced => "B",
            Self::Expansive => "E",
        }
    }

    fn from_slug(s: &str) -> Option<Self> {
        match s {
            "tight" => Some(Self::Tight),
            "balanced" => Some(Self::Balanced),
            "expansive" => Some(Self::Expansive),
            _ => None,
        }
    }

    /// ضریب‌های مقیاس RT60، Pre-Delay، حجم Wet و سرعت Release سایدچین
    fn factors(self) -> (f64, f64, f64, f64) {
        match self {
            Self::Tight => (0.68, 0.78, 0.86, 0.75),
            Self::Balanced => (1.00, 1.00, 1.00, 1.00),
            Self::Expansive => (1.28, 1.18, 1.12, 1.25),
        }
    }
}

/// مسیر پایه کش vinyl: $XDG_CACHE_HOME/vinyl یا ~/.cache/vinyl
fn vinyl_cache_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("vinyl");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".cache").join("vinyl");
        }
    }
    std::env::temp_dir().join("vinyl_cache")
}

fn ir_cache_dir() -> PathBuf {
    vinyl_cache_dir().join("irs")
}

fn profile_cache_path() -> PathBuf {
    vinyl_cache_dir().join("track_profiles_v1.json")
}

// =========================================================================
// آنالیزگر سریع و کش‌شده‌ی فایل‌های محلی (انتخاب خودکار Tight / Balanced / Expansive)
// =========================================================================

static PROFILE_CACHE: OnceLock<Mutex<HashMap<String, AcousticProfile>>> = OnceLock::new();

fn load_profile_cache() -> HashMap<String, AcousticProfile> {
    let path = profile_cache_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return HashMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return HashMap::new();
    };
    let mut out = HashMap::with_capacity(map.len());
    for (k, v) in map {
        if let Some(prof) = v.as_str().and_then(AcousticProfile::from_slug) {
            out.insert(k, prof);
        }
    }
    out
}

fn save_profile_cache(map: &HashMap<String, AcousticProfile>) {
    let dir = vinyl_cache_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let mut obj = Map::with_capacity(map.len());
    for (k, v) in map {
        obj.insert(k.clone(), Value::String(v.slug().to_string()));
    }
    let Ok(bytes) = serde_json::to_vec(&Value::Object(obj)) else {
        return;
    };
    let path = profile_cache_path();
    let tmp = dir.join(format!("track_profiles_v1.{}.tmp", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

fn file_cache_key(path: &Path) -> Option<String> {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = fs::metadata(&canon).ok()?;
    let len = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some(format!("{}|{}|{}", canon.to_string_lossy(), len, mtime))
}

/// دیکد سریع ۴ ثانیه مونو 16kHz به f32le از طریق ffmpeg (بدون نیاز به ffprobe)
fn decode_probe_pcm(path: &Path, start_sec: u32, dur_sec: u32) -> Option<Vec<f32>> {
    let ss = start_sec.to_string();
    let dur = dur_sec.to_string();
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-ss", &ss, "-t", &dur, "-i"])
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar", "16000", "-f", "f32le", "pipe:1"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.len() < 4096 {
        return None;
    }
    let mut samples = Vec::with_capacity(out.stdout.len() / 4);
    for ch in out.stdout.chunks_exact(4) {
        let s = f32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
        if s.is_finite() {
            samples.push(s);
        }
    }
    Some(samples)
}

/// دسته‌بندی ترک از روی تراکم ضرب (Onset Flux)، کسر فعالیت و روشنایی طیف (ZCR)
fn classify_pcm(samples: &[f32]) -> AcousticProfile {
    const PROBE_SR: f64 = 16_000.0;
    const FRAME: usize = 512; // 32ms
    if samples.len() < FRAME * 8 {
        return AcousticProfile::Balanced;
    }

    let mut rms_vals = Vec::with_capacity(samples.len() / FRAME);
    let mut zcr_sum = 0.0_f64;
    let mut active_zcr_frames = 0usize;

    for chunk in samples.chunks_exact(FRAME) {
        let mut e = 0.0_f64;
        let mut zc = 0usize;
        let mut prev = chunk[0];
        for &x in chunk {
            let xf = x as f64;
            e += xf * xf;
            if (prev >= 0.0 && x < 0.0) || (prev < 0.0 && x >= 0.0) {
                zc += 1;
            }
            prev = x;
        }
        let rms = (e / FRAME as f64).sqrt();
        rms_vals.push(rms);
        if rms > 1e-3 {
            zcr_sum += zc as f64 / FRAME as f64;
            active_zcr_frames += 1;
        }
    }

    let non_silent: Vec<f64> = rms_vals.iter().copied().filter(|&r| r > 1e-4).collect();
    if non_silent.len() < 6 || active_zcr_frames == 0 {
        return AcousticProfile::Balanced;
    }

    let mean_rms = non_silent.iter().sum::<f64>() / non_silent.len() as f64;
    let active_count = non_silent.iter().filter(|&&r| r >= mean_rms * 0.35).count();
    let active_frac = active_count as f64 / non_silent.len() as f64;

    let mut onsets = 0usize;
    for w in rms_vals.windows(2) {
        if w[1] > w[0] * 1.28 && w[1] > mean_rms * 0.65 {
            onsets += 1;
        }
    }
    let dur_sec = (rms_vals.len() * FRAME) as f64 / PROBE_SR;
    let onset_rate = if dur_sec > 0.25 {
        onsets as f64 / dur_sec
    } else {
        2.5
    };
    let mean_zcr = zcr_sum / active_zcr_frames as f64;

    let onset_norm = (onset_rate / 6.5).clamp(0.0, 1.0);
    let busy_norm = ((active_frac - 0.55) / 0.42).clamp(0.0, 1.0);
    let bright_norm = ((mean_zcr - 0.04) / 0.16).clamp(0.0, 1.0);

    let density = 0.50 * onset_norm + 0.25 * busy_norm + 0.25 * bright_norm;
    if density >= 0.58 {
        AcousticProfile::Tight
    } else if density <= 0.34 {
        AcousticProfile::Expansive
    } else {
        AcousticProfile::Balanced
    }
}

/// تشخیص و کش پروفایل آکوستیک یک فایل صوتی محلی (در صورت خطا یا فایل نامعتبر: Balanced)
pub fn analyze_track_profile(path: &Path) -> AcousticProfile {
    let cache = PROFILE_CACHE.get_or_init(|| Mutex::new(load_profile_cache()));
    let key = file_cache_key(path);

    if let Some(ref k) = key {
        if let Ok(guard) = cache.lock() {
            if let Some(&prof) = guard.get(k) {
                return prof;
            }
        }
    }

    // اول از ثانیه ۳۵ (میانه ترک) نمونه می‌گیریم؛ اگر آهنگ کوتاه‌تر بود از ابتدا
    let samples = decode_probe_pcm(path, 35, 4)
        .filter(|s| s.len() >= 8_000)
        .or_else(|| decode_probe_pcm(path, 0, 4));

    let prof = match samples {
        Some(ref s) if s.len() >= 4_096 => classify_pcm(s),
        _ => AcousticProfile::Balanced,
    };

    if let Some(k) = key {
        if let Ok(mut guard) = cache.lock() {
            if guard.len() > 4096 {
                guard.clear();
            }
            guard.insert(k, prof);
            save_profile_cache(&guard);
        }
    }
    prof
}

// =========================================================================
// تولید و کش IRها + ساخت گراف lavfi با Mid-Side و Dynamic Sidechain Ducking
// =========================================================================

pub fn ensure_ir_file(preset: AudioFxPreset, profile: AcousticProfile) -> Result<PathBuf, String> {
    let Some(slug) = preset.slug() else {
        return Err("OFF preset has no IR".to_string());
    };
    let dir = ir_cache_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("create_dir_all {}: {e}", dir.display()))?;
    let path = dir.join(format!("{slug}_{}_{IR_VERSION}.wav", profile.slug()));
    if path.is_file() && fs::metadata(&path).map(|m| m.len() > 1024).unwrap_or(false) {
        return Ok(path);
    }

    let (mut l, mut r) = match preset {
        AudioFxPreset::Abyss => gen_abyss_fdn(profile),
        AudioFxPreset::Velvet => gen_velvet_noise(profile),
        AudioFxPreset::Cathedral => gen_cathedral_dattorro(profile),
        AudioFxPreset::Aether => gen_aether_householder(profile),
        AudioFxPreset::Nocturne => gen_nocturne_binaural(profile),
        AudioFxPreset::Off => unreachable!(),
    };

    finalize_ir(&mut l, &mut r);

    let tmp = dir.join(format!(
        "{slug}_{}_{IR_VERSION}.{}.tmp",
        profile.slug(),
        std::process::id()
    ));
    write_wav_i32_stereo(&tmp, &l, &r)?;
    fs::rename(&tmp, &path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    Ok(path)
}

/// تولید گراف lavfi کامل برای mpv:
/// - تفکیک سه‌شاخه: dry / send / sc (کلید سایدچین فیلترشده در باند حضور 180Hz-4800Hz)
/// - کانولوشن سریع afir با minp=1024:maxp=8192 (تاخیر ~21ms و مصرف CPU پایین)
/// - خالی کردن مرکز شاخه‌ی Wet با stereotools تا وکال و کیک کاملاً تمیز و سه‌بعدی بمانند
/// - سایدچین نرم (sidechaincompress با detection=rms و link=average) برای نفس کشیدن ریورب با آهنگ
pub fn build_lavfi_graph(
    preset: AudioFxPreset,
    profile: AcousticProfile,
) -> Result<Option<String>, String> {
    if preset == AudioFxPreset::Off {
        return Ok(None);
    }
    let ir_path = ensure_ir_file(preset, profile)?;
    let p = escape_lavfi_value(&ir_path.to_string_lossy());
    let (_, _, wet_mul, rel_mul) = profile.factors();

    struct PresetChain {
        send_hp: u32,
        send_lp: u32,
        send_extra: &'static str,
        wet_mlev: f64,
        wet_slev: f64,
        duck_thresh: f64,
        duck_ratio: f64,
        duck_attack: f64,
        duck_release: f64,
        duck_mix: f64,
        wet_gain: f64,
        dry_gain: f64,
        master_eq: &'static str,
    }

    let cfg = match preset {
        AudioFxPreset::Abyss => PresetChain {
            send_hp: 240,
            send_lp: 5200,
            send_extra: "",
            wet_mlev: 0.68,
            wet_slev: 1.28,
            duck_thresh: 0.10,
            duck_ratio: 3.2,
            duck_attack: 15.0,
            duck_release: 260.0,
            duck_mix: 0.82,
            wet_gain: 0.48,
            dry_gain: 0.91,
            master_eq: "lowshelf=f=68:t=q:w=0.7:g=2.2,",
        },
        AudioFxPreset::Velvet => PresetChain {
            send_hp: 320,
            send_lp: 8200,
            send_extra: "",
            wet_mlev: 0.74,
            wet_slev: 1.22,
            duck_thresh: 0.09,
            duck_ratio: 3.6,
            duck_attack: 10.0,
            duck_release: 180.0,
            duck_mix: 0.85,
            wet_gain: 0.40,
            dry_gain: 0.94,
            master_eq: "equalizer=f=320:t=q:w=1.2:g=-1.2,highshelf=f=10500:t=q:w=0.7:g=1.6,",
        },
        AudioFxPreset::Cathedral => PresetChain {
            send_hp: 380,
            send_lp: 6800,
            send_extra: "",
            wet_mlev: 0.64,
            wet_slev: 1.32,
            duck_thresh: 0.11,
            duck_ratio: 3.0,
            duck_attack: 22.0,
            duck_release: 340.0,
            duck_mix: 0.78,
            wet_gain: 0.52,
            dry_gain: 0.89,
            master_eq: "highshelf=f=8500:t=q:w=0.8:g=1.0,",
        },
        AudioFxPreset::Aether => PresetChain {
            send_hp: 420,
            send_lp: 9500,
            send_extra: "",
            wet_mlev: 0.62,
            wet_slev: 1.35,
            duck_thresh: 0.08,
            duck_ratio: 4.0,
            duck_attack: 18.0,
            duck_release: 380.0,
            duck_mix: 0.88,
            wet_gain: 0.50,
            dry_gain: 0.89,
            master_eq: "highshelf=f=9000:t=q:w=0.7:g=1.4,",
        },
        AudioFxPreset::Nocturne => PresetChain {
            send_hp: 200,
            send_lp: 3800,
            send_extra: "",
            wet_mlev: 0.88,
            wet_slev: 1.08,
            duck_thresh: 0.12,
            duck_ratio: 2.4,
            duck_attack: 20.0,
            duck_release: 220.0,
            duck_mix: 0.70,
            wet_gain: 0.37,
            dry_gain: 0.93,
            master_eq: "lowshelf=f=60:t=q:w=0.7:g=2.6,equalizer=f=2900:t=q:w=1.4:g=-1.5,highshelf=f=11500:t=q:w=0.7:g=-2.0,",
        },
        AudioFxPreset::Off => unreachable!(),
    };

    let wet_gain = (cfg.wet_gain * wet_mul).clamp(0.18, 0.75);
    let release = (cfg.duck_release * rel_mul).clamp(80.0, 700.0);

    let graph = format!(
        "aformat=sample_rates=48000:channel_layouts=stereo,asplit=3[dry][send][sc];\
         [sc]highpass=f=180:p=1,lowpass=f=4800:p=1[sc_key];\
         [send]highpass=f={hp}:p=2,lowpass=f={lp}:p=2{extra}[eq];\
         amovie='{p}'[ir];\
         [eq][ir]afir=dry=1:wet=1:irnorm=-1:irfmt=input:minp=1024:maxp=8192,\
         stereotools=mlev={mlev:.2}:slev={slev:.2}[wet_raw];\
         [wet_raw][sc_key]sidechaincompress=threshold={thr:.3}:ratio={rat:.2}:attack={atk:.1}:release={rel:.1}:knee=4.0:detection=rms:link=average:mix={mix:.2},\
         volume={wg:.3}[wet];\
         [dry]volume={dg:.3}[d];\
         [d][wet]amix=inputs=2:duration=first:dropout_transition=0:normalize=0,\
         {meq}alimiter=limit=0.96:attack=5:release=60:level=disabled",
        hp = cfg.send_hp,
        lp = cfg.send_lp,
        extra = cfg.send_extra,
        mlev = cfg.wet_mlev,
        slev = cfg.wet_slev,
        thr = cfg.duck_thresh,
        rat = cfg.duck_ratio,
        atk = cfg.duck_attack,
        rel = release,
        mix = cfg.duck_mix,
        wg = wet_gain,
        dg = cfg.dry_gain,
        meq = cfg.master_eq,
    );
    Ok(Some(graph))
}

fn escape_lavfi_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ':' => out.push_str("\\:"),
            '\'' => out.push_str("\\'"),
            _ => out.push(ch),
        }
    }
    out
}

// =========================================================================
// ۱) ABYSS: Jot (1991) 8-Channel Sylvester-Hadamard FDN
// =========================================================================
fn gen_abyss_fdn(profile: AcousticProfile) -> (Vec<f64>, Vec<f64>) {
    let (rt_m, pre_m, _, _) = profile.factors();
    let delays = [1187usize, 1481, 1823, 2207, 2657, 3163, 3727, 4391];
    let dur = (4.8 * rt_m).clamp(2.8, 6.2);
    run_hadamard_fdn8(&delays, 4.6 * rt_m, 1.05 * rt_m, dur, 32.0 * pre_m)
}

fn run_hadamard_fdn8(
    delays: &[usize; 8],
    rt60_dc: f64,
    rt60_nyq: f64,
    dur_sec: f64,
    pre_delay_ms: f64,
) -> (Vec<f64>, Vec<f64>) {
    let n_samples = (dur_sec * SR as f64) as usize;
    let pre = ((pre_delay_ms * 0.001) * SR as f64) as usize;
    let mut out_l = vec![0.0_f64; n_samples];
    let mut out_r = vec![0.0_f64; n_samples];

    let mut in_ap1 = Allpass::new(113, 0.65);
    let mut in_ap2 = Allpass::new(277, 0.62);

    let mut lines: Vec<Vec<f64>> = delays.iter().map(|&d| vec![0.0; d]).collect();
    let mut idx = [0usize; 8];
    let mut lp_state = [0.0_f64; 8];
    let mut g_dc = [0.0_f64; 8];
    let mut p_pole = [0.0_f64; 8];

    for i in 0..8 {
        let m = delays[i] as f64;
        let gd = 10.0_f64.powf(-3.0 * m / (SR as f64 * rt60_dc));
        let gn = 10.0_f64.powf(-3.0 * m / (SR as f64 * rt60_nyq));
        let r = (gn / gd).clamp(0.05, 0.999);
        g_dc[i] = gd;
        p_pole[i] = (1.0 - r) / (1.0 + r);
    }

    const VL: [f64; 8] = [1.0, 1.0, -1.0, -1.0, 1.0, -1.0, 1.0, -1.0];
    const VR: [f64; 8] = [1.0, -1.0, 1.0, -1.0, -1.0, -1.0, 1.0, 1.0];
    const IN_SIGN: [f64; 8] = [1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0];

    for n in 0..n_samples {
        let x0 = if n == 0 { 1.0 } else { 0.0 };
        let exc = in_ap2.process(in_ap1.process(x0));

        let mut y = [0.0_f64; 8];
        for i in 0..8 {
            let raw = lines[i][idx[i]];
            let p = p_pole[i];
            lp_state[i] = (1.0 - p) * raw + p * lp_state[i];
            y[i] = lp_state[i] * g_dc[i];
        }

        let mut sl = 0.0;
        let mut sr = 0.0;
        for i in 0..8 {
            sl += y[i] * VL[i];
            sr += y[i] * VR[i];
        }
        let dst = n + pre;
        if dst < n_samples {
            out_l[dst] += sl * 0.25;
            out_r[dst] += sr * 0.25;
        }

        let mut fb = y;
        fwht8(&mut fb);

        for i in 0..8 {
            lines[i][idx[i]] = fb[i] + exc * IN_SIGN[i] * 0.35;
            idx[i] += 1;
            if idx[i] >= delays[i] {
                idx[i] = 0;
            }
        }
    }

    (out_l, out_r)
}

#[inline]
fn fwht8(v: &mut [f64; 8]) {
    let inv_sqrt8 = 1.0 / 8.0_f64.sqrt();
    for step in [1usize, 2, 4] {
        let mut i = 0;
        while i < 8 {
            for j in 0..step {
                let a = v[i + j];
                let b = v[i + j + step];
                v[i + j] = a + b;
                v[i + j + step] = a - b;
            }
            i += step * 2;
        }
    }
    for x in v.iter_mut() {
        *x *= inv_sqrt8;
    }
}

// =========================================================================
// ۲) VELVET: Karjalainen & Järveläinen (2007) Dark Velvet Noise + Schroeder AP
// =========================================================================
fn gen_velvet_noise(profile: AcousticProfile) -> (Vec<f64>, Vec<f64>) {
    let (rt_m, pre_m, _, _) = profile.factors();
    let dur_sec = (3.2 * rt_m).clamp(2.0, 4.4);
    let rt60 = 2.75 * rt_m;
    let n_samples = (dur_sec * SR as f64) as usize;
    let pre = (0.020 * pre_m * SR as f64) as usize;

    let mut l = vec![0.0_f64; n_samples];
    let mut r = vec![0.0_f64; n_samples];

    let early: [(f64, f64, f64); 6] = [
        (11.5, 0.36, -0.22),
        (16.2, -0.20, 0.34),
        (21.8, 0.28, 0.16),
        (26.4, -0.15, -0.27),
        (31.7, 0.21, -0.19),
        (37.1, -0.17, 0.20),
    ];
    for (ms, gl, gr) in early {
        let k = (ms * pre_m * 0.001 * SR as f64) as usize;
        if k < n_samples {
            l[k] += gl;
            r[k] += gr;
        }
    }

    let td = 20usize;
    let decay_k = 1000.0_f64.ln() / rt60;
    let mut rng_l: u64 = 0xA5A5_1337_9E37_79B9;
    let mut rng_r: u64 = 0x5A5A_4242_D1B5_4A32;

    let mut m = 0usize;
    while pre + m * td + td < n_samples {
        let base = pre + m * td;
        let off_l = (xorshift64(&mut rng_l) as usize) % td;
        let off_r = (xorshift64(&mut rng_r) as usize) % td;
        let sgn_l = if (xorshift64(&mut rng_l) & 1) == 0 {
            1.0
        } else {
            -1.0
        };
        let sgn_r = if (xorshift64(&mut rng_r) & 1) == 0 {
            1.0
        } else {
            -1.0
        };

        let t = (m * td) as f64 / SR as f64;
        let env = (-decay_k * t).exp() * (1.0 - (-t / 0.018).exp());

        l[base + off_l] += sgn_l * env;
        r[base + off_r] += sgn_r * env;
        m += 1;
    }

    let mut apl = [
        Allpass::new(139, 0.62),
        Allpass::new(251, 0.60),
        Allpass::new(419, 0.58),
    ];
    let mut apr = [
        Allpass::new(149, 0.62),
        Allpass::new(263, 0.60),
        Allpass::new(431, 0.58),
    ];

    let mut lpl = 0.0_f64;
    let mut lpr = 0.0_f64;
    for n in 0..n_samples {
        let mut xl = l[n];
        let mut xr = r[n];
        for ap in &mut apl {
            xl = ap.process(xl);
        }
        for ap in &mut apr {
            xr = ap.process(xr);
        }
        let t = n as f64 / SR as f64;
        let fc = 2100.0 + 9400.0 * (-t / (0.85 * rt_m)).exp();
        let pole = (-2.0 * PI * fc / SR as f64).exp();
        lpl = (1.0 - pole) * xl + pole * lpl;
        lpr = (1.0 - pole) * xr + pole * lpr;
        l[n] = lpl;
        r[n] = lpr;
    }

    (l, r)
}

// =========================================================================
// ۳) CATHEDRAL: Dattorro (1997) Figure-8 Diffused Tank + Moorer Early Taps
// =========================================================================
#[allow(unused_assignments)]
fn gen_cathedral_dattorro(profile: AcousticProfile) -> (Vec<f64>, Vec<f64>) {
    let (_, pre_m, _, _) = profile.factors();
    let (dur_sec, g_tank, damp) = match profile {
        AcousticProfile::Tight => (3.8_f64, 0.66_f64, 0.34_f64),
        AcousticProfile::Balanced => (5.8_f64, 0.74_f64, 0.28_f64),
        AcousticProfile::Expansive => (7.0_f64, 0.79_f64, 0.24_f64),
    };
    let n_samples = (dur_sec * SR as f64) as usize;
    let pre = (0.046 * pre_m * SR as f64) as usize;

    let mut out_l = vec![0.0_f64; n_samples];
    let mut out_r = vec![0.0_f64; n_samples];

    let er: [(f64, f64, f64); 8] = [
        (22.0, 0.28, 0.14),
        (29.5, 0.12, -0.26),
        (36.8, -0.22, 0.18),
        (44.2, 0.17, 0.21),
        (52.0, -0.14, -0.19),
        (59.7, 0.16, -0.12),
        (67.1, -0.11, 0.15),
        (75.3, 0.12, 0.10),
    ];
    for (ms, gl, gr) in er {
        let k = (ms * pre_m * 0.001 * SR as f64) as usize;
        if k < n_samples {
            out_l[k] += gl;
            out_r[k] += gr;
        }
    }

    let mut in_diff = [
        Allpass::new(227, 0.72),
        Allpass::new(173, 0.72),
        Allpass::new(607, 0.60),
        Allpass::new(443, 0.60),
    ];

    let mut mod_ap_a = ModAllpass::new(1087, 12.0, 0.31, -0.68);
    let mut mod_ap_b = ModAllpass::new(1483, 12.0, 0.37, -0.68);
    let mut del_a1 = DelayLine::new(7177);
    let mut del_b1 = DelayLine::new(6829);
    let mut dec_ap_a = Allpass::new(2903, 0.50);
    let mut dec_ap_b = Allpass::new(4271, 0.50);
    let mut del_a2 = DelayLine::new(6007);
    let mut del_b2 = DelayLine::new(5101);

    let mut lp_a = 0.0_f64;
    let mut lp_b = 0.0_f64;
    let mut fb_a = 0.0_f64;
    let mut fb_b = 0.0_f64;

    for n in 0..n_samples {
        let mut x = if n == 0 { 1.0 } else { 0.0 };
        for ap in &mut in_diff {
            x = ap.process(x);
        }

        let a_in = x + g_tank * fb_b;
        let a1 = mod_ap_a.process(a_in, n);
        let a2 = del_a1.push_read(a1);
        lp_a = (1.0 - damp) * a2 + damp * lp_a;
        let a3 = dec_ap_a.process(lp_a * g_tank);
        fb_a = del_a2.push_read(a3);

        let b_in = x + g_tank * fb_a;
        let b1 = mod_ap_b.process(b_in, n);
        let b2 = del_b1.push_read(b1);
        lp_b = (1.0 - damp) * b2 + damp * lp_b;
        let b3 = dec_ap_b.process(lp_b * g_tank);
        fb_b = del_b2.push_read(b3);

        let sl = 0.6 * del_b1.tap(429) + 0.6 * del_b1.tap(4783) - 0.6 * del_b2.tap(3191)
            + 0.6 * del_a1.tap(3217)
            - 0.6 * del_a2.tap(1999);

        let sr = 0.6 * del_a1.tap(569) + 0.6 * del_a1.tap(5843) - 0.6 * del_a2.tap(2741)
            + 0.6 * del_b1.tap(3413)
            - 0.6 * del_b2.tap(1723);

        let dst = n + pre;
        if dst < n_samples {
            out_l[dst] += sl * 0.35;
            out_r[dst] += sr * 0.35;
        }
    }

    (out_l, out_r)
}

// =========================================================================
// ۴) AETHER: 4-Channel Householder Blooming FDN
// =========================================================================
fn gen_aether_householder(profile: AcousticProfile) -> (Vec<f64>, Vec<f64>) {
    let (rt_m, pre_m, _, _) = profile.factors();
    let delays = [2111usize, 2749, 3491, 4421];
    let rt60_dc = 5.2 * rt_m;
    let rt60_nyq = 2.6 * rt_m;
    let dur_sec = (5.4 * rt_m).clamp(3.2, 7.0);
    let n_samples = (dur_sec * SR as f64) as usize;
    let pre = (0.036 * pre_m * SR as f64) as usize;
    let bloom_tau = 0.24 * pre_m;

    let mut out_l = vec![0.0_f64; n_samples];
    let mut out_r = vec![0.0_f64; n_samples];

    let mut in_ap = [
        Allpass::new(197, 0.68),
        Allpass::new(487, 0.64),
        Allpass::new(829, 0.60),
    ];
    let mut lines: Vec<Vec<f64>> = delays.iter().map(|&d| vec![0.0; d]).collect();
    let mut idx = [0usize; 4];
    let mut lp = [0.0_f64; 4];
    let mut g_dc = [0.0_f64; 4];
    let mut pole = [0.0_f64; 4];

    for i in 0..4 {
        let m = delays[i] as f64;
        let gd = 10.0_f64.powf(-3.0 * m / (SR as f64 * rt60_dc));
        let gn = 10.0_f64.powf(-3.0 * m / (SR as f64 * rt60_nyq));
        let r = (gn / gd).clamp(0.1, 0.999);
        g_dc[i] = gd;
        pole[i] = (1.0 - r) / (1.0 + r);
    }

    // شیمِر (لرزش ظریف) داخل خود IR پخته می‌شود تا گراف lavfi کاملاً ساکن بماند
    let mut shimmer_l = ModAllpass::new(613, 14.0, 0.41, 0.58);
    let mut shimmer_r = ModAllpass::new(739, 14.0, 0.47, 0.58);

    for n in 0..n_samples {
        let mut exc = if n == 0 { 1.0 } else { 0.0 };
        for ap in &mut in_ap {
            exc = ap.process(exc);
        }

        let mut y = [0.0_f64; 4];
        for i in 0..4 {
            let raw = lines[i][idx[i]];
            lp[i] = (1.0 - pole[i]) * raw + pole[i] * lp[i];
            y[i] = lp[i] * g_dc[i];
        }

        let t = n as f64 / SR as f64;
        let bloom = (1.0 - (-t / bloom_tau).exp()).powi(2);
        let raw_l = (y[0] + y[1] - y[2] - y[3]) * 0.5;
        let raw_r = (y[0] - y[1] + y[2] - y[3]) * 0.5;
        let sl = shimmer_l.process(raw_l, n) * bloom;
        let sr = shimmer_r.process(raw_r, n) * bloom;

        let dst = n + pre;
        if dst < n_samples {
            out_l[dst] += sl;
            out_r[dst] += sr;
        }

        let half_sum = 0.5 * (y[0] + y[1] + y[2] + y[3]);
        let signs = [1.0, -1.0, 1.0, -1.0];
        for i in 0..4 {
            lines[i][idx[i]] = (half_sum - y[i]) + exc * signs[i] * 0.4;
            idx[i] += 1;
            if idx[i] >= delays[i] {
                idx[i] = 0;
            }
        }
    }

    (out_l, out_r)
}

// =========================================================================
// ۵) NOCTURNE: Bauer Head-Shadow Crossfeed + Warm Wood 8ch FDN
// =========================================================================
fn gen_nocturne_binaural(profile: AcousticProfile) -> (Vec<f64>, Vec<f64>) {
    let (rt_m, pre_m, _, _) = profile.factors();
    let delays = [733usize, 941, 1181, 1451, 1759, 2099, 2473, 2909];
    let dur = (2.6 * rt_m).clamp(1.6, 3.6);
    let (mut l, mut r) = run_hadamard_fdn8(&delays, 2.2 * rt_m, 0.45 * rt_m, dur, 14.0 * pre_m);

    let room_er: [(f64, f64, f64); 5] = [
        (8.5, 0.30, -0.18),
        (13.2, -0.16, 0.28),
        (18.9, 0.22, 0.14),
        (24.6, -0.15, -0.20),
        (30.8, 0.16, -0.13),
    ];
    for (ms, gl, gr) in room_er {
        let k = (ms * pre_m * 0.001 * SR as f64) as usize;
        if k < l.len() {
            l[k] += gl * 0.55;
            r[k] += gr * 0.55;
        }
    }

    let it_delay = 20usize;
    let p_shadow = (-2.0 * PI * 700.0 / SR as f64).exp();
    let orig_l = l.clone();
    let orig_r = r.clone();
    let mut s_l = 0.0_f64;
    let mut s_r = 0.0_f64;
    for n in 0..l.len() {
        let src_l = if n >= it_delay {
            orig_l[n - it_delay]
        } else {
            0.0
        };
        let src_r = if n >= it_delay {
            orig_r[n - it_delay]
        } else {
            0.0
        };
        s_l = (1.0 - p_shadow) * src_l + p_shadow * s_l;
        s_r = (1.0 - p_shadow) * src_r + p_shadow * s_r;
        l[n] = orig_l[n] * 0.90 + s_r * 0.18;
        r[n] = orig_r[n] * 0.90 + s_l * 0.18;
    }

    (l, r)
}

// =========================================================================
// ابزارهای DSP، نرمال‌سازی L2 و نوشتن WAV 32-bit PCM
// =========================================================================

fn finalize_ir(l: &mut [f64], r: &mut [f64]) {
    let n = l.len().min(r.len());
    if n == 0 {
        return;
    }

    let mut prev_xl = 0.0;
    let mut prev_yl = 0.0;
    let mut prev_xr = 0.0;
    let mut prev_yr = 0.0;
    for i in 0..n {
        let yl = l[i] - prev_xl + 0.997 * prev_yl;
        prev_xl = l[i];
        prev_yl = yl;
        l[i] = yl;

        let yr = r[i] - prev_xr + 0.997 * prev_yr;
        prev_xr = r[i];
        prev_yr = yr;
        r[i] = yr;
    }

    let fade = ((0.120 * SR as f64) as usize).min(n / 4);
    for k in 0..fade {
        let idx = n - fade + k;
        let w = 0.5 * (1.0 + (PI * (k as f64 / fade as f64)).cos());
        l[idx] *= w;
        r[idx] *= w;
    }

    let e_l: f64 = l.iter().map(|x| x * x).sum();
    let e_r: f64 = r.iter().map(|x| x * x).sum();
    let norm = e_l.max(e_r).sqrt();
    if norm > 1e-12 {
        let scale = 1.0 / norm;
        let mut peak = 0.0_f64;
        for i in 0..n {
            l[i] *= scale;
            r[i] *= scale;
            peak = peak.max(l[i].abs()).max(r[i].abs());
        }
        if peak > 0.95 {
            let s = 0.95 / peak;
            for i in 0..n {
                l[i] *= s;
                r[i] *= s;
            }
        }
    }
}

fn write_wav_i32_stereo(path: &Path, l: &[f64], r: &[f64]) -> Result<(), String> {
    let frames = l.len().min(r.len());
    let data_bytes = (frames as u32)
        .checked_mul(8)
        .ok_or_else(|| "WAV size overflow".to_string())?;
    let riff_size = 36u32 + data_bytes;

    let file = File::create(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    let mut w = BufWriter::new(file);

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes());
    hdr[22..24].copy_from_slice(&2u16.to_le_bytes());
    hdr[24..28].copy_from_slice(&(SR as u32).to_le_bytes());
    hdr[28..32].copy_from_slice(&((SR * 8) as u32).to_le_bytes());
    hdr[32..34].copy_from_slice(&8u16.to_le_bytes());
    hdr[34..36].copy_from_slice(&32u16.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    w.write_all(&hdr).map_err(|e| e.to_string())?;

    let scale = (i32::MAX - 1) as f64;
    for i in 0..frames {
        let sl = (l[i].clamp(-1.0, 1.0) * scale).round() as i32;
        let sr = (r[i].clamp(-1.0, 1.0) * scale).round() as i32;
        w.write_all(&sl.to_le_bytes()).map_err(|e| e.to_string())?;
        w.write_all(&sr.to_le_bytes()).map_err(|e| e.to_string())?;
    }
    w.flush().map_err(|e| e.to_string())
}

struct Allpass {
    buf: Vec<f64>,
    idx: usize,
    g: f64,
}

impl Allpass {
    fn new(len: usize, g: f64) -> Self {
        Self {
            buf: vec![0.0; len.max(1)],
            idx: 0,
            g,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let d = self.buf[self.idx];
        let v = x + self.g * d;
        self.buf[self.idx] = v;
        self.idx += 1;
        if self.idx >= self.buf.len() {
            self.idx = 0;
        }
        d - self.g * v
    }
}

struct ModAllpass {
    buf: Vec<f64>,
    idx: usize,
    base_delay: f64,
    depth: f64,
    rate_rad: f64,
    g: f64,
}

impl ModAllpass {
    fn new(base: usize, depth: f64, rate_hz: f64, g: f64) -> Self {
        let cap = base + depth.ceil() as usize + 8;
        Self {
            buf: vec![0.0; cap],
            idx: 0,
            base_delay: base as f64,
            depth,
            rate_rad: 2.0 * PI * rate_hz / SR as f64,
            g,
        }
    }

    #[inline]
    fn process(&mut self, x: f64, n: usize) -> f64 {
        let len = self.buf.len();
        let delay = self.base_delay + self.depth * (self.rate_rad * n as f64).sin();
        let mut rpos = self.idx as f64 - delay;
        while rpos < 0.0 {
            rpos += len as f64;
        }
        let i0 = (rpos.floor() as usize) % len;
        let i1 = (i0 + 1) % len;
        let frac = rpos - rpos.floor();
        let d = self.buf[i0] * (1.0 - frac) + self.buf[i1] * frac;

        let v = x + self.g * d;
        self.buf[self.idx] = v;
        self.idx = (self.idx + 1) % len;
        d - self.g * v
    }
}

struct DelayLine {
    buf: Vec<f64>,
    idx: usize,
}

impl DelayLine {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0.0; len.max(1)],
            idx: 0,
        }
    }

    #[inline]
    fn push_read(&mut self, x: f64) -> f64 {
        let out = self.buf[self.idx];
        self.buf[self.idx] = x;
        self.idx += 1;
        if self.idx >= self.buf.len() {
            self.idx = 0;
        }
        out
    }

    #[inline]
    fn tap(&self, offset: usize) -> f64 {
        let len = self.buf.len();
        let off = offset.min(len - 1);
        let pos = (self.idx + len - off) % len;
        self.buf[pos]
    }
}

#[inline]
fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}
