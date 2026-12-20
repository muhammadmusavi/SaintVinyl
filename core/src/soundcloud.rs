use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::catalog::{CatalogEvent, CatalogItem, CatalogKind, PageCursor, Provider};
use crate::model::TrackSource;

const CURL_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120 Safari/537.36";

#[derive(Clone, Debug)]
pub struct ScTrack {
    pub title: String,
    pub artist: String,
    pub duration: Option<f64>,
    pub url: String,
    pub thumbnail: Option<String>,
    pub is_playlist: bool,
    pub track_count: Option<usize>,
}

pub fn is_soundcloud_url(s: &str) -> bool {
    let t = s.trim().to_ascii_lowercase();
    if t.is_empty() {
        return false;
    }
    let rest = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
        .or_else(|| t.strip_prefix("//"))
        .unwrap_or(&t);
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split('@')
        .next_back()
        .unwrap_or("");
    let host = host.split(':').next().unwrap_or(host);
    host == "soundcloud.com"
        || host.ends_with(".soundcloud.com")
        || host == "sndcdn.com"
        || host.ends_with(".sndcdn.com")
        || host == "soundcloud.app.goo.gl"
}

fn pick_thumbnail(val: &Value) -> Option<String> {
    if let Some(u) = val.get("thumbnail").and_then(Value::as_str) {
        if u.starts_with("http") {
            return Some(u.to_string());
        }
    }
    if let Some(arr) = val.get("thumbnails").and_then(Value::as_array) {
        let mut best_url: Option<String> = None;
        let mut best_w: u64 = 0;
        for item in arr {
            let Some(u) = item.get("url").and_then(Value::as_str) else {
                continue;
            };
            if !u.starts_with("http") {
                continue;
            }
            let w = item.get("width").and_then(Value::as_u64).unwrap_or(1);
            if best_url.is_none() || w >= best_w {
                best_w = w;
                best_url = Some(u.to_string());
            }
        }
        return best_url;
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn prettify_slug(slug: &str) -> String {
    let decoded = percent_decode(slug);
    let mut out = String::with_capacity(decoded.len());
    let mut prev_space = false;
    for ch in decoded.chars() {
        let c = if ch == '-' || ch == '_' { ' ' } else { ch };
        if c.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    let trimmed = out.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn url_path_parts(url: &str) -> Vec<&str> {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    no_query
        .split("://")
        .nth(1)
        .unwrap_or(no_query)
        .split('/')
        .filter(|p| !p.is_empty())
        .skip(1)
        .collect()
}

fn title_from_track_url(url: &str) -> String {
    let parts = url_path_parts(url);
    let slug = parts.last().copied().unwrap_or("");
    if url.contains("api-v2.soundcloud.com") || url.contains("api.soundcloud.com") {
        if !slug.is_empty() {
            return format!("Unavailable track ({})", prettify_slug(slug));
        }
        return "Unavailable track".to_string();
    }
    let title = prettify_slug(slug);
    if title.is_empty() {
        "Untitled".to_string()
    } else {
        title
    }
}

fn artist_from_track_url(url: &str) -> String {
    if url.contains("api-v2.soundcloud.com") || url.contains("api.soundcloud.com") {
        return "SoundCloud".to_string();
    }
    let parts = url_path_parts(url);
    let user = parts.first().copied().unwrap_or("");
    let artist = prettify_slug(user);
    if artist.is_empty() {
        "SoundCloud".to_string()
    } else {
        artist
    }
}

/// دریافت متادیتای واقعی ترک از طریق oEmbed ساندکلاد (برای ورودی‌های flat پلی‌لیست)
fn oembed_track(url: &str) -> Option<(Option<String>, Option<String>, Option<String>)> {
    // oEmbed برای api-v2 جواب نمی‌دهد ولی با api.soundcloud.com/tracks/<id> کار می‌کند
    let normalized = if url.contains("api-v2.soundcloud.com/") {
        url.replace("api-v2.soundcloud.com/", "api.soundcloud.com/")
    } else {
        url.to_string()
    };
    let out = crate::tools::tool_command("curl")
        .args([
            "-sfL",
            "--max-time",
            "8",
            "--get",
            "--data-urlencode",
            "format=json",
            "--data-urlencode",
            &format!("url={normalized}"),
            "https://soundcloud.com/oembed",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val = serde_json::from_slice::<Value>(&out.stdout).ok()?;
    let mut title = val
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let artist = val
        .get("author_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    // در oEmbed ساندکلاد عنوان به شکل "Track Title by Artist" می‌آید
    if let (Some(t), Some(a)) = (&title, &artist) {
        let suffix = format!(" by {a}");
        if let Some(stripped) = t.strip_suffix(&suffix) {
            let s = stripped.trim();
            if !s.is_empty() {
                title = Some(s.to_string());
            }
        }
    }
    let thumb = val
        .get("thumbnail_url")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .map(|s| s.to_string());
    Some((title, artist, thumb))
}

struct ScApiMeta {
    title: Option<String>,
    artist: Option<String>,
    duration: Option<f64>,
    thumbnail: Option<String>,
    permalink: Option<String>,
}

fn curl_stdout(args: &[&str]) -> Option<Vec<u8>> {
    let out = crate::tools::tool_command("curl")
        .args(args)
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

fn extract_script_srcs(html: &str) -> Vec<String> {
    let mut srcs = Vec::new();
    let mut rest = html;
    while let Some(idx) = rest.find("<script") {
        let tag_rest = &rest[idx..];
        let Some(end) = tag_rest.find('>') else {
            break;
        };
        let tag = &tag_rest[..end];
        if let Some(si) = tag.find("src=\"") {
            let after = &tag[si + 5..];
            if let Some(qe) = after.find('"') {
                let src = &after[..qe];
                if src.starts_with("http") {
                    srcs.push(src.to_string());
                } else if src.starts_with("//") {
                    srcs.push(format!("https:{src}"));
                } else if src.starts_with('/') {
                    srcs.push(format!("https://soundcloud.com{src}"));
                }
            }
        }
        rest = &tag_rest[end + 1..];
    }
    srcs
}

fn find_client_id_in_js(js: &str) -> Option<String> {
    let needle = "client_id";
    let mut idx = 0usize;
    while let Some(p) = js[idx..].find(needle) {
        let pos = idx + p;
        let after = &js[pos + needle.len()..];
        let trimmed = after.trim_start();
        if let Some(rest) = trimmed.strip_prefix(':') {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('"') {
                let bytes = rest.as_bytes();
                if bytes.len() > 32
                    && bytes[32] == b'"'
                    && bytes[..32].iter().all(|b| b.is_ascii_alphanumeric())
                {
                    return Some(rest[..32].to_string());
                }
            }
        }
        idx = pos + needle.len();
    }
    None
}

fn extract_api_client_id(html: &str) -> Option<String> {
    let marker = "\"hydratable\":\"apiClient\"";
    let idx = html.find(marker)?;
    let rest = &html[idx + marker.len()..];
    let data_pos = rest.find("\"data\"")?;
    let after = &rest[data_pos..];
    let obj_start = after.find('{')?;
    let obj = &after[obj_start..];
    let bytes = obj.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut end = None;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i + 1);
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    let end = end?;
    let val: Value = serde_json::from_str(&obj[..end]).ok()?;
    let id = val.get("id")?.as_str()?;
    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(id.to_string())
    } else {
        None
    }
}

static SC_CLIENT_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn soundcloud_client_id(refresh: bool) -> Option<String> {
    let lock = SC_CLIENT_ID.get_or_init(|| Mutex::new(None));
    if !refresh {
        if let Ok(guard) = lock.lock() {
            if let Some(cid) = guard.as_ref() {
                return Some(cid.clone());
            }
        }
    }
    let html = curl_stdout(&[
        "-sfL",
        "--max-time",
        "8",
        "-A",
        CURL_UA,
        "https://soundcloud.com/",
    ])?;
    let html = String::from_utf8_lossy(&html);
    if let Some(cid) = extract_api_client_id(&html) {
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(cid.clone());
        }
        return Some(cid);
    }
    let srcs = extract_script_srcs(&html);
    let (tx, rx) = mpsc::channel::<Option<String>>();
    for src in srcs.into_iter().rev() {
        let tx = tx.clone();
        thread::spawn(move || {
            let found =
                curl_stdout(&["-sfL", "--max-time", "6", "-A", CURL_UA, &src]).and_then(|bytes| {
                    let js = String::from_utf8_lossy(&bytes);
                    find_client_id_in_js(&js)
                });
            let _ = tx.send(found);
        });
    }
    drop(tx);
    let deadline = Instant::now() + Duration::from_secs(7);
    let mut cid: Option<String> = None;
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(rem) {
            Ok(Some(c)) => {
                cid = Some(c);
                break;
            }
            Ok(None) => continue,
            Err(_) => break,
        }
    }
    if let Some(c) = &cid {
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(c.clone());
        }
    }
    cid
}

fn normalize_soundcloud_url(url: &str) -> String {
    let t = url.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        t.to_string()
    } else {
        format!("https://{t}")
    }
}

/// ترنسکودینگ‌های قابل پخش مستقیم را به ترتیب اولویت برمی‌گرداند.
/// ترنسکودینگ‌های snipped و رمزنگاری‌شده (DRM) کنار گذاشته می‌شوند؛
/// اولویت: progressive MP3 → HLS Opus → HLS AAC و کیفیت sq بر lq.
fn ordered_stream_transcodings(val: &Value) -> Vec<&Value> {
    let Some(list) = val
        .get("media")
        .and_then(|m| m.get("transcodings"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut ranked: Vec<(u8, u8, usize, &Value)> = Vec::new();
    for (pos, tr) in list.iter().enumerate() {
        if tr.get("snipped").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let Some(fmt) = tr.get("format") else {
            continue;
        };
        let protocol = fmt.get("protocol").and_then(Value::as_str).unwrap_or("");
        let mime = fmt.get("mime_type").and_then(Value::as_str).unwrap_or("");
        if protocol.contains("encrypted") {
            continue;
        }
        let proto_rank = match protocol {
            "progressive" if mime.starts_with("audio/mpeg") => 0u8,
            "progressive" if mime.starts_with("audio/") => 1u8,
            "hls" if mime.starts_with("audio/ogg") => 2u8,
            "hls" if mime.starts_with("audio/mp4") => 3u8,
            _ => continue,
        };
        let quality_rank = match tr.get("quality").and_then(Value::as_str) {
            Some("sq") => 0u8,
            Some("hq") => 1u8,
            _ => 2u8,
        };
        ranked.push((proto_rank, quality_rank, pos, tr));
    }
    ranked.sort_by_key(|(p, q, i, _)| (*p, *q, *i));
    ranked.into_iter().map(|(_, _, _, tr)| tr).collect()
}

fn fetch_direct_stream_url(
    transcoding_url: &str,
    client_id: &str,
    track_auth: Option<&str>,
) -> Option<String> {
    let cid_arg = format!("client_id={client_id}");
    let auth_arg = track_auth
        .filter(|a| !a.is_empty())
        .map(|a| format!("track_authorization={a}"));
    let mut args: Vec<&str> = vec![
        "-sfL",
        "--max-time",
        "10",
        "-A",
        CURL_UA,
        "--get",
        "--data-urlencode",
        &cid_arg,
    ];
    if let Some(arg) = auth_arg.as_deref() {
        args.push("--data-urlencode");
        args.push(arg);
    }
    args.push(transcoding_url);
    let bytes = curl_stdout(&args)?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.get("url")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("http"))
        .map(str::to_string)
}

fn resolve_stream_api_v2_with_cid(url: &str, client_id: &str) -> Option<String> {
    let normalized = normalize_soundcloud_url(url);
    let url_arg = format!("url={normalized}");
    let cid_arg = format!("client_id={client_id}");
    let bytes = curl_stdout(&[
        "-sfL",
        "--max-time",
        "10",
        "-A",
        CURL_UA,
        "--get",
        "--data-urlencode",
        &url_arg,
        "--data-urlencode",
        &cid_arg,
        "https://api-v2.soundcloud.com/resolve",
    ])?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    if val.get("kind").and_then(Value::as_str) != Some("track") {
        return None;
    }
    let track_auth = val.get("track_authorization").and_then(Value::as_str);
    for transcoding in ordered_stream_transcodings(&val).into_iter().take(4) {
        let Some(transcoding_url) = transcoding.get("url").and_then(Value::as_str) else {
            continue;
        };
        if let Some(direct) = fetch_direct_stream_url(transcoding_url, client_id, track_auth) {
            return Some(direct);
        }
    }
    None
}

fn resolve_stream_ytdlp(url: &str, cookies_browser: Option<&str>) -> Option<String> {
    let mut cmd = crate::tools::tool_command("yt-dlp");
    cmd.args([
        "-g",
        "-f",
        "bestaudio/best",
        "--no-playlist",
        "--no-warnings",
        "--quiet",
    ]);
    if let Some(browser) = cookies_browser {
        cmd.args(["--cookies-from-browser", browser]);
    }
    cmd.arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("http"))
        .map(str::to_string)
}

/// استخراج لینک مستقیم CDN برای پخش آنی (ابتدا api-v2، سپس yt-dlp).
pub fn resolve_stream_url(url: &str, cookies_browser: Option<&str>) -> Option<String> {
    if crate::youtube::is_youtube_url(url) {
        return resolve_stream_ytdlp(url, cookies_browser);
    }
    if let Some(cid) = soundcloud_client_id(false) {
        if let Some(direct) = resolve_stream_api_v2_with_cid(url, &cid) {
            return Some(direct);
        }
    }
    if let Some(cid) = soundcloud_client_id(true) {
        if let Some(direct) = resolve_stream_api_v2_with_cid(url, &cid) {
            return Some(direct);
        }
    }
    resolve_stream_ytdlp(url, cookies_browser)
}

pub fn spawn_resolve_stream_url(
    url: String,
    cookies_browser: Option<String>,
) -> mpsc::Receiver<Option<String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = resolve_stream_url(&url, cookies_browser.as_deref());
        let _ = tx.send(res);
    });
    rx
}

/// Resolve a playable direct URL for any supported remote track source.
pub fn resolve_track_stream_url(
    source: &TrackSource,
    cookies_browser: Option<&str>,
) -> Option<String> {
    match source {
        TrackSource::Url(url) => {
            if crate::youtube::is_youtube_url(url) {
                resolve_stream_ytdlp(url, cookies_browser)
            } else {
                resolve_stream_url(url, cookies_browser)
            }
        }
        TrackSource::Local(_) => None,
    }
}

pub fn spawn_resolve_track_stream_url(
    source: TrackSource,
    cookies_browser: Option<String>,
) -> mpsc::Receiver<Option<String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = resolve_track_stream_url(&source, cookies_browser.as_deref());
        let _ = tx.send(res);
    });
    rx
}

fn value_id(v: &Value) -> Option<String> {
    v.get("id").and_then(|x| {
        x.as_str()
            .map(|s| s.to_string())
            .or_else(|| x.as_u64().map(|n| n.to_string()))
    })
}

fn fetch_api_tracks_meta(ids: &[String], client_id: &str) -> Option<HashMap<String, ScApiMeta>> {
    let mut map = HashMap::new();
    for chunk in ids.chunks(50) {
        let url = format!(
            "https://api-v2.soundcloud.com/tracks?ids={}&client_id={}",
            chunk.join(","),
            client_id
        );
        let bytes = curl_stdout(&["-sfL", "--max-time", "10", "-A", CURL_UA, &url])?;
        let arr: Vec<Value> = serde_json::from_slice(&bytes).ok()?;
        for val in arr {
            let Some(id) = value_id(&val) else {
                continue;
            };
            let title = val
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let artist = val
                .get("user")
                .and_then(|u| u.get("username"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let duration = val
                .get("duration")
                .and_then(Value::as_f64)
                .filter(|d| *d > 0.0)
                .map(|d| d / 1000.0);
            let thumb = val
                .get("artwork_url")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http"))
                .or_else(|| {
                    val.get("user")
                        .and_then(|u| u.get("avatar_url"))
                        .and_then(Value::as_str)
                        .filter(|s| s.starts_with("http"))
                })
                .map(|s| {
                    if s.contains("-large.") {
                        s.replace("-large.", "-t500x500.")
                    } else {
                        s.to_string()
                    }
                });
            let permalink = val
                .get("permalink_url")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http"))
                .map(|s| s.to_string());
            map.insert(
                id,
                ScApiMeta {
                    title,
                    artist,
                    duration,
                    thumbnail: thumb,
                    permalink,
                },
            );
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(map)
    }
}

fn fetch_api_search_json(
    endpoint: &str,
    query: &str,
    limit: usize,
    client_id: &str,
) -> Option<Value> {
    let lim = limit.to_string();
    let q_arg = format!("q={query}");
    let l_arg = format!("limit={lim}");
    let cid_arg = format!("client_id={client_id}");
    let bytes = curl_stdout(&[
        "-sfL",
        "--max-time",
        "10",
        "-A",
        CURL_UA,
        "--get",
        "--data-urlencode",
        &q_arg,
        "--data-urlencode",
        &l_arg,
        "--data-urlencode",
        &cid_arg,
        endpoint,
    ])?;
    serde_json::from_slice(&bytes).ok()
}

fn upgrade_artwork_url(url: &str) -> String {
    if url.contains("-large.") {
        url.replace("-large.", "-t500x500.")
    } else {
        url.to_string()
    }
}

fn parse_api_v2_item(val: &Value) -> Option<ScTrack> {
    let kind = val.get("kind").and_then(Value::as_str)?;
    if kind != "track" && kind != "playlist" {
        return None;
    }
    let is_playlist = kind == "playlist";
    let track_count = if is_playlist {
        let tc = val
            .get("track_count")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .or_else(|| val.get("tracks").and_then(Value::as_array).map(|a| a.len()));
        if tc == Some(0) {
            return None;
        }
        tc
    } else {
        None
    };

    let url = val
        .get("permalink_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http"))?
        .to_string();
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())?;
    let artist = val
        .get("user")
        .and_then(|u| u.get("username"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("SoundCloud")
        .to_string();
    let duration = val
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0)
        .map(|d| d / 1000.0);

    let mut thumb = val
        .get("artwork_url")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"));
    if is_playlist && thumb.is_none() {
        thumb = val
            .get("tracks")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|t| t.get("artwork_url"))
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("http"));
    }
    if thumb.is_none() {
        thumb = val
            .get("user")
            .and_then(|u| u.get("avatar_url"))
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("http"));
    }
    let thumbnail = thumb.map(upgrade_artwork_url);

    Some(ScTrack {
        title,
        artist,
        duration,
        url,
        thumbnail,
        is_playlist,
        track_count,
    })
}

fn merge_search_results(
    mixed: Vec<ScTrack>,
    playlists: Vec<ScTrack>,
    limit: usize,
) -> Vec<ScTrack> {
    use std::collections::HashSet;
    let mut out: Vec<ScTrack> = Vec::with_capacity(limit.min(mixed.len() + playlists.len()));
    let mut seen: HashSet<String> = HashSet::new();

    for item in mixed {
        if seen.insert(item.url.clone()) {
            out.push(item);
        }
    }

    let top_pl = out.iter().take(6).filter(|x| x.is_playlist).count();
    let extra_pl: Vec<ScTrack> = playlists
        .into_iter()
        .filter(|p| p.is_playlist && !seen.contains(&p.url))
        .collect();

    if top_pl < 2 && !extra_pl.is_empty() {
        // تزریق ۲ تا ۳ پلی‌لیست برتر در جایگاه‌های ۳ و ۶ تا در هر جست‌وجو فوراً دیده شوند
        let need = (3 - top_pl).min(extra_pl.len());
        let slots = [2usize, 5usize, out.len() + 2];
        for (i, pl) in extra_pl.into_iter().take(need).enumerate() {
            if seen.insert(pl.url.clone()) {
                let pos = slots.get(i).copied().unwrap_or(out.len()).min(out.len());
                out.insert(pos, pl);
            }
        }
    }

    out.truncate(limit);
    out
}

fn search_api_v2_with_cid(query: &str, limit: usize, cid: &str) -> Option<Vec<ScTrack>> {
    let lim = limit.clamp(1, 30);
    let pl_lim = (lim / 3).clamp(4, 8);
    let (mixed_json, pl_json) = thread::scope(|scope| {
        let h_mixed = scope.spawn(|| {
            fetch_api_search_json("https://api-v2.soundcloud.com/search", query, lim, cid)
        });
        let h_pl = scope.spawn(|| {
            fetch_api_search_json(
                "https://api-v2.soundcloud.com/search/playlists",
                query,
                pl_lim,
                cid,
            )
            .or_else(|| {
                fetch_api_search_json(
                    "https://api-v2.soundcloud.com/search/playlists_without_albums",
                    query,
                    pl_lim,
                    cid,
                )
            })
        });
        (h_mixed.join().ok().flatten(), h_pl.join().ok().flatten())
    });

    if mixed_json.is_none() && pl_json.is_none() {
        return None;
    }

    let mixed: Vec<ScTrack> = mixed_json
        .and_then(|v| v.get("collection").and_then(Value::as_array).cloned())
        .map(|arr| arr.iter().filter_map(parse_api_v2_item).collect())
        .unwrap_or_default();
    let playlists: Vec<ScTrack> = pl_json
        .and_then(|v| v.get("collection").and_then(Value::as_array).cloned())
        .map(|arr| arr.iter().filter_map(parse_api_v2_item).collect())
        .unwrap_or_default();

    let merged = merge_search_results(mixed, playlists, lim);
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

fn search_api_v2(query: &str, limit: usize) -> Option<Vec<ScTrack>> {
    if let Some(cid) = soundcloud_client_id(false) {
        if let Some(res) = search_api_v2_with_cid(query, limit, &cid) {
            return Some(res);
        }
    }
    let cid = soundcloud_client_id(true)?;
    search_api_v2_with_cid(query, limit, &cid)
}

fn resolve_playlist_api_v2_with_cid(url: &str, cid: &str) -> Option<Vec<ScTrack>> {
    let cid_arg = format!("client_id={cid}");
    let url_arg = format!("url={url}");
    let bytes = curl_stdout(&[
        "-sfL",
        "--max-time",
        "12",
        "-A",
        CURL_UA,
        "--get",
        "--data-urlencode",
        &url_arg,
        "--data-urlencode",
        &cid_arg,
        "https://api-v2.soundcloud.com/resolve",
    ])?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let kind = val.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind == "track" {
        return parse_api_v2_item(&val).map(|t| vec![t]);
    }
    if kind != "playlist" {
        return None;
    }
    let raw_tracks = val.get("tracks").and_then(Value::as_array)?;
    let mut slots: Vec<Option<ScTrack>> = Vec::with_capacity(raw_tracks.len());
    let mut missing: Vec<(usize, String)> = Vec::new();
    let mut missing_ids: Vec<String> = Vec::new();

    for item in raw_tracks {
        if let Some(track) = parse_api_v2_item(item) {
            slots.push(Some(track));
            continue;
        }
        let idx = slots.len();
        slots.push(None);
        if let Some(id) = value_id(item) {
            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                missing.push((idx, id.clone()));
                missing_ids.push(id);
            }
        }
    }

    if !missing_ids.is_empty() {
        if let Some(meta_map) = fetch_api_tracks_meta(&missing_ids, cid) {
            for (idx, id) in missing {
                let Some(meta) = meta_map.get(&id) else {
                    continue;
                };
                let (Some(title), Some(permalink)) = (&meta.title, &meta.permalink) else {
                    continue;
                };
                slots[idx] = Some(ScTrack {
                    title: title.clone(),
                    artist: meta
                        .artist
                        .clone()
                        .unwrap_or_else(|| "SoundCloud".to_string()),
                    duration: meta.duration,
                    url: permalink.clone(),
                    thumbnail: meta.thumbnail.clone(),
                    is_playlist: false,
                    track_count: None,
                });
            }
        }
    }

    let out: Vec<ScTrack> = slots.into_iter().flatten().collect();
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

pub fn resolve_playlist_api_v2(url: &str) -> Option<Vec<ScTrack>> {
    let normalized = if url.trim().starts_with("http") {
        url.trim().to_string()
    } else {
        format!("https://{}", url.trim())
    };
    if let Some(cid) = soundcloud_client_id(false) {
        if let Some(res) = resolve_playlist_api_v2_with_cid(&normalized, &cid) {
            return Some(res);
        }
    }
    let cid = soundcloud_client_id(true)?;
    resolve_playlist_api_v2_with_cid(&normalized, &cid)
}

pub fn is_soundcloud_playlist_url(url: &str) -> bool {
    let low = url.to_lowercase();
    if !is_soundcloud_url(url) {
        return false;
    }
    if low.contains("/sets/") || low.contains("/albums/") || low.contains("/playlists/") {
        return true;
    }
    // لینک‌های کوتاه اشتراک‌گذاری (on.soundcloud.com/...) باید با resolve بررسی شوند
    low.contains("on.soundcloud.com/") || low.contains("soundcloud.app.goo.gl/")
}

pub fn search_sync(
    query: &str,
    limit: usize,
    cookies_browser: Option<&str>,
) -> Result<Vec<ScTrack>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }

    if is_soundcloud_url(q) {
        if is_soundcloud_playlist_url(q) {
            if let Some(items) = resolve_playlist_api_v2(q) {
                if !items.is_empty() {
                    return Ok(items);
                }
            }
        }
    } else if let Some(items) = search_api_v2(q, limit) {
        if !items.is_empty() {
            return Ok(items);
        }
    }
    search_ytdlp(query, limit, cookies_browser)
}

fn search_ytdlp(
    query: &str,
    limit: usize,
    cookies_browser: Option<&str>,
) -> Result<Vec<ScTrack>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let mut cmd = crate::tools::tool_command("yt-dlp");
    cmd.args(["--flat-playlist", "--dump-json", "--no-warnings", "--quiet"]);
    if let Some(browser) = cookies_browser {
        cmd.args(["--cookies-from-browser", browser]);
    }
    if is_soundcloud_url(q) {
        let url = if q.starts_with("http") {
            q.to_string()
        } else {
            format!("https://{q}")
        };
        cmd.arg(url);
    } else {
        let lim = limit.clamp(1, 30);
        cmd.arg(format!("scsearch{lim}:{q}"));
    }
    cmd.stdin(Stdio::null());

    let output = cmd.output().map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            "yt-dlp not found! Install it: sudo pacman -S yt-dlp".to_string()
        } else {
            format!("Failed to run yt-dlp: {e}")
        }
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().next().unwrap_or("yt-dlp request failed");
        return Err(first.to_string());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut results: Vec<ScTrack> = Vec::new();
    let mut needs_meta: Vec<usize> = Vec::new();
    let mut entry_ids: Vec<Option<String>> = Vec::new();
    for line in stdout.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let direct_title = val
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let direct_artist = val
            .get("uploader")
            .and_then(Value::as_str)
            .or_else(|| val.get("channel").and_then(Value::as_str))
            .or_else(|| val.get("creator").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // در پلی‌لیست‌های flat ساندکلاد، ورودی‌ها url_transparent هستند و title/uploader/duration ندارند؛
        // برای ۵ ترک اول webpage_url و برای بقیه فقط id/لینک api-v2 موجود است.
        let url = val
            .get("webpage_url")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("http"))
            .or_else(|| {
                val.get("url")
                    .and_then(Value::as_str)
                    .filter(|s| s.starts_with("http") && !s.contains("api.soundcloud.com"))
            })
            .unwrap_or("")
            .to_string();
        if !url.starts_with("http") {
            continue;
        }
        let title = match direct_title {
            Some(t) => t.to_string(),
            None => title_from_track_url(&url),
        };
        let artist = match direct_artist {
            Some(a) => a.to_string(),
            None => artist_from_track_url(&url),
        };
        let duration = val.get("duration").and_then(Value::as_f64);
        let thumbnail = pick_thumbnail(&val);
        if (direct_title.is_none()
            || direct_artist.is_none()
            || duration.is_none()
            || thumbnail.is_none())
            && (url.contains("soundcloud.com/") || url.contains("sndcdn.com"))
        {
            needs_meta.push(results.len());
        }
        results.push(ScTrack {
            title,
            artist,
            duration,
            url,
            thumbnail,
            is_playlist: false,
            track_count: None,
        });
        entry_ids.push(value_id(&val));
    }

    if !needs_meta.is_empty() {
        let mut resolved = vec![false; results.len()];

        // روش اصلی و سریع: یک درخواست batch به api-v2 برای همه‌ی id ها
        // (title, artist, duration, thumbnail, permalink واقعی)
        let mut id_to_indices: HashMap<String, Vec<usize>> = HashMap::new();
        for &idx in &needs_meta {
            if let Some(Some(id)) = entry_ids.get(idx) {
                if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                    id_to_indices.entry(id.clone()).or_default().push(idx);
                }
            }
        }
        if !id_to_indices.is_empty() {
            let ids: Vec<String> = id_to_indices.keys().cloned().collect();
            let mut metas =
                soundcloud_client_id(false).and_then(|cid| fetch_api_tracks_meta(&ids, &cid));
            if metas.is_none() {
                metas =
                    soundcloud_client_id(true).and_then(|cid| fetch_api_tracks_meta(&ids, &cid));
            }
            if let Some(meta_map) = metas {
                for (id, indices) in &id_to_indices {
                    let Some(meta) = meta_map.get(id) else {
                        continue;
                    };
                    for &idx in indices {
                        if let Some(t) = &meta.title {
                            results[idx].title = t.clone();
                        }
                        if let Some(a) = &meta.artist {
                            results[idx].artist = a.clone();
                        }
                        if let Some(d) = meta.duration {
                            results[idx].duration = Some(d);
                        }
                        if let Some(th) = &meta.thumbnail {
                            results[idx].thumbnail = Some(th.clone());
                        }
                        if let Some(pl) = &meta.permalink {
                            if results[idx].url.contains("api-v2.soundcloud.com")
                                || results[idx].url.contains("api.soundcloud.com")
                            {
                                results[idx].url = pl.clone();
                            }
                        }
                        resolved[idx] = true;
                    }
                }
            }
        }

        // fallback: oEmbed موازی برای هر ورودی‌ای که با batch حل نشد
        let fallback: Vec<usize> = needs_meta
            .iter()
            .copied()
            .filter(|&idx| !resolved[idx])
            .collect();
        if !fallback.is_empty() {
            let (tx, rx) = mpsc::channel::<(
                usize,
                Option<(Option<String>, Option<String>, Option<String>)>,
            )>();
            let next = AtomicUsize::new(0);
            let worker_count = fallback.len().min(6).max(1);
            thread::scope(|scope| {
                for _ in 0..worker_count {
                    let tx = tx.clone();
                    let next = &next;
                    let missing = &fallback;
                    let res_ref = &results;
                    scope.spawn(move || loop {
                        let k = next.fetch_add(1, Ordering::Relaxed);
                        if k >= missing.len() {
                            break;
                        }
                        let idx = missing[k];
                        let url = res_ref[idx].url.clone();
                        let meta = oembed_track(&url);
                        let _ = tx.send((idx, meta));
                    });
                }
            });
            drop(tx);
            while let Ok((idx, meta)) = rx.recv() {
                if let Some((title, artist, thumb)) = meta {
                    if let Some(t) = title {
                        results[idx].title = t;
                    }
                    if let Some(a) = artist {
                        results[idx].artist = a;
                    }
                    if let Some(th) = thumb {
                        results[idx].thumbnail = Some(th);
                    }
                }
            }
        }
    }
    Ok(results)
}

pub fn spawn_search(
    query: String,
    limit: usize,
    cookies_browser: Option<String>,
    tx: Sender<Result<Vec<ScTrack>, String>>,
) {
    thread::spawn(move || {
        let res = search_sync(&query, limit, cookies_browser.as_deref());
        let _ = tx.send(res);
    });
}

pub fn spawn_resolve_playlist(
    url: String,
    cookies_browser: Option<String>,
) -> mpsc::Receiver<Result<Vec<ScTrack>, String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = match resolve_playlist_api_v2(&url) {
            Some(items) if !items.is_empty() => Ok(items),
            _ => search_ytdlp(&url, 500, cookies_browser.as_deref()),
        };
        let _ = tx.send(res);
    });
    rx
}

fn has_ffmpeg() -> bool {
    crate::tools::tool_command("ffmpeg")
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn build_dl_cmd(
    url: &str,
    out_dir: &Path,
    cookies_browser: Option<&str>,
    allow_playlist: bool,
    out_stem: Option<&str>,
) -> Command {
    let mut cmd = crate::tools::tool_command("yt-dlp");
    cmd.args(["-f", "bestaudio/best", "-x", "--audio-format", "m4a"]);
    if has_ffmpeg() {
        cmd.args(["--embed-metadata", "--embed-thumbnail"]);
    }
    if !allow_playlist {
        cmd.arg("--no-playlist");
    }
    if let Some(browser) = cookies_browser {
        cmd.args(["--cookies-from-browser", browser]);
    }
    cmd.arg("-o");
    if let Some(stem) = out_stem {
        cmd.arg(out_dir.join(format!("{stem}.%(ext)s")));
    } else {
        cmd.arg(out_dir.join("%(uploader)s - %(title)s.%(ext)s"));
    }
    cmd.arg(url);
    cmd
}

pub fn spawn_download(
    url: String,
    label: String,
    out_dir: PathBuf,
    cookies_browser: Option<String>,
    allow_playlist: bool,
    tx: Sender<Result<String, String>>,
) {
    spawn_download_impl(
        url,
        label,
        out_dir,
        cookies_browser,
        allow_playlist,
        None,
        tx,
    );
}

fn spawn_download_impl(
    url: String,
    label: String,
    out_dir: PathBuf,
    cookies_browser: Option<String>,
    allow_playlist: bool,
    out_stem: Option<String>,
    tx: Sender<Result<String, String>>,
) {
    thread::spawn(move || {
        let _ = std::fs::create_dir_all(&out_dir);
        let clean = out_stem.map(|stem| {
            stem.chars()
                .map(|c| {
                    if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                        '_'
                    } else {
                        c
                    }
                })
                .collect::<String>()
        });
        let mut cmd = build_dl_cmd(
            &url,
            &out_dir,
            cookies_browser.as_deref(),
            allow_playlist,
            clean.as_deref(),
        );
        cmd.args(["--no-warnings", "--quiet"])
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        let res = match cmd.output() {
            Ok(out) if out.status.success() => Ok(format!("Saved: {label} → ~/Music")),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                let first = err.lines().next().unwrap_or("Download failed");
                Err(first.to_string())
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                Err("yt-dlp not found (sudo pacman -S yt-dlp)".to_string())
            }
            Err(e) => Err(format!("Download error: {e}")),
        };
        let _ = tx.send(res);
    });
}

pub fn download_cli(
    url: &str,
    out_dir: &Path,
    cookies_browser: Option<&str>,
) -> Result<(), String> {
    let _ = std::fs::create_dir_all(out_dir);
    let mut cmd = build_dl_cmd(url, out_dir, cookies_browser, true, None);
    let status = cmd
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                "yt-dlp not found! Install it: sudo pacman -S yt-dlp".to_string()
            } else {
                format!("Failed to start yt-dlp: {e}")
            }
        })?;
    if status.success() {
        Ok(())
    } else {
        Err("yt-dlp download exited with an error".to_string())
    }
}

// ---------------------------------------------------------------------------
// Catalog browsing (streaming + lazy pagination)
// ---------------------------------------------------------------------------

fn fetch_api_json_url(url: &str) -> Option<Value> {
    let bytes = curl_stdout(&["-sfL", "--max-time", "12", "-A", CURL_UA, url])?;
    serde_json::from_slice(&bytes).ok()
}

fn ensure_sc_params(url: &str, client_id: &str) -> String {
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let mut kept: Vec<String> = Vec::new();
    let mut has_cid = false;
    let mut has_lp = false;
    for part in query.split('&').filter(|part| !part.is_empty()) {
        if part.starts_with("client_id=") {
            has_cid = true;
            kept.push(part.to_string());
        } else if part.starts_with("linked_partitioning=") {
            has_lp = true;
            kept.push("linked_partitioning=1".to_string());
        } else {
            kept.push(part.to_string());
        }
    }
    if !has_cid {
        kept.push(format!("client_id={client_id}"));
    }
    if !has_lp {
        kept.push("linked_partitioning=1".to_string());
    }
    let mut out = base.to_string();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    out
}

fn sc_catalog_track(val: &Value) -> Option<CatalogItem> {
    if val.get("kind").and_then(Value::as_str) != Some("track") {
        return None;
    }
    let id = value_id(val)?;
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let url = val
        .get("permalink_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http"))?
        .to_string();
    let artist = val
        .get("user")
        .and_then(|u| u.get("username"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("SoundCloud")
        .to_string();
    let duration = val
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0)
        .map(|d| d / 1000.0);
    let thumbnail = val
        .get("artwork_url")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .or_else(|| {
            val.get("user")
                .and_then(|u| u.get("avatar_url"))
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http"))
        })
        .map(upgrade_artwork_url);
    Some(CatalogItem {
        provider: Provider::SoundCloud,
        kind: CatalogKind::Track,
        id,
        title,
        subtitle: artist,
        duration,
        item_count: None,
        followers: None,
        url,
        thumbnail,
    })
}

fn sc_catalog_playlist(val: &Value) -> Option<CatalogItem> {
    if val.get("kind").and_then(Value::as_str) != Some("playlist") {
        return None;
    }
    let id = value_id(val)?;
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let url = val
        .get("permalink_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http"))?
        .to_string();
    let count = val
        .get("track_count")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .or_else(|| val.get("tracks").and_then(Value::as_array).map(Vec::len))?;
    if count == 0 {
        return None;
    }
    let artist = val
        .get("user")
        .and_then(|u| u.get("username"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("SoundCloud")
        .to_string();
    let mut thumb = val
        .get("artwork_url")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"));
    if thumb.is_none() {
        thumb = val
            .get("tracks")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|t| t.get("artwork_url"))
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("http"));
    }
    let thumbnail = thumb.map(upgrade_artwork_url);
    let kind = if val
        .get("is_album")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        CatalogKind::Album
    } else {
        CatalogKind::Playlist
    };
    Some(CatalogItem {
        provider: Provider::SoundCloud,
        kind,
        id,
        title,
        subtitle: artist,
        duration: None,
        item_count: Some(count),
        followers: None,
        url,
        thumbnail,
    })
}

fn sc_catalog_user(val: &Value) -> Option<CatalogItem> {
    if val.get("kind").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let id = value_id(val)?;
    let username = val
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let track_count = val
        .get("track_count")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0);
    if track_count == 0 {
        return None;
    }
    let followers = val
        .get("followers_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let url = val
        .get("permalink_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http"))?
        .to_string();
    let thumbnail = val
        .get("avatar_url")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .map(upgrade_artwork_url);
    Some(CatalogItem {
        provider: Provider::SoundCloud,
        kind: CatalogKind::Artist,
        id,
        title: username,
        subtitle: format!(
            "{} followers · {} tracks",
            crate::catalog::compact_number(followers),
            track_count
        ),
        duration: None,
        item_count: Some(track_count),
        followers: Some(followers),
        url,
        thumbnail,
    })
}

fn sc_catalog_from_meta(id: &str, meta: &ScApiMeta) -> Option<CatalogItem> {
    let title = meta.title.clone()?;
    let url = meta.permalink.clone()?;
    Some(CatalogItem {
        provider: Provider::SoundCloud,
        kind: CatalogKind::Track,
        id: id.to_string(),
        title,
        subtitle: meta
            .artist
            .clone()
            .unwrap_or_else(|| "SoundCloud".to_string()),
        duration: meta.duration,
        item_count: None,
        followers: None,
        url,
        thumbnail: meta.thumbnail.clone(),
    })
}

fn sc_catalog_from_ytdlp(val: &Value) -> Option<CatalogItem> {
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let url = val
        .get("webpage_url")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .or_else(|| {
            val.get("permalink_url")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http"))
        })
        .or_else(|| {
            val.get("url")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http") && !s.contains("api.soundcloud.com"))
        })?
        .to_string();
    let title = title.unwrap_or_else(|| title_from_track_url(&url));
    let artist = val
        .get("uploader")
        .and_then(Value::as_str)
        .or_else(|| val.get("channel").and_then(Value::as_str))
        .or_else(|| val.get("creator").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| artist_from_track_url(&url));
    let id = value_id(val).unwrap_or_else(|| url.clone());
    Some(CatalogItem {
        provider: Provider::SoundCloud,
        kind: CatalogKind::Track,
        id,
        title,
        subtitle: artist,
        duration: val.get("duration").and_then(Value::as_f64),
        item_count: None,
        followers: None,
        url,
        thumbnail: pick_thumbnail(val),
    })
}

fn parse_sc_collection_item(val: &Value) -> Option<CatalogItem> {
    let target = val
        .get("track")
        .or_else(|| val.get("playlist"))
        .unwrap_or(val);
    sc_catalog_track(target).or_else(|| sc_catalog_playlist(target))
}

fn sc_ytdlp_stream(tx: &Sender<CatalogEvent>, target: &str, limit: usize, cookies: Option<&str>) {
    let mut cmd = crate::tools::tool_command("yt-dlp");
    cmd.args(["--flat-playlist", "--dump-json", "--no-warnings", "--quiet"]);
    if let Some(browser) = cookies {
        cmd.args(["--cookies-from-browser", browser]);
    }
    if is_soundcloud_url(target) {
        let url = if target.starts_with("http") {
            target.to_string()
        } else {
            format!("https://{target}")
        };
        cmd.arg(url);
    } else {
        cmd.arg(format!("scsearch{}:{}", limit.clamp(1, 30), target.trim()));
    }
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = if e.kind() == ErrorKind::NotFound {
                "yt-dlp not found! Install it: sudo pacman -S yt-dlp".to_string()
            } else {
                format!("Failed to run yt-dlp: {e}")
            };
            let _ = tx.send(CatalogEvent::Error(msg));
            return;
        }
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = tx.send(CatalogEvent::Error("yt-dlp produced no output".to_string()));
        return;
    };
    let reader = BufReader::new(stdout);
    let mut any = false;
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(item) = sc_catalog_from_ytdlp(&val) {
            any = true;
            if tx.send(CatalogEvent::Item(item)).is_err() {
                break;
            }
        }
    }
    let _ = child.wait();
    if !any {
        let _ = tx.send(CatalogEvent::Error(
            "SoundCloud returned no results".to_string(),
        ));
        return;
    }
    let _ = tx.send(CatalogEvent::PageDone { next: None });
}

fn sc_search_worker(
    tx: Sender<CatalogEvent>,
    query: String,
    page_size: usize,
    cookies: Option<String>,
) {
    let Some(cid) = soundcloud_client_id(false).or_else(|| soundcloud_client_id(true)) else {
        sc_ytdlp_stream(&tx, &query, page_size, cookies.as_deref());
        return;
    };
    let limit = page_size.clamp(1, 20);
    let pl_limit = limit.min(6).max(4);
    let (users_sent, playlists_sent, tracks_result) = thread::scope(|scope| {
        let tx_u = tx.clone();
        let tx_p = tx.clone();
        let tx_t = tx.clone();
        let q_u = query.clone();
        let q_p = query.clone();
        let q_t = query.clone();
        let cid_u = cid.clone();
        let cid_p = cid.clone();
        let cid_t = cid.clone();
        let h_users = scope.spawn(move || {
            let Some(json) = fetch_api_search_json(
                "https://api-v2.soundcloud.com/search/users",
                &q_u,
                4,
                &cid_u,
            ) else {
                return false;
            };
            let mut users: Vec<CatalogItem> = json
                .get("collection")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(sc_catalog_user).collect())
                .unwrap_or_default();
            users.sort_by(|a, b| b.followers.cmp(&a.followers));
            let mut sent = false;
            for item in users.into_iter().take(3) {
                sent = true;
                if tx_u.send(CatalogEvent::Item(item)).is_err() {
                    break;
                }
            }
            sent
        });
        let h_playlists = scope.spawn(move || {
            let json = fetch_api_search_json(
                "https://api-v2.soundcloud.com/search/playlists",
                &q_p,
                pl_limit,
                &cid_p,
            )
            .or_else(|| {
                fetch_api_search_json(
                    "https://api-v2.soundcloud.com/search/playlists_without_albums",
                    &q_p,
                    pl_limit,
                    &cid_p,
                )
            });
            let Some(json) = json else { return false };
            let items: Vec<CatalogItem> = json
                .get("collection")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(sc_catalog_playlist).collect())
                .unwrap_or_default();
            let mut sent = false;
            for item in items.into_iter().take(3) {
                sent = true;
                if tx_p.send(CatalogEvent::Item(item)).is_err() {
                    break;
                }
            }
            sent
        });
        let h_tracks = scope.spawn(move || {
            let Some(json) = fetch_api_search_json(
                "https://api-v2.soundcloud.com/search/tracks",
                &q_t,
                limit,
                &cid_t,
            ) else {
                return (false, None);
            };
            let mut sent = false;
            if let Some(arr) = json.get("collection").and_then(Value::as_array) {
                for item in arr.iter().filter_map(sc_catalog_track) {
                    sent = true;
                    if tx_t.send(CatalogEvent::Item(item)).is_err() {
                        break;
                    }
                }
            }
            let next = json
                .get("next_href")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| PageCursor::SoundCloudChain {
                    current_href: s.to_string(),
                    fallback_hrefs: Vec::new(),
                });
            (sent, next)
        });
        (
            h_users.join().unwrap_or(false),
            h_playlists.join().unwrap_or(false),
            h_tracks.join().unwrap_or((false, None)),
        )
    });
    let (tracks_sent, next) = tracks_result;
    if !users_sent && !playlists_sent && !tracks_sent {
        sc_ytdlp_stream(&tx, &query, page_size, cookies.as_deref());
        return;
    }
    let _ = tx.send(CatalogEvent::PageDone { next });
}

fn sc_user_first(tx: Sender<CatalogEvent>, user_id: String) {
    let Some(cid) = soundcloud_client_id(false).or_else(|| soundcloud_client_id(true)) else {
        let _ = tx.send(CatalogEvent::Error(
            "SoundCloud API unavailable (client_id)".to_string(),
        ));
        return;
    };
    let tracks_url = ensure_sc_params(
        &format!("https://api-v2.soundcloud.com/users/{user_id}/tracks?limit=20"),
        &cid,
    );
    let playlists_url = ensure_sc_params(
        &format!("https://api-v2.soundcloud.com/users/{user_id}/playlists?limit=20"),
        &cid,
    );
    let stream_url = ensure_sc_params(
        &format!("https://api-v2.soundcloud.com/stream/users/{user_id}?limit=20"),
        &cid,
    );

    let mut tracks_next: Option<String> = None;
    if let Some(json) = fetch_api_json_url(&tracks_url) {
        if let Some(arr) = json.get("collection").and_then(Value::as_array) {
            for item in arr.iter().filter_map(parse_sc_collection_item) {
                if tx.send(CatalogEvent::Item(item)).is_err() {
                    return;
                }
            }
        }
        tracks_next = json
            .get("next_href")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }

    let (current_href, fallback_hrefs) = if let Some(href) = tracks_next {
        (href, vec![playlists_url, stream_url])
    } else {
        (playlists_url, vec![stream_url])
    };
    let next = Some(PageCursor::SoundCloudChain {
        current_href,
        fallback_hrefs,
    });
    let _ = tx.send(CatalogEvent::PageDone { next });
}

fn sc_playlist_worker(tx: Sender<CatalogEvent>, url: String, cookies: Option<String>) {
    let normalized = normalize_soundcloud_url(&url);
    let mut val: Option<Value> = None;
    if let Some(cid) = soundcloud_client_id(false).or_else(|| soundcloud_client_id(true)) {
        let cid_arg = format!("client_id={cid}");
        let url_arg = format!("url={normalized}");
        if let Some(bytes) = curl_stdout(&[
            "-sfL",
            "--max-time",
            "12",
            "-A",
            CURL_UA,
            "--get",
            "--data-urlencode",
            &url_arg,
            "--data-urlencode",
            &cid_arg,
            "https://api-v2.soundcloud.com/resolve",
        ]) {
            val = serde_json::from_slice(&bytes).ok();
        }
    }
    let Some(val) = val else {
        sc_ytdlp_stream(&tx, &normalized, 500, cookies.as_deref());
        return;
    };
    match val.get("kind").and_then(Value::as_str).unwrap_or("") {
        "track" => {
            if let Some(item) = sc_catalog_track(&val) {
                let _ = tx.send(CatalogEvent::Item(item));
                let _ = tx.send(CatalogEvent::PageDone { next: None });
            } else {
                sc_ytdlp_stream(&tx, &normalized, 1, cookies.as_deref());
            }
        }
        "user" => {
            if let Some(id) = value_id(&val) {
                sc_user_first(tx, id);
            } else {
                let _ = tx.send(CatalogEvent::Error(
                    "Could not read SoundCloud account id".to_string(),
                ));
            }
        }
        "playlist" => {
            let Some(raw_tracks) = val.get("tracks").and_then(Value::as_array) else {
                sc_ytdlp_stream(&tx, &normalized, 500, cookies.as_deref());
                return;
            };
            let mut any = false;
            let mut missing: Vec<String> = Vec::new();
            for raw in raw_tracks {
                if let Some(item) = sc_catalog_track(raw) {
                    any = true;
                    if tx.send(CatalogEvent::Item(item)).is_err() {
                        return;
                    }
                    continue;
                }
                if let Some(id) = value_id(raw) {
                    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                        missing.push(id);
                    }
                }
            }
            let mut next = None;
            if !missing.is_empty() {
                let cid = soundcloud_client_id(false).or_else(|| soundcloud_client_id(true));
                if let Some(cid) = cid {
                    let chunk: Vec<String> = missing.iter().take(15).cloned().collect();
                    if let Some(meta) = fetch_api_tracks_meta(&chunk, &cid) {
                        for id in &chunk {
                            if let Some(m) = meta.get(id) {
                                if let Some(item) = sc_catalog_from_meta(id, m) {
                                    any = true;
                                    if tx.send(CatalogEvent::Item(item)).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    let remaining: Vec<String> = missing.into_iter().skip(15).collect();
                    if !remaining.is_empty() {
                        next = Some(PageCursor::SoundCloudPlaylistIds {
                            remaining_ids: remaining,
                        });
                    }
                }
            }
            if !any && next.is_none() {
                sc_ytdlp_stream(&tx, &normalized, 500, cookies.as_deref());
                return;
            }
            let _ = tx.send(CatalogEvent::PageDone { next });
        }
        _ => sc_ytdlp_stream(&tx, &normalized, 500, cookies.as_deref()),
    }
}

fn sc_chain_worker(
    tx: &Sender<CatalogEvent>,
    mut current_href: String,
    mut fallback_hrefs: Vec<String>,
) {
    let mut cid = soundcloud_client_id(false).or_else(|| soundcloud_client_id(true));
    if cid.is_none() {
        let _ = tx.send(CatalogEvent::Error(
            "SoundCloud API unavailable (client_id)".to_string(),
        ));
        return;
    }
    let mut refreshed_cid = false;
    for _attempt in 0..4 {
        let Some(active_cid) = cid.clone() else {
            let _ = tx.send(CatalogEvent::Error(
                "SoundCloud API unavailable (client_id)".to_string(),
            ));
            return;
        };
        let url = ensure_sc_params(&current_href, &active_cid);
        let Some(json) = fetch_api_json_url(&url) else {
            if !refreshed_cid {
                refreshed_cid = true;
                if let Some(new_cid) = soundcloud_client_id(true) {
                    cid = Some(new_cid);
                    continue;
                }
            }
            if !fallback_hrefs.is_empty() {
                current_href = fallback_hrefs.remove(0);
                continue;
            }
            let _ = tx.send(CatalogEvent::Error(
                "Failed to load the next SoundCloud page".to_string(),
            ));
            return;
        };
        let mut any = false;
        if let Some(arr) = json.get("collection").and_then(Value::as_array) {
            for item in arr.iter().filter_map(parse_sc_collection_item) {
                any = true;
                if tx.send(CatalogEvent::Item(item)).is_err() {
                    return;
                }
            }
        }
        let next_href = json
            .get("next_href")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if any {
            let next = if let Some(href) = next_href {
                Some(PageCursor::SoundCloudChain {
                    current_href: href,
                    fallback_hrefs,
                })
            } else if !fallback_hrefs.is_empty() {
                let href = fallback_hrefs.remove(0);
                Some(PageCursor::SoundCloudChain {
                    current_href: href,
                    fallback_hrefs,
                })
            } else {
                None
            };
            let _ = tx.send(CatalogEvent::PageDone { next });
            return;
        }
        if let Some(href) = next_href {
            current_href = href;
            continue;
        }
        if !fallback_hrefs.is_empty() {
            current_href = fallback_hrefs.remove(0);
            continue;
        }
        let _ = tx.send(CatalogEvent::PageDone { next: None });
        return;
    }
    let next = Some(PageCursor::SoundCloudChain {
        current_href,
        fallback_hrefs,
    });
    let _ = tx.send(CatalogEvent::PageDone { next });
}

fn sc_page_worker(tx: Sender<CatalogEvent>, cursor: PageCursor, _cookies: Option<String>) {
    match cursor {
        PageCursor::SoundCloudChain {
            current_href,
            fallback_hrefs,
        } => {
            sc_chain_worker(&tx, current_href, fallback_hrefs);
        }
        PageCursor::SoundCloudPlaylistIds { remaining_ids } => {
            let Some(cid) = soundcloud_client_id(false).or_else(|| soundcloud_client_id(true))
            else {
                let _ = tx.send(CatalogEvent::Error(
                    "SoundCloud API unavailable (client_id)".to_string(),
                ));
                return;
            };
            let chunk: Vec<String> = remaining_ids.iter().take(15).cloned().collect();
            let mut any = false;
            if let Some(meta) = fetch_api_tracks_meta(&chunk, &cid) {
                for id in &chunk {
                    if let Some(m) = meta.get(id) {
                        if let Some(item) = sc_catalog_from_meta(id, m) {
                            any = true;
                            if tx.send(CatalogEvent::Item(item)).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            if !any {
                let _ = tx.send(CatalogEvent::Error(
                    "Failed to load more playlist tracks".to_string(),
                ));
                return;
            }
            let rest: Vec<String> = remaining_ids.into_iter().skip(15).collect();
            let next = if rest.is_empty() {
                None
            } else {
                Some(PageCursor::SoundCloudPlaylistIds {
                    remaining_ids: rest,
                })
            };
            let _ = tx.send(CatalogEvent::PageDone { next });
        }
        PageCursor::YouTubeContinuation { .. } | PageCursor::YouTubeBrowse { .. } => {
            let _ = tx.send(CatalogEvent::Error(
                "Wrong cursor provider for SoundCloud".to_string(),
            ));
        }
    }
}

pub fn spawn_sc_search_stream(
    query: String,
    page_size: usize,
    cursor: Option<PageCursor>,
    cookies_browser: Option<String>,
) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(cursor) = cursor {
            sc_page_worker(tx, cursor, cookies_browser);
            return;
        }
        let q = query.trim().to_string();
        if q.is_empty() {
            let _ = tx.send(CatalogEvent::Error("Empty search query".to_string()));
            return;
        }
        if is_soundcloud_url(&q) {
            sc_playlist_worker(tx, q, cookies_browser);
        } else {
            sc_search_worker(tx, q, page_size, cookies_browser);
        }
    });
    rx
}

pub fn spawn_sc_user_stream(
    user_id: String,
    cursor: Option<PageCursor>,
) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(cursor) = cursor {
            sc_page_worker(tx, cursor, None);
        } else {
            sc_user_first(tx, user_id);
        }
    });
    rx
}

pub fn spawn_sc_playlist_stream(
    url: String,
    cursor: Option<PageCursor>,
) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(cursor) = cursor {
            sc_page_worker(tx, cursor, None);
        } else {
            sc_playlist_worker(tx, url, None);
        }
    });
    rx
}

pub fn spawn_sc_page_stream(cursor: PageCursor) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || sc_page_worker(tx, cursor, None));
    rx
}
