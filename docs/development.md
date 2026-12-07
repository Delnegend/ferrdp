# Development

Local build workflow, checks, and iterating on `ferrdp`'s patched IronRDP crates.

## Prerequisites

Install the Rust toolchain, `just`, and native development headers (`pipewire-devel`, `clang-devel`, `libva-devel`, `pam-devel`, `nasm`), or open the repo in `.devcontainer/`.

Run the full check suite (formatting, clippy with `-D warnings`, tests, and locked build):

```bash
just check
```

## Workspace Layout

| Path | Role |
| :--- | :--- |
| `crates/ferrdp` | Main Wayland RDP server binary (`ferrdp`) |
| `crates/vaapi-h264` | Direct VA-API hardware H.264 (`AVC444` / `AVC420`) and HEVC (`H.265`) encoders |
| `crates/pixel-simd` | SIMD `BGRA`/`BGRX` to `NV12` / `AVC444` planar color conversion |
| `crates/pw-cursor` | PipeWire SPA cursor metadata parser |
| `crates/fdk-aac-dyn` | Runtime `dlopen` bindings for `libfdk-aac` |

## Working on IronRDP Patches

`ferrdp` uses a small set of custom patches on top of upstream [IronRDP](https://github.com/Devolutions/IronRDP), maintained on branch `ferrdp` of [Delnegend/IronRDP](https://github.com/Delnegend/IronRDP) and pinned by commit hash in `[patch.crates-io]` inside `Cargo.toml`.

To iterate locally without pushing to GitHub on every edit, keep a sibling clone of the fork next to this repo and use the `just ironrdp` helper.

### One-Time Setup

```bash
git clone -b ferrdp https://github.com/Delnegend/IronRDP.git ../IronRDP
git -C ../IronRDP remote add upstream https://github.com/Devolutions/IronRDP.git
```

### Local Iteration Loop

1. Switch `Cargo.toml` and `Cargo.lock` to your local clone:

```bash
just ironrdp local
```

Every edit in `../IronRDP` now compiles immediately inside `ferrdp`, `just check` passes locally with `--locked`, and `rust-analyzer` jumps directly into `../IronRDP/crates/`.

2. When your IronRDP changes are ready, commit and push them from `../IronRDP`:

```bash
git -C ../IronRDP push
```

3. Pin `Cargo.toml` and `Cargo.lock` back to the pushed commit before committing in `ferrdp`:

```bash
just ironrdp pin
```

`just ironrdp pin` refuses to run if `../IronRDP` has uncommitted changes or if `HEAD` has not been pushed to `origin`.

### Syncing With Upstream IronRDP

To rebase the `ferrdp` branch onto a newer upstream IronRDP commit or release tag:

```bash
# Rebase onto upstream/master (or pass a specific tag as the third argument)
just ironrdp sync
# Example targeting a release tag:
just ironrdp sync ../IronRDP ironrdp-v0.18.0
```

Then test locally before updating the pinned commit:

```bash
just ironrdp local
just check
git -C ../IronRDP push --force-with-lease
just ironrdp pin
```

If your sibling clone lives somewhere other than `../IronRDP`, pass its path as the second argument (`just ironrdp local /path/to/IronRDP`).
