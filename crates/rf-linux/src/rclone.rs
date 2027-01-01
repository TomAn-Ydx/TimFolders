//! rclone: the system tool behind cloud folders (Settings → Cloud folders). Every call is
//! a one-shot command — no daemon is run or required: a mounted folder shows up in
//! /proc/mounts as `fuse.rclone` whatever started it, and that alone tells TimFolders which
//! folders are there. Mounts are made with rclone's own `--daemon` flag, so they outlive
//! TimFolders; `fusermount3 -u` stops one again.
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

/// A running rclone mount, from /proc/mounts — including ones started outside TimFolders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// The remote (and folder) it serves, e.g. `gdrive:Photos`.
    pub remote: String,
    /// The folder it is mounted on.
    pub path: PathBuf,
}

/// Which rclone to run: a copy TimFolders installed under `~/.local/bin` wins over the one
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

/// The running rclone mounts (from /proc/mounts, so also ones TimFolders didn't start).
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

/// How a [`run_logged`] run ended: whether rclone succeeded, and the last thing it said
/// that isn't a notice — the failure message for the window to show.
pub struct Logged {
    pub ok: bool,
    pub tail: String,
}

/// Runs rclone with its log streamed into the ring [`auth_url_now`] reads — so a browser
/// sign-in link shows up while rclone waits for it, not only once it's over — and waits
/// for it to finish, killing it when `cancel` is set or `timeout` passes. The arguments
/// carry the account's settings, passwords included: `config create` takes them as
/// `key=value` pairs, and that one call is the whole account — no conversation, no
/// questions back. Blocks on the network and on the user's browser: worker threads only.
pub fn run_logged(bin: &Path, args: &[&str], cancel: &AtomicBool, timeout: Duration) -> Result<Logged> {
    clear_logs();
    let mut c = sandbox::tool(bin, &[]);
    c.args(args);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = c.spawn().context("couldn't start rclone")?;
    let err = child.stderr.take().context("no output from rclone")?;
    // a full stderr pipe would stall rclone: drain it into the ring [`auth_url_now`]
    // reads, keeping the last lines that aren't notices for the failure message
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("rclone-drain".into())
        .spawn(move || {
            let mut reader = std::io::BufReader::new(err);
            let mut line = String::new();
            let mut tail: VecDeque<String> = VecDeque::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let l = line.trim_end().to_string();
                        note_log(&l);
                        tail.push_back(l);
                        while tail.len() > 30 {
                            tail.pop_front();
                        }
                    }
                }
            }
            let tail = tail.iter().filter(|l| !l.is_empty() && !l.contains("NOTICE:")).cloned().collect::<Vec<_>>().join("\n");
            let _ = tx.send(tail);
        })
        .context("no thread to drain rclone")?;
    // wait, watching the cancel flag and the deadline: killing rclone closes its log,
    // and the drain ends with it
    let start = Instant::now();
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("stopped");
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("rclone took too long");
        }
        if let Some(st) = child.try_wait().context("couldn't wait for rclone")? {
            break st;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let tail = rx.recv().unwrap_or_default();
    Ok(Logged { ok: status.success(), tail })
}

/// Deletes an account by name — the one-shot `rclone config delete`, the cleanup for a
/// setup that didn't finish. Non-interactive with a closed stdin (rclone takes the
/// silence as the answer to its confirmation; verified). Blocks briefly: worker threads.
pub fn config_delete(bin: &Path, name: &str) -> Result<()> {
    let mut c = sandbox::tool(bin, &[]);
    c.args(["config", "delete", name]);
    let r = tool::run(c, Duration::from_secs(30))?;
    if !r.ok {
        bail!("{}", explain(&r, &format!("couldn't delete the account {name}")));
    }
    Ok(())
}

/// Everything rclone knows about its backends, option schemas included — the JSON that
/// feeds [`provider_list`], straight off the command line. Blocks briefly: worker threads.
pub fn providers_cli(bin: &Path) -> Result<serde_json::Value> {
    let mut c = sandbox::tool(bin, &[]);
    c.args(["config", "providers"]);
    let r = tool::run(c, Duration::from_secs(30))?;
    if !r.ok {
        bail!("{}", explain(&r, "rclone couldn't list its providers"));
    }
    let v: serde_json::Value = serde_json::from_slice(&r.stdout).context("rclone's provider list isn't JSON")?;
    Ok(wrap_providers(v))
}

/// The command line prints the providers as a bare array; [`provider_list`] reads the
/// setup server's `{"providers": […]}`. Wrap the array so both feed it. Pure; unit-tested.
fn wrap_providers(v: serde_json::Value) -> serde_json::Value {
    if v.is_array() {
        serde_json::json!({ "providers": v })
    } else {
        v
    }
}

/// Mounts `remote_path` (`gdrive:Photos`) on `dir` — rclone's own daemon, so the mount
/// outlives TimFolders; stop it with [`unmount`]. `vfs_cache` is rclone's `--vfs-cache-mode`
/// ("off", "minimal", "writes", "full"; empty for rclone's own default), `extra` is added
/// to the command line as given. Creates the (empty) mount folder; waits until rclone
/// says the mount is up. Blocks — worker threads.
pub fn mount(bin: &Path, remote_path: &str, dir: &Path, vfs_cache: &str, extra: &[String]) -> Result<()> {
    if !remote_path.contains(':') || remote_path.starts_with('-') {
        bail!("{remote_path} isn't a remote: put the account name in front, like drive:Photos");
    }
    std::fs::create_dir_all(dir).with_context(|| format!("couldn't create {}", dir.display()))?;
    let mut c = sandbox::tool(bin, &[]);
    // rclone has no --pid-file: --daemon alone is the whole daemon story, and unmount
    // asks FUSE, so nothing reads a pid file
    c.args(["mount", "--daemon"]);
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

/// Stops the mount on `dir` — one TimFolders started or not (it asks FUSE, not rclone).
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
    bail!("fusermount isn't installed: {} can't be unmounted by TimFolders", dir.display())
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
/// the text of /etc/os-release (pure; unit-tested). `None` for distributions TimFolders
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
        .ok_or_else(|| anyhow!("this distribution's package manager isn't one TimFolders knows — install rclone by hand, or use the rclone.org binary"))?;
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

// ------------------------------------------------------------- remote control
//
// Setting an account up is the one thing the one-shot commands can't do: rclone's config
// wizard is a conversation (host, user, password — then the provider's sign-in, which
// runs a browser and waits). `rclone rcd` puts that conversation on a local HTTP port:
// `config/create` sends the first move, its job comes back with `State` plus a question,
// and `config/update` answers. The answers — passwords included — travel in JSON bodies:
// never in argv, where a `ps` could read them. The daemon listens on loopback only, for
// as long as the wizard lives ([`Daemon`]'s Drop shuts it down), and its replies carry
// live tokens, so they are never logged either.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Instant;

/// What rclone says while the wizard runs, newest last. The sign-in URL for the browser
/// flow only ever appears in its log, so the drain thread keeps the last few hundred
/// lines around for [`auth_url`] — and nothing else reads them.
static RC_LOGS: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();

fn note_log(line: &str) {
    let logs = RC_LOGS.get_or_init(|| Mutex::new(VecDeque::new()));
    if let Ok(mut logs) = logs.lock() {
        logs.push_back(line.to_string());
        while logs.len() > 400 {
            logs.pop_front();
        }
    }
}

/// Forget what rclone said (each wizard starts clean, so an old sign-in link is never
/// offered twice).
pub fn clear_logs() {
    if let Some(logs) = RC_LOGS.get() {
        if let Ok(mut logs) = logs.lock() {
            logs.clear();
        }
    }
}

/// The sign-in link from rclone's log while a browser sign-in is pending
/// ("... go to the following link: <url>"). Pure; unit-tested.
fn auth_url(lines: &[String]) -> Option<String> {
    for line in lines.iter().rev() {
        if let Some(rest) = line.split_once("link: ").map(|(_, r)| r) {
            let url = rest.split_whitespace().next().unwrap_or_default();
            if url.starts_with("http://") || url.starts_with("https://") {
                return Some(url.to_string());
            }
        }
    }
    None
}

/// The pending sign-in link to show next to the "waiting for browser" status, if
/// rclone has printed one.
pub fn auth_url_now() -> Option<String> {
    let logs = RC_LOGS.get()?;
    auth_url(&logs.lock().ok()?.iter().cloned().collect::<Vec<_>>())
}

/// A short-lived `rclone rcd`.
pub struct Daemon {
    child: std::process::Child,
    port: u16,
}

/// The port out of rcd's startup line ("... NOTICE: Serving remote control on
/// http://127.0.0.1:37113/"). Pure; unit-tested.
fn notice_port(line: &str) -> Option<u16> {
    let notice = line.trim_end().split_once("NOTICE")?.1.trim_start().strip_prefix(':')?;
    let address = notice.trim_start().strip_prefix("Serving remote control on ")?;
    let address = address.strip_prefix('[').and_then(|a| a.strip_suffix(']')).unwrap_or(address);
    let digits = address.strip_suffix('/').unwrap_or(address).strip_prefix("http://127.0.0.1:")?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())?
        .filter(|p| *p != 0)
}

/// Starts `rclone rcd` on a loopback port of its choosing and waits for it to say which.
/// Loopback without a password is the same deal as rclone's own `serve rc --rc-no-auth`:
/// only other processes on this machine could talk to it, and only while the wizard is
/// open. Blocks for the moment the port takes — worker threads.
pub fn start_daemon(bin: &Path) -> Result<Daemon> {
    let mut c = sandbox::tool(bin, &[]);
    c.args([
        "rcd",
        "--rc-addr",
        "127.0.0.1:0",
        "--rc-no-auth",
        // INFO, not NOTICE: the browser sign-in link rclone prints is INFO level
        "--log-level",
        "INFO",
        // rclone must not try to ask anything of the terminal behind it: questions come
        // back as jobs for the dialog to ask
        "--ask-password=false",
    ]);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = c.spawn().context("couldn't start rclone's setup server")?;
    let err = child.stderr.take().ok_or_else(|| anyhow!("no output from rclone's setup server"))?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("rclone-rcd".into())
        .spawn(move || {
            let mut reader = std::io::BufReader::new(err);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if let Some(port) = notice_port(&line) {
                            let _ = tx.send(port);
                            break;
                        }
                    }
                }
            }
            // a full stderr pipe would stall rclone: keep draining what it says after,
            // into the ring [`auth_url_now`] reads
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => note_log(line.trim_end()),
                }
            }
        })
        .context("no thread for rclone's setup server")?;
    let port = rx
        .recv_timeout(Duration::from_secs(15))
        .context("rclone's setup server didn't start")?;
    Ok(Daemon { child, port })
}

impl Daemon {
    /// The port to make calls on: workers get this rather than the daemon itself, whose
    /// child handle is not something to move between threads.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Everything rclone knows about its backends: feeds [`provider_list`].
    pub fn providers(&self) -> Result<serde_json::Value> {
        rc(self.port, "config/providers", &serde_json::json!({}))
    }
}

/// One remote-control call: JSON out, JSON back. Replies hold live tokens — never log
/// them, nor anything derived. Blocks; worker threads.
pub fn rc(port: u16, method: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        // RC errors come back as JSON bodies under their status code — read those
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    let url = format!("http://127.0.0.1:{}/{method}", port);
    let res = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .context("rclone's setup server didn't answer")?;
    let code = res.status().as_u16();
    let mut text = String::new();
    res.into_body()
        .as_reader()
        .read_to_string(&mut text)
        .context("rclone's setup server cut its answer short")?;
    let v: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("rclone's setup server answered in words, not JSON ({code})"))?;
    if code != 200 {
        let msg = v.get("error").and_then(|e| e.as_str()).unwrap_or("rclone's setup server refused the call");
        bail!("{msg}");
    }
    Ok(v)
}

/// Runs a method whose work happens in a job: it is sent `_async`, followed to its end,
/// and the job's output comes back. `cancel` stops it early (`Ok(None)`) — including
/// rclone's half-done sign-in listener; `on_tick` runs between polls so a dialog can
/// say "still waiting" (and pick up the sign-in link once rclone prints it). A browser
/// sign-in can take minutes, hence the long leash. Blocks; worker threads.
pub fn rc_job(
    port: u16,
    method: &str,
    body: &serde_json::Value,
    cancel: &AtomicBool,
    on_tick: &dyn Fn(),
) -> Result<Option<serde_json::Value>> {
    let mut body = body.clone();
    body["_async"] = serde_json::json!(true);
    let started = rc(port, method, &body)?;
    let id = started
        .get("jobid")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow!("rclone's setup server didn't start its job"))?;
    let until = Instant::now() + Duration::from_secs(600);
    let mut misses = 0;
    loop {
        on_tick();
        if cancel.load(Ordering::Relaxed) {
            stop_job(port, id);
            return Ok(None);
        }
        if Instant::now() > until {
            stop_job(port, id);
            bail!("timed out waiting for rclone");
        }
        match rc(port, "job/status", &serde_json::json!({ "jobid": id })) {
            Ok(st) => {
                misses = 0;
                // rclone ends a finished job with an empty `error` — that means none
                if let Some(err) = st.get("error").filter(|e| !e.is_null() && e.as_str() != Some("")) {
                    let msg = err
                        .get("error")
                        .and_then(|m| m.as_str())
                        .or_else(|| err.as_str())
                        .unwrap_or("rclone's setup step failed");
                    bail!("{msg}");
                }
                if st.get("finished").and_then(|f| f.as_bool()) == Some(true) {
                    return Ok(Some(st.get("output").cloned().unwrap_or_else(|| serde_json::json!({}))));
                }
            }
            Err(_) => {
                misses += 1;
                if misses >= 3 {
                    bail!("lost touch with rclone's setup server");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

/// Stops a running job, and rclone's sign-in listener too — a browser flow given up on
/// keeps its callback port open until that goes.
fn stop_job(port: u16, id: u64) {
    let _ = rc(port, "job/stop", &serde_json::json!({ "jobid": id }));
    let _ = rc(port, "config/oauthstop", &serde_json::json!({}));
}

/// Forgets an account: a wizard stopped or failed halfway leaves a half-written one
/// behind (`config/create` writes the section as it goes). The error not mattering is
/// the point — the remote may well not exist.
pub fn rc_delete(port: u16, name: &str) {
    let _ = rc(port, "config/delete", &serde_json::json!({ "name": name }));
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A backend rclone can set an account up for ("drive", "ftp", …), with the options its
/// own setup would ask — the add window lays them out as the form's fields.
#[derive(Clone)]
pub struct Provider {
    pub name: String,
    pub description: String,
    pub options: Vec<ProviderOption>,
}

/// One option of a backend's setup form: what rclone calls it, what it defaults to, and
/// how a form should draw it — a secret text box, a tick box, …
#[derive(Clone)]
pub struct ProviderOption {
    pub name: String,
    pub help: String,
    pub default: String,
    pub required: bool,
    pub is_password: bool,
    pub advanced: bool,
    pub hidden: bool,
    /// rclone's own type: "string", "int", "bool", …
    pub kind: String,
    /// The pick-list of an option (`Examples` in rclone's JSON), if it has one — a form
    /// draws these as a dropdown instead of a text box.
    pub choices: Vec<(String, String)>,
}

/// The backends out of `config/providers` (pure; unit-tested): hidden and malformed
/// entries are dropped, rclone's own order kept; each carries its option schema.
pub fn provider_list(reply: &serde_json::Value) -> Vec<Provider> {
    let mut out = Vec::new();
    for p in reply.get("providers").and_then(|p| p.as_array()).into_iter().flatten() {
        let Some(name) = p.get("Name").and_then(|n| n.as_str()) else { continue };
        if name.is_empty()
            || name.contains(':')
            || name.chars().any(char::is_control)
            || p.get("Hide").and_then(|h| h.as_bool()) == Some(true)
            || out.iter().any(|q: &Provider| q.name == name)
        {
            continue;
        }
        let description = p.get("Description").and_then(|d| d.as_str()).filter(|d| !d.is_empty()).unwrap_or(name);
        let options = p.get("Options").and_then(|o| o.as_array()).into_iter().flatten().filter_map(option).collect();
        out.push(Provider { name: name.to_string(), description: description.to_string(), options });
    }
    out
}

/// One option of a backend's form, out of `config/providers`. Pure; unit-tested.
fn option(o: &serde_json::Value) -> Option<ProviderOption> {
    let name = o.get("Name").and_then(|n| n.as_str()).filter(|n| !n.is_empty())?;
    let default = o
        .get("DefaultStr")
        .and_then(|d| d.as_str())
        .map(str::to_string)
        .or_else(|| scalar(o.get("Default")))
        .unwrap_or_default();
    let hidden = match o.get("Hide") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(v) => v.as_u64().is_some_and(|h| h != 0),
        None => false,
    };
    Some(ProviderOption {
        name: name.to_string(),
        help: o.get("Help").and_then(|h| h.as_str()).unwrap_or_default().to_string(),
        default,
        required: o.get("Required").and_then(|r| r.as_bool()).unwrap_or(false),
        is_password: o.get("IsPassword").and_then(|r| r.as_bool()).unwrap_or(false),
        advanced: o.get("Advanced").and_then(|r| r.as_bool()).unwrap_or(false),
        hidden,
        kind: o.get("Type").and_then(|t| t.as_str()).unwrap_or("string").to_string(),
        choices: examples(o),
    })
}

/// One question of the setup form: what to ask, and with which widget.
/// The pick-list of an option (`Examples` in rclone's JSON). Pure.
fn examples(o: &serde_json::Value) -> Vec<(String, String)> {
    o.get("Examples")
        .and_then(|e| e.as_array())
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let v = scalar(e.get("Value"))?;
            Some((v, e.get("Help").and_then(|h| h.as_str()).unwrap_or_default().to_string()))
        })
        .collect()
}

/// A value rclone stores as a scalar turned into the text a form field shows. Pure.
fn scalar(v: Option<&serde_json::Value>) -> Option<String> {
    match v? {
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// Whether a field deserves a hidden input: rclone's own flag, or a name that says it.
/// (`Sensitive` isn't used for this — it flags hosts too, and typing a host should
/// stay readable.) Pure; unit-tested.
pub fn looks_secret(name: &str, is_password: bool) -> bool {
    is_password
        || ["secret", "password", "pass", "token", "key", "credential"]
            .iter()
            .any(|k| name.contains(k))
}

/// A question from rclone's own setup wizard, mid-create: what it asks, and the answer
/// shape it will accept.
#[derive(Debug, Clone)]
pub struct Question {
    pub name: String,
    pub help: String,
    pub choices: Vec<(String, String)>,
    pub default: String,
    pub required: bool,
    /// Only one of the choices may be answered with.
    pub exclusive: bool,
    pub secret: bool,
    /// What rclone disliked about the previous answer, when this question came back
    /// for a second go.
    pub error: Option<String>,
}

impl Question {
    /// Whether rclone would take `answer`. Pure; unit-tested.
    pub fn valid(&self, answer: &str) -> bool {
        if answer.is_empty() {
            return !self.required && !(self.exclusive && !self.default.is_empty());
        }
        !self.exclusive || self.choices.is_empty() || self.choices.iter().any(|(v, _)| v == answer)
    }
}

/// The wizard's next move from a finished create/update output (pure; unit-tested):
/// `None` = the account is set up, else the opaque state to continue with and the
/// question to ask.
pub fn next_question(output: &serde_json::Value) -> Result<Option<(String, Question)>> {
    let state = output.get("State").and_then(|s| s.as_str()).unwrap_or_default();
    let error = output
        .get("Error")
        .and_then(|e| e.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);
    if state.is_empty() {
        if error.is_some() || output.get("Option").is_some_and(|o| !o.is_null()) {
            bail!("unexpected reply from rclone's setup wizard");
        }
        return Ok(None);
    }
    let opt = output
        .get("Option")
        .filter(|o| !o.is_null())
        .ok_or_else(|| anyhow!("unexpected reply from rclone's setup wizard"))?;
    let name = opt
        .get("Name")
        .and_then(|n| n.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("rclone's setup wizard asked a question without a name"))?;
    let is_bool = opt.get("Type").and_then(|t| t.as_str()) == Some("bool");
    let mut choices = examples(opt);
    // yes/no questions arrive with examples normally; should one come without, a free
    // answer would be invalid, so offer the two words rclone accepts
    if is_bool && choices.is_empty() {
        choices = vec![("true".into(), "Yes".into()), ("false".into(), "No".into())];
    }
    Ok(Some((
        state.to_string(),
        Question {
            name: name.to_string(),
            help: opt.get("Help").and_then(|h| h.as_str()).unwrap_or_default().to_string(),
            secret: looks_secret(name, opt.get("IsPassword").and_then(|p| p.as_bool()) == Some(true)),
            choices,
            default: scalar(opt.get("Default")).or_else(|| scalar(opt.get("DefaultStr"))).unwrap_or_default(),
            required: opt.get("Required").and_then(|r| r.as_bool()) == Some(true),
            exclusive: opt.get("Exclusive").and_then(|e| e.as_bool()) == Some(true) || is_bool,
            error,
        },
    )))
}

/// The body of a wizard round: with no answer it starts the create, with one it
/// continues under that state. `all` asks the backend's own options too (every common
/// one, like rclone's terminal wizard; advanced is declined in the loop), and
/// `nonInteractive` must be on every call — it is what makes rclone return questions
/// and state instead of writing the config and finishing.
pub fn setup_body(name: &str, backend: &str, params: &serde_json::Value, answer: Option<(&str, &str)>) -> serde_json::Value {
    let mut opt = serde_json::json!({ "all": true, "obscure": true, "nonInteractive": true });
    if let Some((state, result)) = answer {
        opt["continue"] = serde_json::json!(true);
        opt["state"] = serde_json::json!(state);
        opt["result"] = serde_json::json!(result);
    }
    let mut body = serde_json::json!({ "name": name, "parameters": params, "opt": opt });
    if answer.is_none() {
        body["type"] = serde_json::json!(backend);
    }
    body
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

    #[test]
    fn rc_port_from_startup_lines() {
        assert_eq!(notice_port("2026/12/26 NOTICE: Serving remote control on http://127.0.0.1:37113/"), Some(37113));
        assert_eq!(notice_port("NOTICE: Serving remote control on http://127.0.0.1:80"), Some(80));
        // the port is random: anything else (or zero) is not it
        assert_eq!(notice_port("NOTICE: Config file is not found"), None);
        assert_eq!(notice_port("Serving remote control on http://example.com:37113/"), None);
        assert_eq!(notice_port("NOTICE: Serving remote control on http://127.0.0.1:0/"), None);
    }

    #[test]
    fn secrets_by_rclone_or_by_name() {
        assert!(looks_secret("pass", true));
        assert!(looks_secret("client_secret", false));
        assert!(looks_secret("bearer_token", false));
        // a host reads fine while typing, however rclone flags it
        assert!(!looks_secret("host", false));
        assert!(!looks_secret("url", false));
    }

    #[test]
    fn provider_list_drops_hidden_and_broken() {
        let reply = serde_json::json!({"providers": [
            {"Name": "ftp", "Description": "FTP"},
            {"Name": "tardigrade", "Description": "Hidden", "Hide": true},
            {"Name": "", "Description": "no name"},
            {"Name": "ftp", "Description": "dupe"},
            {"Name": "s3", "Description": "Amazon S3"}
        ]});
        let list = provider_list(&reply);
        assert_eq!(list.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["ftp", "s3"]);
        assert_eq!(list[1].description, "Amazon S3");
    }

    #[test]
    fn the_cli_provider_array_feeds_the_same_list() {
        // `rclone config providers` prints a bare array; the setup server prints an
        // object — the wrap makes both feed `provider_list` the same way
        let cli = serde_json::json!([{"Name": "ftp", "Description": "FTP", "Options": [{"Name": "host", "Required": true}]}]);
        let list = provider_list(&wrap_providers(cli));
        assert_eq!(list.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["ftp"]);
        assert_eq!(list[0].options[0].name, "host");
        // an object passes through untouched
        let rc = serde_json::json!({"providers": [{"Name": "smb"}]});
        assert_eq!(wrap_providers(rc.clone()), rc);
    }

    #[test]
    fn wizard_moves_from_outputs() {
        // done: no state, no question
        let done = serde_json::json!({"State": "", "Option": null});
        assert!(next_question(&done).unwrap().is_none());
        // a question, with examples and a secret name
        let q = serde_json::json!({"State": "abc=", "Option": {
            "Name": "vendor", "Help": "WebDAV service", "Type": "string", "Required": true, "Exclusive": true,
            "Examples": [{"Value": "nextcloud", "Help": "Nextcloud"}, {"Value": "owncloud"}]
        }});
        let (state, question) = next_question(&q).unwrap().unwrap();
        assert_eq!(state, "abc=");
        assert_eq!((question.name.as_str(), question.default.as_str()), ("vendor", ""));
        assert_eq!(question.choices[0], ("nextcloud".to_string(), "Nextcloud".to_string()));
        assert!(question.exclusive && question.required && !question.secret);
        // a rejected answer comes back flagged, with rclone's reason
        let retry = serde_json::json!({"State": "x", "Error": "not a number", "Option": {"Name": "port", "Type": "int"}});
        let (_, question) = next_question(&retry).unwrap().unwrap();
        assert_eq!(question.error.as_deref(), Some("not a number"));
        // garbled output is an error, not a silent done
        assert!(next_question(&serde_json::json!({"State": "", "Option": {"Name": "x"}})).is_err());
    }

    #[test]
    fn answers_validate_by_shape() {
        let mut q = Question {
            name: "host".into(),
            help: String::new(),
            choices: Vec::new(),
            default: String::new(),
            required: true,
            exclusive: false,
            secret: false,
            error: None,
        };
        assert!(!q.valid(""));
        assert!(q.valid("ftp.example.com"));
        q.required = false;
        q.exclusive = true;
        q.default = "nextcloud".into();
        q.choices = vec![("nextcloud".into(), String::new())];
        // an exclusive question with a default must be answered with a listed choice
        assert!(!q.valid(""));
        assert!(!q.valid("owncloud"));
        assert!(q.valid("nextcloud"));
    }

    #[test]
    fn bodies_start_and_continue() {
        let start = setup_body("work", "ftp", &serde_json::json!({"host": "h"}), None);
        assert_eq!(start["type"], "ftp");
        assert_eq!((start["opt"]["all"].as_bool(), start["opt"]["nonInteractive"].as_bool()), (Some(true), Some(true)));
        assert!(start["opt"].get("state").is_none());
        let next = setup_body("work", "ftp", &serde_json::json!({"host": "h"}), Some(("st", "tim")));
        assert!(next.get("type").is_none());
        assert_eq!(next["opt"]["continue"], true);
        assert_eq!((next["opt"]["state"].as_str(), next["opt"]["result"].as_str()), (Some("st"), Some("tim")));
        // every round needs nonInteractive, not just the first: without it rclone
        // writes the config and answers nothing back
        assert_eq!(next["opt"]["nonInteractive"], true);
    }

    #[test]
    fn sign_in_link_from_log() {
        let lines = vec![
            "2026/12/26 NOTICE: Serving remote control on http://127.0.0.1:1/".into(),
            "If your browser doesn't open automatically go to the following link: http://127.0.0.1:41235/auth?state=abc123".into(),
            "Log in and authorize rclone for access".into(),
        ];
        assert_eq!(auth_url(&lines).as_deref(), Some("http://127.0.0.1:41235/auth?state=abc123"));
        // the newest link wins
        let newer = vec![
            "please go to the following link: http://127.0.0.1:1/auth?state=old".to_string(),
            "Please go to the following link: http://127.0.0.1:2/auth?state=new".to_string(),
        ];
        assert_eq!(auth_url(&newer).as_deref(), Some("http://127.0.0.1:2/auth?state=new"));
        // nothing (yet), and junk after "link:"
        assert_eq!(auth_url(&[]), None);
        assert_eq!(auth_url(&["link: not-a-url".to_string()]), None);
    }
}
