//! "Set as default file manager" on Linux, for this user only: folders opened from other apps
//! (`xdg-open`, desktop shortcuts) and "Show in folder" in browsers and other apps land in
//! timfolders. Three files:
//!
//! * `timfolders.desktop` in `$XDG_DATA_HOME/applications` (also lists us in "Open with");
//! * `inode/directory=timfolders.desktop` in `$XDG_CONFIG_HOME/mimeapps.list` (and in a
//!   desktop-specific `<desktop>-mimeapps.list` that already sets folders, since that one wins).
//!   The default it replaces is kept under `[X-rustyfiles]` and put back by [`disable`];
//! * a D-Bus activation file for `org.freedesktop.FileManager1`, so "Show in folder" starts
//!   `timfolders --file-manager-service` (see `fm_service`) when nothing serves it.
//!
//! `classes_root` is Windows' registry root ([`CLASSES`]: the user's real folders); tests pass a
//! scratch folder instead (with `config/` and `data/` under it).
use std::path::{Path, PathBuf};

pub const CLASSES: &str = r"Software\Classes";
/// Archive types timfolders browses (Windows offers them in Default apps; unused on Linux).
pub const ARCHIVE_EXTS: [&str; 9] = [".zip", ".7z", ".rar", ".tar", ".tgz", ".txz", ".tzst", ".tbz2", ".tbz"];
/// Name under Windows' RegisteredApplications.
pub const APP_NAME: &str = "timfolders";
/// Our desktop entry's id.
pub const DESKTOP_ID: &str = "timfolders.desktop";
/// The D-Bus service timfolders answers as default file manager.
pub const SERVICE: &str = "org.freedesktop.FileManager1";
/// The argument D-Bus activation starts us with (no window: see `fm_service`).
pub const SERVICE_ARG: &str = "--file-manager-service";
const FOLDER: &str = "inode/directory";
const OURS: &str = "X-rustyfiles";

struct Places {
    config: PathBuf,
    data: PathBuf,
}

fn places(classes_root: &str) -> Option<Places> {
    if classes_root == CLASSES {
        return Some(Places { config: dirs::config_dir()?, data: dirs::data_dir()? });
    }
    let base = PathBuf::from(classes_root);
    Some(Places { config: base.join("config"), data: base.join("data") })
}

impl Places {
    fn desktop_file(&self) -> PathBuf {
        self.data.join("applications").join(DESKTOP_ID)
    }
    fn service_file(&self) -> PathBuf {
        self.data.join("dbus-1").join("services").join(format!("{SERVICE}.service"))
    }
    /// The user's mimeapps.list files, highest priority first: desktop-specific, then generic.
    fn mimeapps(&self) -> Vec<PathBuf> {
        let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        desktops
            .split(':')
            .filter(|d| !d.is_empty())
            .map(|d| self.config.join(format!("{}-mimeapps.list", d.to_lowercase())))
            .chain([self.config.join("mimeapps.list")])
            .collect()
    }
}

// ---- mimeapps.list editing (a key file: groups of key=value lines) ----

/// The lines of `text` split into groups; the first has no header.
fn groups(text: &str) -> Vec<(Option<String>, Vec<String>)> {
    let mut out: Vec<(Option<String>, Vec<String>)> = vec![(None, Vec::new())];
    for line in text.lines() {
        let t = line.trim();
        if let Some(g) = t.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            out.push((Some(g.to_string()), Vec::new()));
        } else {
            out.last_mut().unwrap().1.push(line.to_string());
        }
    }
    out
}

fn write_groups(gs: &[(Option<String>, Vec<String>)]) -> String {
    let mut out = String::new();
    for (name, lines) in gs {
        if let Some(n) = name {
            if !out.is_empty() && !out.ends_with("\n\n") {
                out.push('\n');
            }
            out.push_str(&format!("[{n}]\n"));
        }
        // blank lines at a group's end are rewritten as one separator above
        let end = lines.iter().rposition(|l| !l.trim().is_empty()).map_or(0, |i| i + 1);
        for l in &lines[..end] {
            out.push_str(l);
            out.push('\n');
        }
    }
    out
}

fn get(gs: &[(Option<String>, Vec<String>)], group: &str, key: &str) -> Option<String> {
    let (_, lines) = gs.iter().find(|(n, _)| n.as_deref() == Some(group))?;
    lines.iter().find_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == key).map(|(_, v)| v.trim().to_string()))
}

/// Sets (`Some`) or removes (`None`) `key` in `group`, creating the group when needed.
fn set(gs: &mut Vec<(Option<String>, Vec<String>)>, group: &str, key: &str, value: Option<&str>) {
    let i = match gs.iter().position(|(n, _)| n.as_deref() == Some(group)) {
        Some(i) => i,
        None if value.is_none() => return,
        None => {
            gs.push((Some(group.to_string()), Vec::new()));
            gs.len() - 1
        }
    };
    let lines = &mut gs[i].1;
    let at = lines.iter().position(|l| l.split_once('=').is_some_and(|(k, _)| k.trim() == key));
    match (at, value) {
        (Some(at), Some(v)) => lines[at] = format!("{key}={v}"),
        (None, Some(v)) => {
            let end = lines.iter().rposition(|l| !l.trim().is_empty()).map_or(0, |i| i + 1);
            lines.insert(end, format!("{key}={v}"));
        }
        (Some(at), None) => {
            lines.remove(at);
        }
        (None, None) => {}
    }
    if lines.iter().all(|l| l.trim().is_empty()) && group == OURS {
        gs.remove(i);
    }
}

/// The first app listed as `mime`'s default in mimeapps.list `text`.
fn default_in(text: &str, mime: &str) -> Option<String> {
    let v = get(&groups(text), "Default Applications", mime)?;
    v.split(';').map(str::trim).find(|s| !s.is_empty()).map(str::to_string)
}

/// `text` with `id` as `mime`'s default; the default it replaces is remembered (once).
fn with_default(text: &str, mime: &str, id: &str) -> String {
    let mut gs = groups(text);
    let old = get(&gs, "Default Applications", mime);
    let remembered = format!("previous-{mime}");
    if let Some(old) = old.filter(|o| !o.split(';').any(|s| s.trim() == id)) {
        set(&mut gs, OURS, &remembered, Some(&old));
    }
    set(&mut gs, "Default Applications", mime, Some(&format!("{id};")));
    write_groups(&gs)
}

/// `text` with `mime`'s remembered default back (or no default of ours) when `id` is it.
fn without_default(text: &str, mime: &str, id: &str) -> String {
    let mut gs = groups(text);
    let remembered = format!("previous-{mime}");
    let previous = get(&gs, OURS, &remembered);
    if default_in(text, mime).as_deref() == Some(id) {
        set(&mut gs, "Default Applications", mime, previous.as_deref());
    }
    set(&mut gs, OURS, &remembered, None);
    write_groups(&gs)
}

// ---- the registration ----

fn desktop_entry(exe: &str) -> String {
    let exe = crate::sandbox::exec_for(exe);
    // inside Flatpak the icon is exported under the app id
    let icon = match crate::sandbox::flatpak_id() {
        Some(id) => id,
        None if icon_installed() => "timfolders",
        None => "system-file-manager",
    };
    format!(
        "[Desktop Entry]\nType=Application\nName=TimFolders\nGenericName=File Manager\nComment=Browse files and folders\n\
         Exec={exe} %U\nIcon={icon}\nTerminal=false\nCategories=System;FileTools;FileManager;\n\
         MimeType=inode/directory;\nStartupWMClass=timfolders\n"
    )
}

/// The system data directories (`XDG_DATA_DIRS`, the spec's defaults when unset): where a
/// package installs desktop entries and icons.
fn data_dirs() -> Vec<PathBuf> {
    std::env::var("XDG_DATA_DIRS").ok().filter(|s| !s.is_empty()).map_or_else(
        || vec![PathBuf::from("/usr/local/share"), PathBuf::from("/usr/share")],
        |dirs| dirs.split(':').filter(|d| !d.is_empty()).map(PathBuf::from).collect(),
    )
}

/// Whether TimFolders' own icon is installed where the icon theme reads it: the package's
/// (`hicolor/…/apps/timfolders.*` under XDG_DATA_DIRS) or the user's (XDG_DATA_HOME, which
/// [`ensure_entry`'s companion in rf-app writes for a packageless binary). This entry
/// replaces the package's (same name), so it should look the same.
fn icon_installed() -> bool {
    let user = dirs::data_dir().is_some_and(|d| {
        let hicolor = d.join("icons/hicolor");
        hicolor.join("scalable/apps/timfolders.svg").exists() || hicolor.join("256x256/apps/timfolders.png").exists()
    });
    user || data_dirs().iter().any(|d| {
        let hicolor = d.join("icons/hicolor");
        hicolor.join("scalable/apps/timfolders.svg").exists() || hicolor.join("256x256/apps/timfolders.png").exists()
    })
}

/// Whether a `timfolders.desktop` is installed for the whole system (a package did): then
/// the desktop resolves the window without the user having an entry of their own.
fn system_entry_exists() -> bool {
    data_dirs().iter().any(|d| d.join("applications").join(DESKTOP_ID).exists())
}

fn service_entry(exe: &str) -> String {
    format!("[D-BUS Service]\nName={SERVICE}\nExec={} {SERVICE_ARG}\n", crate::sandbox::exec_for(exe))
}

/// Asks the session bus to read its service files again: it read them when it started, maybe
/// before our activation file (or its folder) existed, and would start another file manager.
fn reload_bus() {
    let reload = || -> zbus::Result<()> {
        let conn = zbus::blocking::Connection::session()?;
        zbus::blocking::fdo::DBusProxy::new(&conn)?.reload_config()?;
        Ok(())
    };
    if let Err(e) = reload() {
        log::warn!("D-Bus ReloadConfig: {e}");
    }
}

fn write(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, text)?;
    Ok(())
}

/// Makes `exe` the user's default file manager.
pub fn enable(exe: &str, classes_root: &str) -> anyhow::Result<()> {
    let pl = places(classes_root).ok_or_else(|| anyhow::anyhow!("no config folder"))?;
    write(&pl.desktop_file(), &desktop_entry(exe))?;
    write(&pl.service_file(), &service_entry(exe))?;
    if classes_root == CLASSES {
        reload_bus();
    }
    let files = pl.mimeapps();
    let generic = files.last().cloned();
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        // a desktop-specific file only when it already decides folders (it would win)
        if Some(&f) == generic.as_ref() || default_in(&text, FOLDER).is_some() {
            write(&f, &with_default(&text, FOLDER, DESKTOP_ID))?;
        }
    }
    Ok(())
}

/// Puts the previous default file manager back and stops answering "Show in folder".
pub fn disable(classes_root: &str) -> anyhow::Result<()> {
    let pl = places(classes_root).ok_or_else(|| anyhow::anyhow!("no config folder"))?;
    for f in pl.mimeapps() {
        let Ok(text) = std::fs::read_to_string(&f) else { continue };
        let new = without_default(&text, FOLDER, DESKTOP_ID);
        if new != text {
            write(&f, &new)?;
        }
    }
    match std::fs::remove_file(pl.service_file()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    if classes_root == CLASSES {
        reload_bus();
    }
    // the desktop entry stays: it lists timfolders in "Open with" for folders
    Ok(())
}

/// Makes `id` (a desktop entry, `org.kde.haruna.desktop`) the default app for `mime` for this
/// user, system-wide: in `$XDG_CONFIG_HOME/mimeapps.list`, which xdg-open, KDE, GNOME and other
/// apps read, and in a desktop-specific `<desktop>-mimeapps.list` that already decides the
/// type (it would win). The app also goes first in the type's added associations.
pub fn set_default_app(mime: &str, id: &str) -> anyhow::Result<()> {
    let pl = places(CLASSES).ok_or_else(|| anyhow::anyhow!("no config folder"))?;
    set_default_app_in(&pl, mime, id)
}

fn set_default_app_in(pl: &Places, mime: &str, id: &str) -> anyhow::Result<()> {
    let files = pl.mimeapps();
    let generic = files.last().cloned();
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        if Some(&f) != generic.as_ref() && default_in(&text, mime).is_none() {
            continue;
        }
        let mut gs = groups(&text);
        set(&mut gs, "Default Applications", mime, Some(&format!("{id};")));
        let added = get(&gs, "Added Associations", mime).unwrap_or_default();
        let others = added.split(';').map(str::trim).filter(|s| !s.is_empty() && *s != id);
        let list: Vec<&str> = std::iter::once(id).chain(others).collect();
        set(&mut gs, "Added Associations", mime, Some(&format!("{};", list.join(";"))));
        let new = write_groups(&gs);
        if new != text {
            write(&f, &new)?;
        }
    }
    Ok(())
}

/// Whether folders open in timfolders: the first of the user's mimeapps.list files that names a
/// folder app names ours.
pub fn is_enabled(classes_root: &str) -> bool {
    let Some(pl) = places(classes_root) else { return false };
    pl.mimeapps().iter().find_map(|f| std::fs::read_to_string(f).ok().and_then(|t| default_in(&t, FOLDER))).as_deref() == Some(DESKTOP_ID)
}

/// The program of a desktop entry's `Exec=` line: the first token, unquoted, with `%%`
/// back to `%` (the key file spec's escapes).
fn exec_program(text: &str) -> Option<String> {
    let exec = text.lines().find_map(|l| l.strip_prefix("Exec="))?;
    let first = match exec.strip_prefix('"') {
        Some(rest) => {
            // inside quotes: \x escapes x
            let mut out = String::new();
            let mut chars = rest.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => out.extend(chars.next()),
                    '"' => break,
                    c => out.push(c),
                }
            }
            out
        }
        None => exec.split_whitespace().next()?.to_string(),
    };
    Some(first.replace("%%", "%"))
}

/// The exe our desktop entry starts (None when not enabled).
pub fn registered_exe(classes_root: &str) -> Option<PathBuf> {
    if !is_enabled(classes_root) {
        return None;
    }
    let text = std::fs::read_to_string(places(classes_root)?.desktop_file()).ok()?;
    Some(PathBuf::from(exec_program(&text)?))
}

/// While we are the default, a desktop entry pointing at an exe that no longer exists (moved,
/// rebuilt elsewhere) would leave folders opening nowhere: point it at `current`. True when it
/// re-registered.
pub fn heal(current: &str, classes_root: &str) -> bool {
    // inside Flatpak the entry runs `flatpak run`, which doesn't move
    if crate::sandbox::is_flatpak() {
        return false;
    }
    match registered_exe(classes_root) {
        Some(old) if !old.exists() && Path::new(current).exists() => enable(current, classes_root).is_ok(),
        _ => false,
    }
}

/// Makes sure a desktop entry that resolves this window exists, so the desktop can show
/// TimFolders' icon and pin it: Plasma and GNOME tie a window to its entry through
/// StartupWMClass and the entry's Exec line, and cannot pin what they cannot resolve (the
/// taskbar shows "?" and a pin stored from an unresolved window dies with the window). The
/// package's entry (XDG_DATA_DIRS) or the user's own entry already covering this exe does;
/// a user entry whose program vanished (moved, rebuilt elsewhere) is re-pointed here.
/// Inside Flatpak the bundle ships its own entry. True when something was written.
pub fn ensure_entry(exe: &str, classes_root: &str) -> anyhow::Result<bool> {
    if crate::sandbox::is_flatpak() {
        return Ok(false);
    }
    let Some(pl) = places(classes_root) else { return Ok(false) };
    let user = pl.desktop_file();
    if user.exists() {
        let Ok(text) = std::fs::read_to_string(&user) else { return Ok(false) };
        match exec_program(&text) {
            // already ours
            Some(old) if old == exe => return Ok(false),
            // a live program of someone else's (a source build next to an installed copy,
            // a hand-written entry): leave it alone
            Some(old) if Path::new(&old).exists() => return Ok(false),
            // ours with the program gone, or no Exec at all: re-point it here
            _ => {}
        }
    } else if system_entry_exists() {
        return Ok(false);
    }
    write(&user, &desktop_entry(exe))?;
    Ok(true)
}

/// timfolders was called rustyfiles before (desktop entry `old_id`, `rustyfiles.desktop`). When
/// that entry's program is gone (the old package was removed) it is taken over for `exe`: if
/// it was the default file manager, ours is now (the file manager it replaced stays
/// remembered, for [`disable`]); either way the old entry goes, and ours lists timfolders in
/// "Open with". An entry whose program still exists is left alone, so a source build next to
/// an installed copy changes nothing. True when it changed anything.
pub fn adopt_renamed(old_id: &str, exe: &str, classes_root: &str) -> bool {
    let Some(pl) = places(classes_root) else { return false };
    let old_file = pl.data.join("applications").join(old_id);
    let Ok(text) = std::fs::read_to_string(&old_file) else { return false };
    let prog = text.lines().find_map(|l| l.strip_prefix("Exec=")).map(crate::dialogs::exec_args).and_then(|a| a.into_iter().next());
    if !prog.is_some_and(|p| Path::new(&p).is_absolute() && !Path::new(&p).exists()) {
        return false;
    }
    let mut was_default = false;
    for f in pl.mimeapps() {
        let Ok(t) = std::fs::read_to_string(&f) else { continue };
        if default_in(&t, FOLDER).as_deref() == Some(old_id) {
            // in place: the default from before rustyfiles is still the one remembered
            let mut gs = groups(&t);
            set(&mut gs, "Default Applications", FOLDER, Some(&format!("{DESKTOP_ID};")));
            if write(&f, &write_groups(&gs)).is_err() {
                return false;
            }
            was_default = true;
        }
    }
    let _ = write(&pl.desktop_file(), &desktop_entry(exe));
    if was_default {
        let _ = write(&pl.service_file(), &service_entry(exe));
        if classes_root == CLASSES {
            reload_bus();
        }
    }
    let _ = std::fs::remove_file(&old_file);
    true
}

/// Windows brings its archive registration up to date here; Linux has none.
pub fn add_archives(_exe: &str, _classes_root: &str) -> bool {
    false
}

/// True when the argument should be handed back to Explorer (shell namespaces, non-folders).
pub fn should_forward_to_explorer(arg: &str) -> bool {
    let a = arg.trim().trim_matches('"');
    !a.is_empty()
        && (a.starts_with("::") || a.starts_with("shell:")
            || !std::path::Path::new(a).is_dir())
}
/// Explorer opens folders through the same `Folder\shell\open` verb we take over, so an
/// argument we hand to it can come straight back (a server root like `\\nas`, a folder that
/// looked like a file). Forwards are remembered for a few seconds to break such a loop.
fn forward_log() -> std::path::PathBuf {
    crate::private_tmp::root_dir().unwrap_or_else(|_| crate::private_tmp::root()).join("forward.txt")
}
fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}
/// True when `arg` was handed to Explorer within the last few seconds.
pub fn forwarded_recently(arg: &str) -> bool {
    forwarded_within(&forward_log(), arg, now_ms(), 5_000)
}
/// Remembers that `arg` is being handed to Explorer.
pub fn note_forward(arg: &str) {
    note_in(&forward_log(), arg, now_ms());
}
fn forwarded_within(
    log: &std::path::Path,
    arg: &str,
    now: u128,
    window_ms: u128,
) -> bool {
    let Ok(text) = std::fs::read_to_string(log) else { return false };
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .any(|(t, a)| {
            a == arg
                && t.parse::<u128>().is_ok_and(|t| now.saturating_sub(t) <= window_ms)
        })
}
fn note_in(log: &std::path::Path, arg: &str, now: u128) {
    let old = std::fs::read_to_string(log).unwrap_or_default();
    let mut lines: Vec<&str> = old.lines().filter(|l| !l.is_empty()).collect();
    let keep = lines.len().saturating_sub(7);
    lines.drain(..keep);
    let mut out: String = lines.iter().map(|l| format!("{l}\n")).collect();
    out.push_str(&format!("{now}\t{arg}\n"));
    let _ = std::fs::write(log, out);
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOLPHIN: &str = "[Added Associations]\nvideo/mp4=mpv.desktop;\n\n[Default Applications]\ninode/directory=org.kde.dolphin.desktop;\ntext/plain=org.gnome.TextEditor.desktop;\n";

    #[test]
    fn default_app_for_a_type() {
        let base = std::env::temp_dir().join(format!("rf-defapp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let pl = places(base.to_str().unwrap()).unwrap();
        let list = pl.config.join("mimeapps.list");
        std::fs::create_dir_all(&pl.config).unwrap();
        std::fs::write(&list, DOLPHIN).unwrap();
        set_default_app_in(&pl, "video/mp4", "org.kde.haruna.desktop").unwrap();
        let text = std::fs::read_to_string(&list).unwrap();
        assert_eq!(default_in(&text, "video/mp4").as_deref(), Some("org.kde.haruna.desktop"), "{text}");
        assert!(text.contains("video/mp4=org.kde.haruna.desktop;mpv.desktop;"), "added first: {text}");
        assert_eq!(default_in(&text, FOLDER).as_deref(), Some("org.kde.dolphin.desktop"), "others untouched");
        // again: nothing doubles up
        set_default_app_in(&pl, "video/mp4", "org.kde.haruna.desktop").unwrap();
        assert_eq!(std::fs::read_to_string(&list).unwrap(), text);
        // back to mpv
        set_default_app_in(&pl, "video/mp4", "mpv.desktop").unwrap();
        let back = std::fs::read_to_string(&list).unwrap();
        assert_eq!(default_in(&back, "video/mp4").as_deref(), Some("mpv.desktop"));
        assert!(back.contains("video/mp4=mpv.desktop;org.kde.haruna.desktop;"), "{back}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mimeapps_default_round_trip() {
        let on = with_default(DOLPHIN, FOLDER, DESKTOP_ID);
        assert_eq!(default_in(&on, FOLDER).as_deref(), Some(DESKTOP_ID));
        assert_eq!(default_in(&on, "text/plain").as_deref(), Some("org.gnome.TextEditor.desktop"), "other types untouched");
        assert!(on.contains("[X-rustyfiles]\nprevious-inode/directory=org.kde.dolphin.desktop;\n"), "{on}");
        // enabling twice keeps Dolphin as the one to go back to
        let twice = with_default(&on, FOLDER, DESKTOP_ID);
        assert_eq!(twice, on);
        assert_eq!(without_default(&on, FOLDER, DESKTOP_ID), DOLPHIN);
        // no previous default: ours is just removed
        let fresh = with_default("", FOLDER, DESKTOP_ID);
        assert_eq!(fresh, "[Default Applications]\ninode/directory=timfolders.desktop;\n");
        assert_eq!(default_in(&without_default(&fresh, FOLDER, DESKTOP_ID), FOLDER), None);
        // someone else became the default since: disabling leaves them be
        let changed = on.replace("inode/directory=timfolders.desktop;", "inode/directory=nautilus.desktop;");
        assert_eq!(default_in(&without_default(&changed, FOLDER, DESKTOP_ID), FOLDER).as_deref(), Some("nautilus.desktop"));
    }

    #[test]
    fn ensure_entry_writes_and_heals() {
        let base = std::env::temp_dir().join(format!("rf-ensure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.to_string_lossy().into_owned();
        let user = base.join("data/applications/timfolders.desktop");

        // nothing anywhere: the entry appears, carrying the exe and the matching StartupWMClass
        assert!(ensure_entry("/opt/timfolders/timfolders", &root).unwrap());
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(text.contains("Exec=/opt/timfolders/timfolders %U\n"), "{text}");
        assert!(text.contains("StartupWMClass=timfolders\n"), "{text}");
        // again: it is already ours, nothing is rewritten
        assert!(!ensure_entry("/opt/timfolders/timfolders", &root).unwrap());

        // the program is gone: re-pointed at the new one
        assert!(ensure_entry("/new/place/timfolders", &root).unwrap());
        assert!(std::fs::read_to_string(&user).unwrap().contains("Exec=/new/place/timfolders %U\n"));

        // an entry whose program still exists stays as it is (a source build beside an install)
        std::fs::write(&user, "[Desktop Entry]\nExec=/bin/sh %U\n").unwrap();
        assert!(!ensure_entry("/new/place/timfolders", &root).unwrap());
        assert!(std::fs::read_to_string(&user).unwrap().contains("Exec=/bin/sh %U\n"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn enable_and_disable_in_a_scratch_home() {
        let base = std::env::temp_dir().join(format!("rf-dfm-{}", std::process::id()));
        let root = base.to_string_lossy().into_owned();
        std::fs::create_dir_all(base.join("config")).unwrap();
        std::fs::write(base.join("config/mimeapps.list"), DOLPHIN).unwrap();
        assert!(!is_enabled(&root));
        enable("/opt/rusty files/timfolders", &root).unwrap();
        assert!(is_enabled(&root));
        assert_eq!(registered_exe(&root), Some(PathBuf::from("/opt/rusty files/timfolders")));
        let desktop = std::fs::read_to_string(base.join("data/applications/timfolders.desktop")).unwrap();
        assert!(desktop.contains("Exec=\"/opt/rusty files/timfolders\" %U\n"), "{desktop}");
        let service = std::fs::read_to_string(base.join("data/dbus-1/services/org.freedesktop.FileManager1.service")).unwrap();
        assert!(service.contains("Exec=\"/opt/rusty files/timfolders\" --file-manager-service\n"), "{service}");
        // the exe moved: heal points the entry at the new one
        let me = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        assert!(heal(&me, &root));
        assert_eq!(registered_exe(&root), Some(PathBuf::from(&me)));
        disable(&root).unwrap();
        assert!(!is_enabled(&root));
        assert_eq!(std::fs::read_to_string(base.join("config/mimeapps.list")).unwrap(), DOLPHIN, "Dolphin is back");

        // a default set by rustyfiles (the old name) whose program is gone becomes ours
        std::fs::write(
            base.join("config/mimeapps.list"),
            "[Default Applications]\ninode/directory=rustyfiles.desktop;\n\n[X-rustyfiles]\nprevious-inode/directory=org.kde.dolphin.desktop;\n",
        )
        .unwrap();
        std::fs::write(base.join("data/applications/rustyfiles.desktop"), "[Desktop Entry]\nExec=/nonexistent/rustyfiles/rustyfiles %U\n").unwrap();
        assert!(adopt_renamed("rustyfiles.desktop", "/usr/lib/timfolders/timfolders", &root));
        assert!(is_enabled(&root));
        assert_eq!(registered_exe(&root), Some(PathBuf::from("/usr/lib/timfolders/timfolders")));
        assert!(!base.join("data/applications/rustyfiles.desktop").exists());
        assert!(!adopt_renamed("rustyfiles.desktop", "/usr/lib/timfolders/timfolders", &root), "once");
        disable(&root).unwrap();
        assert!(std::fs::read_to_string(base.join("config/mimeapps.list")).unwrap().contains("inode/directory=org.kde.dolphin.desktop"), "Dolphin comes back");
        // an old entry whose program still exists is left alone
        std::fs::write(base.join("data/applications/rustyfiles.desktop"), "[Desktop Entry]\nExec=/bin/sh %U\n").unwrap();
        assert!(!adopt_renamed("rustyfiles.desktop", "/usr/lib/timfolders/timfolders", &root));
        assert!(!base.join("data/dbus-1/services/org.freedesktop.FileManager1.service").exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
