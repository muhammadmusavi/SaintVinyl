use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use zbus::blocking::Connection;
use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const BUS_NAME: &str = "org.mpris.MediaPlayer2.vinyl";
const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";

#[derive(Debug, Clone)]
pub enum RemoteCommand {
    PlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    SeekRelative(i64),                               // microseconds
    SetPosition { track_id: String, position: i64 }, // microseconds
    SetVolume(f64),                                  // 0.0..=1.0
    SetLoop(String),                                 // None | Track | Playlist
    SetShuffle(bool),
    Quit,
}

#[derive(Clone, Debug)]
pub struct MprisUpdate {
    pub status: String, // Playing | Paused | Stopped
    pub track_id: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub art_url: Option<String>,
    pub length_us: i64,
    pub position_us: i64,
    pub volume: f64,
    pub loop_status: String,
    pub shuffle: bool,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_seek: bool,
}

#[derive(Clone, Debug)]
struct SharedState {
    status: String,
    track_id: String,
    title: Option<String>,
    artist: Option<String>,
    art_url: Option<String>,
    length_us: i64,
    position_us: i64,
    volume: f64,
    loop_status: String,
    shuffle: bool,
    can_next: bool,
    can_prev: bool,
    can_play: bool,
    can_pause: bool,
    can_seek: bool,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            status: "Stopped".to_string(),
            track_id: String::new(),
            title: None,
            artist: None,
            art_url: None,
            length_us: 0,
            position_us: 0,
            volume: 0.8,
            loop_status: "Playlist".to_string(),
            shuffle: false,
            can_next: false,
            can_prev: false,
            can_play: false,
            can_pause: false,
            can_seek: false,
        }
    }
}

impl SharedState {
    fn metadata_map(&self) -> HashMap<String, OwnedValue> {
        let mut map: HashMap<String, OwnedValue> = HashMap::new();
        let path = if self.track_id.is_empty() {
            NO_TRACK
        } else {
            self.track_id.as_str()
        };
        if let Ok(op) = ObjectPath::try_from(path) {
            map.insert("mpris:trackid".to_string(), OwnedValue::from(op));
        }
        if let Some(title) = &self.title {
            if let Ok(v) = Value::from(title.as_str()).try_to_owned() {
                map.insert("xesam:title".to_string(), v);
            }
        }
        if let Some(artist) = &self.artist {
            if !artist.is_empty() {
                let artists = vec![artist.as_str()];
                if let Ok(v) = Value::from(artists).try_to_owned() {
                    map.insert("xesam:artist".to_string(), v);
                }
            }
        }
        if self.length_us > 0 {
            map.insert("mpris:length".to_string(), OwnedValue::from(self.length_us));
        }
        if let Some(art) = &self.art_url {
            if !art.is_empty() {
                if let Ok(v) = Value::from(art.as_str()).try_to_owned() {
                    map.insert("mpris:artUrl".to_string(), v);
                }
            }
        }
        map
    }

    fn metadata_key(&self) -> (String, Option<String>, Option<String>, Option<String>, i64) {
        (
            self.track_id.clone(),
            self.title.clone(),
            self.artist.clone(),
            self.art_url.clone(),
            self.length_us,
        )
    }
}

struct RootIface {
    tx: Sender<RemoteCommand>,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl RootIface {
    fn raise(&self) {}

    fn quit(&self) {
        let _ = self.tx.send(RemoteCommand::Quit);
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn identity(&self) -> String {
        "vinyl".to_string()
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        "vinyl".to_string()
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct PlayerIface {
    shared: Arc<Mutex<SharedState>>,
    tx: Sender<RemoteCommand>,
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl PlayerIface {
    fn next(&self) {
        let _ = self.tx.send(RemoteCommand::Next);
    }

    fn previous(&self) {
        let _ = self.tx.send(RemoteCommand::Previous);
    }

    fn pause(&self) {
        let _ = self.tx.send(RemoteCommand::Pause);
    }

    fn play_pause(&self) {
        let _ = self.tx.send(RemoteCommand::PlayPause);
    }

    fn stop(&self) {
        let _ = self.tx.send(RemoteCommand::Stop);
    }

    fn play(&self) {
        let _ = self.tx.send(RemoteCommand::Play);
    }

    fn seek(&self, offset: i64) {
        let _ = self.tx.send(RemoteCommand::SeekRelative(offset));
    }

    fn set_position(&self, track_id: OwnedObjectPath, position: i64) {
        let _ = self.tx.send(RemoteCommand::SetPosition {
            track_id: track_id.as_str().to_string(),
            position,
        });
    }

    // Properties

    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.shared.lock().unwrap().status.clone()
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        self.shared.lock().unwrap().loop_status.clone()
    }

    #[zbus(property)]
    fn set_loop_status(&self, value: String) {
        let _ = self.tx.send(RemoteCommand::SetLoop(value));
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        self.shared.lock().unwrap().shuffle
    }

    #[zbus(property)]
    fn set_shuffle(&self, value: bool) {
        let _ = self.tx.send(RemoteCommand::SetShuffle(value));
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        self.shared.lock().unwrap().metadata_map()
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.shared.lock().unwrap().volume
    }

    #[zbus(property)]
    fn set_volume(&self, value: f64) {
        let _ = self.tx.send(RemoteCommand::SetVolume(value));
    }

    #[zbus(property)]
    fn position(&self) -> i64 {
        self.shared.lock().unwrap().position_us
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.shared.lock().unwrap().can_next
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.shared.lock().unwrap().can_prev
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.shared.lock().unwrap().can_play
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.shared.lock().unwrap().can_pause
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.shared.lock().unwrap().can_seek
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

pub struct MprisBridge {
    conn: Connection,
    shared: Arc<Mutex<SharedState>>,
    rx: Receiver<RemoteCommand>,
    last: SharedState,
}

impl MprisBridge {
    /// Registers the MPRIS service on the session bus. Returns Err when no session
    /// bus is available (e.g. plain SSH); the player keeps working without MPRIS.
    pub fn start() -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<RemoteCommand>();
        let shared = Arc::new(Mutex::new(SharedState::default()));

        let build = |name: &str| -> zbus::Result<Connection> {
            zbus::blocking::connection::Builder::session()?
                .serve_at(OBJECT_PATH, RootIface { tx: tx.clone() })?
                .serve_at(
                    OBJECT_PATH,
                    PlayerIface {
                        shared: Arc::clone(&shared),
                        tx: tx.clone(),
                    },
                )?
                .name(name.to_string())?
                .build()
        };

        let conn = match build(BUS_NAME) {
            Ok(c) => c,
            Err(_) => {
                let fallback = format!("{}.instance{}", BUS_NAME, std::process::id());
                build(&fallback).map_err(|e| format!("MPRIS unavailable: {e}"))?
            }
        };

        let last = shared.lock().unwrap().clone();
        Ok(Self {
            conn,
            shared,
            rx,
            last,
        })
    }

    pub fn drain_commands(&self) -> Vec<RemoteCommand> {
        let mut out = Vec::new();
        while let Ok(cmd) = self.rx.try_recv() {
            out.push(cmd);
        }
        out
    }

    pub fn sync(&mut self, update: MprisUpdate) {
        let mut new_state = self.last.clone();
        new_state.status = update.status;
        new_state.track_id = update.track_id;
        new_state.title = update.title;
        new_state.artist = update.artist;
        new_state.art_url = update.art_url;
        new_state.length_us = update.length_us;
        new_state.position_us = update.position_us;
        new_state.volume = update.volume;
        new_state.loop_status = update.loop_status;
        new_state.shuffle = update.shuffle;
        new_state.can_next = update.can_next;
        new_state.can_prev = update.can_prev;
        new_state.can_play = update.can_play;
        new_state.can_pause = update.can_pause;
        new_state.can_seek = update.can_seek;

        let mut changed: Vec<&'static str> = Vec::new();
        if new_state.status != self.last.status {
            changed.push("PlaybackStatus");
        }
        if new_state.metadata_key() != self.last.metadata_key() {
            changed.push("Metadata");
        }
        if new_state.loop_status != self.last.loop_status {
            changed.push("LoopStatus");
        }
        if new_state.shuffle != self.last.shuffle {
            changed.push("Shuffle");
        }
        if (new_state.volume - self.last.volume).abs() > 0.0005 {
            changed.push("Volume");
        }
        if new_state.can_next != self.last.can_next {
            changed.push("CanGoNext");
        }
        if new_state.can_prev != self.last.can_prev {
            changed.push("CanGoPrevious");
        }
        if new_state.can_play != self.last.can_play {
            changed.push("CanPlay");
        }
        if new_state.can_pause != self.last.can_pause {
            changed.push("CanPause");
        }
        if new_state.can_seek != self.last.can_seek {
            changed.push("CanSeek");
        }

        // Position always updates in shared state; clients poll it.
        {
            let mut s = self.shared.lock().unwrap();
            *s = new_state.clone();
        }

        if !changed.is_empty() {
            let mut props: HashMap<&str, Value<'_>> = HashMap::new();
            for name in &changed {
                match *name {
                    "PlaybackStatus" => {
                        props.insert("PlaybackStatus", Value::from(new_state.status.as_str()));
                    }
                    "Metadata" => {
                        props.insert("Metadata", Value::from(new_state.metadata_map()));
                    }
                    "LoopStatus" => {
                        props.insert("LoopStatus", Value::from(new_state.loop_status.as_str()));
                    }
                    "Shuffle" => {
                        props.insert("Shuffle", Value::from(new_state.shuffle));
                    }
                    "Volume" => {
                        props.insert("Volume", Value::from(new_state.volume));
                    }
                    "CanGoNext" => {
                        props.insert("CanGoNext", Value::from(new_state.can_next));
                    }
                    "CanGoPrevious" => {
                        props.insert("CanGoPrevious", Value::from(new_state.can_prev));
                    }
                    "CanPlay" => {
                        props.insert("CanPlay", Value::from(new_state.can_play));
                    }
                    "CanPause" => {
                        props.insert("CanPause", Value::from(new_state.can_pause));
                    }
                    "CanSeek" => {
                        props.insert("CanSeek", Value::from(new_state.can_seek));
                    }
                    _ => {}
                }
            }
            let invalidated: Vec<&str> = Vec::new();
            let _ = self.conn.emit_signal(
                None::<&str>,
                OBJECT_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(PLAYER_IFACE, props, invalidated),
            );
        }

        self.last = new_state;
    }
}
