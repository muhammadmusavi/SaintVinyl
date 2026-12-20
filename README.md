# SaintVinyl

A lightweight terminal music player written in Rust and powered by `mpv`, featuring Kitty inline graphics, a real-time visualizer, procedural convolution reverb presets, and native SoundCloud search & streaming.

<img width="49%" alt="screenshot-2026-12-20-172806" src="https://github.com/user-attachments/assets/99506f58-4644-47c2-8de4-1e0dc678a512" /> <img width="49%" alt="screenshot-2026-12-20-173304" src="https://github.com/user-attachments/assets/5625d1a5-11ad-438c-843f-25978b496c2a" />
<img width="1360" height="743" alt="screenshot-2026-12-20-173742" src="https://github.com/user-attachments/assets/86e3182b-749a-4694-950d-9529d59368cd" />



## Features

- **Playback Engine:** Backed by `mpv` IPC (supports MP3, FLAC, WAV, M4A, OGG, Opus, and more) with MPRIS D-Bus media key support.
- **SoundCloud Integration:** Search tracks and playlists/sets directly via API v2 (with `yt-dlp` fallback), smart gapless prefetching for the next track, and track/playlist saving to `~/Music`.
- **Procedural Audio FX (DSP):** Five synthesized stereo reverb presets (`ABYSS`, `VELVET`, `CATHEDRAL`, `AETHER`, `NOCTURNE`) with Mid-Side stereo shaping, dynamic sidechain ducking, and automatic acoustic profiling (`Tight` / `Balanced` / `Expansive`) for local files.
- **Terminal UI:** Kitty graphics protocol cover art & real-time visualizer, switchable themes, built-in file browser, `yazi` picker integration, drag-and-drop via bracketed paste, and Persian keyboard layout shortcut mapping.

## Requirements

- **Required:** `mpv`, `ffmpeg`, `curl`, Rust toolchain (`cargo`)
- **Recommended:** [Kitty](https://sw.kovidgoyal.net/kitty/) terminal (for inline cover art and visualizer)
- **Optional:** `yt-dlp` (SoundCloud downloads & fallback), `yazi` (external file picker)

## Build & Install

```bash
git clone [https://github.com/muhammadmusavi/SaintVinyl.git](https://github.com/muhammadmusavi/SaintVinyl.git)
cd SaintVinyl
cargo install --path .

```

Run with:

```bash
vinyl
vinyl /path/to/music/or/file
vinyl sc "query" --print

```

## Keybindings

| Key | Action |
| --- | --- |
| `Space` | Play / Pause |
| `n` / `p` | Next / Previous track |
| `1` / `2` / `3` / `Tab` | Switch tabs (`Queue`, `Files`, `SoundCloud`) |
| `/` | Search SoundCloud or paste track/playlist URL |
| `Enter` | Play track or load playlist |
| `a` / `A` | Add selected / Add all to queue |
| `d` / `c` | Remove track / Clear queue |
| `w` | Save SoundCloud track or playlist to `~/Music` |
| `y` | Open `yazi` file picker |
| `e` | Cycle Audio FX preset |
| `v` / `t` | Toggle visualizer / Cycle theme |
| `r` / `s` | Cycle repeat mode / Toggle shuffle |
| `q` | Quit |
