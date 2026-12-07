# enc-sync

Standalone cron-friendly tool that downloads updated US NOAA ENC cells into an
[OpenCPN](https://opencpn.org/) Chart Downloader-compatible directory, then
tells a running OpenCPN to load the changed charts in place (or, with older
OpenCPN builds, restarts it with a full chart database rebuild, `-D`).

The tool mirrors OpenCPN's Chart Downloader layout: each NOAA or US Army Corps
catalog syncs into its own folder under `{chart_dir}/ENC/` (for example
`ENC/US_CA`, `ENC/US_OR`, `ENC/US_REGION14`, `ENC/US_INLAND`). Within each
folder, enc-sync downloads the catalog, downloads the cells that are new or
have a new edition or update (see [Which cells are downloaded](#which-cells-are-downloaded)),
and extracts zips with the same `ENC_ROOT/` strip used by the plugin.

NOAA publishes ENC updates **every weekday evening** (Monday–Friday).

## Download and install

### Prebuilt releases

Tagged releases on GitHub include static Linux binaries (x86_64 and aarch64 musl, including
Raspberry Pi), a
macOS universal binary (Intel + Apple Silicon), and a Windows `.exe`. Download the
archive for your platform from the
[Releases](https://github.com/hoffmang9/enc-sync/releases) page.

Archives are named `enc-sync-<version>-<platform>.tar.gz` (or `.zip` on Windows). The
current release line is **1.0.0-rc7** (seventh release candidate toward 1.0.0). After
extracting a `.tar.gz`, the binary is one directory deep, in a folder named for the
platform without the version (for example
`enc-sync-x86_64-unknown-linux-musl/enc-sync`). Each archive also includes this
`README.md` for install and usage notes, `CHANGELOG.md` and `LICENSE`.

Replace `<version>` below with the release you downloaded (for example `1.0.0-rc7`). It
appears only in the archive name.

### Linux (x86_64 and Raspberry Pi aarch64)

These builds are statically linked with musl.

**x86_64 (typical PC / server):**

```bash
tar xzf enc-sync-<version>-x86_64-unknown-linux-musl.tar.gz
sudo install -m 755 enc-sync-x86_64-unknown-linux-musl/enc-sync /usr/local/bin/enc-sync
```

**aarch64 (Raspberry Pi 64-bit):**

```bash
tar xzf enc-sync-<version>-aarch64-unknown-linux-musl.tar.gz
sudo install -m 755 enc-sync-aarch64-unknown-linux-musl/enc-sync /usr/local/bin/enc-sync
```

No glibc version requirements — install to `/usr/local/bin` and run.

### macOS (Intel and Apple Silicon)

The macOS archive contains a universal binary (`x86_64` + `arm64`):

```bash
tar xzf enc-sync-<version>-universal-apple-darwin.tar.gz
install -m 755 enc-sync-universal-apple-darwin/enc-sync /usr/local/bin/enc-sync
```

#### Gatekeeper (unsigned binary)

macOS Gatekeeper may block an unsigned download on first launch. Use **one** of these once
after extracting:

**Terminal (recommended):**

```bash
xattr -d com.apple.quarantine enc-sync-universal-apple-darwin/enc-sync
```

**Finder:**

1. Control-click (or right-click) `enc-sync`
2. Choose **Open**
3. Click **Open** in the dialog

After that, run `enc-sync` normally from the terminal.

### Windows

Extract the `.zip` and run `enc-sync.exe` from Command Prompt or PowerShell. The archive
has no top-level folder: `enc-sync.exe`, this README, `CHANGELOG.md` and `LICENSE` are at
its root, so extract it into a folder of its own.

#### SmartScreen (unsigned executable)

Windows SmartScreen may warn on first run because the binary is not code-signed. Click
**More info**, then **Run anyway**. This is a one-time prompt for that download.

## Configure

Copy the example config and edit it. For day-to-day use in a checkout or project
directory, keep a local config:

```bash
cp enc-sync.example.toml enc-sync.toml
```

For a machine-wide default (typical for cron), install under your home directory:

```bash
mkdir -p ~/.enc-sync
cp enc-sync.example.toml ~/.enc-sync/config.toml
```

```toml
chart_dir = "~/Documents/Charts"

# Sync at least these OpenCPN chart folders (created if missing). enc-sync also
# syncs any other recognized ENC/* folders already on disk.
states = ["CA", "OR", "WA"]      # ENC/US_CA, ENC/US_OR, ENC/US_WA
regions = []                     # e.g. "14" → ENC/US_REGION14
coast_guard_districts = []       # e.g. "13" → ENC/US_CGD13

# Optional minimums:
# all_enc = true                 # at least sync ENC/US (national catalog)
# inland = true                  # at least sync US Army Corps inland folders

update_running_opencpn = true    # opencpn --remote --update_charts
restart_opencpn = true           # fallback: quit and relaunch OpenCPN
rebuild_chart_db = true          # pass -D when (re)starting OpenCPN
# opencpn_path = "/Applications/OpenCPN.app/Contents/MacOS/OpenCPN"
```

Configured states, regions, Coast Guard districts, and optional `all_enc` /
`inland` flags define the **minimum** folders enc-sync always syncs (creating
them if needed). enc-sync **also** syncs any other recognized `ENC/*` folders
already present under `chart_dir` — for example if Chart Downloader added
`ENC/US_FL` but your config only lists CA/OR/WA.

With no config minimums and no recognized folders on disk, enc-sync exits with
an error.

## Run

From a directory that contains `enc-sync.toml`:

```bash
enc-sync
```

Or pass an explicit path:

```bash
enc-sync --config ~/.enc-sync/config.toml
```

If `--config` is omitted, `enc-sync` looks for config in this order:

1. `./enc-sync.toml` in the current directory
2. `~/.enc-sync/config.toml`

While downloading, logs show progress as
`[<folder>] Downloading <cell> (N of total, edition E update U)`, for example
`[US_CA] Downloading US5CA01M (3 of 5, edition 12 update 3)`.

### Which cells are downloaded

NOAA rebuilds every cell's zip each night, so a zip's date changes even when
the chart in it has not. enc-sync therefore goes by each cell's edition and
update number (`edtn`, `updn` in NOAA's catalog) and downloads a cell only
when:

- it is new, or its folder is missing from disk, or
- its edition or update number differs from the one enc-sync installed.

enc-sync records the edition and update of each cell it installs in
`enc-sync-editions.dat` in each chart folder. It also keeps the zip date of
each cell in `chartdldr_pi.dat`, as Chart Downloader does, and moves it up to
the catalog's date for cells that are current, so Chart Downloader lists them
as up to date too.

Cells installed before enc-sync recorded editions (by an earlier enc-sync or
by Chart Downloader) are not all downloaded again. The first time enc-sync
finds a folder without `enc-sync-editions.dat`, it reads the catalog the
previous run left there, before replacing it. A cell whose zip date in
`chartdldr_pi.dat` is at least the date that catalog lists is taken to have the
edition and update it lists. Cells still at that edition and update are not
downloaded; others, and cells with no such record, are downloaded once.

Catalogs without edition numbers (US Army Corps inland catalogs) are compared
by date only: a cell is downloaded if its zip in the catalog is newer than the
date recorded for it in `chartdldr_pi.dat`, or if it has none.

A catalog cell enc-sync cannot use (a name other than letters, digits, `_` and
`-`, or a date it cannot read) is logged and skipped. The other cells in the
catalog are still synced and loaded into OpenCPN, and the run then exits with
an error naming the folder.

### Catalog-only mode

```bash
enc-sync --config ~/.enc-sync/config.toml --catalog-only
```

Always downloads the latest catalog from NOAA (or ACE) for each selected source,
overwriting any local copy, without downloading chart cells or restarting OpenCPN.

## Cron

Use an explicit path to the machine-wide config:

```cron
0 23 * * 1-5 enc-sync --config ~/.enc-sync/config.toml --cron >>/tmp/enc-sync.log 2>&1
```

With `--cron`, routine per-source progress moves to debug while errors, the source
list summary, and actual cell downloads stay at info. On most days nothing will have
changed and the run exits quietly.

On macOS, if `chart_dir` is in `~/Documents` (or Desktop or Downloads), the first run
of a newly installed `enc-sync` from cron or launchd makes macOS ask whether it may
access that folder. The run waits until someone clicks **Allow** on the Mac's screen,
and macOS then remembers the answer for that binary. Each new release is a different
binary and asks once again, so run it by hand (or `launchctl kickstart` the job) right
after installing, while someone is at the Mac.

## OpenCPN integration

enc-sync uses the same folder names and catalog URLs as OpenCPN Chart Downloader
(built from OpenCPN's `chart_sources.xml`).

### Recommended setup for CA / OR / WA

1. Set `chart_dir` to your OpenCPN **BaseChartDir** (for example
   `~/Documents/Charts`).
2. Configure `states = ["CA", "OR", "WA"]` in enc-sync.
3. In OpenCPN Chart Downloader, add three catalogs (or let enc-sync create the
   folders on first run):
   - **CA - California** → `ENC/US_CA`
   - **OR - Oregon** → `ENC/US_OR`
   - **WA - Washington** → `ENC/US_WA`
4. Run enc-sync. Each state's catalog and cells live in its own folder.

Chart Downloader's **Update** button works normally per source — each catalog
stays scoped to its folder. No refilter step is needed.

Optional flags:

- `all_enc = true` — at least sync `ENC/US` (national catalog)
- `inland = true` — sync US Army Corps folders `US_INLAND`, `US_INLAND_BUOYS`,
  `US_INLAND_OVERLAYS`

When a run downloaded any cells (even if others failed), enc-sync asks a
running OpenCPN to load them, in this order:

1. Through the [chart_reload_pi](https://github.com/hoffmang9/chart_reload_pi)
   plugin, if it is installed and enabled in the running OpenCPN (see below).
2. With `opencpn --remote --update_charts`, if the OpenCPN build has it.
3. By restarting OpenCPN, if `restart_opencpn` is set.

`opencpn --remote --update_charts` makes a running OpenCPN rescan its chart
folders and updates its chart database in place, without a restart, the same
as *Scan Charts and Update Database* in the chart settings. If OpenCPN reports
it is busy (already updating, still starting, or its settings dialog is open),
enc-sync tries up to 5 times in all, 30 seconds apart. If it is still busy
after that, enc-sync leaves it running rather than restarting it in the middle
of that work, and the charts load at its next chart update or start. If
nothing changed, a running OpenCPN is left alone.

`--update_charts` needs an OpenCPN build that has it. With an older OpenCPN, or
when `update_running_opencpn = false`, enc-sync falls back to
`restart_opencpn`: it runs `opencpn --remote -q`, waits up to 3 minutes for
OpenCPN to exit (it saves its settings first, which can take over a minute),
and starts it again, with `-D` to rebuild the chart database when
`rebuild_chart_db` is set. It then checks that OpenCPN is running within 30
seconds, and starts it once more if not. If OpenCPN has not exited after 3
minutes, enc-sync leaves it running and reports an error instead of starting
a second copy. When OpenCPN is not running, enc-sync starts it if
`restart_opencpn` is set; otherwise the charts load on the next start.
enc-sync finds OpenCPN among your own processes (not other users') by name
(`opencpn`, or the name of the `opencpn_path` executable), using `ps`, or
`tasklist` on Windows. Set `opencpn_path` to use an
OpenCPN executable that is not on `PATH` or in `/Applications`; enc-sync checks
that it exists before downloading anything.

### The chart_reload plugin

Released OpenCPN versions (5.14 and earlier) have no `--update_charts`, so
without help enc-sync has to restart OpenCPN to load new charts. The
[chart_reload_pi](https://github.com/hoffmang9/chart_reload_pi) plugin lets
it reload them in place instead: install it in OpenCPN and enable it under
*Options → Plugins*. When charts change, enc-sync finds the plugin by the
`alive` file it keeps in OpenCPN's data folder (checking that the OpenCPN it
names is running), drops a request file next to it, and waits up to a minute
for the answer. The plugin then starts the same in-place update as *Scan
Charts and Update Database*. It also restarts OpenCPN's main timers, which
5.14 leaves stopped after an in-place update made for a plugin (own ship and
AIS freeze otherwise).

If the plugin does not answer within the minute (its settings dialog is open,
say), enc-sync leaves OpenCPN running: the request stays queued and the plugin
reloads the charts when it can. If the plugin reports a failure, enc-sync
falls back to restarting OpenCPN as above. The request files live in OpenCPN's
data folder (`~/Library/Preferences/opencpn` on macOS, `~/.opencpn` on Linux,
`C:\ProgramData\opencpn` on Windows), never in `chart_dir`, so a synced chart
folder cannot carry a request to another computer. Set `opencpn_data_dir` if
OpenCPN uses another folder (`--configdir` or a portable install).

`chart_dir` can live in a folder synced by iCloud Drive or similar (on macOS,
`~/Documents` often is). enc-sync extracts cell zips in memory, writes every
file to a temporary file in the system temp directory, and only renames
finished files into `chart_dir`, so it leaves no zips or temporary files there
for the sync service to turn into numbered conflict copies (`US5CA1KE 2.zip`).
At the start of each run it checks this works by renaming one small temporary
file into `chart_dir/ENC` and removing it. If the system temp directory is on
a different filesystem from `chart_dir`, so files cannot be renamed from it,
enc-sync stages temporary files inside `chart_dir/ENC` instead and logs a
warning. Avoid also running OpenCPN's Chart
Downloader on the same folder: it writes temporary downloads and keeps cell
zips inside `chart_dir`. With iCloud, consider marking the chart folder
*Keep Downloaded* in Finder so charts are never offloaded while offline.

## Development

### Build from source

```bash
cargo build --release
```

Install the binary wherever you like:

```bash
cargo install --path .
```

### Pull request preview binaries

Every [CI](.github/workflows/ci.yml) run builds the four release archives in its
**Build** jobs, with [`scripts/build-archive.sh`](scripts/build-archive.sh). To try a
pull request's build, open its CI run under **Actions** and download the archive for
your platform from **Artifacts**. Each artifact is named after the archive it holds,
`enc-sync-<version>-dev.<commit>-<platform>.tar.gz` (`.zip` on Windows), where
`<version>` is the one in `Cargo.toml` and `<commit>` is the pull request's commit, for
example `enc-sync-1.0.0-rc4-dev.0a6d59a-x86_64-unknown-linux-musl.tar.gz`. GitHub
downloads each artifact wrapped in a `.zip`, so unzip it once to get the archive.
Artifacts are kept for 14 days.

### Cutting a release

Bump the version in `Cargo.toml`, move the CHANGELOG's Unreleased entries under
`## [<version>] - <date>`, and merge to `main`. Then tag that commit and push the tag
(`git tag 1.0.0-rc7 && git push origin 1.0.0-rc7`). The tag must match the version in
`Cargo.toml` (no `v` prefix), and the build jobs fail at once if it does not. The
tagged commit must be on `main`. CI runs on the tag, and if lint, tests and every build
pass, its **Release** job publishes a GitHub Release with the four archives, using
[`scripts/publish-release.sh`](scripts/publish-release.sh). The release is titled
`<version> - <date>` from the CHANGELOG heading, and its notes are that section.
Versions with a suffix such as `-rc4` are published as pre-releases.

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
