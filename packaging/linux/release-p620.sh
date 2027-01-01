#!/usr/bin/env bash
# Cuts a TimFolders release ON P620 (Tim's rule, 2027-01-01) — not in GitHub Actions.
#
#   packaging/linux/release-p620.sh <tag>        e.g. v0.2.0
#   packaging/linux/release-p620.sh --build-only <tag>
#
# What it does, in order:
#   1. checks the tree (clean, on main, pushed to the fork — the tag has to exist there)
#   2. builds the .deb and .rpm INSIDE an ubuntu:22.04 docker container, so the binaries
#      carry the glibc 2.35 baseline (P620's own glibc is far newer)
#   3. builds the Arch package with makepkg from this checkout (native, Arch glibc)
#   4. builds the Flatpak bundle with flatpak-builder (the runtime ships its own glibc)
#   5. writes SHA256SUMS and signs it with the TimFolders key (Ed25519, raw)
#   6. generates the release body from packaging/linux/release-notes.md, with the exact
#      asset names filled in, and publishes draft → assets → published via the API
#
# Needs on P620: docker, makepkg, flatpak + flatpak-builder with the 26.08 runtimes
# installed, cargo, git, openssl, python3. The signing key at
# ~/.local/share/timfolders/release-key.pem and a GitHub token at
# ~/.config/timfolders/github-pat (both chmod 600) — or $TIMFOLDERS_SIGNING_KEY_FILE /
# $GITHUB_TOKEN. Everything lands in dist/ and can be inspected before --no-publish.
#
# The GitHub workflows (.github/workflows/linux-*.yml) stay in the repo as a fallback;
# a release is cut here, by running this script, not by pushing packaging/linux/RELEASE.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
REPO=$PWD
TAG=${1:-}
PUBLISH=yes
if [ "$TAG" = "--build-only" ] || [ "$TAG" = "--no-publish" ]; then
  PUBLISH=no
  TAG=${2:-}
fi
[ -n "$TAG" ] || { echo "usage: $0 [--build-only] <tag>   e.g. $0 v0.2.0" >&2; exit 2; }
case $TAG in v[0-9]*) ;; *) echo "the tag must look like v0.2.0" >&2; exit 2 ;; esac
VER=${TAG#v}

# the repo the releases go to, from the fork remote
SLUG=$(git remote get-url fork | sed -E 's#^git@github.com:##; s#\.git$##')
[ -n "$SLUG" ] || { echo "cannot read the fork remote" >&2; exit 1; }

say() { printf '\n=== %s\n' "$*"; }
need() { command -v "$1" >/dev/null || { echo "missing $1 — see docs/P620-WORKFLOW.md" >&2; exit 1; }; }

# ---------------------------------------------------------------- 1. the tree
say "checking the tree"
for t in git docker makepkg flatpak flatpak-builder openssl python3 cargo; do need "$t"; done
[ "$(uname -m)" = x86_64 ] || { echo "releases are x86_64-only; run this on P620" >&2; exit 1; }
git fetch -q fork main
git status --porcelain | grep -q . && { echo "the tree has uncommitted changes" >&2; exit 1; }
HEAD_SHA=$(git rev-parse HEAD)
if [ "$HEAD_SHA" != "$(git rev-parse fork/main)" ]; then
  echo "HEAD is not fork/main — push the commit you want to release first" >&2
  echo "  (the tag and the release are created on GitHub, from a pushed commit)" >&2
  exit 1
fi
CARGO_VER=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
[ "$CARGO_VER" = "$VER" ] || {
  echo "Cargo.toml says $CARGO_VER but the tag is $TAG — bump the workspace version first" >&2
  exit 1
}
COMMITS=$(git rev-list --count HEAD)
SHORT=$(git rev-parse --short=7 HEAD)
ARCH_PKG="timfolders-git-${VER}.r${COMMITS}.g${SHORT}-1-x86_64.pkg.tar.zst"
DEB="timfolders_${VER}-1_amd64.deb"
RPM="timfolders-${VER}-1.x86_64.rpm"
FLATPAK="timfolders-${VER}-x86_64.flatpak"
echo "releasing $TAG ($VER) at $SHORT ($COMMITS commits) of $SLUG"
if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
  echo "the tag $TAG already exists locally — delete it or pick another" >&2
  exit 1
fi

mkdir -p dist
rm -f dist/"$DEB" dist/"$RPM" dist/"$ARCH_PKG" dist/"$FLATPAK" dist/SHA256SUMS dist/SHA256SUMS.sig

# tag locally BEFORE building: version.sh prints the tag's version (0.1.0), but without
# a tag it falls back to 0.1.0+gitN.gsha and the packages get the wrong names. The tag
# goes to GitHub in the publish step below; a failed run leaves it local (delete to retry).
git tag "$TAG" "$HEAD_SHA"

# ------------------------------------------------- 2. .deb and .rpm in a container
# ubuntu:22.04 (glibc 2.35) with the same packages the CI installs; the cargo and
# rustup caches live in docker volumes so repeat releases only compile the diff.
say "building the .deb and .rpm in ubuntu:22.04"
docker run --rm \
  -v "$REPO:$REPO" -w "$REPO" \
  -v timfolders-cargo:/cargo -v timfolders-rustup:/rustup \
  -e CARGO_HOME=/cargo -e RUSTUP_HOME=/rustup \
  -e HOST_UID=$(id -u) -e HOST_GID=$(id -g) \
  ubuntu:22.04 bash -euo pipefail -c '
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -qq --no-install-recommends \
      ca-certificates curl git binutils build-essential pkg-config \
      libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libwayland-dev \
      libfontconfig1-dev libfreetype-dev libasound2-dev
    git config --global --add safe.directory "'"$REPO"'"
    export PATH=/cargo/bin:$PATH
    if [ ! -x /cargo/bin/rustc ]; then
      curl -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal
    fi
    if ! command -v nfpm >/dev/null; then
      base=https://github.com/goreleaser/nfpm/releases/download/v2.48.0
      file=nfpm_2.48.0_Linux_x86_64.tar.gz
      curl -fsSLO "$base/$file"
      curl -fsSL "$base/checksums.txt" | grep " $file\$" | sha256sum -c -
      tar -xzf "$file" -C /usr/local/bin nfpm
      rm -f "$file"   # the tree has to stay clean for the next release run
    fi
    # its own target dir: P620-native and container builds must not chase each other
    CARGO_TARGET_DIR=target/ubuntu2204 cargo build --locked --release -p rf-app --bins
    packaging/linux/build-packages.sh target/ubuntu2204/release
    # the container runs as root; hand dist/ back to the user who has to sign and upload it
    chown -R "$HOST_UID:$HOST_GID" dist
  '
[ -f "dist/$DEB" ] && [ -f "dist/$RPM" ] || { echo "the container build did not produce both packages" >&2; exit 1; }

# ------------------------------------------------------------- 3. Arch package
# makepkg builds from this checkout (RFILES_SOURCE), like the CI job does; the binary
# links P620's glibc, which is right — the package is for Arch, not for old distros.
say "building the Arch package"
(
  cd packaging/arch
  rm -rf src pkg "$REPO/dist/$ARCH_PKG"
  RFILES_SOURCE="git+file://$REPO#commit=$HEAD_SHA" makepkg --noconfirm
  cp timfolders-git-[0-9]*.pkg.tar.zst "$REPO/dist/$ARCH_PKG"
)
[ -f "dist/$ARCH_PKG" ] || { echo "makepkg did not produce $ARCH_PKG" >&2; exit 1; }

# --------------------------------------------------------------- 4. Flatpak
say "building the Flatpak bundle"
rm -rf repo build-flatpak
flatpak-builder --disable-rofiles-fuse --force-clean \
  --repo=repo build-flatpak packaging/flatpak/io.github.TomAnYdx.TimFolders.yml
flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
  repo "dist/$FLATPAK" io.github.TomAnYdx.TimFolders
rm -rf repo build-flatpak

# ------------------------------------------------------- 5. SHA256SUMS + signature
say "signing SHA256SUMS"
KEY=${TIMFOLDERS_SIGNING_KEY_FILE:-$HOME/.local/share/timfolders/release-key.pem}
[ -r "$KEY" ] || { echo "no signing key at $KEY" >&2; exit 1; }
(
  cd dist
  sha256sum "$DEB" "$RPM" "$ARCH_PKG" "$FLATPAK" > SHA256SUMS
  # raw Ed25519, the scheme the app's updater and CI verify against the embedded pubkey
  openssl pkeyutl -sign -rawin -inkey "$KEY" -in SHA256SUMS -out SHA256SUMS.sig
  openssl pkeyutl -verify -pubin -inkey packaging/linux/release-key.pub.pem \
    -rawin -in SHA256SUMS -sigfile SHA256SUMS.sig
)

ls -l dist/

# ------------------------------------------------------------ 6. the release body
say "writing the release body"
python3 - "$TAG" "$VER" "$ARCH_PKG" <<'EOF'
import re, sys
tag, ver, arch_pkg = sys.argv[1:4]
body = open("packaging/linux/release-notes.md").read()
# the template carries the previous release's names; make this release's exact
body = body.replace("releases/download/v0.1.0/", f"releases/download/{tag}/")
body = body.replace("timfolders_0.1.0-1_amd64.deb", f"timfolders_{ver}-1_amd64.deb")
body = body.replace("timfolders-0.1.0-1.x86_64.rpm", f"timfolders-{ver}-1.x86_64.rpm")
body = body.replace("timfolders-0.1.0-x86_64.flatpak", f"timfolders-{ver}-x86_64.flatpak")
# the Arch line gets the exact file name and a real download line
body = re.sub(
    r"\*\*Arch, CachyOS, Manjaro\*\*[^\n]*\n+```sh\nsudo pacman -U \./timfolders-git-\*\.pkg\.tar\.zst\n```",
    f"**Arch, CachyOS, Manjaro**\n\n```sh\nwget https://github.com/TomAn-Ydx/TimFolders/releases/download/{tag}/{arch_pkg} && sudo pacman -U ./{arch_pkg}\n```",
    body,
)
if f"wget https://github.com/TomAn-Ydx/TimFolders/releases/download/{tag}/{arch_pkg}" not in body:
    print("warning: the Arch install line was not found in release-notes.md — check the body", file=sys.stderr)
open("dist/release-body.md", "w").write(body)
EOF
echo "dist/release-body.md ready"

if [ "$PUBLISH" = no ]; then
  say "build-only: stopping before publishing"
  exit 0
fi

# ----------------------------------------------------------------- 7. publish
say "publishing to $SLUG"
TOKEN=${GITHUB_TOKEN:-}
[ -n "$TOKEN" ] || TOKEN=$(cat "$HOME/.config/timfolders/github-pat" 2>/dev/null || true)
[ -n "$TOKEN" ] || {
  echo "no GitHub token: set \$GITHUB_TOKEN or write a fine-grained PAT"
  echo "(Contents: read/write, only $SLUG) to ~/.config/timfolders/github-pat" >&2
  exit 1
}
api() { curl -fsS -H "Authorization: Bearer $TOKEN" -H "Accept: application/vnd.github+json" "$@"; }

# the tag has to exist on GitHub for the release to attach to
if ! api "https://api.github.com/repos/$SLUG/git/ref/tags/$TAG" >/dev/null 2>&1; then
  api -X POST "https://api.github.com/repos/$SLUG/git/refs" \
    -d "{\"ref\":\"refs/tags/$TAG\",\"sha\":\"$HEAD_SHA\"}" >/dev/null
  echo "tag $TAG created at $SHORT"
fi
if REL=$(api "https://api.github.com/repos/$SLUG/releases/tags/$TAG" 2>/dev/null); then
  echo "a release for $TAG already exists (id $(echo "$REL" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])'))" >&2
  echo "delete it on GitHub first, or publish the draft by hand" >&2
  exit 1
fi

RELID=$(api -X POST "https://api.github.com/repos/$SLUG/releases" \
  -d "$(python3 -c '
import json, sys
print(json.dumps({"tag_name": sys.argv[1], "name": sys.argv[1],
                  "body": open("dist/release-body.md").read(), "draft": True}))' "$TAG")" \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')
echo "draft release $RELID created"

for f in "$DEB" "$RPM" "$ARCH_PKG" "$FLATPAK" SHA256SUMS SHA256SUMS.sig; do
  api -X POST "https://api.github.com/repos/$SLUG/releases/$RELID/assets?label=$f" \
    -H "Content-Type: application/octet-stream" \
    --data-binary "@dist/$f" >/dev/null
  echo "uploaded $f"
done

api -X PATCH "https://api.github.com/repos/$SLUG/releases/$RELID" -d '{"draft":false}' >/dev/null
say "PUBLISHED: https://github.com/$SLUG/releases/tag/$TAG"