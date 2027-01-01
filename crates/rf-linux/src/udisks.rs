//! Mounting, unmounting and ejecting drives through UDisks2 (the system service desktops use
//! for this: no root needed for removable media; internal disks may ask for a password through
//! the desktop's polkit agent).
//!
//! Everything here blocks on the system bus (an unmount flushes caches and can take seconds):
//! call off the UI thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const DEST: &str = "org.freedesktop.UDisks2";
const BLOCK: &str = "org.freedesktop.UDisks2.Block";
const FS: &str = "org.freedesktop.UDisks2.Filesystem";
const DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const ENCRYPTED: &str = "org.freedesktop.UDisks2.Encrypted";
const LOOP: &str = "org.freedesktop.UDisks2.Loop";
const PARTITION: &str = "org.freedesktop.UDisks2.Partition";

/// A file system UDisks knows about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// `/dev/sdb1`
    pub device: PathBuf,
    pub label: String,
    /// `vfat`, `ntfs`, `ext4`…
    pub fs: String,
    pub size: u64,
    pub mount_points: Vec<PathBuf>,
    /// On a USB stick, SD card or disc (the drive says it can be removed).
    pub removable: bool,
    pub optical: bool,
    /// UDisks' advice: hide it (recovery and reserved partitions, swap…).
    pub ignore: bool,
    object: OwnedObjectPath,
    drive: Option<OwnedObjectPath>,
    /// The locked LUKS device this one is the unlocked view of.
    crypto_backing: Option<OwnedObjectPath>,
    /// A loop device (a disk image): the volume itself, its partition or its cleartext view.
    pub loop_dev: bool,
    /// The loop device object (`…/block_devices/loop0`) this volume lives on, if any. It sits on
    /// the parent device even when this volume is one of its partitions.
    loop_object: Option<OwnedObjectPath>,
    /// The image file the loop device was set up from (a disk image).
    pub backing_file: Option<PathBuf>,
    /// A LUKS volume nobody has unlocked yet: mounting it needs its passphrase
    /// ([`unlock_and_mount`]). `fs` is `crypto_LUKS`.
    pub locked: bool,
}

/// [`mount`] of a locked LUKS volume: ask for the passphrase, then [`unlock_and_mount`].
#[derive(Debug)]
pub struct NeedsPassphrase;

impl std::fmt::Display for NeedsPassphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This drive is encrypted. Enter its passphrase to open it.")
    }
}

impl std::error::Error for NeedsPassphrase {}

/// [`unlock_and_mount`] with the wrong passphrase.
#[derive(Debug)]
pub struct WrongPassphrase;

impl std::fmt::Display for WrongPassphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wrong passphrase.")
    }
}

impl std::error::Error for WrongPassphrase {}

fn conn() -> anyhow::Result<Connection> {
    static C: std::sync::Mutex<Option<Connection>> = std::sync::Mutex::new(None);
    let mut c = C.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = &*c {
        return Ok(c.clone());
    }
    let new = Connection::system().context("system bus")?;
    *c = Some(new.clone());
    Ok(new)
}

type Props = HashMap<String, OwnedValue>;

fn prop<'a>(p: &'a Props, k: &str) -> Option<&'a Value<'a>> {
    p.get(k).map(|v| &**v)
}

fn s(p: &Props, k: &str) -> String {
    match prop(p, k) {
        Some(Value::Str(v)) => v.to_string(),
        _ => String::new(),
    }
}

fn b(p: &Props, k: &str) -> bool {
    matches!(prop(p, k), Some(Value::Bool(true)))
}

fn u(p: &Props, k: &str) -> u64 {
    match prop(p, k) {
        Some(Value::U64(v)) => *v,
        _ => 0,
    }
}

fn obj(p: &Props, k: &str) -> Option<OwnedObjectPath> {
    match prop(p, k) {
        Some(Value::ObjectPath(o)) if o.as_str() != "/" => Some(o.clone().into()),
        _ => None,
    }
}

/// A NUL-terminated byte string (`ay`), as UDisks sends paths.
fn bytes_path(v: &Value) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let Value::Array(a) = v else { return None };
    let mut out: Vec<u8> = a.iter().filter_map(|x| if let Value::U8(c) = x { Some(*c) } else { None }).collect();
    while out.last() == Some(&0) {
        out.pop();
    }
    (!out.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(out)))
}

fn mount_points(p: &Props) -> Vec<PathBuf> {
    match prop(p, "MountPoints") {
        Some(Value::Array(a)) => a.iter().filter_map(bytes_path).collect(),
        _ => Vec::new(),
    }
}

/// Every file system on the machine (mounted or not), as UDisks sees them.
pub fn volumes() -> anyhow::Result<Vec<Volume>> {
    let c = conn()?;
    let om = zbus::blocking::fdo::ObjectManagerProxy::builder(&c)
        .destination(DEST)?
        .path("/org/freedesktop/UDisks2")?
        .build()?;
    let objects = om.get_managed_objects().context("UDisks2")?;
    let iface = |o: &OwnedObjectPath, i: &str| -> Option<&Props> {
        objects.get(o)?.iter().find(|(n, _)| n.as_str() == i).map(|(_, p)| p)
    };
    // loop devices (disk images): object → (block device, backing image)
    let mut loops: HashMap<OwnedObjectPath, (PathBuf, PathBuf)> = HashMap::new();
    for (path, ifaces) in &objects {
        let get = |i: &str| ifaces.iter().find(|(n, _)| n.as_str() == i).map(|(_, p)| p);
        let (Some(block), Some(lp)) = (get(BLOCK), get(LOOP)) else { continue };
        let Some(device) = prop(block, "Device").and_then(bytes_path) else { continue };
        let backing = prop(lp, "BackingFile").and_then(bytes_path).unwrap_or_default();
        loops.insert(path.clone(), (device, backing));
    }
    let mut out = Vec::new();
    for (path, ifaces) in &objects {
        let get = |i: &str| ifaces.iter().find(|(n, _)| n.as_str() == i).map(|(_, p)| p);
        // the loop device behind a volume: itself, its partition's table, its backing device,
        // or the loop whose device name it extends (a partition of a loop device)
        let loop_object_for = |device: &Path, backing: Option<&OwnedObjectPath>| -> Option<OwnedObjectPath> {
            if get(LOOP).is_some() {
                return Some(path.clone());
            }
            if let Some(t) = get(PARTITION).and_then(|p| obj(p, "Table"))
                && loops.contains_key(&t)
            {
                return Some(t);
            }
            if let Some(b) = backing.filter(|b| loops.contains_key(*b)) {
                return Some(b.clone());
            }
            loops.iter().find(|(_, (dev, _))| on_loop_device(dev, device)).map(|(o, _)| o.clone())
        };
        let backing_file_of = |lo: &Option<OwnedObjectPath>| {
            lo.as_ref().and_then(|o| loops.get(o)).map(|(_, b)| b.clone()).filter(|b| !b.as_os_str().is_empty())
        };
        // a locked LUKS volume: no file system to see until it's unlocked (an unlocked one
        // shows as its cleartext device, below)
        if let (Some(block), Some(enc), None) = (get(BLOCK), get(ENCRYPTED), get(FS)) {
            if obj(enc, "CleartextDevice").is_none_or(|c| c.as_str() == "/") {
                let drive = obj(block, "Drive");
                let drive_props = drive.as_ref().and_then(|d| iface(d, DRIVE));
                let device = prop(block, "PreferredDevice").and_then(bytes_path).or_else(|| prop(block, "Device").and_then(bytes_path)).unwrap_or_default();
                let loop_object = loop_object_for(&device, None);
                let backing_file = backing_file_of(&loop_object);
                let loop_dev = loop_object.is_some();
                out.push(Volume {
                    device,
                    label: s(block, "IdLabel"),
                    fs: s(block, "IdType"),
                    size: u(block, "Size"),
                    mount_points: Vec::new(),
                    removable: drive_props.is_some_and(|d| b(d, "Removable") || b(d, "MediaRemovable") || b(d, "Ejectable")),
                    optical: false,
                    ignore: b(block, "HintIgnore"),
                    object: path.clone(),
                    drive,
                    crypto_backing: None,
                    loop_dev,
                    loop_object,
                    backing_file,
                    locked: true,
                });
            }
            continue;
        }
        let (Some(block), Some(fs)) = (get(BLOCK), get(FS)) else { continue };
        let backing = obj(block, "CryptoBackingDevice");
        // an unlocked LUKS volume's drive is its locked backing device's
        let drive = obj(block, "Drive").or_else(|| obj(iface(backing.as_ref()?, BLOCK)?, "Drive"));
        let drive_props = drive.as_ref().and_then(|d| iface(d, DRIVE));
        let removable = drive_props.is_some_and(|d| b(d, "Removable") || b(d, "MediaRemovable") || b(d, "Ejectable"));
        let optical = drive_props.is_some_and(|d| b(d, "Optical") || s(d, "Media").starts_with("optical"));
        let device = match prop(block, "PreferredDevice").and_then(bytes_path) {
            Some(p) if !p.starts_with("/dev/mapper") || backing.is_none() => p,
            _ => prop(block, "Device").and_then(bytes_path).unwrap_or_default(),
        };
        let mut label = s(block, "IdLabel");
        if label.is_empty() {
            label = s(block, "HintName");
        }
        // an unlocked LUKS disk image: the image is its backing device's loop
        let loop_object = loop_object_for(&device, backing.as_ref());
        let backing_file = backing_file_of(&loop_object);
        let loop_dev = loop_object.is_some();
        out.push(Volume {
            device,
            label,
            fs: s(block, "IdType"),
            size: u(block, "Size"),
            mount_points: mount_points(fs),
            removable,
            optical,
            ignore: b(block, "HintIgnore") || s(block, "IdUsage") != "filesystem",
            object: path.clone(),
            drive,
            crypto_backing: backing,
            loop_dev,
            loop_object,
            backing_file,
            locked: false,
        });
    }
    out.sort_by(|a, b| a.device.cmp(&b.device));
    Ok(out)
}

/// Whether `device` is the loop device itself or a partition of it (`/dev/loop0`, `/dev/loop0p1`).
fn on_loop_device(loop_dev: &Path, device: &Path) -> bool {
    let (Some(l), Some(d)) = (loop_dev.to_str(), device.to_str()) else { return false };
    d == l
        || d.strip_prefix(l)
            .and_then(|rest| rest.strip_prefix('p'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// File systems worth offering to mount: not mounted, not hidden by UDisks. Empty when UDisks
/// isn't running.
pub fn unmounted() -> Vec<Volume> {
    volumes().map(|v| v.into_iter().filter(|v| !v.ignore && v.mount_points.is_empty()).collect()).unwrap_or_default()
}

fn no_options() -> HashMap<&'static str, Value<'static>> {
    HashMap::new()
}

fn proxy<'a>(c: &'a Connection, path: &'a OwnedObjectPath, iface: &'a str) -> anyhow::Result<Proxy<'a>> {
    Ok(Proxy::new(c, DEST, path.as_str(), iface)?)
}

/// UDisks' error as a sentence for the user.
fn explain(e: zbus::Error, what: &Path) -> anyhow::Error {
    if let zbus::Error::MethodError(name, msg, _) = &e {
        let msg = msg.clone().unwrap_or_default();
        return match name.as_str() {
            "org.freedesktop.UDisks2.Error.DeviceBusy" => {
                let users = users_of(what);
                if users.is_empty() {
                    anyhow!("A program is still using {}.", what.display())
                } else {
                    anyhow!("{} is still in use by: {}.", what.display(), users.join(", "))
                }
            }
            "org.freedesktop.UDisks2.Error.NotAuthorizedCanObtain" | "org.freedesktop.UDisks2.Error.NotAuthorized" => {
                anyhow!("Your system asks for an administrator password for this drive, and no password prompt (polkit agent) is running.")
            }
            "org.freedesktop.UDisks2.Error.NotAuthorizedDismissed" => anyhow!("Cancelled."),
            _ if !msg.is_empty() => anyhow!("{msg}"),
            _ => anyhow!("{name}"),
        };
    }
    anyhow!(e)
}

/// Mounts `device` (`/dev/sdb1`) and returns where (usually `/run/media/<user>/<label>`).
/// Already mounted: its mount point.
pub fn mount(device: &Path) -> anyhow::Result<PathBuf> {
    let all = volumes()?;
    let canon = std::fs::canonicalize(device).unwrap_or_else(|_| device.to_path_buf());
    let v = all
        .iter()
        .find(|v| v.device == device || std::fs::canonicalize(&v.device).is_ok_and(|d| d == canon))
        .ok_or_else(|| anyhow!("{} is not a drive UDisks can mount.", device.display()))?;
    if let Some(p) = v.mount_points.first() {
        return Ok(p.clone());
    }
    if v.locked {
        return Err(NeedsPassphrase.into());
    }
    let c = conn()?;
    mount_object(&c, &v.object, device)
}

/// Where the kernel has `device` mounted (`/proc/self/mountinfo`), if anywhere.
fn kernel_mount_point(device: &Path) -> Option<PathBuf> {
    let canon = std::fs::canonicalize(device).unwrap_or_else(|_| device.to_path_buf());
    crate::drives::mounts().into_iter().find_map(|(point, _, src)| {
        let src = PathBuf::from(src);
        (src == device || std::fs::canonicalize(&src).is_ok_and(|s| s == canon)).then_some(point)
    })
}

/// Whether UDisks refused the mount because some other mount already got there first.
fn is_already_mounted(e: &zbus::Error) -> bool {
    match e {
        zbus::Error::MethodError(name, msg, _) => {
            name.as_str() == "org.freedesktop.UDisks2.Error.AlreadyMounted"
                || msg.as_deref().is_some_and(|m| m.to_ascii_lowercase().contains("already mounted"))
        }
        _ => false,
    }
}

/// The mount point UDisks named in an `AlreadyMounted` message:
/// "Device /dev/loop0p1 is already mounted at `/run/media/me/LABEL'."
fn mount_point_in_error(e: &zbus::Error) -> Option<PathBuf> {
    let zbus::Error::MethodError(_, Some(msg), _) = e else { return None };
    let start = msg.find('`')? + 1;
    let rest = &msg[start..];
    let end = rest.find(['\'', '`'])? + start;
    (end > start).then(|| PathBuf::from(&msg[start..end]))
}

/// Mounts the file system behind `object`; when it is already mounted (the desktop's
/// automounter, another click, a second mount of the same image) returns where instead of
/// reporting an error.
fn mount_object(c: &Connection, object: &OwnedObjectPath, device: &Path) -> anyhow::Result<PathBuf> {
    let r: Result<String, zbus::Error> = proxy(c, object, FS)?.call("Mount", &(no_options(),));
    match r {
        Ok(p) => Ok(PathBuf::from(p)),
        Err(e) if is_already_mounted(&e) => {
            kernel_mount_point(device).or_else(|| mount_point_in_error(&e)).ok_or_else(|| explain(e, device))
        }
        Err(e) => Err(explain(e, device)),
    }
}

/// Whether `path` looks like a disk image UDisks can attach (an ISO, IMG or raw image).
pub fn is_disk_image(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "iso" | "img" | "raw")
}

/// Mounts the usable file systems among `usable` and returns where the first one is.
fn mount_usable(usable: &[&Volume], image: &Path) -> anyhow::Result<PathBuf> {
    let mut first = None;
    let mut err = None;
    for v in usable {
        match mount(&v.device) {
            Ok(p) => first = first.or(Some(p)),
            Err(e) => err = err.or(Some(e)),
        }
    }
    match (first, err) {
        (Some(p), _) => Ok(p),
        (None, Some(e)) => Err(e),
        (None, None) => Err(anyhow!("{} has no file system TimFolders can open.", image.display())),
    }
}

/// Attaches the disk image at `image` read-only (a loop device, as GNOME's Disk Image Mounter
/// does) and mounts the file systems in it; returns where the first one is. UDisks detaches the
/// image again once they're all unmounted (Unmount or Eject in the sidebar).
pub fn mount_image(image: &Path) -> anyhow::Result<PathBuf> {
    let c = conn()?;
    // already attached (by an earlier mount, or another app): reuse its loop device rather
    // than attaching the same image a second time
    let canon = std::fs::canonicalize(image).unwrap_or_else(|_| image.to_path_buf());
    let existing: Vec<Volume> = volumes()?
        .into_iter()
        .filter(|v| v.backing_file.as_ref().is_some_and(|b| std::fs::canonicalize(b).unwrap_or_else(|_| b.clone()) == canon))
        .collect();
    if !existing.is_empty() {
        if let Some(mounted) = existing.iter().find(|v| !v.mount_points.is_empty()) {
            return Ok(mounted.mount_points[0].clone());
        }
        let usable: Vec<&Volume> = existing.iter().filter(|v| !v.ignore || v.locked).collect();
        if !usable.is_empty() {
            return mount_usable(&usable, image);
        }
        // a loop device with nothing worth mounting: let it go and set up afresh
        if let Some(loop_obj) = existing.first().and_then(|v| v.loop_object.as_ref()) {
            let _ = detach_loop_object(&c, loop_obj);
        }
    }
    let file = std::fs::File::open(image).with_context(|| image.display().to_string())?;
    let manager = Proxy::new(&c, DEST, "/org/freedesktop/UDisks2/Manager", "org.freedesktop.UDisks2.Manager")?;
    let mut opts = no_options();
    opts.insert("read-only", Value::Bool(true));
    // the kernel clears the loop device itself once the last file system on it is unmounted
    opts.insert("autoclear", Value::Bool(true));
    let dev: OwnedObjectPath = manager.call("LoopSetup", &(zbus::zvariant::Fd::from(&file), opts)).map_err(|e| explain(e, image))?;
    let block = proxy(&c, &dev, BLOCK)?;
    let device: Vec<u8> = block.get_property("Device").unwrap_or_default();
    let device = bytes_path(&Value::from(device)).ok_or_else(|| anyhow!("UDisks gave no device for {}.", image.display()))?;
    let dev_str = device.to_string_lossy().into_owned();
    let ours = |v: &Volume| {
        let d = v.device.to_string_lossy();
        d == dev_str || d.strip_prefix(dev_str.as_str()).is_some_and(|rest| rest.starts_with('p'))
    };
    // the file systems (the image's own, or its partitions') show up a moment later
    for _ in 0..30 {
        let found: Vec<Volume> = volumes()?.into_iter().filter(|v| ours(v) && (v.locked || !v.fs.is_empty())).collect();
        let usable: Vec<&Volume> = found.iter().filter(|v| !v.ignore || v.locked).collect();
        if !usable.is_empty() {
            return mount_usable(&usable, image);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // nothing to mount: let the image go again
    let _ = detach_loop_object(&c, &dev);
    Err(anyhow!("{} has no file system TimFolders can open.", image.display()))
}

/// Unlocks the LUKS volume `device` with `passphrase`, then mounts the file system inside and
/// returns where. [`WrongPassphrase`] when it doesn't fit.
pub fn unlock_and_mount(device: &Path, passphrase: &str) -> anyhow::Result<PathBuf> {
    let all = volumes()?;
    let v = all
        .iter()
        .find(|v| v.locked && v.device == device)
        .ok_or_else(|| anyhow!("{} is not a locked encrypted drive.", device.display()))?;
    let c = conn()?;
    let clear: OwnedObjectPath = proxy(&c, &v.object, ENCRYPTED)?.call("Unlock", &(passphrase, no_options())).map_err(|e| match &e {
        zbus::Error::MethodError(_, Some(msg), _) if is_wrong_passphrase(msg) => anyhow::Error::new(WrongPassphrase),
        _ => explain(e, device),
    })?;
    // the cleartext device's file system shows up in UDisks a moment after the unlock
    for _ in 0..30 {
        if let Some(inner) = volumes()?.into_iter().find(|v| v.object == clear) {
            if let Some(p) = inner.mount_points.first() {
                return Ok(p.clone());
            }
            return mount_object(&c, &inner.object, &inner.device);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(anyhow!("{} is unlocked, but there's no file system inside that TimFolders can open (LVM or another layer).", device.display()))
}

/// UDisks' wording for a passphrase that doesn't fit (cryptsetup's, passed on).
fn is_wrong_passphrase(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("no key available") || (m.contains("passphrase") && (m.contains("incorrect") || m.contains("wrong")))
}

/// The volume mounted at `root`.
fn at(all: &[Volume], root: &Path) -> anyhow::Result<Volume> {
    all.iter()
        .find(|v| v.mount_points.iter().any(|m| m == root))
        .cloned()
        .ok_or_else(|| anyhow!("{} wasn't mounted through UDisks; unmount it the way it was mounted.", root.display()))
}

/// Unmounts every mount of `v`, then locks it if it was an unlocked LUKS volume.
fn unmount_volume(c: &Connection, v: &Volume) -> anyhow::Result<()> {
    if !v.mount_points.is_empty() {
        let what = v.mount_points[0].clone();
        let () = proxy(c, &v.object, FS)?.call("Unmount", &(no_options(),)).map_err(|e| explain(e, &what))?;
    }
    if let Some(bk) = &v.crypto_backing {
        let () = proxy(c, bk, ENCRYPTED)?.call("Lock", &(no_options(),)).map_err(|e| explain(e, &v.device))?;
    }
    Ok(())
}

/// Whether UDisks can unmount the drive mounted at `root` (not `/`, `/home` and other
/// mounts from `/etc/fstab` the system needs).
pub fn can_unmount(root: &Path) -> bool {
    volumes().is_ok_and(|all| all.iter().any(|v| v.mount_points.iter().any(|m| m == root)))
        && !["/", "/home", "/boot", "/efi", "/usr", "/var"].iter().any(|s| root == Path::new(s))
}

/// Whether the drive at `root` can be ejected (a USB stick, SD card, disc or disk image).
pub fn can_eject(root: &Path) -> bool {
    volumes().ok().and_then(|all| at(&all, root).ok()).is_some_and(|v| v.removable || v.optical || v.loop_dev)
}

/// Unmounts every file system on `device` (formatting needs the partition free). Locked
/// (encrypted) volumes are left as they are — the caller refuses those.
pub fn unmount_device(device: &Path) -> anyhow::Result<()> {
    let all = volumes()?;
    let c = conn()?;
    for v in all.iter().filter(|v| v.device == device) {
        unmount_volume(&c, v)?;
    }
    Ok(())
}

/// Deletes a loop device through UDisks, letting the image go.
fn detach_loop_object(c: &Connection, loop_obj: &OwnedObjectPath) -> anyhow::Result<()> {
    proxy(c, loop_obj, LOOP)?.call::<_, _, ()>("Delete", &(no_options(),))?;
    Ok(())
}

/// Detaches the loop device holding `v` once nothing on it is mounted any more: a disk image is
/// let go with its last file system instead of staying behind as an unmounted volume.
fn detach_loop_if_unused(c: &Connection, v: &Volume) {
    let Some(loop_obj) = &v.loop_object else { return };
    let busy = volumes().ok().is_some_and(|all| all.iter().any(|o| o.loop_object.as_ref() == Some(loop_obj) && !o.mount_points.is_empty()));
    if busy {
        return;
    }
    if let Err(e) = detach_loop_object(c, loop_obj) {
        // with autoclear the kernel may already have removed the loop device
        log::debug!("detach loop {}: {e}", v.device.display());
    }
    // UDisks drops the object asynchronously after clearing the device: wait briefly so the
    // sidebar's refresh right after unmount no longer sees the old volume
    for _ in 0..20 {
        let gone = volumes().ok().is_some_and(|all| !all.iter().any(|o| o.loop_object.as_ref() == Some(loop_obj)));
        if gone {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Unmounts the file system at `root` (the drive stays connected; it can be mounted again).
/// A disk image's loop device is detached once nothing on it is mounted.
pub fn unmount(root: &Path) -> anyhow::Result<()> {
    let all = volumes()?;
    let v = at(&all, root)?;
    let c = conn()?;
    unmount_volume(&c, &v)?;
    detach_loop_if_unused(&c, &v);
    Ok(())
}

/// "Safely remove": unmounts every file system on the drive holding `root` (other
/// partitions of the stick too), then ejects a disc or powers the drive down so it can be
/// pulled out. A disk image (loop device) is detached instead.
pub fn eject(root: &Path) -> anyhow::Result<()> {
    let all = volumes()?;
    let v = at(&all, root)?;
    let c = conn()?;
    let Some(drive) = v.drive.clone() else {
        // a disk image: unmount everything on its loop device, then detach it
        if let Some(loop_obj) = v.loop_object.as_ref() {
            for other in all.iter().filter(|o| o.loop_object.as_ref() == Some(loop_obj)) {
                unmount_volume(&c, other)?;
            }
            detach_loop_if_unused(&c, &v);
        } else {
            unmount_volume(&c, &v)?;
        }
        return Ok(());
    };
    for other in all.iter().filter(|o| o.drive.as_ref() == Some(&drive)) {
        unmount_volume(&c, other)?;
    }
    let d = proxy(&c, &drive, DRIVE)?;
    let ejectable: bool = d.get_property("Ejectable").unwrap_or(false);
    let can_power_off: bool = d.get_property("CanPowerOff").unwrap_or(false);
    if ejectable {
        let () = d.call("Eject", &(no_options(),)).map_err(|e| explain(e, root))?;
    }
    if can_power_off && !v.optical {
        // a stick that won't power down is still safe to pull once unmounted
        if let Err(e) = d.call::<_, _, ()>("PowerOff", &(no_options(),)) {
            log::info!("power off {}: {e}", v.device.display());
        }
    }
    Ok(())
}

/// Programs of ours (same user) with files open or their working folder under `root`, for
/// "still in use by" messages. Not this app.
pub fn users_of(root: &Path) -> Vec<String> {
    let me = std::process::id().to_string();
    let mut out: Vec<String> = Vec::new();
    let Ok(procs) = std::fs::read_dir("/proc") else { return out };
    for p in procs.flatten() {
        let pid = p.file_name();
        let pid = pid.to_string_lossy();
        if !pid.bytes().all(|c| c.is_ascii_digit()) || pid == me {
            continue;
        }
        let dir = p.path();
        let under = |l: std::io::Result<PathBuf>| l.is_ok_and(|t| t.starts_with(root));
        let busy = under(std::fs::read_link(dir.join("cwd")))
            || std::fs::read_dir(dir.join("fd")).is_ok_and(|fds| fds.flatten().any(|f| under(std::fs::read_link(f.path()))));
        if busy {
            let name = std::fs::read_to_string(dir.join("comm")).map(|s| s.trim().to_string()).unwrap_or_else(|_| pid.to_string());
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_images() {
        assert!(is_disk_image(Path::new("/x/Fedora.ISO")) && is_disk_image(Path::new("sd.img")) && is_disk_image(Path::new("a.raw")));
        assert!(!is_disk_image(Path::new("a.zip")) && !is_disk_image(Path::new("iso")));
    }

    #[test]
    fn loop_device_partitions() {
        assert!(on_loop_device(Path::new("/dev/loop0"), Path::new("/dev/loop0p1")));
        assert!(on_loop_device(Path::new("/dev/loop10"), Path::new("/dev/loop10p2")));
        assert!(!on_loop_device(Path::new("/dev/loop1"), Path::new("/dev/loop10p1")));
        assert!(!on_loop_device(Path::new("/dev/loop0"), Path::new("/dev/sda1")));
    }

    #[test]
    fn wrong_passphrase_messages() {
        assert!(super::is_wrong_passphrase("Error unlocking /dev/sdb1: Failed to activate device: Incorrect passphrase"));
        assert!(super::is_wrong_passphrase("Error unlocking /dev/sdb1: Failed to activate device: Operation not permitted (No key available with this passphrase)"));
        assert!(!super::is_wrong_passphrase("Error unlocking /dev/sdb1: Device or resource busy"));
    }

    #[test]
    fn byte_paths() {
        let v = Value::from(vec![b'/', b'm', b'n', b't', 0u8]);
        assert_eq!(bytes_path(&v), Some(PathBuf::from("/mnt")));
        assert_eq!(bytes_path(&Value::from(vec![0u8])), None);
    }

    #[test]
    fn finds_who_uses_a_folder() {
        let dir = std::env::temp_dir().join(format!("rf-busy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = std::process::Command::new("sleep").arg("30").current_dir(&dir).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let users = users_of(&dir);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(users.iter().any(|u| u == "sleep"), "{users:?}");
    }
}
