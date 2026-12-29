//! The Trash, per the freedesktop.org Trash specification (what GNOME, KDE, Xfce and
//! `gio trash` use), so items trashed here show up in other file managers and back.
//!
//! * Files on the home file system go to `$XDG_DATA_HOME/Trash` (`~/.local/share/Trash`).
//! * Files on another file system go to that file system's own trash: `$topdir/.Trash/$uid`
//!   when an admin set up a shared `.Trash` (sticky, not a link), else `$topdir/.Trash-$uid`.
//!   A mount's top that takes no trash of its own — a FUSE mount's synthetic root (kio-fuse,
//!   gvfs) takes nothing at all — gets the trash at the highest folder under it that will
//!   hold one, remembered so the Trash view finds it again.
//!   Nothing is ever copied across file systems.
//! * Each item is `files/NAME` plus `info/NAME.trashinfo` (original path, deletion time).
//!
//! Blocking (disk): call off the UI thread.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// One item in the Trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleItem {
    /// Original file name.
    pub name: String,
    /// Folder the item was deleted from.
    pub original_location: String,
    /// Deletion time, Unix milliseconds (UTC); 0 when unknown.
    pub deleted_ms: i64,
    pub size: u64,
    /// The item inside the trash (`…/Trash/files/NAME`); also the key used by [`restore`].
    pub parsing_path: String,
    pub is_dir: bool,
}

/// A trash folder, and the folder its relative `Path=` entries start from.
struct TrashDir {
    root: PathBuf,
    /// `None` for the home trash (absolute paths); the mount point for a per-disk trash.
    topdir: Option<PathBuf>,
}

impl TrashDir {
    fn files(&self) -> PathBuf {
        self.root.join("files")
    }
    fn info(&self) -> PathBuf {
        self.root.join("info")
    }
}

fn uid() -> u32 {
    // SAFETY: no arguments, always succeeds
    unsafe { libc::getuid() }
}

fn home_trash() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("Trash"))
}

/// Creates `dir` (and parents) with owner-only access when missing.
fn ensure_dir(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

fn ensure(t: &TrashDir) -> std::io::Result<()> {
    ensure_dir(&t.files())?;
    ensure_dir(&t.info())
}

/// Where the trash folders made away from a mount's top are remembered (one folder per
/// line), so [`all_trash_dirs`] finds them again. Set once at startup; without it they are
/// simply unknown to the Trash view.
static STATE_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// The folder the remembered trash folders are kept in (see [`set_state_dir`]).
pub fn set_state_dir(dir: PathBuf) {
    *STATE_DIR.lock().unwrap() = Some(dir);
}

fn state_file() -> Option<PathBuf> {
    STATE_DIR.lock().unwrap().as_ref().map(|d| d.join("trash-dirs"))
}

/// The remembered trash folders, in the order they were made.
fn remembered() -> Vec<PathBuf> {
    let Some(f) = state_file() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(f) else { return Vec::new() };
    let mut out = Vec::new();
    for line in text.lines() {
        let p = PathBuf::from(line.trim());
        if !line.trim().is_empty() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Remembers a trash folder made away from a mount's top (idempotent).
fn remember(root: &Path) {
    let Some(f) = state_file() else { return };
    if remembered().contains(&root.to_path_buf()) {
        return;
    }
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
        let _ = writeln!(f, "{}", root.display());
    }
}

/// Device of `p`, or of its nearest existing ancestor when `p` doesn't exist yet.
fn nearest_dev(p: &Path) -> std::io::Result<u64> {
    let mut last = None;
    for a in p.ancestors() {
        match std::fs::metadata(a) {
            Ok(m) => return Ok(m.dev()),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound)))
}

/// The trash folder for `path`: the home trash when they share a file system, else the trash
/// at the top of `path`'s own mount.
fn trash_for(path: &Path) -> Result<TrashDir> {
    let home = home_trash().context("no home folder")?;
    // the home trash's file system; on a new account the trash (even ~/.local/share) may not
    // exist yet: it will be created on the file system of its nearest existing folder
    let home_dev = nearest_dev(&home)?;
    // ~/Downloads can be a symlink to another drive (/data/Downloads): what decides the
    // trash is the real place, not the link — the link's own path would match the wrong
    // mount (/home) and aim at a trash nobody can write
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let item_dev = std::fs::symlink_metadata(&real)?.dev();
    if item_dev == home_dev {
        return Ok(TrashDir { root: home, topdir: None });
    }
    let (top, _, _) = crate::drives::mount_of(&real).context("no mount found for the item")?;
    let uid = uid();
    // an admin-made shared .Trash: a real folder with the sticky bit
    let shared = top.join(".Trash");
    if let Ok(m) = std::fs::symlink_metadata(&shared) {
        if m.is_dir() && m.permissions().mode() & 0o1000 != 0 {
            let t = TrashDir { root: shared.join(uid.to_string()), topdir: Some(top.clone()) };
            if ensure(&t).is_ok() {
                return Ok(t);
            }
        }
    }
    let t = TrashDir { root: top.join(format!(".Trash-{uid}")), topdir: Some(top.clone()) };
    match ensure(&t) {
        Ok(()) => Ok(t),
        // the mount's top takes no trash of its own — a FUSE mount's synthetic root (kio-fuse,
        // gvfs) takes nothing at all. The trash goes to the highest folder under the mount
        // that will hold one, and is remembered so the Trash view finds it again.
        Err(top_err) => match highest_trash(&real, &top, uid) {
            Some(t) => {
                remember(&t.root);
                Ok(t)
            }
            None => Err(anyhow::Error::new(top_err).context(format!("no trash on this drive ({})", t.root.display()))),
        },
    }
}

/// The trash folder a mount's top could not hold: the highest folder under it that will take a
/// `.Trash-<uid>`. The trash has to live on the item's own file system — a rename across file
/// systems is refused — and a FUSE mount's synthetic root (kio-fuse, gvfs) takes no folder at
/// all, so every folder between the item and the top is tried. The ones made below the winner
/// are emptied again.
fn highest_trash(item: &Path, top: &Path, uid: u32) -> Option<TrashDir> {
    let name = format!(".Trash-{uid}");
    let mut made: Vec<PathBuf> = Vec::new();
    let mut best: Option<TrashDir> = None;
    for a in item.ancestors() {
        if a == top {
            break;
        }
        if !a.is_dir() {
            continue; // the item itself, when it is a file
        }
        let t = TrashDir { root: a.join(&name), topdir: Some(a.to_path_buf()) };
        if ensure(&t).is_ok() {
            made.push(t.root.clone());
            // the walk goes up: the last one to hold a trash is the highest
            best = Some(t);
        }
    }
    if let Some(w) = best.as_ref() {
        for root in made.iter().filter(|r| **r != w.root) {
            let _ = std::fs::remove_dir(root.join("info"));
            let _ = std::fs::remove_dir(root.join("files"));
            let _ = std::fs::remove_dir(root);
        }
    }
    best
}

/// Every trash folder that exists: home, then one per mounted file system.
fn all_trash_dirs() -> Vec<TrashDir> {
    let mut out = Vec::new();
    if let Some(h) = home_trash() {
        out.push(TrashDir { root: h, topdir: None });
    }
    let uid = uid();
    let mut seen = std::collections::HashSet::new();
    let mounts = crate::drives::mounts();
    for d in crate::drives::list_drives() {
        // an fstab share not mounted yet has no trash to show: looking would mount it (and
        // wait out the timeout when its server is away)
        if !seen.insert(d.root.clone()) || !crate::drives::really_mounted(&d.root, &mounts) {
            continue;
        }
        for root in [d.root.join(".Trash").join(uid.to_string()), d.root.join(format!(".Trash-{uid}"))] {
            if root.join("info").is_dir() {
                out.push(TrashDir { root, topdir: Some(d.root.clone()) });
            }
        }
    }
    // trash folders made away from a mount's top (see trash_for): remembered where the first
    // trash there was made, used while their mount is live
    for root in remembered() {
        let live = crate::drives::mount_of(&root).is_some_and(|(m, ..)| crate::drives::really_mounted(&m, &mounts));
        if seen.insert(root.clone()) && live && root.join("info").is_dir() {
            let topdir = root.parent().map(Path::to_path_buf);
            out.push(TrashDir { root, topdir });
        }
    }
    out
}

/// Percent-encodes a path for `Path=` (RFC 2396 escaping, `/` kept).
fn encode(p: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    rf_core::uri::encode(p.as_os_str().as_bytes(), b"/-_.~!*'()")
}

fn decode(s: &str) -> PathBuf {
    rf_core::uri::decode_path(s)
}

/// Reads a `.trashinfo`: (original path, deletion time in Unix ms).
fn read_info(file: &Path, t: &TrashDir) -> Option<(PathBuf, i64)> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut path = None;
    let mut when = 0;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("Path=") {
            let p = decode(v.trim());
            path = Some(match (&t.topdir, p.is_absolute()) {
                (Some(top), false) => top.join(p),
                _ => p,
            });
        } else if let Some(v) = line.strip_prefix("DeletionDate=") {
            use chrono::TimeZone;
            when = chrono::NaiveDateTime::parse_from_str(v.trim(), "%Y-%m-%dT%H:%M:%S")
                .ok()
                .and_then(|n| chrono::Local.from_local_datetime(&n).earliest())
                .map_or(0, |d| d.timestamp_millis());
        }
    }
    path.map(|p| (p, when))
}

/// Moves `path` to the Trash and returns where it is now (`…/Trash/files/NAME`).
pub fn trash(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let name = path.file_name().context("can't trash a root")?.to_string_lossy().into_owned();
    let t = trash_for(&path)?;
    ensure(&t)?;
    let recorded = match &t.topdir {
        Some(top) => path.strip_prefix(top).map(Path::to_path_buf).unwrap_or_else(|_| path.clone()),
        None => path.clone(),
    };
    let body = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        encode(&recorded),
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
    );
    // NAME, NAME.2, NAME.3…: the info file is created exclusively, so two trashers can't
    // pick the same one
    for n in 1u32.. {
        let stem = trash_name(&name, n);
        let info = t.info().join(format!("{stem}.trashinfo"));
        let dest = t.files().join(&stem);
        if std::fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        let mut f = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        f.write_all(body.as_bytes())?;
        drop(f);
        return match std::fs::rename(&path, &dest) {
            Ok(()) => Ok(dest),
            Err(e) => {
                let _ = std::fs::remove_file(&info);
                Err(e).with_context(|| format!("{}", path.display()))
            }
        };
    }
    unreachable!()
}

/// The name an item gets in `files/`: NAME, NAME.2, NAME.3… with room left for the
/// `.trashinfo` its record is called by. A name takes 255 bytes at most, and one near that is
/// made shorter in the trash (the record holds the whole path, so it comes back under its own
/// name). The extension stays, so the kind of file still shows.
fn trash_name(name: &str, n: u32) -> String {
    const ROOM: usize = 255 - ".trashinfo".len();
    let num = if n == 1 { String::new() } else { format!(".{n}") };
    if name.len() + num.len() <= ROOM {
        return format!("{name}{num}");
    }
    // (an "extension" that is most of the name is none)
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i < 32 => name.split_at(i),
        _ => (name, ""),
    };
    let mut cut = stem.len().min(ROOM.saturating_sub(num.len() + ext.len()));
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{num}{ext}", &stem[..cut])
}

/// Size of a trashed item, symlinks not followed.
fn size_of(p: &Path) -> u64 {
    let Ok(m) = std::fs::symlink_metadata(p) else { return 0 };
    if !m.is_dir() {
        return m.len();
    }
    let mut total = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => total += m.len(),
                Err(_) => {}
            }
        }
    }
    total
}

/// Everything in every trash, newest first.
pub fn list() -> anyhow::Result<Vec<RecycleItem>> {
    let mut out = Vec::new();
    for t in all_trash_dirs() {
        let Ok(rd) = std::fs::read_dir(t.info()) else { continue };
        for e in rd.flatten() {
            let info = e.path();
            let Some(stem) = info.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".trashinfo")) else {
                continue;
            };
            let item = t.files().join(stem);
            let Ok(m) = std::fs::symlink_metadata(&item) else { continue };
            let Some((orig, deleted_ms)) = read_info(&info, &t) else { continue };
            out.push(RecycleItem {
                name: orig.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| stem.to_string()),
                original_location: orig.parent().map(|p| p.display().to_string()).unwrap_or_default(),
                deleted_ms,
                size: size_of(&item),
                parsing_path: item.to_string_lossy().into_owned(),
                is_dir: m.is_dir(),
            });
        }
    }
    out.sort_by_key(|i| std::cmp::Reverse(i.deleted_ms));
    Ok(out)
}

/// Puts `items` back where they came from. An item whose original name is taken again stays
/// in the Trash and is reported; errors if none could be restored.
pub fn restore(items: &[RecycleItem]) -> anyhow::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let dirs = all_trash_dirs();
    let mut restored = 0;
    let mut taken = Vec::new();
    for it in items {
        let item = PathBuf::from(&it.parsing_path);
        let Some(t) = dirs.iter().find(|t| item.parent() == Some(t.files().as_path())) else { continue };
        let Some(stem) = item.file_name() else { continue };
        let info = t.info().join(format!("{}.trashinfo", stem.to_string_lossy()));
        let Some((orig, _)) = read_info(&info, t) else { continue };
        if std::fs::symlink_metadata(&orig).is_ok() {
            taken.push(orig);
            continue;
        }
        if let Some(parent) = orig.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        crate::fileops::rename_no_replace(&item, &orig).with_context(|| orig.display().to_string())?;
        let _ = std::fs::remove_file(&info);
        restored += 1;
    }
    if !taken.is_empty() {
        let names: Vec<String> = taken.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
        anyhow::bail!("An item with this name already exists: {}", names.join(", "));
    }
    anyhow::ensure!(restored > 0, "Items were not found in the Trash");
    Ok(())
}

/// Removes something from a trash for good (symlinks as links).
fn remove(p: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => remove_folder(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) => Err(e),
    }
}

/// Deletes a folder of the trash for good. Nothing can be taken out of a read-only folder (Go
/// keeps its downloaded modules in such ones), so where that stops it, the folders in it are
/// made writable and it is tried once more.
fn remove_folder(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            make_writable(path);
            std::fs::remove_dir_all(path)
        }
        done => done,
    }
}

/// Lets the owner write to `dir` and the folders in it, never through a link. What can't be
/// changed is left; the delete says so.
fn make_writable(dir: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(dir) else { return };
    if !meta.is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        make_writable(&entry.path());
    }
}

/// Empties every trash. `confirm` is for the Windows build (its shell can ask); the app asks
/// before calling this.
pub fn empty(confirm: bool) -> anyhow::Result<()> {
    let _ = confirm;
    let mut failed = 0;
    for t in all_trash_dirs() {
        for dir in [t.files(), t.info()] {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if remove(&e.path()).is_err() {
                    failed += 1;
                }
            }
        }
        // the size cache some file managers keep
        let _ = std::fs::remove_file(t.root.join("directorysizes"));
    }
    anyhow::ensure!(failed == 0, "{failed} items could not be removed from the Trash");
    Ok(())
}

/// `(item_count, total_bytes)` across all trashes.
pub fn info() -> anyhow::Result<(u64, u64)> {
    let items = list()?;
    Ok((items.len() as u64, items.iter().map(|i| i.size).sum()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_trash_folders_use_their_nearest_parent() {
        // a fresh account: ~/.local/share/Trash and even ~/.local/share don't exist yet
        let tmp = std::env::temp_dir();
        let missing = tmp.join(format!("rf-no-such-{}", std::process::id())).join("share/Trash");
        assert_eq!(nearest_dev(&missing).unwrap(), std::fs::metadata(&tmp).unwrap().dev());
    }

    #[test]
    fn very_long_names_leave_room_for_their_record() {
        let long = "n".repeat(255);
        assert_eq!(trash_name("a.txt", 1), "a.txt");
        assert_eq!(trash_name("a.txt", 3), "a.txt.3");
        assert_eq!(trash_name(&long, 1).len(), 245);
        assert_eq!(trash_name(&long, 2), "n".repeat(243) + ".2");
        let turkish = "ğ".repeat(125) + ".txt";
        let t = trash_name(&turkish, 2);
        assert!(t.len() <= 245 && t.starts_with("ğğ") && t.ends_with("ğ.2.txt"), "{t}");
    }

    /// A read-only folder (Go's module cache) is removed for good, and a link out of it is
    /// not followed.
    #[test]
    fn read_only_folders_are_removed_and_links_out_are_not_followed() {
        let d = std::env::temp_dir().join(format!("rf-trash-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mode = |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), b"keep").unwrap();
        mode(&outside, 0o555);
        let module = d.join("pkg/mod/lib@v1");
        std::fs::create_dir_all(module.join("sub")).unwrap();
        std::fs::write(module.join("sub/a.go"), b"package a").unwrap();
        std::os::unix::fs::symlink(&outside, module.join("link")).unwrap();
        mode(&module.join("sub"), 0o555);
        mode(&module, 0o555);
        remove(&d.join("pkg")).unwrap();
        assert!(!d.join("pkg").exists());
        assert_eq!(std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o555);
        assert!(outside.join("keep.txt").exists());
        mode(&outside, 0o755);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A file whose name is near the longest goes to the trash, shows its own name and comes
    /// back under it.
    #[test]
    fn a_file_with_a_very_long_name_goes_to_the_trash_and_back() {
        let Some(home) = dirs::home_dir() else { return };
        let dir = home.join(format!(".cache/rf-trash-long-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("ğ".repeat(125) + ".txt");
        std::fs::write(&f, b"long").unwrap();
        let in_trash = trash(&f).unwrap();
        let found: Vec<RecycleItem> = list().unwrap().into_iter().filter(|i| i.parsing_path == in_trash.to_string_lossy()).collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "ğ".repeat(125) + ".txt");
        restore(&found).unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"long");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn info_files_round_trip() {
        let p = Path::new("/home/me/Belgeler/rapor %1 ü.txt");
        assert_eq!(decode(&encode(p)), p);
        assert_eq!(encode(Path::new("/a b")), "/a%20b");
    }

    /// A mount whose top takes nothing (a FUSE mount's synthetic root — kio-fuse, gvfs): the
    /// trash goes to the highest folder under it that will hold one, and the folders made
    /// below that winner are emptied again. The winner is remembered for the Trash view.
    #[test]
    fn trash_walks_up_a_mount_topping_out() {
        let base = std::env::temp_dir().join(format!("rf-trash-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let top = base.join("top");
        let item = top.join("item");
        let sub = item.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("x.txt"), b"x").unwrap();
        // the top refuses any new folder; item and sub take one
        std::fs::set_permissions(&top, std::fs::Permissions::from_mode(0o555)).unwrap();

        let t = highest_trash(&sub.join("x.txt"), &top, uid()).expect("a folder under the top takes one");
        let want = item.join(format!(".Trash-{}", uid()));
        assert_eq!(t.root, want, "the highest one wins");
        assert_eq!(t.topdir, Some(item.clone()));
        assert!(!sub.join(format!(".Trash-{}", uid())).exists(), "the one made below is emptied again");

        // remembered: the state file lists it once, and the Trash view picks it up again
        set_state_dir(base.join("state"));
        remember(&want);
        remember(&want);
        assert_eq!(remembered(), vec![want.clone()]);
        std::fs::create_dir_all(want.join("info")).unwrap();
        assert!(all_trash_dirs().iter().any(|d| d.root == want));

        std::fs::set_permissions(&top, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Trashes a real file in the home trash and restores it. Uses the user's own trash (that
    /// is the point), with a unique name it cleans up.
    #[test]
    fn trash_list_restore() {
        let Some(home) = dirs::home_dir() else { return };
        // on the home file system, so the home trash is used
        let dir = home.join(format!(".cache/rf-trash-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("çöpe gidecek.txt");
        std::fs::write(&f, b"geri gel").unwrap();
        let in_trash = trash(&f).unwrap();
        assert!(!f.exists() && in_trash.exists());
        let found: Vec<RecycleItem> = list().unwrap().into_iter().filter(|i| i.parsing_path == in_trash.to_string_lossy()).collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "çöpe gidecek.txt");
        assert_eq!(found[0].original_location, dir.display().to_string());
        assert_eq!(found[0].size, 8);
        assert!(found[0].deleted_ms > 0);
        // a new file with the same name blocks the restore; removing it lets it through
        std::fs::write(&f, b"yeni").unwrap();
        assert!(restore(&found).is_err());
        std::fs::remove_file(&f).unwrap();
        restore(&found).unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"geri gel");
        assert!(!in_trash.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

