use eframe::egui::{self, Color32, FontId, RichText, Stroke};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vinyl_core::audio::AudioAnalyzer;
use vinyl_core::cover::{CoverLookup, CoverManager};
use vinyl_core::dsp::{self, AcousticProfile, AudioFxPreset};
use vinyl_core::model::{
    expand_tilde, fmt_time, is_audio_file, music_home_dir, natural_cmp, persian_layout_to_ascii,
    scan_audio_dir, DirEntry, NextCtx, PrefetchState, RepeatMode, Track, TrackSource, AUDIO_EXTS,
};
use vinyl_core::mpv::{MpvBackend, MpvSnapshot};
use vinyl_core::soundcloud::{
    is_soundcloud_url, spawn_download, spawn_resolve_playlist, spawn_resolve_stream_url,
    spawn_search, ScTrack,
};
use vinyl_core::visual::{
    pick_theme_for_key, AudioVisualState, StatNoiseRenderer, Theme, APP_BG, BORDER_DIM, H,
    PANEL_BG, ROW_SEL_BG, TEXT_DIM, TEXT_MAIN, THEMES, W,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Queue,
    Files,
    SoundCloud,
}

fn col(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    let mono_paths: &[&str] = if cfg!(target_os = "windows") {
        &[
            r"C:\Windows\Fonts\consola.ttf",
            r"C:\Windows\Fonts\cour.ttf",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/SFNSMono.ttf",
            "/System/Library/Fonts/Supplemental/Courier New.ttf",
            "/Library/Fonts/Courier New.ttf",
        ]
    } else {
        &[
            "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/liberation-mono/LiberationMono-Regular.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
            "/usr/share/fonts/adwaita-mono/AdwaitaMono-Regular.ttf",
            "/usr/share/fonts/gnu-free/FreeMono.ttf",
        ]
    };

    let mut system_mono: Option<String> = None;
    for path in mono_paths {
        if let Ok(bytes) = fs::read(path) {
            fonts
                .font_data
                .insert("sys-mono".to_string(), egui::FontData::from_owned(bytes));
            system_mono = Some("sys-mono".to_string());
            break;
        }
    }

    // Persian-capable fallback fonts (monospace where possible, otherwise clean UI).
    let persian_paths: &[&str] = if cfg!(target_os = "windows") {
        &[
            r"C:\Windows\Fonts\tahoma.ttf",
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arial.ttf",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
            "/Library/Fonts/Arial Unicode.ttf",
            "/System/Library/Fonts/Supplemental/Tahoma.ttf",
        ]
    } else {
        &[
            "/usr/share/fonts/vazirmatn/Vazirmatn-Regular.ttf",
            "/usr/share/fonts/truetype/vazirmatn/Vazirmatn-Regular.ttf",
            "/usr/share/fonts/noto/NotoSansArabic-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
            "/usr/share/fonts/noto/NotoNaskhArabic-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]
    };

    let mut persian_names = Vec::new();
    for (i, path) in persian_paths.iter().enumerate() {
        if persian_names.len() >= 2 {
            break;
        }
        if let Ok(bytes) = fs::read(path) {
            let name = format!("persian-{i}");
            fonts
                .font_data
                .insert(name.clone(), egui::FontData::from_owned(bytes));
            persian_names.push(name);
        }
    }

    let mut family: Vec<String> = Vec::new();
    if let Some(name) = system_mono {
        family.push(name);
    }
    family.extend(persian_names);
    if let Some(defaults) = fonts.families.get(&egui::FontFamily::Monospace) {
        family.extend(defaults.iter().cloned());
    }
    // Keep every section strictly monospace (with Persian fallback in the chain).
    fonts
        .families
        .insert(egui::FontFamily::Monospace, family.clone());
    fonts
        .families
        .insert(egui::FontFamily::Proportional, family);
    ctx.set_fonts(fonts);
}

fn configure_style(ctx: &egui::Context, accent: [u8; 3]) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = col(APP_BG);
    visuals.window_fill = col(PANEL_BG);
    visuals.extreme_bg_color = col(PANEL_BG);
    visuals.faint_bg_color = col(ROW_SEL_BG);
    visuals.code_bg_color = col(PANEL_BG);
    visuals.override_text_color = Some(col(TEXT_MAIN));
    visuals.hyperlink_color = col(accent);
    visuals.selection.stroke = Stroke::new(1.0_f32, col(accent));
    visuals.selection.bg_fill = with_alpha(col(accent), 80);
    visuals.widgets.noninteractive.bg_fill = col(PANEL_BG);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, col(BORDER_DIM));
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, col(TEXT_MAIN));
    visuals.widgets.inactive.bg_fill = col(ROW_SEL_BG);
    visuals.widgets.inactive.weak_bg_fill = col(PANEL_BG);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, col(BORDER_DIM));
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, col(TEXT_MAIN));
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(34, 34, 44);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, col(accent));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, col(TEXT_MAIN));
    visuals.widgets.active.bg_fill = Color32::from_rgb(44, 44, 56);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, col(accent));
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, col(TEXT_MAIN));
    ctx.set_visuals(visuals);
    ctx.style_mut(|s| {
        s.spacing.button_padding = egui::vec2(6.0, 2.0);
    });
}

fn paint_row(
    ui: &mut egui::Ui,
    text: &str,
    fg: Color32,
    bg: Color32,
    scroll_into_view: bool,
) -> egui::Response {
    let desired = egui::vec2(ui.available_width(), 23.0);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click());
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 0.0, bg);
    }
    if response.hovered() && bg == Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, 0.0, Color32::from_rgb(18, 18, 24));
    }
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::monospace(13.0), fg);
    let pos = egui::pos2(rect.left() + 6.0, rect.center().y - galley.size().y * 0.5);
    ui.painter().with_clip_rect(rect).galley(pos, galley, fg);
    if scroll_into_view {
        response.scroll_to_me(Some(egui::Align::Center));
    }
    response
}

fn flat_button(
    ui: &mut egui::Ui,
    label: &str,
    fg: Color32,
    active: bool,
    accent: Color32,
    border: Color32,
) -> egui::Response {
    let fill = if active {
        with_alpha(accent, 28)
    } else {
        col(ROW_SEL_BG)
    };
    let stroke = if active { accent } else { border };
    ui.add(
        egui::Button::new(RichText::new(label).monospace().size(11.0).color(fg))
            .fill(fill)
            .stroke(Stroke::new(0.75_f32, stroke))
            .rounding(0.0)
            .min_size(egui::vec2(0.0, 21.0)),
    )
}

fn tab_button(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    accent: Color32,
    border: Color32,
) -> egui::Response {
    let (fill, fg, stroke) = if active {
        (with_alpha(accent, 36), accent, accent)
    } else {
        (col(PANEL_BG), col(TEXT_DIM), border)
    };
    ui.add(
        egui::Button::new(RichText::new(label).monospace().size(12.0).color(fg))
            .fill(fill)
            .stroke(Stroke::new(0.75_f32, stroke))
            .rounding(0.0)
            .min_size(egui::vec2(0.0, 23.0)),
    )
}

struct SaintVinylApp {
    mpv: MpvBackend,
    audio: AudioAnalyzer,
    covers: CoverManager,
    applied_cover_key: Option<String>,
    cover_tex: Option<egui::TextureHandle>,
    visual: StatNoiseRenderer,
    visual_tex: Option<egui::TextureHandle>,
    show_vis: bool,
    theme_override: Option<usize>,

    queue: Vec<Track>,
    current_idx: Option<usize>,
    queue_cursor: usize,
    repeat: RepeatMode,
    shuffle: bool,
    consecutive_errors: usize,
    seed: u64,
    track_serial: u64,
    scroll_cursor_into_view: bool,

    browse_dir: PathBuf,
    browse_entries: Vec<DirEntry>,
    browse_cursor: usize,

    sc_query: String,
    sc_focus_requested: bool,
    sc_results: Vec<ScTrack>,
    sc_cursor: usize,
    sc_loading: bool,
    sc_error: Option<String>,
    sc_auto_play: bool,
    sc_load_all_to_queue: bool,
    sc_rx: Option<Receiver<Result<Vec<ScTrack>, String>>>,
    sc_pl_rx: Option<(Receiver<Result<Vec<ScTrack>, String>>, bool, String)>,

    prefetch: PrefetchState,
    prefetch_fallback: Option<(u64, String, Instant)>,

    dl_rx: Option<Receiver<Result<String, String>>>,
    dl_active: bool,

    tab: Tab,
    fx_preset: AudioFxPreset,
    fx_profile: AcousticProfile,

    bass_smooth: f32,
    mid_smooth: f32,
    high_smooth: f32,
    clock: f32,
    last_tick: Instant,

    toast: Option<(String, Instant)>,
    cookies: Option<String>,
    sc_limit: usize,
    running: bool,
}

impl SaintVinylApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        mpv: MpvBackend,
        cookies: Option<String>,
        sc_limit: usize,
    ) -> Self {
        configure_fonts(&cc.egui_ctx);
        configure_style(&cc.egui_ctx, THEMES[0].accent);
        let audio = AudioAnalyzer::start();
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
            covers: CoverManager::new(),
            applied_cover_key: None,
            cover_tex: None,
            visual: StatNoiseRenderer::new(W, H),
            visual_tex: None,
            show_vis: false,
            theme_override: None,
            queue: Vec::new(),
            current_idx: None,
            queue_cursor: 0,
            repeat: RepeatMode::All,
            shuffle: true,
            consecutive_errors: 0,
            seed,
            track_serial: 0,
            scroll_cursor_into_view: false,
            browse_dir: default_dir,
            browse_entries: Vec::new(),
            browse_cursor: 0,
            sc_query: String::new(),
            sc_focus_requested: false,
            sc_results: Vec::new(),
            sc_cursor: 0,
            sc_loading: false,
            sc_error: None,
            sc_auto_play: false,
            sc_load_all_to_queue: false,
            sc_rx: None,
            sc_pl_rx: None,
            prefetch: PrefetchState::Idle,
            prefetch_fallback: None,
            dl_rx: None,
            dl_active: false,
            tab: Tab::Queue,
            fx_preset: AudioFxPreset::Off,
            fx_profile: AcousticProfile::Balanced,
            bass_smooth: 0.0,
            mid_smooth: 0.0,
            high_smooth: 0.0,
            clock: 0.0,
            last_tick: Instant::now(),
            toast: None,
            cookies,
            sc_limit,
            running: true,
        };
        app.visual.set_cover_expanded(!app.show_vis);
        app.refresh_browser();
        app
    }

    fn set_toast(&mut self, msg: impl Into<String>, secs: f32) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs_f32(secs)));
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

    fn rand_idx(&mut self, len: usize) -> usize {
        self.seed = self
            .seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.seed >> 33) as usize) % len.max(1)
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
    }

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

    fn play_index(&mut self, idx: usize) {
        if self.queue.is_empty() {
            return;
        }
        self.cancel_prefetch();
        self.prefetch_fallback = None;
        let i = idx % self.queue.len();
        self.current_idx = Some(i);
        self.queue_cursor = i;
        self.track_serial = self.track_serial.wrapping_add(1);
        let target = self.queue[i].target();
        let title = self.queue[i].title.clone();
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

    fn current_sc_index(&self) -> Option<usize> {
        let cur = self.current_track()?;
        let TrackSource::Url(url) = &cur.source else {
            return None;
        };
        self.sc_results.iter().position(|sc| &sc.url == url)
    }

    fn playable_sc_indices(&self) -> Vec<usize> {
        self.sc_results
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.is_playlist)
            .map(|(i, _)| i)
            .collect()
    }

    fn play_sc_index(&mut self, idx: usize) {
        if self.sc_results.is_empty() {
            return;
        }
        let i = idx % self.sc_results.len();
        let chosen = self.sc_results[i].clone();
        if chosen.is_playlist {
            self.request_playlist_load(chosen, true);
            return;
        }
        self.cancel_prefetch();
        let qidx = self.queue.len();
        self.queue.push(Track::from_sc(chosen));
        self.consecutive_errors = 0;
        self.sc_cursor = i;
        self.play_index(qidx);
    }

    fn trigger_sc_search(&mut self, query: String) {
        let q = query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.cancel_prefetch();
        let (tx, rx) = mpsc::channel();
        self.sc_rx = Some(rx);
        self.sc_pl_rx = None;
        self.sc_loading = true;
        self.sc_error = None;
        self.sc_cursor = 0;
        if is_soundcloud_url(&q) {
            self.set_toast("Loading SoundCloud link/playlist...", 3.5);
        } else {
            self.set_toast(format!("Searching SoundCloud: {q}"), 3.0);
        }
        spawn_search(q, self.sc_limit, self.cookies.clone(), tx);
    }

    fn request_playlist_load(&mut self, sc: ScTrack, play_now: bool) {
        if self.sc_pl_rx.is_some() {
            self.set_toast("A playlist is already loading...", 2.2);
            return;
        }
        let title = sc.title.clone();
        let preview = sc.artist.clone();
        let rx = spawn_resolve_playlist(sc.url.clone(), self.cookies.clone());
        self.sc_pl_rx = Some((rx, play_now, title.clone()));
        if play_now {
            self.set_toast(format!("Loading playlist: {title}..."), 4.0);
        } else {
            self.set_toast(
                format!("Loading playlist to queue: {preview} — {title}..."),
                4.0,
            );
        }
    }

    fn poll_sc_playlists(&mut self) {
        let Some((rx, play_now, title)) = self.sc_pl_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(items)) => {
                let tracks: Vec<Track> = items
                    .into_iter()
                    .filter(|s| !s.is_playlist)
                    .map(Track::from_sc)
                    .collect();
                if tracks.is_empty() {
                    self.set_toast(format!("✗ Playlist is empty: {title}"), 3.4);
                    return;
                }
                let n = tracks.len();
                if play_now {
                    self.cancel_prefetch();
                    self.queue = tracks;
                    self.queue_cursor = 0;
                    self.current_idx = None;
                    self.consecutive_errors = 0;
                    self.tab = Tab::Queue;
                    self.play_index(0);
                    self.set_toast(format!("▶ {title} ({n} tracks)"), 3.6);
                } else {
                    self.cancel_prefetch();
                    let was_empty = self.queue.is_empty();
                    let start = self.queue.len();
                    self.queue.extend(tracks);
                    if was_empty {
                        self.consecutive_errors = 0;
                        self.play_index(start);
                    }
                    self.set_toast(format!("+ Added {n} track(s) from {title}"), 3.4);
                }
            }
            Ok(Err(err)) => {
                self.set_toast(format!("✗ Playlist: {err}"), 4.2);
            }
            Err(TryRecvError::Empty) => {
                self.sc_pl_rx = Some((rx, play_now, title));
            }
            Err(TryRecvError::Disconnected) => {
                self.set_toast(format!("✗ Playlist load failed: {title}"), 3.4);
            }
        }
    }

    fn poll_sc_results(&mut self) {
        let Some(rx) = self.sc_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(items)) => {
                self.cancel_prefetch();
                self.sc_loading = false;
                let count = items.len();
                self.sc_results = items;
                self.sc_cursor = 0;
                if count == 0 {
                    self.sc_error = Some("No tracks found".to_string());
                    self.sc_load_all_to_queue = false;
                    self.sc_auto_play = false;
                } else if self.sc_load_all_to_queue {
                    self.sc_load_all_to_queue = false;
                    self.sc_auto_play = false;
                    let tracks: Vec<Track> = self
                        .sc_results
                        .iter()
                        .filter(|s| !s.is_playlist)
                        .cloned()
                        .map(Track::from_sc)
                        .collect();
                    if tracks.is_empty() {
                        self.set_toast("No single tracks in SoundCloud results", 3.0);
                    } else {
                        self.cancel_prefetch();
                        let n = tracks.len();
                        let start = self.queue.len();
                        self.queue.extend(tracks);
                        self.consecutive_errors = 0;
                        self.play_index(start);
                        self.tab = Tab::Queue;
                        self.set_toast(format!("+ Loaded {n} SoundCloud track(s)"), 3.0);
                    }
                } else if self.sc_auto_play {
                    self.sc_auto_play = false;
                    if let Some(sc) = self.sc_results.iter().find(|s| !s.is_playlist).cloned() {
                        let first = Track::from_sc(sc);
                        let idx = self.queue.len();
                        self.cancel_prefetch();
                        self.queue.push(first);
                        self.consecutive_errors = 0;
                        self.play_index(idx);
                    } else if let Some(pl) = self.sc_results.first().cloned() {
                        self.request_playlist_load(pl, true);
                    }
                } else {
                    let pls = self.sc_results.iter().filter(|s| s.is_playlist).count();
                    if pls > 0 {
                        self.set_toast(
                            format!(
                                "Loaded {count} item(s) ({pls} playlist) — Enter:Play/Load  A:All  a:Add  w:Save"
                            ),
                            3.2,
                        );
                    } else {
                        self.set_toast(format!("Loaded {count} track(s) — Enter:Play  A:All"), 2.8);
                    }
                }
            }
            Ok(Err(err)) => {
                self.sc_loading = false;
                self.sc_auto_play = false;
                self.sc_load_all_to_queue = false;
                self.sc_error = Some(err.clone());
                self.set_toast(err, 3.8);
            }
            Err(TryRecvError::Empty) => {
                self.sc_rx = Some(rx);
            }
            Err(TryRecvError::Disconnected) => {
                self.sc_loading = false;
            }
        }
    }

    fn trigger_download_selected(&mut self) {
        if self.dl_active {
            self.set_toast("A download is already running...", 2.0);
            return;
        }
        let target: Option<(String, String, bool, Option<usize>)> = match self.tab {
            Tab::SoundCloud if !self.sc_results.is_empty() => {
                let sc = &self.sc_results[self.sc_cursor];
                Some((
                    sc.url.clone(),
                    sc.title.clone(),
                    sc.is_playlist,
                    sc.track_count,
                ))
            }
            Tab::Queue if !self.queue.is_empty() => {
                let tr = &self.queue[self.queue_cursor];
                match &tr.source {
                    TrackSource::Url(u) => Some((u.clone(), tr.title.clone(), false, None)),
                    TrackSource::Local(_) => {
                        self.current_track().and_then(|cur| match &cur.source {
                            TrackSource::Url(u) => {
                                Some((u.clone(), cur.title.clone(), false, None))
                            }
                            TrackSource::Local(_) => None,
                        })
                    }
                }
            }
            _ => self.current_track().and_then(|cur| match &cur.source {
                TrackSource::Url(u) => Some((u.clone(), cur.title.clone(), false, None)),
                TrackSource::Local(_) => None,
            }),
        };
        let Some((url, label, allow_playlist, track_count)) = target else {
            self.set_toast("Select or play a SoundCloud track to download", 2.6);
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.dl_rx = Some(rx);
        self.dl_active = true;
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

    // ---------- Smart Prefetch (same logic as the TUI) ----------

    fn active_next_ctx(&self) -> NextCtx {
        if self.tab == Tab::SoundCloud && !self.sc_results.is_empty() {
            NextCtx::Sc
        } else {
            NextCtx::Queue
        }
    }

    fn next_target_url(&self, ctx: NextCtx, idx: usize) -> Option<String> {
        match ctx {
            NextCtx::Queue => {
                let tr = self.queue.get(idx)?;
                match &tr.source {
                    TrackSource::Url(url) if is_soundcloud_url(url) => Some(url.clone()),
                    _ => None,
                }
            }
            NextCtx::Sc => {
                let sc = self.sc_results.get(idx)?;
                if sc.is_playlist || !is_soundcloud_url(&sc.url) {
                    None
                } else {
                    Some(sc.url.clone())
                }
            }
        }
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

    fn validate_prefetch(&mut self) {
        if matches!(self.prefetch, PrefetchState::Idle) {
            return;
        }
        if self.prefetch_plan().is_none() {
            self.cancel_prefetch();
        }
    }

    fn peek_next_index(&mut self) -> Option<(NextCtx, usize)> {
        if self.repeat == RepeatMode::One {
            return None;
        }
        match self.active_next_ctx() {
            NextCtx::Sc => {
                let len = self.sc_results.len();
                let playable = self.playable_sc_indices();
                if playable.is_empty() {
                    return None;
                }
                let cur = self.current_sc_index().unwrap_or(self.sc_cursor);
                if self.shuffle && playable.len() > 1 {
                    let mut nxt = playable[self.rand_idx(playable.len())];
                    if nxt == cur {
                        let pos = playable.iter().position(|&i| i == nxt).unwrap_or(0);
                        nxt = playable[(pos + 1) % playable.len()];
                    }
                    return Some((NextCtx::Sc, nxt));
                }
                if let Some(nxt) =
                    (cur.saturating_add(1)..len).find(|&i| !self.sc_results[i].is_playlist)
                {
                    return Some((NextCtx::Sc, nxt));
                }
                if self.repeat == RepeatMode::All {
                    return playable.first().map(|&i| (NextCtx::Sc, i));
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
        let Some(orig_url) = self.next_target_url(ctx, next_idx) else {
            return;
        };
        let rx = spawn_resolve_stream_url(orig_url.clone(), self.cookies.clone());
        self.prefetch = PrefetchState::Resolving {
            for_serial: self.track_serial,
            ctx,
            next_idx,
            orig_url,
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

    fn adopt_prefetched_track(&mut self, ctx: NextCtx, next_idx: usize, orig_url: String) {
        let (new_idx, title) = match ctx {
            NextCtx::Queue => {
                if next_idx >= self.queue.len() {
                    return;
                }
                (next_idx, self.queue[next_idx].title.clone())
            }
            NextCtx::Sc => {
                let Some(sc) = self.sc_results.get(next_idx).cloned() else {
                    return;
                };
                if sc.is_playlist {
                    return;
                }
                let qidx = self.queue.len();
                self.queue.push(Track::from_sc(sc));
                self.sc_cursor = next_idx;
                (qidx, self.queue[qidx].title.clone())
            }
        };
        self.current_idx = Some(new_idx);
        self.queue_cursor = new_idx;
        self.track_serial = self.track_serial.wrapping_add(1);
        self.consecutive_errors = 0;
        if self.fx_preset != AudioFxPreset::Off {
            let prof = Self::resolve_fx_profile_for_track(self.current_track());
            if prof != self.fx_profile {
                if let Ok(Some(graph)) = dsp::build_lavfi_graph(self.fx_preset, prof) {
                    self.mpv.set_lavfi_af(Some(&graph));
                    self.fx_profile = prof;
                }
            }
        }
        self.mpv.remove_playlist_index(0);
        self.prefetch = PrefetchState::Idle;
        self.prefetch_fallback = Some((self.track_serial, orig_url, Instant::now()));
        self.set_toast(format!("♪ {title}"), 2.6);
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
        if self.tab == Tab::SoundCloud && !self.sc_results.is_empty() {
            let len = self.sc_results.len();
            if auto && self.repeat == RepeatMode::One {
                if let Some(cur) = self.current_idx {
                    self.play_index(cur);
                } else if let Some(idx) = self.playable_sc_indices().first().copied() {
                    self.play_sc_index(idx);
                }
                return;
            }
            let cur = self.current_sc_index();
            if self.shuffle && len > 1 {
                let base = cur.unwrap_or(self.sc_cursor);
                let playable = self.playable_sc_indices();
                if playable.len() > 1 {
                    let mut nxt = self.rand_idx(playable.len());
                    if playable[nxt] == base {
                        nxt = (nxt + 1) % playable.len();
                    }
                    self.play_sc_index(playable[nxt]);
                    return;
                } else if let Some(&only) = playable.first() {
                    self.play_sc_index(only);
                    return;
                }
            }
            let base = cur.unwrap_or(self.sc_cursor);
            let nxt = (base + 1..len).find(|&i| !self.sc_results[i].is_playlist);
            if let Some(i) = nxt {
                self.play_sc_index(i);
            } else if let Some(&first) = self.playable_sc_indices().first() {
                if auto && self.repeat != RepeatMode::All {
                    self.cancel_prefetch();
                    self.prefetch_fallback = None;
                    self.mpv.stop();
                    self.set_toast("■ SoundCloud list finished", 2.8);
                } else {
                    self.play_sc_index(first);
                }
            } else {
                self.cancel_prefetch();
                self.prefetch_fallback = None;
                self.mpv.stop();
                self.set_toast("■ SoundCloud list finished", 2.8);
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
        if self.tab == Tab::SoundCloud && !self.sc_results.is_empty() {
            if snap.time > 3.5 && !snap.idle {
                self.mpv.seek(-snap.time);
                return;
            }
            let len = self.sc_results.len();
            let cur = self.current_sc_index().unwrap_or(self.sc_cursor);
            let prev = (1..=len)
                .map(|step| (cur + len - step) % len)
                .find(|&i| !self.sc_results[i].is_playlist);
            if let Some(i) = prev {
                self.play_sc_index(i);
            }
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

    // ---------- Backend / queue actions ----------

    fn tick_backend(&mut self) -> MpvSnapshot {
        self.poll_sc_results();
        self.poll_sc_playlists();
        self.poll_downloads();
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
        if had_error && snap.eof_count > 0 {
            self.cancel_prefetch();
            self.prefetch_fallback = None;
            self.mpv.stop();
            self.set_toast(
                "✗ Playback failed — track unavailable or DRM-protected (n: next)",
                4.2,
            );
            snap.eof_count = 0;
            snap.idle = true;
            snap.paused = true;
            skip_eof = true;
        }
        let ready_auto = !skip_eof
            && matches!(self.prefetch, PrefetchState::Ready { .. })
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

        self.maybe_start_prefetch(&snap);
        snap
    }

    fn toggle_play(&mut self, snap: &MpvSnapshot) {
        if self.queue.is_empty() {
            self.set_toast("[Open] Load files  [/] SoundCloud  [2] Files", 2.8);
        } else if snap.idle {
            self.consecutive_errors = 0;
            let idx = self.current_idx.unwrap_or(0);
            self.play_index(idx);
        } else {
            self.mpv.toggle_pause();
        }
    }

    fn delete_queue_selected(&mut self) {
        if self.tab != Tab::Queue || self.queue.is_empty() {
            return;
        }
        self.cancel_prefetch();
        let rem = self.queue_cursor.min(self.queue.len() - 1);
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

    fn clear_queue(&mut self) {
        if self.tab != Tab::Queue || self.queue.is_empty() {
            return;
        }
        self.cancel_prefetch();
        self.prefetch_fallback = None;
        self.queue.clear();
        self.current_idx = None;
        self.queue_cursor = 0;
        self.mpv.stop();
        self.set_toast("Cleared queue", 1.5);
    }

    fn move_cursor(&mut self, delta: i32) {
        match self.tab {
            Tab::Queue => {
                let len = self.queue.len();
                if len > 0 {
                    self.queue_cursor =
                        ((self.queue_cursor as i32 + delta).rem_euclid(len as i32)) as usize;
                    self.scroll_cursor_into_view = true;
                }
            }
            Tab::Files => {
                let len = self.browse_entries.len();
                if len > 0 {
                    self.browse_cursor =
                        ((self.browse_cursor as i32 + delta).rem_euclid(len as i32)) as usize;
                    self.scroll_cursor_into_view = true;
                }
            }
            Tab::SoundCloud => {
                let len = self.sc_results.len();
                if len > 0 {
                    self.sc_cursor =
                        ((self.sc_cursor as i32 + delta).rem_euclid(len as i32)) as usize;
                    self.scroll_cursor_into_view = true;
                }
            }
        }
    }

    fn queue_file_siblings(&mut self, path: PathBuf) {
        let parent = path
            .parent()
            .map(Path::to_path_buf)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("."));
        let target_canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let mut q = Vec::new();
        let mut start = 0usize;
        let mut found = false;
        for (idx, sp) in scan_audio_dir(&parent).into_iter().enumerate() {
            let sp_canon = fs::canonicalize(&sp).unwrap_or_else(|_| sp.clone());
            if sp == path || sp_canon == target_canon {
                start = idx;
                found = true;
            }
            q.push(Track::from_path(sp));
        }
        if !found {
            start = q.len();
            q.push(Track::from_path(path));
        }
        self.browse_dir = parent;
        self.refresh_browser();
        self.cancel_prefetch();
        self.prefetch_fallback = None;
        self.queue = q;
        self.queue_cursor = start;
        self.current_idx = None;
        self.consecutive_errors = 0;
        self.tab = Tab::Queue;
        self.play_index(start.min(self.queue.len().saturating_sub(1)));
    }

    fn queue_directory(&mut self, dir: PathBuf) {
        let found = scan_audio_dir(&dir);
        if found.is_empty() {
            self.set_toast(format!("No audio files in {}", dir.display()), 2.8);
            return;
        }
        let n = found.len();
        self.browse_dir = dir;
        self.refresh_browser();
        self.cancel_prefetch();
        self.prefetch_fallback = None;
        self.queue = found.into_iter().map(Track::from_path).collect();
        self.queue_cursor = 0;
        self.current_idx = None;
        self.consecutive_errors = 0;
        self.tab = Tab::Queue;
        self.play_index(0);
        self.set_toast(format!("▶ Playing {n} track(s)"), 2.4);
    }

    fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if paths.len() == 1 {
            let p = paths[0].clone();
            if p.is_dir() {
                self.queue_directory(p);
                return;
            }
            if is_audio_file(&p) {
                self.queue_file_siblings(p);
                return;
            }
            self.set_toast(format!("✗ Not an audio file: {}", p.display()), 3.0);
            return;
        }
        let mut collected = Vec::new();
        for p in &paths {
            if p.is_dir() {
                let found = scan_audio_dir(p);
                if found.is_empty() {
                    self.set_toast(format!("No audio files in {}", p.display()), 2.8);
                } else {
                    collected.extend(found);
                }
            } else if is_audio_file(p) {
                collected.push(p.clone());
            }
        }
        if collected.is_empty() {
            return;
        }
        if let Some(parent) = collected[0].parent() {
            self.browse_dir = parent.to_path_buf();
            self.refresh_browser();
        }
        self.cancel_prefetch();
        self.prefetch_fallback = None;
        let n = collected.len();
        self.queue = collected.into_iter().map(Track::from_path).collect();
        self.queue_cursor = 0;
        self.current_idx = None;
        self.consecutive_errors = 0;
        self.tab = Tab::Queue;
        self.play_index(0);
        self.set_toast(format!("▶ Queued {n} dropped track(s)"), 2.4);
    }

    fn files_up(&mut self) {
        if let Some(parent) = self.browse_dir.parent().map(Path::to_path_buf) {
            if parent != self.browse_dir {
                let prev = self.browse_dir.clone();
                self.browse_dir = parent;
                self.refresh_browser();
                if let Some(pos) = self.browse_entries.iter().position(|e| e.path == prev) {
                    self.browse_cursor = pos;
                    self.scroll_cursor_into_view = true;
                }
            }
        }
    }

    fn activate_selected(&mut self) {
        match self.tab {
            Tab::Queue => {
                if !self.queue.is_empty() {
                    self.consecutive_errors = 0;
                    self.play_index(self.queue_cursor);
                }
            }
            Tab::Files => {
                if let Some(ent) = self.browse_entries.get(self.browse_cursor).cloned() {
                    if ent.is_dir {
                        self.browse_dir = ent.path;
                        self.browse_cursor = 0;
                        self.refresh_browser();
                    } else {
                        self.queue_file_siblings(ent.path);
                    }
                }
            }
            Tab::SoundCloud => {
                if !self.sc_results.is_empty() {
                    let idx = self.sc_cursor.min(self.sc_results.len() - 1);
                    let chosen = self.sc_results[idx].clone();
                    if chosen.is_playlist {
                        self.request_playlist_load(chosen, true);
                    } else {
                        self.play_sc_index(idx);
                    }
                } else {
                    self.sc_focus_requested = true;
                }
            }
        }
    }

    fn add_selected(&mut self, all: bool) {
        match self.tab {
            Tab::Queue => {}
            Tab::Files => {
                if let Some(ent) = self.browse_entries.get(self.browse_cursor).cloned() {
                    if ent.is_dir && !ent.is_parent {
                        let found = scan_audio_dir(&ent.path);
                        if found.is_empty() {
                            self.set_toast("No audio files in folder", 2.0);
                        } else {
                            let was_empty = self.queue.is_empty();
                            let cnt = found.len();
                            self.cancel_prefetch();
                            self.queue.extend(found.into_iter().map(Track::from_path));
                            self.set_toast(format!("+ Queued {cnt} track(s)"), 2.0);
                            if was_empty {
                                self.play_index(0);
                            }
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
            }
            Tab::SoundCloud => {
                if all {
                    let tracks: Vec<ScTrack> = self
                        .sc_results
                        .iter()
                        .filter(|s| !s.is_playlist)
                        .cloned()
                        .collect();
                    if tracks.is_empty() {
                        self.set_toast(
                            "No single tracks here — Enter/a on a playlist to load",
                            2.8,
                        );
                    } else {
                        let was_empty = self.queue.is_empty();
                        let cnt = tracks.len();
                        self.cancel_prefetch();
                        for sc in tracks {
                            self.queue.push(Track::from_sc(sc));
                        }
                        self.set_toast(format!("+ Queued all {cnt} track(s)"), 2.4);
                        if was_empty {
                            self.play_index(0);
                        }
                    }
                } else if let Some(chosen) = self.sc_results.get(self.sc_cursor).cloned() {
                    if chosen.is_playlist {
                        self.request_playlist_load(chosen, false);
                    } else {
                        let was_empty = self.queue.is_empty();
                        let title = chosen.title.clone();
                        self.cancel_prefetch();
                        self.queue.push(Track::from_sc(chosen));
                        self.set_toast(format!("+ Queued {title}"), 2.0);
                        if was_empty {
                            self.play_index(0);
                        }
                    }
                }
            }
        }
    }

    // ---------- Input ----------

    fn handle_input(&mut self, ctx: &egui::Context, snap: &MpvSnapshot) {
        let sc_input_id = egui::Id::new("sc_query_input");
        let typing = ctx.memory(|m| m.has_focus(sc_input_id));
        let mut keys: Vec<(egui::Key, egui::Modifiers)> = Vec::new();
        let mut texts: Vec<String> = Vec::new();
        ctx.input(|i| {
            for ev in &i.events {
                match ev {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => keys.push((*key, *modifiers)),
                    egui::Event::Text(t) if !typing => texts.push(t.clone()),
                    _ => {}
                }
            }
        });

        if typing {
            for (key, mods) in keys {
                if (key == egui::Key::C || key == egui::Key::Q) && (mods.ctrl || mods.command) {
                    self.running = false;
                }
                if key == egui::Key::Escape {
                    ctx.memory_mut(|m| {
                        m.surrender_focus(sc_input_id);
                    });
                }
            }
            return;
        }

        for (key, _mods) in keys {
            match key {
                egui::Key::Space => self.toggle_play(snap),
                egui::Key::Tab => {
                    self.tab = match self.tab {
                        Tab::Queue => Tab::Files,
                        Tab::Files => Tab::SoundCloud,
                        Tab::SoundCloud => Tab::Queue,
                    };
                }
                egui::Key::Enter => self.activate_selected(),
                egui::Key::ArrowUp => self.move_cursor(-1),
                egui::Key::ArrowDown => self.move_cursor(1),
                egui::Key::ArrowLeft => match self.tab {
                    Tab::Files => self.files_up(),
                    _ if !snap.idle => self.mpv.seek(-5.0),
                    _ => {}
                },
                egui::Key::ArrowRight => match self.tab {
                    Tab::Files => self.activate_selected(),
                    _ if !snap.idle => self.mpv.seek(5.0),
                    _ => {}
                },
                egui::Key::Delete => self.delete_queue_selected(),
                egui::Key::Backspace => {
                    if self.tab == Tab::Files {
                        self.files_up();
                    }
                }
                _ => {}
            }
        }

        for text in texts {
            let Some(ch0) = text.chars().next() else {
                continue;
            };
            if ch0 == ' ' || ch0.is_control() {
                continue;
            }
            let ch = persian_layout_to_ascii(ch0).unwrap_or(ch0);
            match ch {
                'q' | 'Q' => self.running = false,
                'n' | 'N' | '>' | ']' => {
                    self.consecutive_errors = 0;
                    self.next_track(false);
                }
                'p' | 'P' | '<' | '[' => {
                    self.consecutive_errors = 0;
                    self.prev_track(snap);
                }
                '1' => self.tab = Tab::Queue,
                '2' => self.tab = Tab::Files,
                '3' => self.tab = Tab::SoundCloud,
                '/' => {
                    self.tab = Tab::SoundCloud;
                    self.sc_query.clear();
                    self.sc_focus_requested = true;
                }
                'a' => self.add_selected(false),
                'A' => self.add_selected(true),
                'd' | 'D' => self.delete_queue_selected(),
                'c' | 'C' => self.clear_queue(),
                'w' | 'W' => self.trigger_download_selected(),
                'e' | 'E' => self.cycle_fx_preset(),
                'v' | 'V' => {
                    self.show_vis = !self.show_vis;
                    self.visual.set_cover_expanded(!self.show_vis);
                    self.set_toast(
                        format!("◌ Visualizer: {}", if self.show_vis { "ON" } else { "OFF" }),
                        1.8,
                    );
                }
                't' | 'T' => {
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
                'r' | 'R' => {
                    self.cancel_prefetch();
                    self.repeat = self.repeat.next();
                    self.set_toast(format!("↻ Repeat: {}", self.repeat.label()), 1.8);
                }
                's' | 'S' => {
                    self.cancel_prefetch();
                    self.shuffle = !self.shuffle;
                    self.set_toast(
                        format!("⇄ Shuffle: {}", if self.shuffle { "ON" } else { "OFF" }),
                        1.8,
                    );
                }
                '+' | '=' => self.mpv.set_volume(snap.volume + 5.0),
                '-' | '_' => self.mpv.set_volume(snap.volume - 5.0),
                'm' | 'M' => self.mpv.toggle_mute(),
                ',' => {
                    if !snap.idle {
                        self.mpv.seek(-5.0);
                    }
                }
                '.' => {
                    if !snap.idle {
                        self.mpv.seek(5.0);
                    }
                }
                'j' | 'J' => self.move_cursor(1),
                'k' | 'K' => self.move_cursor(-1),
                'h' | 'H' => {
                    if self.tab == Tab::Files {
                        self.files_up();
                    }
                }
                'l' | 'L' => {
                    if self.tab != Tab::Queue {
                        self.activate_selected();
                    }
                }
                _ => {}
            }
        }
    }

    // ---------- Animation / cover / texture ----------

    fn update_animation(&mut self, dt: f32, playing: bool) {
        let dt = dt.clamp(0.0, 0.1);
        self.clock += dt;
        if !self.show_vis {
            return;
        }
        let af = self.audio.snapshot();

        let target_bass = if playing && af.active {
            af.bass
        } else if playing {
            0.22 + 0.14 * (self.clock * 1.4).sin()
        } else {
            0.0
        };
        let b_rate = if target_bass > self.bass_smooth {
            10.0
        } else {
            3.8
        };
        self.bass_smooth += (target_bass - self.bass_smooth) * (dt * b_rate).min(1.0);

        let mid_avg = af.bands[8..32].iter().sum::<f32>() / 24.0;
        let high_avg = af.bands[32..].iter().sum::<f32>() / (af.bands.len() - 32) as f32;

        let target_mid = if playing && af.active {
            (mid_avg * 1.65).clamp(0.0, 1.0)
        } else if playing {
            0.16 + 0.10 * (self.clock * 1.7).sin()
        } else {
            0.0
        };
        let m_rate = if target_mid > self.mid_smooth {
            11.0
        } else {
            4.0
        };
        self.mid_smooth += (target_mid - self.mid_smooth) * (dt * m_rate).min(1.0);

        let target_high = if playing && af.active {
            (high_avg * 2.25).clamp(0.0, 1.0)
        } else if playing {
            0.12 + 0.08 * (self.clock * 2.1).sin()
        } else {
            0.0
        };
        let h_rate = if target_high > self.high_smooth {
            13.0
        } else {
            4.6
        };
        self.high_smooth += (target_high - self.high_smooth) * (dt * h_rate).min(1.0);
    }

    fn sync_cover_art(&mut self, ctx: &egui::Context) {
        let track_info = self
            .current_track()
            .map(|tr| (tr.target(), tr.is_url(), tr.thumbnail.clone()));
        if let Some((key, is_url, hint)) = track_info {
            match self.covers.get_or_fetch(&key, is_url, hint.as_deref()) {
                CoverLookup::Found(cover) => {
                    if self.applied_cover_key.as_deref() != Some(key.as_str()) {
                        self.visual
                            .set_cover(&cover.rgba, cover.width, cover.height);
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [cover.width, cover.height],
                            &cover.rgba,
                        );
                        match &mut self.cover_tex {
                            Some(tex) => {
                                tex.set(image, egui::TextureOptions::LINEAR);
                            }
                            None => {
                                self.cover_tex = Some(ctx.load_texture(
                                    "cover",
                                    image,
                                    egui::TextureOptions::LINEAR,
                                ));
                            }
                        }
                        self.applied_cover_key = Some(key);
                    }
                }
                CoverLookup::Missing => {
                    if self.applied_cover_key.take().is_some() {
                        self.visual.clear_cover();
                        self.cover_tex = None;
                    }
                }
                CoverLookup::Pending => {}
            }
            self.prefetch_upcoming_covers();
        } else {
            self.covers.poll();
            if self.applied_cover_key.take().is_some() {
                self.visual.clear_cover();
                self.cover_tex = None;
            }
        }
    }

    fn prefetch_upcoming_covers(&mut self) {
        match self.active_next_ctx() {
            NextCtx::Sc => {
                let start = self
                    .current_sc_index()
                    .map(|i| i + 1)
                    .unwrap_or(self.sc_cursor);
                let mut count = 0usize;
                for sc in self.sc_results.iter().skip(start) {
                    if sc.is_playlist {
                        continue;
                    }
                    self.covers.prefetch(&sc.url, true, sc.thumbnail.as_deref());
                    count += 1;
                    if count >= 2 {
                        break;
                    }
                }
            }
            NextCtx::Queue => {
                let start = self.current_idx.map(|i| i + 1).unwrap_or(0);
                for tr in self.queue.iter().skip(start).take(2) {
                    self.covers
                        .prefetch(&tr.target(), tr.is_url(), tr.thumbnail.as_deref());
                }
            }
        }
    }

    fn update_visual_texture(&mut self, ctx: &egui::Context, snap: &MpvSnapshot, playing: bool) {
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
        let state = AudioVisualState {
            time: self.clock,
            is_playing: playing,
            bass: self.bass_smooth.clamp(0.0, 1.0),
            mid: self.mid_smooth.clamp(0.0, 1.0),
            high: self.high_smooth.clamp(0.0, 1.0),
            volume: (snap.volume / 100.0).clamp(0.0, 1.0) as f32,
            progress,
        };
        let width = self.visual.width;
        let height = self.visual.height;
        let image = {
            let buf = if self.show_vis {
                self.visual.render(&state)
            } else {
                self.visual.render_static()
            };
            egui::ColorImage::from_rgba_unmultiplied([width, height], buf)
        };
        match &mut self.visual_tex {
            Some(tex) => tex.set(image, egui::TextureOptions::LINEAR),
            None => {
                self.visual_tex =
                    Some(ctx.load_texture("visual", image, egui::TextureOptions::LINEAR));
            }
        }
    }

    // ---------- UI drawing ----------

    fn left_panel(&mut self, ui: &mut egui::Ui, snap: &MpvSnapshot, playing: bool, theme: Theme) {
        let accent = col(theme.accent);
        egui::Frame::none()
            .fill(col(PANEL_BG))
            .stroke(Stroke::new(1.0_f32, col(BORDER_DIM)))
            .rounding(6.0)
            .inner_margin(egui::Margin::same(10.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                // Match the terminal wide layout: the artwork/visualizer grows
                // with the window while the list panel stays narrow beside it.
                let aspect = W as f32 / H as f32;
                let slot_w = ui.available_width();
                let max_vh = (ui.available_height() - 185.0).max(140.0);
                let vh = (slot_w / aspect).min(max_vh);
                let vw = (vh * aspect).min(slot_w);
                let (slot, _resp) =
                    ui.allocate_exact_size(egui::vec2(slot_w, vh), egui::Sense::hover());
                let rect = egui::Rect::from_center_size(slot.center(), egui::vec2(vw, vh));
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, 4.0, col([10, 10, 14]));
                painter.rect_stroke(rect, 4.0, Stroke::new(1.0_f32, col(BORDER_DIM)));
                let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                if let Some(tex) = &self.visual_tex {
                    painter.image(tex.id(), rect, uv, Color32::WHITE);
                }
                if let Some(tex) = &self.cover_tex {
                    let (cx, cy, cw, ch) = self.visual.cover_rect();
                    let sx = rect.width() / self.visual.width.max(1) as f32;
                    let sy = rect.height() / self.visual.height.max(1) as f32;
                    let cov_rect = egui::Rect::from_min_size(
                        rect.min + egui::vec2(cx as f32 * sx, cy as f32 * sy),
                        egui::vec2(cw as f32 * sx, ch as f32 * sy),
                    );
                    painter.image(tex.id(), cov_rect, uv, Color32::WHITE);
                }
                ui.add_space(8.0);

                // Track title + artist
                if let Some(tr) = self.current_track() {
                    let spinner = if playing {
                        ["◐", "◓", "◑", "◒"][((self.clock * 4.0) as usize) % 4]
                    } else {
                        "●"
                    };
                    ui.label(
                        RichText::new(format!("{spinner} {}", tr.title))
                            .monospace()
                            .size(15.0)
                            .color(col(TEXT_MAIN)),
                    );
                    let sub = match &tr.artist {
                        Some(a) if !a.is_empty() => a.clone(),
                        _ => {
                            if tr.is_url() {
                                "SoundCloud stream".to_string()
                            } else {
                                "Local file".to_string()
                            }
                        }
                    };
                    ui.label(
                        RichText::new(sub)
                            .monospace()
                            .size(12.0)
                            .color(col(TEXT_DIM)),
                    );
                } else {
                    ui.label(
                        RichText::new("♪ Open files or search SoundCloud")
                            .monospace()
                            .size(14.0)
                            .color(col(TEXT_DIM)),
                    );
                    ui.label(
                        RichText::new("Drop audio files or folders here")
                            .monospace()
                            .size(11.0)
                            .color(col(TEXT_DIM)),
                    );
                }
                ui.add_space(4.0);

                // Progress bar (click / drag to seek)
                let dur = if snap.duration > 0.0 {
                    snap.duration
                } else {
                    self.current_track().and_then(|t| t.duration).unwrap_or(0.0)
                };
                let (bar_rect, bar_resp) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 18.0),
                    egui::Sense::click_and_drag(),
                );
                let p = ui.painter_at(bar_rect);
                let y = bar_rect.center().y;
                let x0 = bar_rect.left() + 4.0;
                let x1 = bar_rect.right() - 4.0;
                let ratio = if dur > 0.0 {
                    (snap.time / dur).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                p.line_segment(
                    [egui::pos2(x0, y), egui::pos2(x1, y)],
                    Stroke::new(3.0_f32, col(BORDER_DIM)),
                );
                let fx = x0 + (x1 - x0) * ratio;
                p.line_segment(
                    [egui::pos2(x0, y), egui::pos2(fx, y)],
                    Stroke::new(3.0_f32, accent),
                );
                p.circle_filled(egui::pos2(fx, y), 4.0, col(TEXT_MAIN));
                if (bar_resp.clicked() || bar_resp.dragged()) && dur > 0.0 && !snap.idle {
                    if let Some(pos) = bar_resp.interact_pointer_pos() {
                        let r = ((pos.x - x0) / (x1 - x0).max(1.0)).clamp(0.0, 1.0) as f64;
                        let target = r * dur;
                        self.mpv.seek(target - snap.time);
                    }
                }
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(fmt_time(Some(snap.time)))
                            .monospace()
                            .size(12.0)
                            .color(col(TEXT_DIM)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let tot = fmt_time(if dur > 0.0 { Some(dur) } else { None });
                        ui.label(
                            RichText::new(tot)
                                .monospace()
                                .size(12.0)
                                .color(col(TEXT_DIM)),
                        );
                    });
                });
                ui.add_space(4.0);

                // Compact controls
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                    if flat_button(ui, "◀◀", col(TEXT_MAIN), false, accent, col(BORDER_DIM))
                        .clicked()
                    {
                        self.consecutive_errors = 0;
                        self.prev_track(snap);
                    }
                    let play_lbl = if playing { "▮▮" } else { "▶" };
                    if flat_button(ui, play_lbl, accent, playing, accent, col(BORDER_DIM)).clicked()
                    {
                        self.toggle_play(snap);
                    }
                    if flat_button(ui, "▶▶", col(TEXT_MAIN), false, accent, col(BORDER_DIM))
                        .clicked()
                    {
                        self.consecutive_errors = 0;
                        self.next_track(false);
                    }
                    let fx_lbl = if self.fx_preset == AudioFxPreset::Off {
                        "FX OFF".to_string()
                    } else {
                        format!(
                            "FX {}·{}",
                            self.fx_preset.label(),
                            self.fx_profile.short_tag()
                        )
                    };
                    let fx_active = self.fx_preset != AudioFxPreset::Off;
                    if flat_button(
                        ui,
                        &fx_lbl,
                        if fx_active { accent } else { col(TEXT_DIM) },
                        fx_active,
                        accent,
                        col(BORDER_DIM),
                    )
                    .clicked()
                    {
                        self.cycle_fx_preset();
                    }
                    let rep_lbl = format!("↻ {}", self.repeat.label());
                    let rep_active = self.repeat != RepeatMode::Off;
                    if flat_button(
                        ui,
                        &rep_lbl,
                        if rep_active { accent } else { col(TEXT_DIM) },
                        rep_active,
                        accent,
                        col(BORDER_DIM),
                    )
                    .clicked()
                    {
                        self.cancel_prefetch();
                        self.repeat = self.repeat.next();
                        self.set_toast(format!("↻ Repeat: {}", self.repeat.label()), 1.8);
                    }
                    let shuf_lbl = format!("⇄ {}", if self.shuffle { "ON" } else { "OFF" });
                    if flat_button(
                        ui,
                        &shuf_lbl,
                        if self.shuffle { accent } else { col(TEXT_DIM) },
                        self.shuffle,
                        accent,
                        col(BORDER_DIM),
                    )
                    .clicked()
                    {
                        self.cancel_prefetch();
                        self.shuffle = !self.shuffle;
                        self.set_toast(
                            format!("⇄ Shuffle: {}", if self.shuffle { "ON" } else { "OFF" }),
                            1.8,
                        );
                    }
                    let vis_lbl = if self.show_vis { "◉ VIS" } else { "◌ VIS" };
                    if flat_button(
                        ui,
                        vis_lbl,
                        if self.show_vis {
                            col(TEXT_MAIN)
                        } else {
                            col(TEXT_DIM)
                        },
                        self.show_vis,
                        accent,
                        col(BORDER_DIM),
                    )
                    .clicked()
                    {
                        self.show_vis = !self.show_vis;
                        self.visual.set_cover_expanded(!self.show_vis);
                        self.set_toast(
                            format!("◌ Visualizer: {}", if self.show_vis { "ON" } else { "OFF" }),
                            1.8,
                        );
                    }
                    let th_lbl = format!(
                        "◉ {}",
                        self.theme_override
                            .map(|i| THEMES[i].name)
                            .unwrap_or("AUTO")
                    );
                    if flat_button(ui, &th_lbl, accent, true, accent, col(BORDER_DIM)).clicked() {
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
                });
                ui.add_space(4.0);

                // Volume
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("VOL")
                            .monospace()
                            .size(11.0)
                            .color(col(TEXT_DIM)),
                    );
                    let mut vol = snap.volume as f32;
                    let slider = ui.add_sized(
                        [ui.available_width() - 62.0, 18.0],
                        egui::Slider::new(&mut vol, 0.0..=130.0).show_value(false),
                    );
                    if slider.changed() {
                        self.mpv.set_volume(vol as f64);
                    }
                    let vol_txt = if snap.muted {
                        "MUTE".to_string()
                    } else {
                        format!("{}%", snap.volume.round() as i32)
                    };
                    ui.label(
                        RichText::new(vol_txt)
                            .monospace()
                            .size(11.0)
                            .color(if snap.muted {
                                col([232, 92, 92])
                            } else {
                                col(TEXT_MAIN)
                            }),
                    );
                });
            });
    }

    fn right_panel(&mut self, ui: &mut egui::Ui, snap: &MpvSnapshot, playing: bool, theme: Theme) {
        let accent = col(theme.accent);
        egui::Frame::none()
            .fill(col(PANEL_BG))
            .stroke(Stroke::new(1.0_f32, col(BORDER_DIM)))
            .rounding(6.0)
            .inner_margin(egui::Margin::same(10.0))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(ui.available_height());
                let auto_scroll = self.scroll_cursor_into_view;
                self.scroll_cursor_into_view = false;

                ui.horizontal(|ui| {
                    let q_lbl = format!(" 1:Q ({}) ", self.queue.len());
                    if tab_button(ui, &q_lbl, self.tab == Tab::Queue, accent, col(BORDER_DIM))
                        .clicked()
                    {
                        self.tab = Tab::Queue;
                    }
                    if tab_button(
                        ui,
                        " 2:FILES ",
                        self.tab == Tab::Files,
                        accent,
                        col(BORDER_DIM),
                    )
                    .clicked()
                    {
                        self.tab = Tab::Files;
                    }
                    if tab_button(
                        ui,
                        " 3:SC ",
                        self.tab == Tab::SoundCloud,
                        accent,
                        col(BORDER_DIM),
                    )
                    .clicked()
                    {
                        self.tab = Tab::SoundCloud;
                    }
                });
                ui.add_space(4.0);

                match self.tab {
                    Tab::Queue => {
                        ui.label(
                            RichText::new(" Up Next  •  Enter:Play  w:Save  d:Del")
                                .monospace()
                                .size(11.0)
                                .color(col(TEXT_DIM)),
                        );
                    }
                    Tab::Files => {
                        ui.horizontal(|ui| {
                            let home = dirs_home();
                            let mut s = self.browse_dir.to_string_lossy().into_owned();
                            if !home.is_empty() && s.starts_with(&home) {
                                s = format!("~{}", &s[home.len()..]);
                            }
                            if s.chars().count() > 34 {
                                s = format!(
                                    "…{}",
                                    s.chars().skip(s.chars().count() - 33).collect::<String>()
                                );
                            }
                            ui.label(RichText::new(s).monospace().size(11.0).color(col(TEXT_DIM)));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if flat_button(
                                        ui,
                                        "Open Dir",
                                        col(TEXT_MAIN),
                                        false,
                                        accent,
                                        col(BORDER_DIM),
                                    )
                                    .clicked()
                                    {
                                        if let Some(dir) = rfd::FileDialog::new()
                                            .set_directory(&self.browse_dir)
                                            .pick_folder()
                                        {
                                            self.browse_dir = dir;
                                            self.browse_cursor = 0;
                                            self.refresh_browser();
                                        }
                                    }
                                    if flat_button(
                                        ui,
                                        "Open File",
                                        col(TEXT_MAIN),
                                        false,
                                        accent,
                                        col(BORDER_DIM),
                                    )
                                    .clicked()
                                    {
                                        if let Some(path) = rfd::FileDialog::new()
                                            .set_directory(&self.browse_dir)
                                            .add_filter("Audio", AUDIO_EXTS)
                                            .pick_file()
                                        {
                                            self.queue_file_siblings(path);
                                        }
                                    }
                                },
                            );
                        });
                    }
                    Tab::SoundCloud => {
                        ui.horizontal(|ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.sc_query)
                                    .id(egui::Id::new("sc_query_input"))
                                    .hint_text("Search or paste SoundCloud URL...")
                                    .desired_width((ui.available_width() - 72.0).max(80.0))
                                    .font(FontId::monospace(13.0))
                                    .text_color(col(TEXT_MAIN)),
                            );
                            if self.sc_focus_requested {
                                resp.request_focus();
                                self.sc_focus_requested = false;
                            }
                            if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                let q = self.sc_query.clone();
                                ui.memory_mut(|m| m.surrender_focus(resp.id));
                                self.trigger_sc_search(q);
                            }
                            if flat_button(ui, "Search", accent, true, accent, col(BORDER_DIM))
                                .clicked()
                            {
                                let q = self.sc_query.clone();
                                ui.memory_mut(|m| m.surrender_focus(resp.id));
                                self.trigger_sc_search(q);
                            }
                        });
                    }
                }
                ui.add_space(2.0);
                ui.separator();

                let list_h = (ui.available_height() - 26.0).max(80.0);
                egui::ScrollArea::vertical()
                    .id_salt(("list", self.tab as u8))
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.tab {
                        Tab::Queue => {
                            if self.queue.is_empty() {
                                ui.add_space(24.0);
                                for msg in [
                                    "",
                                    "Queue is empty",
                                    "",
                                    "Drop audio files/folders here",
                                    "[2] Browse ~/Music  •  [/] SoundCloud",
                                ] {
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            RichText::new(msg)
                                                .monospace()
                                                .size(12.0)
                                                .color(col(TEXT_DIM)),
                                        );
                                    });
                                }
                            } else {
                                let mut clicked = None;
                                for idx in 0..self.queue.len() {
                                    let tr = &self.queue[idx];
                                    let is_cur = self.current_idx == Some(idx);
                                    let is_sel = idx == self.queue_cursor;
                                    let badge = if tr.is_url() { "SC " } else { "" };
                                    let marker = if is_cur {
                                        if playing {
                                            "♪ ".to_string()
                                        } else {
                                            "● ".to_string()
                                        }
                                    } else {
                                        format!("{:2}.", idx + 1)
                                    };
                                    let lbl = format!(" {marker} {badge}{}", tr.display_name());
                                    let fg = if is_cur {
                                        accent
                                    } else if is_sel {
                                        col(TEXT_MAIN)
                                    } else {
                                        col([184, 184, 198])
                                    };
                                    let bg = if is_sel {
                                        col(ROW_SEL_BG)
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    let resp = paint_row(ui, &lbl, fg, bg, is_sel && auto_scroll);
                                    if resp.clicked() {
                                        clicked = Some(idx);
                                    }
                                }
                                if let Some(idx) = clicked {
                                    self.queue_cursor = idx;
                                    self.consecutive_errors = 0;
                                    self.play_index(idx);
                                }
                            }
                        }
                        Tab::Files => {
                            if self.browse_entries.is_empty() {
                                ui.add_space(24.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        RichText::new("(empty directory)")
                                            .monospace()
                                            .size(12.0)
                                            .color(col(TEXT_DIM)),
                                    );
                                });
                            } else {
                                let mut clicked = None;
                                for idx in 0..self.browse_entries.len() {
                                    let ent = &self.browse_entries[idx];
                                    let is_sel = idx == self.browse_cursor;
                                    let (pfx, colr) = if ent.is_parent {
                                        (" ↰ ", [160, 160, 174])
                                    } else if ent.is_dir {
                                        (" ▸ ", [116, 182, 232])
                                    } else {
                                        (" ♪ ", [196, 224, 186])
                                    };
                                    let fg = if is_sel { col(TEXT_MAIN) } else { col(colr) };
                                    let bg = if is_sel {
                                        col(ROW_SEL_BG)
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    let lbl = format!("{pfx}{}", ent.label);
                                    let resp = paint_row(ui, &lbl, fg, bg, is_sel && auto_scroll);
                                    if resp.clicked() {
                                        clicked = Some(idx);
                                    }
                                }
                                if let Some(idx) = clicked {
                                    self.browse_cursor = idx;
                                    if let Some(ent) = self.browse_entries.get(idx).cloned() {
                                        if ent.is_dir {
                                            self.browse_dir = ent.path;
                                            self.browse_cursor = 0;
                                            self.refresh_browser();
                                        } else {
                                            self.queue_file_siblings(ent.path);
                                        }
                                    }
                                }
                            }
                        }
                        Tab::SoundCloud => {
                            if self.sc_loading {
                                ui.add_space(24.0);
                                let spin = ["◐", "◓", "◑", "◒"][((self.clock * 4.0) as usize) % 4];
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "{spin} Fetching from SoundCloud..."
                                        ))
                                        .monospace()
                                        .size(12.0)
                                        .color(accent),
                                    );
                                });
                            } else if self.sc_results.is_empty() {
                                ui.add_space(24.0);
                                let msgs: Vec<String> = if let Some(err) = &self.sc_error {
                                    vec![
                                        String::new(),
                                        err.clone(),
                                        String::new(),
                                        "Press [/] to try again".to_string(),
                                    ]
                                } else {
                                    vec![
                                        String::new(),
                                        "SoundCloud (yt-dlp + mpv)".to_string(),
                                        String::new(),
                                        "[/] Search or paste track/set URL".to_string(),
                                        "Enter:Play/Load  a:Add  A:All  w:Save".to_string(),
                                    ]
                                };
                                for m in msgs {
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            RichText::new(m)
                                                .monospace()
                                                .size(12.0)
                                                .color(col(TEXT_DIM)),
                                        );
                                    });
                                }
                            } else {
                                let mut clicked = None;
                                for idx in 0..self.sc_results.len() {
                                    let sc = &self.sc_results[idx];
                                    let is_sel = idx == self.sc_cursor;
                                    let current_url =
                                        self.current_track().and_then(|tr| match &tr.source {
                                            TrackSource::Url(u) => Some(u.as_str()),
                                            _ => None,
                                        });
                                    let is_cur = current_url == Some(sc.url.as_str());
                                    let text = if sc.is_playlist {
                                        let badge = match sc.track_count {
                                            Some(n) if n > 0 => format!("[PL·{n}]"),
                                            _ => "[PL]".to_string(),
                                        };
                                        format!(" {badge} {} — {}", sc.artist, sc.title)
                                    } else {
                                        let dur = sc
                                            .duration
                                            .map(|d| fmt_time(Some(d)))
                                            .unwrap_or_default();
                                        format!(" ♪ {} — {}   {dur}", sc.artist, sc.title)
                                    };
                                    let fg = if is_cur {
                                        accent
                                    } else if is_sel {
                                        col(TEXT_MAIN)
                                    } else {
                                        col([194, 194, 208])
                                    };
                                    let bg = if is_sel {
                                        col(ROW_SEL_BG)
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    let resp = paint_row(ui, &text, fg, bg, is_sel && auto_scroll);
                                    if resp.clicked() {
                                        clicked = Some(idx);
                                    }
                                }
                                if let Some(idx) = clicked {
                                    self.sc_cursor = idx;
                                    let chosen = self.sc_results[idx].clone();
                                    if chosen.is_playlist {
                                        self.request_playlist_load(chosen, true);
                                    } else {
                                        self.play_sc_index(idx);
                                    }
                                }
                            }
                        }
                    });

                let foot = match self.tab {
                    Tab::Queue => " Tab:Switch  w:Save  t:Theme  +/-:Vol",
                    Tab::Files => " Enter:Play  a:Queue  h:Up  Open:Native",
                    Tab::SoundCloud => " /:Search/URL  Enter:Play/Load  a:Add  w:Save",
                };
                ui.label(
                    RichText::new(foot)
                        .monospace()
                        .size(11.0)
                        .color(col(TEXT_DIM)),
                );
                let _ = snap;
            });
    }
}

fn dirs_home() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default()
}

impl eframe::App for SaintVinylApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.running {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;

        // Keep keyboard focus only on the SoundCloud text box; buttons must not
        // swallow Space/Enter shortcuts after tabbing or clicking.
        let sc_input_id = egui::Id::new("sc_query_input");
        ctx.memory_mut(|m| {
            if let Some(focused) = m.focused() {
                if focused != sc_input_id {
                    m.surrender_focus(focused);
                }
            }
        });

        let snap = self.tick_backend();

        // Native drag & drop
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            self.handle_dropped_paths(dropped);
        }

        self.handle_input(ctx, &snap);

        let playing = !snap.idle && !snap.paused && self.current_track().is_some();
        self.update_animation(dt, playing);
        self.sync_cover_art(ctx);
        self.update_visual_texture(ctx, &snap, playing);

        let theme = self.active_theme();
        ctx.style_mut(|s| {
            s.visuals.selection.stroke = Stroke::new(1.0_f32, col(theme.accent));
            s.visuals.selection.bg_fill = with_alpha(col(theme.accent), 80);
        });

        // Bottom status / toast + key guide
        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::none()
                    .fill(col(PANEL_BG))
                    .stroke(Stroke::new(1.0_f32, col(BORDER_DIM)))
                    .inner_margin(egui::Margin::symmetric(12.0, 6.0)),
            )
            .show(ctx, |ui| {
                let now = Instant::now();
                let toast = self
                    .toast
                    .as_ref()
                    .filter(|(_, until)| now < *until)
                    .map(|(m, _)| m.clone());
                let (msg, msg_col) = if let Some(m) = toast {
                    (m, col(theme.accent))
                } else if let Some(tr) = self.current_track() {
                    (tr.display_name(), col(TEXT_MAIN))
                } else if snap.idle {
                    ("■ IDLE".to_string(), col(TEXT_DIM))
                } else if playing {
                    ("▶ PLAY".to_string(), col([96, 232, 152]))
                } else {
                    ("▍▍ PAUSE".to_string(), col([246, 186, 86]))
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(msg)
                            .monospace()
                            .size(13.0)
                            .color(msg_col),
                    );
                });
                let help = "[Space]Play [n/p]Skip [1/2/3]Tabs [/]SC [a/A]Add [d/c]Del/Clear [w]Save [e]FX [v]Vis [t]Theme [r]Rep [s]Shuf [q]Quit";
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(help)
                            .monospace()
                            .size(11.0)
                            .color(col(TEXT_DIM)),
                    );
                });
            });

        // Main content: left cover/visualizer/controls + right tabs
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(col(APP_BG))
                    .inner_margin(egui::Margin::same(12.0)),
            )
            .show(ctx, |ui| {
                let avail = ui.available_size();
                let wide = avail.x >= 760.0;
                if wide {
                    let right_w = (avail.x * 0.33).clamp(300.0, 430.0);
                    let left_w = (avail.x - right_w - 12.0).max(280.0);
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(left_w, avail.y),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                self.left_panel(ui, &snap, playing, theme);
                            },
                        );
                        ui.add_space(12.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(right_w, avail.y),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                self.right_panel(ui, &snap, playing, theme);
                            },
                        );
                    });
                } else {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        self.left_panel(ui, &snap, playing, theme);
                        ui.add_space(8.0);
                        self.right_panel(ui, &snap, playing, theme);
                    });
                }
            });

        let repaint_ms = if playing {
            16
        } else if self.show_vis {
            60
        } else {
            150
        };
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));
    }
}

fn main() -> eframe::Result {
    let mut cookies: Option<String> = None;
    let mut sc_limit: usize = 15;
    let mut auto_play = false;
    let mut load_all = false;
    let mut targets: Vec<String> = Vec::new();
    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-V" | "--version" => {
                println!("saintvinyl {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-h" | "--help" => {
                println!(
                    "SaintVinyl {} — desktop music player (mpv + SoundCloud + FFT visualizer)\n\nUSAGE:\n  saintvinyl [file|dir|sc-url]...\n\nOPTIONS:\n  --cookies <browser>\n  --limit <1..30>\n  --play\n  -V, --version\n  -h, --help",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            "--cookies" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cookies = Some(v.clone());
                }
            }
            "--limit" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    sc_limit = v.parse::<usize>().unwrap_or(15).clamp(1, 30);
                }
            }
            "--play" => auto_play = true,
            "--all" => load_all = true,
            other => targets.push(other.to_string()),
        }
        i += 1;
    }

    let mpv = match MpvBackend::new(cookies.as_deref()) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("saintvinyl: {e}");
            std::process::exit(1);
        }
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([980.0, 620.0])
            .with_min_inner_size([720.0, 480.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "SaintVinyl",
        options,
        Box::new(move |cc| {
            let mut app = SaintVinylApp::new(cc, mpv, cookies, sc_limit);
            app.sc_auto_play = auto_play;
            app.sc_load_all_to_queue = load_all;
            let mut any_path = false;
            for t in targets {
                if is_soundcloud_url(&t) {
                    app.tab = Tab::SoundCloud;
                    app.sc_query = t.clone();
                    app.trigger_sc_search(t);
                    any_path = true;
                    break;
                }
                let p = expand_tilde(&t);
                if p.is_dir() {
                    app.queue_directory(p);
                    any_path = true;
                } else if is_audio_file(&p) {
                    app.queue_file_siblings(p);
                    any_path = true;
                }
            }
            if !any_path {
                app.set_toast(
                    "[Space]Play  [/]SoundCloud  [2]Files  Drop files/folders",
                    5.0,
                );
            }
            Ok(Box::new(app))
        }),
    )
}
