//! SquashFS images (read-only) through `rust-fs-squashfs`: SquashFS 4.0 with every standard
//! compressor (gzip, xz, lz4, zstd, lzo, legacy lzma), pure Rust. Three faces people open: a
//! plain `.squashfs` / `.sqfs` image, an **AppImage** (`.appimage`: a type-2 ELF with the
//! SquashFS payload appended after the runtime — the superblock is found by scanning for its
//! magic, since only the payload knows where it starts) and a **snap** (`.snap`: a plain
//! SquashFS). Symlinks and special files are left out of the listing, as for ISOs. Type-1
//! AppImages (the old `.dir` layout, no payload) have no SquashFS and are refused.
//!
//! The crate's strict `Filesystem` reader is deprecated in favour of its `layers` surface
//! (`OpenVolume` / `FileAPI`), which is built for the salvage-tool family; the reader itself
//! is the file API this needs, so the deprecation is allowed for the whole module (the
//! dependency is pinned to 0.6).

// The strict reader below is the crate's file API; see the module doc.
#![allow(deprecated)]

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use fs_core::{BlockRead, Error as DeviceError};
use fs_squashfs::{Filesystem, FileType, Inode, Superblock};

use super::{ArchiveEntry, ExtractStats, Extractor, Options, Progress, sanitize};

/// Positional read (pread): unix has it directly, windows through `seek_read` — the two
/// traits' methods take (buf, offset) in the same order.
#[cfg(unix)]
fn pread(file: &File, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, pos)
}
#[cfg(windows)]
fn pread(file: &File, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, pos)
}

const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 2_000_000;
/// The SquashFS superblock magic, "hsqs" at offset 0 (the little-endian u32 0x73717368).
const MAGIC: [u8; 4] = *b"hsqs";
/// How much of the file is read at a time while scanning for the magic (AppImage payloads).
const SCAN_CHUNK: usize = 1 << 20;
/// A superblock is 96 bytes; nothing smaller can be one.
const SUPERBLOCK_SIZE: usize = 96;

/// The bytes of a file seen from `base`: an AppImage's SquashFS starts after the ELF runtime,
/// and the reader counts every offset from its own superblock.
struct OffsetDevice {
    file: File,
    base: u64,
    /// The window's own length (`file length - base`), which is what the reader bounds against.
    len: u64,
}

impl BlockRead for OffsetDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let n = pread(&self.file, self.base + offset + done as u64, &mut buf[done..])?;
            if n == 0 {
                return Err(DeviceError::ShortRead { offset: self.base + offset, want: buf.len(), got: done });
            }
            done += n;
        }
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.len
    }
}

/// The image whose superblock sits at `base`, when there is one that opens.
fn try_open(file: &File, base: u64, len: u64) -> Option<Filesystem> {
    let mut sb = [0u8; SUPERBLOCK_SIZE];
    pread(file, base, &mut sb).ok()?;
    let parsed = Superblock::parse(&sb).ok()?;
    // The image has to fit in what is left of the file; the reader checks this too, but a
    // cheap bound first keeps a stray magic from building a device over garbage.
    if parsed.bytes_used > len - base {
        return None;
    }
    let dev = Arc::new(OffsetDevice { file: file.try_clone().ok()?, base, len: len - base });
    Filesystem::open(dev).ok()
}

/// The first superblock in the file that opens, found by scanning for the magic a chunk at a
/// time. The last three bytes of each chunk carry into the next window, so a magic
/// straddling a chunk boundary is found; the chunks' windows then meet exactly, with no
/// start searched twice and none missed.
fn scan(file: &File, len: u64) -> Option<Filesystem> {
    let mut buf = vec![0u8; SCAN_CHUNK + 3];
    let mut at = 0u64; // the absolute offset of buf[0] on the first round, of buf[3] after
    let mut first = true;
    loop {
        let mut n = 0;
        let dst = if first { &mut buf[..SCAN_CHUNK] } else { &mut buf[3..] };
        while n < SCAN_CHUNK {
            match pread(file, at + n as u64, &mut dst[n..]) {
                Ok(0) | Err(_) => break,
                Ok(k) => n += k,
            }
        }
        if n == 0 {
            return None;
        }
        let win_base = if first { at } else { at - 3 };
        let span = if first { n } else { 3 + n };
        let mut i = 0;
        while i + 4 <= span {
            if buf[i..i + 4] == MAGIC {
                if let Some(fs) = try_open(file, win_base + i as u64, len) {
                    return Some(fs);
                }
            }
            i += 1;
        }
        if n < SCAN_CHUNK {
            return None; // the end
        }
        // The chunk sat at buf[0..] on the first round and buf[3..] after: its last three
        // bytes are the carry for the next window.
        let src = if first { SCAN_CHUNK - 3 } else { SCAN_CHUNK };
        buf.copy_within(src..src + 3, 0);
        at += n as u64;
        first = false;
    }
}

/// Opens the SquashFS in `path`: at 0 for a plain image or snap, else scanned for (an
/// AppImage's payload sits after the runtime, at an offset only the magic knows).
fn open(path: &Path) -> Result<Filesystem> {
    let file = File::open(path).with_context(|| format!("Couldn't open the archive: {}", path.display()))?;
    let len = file.metadata().with_context(|| format!("Couldn't read the archive: {}", path.display()))?.len();
    if len >= SUPERBLOCK_SIZE as u64 {
        if let Some(fs) = try_open(&file, 0, len) {
            return Ok(fs);
        }
        if let Some(fs) = scan(&file, len) {
            return Ok(fs);
        }
    }
    bail!("Couldn't find a SquashFS filesystem in {}", path.display())
}

struct Node {
    path: String,
    inode_ref: u64,
    is_dir: bool,
    size: u64,
    mtime: Option<SystemTime>,
}

fn inode(fs: &Filesystem, r: u64) -> Result<Inode> {
    fs.read_inode(r).map_err(|e| anyhow!("Couldn't read a SquashFS inode: {e}"))
}

/// Walks the whole tree (directories before their children, in listing order); symlinks and
/// special files are left out, as for ISOs.
fn walk(fs: &Filesystem) -> Result<Vec<Node>> {
    let mut out = Vec::new();
    let mut stack: Vec<(u64, String, usize)> = vec![(fs.sb.root_inode_ref, String::new(), 0)];
    while let Some((dir_ref, prefix, depth)) = stack.pop() {
        if depth >= MAX_DEPTH {
            bail!("The SquashFS folder tree is too deep");
        }
        let dir = inode(fs, dir_ref)?;
        let mut children = Vec::new();
        for e in fs.read_dir(&dir).map_err(|e| anyhow!("Couldn't read a SquashFS folder: {e}"))? {
            let name = String::from_utf8_lossy(&e.name).into_owned();
            if name.is_empty() {
                continue;
            }
            let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            let child = inode(fs, e.inode_ref)?;
            let mtime = (child.mtime > 0).then(|| UNIX_EPOCH + Duration::from_secs(u64::from(child.mtime)));
            let node = match child.file_type() {
                FileType::Dir => {
                    children.push((e.inode_ref, path.clone(), depth + 1));
                    Node { path, inode_ref: e.inode_ref, is_dir: true, size: 0, mtime }
                }
                FileType::RegFile => Node { path, inode_ref: e.inode_ref, is_dir: false, size: child.file_size, mtime },
                _ => continue,
            };
            out.push(node);
            if out.len() + children.len() > MAX_ENTRIES {
                bail!("The SquashFS image has too many entries");
            }
        }
        // Descend in listing order (the stack pops the last pushed first).
        stack.extend(children.into_iter().rev());
    }
    Ok(out)
}

fn entries(nodes: Vec<Node>) -> Vec<ArchiveEntry> {
    nodes
        .into_iter()
        .map(|n| ArchiveEntry {
            path: n.path,
            size: n.size,
            packed: 0,
            is_dir: n.is_dir,
            modified_ms: n.mtime.map_or(0, super::mtime_ms),
            encrypted: false,
        })
        .collect()
}

pub fn list(path: &Path, _opts: &Options) -> Result<Vec<ArchiveEntry>> {
    Ok(entries(walk(&open(path)?)?))
}

/// Reads one file's bytes from the open image.
struct FileReader<'a> {
    fs: &'a Filesystem,
    inode: Inode,
    off: u64,
}

impl io::Read for FileReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.off >= self.inode.file_size {
            return Ok(0);
        }
        let n = self.fs.read_file(&self.inode, self.off, buf).map_err(|e| io::Error::other(e.to_string()))?;
        self.off += n as u64;
        Ok(n)
    }
}

pub fn extract(
    path: &Path,
    dest: &Path,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<ExtractStats> {
    let fs = open(path)?;
    let nodes = walk(&fs)?;
    let mut total = 0u64;
    for n in &nodes {
        sanitize(&n.path)?;
        total += n.size;
    }
    let only = crate::Only::new(&opts.only);
    let mut ex = Extractor::new(dest, total, None, progress, cancelled).only(only.clone());
    for n in &nodes {
        let Some(rel) = sanitize(&n.path)? else { continue };
        if n.is_dir {
            ex.dir(&rel, &n.path)?;
            continue;
        }
        if !only.wants(&rel) {
            continue;
        }
        let mut reader = FileReader { fs: &fs, inode: inode(&fs, n.inode_ref)?, off: 0 };
        ex.file(&rel, &n.path, &mut reader, n.mtime)?;
    }
    ex.emit("", true);
    Ok(ex.stats)
}
