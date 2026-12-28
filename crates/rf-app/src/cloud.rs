//! Cloud folders (Settings → Cloud folders): folders on rclone accounts — Google Drive,
//! OneDrive, SFTP, … — mounted as ordinary folders by the system's rclone. This module
//! keeps rclone's live state (installed? which version? what is mounted?) and the actions
//! the settings page and the sidebar rows offer: mount, unmount, install rclone, adopt a
//! mount started outside rfiles. The "Add cloud folder" window — the whole connection,
//! account and folder, in one window — lives in [`crate::cloud_add`].
//!
//! No daemon of ours: mounts are rclone's own `--daemon` mode, so they outlive rfiles,
//! and they are found by reading /proc/mounts — which also sees mounts started elsewhere.
//! The settings page's markup lives in `cloud_page.rs` (a child of Settings), the sidebar
//! section in `cloud_sidebar.rs` (a child of the workspace).

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt as _;
use gpui_kit::*;

use crate::prompt::{self, Choice, Kind};
use crate::settings::{self, CloudFolder, Settings};
use crate::t;

/// What rclone can do right now, shared by all windows: readers take a [`clone`]d copy
/// each render, changes redraw through [`App::refresh_windows`].
#[derive(Clone, Default)]
pub struct Status {
    /// The first `rclone version` check has come back.
    pub checked: bool,
    /// The rclone to run — one rfiles installed under `~/.local/bin` beats the one on
    /// `PATH`; `None` → rclone isn't installed anywhere.
    pub bin: Option<PathBuf>,
    /// The version that rclone reports ("1.76.1").
    pub version: Option<String>,
    /// The live mounts, wherever they were started.
    pub mounts: Vec<rf_linux::rclone::Mount>,
    /// The names of the folders with a mount/unmount/delete running.
    pub busy: HashSet<String>,
    /// The last failure the user should see (the page shows it above the list).
    pub error: Option<String>,
    /// The last success line ("Mounted Photos."), shown the same place until the next.
    pub note: Option<String>,
    /// The folders mounted outside rfiles, waiting to be adopted (the page's hint).
    pub stray: Vec<rf_linux::rclone::Mount>,
}
impl Global for Status {}

/// A copy of rclone's current state for rendering.
pub fn status(cx: &App) -> Status {
    cx.try_global::<Status>().cloned().unwrap_or_default()
}

pub(crate) fn edit(cx: &mut App, f: impl FnOnce(&mut Status)) {
    if !cx.has_global::<Status>() {
        cx.set_global(Status::default());
    }
    f(cx.global_mut::<Status>());
}

/// Stray = live mounts no enabled or disabled entry owns yet (an adopted mount stops
/// being a stray the moment its entry exists, whether enabled or not).
fn strays(folders: &[CloudFolder], mounts: &[rf_linux::rclone::Mount]) -> Vec<rf_linux::rclone::Mount> {
    mounts.iter().filter(|m| !folders.iter().any(|f| f.mount_point == m.path)).cloned().collect()
}

/// Reads rclone's state (the program, its version, the mount table) in the background;
/// every window redraws when it arrives.
pub fn refresh(cx: &mut App) {
    let work = cx.background_spawn(async {
        let bin = rf_linux::rclone::installed_path();
        let version = bin.as_deref().and_then(|b| rf_linux::rclone::version(b).ok());
        (bin, version, rf_linux::rclone::mounts())
    });
    cx.spawn(async move |cx| {
        let (bin, version, mounts) = work.await;
        let _ = cx.update(|cx| {
            let folders = cx.global::<Settings>().cloud_folders.clone();
            edit(cx, |s| {
                s.checked = true;
                s.bin = bin;
                s.version = version;
                s.stray = strays(&folders, &mounts);
                s.mounts = mounts;
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// What the first window's appearance kicks off, once: the first check, the auto-mount
/// pass, and the quiet 3-second look at the mount table (mounts and unmounts done outside
/// rfiles then follow within a tick, like drives do).
pub fn init(cx: &mut App) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    refresh(cx);
    mount_at_startup(cx);
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
            // a tick of the UI thread every few seconds even when nothing is drawn: the
            // freeze watchdog's heartbeat (see freeze_watch)
            crate::freeze_watch::beat();
            let mounts = cx.background_spawn(async { rf_linux::rclone::mounts() }).await;
            let changed = cx.update(|cx| cx.try_global::<Status>().is_none_or(|s| s.mounts != mounts));
            if changed {
                let _ = cx.update(|cx| {
                    let folders = cx.global::<Settings>().cloud_folders.clone();
                    edit(cx, |s| {
                        s.stray = strays(&folders, &mounts);
                        s.mounts = mounts;
                    });
                    cx.refresh_windows();
                });
            }
        }
    })
    .detach();
}

/// Marks a folder busy/idle (its row's spinner) and redraws.
fn busy(name: &str, on: bool, cx: &mut App) {
    edit(cx, |s| {
        if on {
            s.busy.insert(name.to_string());
        } else {
            s.busy.remove(name);
        }
    });
    cx.refresh_windows();
}

/// The record of the named cloud folder.
pub fn folder(cx: &App, name: &str) -> Option<CloudFolder> {
    cx.global::<Settings>().cloud_folders.iter().find(|f| f.name == name).cloned()
}

/// The enabled cloud folder mounted at this exact path — what tells a sidebar row it's a
/// cloud folder rather than an ordinary folder (only the exact mount point, not below it).
pub fn folder_at_mount_point(cx: &App, path: &Path) -> Option<CloudFolder> {
    cx.global::<Settings>().cloud_folders.iter().find(|f| f.enabled && f.mount_point == path).cloned()
}

/// The service a cloud folder's own tab wears: the brand of its baked-in official logo
/// and the service's own name ("Google Drive"), for a folder whose name matches one of
/// the services rfiles draws a logo for. `None` for any other path — an ordinary folder's
/// tab keeps its own name and picture.
pub fn tab_service(cx: &App, path: &Path) -> Option<(&'static str, &'static str)> {
    let brand = crate::places::cloud_brand(&folder_at_mount_point(cx, path)?.name)?;
    Some((brand, crate::places::cloud_service_name(brand)?))
}

/// Whether that path is a live rclone mount right now.
pub fn path_mounted(cx: &App, path: &Path) -> bool {
    status(cx).mounts.iter().any(|m| m.path == path)
}

/// Where a new folder mounts by default: under `~/.cloud`, hidden from the normal folder
/// views, so a cloud shows in the sidebar and nowhere else — never twice.
pub fn default_mount_point(name: &str) -> PathBuf {
    dirs::home_dir().unwrap_or_default().join(".cloud").join(name)
}

/// The record's extra arguments, as separate command-line words ("" = none).
fn extra_args(f: &CloudFolder) -> Vec<String> {
    f.extra_args.split_whitespace().map(str::to_string).collect()
}

// ---------------------------------------------------------------- mount / unmount

/// Mounts the named folder in the background; the row shows a spinner meanwhile.
/// `after` (used by a sidebar click) says whether the folder can be opened: it runs with
/// the result on the UI thread, and a mount that was already there counts.
pub fn mount(name: &str, after: Option<Box<dyn FnOnce(bool, &mut App) + Send>>, cx: &mut App) {
    let Some(f) = folder(cx, name) else {
        if let Some(after) = after {
            after(false, cx);
        }
        return;
    };
    if path_mounted(cx, &f.mount_point) {
        if let Some(after) = after {
            after(true, cx);
        }
        return;
    }
    let Some(bin) = status(cx).bin.clone() else {
        edit(cx, |s| s.error = Some(t!("rclone isn't installed — install it on the Cloud Folders page").to_string()));
        if let Some(after) = after {
            after(false, cx);
        }
        return;
    };
    busy(name, true, cx);
    let shown = f.name.clone();
    let work = cx.background_spawn(async move {
        rf_linux::rclone::mount(&bin, &f.remote, &f.mount_point, &f.vfs_cache, &extra_args(&f)).map_err(|e| format!("{e:#}"))
    });
    cx.spawn(async move |cx| {
        let r = work.await;
        let _ = cx.update(|cx| {
            busy(&shown, false, cx);
            // no success note: the row's switch already shows the mounted state
            if let Err(e) = &r {
                edit(cx, |s| s.error = Some(format!("{}: {e}", t!("Couldn't mount the cloud folder"))));
            }
            refresh(cx);
            if let Some(after) = after {
                after(r.is_ok(), cx);
            }
        });
    })
    .detach();
}

/// Unmounts the named folder: panes standing inside it go Home first (like a USB drive),
/// then FUSE is asked to release it. The record stays — unmounting isn't removing.
pub fn unmount(name: &str, cx: &mut App) {
    let Some(f) = folder(cx, name) else {
        return;
    };
    if !path_mounted(cx, &f.mount_point) {
        return;
    }
    crate::workspace::release_mount(&f.mount_point, cx);
    busy(name, true, cx);
    let shown = f.name.clone();
    let work = cx.background_spawn(async move { rf_linux::rclone::unmount(&f.mount_point).map_err(|e| format!("{e:#}")) });
    cx.spawn(async move |cx| {
        let r = work.await;
        let _ = cx.update(|cx| {
            busy(&shown, false, cx);
            // no success note: the row's switch already shows the mounted state
            if let Err(e) = &r {
                edit(cx, |s| s.error = Some(format!("{}: {e}", t!("Couldn't unmount the cloud folder"))));
            }
            refresh(cx);
        });
    })
    .detach();
}

/// Mounts every enabled folder ticked "Mount when rfiles starts" that isn't mounted
/// already — once per session, after the mount table was read (so a folder someone
/// mounted by hand at login isn't mounted a second time).
fn mount_at_startup(cx: &mut App) {
    let todo: Vec<String> =
        cx.global::<Settings>().cloud_folders.iter().filter(|f| f.enabled && f.auto_mount).map(|f| f.name.clone()).collect();
    if todo.is_empty() {
        return;
    }
    let work = cx.background_spawn(async { rf_linux::rclone::mounts() });
    cx.spawn(async move |cx| {
        let mounted = work.await;
        let _ = cx.update(|cx| {
            for name in todo {
                let Some(f) = folder(cx, &name) else { continue };
                if mounted.iter().any(|m| m.path == f.mount_point) {
                    continue;
                }
                mount(&name, None, cx);
            }
        });
    })
    .detach();
}

/// Mounts every enabled folder that isn't mounted yet (the page's "Mount all").
pub fn mount_all(cx: &mut App) {
    if status(cx).bin.is_none() {
        return;
    }
    let todo: Vec<String> = {
        let st = status(cx);
        cx.global::<Settings>()
            .cloud_folders
            .iter()
            .filter(|f| f.enabled && !st.mounts.iter().any(|m| m.path == f.mount_point))
            .map(|f| f.name.clone())
            .collect()
    };
    for name in todo {
        mount(&name, None, cx);
    }
}

// ---------------------------------------------------------------- system start

/// What to do with a folder's system-start unit (see [`apply_auto_system`]).
pub enum AutoSystem {
    /// Write the unit file and enable the unit; `start` starts it now too — a folder
    /// that is mounted already keeps its current mount until the next login.
    Enable { start: bool },
    /// Stop the unit if it runs, disable it and remove its file — the folder is going
    /// away, so nothing of it may mount at the next login.
    Remove,
    /// Disable the unit and remove its file, leaving a running mount be until logout or
    /// an explicit unmount — the folder stays, its auto-mount doesn't.
    Unset,
}

/// The systemd user unit that mounts a folder at login: named after the folder, with a
/// short hash of its name behind it, so two names that slug the same stay apart. The
/// hash is a fixed FNV-1a, not the process-random one: the same folder must name the
/// same unit in every run, or an old unit could never be found and taken down again.
fn systemd_unit(name: &str) -> String {
    let slug: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let mut h: u32 = 2166136261;
    for b in name.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    format!("rfiles-cloud-{slug}-{:08x}.service", h)
}

/// Where the user's systemd units live: `~/.config/systemd/user`.
fn systemd_user_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|c| c.join("systemd").join("user"))
}

/// The unit file: rclone in the foreground (systemd keeps it up — no `--daemon`), the
/// mount folder made first, FUSE asked to release the mount on stop. Paths and remotes
/// are quoted for spaces; the user's `~/.local/bin` joins the PATH so a user-installed
/// rclone is found.
fn unit_contents(f: &CloudFolder) -> String {
    let bin = rf_linux::rclone::installed_path().unwrap_or_else(|| PathBuf::from("rclone"));
    let umount = ["/usr/bin/fusermount3", "/bin/fusermount3", "/usr/bin/fusermount", "/bin/fusermount"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("fusermount3"));
    let home = dirs::home_dir().map(|h| h.display().to_string()).unwrap_or_else(|| "~".into());
    let q = |s: &str| format!("\"{}\"", s.replace('"', ""));
    let desc: String = f.name.chars().filter(|c| !c.is_control()).collect();
    let mp = q(&f.mount_point.to_string_lossy());
    let mut cmd = format!("{} mount {} {}", bin.display(), q(&f.remote), mp);
    if !f.vfs_cache.is_empty() {
        cmd.push_str(&format!(" --vfs-cache-mode={}", f.vfs_cache));
    }
    for a in extra_args(f) {
        cmd.push_str(&format!(" {}", q(&a)));
    }
    format!(
        "[Unit]\nDescription=Cloud folder mount: {desc} (rfiles)\nAfter=network-online.target\n\n\
         [Service]\nType=simple\nEnvironment=PATH=/usr/local/bin:/usr/bin:/bin:{home}/.local/bin\n\
         ExecStartPre=/bin/mkdir -p {mp}\nExecStart={cmd}\nExecStop={um} -u {mp}\nRestart=on-failure\n\n\
         [Install]\nWantedBy=default.target\n",
        um = umount.display(),
    )
}

/// Brings the folder's system-start unit in line with its record — the edit dialog's
/// "Auto mount → At system start". Writing the file and running systemctl happen off
/// the UI thread; the outcome lands as the page's note or error.
pub fn apply_auto_system(f: &CloudFolder, what: AutoSystem, cx: &mut App) {
    let Some(dir) = systemd_user_dir() else { return };
    let unit = systemd_unit(&f.name);
    let path = dir.join(&unit);
    let body = unit_contents(f);
    let shown = f.name.clone();
    let work = cx.background_spawn(async move {
        let run = |args: &[&str]| std::process::Command::new("systemctl").arg("--user").args(args).status().map(|s| s.success()).unwrap_or(false);
        match what {
            AutoSystem::Enable { start } => {
                std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", t!("Couldn't write the system-start service")))?;
                std::fs::write(&path, body).map_err(|e| format!("{}: {e}", t!("Couldn't write the system-start service")))?;
                if !run(&["daemon-reload"]) {
                    return Err(t!("systemd isn't answering — the folder can't mount at system start").to_string());
                }
                run(&["enable", &unit]);
                if start && !run(&["start", &unit]) {
                    return Err(t!("The system-start service didn't bring the mount up").to_string());
                }
            }
            AutoSystem::Remove => {
                run(&["disable", "--now", &unit]);
                let _ = std::fs::remove_file(&path);
                run(&["daemon-reload"]);
            }
            AutoSystem::Unset => {
                run(&["disable", &unit]);
                let _ = std::fs::remove_file(&path);
                run(&["daemon-reload"]);
            }
        }
        Ok::<(), String>(())
    });
    cx.spawn(async move |cx| {
        let r = work.await;
        let _ = cx.update(|cx| {
            match r {
                Ok(()) => edit(cx, |s| s.note = Some(t!("Saved the auto-mount of {name}.", name = shown).to_string())),
                Err(e) => edit(cx, |s| s.error = Some(e)),
            }
            refresh(cx);
        });
    })
    .detach();
}

// ---------------------------------------------------------------- install rclone

/// Offers rclone.org's static binary for this CPU, installed as ~/.local/bin/rclone:
/// no password, and the download's real percentage ticks inside the dialog (the Format
/// dialog's pattern: the worker reports through a channel).
pub fn install_dialog(window: &mut Window, cx: &mut App) {
    let install = prompt::Button::new(t!("Install"), Kind::Primary, |_v, window, cx| {
        let Some(dlg) = prompt::current(window, cx) else { return Ok(()) };
        let weak = dlg.downgrade();
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<rf_linux::rclone::InstallProgress>();
        let work = cx.background_spawn(async move { rf_linux::rclone::install_binary(&|p| { let _ = tx.unbounded_send(p); }, &|| false) });
        cx.spawn(async move |cx| {
            // the channel closes when the worker ends; each tick re-reads the dialog,
            // which may be closed by then
            while let Some(p) = rx.next().await {
                let (frac, status) = match p {
                    rf_linux::rclone::InstallProgress::Downloading { done, total } => {
                        let f = done as f64 / total.max(1) as f64;
                        (f as f32, t!("Downloading rclone — {pct}%", pct = (f * 100.0).round() as u32).to_string())
                    }
                    rf_linux::rclone::InstallProgress::Unpacking => (1.0, t!("Unpacking…").to_string()),
                };
                let _ = weak.update(cx, |v, cx| {
                    v.tick(&status, frac);
                    cx.notify();
                });
            }
            let r = work.await;
            let _ = cx.update(|cx| {
                match r {
                    Ok(v) => {
                        edit(cx, |s| s.note = Some(t!("Installed rclone {v}.", v = v).to_string()));
                        refresh(cx);
                    }
                    Err(e) => {
                        let _ = weak.update(cx, |v, cx| {
                            v.failed(&format!("{e:#}"));
                            cx.notify();
                        });
                    }
                }
            });
        })
        .detach();
        Ok(())
    })
    .keep_open();
    let note = format!("{}\n{}", t!("The official rclone program for this computer, installed as ~/.local/bin/rclone. No administrator password is needed."), "≈ 30 MB");
    prompt::show(
        t!("Install rclone"),
        Some(note),
        None,
        vec![install, prompt::Button::new(t!("Close"), Kind::Normal, |_v, _w, _cx| Ok(()))],
        window,
        cx,
    );
}

/// The other road: the distribution's own package manager, through pkexec's password.
/// Package managers print phases rather than percentages, so the dialog shows the tool's
/// latest line as it works.
pub fn install_package_dialog(window: &mut Window, cx: &mut App) {
    let install = prompt::Button::new(t!("Install"), Kind::Primary, |_v, window, cx| {
        let Some(dlg) = prompt::current(window, cx) else { return Ok(()) };
        let weak = dlg.downgrade();
        let _ = weak.update(cx, |v, cx| {
            v.start(&t!("Waiting for the password…"));
            cx.notify();
        });
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<String>();
        let work = cx.background_spawn(async move { rf_linux::rclone::install_package(&|line| { let _ = tx.unbounded_send(line); }).map_err(|e| format!("{e:#}")) });
        cx.spawn(async move |cx| {
            while let Some(line) = rx.next().await {
                let _ = weak.update(cx, |v, cx| {
                    v.start(&line);
                    cx.notify();
                });
            }
            let r = work.await;
            let _ = cx.update(|cx| match r {
                Ok(()) => {
                    edit(cx, |s| s.note = Some(t!("Installed rclone with the package manager.").to_string()));
                    refresh(cx);
                }
                Err(e) => {
                    let _ = weak.update(cx, |v, cx| {
                        v.failed(&format!("{e:#}"));
                        cx.notify();
                    });
                }
            });
        })
        .detach();
        Ok(())
    })
    .keep_open();
    prompt::show(
        t!("Install with the package manager"),
        Some(t!("Your distribution's own package manager installs rclone. Its administrator password will be asked.").to_string()),
        None,
        vec![install, prompt::Button::new(t!("Close"), Kind::Normal, |_v, _w, _cx| Ok(()))],
        window,
        cx,
    );
}

// ---------------------------------------------------------------- adopt

/// Brings a mount started outside rfiles (a plain `rclone mount` in a terminal, say) into
/// the list: a folder is made for it, pointing at the running mount, nothing is remounted.
pub fn adopt_dialog(window: &mut Window, cx: &mut App) {
    let st = status(cx);
    let strays = st.stray.clone();
    if strays.is_empty() {
        prompt::show(
            t!("Nothing to adopt"),
            Some(t!("Every rclone mount already has a cloud folder.").to_string()),
            None,
            vec![prompt::Button::cancel()],
            window,
            cx,
        );
        return;
    }
    let ix = Rc::new(Cell::new(0));
    let choices = vec![Choice {
        label: t!("Mount found").into(),
        options: strays.iter().map(|m| format!("{} → {}", m.remote, m.path.display()).into()).collect(),
        selected: ix.clone(),
        on_change: None,
    }];
    let adopt = prompt::Button::new(t!("Adopt"), Kind::Primary, move |_v, window, cx| {
        let m = strays[ix.get()].clone();
        // the name defaults to the remote's, kept unique the way every folder's is
        let base = m.remote.split(':').next().unwrap_or("cloud").to_string();
        let taken: Vec<String> = cx.global::<Settings>().cloud_folders.iter().map(|f| f.name.clone()).collect();
        let name = unique_name(&taken, &base);
        window.defer(cx, move |window, cx| name_for_mount_dialog(m, name, window, cx));
        Ok(())
    });
    prompt::show_with(
        t!("Adopt an existing mount"),
        Some(t!("This rclone mount was started outside rfiles. A cloud folder will point at it; the mount itself keeps running.").to_string()),
        None,
        choices,
        vec![adopt, prompt::Button::cancel()],
        window,
        cx,
    );
}

fn name_for_mount_dialog(m: rf_linux::rclone::Mount, name: String, window: &mut Window, cx: &mut App) {
    let where_ = format!("{} → {}", m.remote, m.path.display());
    let save = prompt::Button::new(t!("Add"), Kind::Primary, move |value, _window, cx| {
        let name = value.unwrap_or_default().trim().to_string();
        if name.is_empty() {
            return Err(t!("Enter a name").to_string());
        }
        settings::update(cx, |s| {
            if s.cloud_folders.iter().any(|f| f.name == name) {
                return;
            }
            s.cloud_folders.push(CloudFolder { name: name.clone(), remote: m.remote.clone(), mount_point: m.path.clone(), ..Default::default() });
        });
        if folder(cx, &name).is_none() {
            return Err(t!("A cloud folder with that name already exists").to_string());
        }
        Ok(())
    });
    prompt::show(
        t!("Cloud Folder name"),
        Some(where_),
        Some((name, String::new())),
        vec![save, prompt::Button::cancel()],
        window,
        cx,
    );
}

/// `want` with " 2", " 3", … behind it until no taken name matches.
pub(crate) fn unique_name(taken: &[String], want: &str) -> String {
    let mut name = want.to_string();
    let mut n = 2;
    while taken.iter().any(|t| t == &name) {
        name = format!("{want} {n}");
        n += 1;
    }
    name
}

// ---------------------------------------------------------------- New folder

/// rclone's `--vfs-cache-mode` values the add and edit windows offer, the default last.
pub(crate) const VFS: [&str; 4] = ["off", "minimal", "writes", "full"];

/// Another folder's mount point taken already (besides `not`)?
pub(crate) fn mount_point_taken(cx: &App, point: &Path, not: &str) -> bool {
    cx.global::<Settings>().cloud_folders.iter().any(|f| f.name != not && f.mount_point == point)
}

/// "Remove" asks once and then forgets the folder, stopping a running mount first.
/// Nothing in the cloud is ever touched.
pub fn confirm_remove(name: &str, window: &mut Window, cx: &mut App) {
    let Some(f) = folder(cx, name) else { return };
    let mounted = path_mounted(cx, &f.mount_point);
    let msg = if mounted {
        t!("{name} is mounted. rfiles will unmount it and forget the folder; nothing in the cloud changes.", name = f.name).to_string()
    } else {
        t!("rfiles will forget this folder; nothing in the cloud changes.").to_string()
    };
    let title = t!("Remove {name}?", name = f.name).to_string();
    let rm = prompt::Button::new(t!("Remove"), Kind::Danger, move |_v, _window, cx| {
        if f.auto_system {
            // the service goes with the folder: nothing of it may mount at the next login
            apply_auto_system(&f, AutoSystem::Remove, cx);
        }
        if path_mounted(cx, &f.mount_point) {
            unmount(&f.name, cx);
        }
        let gone = f.name.clone();
        settings::update(cx, move |s| s.cloud_folders.retain(|c| c.name != gone));
        let key = f.name.clone();
        edit(cx, move |s| {
            s.note = Some(t!("Removed {name}.", name = key).to_string());
            s.busy.remove(&key);
        });
        refresh(cx);
        Ok(())
    });
    prompt::show(title, Some(msg), None, vec![rm, prompt::Button::cancel()], window, cx);}

/// Moves a folder's mount to a different point (the page asks for the folder first): a
/// running mount is stopped, the record follows, and a folder that ran gets remounted at
/// the new place. An adopted mount that gets moved here is left running untouched.
pub fn move_mount_point(name: &str, to: PathBuf, cx: &mut App) {
    let Some(f) = folder(cx, name) else { return };
    if f.mount_point == to {
        return;
    }
    if mount_point_taken(cx, &to, name) {
        edit(cx, |s| s.error = Some(t!("Another cloud folder mounts there already").to_string()));
        cx.refresh_windows();
        return;
    }
    let was_mounted = path_mounted(cx, &f.mount_point);
    let old = f.mount_point.clone();
    let shown = f.name.clone();
    if was_mounted {
        // panes standing inside go Home first, like any other mount we release
        crate::workspace::release_mount(&old, cx);
        busy(&shown, true, cx);
    }
    let work = cx.background_spawn(async move {
        if was_mounted {
            rf_linux::rclone::unmount(&old).map_err(|e| format!("{e:#}"))?;
        }
        Ok::<(), String>(())
    });
    cx.spawn(async move |cx| {
        let r = work.await;
        let _ = cx.update(|cx| {
            let key = shown.clone();
            settings::update(cx, move |s| {
                if let Some(c) = s.cloud_folders.iter_mut().find(|c| c.name == key) {
                    c.mount_point = to;
                }
            });
            // the system-start unit follows the new place; the move's own remount (below)
            // serves until the next login, so the unit is not started here
            if let Some(f2) = folder(cx, &shown) {
                if f2.auto_system {
                    apply_auto_system(&f2, AutoSystem::Enable { start: false }, cx);
                }
            }
            match r {
                Err(e) => {
                    busy(&shown, false, cx);
                    edit(cx, |s| s.error = Some(format!("{}: {e}", t!("Couldn't unmount the cloud folder"))));
                    refresh(cx);
                }
                Ok(()) if was_mounted => {
                    // remounting reports its own outcome (and its own spinner time)
                    mount(&shown, None, cx);
                }
                Ok(()) => {
                    let moved = shown;
                    edit(cx, move |s| s.note = Some(t!("Moved the mount point of {name}.", name = moved).to_string()));
                    refresh(cx);
                }
            }
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::systemd_unit;

    #[test]
    fn system_units_are_named_after_the_folder_and_stay_apart() {
        let a = systemd_unit("Google Drive");
        // the same name always names the same unit — across runs, or an old unit could
        // never be found and taken down again
        assert_eq!(a, systemd_unit("Google Drive"));
        assert!(a.starts_with("rfiles-cloud-google-drive-") && a.ends_with(".service"));
        // a different name stays a different unit, even when the slugs match
        assert_ne!(a, systemd_unit("google-drive"));
        // anything outside the unit name's alphabet becomes a dash
        assert!(systemd_unit("Meine Wolke!").starts_with("rfiles-cloud-meine-wolke-"));
    }
}
