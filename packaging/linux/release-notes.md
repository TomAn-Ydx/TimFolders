First release as **TimFolders**: the same file manager as rfiles 0.18.0 under its own name, with its own icons, packages and settings folder — and an install under an older name keeps its settings and folder history.

## What's new since rfiles 0.18.0

- **The name.** The app, its binary (`timfolders`), its settings folder (`~/.config/timfolders`), its desktop entry, menu entries, About page and every package carry the TimFolders name.
- **Your settings follow.** On first run TimFolders copies the settings and the folder history of an older name (`~/.config/rfiles`, `~/.local/share/rfiles`) into its own folders, once.
- **New icons.** A new folder icon in light and dark, for the taskbar, the tray and the packages.
- **Packages.** The `.deb`, `.rpm`, Arch and Flatpak packages are rebuilt under the new name; installing one takes the old package's place, so there is a single file manager.

## Fixes

Everything rfiles 0.18.0 fixed is in here: safer copying through links, a trash that empties read-only folders, names that sort and number the way the list shows them, and the round of Linux fixes from upstream (theme folders, text size, batch rename in list order, and the fixes listed in the release notes below).

**Updating:** from an rfiles package, install the TimFolders package below — it takes the old one's place and your settings carry over. From a source build, the old settings move on their own at first start.

## Install

Cut-and-paste, one line per system — each downloads the package and installs it. On ARM machines (Raspberry Pi and the like) use the `_arm64.deb`, `.aarch64.rpm` or `.aarch64.flatpak` files instead.

**Debian 12+, Ubuntu 22.04+ and other .deb systems**

```sh
wget https://github.com/TomAn-Ydx/TimFolders/releases/download/v0.1.0/timfolders_0.1.0-1_amd64.deb && sudo apt install ./timfolders_0.1.0-1_amd64.deb
```

**Fedora**

```sh
wget https://github.com/TomAn-Ydx/TimFolders/releases/download/v0.1.0/timfolders-0.1.0-1.x86_64.rpm && sudo dnf install ./timfolders-0.1.0-1.x86_64.rpm
```

**openSUSE**

```sh
wget https://github.com/TomAn-Ydx/TimFolders/releases/download/v0.1.0/timfolders-0.1.0-1.x86_64.rpm && sudo zypper install ./timfolders-0.1.0-1.x86_64.rpm
```

**Arch, CachyOS, Manjaro** — the package name carries the commit (`timfolders-git-0.1.0.r…`): download the `timfolders-git-…-x86_64.pkg.tar.zst` from the assets below, then

```sh
sudo pacman -U ./timfolders-git-*.pkg.tar.zst
```

**Any distribution (Flatpak)**

```sh
wget https://github.com/TomAn-Ydx/TimFolders/releases/download/v0.1.0/timfolders-0.1.0-x86_64.flatpak && flatpak install --user ./timfolders-0.1.0-x86_64.flatpak
```

Optional extras for previews and drives: poppler (PDFs), libavif / libheif tools (AVIF, HEIC), LibRaw (camera RAW), FFmpeg (older video formats), udisks2 (mounting drives), kio-fuse or gvfs (network locations), git (git status). The [README](https://github.com/TomAn-Ydx/TimFolders#optional-extras) lists the package names for each distribution.

There is no Windows build. For Windows, use [upstream rustyfiles](https://github.com/gelenmedya/rustyfiles/releases).