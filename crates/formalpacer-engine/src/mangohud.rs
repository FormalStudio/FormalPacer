//! MangoHud, for games under an anti-cheat on Linux. FormalPacer's layer stays out of them, but
//! MangoHud is a Vulkan layer they let in, and its frame rate limiter follows its config file
//! while the game runs: MangoHud watches the file it loaded and reads its config again when that
//! file changes (`src/notify.cpp` in MangoHud 0.8.4).
//!
//! MangoHud loads one file, the first it finds of `~/.config/MangoHud/wine-<exe>.conf` for a Wine
//! game, `MangoHud.conf` beside the program, `~/.config/MangoHud/<program>.conf`,
//! `/etc/MangoHud.conf` and `~/.config/MangoHud/MangoHud.conf`. FormalPacer writes the game's
//! `wine-<exe>.conf` as a copy of the file it loaded with FormalPacer's `fps_limit` lines in it,
//! then writes the loaded file again unchanged, which has MangoHud search again and find the new
//! file first. From then on each new cap is a write of that file. A file FormalPacer made is
//! deleted again when the game exits or pacing is switched off; one that was there before gets
//! its own lines back.
//!
//! MangoHud hands no frame times out of a running game (its logs are written when logging stops),
//! so these games are not measured: the cap comes from the display (`pacing::unmeasured`).

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use formalpacer_hook::{game, library};

use crate::config::{Config, MangoHudFile};

/// The keys FormalPacer owns in a game's file.
const KEYS: &[&str] = &["fps_limit", "fps_limit_method"];

/// A process under an anti-cheat that draws, found in `/proc`.
#[derive(Debug, PartialEq)]
pub struct Found {
    pub pid: u32,
    /// The game's executable, on disk.
    pub exe: PathBuf,
    pub steam_app_id: u32,
    /// Where MangoHud in it looks for its config, or `None` when it reads no file FormalPacer can
    /// write.
    pub files: Option<Files>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Files {
    /// The game's own file, which FormalPacer writes.
    pub own: PathBuf,
    /// The files MangoHud reads when the game's own is missing, first match wins.
    pub rest: Vec<PathBuf>,
}

impl Files {
    /// The file MangoHud loaded for the game, other than its own.
    fn loaded(&self) -> Option<&Path> {
        self.rest.iter().map(PathBuf::as_path).find(|p| p.is_file())
    }

    /// Whether MangoHud watches a file in this game: with none to load at the game's start, it
    /// never reads its config again.
    pub fn watched(&self) -> bool {
        self.own.is_file() || self.loaded().is_some()
    }
}

/// Processes under `proc` (`/proc`) running a Windows program an anti-cheat protects and drawing
/// with Vulkan, other than those in `skip`. `verdicts` keeps the anti-cheat check by executable,
/// which reads the game's directories.
pub fn find(proc: &Path, skip: &HashSet<u32>, verdicts: &mut HashMap<PathBuf, bool>) -> Vec<Found> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(proc).into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        if skip.contains(&pid) {
            continue;
        }
        let dir = entry.path();
        let Ok(cmdline) = std::fs::read(dir.join("cmdline")) else { continue };
        let args = args(&cmdline);
        let Some(argv0) = args.first().filter(|a| is_exe(a)) else { continue };
        let Ok(environ) = std::fs::read(dir.join("environ")) else { continue };
        let env = environ_map(&environ);
        let prefix = game::wine_prefix(|k| env.get(k).map(OsString::from));
        let Some(exe) = game::unix_path(argv0, prefix.as_deref()) else { continue };
        let protected = *verdicts.entry(exe.clone()).or_insert_with(|| library::anticheat(&exe).is_some());
        if !protected || !std::fs::read_to_string(dir.join("maps")).is_ok_and(|m| draws(&m)) {
            continue;
        }
        let exe_link =
            std::fs::read_link(dir.join("exe")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
        let steam_app_id = ["SteamGameId", "SteamAppId", "STEAM_COMPAT_APP_ID"]
            .iter()
            .find_map(|k| env.get(*k).and_then(|v| v.parse::<u32>().ok()))
            .filter(|&id| id != 0)
            .unwrap_or(0);
        let files = files(&exe_link, comm.trim_end(), &args, |k| env.get(k).cloned());
        found.push(Found { pid, exe, steam_app_id, files });
    }
    found
}

/// Whether MangoHud is loaded in the process whose `/proc/<pid>/maps` is `maps`.
pub fn loaded(maps: &str) -> bool {
    maps.contains("libMangoHud")
}

/// Vulkan is in the process (DXVK and VKD3D-Proton draw through it), or MangoHud is: a launcher
/// or an anti-cheat's own process beside the game has neither.
fn draws(maps: &str) -> bool {
    loaded(maps) || maps.contains("libvulkan.so")
}

fn is_exe(arg: &str) -> bool {
    arg.len() > 4 && arg.is_char_boundary(arg.len() - 4) && arg[arg.len() - 4..].eq_ignore_ascii_case(".exe")
}

fn args(cmdline: &[u8]) -> Vec<String> {
    cmdline.split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect()
}

fn environ_map(environ: &[u8]) -> HashMap<String, String> {
    environ
        .split(|&b| b == 0)
        .filter_map(|kv| {
            let kv = String::from_utf8_lossy(kv);
            let (k, v) = kv.split_once('=')?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect()
}

/// The name MangoHud gives a Wine program, as its `get_wine_exe_name` finds it: the program has to
/// be Wine's preloader; then `comm` when it ends in `.exe` (it holds 15 characters, so a long name
/// does not), else the first argument holding a path, else the first ending in `.exe`, each
/// without its extension.
pub fn wine_name(exe_link: &str, comm: &str, cmdline: &[String]) -> Option<String> {
    if !exe_link.ends_with("wine-preloader") && !exe_link.ends_with("wine64-preloader") {
        return None;
    }
    let stem = |s: &str| s.rfind('.').map_or(s, |dot| &s[..dot]).to_owned();
    if is_exe(comm) {
        return Some(stem(comm));
    }
    cmdline
        .iter()
        .find_map(|arg| match arg.rfind(['/', '\\']) {
            Some(n) if n < arg.len() - 1 => {
                let dot = arg.rfind('.').filter(|&d| d > n).unwrap_or(arg.len());
                Some(arg[n + 1..dot].to_owned())
            }
            _ => is_exe(arg).then(|| stem(arg)),
        })
        .filter(|name| !name.is_empty())
}

/// Where MangoHud in a Wine game looks for its config, from the game's executable link, `comm`,
/// arguments and environment. `None` when it reads no file FormalPacer can write: the
/// environment names one file, or gives the config itself without `read_cfg`, or sets the limit.
pub fn files(exe_link: &str, comm: &str, cmdline: &[String], env: impl Fn(&str) -> Option<String>) -> Option<Files> {
    if env("MANGOHUD_CONFIGFILE").is_some() {
        return None;
    }
    if let Some(over) = env("MANGOHUD_CONFIG") {
        let options: Vec<(&str, &str)> = over
            .split([',', ':', ';'])
            .map(|o| o.split_once('=').map_or((o.trim(), "1"), |(k, v)| (k.trim(), v.trim())))
            .collect();
        let reads = options.iter().any(|&(k, v)| k == "read_cfg" && v != "0");
        if !reads || options.iter().any(|(k, _)| KEYS.contains(k)) {
            return None;
        }
    }
    let config = env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".config")))?
        .join("MangoHud");
    let own = config.join(format!("wine-{}.conf", wine_name(exe_link, comm, cmdline)?));
    let exe = Path::new(exe_link);
    let mut rest = Vec::new();
    if let Some(dir) = exe.parent() {
        rest.push(dir.join("MangoHud.conf"));
    }
    if let Some(name) = exe.file_name() {
        rest.push(config.join(format!("{}.conf", name.to_string_lossy())));
    }
    rest.push(PathBuf::from("/etc/MangoHud.conf"));
    rest.push(config.join("MangoHud.conf"));
    Some(Files { own, rest })
}

/// The key of a config line, as MangoHud reads it: before any `#`, before any `=`, trimmed.
fn key(line: &str) -> &str {
    let line = line.split('#').next().unwrap_or_default();
    line.split('=').next().unwrap_or_default().trim()
}

/// `text` with its `fps_limit` lines replaced by `lines`.
fn with_lines(text: &str, lines: &[String]) -> String {
    let mut out: String = text.lines().filter(|l| !KEYS.contains(&key(l))).flat_map(|l| [l, "\n"]).collect();
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `text` holding the game at `fps`, or at no limit. `early` sleeps before the present, as
/// FormalPacer's layer does, which keeps frame times even.
pub fn with_limit(text: &str, fps: Option<u32>) -> String {
    with_lines(text, &[format!("fps_limit={}", fps.unwrap_or(0)), "fps_limit_method=early".into()])
}

/// The `fps_limit` lines in `text`.
fn limit_lines(text: &str) -> Vec<String> {
    text.lines().filter(|l| KEYS.contains(&key(l))).map(str::to_owned).collect()
}

/// A game's own file, one FormalPacer may delete: `wine-<exe>.conf` in a `MangoHud` directory.
fn deletable(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    name.starts_with("wine-")
        && name.ends_with(".conf")
        && path.parent().and_then(Path::file_name).is_some_and(|d| d == "MangoHud")
}

/// Gives the file at `own` its own lines back, or deletes it when FormalPacer made it.
pub fn release(own: &str, config: &mut Config) -> io::Result<()> {
    let Some(file) = config.mangohud_files.get(own).cloned() else { return Ok(()) };
    let path = Path::new(own);
    if file.existed {
        match std::fs::read_to_string(path) {
            Ok(text) => std::fs::write(path, with_lines(&text, &file.lines))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    } else if deletable(path) {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    config.mangohud_files.remove(own);
    crate::config::save(config)
}

/// Gives every file FormalPacer set a limit in its own lines back.
pub fn restore_all(config: &mut Config) -> io::Result<()> {
    let files: Vec<String> = config.mangohud_files.keys().cloned().collect();
    files.iter().try_for_each(|f| release(f, config))
}

/// One running game's MangoHud limit.
pub struct Limit {
    files: Files,
    applied: Option<Option<u32>>,
}

impl Limit {
    pub fn new(files: Files) -> Self {
        Self { files, applied: None }
    }

    /// The game's own file.
    pub fn own(&self) -> String {
        self.files.own.to_string_lossy().into_owned()
    }

    /// The planner's cap for this game now; MangoHud applies it about a tenth of a second later.
    pub fn want(&mut self, fps: Option<f64>, config: &mut Config) -> io::Result<()> {
        let fps = fps.map(|f| f.round() as u32).filter(|&f| f > 0);
        if self.applied == Some(fps) {
            return Ok(());
        }
        let own = &self.files.own;
        let key = self.own();
        if let std::collections::btree_map::Entry::Vacant(record) = config.mangohud_files.entry(key) {
            let existed = own.is_file();
            let lines = if existed { limit_lines(&std::fs::read_to_string(own)?) } else { Vec::new() };
            record.insert(MangoHudFile { existed, lines });
            crate::config::save(config)?;
        }
        let loaded = self.files.loaded().map(Path::to_path_buf);
        let base = match (own.is_file(), &loaded) {
            (true, _) => std::fs::read_to_string(own)?,
            (false, Some(loaded)) => std::fs::read_to_string(loaded)?,
            (false, None) => String::new(),
        };
        if let Some(dir) = own.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Written in place: MangoHud watches the file's inode for a change.
        std::fs::write(own, with_limit(&base, fps))?;
        if self.applied.is_none()
            && let Some(loaded) = loaded
        {
            std::fs::write(&loaded, std::fs::read(&loaded)?)?;
        }
        self.applied = Some(fps);
        Ok(())
    }

    /// After [`restore_all`] or [`release`]: the game reads its own config again.
    pub fn released(&mut self) {
        self.applied = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORTNITE: &str = "Z:\\games\\Fortnite\\FortniteGame\\Binaries\\Win64\\FortniteClient-Win64-Shipping.exe";

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn names_a_wine_game_as_mangohud_does() {
        let preloader =
            "/home/k/.local/share/com.epicgames.eglv2/compat/runtime/GE-Proton10-34/files/bin/wine64-preloader";
        // comm holds 15 characters, so Fortnite's name comes from its path.
        assert_eq!(
            wine_name(preloader, "FortniteClient-", &strings(&[FORTNITE, "-epicapp=Fortnite"])),
            Some("FortniteClient-Win64-Shipping".into())
        );
        assert_eq!(wine_name(preloader, "game.exe", &strings(&["C:\\x\\other.exe"])), Some("game".into()));
        assert_eq!(wine_name(preloader, "x", &strings(&["-flag", "Game.EXE"])), Some("Game".into()));
        assert_eq!(wine_name("/usr/bin/vkcube", "vkcube", &strings(&["/usr/bin/vkcube"])), None);
    }

    fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| vars.iter().find(|(key, _)| *key == k).map(|(_, v)| (*v).to_owned())
    }

    #[test]
    fn finds_the_file_mangohud_reads_first() {
        let args = strings(&[FORTNITE]);
        let found = files("/p/bin/wine64-preloader", "FortniteClient-", &args, env(&[("HOME", "/home/k")]));
        assert_eq!(
            found,
            Some(Files {
                own: "/home/k/.config/MangoHud/wine-FortniteClient-Win64-Shipping.conf".into(),
                rest: vec![
                    "/p/bin/MangoHud.conf".into(),
                    "/home/k/.config/MangoHud/wine64-preloader.conf".into(),
                    "/etc/MangoHud.conf".into(),
                    "/home/k/.config/MangoHud/MangoHud.conf".into(),
                ],
            })
        );
        let xdg = files("/p/wine-preloader", "a.exe", &args, env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/c")]));
        assert_eq!(xdg.map(|f| f.own), Some("/c/MangoHud/wine-a.conf".into()));
        // The environment can keep MangoHud off every file, or set the limit over them.
        for blocked in [
            &[("HOME", "/h"), ("MANGOHUD_CONFIGFILE", "/h/m.conf")][..],
            &[("HOME", "/h"), ("MANGOHUD_CONFIG", "fps_only")],
            &[("HOME", "/h"), ("MANGOHUD_CONFIG", "read_cfg,fps_limit=60")],
        ] {
            assert_eq!(files("/p/wine64-preloader", "a.exe", &args, env(blocked)), None, "{blocked:?}");
        }
        assert!(
            files(
                "/p/wine64-preloader",
                "a.exe",
                &args,
                env(&[("HOME", "/h"), ("MANGOHUD_CONFIG", "read_cfg;gpu_temp")])
            )
            .is_some()
        );
    }

    #[test]
    fn rewrites_only_the_limit_lines() {
        let owner = "horizontal\nhud_compact\ntoggle_hud=Shift_R+F12\ntoggle_fps_limit=Shift_L+F1\nfps_limit=30,60 # two\nposition=top-left\n";
        assert_eq!(
            with_limit(owner, Some(138)),
            "horizontal\nhud_compact\ntoggle_hud=Shift_R+F12\ntoggle_fps_limit=Shift_L+F1\nposition=top-left\nfps_limit=138\nfps_limit_method=early\n"
        );
        assert_eq!(with_limit("gpu_temp", None), "gpu_temp\nfps_limit=0\nfps_limit_method=early\n");
        assert_eq!(limit_lines(owner), vec!["fps_limit=30,60 # two".to_owned()]);
        assert_eq!(
            with_lines(&with_limit(owner, Some(90)), &limit_lines(owner)),
            with_lines(owner, &limit_lines(owner))
        );
        assert!(deletable(Path::new("/h/.config/MangoHud/wine-Game.conf")));
        assert!(!deletable(Path::new("/h/.config/MangoHud/MangoHud.conf")));
        assert!(!deletable(Path::new("/h/wine-Game.conf")));
    }

    #[test]
    fn finds_a_protected_game_that_draws_in_proc() {
        let root = std::env::temp_dir().join(format!("fpmango-{}", std::process::id()));
        let bin = root.join("games/Fortnite/FortniteGame/Binaries/Win64");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("FortniteClient-Win64-Shipping_EAC_EOS.exe"), b"").unwrap();
        let windows = format!("Z:{}", bin.join("FortniteClient-Win64-Shipping.exe").display()).replace('/', "\\");
        let launcher = format!("Z:{}", bin.join("FortniteLauncher.exe").display()).replace('/', "\\");
        let proc = root.join("proc");
        let process = |pid: u32, argv0: &str, maps: &str| {
            let dir = proc.join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("cmdline"), format!("{argv0}\0-epicapp=Fortnite\0")).unwrap();
            std::fs::write(dir.join("environ"), "HOME=/home/k\0WINEPREFIX=/home/k/pfx\0").unwrap();
            std::fs::write(dir.join("maps"), maps).unwrap();
            std::fs::write(dir.join("comm"), "FortniteClient-\n").unwrap();
        };
        let vulkan = "7f00-7f01 r-xp 00000000 00:1f 42 /usr/lib64/libvulkan.so.1.4.321\n";
        let mango = "7f02-7f03 r-xp 00000000 00:1f 43 /usr/lib64/mangohud/libMangoHud.so\n";
        process(10, &windows, &format!("{vulkan}{mango}"));
        process(11, &launcher, "");
        process(12, "/usr/bin/vkcube", vulkan);
        process(13, &windows, vulkan);
        let mut verdicts = HashMap::new();
        let found = find(&proc, &HashSet::from([13]), &mut verdicts);
        assert_eq!(found.iter().map(|f| f.pid).collect::<Vec<_>>(), vec![10]);
        assert_eq!(found[0].exe, bin.join("FortniteClient-Win64-Shipping.exe"));
        // No `exe` link in the fixture: MangoHud would not see a Wine preloader.
        assert_eq!(found[0].files, None);
        // The launcher is protected too, and left out since it does not draw.
        assert_eq!(verdicts.get(&bin.join("FortniteLauncher.exe")), Some(&true));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sets_and_gives_back_the_games_file() {
        let root = std::env::temp_dir().join(format!("fpmangofile-{}", std::process::id()));
        let dir = root.join("MangoHud");
        std::fs::create_dir_all(&dir).unwrap();
        let shared = dir.join("MangoHud.conf");
        std::fs::write(&shared, "gpu_temp\n").unwrap();
        let files = Files { own: dir.join("wine-Game.conf"), rest: vec![dir.join("missing.conf"), shared.clone()] };
        assert!(files.watched());
        let mut config = Config::default();
        let mut limit = Limit::new(files.clone());
        limit.want(Some(137.6), &mut config).unwrap();
        assert_eq!(std::fs::read_to_string(&files.own).unwrap(), "gpu_temp\nfps_limit=138\nfps_limit_method=early\n");
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "gpu_temp\n");
        limit.want(Some(90.), &mut config).unwrap();
        assert!(std::fs::read_to_string(&files.own).unwrap().contains("fps_limit=90\n"));
        release(&limit.own(), &mut config).unwrap();
        assert!(!files.own.exists());
        assert!(config.mangohud_files.is_empty());

        // A file of the owner's keeps everything else and gets its own limit back.
        std::fs::write(&files.own, "cpu_temp\nfps_limit=60\n").unwrap();
        let mut limit = Limit::new(files.clone());
        limit.want(Some(138.), &mut config).unwrap();
        assert_eq!(std::fs::read_to_string(&files.own).unwrap(), "cpu_temp\nfps_limit=138\nfps_limit_method=early\n");
        restore_all(&mut config).unwrap();
        assert_eq!(std::fs::read_to_string(&files.own).unwrap(), "cpu_temp\nfps_limit=60\n");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
