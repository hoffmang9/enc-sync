# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- A macOS `.dmg` and a Windows `.msi` installer. The installer puts enc-sync
  in `Program Files\enc-sync` and adds it to `PATH`. The `.tar.gz` and `.zip`
  archives stay, for scripted installs, and every package now includes
  `enc-sync.example.toml`.
- `.deb` packages for Debian, Ubuntu and Raspberry Pi OS (amd64, arm64 and
  armhf), with a systemd user timer that runs enc-sync every night.
- A build for 32-bit ARM Linux (`armv7-unknown-linux-musleabihf`), for 32-bit
  Raspberry Pi OS.
- Release signing, off until its credentials are set up: macOS files signed
  with a Developer ID and notarized by Apple, and Windows files signed with
  Azure Artifact Signing. See "Release signing" in the README.
- An icon, the same as the chart_reload_pi plugin's: on `enc-sync.exe`, on
  the installed app in Windows Settings > Apps, and on the mounted `.dmg`.
- `enc-sync setup`. On every platform it checks that OpenCPN is installed and
  has ENC charts from its Chart Downloader, and says which to install first if
  not. On macOS it then, after one click, installs and enables the
  chart_reload_pi plugin, writes `~/.enc-sync/config.toml` from OpenCPN's chart
  folder, and has launchd run enc-sync every night at 3:15, starting with a
  first run. The `.dmg` now holds `enc-sync.app`, with the plugin bundled,
  which runs setup when opened.

### Changed

- CI builds with `scripts/build-binary.sh` and `scripts/package.sh` instead of
  `scripts/build-archive.sh`, and a release fails unless all ten release files
  were built.
- Without `opencpn_path`, enc-sync also looks for OpenCPN where its installers
  put it: `Program Files\OpenCPN` on Windows and a Flatpak install on Linux,
  besides `PATH` and `/Applications/OpenCPN.app`. Windows and Flatpak users no
  longer need `opencpn_path` for enc-sync to reload or restart OpenCPN.

## [1.0.0-rc8] - 2026-12-07

### Changed

- When the chart_reload_pi plugin removes a request without writing an
  answer (it could not write one, for example on a full disk), enc-sync now
  treats that as a failure at once, as the plugin's protocol now describes,
  instead of waiting out its timeout and reporting OpenCPN busy. With
  `restart_opencpn` set, it then restarts OpenCPN so the charts load.

## [1.0.0-rc7] - 2026-12-07

### Added

- enc-sync can make a running OpenCPN load new charts through the
  [chart_reload_pi](https://github.com/hoffmang9/chart_reload_pi) plugin,
  without a restart and without an OpenCPN build that has `--update_charts`.
  When the plugin runs in OpenCPN, enc-sync asks it first; otherwise it uses
  `--update_charts` or restarts OpenCPN as before. A new `opencpn_data_dir`
  setting points enc-sync at OpenCPN's data folder when it is not the usual
  one.

## [1.0.0-rc6] - 2026-12-07

### Fixed

- Scheduled runs on macOS no longer stop on a privacy prompt every night. The
  macOS binary was unsigned, because combining the Intel and Apple Silicon
  builds into one file drops the signature, so macOS could not remember that
  enc-sync was allowed into `~/Documents`. It asked again on each run, and a
  cron or launchd run waited on the unanswered prompt indefinitely. The binary
  is now signed (ad hoc), so macOS asks once per installed release. The README
  explains the prompt under Cron.

## [1.0.0-rc5] - 2026-12-07

### Changed

- Release archives are built and published by one plain GitHub Actions
  workflow instead of cargo-dist. Archive names and contents are unchanged.
  Pull request builds are now artifacts of the CI run, one per platform, each
  named after its archive, `enc-sync-<version>-dev.<commit>-<platform>.tar.gz`
  (`.zip` on Windows), and kept for 14 days. A release is published only from
  a tag on `main` that matches the version in `Cargo.toml`.

### Fixed

- The README's install commands now use the folder the archives actually
  contain, `enc-sync-<platform>/` (no version). They pointed at
  `enc-sync-<version>-<platform>/`, which does not exist, so the `install` and
  `xattr` steps failed as written. The README also now says the Windows `.zip`
  has no top-level folder, and that each archive includes `CHANGELOG.md` and
  `LICENSE`.
- Release pages no longer list download links for files that do not exist.
  The notes are now just the version's CHANGELOG section.

## [1.0.0-rc4] - 2026-12-07

### Fixed

- NOAA ENC cells are no longer all downloaded again every night. NOAA now
  rebuilds every cell's zip nightly, and enc-sync compared zip dates, so each
  run downloaded every cell and restarted or reloaded OpenCPN. enc-sync now
  compares each cell's edition and update number (`edtn`, `updn`) with the one
  it installed, recorded in a new `enc-sync-editions.dat` in each chart folder,
  and downloads a cell only if it is new, missing from disk, or changed.
  Existing installs are not downloaded again: the first run takes each
  installed cell's edition from the catalog the previous run left in the
  folder, if the cell's zip in `chartdldr_pi.dat` is at least as new as that
  catalog lists, and downloads only cells whose edition has changed since.
  `chartdldr_pi.dat` dates follow the catalog for current cells, so Chart
  Downloader sees them as up to date.
- Restarting OpenCPN no longer leaves it closed. enc-sync waited a fixed 3
  seconds after `opencpn --remote -q`; OpenCPN can take over a minute to exit,
  and starting it while it was still exiting did nothing (on macOS `open -a`
  only brought the exiting app to the front). enc-sync now waits up to 3
  minutes for the OpenCPN process to exit, starts it, checks within 30 seconds
  that it is running, and starts it once more if not. If OpenCPN does not exit
  in time, it is left running and the run reports an error. When starting an
  OpenCPN that is not running, enc-sync does not start a second one if it has
  meanwhile appeared. Only the current user's OpenCPN processes count.
- US Army Corps inland (IENC) catalogs parse again. They now give dates as
  `MM/DD/YYYY` and times as `HH:MM`, which failed the whole catalog.
- A catalog cell with an unreadable date no longer fails the whole catalog: it
  is logged and skipped, the other cells are synced, and the run reports the
  folder as failed. The same goes for cell names other than letters, digits,
  `_` and `-`, which could otherwise add lines to `chartdldr_pi.dat` or point
  outside the chart folder. Two-digit IENC years are rejected instead of read
  as the year 26.
- Catalogs and cell zips over 10 MiB download again. The HTTP client refused
  larger responses by default, and NOAA's national catalog (`all_enc = true`)
  is now over 10 MiB, so that folder never synced. The limit is now 256 MiB.
- When some cells in a folder fail to download, the cells that did download
  are now loaded into OpenCPN. Before, the failure dropped them from the count,
  so OpenCPN was not told to reload unless another folder changed.

### Security

- `zip` was updated from 2.x to 9.9.0 (deflate only, via flate2 with
  zlib-rs) to address GHSA-m665-v7pm-7grj, GHSA-q7v9-x93c-xqv3 and
  GHSA-8hxf-qr8p-62x4; enc-sync never called the affected APIs (no extract,
  no streaming reader, no AES), so users were not exposed through it; and the
  update also drops the bzip2, zstd, lzma and AES dependencies.
- Update `quick-xml` (catalog XML parser) to 0.42.0 for RUSTSEC-2026-0194
  and RUSTSEC-2026-0195, and `webpki-roots`, `anyhow` and `rustix` to
  patched releases.

## [1.0.0-rc3] - 2026-12-06

### Added

- `update_running_opencpn` (default on): after charts change, ask a running
  OpenCPN to rescan its chart folders in place with
  `opencpn --remote --update_charts` instead of restarting it. Retries while
  OpenCPN reports its chart database busy. Requires an OpenCPN build with that
  option; older builds fall back to `restart_opencpn`.
- `opencpn_path` to choose the OpenCPN executable, for example a local build.

### Changed

- **Upgrade note:** `update_running_opencpn` defaults to on, so existing
  configs now try `opencpn --remote --update_charts` before anything else.
  With an OpenCPN build that lacks it, enc-sync falls back to
  `restart_opencpn` as before. Set `update_running_opencpn = false` to skip
  the attempt.
- `restart_opencpn` is now the fallback when the running OpenCPN cannot update
  in place, or the only method when `update_running_opencpn = false`. If
  OpenCPN is still busy after the retries, enc-sync leaves it running instead
  of restarting it.
- `opencpn_path` is expanded and checked when the config is loaded, so a bad
  path fails before any download.
- Cell files, catalogs and `chartdldr_pi.dat` are written to a temporary file,
  flushed, and renamed into place, so a running OpenCPN never reads a partly
  written file. Cell zips are extracted from memory. Temporary files are
  created in the system temp directory, so enc-sync no longer writes zips or
  temporary files into `chart_dir`, which iCloud Drive and similar services
  turn into numbered conflict copies. If the system temp directory is on a
  different filesystem from `chart_dir`, temporary files are staged inside
  `chart_dir/ENC` instead (decided once per run). Written files are mode 0644.

### Security

- Update rustls to 0.23.46 and rustls-webpki to 0.103.16.

## [1.0.0-rc2] - 2026-06-01

### Added

- Multi-folder layout mirroring OpenCPN Chart Downloader defaults under
  `{chart_dir}/ENC/` (states, regions, Coast Guard districts, national `US`,
  and US Army Corps inland catalogs).
- Embedded OpenCPN `chart_sources.xml` definitions for NOAA ENC and ACE inland
  catalogs, generated at build time.
- Union source selection: config defines folders to sync at minimum; enc-sync
  also syncs any other recognized `ENC/*` folders already on disk.
- Config flags `all_enc` and `inland`; optional `catalog_base_url` for tests or
  mirrors.
- IENC (US Army Corps) catalog parsing support.
- `--catalog-only` CLI mode refreshes catalogs without downloading cells.

### Changed

- **Breaking:** `chart_dir` is now OpenCPN's base chart directory (parent of
  `ENC/`), not a single catalog folder. State/region/CGD config entries define
  folders to sync at minimum; enc-sync also picks up other recognized `ENC/*`
  folders on disk.
- Removed single-folder filtered `ENCProdCat.xml` / `ENCProdCat.upstream.xml`
  behavior and `--catalog-only --local`.
- Per-cell download progress in logs.

### Fixed

- Chart Downloader compatibility: each source uses its own scoped NOAA catalog
  (e.g. `CA_ENCProdCat.xml` in `ENC/US_CA`), so **Update** works without
  refiltering.

## [1.0.0-rc1] - 2026-06-01

Initial public release of **enc-sync**, a cron-friendly tool that keeps NOAA ENC
charts current for [OpenCPN](https://opencpn.org/) in a Chart Downloader-compatible
layout.

### Added

- Standalone `enc-sync` binary that downloads NOAA `ENCProdCat.xml`, compares cell
  timestamps against `chartdldr_pi.dat` and on-disk cells, and extracts ENC zips
  with the same `ENC_ROOT/` strip used by the Chart Downloader plugin.
- Optional area filters by state, NOAA region, and Coast Guard district (a cell is
  updated when it matches any configured non-empty list).
- Optional OpenCPN restart after successful updates, with chart database rebuild
  (`-D`) when configured.
- Library crate (`enc_sync`) with modules for catalog parsing, chart download and
  local state, configuration, filters, and OpenCPN integration.
- Configuration discovery: `./enc-sync.toml` in the current directory, then
  `~/.enc-sync/config.toml` when `--config` is omitted.
- Tilde expansion for `chart_dir` (for example `~/Charts/ENC/US`).
- Example config (`enc-sync.example.toml`) and install notes bundled in release
  archives (`RELEASE-INSTALL.md`).
- Unit tests for catalog parsing, filters, chart update logic, zip extraction, and
  config validation; integration tests with a local HTTP mock server.
- GitHub Actions CI on Ubuntu, macOS, and Windows: `rustfmt`, `clippy`, and tests
  (including Rust 2024 compatibility warnings as errors).
- Multi-platform release pipeline via [cargo-dist](https://github.com/axodotdev/cargo-dist):
  - Tagged releases: static Linux (x86_64 and aarch64 musl), macOS universal
    (Intel + Apple Silicon), and Windows archives on GitHub Releases.
  - Pull request preview builds: after CI lint passes, a Release workflow produces a
    single artifact bundle; the `release/enc-sync` commit status reports build
    success or failure.

### Changed

- Project released under the Apache 2.0 license.

### Fixed

- Validate `chart_dir` at config load (reject empty or file paths); create the chart
  directory at run time when missing.
- Cross-platform home directory resolution for tilde expansion on Windows.
- Portable atomic replacement for catalog and `chartdldr_pi.dat` writes.
- Test helpers that override `HOME` and the current working directory use RAII
  guards and serialization so parallel tests do not flake.
- Malformed required catalog timestamps are reported as errors instead of silently
  skipping cells.
- Release automation: macOS universal `lipo` packaging, PR vs tag artifact cleanup,
  CI gating before publishing PR bundles, structured `dist.toml` target parsing, and
  a maintainable workflow invariant verifier.
