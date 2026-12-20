use crate::catalog::{CatalogItem, Provider};
use crate::soundcloud::ScTrack;
use crate::tools;
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

pub const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "ogg", "opus", "wav", "m4a", "aac", "wma", "webm",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RepeatMode {
    Off,
    All,
    One,
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::All => "ALL",
            Self::One => "ONE",
        }
    }
}

/// Source context for the next prefetched remote track.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NextCtx {
    Queue,
    Sc,
    Spotify,
}

pub enum PrefetchState {
    Idle,
    Resolving {
        for_serial: u64,
        ctx: NextCtx,
        next_idx: usize,
        orig_url: String,
        source: TrackSource,
        rx: Receiver<Option<String>>,
    },
    Ready {
        for_serial: u64,
        ctx: NextCtx,
        next_idx: usize,
        orig_url: String,
    },
    Attempted {
        for_serial: u64,
        ctx: NextCtx,
        next_idx: usize,
        orig_url: String,
    },
}

#[derive(Clone, Debug)]
pub enum TrackSource {
    Local(PathBuf),
    Url(String),
    /// Spotify track matched on demand through yt-dlp.
    MatchedStream {
        query: String,
        origin_url: String,
    },
}

#[derive(Clone, Debug)]
pub struct Track {
    pub title: String,
    pub artist: Option<String>,
    pub source: TrackSource,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
}

impl Track {
    pub fn from_path(path: PathBuf) -> Self {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown")
            .replace('_', " ")
            .trim()
            .to_string();
        let title = if stem.is_empty() {
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Unknown")
                .to_string()
        } else {
            stem
        };
        Self {
            title,
            artist: None,
            source: TrackSource::Local(path),
            duration: None,
            thumbnail: None,
        }
    }

    pub fn from_sc(sc: ScTrack) -> Self {
        Self {
            title: sc.title,
            artist: Some(sc.artist),
            source: TrackSource::Url(sc.url),
            duration: sc.duration,
            thumbnail: sc.thumbnail,
        }
    }

    pub fn from_catalog(item: CatalogItem) -> Self {
        let artist = if item.subtitle.trim().is_empty() {
            None
        } else {
            Some(item.subtitle.clone())
        };
        let source = match item.provider {
            Provider::SoundCloud => TrackSource::Url(item.url.clone()),
            Provider::Spotify => {
                let query = item.match_query.clone().unwrap_or_else(|| {
                    format!("{} - {} audio", item.subtitle.trim(), item.title.trim())
                });
                TrackSource::MatchedStream {
                    query,
                    origin_url: item.url.clone(),
                }
            }
        };
        let title = item.title;
        Self {
            title,
            artist,
            source,
            duration: item.duration,
            thumbnail: item.thumbnail,
        }
    }

    pub fn target(&self) -> String {
        match &self.source {
            TrackSource::Local(p) => p.to_string_lossy().into_owned(),
            TrackSource::Url(u) => u.clone(),
            TrackSource::MatchedStream { query, .. } => {
                format!("ytdl://ytsearch1:{}", query.trim())
            }
        }
    }

    pub fn identity_key(&self) -> String {
        match &self.source {
            TrackSource::Local(p) => p.to_string_lossy().into_owned(),
            TrackSource::Url(u) => u.clone(),
            TrackSource::MatchedStream { origin_url, .. } => origin_url.clone(),
        }
    }

    pub fn is_url(&self) -> bool {
        matches!(self.source, TrackSource::Url(_))
    }

    pub fn is_streamable_remote(&self) -> bool {
        matches!(
            self.source,
            TrackSource::Url(_) | TrackSource::MatchedStream { .. }
        )
    }

    pub fn provider_tag(&self) -> Option<&'static str> {
        match &self.source {
            TrackSource::Url(u) if u.contains("spotify.com") => Some("SP"),
            TrackSource::Url(_) => Some("SC"),
            TrackSource::MatchedStream { .. } => Some("SP"),
            TrackSource::Local(_) => None,
        }
    }

    pub fn display_name(&self) -> String {
        match &self.artist {
            Some(a) if !a.is_empty() => format!("{} — {}", a, self.title),
            _ => self.title.clone(),
        }
    }
}

#[derive(Clone)]
pub struct DirEntry {
    pub label: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_parent: bool,
}

#[derive(Eq, PartialEq)]
enum NatPart {
    Num(u64),
    Text(String),
}

fn natural_parts(s: &str) -> Vec<NatPart> {
    let lower = s.to_lowercase();
    let mut parts = Vec::new();
    let mut buf = String::new();
    let mut in_num = false;
    for ch in lower.chars() {
        let d = ch.is_ascii_digit();
        if !buf.is_empty() && d != in_num {
            if in_num {
                parts.push(NatPart::Num(buf.parse().unwrap_or(u64::MAX)));
            } else {
                parts.push(NatPart::Text(std::mem::take(&mut buf)));
            }
            buf.clear();
        }
        in_num = d;
        buf.push(ch);
    }
    if !buf.is_empty() {
        if in_num {
            parts.push(NatPart::Num(buf.parse().unwrap_or(u64::MAX)));
        } else {
            parts.push(NatPart::Text(buf));
        }
    }
    parts
}

pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let pa = natural_parts(a);
    let pb = natural_parts(b);
    for (x, y) in pa.iter().zip(pb.iter()) {
        let ord = match (x, y) {
            (NatPart::Num(n1), NatPart::Num(n2)) => n1.cmp(n2),
            (NatPart::Text(t1), NatPart::Text(t2)) => t1.cmp(t2),
            (NatPart::Num(_), NatPart::Text(_)) => Ordering::Less,
            (NatPart::Text(_), NatPart::Num(_)) => Ordering::Greater,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    pa.len().cmp(&pb.len())
}

pub fn is_audio_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn scan_audio_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| is_audio_file(p))
        .collect();
    files.sort_by(|a, b| {
        let an = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let bn = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natural_cmp(an, bn)
    });
    files
}

pub fn music_home_dir() -> PathBuf {
    tools::music_dir()
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

pub fn fmt_time(sec: Option<f64>) -> String {
    let Some(s) = sec else {
        return "00:00".to_string();
    };
    if !s.is_finite() || s < 0.0 {
        return "00:00".to_string();
    }
    let total = s as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let ss = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{ss:02}")
    } else {
        format!("{m:02}:{ss:02}")
    }
}

/// Map Persian keyboard layout characters (ISIRI 9147 / XKB ir(pes) & ir(winkeys))
/// to their equivalent English keys.
pub fn persian_layout_to_ascii(c: char) -> Option<char> {
    let mapped = match c {
        'ض' => 'q',
        'ص' => 'w',
        'ث' => 'e',
        'ق' => 'r',
        'ف' => 't',
        'غ' => 'y',
        'ع' => 'u',
        'ه' | 'ۀ' => 'i',
        'خ' => 'o',
        'ح' => 'p',
        'ج' => '[',
        'چ' => ']',
        'ش' => 'a',
        'س' => 's',
        'ی' | 'ي' | 'ى' => 'd',
        'ب' => 'f',
        'ل' => 'g',
        'ا' | 'آ' | 'أ' | 'إ' => 'h',
        'ت' | 'ة' => 'j',
        'ن' => 'k',
        'م' => 'l',
        'ک' | 'ك' => ';',
        'گ' => '\'',
        'ظ' => 'z',
        'ط' => 'x',
        'ز' => 'c',
        'ر' => 'v',
        'ذ' => 'b',
        'د' => 'n',
        'پ' => 'm',
        'و' => ',',
        '۱' | '١' => '1',
        '۲' | '٢' => '2',
        '۳' | '٣' => '3',
        '۴' | '٤' => '4',
        '۵' | '٥' => '5',
        '۶' | '٦' => '6',
        '۷' | '٧' => '7',
        '۸' | '٨' => '8',
        '۹' | '٩' => '9',
        '۰' | '٠' => '0',
        '،' | '٬' => ',',
        '؛' => ';',
        '؟' => '?',
        '٫' => '.',
        _ => return None,
    };
    Some(mapped)
}
