Theme folders of your own, a text size setting, and a round of Linux fixes from upstream: safer copying, a trash that empties, and names that sort and number the way the list shows them.

## What's new since 0.17.0

- **Theme folders.** Settings → Appearance → Theme folder picks a theme from `~/.config/rfiles/themes/`. A theme's `theme.toml` sets dark and light colours and can set a font and a text size. Its `icons/` folder holds pictures for folders, files and file types, and its `fonts/` folder can hold a font that isn't installed. "Read the theme folder again" shows edits at once. `docs/themes.md` describes the format, with Solarized as the example.
- **Text size.** Settings → Appearance → Text size (87 to 125 percent) sizes every rfiles window. A theme's own size wins while it is chosen.
- **Batch rename in list order.** Commands take the selection in the order the list shows it, so numbered files are renamed 1, 2, 10 and not 1, 10, 2.
- **Settings tabs** come back as Settings after a restart, not as Home.
- **Memory.** rfiles caps glibc's malloc arenas and hands idle memory back to the system.

## Fixes

- Copying a folder through a link into itself is refused, and moving items through a link to the folder they are already in leaves them in place. Before, choosing Replace there could delete them.
- A private folder stays private while it is copied.
- A named pipe, socket or device inside a folder no longer hangs a copy. It is left out and named, and the rest is copied.
- Files with very long names can be copied, replaced, kept both, and moved to the trash and back.
- Emptying the trash removes read-only folders, such as Go's module cache.
- Names with accented Latin letters (Vietnamese, French, German) sort by their letter instead of after z.
- A RAR set named in capitals (`OLD.RAR`, `OLD.R00`) is found with all its parts.
- Menus no longer show stray separators where rows are turned off.
- An empty `XDG_DATA_DIRS` or `LC_ALL` counts as not set, so theme sounds and the app's language still work.
- Programs that need a terminal start correctly in xfce4-terminal and wezterm.

**Updating:** from 0.8.0 or newer, Settings → About → Install (or the dot on Settings, or the status bar's "rfiles 0.18.0 available"). From 0.7.0 or older, install by hand once as below.

## Install

| System | File | Command |
| --- | --- | --- |
| Debian 12+, Ubuntu 22.04+ | `rfiles_…_amd64.deb` / `_arm64.deb` | `sudo apt install ./rfiles_*.deb` |
| Fedora | `rfiles-….x86_64.rpm` / `.aarch64.rpm` | `sudo dnf install ./rfiles-*.rpm` |
| openSUSE | the same `.rpm` | `sudo zypper install ./rfiles-*.rpm` |
| Arch, CachyOS, Manjaro | `rfiles-git-…-x86_64.pkg.tar.zst` | `sudo pacman -U ./rfiles-git-*.pkg.tar.zst` |
| Any distribution | `rfiles-….x86_64.flatpak` / `.aarch64.flatpak` | `flatpak install --user ./rfiles-*.flatpak` |

Optional extras for previews and drives: poppler (PDFs), libavif / libheif tools (AVIF, HEIC), LibRaw (camera RAW), FFmpeg (older video formats), udisks2 (mounting drives), kio-fuse or gvfs (network locations), git (git status). The [README](https://github.com/benjaminfenech/rfiles#optional-extras) lists the package names for each distribution.

There is no Windows build. For Windows, use [upstream rustyfiles](https://github.com/gelenmedya/rustyfiles/releases).
