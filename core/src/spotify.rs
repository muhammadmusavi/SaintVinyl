use crate::catalog::{CatalogEvent, CatalogItem, CatalogKind, PageCursor, Provider};
use crate::tools;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const SP_API: &str = "https://api.spotify.com/v1";
const SP_TOKEN_URL: &str = "https://accounts.spotify.com/api/token";

struct CachedToken {
    token: String,
    refresh_at: Instant,
}

static SP_TOKEN: OnceLock<Mutex<Option<CachedToken>>> = OnceLock::new();

fn spotify_config_path() -> PathBuf {
    tools::config_dir().join("spotify.toml")
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_config_file(path: &PathBuf) -> (Option<String>, Option<String>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (None, None);
    };
    let mut client_id = None;
    let mut client_secret = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let mut value = value.trim();
        if let Some(comment) = value.find(" #") {
            value = value[..comment].trim();
        }
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value)
            .trim()
            .to_string();
        if value.is_empty() {
            continue;
        }
        match key {
            "client_id" => client_id = Some(value),
            "client_secret" => client_secret = Some(value),
            _ => {}
        }
    }
    (client_id, client_secret)
}

fn spotify_credentials() -> Result<(String, String), String> {
    let mut client_id = non_empty(std::env::var("SPOTIFY_CLIENT_ID").ok());
    let mut client_secret = non_empty(std::env::var("SPOTIFY_CLIENT_SECRET").ok());
    let path = spotify_config_path();
    if client_id.is_none() || client_secret.is_none() {
        let (file_id, file_secret) = parse_config_file(&path);
        if client_id.is_none() {
            client_id = non_empty(file_id);
        }
        if client_secret.is_none() {
            client_secret = non_empty(file_secret);
        }
    }
    match (client_id, client_secret) {
        (Some(id), Some(secret)) => Ok((id, secret)),
        _ => Err(format!(
            "Spotify keys not configured. Create {} with client_id and client_secret, or set SPOTIFY_CLIENT_ID / SPOTIFY_CLIENT_SECRET.",
            path.display()
        )),
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn curl_stdout(args: &[&str]) -> Option<Vec<u8>> {
    let out = tools::tool_command("curl")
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

fn spotify_token(force_refresh: bool) -> Result<String, String> {
    let cache = SP_TOKEN.get_or_init(|| Mutex::new(None));
    if !force_refresh {
        if let Ok(guard) = cache.lock() {
            if let Some(entry) = guard.as_ref() {
                if Instant::now() < entry.refresh_at {
                    return Ok(entry.token.clone());
                }
            }
        }
    }
    let (client_id, client_secret) = spotify_credentials()?;
    let basic = base64_encode(format!("{client_id}:{client_secret}").as_bytes());
    let auth = format!("Authorization: Basic {basic}");
    let out = tools::tool_command("curl")
        .args([
            "-sS",
            "--max-time",
            "15",
            "-X",
            "POST",
            "-H",
            &auth,
            "-H",
            "Content-Type: application/x-www-form-urlencoded",
            "--data",
            "grant_type=client_credentials",
            SP_TOKEN_URL,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run curl for Spotify auth: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let first = err.lines().next().unwrap_or("network error");
        return Err(format!("Spotify auth failed: {first}"));
    }
    let val: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("Spotify auth returned invalid JSON: {e}"))?;
    let token = val
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Spotify auth returned no access_token".to_string())?
        .to_string();
    let expires = val
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(3600)
        .saturating_sub(60)
        .max(30);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(CachedToken {
            token: token.clone(),
            refresh_at: Instant::now() + Duration::from_secs(expires),
        });
    }
    Ok(token)
}

fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn sp_get_json(url: &str) -> Result<Value, String> {
    let mut last_err = String::new();
    for attempt in 0..2 {
        let token = spotify_token(attempt > 0)?;
        let auth = format!("Authorization: Bearer {token}");
        if let Some(bytes) = curl_stdout(&["-sfL", "--max-time", "15", "-H", &auth, url]) {
            return serde_json::from_slice(&bytes)
                .map_err(|e| format!("Spotify returned invalid JSON: {e}"));
        }
        last_err = if attempt == 0 {
            "Spotify API request failed (retrying with a fresh token)".to_string()
        } else {
            "Spotify API request failed".to_string()
        };
    }
    Err(last_err)
}

fn sp_get_query(base: &str, pairs: &[(&str, &str)]) -> Result<Value, String> {
    let mut url = base.to_string();
    for (i, (key, value)) in pairs.iter().enumerate() {
        url.push(if i == 0 { '?' } else { '&' });
        url.push_str(key);
        url.push('=');
        url.push_str(&url_encode(value));
    }
    sp_get_json(&url)
}

fn join_artists(val: &Value) -> String {
    val.get("artists")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Spotify".to_string())
}

fn pick_image(val: &Value) -> Option<String> {
    val.get("images").and_then(Value::as_array).and_then(|arr| {
        arr.iter()
            .filter_map(|img| {
                let url = img.get("url").and_then(Value::as_str)?;
                let w = img.get("width").and_then(Value::as_u64).unwrap_or(0);
                Some((w, url.to_string()))
            })
            .max_by_key(|(w, _)| *w)
            .map(|(_, u)| u)
    })
}

fn spotify_url(kind: &str, id: &str) -> String {
    format!("https://open.spotify.com/{kind}/{id}")
}

fn sp_catalog_track(val: &Value, album_ctx: Option<&Value>) -> Option<CatalogItem> {
    if val
        .get("is_local")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    if val.get("type").and_then(Value::as_str) == Some("episode") {
        return None;
    }
    let id = val
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let title = val
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let artist = join_artists(val);
    let duration = val
        .get("duration_ms")
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0)
        .map(|d| d / 1000.0);
    let album = val.get("album").or(album_ctx);
    let thumbnail = album.and_then(pick_image);
    let url = val
        .get("external_urls")
        .and_then(|u| u.get("spotify"))
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .map(str::to_string)
        .unwrap_or_else(|| spotify_url("track", &id));
    Some(CatalogItem {
        provider: Provider::Spotify,
        kind: CatalogKind::Track,
        id,
        title: title.clone(),
        subtitle: artist.clone(),
        duration,
        item_count: None,
        followers: None,
        url,
        thumbnail,
        match_query: Some(format!("{artist} - {title} audio")),
    })
}

fn sp_catalog_artist(val: &Value) -> Option<CatalogItem> {
    let id = val
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let name = val
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let followers = val
        .get("followers")
        .and_then(|f| f.get("total"))
        .and_then(Value::as_u64);
    let url = val
        .get("external_urls")
        .and_then(|u| u.get("spotify"))
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .map(str::to_string)
        .unwrap_or_else(|| spotify_url("artist", &id));
    Some(CatalogItem {
        provider: Provider::Spotify,
        kind: CatalogKind::Artist,
        id,
        title: name.clone(),
        subtitle: followers
            .map(|f| format!("{} followers", crate::catalog::compact_number(f)))
            .unwrap_or_default(),
        duration: None,
        item_count: None,
        followers,
        url,
        thumbnail: pick_image(val),
        match_query: None,
    })
}

fn sp_catalog_playlist(val: &Value) -> Option<CatalogItem> {
    let id = val
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let title = val
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let owner = val
        .get("owner")
        .and_then(|o| o.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Spotify")
        .to_string();
    let count = val
        .get("tracks")
        .and_then(|t| t.get("total"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let url = val
        .get("external_urls")
        .and_then(|u| u.get("spotify"))
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .map(str::to_string)
        .unwrap_or_else(|| spotify_url("playlist", &id));
    Some(CatalogItem {
        provider: Provider::Spotify,
        kind: CatalogKind::Playlist,
        id,
        title,
        subtitle: owner,
        duration: None,
        item_count: count,
        followers: None,
        url,
        thumbnail: pick_image(val),
        match_query: None,
    })
}

fn sp_catalog_album(val: &Value) -> Option<CatalogItem> {
    let id = val
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let title = val
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let count = val
        .get("total_tracks")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let url = val
        .get("external_urls")
        .and_then(|u| u.get("spotify"))
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .map(str::to_string)
        .unwrap_or_else(|| spotify_url("album", &id));
    Some(CatalogItem {
        provider: Provider::Spotify,
        kind: CatalogKind::Album,
        id,
        title,
        subtitle: join_artists(val),
        duration: None,
        item_count: count,
        followers: None,
        url,
        thumbnail: pick_image(val),
        match_query: None,
    })
}

fn sp_emit_array(
    tx: &Sender<CatalogEvent>,
    val: &Value,
    key: &str,
    parser: fn(&Value) -> Option<CatalogItem>,
) -> bool {
    let mut sent = false;
    if let Some(arr) = val.get(key).and_then(Value::as_array) {
        for raw in arr {
            if let Some(item) = parser(raw) {
                sent = true;
                if tx.send(CatalogEvent::Item(item)).is_err() {
                    return sent;
                }
            }
        }
    }
    sent
}

fn sp_direct_worker(tx: Sender<CatalogEvent>, kind: CatalogKind, id: String) {
    match kind {
        CatalogKind::Track => {
            let url = format!("{SP_API}/tracks/{id}");
            match sp_get_json(&url) {
                Ok(val) => {
                    if let Some(item) = sp_catalog_track(&val, None) {
                        let _ = tx.send(CatalogEvent::Item(item));
                        let _ = tx.send(CatalogEvent::PageDone { next: None });
                    } else {
                        let _ = tx.send(CatalogEvent::Error(
                            "Spotify track has no playable metadata".to_string(),
                        ));
                    }
                }
                Err(err) => {
                    let _ = tx.send(CatalogEvent::Error(err));
                }
            }
        }
        CatalogKind::Artist => sp_artist_first(tx, id),
        CatalogKind::Playlist | CatalogKind::Album => sp_collection_first(tx, kind, id),
    }
}

fn sp_search_worker(tx: Sender<CatalogEvent>, query: String) {
    let url = format!("{SP_API}/search");
    let val = match sp_get_query(
        &url,
        &[
            ("q", &query),
            ("type", "artist,playlist,album,track"),
            ("limit", "15"),
        ],
    ) {
        Ok(v) => v,
        Err(err) => {
            let _ = tx.send(CatalogEvent::Error(err));
            return;
        }
    };
    let mut any = false;
    if let Some(artists) = val
        .get("artists")
        .and_then(|a| a.get("items"))
        .and_then(Value::as_array)
    {
        let mut parsed: Vec<CatalogItem> = artists.iter().filter_map(sp_catalog_artist).collect();
        parsed.sort_by(|a, b| b.followers.cmp(&a.followers));
        for item in parsed.into_iter().take(3) {
            any = true;
            if tx.send(CatalogEvent::Item(item)).is_err() {
                return;
            }
        }
    }
    if let Some(playlists) = val
        .get("playlists")
        .and_then(|p| p.get("items"))
        .and_then(Value::as_array)
    {
        for item in playlists.iter().filter_map(sp_catalog_playlist).take(3) {
            any = true;
            if tx.send(CatalogEvent::Item(item)).is_err() {
                return;
            }
        }
    }
    if let Some(albums) = val
        .get("albums")
        .and_then(|a| a.get("items"))
        .and_then(Value::as_array)
    {
        for item in albums.iter().filter_map(sp_catalog_album).take(3) {
            any = true;
            if tx.send(CatalogEvent::Item(item)).is_err() {
                return;
            }
        }
    }
    let tracks = val.get("tracks");
    if let Some(items) = tracks
        .and_then(|t| t.get("items"))
        .and_then(Value::as_array)
    {
        for item in items.iter().filter_map(|t| sp_catalog_track(t, None)) {
            any = true;
            if tx.send(CatalogEvent::Item(item)).is_err() {
                return;
            }
        }
    }
    if !any {
        let _ = tx.send(CatalogEvent::Error(
            "No Spotify results for this query".to_string(),
        ));
        return;
    }
    let next = tracks
        .and_then(|t| t.get("next"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| PageCursor::SpotifyOffset {
            endpoint: "search-tracks".to_string(),
            next_url: Some(s.to_string()),
        });
    let _ = tx.send(CatalogEvent::PageDone { next });
}

fn sp_artist_first(tx: Sender<CatalogEvent>, artist_id: String) {
    let mut any = false;
    let top_url = format!("{SP_API}/artists/{artist_id}/top-tracks");
    if let Ok(val) = sp_get_query(&top_url, &[("market", "US")]) {
        if sp_emit_array(&tx, &val, "tracks", |v| sp_catalog_track(v, None)) {
            any = true;
        }
    }
    let albums_url = format!("{SP_API}/artists/{artist_id}/albums");
    let mut next = None;
    match sp_get_query(
        &albums_url,
        &[
            ("include_groups", "album,single"),
            ("limit", "15"),
            ("market", "US"),
        ],
    ) {
        Ok(val) => {
            if sp_emit_array(&tx, &val, "items", sp_catalog_album) {
                any = true;
            }
            next = val
                .get("next")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| PageCursor::SpotifyOffset {
                    endpoint: "artist-albums".to_string(),
                    next_url: Some(s.to_string()),
                });
        }
        Err(err) => {
            if !any {
                let _ = tx.send(CatalogEvent::Error(err));
                return;
            }
        }
    }
    if !any {
        let _ = tx.send(CatalogEvent::Error(
            "No tracks or albums found for this artist".to_string(),
        ));
        return;
    }
    let _ = tx.send(CatalogEvent::PageDone { next });
}

fn sp_collection_first(tx: Sender<CatalogEvent>, kind: CatalogKind, id: String) {
    match kind {
        CatalogKind::Playlist => {
            let url = format!("{SP_API}/playlists/{id}/tracks");
            let val = match sp_get_query(&url, &[("limit", "20"), ("offset", "0")]) {
                Ok(v) => v,
                Err(err) => {
                    let _ = tx.send(CatalogEvent::Error(err));
                    return;
                }
            };
            let mut any = false;
            if let Some(items) = val.get("items").and_then(Value::as_array) {
                for raw in items {
                    if let Some(track) = raw.get("track") {
                        if let Some(item) = sp_catalog_track(track, None) {
                            any = true;
                            if tx.send(CatalogEvent::Item(item)).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            if !any {
                let _ = tx.send(CatalogEvent::Error("Spotify playlist is empty".to_string()));
                return;
            }
            let next = val
                .get("next")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| PageCursor::SpotifyOffset {
                    endpoint: "playlist-items".to_string(),
                    next_url: Some(s.to_string()),
                });
            let _ = tx.send(CatalogEvent::PageDone { next });
        }
        CatalogKind::Album => {
            let album_url = format!("{SP_API}/albums/{id}");
            let album_val = sp_get_json(&album_url).ok();
            let tracks_url = format!("{SP_API}/albums/{id}/tracks");
            let val = match sp_get_query(&tracks_url, &[("limit", "20"), ("offset", "0")]) {
                Ok(v) => v,
                Err(err) => {
                    let _ = tx.send(CatalogEvent::Error(err));
                    return;
                }
            };
            let mut any = false;
            if let Some(items) = val.get("items").and_then(Value::as_array) {
                for raw in items {
                    if let Some(item) = sp_catalog_track(raw, album_val.as_ref()) {
                        any = true;
                        if tx.send(CatalogEvent::Item(item)).is_err() {
                            return;
                        }
                    }
                }
            }
            if !any {
                let _ = tx.send(CatalogEvent::Error(
                    "Spotify album has no playable tracks".to_string(),
                ));
                return;
            }
            let next = val
                .get("next")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| PageCursor::SpotifyOffset {
                    endpoint: "album-items".to_string(),
                    next_url: Some(s.to_string()),
                });
            let _ = tx.send(CatalogEvent::PageDone { next });
        }
        _ => {}
    }
}

fn sp_page_worker(tx: Sender<CatalogEvent>, cursor: PageCursor) {
    let PageCursor::SpotifyOffset { endpoint, next_url } = cursor else {
        let _ = tx.send(CatalogEvent::Error(
            "Wrong cursor provider for Spotify".to_string(),
        ));
        return;
    };
    let Some(url) = next_url else {
        let _ = tx.send(CatalogEvent::PageDone { next: None });
        return;
    };
    let val = match sp_get_json(&url) {
        Ok(v) => v,
        Err(err) => {
            let _ = tx.send(CatalogEvent::Error(err));
            return;
        }
    };
    let mut any = false;
    match endpoint.as_str() {
        "search-tracks" => {
            if let Some(items) = val
                .get("tracks")
                .and_then(|t| t.get("items"))
                .and_then(Value::as_array)
            {
                for item in items.iter().filter_map(|t| sp_catalog_track(t, None)) {
                    any = true;
                    if tx.send(CatalogEvent::Item(item)).is_err() {
                        return;
                    }
                }
            }
        }
        "artist-albums" => {
            if sp_emit_array(&tx, &val, "items", sp_catalog_album) {
                any = true;
            }
        }
        "playlist-items" => {
            if let Some(items) = val.get("items").and_then(Value::as_array) {
                for raw in items {
                    if let Some(track) = raw.get("track") {
                        if let Some(item) = sp_catalog_track(track, None) {
                            any = true;
                            if tx.send(CatalogEvent::Item(item)).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        }
        "album-items" => {
            if let Some(items) = val.get("items").and_then(Value::as_array) {
                for item in items.iter().filter_map(|t| sp_catalog_track(t, None)) {
                    any = true;
                    if tx.send(CatalogEvent::Item(item)).is_err() {
                        return;
                    }
                }
            }
        }
        _ => {}
    }
    if !any {
        let _ = tx.send(CatalogEvent::Error(
            "Spotify returned an empty page".to_string(),
        ));
        return;
    }
    let next_val = if endpoint == "search-tracks" {
        val.get("tracks").and_then(|t| t.get("next"))
    } else {
        val.get("next")
    };
    let next = next_val
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| PageCursor::SpotifyOffset {
            endpoint,
            next_url: Some(s.to_string()),
        });
    let _ = tx.send(CatalogEvent::PageDone { next });
}

pub fn is_spotify_url(s: &str) -> bool {
    let t = s.trim().to_ascii_lowercase();
    t.starts_with("spotify:")
        || t.starts_with("https://open.spotify.com/")
        || t.starts_with("http://open.spotify.com/")
}

pub fn parse_spotify_url(s: &str) -> Option<(CatalogKind, String)> {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("spotify:") {
        let mut parts = rest.split(':');
        let kind = parts.next()?;
        let id = parts.next()?;
        let kind = match kind {
            "track" => CatalogKind::Track,
            "album" => CatalogKind::Album,
            "playlist" => CatalogKind::Playlist,
            "artist" => CatalogKind::Artist,
            _ => return None,
        };
        if id.is_empty() {
            return None;
        }
        return Some((kind, id.to_string()));
    }
    let no_query = t.split(['?', '#']).next().unwrap_or(t);
    let parts: Vec<&str> = no_query.split('/').filter(|p| !p.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        let kind = match *part {
            "track" => CatalogKind::Track,
            "album" => CatalogKind::Album,
            "playlist" => CatalogKind::Playlist,
            "artist" => CatalogKind::Artist,
            _ => continue,
        };
        let id = parts.get(i + 1)?;
        if id.is_empty() {
            return None;
        }
        return Some((kind, id.to_string()));
    }
    None
}

pub fn spawn_sp_search_stream(
    query: String,
    cursor: Option<PageCursor>,
) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(cursor) = cursor {
            sp_page_worker(tx, cursor);
            return;
        }
        let q = query.trim().to_string();
        if q.is_empty() {
            let _ = tx.send(CatalogEvent::Error(
                "Empty Spotify search query".to_string(),
            ));
            return;
        }
        if let Some((kind, id)) = parse_spotify_url(&q) {
            sp_direct_worker(tx, kind, id);
        } else {
            sp_search_worker(tx, q);
        }
    });
    rx
}

pub fn spawn_sp_artist_stream(
    artist_id: String,
    cursor: Option<PageCursor>,
) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(cursor) = cursor {
            sp_page_worker(tx, cursor);
        } else {
            sp_artist_first(tx, artist_id);
        }
    });
    rx
}

pub fn spawn_sp_collection_stream(
    kind: CatalogKind,
    id: String,
    cursor: Option<PageCursor>,
) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(cursor) = cursor {
            sp_page_worker(tx, cursor);
        } else {
            sp_collection_first(tx, kind, id);
        }
    });
    rx
}

pub fn spawn_sp_page_stream(cursor: PageCursor) -> mpsc::Receiver<CatalogEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || sp_page_worker(tx, cursor));
    rx
}
