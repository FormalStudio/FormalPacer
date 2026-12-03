//! Whether this process is a game, decided once from its environment.

use crate::library;

/// Launchers and tools that render with Vulkan but are not the game: gamescope inherits the
/// game's Steam variables when it wraps one, and pacing it as well would cap twice.
const NOT_GAMES: &[&str] = &[
    "gamescope",
    "steam",
    "steamwebhelper",
    "formalpacer",
    "fossilize_replay",
    "steam.exe",
    "steamwebhelper.exe",
    "formalpacer.exe",
    "fossilize-replay64.exe",
];

pub struct Game {
    pub name: String,
    pub steam_app_id: u32,
}

pub fn detect() -> Option<Game> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty() && v != "0");
    let forced = std::env::var("FORMALPACER").ok();
    let name = process_name();
    let steam_app_id = ["SteamGameId", "SteamAppId", "STEAM_COMPAT_APP_ID"]
        .iter()
        .find_map(|k| var(k).and_then(|v| v.parse::<u32>().ok()))
        .unwrap_or(0);
    let is_game = match forced.as_deref() {
        Some("1") => true,
        Some("0") => false,
        _ => {
            !NOT_GAMES.contains(&name.to_ascii_lowercase().as_str()) && (steam_app_id != 0 || looks_like_a_game(&name))
        }
    };
    (is_game && !protected()).then_some(Game { name, steam_app_id })
}

/// Under Wine every program is an `.exe`, and a Wine prefix only holds games and their launchers.
#[cfg(not(windows))]
fn looks_like_a_game(name: &str) -> bool {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty() && v != "0");
    var("WINEPREFIX").is_some()
        || var("STEAM_COMPAT_DATA_PATH").is_some()
        || name.to_ascii_lowercase().ends_with(".exe")
}

/// On Windows everything is an `.exe`, so the install location decides.
#[cfg(windows)]
fn looks_like_a_game(_name: &str) -> bool {
    std::env::current_exe().is_ok_and(|exe| library::is_game(&exe))
}

/// Games under an anti-cheat are never paced from inside: a module in their process is what
/// those systems look for. Under Proton too: Easy Anti-Cheat's Linux client (Fortnite's, since
/// 2026-12) and BattlEye's run in the game's process and check what else is loaded there.
#[cfg(windows)]
fn protected() -> bool {
    std::env::current_exe().is_ok_and(|exe| library::anticheat(&exe).is_some())
}

#[cfg(not(windows))]
fn protected() -> bool {
    let argv0 = std::fs::read("/proc/self/cmdline")
        .ok()
        .and_then(|c| c.split(|&b| b == 0).next().map(|s| String::from_utf8_lossy(s).into_owned()))
        .unwrap_or_default();
    let prefix = wine_prefix(|k| std::env::var_os(k));
    unix_path(&argv0, prefix.as_deref()).is_some_and(|exe| library::anticheat(&exe).is_some())
}

/// The Wine prefix of a process with the environment `var` reads: Proton names its compat data
/// directory instead, which holds the prefix in `pfx`.
#[cfg(not(windows))]
pub fn wine_prefix(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    var("WINEPREFIX")
        .map(std::path::PathBuf::from)
        .or_else(|| var("STEAM_COMPAT_DATA_PATH").map(|p| std::path::PathBuf::from(p).join("pfx")))
}

/// Where a program Wine names by its Windows path is on disk: `Z:` is `/`, any other drive is
/// under the prefix's `dosdevices`. A path Wine did not write is taken as it is.
#[cfg(not(windows))]
pub fn unix_path(argv0: &str, prefix: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let bytes = argv0.as_bytes();
    if bytes.len() > 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        let rest = argv0[2..].replace('\\', "/");
        let rest = rest.trim_start_matches('/');
        let drive = (bytes[0] as char).to_ascii_lowercase();
        return Some(if drive == 'z' {
            std::path::Path::new("/").join(rest)
        } else {
            prefix?.join("dosdevices").join(format!("{drive}:")).join(rest)
        });
    }
    (!argv0.is_empty()).then(|| std::path::PathBuf::from(argv0))
}

#[cfg(windows)]
fn hookable() -> bool {
    std::env::current_exe().is_ok_and(|exe| library::may_hook(&exe))
}

#[cfg(not(windows))]
fn hookable() -> bool {
    true
}

/// For a hook that is only ever loaded on purpose (the OpenGL hook goes in through
/// `formalpacer run`, the Windows hook from the app), every process is a game except the known
/// tools and `FORMALPACER=0`. On Windows the hook checks the app's judgement again, as it does
/// for anti-cheats.
pub fn detect_injected() -> Option<Game> {
    let name = process_name();
    let off = std::env::var("FORMALPACER").is_ok_and(|v| v == "0")
        || NOT_GAMES.contains(&name.to_ascii_lowercase().as_str())
        || !hookable();
    let steam_app_id = ["SteamGameId", "SteamAppId", "STEAM_COMPAT_APP_ID"]
        .iter()
        .find_map(|k| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok()))
        .unwrap_or(0);
    (!off).then_some(Game { name, steam_app_id })
}

#[cfg(windows)]
fn process_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// The program's own name: under Wine `argv[0]` is the Windows path of the `.exe`.
#[cfg(not(windows))]
fn process_name() -> String {
    let argv0 = std::fs::read("/proc/self/cmdline")
        .ok()
        .and_then(|c| c.split(|&b| b == 0).next().map(|s| String::from_utf8_lossy(s).into_owned()))
        .unwrap_or_default();
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or_default().to_owned();
    if base.is_empty() {
        std::fs::read_to_string("/proc/self/comm").map(|s| s.trim().to_owned()).unwrap_or_default()
    } else {
        base
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn wine_paths_land_on_disk() {
        let prefix = Path::new("/home/k/pfx");
        assert_eq!(
            unix_path("Z:\\home\\k\\Games\\Fortnite\\FortniteClient-Win64-Shipping.exe", Some(prefix)),
            Some(Path::new("/home/k/Games/Fortnite/FortniteClient-Win64-Shipping.exe").to_path_buf())
        );
        assert_eq!(
            unix_path("C:\\Program Files\\Game\\game.exe", Some(prefix)),
            Some(Path::new("/home/k/pfx/dosdevices/c:/Program Files/Game/game.exe").to_path_buf())
        );
        assert_eq!(unix_path("C:\\game.exe", None), None);
        assert_eq!(unix_path("/usr/bin/vkcube", None), Some(Path::new("/usr/bin/vkcube").to_path_buf()));
    }
}
