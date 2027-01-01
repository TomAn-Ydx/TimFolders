//! TimFolders ve DirectLook'un ortak kodu; iki program da bu kütüphaneyi kullanır.

/// TEMP (drag-debug): append one line to /tmp/timfolders-drag.log; removed once the drag
/// modifier-key bug is found. The pid tells the two instances apart: both append to the
/// same file, and without it the lines interleave beyond attribution.
pub fn dbg_log(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("/tmp/timfolders-drag.log") {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let _ = writeln!(f, "[{ms}] [pid {}] {msg}", std::process::id());
    }
}

/// The packaged icon, written for the desktop entry of a packageless binary (see
/// [`ensure_desktop_integration`]).
const DESKTOP_ICON_SVG: &[u8] = include_bytes!("../assets/timfolders.svg");
const DESKTOP_ICON_PNG: &[u8] = include_bytes!("../assets/timfolders.png");

/// Out-of-the-box desktop integration for a binary run without a package: a desktop entry
/// that resolves this window — so the desktop shows TimFolders' icon and can pin it, which
/// needs an entry whose name and StartupWMClass match the window's app id — plus the icon
/// when no package installed one. A package's entry (XDG_DATA_DIRS), the user's own entry
/// covering this exe, Flatpak (the bundle ships an entry) and test instances
/// (`RFILES_CONFIG_DIR`) all make this a no-op. Called from the start-up thread.
pub fn ensure_desktop_integration() {
    if std::env::var_os("RFILES_CONFIG_DIR").is_some() || rf_linux::sandbox::is_flatpak() {
        return;
    }
    // the entry's Icon= is timfolders once an icon exists where the theme reads it; write
    // ours first when neither the package's nor an earlier one is there
    let user_icons = dirs::data_dir().map(|d| d.join("icons/hicolor"));
    let have_icon = user_icons.as_ref().is_some_and(|h| {
        h.join("scalable/apps/timfolders.svg").exists() || h.join("256x256/apps/timfolders.png").exists()
    });
    if let (Some(icons), false) = (&user_icons, have_icon) {
        for (path, bytes) in [
            (icons.join("scalable/apps/timfolders.svg"), DESKTOP_ICON_SVG),
            (icons.join("256x256/apps/timfolders.png"), DESKTOP_ICON_PNG),
        ] {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, bytes);
        }
    }
    let Ok(me) = std::env::current_exe() else { return };
    match rf_linux::default_fm::ensure_entry(&me.display().to_string(), rf_linux::default_fm::CLASSES) {
        Ok(true) => {
            log::info!("desktop entry: {}", me.display());
            // KDE's service cache has to notice the new entry; harmless where the tool is absent
            let _ = std::process::Command::new("kbuildsycoca6")
                .args(["--noincremental"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        Ok(false) => {}
        Err(e) => log::warn!("desktop entry: {e}"),
    }
}

mod actions;
mod aliases;
mod background;
mod renamed;
mod archive_dialog;
mod archive_view;
mod xwayland;
mod folder_history;
mod freeze_watch;
mod new_folders;
mod bulk_rename;
mod cloud;
mod cloud_add;
mod cloud_edit;
mod command_palette;
mod commandbar;
mod conflict_dialog;
mod convert_audio;
mod convert_documents;
mod convert_cli;
mod convert_defaults;
mod convert_table;
mod ctx_menu;
mod cut_marks;
mod column_header;
mod file_drag;
mod disk_dupes;
mod drag_image;
mod format_dialog;
mod disk_usage;
mod fluent_menu;
mod flyout;
mod layout_panel;
mod git_ui;
mod prompt;
mod hash_panel;
mod i18n;
mod folder_view;
mod icons;
mod keymap_editor;
mod layouts;
pub mod look;
mod image_cache;
mod about;
mod ops;
mod places;
mod settings;
mod select_box;
mod settings_view;
mod sidebar_groups;
mod tc_confirm;
mod sidebar_tree;
mod spring_load;
mod shelf_view;
mod speed_chart;
mod status_center;
mod tags;
mod undo;
mod preview;
mod properties_view;
mod global_keys;
mod terminal;
mod terminal_pane;
mod picker;
mod quick_jump;
mod quick_search;
mod recycle_view;
mod theme;
mod themes;
mod workspace;
mod window_icon;
mod icon_picker;
mod sys;
mod search_filters;

use std::path::PathBuf;

use gpui_kit::component::TitleBar;
use gpui_kit::*;
use rf_core::Location;

use crate::workspace::Workspace;

/// Window placement from the last session (ignored if it is implausibly small).
pub(crate) fn restored_bounds(cx: &App) -> Option<WindowBounds> {
    let [x, y, w, h, max] = cx.global::<settings::Settings>().window?;
    if w < 500. || h < 350. {
        return None;
    }
    let b = Bounds { origin: point(px(x), px(y)), size: size(px(w), px(h)) };
    Some(if max > 0.5 { WindowBounds::Maximized(b) } else { WindowBounds::Windowed(b) })
}

/// Panics are also written to crash.log in the config folder (launchers hide stderr).
pub(crate) fn install_panic_log() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(dir) = crate::settings::app_dir() {
            let _ = std::fs::create_dir_all(&dir);
            let bt = std::backtrace::Backtrace::force_capture();
            let line = format!(
                "[{}] {info}\n{bt}\n\n",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
            );
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("crash.log")) {
                let _ = f.write_all(line.as_bytes());
            }
        }
        prev(info);
    }));
}

/// Whether TimFolders is the default file manager (read off the UI thread at start).
pub static DEFAULT_FM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// This process is the Open/Save dialog service (`--file-chooser-service`).
pub(crate) static PICKER_SERVICE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Opens an TimFolders window. `start = None` restores the session (first window) or opens Home.
pub fn open_main_window(
    start: Option<Location>,
    ipc: Option<futures::channel::mpsc::UnboundedReceiver<String>>,
    bounds: Option<WindowBounds>,
    cx: &mut App,
) {
    // (a window asked for while the switch to Xwayland runs would open on no display server at all and draw nothing)
    if xwayland::switching() {
        return;
    }
    // (the first window's message channel can't be had back from a failed window, so only a window without one is retried)
    let again = ipc.is_none().then(|| (start.clone(), bounds));
    let options = WindowOptions {
        window_bounds: Some(bounds.unwrap_or_else(|| WindowBounds::centered(size(px(1280.), px(800.)), cx))),
        window_min_size: Some(size(px(720.), px(420.))),
        window_background: WindowBackgroundAppearance::MicaBackdrop,
        // The app id the desktop matches the window against (Wayland app_id, X11 WM_CLASS):
        // it equals the desktop entry's name and its StartupWMClass, so Plasma and GNOME
        // resolve the window to timfolders.desktop — its icon, pinning and window rules work
        // out of the box. An id no entry claims shows as "?" and cannot be pinned, and the
        // trick of keeping it unmatched bought nothing on Plasma anyway (docs/TASKBAR_ICON.md
        // measured it). The per-folder picture the window keeps setting over
        // xdg_toplevel_icon / _NET_WM_ICON shows through on X11/XWayland; Plasma's taskbar
        // prefers the application icon of a resolved window by design (kde bug 459735).
        // Flatpak keeps its app id, which the sandbox requires.
        app_id: crate::sys::app_id("timfolders"),
        ..TitleBar::window_options()
    };
    if let Err(e) = gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| Workspace::new(start, ipc, window, cx))) {
        log::error!("open window: {e:#}");
        // Wayland without a Vulkan driver: the same window through Xwayland
        if let Some((start, bounds)) = again {
            xwayland::open_on_x11(start, bounds, cx);
        }
    }
}

/// Quits now, or once running copy/move/delete operations finish (closing the window must not
/// cut a copy in half). A window opened meanwhile (second launch) cancels the quit.
pub(crate) fn quit_when_idle(cx: &mut App) {
    // (an app or file the quick search is still starting counts as running work)
    let running = |cx: &App| cx.try_global::<status_center::OpsGlobal>().map_or(0, |g| g.0.read(cx).running()) + quick_search::launching();
    if running(cx) == 0 {
        save_and_quit(cx);
        return;
    }
    cx.spawn(async move |cx| loop {
        cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
        let done = cx.update(|cx| {
            if workspace::any_main_window(cx) {
                return Some(false);
            }
            (running(cx) == 0).then_some(true)
        });
        match done {
            Some(true) => {
                cx.update(save_and_quit);
                break;
            }
            Some(false) => break,
            None => {}
        }
    })
    .detach();
}

/// The session/placement save on window close runs on a helper thread; write once more here,
/// synchronously, so quitting cannot cut it off (a small file, only at exit).
fn save_and_quit(cx: &mut App) {
    cx.global::<settings::Settings>().clone().save();
    // the search index keeps its place in the change journal (or its changes): the next start
    // then catches up instead of walking the drives; bounded, quitting must not hang on it
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        rf_linux::indexer::stop();
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
    cx.quit();
}

/// `Path::is_dir` with a time limit (it can block for the SMB timeout on an offline share).
fn is_dir_bounded(p: PathBuf, limit: std::time::Duration) -> Option<bool> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(p.is_dir());
    });
    rx.recv_timeout(limit).ok()
}

/// TimFolders'ın girişi.
/// Start-up timing (`RFILES_TRACE_START=1`, logged at info): milliseconds since the process
/// was created, at the steps before the first window.
pub(crate) fn start_mark(step: &str) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let ms = rf_linux::process_age_ms();
    if *ON.get_or_init(|| std::env::var_os("RFILES_TRACE_START").is_some()) {
        eprintln!("start: {step} at {ms} ms");
    }
    // The same marks go to a small log beside crash.log: a launch from the desktop has no
    // stderr to watch, and a launch that felt slow needs its marks read back afterwards.
    if let Some(dir) = crate::settings::app_dir() {
        let path = dir.join("startup.log");
        // keep it small: start over once it passes 64 KB
        if std::fs::metadata(&path).map(|m| m.len() > 65_536).unwrap_or(false) {
            let _ = std::fs::write(&path, b"");
        }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "[{}] {step} at {ms} ms", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        }
    }
}

pub fn main() {
    rf_linux::configure_heap();
    // the converter's helper processes (one audio or table file each, see convert_audio and convert_table): no window, no
    // settings, nothing of the file manager's start-up
    let args: Vec<String> = std::env::args().collect();
    if convert_audio::is_arg(args.get(1).map(String::as_str)) {
        std::process::exit(convert_audio::run(&args[2..]));
    }
    if convert_table::is_arg(args.get(1).map(String::as_str)) {
        std::process::exit(convert_table::run(&args[2..]));
    }
    // `convert <files...> --to <format>`: the picture converter from a terminal or a script, no window (see convert_cli)
    if args.get(1).map(String::as_str) == Some(convert_cli::ARG) {
        std::process::exit(convert_cli::run(&args[2..]));
    }
    // A terminal from before an X/session restart carries a dead XAUTHORITY: fix it before
    // the GPU/display libraries open X (otherwise "Authorization required" spam and the
    // Vulkan loader skips the NVIDIA ICD).
    rf_linux::sandbox::adopt_live_xauthority();
    // Flatpak: the host's XDG folders (trash, settings, apps), before any thread starts
    rf_linux::sandbox::adopt_host_dirs();
    // rfiles was rustyfiles before: old variables and folders
    renamed::adopt_old_name();
    start_mark("main");
    install_panic_log();
    rf_linux::shell::suppress_critical_error_dialogs();
    // before any shell icon/thumbnail work: see keep_gdiplus_alive (loader-lock deadlock)
    rf_linux::thumbs::keep_gdiplus_alive();
    // Logs go to stderr; override with RUST_LOG.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .target(env_logger::Target::Stderr)
        .format_timestamp_millis()
        // Two known-harmless startup complaints, silenced so a launch doesn't spam the
        // terminal: gpui's virtual ".SystemUIFont" name has no fontconfig face on Linux
        // (gpui falls back to the system font either way), and some system icon theme
        // SVGs contain a broken circle that usvg skips. Everything else keeps the level.
        .filter_module("usvg", log::LevelFilter::Error)
        .filter_module("gpui::text_system", log::LevelFilter::Error)
        // zbus::proxy warns when a portal request's properties cache can't be populated
        // (the object may have already been cleaned up). This is harmless: the portal
        // request still works, just without property change notifications.
        .filter_module("zbus::proxy", log::LevelFilter::Error)
        .init();
    start_mark("logging");

    // Linux: D-Bus started us to answer "Show in folder" while we are the default file
    // manager. No window here: each call starts `timfolders <folder>` (see rf-linux fm_service).
    if std::env::args().nth(1).as_deref() == Some(rf_linux::default_fm::SERVICE_ARG) {
        match std::env::current_exe() {
            Ok(exe) => {
                if let Err(e) = rf_linux::fm_service::run(&exe) {
                    log::warn!("{}: {e:#}", rf_linux::default_fm::SERVICE);
                }
            }
            Err(e) => log::warn!("{}: {e}", rf_linux::default_fm::SERVICE),
        }
        return;
    }

    // D-Bus started us as other apps' Open/Save dialog (see rf-linux file_chooser): no main
    // window, a picker per call, and its own process (never handed to a running TimFolders)
    let chooser = std::env::args().nth(1).as_deref() == Some(rf_linux::file_chooser::SERVICE_ARG);
    // `--pick-file` / `--pick-folder` / `--pick-files`: the standalone picker — a script's
    // Open dialog, the paths printed on stdout, exit 0 (1 when cancelled); its own process too
    let pick = match std::env::args().nth(1).as_deref() {
        Some("--pick-file") => Some(picker::Ask::File),
        Some("--pick-folder") => Some(picker::Ask::Folder),
        Some("--pick-files") => Some(picker::Ask::Files),
        _ => None,
    };
    if chooser || pick.is_some() {
        PICKER_SERVICE.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // `--title=…`, `--filter=…` (repeatable) and an optional starting folder, in any order
    let mut pick_title = String::new();
    let mut pick_start: Option<std::path::PathBuf> = None;
    let mut pick_filters: Vec<String> = Vec::new();
    for a in std::env::args().skip(2) {
        if let Some(t) = a.strip_prefix("--title=") {
            pick_title = t.to_string();
        } else if let Some(f) = a.strip_prefix("--filter=") {
            pick_filters.push(f.to_string());
        } else if !a.starts_with('-') && pick_start.is_none() {
            pick_start = Some(std::path::PathBuf::from(a));
        }
    }

    // `--settings=directlook`: DirectLook'un simge menüsünden "DirectLook ayarları"
    let settings_arg = std::env::args().nth(1).and_then(|a| a.strip_prefix("--settings=").map(str::to_string));
    let open_look_settings = settings_arg.is_some();
    // `--quick-search`: the quick search window, as its hotkey opens it (a shortcut of the
    // user's own can run this)
    let quick_search = std::env::args().nth(1).as_deref() == Some(quick_search::LAUNCH_ARG);
    let arg = std::env::args().nth(1).map(|a| a.trim().trim_matches('"').to_string()).filter(|a| !a.is_empty());
    // Linux: launchers pass file:// URIs (the desktop entry's %U, which lets smb://… in too)
    let arg = arg.map(|a| match a.starts_with("file://").then(|| rf_linux::fm_service::uri_to_path(&a)).flatten() {
        Some(p) => p.to_string_lossy().into_owned(),
        None => a,
    });
    let arg = arg.filter(|_| !open_look_settings && !quick_search && !chooser && pick.is_none());
    // the launcher's "New window" action
    let new_window = arg.as_deref() == Some(workspace::NEW_WINDOW_ARG);
    let arg = arg.filter(|_| !new_window);
    let mut start: Option<Location> = None;
    // `/select,<file>` (from the "Show in folder" service): its folder, with the file selected
    // (callers also write `/select, <file>`: the path then comes as the next argument)
    let all_args = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let mut select = {
        let lower = all_args.to_ascii_lowercase();
        (lower.starts_with("/select,") || lower.starts_with("-select,"))
            .then(|| all_args[8..].trim().trim_matches('"').to_string())
            // bounded like the folder check below: an offline share must not hold the window
            .filter(|file| {
                PathBuf::from(file)
                    .parent()
                    .is_some_and(|d| is_dir_bounded(d.to_path_buf(), std::time::Duration::from_secs(2)) != Some(false))
            })
    };
    let arg = if select.is_some() { None } else { arg };
    if let Some(file) = &select {
        let p = PathBuf::from(file);
        start = p.parent().map(|d| Location::Path(d.to_path_buf()));
        *workspace::START_SELECT.lock().unwrap() = p.file_name().map(|n| n.to_string_lossy().into_owned());
    }
    // `shell:RecycleBinFolder` and search links (also what a second launch forwards)
    if let Some(loc) = arg.as_deref().and_then(Location::from_shell_name) {
        start = Some(loc);
    } else if let Some(arg) = arg {
        // network locations (smb://, sftp://…) are mounted by the window
        let remote = rf_linux::remote::is_remote(std::path::Path::new(&arg));
        // bounded: an offline network path must not keep the window from appearing for the
        // whole SMB timeout. Undecided after 2 s = treat as a (slow) folder.
        let is_dir = if remote { Some(true) } else { is_dir_bounded(PathBuf::from(&arg), std::time::Duration::from_secs(2)) };
        // a browsable archive (DirectLook's "TimFolders'ta aç") opens like a folder, here;
        // a program-archive (an AppImage) runs, and its folder opens here
        let program = archive_view::runs_as_program(std::path::Path::new(&arg));
        let archive = archive_view::is_browsable(std::path::Path::new(&arg)) && !program;
        if is_dir == Some(false) && program {
            if let Err(e) = rf_linux::shell::run_appimage(std::path::Path::new(&arg)) {
                log::warn!("run {arg}: {e:#}");
            }
            let p = PathBuf::from(&arg);
            if let Some(dir) = p.parent().filter(|_| p.is_file()) {
                start = Some(Location::Path(dir.to_path_buf()));
            }
        } else if is_dir == Some(false) && !archive {
            // a file goes to its own default app; should that be us, it comes straight back:
            // never ping-pong, it is then shown here (its folder, with the file selected)
            if !rf_linux::default_fm::forwarded_recently(&arg) {
                rf_linux::default_fm::note_forward(&arg);
                let _ = rf_linux::shell::open(std::path::Path::new(&arg));
                return;
            }
            let p = PathBuf::from(&arg);
            if let (Some(dir), Some(name)) = (p.parent().filter(|_| p.is_file()), p.file_name()) {
                start = Some(Location::Path(dir.to_path_buf()));
                *workspace::START_SELECT.lock().unwrap() = Some(name.to_string_lossy().into_owned());
                select = Some(arg.clone());
            }
        }
        if start.is_none() {
            start = Some(Location::Path(PathBuf::from(arg)));
        }
    }
    // The default file manager state for the settings page (read once, off the hot path).
    std::thread::spawn(|| {
        // copies opened/copied out of archives days ago
        crate::archive_view::clean_temp();
        // rustyfiles' (the old name's) default file manager and autostart entries become ours
        renamed::adopt_old_integration();
        // a binary run without a package gets the desktop entry (and icon) it needs to be
        // resolved, shown and pinned out of the box
        ensure_desktop_integration();
        // ... and the portal backend that lets it be other apps' Open/Save dialog
        rf_linux::file_chooser::ensure_backend_installed();
        // default file manager whose registered exe vanished (moved / rebuilt elsewhere):
        // re-point it here, or other apps can't open any folder. Not from test instances.
        if std::env::var_os("RFILES_CONFIG_DIR").is_none() {
            if let Ok(me) = std::env::current_exe() {
                if rf_linux::default_fm::heal(&me.display().to_string(), rf_linux::default_fm::CLASSES) {
                    log::warn!("default file manager re-registered to {}", me.display());
                }
                if rf_linux::default_fm::add_archives(&me.display().to_string(), rf_linux::default_fm::CLASSES) {
                    log::warn!("default file manager: archive registration updated");
                }
            }
        }
        DEFAULT_FM.store(
            rf_linux::default_fm::is_enabled(rf_linux::default_fm::CLASSES),
            std::sync::atomic::Ordering::Relaxed,
        )
    });

    // Single instance: a second launch opens its folder as a tab in the running window.
    let message = match &start {
        _ if open_look_settings => look::ipc::ToApp::OpenSettings.encode(),
        _ if new_window => workspace::NEW_WINDOW_ARG.to_string(),
        _ if quick_search => quick_search::LAUNCH_ARG.to_string(),
        _ if select.is_some() => format!("{}{}", workspace::SELECT_PREFIX, select.as_deref().unwrap_or_default()),
        Some(Location::Path(p)) => p.to_string_lossy().into_owned(),
        Some(Location::RecycleBin) => "shell:RecycleBinFolder".to_string(),
        // a search link goes on to the running window as a search link
        Some(Location::Search { root, query }) => {
            let enc = |s: &str| s.replace('%', "%25").replace('&', "%26");
            format!("search-ms:query={}&crumb=location:{}", enc(query), enc(&root.to_string_lossy()))
        }
        _ => String::new(),
    };
    // RFILES_MULTI_INSTANCE=1 skips forwarding (automated tests run several copies).
    // The setting is the user's own three-way choice for the same behaviour: with
    // "multi instance" a launch starts its own instance with its own window instead
    // of joining the running one — the remembered session and placement belong to
    // whichever instance closes last. "Multi window" hands the launch to the running
    // instance, which opens the location in a new window of its own. The quick search
    // is the exception: it toggles the running instance's window, so it still goes
    // there when one answers.
    let env_multi = std::env::var_os("RFILES_MULTI_INSTANCE").is_some() || chooser || pick.is_some();
    let mode = settings::instance_mode();
    let message = if !env_multi && !quick_search && !new_window && mode == settings::InstanceMode::Window {
        format!("{}{}", workspace::NEW_WINDOW_PREFIX, message)
    } else {
        message
    };
    let own_window = !env_multi && mode == settings::InstanceMode::Multi && !quick_search;
    let _instance = if env_multi {
        None
    } else if own_window {
        // Its own window either way; take the socket when no instance is running,
        // so the quick search and DirectLook still have somewhere to go.
        rf_linux::single_instance::bind_if_free()
    } else {
        match rf_linux::single_instance::acquire(&message) {
            rf_linux::single_instance::Role::Forwarded => return,
            rf_linux::single_instance::Role::Primary(guard) => Some(guard),
        }
    };
    let (ipc_tx, ipc_rx) = futures::channel::mpsc::unbounded::<String>();
    if !env_multi && _instance.is_some() {
        rf_linux::single_instance::serve(move |m| {
            let _ = ipc_tx.unbounded_send(m);
        });
    }

    start_mark("before the app");
    // The freeze watchdog runs beside the app loop: if the UI thread stops ticking, it
    // reports every thread's state (see freeze_watch).
    freeze_watch::set_main_tid();
    freeze_watch::start();
    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        start_mark("app running");
        gpui_kit::init(cx);
        cx.set_global(settings::Settings::load());
        start_mark("settings loaded");
        rf_core::sort::set_turkish_collation(rf_linux::encoding::user_locale_is_turkish());
        // eski kod sayfalı metinlerin tahmini: Türkçe olmayan sistemde Türkçe ipucu verilmez
        if !rf_linux::encoding::user_locale_is_turkish() {
            rf_core::textload::set_locale_hint(None);
        }
        settings::apply_component_theme(cx);
        cx.set_global(tags::load());
        let ops = cx.new(status_center::Ops::new);
        // the Status Center flyout is its own Acrylic window, opened/closed with `open`
        cx.observe(&ops, |ops, cx| {
            status_center::sync_popup(&ops, cx);
            status_center::sync_taskbar(&ops, cx);
        })
        .detach();
        cx.set_global(status_center::OpsGlobal(ops));
        actions::bind(cx);
        actions::bind_user(cx);
        // the terminal pane gets every key but F4 before the app's shortcuts do
        terminal_pane::intercept(cx);
        ops::rename_keys(cx);
        ops::tc_keys(cx);
        keymap_editor::init(cx);
        if let Some(page) = &settings_arg {
            settings_view::open_page(
                match page.as_str() {
                    "general" => settings_view::Page::General,
                    "about" => settings_view::Page::About,
                    _ => settings_view::Page::Look,
                },
                cx,
            );
        }
        // copies and moves keep a crash-safe journal there (see rf_linux::fastcopy)
        if let Some(d) = settings::app_dir() {
            rf_linux::fastcopy::set_journal_dir(d.join("jobs"));
            // and the Trash view remembers the trash folders made away from a mount's top
            // (see rf_linux::recycle)
            rf_linux::recycle::set_state_dir(d);
        }
        // folder sizes survive a restart (shown at once, measured again when asked for)
        if let Some(d) = settings::local_data_dir() {
            rf_linux::foldersize::shared_cache().persist(d.join("foldersizes.bin"));
        }
        let bounds = restored_bounds(cx);
        if chooser {
            picker::serve(cx);
            cx.set_quit_mode(gpui_kit::QuitMode::Explicit);
            cx.activate(true);
            return;
        }
        if let Some(ask) = pick {
            // the standalone picker: one window, the paths on stdout, then the process exits
            picker::pick_cli(ask, pick_title, pick_start, pick_filters, cx);
            cx.set_quit_mode(gpui_kit::QuitMode::Explicit);
            cx.activate(true);
            return;
        }
        if quick_search {
            // started for the quick search only: no main window (it quits when that closes,
            // unless running in the background)
            quick_search::toggle(cx);
        } else {
            start_mark("opening the window");
            open_main_window(if open_look_settings { Some(Location::Settings) } else { start }, None, bounds, cx);
            start_mark("window opened");
            // a copy or move cut off last time: ask to carry it on
            status_center::offer_resume(cx);
        }
        // DirectLook ayrı süreç: önceden başlatılır ki ilk Boşluk beklemesin (testlerde değil)
        if cx.global::<settings::Settings>().directlook_enabled && !env_multi {
            look::ipc::send(look::ipc::Msg::Wake, true);
        }
        // Second launches arrive here and go to whichever window is still open.
        let mut ipc_rx = ipc_rx;
        cx.spawn(async move |cx| {
            use futures::StreamExt;
            while let Some(msg) = ipc_rx.next().await {
                cx.update(|cx| workspace::route_ipc(msg, cx));
            }
        })
        .detach();
        // The last window closing ends the app (GPUI does not on its own: the process would
        // linger invisibly and swallow every later launch through the single-instance pipe).
        // With "run in the background" on, the app stays in the notification area instead.
        background::init(cx);
        quick_search::init(cx);
        global_keys::init(cx);
        // Settings lists the terminals: find them before it opens
        let _ = terminal::choices();
        // updates from GitHub Releases (Settings → About)
        about::spawn_checks(cx);
        // GPUI would quit by itself when the last window closes (QuitMode::Default on Windows):
        // that cut running copies in half and makes background mode impossible. We decide.
        cx.set_quit_mode(gpui_kit::QuitMode::Explicit);
        cx.on_window_closed(|cx, _| {
            if !workspace::any_main_window(cx) {
                // menus / flyouts left behind go too
                for w in cx.windows() {
                    let _ = w.update(cx, |_, window, _| window.remove_window());
                }
                if cx.global::<settings::Settings>().run_in_background && !background::quitting() {
                    let s = cx.global::<settings::Settings>().clone();
                    std::thread::spawn(move || s.save());
                } else {
                    quit_when_idle(cx);
                }
            }
        })
        .detach();
        cx.activate(true);
    });
}
