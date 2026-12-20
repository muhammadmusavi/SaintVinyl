use std::sync::mpsc::Receiver;

/// Catalog provider for the shared SoundCloud / Spotify browse tabs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Provider {
    SoundCloud,
    Spotify,
}

impl Provider {
    pub fn tag(self) -> &'static str {
        match self {
            Self::SoundCloud => "SC",
            Self::Spotify => "SP",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CatalogKind {
    Track,
    Playlist,
    Album,
    Artist,
}

#[derive(Clone, Debug)]
pub struct CatalogItem {
    pub provider: Provider,
    pub kind: CatalogKind,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub duration: Option<f64>,
    pub item_count: Option<usize>,
    pub followers: Option<u64>,
    pub url: String,
    pub thumbnail: Option<String>,
    /// Spotify tracks: query used to match the audio through yt-dlp.
    pub match_query: Option<String>,
}

impl CatalogItem {
    pub fn is_track(&self) -> bool {
        self.kind == CatalogKind::Track
    }

    pub fn is_artist(&self) -> bool {
        self.kind == CatalogKind::Artist
    }

    pub fn is_collection(&self) -> bool {
        matches!(self.kind, CatalogKind::Playlist | CatalogKind::Album)
    }

    pub fn badge(&self) -> String {
        match (self.provider, self.kind) {
            (Provider::SoundCloud, CatalogKind::Artist) => "[USR]".to_string(),
            (Provider::Spotify, CatalogKind::Artist) => "[ART]".to_string(),
            (_, CatalogKind::Playlist) => match self.item_count {
                Some(n) if n > 0 => format!("[PL·{n}]"),
                _ => "[PL]".to_string(),
            },
            (_, CatalogKind::Album) => match self.item_count {
                Some(n) if n > 0 => format!("[ALB·{n}]"),
                _ => "[ALB]".to_string(),
            },
            (_, CatalogKind::Track) => "♪".to_string(),
        }
    }

    pub fn right_label(&self) -> String {
        match self.kind {
            CatalogKind::Track => self
                .duration
                .map(|d| crate::model::fmt_time(Some(d)))
                .unwrap_or_default(),
            CatalogKind::Artist => self
                .followers
                .map(|f| format!("{} flw", compact_number(f)))
                .unwrap_or_default(),
            CatalogKind::Playlist | CatalogKind::Album => self
                .item_count
                .map(|n| format!("{n} trk"))
                .unwrap_or_default(),
        }
    }

    pub fn detail_line(&self) -> String {
        match self.kind {
            CatalogKind::Artist => {
                let followers = self
                    .followers
                    .map(compact_number)
                    .unwrap_or_else(|| "?".to_string());
                let tracks = self
                    .item_count
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".to_string());
                format!("{followers} followers · {tracks} tracks")
            }
            _ => self.subtitle.clone(),
        }
    }
}

pub fn compact_number(n: u64) -> String {
    if n >= 1_000_000 {
        let v = n as f64 / 1_000_000.0;
        if v >= 10.0 {
            format!("{v:.0}M")
        } else {
            format!("{v:.1}M")
        }
    } else if n >= 1_000 {
        let v = n as f64 / 1_000.0;
        if v >= 10.0 {
            format!("{v:.0}K")
        } else {
            format!("{v:.1}K")
        }
    } else {
        n.to_string()
    }
}

#[derive(Clone, Debug)]
pub enum PageCursor {
    SoundCloudHref(String),
    SoundCloudPlaylistIds {
        remaining_ids: Vec<String>,
    },
    SpotifyOffset {
        endpoint: String,
        next_url: Option<String>,
    },
}

#[derive(Debug)]
pub enum CatalogEvent {
    Item(CatalogItem),
    PageDone { next: Option<PageCursor> },
    Error(String),
}

#[derive(Clone, Debug)]
pub struct SavedCatalogView {
    pub items: Vec<CatalogItem>,
    pub cursor: usize,
    pub scroll: usize,
    pub next_cursor: Option<PageCursor>,
    pub breadcrumb: String,
}

#[derive(Default)]
pub struct CatalogPoll {
    pub added: usize,
    pub first_track: Option<usize>,
    pub page_done: bool,
    pub error: Option<String>,
    pub disconnected: bool,
}

/// Shared state for the SoundCloud and Spotify browse tabs.
pub struct CatalogTabState {
    pub query: String,
    pub items: Vec<CatalogItem>,
    pub cursor: usize,
    pub scroll: usize,
    pub loading: bool,
    pub loading_more: bool,
    pub next_cursor: Option<PageCursor>,
    pub stream_rx: Option<Receiver<CatalogEvent>>,
    pub breadcrumb: String,
    pub history: Vec<SavedCatalogView>,
    pub error: Option<String>,
}

impl CatalogTabState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            items: Vec::new(),
            cursor: 0,
            scroll: 0,
            loading: false,
            loading_more: false,
            next_cursor: None,
            stream_rx: None,
            breadcrumb: String::new(),
            history: Vec::new(),
            error: None,
        }
    }

    pub fn begin_search(&mut self, query: String, rx: Receiver<CatalogEvent>) {
        self.query = query.clone();
        self.items.clear();
        self.cursor = 0;
        self.scroll = 0;
        self.loading = true;
        self.loading_more = false;
        self.next_cursor = None;
        self.stream_rx = Some(rx);
        self.history.clear();
        self.breadcrumb = format!("Search: {query}");
        self.error = None;
    }

    pub fn begin_view(&mut self, breadcrumb: String, rx: Receiver<CatalogEvent>) {
        self.items.clear();
        self.cursor = 0;
        self.scroll = 0;
        self.loading = true;
        self.loading_more = false;
        self.next_cursor = None;
        self.stream_rx = Some(rx);
        self.breadcrumb = breadcrumb;
        self.error = None;
    }

    pub fn begin_more(&mut self, rx: Receiver<CatalogEvent>) {
        self.loading_more = true;
        self.stream_rx = Some(rx);
        self.error = None;
    }

    pub fn poll(&mut self, max_msgs: usize) -> CatalogPoll {
        let mut out = CatalogPoll::default();
        let Some(rx) = self.stream_rx.take() else {
            return out;
        };
        let mut keep = true;
        for _ in 0..max_msgs {
            match rx.try_recv() {
                Ok(CatalogEvent::Item(item)) => {
                    if item.is_track() && out.first_track.is_none() {
                        out.first_track = Some(self.items.len());
                    }
                    self.items.push(item);
                    out.added += 1;
                }
                Ok(CatalogEvent::PageDone { next }) => {
                    self.next_cursor = next;
                    self.loading = false;
                    self.loading_more = false;
                    out.page_done = true;
                    keep = false;
                    break;
                }
                Ok(CatalogEvent::Error(err)) => {
                    self.error = Some(err.clone());
                    self.loading = false;
                    self.loading_more = false;
                    out.error = Some(err);
                    keep = false;
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.loading = false;
                    self.loading_more = false;
                    out.disconnected = true;
                    keep = false;
                    break;
                }
            }
        }
        if keep {
            self.stream_rx = Some(rx);
        }
        out
    }

    pub fn should_load_more(&self, margin: usize) -> bool {
        !self.loading
            && !self.loading_more
            && self.next_cursor.is_some()
            && !self.items.is_empty()
            && self.cursor.saturating_add(margin) >= self.items.len()
    }

    pub fn push_history(&mut self) {
        self.history.push(SavedCatalogView {
            items: self.items.clone(),
            cursor: self.cursor,
            scroll: self.scroll,
            next_cursor: self.next_cursor.clone(),
            breadcrumb: self.breadcrumb.clone(),
        });
    }

    pub fn pop_history(&mut self) -> bool {
        let Some(saved) = self.history.pop() else {
            return false;
        };
        self.items = saved.items;
        self.cursor = saved.cursor;
        self.scroll = saved.scroll;
        self.next_cursor = saved.next_cursor;
        self.breadcrumb = saved.breadcrumb;
        self.loading = false;
        self.loading_more = false;
        self.stream_rx = None;
        self.error = None;
        true
    }

    pub fn playable_indices(&self) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.is_track())
            .map(|(i, _)| i)
            .collect()
    }

    pub fn current_index_for_identity(&self, identity: &str) -> Option<usize> {
        self.items.iter().position(|it| it.url == identity)
    }
}

impl Default for CatalogTabState {
    fn default() -> Self {
        Self::new()
    }
}
