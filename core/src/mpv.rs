use crate::tools::tool_command;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::io::{BufRead, BufReader, ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

#[derive(Clone, Debug)]
pub struct MpvSnapshot {
    pub time: f64,
    pub duration: f64,
    pub paused: bool,
    pub idle: bool,
    pub volume: f64,
    pub muted: bool,
    pub eof_count: usize,
    pub error: Option<String>,
    pub playlist_pos: i64,
    pub playlist_count: usize,
}

struct MpvState {
    time: f64,
    duration: f64,
    paused: bool,
    idle: bool,
    volume: f64,
    muted: bool,
    eof_count: usize,
    error: Option<String>,
    playlist_pos: i64,
    playlist_count: usize,
}

pub struct MpvBackend {
    tmpdir: PathBuf,
    child: Child,
    #[cfg(unix)]
    writer: Arc<Mutex<UnixStream>>,
    #[cfg(windows)]
    writer_tx: std::sync::mpsc::Sender<String>,
    state: Arc<Mutex<MpvState>>,
    stop_flag: Arc<AtomicBool>,
    req_id: Mutex<u64>,
}

impl MpvBackend {
    pub fn new(cookies_browser: Option<&str>) -> Result<Self, String> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmpdir =
            std::env::temp_dir().join(format!("vinyl_rs_{}_{}", std::process::id(), stamp));
        fs::create_dir_all(&tmpdir).map_err(|e| format!("Failed to create temp dir: {e}"))?;

        #[cfg(unix)]
        let ipc_path = tmpdir.join("mpv.sock");
        #[cfg(windows)]
        let ipc_path = PathBuf::from(format!(
            r"\\.\pipe\saintvinyl_{}_{}",
            std::process::id(),
            stamp
        ));

        let mut cmd = tool_command("mpv");
        cmd.args([
            "--no-video",
            "--no-terminal",
            "--idle=yes",
            "--audio-display=no",
            "--really-quiet",
            "--no-config",
            "--ytdl=yes",
            "--ytdl-format=bestaudio/best",
            "--prefetch-playlist=yes",
            "--gapless-audio=yes",
            "--cache=yes",
            "--cache-secs=20",
            "--demuxer-max-bytes=4MiB",
            "--volume=80",
        ]);
        cmd.arg(format!("--input-ipc-server={}", ipc_path.display()));
        if let Some(browser) = cookies_browser {
            cmd.arg(format!("--ytdl-raw-options=cookies-from-browser={browser}"));
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(|e| {
            let _ = fs::remove_dir_all(&tmpdir);
            if e.kind() == std::io::ErrorKind::NotFound {
                "mpv not found! Install mpv (e.g. sudo pacman -S mpv, brew install mpv, or place mpv.exe next to saintvinyl.exe)".to_string()
            } else {
                format!("Failed to start mpv: {e}")
            }
        })?;

        let state = Arc::new(Mutex::new(MpvState {
            time: 0.0,
            duration: 0.0,
            paused: true,
            idle: true,
            volume: 80.0,
            muted: false,
            eof_count: 0,
            error: None,
            playlist_pos: -1,
            playlist_count: 0,
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));

        #[cfg(unix)]
        let writer = {
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline && !ipc_path.exists() {
                thread::sleep(Duration::from_millis(25));
            }
            if !ipc_path.exists() {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir_all(&tmpdir);
                return Err("Timed out waiting for mpv IPC socket.".to_string());
            }

            let stream = UnixStream::connect(&ipc_path).map_err(|e| {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir_all(&tmpdir);
                format!("Failed to connect to mpv socket: {e}")
            })?;
            stream
                .set_read_timeout(Some(Duration::from_millis(250)))
                .ok();
            let reader_stream = stream.try_clone().map_err(|e| {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir_all(&tmpdir);
                format!("Failed to clone mpv socket: {e}")
            })?;

            let st_clone = Arc::clone(&state);
            let stop_clone = Arc::clone(&stop_flag);
            thread::spawn(move || {
                let mut reader = BufReader::new(reader_stream);
                let mut line = String::new();
                while !stop_clone.load(Ordering::Relaxed) {
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            if let Ok(val) = serde_json::from_str::<Value>(&line) {
                                handle_event(&val, &st_clone);
                            }
                            line.clear();
                        }
                        Err(e)
                            if e.kind() == ErrorKind::WouldBlock
                                || e.kind() == ErrorKind::TimedOut =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            });
            Arc::new(Mutex::new(stream))
        };

        #[cfg(windows)]
        let writer_tx = {
            use windows_sys::Win32::Foundation::{
                CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
            };
            use windows_sys::Win32::Storage::FileSystem::{
                CreateFileW, ReadFile, WriteFile, OPEN_EXISTING,
            };
            use windows_sys::Win32::System::Pipes::PeekNamedPipe;

            let wide: Vec<u16> = ipc_path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let deadline = Instant::now() + Duration::from_secs(4);
            let mut handle = INVALID_HANDLE_VALUE;
            while Instant::now() < deadline {
                let h = unsafe {
                    CreateFileW(
                        wide.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        std::ptr::null(),
                        OPEN_EXISTING,
                        0,
                        std::ptr::null_mut(),
                    )
                };
                if h != INVALID_HANDLE_VALUE {
                    handle = h;
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            if handle == INVALID_HANDLE_VALUE {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir_all(&tmpdir);
                return Err("Timed out waiting for mpv IPC pipe.".to_string());
            }

            let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
            let stop_clone = Arc::clone(&stop_flag);
            let st_clone = Arc::clone(&state);
            let handle_val = handle as usize;
            thread::spawn(move || {
                let handle = handle_val as windows_sys::Win32::Foundation::HANDLE;
                let mut pending: Vec<u8> = Vec::new();
                let mut read_buf = [0u8; 4096];
                while !stop_clone.load(Ordering::Relaxed) {
                    while let Ok(payload) = cmd_rx.try_recv() {
                        let bytes = payload.as_bytes();
                        let mut written: u32 = 0;
                        let ok = unsafe {
                            WriteFile(
                                handle,
                                bytes.as_ptr(),
                                bytes.len() as u32,
                                &mut written,
                                std::ptr::null_mut(),
                            )
                        };
                        if ok == 0 {
                            break;
                        }
                    }

                    let mut avail: u32 = 0;
                    let peek = unsafe {
                        PeekNamedPipe(
                            handle,
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null_mut(),
                            &mut avail,
                            std::ptr::null_mut(),
                        )
                    };
                    if peek != 0 && avail > 0 {
                        let to_read = avail.min(read_buf.len() as u32);
                        let mut got: u32 = 0;
                        let ok = unsafe {
                            ReadFile(
                                handle,
                                read_buf.as_mut_ptr(),
                                to_read,
                                &mut got,
                                std::ptr::null_mut(),
                            )
                        };
                        if ok != 0 && got > 0 {
                            pending.extend_from_slice(&read_buf[..got as usize]);
                            while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                                let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                                if let Ok(line) = std::str::from_utf8(&line_bytes) {
                                    if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
                                        handle_event(&val, &st_clone);
                                    }
                                }
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(12));
                }
                unsafe {
                    CloseHandle(handle);
                }
            });
            cmd_tx
        };

        let backend = Self {
            tmpdir,
            child,
            #[cfg(unix)]
            writer,
            #[cfg(windows)]
            writer_tx,
            state,
            stop_flag,
            req_id: Mutex::new(1),
        };

        for (id, prop) in [
            (1, "playback-time"),
            (2, "duration"),
            (3, "pause"),
            (4, "volume"),
            (5, "mute"),
            (6, "idle-active"),
            (7, "playlist-pos"),
            (8, "playlist-count"),
        ] {
            backend.send(json!(["observe_property", id, prop]));
        }

        Ok(backend)
    }

    fn send(&self, command: Value) {
        let id = {
            let mut g = self.req_id.lock().unwrap_or_else(|e| e.into_inner());
            let cur = *g;
            *g += 1;
            cur
        };
        let payload = format!("{}\n", json!({ "command": command, "request_id": id }));
        #[cfg(unix)]
        {
            if let Ok(mut w) = self.writer.lock() {
                let _ = w.write_all(payload.as_bytes());
                let _ = w.flush();
            }
        }
        #[cfg(windows)]
        {
            let _ = self.writer_tx.send(payload);
        }
    }

    pub fn load(&self, target: &str) {
        if let Ok(mut st) = self.state.lock() {
            st.time = 0.0;
            st.duration = 0.0;
            st.idle = false;
            st.paused = false;
            st.error = None;
            st.playlist_pos = 0;
            st.playlist_count = 1;
        }
        self.send(json!(["loadfile", target, "replace"]));
        self.send(json!(["set_property", "pause", false]));
    }

    pub fn stop(&self) {
        self.send(json!(["stop"]));
        if let Ok(mut st) = self.state.lock() {
            st.idle = true;
            st.paused = true;
            st.time = 0.0;
            st.duration = 0.0;
            st.playlist_pos = -1;
        }
    }

    pub fn toggle_pause(&self) {
        self.send(json!(["cycle", "pause"]));
    }

    pub fn seek(&self, delta: f64) {
        self.send(json!(["seek", delta, "relative"]));
    }

    pub fn set_volume(&self, vol: f64) {
        self.send(json!(["set_property", "volume", vol.clamp(0.0, 130.0)]));
    }

    pub fn toggle_mute(&self) {
        self.send(json!(["cycle", "mute"]));
    }

    /// Append a URL to mpv's internal playlist (for prefetching the next track).
    pub fn append_url(&self, url: &str) {
        self.send(json!(["loadfile", url, "append"]));
    }

    /// Immediately jump to the next mpv playlist entry (skip to prefetched track).
    pub fn playlist_next(&self) {
        self.send(json!(["playlist-next", "force"]));
    }

    pub fn set_paused(&self, paused: bool) {
        self.send(json!(["set_property", "pause", paused]));
    }

    pub fn remove_playlist_index(&self, idx: usize) {
        self.send(json!(["playlist-remove", idx]));
    }

    /// Current (playlist-pos, playlist-count) without consuming events.
    pub fn playlist_counts(&self) -> (i64, usize) {
        if let Ok(st) = self.state.lock() {
            (st.playlist_pos, st.playlist_count)
        } else {
            (-1, 0)
        }
    }

    /// Remove all entries after `current_pos` (from the end backwards).
    pub fn clear_trailing_playlist(&self, current_pos: usize, count: usize) {
        for idx in (current_pos + 1..count).rev() {
            self.remove_playlist_index(idx);
        }
    }

    /// Set/clear live lavfi audio filter chain on mpv.
    pub fn set_lavfi_af(&self, graph: Option<&str>) {
        match graph {
            Some(g) => {
                self.send(json!([
                    "set_property",
                    "af",
                    [{"name": "lavfi", "params": {"graph": g}}]
                ]));
            }
            None => {
                self.send(json!(["set_property", "af", []]));
            }
        }
    }

    pub fn snapshot(&self) -> MpvSnapshot {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let eof = st.eof_count;
        st.eof_count = 0;
        let err = st.error.take();
        MpvSnapshot {
            time: st.time,
            duration: st.duration,
            paused: st.paused,
            idle: st.idle,
            volume: st.volume,
            muted: st.muted,
            eof_count: eof,
            error: err,
            playlist_pos: st.playlist_pos,
            playlist_count: st.playlist_count,
        }
    }
}

impl Drop for MpvBackend {
    fn drop(&mut self) {
        self.send(json!(["quit"]));
        #[cfg(windows)]
        thread::sleep(Duration::from_millis(60));
        self.stop_flag.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_millis(900);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                let _ = fs::remove_dir_all(&self.tmpdir);
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.tmpdir);
    }
}

fn handle_event(msg: &Value, state: &Arc<Mutex<MpvState>>) {
    let Some(ev) = msg.get("event").and_then(Value::as_str) else {
        return;
    };
    let mut st = match state.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    match ev {
        "property-change" => {
            let Some(name) = msg.get("name").and_then(Value::as_str) else {
                return;
            };
            let data = &msg["data"];
            match name {
                "playback-time" => {
                    if let Some(v) = data.as_f64() {
                        st.time = v.max(0.0);
                    }
                }
                "duration" => {
                    if let Some(v) = data.as_f64() {
                        st.duration = v.max(0.0);
                    }
                }
                "pause" => {
                    if let Some(v) = data.as_bool() {
                        st.paused = v;
                    }
                }
                "volume" => {
                    if let Some(v) = data.as_f64() {
                        st.volume = v;
                    }
                }
                "mute" => {
                    if let Some(v) = data.as_bool() {
                        st.muted = v;
                    }
                }
                "idle-active" => {
                    if let Some(v) = data.as_bool() {
                        st.idle = v;
                        if v {
                            st.time = 0.0;
                        }
                    }
                }
                "playlist-pos" => {
                    if let Some(v) = data.as_i64() {
                        st.playlist_pos = v;
                    }
                }
                "playlist-count" => {
                    if let Some(v) = data.as_u64() {
                        st.playlist_count = v as usize;
                    }
                }
                _ => {}
            }
        }
        "end-file" => match msg.get("reason").and_then(Value::as_str) {
            Some("eof") => st.eof_count += 1,
            Some("error") => {
                st.error = Some("Stream/playback error — skipping".to_string());
                st.eof_count += 1;
            }
            _ => {}
        },
        _ => {}
    }
}
