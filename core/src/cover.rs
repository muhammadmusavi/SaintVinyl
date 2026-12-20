use image::imageops::FilterType;
use image::ImageReader;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;

pub const MAX_COVER_SIZE: u32 = 1024;
const CACHE_LIMIT: usize = 16;
const MAX_INFLIGHT: usize = 6;

pub struct CoverData {
    pub rgba: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

pub enum CoverLookup {
    Found(Arc<CoverData>),
    Missing,
    Pending,
}

pub struct CoverManager {
    cache: HashMap<String, Option<Arc<CoverData>>>,
    order: VecDeque<String>,
    pending: HashSet<String>,
    rx: Option<Receiver<(String, Option<Arc<CoverData>>)>>,
    tx: Sender<(String, Option<Arc<CoverData>>)>,
}

impl CoverManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            cache: HashMap::new(),
            order: VecDeque::new(),
            pending: HashSet::new(),
            rx: Some(rx),
            tx,
        }
    }

    /// Returns cached cover art if ready; otherwise starts a background fetch.
    pub fn get_or_fetch(
        &mut self,
        track_key: &str,
        is_url: bool,
        thumb_hint: Option<&str>,
    ) -> CoverLookup {
        self.poll();

        if let Some(entry) = self.cache.get(track_key).cloned() {
            self.touch(track_key);
            return match entry {
                Some(cover) => CoverLookup::Found(cover),
                None => CoverLookup::Missing,
            };
        }
        if self.pending.contains(track_key) {
            return CoverLookup::Pending;
        }
        self.start_fetch(track_key, is_url, thumb_hint);
        CoverLookup::Pending
    }

    /// Starts loading a cover in the background without waiting for it.
    pub fn prefetch(&mut self, track_key: &str, is_url: bool, thumb_hint: Option<&str>) {
        self.poll();
        if self.cache.contains_key(track_key) || self.pending.contains(track_key) {
            return;
        }
        if self.pending.len() >= MAX_INFLIGHT {
            return;
        }
        self.start_fetch(track_key, is_url, thumb_hint);
    }

    fn start_fetch(&mut self, track_key: &str, is_url: bool, thumb_hint: Option<&str>) {
        let key_own = track_key.to_string();
        let hint_own = thumb_hint.map(|s| s.to_string());
        let tx = self.tx.clone();
        self.pending.insert(key_own.clone());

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
    }

    pub fn poll(&mut self) {
        let Some(rx) = self.rx.take() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok((key, data)) => {
                    self.pending.remove(&key);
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

    fn touch(&mut self, key: &str) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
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
        } else {
            self.touch(&key);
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
    let track_url = track_url.strip_prefix("ytdl://").unwrap_or(track_url);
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

fn folder_cover(path: &Path) -> Option<Arc<CoverData>> {
    let parent = path.parent()?;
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
    None
}

fn ffmpeg_cover(path: &Path) -> Option<Arc<CoverData>> {
    let out = crate::tools::tool_command("ffmpeg")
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
        .ok()?;
    if out.status.success() && !out.stdout.is_empty() {
        decode_square_cover(&out.stdout)
    } else {
        None
    }
}

fn fetch_local_cover(path: &Path) -> Option<Arc<CoverData>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let fast_path = matches!(ext.as_str(), "mp3" | "flac" | "m4a" | "mp4" | "m4b" | "m4p");

    if fast_path {
        let embedded = match ext.as_str() {
            "mp3" => read_mp3_cover(path),
            "flac" => read_flac_cover(path),
            _ => read_mp4_cover(path),
        };
        if let Some(bytes) = embedded {
            if let Some(px) = decode_square_cover(&bytes) {
                return Some(px);
            }
        }
        if let Some(px) = folder_cover(path) {
            return Some(px);
        }
        return None;
    }

    if let Some(px) = ffmpeg_cover(path) {
        return Some(px);
    }
    folder_cover(path)
}

fn synchsafe(b: &[u8]) -> usize {
    ((b[0] as usize & 0x7f) << 21)
        | ((b[1] as usize & 0x7f) << 14)
        | ((b[2] as usize & 0x7f) << 7)
        | (b[3] as usize & 0x7f)
}

fn be_u32(b: &[u8]) -> usize {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize
}

fn skip_description(payload: &[u8], start: usize, encoding: u8) -> Option<usize> {
    if encoding == 1 || encoding == 2 {
        let mut i = start;
        while i + 1 < payload.len() {
            if payload[i] == 0 && payload[i + 1] == 0 {
                return Some(i + 2);
            }
            i += 2;
        }
        None
    } else {
        let mut i = start;
        while i < payload.len() {
            if payload[i] == 0 {
                return Some(i + 1);
            }
            i += 1;
        }
        None
    }
}

fn parse_id3v2_cover(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 10 || &data[0..3] != b"ID3" {
        return None;
    }
    let ver = data[3];
    let flags = data[5];
    if flags & 0x80 != 0 {
        return None;
    }
    let tag_size = synchsafe(&data[6..10]);
    let end = (10 + tag_size).min(data.len());
    let mut pos = 10usize;
    if flags & 0x40 != 0 {
        if ver == 4 {
            let esize = synchsafe(data.get(pos..pos + 4)?);
            pos += esize.max(6);
        } else {
            let esize = be_u32(data.get(pos..pos + 4)?);
            pos += esize + 4;
        }
    }

    let header_len = if ver == 2 { 6 } else { 10 };
    while pos + header_len <= end {
        let id = &data[pos..pos + 4];
        if id.iter().all(|&b| b == 0) {
            break;
        }
        let (frame_id, size, payload_start) = if ver == 2 {
            let id = &data[pos..pos + 3];
            let size = ((data[pos + 3] as usize) << 16)
                | ((data[pos + 4] as usize) << 8)
                | data[pos + 5] as usize;
            (id, size, pos + 6)
        } else {
            let size = if ver == 4 {
                synchsafe(&data[pos + 4..pos + 8])
            } else {
                be_u32(&data[pos + 4..pos + 8])
            };
            (&data[pos..pos + 4], size, pos + 10)
        };
        if size == 0 || payload_start + size > end {
            break;
        }
        let payload = &data[payload_start..payload_start + size];
        if ver == 2 && frame_id == b"PIC" {
            if payload.len() < 5 {
                return None;
            }
            let enc = payload[0];
            let start = skip_description(payload, 5, enc)?;
            return payload.get(start..).map(|s| s.to_vec());
        } else if (ver == 3 || ver == 4) && frame_id == b"APIC" {
            if payload.len() < 4 {
                return None;
            }
            let enc = payload[0];
            let mime_end = payload[1..].iter().position(|&b| b == 0)? + 1;
            let mime = &payload[1..mime_end];
            if mime.is_empty() {
                return None;
            }
            let after_mime = mime_end + 1;
            if after_mime >= payload.len() {
                return None;
            }
            let start = skip_description(payload, after_mime + 1, enc)?;
            return payload.get(start..).map(|s| s.to_vec());
        }
        pos = payload_start + size;
    }
    None
}

fn read_mp3_cover(path: &Path) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 10];
    file.read_exact(&mut header).ok()?;
    if &header[0..3] != b"ID3" {
        return None;
    }
    let tag_size = synchsafe(&header[6..10]);
    if tag_size == 0 || tag_size > 64 * 1024 * 1024 {
        return None;
    }
    let mut data = Vec::with_capacity(10 + tag_size);
    data.extend_from_slice(&header);
    data.resize(10 + tag_size, 0);
    file.read_exact(&mut data[10..]).ok()?;
    parse_id3v2_cover(&data)
}

fn parse_flac_picture(block: &[u8]) -> Option<Vec<u8>> {
    if block.len() < 32 {
        return None;
    }
    let mut p = 4usize;
    let mime_len = be_u32(block.get(p..p + 4)?);
    p = p.checked_add(4 + mime_len)?;
    let desc_len = be_u32(block.get(p..p + 4)?);
    p = p.checked_add(4 + desc_len)?;
    p = p.checked_add(16)?;
    let data_len = be_u32(block.get(p..p + 4)?);
    p = p.checked_add(4)?;
    block.get(p..p.checked_add(data_len)?).map(|s| s.to_vec())
}

fn read_flac_cover(path: &Path) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).ok()?;
    if &magic != b"fLaC" {
        return None;
    }
    loop {
        let mut hdr = [0u8; 4];
        file.read_exact(&mut hdr).ok()?;
        let last = hdr[0] & 0x80 != 0;
        let block_type = hdr[0] & 0x7f;
        let len = ((hdr[1] as usize) << 16) | ((hdr[2] as usize) << 8) | hdr[3] as usize;
        if block_type == 6 {
            if len < 32 || len > 64 * 1024 * 1024 {
                return None;
            }
            let mut block = vec![0u8; len];
            file.read_exact(&mut block).ok()?;
            return parse_flac_picture(&block);
        }
        file.seek(SeekFrom::Current(len as i64)).ok()?;
        if last {
            return None;
        }
    }
}

fn mp4_walk(data: &[u8], start: usize, end: usize) -> Option<Vec<u8>> {
    let mut pos = start;
    while pos + 8 <= end {
        let size = be_u32(&data[pos..pos + 4]);
        let typ = &data[pos + 4..pos + 8];
        let (body, next) = if size == 1 {
            if pos + 16 > end {
                break;
            }
            let hi = be_u32(&data[pos + 8..pos + 12]) as u64;
            let lo = be_u32(&data[pos + 12..pos + 16]) as u64;
            let total = ((hi << 32) | lo) as usize;
            if total < 16 {
                break;
            }
            (pos + 16, (pos + total).min(end))
        } else if size == 0 {
            (pos + 8, end)
        } else {
            if size < 8 {
                break;
            }
            (pos + 8, (pos + size).min(end))
        };
        if body > next {
            break;
        }
        if typ == b"covr" {
            let mut c = body;
            while c + 8 <= next {
                let cs = be_u32(&data[c..c + 4]);
                let ctyp = &data[c + 4..c + 8];
                if cs < 8 {
                    break;
                }
                let cend = (c + cs).min(next);
                if ctyp == b"data" && c + 16 <= cend {
                    return Some(data[c + 16..cend].to_vec());
                }
                c = cend;
            }
            return None;
        }
        if typ == b"meta" {
            if let Some(found) = mp4_walk(data, body + 4, next) {
                return Some(found);
            }
        } else if typ == b"moov" || typ == b"udta" || typ == b"ilst" {
            if let Some(found) = mp4_walk(data, body, next) {
                return Some(found);
            }
        }
        if next <= pos {
            break;
        }
        pos = next;
    }
    None
}

fn read_mp4_cover(path: &Path) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut pos = 0u64;
    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr).ok()?;
        let raw_size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let typ = &hdr[4..8];
        let (header_len, size) = if raw_size == 1 {
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext).ok()?;
            let total = u64::from_be_bytes(ext);
            (16u64, total)
        } else if raw_size == 0 {
            (8u64, file_len - pos)
        } else {
            (8u64, raw_size)
        };
        if size < header_len || pos + size > file_len {
            break;
        }
        if typ == b"moov" {
            let body_len = (size - header_len) as usize;
            if body_len > 128 * 1024 * 1024 {
                return None;
            }
            let mut body = vec![0u8; body_len];
            file.read_exact(&mut body).ok()?;
            return mp4_walk(&body, 0, body.len());
        }
        pos += size;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_id3v2_apic() {
        let cover = b"\xff\xd8\xff\xd9test-jpeg-payload";
        let mut frame = Vec::new();
        frame.extend_from_slice(b"APIC");
        frame.extend_from_slice(&(1u32 + 11 + 1 + 1 + cover.len() as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.push(0);
        frame.extend_from_slice(b"image/jpeg\0");
        frame.push(3);
        frame.push(0);
        frame.extend_from_slice(cover);
        let mut data = Vec::new();
        data.extend_from_slice(b"ID3\x03\x00\x00");
        data.extend_from_slice(&[0, 0, 0, frame.len() as u8]);
        data.extend_from_slice(&frame);
        assert_eq!(parse_id3v2_cover(&data), Some(cover.to_vec()));
    }

    #[test]
    fn parses_flac_picture() {
        let cover = b"flac-cover-bytes";
        let mut block = Vec::new();
        block.extend_from_slice(&3u32.to_be_bytes());
        block.extend_from_slice(&9u32.to_be_bytes());
        block.extend_from_slice(b"image/png");
        block.extend_from_slice(&0u32.to_be_bytes());
        block.extend_from_slice(&[0u8; 16]);
        block.extend_from_slice(&(cover.len() as u32).to_be_bytes());
        block.extend_from_slice(cover);
        assert_eq!(parse_flac_picture(&block), Some(cover.to_vec()));
    }

    #[test]
    fn parses_mp4_covr() {
        let cover = b"mp4-cover-bytes";
        let mut data_box = Vec::new();
        data_box.extend_from_slice(&((16 + cover.len()) as u32).to_be_bytes());
        data_box.extend_from_slice(b"data");
        data_box.extend_from_slice(&[0, 0, 0, 13]);
        data_box.extend_from_slice(&[0, 0, 0, 0]);
        data_box.extend_from_slice(cover);

        let mut covr = Vec::new();
        covr.extend_from_slice(&((8 + data_box.len()) as u32).to_be_bytes());
        covr.extend_from_slice(b"covr");
        covr.extend_from_slice(&data_box);

        let mut ilst = Vec::new();
        ilst.extend_from_slice(&((8 + covr.len()) as u32).to_be_bytes());
        ilst.extend_from_slice(b"ilst");
        ilst.extend_from_slice(&covr);

        let mut meta = Vec::new();
        meta.extend_from_slice(&((12 + ilst.len()) as u32).to_be_bytes());
        meta.extend_from_slice(b"meta");
        meta.extend_from_slice(&[0, 0, 0, 0]);
        meta.extend_from_slice(&ilst);

        let mut udta = Vec::new();
        udta.extend_from_slice(&((8 + meta.len()) as u32).to_be_bytes());
        udta.extend_from_slice(b"udta");
        udta.extend_from_slice(&meta);

        let mut moov = Vec::new();
        moov.extend_from_slice(&((8 + udta.len()) as u32).to_be_bytes());
        moov.extend_from_slice(b"moov");
        moov.extend_from_slice(&udta);

        assert_eq!(mp4_walk(&moov, 0, moov.len()), Some(cover.to_vec()));
    }
}
