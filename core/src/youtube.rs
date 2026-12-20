use crate::catalog::{CatalogEvent, CatalogItem, CatalogKind, PageCursor, Provider};
use crate::tools;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::process::Stdio;
use std::sync::mpsc::{self, Sender};
use std::thread;

const YT_API: &str = "https://music.youtube.com/youtubei/v1";
const YT_CLIENT_NAME: &str = "WEB_REMIX";
const YT_CLIENT_ID: &str = "67";
const YT_CLIENT_VERSION: &str = "1.20241201.01.00";
const YT_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0 Safari/537.36";
const SONGS_PARAMS: &str = "EgWKAQIIAWoMEAMQBBAJEAoQBRAV";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum YtTarget {
    Track { id: String },
    Playlist { list_id: String, is_album: bool },
    Album { browse_id: String },
    Artist { id: String },
    OtherUrl(String),
}

fn is_youtube_host(host: &str) -> bool {
    host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

pub fn is_youtube_url(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let without_scheme = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
        .or_else(|| t.strip_prefix("//"))
        .unwrap_or(t);
    let host = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split('@')
        .next_back()
        .unwrap_or("")
        .to_ascii_lowercase();
    is_youtube_host(&host)
}

fn split_url(raw: &str) -> Option<(String, String, String)> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    let without_scheme = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
        .or_else(|| t.strip_prefix("//"))
        .unwrap_or(t);
    let no_fragment = without_scheme.split('#').next().unwrap_or(without_scheme);
    let (host_path, query) = no_fragment
        .split_once('?')
        .map(|(a, b)| (a, b.to_string()))
        .unwrap_or((no_fragment, String::new()));
    let host = host_path
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let host = host.split('@').next_back().unwrap_or("").to_string();
    if host.is_empty() {
        return None;
    }
    let path = host_path[host_path.find('/').unwrap_or(host_path.len())..].to_string();
    Some((host, path, query))
}

fn url_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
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

fn query_param(query: &str, key: &str) -> Option<String> {
    for part in query.split('&') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k == key {
            let decoded = url_decode(v).trim().to_string();
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

fn classify_browse_id(browse_id: &str, shelf_hint: Option<&str>) -> CatalogKind {
    let hint = shelf_hint.unwrap_or("").to_ascii_lowercase();
    let id = browse_id.trim();
    if id.starts_with("UC") || id.starts_with("MPLA") || hint.contains("artist") {
        return CatalogKind::Artist;
    }
    if id.starts_with("MPREb_") || hint.contains("album") || hint.contains("single") {
        return CatalogKind::Album;
    }
    if id.starts_with("VL") {
        let rest = &id[2..];
        if rest.starts_with("OLAK5uy_") {
            return CatalogKind::Album;
        }
        return CatalogKind::Playlist;
    }
    if id.starts_with("OLAK5uy_") {
        return CatalogKind::Album;
    }
    if hint.contains("playlist") {
        return CatalogKind::Playlist;
    }
    CatalogKind::Playlist
}

fn parse_youtube_target(raw: &str) -> Option<YtTarget> {
    let (host, path, query) = split_url(raw)?;
    if !is_youtube_host(&host) {
        return None;
    }
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if host == "youtu.be" {
        let id = segments.first()?.trim();
        if id.is_empty() {
            return None;
        }
        return Some(YtTarget::Track { id: id.to_string() });
    }
    match segments.first().copied() {
        Some("watch") => {
            if let Some(v) = query_param(&query, "v") {
                return Some(YtTarget::Track { id: v });
            }
            if let Some(list) = query_param(&query, "list") {
                return Some(playlist_target(list));
            }
            None
        }
        Some("playlist") => query_param(&query, "list").map(playlist_target),
        Some("browse") => {
            let id = url_decode(segments.get(1)?).trim().to_string();
            if id.is_empty() {
                return None;
            }
            if id.starts_with("MPREb_") {
                Some(YtTarget::Album { browse_id: id })
            } else if id.starts_with("UC") || id.starts_with("MPLA") {
                Some(YtTarget::Artist { id })
            } else if id.starts_with("VL") {
                let rest = id[2..].to_string();
                Some(YtTarget::Playlist {
                    is_album: rest.starts_with("OLAK5uy_"),
                    list_id: rest,
                })
            } else {
                Some(YtTarget::OtherUrl(fallback_url(raw)))
            }
        }
        Some("channel") | Some("c") | Some("user") => {
            let id = url_decode(segments.get(1)?).trim().to_string();
            if id.is_empty() {
                None
            } else {
                Some(YtTarget::Artist { id })
            }
        }
        Some("shorts") | Some("embed") | Some("v") => {
            let id = segments.get(1)?.trim();
            if id.is_empty() {
                None
            } else {
                Some(YtTarget::Track { id: id.to_string() })
            }
        }
        Some(first) if first.starts_with('@') => Some(YtTarget::OtherUrl(fallback_url(raw))),
        _ => Some(YtTarget::OtherUrl(fallback_url(raw))),
    }
}

pub fn parse_youtube_url(raw: &str) -> Option<YtTarget> {
    parse_youtube_target(raw)
}

fn playlist_target(list_id: String) -> YtTarget {
    let is_album = list_id.starts_with("OLAK5uy_");
    YtTarget::Playlist { list_id, is_album }
}

fn fallback_url(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        t.to_string()
    } else {
        format!("https://{t}")
    }
}

fn innertube_context() -> Value {
    json!({
        "client": {
            "clientName": YT_CLIENT_NAME,
            "clientVersion": YT_CLIENT_VERSION,
            "hl": "en",
            "gl": "US",
            "userAgent": YT_UA
        }
    })
}

fn yt_post(endpoint: &str, fields: Value) -> Result<Value, String> {
    let Value::Object(mut map) = fields else {
        return Err("Invalid YouTube Music request".to_string());
    };
    map.insert("context".to_string(), innertube_context());
    let body = serde_json::to_vec(&Value::Object(map))
        .map_err(|e| format!("Failed to encode YouTube Music request: {e}"))?;
    let url = format!("{YT_API}/{endpoint}?prettyPrint=false");
    let client_name = format!("X-YouTube-Client-Name: {YT_CLIENT_ID}");
    let client_version = format!("X-YouTube-Client-Version: {YT_CLIENT_VERSION}");
    let args: Vec<String> = vec![
        "-sS".to_string(),
        "--compressed".to_string(),
        "--max-time".to_string(),
        "20".to_string(),
        "-X".to_string(),
        "POST".to_string(),
        "-A".to_string(),
        YT_UA.to_string(),
        "-H".to_string(),
        "Content-Type: application/json".to_string(),
        "-H".to_string(),
        "Origin: https://music.youtube.com".to_string(),
        "-H".to_string(),
        "Referer: https://music.youtube.com/".to_string(),
        "-H".to_string(),
        client_name,
        "-H".to_string(),
        client_version,
        "--data-binary".to_string(),
        "@-".to_string(),
        url,
    ];
    let mut child = tools::tool_command("curl")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to run curl for YouTube Music: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&body)
            .map_err(|e| format!("Failed to send YouTube Music request: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("Failed to read YouTube Music response: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let first = err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("network request failed");
        return Err(first.trim().to_string());
    }
    if out.stdout.is_empty() {
        return Err("YouTube Music returned an empty response".to_string());
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("YouTube Music returned invalid JSON: {e}"))
}

fn text_from_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_string(),
        Value::Object(map) => {
            if let Some(s) = map.get("simpleText").and_then(Value::as_str) {
                return s.trim().to_string();
            }
            if let Some(runs) = map.get("runs").and_then(Value::as_array) {
                let mut out = String::new();
                for run in runs {
                    if let Some(t) = run.get("text").and_then(Value::as_str) {
                        out.push_str(t);
                    }
                }
                return out.trim().to_string();
            }
            if let Some(inner) = map.get("text") {
                return text_from_value(inner);
            }
            if let Some(inner) = map.get("content") {
                return text_from_value(inner);
            }
            String::new()
        }
        Value::Array(arr) => arr
            .iter()
            .map(text_from_value)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn column_text(column: &Value) -> String {
    let inner = column
        .get("musicResponsiveListItemFlexColumnRenderer")
        .or_else(|| column.get("musicResponsiveListItemFixedColumnRenderer"))
        .unwrap_or(column);
    if let Some(text) = inner.get("text") {
        text_from_value(text)
    } else {
        text_from_value(inner)
    }
}

fn parse_duration_str(text: &str) -> Option<f64> {
    let t = text.trim();
    if !t.contains(':') {
        return None;
    }
    let mut total = 0f64;
    for part in t.split(':') {
        let trimmed = part.trim();
        if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let n: u32 = trimmed.parse().ok()?;
        total = total * 60.0 + n as f64;
    }
    if total > 0.0 {
        Some(total)
    } else {
        None
    }
}

fn thumbnail_from_values(values: &[Option<&Value>]) -> Option<String> {
    for value in values.iter().flatten() {
        let arr = value.get("thumbnails").and_then(Value::as_array)?;
        let mut best: Option<(u64, String)> = None;
        for thumb in arr {
            let Some(raw) = thumb.get("url").and_then(Value::as_str) else {
                continue;
            };
            let url = if raw.starts_with("//") {
                format!("https:{raw}")
            } else if raw.starts_with("http") {
                raw.to_string()
            } else {
                continue;
            };
            let w = thumb.get("width").and_then(Value::as_u64).unwrap_or(0);
            if best.as_ref().map(|(bw, _)| w >= *bw).unwrap_or(true) {
                best = Some((w, url));
            }
        }
        if let Some((_, url)) = best {
            return Some(url);
        }
    }
    None
}

fn renderer_thumbnail(renderer: &Value) -> Option<String> {
    let candidates = [
        renderer
            .get("thumbnail")
            .and_then(|v| v.get("musicThumbnailRenderer"))
            .and_then(|v| v.get("thumbnail")),
        renderer
            .get("thumbnailRenderer")
            .and_then(|v| v.get("musicThumbnailRenderer"))
            .and_then(|v| v.get("thumbnail")),
        renderer.get("thumbnail"),
        renderer.get("thumbnailRenderer"),
    ];
    thumbnail_from_values(&candidates)
}

fn locate_endpoint<'a>(value: &'a Value, depth: usize) -> Option<&'a Value> {
    if depth > 6 {
        return None;
    }
    let obj = value.as_object()?;
    if let Some(ep) = obj.get("watchEndpoint") {
        return Some(ep);
    }
    if let Some(ep) = obj.get("browseEndpoint") {
        return Some(ep);
    }
    for key in [
        "navigationEndpoint",
        "playNavigationEndpoint",
        "command",
        "onTap",
        "buttonRenderer",
        "commandExecutorCommand",
        "commands",
    ] {
        if let Some(inner) = obj.get(key) {
            if let Some(found) = locate_endpoint(inner, depth + 1) {
                return Some(found);
            }
        }
    }
    None
}

fn parse_navigation(endpoint: Option<&Value>) -> (Option<String>, Option<String>, Option<String>) {
    let Some(ep) = endpoint else {
        return (None, None, None);
    };
    let Some(found) = locate_endpoint(ep, 0) else {
        return (None, None, None);
    };
    if let Some(id) = found.get("videoId").and_then(Value::as_str) {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            return (Some(trimmed.to_string()), None, None);
        }
    }
    if let Some(id) = found.get("browseId").and_then(Value::as_str) {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            let canonical = found
                .get("canonicalBaseUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            return (None, Some(trimmed.to_string()), canonical);
        }
    }
    (None, None, None)
}

fn normalize_canonical(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        Some(t.to_string())
    } else if t.starts_with('/') {
        Some(format!("https://music.youtube.com{t}"))
    } else {
        None
    }
}

fn parse_count_from_text(text: &str) -> Option<usize> {
    let cleaned: String = text
        .chars()
        .map(|c| if c == ',' || c == '_' { ' ' } else { c })
        .collect();
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    for pair in words.windows(2) {
        let unit = pair[1].to_ascii_lowercase();
        let count_word = pair[0];
        if !(unit.starts_with("song")
            || unit.starts_with("track")
            || unit.starts_with("title")
            || unit == "tracks"
            || unit == "videos")
        {
            continue;
        }
        if let Ok(n) = count_word
            .trim_matches(|c: char| !c.is_ascii_digit())
            .parse::<usize>()
        {
            if n > 0 {
                return Some(n);
            }
        }
    }
    None
}

fn clean_subtitle(raw: &str, kind: CatalogKind) -> String {
    let mut parts: Vec<String> = Vec::new();
    for segment in raw.split('•') {
        let s = segment.trim().trim_matches('·').trim();
        if s.is_empty() {
            continue;
        }
        if parse_duration_str(s).is_some() {
            continue;
        }
        parts.push(s.to_string());
    }
    let is_kind_label = |s: &str| {
        let l = s.to_ascii_lowercase();
        match kind {
            CatalogKind::Artist => matches!(l.as_str(), "artist" | "channel"),
            CatalogKind::Album => {
                matches!(l.as_str(), "album" | "single" | "ep" | "song" | "video")
            }
            CatalogKind::Playlist => matches!(l.as_str(), "playlist" | "album" | "single" | "ep"),
            CatalogKind::Track => matches!(l.as_str(), "song" | "video"),
        }
    };
    if parts.first().map(|s| is_kind_label(s)).unwrap_or(false) {
        parts.remove(0);
    }
    let subtitle = parts.join(" · ");
    if !subtitle.is_empty() {
        return subtitle;
    }
    match kind {
        CatalogKind::Track => "YouTube".to_string(),
        CatalogKind::Artist => "Artist".to_string(),
        CatalogKind::Album => "Album".to_string(),
        CatalogKind::Playlist => "Playlist".to_string(),
    }
}

fn build_catalog_item(
    title: String,
    subtitle_raw: String,
    duration: Option<f64>,
    video_id: Option<String>,
    browse_id: Option<String>,
    canonical: Option<String>,
    thumbnail: Option<String>,
    shelf_hint: Option<&str>,
) -> Option<CatalogItem> {
    let title = title.trim().to_string();
    if title.is_empty() {
        return None;
    }
    if let Some(id) = video_id.filter(|s| !s.is_empty()) {
        let subtitle = clean_subtitle(&subtitle_raw, CatalogKind::Track);
        return Some(CatalogItem {
            provider: Provider::YouTube,
            kind: CatalogKind::Track,
            id: id.clone(),
            title,
            subtitle,
            duration,
            item_count: None,
            followers: None,
            url: format!("https://music.youtube.com/watch?v={id}"),
            thumbnail,
        });
    }
    let browse_id = browse_id.filter(|s| !s.is_empty())?;
    let kind = classify_browse_id(&browse_id, shelf_hint);
    let canonical_url = canonical.as_deref().and_then(normalize_canonical);
    let url = match kind {
        CatalogKind::Artist => canonical_url.unwrap_or_else(|| {
            if browse_id.starts_with("UC") {
                format!("https://music.youtube.com/channel/{browse_id}")
            } else {
                format!("https://music.youtube.com/browse/{browse_id}")
            }
        }),
        CatalogKind::Album | CatalogKind::Playlist => canonical_url.unwrap_or_else(|| {
            if let Some(list) = browse_id.strip_prefix("VL") {
                format!("https://music.youtube.com/playlist?list={list}")
            } else {
                format!("https://music.youtube.com/browse/{browse_id}")
            }
        }),
        CatalogKind::Track => format!("https://music.youtube.com/watch?v={browse_id}"),
    };
    let subtitle = clean_subtitle(&subtitle_raw, kind);
    let item_count = if matches!(kind, CatalogKind::Album | CatalogKind::Playlist) {
        parse_count_from_text(&subtitle_raw)
    } else {
        None
    };
    Some(CatalogItem {
        provider: Provider::YouTube,
        kind,
        id: browse_id,
        title,
        subtitle,
        duration: None,
        item_count,
        followers: None,
        url,
        thumbnail,
    })
}

fn parse_responsive_item(renderer: &Value, shelf_hint: Option<&str>) -> Option<CatalogItem> {
    let columns: Vec<String> = renderer
        .get("flexColumns")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(column_text).collect())
        .unwrap_or_default();
    let title = columns
        .first()
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text_from_value(renderer.get("title").unwrap_or(&Value::Null)));
    if title.is_empty() {
        return None;
    }
    let subtitle_raw = columns
        .get(1)
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text_from_value(renderer.get("subtitle").unwrap_or(&Value::Null)));
    let duration = renderer
        .get("fixedColumns")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find_map(|c| parse_duration_str(&column_text(c))))
        .or_else(|| columns.iter().find_map(|c| parse_duration_str(c)));
    let playlist_video = renderer
        .get("playlistItemData")
        .and_then(|v| v.get("videoId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let nav = renderer.get("navigationEndpoint").or_else(|| {
        renderer
            .get("overlay")
            .and_then(|o| o.get("musicItemThumbnailOverlayRenderer"))
            .and_then(|o| o.get("content"))
            .and_then(|o| o.get("musicPlayButtonRenderer"))
            .and_then(|o| o.get("playNavigationEndpoint"))
    });
    let (nav_video, browse_id, canonical) = parse_navigation(nav);
    let video_id = playlist_video.or(nav_video);
    let thumbnail = renderer_thumbnail(renderer);
    build_catalog_item(
        title,
        subtitle_raw,
        duration,
        video_id,
        browse_id,
        canonical,
        thumbnail,
        shelf_hint,
    )
}

fn parse_two_row_item(renderer: &Value, shelf_hint: Option<&str>) -> Option<CatalogItem> {
    let title = text_from_value(renderer.get("title").unwrap_or(&Value::Null));
    if title.is_empty() {
        return None;
    }
    let subtitle_raw = text_from_value(renderer.get("subtitle").unwrap_or(&Value::Null));
    let duration = parse_duration_str(&subtitle_raw);
    let nav = renderer
        .get("navigationEndpoint")
        .or_else(|| renderer.get("onTap"));
    let (video_id, browse_id, canonical) = parse_navigation(nav);
    let thumbnail = renderer_thumbnail(renderer);
    build_catalog_item(
        title,
        subtitle_raw,
        duration,
        video_id,
        browse_id,
        canonical,
        thumbnail,
        shelf_hint,
    )
}

fn parse_playlist_video(renderer: &Value) -> Option<CatalogItem> {
    let video_id = renderer
        .get("videoId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            renderer
                .get("navigationEndpoint")
                .and_then(|v| v.get("watchEndpoint"))
                .and_then(|v| v.get("videoId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })?;
    let title = text_from_value(renderer.get("title").unwrap_or(&Value::Null));
    if title.is_empty() {
        return None;
    }
    let subtitle_raw = text_from_value(renderer.get("shortBylineText").unwrap_or(&Value::Null));
    let duration = renderer
        .get("lengthText")
        .map(text_from_value)
        .as_deref()
        .and_then(parse_duration_str);
    let thumbnail = renderer_thumbnail(renderer);
    build_catalog_item(
        title,
        subtitle_raw,
        duration,
        Some(video_id),
        None,
        None,
        thumbnail,
        Some("Songs"),
    )
}

fn push_token(tokens: &mut Vec<String>, token: &str) {
    if !token.is_empty() && !tokens.iter().any(|t| t == token) {
        tokens.push(token.to_string());
    }
}

fn push_unique(list: &mut Vec<CatalogItem>, item: CatalogItem) {
    if !list.iter().any(|existing| existing.url == item.url) {
        list.push(item);
    }
}

#[derive(Default)]
struct Buckets {
    card: Option<CatalogItem>,
    artists: Vec<CatalogItem>,
    playlists: Vec<CatalogItem>,
    albums: Vec<CatalogItem>,
    songs: Vec<CatalogItem>,
    tokens: Vec<String>,
}

fn bucket_item(buckets: &mut Buckets, hint: Option<&str>, item: CatalogItem) {
    let lower = hint.unwrap_or("").to_ascii_lowercase();
    if lower.contains("artist") {
        push_unique(&mut buckets.artists, item);
    } else if lower.contains("playlist") {
        push_unique(&mut buckets.playlists, item);
    } else if lower.contains("album") || lower.contains("single") || lower.contains(" ep") {
        push_unique(&mut buckets.albums, item);
    } else if lower.contains("song") || lower.contains("video") || lower.contains("track") {
        push_unique(&mut buckets.songs, item);
    } else {
        match item.kind {
            CatalogKind::Artist => push_unique(&mut buckets.artists, item),
            CatalogKind::Playlist => push_unique(&mut buckets.playlists, item),
            CatalogKind::Album => push_unique(&mut buckets.albums, item),
            CatalogKind::Track => push_unique(&mut buckets.songs, item),
        }
    }
}

fn first_bucket_item(buckets: Buckets) -> Option<CatalogItem> {
    if let Some(item) = buckets.card {
        return Some(item);
    }
    if let Some(item) = buckets.songs.into_iter().next() {
        return Some(item);
    }
    if let Some(item) = buckets.artists.into_iter().next() {
        return Some(item);
    }
    if let Some(item) = buckets.albums.into_iter().next() {
        return Some(item);
    }
    buckets.playlists.into_iter().next()
}

fn walk_categorized(value: &Value, hint: Option<&str>, buckets: &mut Buckets) {
    match value {
        Value::Object(map) => {
            if let Some(next) = map.get("nextContinuationData") {
                if let Some(token) = next.get("continuation").and_then(Value::as_str) {
                    push_token(&mut buckets.tokens, token);
                }
            }
            if let Some(cmd) = map.get("continuationCommand") {
                if let Some(token) = cmd.get("token").and_then(Value::as_str) {
                    push_token(&mut buckets.tokens, token);
                }
            }
            if let Some(token) = map.get("continuation").and_then(Value::as_str) {
                push_token(&mut buckets.tokens, token);
            }
            if let Some(card) = map.get("musicCardShelfRenderer") {
                if buckets.card.is_none() {
                    let mut card_buckets = Buckets::default();
                    if let Some(item) = parse_two_row_item(card, None) {
                        card_buckets.card = Some(item);
                    } else if let Some(contents) = card.get("contents") {
                        walk_categorized(contents, Some("Card"), &mut card_buckets);
                    }
                    buckets.card = first_bucket_item(card_buckets);
                }
                return;
            }
            if let Some(renderer) = map.get("musicShelfRenderer") {
                let title = text_from_value(renderer.get("title").unwrap_or(&Value::Null));
                let hint_owned = if title.is_empty() {
                    hint.map(str::to_string)
                } else {
                    Some(title)
                };
                walk_categorized(renderer, hint_owned.as_deref(), buckets);
                return;
            }
            if let Some(renderer) = map.get("musicCarouselShelfRenderer") {
                let title = renderer
                    .get("header")
                    .and_then(|h| h.get("musicCarouselShelfBasicHeaderRenderer"))
                    .and_then(|h| h.get("title"))
                    .map(text_from_value)
                    .filter(|s| !s.is_empty());
                let hint_owned = title.or_else(|| hint.map(str::to_string));
                walk_categorized(renderer, hint_owned.as_deref(), buckets);
                return;
            }
            if let Some(renderer) = map.get("musicPlaylistShelfRenderer") {
                walk_categorized(renderer, Some("Songs"), buckets);
                return;
            }
            if let Some(renderer) = map.get("musicResponsiveListItemRenderer") {
                if let Some(item) = parse_responsive_item(renderer, hint) {
                    bucket_item(buckets, hint, item);
                }
                return;
            }
            if let Some(renderer) = map.get("musicTwoRowItemRenderer") {
                if let Some(item) = parse_two_row_item(renderer, hint) {
                    bucket_item(buckets, hint, item);
                }
                return;
            }
            if let Some(renderer) = map.get("playlistVideoRenderer") {
                if let Some(item) = parse_playlist_video(renderer) {
                    bucket_item(buckets, hint, item);
                }
                return;
            }
            for child in map.values() {
                walk_categorized(child, hint, buckets);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk_categorized(child, hint, buckets);
            }
        }
        _ => {}
    }
}

fn walk_value(
    value: &Value,
    shelf_hint: Option<&str>,
    items: &mut Vec<CatalogItem>,
    tokens: &mut Vec<String>,
) {
    match value {
        Value::Object(map) => {
            if let Some(next) = map.get("nextContinuationData") {
                if let Some(token) = next.get("continuation").and_then(Value::as_str) {
                    push_token(tokens, token);
                }
            }
            if let Some(cmd) = map.get("continuationCommand") {
                if let Some(token) = cmd.get("token").and_then(Value::as_str) {
                    push_token(tokens, token);
                }
            }
            if let Some(token) = map.get("continuation").and_then(Value::as_str) {
                push_token(tokens, token);
            }
            if let Some(renderer) = map.get("musicResponsiveListItemRenderer") {
                if let Some(item) = parse_responsive_item(renderer, shelf_hint) {
                    items.push(item);
                }
                return;
            }
            if let Some(renderer) = map.get("musicTwoRowItemRenderer") {
                if let Some(item) = parse_two_row_item(renderer, shelf_hint) {
                    items.push(item);
                }
                return;
            }
            if let Some(renderer) = map.get("playlistVideoRenderer") {
                if let Some(item) = parse_playlist_video(renderer) {
                    items.push(item);
                }
                return;
            }
            if let Some(renderer) = map.get("musicShelfRenderer") {
                let hint = text_from_value(renderer.get("title").unwrap_or(&Value::Null));
                let hint = if hint.is_empty() {
                    shelf_hint.map(str::to_string)
                } else {
                    Some(hint)
                };
                walk_value(renderer, hint.as_deref(), items, tokens);
                return;
            }
            if let Some(renderer) = map.get("musicCarouselShelfRenderer") {
                let hint = renderer
                    .get("header")
                    .and_then(|h| h.get("musicCarouselShelfBasicHeaderRenderer"))
                    .and_then(|h| h.get("title"))
                    .map(text_from_value)
                    .filter(|s| !s.is_empty())
                    .or_else(|| shelf_hint.map(str::to_string));
                walk_value(renderer, hint.as_deref(), items, tokens);
                return;
            }
            if let Some(renderer) = map.get("musicPlaylistShelfRenderer") {
                walk_value(renderer, Some("Songs"), items, tokens);
                return;
            }
            if map.contains_key("musicCardShelfRenderer") {
                return;
            }
            for child in map.values() {
                walk_value(child, shelf_hint, items, tokens);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk_value(child, shelf_hint, items, tokens);
            }
        }
        _ => {}
    }
}

struct ParsedPage {
    items: Vec<CatalogItem>,
    tokens: Vec<String>,
}

fn parse_page(value: &Value) -> ParsedPage {
    let mut items = Vec::new();
    let mut tokens = Vec::new();
    walk_value(value, None, &mut items, &mut tokens);
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(item.url.clone()));
    ParsedPage { items, tokens }
}

fn send_items(tx: &Sender<CatalogEvent>, items: Vec<CatalogItem>) -> bool {
    for item in items {
        if tx.send(CatalogEvent::Item(item)).is_err() {
            return false;
        }
    }
    true
}

fn send_items_unique(
    tx: &Sender<CatalogEvent>,
    items: Vec<CatalogItem>,
    seen: &mut HashSet<String>,
) -> bool {
    for item in items {
        if seen.insert(item.url.clone()) && tx.send(CatalogEvent::Item(item)).is_err() {
            return false;
        }
    }
    true
}

fn send_error(tx: &Sender<CatalogEvent>, msg: impl Into<String>) {
    let _ = tx.send(CatalogEvent::Error(msg.into()));
}

fn browse_id_in(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(id) = map.get("browseId").and_then(Value::as_str) {
                let trimmed = id.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
            for child in map.values() {
                if let Some(id) = browse_id_in(child) {
                    return Some(id);
                }
            }
            None
        }
        Value::Array(arr) => arr.iter().find_map(browse_id_in),
        _ => None,
    }
}

fn mentions_label(value: &Value, needle: &str) -> bool {
    ["title", "text", "label", "buttonText", "subtitle"]
        .iter()
        .any(|key| {
            value
                .get(*key)
                .map(|v| text_from_value(v).to_ascii_lowercase().contains(needle))
                .unwrap_or(false)
        })
}

fn find_labeled_browse(value: &Value, needle: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            if mentions_label(value, needle) {
                if let Some(id) = browse_id_in(value) {
                    return Some(id);
                }
            }
            for child in map.values() {
                if let Some(id) = find_labeled_browse(child, needle) {
                    return Some(id);
                }
            }
            None
        }
        Value::Array(arr) => arr
            .iter()
            .find_map(|child| find_labeled_browse(child, needle)),
        _ => None,
    }
}

fn find_shelf_browse(value: &Value, needle: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(shelf) = map.get("musicShelfRenderer") {
                let title = text_from_value(shelf.get("title").unwrap_or(&Value::Null))
                    .to_ascii_lowercase();
                if title.contains(needle) {
                    for key in ["bottomEndpoint", "moreContentButton", "moreButton"] {
                        if let Some(ep) = shelf.get(key) {
                            if let Some(id) = browse_id_in(ep) {
                                return Some(id);
                            }
                        }
                    }
                }
            }
            for child in map.values() {
                if let Some(id) = find_shelf_browse(child, needle) {
                    return Some(id);
                }
            }
            None
        }
        Value::Array(arr) => arr
            .iter()
            .find_map(|child| find_shelf_browse(child, needle)),
        _ => None,
    }
}

fn yt_item_from_ytdlp(val: &Value) -> Option<CatalogItem> {
    let id = val
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)?;
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let artist = val
        .get("artist")
        .and_then(Value::as_str)
        .or_else(|| val.get("uploader").and_then(Value::as_str))
        .or_else(|| val.get("channel").and_then(Value::as_str))
        .or_else(|| val.get("creator").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("YouTube")
        .to_string();
    let duration = val
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0)
        .or_else(|| {
            val.get("duration_string")
                .and_then(Value::as_str)
                .and_then(parse_duration_str)
        });
    let thumbnail = val
        .get("thumbnail")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .map(str::to_string)
        .or_else(|| thumbnail_from_values(&[val.get("thumbnails")]));
    Some(CatalogItem {
        provider: Provider::YouTube,
        kind: CatalogKind::Track,
        id: id.clone(),
        title,
        subtitle: artist,
        duration,
        item_count: None,
        followers: None,
        url: format!("https://music.youtube.com/watch?v={id}"),
        thumbnail,
    })
}

fn yt_dlp_stream(
    tx: &Sender<CatalogEvent>,
    target: &str,
    limit: usize,
) -> Result<bool, String> {
    let mut cmd = tools::tool_command("yt-dlp");
    cmd.args([
        "--flat-playlist",
        "--dump-json",
        "--no-warnings",
        "--quiet",
        "--skip-download",
    ]);
    if limit > 0 {
        cmd.args(["--playlist-end", &limit.to_string()]);
    }
    cmd.arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            "yt-dlp not found! Install it: sudo pacman -S yt-dlp".to_string()
        } else {
            format!("Failed to run yt-dlp: {e}")
        }
    })?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("yt-dlp produced no output".to_string());
    };
    let reader = BufReader::new(stdout);
    let mut any = false;
    let mut seen = HashSet::new();
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(item) = yt_item_from_ytdlp(&val) {
            if !seen.insert(item.url.clone()) {
                continue;
            }
            any = true;
            if tx.send(CatalogEvent::Item(item)).is_err() {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(true);
            }
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("Failed to wait for yt-dlp: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first = stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("yt-dlp request failed");
        return Err(first.trim().to_string());
    }
    if !any {
        return Err("No tracks returned by yt-dlp".to_string());
    }
    Ok(true)
}

fn fetch_video_metadata(id: &str) -> (String, String, Option<String>) {
    let watch_url = format!("https://www.youtube.com/watch?v={id}");
    let fallback_title = format!("YouTube track ({id})");
    let fallback_thumb = format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg");
    let out = tools::tool_command("curl")
        .args([
            "-sfL",
            "--max-time",
            "8",
            "-A",
            YT_UA,
            "--get",
            "--data-urlencode",
            &format!("url={watch_url}"),
            "--data-urlencode",
            "format=json",
            "https://www.youtube.com/oembed",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(out) = out {
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) {
                let title = val
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&fallback_title)
                    .to_string();
                let artist = val
                    .get("author_name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("YouTube")
                    .to_string();
                let thumb = val
                    .get("thumbnail_url")
                    .and_then(Value::as_str)
                    .filter(|s| s.starts_with("http"))
                    .map(str::to_string)
                    .or_else(|| Some(fallback_thumb));
                return (title, artist, thumb);
            }
        }
    }
    (fallback_title, "YouTube".to_string(), Some(fallback_thumb))
}

fn yt_direct_worker(tx: Sender<CatalogEvent>, id: String) {
    let (title, artist, thumbnail) = fetch_video_metadata(&id);
    let item = CatalogItem {
        provider: Provider::YouTube,
        kind: CatalogKind::Track,
        id: id.clone(),
        title,
        subtitle: artist,
        duration: None,
        item_count: None,
        followers: None,
        url: format!("https://music.youtube.com/watch?v={id}"),
        thumbnail,
    };
    if tx.send(CatalogEvent::Item(item)).is_ok() {
        let _ = tx.send(CatalogEvent::PageDone { next: None });
    }
}

fn yt_search_worker(tx: Sender<CatalogEvent>, query: String) {
    let mut seen = HashSet::new();
    let mut next: Option<PageCursor> = None;

    if let Ok(val) = yt_post("search", json!({ "query": query })) {
        let mut buckets = Buckets::default();
        walk_categorized(&val, None, &mut buckets);
        let Buckets {
            card,
            artists,
            playlists,
            albums,
            ..
        } = buckets;
        let mut ordered: Vec<CatalogItem> = Vec::new();
        let mut card_artists: Vec<CatalogItem> = Vec::new();
        if let Some(card) = card {
            card_artists.push(card);
        }
        card_artists.extend(artists);
        ordered.extend(card_artists.into_iter().take(3));
        ordered.extend(playlists.into_iter().take(3));
        ordered.extend(albums.into_iter().take(2));
        if !send_items_unique(&tx, ordered, &mut seen) {
            return;
        }
    }

    let mut songs_ok = false;
    if let Ok(val) = yt_post("search", json!({ "query": query, "params": SONGS_PARAMS })) {
        songs_ok = true;
        let mut buckets = Buckets::default();
        walk_categorized(&val, Some("Songs"), &mut buckets);
        let Buckets { songs, tokens, .. } = buckets;
        if !send_items_unique(&tx, songs, &mut seen) {
            return;
        }
        next = tokens
            .into_iter()
            .next()
            .map(|token| PageCursor::YouTubeContinuation {
                is_search: true,
                token,
            });
    }

    let mut fallback_err: Option<String> = None;
    let mut streamed = !seen.is_empty();
    if !songs_ok {
        let target = format!("ytsearch20:{}", query.trim());
        match yt_dlp_stream(&tx, &target, 20) {
            Ok(any) => streamed |= any,
            Err(err) => fallback_err = Some(err),
        }
    }

    if !streamed {
        match fallback_err {
            Some(err) => send_error(&tx, format!("YouTube Music search failed: {err}")),
            None => send_error(&tx, "No YouTube Music results found"),
        }
        return;
    }
    let _ = tx.send(CatalogEvent::PageDone { next });
}

fn browse_fallback_urls(
    browse_id: &str,
    kind_hint: CatalogKind,
    url_hint: Option<String>,
) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    let mut push = |u: String| {
        if u.starts_with("http") && !urls.iter().any(|x| x == &u) {
            urls.push(u);
        }
    };
    if let Some(hint) = url_hint {
        push(hint);
    }
    if let Some(list) = browse_id.strip_prefix("VL") {
        push(format!("https://music.youtube.com/playlist?list={list}"));
    } else if browse_id.starts_with("UC") {
        push(format!("https://music.youtube.com/channel/{browse_id}"));
        push(format!(
            "https://www.youtube.com/channel/{browse_id}/videos"
        ));
    } else if browse_id.starts_with("MPREb_") {
        push(format!("https://music.youtube.com/browse/{browse_id}"));
        push(format!(
            "https://music.youtube.com/playlist?list={browse_id}"
        ));
    } else if browse_id.starts_with("MPLA") {
        push(format!("https://music.youtube.com/browse/{browse_id}"));
    } else if kind_hint == CatalogKind::Playlist {
        push(format!(
            "https://music.youtube.com/playlist?list={browse_id}"
        ));
    } else {
        push(format!("https://music.youtube.com/browse/{browse_id}"));
    }
    urls
}

fn yt_fallback_urls_worker(tx: Sender<CatalogEvent>, urls: Vec<String>, empty_msg: &str) {
    let mut last_err = String::new();
    for url in urls {
        match yt_dlp_stream(&tx, &url, 500) {
            Ok(_) => {
                let _ = tx.send(CatalogEvent::PageDone { next: None });
                return;
            }
            Err(err) => last_err = err,
        }
    }
    if last_err.is_empty() {
        send_error(&tx, empty_msg);
    } else {
        send_error(&tx, format!("YouTube Music unavailable: {last_err}"));
    }
}

fn yt_collection_worker(
    tx: Sender<CatalogEvent>,
    browse_id: String,
    fallback_url: Option<String>,
    kind_hint: CatalogKind,
) {
    if let Ok(val) = yt_post("browse", json!({ "browseId": browse_id })) {
        let mut page = parse_page(&val);
        if matches!(kind_hint, CatalogKind::Album | CatalogKind::Playlist) {
            page.items.retain(|item| item.is_track());
        }
        if !page.items.is_empty() {
            if !send_items(&tx, page.items) {
                return;
            }
            let next =
                page.tokens
                    .into_iter()
                    .next()
                    .map(|token| PageCursor::YouTubeContinuation {
                        token,
                        is_search: false,
                    });
            let _ = tx.send(CatalogEvent::PageDone { next });
            return;
        }
    }
    let urls = browse_fallback_urls(&browse_id, kind_hint, fallback_url);
    yt_fallback_urls_worker(tx, urls, "No tracks found on YouTube Music");
}

fn yt_artist_worker(tx: Sender<CatalogEvent>, artist_id: String, fallback_url: Option<String>) {
    if let Ok(val) = yt_post("browse", json!({ "browseId": artist_id })) {
        let mut buckets = Buckets::default();
        walk_categorized(&val, None, &mut buckets);
        let Buckets {
            songs,
            albums,
            tokens,
            ..
        } = buckets;
        let mut seen = HashSet::new();
        let mut ordered: Vec<CatalogItem> = Vec::new();
        ordered.extend(songs);
        ordered.extend(albums);
        if !send_items_unique(&tx, ordered, &mut seen) {
            return;
        }
        if !seen.is_empty() {
            let more = find_labeled_browse(&val, "more songs")
                .or_else(|| find_shelf_browse(&val, "songs"));
            let next = more
                .map(|browse_id| PageCursor::YouTubeBrowse { browse_id })
                .or_else(|| {
                    tokens
                        .into_iter()
                        .next()
                        .map(|token| PageCursor::YouTubeContinuation {
                            token,
                            is_search: false,
                        })
                });
            let _ = tx.send(CatalogEvent::PageDone { next });
            return;
        }
    }
    let urls = browse_fallback_urls(&artist_id, CatalogKind::Artist, fallback_url);
    yt_fallback_urls_worker(tx, urls, "No tracks found for this artist");
}

fn yt_url_fallback_worker(tx: Sender<CatalogEvent>, url: String) {
    yt_fallback_urls_worker(tx, vec![url], "No YouTube Music results found");
}

fn yt_page_worker(tx: Sender<CatalogEvent>, cursor: PageCursor) {
    match cursor {
        PageCursor::YouTubeContinuation { token, is_search } => {
            let ep = if is_search { "search" } else { "browse" };
            let mut current = token;
            for _ in 0..3 {
                match yt_post(ep, json!({ "continuation": current })) {
                    Ok(val) => {
                        let page = parse_page(&val);
                        let next_token = page.tokens.into_iter().find(|t| t != &current);
                        if !page.items.is_empty() {
                            if !send_items(&tx, page.items) {
                                return;
                            }
                            let next = next_token
                                .map(|token| PageCursor::YouTubeContinuation { token, is_search });
                            let _ = tx.send(CatalogEvent::PageDone { next });
                            return;
                        }
                        if let Some(next) = next_token {
                            current = next;
                            continue;
                        }
                        let _ = tx.send(CatalogEvent::PageDone { next: None });
                        return;
                    }
                    Err(err) => {
                        send_error(&tx, format!("YouTube Music page failed: {err}"));
                        return;
                    }
                }
            }
            let _ = tx.send(CatalogEvent::PageDone { next: None });
        }
        PageCursor::YouTubeBrowse { browse_id } => {
            yt_collection_worker(tx, browse_id, None, CatalogKind::Playlist);
        }
        _ => send_error(&tx, "Wrong cursor provider for YouTube Music"),
    }
}

pub fn spawn_yt_search_stream(
    query: String,
    cursor: Option<PageCursor>,
) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(cursor) = cursor {
            yt_page_worker(tx, cursor);
            return;
        }
        let q = query.trim().to_string();
        if q.is_empty() {
            send_error(&tx, "Empty YouTube Music search query");
            return;
        }
        if is_youtube_url(&q) {
            match parse_youtube_url(&q) {
                Some(YtTarget::Track { id }) => yt_direct_worker(tx, id),
                Some(YtTarget::Playlist { list_id, is_album }) => {
                    let browse_id = if list_id.starts_with("VL") {
                        list_id
                    } else {
                        format!("VL{list_id}")
                    };
                    let kind = if is_album {
                        CatalogKind::Album
                    } else {
                        CatalogKind::Playlist
                    };
                    let raw_list = browse_id.strip_prefix("VL").unwrap_or(&browse_id);
                    let hint = format!("https://music.youtube.com/playlist?list={raw_list}");
                    yt_collection_worker(tx, browse_id, Some(hint), kind);
                }
                Some(YtTarget::Album { browse_id }) => {
                    let hint = format!("https://music.youtube.com/browse/{browse_id}");
                    yt_collection_worker(tx, browse_id, Some(hint), CatalogKind::Album);
                }
                Some(YtTarget::Artist { id }) => {
                    let hint = if id.starts_with("UC") {
                        Some(format!("https://music.youtube.com/channel/{id}"))
                    } else {
                        None
                    };
                    yt_artist_worker(tx, id, hint);
                }
                Some(YtTarget::OtherUrl(url)) => yt_url_fallback_worker(tx, url),
                None => yt_url_fallback_worker(tx, fallback_url(&q)),
            }
            return;
        }
        yt_search_worker(tx, q);
    });
    rx
}

pub fn spawn_yt_artist_stream(
    artist_id: String,
    cursor: Option<PageCursor>,
) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(cursor) = cursor {
            yt_page_worker(tx, cursor);
            return;
        }
        let id = artist_id.trim().to_string();
        if id.is_empty() {
            send_error(&tx, "Empty YouTube Music artist id");
            return;
        }
        if id.starts_with("http") || id.starts_with('@') {
            yt_url_fallback_worker(tx, fallback_url(&id));
            return;
        }
        let hint = if id.starts_with("UC") {
            Some(format!("https://music.youtube.com/channel/{id}"))
        } else {
            None
        };
        yt_artist_worker(tx, id, hint);
    });
    rx
}

pub fn spawn_yt_collection_stream(
    kind: CatalogKind,
    id: String,
    cursor: Option<PageCursor>,
) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(cursor) = cursor {
            yt_page_worker(tx, cursor);
            return;
        }
        let id = id.trim().to_string();
        if id.is_empty() {
            send_error(&tx, "Empty YouTube Music collection id");
            return;
        }
        if id.starts_with("http") || id.starts_with('@') {
            yt_url_fallback_worker(tx, fallback_url(&id));
            return;
        }
        let browse_id = if id.starts_with("VL")
            || id.starts_with("MPREb_")
            || id.starts_with("UC")
            || id.starts_with("MPLA")
        {
            id
        } else if kind == CatalogKind::Album {
            if id.starts_with("OLAK5uy_") {
                format!("VL{id}")
            } else {
                format!("MPREb_{id}")
            }
        } else {
            format!("VL{id}")
        };
        let hint = if let Some(list) = browse_id.strip_prefix("VL") {
            Some(format!("https://music.youtube.com/playlist?list={list}"))
        } else {
            Some(format!("https://music.youtube.com/browse/{browse_id}"))
        };
        yt_collection_worker(tx, browse_id, hint, kind);
    });
    rx
}

pub fn spawn_yt_page_stream(cursor: PageCursor) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || yt_page_worker(tx, cursor));
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_youtube_urls() {
        assert!(is_youtube_url(
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
        ));
        assert!(is_youtube_url("https://youtu.be/dQw4w9WgXcQ"));
        assert!(is_youtube_url("music.youtube.com/playlist?list=PL123"));
        assert!(!is_youtube_url("https://soundcloud.com/artist/track"));
        assert!(!is_youtube_url("https://notyoutube.com/watch?v=x"));
    }

    #[test]
    fn parses_youtube_targets() {
        assert_eq!(
            parse_youtube_url("https://music.youtube.com/watch?v=abc123"),
            Some(YtTarget::Track {
                id: "abc123".to_string()
            })
        );
        assert_eq!(
            parse_youtube_url("https://youtu.be/xyz"),
            Some(YtTarget::Track {
                id: "xyz".to_string()
            })
        );
        assert_eq!(
            parse_youtube_url("https://music.youtube.com/playlist?list=PL42"),
            Some(YtTarget::Playlist {
                list_id: "PL42".to_string(),
                is_album: false
            })
        );
        assert_eq!(
            parse_youtube_url("https://music.youtube.com/browse/MPREb_album123"),
            Some(YtTarget::Album {
                browse_id: "MPREb_album123".to_string()
            })
        );
    }

    #[test]
    fn parses_innertube_renderers() {
        let val = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicShelfRenderer": {
                                            "title": {"runs": [{"text": "Songs"}]},
                                            "contents": [
                                                {
                                                    "musicResponsiveListItemRenderer": {
                                                        "thumbnail": {
                                                            "musicThumbnailRenderer": {
                                                                "thumbnail": {
                                                                    "thumbnails": [{
                                                                        "url": "https://img.example/1.jpg",
                                                                        "width": 120
                                                                    }]
                                                                }
                                                            }
                                                        },
                                                        "flexColumns": [
                                                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Song One"}]}}},
                                                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist • Album"}]}}}
                                                        ],
                                                        "fixedColumns": [
                                                            {"musicResponsiveListItemFixedColumnRenderer": {"text": {"runs": [{"text": "3:45"}]}}}
                                                        ],
                                                        "playlistItemData": {"videoId": "vid123"}
                                                    }
                                                },
                                                {
                                                    "musicTwoRowItemRenderer": {
                                                        "title": {"runs": [{"text": "Great Album"}]},
                                                        "subtitle": {"runs": [{"text": "Album • Artist"}]},
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "MPREb_abc",
                                                                "canonicalBaseUrl": "/playlist?list=OLAK5uy_abc"
                                                            }
                                                        }
                                                    }
                                                }
                                            ],
                                            "continuations": [{
                                                "nextContinuationData": {"continuation": "tok-page-2"}
                                            }]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let page = parse_page(&val);
        assert_eq!(page.tokens, vec!["tok-page-2".to_string()]);
        assert_eq!(page.items.len(), 2);
        let track = &page.items[0];
        assert_eq!(track.kind, CatalogKind::Track);
        assert_eq!(track.title, "Song One");
        assert_eq!(track.subtitle, "Artist · Album");
        assert_eq!(track.duration, Some(225.0));
        assert_eq!(track.id, "vid123");
        assert_eq!(track.url, "https://music.youtube.com/watch?v=vid123");
        assert_eq!(
            track.thumbnail.as_deref(),
            Some("https://img.example/1.jpg")
        );
        let album = &page.items[1];
        assert_eq!(album.kind, CatalogKind::Album);
        assert_eq!(album.id, "MPREb_abc");
        assert_eq!(album.subtitle, "Artist");
        assert_eq!(
            album.url,
            "https://music.youtube.com/playlist?list=OLAK5uy_abc"
        );
    }
}
