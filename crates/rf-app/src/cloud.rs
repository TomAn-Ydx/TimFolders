//! Cloud folders (Settings → Cloud folders): folders on rclone accounts — Google Drive,
//! OneDrive, SFTP, … — mounted as ordinary folders by the system's rclone. This module
//! keeps rclone's live state (installed? which version? what is mounted?) and the actions
//! the settings page and the sidebar rows offer: mount, unmount, install rclone, adopt a
//! mount started outside rfiles, and the New cloud folder dialogs.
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

use crate::prompt::{self, Check, Choice, Kind};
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

fn edit(cx: &mut App, f: impl FnOnce(&mut Status)) {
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
        edit(cx, |s| s.error = Some(t!("rclone isn't installed — install it on the Cloud folders page").to_string()));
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
            edit(cx, |s| match &r {
                Ok(()) => s.note = Some(t!("Mounted {name}.", name = shown).to_string()),
                Err(e) => s.error = Some(format!("{}: {e}", t!("Couldn't mount the cloud folder"))),
            });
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
            edit(cx, |s| match r {
                Ok(()) => s.note = Some(t!("Unmounted {name}.", name = shown).to_string()),
                Err(e) => s.error = Some(format!("{}: {e}", t!("Couldn't unmount the cloud folder"))),
            });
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
        t!("Cloud folder name"),
        Some(where_),
        Some((name, String::new())),
        vec![save, prompt::Button::cancel()],
        window,
        cx,
    );
}

/// `want` with " 2", " 3", … behind it until no taken name matches.
fn unique_name(taken: &[String], want: &str) -> String {
    let mut name = want.to_string();
    let mut n = 2;
    while taken.iter().any(|t| t == &name) {
        name = format!("{want} {n}");
        n += 1;
    }
    name
}

// ---------------------------------------------------------------- New folder

/// Starts "New cloud folder": reads the accounts from rclone's configuration, then asks
/// one dialog after the other — which account, which folder on it, what name, and how
/// it should mount.
pub fn add_dialog(window: &mut Window, cx: &mut App) {
    let Some(bin) = status(cx).bin.clone() else {
        edit(cx, |s| s.error = Some(t!("rclone isn't installed — install it on the Cloud folders page").to_string()));
        cx.refresh_windows();
        return;
    };
    let win = window.window_handle();
    let work = cx.background_spawn(async move { rf_linux::rclone::remotes(&bin) });
    cx.spawn(async move |cx| {
        let r = work.await;
        let _ = win.update(cx, |_, window, cx| match r {
            Ok(rs) if rs.is_empty() => prompt::show(
                t!("No accounts yet"),
                Some(
                    t!("rclone has no account yet. Set one up now, or run 'rclone config' in a terminal; rfiles will find it here.")
                        .to_string(),
                ),
                None,
                vec![
                    prompt::Button::new(t!("Add account"), Kind::Primary, |_v, window, cx| {
                        window.defer(cx, |window, cx| add_account_dialog(window, cx));
                        Ok(())
                    }),
                    close(),
                ],
                window,
                cx,
            ),
            Ok(rs) => account_step(rs, window, cx),
            Err(e) => prompt::show(t!("Couldn't read rclone's accounts"), Some(format!("{e:#}")), None, vec![close()], window, cx),
        });
    })
    .detach();
}

/// A plain Close button for informational dialogs.
fn close() -> prompt::Button {
    prompt::Button::new(t!("Close"), Kind::Normal, |_v, _w, _cx| Ok(()))
}

/// The flow's first step: which account the folder lives on.
fn account_step(remotes: Vec<rf_linux::rclone::Remote>, window: &mut Window, cx: &mut App) {
    let ix = Rc::new(Cell::new(0));
    let choices = vec![Choice {
        label: t!("Account").into(),
        options: remotes.iter().map(|r| format!("{} ({})", r.name, r.kind).into()).collect(),
        selected: ix.clone(),
        on_change: None,
    }];
    let next = prompt::Button::new(t!("Continue"), Kind::Primary, move |_v, window, cx| {
        let r = &remotes[ix.get().min(remotes.len() - 1)];
        let path = format!("{}:", r.name);
        window.defer(cx, move |window, cx| browse_step(path, window, cx));
        Ok(())
    });
    prompt::show_with(
        t!("New cloud folder"),
        Some(t!("Choose the account the folder lives on.").to_string()),
        None,
        choices,
        vec![next, new_account(), prompt::Button::cancel()],
        window,
        cx,
    );
}

/// The button that opens [`add_account_dialog`]: the dialog it is pressed in closes
/// first, the wizard then opens its own.
fn new_account() -> prompt::Button {
    prompt::Button::new(t!("New account…"), Kind::Normal, |_v, window, cx| {
        window.defer(cx, |window, cx| add_account_dialog(window, cx));
        Ok(())
    })
}

// ---------------------------------------------------------------- account wizard

/// The wizard's `rclone rcd`: rclone's own remote control, on a loopback port, living
/// exactly as long as a wizard does — started when one opens, killed on every way out.
/// Workers only ever use its port ([`rf_linux::rclone::rc`]); the child stays here.
static RC: std::sync::Mutex<Option<rf_linux::rclone::Daemon>> = std::sync::Mutex::new(None);

/// The cancel flag of the round currently running, so a dialog that replaced the
/// progress one (the sign-in wait) can stop it too.
static CANCEL: std::sync::Mutex<Option<std::sync::Arc<AtomicBool>>> = std::sync::Mutex::new(None);

/// Providers worth a button before the full list, with friendly labels; rclone's own
/// names live on in "Show all…".
const CURATED: &[(&str, &str)] = &[
    ("drive", "Google Drive"),
    ("onedrive", "OneDrive"),
    ("dropbox", "Dropbox"),
    ("ftp", "FTP"),
    ("sftp", "SFTP"),
    ("webdav", "WebDAV"),
];

/// Ends the wizard and forgets whatever it wrote halfway: `config/create` saves an
/// account as it goes, so a half-answered one would hold its name otherwise.
fn rc_abandon(name: &str) {
    *CANCEL.lock().unwrap() = None;
    if let Some(d) = RC.lock().unwrap().take() {
        let name = name.to_string();
        // rclone's reply can wait on its HTTP socket and shutdown waits on the child: never
        // on the UI thread, where a click on Cancel would freeze the window
        let _ = std::thread::Builder::new()
            .name("rclone-cleanup".into())
            .spawn(move || {
                rf_linux::rclone::rc_delete(d.port(), &name);
                drop(d);
            });
    }
}

/// Ends the wizard keeping the finished account: only the server goes.
fn rc_stop() {
    *CANCEL.lock().unwrap() = None;
    if let Some(d) = RC.lock().unwrap().take() {
        // killing and reaping rclone can wait on a busy setup server: do it off the UI thread
        let _ = std::thread::Builder::new()
            .name("rclone-stop".into())
            .spawn(move || drop(d));
    }
}

/// Sets up a new rclone account inside the app: a short-lived `rclone rcd` hosts
/// rclone's own config state machine, so the app asks exactly what `rclone config`
/// would ask and knows nothing about providers. Answers (passwords included) and the
/// tokens that come back travel loopback-only and are never logged.
pub fn add_account_dialog(window: &mut Window, cx: &mut App) {
    let Some(bin) = status(cx).bin.clone() else {
        edit(cx, |s| s.error = Some(t!("rclone isn't installed — install it on the Cloud folders page").to_string()));
        cx.refresh_windows();
        return;
    };
    let win = window.window_handle();
    let work = cx.background_spawn(async move {
        rf_linux::rclone::clear_logs();
        let started = rf_linux::rclone::start_daemon(&bin)
            .and_then(|d| d.providers().map(|r| (d, rf_linux::rclone::provider_list(&r))));
        match started {
            Ok((d, ps)) => {
                // a wizard left over from an abandoned one dies here, not at shutdown
                *RC.lock().unwrap() = Some(d);
                Ok(ps)
            }
            Err(e) => Err(format!("{e:#}")),
        }
    });
    cx.spawn(async move |cx| {
        let ps = work.await;
        let _ = win.update(cx, |_, window, cx| match ps {
            Ok(ps) => provider_step(ps, window, cx),
            Err(e) => prompt::show(t!("Couldn't start the account setup"), Some(e), None, vec![close()], window, cx),
        });
    })
    .detach();
}

/// The wizard's first step: which service to connect. Six buttons cover the everyday
/// ones; everything rclone speaks is behind "Show all…".
fn provider_step(providers: Vec<rf_linux::rclone::Provider>, window: &mut Window, cx: &mut App) {
    let all = providers.clone();
    let mut options: Vec<SharedString> = CURATED.iter().map(|(_, l)| (*l).into()).collect();
    options.push(t!("Show all…").into());
    let ix = Rc::new(Cell::new(0));
    let next = {
        let shown = ix.clone();
        prompt::Button::new(t!("Continue"), Kind::Primary, move |_v, window, cx| {
            let n = shown.get();
            if n == CURATED.len() {
                let all = all.clone();
                window.defer(cx, move |window, cx| all_step(all, window, cx));
            } else {
                let (b, l) = (CURATED[n].0.to_string(), CURATED[n].1.to_string());
                window.defer(cx, move |window, cx| account_name_step(b, l, window, cx));
            }
            Ok(())
        })
    };
    prompt::show_with(
        t!("New account"),
        Some(t!("Which service should the account connect to?").to_string()),
        None,
        vec![Choice { label: t!("Provider").into(), options, selected: ix, on_change: None }],
        vec![next, wizard_cancel("")],
        window,
        cx,
    );
}

/// The rest of rclone's providers, typed — a segmented control of seventy chips is
/// not a list anyone picks from.
fn all_step(providers: Vec<rf_linux::rclone::Provider>, window: &mut Window, cx: &mut App) {
    let known: Vec<String> = providers.iter().map(|p| p.name.clone()).collect();
    let msg = format!("{}\n\n{}", t!("Type the provider's name:"), known.join(", "));
    let next = prompt::Button::new(t!("Continue"), Kind::Primary, move |value, window, cx| {
        let n = value.unwrap_or_default().trim().to_lowercase();
        if !known.contains(&n) {
            return Err(t!("rclone has no provider with that name").to_string());
        }
        window.defer(cx, move |window, cx| account_name_step(n.clone(), n, window, cx));
        Ok(())
    });
    prompt::show(
        t!("All providers"),
        Some(msg),
        Some((String::new(), t!("for example b2").to_string())),
        vec![next, wizard_cancel("")],
        window,
        cx,
    );
}

/// What to call the account: rclone's own name space, taken names refused before
/// asking rclone.
fn account_name_step(backend: String, label: String, window: &mut Window, cx: &mut App) {
    let Some(bin) = status(cx).bin.clone() else { return };
    let work = cx.background_spawn(async move {
        rf_linux::rclone::remotes(&bin).map(|rs| rs.into_iter().map(|r| r.name).collect::<Vec<_>>()).unwrap_or_default()
    });
    let win = window.window_handle();
    cx.spawn(async move |cx| {
        let taken = work.await;
        let _ = win.update(cx, |_, window, cx| {
            let default = unique_name(&taken, &backend);
            let msg = format!("{}\n{}", label, t!("A name without spaces; rclone must not have an account with it yet."));
            let next = prompt::Button::new(t!("Continue"), Kind::Primary, move |value, window, cx| {
                let n = value.unwrap_or_default().trim().to_string();
                if n.is_empty() {
                    return Err(t!("Enter a name").to_string());
                }
                if !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                    return Err(t!("Letters, numbers, dashes and underscores only").to_string());
                }
                if taken.iter().any(|t| t == &n) {
                    return Err(t!("rclone already has an account with that name").to_string());
                }
                let be = backend.clone();
                window.defer(cx, move |window, cx| wizard_round(n, be, None, window, cx));
                Ok(())
            });
            prompt::show(t!("New account"), Some(msg), Some((default, String::new())), vec![next, wizard_cancel("")], window, cx);
        });
    })
    .detach();
}

/// What a wizard round ends with: the next question, a browser to wait for, a done
/// account, or the end of it all.
enum Wizard {
    Url(String),
    Ask(String, rf_linux::rclone::Question),
    Done,
    Cancelled,
    Err(String),
}

/// One round with rclone — the create, then one call per answer. The call runs in the
/// background behind a busy dialog whose only button stops the job; when rclone is
/// doing a browser sign-in the link shows up mid-round ([`sign_in_step`]). An empty
/// answer settles a question with rclone's own default.
fn wizard_round(name: String, backend: String, answer: Option<(String, String)>, window: &mut Window, cx: &mut App) {
    let Some(port) = RC.lock().unwrap().as_ref().map(|d| d.port()) else { return };
    let first = answer.is_none();
    let body = rf_linux::rclone::setup_body(&name, &backend, &serde_json::json!({}), answer.as_ref().map(|(s, r)| (s.as_str(), r.as_str())));
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    *CANCEL.lock().unwrap() = Some(cancel.clone());
    let give_up = {
        let cancel = cancel.clone();
        prompt::Button::new(t!("Cancel"), Kind::Danger, move |_v, window, cx| {
            cancel.store(true, Ordering::Relaxed);
            stop_shown(window, cx);
            Ok(())
        })
        .keep_open()
    };
    prompt::show(t!("Setting up {name}", name = name), None, None, vec![give_up], window, cx);
    if let Some(d) = prompt::current(window, cx) {
        let d = d.downgrade();
        let _ = d.update(cx, |v, cx| {
            v.start(&t!("Waiting for rclone…"));
            cx.notify();
        });
    }
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<Wizard>();
    let work = cx.background_spawn(async move {
        let last = std::cell::Cell::new(None::<String>);
        let tick = || {
            if let Some(u) = rf_linux::rclone::auth_url_now() {
                let seen = last.take();
                let fresh = seen.as_deref() != Some(u.as_str());
                last.set(Some(u.clone()));
                if fresh {
                    let _ = tx.unbounded_send(Wizard::Url(u));
                }
            }
        };
        let method = if first { "config/create" } else { "config/update" };
        match rf_linux::rclone::rc_job(port, method, &body, &cancel, &tick) {
            Ok(None) => Wizard::Cancelled,
            Ok(Some(out)) => match rf_linux::rclone::next_question(&out) {
                Ok(Some((state, q))) => Wizard::Ask(state, q),
                Ok(None) => Wizard::Done,
                Err(e) => Wizard::Err(format!("{e:#}")),
            },
            Err(e) => Wizard::Err(format!("{e:#}")),
        }
    });
    let win = window.window_handle();
    cx.spawn(async move |cx| {
        while let Some(e) = rx.next().await {
            if let Wizard::Url(u) = e {
                let name = name.clone();
                let _ = win.update(cx, move |_, window, cx| sign_in_step(name, u, window, cx));
            }
        }
        match work.await {
            Wizard::Url(_) => {} // only ever sent over the channel, never a round's end
            Wizard::Ask(state, q) => {
                let _ = win.update(cx, move |_, window, cx| question_step(name, backend, state, q, window, cx));
            }
            Wizard::Done => {
                rc_stop();
                let _ = win.update(cx, move |_, window, cx| account_done_step(name, window, cx));
            }
            Wizard::Cancelled => {
                rc_abandon(&name);
                let _ = win.update(cx, |_, window, cx| prompt::close(window, cx));
            }
            Wizard::Err(m) => {
                rc_abandon(&name);
                let _ = win.update(cx, move |_, window, cx| prompt::show(t!("Account setup failed"), Some(m), None, vec![close()], window, cx));
            }
        }
    })
    .detach();
}

/// Tells the open dialog the wizard is winding down (busy again: no Escape way out).
fn stop_shown(window: &mut Window, cx: &mut App) {
    if let Some(d) = prompt::current(window, cx) {
        let d = d.downgrade();
        let _ = d.update(cx, |v, cx| {
            v.start(&t!("Stopping…"));
            cx.notify();
        });
    }
}

/// The browser sign-in wait: rclone opened (or tried to open) the provider's page and
/// the round won't finish until it is authorized. The link sits in the text box —
/// copyable, for when rclone couldn't open a browser itself.
fn sign_in_step(name: String, url: String, window: &mut Window, cx: &mut App) {
    let shown = url.clone();
    let open = prompt::Button::new(t!("Open in browser"), Kind::Primary, move |_v, _window, _cx| {
        let u = shown.clone();
        std::thread::spawn(move || {
            let _ = rf_linux::shell::open(std::path::Path::new(&u));
        });
        Ok(())
    })
    .keep_open();
    let cancel = prompt::Button::new(t!("Cancel"), Kind::Danger, |_v, window, cx| {
        if let Some(c) = CANCEL.lock().unwrap().as_ref() {
            c.store(true, Ordering::Relaxed);
        }
        stop_shown(window, cx);
        Ok(())
    })
    .keep_open();
    let msg = t!(
        "Sign in with {name} in the browser window that opened, and accept the access request. Nothing opened? Copy the link below into a browser.",
        name = name
    )
    .to_string();
    prompt::show(t!("Sign in"), Some(msg), Some((url, String::new())), vec![open, cancel], window, cx);
}

/// One of rclone's own questions: its help text on top, the answer asked with the
/// widget that fits (a segmented control for a short pick-list, a secret box for
/// passwords, a text box otherwise), and rclone's complaint when an answer bounced.
/// Leaving the box empty settles the question with rclone's default.
fn question_step(name: String, backend: String, state: String, q: rf_linux::rclone::Question, window: &mut Window, cx: &mut App) {
    // rclone's help runs long; a dialog shouldn't
    let help: String = q.help.trim().chars().take(600).collect();
    let msg = match &q.error {
        Some(e) => format!("{}\n\n{}", t!("rclone didn't accept that answer: {e}", e = e), help),
        None => help,
    };
    let cancel = wizard_cancel(&name);
    let title = t!("Set up {name}", name = name);
    let titled = !q.choices.is_empty() && q.choices.iter().all(|(v, _)| !v.is_empty());
    let seg = titled && q.exclusive && q.choices.len() <= 6;
    // the pick-list opens on rclone's own default; an empty typed answer settles to it too
    let sel = Rc::new(Cell::new(q.choices.iter().position(|(v, _)| v == &q.default).unwrap_or(0)));
    let cont = {
        let q = q.clone();
        let picked = sel.clone();
        prompt::Button::new(t!("Continue"), Kind::Primary, move |value, window, cx| {
            let mut v = value.unwrap_or_default().trim().to_string();
            if v.is_empty() {
                v = if seg { q.choices[picked.get().min(q.choices.len() - 1)].0.clone() } else { q.default.clone() };
            }
            if !q.valid(&v) {
                return Err(if q.required { t!("Enter an answer").to_string() } else { t!("Choose one of the listed answers").to_string() });
            }
            let (n, be, st) = (name.clone(), backend.clone(), state.clone());
            window.defer(cx, move |window, cx| wizard_round(n, be, Some((st, v)), window, cx));
            Ok(())
        })
    };
    if q.secret {
        prompt::show_secret(title, Some(msg), q.default.clone(), vec![cont, cancel], window, cx);
    } else if seg {
        prompt::show_with(
            title,
            Some(msg),
            None,
            vec![Choice {
                label: q.name.as_str().into(),
                options: q.choices.iter().map(|(v, h)| if h.is_empty() { v.as_str().into() } else { h.as_str().into() }).collect(),
                selected: sel,
                on_change: None,
            }],
            vec![cont, cancel],
            window,
            cx,
        );
    } else {
        let msg = if titled {
            format!("{}\n{}\n{}", msg, t!("One of these, or empty for the default:"), q.choices.iter().map(|(v, _)| v.as_str()).collect::<Vec<_>>().join(", "))
        } else {
            msg
        };
        let placeholder = if q.default.is_empty() { t!("optional").to_string() } else { q.default.clone() };
        prompt::show(title, Some(msg), Some((String::new(), placeholder)), vec![cont, cancel], window, cx);
    }
}

/// The wizard ended well: the account is rclone's to keep. Offer what it was all for.
fn account_done_step(name: String, window: &mut Window, cx: &mut App) {
    let title = t!("{name} is ready", name = name);
    let add = prompt::Button::new(t!("Add a folder"), Kind::Primary, move |_v, window, cx| {
        let path = format!("{name}:");
        window.defer(cx, move |window, cx| browse_step(path, window, cx));
        Ok(())
    });
    let msg = t!("The account is saved in rclone's configuration and stays after rfiles closes.").to_string();
    prompt::show(title, Some(msg), None, vec![add, close()], window, cx);
}

/// Ends a wizard that is between rounds: forgets the half-written account and closes.
fn wizard_cancel(name: &str) -> prompt::Button {
    let name = name.to_string();
    prompt::Button::new(t!("Cancel"), Kind::Normal, move |_v, _w, _cx| {
        rc_abandon(&name);
        Ok(())
    })
}

/// `parent` plus a folder name, the way rclone writes paths.
fn remote_join(parent: &str, sub: &str) -> String {
    if parent.ends_with(':') {
        format!("{parent}{sub}")
    } else {
        format!("{parent}/{sub}")
    }
}

/// The folder one level up (`gdrive:Photos/2024` → `gdrive:Photos`; the account root stays).
fn remote_parent(path: &str) -> String {
    if path.ends_with(':') {
        return path.to_string();
    }
    match path.rfind('/') {
        Some(i) if path[..i].contains(':') => path[..i].to_string(),
        _ => path.chars().take(path.find(':').unwrap_or(0) + 1).collect(),
    }
}

/// The last name of a path, usable as a folder's display name (`gdrive:Photos/2024` →
/// `2024`, `gdrive:` → `gdrive`).
fn remote_leaf(path: &str) -> String {
    path.rsplit('/').next().unwrap_or_default().trim_end_matches(':').to_string()
}

/// The flow's second step: drill down the account until the right folder is chosen. The
/// listing comes from rclone (a second or two of network), so this dialog replaces itself
/// when opened and through Refresh.
fn browse_step(path: String, window: &mut Window, cx: &mut App) {
    let Some(bin) = status(cx).bin.clone() else { return };
    let listing = {
        let path = path.clone();
        cx.background_spawn(async move { rf_linux::rclone::lsdirs(&bin, &path) })
    };
    let win = window.window_handle();
    cx.spawn(async move |cx| {
        let dirs = listing.await;
        let _ = win.update(cx, |_, window, cx| {
            let dirs = match dirs {
                Ok(d) => d,
                Err(e) => {
                    prompt::show(t!("Couldn't list {path}", path = path), Some(format!("{e:#}")), None, vec![close()], window, cx);
                    return;
                }
            };
            let at_root = path.ends_with(':');
            let ix = Rc::new(Cell::new(0));
            let empty = dirs.is_empty();
            let choices = vec![Choice {
                label: t!("Open subfolder").into(),
                options: if empty { vec![t!("(no folders)").into()] } else { dirs.iter().map(|d| d.as_str().into()).collect() },
                selected: ix.clone(),
                on_change: None,
            }];
            let open = prompt::Button::new(t!("Open"), Kind::Normal, {
                let dirs = dirs.clone();
                let path = path.clone();
                move |_v, window, cx| {
                    if empty {
                        return Ok(());
                    }
                    let sub = dirs[ix.get().min(dirs.len() - 1)].clone();
                    let into = remote_join(&path, &sub);
                    window.defer(cx, move |window, cx| browse_step(into, window, cx));
                    Ok(())
                }
            })
            .keep_open();
            let up = prompt::Button::new(t!("Up"), Kind::Normal, {
                let parent = remote_parent(&path);
                move |_v, window, cx| {
                    let up = parent.clone();
                    window.defer(cx, move |window, cx| browse_step(up, window, cx));
                    Ok(())
                }
            })
            .keep_open();
            let choose = prompt::Button::new(t!("Choose this folder"), Kind::Primary, {
                let chosen = path.clone();
                move |_v, window, cx| {
                    let name = chosen.clone();
                    window.defer(cx, move |window, cx| name_step(name, window, cx));
                    Ok(())
                }
            });
            let buttons = if at_root {
                vec![open, choose, prompt::Button::cancel()]
            } else {
                vec![open, up, choose, prompt::Button::cancel()]
            };
            prompt::show_with(t!("Choose the folder"), Some(path), None, choices, buttons, window, cx);
        });
    })
    .detach();
}

/// The flow's third step: what the sidebar should call it.
fn name_step(remote: String, window: &mut Window, cx: &mut App) {
    let taken: Vec<String> = cx.global::<Settings>().cloud_folders.iter().map(|f| f.name.clone()).collect();
    let default = unique_name(&taken, &remote_leaf(&remote));
    let msg = remote.clone();
    let next = prompt::Button::new(t!("Continue"), Kind::Primary, move |value, window, cx| {
        let name = value.unwrap_or_default().trim().to_string();
        if name.is_empty() {
            return Err(t!("Enter a name").to_string());
        }
        if taken.iter().any(|t| t == &name) {
            return Err(t!("A cloud folder with that name already exists").to_string());
        }
        let remote = remote.clone();
        window.defer(cx, move |window, cx| options_step(remote, name, window, cx));
        Ok(())
    });
    prompt::show(
        t!("Cloud folder name"),
        Some(msg),
        Some((default, String::new())),
        vec![next, prompt::Button::cancel()],
        window,
        cx,
    );
}

/// rclone's `--vfs-cache-mode` values the dialogs offer, the default last.
const VFS: [&str; 4] = ["off", "minimal", "writes", "full"];

/// Another folder's mount point taken already (besides `not`)?
fn mount_point_taken(cx: &App, point: &Path, not: &str) -> bool {
    cx.global::<Settings>().cloud_folders.iter().any(|f| f.name != not && f.mount_point == point)
}

/// A typed mount point: `~` expands, relative paths are refused, and neither the disk
/// root nor the home folder may be mounted over.
fn parse_mount_point(raw: &str) -> Result<PathBuf, String> {
    let p = if let Some(rest) = raw.strip_prefix("~/") {
        dirs::home_dir().ok_or_else(|| t!("Enter an absolute path").to_string())?.join(rest.trim_end_matches('/'))
    } else {
        PathBuf::from(raw)
    };
    if !p.is_absolute() {
        return Err(t!("Enter an absolute path").to_string());
    }
    if p == Path::new("/") || dirs::home_dir().is_some_and(|h| h == p) {
        return Err(t!("Pick a folder of its own, not your whole home").to_string());
    }
    Ok(p)
}

/// The flow's last step: where it mounts, how much it caches, and whether it starts with
/// rfiles. The row lands in the sidebar right away; mounting is one click there.
fn options_step(remote: String, name: String, window: &mut Window, cx: &mut App) {
    let mount_default = default_mount_point(&name).display().to_string();
    let vfs = Rc::new(Cell::new(VFS.len() - 1));
    let auto = Check::new(t!("Mount when rfiles starts"), false);
    let show_in = Check::new(t!("Show in the sidebar"), true);
    let (vfs_run, auto_on, show_on) = (vfs.clone(), auto.on.clone(), show_in.on.clone());
    let where_ = remote.clone();
    let add = prompt::Button::new(t!("Add"), Kind::Primary, move |value, _window, cx| {
        let raw = value.unwrap_or_default();
        let raw = raw.trim();
        let point = if raw.is_empty() { default_mount_point(&name) } else { parse_mount_point(raw)? };
        if mount_point_taken(cx, &point, &name) {
            return Err(t!("Another cloud folder mounts there already").to_string());
        }
        if folder(cx, &name).is_some() {
            return Err(t!("A cloud folder with that name already exists").to_string());
        }
        let record = CloudFolder {
            name: name.clone(),
            remote: remote.clone(),
            mount_point: point,
            enabled: show_on.get(),
            auto_mount: auto_on.get(),
            vfs_cache: VFS[vfs_run.get()].to_string(),
            extra_args: String::new(),
        };
        settings::update(cx, |s| s.cloud_folders.push(record));
        let added = name.clone();
        edit(cx, move |s| s.note = Some(t!("Added {name}.", name = added).to_string()));
        refresh(cx);
        Ok(())
    });
    prompt::show_checked(
        t!("New cloud folder"),
        Some(where_),
        Some((mount_default, String::new())),
        vec![Choice { label: t!("File cache").into(), options: VFS.iter().map(|v| (*v).into()).collect(), selected: vfs, on_change: None }],
        vec![auto, show_in],
        vec![add, prompt::Button::cancel()],
        window,
        cx,
    );
}

/// Settings › edit an existing folder: where it mounts, how much it caches, whether it
/// mounts at startup and shows in the sidebar. The account behind it isn't editable —
/// remove the folder and add it again for that.
pub fn edit_dialog(name: &str, window: &mut Window, cx: &mut App) {
    let Some(f) = folder(cx, name) else { return };
    let old_point = f.mount_point.clone();
    let where_ = format!("{} → {}", f.remote, f.mount_point.display());
    let title = format!("{} — {}", t!("Edit"), f.name);
    let input = f.mount_point.display().to_string();
    let vfs = Rc::new(Cell::new(VFS.iter().position(|v| *v == f.vfs_cache).unwrap_or(VFS.len() - 1)));
    let auto = Check::new(t!("Mount when rfiles starts"), f.auto_mount);
    let show_in = Check::new(t!("Show in the sidebar"), f.enabled);
    let (vfs_run, auto_on, show_on) = (vfs.clone(), auto.on.clone(), show_in.on.clone());
    let shown = f.name.clone();
    let save = prompt::Button::new(t!("Save"), Kind::Primary, move |value, _window, cx| {
        let raw = value.unwrap_or_default();
        let point = if raw.trim().is_empty() { old_point.clone() } else { parse_mount_point(raw.trim())? };
        if point != old_point && path_mounted(cx, &old_point) {
            return Err(t!("Unmount it before changing where it mounts").to_string());
        }
        if mount_point_taken(cx, &point, &shown) {
            return Err(t!("Another cloud folder mounts there already").to_string());
        }
        let update = CloudFolder {
            mount_point: point,
            enabled: show_on.get(),
            auto_mount: auto_on.get(),
            vfs_cache: VFS[vfs_run.get()].to_string(),
            ..f.clone()
        };
        settings::update(cx, |s| {
            if let Some(slot) = s.cloud_folders.iter_mut().find(|c| c.name == update.name) {
                *slot = update.clone();
            }
        });
        let saved = shown.clone();
        edit(cx, move |s| s.note = Some(t!("Saved {name}.", name = saved).to_string()));
        refresh(cx);
        Ok(())
    });
    prompt::show_checked(
        title,
        Some(where_),
        Some((input, String::new())),
        vec![Choice { label: t!("File cache").into(), options: VFS.iter().map(|v| (*v).into()).collect(), selected: vfs, on_change: None }],
        vec![auto, show_in],
        vec![save, prompt::Button::cancel()],
        window,
        cx,
    );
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
