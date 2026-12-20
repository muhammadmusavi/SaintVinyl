# SaintVinyl

A lightweight terminal music player written in Rust and powered by `mpv`, featuring Kitty inline graphics, a real-time visualizer, procedural convolution reverb presets, and native SoundCloud search & streaming.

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

```

### ۲) تنظیم بخش `About` و پین کردن روی پروفایل
* سمت راست بالای بخش **About** روی آیکون چرخ‌دنده (`⚙`) کلیک کن[cite: 3]:
  * **Description:** `Lightweight Rust terminal music player with mpv, Kitty graphics, procedural reverb DSP & SoundCloud streaming`
  * **Topics:** `rust` `tui` `music-player` `mpv` `kitty` `soundcloud` `dsp` `linux`
* روی دکمه‌ی **`Pin`** بالای صفحه کلیک کن تا کنار `spectra` تو صفحه‌ی اصلی پروفایلت نمایش داده بشه[cite: 2, 3].
می‌خوای یه اسکرین‌شات از خودِ `SaintVinyl` در حال پخش هم بذاریم بالای `README.md` تا ظاهر پلیر و ویژوالایزرش همون اول صفحه دیده بشه؟

```
