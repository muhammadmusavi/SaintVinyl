use image::imageops::FilterType;
use image::ImageReader;
use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;

pub const MAX_COVER_SIZE: u32 = 1024;
const CACHE_LIMIT: usize = 8;

pub struct CoverData {
    pub rgba: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

pub struct CoverManager {
    cache: HashMap<String, Option<Arc<CoverData>>>,
    order: VecDeque<String>,
    inflight_key: Option<String>,
    rx: Option<Receiver<(String, Option<Arc<CoverData>>)>>,
    tx: Sender<(String, Option<Arc<CoverData>>)>,
}

impl CoverManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            cache: HashMap::new(),
            order: VecDeque::new(),
            inflight_key: None,
            rx: Some(rx),
            tx,
        }
    }

    /// Returns cached cover art if ready; otherwise spawns a background fetch.
    pub fn get_or_fetch(
        &mut self,
        track_key: &str,
        is_url: bool,
        thumb_hint: Option<&str>,
    ) -> Option<Arc<CoverData>> {
        self.poll();

        if let Some(entry) = self.cache.get(track_key) {
            return entry.clone();
        }
        if self.inflight_key.as_deref() == Some(track_key) {
            return None;
        }

        let key_own = track_key.to_string();
        let hint_own = thumb_hint.map(|s| s.to_string());
        let tx = self.tx.clone();
        self.inflight_key = Some(key_own.clone());

        thread::spawn(move || {
            let decoded = load_disk_cover(&key_own).or_else(|| {
                let fetched = if is_url {
                    fetch_url_cover(&key_own, hint_own.as_deref())
                } else {
                    fetch_local_cover(Path::new(&key_own))
                };
                if let Some(ref data) = fetched {
                    save_disk_cover(&key_own, data);
                }
                fetched
            });
            let _ = tx.send((key_own, decoded));
        });

        None
    }

    pub fn poll(&mut self) {
        let Some(rx) = self.rx.take() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok((key, data)) => {
                    if self.inflight_key.as_deref() == Some(key.as_str()) {
                        self.inflight_key = None;
                    }
                    self.insert_cache(key, data);
                }
                Err(TryRecvError::Empty) => {
                    self.rx = Some(rx);
                    break;
                }
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn insert_cache(&mut self, key: String, data: Option<Arc<CoverData>>) {
        if !self.cache.contains_key(&key) {
            self.order.push_back(key.clone());
            while self.order.len() > CACHE_LIMIT {
                if let Some(old) = self.order.pop_front() {
                    self.cache.remove(&old);
                }
            }
        }
        self.cache.insert(key, data);
    }
}

fn cover_cache_path(key: &str) -> std::path::PathBuf {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in key.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    crate::tools::cache_dir()
        .join("covers")
        .join(format!("{hash:016x}.rgba"))
}

fn load_disk_cover(key: &str) -> Option<Arc<CoverData>> {
    let bytes = std::fs::read(cover_cache_path(key)).ok()?;
    if bytes.len() < 8 {
        return None;
    }
    let width = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
    let height = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let rgba = &bytes[8..];
    if width == 0 || height == 0 || rgba.len() != width * height * 4 {
        return None;
    }
    Some(Arc::new(CoverData {
        rgba: rgba.to_vec(),
        width,
        height,
    }))
}

fn save_disk_cover(key: &str, data: &CoverData) {
    let path = cover_cache_path(key);
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let mut out = Vec::with_capacity(8 + data.rgba.len());
    out.extend_from_slice(&(data.width as u32).to_le_bytes());
    out.extend_from_slice(&(data.height as u32).to_le_bytes());
    out.extend_from_slice(&data.rgba);
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn decode_square_cover(bytes: &[u8]) -> Option<Arc<CoverData>> {
    if bytes.len() < 128 {
        return None;
    }
    let img = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let (ow, oh) = (img.width(), img.height());
    let side = ow.min(oh);
    if side == 0 {
        return None;
    }
    let cx = (ow - side) / 2;
    let cy = (oh - side) / 2;
    let cropped = img.crop_imm(cx, cy, side, side);
    let final_img = if side > MAX_COVER_SIZE {
        cropped.resize_exact(MAX_COVER_SIZE, MAX_COVER_SIZE, FilterType::Lanczos3)
    } else {
        cropped
    };
    let final_side = final_img.width() as usize;
    let rgba = final_img.to_rgba8().into_raw();
    if rgba.len() != final_side * final_side * 4 {
        return None;
    }
    Some(Arc::new(CoverData {
        rgba,
        width: final_side,
        height: final_side,
    }))
}

fn curl_bytes(url: &str) -> Option<Vec<u8>> {
    let out = crate::tools::tool_command("curl")
        .args(["-fsSL", "--max-time", "8", url])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() && !out.stdout.is_empty() {
        Some(out.stdout)
    } else {
        None
    }
}

fn fetch_url_cover(track_url: &str, hint: Option<&str>) -> Option<Arc<CoverData>> {
    let thumb_url = match hint {
        Some(u) if u.starts_with("http") => u.to_string(),
        _ => {
            let out = crate::tools::tool_command("yt-dlp")
                .args(["--get-thumbnail", "--no-warnings", "--quiet", track_url])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()?
                .trim()
                .to_string()
        }
    };

    // Prefer SoundCloud 500x500 artwork over 100x100 "-large"
    if thumb_url.contains("-large.") {
        let hd = thumb_url.replace("-large.", "-t500x500.");
        if let Some(bytes) = curl_bytes(&hd) {
            if let Some(px) = decode_square_cover(&bytes) {
                return Some(px);
            }
        }
    }
    let bytes = curl_bytes(&thumb_url)?;
    decode_square_cover(&bytes)
}

fn fetch_local_cover(path: &Path) -> Option<Arc<CoverData>> {
    // 1. Embedded cover art via ffmpeg
    if let Ok(out) = crate::tools::tool_command("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-an",
            "-vcodec",
            "png",
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() && !out.stdout.is_empty() {
            if let Some(px) = decode_square_cover(&out.stdout) {
                return Some(px);
            }
        }
    }

    // 2. Folder cover image fallback
    if let Some(parent) = path.parent() {
        for name in [
            "cover.jpg",
            "cover.png",
            "folder.jpg",
            "folder.png",
            "front.jpg",
            "front.png",
            "cover.webp",
        ] {
            let cand = parent.join(name);
            if cand.is_file() {
                if let Ok(bytes) = std::fs::read(&cand) {
                    if let Some(px) = decode_square_cover(&bytes) {
                        return Some(px);
                    }
                }
            }
        }
    }
    None
}
