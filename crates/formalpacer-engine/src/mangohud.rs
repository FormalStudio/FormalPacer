//! MangoHud, for games under an anti-cheat on Linux. FormalPacer's layer stays out of them, but
//! MangoHud is a Vulkan layer they let in, and its frame rate limiter reads its cap from its config
//! file.
//!
//! MangoHud loads one file, the first it finds of `~/.config/MangoHud/wine-<exe>.conf` for a Wine
//! game, `MangoHud.conf` beside the program, `~/.config/MangoHud/<program>.conf`,
//! `/etc/MangoHud.conf` and `~/.config/MangoHud/MangoHud.conf`. FormalPacer writes the cap into the
//! game's `wine-<exe>.conf`, a copy of the file it would load otherwise, and MangoHud holds it from
//! the game's next start.
//!
//! The file is never written while a game that loaded it runs. MangoHud 0.8.4 watches the file it
//! loaded and parses it again on its inotify thread when it changes (`src/notify.cpp`), and that
//! parse clears the HUD's element lists and replaces the global logger and limiter
//! (`overlay_params.cpp`) while the game's present thread is using them: Fortnite aborted with a
//! corrupted heap inside MangoHud's present within minutes of a cap that changed as it ran. A cap
//! that changes while such a game runs is written once it exits. The file stays between runs, so
//! the next start is capped; switching pacing off gives it back, also once no game has it loaded.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use formalpacer_hook::{game, library};

use crate::config::{Config, MangoHudFile};

/// The keys FormalPacer owns in a game's file.
const KEYS: &[&str] = &[
    "fps_limit",
    "fps_limit_method",
    "autostart_log",
    "log_interval",
    "log_duration",
    "output_folder",
    "permit_upload",
];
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
    /// Its environment loads MangoHud's layer: what says MangoHud is in a game whose `maps` is
    /// hidden.
    pub asks_mangohud: bool,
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
        // Easy Anti-Cheat's Linux v2 hides the game it protects: its BPF LSM fails every other
        // process's ptrace read check on it, which `environ`, `maps` and the `exe` link go through,
        // while `cmdline`, `stat` and `comm` stay readable. The process that started it, EAC's own
        // launcher under the same Wine, gave it its environment and runs the same preloader.
        let (environ, seen) = match std::fs::read(dir.join("environ")) {
            Ok(environ) => (environ, dir.clone()),
            Err(_) => match readable_ancestor(proc, pid) {
                Some(found) => found,
                None => continue,
            },
        };
        let hidden = seen != dir;
        let env = environ_map(&environ);
        let prefix = game::wine_prefix(|k| env.get(k).map(OsString::from));
        let Some(exe) = game::unix_path(argv0, prefix.as_deref()) else { continue };
        let protected = *verdicts.entry(exe.clone()).or_insert_with(|| library::anticheat(&exe).is_some());
        // A hidden process is the game itself: the anti-cheat hides nothing else.
        let drawing = std::fs::read_to_string(dir.join("maps")).map_or(hidden, |m| draws(&m));
        if !protected || !drawing {
            continue;
        }
        let exe_link =
            std::fs::read_link(seen.join("exe")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
        let steam_app_id = ["SteamGameId", "SteamAppId", "STEAM_COMPAT_APP_ID"]
            .iter()
            .find_map(|k| env.get(*k).and_then(|v| v.parse::<u32>().ok()))
            .filter(|&id| id != 0)
            .unwrap_or(0);
        let files = files(&exe_link, comm.trim_end(), &args, |k| env.get(k).cloned());
        let asks_mangohud =
            env.get("MANGOHUD").is_some_and(|v| v == "1") && env.get("DISABLE_MANGOHUD").is_none_or(|v| v != "1");
        found.push(Found { pid, exe, steam_app_id, files, asks_mangohud });
    }
    found
}

/// The nearest process above `pid` whose `environ` reads, and that environment: the parent
/// `stat` names, a few levels up at most.
fn readable_ancestor(proc: &Path, pid: u32) -> Option<(Vec<u8>, PathBuf)> {
    let mut pid = pid;
    for _ in 0..4 {
        pid = parent(&std::fs::read_to_string(proc.join(pid.to_string()).join("stat")).ok()?)?;
        if pid <= 1 {
            return None;
        }
        let dir = proc.join(pid.to_string());
        if let Ok(environ) = std::fs::read(dir.join("environ")) {
            return Some((environ, dir));
        }
    }
    None
}

/// The parent pid in a `/proc/<pid>/stat` line, the field after the state that follows the name,
/// which can hold spaces and parentheses itself.
fn parent(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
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

/// `text` holding the game at `fps`, every line FormalPacer sets in it before replaced. `early`
/// sleeps before the present, as FormalPacer's layer does, which keeps frame times even.
pub fn with_limit(text: &str, fps: u32) -> String {
    with_lines(text, &[format!("fps_limit={fps}"), "fps_limit_method=early".into()])
}

/// The cap in config `text`: its first `fps_limit` value, `None` for none or 0.
fn limit_in(text: &str) -> Option<u32> {
    let line = text.lines().find(|l| key(l) == "fps_limit")?;
    let value = line.split('#').next()?.split_once('=')?.1;
    value.split([',', '+']).next()?.trim().parse().ok().filter(|&f| f > 0)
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

/// Gives every file FormalPacer set a limit in its own lines back, but those in `busy`: files a
/// running game loaded, which MangoHud in it would parse again.
pub fn release_all(busy: &HashSet<String>, config: &mut Config) -> io::Result<()> {
    let files: Vec<String> = config.mangohud_files.keys().filter(|f| !busy.contains(*f)).cloned().collect();
    files.iter().try_for_each(|f| release(f, config))
}

/// Writes `fps` into the game's own file, a copy of the one it loads otherwise the first time,
/// noting what the file held before so [`release`] can give it back.
fn write(files: &Files, fps: u32, config: &mut Config) -> io::Result<()> {
    let own = &files.own;
    if let std::collections::btree_map::Entry::Vacant(record) =
        config.mangohud_files.entry(own.to_string_lossy().into_owned())
    {
        let existed = own.is_file();
        let lines = if existed { limit_lines(&std::fs::read_to_string(own)?) } else { Vec::new() };
        record.insert(MangoHudFile { existed, lines });
        crate::config::save(config)?;
    }
    let base = match (own.is_file(), files.loaded()) {
        (true, _) => std::fs::read_to_string(own)?,
        (false, Some(loaded)) => std::fs::read_to_string(loaded)?,
        (false, None) => String::new(),
    };
    let text = with_limit(&base, fps);
    if base == text {
        return Ok(());
    }
    if let Some(dir) = own.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(own, text)
}

/// One running game's MangoHud limit.
pub struct Limit {
    files: Files,
    /// The game loaded its own file at its start, which MangoHud in it now watches: never written
    /// until the game exits.
    watched: bool,
    /// The cap this run holds, read from that file.
    running: Option<u32>,
    /// The cap the file gives the game's next start, once written, or once the game exits.
    next: Option<u32>,
}

impl Limit {
    /// For a game seen now, which loaded its config a moment ago: its own file, if there, is the
    /// one it loaded.
    pub fn new(files: Files) -> Self {
        let text = std::fs::read_to_string(&files.own).ok();
        let running = text.as_deref().and_then(limit_in);
        Self { files, watched: text.is_some(), running, next: running }
    }

    /// The game's own file.
    pub fn own(&self) -> String {
        self.files.own.to_string_lossy().into_owned()
    }

    pub fn watched(&self) -> bool {
        self.watched
    }

    /// The cap this run holds.
    pub fn running(&self) -> Option<u32> {
        self.running
    }

    /// The cap the game's next start gets.
    pub fn next(&self) -> Option<u32> {
        self.next
    }

    /// The planner's cap for this game, from its next start. Written now when the game does not
    /// watch its file, otherwise by [`Limit::settle`] once it exits.
    pub fn want(&mut self, fps: f64, config: &mut Config) -> io::Result<()> {
        let fps = fps.round() as u32;
        if fps == 0 || self.next == Some(fps) {
            return Ok(());
        }
        if !self.watched {
            write(&self.files, fps, config)?;
        }
        self.next = Some(fps);
        Ok(())
    }

    /// After the game exits: the cap that waited for it.
    pub fn settle(&self, config: &mut Config) -> io::Result<()> {
        match self.next {
            Some(fps) if self.watched && self.next != self.running => write(&self.files, fps, config),
            _ => Ok(()),
        }
    }

    /// After [`release_all`] or [`release`]: the file no longer holds FormalPacer's cap.
    pub fn released(&mut self) {
        self.next = None;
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
            with_limit(owner, 138),
            "horizontal\nhud_compact\ntoggle_hud=Shift_R+F12\ntoggle_fps_limit=Shift_L+F1\nposition=top-left\nfps_limit=138\nfps_limit_method=early\n"
        );
        assert_eq!(limit_in(owner), Some(30));
        assert_eq!(limit_in("fps_limit=0\n"), None);
        assert_eq!(limit_in("gpu_temp\n"), None);
        assert_eq!(limit_lines(owner), vec!["fps_limit=30,60 # two".to_owned()]);
        assert_eq!(with_lines(&with_limit(owner, 90), &limit_lines(owner)), with_lines(owner, &limit_lines(owner)));
        assert!(deletable(Path::new("/h/.config/MangoHud/wine-Game.conf")));
        assert!(!deletable(Path::new("/h/.config/MangoHud/MangoHud.conf")));
        assert!(!deletable(Path::new("/h/wine-Game.conf")));
    }

    #[test]
    fn takes_out_the_log_an_older_formalpacer_asked_for() {
        let text = with_limit("gpu_temp\nautostart_log=1\nlog_interval=0\noutput_folder=/run/user/1000/x\n", 48);
        assert_eq!(text, "gpu_temp\nfps_limit=48\nfps_limit_method=early\n");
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
    fn finds_a_game_easy_anti_cheat_hides_through_its_launcher() {
        let root = std::env::temp_dir().join(format!("fpmangohidden-{}", std::process::id()));
        let bin = root.join("games/Fortnite/FortniteGame/Binaries/Win64");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("FortniteClient-Win64-Shipping_EAC_EOS.exe"), b"").unwrap();
        let exe = |name: &str| format!("Z:{}", bin.join(name).display()).replace('/', "\\");
        let proc = root.join("proc");
        // EAC's launcher: everything readable, no Vulkan.
        let launcher = proc.join("21");
        std::fs::create_dir_all(&launcher).unwrap();
        std::fs::write(launcher.join("cmdline"), format!("{}\0", exe("FortniteClient-Win64-Shipping_EAC_EOS.exe")))
            .unwrap();
        std::fs::write(launcher.join("environ"), "HOME=/home/k\0WINEPREFIX=/home/k/pfx\0MANGOHUD=1\0").unwrap();
        std::fs::write(launcher.join("maps"), "").unwrap();
        std::fs::write(launcher.join("comm"), "FortniteClient-\n").unwrap();
        std::fs::write(launcher.join("stat"), "21 (FortniteClient-) S 1 21 21 0").unwrap();
        std::os::unix::fs::symlink("/p/files/bin/wine64-preloader", launcher.join("exe")).unwrap();
        // The game: no environ, maps or exe link, as the anti-cheat leaves it to other processes.
        let game = proc.join("22");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(
            game.join("cmdline"),
            format!("{}\0-epicapp=Fortnite\0", exe("FortniteClient-Win64-Shipping.exe")),
        )
        .unwrap();
        std::fs::write(game.join("comm"), "GameThread\n").unwrap();
        std::fs::write(game.join("stat"), "22 (Game Thread (x)) S 21 22 22 0").unwrap();

        let found = find(&proc, &HashSet::new(), &mut HashMap::new());
        assert_eq!(found.iter().map(|f| f.pid).collect::<Vec<_>>(), vec![22]);
        assert!(found[0].asks_mangohud);
        assert_eq!(
            found[0].files.as_ref().map(|f| f.own.clone()),
            Some(PathBuf::from("/home/k/.config/MangoHud/wine-FortniteClient-Win64-Shipping.conf"))
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reads_the_parent_past_a_name_with_parentheses() {
        assert_eq!(parent("22 (Game Thread (x)) S 21 22 22 0"), Some(21));
        assert_eq!(parent("22 (x"), None);
    }

    #[test]
    fn sets_and_gives_back_the_games_file() {
        let root = std::env::temp_dir().join(format!("fpmangofile-{}", std::process::id()));
        let dir = root.join("MangoHud");
        std::fs::create_dir_all(&dir).unwrap();
        let shared = dir.join("MangoHud.conf");
        std::fs::write(&shared, "gpu_temp\n").unwrap();
        let files = Files { own: dir.join("wine-Game.conf"), rest: vec![dir.join("missing.conf"), shared.clone()] };
        let mut config = Config::default();
        // The game loaded the shared file, so its own is free to write: the next start reads it.
        let mut limit = Limit::new(files.clone());
        assert!(!limit.watched());
        limit.want(137.6, &mut config).unwrap();
        assert_eq!(std::fs::read_to_string(&files.own).unwrap(), "gpu_temp\nfps_limit=138\nfps_limit_method=early\n");
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "gpu_temp\n");
        assert_eq!((limit.running(), limit.next()), (None, Some(138)));
        limit.want(90., &mut config).unwrap();
        assert!(std::fs::read_to_string(&files.own).unwrap().contains("fps_limit=90\n"));

        // The next run loaded that file: a new cap waits for it to exit.
        let mut limit = Limit::new(files.clone());
        assert!(limit.watched());
        assert_eq!(limit.running(), Some(90));
        let before = std::fs::metadata(&files.own).unwrap().modified().unwrap();
        limit.want(120., &mut config).unwrap();
        assert_eq!(std::fs::metadata(&files.own).unwrap().modified().unwrap(), before);
        assert!(std::fs::read_to_string(&files.own).unwrap().contains("fps_limit=90\n"));
        let busy = HashSet::from([limit.own()]);
        release_all(&busy, &mut config).unwrap();
        assert!(files.own.exists());
        limit.settle(&mut config).unwrap();
        assert!(std::fs::read_to_string(&files.own).unwrap().contains("fps_limit=120\n"));
        release(&limit.own(), &mut config).unwrap();
        assert!(!files.own.exists());
        assert!(config.mangohud_files.is_empty());

        // A file of the owner's keeps everything else and gets its own limit back.
        std::fs::write(&files.own, "cpu_temp\nfps_limit=60\n").unwrap();
        std::fs::remove_file(&shared).unwrap();
        let mut limit = Limit { watched: false, ..Limit::new(files.clone()) };
        limit.want(138., &mut config).unwrap();
        assert_eq!(std::fs::read_to_string(&files.own).unwrap(), "cpu_temp\nfps_limit=138\nfps_limit_method=early\n");
        release_all(&HashSet::new(), &mut config).unwrap();
        assert_eq!(std::fs::read_to_string(&files.own).unwrap(), "cpu_temp\nfps_limit=60\n");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
