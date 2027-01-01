//! Shared sidebar/home data: drives and pinned folders, loaded off the UI thread.

use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName as L;
use gpui_kit::*;
use rf_linux::{Drive, DriveKind, KnownFolder};

/// Linux: the drive's name as Settings → Files and folders → "Show drives as" asks (there are
/// no drive letters).
pub fn drive_name(d: &Drive) -> String {
    linux_drive_name(d, crate::settings::drive_names())
}

fn linux_drive_name(d: &Drive, style: crate::settings::DriveNames) -> String {
    use crate::settings::DriveNames;
    let mount = d.root.to_string_lossy().into_owned();
    let folder = || d.root.file_name().map(|n| n.to_string_lossy().into_owned());
    let root_name = || crate::t!("File System").to_string();
    match style {
        DriveNames::MountPoint => mount,
        DriveNames::Folder => folder().unwrap_or_else(root_name),
        DriveNames::Device => match d.source.strip_prefix("/dev/") {
            Some(dev) => dev.to_string(),
            None if !d.source.is_empty() => d.source.clone(),
            None => mount,
        },
        DriveNames::Auto => {
            if !d.label.is_empty() {
                d.label.clone()
            } else if unmounted(d) {
                // what other file managers call a partition without a label: "500 GB Volume"
                let what = if locked(d) { crate::t!("Encrypted volume") } else { crate::t!("Volume") };
                format!("{} {}", rf_core::format::size(d.total), what)
            } else if let Some(share) = share_name(&d.source) {
                share
            } else {
                folder().unwrap_or_else(root_name)
            }
        }
    }
}

/// A network share as "share (server)": `//10.0.0.9/media` (SMB), `nas:/export/media` (NFS),
/// `me@host:/srv/files` (sshfs). Local devices: None.
fn share_name(source: &str) -> Option<String> {
    let last = |p: &str| p.trim_end_matches('/').rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_string);
    if let Some(rest) = source.strip_prefix("//") {
        let (host, path) = rest.split_once('/')?;
        return Some(format!("{} ({host})", last(path)?));
    }
    if source.starts_with('/') {
        return None;
    }
    let (host, path) = source.split_once(':')?;
    let host = host.rsplit('@').next().unwrap_or(host);
    if host.is_empty() {
        return None;
    }
    Some(match last(path) {
        Some(name) => format!("{name} ({host})"),
        None => host.to_string(),
    })
}

#[derive(Clone)]
pub struct Pinned {
    pub title: String,
    pub path: PathBuf,
    pub icon: L,
    /// The desktop's own picture for this folder, worked out once when the pin was loaded
    /// (Settings → Appearance → "Desktop icons in the side panel").
    pub theme: Vec<String>,
}

#[derive(Clone)]
pub struct Recent {
    pub name: String,
    pub target: PathBuf,
    pub used_ms: i64,
    pub is_dir: bool,
}

/// Whether two network URLs stand for the same location (a trailing slash makes no
/// difference: `smb://nas/media` and `smb://nas/media/`).
pub(crate) fn same_net_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// A network URL as a sidebar name: the last folder of its URL (`smb://tim@host/tim/media` →
/// `media`), the server when the URL has no path (`smb://host` → `host`). The Properties window
/// of the folder shows the same name and renames it.
pub(crate) fn net_url_name(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let last = path.split('/').filter(|s| !s.is_empty()).next_back().unwrap_or("");
    if !last.is_empty() {
        return last.to_string();
    }
    authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_string()
}

/// The host of a network URL (scheme, `user@` credentials and `:port` taken off, lower case),
/// so a discovered server can be kept from standing next to a saved location on the same
/// machine: the machine shows once, under its saved row.
pub(crate) fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '\\']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    // an IPv6 literal keeps its brackets' inside
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or(host, |(h, _)| h),
        None => host.split(':').next().unwrap_or(host),
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Whether `url` is one of the desktop's network bookmarks (KDE's `user-places.xbel` and
/// GTK's `bookmarks` — the files Dolphin's "Add a network location" writes to). The bookmark
/// files are the one and only storage of the Network section's pinned locations.
pub(crate) fn bookmarked(url: &str) -> bool {
    rf_linux::network::network_shortcuts().iter().any(|(_, t)| same_net_url(&t.to_string_lossy(), url))
}

/// "Pin to network": the location's desktop bookmark, under the URL's last folder name when
/// it is not bookmarked yet (Properties renames it after). Brings the URL back out of
/// `hidden_network` ("Unpin from network"'s list). True when a bookmark was written.
pub(crate) fn pin_network(url: &str, cx: &mut gpui::App) -> std::io::Result<bool> {
    let added = rf_linux::network::add_bookmark(url, &net_url_name(url))?;
    let hidden = cx
        .try_global::<crate::settings::Settings>()
        .is_some_and(|s| s.hidden_network.iter().any(|h| same_net_url(h, url)));
    if hidden {
        crate::settings::update(cx, |s| s.hidden_network.retain(|h| !same_net_url(h, url)));
    }
    Ok(added)
}

/// "Unpin from network": the reverse of [`pin_network`] — the desktop bookmark is removed at
/// its source, and the URL goes into `hidden_network` so the row stays gone on the next start
/// (a restored tab would remount it).
pub(crate) fn unpin_network(url: &str, cx: &mut gpui::App) -> std::io::Result<()> {
    rf_linux::network::remove_bookmark(url)?;
    crate::settings::update(cx, |s| {
        if !s.hidden_network.iter().any(|h| same_net_url(h, url)) {
            s.hidden_network.push(url.to_string());
        }
    });
    Ok(())
}

/// Notes a sidebar load that overran (more than 400 ms): to stderr and to `startup-times.log`
/// under the data folder, so a slow launch — a hung cloud mount in the recent list, a busy
/// UDisks — can be pinned down after the fact. Silent while things are fast.
fn note_slow_load(what: &str, ms: u128) {
    if ms <= 400 {
        return;
    }
    let msg = format!("[startup] {what} took {ms} ms");
    eprintln!("{msg}");
    if let Some(dir) = crate::settings::local_data_dir() {
        let _ = std::fs::create_dir_all(&dir);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("startup-times.log")) {
            let _ = writeln!(f, "{msg}");
        }
    }
}

/// Recently used files for Home's Recent section: the desktop's list (freedesktop's
/// `$XDG_DATA_HOME/recently-used.xbel`, written by GTK, KDE and most apps), newest first.
/// Inside Flatpak `adopt_host_dirs` has pointed `XDG_DATA_HOME` at the host's.
fn load_recent(limit: usize) -> Vec<Recent> {
    let Some(xml) = dirs::data_dir().and_then(|d| std::fs::read_to_string(d.join("recently-used.xbel")).ok()) else {
        return Vec::new();
    };
    // a file on an fstab share that isn't mounted (away from home) is kept unchecked: checking
    // would mount the share, or wait out the mount timeout when its server is away
    let asleep = rf_linux::drives::sleeping_automounts();
    recent_from_xbel(&xml, limit, |p| {
        if asleep.iter().any(|a| p.starts_with(a)) {
            return Some(false);
        }
        std::fs::metadata(p).ok().map(|m| m.is_dir())
    })
}

/// The recent list split by kind (newest files, newest folders), as [`load_recent`].
fn load_recent_typed(limit: usize) -> (Vec<Recent>, Vec<Recent>) {
    let Some(xml) = dirs::data_dir().and_then(|d| std::fs::read_to_string(d.join("recently-used.xbel")).ok()) else {
        return (Vec::new(), Vec::new());
    };
    let asleep = rf_linux::drives::sleeping_automounts();
    recent_typed_from_xbel(&xml, limit, |p| {
        if asleep.iter().any(|a| p.starts_with(a)) {
            return Some(false);
        }
        std::fs::metadata(p).ok().map(|m| m.is_dir())
    })
}

/// The local file:// bookmarks of a `recently-used.xbel`, newest first (a path listed twice
/// keeps its newest entry only when the caller dedups; here both stays).
fn xbel_items(xml: &str) -> Vec<(PathBuf, i64)> {
    let mut items: Vec<(PathBuf, i64)> = xml
        .split("<bookmark")
        .skip(1)
        .filter(|item| item.starts_with(|c: char| c.is_ascii_whitespace()))
        .filter_map(|item| {
            let tag = item.split_once('>')?.0;
            let href = xml_unescape(&xml_attr(tag, "href")?);
            if !href.starts_with("file://") {
                return None;
            }
            let path = rf_linux::fm_service::uri_to_path(&href)?;
            let used_ms = ["modified", "visited", "added"]
                .iter()
                .filter_map(|a| xml_attr(tag, a))
                .find_map(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
                .map_or(0, |t| t.timestamp_millis());
            Some((path, used_ms))
        })
        .collect();
    // newest first; for a path listed twice the newest entry stays
    items.sort_by(|a, b| b.1.cmp(&a.1));
    items
}

/// The local files in a `recently-used.xbel`, newest first, without duplicates, at most
/// `limit`. `is_dir` says whether a path exists (None: gone, skipped) and is a folder.
fn recent_from_xbel(xml: &str, limit: usize, is_dir: impl Fn(&Path) -> Option<bool>) -> Vec<Recent> {
    let mut out: Vec<Recent> = Vec::new();
    for (target, used_ms) in xbel_items(xml) {
        if out.len() >= limit {
            break;
        }
        if out.iter().any(|r| r.target == target) {
            continue;
        }
        let Some(is_dir) = is_dir(&target) else { continue };
        out.push(Recent {
            name: target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            target,
            used_ms,
            is_dir,
        });
    }
    out
}

/// The recent list split by kind: the newest `limit` files and the newest `limit` folders,
/// each newest first, without duplicates. `is_dir` as in [`recent_from_xbel`].
fn recent_typed_from_xbel(xml: &str, limit: usize, is_dir: impl Fn(&Path) -> Option<bool>) -> (Vec<Recent>, Vec<Recent>) {
    let (mut files, mut dirs): (Vec<Recent>, Vec<Recent>) = (Vec::new(), Vec::new());
    for (target, used_ms) in xbel_items(xml) {
        if files.len() >= limit && dirs.len() >= limit {
            break;
        }
        if files.iter().chain(dirs.iter()).any(|r| r.target == target) {
            continue;
        }
        let Some(is_dir) = is_dir(&target) else { continue };
        let r = Recent {
            name: target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            target,
            used_ms,
            is_dir,
        };
        if is_dir {
            if dirs.len() < limit {
                dirs.push(r);
            }
        } else if files.len() < limit {
            files.push(r);
        }
    }
    (files, dirs)
}

/// The value of attribute `name` in the inside of an XML start tag (`href="…" modified='…'`).
fn xml_attr(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag;
    loop {
        rest = rest.trim_start();
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let quote = after.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let (value, tail) = after[1..].split_once(quote)?;
        if key.trim() == name {
            return Some(value.to_string());
        }
        rest = tail;
    }
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// The icon-theme names a cloud folder row is drawn with: the provider's own logo first
/// (`google-drive`, `dropbox`, `onedrive`, `icloud`), then the generic `folder-cloud`. The
/// first name the theme actually has wins; the bundled official logo is used when the theme
/// lacks it, and the `L::Cloud` glyph stands in last — so a cloud folder never wears a plain
/// folder icon.
pub(crate) fn cloud_theme(brand: &[&'static str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    out.extend(brand.iter().map(|n| (*n).to_string()));
    out.push("folder-cloud".to_string());
    out
}

/// The cloud provider a folder name belongs to, so its row can wear the official logo.
/// Case, spaces and punctuation are ignored: "Google Drive", "GoogleDrive" and "google-drive"
/// all match Google Drive.
pub(crate) fn cloud_brand(name: &str) -> Option<&'static str> {
    let n: String = name.to_ascii_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if n.contains("googledrive") || n.contains("gdrive") {
        return Some("google-drive");
    }
    if n.contains("dropbox") {
        return Some("dropbox");
    }
    if n.contains("onedrive") || n.contains("skydrive") {
        return Some("onedrive");
    }
    if n.contains("icloud") {
        return Some("icloud");
    }
    None
}

/// The service's own name — what the provider's sign-in page and the wizard's dropdown
/// show ("Google Drive") — for a brand with a baked-in logo, so a cloud folder's tab can
/// wear the service's name beside its logo.
pub(crate) fn cloud_service_name(brand: &'static str) -> Option<&'static str> {
    match brand {
        "google-drive" => Some("Google Drive"),
        "dropbox" => Some("Dropbox"),
        "onedrive" => Some("OneDrive"),
        "icloud" => Some("iCloud"),
        _ => None,
    }
}

/// The embedded official logo SVG bytes for a cloud provider brand, or `None` if unknown.
/// Baked into the binary so installed TimFolders shows them too (not just this checkout).
pub(crate) fn cloud_logo_bytes(name: &str) -> Option<&'static [u8]> {
    match name {
        "google-drive" => Some(GOOGLE_DRIVE_SVG),
        "dropbox" => Some(DROPBOX_SVG),
        "onedrive" => Some(ONEDRIVE_SVG),
        "icloud" => Some(ICLOUD_SVG),
        _ => None,
    }
}

/// The official logo for a cloud row resolved from its theme names (most specific first).
/// `cloud_theme` puts the provider's brand at index 0, so a match there means an official
/// logo; anything else means no embedded logo is available.
pub(crate) fn cloud_logo_brand_for_theme(names: &[String]) -> Option<&'static str> {
    match names.first().map(String::as_str) {
        Some("google-drive") => Some("google-drive"),
        Some("dropbox") => Some("dropbox"),
        Some("onedrive") => Some("onedrive"),
        Some("icloud") => Some("icloud"),
        _ => None,
    }
}

/// The official provider logo rendered full-colour from the embedded SVG.
/// gpui's `svg()` element paints only a monochrome alpha mask (and nothing without a text
/// colour), so the logos need to go through the rasterizer as images instead. Cached on the
/// UI thread for the life of the app.
pub(crate) fn cloud_logo_image(brand: &'static str, px: u32, cx: &mut App) -> Option<std::sync::Arc<RenderImage>> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static LOGOS: RefCell<HashMap<(&'static str, u32), std::sync::Arc<RenderImage>>> = RefCell::new(HashMap::new());
    }
    if let Some(img) = LOGOS.with(|m| m.borrow().get(&(brand, px)).cloned()) {
        return Some(img);
    }
    let data = cloud_logo_bytes(brand)?;
    let renderer = cx.svg_renderer();
    let parsed = renderer.parse_svg(data).ok()?;
    let target = px.saturating_mul(2).max(16) as i32;
    let img = renderer
        .render_parsed(&parsed, SvgSize::Size(Size::new(DevicePixels(target), DevicePixels(target))))
        .ok()?;
    LOGOS.with(|m| {
        m.borrow_mut().insert((brand, px), img.clone());
    });
    Some(img)
}

/// The official logo SVGs, baked in at compile time.
const GOOGLE_DRIVE_SVG: &[u8] = include_bytes!("../assets/icons/cloud/google-drive.svg");
const DROPBOX_SVG: &[u8] = include_bytes!("../assets/icons/cloud/dropbox.svg");
const ONEDRIVE_SVG: &[u8] = include_bytes!("../assets/icons/cloud/onedrive.svg");
const ICLOUD_SVG: &[u8] = include_bytes!("../assets/icons/cloud/icloud.svg");

/// Cloud folders (OneDrive, Dropbox, iCloud, Google Drive) and WSL distributions.
fn load_cloud_and_wsl() -> Vec<Pinned> {
    let mut out = Vec::new();
    let mut add = |title: String, path: PathBuf, icon: L, brand: &[&'static str]| {
        if path.is_dir() && !out.iter().any(|p: &Pinned| p.path == path) {
            let theme = cloud_theme(brand);
            out.push(Pinned { title, path, icon, theme });
        }
    };
    for (var, title) in [("OneDriveConsumer", "OneDrive"), ("OneDriveCommercial", "OneDrive (Work)"), ("OneDrive", "OneDrive")] {
        if let Some(v) = std::env::var_os(var) {
            add(title.into(), PathBuf::from(v), L::Cloud, &["onedrive"]);
        }
    }
    if let Some(home) = dirs::home_dir() {
        add("iCloud Drive".into(), home.join("iCloudDrive"), L::Cloud, &["icloud"]);
        add("Dropbox".into(), home.join("Dropbox"), L::Cloud, &["dropbox"]);
    }
    if let Some(local) = dirs::data_local_dir() {
        // Dropbox records its real location in info.json
        if let Ok(t) = std::fs::read_to_string(local.join("Dropbox").join("info.json")) {
            if let Some(i) = t.find("\"path\": \"") {
                let rest = &t[i + 9..];
                if let Some(j) = rest.find('"') {
                    add("Dropbox".into(), PathBuf::from(rest[..j].replace("\\\\", "\\")), L::Cloud, &["dropbox"]);
                }
            }
        }
    }
    for letter in ['G', 'H'] {
        add("Google Drive".into(), PathBuf::from(format!("{letter}:\\My Drive")), L::Cloud, &["google-drive"]);
    }
    out
}

/// How long the sidebar waits between KDE Connect device polls (only while the section is on).
const KDE_POLL_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// The KDE Connect section's state in the sidebar (`Settings::kde_connect`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum KdeStatus {
    /// The section is off: nothing is polled.
    #[default]
    Off,
    Loading,
    Ready,
    /// The daemon isn't running (or isn't installed).
    Unavailable,
    Error(String),
}

pub struct Places {
    pub drives: Vec<Drive>,
    pub cloud: Vec<Pinned>,
    pub pinned: Vec<Pinned>,
    pub recent: Vec<Recent>,
    /// The recent list split by kind — the newest files and the newest folders, each newest
    /// first: for pickers that show one kind at a time (a folder picker's recent list of
    /// files would otherwise come up empty when the newest visits are all files).
    pub recent_files: Vec<Recent>,
    pub recent_dirs: Vec<Recent>,
    /// Network locations ("Add a network location" shortcuts): (name, target). The one and
    /// only storage of the Network section's saved rows — "Pin to network" writes the
    /// bookmark, Properties renames it.
    pub network: Vec<(String, std::path::PathBuf)>,
    /// File servers announcing themselves on the local network (Avahi), looked for after
    /// each refresh and every minute, apart from the rest (it takes a second or two).
    pub servers: Vec<rf_linux::network::Server>,
    /// Phones, tablets and cameras plugged in over USB (opened through gvfs or a FUSE tool).
    pub devices: Vec<rf_linux::devices::Device>,
    /// fstab shares whose server doesn't answer (away from home), with that server: shown as
    /// offline. Checked after each refresh and every 30 s, apart from the rest (it can take
    /// a moment and must not hold the sidebar up).
    pub offline: std::collections::HashMap<PathBuf, String>,
    /// Paired KDE Connect devices, looked for only while `Settings::kde_connect` is on.
    pub kde_devices: Vec<rf_linux::kdeconnect::Device>,
    pub kde_status: KdeStatus,
    kde_enabled: bool,
    kde_generation: u64,
    pub loaded: bool,
    _task: Option<Task<()>>,
    _probe: Option<Task<()>>,
    _discover: Option<Task<()>>,
    _kde_task: Option<Task<()>>,
}

/// Every window's sidebar entity, so a change made in a dialog (a bookmark renamed or removed
/// in Properties) can refresh them right away instead of waiting for the next one.
static SIDEBARS: std::sync::OnceLock<std::sync::Mutex<Vec<gpui::WeakEntity<Places>>>> = std::sync::OnceLock::new();

fn sids() -> &'static std::sync::Mutex<Vec<gpui::WeakEntity<Places>>> {
    SIDEBARS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

impl Places {
    /// Refreshes every window's sidebar (a network bookmark changed in Properties).
    pub(crate) fn refresh_all(cx: &mut App) {
        let mut list = sids().lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|w| w.upgrade().is_some());
        for w in list.iter() {
            if let Some(e) = w.upgrade() {
                let _ = e.update(cx, |p, cx| p.refresh(cx));
            }
        }
    }

    pub fn new(cx: &mut Context<Self>) -> Self {
        // remember this sidebar so dialogs (Properties) can refresh it after a bookmark change
        let mut list = sids().lock().unwrap_or_else(|e| e.into_inner());
        list.push(cx.entity().downgrade());
        drop(list);
        let mut this =
            Self {
                drives: Vec::new(),
                cloud: Vec::new(),
                pinned: Vec::new(),
                recent: Vec::new(),
                recent_files: Vec::new(),
                recent_dirs: Vec::new(),
                network: Vec::new(),
                servers: Vec::new(),
                devices: Vec::new(),
                offline: Default::default(),
                kde_devices: Vec::new(),
                kde_status: KdeStatus::Off,
                kde_enabled: false,
                kde_generation: 0,
                loaded: false,
                _task: None,
                _probe: None,
                _discover: None,
                _kde_task: None,
            };
        this.refresh(cx);
        // Notice drives appearing/disappearing (USB, network mappings) without any shell hooks.
        cx.spawn(async move |this, cx| {
            // a phone or camera has no block device: USB devices coming and going count too
            let stamp = || (rf_linux::drives::drive_mask(), rf_linux::devices::usb_stamp());
            let mut mask = stamp();
            let mut recheck = false;
            let mut tick = 0u32;
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
                // back on the share's network (or off it): its offline mark follows
                tick += 1;
                if tick.is_multiple_of(10) && this.update(cx, |p, cx| p.probe_offline(cx)).is_err() {
                    break;
                }
                if tick.is_multiple_of(20) && this.update(cx, |p, cx| p.discover(cx)).is_err() {
                    break;
                }
                let now = stamp();
                // after a change, look once more on the next tick: a new stick's file system
                // shows up in UDisks a moment after its device does
                if now != mask || recheck {
                    recheck = now != mask;
                    mask = now;
                    if this.update(cx, |p, cx| p.refresh(cx)).is_err() {
                        break;
                    }
                }
            }
        })
        .detach();
        this
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let user_pins = cx.try_global::<crate::settings::Settings>().and_then(|s| s.pinned.clone());
        let work = cx.background_spawn(async move {
            let known = rf_linux::known_folders();
            let pinned = match user_pins {
                None => known
                    .into_iter()
                    .map(|(k, path)| {
                        let theme = pin_theme(&path, &[]);
                        Pinned { title: k.title().to_string(), path, icon: known_icon(k), theme }
                    })
                    .collect::<Vec<_>>(),
                Some(paths) => paths
                    .into_iter()
                    .map(|path| match known.iter().find(|(_, p)| *p == path) {
                        Some((k, _)) => {
                            let theme = pin_theme(&path, &[]);
                            Pinned { title: k.title().to_string(), path, icon: known_icon(*k), theme }
                        }
                        None => {
                            // a pin on a network location is a URL until it is opened
                            let theme = pin_theme(&path, if rf_linux::remote::is_remote(&path) { &["folder-remote", "network-server"] } else { &[] });
                            Pinned {
                                title: rf_core::history::display_name(&path),
                                path,
                                icon: L::Folder,
                                theme,
                            }
                        }
                    })
                    .collect(),
            };
            #[allow(unused_mut)]
            let mut drives = rf_linux::list_drives();
            // Linux: connected but not mounted (opening one mounts it)
            drives.extend(rf_linux::drives::unmounted_drives());
            let cloud = load_cloud_and_wsl();
            let network = rf_linux::network::network_shortcuts();
            let devices = rf_linux::devices::list();
            (pinned, drives, cloud, network, devices)
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let t = std::time::Instant::now();
            let (pinned, drives, cloud, network, devices) = work.await;
            note_slow_load("sidebar batch", t.elapsed().as_millis());
            let _ = this.update(cx, |p, cx| {
                p.pinned = pinned;
                p.drives = drives;
                p.cloud = cloud;
                p.network = network;
                p.devices = devices;
                p.loaded = true;
                p.probe_offline(cx);
                p.discover(cx);
                cx.notify();
            });
        }));
        // The recent list belongs to the folder view's Recent section, not the sidebar, and
        // stat-ing every entry can be slow: a cold or hung cloud mount (an rclone FUSE folder)
        // or an offline share holds up each stat behind it. Loading it in a task of its own
        // keeps it from delaying the sidebar — the recent entries simply arrive when ready.
        let recent_work = cx.background_spawn(async { (load_recent(14), load_recent_typed(14)) });
        cx.spawn(async move |this, cx| {
            let t = std::time::Instant::now();
            let (recent, (recent_files, recent_dirs)) = recent_work.await;
            note_slow_load("recent-files list", t.elapsed().as_millis());
            let _ = this.update(cx, |p, cx| {
                p.recent = recent;
                p.recent_files = recent_files;
                p.recent_dirs = recent_dirs;
                cx.notify();
            });
        })
        .detach();
    }

    /// Looks for file servers on the local network (see `servers`).
    fn discover(&mut self, cx: &mut Context<Self>) {
        if self._discover.is_some() {
            return;
        }
        let work = cx.background_spawn(async move { rf_linux::network::discover() });
        self._discover = Some(cx.spawn(async move |this, cx| {
            let found = work.await;
            let _ = this.update(cx, |p, cx| {
                p._discover = None;
                if p.servers != found {
                    p.servers = found;
                    cx.notify();
                }
            });
        }));
    }

    /// Starts or stops KDE Connect device polling (`Settings::kde_connect`). Called by a
    /// main workspace (file pickers keep the section off).
    pub fn set_kde_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        if on == self.kde_enabled {
            return;
        }
        self.kde_enabled = on;
        self.kde_generation = self.kde_generation.wrapping_add(1);
        self._kde_task = None;
        if !on {
            let changed = !self.kde_devices.is_empty() || self.kde_status != KdeStatus::Off;
            self.kde_devices.clear();
            self.kde_status = KdeStatus::Off;
            if changed {
                cx.notify();
            }
            return;
        }
        self.kde_devices.clear();
        self.kde_status = KdeStatus::Loading;
        cx.notify();
        self.start_kde_poll(cx);
    }

    /// Starts the device polling loop (one list call, then a 5 s wait, repeated). The task is
    /// dropped when the setting is turned off or [`refresh_kde`] restarts it.
    fn start_kde_poll(&mut self, cx: &mut Context<Self>) {
        let generation = self.kde_generation;
        self._kde_task = Some(cx.spawn(async move |this, cx| loop {
            let work = cx.background_spawn(async { rf_linux::kdeconnect::list_devices() });
            let result = work.await;
            let alive = this
                .update(cx, |p, cx| {
                    if !p.kde_enabled || p.kde_generation != generation {
                        return false;
                    }
                    let (devices, status) = match result {
                        Ok(devices) => (devices, KdeStatus::Ready),
                        Err(e) if rf_linux::kdeconnect::is_unavailable(&e) => (Vec::new(), KdeStatus::Unavailable),
                        Err(e) => (Vec::new(), KdeStatus::Error(format!("{e:#}"))),
                    };
                    let changed = p.kde_devices != devices || p.kde_status != status;
                    p.kde_devices = devices;
                    p.kde_status = status;
                    if changed {
                        cx.notify();
                    }
                    true
                })
                .unwrap_or(false);
            if !alive {
                break;
            }
            cx.background_executor().timer(KDE_POLL_EVERY).await;
        }));
    }

    /// Polls the KDE Connect devices again right away (the section's Refresh action and after
    /// mounting/unmounting).
    pub fn refresh_kde(&mut self, cx: &mut Context<Self>) {
        if !self.kde_enabled {
            return;
        }
        self.kde_generation = self.kde_generation.wrapping_add(1);
        self._kde_task = None;
        if self.kde_status != KdeStatus::Ready && self.kde_status != KdeStatus::Loading {
            self.kde_status = KdeStatus::Loading;
            cx.notify();
        }
        self.start_kde_poll(cx);
    }

    /// Checks whether the network shares' servers answer (see `offline`).
    fn probe_offline(&mut self, cx: &mut Context<Self>) {
        let roots: Vec<PathBuf> = self.drives.iter().filter(|d| d.kind == DriveKind::Network).map(|d| d.root.clone()).collect();
        if roots.is_empty() {
            if !self.offline.is_empty() {
                self.offline.clear();
                cx.notify();
            }
            return;
        }
        let work = cx.background_spawn(async move { rf_linux::drives::offline_shares(&roots, std::time::Duration::from_millis(1500)) });
        self._probe = Some(cx.spawn(async move |this, cx| {
            let found: std::collections::HashMap<PathBuf, String> = work.await.into_iter().collect();
            let _ = this.update(cx, |p, cx| {
                if p.offline != found {
                    p.offline = found;
                    cx.notify();
                }
            });
        }));
    }
}

pub fn device_icon(d: &rf_linux::devices::Device) -> L {
    match d.kind {
        rf_linux::devices::DeviceKind::Phone => L::Smartphone,
        rf_linux::devices::DeviceKind::Camera => L::Camera,
        rf_linux::devices::DeviceKind::Apple => L::TabletSmartphone,
    }
}

/// The theme names a pinned folder is drawn with. A folder on disk answers for itself (its own
/// `.directory` entry, or the well-known folder it is); a place that is not one yet — a network
/// URL nobody has mounted — keeps the picture of its kind.
fn pin_theme(path: &Path, kind: &[&str]) -> Vec<String> {
    if path.is_dir() {
        return rf_linux::xdg_icons::directory_icon_names(path);
    }
    kind.iter().map(|n| (*n).to_string()).chain(["folder".to_string()]).collect()
}

/// The desktop's picture for a connected device.
pub fn device_theme(d: &rf_linux::devices::Device) -> &'static [&'static str] {
    match d.kind {
        rf_linux::devices::DeviceKind::Phone => &["phone", "computer"],
        rf_linux::devices::DeviceKind::Camera => &["camera-photo", "camera-video"],
        rf_linux::devices::DeviceKind::Apple => &["phone", "computer"],
    }
}

/// The desktop's picture for a drive: by what it is, and for one that is not mounted yet, by
/// how it connects.
pub fn drive_theme(d: &Drive) -> &'static [&'static str] {
    if locked(d) {
        return &["dialog-password", "drive-harddisk"];
    }
    match d.kind {
        DriveKind::Removable => &["drive-removable-media", "media-flash", "drive-harddisk"],
        DriveKind::Network => &["folder-remote", "network-workgroup", "drive-harddisk"],
        DriveKind::Optical => &["media-optical", "drive-optical", "drive-harddisk"],
        _ => &["drive-harddisk", "computer"],
    }
}

pub fn known_icon(k: KnownFolder) -> L {
    match k {
        KnownFolder::Desktop => L::Monitor,
        KnownFolder::Downloads => L::Download,
        KnownFolder::Documents => L::FileText,
        KnownFolder::Pictures => L::Image,
        KnownFolder::Music => L::Music,
        KnownFolder::Videos => L::Video,
        KnownFolder::Profile => L::House,
    }
}

/// Linux: a connected drive that isn't mounted yet (its `root` is the device; opening it
/// mounts it). Never on Windows.
pub fn unmounted(d: &Drive) -> bool {
    rf_linux::drives::is_unmounted(d)
}

/// A LUKS drive nobody has unlocked yet (opening it asks for the passphrase).
pub fn locked(d: &Drive) -> bool {
    unmounted(d) && d.fs == "crypto_LUKS"
}

pub fn drive_icon(d: &Drive) -> L {
    if locked(d) {
        return L::Lock;
    }
    match d.kind {
        DriveKind::Removable => L::Usb,
        DriveKind::Network => L::Network,
        DriveKind::Optical => L::Disc3,
        _ => L::HardDrive,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::linux_drive_name;
    use crate::settings::DriveNames::*;
    use rf_linux::Drive;

    fn drive(root: &str, source: &str, label: &str) -> Drive {
        Drive {
            root: root.into(),
            letter: '\0',
            label: label.into(),
            source: source.into(),
            kind: rf_linux::DriveKind::Fixed,
            total: 0,
            free: 0,
            fs: String::new(),
            image: None,
        }
    }

    #[test]
    fn linux_drive_names() {
        // the root's and unlabelled volumes' names are translated: keep the language still
        let _lock = crate::i18n::test_lock();
        let root = drive("/", "/dev/nvme0n1p2", "");
        let usb = drive("/run/media/me/KINGSTON", "/dev/sdb1", "KINGSTON");
        let smb = drive("/mnt/media", "//10.0.0.9/media", "");
        let nfs = drive("/mnt/nas", "nas:/export/photos/", "");
        let ssh = drive("/home/me/remote", "me@box:", "");
        let root_name = crate::t!("File System");
        let names = |s| [&root, &usb, &smb, &nfs, &ssh].map(|d| linux_drive_name(d, s));
        assert_eq!(names(Auto), [root_name, "KINGSTON", "media (10.0.0.9)", "photos (nas)", "box"]);
        assert_eq!(names(MountPoint), ["/", "/run/media/me/KINGSTON", "/mnt/media", "/mnt/nas", "/home/me/remote"]);
        assert_eq!(names(Folder), [root_name, "KINGSTON", "media", "nas", "remote"]);
        assert_eq!(names(Device), ["nvme0n1p2", "sdb1", "//10.0.0.9/media", "nas:/export/photos/", "me@box:"]);
        // connected, not mounted: named by its size until it has a label
        let mut part = drive("/dev/sda2", "/dev/sda2", "");
        part.total = 500_000_000_000;
        assert!(super::unmounted(&part));
        assert!(linux_drive_name(&part, Auto).ends_with(crate::t!("Volume")), "{}", linux_drive_name(&part, Auto));
        assert_eq!(linux_drive_name(&part, Device), "sda2");
        part.label = "Windows".into();
        assert_eq!(linux_drive_name(&part, Auto), "Windows");
        // a locked LUKS partition says so
        let mut luks = drive("/dev/sdc1", "/dev/sdc1", "");
        luks.fs = "crypto_LUKS".into();
        assert!(super::locked(&luks));
        assert!(linux_drive_name(&luks, Auto).ends_with(crate::t!("Encrypted volume")));
        assert!(!super::locked(&usb));
    }

    const XBEL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0" xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks"
      xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
  <bookmark href="file:///home/me/Documents/report.pdf" added="2026-11-01T09:00:00Z" modified="2026-11-10T12:00:00.123456Z" visited="2026-11-10T12:00:00Z">
    <info><metadata owner="http://freedesktop.org"><mime:mime-type type="application/pdf"/>
      <bookmark:applications><bookmark:application name="Evince" exec="&apos;evince %u&apos;" modified="2026-11-10T12:00:00Z" count="3"/></bookmark:applications>
    </metadata></info>
  </bookmark>
  <bookmark href="https://example.com/page" added="2026-11-11T08:00:00Z" modified="2026-11-11T08:00:00Z"/>
  <bookmark modified='2026-11-11T07:00:00Z' href='file:///home/me/My%20Files/caf%C3%A9%20%26%20bar.txt'/>
  <bookmark href="file:///home/me/Pictures" modified="2026-11-09T10:00:00Z"/>
  <bookmark href="file:///home/me/gone.txt" modified="2026-11-11T09:00:00Z"/>
  <bookmark href="file:///home/me/Documents/report%2Epdf" modified="2026-11-02T10:00:00Z"/>
  <bookmark href="file:///home/me/old.txt" modified="2025-01-01T00:00:00Z"/>
</xbel>"#;

    fn exists(p: &std::path::Path) -> Option<bool> {
        let p = p.to_str().unwrap();
        (!p.ends_with("gone.txt")).then(|| p.ends_with("Pictures"))
    }

    #[test]
    fn recent_from_xbel() {
        let r = super::recent_from_xbel(XBEL, 10, exists);
        let targets: Vec<_> = r.iter().map(|r| r.target.to_str().unwrap()).collect();
        // newest first; web pages, missing files and the repeated report are left out
        assert_eq!(
            targets,
            ["/home/me/My Files/café & bar.txt", "/home/me/Documents/report.pdf", "/home/me/Pictures", "/home/me/old.txt"]
        );
        assert_eq!(r[0].name, "café & bar.txt");
        assert_eq!(r[1].used_ms, 1_794_312_000_123);
        assert!(r[2].is_dir && !r[1].is_dir);
        // the limit counts only the files shown
        let two = super::recent_from_xbel(XBEL, 2, exists);
        assert_eq!(two.len(), 2);
        assert_eq!(two[1].target, r[1].target);
        assert!(super::recent_from_xbel(XBEL, 0, exists).is_empty());
    }

    #[test]
    fn recent_from_bad_xbel() {
        for xml in ["", "not xml", "<xbel><bookmark", "<bookmark href=\"file:///a", "<bookmark href=>", "<bookmark:application href=\"file:///a\"/>"] {
            assert!(super::recent_from_xbel(xml, 10, |_| Some(false)).is_empty(), "{xml}");
        }
        // no usable time: still listed, oldest
        let r = super::recent_from_xbel(r#"<bookmark href="file:///a"/><bookmark href="file:///b" modified="2026-01-01T00:00:00Z"/>"#, 10, |_| Some(false));
        assert_eq!(r.iter().map(|r| r.used_ms == 0).collect::<Vec<_>>(), [false, true]);
    }

    #[test]
    fn net_url_names() {
        assert_eq!(super::net_url_name("smb://tim@192.168.1.62/tim"), "tim");
        assert_eq!(super::net_url_name("smb://nas/media/"), "media");
        assert_eq!(super::net_url_name("smb://nas"), "nas");
        assert_eq!(super::net_url_name("smb://host/homes/tim/Clonezilla"), "Clonezilla");
        assert!(super::same_net_url("smb://nas/media", "smb://nas/media/"));
        assert!(!super::same_net_url("smb://nas/media", "smb://nas/photos"));
    }
}
