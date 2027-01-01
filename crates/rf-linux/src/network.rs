//! Network locations: shares of a server (`\\server` is not listable with FindFirstFile) and the
//! user's network shortcuts. Blocking and potentially slow (SMB timeouts): off the UI thread.
// Generated from rf-win's public API by a one-off stub generator, then edited by hand.
// Functions return safe defaults until they get a Linux implementation.
use std::path::{Path, PathBuf};
/// `\\server` or `\\server\` (no share part) → `Some("server")`.
pub fn server_root(path: &Path) -> Option<String> {
    let s = path.to_str()?;
    let rest = s.strip_prefix(r"\\")?;
    if rest.starts_with('?') || rest.starts_with('.') {
        return None;
    }
    let rest = rest.trim_end_matches('\\');
    (!rest.is_empty() && !rest.contains('\\')).then(|| rest.to_string())
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    pub name: String,
    pub remark: String,
}
/// Disk shares of `server` (hidden `$` and admin shares excluded).
pub fn shares(_server: &str) -> std::io::Result<Vec<Share>> {
    Err(
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "rf-linux: `shares` is not implemented on Linux yet",
        ),
    )
}
/// Linux: the network bookmarks of KDE (`~/.local/share/user-places.xbel`, Dolphin's places)
/// and GTK (`~/.config/gtk-3.0/bookmarks`): (name, URL). Opening one mounts it
/// (`remote::mount`). KDE Connect device bookmarks (`kdeconnect://…`) are left out: those
/// devices have the sidebar's KDE Connect section of their own and must not also show up
/// under Network.
pub fn network_shortcuts() -> Vec<(String, PathBuf)> {
    let xbel = dirs::data_dir().and_then(|d| std::fs::read_to_string(d.join("user-places.xbel")).ok()).unwrap_or_default();
    let bookmarks = dirs::config_dir().and_then(|c| std::fs::read_to_string(c.join("gtk-3.0/bookmarks")).ok()).unwrap_or_default();
    shortcuts_from(&xbel, &bookmarks)
}

/// The shortcuts in the two bookmark files' contents (KDE's XBEL and GTK's one-per-line
/// `href name`), deduplicated and sorted by name (see [`network_shortcuts`]).
fn shortcuts_from(xbel: &str, bookmarks: &str) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut add = |name: String, href: &str| {
        let Some(url) = crate::remote::to_url(href) else { return };
        // a KDE Connect device belongs under the sidebar's KDE Connect section, not Network
        if url.starts_with("kdeconnect://") {
            return;
        }
        if out.iter().any(|(_, u)| u.as_os_str() == url.as_str()) {
            return;
        }
        let name = if name.trim().is_empty() { url.split_once("://").map_or(url.as_str(), |(_, r)| r).trim_end_matches('/').to_string() } else { name };
        out.push((name, PathBuf::from(url)));
    };
    for (href, title) in xbel_bookmarks(xbel) {
        add(title, &href);
    }
    for line in bookmarks.lines() {
        let (href, name) = line.split_once(' ').unwrap_or((line, ""));
        add(name.to_string(), href);
    }
    out.sort_by(|a, b| rf_core::sort::natural_cmp(&a.0, &b.0));
    out
}

/// A file server on the local network that announces itself (mDNS / DNS-SD, as NAS boxes,
/// Macs and Linux machines running Samba with Avahi do).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    /// The name it announces ("Media NAS").
    pub name: String,
    /// What opens it: `smb://host/` lists its shares.
    pub url: String,
}

/// The service types worth opening as folders, and their URL schemes.
const SERVICES: &[(&str, &str)] = &[
    ("_smb._tcp", "smb"),
    ("_sftp-ssh._tcp", "sftp"),
    ("_webdav._tcp", "dav"),
    ("_webdavs._tcp", "davs"),
    ("_ftp._tcp", "ftp"),
    ("_nfs._tcp", "nfs"),
];

/// The file servers announcing themselves on the local network, through Avahi's
/// `avahi-browse` (it answers from the daemon's cache, in a second or two). Empty when Avahi
/// isn't there. Blocking: off the UI thread.
pub fn discover() -> Vec<Server> {
    let mut c = crate::sandbox::tool("avahi-browse", &[]);
    // -t: stop once the cache is listed, -r: resolve to address and port, -p: parsable
    c.args(["-trp", "-a"]);
    match crate::tool::run(c, std::time::Duration::from_secs(8)) {
        Ok(out) => servers_from_browse(&String::from_utf8_lossy(&out.stdout)),
        Err(e) => {
            log::debug!("avahi-browse: {e:#}");
            Vec::new()
        }
    }
}

/// The servers in `avahi-browse -rp` output: its resolved (`=`) lines, one per service and
/// address. An IPv4 address is preferred (an IPv6 one needs brackets and often a scope).
fn servers_from_browse(text: &str) -> Vec<Server> {
    let mut found: Vec<(Server, String, bool)> = Vec::new();
    for line in text.lines() {
        // =;iface;proto;name;type;domain;host;address;port;txt
        let f: Vec<&str> = line.splitn(10, ';').collect();
        if f.len() < 9 || f[0] != "=" {
            continue;
        }
        let Some((_, scheme)) = SERVICES.iter().find(|(t, _)| *t == f[4]) else { continue };
        let v4 = f[2] == "IPv4";
        let host = if v4 { f[7].to_string() } else { f[6].to_string() };
        let port: u16 = f[8].parse().unwrap_or(0);
        let default_port = match *scheme {
            "smb" => 445,
            "sftp" => 22,
            "dav" => 80,
            "davs" => 443,
            "ftp" => 21,
            _ => 0,
        };
        let port = if port == 0 || port == default_port || *scheme == "smb" || *scheme == "nfs" { String::new() } else { format!(":{port}") };
        let txt = f.get(9).copied().unwrap_or("");
        let path = txt_value(txt, "path").map(|p| p.trim_matches('/').to_string()).filter(|p| !p.is_empty()).map(|p| format!("{p}/")).unwrap_or_default();
        let name = unescape(f[3]);
        let url = format!("{scheme}://{host}{port}/{path}");
        let key = format!("{}|{name}", f[4]);
        match found.iter_mut().find(|(_, k, _)| *k == key) {
            // the IPv4 answer wins over an IPv6 one for the same service
            Some(slot) if !slot.2 && v4 => *slot = (Server { name, url }, key, v4),
            Some(_) => {}
            None => found.push((Server { name, url }, key, v4)),
        }
    }
    let mut out: Vec<Server> = found.into_iter().map(|(s, _, _)| s).collect();
    out.sort_by(|a, b| rf_core::sort::natural_cmp(&a.name, &b.name).then(a.url.cmp(&b.url)));
    out
}

/// avahi-browse escapes names: `\032` is byte 32 (decimal), `\.` a dot.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            out.push(s[i + 1..i + 4].parse::<u16>().ok().and_then(|n| u8::try_from(n).ok()).unwrap_or(b'?'));
            i += 4;
        } else if b[i] == b'\\' && i + 1 < b.len() {
            out.push(b[i + 1]);
            i += 2;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A TXT record's value (`"path=/share" "u=me"`).
fn txt_value(txt: &str, key: &str) -> Option<String> {
    txt.split('"').skip(1).step_by(2).find_map(|kv| kv.strip_prefix(key)?.strip_prefix('=').map(str::to_string))
}

/// (href, title) of each `<bookmark>` in an XBEL file (enough of XML for KDE's places).
fn xbel_bookmarks(xml: &str) -> Vec<(String, String)> {
    xml.split("<bookmark ")
        .skip(1)
        .filter_map(|item| {
            let item = item.split("</bookmark>").next()?;
            let (_, r) = item.split_once("href=\"")?;
            let href = xbel_unescape(r.split_once('"')?.0);
            let title = item.split_once("<title>").and_then(|(_, r)| r.split_once("</title>")).map(|(t, _)| xbel_unescape(t)).unwrap_or_default();
            Some((href, title))
        })
        .collect()
}

fn xbel_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// The XBEL contents without the `<bookmark>` entries whose href `same` accepts.
fn drop_xbel_bookmarks(xml: &str, same: &dyn Fn(&str) -> bool) -> (String, bool) {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    let mut removed = false;
    while let Some(i) = rest.find("<bookmark ") {
        let Some(j) = rest[i..].find("</bookmark>") else {
            out.push_str(&rest[i..]);
            break;
        };
        let end = i + j + "</bookmark>".len();
        let href = rest[i..end].split_once("href=\"").and_then(|(_, r)| r.split_once('"')).map_or("", |(h, _)| h);
        if same(&xbel_unescape(href)) {
            out.push_str(&rest[..i]);
            removed = true;
        } else {
            out.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    (out, removed)
}

fn xbel_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The XBEL contents with the `<bookmark>` of `url`'s title replaced by `new_name` (a
/// bookmark without a title gets one).
fn rename_xbel_bookmarks(xml: &str, url: &str, new_name: &str) -> (String, bool) {
    let same = |href: &str| crate::remote::to_url(href).is_some_and(|u| u.trim_end_matches('/') == url.trim_end_matches('/'));
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    let mut renamed = false;
    while let Some(i) = rest.find("<bookmark ") {
        let Some(j) = rest[i..].find("</bookmark>") else {
            out.push_str(&rest[i..]);
            break;
        };
        let end = i + j + "</bookmark>".len();
        let block = &rest[i..end];
        let href = block.split_once("href=\"").and_then(|(_, r)| r.split_once('"')).map_or("", |(h, _)| h);
        if same(&xbel_unescape(href)) {
            let esc = xbel_escape(new_name);
            let block = match block.split_once("<title>").and_then(|(b, a)| a.split_once("</title>").map(|(_, t)| (b, t))) {
                Some((before, tail)) => format!("{before}<title>{esc}</title>{tail}"),
                None => match block.split_once('>') {
                    Some((open, tail)) => format!("{open}><title>{esc}</title>{tail}"),
                    None => block.to_string(),
                },
            };
            out.push_str(&rest[..i]);
            out.push_str(&block);
            renamed = true;
        } else {
            out.push_str(&rest[..end]);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    (out, renamed)
}

/// Renames the bookmark of `url` in the desktop's network bookmark files (the title in KDE's
/// `user-places.xbel`, the name after the href in GTK's `bookmarks`), so the sidebar's Network
/// section and every other app show the new name. True when either file held it.
pub fn rename_bookmark(url: &str, new_name: &str) -> std::io::Result<bool> {
    let same = |href: &str| crate::remote::to_url(href).is_some_and(|u| u.trim_end_matches('/') == url.trim_end_matches('/'));
    let mut renamed = false;
    if let Some(p) = dirs::data_dir().map(|d| d.join("user-places.xbel")) {
        if let Ok(xml) = std::fs::read_to_string(&p) {
            let (out, had) = rename_xbel_bookmarks(&xml, url, new_name);
            if had {
                std::fs::write(&p, out)?;
                renamed = true;
            }
        }
    }
    if let Some(p) = dirs::config_dir().map(|c| c.join("gtk-3.0/bookmarks")) {
        if let Ok(text) = std::fs::read_to_string(&p) {
            let lines: Vec<&str> = text.lines().collect();
            let out: Vec<String> = lines
                .iter()
                .map(|l| {
                    let href = l.split_once(' ').map_or(*l, |(h, _)| h);
                    if same(href) { format!("{href} {new_name}") } else { l.to_string() }
                })
                .collect();
            if out.iter().zip(lines.iter()).any(|(o, l)| o != l) {
                std::fs::write(&p, format!("{}\n", out.join("\n")))?;
                renamed = true;
            }
        }
    }
    Ok(renamed)
}

fn href_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;")
}

/// The XBEL contents with a `<bookmark>` for `url` under `name` added just before `</xbel>`
/// (appended when the file has no closing tag).
fn add_xbel_bookmark(xml: &str, url: &str, name: &str) -> String {
    let entry = format!(r#" <bookmark href="{}"><title>{}</title></bookmark>"#, href_escape(url), xbel_escape(name));
    match xml.find("</xbel>") {
        Some(i) => format!("{}{entry}\n{}", &xml[..i], &xml[i..]),
        None => format!("{}\n{entry}\n", xml.trim_end()),
    }
}

/// Adds `url` as a network bookmark under `name` to the desktop's bookmark files — the very
/// files Dolphin's "Add a network location" writes to (KDE's `user-places.xbel`, GTK's
/// `bookmarks`) — so the location shows everywhere and stays across sessions. True when a new
/// bookmark was written; false when the URL is bookmarked already (its title stays, Properties
/// renames it). Neither file there yet: KDE's is started with this bookmark alone.
pub fn add_bookmark(url: &str, name: &str) -> std::io::Result<bool> {
    let same = |href: &str| crate::remote::to_url(href).is_some_and(|u| u.trim_end_matches('/') == url.trim_end_matches('/'));
    let xbel_path = dirs::data_dir().map(|d| d.join("user-places.xbel"));
    if let Some(p) = &xbel_path
        && let Ok(xml) = std::fs::read_to_string(p)
    {
        if xbel_bookmarks(&xml).iter().any(|(h, _)| same(h)) {
            return Ok(false);
        }
        std::fs::write(p, add_xbel_bookmark(&xml, url, name))?;
        return Ok(true);
    }
    if let Some(p) = dirs::config_dir().map(|c| c.join("gtk-3.0/bookmarks"))
        && let Ok(text) = std::fs::read_to_string(&p)
    {
        if text.lines().any(|l| same(l.split_once(' ').map_or(l, |(h, _)| h))) {
            return Ok(false);
        }
        let mut out = text;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("{url} {name}\n"));
        std::fs::write(&p, out)?;
        return Ok(true);
    }
    // neither file: start KDE's with this bookmark alone (Dolphin reads it from there)
    if let Some(p) = xbel_path.filter(|p| !p.exists()) {
        let entry = format!(r#" <bookmark href="{}"><title>{}</title></bookmark>"#, href_escape(url), xbel_escape(name));
        std::fs::write(&p, format!("<!DOCTYPE xbel>\n<xbel version=\"1.0\">\n{entry}\n</xbel>\n"))?;
        return Ok(true);
    }
    Ok(false)
}

/// Removes the bookmark of `url` from the desktop's network bookmark files (KDE's
/// `user-places.xbel`, Dolphin's places; GTK's `bookmarks`), so the location is gone from
/// Network everywhere, not just here. True when either file held it.
pub fn remove_bookmark(url: &str) -> std::io::Result<bool> {
    let same = |href: &str| crate::remote::to_url(href).is_some_and(|u| u.trim_end_matches('/') == url.trim_end_matches('/'));
    let mut removed = false;
    if let Some(p) = dirs::data_dir().map(|d| d.join("user-places.xbel")) {
        if let Ok(xml) = std::fs::read_to_string(&p) {
            let (out, had) = drop_xbel_bookmarks(&xml, &same);
            if had {
                std::fs::write(&p, out)?;
                removed = true;
            }
        }
    }
    if let Some(p) = dirs::config_dir().map(|c| c.join("gtk-3.0/bookmarks")) {
        if let Ok(text) = std::fs::read_to_string(&p) {
            let lines: Vec<&str> = text.lines().collect();
            let keep: Vec<&str> = lines
                .iter()
                .copied()
                .filter(|l| {
                    let href = l.split_once(' ').map_or(*l, |(h, _)| h);
                    !same(href)
                })
                .collect();
            if keep.len() != lines.len() {
                std::fs::write(&p, format!("{}\n", keep.join("\n")))?;
                removed = true;
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    #[test]
    fn kde_places() {
        let xml = r#"<xbel><bookmark href="file:///home/me"><title>Home</title></bookmark>
            <bookmark href="smb://nas/media"><title>Films &amp; TV</title><info/></bookmark>
            <bookmark href="remote:/"><title>Network</title></bookmark></xbel>"#;
        let b = super::xbel_bookmarks(xml);
        assert_eq!(b.len(), 3);
        assert_eq!(b[1], ("smb://nas/media".to_string(), "Films & TV".to_string()));
        // only network ones become shortcuts
        assert!(crate::remote::to_url(&b[0].0).is_none() && crate::remote::to_url(&b[2].0).is_none());
    }

    #[test]
    fn kdeconnect_bookmarks_stay_out_of_network() {
        // KDE puts a paired device's bookmark in user-places.xbel too; it belongs to the
        // sidebar's KDE Connect section, so it must not become a Network shortcut
        let xbel = r#"<xbel><bookmark href="smb://nas/media"><title>Films</title></bookmark>
            <bookmark href="kdeconnect://b0d81c3c6b914a0593a81c6e59161a8e/"><title>HONOR 400</title></bookmark></xbel>"#;
        let s = super::shortcuts_from(xbel, "kdeconnect://b0d81c3c6b914a0593a81c6e59161a8e HONOR 400\nsmb://nas/photos Photos\n");
        assert_eq!(s.len(), 2);
        assert_eq!(s[0], ("Films".to_string(), std::path::PathBuf::from("smb://nas/media")));
        assert_eq!(s[1], ("Photos".to_string(), std::path::PathBuf::from("smb://nas/photos")));
    }

    #[test]
    fn drops_the_bookmark_it_finds_and_keeps_the_rest() {
        let xml = r#"<xbel><bookmark href="smb://nas/media"><title>Films</title></bookmark>
<bookmark href="smb://nas/other"><title>Other</title></bookmark></xbel>"#;
        let (out, had) = super::drop_xbel_bookmarks(xml, &|h| crate::remote::to_url(h).is_some_and(|u| u == "smb://nas/media"));
        assert!(had);
        assert!(!out.contains("media"));
        assert!(out.contains("Other"));
        // the remainder still parses to exactly the other bookmark
        assert_eq!(super::xbel_bookmarks(&out).len(), 1);
        // nothing matching: unchanged
        let (out2, had2) = super::drop_xbel_bookmarks(xml, &|_| false);
        assert!(!had2);
        assert_eq!(out2, xml);
    }

    #[test]
    fn renames_the_bookmark_it_finds() {
        let xml = r#"<xbel><bookmark href="smb://nas/media"><title>Films</title></bookmark>
<bookmark href="smb://nas/other"><title>Other</title></bookmark></xbel>"#;
        let (out, had) = super::rename_xbel_bookmarks(xml, "smb://nas/media", "My & Co");
        assert!(had);
        assert!(out.contains("<title>My &amp; Co</title>"));
        assert!(!out.contains("Films"));
        assert!(out.contains("Other"));
        // the renamed file still parses, with the new title
        let b = super::xbel_bookmarks(&out);
        assert_eq!(b[0], ("smb://nas/media".to_string(), "My & Co".to_string()));
        // a bookmark without a title gets one
        let (out2, had2) = super::rename_xbel_bookmarks(r#"<xbel><bookmark href="smb://nas/x"></bookmark></xbel>"#, "smb://nas/x", "X");
        assert!(had2);
        assert!(out2.contains("<title>X</title>"));
        assert_eq!(super::xbel_bookmarks(&out2)[0], ("smb://nas/x".to_string(), "X".to_string()));
    }

    #[test]
    fn adds_the_bookmark_to_the_places_file() {
        let xml = r#"<xbel><bookmark href="smb://nas/media"><title>Films</title></bookmark>
</xbel>"#;
        let out = super::add_xbel_bookmark(xml, "smb://nas/photos", "My & Co");
        // the new bookmark is in, the old one kept, and the file still parses to both
        let b = super::xbel_bookmarks(&out);
        assert_eq!(b.len(), 2);
        assert_eq!(b[1], ("smb://nas/photos".to_string(), "My & Co".to_string()));
        assert!(out.contains("<title>Films</title>"));
        // a URL with nothing else in the file
        let out2 = super::add_xbel_bookmark("<xbel></xbel>", "smb://nas/x", "X");
        assert_eq!(super::xbel_bookmarks(&out2).len(), 1);
        // and it shows as a shortcut once read back
        let s = super::shortcuts_from(&out, "");
        assert!(s.iter().any(|(n, u)| n == "My & Co" && u == std::path::Path::new("smb://nas/photos")));
    }

    #[test]
    fn browsed_servers() {
        let text = "+;enp5s0;IPv4;Media\\032NAS;_smb._tcp;local
=;enp5s0;IPv6;Media\\032NAS;_smb._tcp;local;nas.local;fe80::1;445;
=;enp5s0;IPv4;Media\\032NAS;_smb._tcp;local;nas.local;10.0.0.9;445;
=;enp5s0;IPv4;box;_sftp-ssh._tcp;local;box.local;10.0.0.5;2222;
=;enp5s0;IPv6;cloud;_webdavs._tcp;local;cloud.local;fd00::5;443;\"path=/remote.php/webdav/\" \"u=x\"
=;enp5s0;IPv4;Printer;_ipp._tcp;local;p.local;10.0.0.7;631;
";
        let s = super::servers_from_browse(text);
        let got: Vec<(&str, &str)> = s.iter().map(|s| (s.name.as_str(), s.url.as_str())).collect();
        assert_eq!(
            got,
            [("box", "sftp://10.0.0.5:2222/"), ("cloud", "davs://cloud.local/remote.php/webdav/"), ("Media NAS", "smb://10.0.0.9/")]
        );
        assert_eq!(super::unescape("a\\.b\\092c"), "a.b\\c");
    }
}

/// Windows' own "Map network drive" dialog (drive letter, folder, reconnect at sign-in,
/// other credentials). Modal to `owner`; returns when it closes.
pub fn map_drive_dialog(_owner: isize) {}
/// Windows' "Disconnect network drive" dialog.
pub fn disconnect_drive_dialog(_owner: isize) {}
