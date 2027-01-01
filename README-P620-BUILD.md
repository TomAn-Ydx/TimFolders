# rfiles - P620 Build Setup

This project is configured to build on P620 server and run binaries locally on CachyP1.

## Quick Start

Build and copy binary back:
```bash
~/scripts/build-on-p620.sh rfiles release
```

The binary will be at: `~/code/rfiles/target/release/rfiles`

## Manual Build Commands

If you prefer to build manually:

```bash
# Sync code to P620
rsync -av --delete --exclude=target --exclude=.git \
  ~/code/rfiles/ P620:~/code/rfiles/

# Build on P620 (uses 32-core Threadripper)
ssh P620 'source ~/.cargo/env && cd ~/code/rfiles && cargo build --release'

# Copy binary back
rsync -avP P620:~/code/rfiles/target/release/rfiles \
  ~/code/rfiles/target/release/
```

## P620 Environment

- **Rust**: 1.101.0 (installed via rustup, per-user)
- **System deps**: base-devel, libxkbcommon, wayland, fontconfig, freetype2, alsa-lib
- **Project location**: `~/code/rfiles/` on P620

## Build Performance

- **First build**: ~2 minutes (compiling all dependencies)
- **Incremental builds**: Much faster (uses P620's cargo cache)
- **P620 specs**: AMD Threadripper PRO 3975WX (32 cores), 125GB RAM

## Testing the Binary

The compiled binary runs on CachyP1 (same x86_64 architecture):

```bash
~/code/rfiles/target/release/rfiles
```

Note: rfiles is a GUI file manager, so it will open a window when run.
