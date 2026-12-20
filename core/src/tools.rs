#[cfg(target_os = "macos")]
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

/// Locate an external tool. Looks next to the current executable first (so portable
/// Windows/macOS bundles can ship mpv/ffmpeg/yt-dlp alongside the app), then common
/// Homebrew paths on macOS (a .app does not inherit the shell PATH), and finally
/// falls back to the bare command name resolved through PATH.
pub fn find_tool(name: &str) -> PathBuf {
    let exe_name = if cfg!(windows) && !name.to_ascii_lowercase().ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(&exe_name));
            candidates.push(dir.join(name));
            if cfg!(target_os = "macos") {
                candidates.push(dir.join("../Resources").join(&exe_name));
                candidates.push(dir.join("../Resources").join(name));
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for base in ["/opt/homebrew/bin", "/usr/local/bin"] {
            candidates.push(Path::new(base).join(&exe_name));
        }
    }
    for cand in candidates {
        if cand.is_file() {
            return cand;
        }
    }
    PathBuf::from(name)
}

/// Build a Command for a tool with the platform's no-console behaviour applied.
pub fn tool_command(name: &str) -> Command {
    let mut cmd = Command::new(find_tool(name));
    no_window(&mut cmd);
    cmd
}

/// On Windows, prevent console windows from flashing for child processes.
pub fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Base configuration directory for vinyl (Spotify credentials, etc.).
pub fn config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if !appdata.trim().is_empty() {
                return PathBuf::from(appdata).join("vinyl");
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("vinyl");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home).join(".config").join("vinyl");
            }
        }
    }
    dirs::config_dir()
        .map(|d| d.join("vinyl"))
        .unwrap_or_else(|| PathBuf::from(".").join(".vinyl"))
}

/// Base cache directory for vinyl (IRs, cover cache, acoustic profiles).
pub fn cache_dir() -> PathBuf {
    if let Some(dir) = dirs::cache_dir() {
        return dir.join("vinyl");
    }
    #[cfg(unix)]
    {
        if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("vinyl");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home).join(".cache").join("vinyl");
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.trim().is_empty() {
                return PathBuf::from(local).join("vinyl");
            }
        }
    }
    std::env::temp_dir().join("vinyl_cache")
}

/// Default music folder for downloads on Linux, macOS and Windows.
pub fn music_dir() -> PathBuf {
    if let Some(dir) = dirs::audio_dir() {
        return dir;
    }
    if let Some(home) = dirs::home_dir() {
        return home.join("Music");
    }
    PathBuf::from(".")
}
