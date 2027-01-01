//! DEB and RPM packages, read-only: the two Linux package formats, each a container around the
//! file tree the package installs. A **DEB** is a GNU `ar` archive with `debian-binary`,
//! `control.tar.*` (package metadata — not shown) and `data.tar.*` (the tree: `gz`, `xz`,
//! `zst`, `bz2`, `lzma` or `lz4`); an **RPM** is a 96-byte lead, a signature header and a main
//! header, then the tree as a compressed `cpio` (the compressor is found by its magic: gzip,
//! xz, zstd, bzip2 or lzma). Symlinks, hardlinks and special files are left out of the listing
//! and counted when extracting, as for ISOs and tars; folders a stream does not name (RPM
//! payloads list files only) are added so the tree shows whole. Nothing is created or edited.

use std::cell::Cell;
use std::collections::HashSet;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use super::volume::{ReadSeek, open_source};
use super::{ArchiveEntry, ExtractStats, Extractor, Kind, Only, Options, Progress, sanitize, source_len};

const MAX_ENTRIES: usize = 2_000_000;

fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> Result<()> {
    r.read_exact(buf).context("Couldn't read the archive")?;
    Ok(())
}

/// The bytes of a member as a stream, decompressed by its suffix (`""` passes through).
fn decompressed(suffix: &str, r: Box<dyn Read>) -> Result<Box<dyn Read>> {
    Ok(match suffix {
        "" => r,
        "gz" => Box::new(flate2::read::MultiGzDecoder::new(r)),
        "xz" => Box::new(lzma_rust2::XzReader::new(r, true)),
        "zst" => Box::new(zstd::Decoder::with_buffer(BufReader::new(r))?),
        "bz2" => Box::new(bzip2::read::MultiBzDecoder::new(r)),
        "lzma" => Box::new(lzma_rust2::LzmaReader::new_mem_limit(r, u32::MAX, None)?),
        "lz4" => Box::new(lz4_flex::frame::FrameDecoder::new(r)),
        other => bail!("Unsupported compression in the package: .{other}"),
    })
}

// ---------------------------------------------------------------- DEB (a GNU ar archive)

/// The `data.tar.*` member of a DEB, decompressed: the ar archive is parsed on `src` (which is
/// positioned anywhere and left ready to be handed to the member's stream).
fn deb_data(mut src: Box<dyn ReadSeek>) -> Result<Box<dyn Read>> {
    let len = src.seek(SeekFrom::End(0))?;
    src.seek(SeekFrom::Start(0))?;
    let mut magic = [0u8; 8];
    read_full(&mut src, &mut magic)?;
    if magic != *b"!<arch>\n" {
        bail!("This .deb is not an ar archive (is it a Debian package?)");
    }
    let mut pos = 8u64;
    let mut strtab: Option<(u64, u64)> = None;
    let mut found: Option<(String, u64, u64)> = None;
    while pos < len {
        if pos + 60 > len {
            bail!("This .deb is damaged (an ar header runs past the end)");
        }
        let mut h = [0u8; 60];
        src.seek(SeekFrom::Start(pos))?;
        read_full(&mut src, &mut h)?;
        if h[58..] != [0x60, 0x0a] {
            bail!("This .deb is damaged (bad ar member header at {pos})");
        }
        let field = String::from_utf8_lossy(&h[..16]).into_owned();
        let trimmed = field.trim_end();
        let size: u64 = str::from_utf8(&h[48..58]).context("This .deb is damaged (bad ar size)")?.trim().parse()?;
        let off = pos + 60;
        match trimmed.strip_prefix("#1/") {
            // a name too long for the field: its text lives in the "//" string table
            Some(len) => {
                let n: usize = len.trim_end().parse()?;
                let (t, tsize) = strtab.context("This .deb is damaged (a long name without a string table)")?;
                if n > tsize as usize {
                    bail!("This .deb is damaged (a long name past the string table)");
                }
                src.seek(SeekFrom::Start(t))?;
                let mut buf = vec![0u8; n];
                read_full(&mut src, &mut buf)?;
            }
            None => {
                let name = if trimmed == "//" {
                    strtab = Some((off, size));
                    String::new()
                } else {
                    trimmed.trim_end_matches('/').to_string()
                };
                if !name.is_empty() && name.starts_with("data.tar") && found.is_none() {
                    found = Some((name, off, size));
                }
            }
        }
        pos = off + size + size % 2; // members are padded to an even size
    }
    let (name, off, size) = found.context("This .deb has no data.tar member (is it a Debian package?)")?;
    let suffix = name.rsplit_once('.').map(|(_, s)| s.to_string()).unwrap_or_default();
    src.seek(SeekFrom::Start(off))?;
    decompressed(&suffix, Box::new(src.take(size)))
}

fn deb_list(path: &Path) -> Result<Vec<ArchiveEntry>> {
    let stream = deb_data(open_source(path)?)?;
    let mut out = Vec::new();
    let mut ar = tar::Archive::new(stream);
    for e in ar.entries().context("Couldn't read the package's data archive")? {
        let e = e.context("Couldn't read an archive entry")?;
        let h = e.header();
        let t = h.entry_type();
        if !(t.is_file() || t.is_dir() || t.is_contiguous()) {
            continue;
        }
        let name = norm(String::from_utf8_lossy(&e.path_bytes()).into_owned());
        if name.is_empty() {
            continue; // the archive's own root
        }
        if out.len() >= MAX_ENTRIES {
            bail!("The package has too many entries");
        }
        out.push(ArchiveEntry {
            path: name,
            size: if t.is_dir() { 0 } else { h.size().unwrap_or(0) },
            packed: 0,
            is_dir: t.is_dir(),
            modified_ms: h.mtime().ok().and_then(super::tar_mtime).map_or(0, super::mtime_ms),
            encrypted: false,
        });
    }
    add_missing_dirs(&mut out);
    Ok(out)
}

fn deb_extract(
    path: &Path,
    dest: &Path,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<ExtractStats> {
    let total = source_len(path)?;
    let counter = Rc::new(Cell::new(0u64));
    let src: Box<dyn ReadSeek> = Box::new(super::Counting { inner: open_source(path)?, n: Rc::clone(&counter) });
    let stream = deb_data(src)?;
    let mut ex = Extractor::new(dest, total, Some(counter), progress, cancelled).only(Only::new(&opts.only));
    let mut ar = tar::Archive::new(stream);
    for e in ar.entries().context("Couldn't read the package's data archive")? {
        let mut e = e.context("Couldn't read an archive entry")?;
        ex.check_cancel()?;
        let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
        let t = e.header().entry_type();
        let mt = e.header().mtime().ok().and_then(super::tar_mtime);
        if t.is_dir() {
            if let Some(rel) = sanitize(&name)? {
                ex.dir(&rel, &name)?;
            }
        } else if t.is_file() || t.is_contiguous() {
            let Some(rel) = sanitize(&name)? else { continue };
            ex.file(&rel, &name, &mut e, mt)?;
        } else if t.is_symlink() || t.is_hard_link() {
            sanitize(&name)?;
            ex.stats.skipped += 1;
        }
        // pax / GNU metadata entries are consumed by the tar crate itself
    }
    ex.emit("", true);
    Ok(ex.stats)
}

// ---------------------------------------------------------------- RPM (lead + headers + cpio)

const RPM_LEAD: [u8; 4] = [0xed, 0xab, 0xee, 0xdb];
const RPM_HDR: [u8; 4] = [0x8e, 0xad, 0xe8, 0x01];

/// One index header: its magic, then fourteen bytes of version/reserved/`nindex`/`hsize`; the
/// entries and the store follow. Returns the offset just past the header.
fn rpm_header_end(src: &mut dyn ReadSeek, len: u64, off: u64, what: &str) -> Result<u64> {
    src.seek(SeekFrom::Start(off))?;
    let mut h = [0u8; 16];
    read_full(src, &mut h)?;
    if h[..4] != RPM_HDR {
        bail!("This .rpm is damaged (no {what} header at {off})");
    }
    let nindex = u64::from(u32::from_be_bytes(h[8..12].try_into().unwrap()));
    let hsize = u64::from(u32::from_be_bytes(h[12..16].try_into().unwrap()));
    let end = off + 16 + nindex * 16 + hsize;
    if end > len {
        bail!("This .rpm is damaged (the {what} header runs past the end)");
    }
    Ok(end)
}

/// Opens an RPM and returns its payload decompressed: the lead's magic, then the signature
/// header (whose end is padded to an 8-byte boundary) and the main header; the payload follows
/// the main header right away, compressed by one of the five below (found by its magic).
fn rpm_open(mut src: Box<dyn ReadSeek>) -> Result<Box<dyn Read>> {
    let len = src.seek(SeekFrom::End(0))?;
    src.seek(SeekFrom::Start(0))?;
    let mut lead = [0u8; 4];
    read_full(&mut src, &mut lead)?;
    if lead != RPM_LEAD || len < 96 + 32 {
        bail!("This .rpm is not an RPM package");
    }
    let sig_end = rpm_header_end(&mut src, len, 96, "signature")?;
    let payload_off = rpm_header_end(&mut src, len, (sig_end + 7) & !7, "main")?;
    src.seek(SeekFrom::Start(payload_off))?;
    let mut magic = [0u8; 6];
    let n = (&mut src).take(6).read(&mut magic)?;
    src.seek(SeekFrom::Start(payload_off))?;
    let r: Box<dyn Read> = Box::new(src.take(len - payload_off));
    match &magic[..n] {
        [0x1f, 0x8b, ..] => decompressed("gz", r),
        [0xfd, b'7', b'z', b'X', b'Z', 0] => decompressed("xz", r),
        [0x28, b'\xb5', 0x2f, 0xfd, ..] => decompressed("zstd", r),
        [b'B', b'Z', b'h', ..] => decompressed("bz2", r),
        // lzma_alone starts with the properties byte 0x5D and a small second byte
        [0x5d, p, ..] if *p <= 0x28 => decompressed("lzma", r),
        _ => bail!("Unsupported RPM payload compression (the package may be damaged)"),
    }
}

/// One record of a cpio stream (`newc`: a 6-byte magic plus thirteen 8-digit hex fields).
/// On return the position is at the record's file bytes.
struct CioHeader {
    name: String,
    size: u64,
    mtime: Option<SystemTime>,
    is_dir: bool,
    is_file: bool,
}

fn cpio_header(r: &mut dyn Read) -> Result<Option<CioHeader>> {
    let mut h = [0u8; 110];
    match r.read(&mut h[..1])? {
        0 => return Ok(None), // a clean end between records
        _ => {}
    }
    r.read_exact(&mut h[1..]).context("Couldn't read the package's cpio archive")?;
    if h[..6] != *b"070701" && h[..6] != *b"070702" {
        bail!("This RPM's payload is not a cpio archive");
    }
    let field = |i: usize| -> Result<u64> {
        let s = str::from_utf8(&h[6 + i * 8..14 + i * 8]).context("This RPM's cpio archive is damaged")?;
        u64::from_str_radix(s.trim(), 16).context("This RPM's cpio archive is damaged")
    };
    let mtime = field(5)?;
    let size = field(6)?;
    let namesize = field(11)?;
    if namesize == 0 || namesize > 4096 {
        bail!("This RPM's cpio archive is damaged (a name of {namesize} bytes)");
    }
    let mut name = vec![0u8; namesize as usize];
    r.read_exact(&mut name).context("Couldn't read the package's cpio archive")?;
    let name = String::from_utf8_lossy(&name).trim_end_matches('\0').to_string();
    // header + name are padded up to a 4-byte boundary; the file bytes follow
    let end = 110 + namesize;
    let n = (((end + 3) & !3) - end) as usize;
    let mut pad = [0u8; 3];
    if n > 0 {
        r.read_exact(&mut pad[..n]).context("Couldn't read the package's cpio archive")?;
    }
    let kind = (field(1)? as u32) & 0o170000;
    Ok(Some(CioHeader {
        name,
        size,
        mtime: (mtime > 0).then(|| UNIX_EPOCH + Duration::from_secs(mtime)),
        is_dir: kind == 0o040000,
        is_file: kind == 0o100000, // links and special files: left out, as everywhere else
    }))
}

/// Skips a record's file bytes and the padding that follows them.
fn cpio_skip(r: &mut dyn Read, size: u64) -> Result<()> {
    let mut buf = [0u8; 8192];
    let mut left = size;
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let n = r.read(&mut buf[..want])?;
        if n == 0 {
            bail!("This RPM's cpio archive ends in the middle of a file");
        }
        left -= n as u64;
    }
    let pad = ((4 - size % 4) % 4) as usize;
    if pad > 0 {
        let mut p = [0u8; 3];
        r.read_exact(&mut p[..pad]).context("Couldn't read the package's cpio archive")?;
    }
    Ok(())
}

/// Skips just the padding after a record's bytes (its bytes were already consumed).
fn cpio_skip_pad(r: &mut dyn Read, size: u64) -> Result<()> {
    let pad = ((4 - size % 4) % 4) as usize;
    if pad > 0 {
        let mut p = [0u8; 3];
        r.read_exact(&mut p[..pad]).context("Couldn't read the package's cpio archive")?;
    }
    Ok(())
}

fn rpm_list(path: &Path) -> Result<Vec<ArchiveEntry>> {
    let mut r = rpm_open(open_source(path)?)?;
    let mut out = Vec::new();
    while let Some(h) = cpio_header(&mut r)? {
        if h.name == "TRAILER!!!" {
            break;
        }
        let name = norm(h.name);
        if name.is_empty() {
            cpio_skip(&mut r, h.size)?;
            continue; // the archive's own root
        }
        if out.len() >= MAX_ENTRIES {
            bail!("The package has too many entries");
        }
        if h.is_file || h.is_dir {
            out.push(ArchiveEntry {
                path: name,
                size: if h.is_dir { 0 } else { h.size },
                packed: 0,
                is_dir: h.is_dir,
                modified_ms: h.mtime.map_or(0, super::mtime_ms),
                encrypted: false,
            });
        }
        cpio_skip(&mut r, h.size)?;
    }
    add_missing_dirs(&mut out);
    Ok(out)
}

fn rpm_extract(
    path: &Path,
    dest: &Path,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<ExtractStats> {
    let total = source_len(path)?;
    let counter = Rc::new(Cell::new(0u64));
    let src: Box<dyn ReadSeek> = Box::new(super::Counting { inner: open_source(path)?, n: Rc::clone(&counter) });
    let mut r = rpm_open(src)?;
    let mut ex = Extractor::new(dest, total, Some(counter), progress, cancelled).only(Only::new(&opts.only));
    while let Some(h) = cpio_header(&mut r)? {
        ex.check_cancel()?;
        if h.name == "TRAILER!!!" {
            break;
        }
        let name = h.name.clone();
        if h.is_dir {
            if let Some(rel) = sanitize(&name)? {
                ex.dir(&rel, &name)?;
            }
            cpio_skip(&mut r, h.size)?;
        } else if h.is_file {
            if let Some(rel) = sanitize(&name)? {
                // the file's bytes are at the position right now; hand them over as they come
                ex.file(&rel, &name, &mut (&mut r).take(h.size), h.mtime)?;
                cpio_skip_pad(&mut r, h.size)?;
            } else {
                cpio_skip(&mut r, h.size)?;
            }
        } else {
            sanitize(&name)?;
            ex.stats.skipped += 1;
            cpio_skip(&mut r, h.size)?;
        }
    }
    ex.emit("", true);
    Ok(ex.stats)
}

// ---------------------------------------------------------------- shared bits

/// `./usr/bin/x` and `/usr/bin/x` both mean `usr/bin/x` (RPM payloads carry the prefixes).
fn norm(name: String) -> String {
    let n = name.trim_start_matches('/');
    n.strip_prefix("./").unwrap_or(n).to_string()
}

/// Adds folder entries for paths a stream did not name (RPM payloads list files only), so the
/// listing shows the whole tree.
fn add_missing_dirs(entries: &mut Vec<ArchiveEntry>) {
    let mut known: HashSet<String> = entries.iter().map(|e| e.path.clone()).collect();
    let mut add: Vec<ArchiveEntry> = Vec::new();
    for e in entries.iter() {
        if e.is_dir {
            continue;
        }
        let mut path = e.path.clone();
        while let Some(i) = path.rfind('/') {
            path.truncate(i);
            if path.is_empty() {
                break;
            }
            if !known.contains(&path) {
                known.insert(path.clone());
                add.push(ArchiveEntry { path: path.clone(), size: 0, packed: 0, is_dir: true, modified_ms: 0, encrypted: false });
            }
        }
    }
    entries.extend(add);
}

pub fn list(kind: Kind, path: &Path, _opts: &Options) -> Result<Vec<ArchiveEntry>> {
    match kind {
        Kind::Deb => deb_list(path),
        Kind::Rpm => rpm_list(path),
        _ => unreachable!("not a package format"),
    }
}

pub fn extract(
    kind: Kind,
    path: &Path,
    dest: &Path,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<ExtractStats> {
    match kind {
        Kind::Deb => deb_extract(path, dest, opts, progress, cancelled),
        Kind::Rpm => rpm_extract(path, dest, opts, progress, cancelled),
        _ => unreachable!("not a package format"),
    }
}