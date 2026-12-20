#[cfg(target_os = "linux")]
mod mpris;
mod render;

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, size, window_size, EnterAlternateScreen,
    LeaveAlternateScreen,
};
#[cfg(target_os = "linux")]
use mpris::{MprisBridge, MprisUpdate, RemoteCommand};
use render::{kitty_delete_all, KittyRenderer};
use std::env;
use std::fs;
#[cfg(unix)]
use std::io::Read;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
#[cfg(unix)]
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vinyl_core::audio::AudioAnalyzer;
use vinyl_core::catalog::{CatalogKind, CatalogTabState, Provider};
use vinyl_core::cover::{CoverLookup, CoverManager};
use vinyl_core::dsp::{self, AcousticProfile, AudioFxPreset};
use vinyl_core::model::{
    expand_tilde, fmt_time, is_audio_file, music_home_dir, natural_cmp, persian_layout_to_ascii,
    scan_audio_dir, DirEntry, NextCtx, PrefetchState, RepeatMode, Track, TrackSource,
};
use vinyl_core::mpv::{MpvBackend, MpvSnapshot};
use vinyl_core::soundcloud::{
    download_cli, is_soundcloud_url, search_sync, spawn_download, spawn_download_as,
    spawn_resolve_track_stream_url, spawn_sc_page_stream, spawn_sc_playlist_stream,
    spawn_sc_search_stream, spawn_sc_user_stream,
};
use vinyl_core::spotify::{
    is_spotify_url, spawn_sp_artist_stream, spawn_sp_collection_stream, spawn_sp_page_stream,
    spawn_sp_search_stream,
};
use vinyl_core::visual::{
    pick_theme_for_key, AudioVisualState, Theme, BORDER_DIM, H, ROW_SEL_BG, TEXT_DIM, TEXT_MAIN,
    THEMES, W,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Queue,
    Files,
    SoundCloud,
    Spotify,
}

fn is_combining(ch: char) -> bool {
    let u = ch as u32;
    matches!(
        u,
        0x0300..=0x036F | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06ED | 0xFE00..=0xFE0F
    )
}

fn char_width(ch: char) -> usize {
    if is_combining(ch) {
        return 0;
    }
    let u = ch as u32;
    if matches!(
        u,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
    ) {
        2
    } else {
        1
    }
}

fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

fn clip_width(s: &str, max_w: usize, ellipsis: bool) -> String {
    if max_w == 0 {
        return String::new();
    }
    if str_width(s) <= max_w {
        return s.to_string();
    }
    let target = if ellipsis && max_w >= 2 {
        max_w - 1
    } else {
        max_w
    };
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = char_width(ch);
        if w + cw > target {
            break;
        }
        out.push(ch);
        w += cw;
    }
    if ellipsis && max_w >= 2 {
        out.push('…');
    }
    out
}

fn pad_right(s: &str, width: usize) -> String {
    let clipped = clip_width(s, width, true);
    let rem = width.saturating_sub(str_width(&clipped));
    format!("{clipped}{}", " ".repeat(rem))
}

fn pad_center(s: &str, width: usize) -> String {
    let clipped = clip_width(s, width, true);
    let rem = width.saturating_sub(str_width(&clipped));
    let left = rem / 2;
    format!("{}{clipped}{}", " ".repeat(left), " ".repeat(rem - left))
}

fn fg(c: [u8; 3]) -> String {
    format!("\x1b[38;2;{};{};{}m", c[0], c[1], c[2])
}

fn bg_rgb(c: [u8; 3]) -> String {
    format!("\x1b[48;2;{};{};{}m", c[0], c[1], c[2])
}

fn base_bg(opaque: bool) -> &'static str {
    if opaque {
        "\x1b[48;2;0;0;0m"
    } else {
        "\x1b[49m"
    }
}

fn get_metrics() -> (u16, u16, f32, f32) {
    if let Ok(ws) = window_size() {
        if ws.columns > 0 && ws.rows > 0 {
            let cw = if ws.width > 0 {
                ws.width as f32 / ws.columns as f32
            } else {
                7.0
            };
            let ch = if ws.height > 0 {
                ws.height as f32 / ws.rows as f32
            } else {
                15.5
            };
            return (ws.columns, ws.rows, cw, ch);
        }
    }
    let (c, r) = size().unwrap_or((120, 40));
    (c, r, 7.0, 15.5)
}

fn is_wide_layout(cols: u16, rows_h: u16, cw: f32, ch: f32) -> bool {
    let win_w = cols as f32 * cw;
    let win_h = rows_h as f32 * ch;
    cols >= 104 && win_w >= win_h * 1.15
}

fn is_stacked_layout(cols: u16, rows_h: u16, cw: f32, ch: f32) -> bool {
    !is_wide_layout(cols, rows_h, cw, ch) && rows_h >= 24 && cols >= 44
}

struct TuiGuard {
    active: bool,
    #[cfg(target_os = "linux")]
    opaque_bg: bool,
}

impl TuiGuard {
    fn enter(opaque_bg: bool) -> io::Result<Self> {
        enable_raw_mode()?;
        let mut out = io::stdout();
        // فعال‌سازی Bracketed Paste تا فایل‌های Drag & Drop شده از فایل‌منیجر
        // به‌صورت یک Event::Paste کامل (و نه کلیدهای تکی) به برنامه برسند.
        execute!(out, EnterAlternateScreen, Hide, EnableBracketedPaste)?;
        write!(out, "\x1b[?7l{}\x1b[2J\x1b[H", base_bg(opaque_bg))?;
        out.flush()?;
        Ok(Self {
            active: true,
            #[cfg(target_os = "linux")]
            opaque_bg,
        })
    }

    fn suspend(&mut self) {
        if self.active {
            let mut out = io::stdout();
            let _ = write!(out, "{}\x1b[?2026l\x1b[0m\x1b[?7h", kitty_delete_all());
            let _ = execute!(out, DisableBracketedPaste, Show, LeaveAlternateScreen);
            let _ = out.flush();
            let _ = disable_raw_mode();
            self.active = false;
        }
    }

    #[cfg(target_os = "linux")]
    fn resume(&mut self) {
        if !self.active {
            let _ = enable_raw_mode();
            let mut out = io::stdout();
            let _ = execute!(out, EnterAlternateScreen, Hide, EnableBracketedPaste);
            let _ = write!(out, "\x1b[?7l{}\x1b[2J\x1b[H", base_bg(self.opaque_bg));
            let _ = out.flush();
            self.active = true;
        }
    }
}

impl Drop for TuiGuard {
    fn drop(&mut self) {
        self.suspend();
    }
}

struct CliConfig {
    targets: Vec<String>,
    sc_query: Option<String>,
    sc_auto_play: bool,
    sc_print: bool,
    sc_limit: usize,
    dl_url: Option<String>,
    list_dir: Option<PathBuf>,
    cookies: Option<String>,
    theme_override: Option<usize>,
    repeat: RepeatMode,
    shuffle: bool,
    fps: u32,
    opaque_bg: bool,
}

fn parse_cli() -> Result<CliConfig, String> {
    let mut cfg = CliConfig {
        targets: Vec::new(),
        sc_query: None,
        sc_auto_play: false,
        sc_print: false,
        sc_limit: 15,
        dl_url: None,
        list_dir: None,
        cookies: None,
        theme_override: None,
        repeat: RepeatMode::All,
        shuffle: false,
        fps: 20,
        opaque_bg: false,
    };

    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-h" | "--help" | "help" => {
                print_help();
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("vinyl {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--shuffle" => cfg.shuffle = true,
            "--opaque-bg" => cfg.opaque_bg = true,
            "--play" => cfg.sc_auto_play = true,
            "--print" => cfg.sc_print = true,
            "--cookies" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("--cookies requires a browser name (e.g. firefox)")?;
                cfg.cookies = Some(v.clone());
            }
            "--fps" => {
                i += 1;
                let v = args.get(i).ok_or("--fps requires a number (10..60)")?;
                cfg.fps = v.parse::<u32>().unwrap_or(20).clamp(10, 60);
            }
            "--limit" => {
                i += 1;
                let v = args.get(i).ok_or("--limit requires a number (1..30)")?;
                cfg.sc_limit = v.parse::<usize>().unwrap_or(15).clamp(1, 30);
            }
            "--repeat" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("--repeat requires off|all|one")?
                    .to_lowercase();
                cfg.repeat = match v.as_str() {
                    "off" => RepeatMode::Off,
                    "all" => RepeatMode::All,
                    "one" => RepeatMode::One,
                    _ => return Err(format!("Invalid repeat mode: {v}")),
                };
            }
            "--theme" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("--theme requires auto|crimson|amber|arch|jade|gold")?
                    .to_lowercase();
                cfg.theme_override = match v.as_str() {
                    "auto" => None,
                    "crimson" => Some(0),
                    "amber" => Some(1),
                    "arch" => Some(2),
                    "jade" => Some(3),
                    "gold" => Some(4),
                    _ => return Err(format!("Invalid theme: {v}")),
                };
            }
            "play" => {
                i += 1;
                if let Some(t) = args.get(i) {
                    cfg.targets.push(t.clone());
                } else {
                    return Err("play requires a file, folder, or SoundCloud URL".to_string());
                }
            }
            "dl" | "download" => {
                i += 1;
                if let Some(u) = args.get(i) {
                    cfg.dl_url = Some(u.clone());
                } else {
                    return Err("dl requires a SoundCloud track or playlist URL".to_string());
                }
            }
            "search" | "sc" => {
                let mut words = Vec::new();
                i += 1;
                while i < args.len() && !args[i].starts_with("--") {
                    words.push(args[i].clone());
                    i += 1;
                }
                if words.is_empty() {
                    return Err("search/sc requires a query or SoundCloud URL".to_string());
                }
                cfg.sc_query = Some(words.join(" "));
                continue;
            }
            "list" => {
                i += 1;
                let p = args
                    .get(i)
                    .map(PathBuf::from)
                    .unwrap_or_else(music_home_dir);
                cfg.list_dir = Some(p);
            }
            _ => cfg.targets.push(a.clone()),
        }
        i += 1;
    }
    Ok(cfg)
}

fn print_help() {
    println!(
        "\
VINYL v{} — Gramophone TUI Player (Kitty + mpv + PipeWire FFT + SoundCloud)

USAGE:
  vinyl                             Open in ~/Music
  vinyl <file|dir|sc-url>...        Play local files, folders, or SoundCloud track/playlist
  vinyl play <file|dir|sc-url>      Explicitly play a target
  vinyl search <query|url>          Open TUI & search SoundCloud or load playlist URL (alias: sc)
  vinyl sc <query> --play           Search SoundCloud & auto-play top result
  vinyl sc <query|url> --print      Print SoundCloud results/playlist in terminal
  vinyl dl <url>                    Download SoundCloud track/playlist to ~/Music (m4a + cover)
  vinyl list [dir]                  List audio files in a directory

OPTIONS:
  --cookies <browser>   Pass browser cookies to yt-dlp/mpv (e.g. firefox, brave)
  --theme <name>        auto | crimson | amber | arch | jade | gold
  --repeat <mode>       off | all | one  (default: all)
  --shuffle             Start with shuffle enabled
  --fps <10..60>        Render FPS (default: 20)
  --limit <1..30>       SoundCloud search results limit (default: 15)
  --opaque-bg           Force solid #000000 image background
  -h, --help            Show this help
  -V, --version         Show version",
        env!("CARGO_PKG_VERSION")
    );
}

struct App {
    mpv: MpvBackend,
    audio: AudioAnalyzer,
    renderer: KittyRenderer,
    covers: CoverManager,
    applied_cover_key: Option<String>,
    running: bool,
    opaque_bg: bool,
    cookies: Option<String>,
    sc_limit: usize,

    queue: Vec<Track>,
    current_idx: Option<usize>,
    queue_cursor: usize,
    queue_scroll: usize,
    repeat: RepeatMode,
    shuffle: bool,
    theme_override: Option<usize>,
    consecutive_errors: usize,

    #[cfg(target_os = "linux")]
    mpris: Option<MprisBridge>,
    track_serial: u64,
    #[cfg(target_os = "linux")]
    mpris_track_id: String,

    browse_dir: PathBuf,
    browse_entries: Vec<DirEntry>,
    browse_cursor: usize,
    browse_scroll: usize,

    sc_tab: CatalogTabState,
    sp_tab: CatalogTabState,
    sc_typing: bool,
    sp_typing: bool,
    sc_auto_play: bool,
    sc_load_all_to_queue: bool,

    prefetch: PrefetchState,
    prefetch_fallback: Option<(u64, String, Instant)>,

    dl_rx: Option<Receiver<Result<String, String>>>,
    dl_active: bool,

    tab: Tab,
    narrow_panel: bool,
    show_vis: bool,
    fx_preset: AudioFxPreset,
    fx_profile: AcousticProfile,
    ipc_rx: Option<Receiver<Vec<String>>>,
    ipc_path: Option<PathBuf>,

    bass_smooth: f32,
    mid_smooth: f32,
    high_smooth: f32,
    clock: f64,
    marquee_t: f64,
    frame_no: u64,
    last_tick: Instant,

    toast: Option<(String, Instant)>,
    last_size: (u16, u16),
    seed: u64,
}

impl App {
    fn new(cfg: CliConfig) -> Result<Self, String> {
        let mpv = MpvBackend::new(cfg.cookies.as_deref())?;
        let audio = AudioAnalyzer::start();
        // ویژوال‌ایزر به‌صورت پیش‌فرض خاموش است؛ پس کاور از ابتدا در حالت بزرگ/استاتیک قرار می‌گیرد.
        let mut renderer = KittyRenderer::new();
        renderer.set_vis_expanded(true);
        #[cfg(target_os = "linux")]
        let mpris = MprisBridge::start().ok();
        let (ipc_rx, ipc_path) = start_ipc_listener();
        let default_dir = {
            let m = music_home_dir();
            if m.is_dir() {
                m
            } else {
                env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            }
        };

        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;

        let mut app = Self {
            mpv,
            audio,
            renderer,
            covers: CoverManager::new(),
            applied_cover_key: None,
            running: true,
            opaque_bg: cfg.opaque_bg,
            cookies: cfg.cookies,
            sc_limit: cfg.sc_limit,

            queue: Vec::new(),
            current_idx: None,
            queue_cursor: 0,
            queue_scroll: 0,
            repeat: cfg.repeat,
            shuffle: cfg.shuffle,
            theme_override: cfg.theme_override,
            consecutive_errors: 0,

            #[cfg(target_os = "linux")]
            mpris,
            track_serial: 0,
            #[cfg(target_os = "linux")]
            mpris_track_id: String::new(),

            browse_dir: default_dir,
            browse_entries: Vec::new(),
            browse_cursor: 0,
            browse_scroll: 0,

            sc_tab: CatalogTabState::new(),
            sp_tab: CatalogTabState::new(),
            sc_typing: false,
            sp_typing: false,
            sc_auto_play: cfg.sc_auto_play,
            sc_load_all_to_queue: false,

            prefetch: PrefetchState::Idle,
            prefetch_fallback: None,

            dl_rx: None,
            dl_active: false,

            tab: Tab::Queue,
            narrow_panel: false,
            show_vis: false,
            fx_preset: AudioFxPreset::Off,
            fx_profile: AcousticProfile::Balanced,
            ipc_rx,
            ipc_path,

            bass_smooth: 0.0,
            mid_smooth: 0.0,
            high_smooth: 0.0,
            clock: 0.0,
            marquee_t: 0.0,
            frame_no: 0,
            last_tick: Instant::now(),

            toast: None,
            last_size: (0, 0),
            seed,
        };

        app.refresh_browser();

        let mut first_sc_url: Option<String> = None;
        let mut start_idx: usize = 0;
        let single_file_mode = cfg.targets.len() == 1;
        for t in cfg.targets {
            if is_soundcloud_url(&t) {
                if first_sc_url.is_none() {
                    first_sc_url = Some(t);
                }
            } else {
                let p = expand_tilde(&t);
                if p.is_dir() {
                    let found = scan_audio_dir(&p);
                    app.queue.extend(found.into_iter().map(Track::from_path));
                    app.browse_dir = p;
                    app.refresh_browser();
                } else if is_audio_file(&p) {
                    if let Some(par) = p.parent() {
                        let par_buf = if par.as_os_str().is_empty() {
                            PathBuf::from(".")
                        } else {
                            par.to_path_buf()
                        };
                        app.browse_dir = par_buf.clone();
                        app.refresh_browser();

                        if single_file_mode {
                            let target_canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                            let sibs = scan_audio_dir(&par_buf);
                            let mut found_match = false;
                            for (idx, sp) in sibs.into_iter().enumerate() {
                                let sp_canon = fs::canonicalize(&sp).unwrap_or_else(|_| sp.clone());
                                if sp == p || sp_canon == target_canon {
                                    start_idx = idx;
                                    found_match = true;
                                }
                                app.queue.push(Track::from_path(sp));
                            }
                            if !found_match {
                                start_idx = app.queue.len();
                                app.queue.push(Track::from_path(p));
                            }
                            continue;
                        }
                    }
                    app.queue.push(Track::from_path(p));
                }
            }
        }

        if !app.queue.is_empty() {
            let idx = start_idx.min(app.queue.len() - 1);
            app.play_index(idx);
        } else if let Some(url) = first_sc_url {
            app.tab = Tab::SoundCloud;
            app.narrow_panel = true;
            app.sc_tab.query = url.clone();
            app.sc_load_all_to_queue = true;
            app.trigger_sc_search(url);
        } else if let Some(q) = cfg.sc_query {
            app.sc_tab.query = q.clone();
            app.sp_tab.query = q.clone();
            app.narrow_panel = true;
            if is_spotify_url(&q) {
                app.tab = Tab::Spotify;
                app.trigger_sp_search(q);
            } else {
                app.tab = Tab::SoundCloud;
                app.trigger_sc_search(q);
            }
        } else {
            app.set_toast("[y] yazi  [/] Search/URL  [w] Download  [2] Files", 5.0);
        }

        Ok(app)
    }

    fn rand_idx(&mut self, len: usize) -> usize {
        self.seed = self
            .seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.seed >> 33) as usize) % len.max(1)
    }

    fn active_next_ctx(&self) -> NextCtx {
        if self.tab == Tab::SoundCloud && !self.sc_tab.items.is_empty() {
            NextCtx::Sc
        } else if self.tab == Tab::Spotify && !self.sp_tab.items.is_empty() {
            NextCtx::Spotify
        } else {
            NextCtx::Queue
        }
    }

    fn catalog_state(&self, ctx: NextCtx) -> Option<&CatalogTabState> {
        match ctx {
            NextCtx::Sc => Some(&self.sc_tab),
            NextCtx::Spotify => Some(&self.sp_tab),
            NextCtx::Queue => None,
        }
    }

    fn next_target(&self, ctx: NextCtx, idx: usize) -> Option<(String, TrackSource)> {
        match ctx {
            NextCtx::Queue => {
                let tr = self.queue.get(idx)?;
                if !tr.is_streamable_remote() {
                    return None;
                }
                Some((tr.target(), tr.source.clone()))
            }
            NextCtx::Sc | NextCtx::Spotify => {
                let state = self.catalog_state(ctx)?;
                let item = state.items.get(idx)?;
                if !item.is_track() {
                    return None;
                }
                let tr = Track::from_catalog(item.clone());
                Some((tr.target(), tr.source.clone()))
            }
        }
    }

    fn next_target_url(&self, ctx: NextCtx, idx: usize) -> Option<String> {
        self.next_target(ctx, idx).map(|(target, _)| target)
    }

    fn prefetch_context_valid(
        &self,
        for_serial: u64,
        ctx: NextCtx,
        next_idx: usize,
        orig_url: &str,
    ) -> bool {
        for_serial == self.track_serial
            && ctx == self.active_next_ctx()
            && self.next_target_url(ctx, next_idx).as_deref() == Some(orig_url)
    }

    /// در صورت معتبر بودن برنامه‌ی prefetch جاری، آن را برمی‌گرداند.
    fn prefetch_plan(&self) -> Option<(u64, NextCtx, usize, String)> {
        let (for_serial, ctx, next_idx, orig_url) = match &self.prefetch {
            PrefetchState::Idle => return None,
            PrefetchState::Resolving {
                for_serial,
                ctx,
                next_idx,
                orig_url,
                ..
            } => (*for_serial, *ctx, *next_idx, orig_url.clone()),
            PrefetchState::Ready {
                for_serial,
                ctx,
                next_idx,
                orig_url,
            } => (*for_serial, *ctx, *next_idx, orig_url.clone()),
            PrefetchState::Attempted {
                for_serial,
                ctx,
                next_idx,
                orig_url,
            } => (*for_serial, *ctx, *next_idx, orig_url.clone()),
        };
        if !self.prefetch_context_valid(for_serial, ctx, next_idx, &orig_url) {
            return None;
        }
        Some((for_serial, ctx, next_idx, orig_url))
    }

    /// اگر prefetch در وضعیت Ready و معتبر باشد آن را مصرف می‌کند (Idle).
    fn take_ready_prefetch(&mut self) -> Option<(NextCtx, usize, String)> {
        let (for_serial, ctx, next_idx, orig_url) = match &self.prefetch {
            PrefetchState::Ready {
                for_serial,
                ctx,
                next_idx,
                orig_url,
            } => (*for_serial, *ctx, *next_idx, orig_url.clone()),
            _ => return None,
        };
        if !self.prefetch_context_valid(for_serial, ctx, next_idx, &orig_url) {
            self.cancel_prefetch();
            return None;
        }
        self.prefetch = PrefetchState::Idle;
        Some((ctx, next_idx, orig_url))
    }

    /// ابطال خودکار prefetch در صورت تغییر وضعیت (بدون دست‌زدن به ترک جاری).
    fn validate_prefetch(&mut self) {
        if matches!(self.prefetch, PrefetchState::Idle) {
            return;
        }
        if self.prefetch_plan().is_none() {
            self.cancel_prefetch();
        }
    }

    /// شاخص ترک بعدی مطابق repeat/shuffle؛ برای shuffle انتخاب تصادفی همان‌جا
    /// در PrefetchState ذخیره می‌شود تا هنگام انتقال دقیقاً همان ترک پخش شود.
    fn peek_next_index(&mut self) -> Option<(NextCtx, usize)> {
        if self.repeat == RepeatMode::One {
            return None;
        }
        match self.active_next_ctx() {
            NextCtx::Sc | NextCtx::Spotify => {
                let ctx = self.active_next_ctx();
                let state = match ctx {
                    NextCtx::Sc => &self.sc_tab,
                    NextCtx::Spotify => &self.sp_tab,
                    NextCtx::Queue => return None,
                };
                let len = state.items.len();
                let playable = state.playable_indices();
                if playable.is_empty() {
                    return None;
                }
                let cur = self.current_catalog_index(ctx).unwrap_or(state.cursor);
                if self.shuffle && playable.len() > 1 {
                    let mut nxt = playable[self.rand_idx(playable.len())];
                    if nxt == cur {
                        let pos = playable.iter().position(|&i| i == nxt).unwrap_or(0);
                        nxt = playable[(pos + 1) % playable.len()];
                    }
                    return Some((ctx, nxt));
                }
                if let Some(nxt) = (cur.saturating_add(1)..len).find(|&i| state.items[i].is_track())
                {
                    return Some((ctx, nxt));
                }
                if self.repeat == RepeatMode::All {
                    return playable.first().map(|&i| (ctx, i));
                }
                None
            }
            NextCtx::Queue => {
                if self.queue.is_empty() {
                    return None;
                }
                let cur = self.current_idx.unwrap_or(0);
                if self.shuffle && self.queue.len() > 1 {
                    let mut nxt = self.rand_idx(self.queue.len());
                    if nxt == cur {
                        nxt = (cur + 1) % self.queue.len();
                    }
                    return Some((NextCtx::Queue, nxt));
                }
                let nxt = cur + 1;
                if nxt < self.queue.len() {
                    Some((NextCtx::Queue, nxt))
                } else if self.repeat == RepeatMode::All {
                    Some((NextCtx::Queue, 0))
                } else {
                    None
                }
            }
        }
    }

    /// فقط در ثانیه‌های پایانی ترک فعلی و فقط برای ترک بعدیِ SoundCloud،
    /// لینک مستقیم را در پس‌زمینه استخراج می‌کند (مصرف نت حداقلی).
    fn maybe_start_prefetch(&mut self, snap: &MpvSnapshot) {
        if !matches!(self.prefetch, PrefetchState::Idle) {
            return;
        }
        if snap.paused || snap.idle {
            return;
        }
        if !(snap.duration.is_finite() && snap.duration > 5.0) {
            return;
        }
        if !(snap.time.is_finite() && snap.time > 0.0) {
            return;
        }
        let remaining = snap.duration - snap.time;
        if remaining <= 0.0 {
            return;
        }
        let near_end = if snap.duration < 30.0 {
            remaining < snap.duration * 0.4
        } else {
            remaining < 18.0
        };
        if !near_end {
            return;
        }
        let Some((ctx, next_idx)) = self.peek_next_index() else {
            return;
        };
        let Some((orig_url, source)) = self.next_target(ctx, next_idx) else {
            return;
        };
        let rx = spawn_resolve_track_stream_url(source.clone(), self.cookies.clone());
        self.prefetch = PrefetchState::Resolving {
            for_serial: self.track_serial,
            ctx,
            next_idx,
            orig_url,
            source,
            rx,
        };
    }

    fn poll_prefetch(&mut self) {
        let (for_serial, ctx, next_idx, orig_url) = match &self.prefetch {
            PrefetchState::Resolving {
                for_serial,
                ctx,
                next_idx,
                orig_url,
                ..
            } => (*for_serial, *ctx, *next_idx, orig_url.clone()),
            _ => return,
        };
        let resolved = match &self.prefetch {
            PrefetchState::Resolving { rx, .. } => match rx.try_recv() {
                Ok(v) => v,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => None,
            },
            _ => return,
        };
        if !self.prefetch_context_valid(for_serial, ctx, next_idx, &orig_url) {
            self.cancel_prefetch();
            return;
        }
        match resolved {
            Some(direct) => {
                self.mpv.append_url(&direct);
                self.prefetch = PrefetchState::Ready {
                    for_serial,
                    ctx,
                    next_idx,
                    orig_url,
                };
            }
            None => {
                self.prefetch = PrefetchState::Attempted {
                    for_serial,
                    ctx,
                    next_idx,
                    orig_url,
                };
            }
        }
    }

    /// ابطال تمیز prefetch؛ اگر لینک مستقیم به mpv اضافه شده بود، حذفش می‌کند.
    fn cancel_prefetch(&mut self) {
        let ready_path = match &self.prefetch {
            PrefetchState::Ready {
                for_serial,
                ctx,
                next_idx,
                orig_url,
            } => {
                let (pos, count) = self.mpv.playlist_counts();
                let trailing = ctx == &self.active_next_ctx()
                    && self.next_target_url(*ctx, *next_idx).as_deref() == Some(orig_url.as_str());
                if *for_serial == self.track_serial && trailing && pos >= 0 {
                    let cur = pos as usize;
                    if count > cur + 1 {
                        Some((cur, count))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((cur, count)) = ready_path {
            self.mpv.clear_trailing_playlist(cur, count);
        }
        self.prefetch = PrefetchState::Idle;
    }

    /// ترک prefetch‌شده را بدون load مجدد به‌عنوان ترک جاری قبول می‌کند.
    fn adopt_prefetched_track(&mut self, ctx: NextCtx, next_idx: usize, orig_url: String) {
        let (new_idx, title) = match ctx {
            NextCtx::Queue => {
                if next_idx >= self.queue.len() {
                    return;
                }
                (next_idx, self.queue[next_idx].title.clone())
            }
            NextCtx::Sc | NextCtx::Spotify => {
                let state = match ctx {
                    NextCtx::Sc => &self.sc_tab,
                    NextCtx::Spotify => &self.sp_tab,
                    NextCtx::Queue => return,
                };
                let Some(item) = state.items.get(next_idx).cloned() else {
                    return;
                };
                if !item.is_track() {
                    return;
                }
                let qidx = self.queue.len();
                self.queue.push(Track::from_catalog(item));
                if ctx == NextCtx::Sc {
                    self.sc_tab.cursor = next_idx;
                } else {
                    self.sp_tab.cursor = next_idx;
                }
                (qidx, self.queue[qidx].title.clone())
            }
        };
        self.current_idx = Some(new_idx);
        self.queue_cursor = new_idx;
        self.marquee_t = 0.0;
        self.track_serial = self.track_serial.wrapping_add(1);
        #[cfg(target_os = "linux")]
        {
            self.mpris_track_id = format!("/com/vinyl/track/{}", self.track_serial);
        }
        self.consecutive_errors = 0;
        // اگر پروفایل آکوستیک عوض شده (مثلاً از فایل محلی به SoundCloud یا برعکس)،
        // گراف لازم را ست می‌کنیم؛ در حالت SC→SC دست به af نمی‌زنیم تا گپ صوتی نباشد.
        if self.fx_preset != AudioFxPreset::Off {
            let prof = Self::resolve_fx_profile_for_track(self.current_track());
            if prof != self.fx_profile {
                if let Ok(Some(graph)) = dsp::build_lavfi_graph(self.fx_preset, prof) {
                    self.mpv.set_lavfi_af(Some(&graph));
                    self.fx_profile = prof;
                }
            }
        }
        // حذف ورودی قبلی در mpv تا فقط ترک جاری (pos=0) در پلی‌لیست بماند.
        self.mpv.remove_playlist_index(0);
        self.prefetch = PrefetchState::Idle;
        self.prefetch_fallback = Some((self.track_serial, orig_url, Instant::now()));
        self.set_toast(format!("♪ {title}"), 2.6);
    }

    fn set_toast(&mut self, msg: impl Into<String>, secs: f32) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs_f32(secs)));
    }

    /// انتخاب پروفایل آکوستیک برای ترک: فقط فایل‌های محلی آنالیز می‌شوند؛
    /// SoundCloud/URL یا نبود ترک بدون تأخیر روی Balanced می‌ماند.
    fn resolve_fx_profile_for_track(track: Option<&Track>) -> AcousticProfile {
        match track.map(|tr| &tr.source) {
            Some(TrackSource::Local(path)) => dsp::analyze_track_profile(path),
            _ => AcousticProfile::Balanced,
        }
    }

    fn cycle_fx_preset(&mut self) {
        let next = self.fx_preset.next();
        if next == AudioFxPreset::Off {
            self.fx_preset = AudioFxPreset::Off;
            self.fx_profile = AcousticProfile::Balanced;
            self.mpv.set_lavfi_af(None);
            self.set_toast("FX: OFF — Bypass (Dry)", 2.4);
            return;
        }
        let prof = Self::resolve_fx_profile_for_track(self.current_track());
        match dsp::build_lavfi_graph(next, prof) {
            Ok(graph) => {
                self.fx_preset = next;
                self.fx_profile = prof;
                self.mpv.set_lavfi_af(graph.as_deref());
                self.set_toast(
                    format!(
                        "FX: {} [{}] — {}",
                        next.label(),
                        prof.label(),
                        next.description()
                    ),
                    2.8,
                );
            }
            Err(err) => {
                self.fx_preset = AudioFxPreset::Off;
                self.fx_profile = AcousticProfile::Balanced;
                self.mpv.set_lavfi_af(None);
                self.set_toast(format!("FX error: {err}"), 4.0);
            }
        }
    }

    fn current_track(&self) -> Option<&Track> {
        self.current_idx.and_then(|i| self.queue.get(i))
    }

    fn active_theme(&self) -> Theme {
        if let Some(idx) = self.theme_override {
            THEMES[idx % THEMES.len()]
        } else if let Some(tr) = self.current_track() {
            pick_theme_for_key(&tr.title)
        } else {
            THEMES[0]
        }
    }

    fn refresh_browser(&mut self) {
        let mut entries = Vec::new();
        if let Some(parent) = self.browse_dir.parent() {
            if parent != self.browse_dir {
                entries.push(DirEntry {
                    label: ".. (parent)".to_string(),
                    path: parent.to_path_buf(),
                    is_dir: true,
                    is_parent: true,
                });
            }
        }
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        if let Ok(rd) = fs::read_dir(&self.browse_dir) {
            for item in rd.flatten() {
                let p = item.path();
                let name = item.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                if p.is_dir() {
                    dirs.push(DirEntry {
                        label: name,
                        path: p,
                        is_dir: true,
                        is_parent: false,
                    });
                } else if is_audio_file(&p) {
                    files.push(DirEntry {
                        label: name,
                        path: p,
                        is_dir: false,
                        is_parent: false,
                    });
                }
            }
        }
        dirs.sort_by(|a, b| natural_cmp(&a.label, &b.label));
        files.sort_by(|a, b| natural_cmp(&a.label, &b.label));
        entries.extend(dirs);
        entries.extend(files);
        self.browse_entries = entries;
        if self.browse_cursor >= self.browse_entries.len() {
            self.browse_cursor = self.browse_entries.len().saturating_sub(1);
        }
        self.browse_scroll = 0;
    }

    fn play_index(&mut self, idx: usize) {
        if self.queue.is_empty() {
            return;
        }
        self.cancel_prefetch();
        self.prefetch_fallback = None;
        let i = idx % self.queue.len();
        self.current_idx = Some(i);
        self.queue_cursor = i;
        self.marquee_t = 0.0;
        self.track_serial = self.track_serial.wrapping_add(1);
        #[cfg(target_os = "linux")]
        {
            self.mpris_track_id = format!("/com/vinyl/track/{}", self.track_serial);
        }
        let target = self.queue[i].target();
        let title = self.queue[i].title.clone();
        // اگر FX فعال است، پروفایل ترک جدید را پیش از load محاسبه و IR/گراف همان ترک
        // را روی mpv ست می‌کنیم تا ترک جدید از نمونه صفر با IR دقیق خودش شروع شود.
        if self.fx_preset != AudioFxPreset::Off {
            let prof = Self::resolve_fx_profile_for_track(Some(&self.queue[i]));
            if let Ok(Some(graph)) = dsp::build_lavfi_graph(self.fx_preset, prof) {
                self.mpv.set_lavfi_af(Some(&graph));
                self.fx_profile = prof;
            }
        }
        self.mpv.load(&target);
        self.set_toast(format!("♪ {title}"), 2.6);
    }

    fn current_catalog_index(&self, ctx: NextCtx) -> Option<usize> {
        let state = self.catalog_state(ctx)?;
        let cur = self.current_track()?;
        let identity = cur.identity_key();
        state.items.iter().position(|it| it.url == identity)
    }

    fn play_catalog_index(&mut self, tab: Tab, idx: usize) {
        let state = match tab {
            Tab::SoundCloud => &self.sc_tab,
            Tab::Spotify => &self.sp_tab,
            _ => return,
        };
        if state.items.is_empty() {
            return;
        }
        let i = idx % state.items.len();
        let chosen = state.items[i].clone();
        if chosen.is_track() {
            self.cancel_prefetch();
            let qidx = self.queue.len();
            self.queue.push(Track::from_catalog(chosen));
            self.consecutive_errors = 0;
            if tab == Tab::SoundCloud {
                self.sc_tab.cursor = i;
            } else {
                self.sp_tab.cursor = i;
            }
            self.play_index(qidx);
            self.narrow_panel = false;
        } else {
            self.open_catalog_item(tab, i);
        }
    }

    fn open_catalog_item(&mut self, tab: Tab, idx: usize) {
        let item = match tab {
            Tab::SoundCloud => self.sc_tab.items.get(idx).cloned(),
            Tab::Spotify => self.sp_tab.items.get(idx).cloned(),
            _ => None,
        };
        let Some(item) = item else {
            return;
        };
        if item.is_track() {
            self.play_catalog_index(tab, idx);
            return;
        }
        let (breadcrumb, rx) = match (tab, item.provider, item.kind) {
            (Tab::SoundCloud, Provider::SoundCloud, CatalogKind::Artist) => (
                format!("Account: {}", item.title),
                spawn_sc_user_stream(item.id.clone(), None),
            ),
            (Tab::SoundCloud, Provider::SoundCloud, _) => (
                format!("Playlist: {}", item.title),
                spawn_sc_playlist_stream(item.url.clone(), None),
            ),
            (Tab::Spotify, Provider::Spotify, CatalogKind::Artist) => (
                format!("Artist: {}", item.title),
                spawn_sp_artist_stream(item.id.clone(), None),
            ),
            (Tab::Spotify, Provider::Spotify, CatalogKind::Album) => (
                format!("Album: {}", item.title),
                spawn_sp_collection_stream(CatalogKind::Album, item.id.clone(), None),
            ),
            (Tab::Spotify, Provider::Spotify, _) => (
                format!("Playlist: {}", item.title),
                spawn_sp_collection_stream(CatalogKind::Playlist, item.id.clone(), None),
            ),
            _ => return,
        };
        let state = if tab == Tab::SoundCloud {
            &mut self.sc_tab
        } else {
            &mut self.sp_tab
        };
        state.push_history();
        state.begin_view(breadcrumb, rx);
    }

    fn catalog_back(&mut self, tab: Tab) {
        let state = if tab == Tab::SoundCloud {
            &mut self.sc_tab
        } else {
            &mut self.sp_tab
        };
        if state.pop_history() {
            self.set_toast("← Back", 1.2);
        } else {
            self.set_toast("No previous catalog view", 1.6);
        }
    }

    fn load_more_catalog(&mut self, tab: Tab) {
        let state = if tab == Tab::SoundCloud {
            &mut self.sc_tab
        } else {
            &mut self.sp_tab
        };
        if state.loading || state.loading_more {
            return;
        }
        let Some(cursor) = state.next_cursor.take() else {
            return;
        };
        let rx = match tab {
            Tab::SoundCloud => spawn_sc_page_stream(cursor),
            Tab::Spotify => spawn_sp_page_stream(cursor),
            _ => return,
        };
        state.begin_more(rx);
    }

    fn maybe_load_more_catalog(&mut self, tab: Tab) {
        let should = match tab {
            Tab::SoundCloud => self.sc_tab.should_load_more(4),
            Tab::Spotify => self.sp_tab.should_load_more(4),
            _ => false,
        };
        if should {
            self.load_more_catalog(tab);
        }
    }

    fn catalog_tracks(&self, tab: Tab) -> Vec<Track> {
        let state = if tab == Tab::SoundCloud {
            &self.sc_tab
        } else {
            &self.sp_tab
        };
        state
            .items
            .iter()
            .filter(|it| it.is_track())
            .cloned()
            .map(Track::from_catalog)
            .collect()
    }

    fn catalog_add_all(&mut self, tab: Tab, play_now: bool) {
        let tracks = self.catalog_tracks(tab);
        if tracks.is_empty() {
            self.set_toast("No tracks loaded in this view", 2.2);
            return;
        }
        let start = self.queue.len();
        let n = tracks.len();
        self.cancel_prefetch();
        self.queue.extend(tracks);
        if play_now {
            self.consecutive_errors = 0;
            self.play_index(start);
            self.set_toast(format!("▶ Playing {n} track(s)"), 2.4);
        } else {
            self.set_toast(format!("+ Queued {n} track(s)"), 2.2);
        }
    }

    fn poll_catalog_tabs(&mut self) {
        let sc = self.sc_tab.poll(32);
        if let Some(err) = sc.error {
            self.sc_auto_play = false;
            self.sc_load_all_to_queue = false;
            self.set_toast(format!("✗ SoundCloud: {err}"), 4.0);
        }
        if self.sc_auto_play {
            if let Some(idx) = sc.first_track {
                self.sc_auto_play = false;
                self.play_catalog_index(Tab::SoundCloud, idx);
                self.narrow_panel = false;
            }
        }
        if sc.page_done {
            if self.sc_load_all_to_queue {
                self.sc_load_all_to_queue = false;
                self.sc_auto_play = false;
                self.catalog_add_all(Tab::SoundCloud, true);
                self.tab = Tab::Queue;
                self.narrow_panel = false;
            } else if self.sc_tab.items.is_empty() && self.sc_tab.error.is_none() {
                self.sc_tab.error = Some("No tracks found".to_string());
            }
        }

        let sp = self.sp_tab.poll(32);
        if let Some(err) = sp.error {
            self.set_toast(format!("✗ Spotify: {err}"), 4.0);
        }
        if sp.page_done && self.sp_tab.items.is_empty() && self.sp_tab.error.is_none() {
            self.sp_tab.error = Some("No results found".to_string());
        }
    }

    fn trigger_sc_search(&mut self, query: String) {
        let q = query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.cancel_prefetch();
        let rx = spawn_sc_search_stream(q.clone(), self.sc_limit, None, self.cookies.clone());
        self.sc_tab.begin_search(q.clone(), rx);
        if is_soundcloud_url(&q) {
            self.sc_tab.breadcrumb = format!("SoundCloud: {q}");
            self.set_toast("Loading SoundCloud link/playlist...", 3.5);
        } else {
            self.set_toast(format!("Searching SoundCloud: {q}"), 3.0);
        }
    }

    fn trigger_sp_search(&mut self, query: String) {
        let q = query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.cancel_prefetch();
        let rx = spawn_sp_search_stream(q.clone(), None);
        self.sp_tab.begin_search(q.clone(), rx);
        if is_spotify_url(&q) {
            self.sp_tab.breadcrumb = format!("Spotify: {q}");
            self.set_toast("Loading Spotify link...", 3.2);
        } else {
            self.set_toast(format!("Searching Spotify: {q}"), 3.0);
        }
    }

    fn active_catalog_tab(&self) -> Option<Tab> {
        match self.tab {
            Tab::SoundCloud if !self.sc_tab.items.is_empty() => Some(Tab::SoundCloud),
            Tab::Spotify if !self.sp_tab.items.is_empty() => Some(Tab::Spotify),
            _ => None,
        }
    }

    fn catalog_state_for_tab(&self, tab: Tab) -> Option<&CatalogTabState> {
        match tab {
            Tab::SoundCloud => Some(&self.sc_tab),
            Tab::Spotify => Some(&self.sp_tab),
            _ => None,
        }
    }

    fn catalog_ctx_for_tab(tab: Tab) -> Option<NextCtx> {
        match tab {
            Tab::SoundCloud => Some(NextCtx::Sc),
            Tab::Spotify => Some(NextCtx::Spotify),
            _ => None,
        }
    }

    fn next_track(&mut self, auto: bool) {
        if !auto {
            if let Some((ctx, next_idx, orig_url)) = self.take_ready_prefetch() {
                let (pos, _) = self.mpv.playlist_counts();
                if pos <= 0 {
                    self.mpv.playlist_next();
                }
                self.mpv.set_paused(false);
                self.adopt_prefetched_track(ctx, next_idx, orig_url);
                return;
            }
        }
        if let Some(tab) = self.active_catalog_tab() {
            let ctx = Self::catalog_ctx_for_tab(tab).unwrap_or(NextCtx::Queue);
            let Some(state) = self.catalog_state_for_tab(tab) else {
                return;
            };
            let playable = state.playable_indices();
            if playable.is_empty() {
                return;
            }
            let cur = self.current_catalog_index(ctx).unwrap_or(state.cursor);
            if auto && self.repeat == RepeatMode::One {
                if let Some(ci) = self.current_idx {
                    self.play_index(ci);
                } else {
                    self.play_catalog_index(tab, playable[0]);
                }
                return;
            }
            if self.shuffle && playable.len() > 1 {
                let mut nxt = playable[self.rand_idx(playable.len())];
                if nxt == cur {
                    let pos = playable.iter().position(|&i| i == nxt).unwrap_or(0);
                    nxt = playable[(pos + 1) % playable.len()];
                }
                self.play_catalog_index(tab, nxt);
                return;
            }
            let len = state.items.len();
            let nxt = (cur.saturating_add(1)..len).find(|&i| state.items[i].is_track());
            if let Some(i) = nxt {
                self.play_catalog_index(tab, i);
            } else if let Some(&first) = playable.first() {
                if auto && self.repeat != RepeatMode::All {
                    self.cancel_prefetch();
                    self.prefetch_fallback = None;
                    self.mpv.stop();
                    let tag = match tab {
                        Tab::SoundCloud => "SoundCloud",
                        Tab::Spotify => "Spotify",
                        _ => "Catalog",
                    };
                    self.set_toast(format!("■ {tag} list finished"), 2.8);
                } else {
                    self.play_catalog_index(tab, first);
                }
            }
            return;
        }
        if self.queue.is_empty() {
            return;
        }
        let cur = self.current_idx.unwrap_or(0);
        if auto && self.repeat == RepeatMode::One {
            self.play_index(cur);
            return;
        }
        if self.shuffle && self.queue.len() > 1 {
            let mut nxt = self.rand_idx(self.queue.len());
            if nxt == cur {
                nxt = (cur + 1) % self.queue.len();
            }
            self.play_index(nxt);
            return;
        }
        let nxt = cur + 1;
        if nxt >= self.queue.len() {
            if self.repeat == RepeatMode::All || !auto {
                self.play_index(0);
            } else {
                self.cancel_prefetch();
                self.prefetch_fallback = None;
                self.mpv.stop();
                self.set_toast("■ Queue finished", 2.8);
            }
        } else {
            self.play_index(nxt);
        }
    }

    fn prev_track(&mut self, snap: &MpvSnapshot) {
        if let Some(tab) = self.active_catalog_tab() {
            if snap.time > 3.5 && !snap.idle {
                self.mpv.seek(-snap.time);
                return;
            }
            let ctx = Self::catalog_ctx_for_tab(tab).unwrap_or(NextCtx::Queue);
            let Some(state) = self.catalog_state_for_tab(tab) else {
                return;
            };
            let playable = state.playable_indices();
            if playable.is_empty() {
                return;
            }
            let cur = self.current_catalog_index(ctx).unwrap_or(state.cursor);
            let prev = playable
                .iter()
                .rev()
                .copied()
                .find(|&i| i < cur)
                .unwrap_or(*playable.last().unwrap_or(&0));
            self.play_catalog_index(tab, prev);
            return;
        }
        if self.queue.is_empty() {
            return;
        }
        if snap.time > 3.5 && !snap.idle {
            self.mpv.seek(-snap.time);
            return;
        }
        let cur = self.current_idx.unwrap_or(0);
        let prev = if cur == 0 {
            self.queue.len() - 1
        } else {
            cur - 1
        };
        self.play_index(prev);
    }

    fn trigger_download_selected(&mut self) {
        if self.dl_active {
            self.set_toast("A download is already running...", 2.0);
            return;
        }

        // Spotify catalog tab: fetch match audio directly via yt-dlp ytsearch1.
        if self.tab == Tab::Spotify {
            let Some(item) = self.sp_tab.items.get(self.sp_tab.cursor).cloned() else {
                self.set_toast("Select a Spotify track to download", 2.6);
                return;
            };
            if !item.is_track() {
                self.set_toast("Select a Spotify track to download", 2.6);
                return;
            }
            let artist = item.subtitle.trim();
            let label = if artist.is_empty() {
                item.title.trim().to_string()
            } else {
                format!("{artist} - {}", item.title.trim())
            };
            let query = item
                .match_query
                .clone()
                .unwrap_or_else(|| format!("{artist} - {} audio", item.title.trim()));
            let url = format!("ytsearch1:{}", query.trim());
            let (tx, rx) = mpsc::channel();
            self.dl_rx = Some(rx);
            self.dl_active = true;
            self.set_toast(format!("↓ Downloading: {label} → ~/Music"), 4.0);
            spawn_download_as(
                url,
                label.clone(),
                label,
                music_home_dir(),
                self.cookies.clone(),
                tx,
            );
            return;
        }

        enum DlTarget {
            Direct {
                url: String,
                label: String,
                allow_playlist: bool,
                track_count: Option<usize>,
            },
            Matched {
                query: String,
                label: String,
            },
        }

        let target: Option<DlTarget> = match self.tab {
            Tab::SoundCloud if !self.sc_tab.items.is_empty() => {
                let item = &self.sc_tab.items[self.sc_tab.cursor];
                if item.is_track() {
                    Some(DlTarget::Direct {
                        url: item.url.clone(),
                        label: item.title.clone(),
                        allow_playlist: false,
                        track_count: None,
                    })
                } else if item.is_collection() {
                    Some(DlTarget::Direct {
                        url: item.url.clone(),
                        label: item.title.clone(),
                        allow_playlist: true,
                        track_count: item.item_count,
                    })
                } else {
                    None
                }
            }
            Tab::Queue if !self.queue.is_empty() => {
                let tr = &self.queue[self.queue_cursor];
                match &tr.source {
                    TrackSource::Url(u) => Some(DlTarget::Direct {
                        url: u.clone(),
                        label: tr.title.clone(),
                        allow_playlist: false,
                        track_count: None,
                    }),
                    TrackSource::MatchedStream { query, .. } => {
                        let label = match &tr.artist {
                            Some(a) if !a.trim().is_empty() => {
                                format!("{} - {}", a.trim(), tr.title.trim())
                            }
                            _ => tr.title.clone(),
                        };
                        Some(DlTarget::Matched {
                            query: query.clone(),
                            label,
                        })
                    }
                    TrackSource::Local(_) => {
                        self.current_track().and_then(|cur| match &cur.source {
                            TrackSource::Url(u) => Some(DlTarget::Direct {
                                url: u.clone(),
                                label: cur.title.clone(),
                                allow_playlist: false,
                                track_count: None,
                            }),
                            TrackSource::MatchedStream { query, .. } => {
                                let label = match &cur.artist {
                                    Some(a) if !a.trim().is_empty() => {
                                        format!("{} - {}", a.trim(), cur.title.trim())
                                    }
                                    _ => cur.title.clone(),
                                };
                                Some(DlTarget::Matched {
                                    query: query.clone(),
                                    label,
                                })
                            }
                            TrackSource::Local(_) => None,
                        })
                    }
                }
            }
            _ => self.current_track().and_then(|cur| match &cur.source {
                TrackSource::Url(u) => Some(DlTarget::Direct {
                    url: u.clone(),
                    label: cur.title.clone(),
                    allow_playlist: false,
                    track_count: None,
                }),
                TrackSource::MatchedStream { query, .. } => {
                    let label = match &cur.artist {
                        Some(a) if !a.trim().is_empty() => {
                            format!("{} - {}", a.trim(), cur.title.trim())
                        }
                        _ => cur.title.clone(),
                    };
                    Some(DlTarget::Matched {
                        query: query.clone(),
                        label,
                    })
                }
                TrackSource::Local(_) => None,
            }),
        };

        let Some(target) = target else {
            self.set_toast("Select or play a remote track to download", 2.6);
            return;
        };

        let (tx, rx) = mpsc::channel();
        self.dl_rx = Some(rx);
        self.dl_active = true;
        match target {
            DlTarget::Direct {
                url,
                label,
                allow_playlist,
                track_count,
            } => {
                if allow_playlist {
                    let extra = track_count
                        .map(|n| format!(" ({n} tracks)"))
                        .unwrap_or_default();
                    self.set_toast(format!("↓ Saving playlist: {label}{extra} → ~/Music"), 4.2);
                } else {
                    self.set_toast(format!("↓ Downloading: {label} → ~/Music"), 4.0);
                }
                spawn_download(
                    url,
                    label,
                    music_home_dir(),
                    self.cookies.clone(),
                    allow_playlist,
                    tx,
                );
            }
            DlTarget::Matched { query, label } => {
                self.set_toast(format!("↓ Downloading: {label} → ~/Music"), 4.0);
                let url = format!("ytsearch1:{}", query.trim());
                spawn_download_as(
                    url,
                    label.clone(),
                    label,
                    music_home_dir(),
                    self.cookies.clone(),
                    tx,
                );
            }
        }
    }

    fn poll_downloads(&mut self) {
        let Some(rx) = self.dl_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(msg)) => {
                self.dl_active = false;
                self.refresh_browser();
                self.set_toast(format!("✓ {msg}"), 3.8);
            }
            Ok(Err(err)) => {
                self.dl_active = false;
                self.set_toast(format!("✗ {err}"), 4.0);
            }
            Err(TryRecvError::Empty) => {
                self.dl_rx = Some(rx);
            }
            Err(TryRecvError::Disconnected) => {
                self.dl_active = false;
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn launch_yazi(&mut self, guard: &mut TuiGuard) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let chooser = env::temp_dir().join(format!("vinyl_yazi_{stamp}.txt"));

        guard.suspend();
        self.renderer.prev_img_id = None;
        self.renderer.invalidate_cover_placement();
        let status = Command::new("yazi")
            .arg(format!("--chooser-file={}", chooser.display()))
            .arg(&self.browse_dir)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status();
        guard.resume();
        self.last_size = (0, 0);

        if status.is_err() {
            let _ = fs::remove_file(&chooser);
            self.set_toast("yazi not found (sudo pacman -S yazi)", 3.5);
            return;
        }

        let mut added = Vec::new();
        if let Ok(text) = fs::read_to_string(&chooser) {
            for line in text.lines() {
                let raw = line.trim();
                if raw.is_empty() {
                    continue;
                }
                let p = PathBuf::from(raw);
                if p.is_dir() {
                    self.browse_dir = p.clone();
                    for f in scan_audio_dir(&p) {
                        added.push(Track::from_path(f));
                    }
                } else if is_audio_file(&p) {
                    if let Some(par) = p.parent() {
                        self.browse_dir = par.to_path_buf();
                    }
                    added.push(Track::from_path(p));
                }
            }
        }
        let _ = fs::remove_file(&chooser);
        self.refresh_browser();

        if !added.is_empty() {
            let start_idx = self.queue.len();
            let count = added.len();
            self.cancel_prefetch();
            self.queue.extend(added);
            self.consecutive_errors = 0;
            self.play_index(start_idx);
            self.tab = Tab::Queue;
            self.narrow_panel = false;
            self.set_toast(format!("+ Added {count} track(s) from yazi"), 3.0);
        } else {
            self.set_toast("No audio file selected in yazi", 2.0);
        }
    }

    fn handle_paste(&mut self, text: String) {
        if self.sc_typing || self.sp_typing {
            let cleaned: String = text
                .chars()
                .map(|c| {
                    if c == '\n' || c == '\r' || c == '\t' {
                        ' '
                    } else if c.is_control() {
                        '\0'
                    } else {
                        c
                    }
                })
                .filter(|c| *c != '\0')
                .collect();
            if self.sc_typing {
                self.sc_tab.query.push_str(cleaned.trim());
            } else {
                self.sp_tab.query.push_str(cleaned.trim());
            }
            return;
        }
        self.handle_dropped_text(&text);
    }

    /// پردازش فایل/پوشه‌های Drag & Drop شده از فایل‌منیجر (که Kitty به‌صورت
    /// Bracketed Paste تحویل می‌دهد): فایل صوتی بلافاصله پخش می‌شود.
    fn handle_dropped_text(&mut self, raw: &str) {
        let entries = parse_dropped_entries(raw);
        if entries.is_empty() {
            return;
        }

        let mut sc_url: Option<String> = None;
        let mut sp_url: Option<String> = None;
        let mut single_audio_path: Option<PathBuf> = None;
        let mut collected: Vec<PathBuf> = Vec::new();
        let mut rejected: Vec<String> = Vec::new();

        for entry in &entries {
            if is_soundcloud_url(entry) {
                if sc_url.is_none() {
                    sc_url = Some(entry.clone());
                }
                continue;
            }
            if is_spotify_url(entry) {
                if sp_url.is_none() {
                    sp_url = Some(entry.clone());
                }
                continue;
            }
            let p = expand_tilde(entry);
            if p.is_dir() {
                let found = scan_audio_dir(&p);
                if found.is_empty() {
                    rejected.push(format!("No audio files in folder: {}", p.display()));
                } else {
                    collected.extend(found);
                }
            } else if is_audio_file(&p) {
                if entries.len() == 1 {
                    single_audio_path = Some(p.clone());
                }
                collected.push(p);
            } else if p.exists() {
                let name = p
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.display().to_string());
                rejected.push(format!("Not an audio file: {name}"));
            } else {
                rejected.push(format!("File not found: {entry}"));
            }
        }

        if !collected.is_empty() {
            let (new_queue, start_idx, browse_dir) = if let Some(p) = single_audio_path {
                // مثل اجرای CLI با یک فایل: هم‌پوشه‌ها در صف قرار می‌گیرند و
                // همان فایل رهاشده از جای خودش پخش می‌شود.
                let parent = p.parent().map(Path::to_path_buf).unwrap_or_default();
                let parent = if parent.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    parent
                };
                let target_canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                let mut q = Vec::new();
                let mut start = 0usize;
                let mut found_match = false;
                for (idx, sp) in scan_audio_dir(&parent).into_iter().enumerate() {
                    let sp_canon = fs::canonicalize(&sp).unwrap_or_else(|_| sp.clone());
                    if sp == p || sp_canon == target_canon {
                        start = idx;
                        found_match = true;
                    }
                    q.push(Track::from_path(sp));
                }
                if !found_match {
                    start = q.len();
                    q.push(Track::from_path(p));
                }
                (q, start, parent)
            } else {
                let first = collected[0].clone();
                let parent = first.parent().map(Path::to_path_buf).unwrap_or_default();
                let parent = if parent.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    parent
                };
                let q = collected.into_iter().map(Track::from_path).collect();
                (q, 0, parent)
            };

            self.browse_dir = browse_dir;
            self.refresh_browser();
            self.cancel_prefetch();
            self.queue = new_queue;
            let idx = start_idx.min(self.queue.len().saturating_sub(1));
            self.queue_cursor = idx;
            self.queue_scroll = 0;
            self.current_idx = None;
            self.consecutive_errors = 0;
            self.tab = Tab::Queue;
            self.narrow_panel = false;
            self.play_index(idx);
            return;
        }

        if let Some(url) = sc_url {
            self.tab = Tab::SoundCloud;
            self.narrow_panel = true;
            self.sc_tab.query = url.clone();
            self.sc_load_all_to_queue = true;
            self.trigger_sc_search(url);
            return;
        }

        if let Some(url) = sp_url {
            self.tab = Tab::Spotify;
            self.narrow_panel = true;
            self.sp_tab.query = url.clone();
            self.trigger_sp_search(url);
            return;
        }

        if let Some(msg) = rejected.first() {
            self.set_toast(format!("✗ {msg}"), 3.0);
        } else {
            self.set_toast("Drop an audio file or folder to play", 2.8);
        }
    }

    fn handle_key(&mut self, ev: KeyEvent, snap: &MpvSnapshot, _guard: &mut TuiGuard) {
        if ev.kind == KeyEventKind::Release {
            return;
        }
        // با چیدمان فارسی، حرف‌های فارسی به کلید انگلیسی معادل نگاشت می‌شوند تا همه شورتکات‌ها
        // بدون سوییچ به انگلیسی کار کنند؛ در حالت تایپ جست‌وجو متن فارسی دست‌نخورده می‌ماند.
        let code = match ev.code {
            KeyCode::Char(c) if !c.is_ascii() => match persian_layout_to_ascii(c) {
                Some(mapped) => KeyCode::Char(mapped),
                None => ev.code,
            },
            other => other,
        };
        if ev.modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
            self.running = false;
            return;
        }

        if self.sc_typing {
            match ev.code {
                KeyCode::Esc => self.sc_typing = false,
                KeyCode::Enter => {
                    self.sc_typing = false;
                    let q = self.sc_tab.query.clone();
                    self.trigger_sc_search(q);
                }
                KeyCode::Backspace => {
                    self.sc_tab.query.pop();
                }
                KeyCode::Char(c) => {
                    self.sc_tab.query.push(c);
                }
                _ => {}
            }
            return;
        }
        if self.sp_typing {
            match ev.code {
                KeyCode::Esc => self.sp_typing = false,
                KeyCode::Enter => {
                    self.sp_typing = false;
                    let q = self.sp_tab.query.clone();
                    self.trigger_sp_search(q);
                }
                KeyCode::Backspace => {
                    self.sp_tab.query.pop();
                }
                KeyCode::Char(c) => {
                    self.sp_tab.query.push(c);
                }
                _ => {}
            }
            return;
        }

        match code {
            KeyCode::Char('q') | KeyCode::Char('Q') => self.running = false,
            KeyCode::Char(' ') => {
                if self.queue.is_empty() {
                    self.set_toast("[y] yazi  [/] Search  [3] SC  [4] SP", 2.8);
                } else if snap.idle {
                    self.consecutive_errors = 0;
                    let idx = self.current_idx.unwrap_or(0);
                    self.play_index(idx);
                } else {
                    self.mpv.toggle_pause();
                }
            }
            #[cfg(target_os = "linux")]
            KeyCode::Char('y') | KeyCode::Char('Y') => self.launch_yazi(_guard),
            KeyCode::Char('w') | KeyCode::Char('W') => self.trigger_download_selected(),
            KeyCode::Char('/') => {
                match self.tab {
                    Tab::Spotify => {
                        self.sp_tab.query.clear();
                        self.sp_typing = true;
                    }
                    _ => {
                        self.tab = Tab::SoundCloud;
                        self.sc_tab.query.clear();
                        self.sc_typing = true;
                    }
                }
                self.narrow_panel = true;
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.cancel_prefetch();
                self.repeat = self.repeat.next();
                self.set_toast(format!("↻ Repeat: {}", self.repeat.label()), 1.8);
            }
            KeyCode::Char('s') | KeyCode::Char('S') => {
                self.cancel_prefetch();
                self.shuffle = !self.shuffle;
                self.set_toast(
                    format!("⇄ Shuffle: {}", if self.shuffle { "ON" } else { "OFF" }),
                    1.8,
                );
            }
            KeyCode::Char('t') | KeyCode::Char('T') => {
                self.theme_override = match self.theme_override {
                    None => Some(0),
                    Some(i) if i + 1 >= THEMES.len() => None,
                    Some(i) => Some(i + 1),
                };
                let lbl = self
                    .theme_override
                    .map(|i| THEMES[i].name)
                    .unwrap_or("AUTO");
                self.set_toast(format!("◉ Theme: {lbl}"), 1.8);
            }
            KeyCode::Char('v') | KeyCode::Char('V') => {
                self.show_vis = !self.show_vis;
                self.renderer.set_vis_expanded(!self.show_vis);
                self.set_toast(
                    format!("◌ Visualizer: {}", if self.show_vis { "ON" } else { "OFF" }),
                    1.8,
                );
            }
            KeyCode::Char('e') | KeyCode::Char('E') => self.cycle_fx_preset(),
            KeyCode::Char('+') | KeyCode::Char('=') => self.mpv.set_volume(snap.volume + 5.0),
            KeyCode::Char('-') | KeyCode::Char('_') => self.mpv.set_volume(snap.volume - 5.0),
            KeyCode::Char('m') | KeyCode::Char('M') => self.mpv.toggle_mute(),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('>') | KeyCode::Char(']') => {
                self.consecutive_errors = 0;
                self.next_track(false);
            }
            KeyCode::Char('p') | KeyCode::Char('<') | KeyCode::Char('[') => {
                self.consecutive_errors = 0;
                self.prev_track(snap);
            }
            KeyCode::Char(',') => {
                if !snap.idle {
                    self.mpv.seek(-5.0);
                }
            }
            KeyCode::Char('.') => {
                if !snap.idle {
                    self.mpv.seek(5.0);
                }
            }
            KeyCode::Char('1') => {
                self.tab = Tab::Queue;
                self.narrow_panel = true;
            }
            KeyCode::Char('2') => {
                self.tab = Tab::Files;
                self.narrow_panel = true;
            }
            KeyCode::Char('3') => {
                self.tab = Tab::SoundCloud;
                self.narrow_panel = true;
            }
            KeyCode::Char('4') => {
                self.tab = Tab::Spotify;
                self.narrow_panel = true;
            }
            KeyCode::Tab => {
                let (cols, rows_h, cw, ch) = get_metrics();
                let wide = is_wide_layout(cols, rows_h, cw, ch);
                let stacked = is_stacked_layout(cols, rows_h, cw, ch);
                if !wide && !stacked {
                    if !self.narrow_panel {
                        self.narrow_panel = true;
                        self.tab = Tab::Queue;
                    } else {
                        match self.tab {
                            Tab::Queue => self.tab = Tab::Files,
                            Tab::Files => self.tab = Tab::SoundCloud,
                            Tab::SoundCloud => self.tab = Tab::Spotify,
                            Tab::Spotify => {
                                self.tab = Tab::Queue;
                                self.narrow_panel = false;
                            }
                        }
                    }
                } else {
                    self.tab = match self.tab {
                        Tab::Queue => Tab::Files,
                        Tab::Files => Tab::SoundCloud,
                        Tab::SoundCloud => Tab::Spotify,
                        Tab::Spotify => Tab::Queue,
                    };
                }
            }
            KeyCode::Esc => self.narrow_panel = false,
            _ => self.handle_tab_key(code, snap),
        }
    }

    fn handle_tab_key(&mut self, code: KeyCode, snap: &MpvSnapshot) {
        match self.tab {
            Tab::Queue => match code {
                KeyCode::Char('P') => self.prev_track(snap),
                KeyCode::Down | KeyCode::Char('j') if !self.queue.is_empty() => {
                    self.queue_cursor = (self.queue_cursor + 1) % self.queue.len();
                }
                KeyCode::Up | KeyCode::Char('k') if !self.queue.is_empty() => {
                    self.queue_cursor = if self.queue_cursor == 0 {
                        self.queue.len() - 1
                    } else {
                        self.queue_cursor - 1
                    };
                }
                KeyCode::Enter if !self.queue.is_empty() => {
                    self.consecutive_errors = 0;
                    self.play_index(self.queue_cursor);
                    self.narrow_panel = false;
                }
                KeyCode::Left if !snap.idle => self.mpv.seek(-5.0),
                KeyCode::Right if !snap.idle => self.mpv.seek(5.0),
                KeyCode::Char('d') | KeyCode::Delete if !self.queue.is_empty() => {
                    self.cancel_prefetch();
                    let rem = self.queue_cursor;
                    self.queue.remove(rem);
                    if self.queue.is_empty() {
                        self.current_idx = None;
                        self.queue_cursor = 0;
                        self.prefetch_fallback = None;
                        self.mpv.stop();
                    } else {
                        if self.current_idx == Some(rem) {
                            let nxt = rem.min(self.queue.len() - 1);
                            self.play_index(nxt);
                        } else if let Some(cur) = self.current_idx {
                            if rem < cur {
                                self.current_idx = Some(cur - 1);
                            }
                        }
                        self.queue_cursor = self.queue_cursor.min(self.queue.len() - 1);
                    }
                    self.set_toast("Removed track from queue", 1.5);
                }
                KeyCode::Char('c') if !self.queue.is_empty() => {
                    self.cancel_prefetch();
                    self.prefetch_fallback = None;
                    self.queue.clear();
                    self.current_idx = None;
                    self.queue_cursor = 0;
                    self.mpv.stop();
                    self.set_toast("Cleared queue", 1.5);
                }
                _ => {}
            },
            Tab::Files => {
                let n = self.browse_entries.len();
                match code {
                    KeyCode::Char('P') => self.prev_track(snap),
                    KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                        self.browse_cursor = (self.browse_cursor + 1) % n;
                    }
                    KeyCode::Up | KeyCode::Char('k') if n > 0 => {
                        self.browse_cursor = if self.browse_cursor == 0 {
                            n - 1
                        } else {
                            self.browse_cursor - 1
                        };
                    }
                    KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => {
                        if let Some(parent) = self.browse_dir.parent().map(Path::to_path_buf) {
                            if parent != self.browse_dir {
                                let prev = self.browse_dir.clone();
                                self.browse_dir = parent;
                                self.refresh_browser();
                                if let Some(pos) =
                                    self.browse_entries.iter().position(|e| e.path == prev)
                                {
                                    self.browse_cursor = pos;
                                }
                            }
                        }
                    }
                    KeyCode::Right | KeyCode::Enter | KeyCode::Char('l') if n > 0 => {
                        let ent = self.browse_entries[self.browse_cursor].clone();
                        if ent.is_dir {
                            self.browse_dir = ent.path;
                            self.browse_cursor = 0;
                            self.refresh_browser();
                        } else {
                            let parent = ent.path.parent().unwrap_or(Path::new("."));
                            let sibs = scan_audio_dir(parent);
                            let mut start_idx = 0usize;
                            let mut q = Vec::new();
                            for (idx, sp) in sibs.into_iter().enumerate() {
                                if sp == ent.path {
                                    start_idx = idx;
                                }
                                q.push(Track::from_path(sp));
                            }
                            if q.is_empty() {
                                q.push(Track::from_path(ent.path));
                            }
                            self.cancel_prefetch();
                            self.queue = q;
                            self.consecutive_errors = 0;
                            self.play_index(start_idx);
                            self.tab = Tab::Queue;
                            self.narrow_panel = false;
                        }
                    }
                    KeyCode::Char('a') | KeyCode::Char('A') if n > 0 => {
                        let ent = self.browse_entries[self.browse_cursor].clone();
                        if ent.is_dir && !ent.is_parent {
                            let found = scan_audio_dir(&ent.path);
                            if !found.is_empty() {
                                let was_empty = self.queue.is_empty();
                                let cnt = found.len();
                                self.cancel_prefetch();
                                self.queue.extend(found.into_iter().map(Track::from_path));
                                self.set_toast(format!("+ Queued {cnt} track(s)"), 2.0);
                                if was_empty {
                                    self.play_index(0);
                                }
                            } else {
                                self.set_toast("No audio files in folder", 2.0);
                            }
                        } else if !ent.is_dir {
                            let was_empty = self.queue.is_empty();
                            let tr = Track::from_path(ent.path);
                            let title = tr.title.clone();
                            self.cancel_prefetch();
                            self.queue.push(tr);
                            self.set_toast(format!("+ Queued {title}"), 2.0);
                            if was_empty {
                                self.play_index(0);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Tab::SoundCloud | Tab::Spotify => {
                let tab = self.tab;
                let n = match tab {
                    Tab::SoundCloud => self.sc_tab.items.len(),
                    Tab::Spotify => self.sp_tab.items.len(),
                    _ => 0,
                };
                let cursor = match tab {
                    Tab::SoundCloud => self.sc_tab.cursor,
                    Tab::Spotify => self.sp_tab.cursor,
                    _ => 0,
                };
                match code {
                    KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                        let next = (cursor + 1) % n;
                        if tab == Tab::SoundCloud {
                            self.sc_tab.cursor = next;
                        } else {
                            self.sp_tab.cursor = next;
                        }
                        self.maybe_load_more_catalog(tab);
                    }
                    KeyCode::Up | KeyCode::Char('k') if n > 0 => {
                        let prev = if cursor == 0 { n - 1 } else { cursor - 1 };
                        if tab == Tab::SoundCloud {
                            self.sc_tab.cursor = prev;
                        } else {
                            self.sp_tab.cursor = prev;
                        }
                    }
                    KeyCode::Enter | KeyCode::Char('l') if n > 0 => {
                        self.open_catalog_item(tab, cursor);
                        self.narrow_panel = false;
                    }
                    KeyCode::Enter => {
                        if tab == Tab::SoundCloud {
                            self.sc_tab.query.clear();
                            self.sc_typing = true;
                        } else {
                            self.sp_tab.query.clear();
                            self.sp_typing = true;
                        }
                    }
                    KeyCode::Backspace | KeyCode::Char('h') => {
                        self.catalog_back(tab);
                    }
                    KeyCode::Char('a') | KeyCode::Char('A') if n > 0 => {
                        self.catalog_add_all(tab, false);
                    }
                    KeyCode::Char('P') if n > 0 => {
                        self.catalog_add_all(tab, true);
                        self.narrow_panel = false;
                    }
                    KeyCode::Left if !snap.idle => self.mpv.seek(-5.0),
                    KeyCode::Right if !snap.idle => self.mpv.seek(5.0),
                    _ => {}
                }
            }
        }
    }

    fn poll_ipc_targets(&mut self) {
        let mut incoming: Vec<Vec<String>> = Vec::new();
        if let Some(rx) = &self.ipc_rx {
            while let Ok(targets) = rx.try_recv() {
                incoming.push(targets);
            }
        }
        for targets in incoming {
            self.replace_with_targets(targets);
        }
    }

    fn replace_with_targets(&mut self, targets: Vec<String>) {
        let mut new_queue: Vec<Track> = Vec::new();
        let mut start_idx: usize = 0;
        let single_file_mode = targets.len() == 1;
        let mut first_sc_url: Option<String> = None;

        for t in targets {
            if is_soundcloud_url(&t) {
                if first_sc_url.is_none() {
                    first_sc_url = Some(t);
                }
                continue;
            }
            let p = expand_tilde(&t);
            if p.is_dir() {
                let found = scan_audio_dir(&p);
                new_queue.extend(found.into_iter().map(Track::from_path));
                self.browse_dir = p;
                self.refresh_browser();
            } else if is_audio_file(&p) {
                if let Some(par) = p.parent() {
                    let par_buf = if par.as_os_str().is_empty() {
                        PathBuf::from(".")
                    } else {
                        par.to_path_buf()
                    };
                    self.browse_dir = par_buf.clone();
                    self.refresh_browser();

                    if single_file_mode {
                        let target_canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                        let sibs = scan_audio_dir(&par_buf);
                        let mut found_match = false;
                        for (idx, sp) in sibs.into_iter().enumerate() {
                            let sp_canon = fs::canonicalize(&sp).unwrap_or_else(|_| sp.clone());
                            if sp == p || sp_canon == target_canon {
                                start_idx = idx;
                                found_match = true;
                            }
                            new_queue.push(Track::from_path(sp));
                        }
                        if !found_match {
                            start_idx = new_queue.len();
                            new_queue.push(Track::from_path(p));
                        }
                        continue;
                    }
                }
                new_queue.push(Track::from_path(p));
            }
        }

        if !new_queue.is_empty() {
            let idx = start_idx.min(new_queue.len() - 1);
            self.cancel_prefetch();
            self.queue = new_queue;
            self.queue_cursor = idx;
            self.queue_scroll = 0;
            self.current_idx = None;
            self.consecutive_errors = 0;
            self.tab = Tab::Queue;
            self.narrow_panel = false;
            self.play_index(idx);
        } else if let Some(url) = first_sc_url {
            self.tab = Tab::SoundCloud;
            self.narrow_panel = true;
            self.sc_tab.query = url.clone();
            self.sc_load_all_to_queue = true;
            self.trigger_sc_search(url);
        }
    }

    fn update_animation(&mut self, dt: f64, playing: bool) {
        let dt = dt.clamp(0.0, 0.1);
        self.frame_no = self.frame_no.wrapping_add(1);
        self.clock += dt;
        if playing {
            self.marquee_t += dt;
        }
        if !self.show_vis {
            return;
        }
        let dt32 = dt as f32;

        // Live PipeWire/PulseAudio FFT snapshot
        let af = self.audio.snapshot();

        let target_bass = if playing && af.active {
            af.bass
        } else if playing {
            0.22 + 0.14 * (self.clock * 1.4).sin() as f32
        } else {
            0.0
        };
        let b_rate = if target_bass > self.bass_smooth {
            10.0
        } else {
            3.8
        };
        self.bass_smooth += (target_bass - self.bass_smooth) * (dt32 * b_rate).min(1.0);

        // Mid and high energy derived from the 64-band FFT snapshot
        let mid_avg = af.bands[8..32].iter().sum::<f32>() / 24.0;
        let high_avg = af.bands[32..].iter().sum::<f32>() / (af.bands.len() - 32) as f32;

        let target_mid = if playing && af.active {
            (mid_avg * 1.65).clamp(0.0, 1.0)
        } else if playing {
            0.16 + 0.10 * (self.clock * 1.7).sin() as f32
        } else {
            0.0
        };
        let m_rate = if target_mid > self.mid_smooth {
            11.0
        } else {
            4.0
        };
        self.mid_smooth += (target_mid - self.mid_smooth) * (dt32 * m_rate).min(1.0);

        let target_high = if playing && af.active {
            (high_avg * 2.25).clamp(0.0, 1.0)
        } else if playing {
            0.12 + 0.08 * (self.clock * 2.1).sin() as f32
        } else {
            0.0
        };
        let h_rate = if target_high > self.high_smooth {
            13.0
        } else {
            4.6
        };
        self.high_smooth += (target_high - self.high_smooth) * (dt32 * h_rate).min(1.0);
    }

    fn sync_cover_art(&mut self) {
        let track_info = self.current_track().map(|tr| {
            (
                tr.identity_key(),
                tr.is_streamable_remote(),
                tr.thumbnail.clone(),
            )
        });

        if let Some((key, is_url, hint)) = track_info {
            match self.covers.get_or_fetch(&key, is_url, hint.as_deref()) {
                CoverLookup::Found(cover) => {
                    if self.applied_cover_key.as_deref() != Some(key.as_str()) {
                        self.renderer
                            .set_cover(&cover.rgba, cover.width, cover.height);
                        self.applied_cover_key = Some(key);
                    }
                }
                CoverLookup::Missing => {
                    if self.applied_cover_key.take().is_some() {
                        self.renderer.clear_cover();
                    }
                }
                CoverLookup::Pending => {}
            }
            self.prefetch_upcoming_covers();
        } else {
            self.covers.poll();
            if self.applied_cover_key.take().is_some() {
                self.renderer.clear_cover();
            }
        }
    }

    fn prefetch_upcoming_covers(&mut self) {
        match self.active_next_ctx() {
            NextCtx::Sc | NextCtx::Spotify => {
                let ctx = self.active_next_ctx();
                let state = match ctx {
                    NextCtx::Sc => &self.sc_tab,
                    NextCtx::Spotify => &self.sp_tab,
                    NextCtx::Queue => return,
                };
                let start = self
                    .current_catalog_index(ctx)
                    .map(|i| i + 1)
                    .unwrap_or(state.cursor);
                let mut count = 0usize;
                for item in state.items.iter().skip(start) {
                    if !item.is_track() {
                        continue;
                    }
                    let tr = Track::from_catalog(item.clone());
                    self.covers.prefetch(
                        &tr.identity_key(),
                        tr.is_streamable_remote(),
                        tr.thumbnail.as_deref(),
                    );
                    count += 1;
                    if count >= 2 {
                        break;
                    }
                }
            }
            NextCtx::Queue => {
                let start = self.current_idx.map(|i| i + 1).unwrap_or(0);
                for tr in self.queue.iter().skip(start).take(2) {
                    let is_remote = tr.is_streamable_remote();
                    self.covers
                        .prefetch(&tr.identity_key(), is_remote, tr.thumbnail.as_deref());
                }
            }
        }
    }

    fn marquee(&self, text: &str, max_w: usize) -> String {
        if str_width(text) <= max_w {
            return pad_center(text, max_w);
        }
        let full = format!("{text}   •   ");
        let chars: Vec<char> = full.chars().collect();
        let shift = ((self.marquee_t * 3.5) as usize) % chars.len();
        let rotated: String = chars[shift..].iter().chain(chars[..shift].iter()).collect();
        pad_right(&clip_width(&rotated, max_w, false), max_w)
    }

    fn build_controls(
        &self,
        width: usize,
        snap: &MpvSnapshot,
        theme: Theme,
        playing: bool,
    ) -> Vec<String> {
        let bbg = base_bg(self.opaque_bg);
        let mut rows = Vec::with_capacity(6);
        rows.push(format!("{bbg}{}\x1b[0m", " ".repeat(width)));

        let now = Instant::now();
        if let Some((msg, until)) = &self.toast {
            if now < *until {
                rows.push(format!(
                    "{bbg}{}{}\x1b[0m",
                    fg(theme.accent),
                    pad_center(msg, width)
                ));
            } else {
                rows.push(self.title_row(width, playing, bbg));
            }
        } else {
            rows.push(self.title_row(width, playing, bbg));
        }

        let t_cur = fmt_time(Some(snap.time));
        let dur = if snap.duration > 0.0 {
            snap.duration
        } else {
            self.current_track().and_then(|t| t.duration).unwrap_or(0.0)
        };
        let t_tot = fmt_time(if dur > 0.0 { Some(dur) } else { None });
        let bar_w = width.saturating_sub(t_cur.len() + t_tot.len() + 6).max(8);
        let ratio = if dur > 0.0 {
            (snap.time / dur).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let filled = (ratio * bar_w as f64).round() as usize;
        let (filled_s, knob_s, empty_s) = if filled >= bar_w {
            ("━".repeat(bar_w), "", String::new())
        } else {
            (
                "━".repeat(filled),
                "●",
                "─".repeat(bar_w.saturating_sub(filled + 1)),
            )
        };
        rows.push(format!(
            "{bbg}{}  {t_cur} {}{filled_s}{}{knob_s}{}{empty_s}{} {t_tot}  \x1b[0m",
            fg(TEXT_DIM),
            fg(theme.accent),
            fg(TEXT_MAIN),
            fg(BORDER_DIM),
            fg(TEXT_DIM)
        ));

        rows.push(format!("{bbg}{}\x1b[0m", " ".repeat(width)));

        let (state_txt, state_col) = if snap.idle || self.current_track().is_none() {
            ("■ IDLE", TEXT_DIM)
        } else if playing {
            ("▶ PLAY", [96, 232, 152])
        } else {
            ("▍▍ PAUSE", [246, 186, 86])
        };
        let rep_lbl = format!("↻ {}", self.repeat.label());
        let rep_col = if self.repeat != RepeatMode::Off {
            theme.accent
        } else {
            TEXT_DIM
        };
        let shuf_lbl = format!("⇄ {}", if self.shuffle { "ON" } else { "OFF" });
        let shuf_col = if self.shuffle { theme.accent } else { TEXT_DIM };
        let vol_lbl = if snap.muted {
            "MUTE".to_string()
        } else {
            format!("VOL {}%", snap.volume.round() as i32)
        };
        let vol_col = if snap.muted { [232, 92, 92] } else { TEXT_MAIN };
        let th_lbl = format!(
            "◉ {}",
            self.theme_override
                .map(|i| THEMES[i].name)
                .unwrap_or("AUTO")
        );
        let vis_lbl = if self.show_vis { "◉ VIS" } else { "◌ VIS" };
        let vis_col = if self.show_vis { TEXT_MAIN } else { TEXT_DIM };
        let fx_lbl = if self.fx_preset == AudioFxPreset::Off {
            "FX OFF".to_string()
        } else {
            format!(
                "FX {}·{}",
                self.fx_preset.label(),
                self.fx_profile.short_tag()
            )
        };
        let fx_col = if self.fx_preset == AudioFxPreset::Off {
            TEXT_DIM
        } else {
            theme.accent
        };

        // در پنجره‌های باریک، بخش‌های غیرضروری حذف می‌شوند تا خط وضعیت سرریز نکند.
        let (mut show_rep, mut show_shuf, mut show_th, mut show_vis) = (true, true, true, true);
        let mut parts: Vec<(String, [u8; 3])> = Vec::new();
        loop {
            parts.clear();
            parts.push((state_txt.to_string(), state_col));
            if show_rep {
                parts.push((rep_lbl.clone(), rep_col));
            }
            if show_shuf {
                parts.push((shuf_lbl.clone(), shuf_col));
            }
            parts.push((fx_lbl.clone(), fx_col));
            parts.push((vol_lbl.clone(), vol_col));
            if show_th {
                parts.push((th_lbl.clone(), theme.accent));
            }
            if show_vis {
                parts.push((vis_lbl.to_string(), vis_col));
            }
            let len =
                parts.iter().map(|(s, _)| str_width(s)).sum::<usize>() + (parts.len() - 1) * 3;
            if len <= width || (!show_rep && !show_shuf && !show_th && !show_vis) {
                break;
            }
            if show_vis {
                show_vis = false;
            } else if show_th {
                show_th = false;
            } else if show_shuf {
                show_shuf = false;
            } else {
                show_rep = false;
            }
        }
        let plain_len: usize =
            parts.iter().map(|(s, _)| str_width(s)).sum::<usize>() + (parts.len() - 1) * 3;
        let gap_l = width.saturating_sub(plain_len) / 2;
        let gap_r = width.saturating_sub(plain_len + gap_l);
        let mut line = format!("{bbg}{}", " ".repeat(gap_l));
        for (i, (txt, col)) in parts.iter().enumerate() {
            line.push_str(&format!("{}{txt}", fg(*col)));
            if i + 1 < parts.len() {
                line.push_str("   ");
            }
        }
        line.push_str(&format!("{}\x1b[0m", " ".repeat(gap_r)));
        rows.push(line);

        // راهنما بر اساس عرض واقعی کوتاه می‌شود تا در پنجره‌های باریک سرریز نکند
        let help = if width >= 88 {
            "[Space]Play [n/p]Skip [/]SC [w]Save [y]Yazi [r]Rep [s]Shuf [t]Theme [v]Vis [e]FX [q]Quit"
        } else if width >= 65 {
            "[Space]Play [n/p]Skip [/]SC [s]Shuf [t]Theme [v]Vis [e]FX [q]Quit"
        } else if width >= 48 {
            "[Space]Play [n/p]Skip [/]SC [v]Vis [e]FX [q]Quit"
        } else {
            "[Space]Play [n/p]Skip [e]FX [q]Quit"
        };
        rows.push(format!(
            "{bbg}{}{}\x1b[0m",
            fg(TEXT_DIM),
            pad_center(help, width)
        ));
        rows
    }

    fn title_row(&self, width: usize, playing: bool, bbg: &str) -> String {
        if let Some(tr) = self.current_track() {
            let spinner = if playing {
                ["◐", "◓", "◑", "◒"][((self.frame_no / 4) as usize) % 4]
            } else {
                "●"
            };
            let label = format!("{spinner} {}", tr.display_name());
            format!(
                "{bbg}{}{}\x1b[0m",
                fg(TEXT_MAIN),
                self.marquee(&label, width)
            )
        } else {
            format!(
                "{bbg}{}{}\x1b[0m",
                fg(TEXT_DIM),
                pad_center("♪ [y] yazi  •  [/] Search/URL  •  [2] Files", width)
            )
        }
    }

    fn build_right_panel(
        &mut self,
        width: usize,
        height: usize,
        theme: Theme,
        playing: bool,
    ) -> Vec<String> {
        let inner = width.saturating_sub(2);
        let pbg = if self.opaque_bg {
            "\x1b[48;2;7;7;10m".to_string()
        } else {
            "\x1b[49m".to_string()
        };
        let sel_bg = bg_rgb(ROW_SEL_BG);
        let acc_bg = bg_rgb(theme.accent);
        let b_fg = fg(BORDER_DIM);
        let d_fg = fg(TEXT_DIM);
        let frame_no = self.frame_no;

        let q_lbl = format!(" 1:Q({}) ", self.queue.len());
        let f_lbl = " 2:FILES ";
        let s_lbl = " 3:SC ";
        let p_lbl = " 4:SP ";
        let tab_fmt = |lbl: &str, active: bool| -> String {
            if active {
                format!("{acc_bg}{}{lbl}", fg([0, 0, 0]))
            } else {
                format!("{pbg}{d_fg}{lbl}")
            }
        };
        let used = str_width(&q_lbl) + str_width(f_lbl) + str_width(s_lbl) + str_width(p_lbl) + 2;
        let fill = inner.saturating_sub(used);

        let mut lines = Vec::with_capacity(height);
        lines.push(format!(
            "{pbg}{b_fg}╭{}{pbg}{b_fg}─{}{pbg}{b_fg}─{}{pbg}{b_fg}─{}{pbg}{b_fg}{}╮\x1b[0m",
            tab_fmt(&q_lbl, self.tab == Tab::Queue),
            tab_fmt(f_lbl, self.tab == Tab::Files),
            tab_fmt(s_lbl, self.tab == Tab::SoundCloud),
            tab_fmt(p_lbl, self.tab == Tab::Spotify),
            "─".repeat(fill)
        ));

        let (sub, sub_highlight) = match self.tab {
            Tab::Queue => (" Up Next  •  Enter:Play  w:Save  d:Del".to_string(), false),
            Tab::Files => {
                let home = env::var("HOME").unwrap_or_default();
                let mut s = self.browse_dir.to_string_lossy().into_owned();
                if !home.is_empty() && s.starts_with(&home) {
                    s = format!("~{}", &s[home.len()..]);
                }
                (format!(" {s}"), false)
            }
            Tab::SoundCloud => {
                if self.sc_typing {
                    (format!(" Search/URL: {}▏", self.sc_tab.query), true)
                } else if !self.sc_tab.breadcrumb.is_empty() && !self.sc_tab.items.is_empty() {
                    (format!(" {}", self.sc_tab.breadcrumb), false)
                } else {
                    (" [/] Search or paste SC URL...".to_string(), false)
                }
            }
            Tab::Spotify => {
                if self.sp_typing {
                    (format!(" Search/URL: {}▏", self.sp_tab.query), true)
                } else if !self.sp_tab.breadcrumb.is_empty() && !self.sp_tab.items.is_empty() {
                    (format!(" {}", self.sp_tab.breadcrumb), false)
                } else {
                    (" [/] Search or paste Spotify URL...".to_string(), false)
                }
            }
        };
        let sub_col = if sub_highlight {
            fg(theme.accent)
        } else {
            d_fg.clone()
        };
        lines.push(format!(
            "{pbg}{b_fg}│{sub_col}{}{b_fg}│\x1b[0m",
            clip_width(&pad_right(&sub, inner), inner, false)
        ));
        lines.push(format!("{pbg}{b_fg}├{}┤\x1b[0m", "─".repeat(inner)));

        let list_h = height.saturating_sub(5).max(1);
        match self.tab {
            Tab::Queue => {
                let total = self.queue.len();
                if total == 0 {
                    let msgs = [
                        "",
                        "Queue is empty",
                        "",
                        "[y] Launch yazi",
                        "[/] Search or paste SC link",
                        "[2] Browse ~/Music",
                    ];
                    let sy = list_h.saturating_sub(msgs.len()) / 2;
                    for r in 0..list_h {
                        let m = if r >= sy && r - sy < msgs.len() {
                            msgs[r - sy]
                        } else {
                            ""
                        };
                        lines.push(format!(
                            "{pbg}{b_fg}│{d_fg}{}{b_fg}│\x1b[0m",
                            pad_center(m, inner)
                        ));
                    }
                } else {
                    if self.queue_cursor < self.queue_scroll {
                        self.queue_scroll = self.queue_cursor;
                    } else if self.queue_cursor >= self.queue_scroll + list_h {
                        self.queue_scroll = self.queue_cursor + 1 - list_h;
                    }
                    self.queue_scroll = self.queue_scroll.min(total.saturating_sub(list_h));
                    for r in 0..list_h {
                        let idx = self.queue_scroll + r;
                        if idx >= total {
                            lines.push(format!("{pbg}{b_fg}│{}│\x1b[0m", " ".repeat(inner)));
                            continue;
                        }
                        let is_cur = self.current_idx == Some(idx);
                        let is_sel = idx == self.queue_cursor;
                        let badge = if self.queue[idx].is_url() { "SC " } else { "" };
                        let marker = if is_cur {
                            if playing {
                                "♪ ".to_string()
                            } else {
                                "● ".to_string()
                            }
                        } else {
                            format!("{:2}.", idx + 1)
                        };
                        let lbl = format!(" {marker} {badge}{}", self.queue[idx].display_name());
                        let rbg = if is_sel { &sel_bg } else { &pbg };
                        let rfg = if is_cur {
                            fg(theme.accent)
                        } else if is_sel {
                            fg(TEXT_MAIN)
                        } else {
                            fg([184, 184, 198])
                        };
                        lines.push(format!(
                            "{pbg}{b_fg}│{rbg}{rfg}{}{pbg}{b_fg}│\x1b[0m",
                            pad_right(&lbl, inner)
                        ));
                    }
                }
            }
            Tab::Files => {
                let total = self.browse_entries.len();
                if total == 0 {
                    for r in 0..list_h {
                        let m = if r == list_h / 2 {
                            "(empty directory)"
                        } else {
                            ""
                        };
                        lines.push(format!(
                            "{pbg}{b_fg}│{d_fg}{}{b_fg}│\x1b[0m",
                            pad_center(m, inner)
                        ));
                    }
                } else {
                    if self.browse_cursor < self.browse_scroll {
                        self.browse_scroll = self.browse_cursor;
                    } else if self.browse_cursor >= self.browse_scroll + list_h {
                        self.browse_scroll = self.browse_cursor + 1 - list_h;
                    }
                    self.browse_scroll = self.browse_scroll.min(total.saturating_sub(list_h));
                    for r in 0..list_h {
                        let idx = self.browse_scroll + r;
                        if idx >= total {
                            lines.push(format!("{pbg}{b_fg}│{}│\x1b[0m", " ".repeat(inner)));
                            continue;
                        }
                        let ent = &self.browse_entries[idx];
                        let is_sel = idx == self.browse_cursor;
                        let (pfx, col) = if ent.is_parent {
                            (" ↰ ", [160, 160, 174])
                        } else if ent.is_dir {
                            (" ▸ ", [116, 182, 232])
                        } else {
                            (" ♪ ", [196, 224, 186])
                        };
                        let rbg = if is_sel { &sel_bg } else { &pbg };
                        let rfg = if is_sel { fg(TEXT_MAIN) } else { fg(col) };
                        lines.push(format!(
                            "{pbg}{b_fg}│{rbg}{rfg}{}{pbg}{b_fg}│\x1b[0m",
                            pad_right(&format!("{pfx}{}", ent.label), inner)
                        ));
                    }
                }
            }
            Tab::SoundCloud | Tab::Spotify => {
                let tab = self.tab;
                let provider_name = if tab == Tab::SoundCloud {
                    "SoundCloud"
                } else {
                    "Spotify"
                };
                let state = if tab == Tab::SoundCloud {
                    &mut self.sc_tab
                } else {
                    &mut self.sp_tab
                };
                if state.loading {
                    let spin = ["◐", "◓", "◑", "◒"][((frame_no / 3) as usize) % 4];
                    for r in 0..list_h {
                        let m = if r == list_h / 2 {
                            format!("{spin} Fetching from {provider_name}...")
                        } else {
                            String::new()
                        };
                        lines.push(format!(
                            "{pbg}{b_fg}│{}{}{b_fg}│\x1b[0m",
                            fg(theme.accent),
                            pad_center(&m, inner)
                        ));
                    }
                } else if state.items.is_empty() {
                    let err_txt = state.error.clone().unwrap_or_default();
                    let msgs: Vec<String> = if !err_txt.is_empty() {
                        vec![
                            String::new(),
                            err_txt,
                            String::new(),
                            "Press [/] to try again".to_string(),
                        ]
                    } else if tab == Tab::SoundCloud {
                        vec![
                            String::new(),
                            "SoundCloud (yt-dlp + mpv)".to_string(),
                            String::new(),
                            "[/] Search or paste track/set/user URL".to_string(),
                            "Enter:Open/Play  a:Add  P:Play all".to_string(),
                        ]
                    } else {
                        vec![
                            String::new(),
                            "Spotify (Web API + yt-dlp)".to_string(),
                            String::new(),
                            "[/] Search or paste Spotify URL".to_string(),
                            "Enter:Open/Play  a:Add  P:Play all".to_string(),
                        ]
                    };
                    let sy = list_h.saturating_sub(msgs.len()) / 2;
                    for r in 0..list_h {
                        let m = if r >= sy && r - sy < msgs.len() {
                            msgs[r - sy].as_str()
                        } else {
                            ""
                        };
                        lines.push(format!(
                            "{pbg}{b_fg}│{d_fg}{}{b_fg}│\x1b[0m",
                            pad_center(m, inner)
                        ));
                    }
                } else {
                    let total = state.items.len();
                    let reserve = usize::from(state.loading_more);
                    let vis_h = if reserve > 0 && list_h > 1 {
                        list_h - 1
                    } else {
                        list_h
                    };
                    if state.cursor < state.scroll {
                        state.scroll = state.cursor;
                    } else if state.cursor >= state.scroll + vis_h {
                        state.scroll = state.cursor + 1 - vis_h;
                    }
                    state.scroll = state.scroll.min(total.saturating_sub(vis_h));
                    for r in 0..vis_h {
                        let idx = state.scroll + r;
                        if idx >= total {
                            lines.push(format!("{pbg}{b_fg}│{}│\x1b[0m", " ".repeat(inner)));
                            continue;
                        }
                        let item = &state.items[idx];
                        let is_sel = idx == state.cursor;
                        let rbg = if is_sel { &sel_bg } else { &pbg };
                        let rfg = if is_sel {
                            fg(TEXT_MAIN)
                        } else {
                            fg([194, 194, 208])
                        };

                        let badge = item.badge();
                        let right_txt = item.right_label();
                        let right_col = if item.is_track() {
                            d_fg.clone()
                        } else {
                            fg(theme.accent)
                        };
                        let right_w = str_width(&right_txt);
                        let avail = inner.saturating_sub(right_w + 2);

                        let left_txt = match item.kind {
                            CatalogKind::Track => {
                                format!(" {} — {}", item.subtitle, item.title)
                            }
                            CatalogKind::Artist => format!(" {}", item.title),
                            CatalogKind::Playlist | CatalogKind::Album => {
                                format!(" {} — {}", item.title, item.subtitle)
                            }
                        };
                        let badge_col = if item.is_track() {
                            rfg.clone()
                        } else {
                            fg(theme.accent)
                        };
                        let badge_txt: String = clip_width(&badge, avail, false);
                        let badge_w = str_width(&badge_txt);
                        let rest_avail = avail.saturating_sub(badge_w);
                        let rest_txt = clip_width(&left_txt, rest_avail, false);
                        let left_s = format!(
                            "{rbg}{badge_col}{badge_txt}{rbg}{rfg}{}",
                            pad_right(&rest_txt, rest_avail)
                        );
                        lines.push(format!(
                            "{pbg}{b_fg}│{rbg}{left_s} {right_col}{right_txt} {pbg}{b_fg}│\x1b[0m"
                        ));
                    }
                    if state.loading_more && vis_h < list_h {
                        let spin = ["◐", "◓", "◑", "◒"][((frame_no / 3) as usize) % 4];
                        let row = format!(" {spin} Loading more...");
                        lines.push(format!(
                            "{pbg}{b_fg}│{d_fg}{}{b_fg}│\x1b[0m",
                            pad_right(&row, inner)
                        ));
                    }
                }
            }
        }

        let foot = match self.tab {
            Tab::Queue => " Tab:Switch  w:Save  t:Theme  +/-:Vol",
            Tab::Files => " Enter:Play  a:Queue  h:Up  y:Yazi",
            Tab::SoundCloud => " /:Search  Enter:Open  a:Add  P:All  h:Back",
            Tab::Spotify => " /:Search  Enter:Open  a:Add  P:All  h:Back",
        };
        lines.push(format!(
            "{pbg}{b_fg}│{d_fg}{}{b_fg}│\x1b[0m",
            pad_right(foot, inner)
        ));
        lines.push(format!("{pbg}{b_fg}╰{}╯\x1b[0m", "─".repeat(inner)));
        lines
    }

    fn compute_image_cells(&self, max_cols: u16, max_rows: u16, cw: f32, ch: f32) -> (u16, u16) {
        let aspect = W as f32 / H as f32;
        let max_c = max_cols.max(1) as f32;
        let max_r = max_rows.max(1) as f32;
        let mut tc = max_c;
        let mut tr = ((tc * cw / aspect) / ch).round().max(1.0);
        if tr > max_r {
            tr = max_r;
            tc = ((tr * ch * aspect) / cw).round().clamp(1.0, max_c);
        }
        (tc.round().max(1.0) as u16, tr.round().max(1.0) as u16)
    }

    fn render(&mut self, snap: &MpvSnapshot) -> String {
        self.sync_cover_art();
        let (cols, rows_h, cw, ch) = get_metrics();
        let bbg = base_bg(self.opaque_bg);
        let mut clear_prefix = String::new();
        if (cols, rows_h) != self.last_size {
            self.last_size = (cols, rows_h);
            self.renderer.prev_img_id = None;
            self.renderer.invalidate_cover_placement();
            clear_prefix = format!("{}{bbg}\x1b[2J", kitty_delete_all());
        }

        let playing = !snap.idle && !snap.paused && self.current_track().is_some();
        let theme = self.active_theme();
        let wide = is_wide_layout(cols, rows_h, cw, ch);
        let stacked = is_stacked_layout(cols, rows_h, cw, ch);

        let (body, pad_y, img_x, img_y, img_cols, img_rows, show_image) = if wide {
            let panel_w = ((cols as f32 * 0.33) as usize).clamp(36, 46);
            let gap = 3usize;
            let max_ic = cols.saturating_sub((panel_w + gap + 4) as u16);
            let max_ir = rows_h.saturating_sub(8);
            let (ic, ir) = self.compute_image_cells(max_ic, max_ir, cw, ch);
            let content_h = ir as usize + 6;
            let total_w = ic as usize + gap + panel_w;
            let px = cols.saturating_sub(total_w as u16) / 2;
            let py = rows_h.saturating_sub(content_h as u16) / 2;

            let controls = self.build_controls(ic as usize, snap, theme, playing);
            let right = self.build_right_panel(panel_w, content_h, theme, playing);
            let blank_row = format!("{bbg}{}\x1b[0m", " ".repeat(ic as usize));
            let mut b = Vec::with_capacity(content_h);
            for i in 0..content_h {
                let left = if i < ir as usize {
                    &blank_row
                } else {
                    &controls[i - ir as usize]
                };
                b.push(format!(
                    "{}{left}{bbg}{}\x1b[0m{}",
                    " ".repeat(px as usize),
                    " ".repeat(gap),
                    right[i]
                ));
            }
            (b, py, px, py, ic, ir, true)
        } else if stacked {
            // Half-screen / Hyprland portrait layout: list on top, cover + Chladni + controls below
            let margin_x = if cols >= 64 { 2u16 } else { 1u16 };
            let panel_w = cols.saturating_sub(margin_x * 2) as usize;
            let ctrl_w = panel_w;
            let controls_h = 6usize;
            let gap = if rows_h >= 30 { 1usize } else { 0usize };
            let avail_h = rows_h.saturating_sub((controls_h + gap + 1) as u16) as usize;

            // Give ~40% of remaining height to the track list (min 7, max 16), rest to artwork
            let desired_panel_h = ((avail_h as f32) * 0.42).round() as usize;
            let panel_h = desired_panel_h
                .clamp(7, avail_h.saturating_sub(8).max(7))
                .min(16);
            let max_ir = avail_h.saturating_sub(panel_h).max(6) as u16;
            let max_ic = cols.saturating_sub(margin_x * 2);
            let (ic, ir) = self.compute_image_cells(max_ic, max_ir, cw, ch);

            let content_h = panel_h + gap + ir as usize + controls_h;
            let py = rows_h.saturating_sub(content_h as u16) / 2;
            let panel_px = cols.saturating_sub(panel_w as u16) / 2;
            let img_px = cols.saturating_sub(ic) / 2;
            let ctrl_px = cols.saturating_sub(ctrl_w as u16) / 2;

            let panel = self.build_right_panel(panel_w, panel_h, theme, playing);
            let controls = self.build_controls(ctrl_w, snap, theme, playing);

            let mut b = Vec::with_capacity(content_h);
            for ln in panel {
                b.push(format!("{}{ln}", " ".repeat(panel_px as usize)));
            }
            for _ in 0..gap {
                b.push(format!("{bbg}{}\x1b[0m", " ".repeat(cols as usize)));
            }
            let blank_img = format!("{bbg}{}\x1b[0m", " ".repeat(ic as usize));
            for _ in 0..ir {
                b.push(format!("{}{blank_img}", " ".repeat(img_px as usize)));
            }
            for ln in controls {
                b.push(format!("{}{ln}", " ".repeat(ctrl_px as usize)));
            }
            let iy = py + (panel_h + gap) as u16;
            (b, py, img_px, iy, ic, ir, true)
        } else if self.narrow_panel {
            let pw = (cols.saturating_sub(2) as usize).clamp(32, 68);
            let ph = (rows_h.saturating_sub(2) as usize).max(12);
            let px = cols.saturating_sub(pw as u16) / 2;
            let py = rows_h.saturating_sub(ph as u16) / 2;
            let panel = self.build_right_panel(pw, ph, theme, playing);
            let b: Vec<String> = panel
                .into_iter()
                .map(|ln| format!("{}{ln}", " ".repeat(px as usize)))
                .collect();
            (b, py, px, py, 0, 0, false)
        } else {
            let (ic, ir) =
                self.compute_image_cells(cols.saturating_sub(4), rows_h.saturating_sub(8), cw, ch);
            let content_h = ir as usize + 6;
            let px = cols.saturating_sub(ic) / 2;
            let py = rows_h.saturating_sub(content_h as u16) / 2;
            let controls = self.build_controls(ic as usize, snap, theme, playing);
            let blank_row = format!("{bbg}{}\x1b[0m", " ".repeat(ic as usize));
            let mut b = Vec::with_capacity(content_h);
            for i in 0..content_h {
                let left = if i < ir as usize {
                    &blank_row
                } else {
                    &controls[i - ir as usize]
                };
                b.push(format!("{}{left}", " ".repeat(px as usize)));
            }
            (b, py, px, py, ic, ir, true)
        };

        let mut lines = Vec::with_capacity(rows_h as usize);
        let bg_line = format!("{bbg}{}\x1b[K", " ".repeat(cols as usize));
        for _ in 0..pad_y {
            lines.push(bg_line.clone());
        }
        for ln in body {
            lines.push(format!("{bbg}{ln}{bbg}\x1b[K"));
        }
        while lines.len() < rows_h as usize {
            lines.push(bg_line.clone());
        }
        lines.truncate(rows_h as usize);

        // Explicit per-row cursor positioning (100% raw-mode safe!)
        let mut out = format!("\x1b[?2026h{clear_prefix}");
        for (i, ln) in lines.iter().enumerate() {
            out.push_str(&format!("\x1b[{};1H{ln}", i + 1));
        }

        if show_image {
            let dur = if snap.duration > 0.0 {
                snap.duration
            } else {
                self.current_track().and_then(|t| t.duration).unwrap_or(0.0)
            };
            let progress = if dur > 0.0 {
                (snap.time / dur).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            let volume = (snap.volume / 100.0).clamp(0.0, 1.0) as f32;
            let state = AudioVisualState {
                time: self.clock as f32,
                is_playing: playing,
                bass: self.bass_smooth.clamp(0.0, 1.0),
                mid: self.mid_smooth.clamp(0.0, 1.0),
                high: self.high_smooth.clamp(0.0, 1.0),
                volume,
                progress,
            };
            let img_seq = self.renderer.render_kitty_frame(
                &state,
                img_y + 1,
                img_x + 1,
                img_cols,
                img_rows,
                cw,
                ch,
                self.show_vis,
            );
            out.push_str(&img_seq);
        } else {
            out.push_str(&self.renderer.delete_prev());
        }

        out.push_str("\x1b[0m\x1b[?2026l");
        out
    }

    #[cfg(target_os = "linux")]
    fn apply_remote(&mut self, cmd: RemoteCommand, snap: &mut MpvSnapshot) {
        match cmd {
            RemoteCommand::PlayPause => {
                if self.queue.is_empty() {
                    return;
                }
                if snap.idle {
                    self.consecutive_errors = 0;
                    let idx = self.current_idx.unwrap_or(0);
                    self.play_index(idx);
                } else {
                    self.mpv.toggle_pause();
                }
            }
            RemoteCommand::Play => {
                if self.queue.is_empty() {
                    return;
                }
                if snap.idle {
                    self.consecutive_errors = 0;
                    let idx = self.current_idx.unwrap_or(0);
                    self.play_index(idx);
                } else if snap.paused {
                    self.mpv.toggle_pause();
                }
            }
            RemoteCommand::Pause => {
                if !snap.idle && !snap.paused {
                    self.mpv.toggle_pause();
                }
            }
            RemoteCommand::Stop => {
                self.cancel_prefetch();
                self.prefetch_fallback = None;
                self.mpv.stop();
            }
            RemoteCommand::Next => {
                self.consecutive_errors = 0;
                self.next_track(false);
            }
            RemoteCommand::Previous => {
                self.consecutive_errors = 0;
                self.prev_track(snap);
            }
            RemoteCommand::SeekRelative(offset_us) => {
                if !snap.idle {
                    self.mpv.seek(offset_us as f64 / 1_000_000.0);
                }
            }
            RemoteCommand::SetPosition { track_id, position } => {
                if !snap.idle && self.mpris_track_id == track_id {
                    let target = (position.max(0) as f64) / 1_000_000.0;
                    self.mpv.seek(target - snap.time);
                }
            }
            RemoteCommand::SetVolume(v) => {
                self.mpv.set_volume(v.clamp(0.0, 1.0) * 100.0);
            }
            RemoteCommand::SetLoop(status) => {
                let new_mode = match status.as_str() {
                    "None" => RepeatMode::Off,
                    "Track" => RepeatMode::One,
                    _ => RepeatMode::All,
                };
                if new_mode != self.repeat {
                    self.cancel_prefetch();
                    self.repeat = new_mode;
                }
            }
            RemoteCommand::SetShuffle(value) => {
                if value != self.shuffle {
                    self.cancel_prefetch();
                    self.shuffle = value;
                }
            }
            RemoteCommand::Quit => {
                self.running = false;
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn sync_mpris(&mut self, snap: &MpvSnapshot) {
        if self.mpris.is_none() {
            return;
        }
        let tr = self.current_track();
        let status = if tr.is_none() || snap.idle {
            "Stopped"
        } else if snap.paused {
            "Paused"
        } else {
            "Playing"
        };
        let duration = if snap.duration > 0.0 {
            snap.duration
        } else {
            tr.and_then(|t| t.duration).unwrap_or(0.0)
        };
        let (title, artist, art_url) = match tr {
            Some(t) => (
                Some(t.title.clone()),
                t.artist.clone().filter(|a| !a.is_empty()),
                t.thumbnail.clone(),
            ),
            None => (None, None, None),
        };
        let update = MprisUpdate {
            status: status.to_string(),
            track_id: if tr.is_some() {
                self.mpris_track_id.clone()
            } else {
                String::new()
            },
            title,
            artist,
            art_url,
            length_us: if duration.is_finite() && duration > 0.0 {
                (duration * 1_000_000.0).round() as i64
            } else {
                0
            },
            position_us: if snap.time.is_finite() && snap.time > 0.0 {
                (snap.time * 1_000_000.0).round() as i64
            } else {
                0
            },
            volume: (snap.volume / 100.0).clamp(0.0, 1.0),
            loop_status: match self.repeat {
                RepeatMode::Off => "None",
                RepeatMode::All => "Playlist",
                RepeatMode::One => "Track",
            }
            .to_string(),
            shuffle: self.shuffle,
            can_next: !self.queue.is_empty(),
            can_prev: !self.queue.is_empty(),
            can_play: !self.queue.is_empty(),
            can_pause: !snap.idle && tr.is_some(),
            can_seek: !snap.idle && tr.is_some(),
        };
        if let Some(bridge) = self.mpris.as_mut() {
            bridge.sync(update);
        }
    }

    fn run(&mut self, fps: u32) -> io::Result<()> {
        let mut guard = TuiGuard::enter(self.opaque_bg)?;
        let mut stdout = io::stdout();

        while self.running {
            let loop_start = Instant::now();
            let dt = loop_start.duration_since(self.last_tick).as_secs_f64();
            self.last_tick = loop_start;

            self.poll_catalog_tabs();
            match self.tab {
                Tab::SoundCloud | Tab::Spotify => self.maybe_load_more_catalog(self.tab),
                _ => {}
            }
            self.poll_downloads();
            self.poll_ipc_targets();
            self.poll_prefetch();
            self.validate_prefetch();

            let mut snap = self.mpv.snapshot();
            if snap.time > 0.5 {
                self.consecutive_errors = 0;
            }
            let tick_error = snap.error.take();
            let had_error = tick_error.is_some();
            if let Some(err) = tick_error {
                self.consecutive_errors += 1;
                self.set_toast(err, 3.0);
            }

            let mut skip_eof = false;

            // عبور خودکار mpv به ورودی prefetch‌شده (gapless): بدون load مجدد.
            let ready_auto = matches!(self.prefetch, PrefetchState::Ready { .. })
                && ((snap.playlist_count >= 2
                    && snap.playlist_pos >= 1
                    && (snap.eof_count > 0 || snap.playlist_pos == 1))
                    || (snap.eof_count > 0 && (had_error || snap.idle)));
            if ready_auto {
                if let Some((ctx, next_idx, orig_url)) = self.take_ready_prefetch() {
                    self.adopt_prefetched_track(ctx, next_idx, orig_url);
                    snap.eof_count = 0;
                    skip_eof = true;
                    if had_error || snap.idle {
                        if let Some((serial, orig, _)) = self.prefetch_fallback.take() {
                            if serial == self.track_serial {
                                self.mpv.load(&orig);
                                snap = self.mpv.snapshot();
                                snap.eof_count = 0;
                            }
                        }
                    }
                }
            }

            // اگر لینک مستقیم prefetch‌شده بلافاصله خطا داد یا idle شد، یک بار
            // ترک را با URL اصلی SoundCloud بارگذاری کن.
            if !skip_eof {
                let fallback = self.prefetch_fallback.clone();
                if let Some((serial, orig, started)) = fallback {
                    if serial != self.track_serial {
                        self.prefetch_fallback = None;
                    } else if started.elapsed() > Duration::from_secs(3) {
                        self.prefetch_fallback = None;
                    } else if had_error || snap.idle || snap.eof_count > 0 {
                        self.prefetch_fallback = None;
                        self.mpv.load(&orig);
                        snap = self.mpv.snapshot();
                        snap.eof_count = 0;
                        skip_eof = true;
                    }
                }
            }

            if !skip_eof && snap.eof_count > 0 && !self.queue.is_empty() {
                if self.consecutive_errors >= self.queue.len().max(3) {
                    self.cancel_prefetch();
                    self.prefetch_fallback = None;
                    self.mpv.stop();
                    self.set_toast("Too many playback errors — stopped", 3.5);
                } else {
                    self.next_track(true);
                }
                snap = self.mpv.snapshot();
            }

            #[cfg(target_os = "linux")]
            {
                let remote_cmds = self
                    .mpris
                    .as_ref()
                    .map(|m| m.drain_commands())
                    .unwrap_or_default();
                if !remote_cmds.is_empty() {
                    for cmd in remote_cmds {
                        self.apply_remote(cmd, &mut snap);
                    }
                    snap = self.mpv.snapshot();
                }
            }
            self.maybe_start_prefetch(&snap);
            #[cfg(target_os = "linux")]
            self.sync_mpris(&snap);

            let playing = !snap.idle && !snap.paused && self.current_track().is_some();
            self.update_animation(dt, playing);

            let frame = self.render(&snap);
            stdout.write_all(frame.as_bytes())?;
            stdout.flush()?;

            // با خاموش بودن ویژوالایزر فقط UI با نرخ کم آپدیت می‌شود تا CPU درگیر نشود
            let target_fps = if !self.show_vis {
                fps.min(4)
            } else if playing {
                fps
            } else {
                fps.min(8)
            };
            let frame_dur = Duration::from_secs_f64(1.0 / target_fps.max(1) as f64);
            let spent = loop_start.elapsed();
            let wait = frame_dur
                .saturating_sub(spent)
                .max(Duration::from_millis(4));
            if event::poll(wait)? {
                match event::read()? {
                    Event::Key(key_ev) => self.handle_key(key_ev, &snap, &mut guard),
                    Event::Paste(text) => self.handle_paste(text),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn ipc_socket_path() -> PathBuf {
    if let Ok(dir) = env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("vinyl.sock");
        }
    }
    let user = env::var("USER").unwrap_or_else(|_| "user".to_string());
    PathBuf::from(format!("/tmp/vinyl_{user}.sock"))
}

#[cfg(unix)]
fn try_replace_running_instance(targets: &[String]) -> bool {
    let path = ipc_socket_path();
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    // مسیرهای نسبی باید نسبت به دایرکتوری همین پروسه‌ی جدید مطلق شوند،
    // چون نمونه‌ی در حال اجرا ممکن است در پوشه‌ی دیگری باشد.
    let normalized: Vec<String> = targets
        .iter()
        .map(|t| {
            if is_soundcloud_url(t) {
                return t.clone();
            }
            let p = expand_tilde(t);
            let abs = if p.is_absolute() {
                p
            } else {
                env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
            };
            abs.to_string_lossy().into_owned()
        })
        .collect();
    let payload = serde_json::json!({ "targets": normalized }).to_string();
    if stream.write_all(payload.as_bytes()).is_err() || stream.write_all(b"\n").is_err() {
        return false;
    }
    let _ = stream.flush();
    // Bring the existing window to the front (Hyprland only).
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("hyprctl")
            .args(["dispatch", "focuswindow", "title:Vinyl"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    true
}

#[cfg(unix)]
fn start_ipc_listener() -> (Option<Receiver<Vec<String>>>, Option<PathBuf>) {
    let path = ipc_socket_path();
    if UnixStream::connect(&path).is_ok() {
        return (None, None);
    }
    let _ = fs::remove_file(&path);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(_) => return (None, None),
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(350)));
            let mut data = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        data.extend_from_slice(&chunk[..n]);
                        if data.contains(&b'\n') || data.len() > 64 * 1024 {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&data) {
                if let Some(arr) = val.get("targets").and_then(|v| v.as_array()) {
                    let targets: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect();
                    if !targets.is_empty() {
                        let _ = tx.send(targets);
                    }
                }
            }
        }
    });
    (Some(rx), Some(path))
}

#[cfg(not(unix))]
fn try_replace_running_instance(_targets: &[String]) -> bool {
    false
}

#[cfg(not(unix))]
fn start_ipc_listener() -> (Option<Receiver<Vec<String>>>, Option<PathBuf>) {
    (None, None)
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// تبدیل URI از نوع `file:///path` (خروجی Kitty از `text/uri-list`) به مسیر محلی.
fn decode_file_uri(raw: &str) -> Option<String> {
    if raw.len() < 7 || !raw[..7].eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &raw[7..];
    let path = if rest.starts_with('/') {
        rest
    } else {
        let idx = rest.find('/')?;
        &rest[idx..]
    };
    Some(percent_decode(path))
}

/// بازکردن نقل‌قول‌های shell (مثل خروجی `shlex.quote` کیتی در حالت prompt).
fn shell_unquote(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                out.push(c);
            }
        } else if in_double {
            match c {
                '"' => in_double = false,
                '\\' => {
                    if let Some(next) = chars.next() {
                        match next {
                            '"' | '\\' | '$' | '`' => out.push(next),
                            '\n' => {}
                            other => {
                                out.push('\\');
                                out.push(other);
                            }
                        }
                    }
                }
                _ => out.push(c),
            }
        } else {
            match c {
                '\'' => in_single = true,
                '"' => in_double = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        if next != '\n' {
                            out.push(next);
                        }
                    }
                }
                _ => out.push(c),
            }
        }
    }
    out
}

/// شکستن متن به کلمات به سبک shell (با پشتیبانی از تک‌کوتیشن/دابل‌کوتیشن/بک‌اسلش).
fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                started = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    cur.push(q);
                }
            }
            '"' => {
                started = true;
                while let Some(q) = chars.next() {
                    if q == '"' {
                        break;
                    }
                    if q == '\\' {
                        if let Some(next) = chars.next() {
                            match next {
                                '"' | '\\' | '$' | '`' => cur.push(next),
                                '\n' => {}
                                other => {
                                    cur.push('\\');
                                    cur.push(other);
                                }
                            }
                        }
                    } else {
                        cur.push(q);
                    }
                }
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    if next != '\n' {
                        started = true;
                        cur.push(next);
                    }
                }
            }
            c if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            _ => {
                started = true;
                cur.push(c);
            }
        }
    }
    if started {
        words.push(cur);
    }
    words
}

fn normalize_dropped_entry(raw: &str) -> String {
    let s = raw.trim();
    if let Some(decoded) = decode_file_uri(s) {
        return decoded;
    }
    expand_tilde(s).to_string_lossy().into_owned()
}

fn dropped_entry_usable(entry: &str) -> bool {
    is_soundcloud_url(entry) || Path::new(entry).exists()
}

/// استخراج مسیرها از متن Paste/Drop؛ هم خروجی مستقیم Kitty (مسیرها با newline جدا
/// شده) و هم حالت quote-urls-at-prompt (مسیرهای shell-quoted در یک خط) را پوشش می‌دهد.
fn parse_dropped_entries(raw: &str) -> Vec<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
        .collect::<String>()
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let cleaned = cleaned.trim_matches(['\u{feff}', '\n', '\r', '\t', ' ']);

    let lines: Vec<String> = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|line| {
            let direct = normalize_dropped_entry(line);
            if dropped_entry_usable(&direct) {
                return direct;
            }
            let unquoted = shell_unquote(line);
            if unquoted != line {
                let alt = normalize_dropped_entry(&unquoted);
                if dropped_entry_usable(&alt) {
                    return alt;
                }
            }
            direct
        })
        .collect();

    if !lines.is_empty() && lines.iter().all(|e| dropped_entry_usable(e)) {
        return lines;
    }

    let words: Vec<String> = split_shell_words(cleaned)
        .into_iter()
        .map(|w| normalize_dropped_entry(&w))
        .collect();
    if !words.is_empty() && words.iter().all(|e| dropped_entry_usable(e)) {
        return words;
    }
    if lines.iter().any(|e| dropped_entry_usable(e)) {
        return lines;
    }
    if words.iter().any(|e| dropped_entry_usable(e)) {
        return words;
    }
    lines
}

fn main() {
    let cfg = match parse_cli() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}\nTry: vinyl --help");
            std::process::exit(1);
        }
    };

    if let Some(url) = cfg.dl_url {
        if let Err(e) = download_cli(&url, &music_home_dir(), cfg.cookies.as_deref()) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(dir) = cfg.list_dir {
        let p = expand_tilde(&dir.to_string_lossy());
        let files = scan_audio_dir(&p);
        if files.is_empty() {
            println!("No audio files in {}", p.display());
        } else {
            for (i, f) in files.iter().enumerate() {
                println!(
                    "{:2}. {}",
                    i + 1,
                    f.file_name().unwrap_or_default().to_string_lossy()
                );
            }
        }
        return;
    }

    if cfg.sc_print {
        let Some(q) = cfg.sc_query else {
            eprintln!("--print requires: vinyl sc <query|url> --print");
            std::process::exit(1);
        };
        match search_sync(&q, cfg.sc_limit, cfg.cookies.as_deref()) {
            Ok(items) => {
                for (i, t) in items.iter().enumerate() {
                    let dur = fmt_time(t.duration);
                    let pl_tag = if t.is_playlist {
                        format!(" [PL · {} tracks]", t.track_count.unwrap_or(0))
                    } else {
                        String::new()
                    };
                    println!(
                        "{:2}. {} — {} [{}]{}\n    {}",
                        i + 1,
                        t.artist,
                        t.title,
                        dur,
                        pl_tag,
                        t.url
                    );
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    // اگر یک نمونه از Vinyl از قبل باز است، به‌جای باز کردن پنجره/پخش جدید،
    // صف و آهنگ همان نمونه با فایل انتخاب‌شده جایگزین می‌شود.
    if !cfg.targets.is_empty() && try_replace_running_instance(&cfg.targets) {
        return;
    }

    let fps = cfg.fps;
    let mut app = match App::new(cfg) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = app.run(fps) {
        eprintln!("runtime error: {e}");
        std::process::exit(1);
    }
    if let Some(path) = app.ipc_path.take() {
        let _ = fs::remove_file(path);
    }
}
