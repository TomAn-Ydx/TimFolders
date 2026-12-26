//! rclone: the system tool behind cloud folders (Settings → Cloud folders). Every call is
//! a one-shot command — no daemon is run or required: a mounted folder shows up in
//! /proc/mounts as `fuse.rclone` whatever started it, and that alone tells rfiles which
//! folders are there. Mounts are made with rclone's own `--daemon` flag, so they outlive
//! rfiles; `fusermount3 -u` stops one again.
//!
//! The install helper puts rclone's official static binary into `~/.local/bin` (no root),
//! the same trick rclone.org's own installer does when you're not admin. Everything else
//! reads: `rclone config dump` for the accounts, `rclone lsf` to browse a remote.
//!
//! Nothing here prints the configuration: `config dump` holds live account tokens.

use std::io::{BufRead as _, Read};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};

use crate::sandbox;
use crate::tool;

/// The file system type an rclone mount reports in /proc/mounts.
const FSTYPE: &str = "fuse.rclone";

/// An account in the user's rclone configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    /// The rclone backend it uses: `drive`, `onedrive`, `sftp`, …
    pub kind: String,
}

/// A running rclone mount, from /proc/mounts — including ones started outside rfiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// The remote (and folder) it serves, e.g. `gdrive:Photos`.
    pub remote: String,
    /// The folder it is mounted on.
    pub path: PathBuf,
}

/// Which rclone to run: a copy rfiles installed under `~/.local/bin` wins over the one
/// on `PATH`; otherwise the bare name, which the exec looks up itself. `None` = rclone
/// isn't installed anywhere.
pub fn installed_path() -> Option<PathBuf> {
    if let Some(home) = dirs::home_dir() {
        let local = home.join(".local").join("bin").join("rclone");
        if local.is_file() {
            return Some(local);
        }
    }
    sandbox::in_path("rclone").then(|| PathBuf::from("rclone"))
}

/// The version of `rclone`, as its `version` says it ("1.76.1"). A [`tool::NotInstalled`]
/// error when the program isn't there.
pub fn version(bin: &Path) -> Result<String> {
    let mut c = sandbox::tool(bin, &[]);
    c.arg("version");
    let r = tool::run(c, Duration::from_secs(20))?;
    let line = String::from_utf8_lossy(&r.stdout).lines().next().unwrap_or_default().to_string();
    parse_version(&line).ok_or_else(|| anyhow!("{}", if line.trim().is_empty() { "rclone version said nothing".to_string() } else { line }))
}

/// The version number out of rclone's first output line ("rclone v1.76.1"; distro builds
/// sometimes word it differently, so any `v?digits…` word will do). Pure; unit-tested.
fn parse_version(line: &str) -> Option<String> {
    let w = line
        .split_whitespace()
        .find(|w| w.trim_start_matches('v').chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let v = w.trim_start_matches('v');
    (!v.is_empty()).then(|| v.to_string())
}

/// The accounts and their kinds out of `rclone config dump`'s JSON (pure; unit-tested).
/// Sections that aren't remotes (`general`) are skipped.
pub fn parse_dump(dump: &str) -> Vec<Remote> {
    let Ok(root) = serde_json::from_str::<serde_json::Value>(dump) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(obj) = root.as_object() {
        for (name, v) in obj {
            if name == "general" {
                continue;
            }
            if let Some(kind) = v.get("type").and_then(|t| t.as_str()) {
                out.push(Remote { name: name.clone(), kind: kind.to_string() });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.kind.cmp(&b.kind)));
    out
}

/// The configured accounts (the sections of `rclone.conf` and their backend). The dump's
/// contents never reach the log: they carry live tokens.
pub fn remotes(bin: &Path) -> Result<Vec<Remote>> {
    let mut c = sandbox::tool(bin, &[]);
    c.args(["config", "dump"]);
    let r = tool::run(c, Duration::from_secs(30))?;
    if !r.ok {
        bail!("{}", explain(&r, "rclone couldn't read its configuration"));
    }
    Ok(parse_dump(&String::from_utf8_lossy(&r.stdout)))
}

/// The running rclone mounts (from /proc/mounts, so also ones rfiles didn't start).
pub fn mounts() -> Vec<Mount> {
    parse_mounts(&std::fs::read_to_string("/proc/mounts").unwrap_or_default())
}

/// The contents of /proc/mounts, filtered to rclone's FUSE mounts (pure; unit-tested).
pub fn parse_mounts(table: &str) -> Vec<Mount> {
    let mut out = Vec::new();
    for line in table.lines() {
        let mut f = line.split_whitespace();
        let (Some(src), Some(dir), Some(fstype)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if fstype != FSTYPE {
            continue;
        }
        out.push(Mount { remote: unescape(src), path: PathBuf::from(unescape(dir)) });
    }
    out
}

/// Whether `dir` is an rclone mount right now.
pub fn is_mounted(dir: &Path) -> bool {
    mounts().iter().any(|m| m.path == dir)
}

/// /proc/mounts writes spaces, tabs, newlines and backslashes in names as octal escapes
/// (\040, \011, \012, \134).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 4 <= b.len() && b[i + 1..i + 4].iter().all(|c| matches!(c, b'0'..=b'7')) {
            let v = u8::from_str_radix(&s[i + 1..i + 4], 8).unwrap_or(b'?');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The first line of stderr that isn't an rclone notice, for a failure message; `default`
/// when there is none (rclone prints notices about e.g. its shared client id).
fn explain(r: &tool::Ran, default: &str) -> String {
    String::from_utf8_lossy(&r.stderr)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.contains("NOTICE:"))
        .unwrap_or(default)
        .to_string()
}

/// The folders directly inside `remote_path` (`gdrive:` or `gdrive:Photos/2024`), their
/// names without the trailing slash rclone's `lsf` adds — names relative to `remote_path`,
/// the way browsing appends them. Blocks on the network.
pub fn lsdirs(bin: &Path, remote_path: &str) -> Result<Vec<String>> {
    if !remote_path.contains(':') || remote_path.starts_with('-') {
        bail!("{remote_path} isn't a remote: put the account name in front, like drive:Photos");
    }
    let mut c = sandbox::tool(bin, &[]);
    c.args(["lsf", "--dirs-only", "--"]).arg(remote_path);
    let r = tool::run(c, Duration::from_secs(60))?;
    if !r.ok {
        bail!("{}", explain(&r, &format!("couldn't list {remote_path}")));
    }
    let mut dirs: Vec<String> = String::from_utf8_lossy(&r.stdout)
        .lines()
        .map(|l| l.trim().trim_end_matches('/').to_string())
        .filter(|l| !l.is_empty() && l != ".")
        .collect();
    dirs.sort_by_key(|d| d.to_lowercase());
    Ok(dirs)
}

/// The pid file a mount's daemon writes: keyed by the mount point's hash, so any folder
/// name fits and remounting the same folder reuses the file.
fn pid_file(dir: &Path) -> Result<PathBuf> {
    use sha1::Digest as _;
    let mut h = sha1::Sha1::new();
    h.update(dir.to_string_lossy().as_bytes());
    let base = dirs::cache_dir().ok_or_else(|| anyhow!("no cache folder for the mount's pid file"))?;
    Ok(base.join("rfiles").join("rclone").join(format!("{:x}", h.finalize())).with_extension("pid"))
}

/// Mounts `remote_path` (`gdrive:Photos`) on `dir` — rclone's own daemon, so the mount
/// outlives rfiles; stop it with [`unmount`]. `vfs_cache` is rclone's `--vfs-cache-mode`
/// ("off", "minimal", "writes", "full"; empty for rclone's own default), `extra` is added
/// to the command line as given. Creates the (empty) mount folder; waits until rclone
/// says the mount is up. Blocks — worker threads.
pub fn mount(bin: &Path, remote_path: &str, dir: &Path, vfs_cache: &str, extra: &[String]) -> Result<()> {
    if !remote_path.contains(':') || remote_path.starts_with('-') {
        bail!("{remote_path} isn't a remote: put the account name in front, like drive:Photos");
    }
    std::fs::create_dir_all(dir).with_context(|| format!("couldn't create {}", dir.display()))?;
    let pid = pid_file(dir)?;
    if let Some(parent) = pid.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut c = sandbox::tool(bin, &[]);
    c.args(["mount", "--daemon", "--pid-file"]).arg(&pid);
    if !vfs_cache.is_empty() {
        c.arg(format!("--vfs-cache-mode={vfs_cache}"));
    }
    for a in extra {
        c.arg(a);
    }
    c.arg(remote_path).arg(tool::path_arg(dir));
    let r = tool::run(c, Duration::from_secs(120))?;
    if !r.ok {
        bail!("{}", explain(&r, &format!("couldn't mount {remote_path} on {}", dir.display())));
    }
    Ok(())
}

/// Stops the mount on `dir` — one rfiles started or not (it asks FUSE, not rclone).
pub fn unmount(dir: &Path) -> Result<()> {
    for prog in ["fusermount3", "fusermount"] {
        if !sandbox::in_path(prog) {
            continue;
        }
        let mut c = sandbox::tool(prog, &[]);
        c.arg("-u").arg(tool::path_arg(dir));
        let r = tool::run(c, Duration::from_secs(30))?;
        // an error when it isn't mounted is success as far as we care
        if r.ok || !is_mounted(dir) {
            return Ok(());
        }
        bail!("{}", explain(&r, &format!("couldn't unmount {}", dir.display())));
    }
    bail!("fusermount isn't installed: {} can't be unmounted by rfiles", dir.display())
}

/// How far [`install_binary`] has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallProgress {
    /// Bytes of the download in, and the whole size (never 0 once headers are in).
    Downloading { done: u64, total: u64 },
    /// The download is in; the binary is being unpacked and installed.
    Unpacking,
}

/// The name of rclone's static Linux zip for this CPU out of `uname -m` (pure;
/// unit-tested). An error names what it couldn't place.
fn zip_arch(machine: &str) -> Result<&'static str> {
    Ok(match machine.trim() {
        "x86_64" => "amd64",
        "aarch64" | "arm64" => "arm64",
        "armv7l" => "armv7",
        "i386" | "i686" => "386",
        "ppc64le" => "ppc64le",
        "s390x" => "s390x",
        "riscv64" => "riscv64",
        other => bail!("there's no rclone download for a {other:?} computer yet"),
    })
}

/// Where [`install_binary`] puts the binary: `~/.local/bin`, which distros put on the
/// user's PATH and needs no admin.
pub fn user_bin() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".local").join("bin").join("rclone"))
}

/// Downloads rclone's official static binary and installs it as `~/.local/bin/rclone`:
/// no root, no package manager (what rclone.org's own installer does without admin).
/// `progress` follows the download, `cancel` stops it at the next chunk. Returns the
/// version it installed. Blocks — worker threads.
pub fn install_binary(progress: &dyn Fn(InstallProgress), cancel: &dyn Fn() -> bool) -> Result<String> {
    let machine = {
        let mut c = sandbox::tool("uname", &[]);
        c.arg("-m");
        let r = tool::run(c, Duration::from_secs(5))?;
        String::from_utf8_lossy(&r.stdout).trim().to_string()
    };
    let arch = zip_arch(&machine)?;
    let url = format!("https://downloads.rclone.org/rclone-current-linux-{arch}.zip");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .build()
        .into();
    let res = agent.get(&url).call().context("couldn't reach downloads.rclone.org")?;
    let total = res.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let mut body = res.into_body().into_reader();
    // the zip is a few tens of MB: keeping it in memory keeps this simple, and leaves
    // nothing behind in a cache folder
    let mut zip = Vec::new();
    let mut buf = vec![0u8; 256 << 10];
    let mut done = 0u64;
    loop {
        if cancel() {
            bail!("cancelled");
        }
        let n = body.read(&mut buf).context("download")?;
        if n == 0 {
            break;
        }
        zip.extend_from_slice(&buf[..n]);
        done += n as u64;
        progress(InstallProgress::Downloading { done, total: total.max(done) });
    }
    progress(InstallProgress::Unpacking);
    let bin = unpack_binary(&zip)?;
    let dest = user_bin().ok_or_else(|| anyhow!("no home folder to install rclone into"))?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let part = dest.with_extension("part");
    std::fs::write(&part, &bin)?;
    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&part, &dest)?;
    version(&dest)
}

/// The rclone binary out of the downloaded zip (the file called `rclone` under the
/// version folder). Pure; unit-tested through [`install_binary`]'s real downloads only —
/// a hand-made zip is what a test would add here.
fn unpack_binary(zip: &[u8]) -> Result<Vec<u8>> {
    let mut za = zip::ZipArchive::new(std::io::Cursor::new(zip)).context("the download isn't a zip file")?;
    for i in 0..za.len() {
        let mut f = za.by_index(i)?;
        if f.is_dir() {
            continue;
        }
        let name = f.name().context("Couldn't decode a zip entry name")?.to_string();
        if name.ends_with("/rclone") {
            let mut data = Vec::new();
            f.read_to_end(&mut data)?;
            return Ok(data);
        }
    }
    bail!("the download held no rclone binary")
}

/// The package manager command that installs rclone on this distribution, picked from
/// the text of /etc/os-release (pure; unit-tested). `None` for distributions rfiles
/// doesn't know (offer the static binary instead).
pub fn package_install_command(os_release: &str) -> Option<&'static str> {
    let field = |k: &str| {
        os_release
            .lines()
            .find_map(|l| l.split_once('=').filter(|(f, _)| *f == k).map(|(_, v)| v.trim().trim_matches('"').to_lowercase()))
            .unwrap_or_default()
    };
    let all = format!("{} {}", field("ID"), field("ID_LIKE"));
    let has = |n: &str| all.split_whitespace().any(|w| w == n);
    if has("arch") {
        Some("pacman -Sy --noconfirm --needed rclone")
    } else if has("debian") || has("ubuntu") {
        Some("apt-get update -y && apt-get install -y rclone")
    } else if has("fedora") || has("rhel") || has("centos") {
        Some("dnf install -y rclone")
    } else if has("suse") || has("opensuse") {
        Some("zypper --non-interactive install rclone")
    } else if has("alpine") {
        Some("apk add rclone")
    } else {
        None
    }
}

/// Installs rclone through the distribution's package manager: `pkexec` asks the
/// password, and every line the tool prints goes to `output` as it arrives — that's the
/// progress the user sees (package managers show phases, not percentages). Blocks until
/// the install is through; worker threads.
pub fn install_package(output: &(dyn Fn(String) + Send + Sync)) -> Result<()> {
    let cmd = package_install_command(&std::fs::read_to_string("/etc/os-release").unwrap_or_default())
        .ok_or_else(|| anyhow!("this distribution's package manager isn't one rfiles knows — install rclone by hand, or use the rclone.org binary"))?;
    // root's PATH under pkexec doesn't always hold the package manager, and its locale
    // would hide the English progress words from the parsing above
    let script = format!("export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; export LANG=C; {cmd}");
    let mut c = sandbox::tool("pkexec", &[]);
    c.args(["/bin/sh", "-c", &script]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = c.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => anyhow!("pkexec isn't installed — install rclone by hand"),
        _ => anyhow!("couldn't start pkexec: {e}"),
    })?;
    // both pipes are drained while waiting, lines handed to `output` as they arrive
    let status = std::thread::scope(|s| {
        if let Some(out) = child.stdout.take() {
            s.spawn(move || drain_lines(out, output));
        }
        if let Some(err) = child.stderr.take() {
            s.spawn(move || drain_lines(err, output));
        }
        child.wait()
    })?;
    if !status.success() {
        // a dismissed password prompt ends pkexec with 126
        bail!("the package manager stopped with {status}");
    }
    Ok(())
}

/// Reads `src` line by line, handing every non-blank line to `output` until it ends.
fn drain_lines<R: std::io::Read>(src: R, output: &dyn Fn(String)) {
    let mut rd = std::io::BufReader::new(src);
    let mut line = String::new();
    loop {
        line.clear();
        if rd.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let l = line.trim();
        if !l.is_empty() {
            output(l.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_from_rclone_lines() {
        assert_eq!(parse_version("rclone v1.76.1").as_deref(), Some("1.76.1"));
        assert_eq!(parse_version("rclone v1.67.0-DEV").as_deref(), Some("1.67.0-DEV"));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("no numbers here"), None);
    }

    #[test]
    fn dump_lists_accounts_by_kind() {
        let json = r#"{
            "general": { "token_type": "Bearer" },
            "gdrive": { "type": "drive", "token": "secret" },
            "work": { "type": "sftp", "host": "example.com" },
            "broken": { "nonsense": true }
        }"#;
        let r = parse_dump(json);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].name.as_str(), r[0].kind.as_str()), ("gdrive", "drive"));
        assert_eq!((r[1].name.as_str(), r[1].kind.as_str()), ("work", "sftp"));
        // not even broken JSON is fatal: an empty list, no panic
        assert!(parse_dump("not json").is_empty());
    }

    #[test]
    fn mounts_are_read_from_the_table() {
        let table = "gdrive: /home/tim/GoogleDrive fuse.rclone rw,nosuid 0 0\n\
                     /dev/sda1 / ext4 rw 0 0\n\
                     work:docs /mnt/my\\040docs fuse.rclone rw 0 0\n";
        let m = parse_mounts(table);
        assert_eq!(m.len(), 2);
        assert_eq!((m[0].remote.as_str(), m[0].path.to_str().unwrap()), ("gdrive:", "/home/tim/GoogleDrive"));
        // the octal escape for the space in the mount point
        assert_eq!(m[1].path.to_str().unwrap(), "/mnt/my docs");
    }

    #[test]
    fn unescape_leaves_ordinary_names() {
        assert_eq!(unescape("/home/tim/x"), "/home/tim/x");
        assert_eq!(unescape("a\\134b"), "a\\b");
    }

    #[test]
    fn zip_arch_from_uname() {
        assert_eq!(zip_arch("x86_64").unwrap(), "amd64");
        assert_eq!(zip_arch("aarch64").unwrap(), "arm64");
        assert!(zip_arch("sparc64").is_err());
    }

    #[test]
    fn package_commands_follow_os_release() {
        assert_eq!(package_install_command("ID=cachyos\nID_LIKE=arch\n"), Some("pacman -Sy --noconfirm --needed rclone"));
        assert!(package_install_command("ID=ubuntu\n").unwrap().starts_with("apt-get"));
        assert!(package_install_command("ID=fedora\n").unwrap().starts_with("dnf"));
        assert!(package_install_command("ID=opensuse-tumbleweed\nID_LIKE=suse").unwrap().starts_with("zypper"));
        assert_eq!(package_install_command("ID=wasmos"), None);
    }
}
