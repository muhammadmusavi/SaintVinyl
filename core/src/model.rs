use crate::catalog::CatalogItem;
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
    Yt,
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
        let source = TrackSource::Url(item.url.clone());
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
        }
    }

    pub fn identity_key(&self) -> String {
        match &self.source {
            TrackSource::Local(p) => p.to_string_lossy().into_owned(),
            TrackSource::Url(u) => u.clone(),
        }
    }

    pub fn is_url(&self) -> bool {
        matches!(self.source, TrackSource::Url(_))
    }

    pub fn is_streamable_remote(&self) -> bool {
        matches!(self.source, TrackSource::Url(_))
    }

    pub fn provider_tag(&self) -> Option<&'static str> {
        match &self.source {
            TrackSource::Url(u) if crate::youtube::is_youtube_url(u) => Some("YT"),
            TrackSource::Url(u) if crate::soundcloud::is_soundcloud_url(u) => Some("SC"),
            TrackSource::Url(_) => Some("WEB"),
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

fn has_audio_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Inspect the first bytes of a file to recognize common audio containers when
/// the filename has no (or an unrecognized) extension.
fn sniff_audio_header(path: &Path) -> bool {
    use std::io::Read;

    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 16];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    let b = &buf[..n];
    if b.len() < 2 {
        return false;
    }

    // MP3 with ID3 tag or raw MPEG audio frame / AAC ADTS frame.
    if b.len() >= 3 && &b[..3] == b"ID3" {
        return true;
    }
    if b[0] == 0xFF {
        let b1 = b[1];
        // ADTS: 12-bit sync 0xFFF followed by layer bits 00.
        if (b1 & 0xF6) == 0xF0 {
            return true;
        }
        // MPEG audio frame: 11-bit sync 0xFFE, valid version (not reserved),
        // and a valid layer (not reserved).
        let version = (b1 >> 3) & 0x03;
        let layer = (b1 >> 1) & 0x03;
        if (b1 & 0xE0) == 0xE0 && version != 0x01 && layer != 0x00 {
            return true;
        }
    }

    if b.len() < 4 {
        return false;
    }
    // FLAC, Ogg (Vorbis/Opus), EBML (WebM/Matroska).
    if &b[..4] == b"fLaC" || &b[..4] == b"OggS" || &b[..4] == b"\x1a\x45\xdf\xa3" {
        return true;
    }
    // ASF / WMA GUID.
    if n >= 16
        && b[..16]
            == [
                0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0x00, 0xaa, 0x00, 0x62,
                0xce, 0x6c,
            ]
    {
        return true;
    }
    if b.len() < 12 {
        return false;
    }
    // WAV (RIFF/WAVE) and AIFF (FORM/AIFF or AIFC).
    if &b[..4] == b"RIFF" && &b[8..12] == b"WAVE" {
        return true;
    }
    if &b[..4] == b"FORM" && (&b[8..12] == b"AIFF" || &b[8..12] == b"AIFC") {
        return true;
    }
    // ISO Base Media (MP4/M4A): `ftyp` box at offset 4 with an audio brand.
    if &b[4..8] == b"ftyp" {
        let brand = &b[8..12];
        if brand == b"M4A " || brand == b"M4B " || brand == b"F4A " {
            return true;
        }
    }
    false
}

pub fn is_audio_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    has_audio_extension(path) || sniff_audio_header(path)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        dir.push(format!("vinyl-test-{}-{}-{}", std::process::id(), nanos, name));
        dir
    }

    fn write_temp(name: &str, bytes: &[u8]) -> PathBuf {
        let p = temp_path(name);
        fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn detects_extensionless_audio_by_magic_bytes() {
        let cases: &[(&str, &[u8])] = &[
            (
                "m4a",
                b"\x00\x00\x00\x1cftypM4A \x00\x00\x02\x00M4A isomiso2",
            ),
            ("flac", b"fLaC\x00\x00\x00\x22"),
            ("ogg", b"OggS\x01\x00\x00\x00"),
            ("wav", b"RIFF\x24\x00\x00\x00WAVEfmt "),
            ("aiff", b"FORM\x00\x00\x00\x00AIFF"),
            ("mp3-id3", b"ID3\x04\x00\x00"),
            ("mp3-frame", b"\xff\xfb\x90\x00"),
            ("aac-adts", b"\xff\xf1\x50\x80"),
            ("webm", b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81"),
            (
                "wma",
                b"\x30\x26\xb2\x75\x8e\x66\xcf\x11\xa6\xd9\x00\xaa\x00\x62\xce\x6c",
            ),
        ];
        for (name, bytes) in cases {
            let p = write_temp(&format!("file-{name}"), bytes);
            assert!(is_audio_file(&p), "should detect {name}");
            fs::remove_file(p).ok();
        }
    }

    #[test]
    fn rejects_extensionless_non_audio() {
        let cases: &[(&str, &[u8])] = &[
            ("text", b"hello world, not audio"),
            ("png", b"\x89PNG\r\n\x1a\n"),
            ("pdf", b"%PDF-1.7"),
            ("empty", b""),
        ];
        for (name, bytes) in cases {
            let p = write_temp(&format!("file-{name}"), bytes);
            assert!(!is_audio_file(&p), "should reject {name}");
            fs::remove_file(p).ok();
        }
    }

    #[test]
    fn accepts_known_audio_extension() {
        let p = write_temp("song.mp3", b"not actually mp3 bytes");
        assert!(is_audio_file(&p));
        fs::remove_file(p).ok();
    }

    #[test]
    fn scan_includes_extensionless_audio() {
        let dir = temp_path("scan-dir");
        fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("REZ - Faramooshi");
        fs::write(&audio, b"\x00\x00\x00\x1cftypM4A \x00\x00\x02\x00").unwrap();
        let other = dir.join("notes");
        fs::write(&other, b"plain text").unwrap();
        let found = scan_audio_dir(&dir);
        assert!(found.contains(&audio));
        assert!(!found.contains(&other));
        fs::remove_dir_all(&dir).ok();
    }
}
