//! Making OpenCPN load changed charts: ask a running OpenCPN to update its
//! chart database in place (through the chart_reload_pi plugin, [`plugin`],
//! or `--update_charts`), or start or restart it ([`restart`]).

mod plugin;
mod processes;
mod restart;

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::Config;
pub(crate) use plugin::data_dirs;
#[cfg(target_os = "macos")]
pub(crate) use restart::while_closed;
use restart::{bring_up, Host, SystemHost, Timing};

/// How long to wait for `opencpn --remote --update_charts` to answer.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait for the chart_reload plugin to answer (it checks for
/// requests every second), and how often to look. Documented in README.md.
const PLUGIN_TIMEOUT: Duration = Duration::from_secs(60);
const PLUGIN_POLL: Duration = Duration::from_millis(250);
/// Attempts (first try plus retries) while a running OpenCPN reports its
/// chart database busy, and the wait between them. Documented in README.md.
const BUSY_ATTEMPTS: u32 = 5;
const BUSY_RETRY_DELAY: Duration = Duration::from_secs(30);
/// How much of the end of the remote client's stderr is classified.
const STDERR_TAIL: u64 = 64 * 1024;

/// The OpenCPN settings of [`Config`] that decide how charts are reloaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenCpnOptions {
    /// Try `opencpn --remote --update_charts` first.
    pub update_running: bool,
    /// Start or restart OpenCPN when an in-place update is not possible.
    pub restart: bool,
    /// Pass `-D` when (re)starting.
    pub rebuild_db: bool,
    /// OpenCPN executable, already expanded and checked by `load_config`.
    pub path: Option<PathBuf>,
    /// OpenCPN's data folder, where the chart_reload plugin takes requests;
    /// `None` for the platform default.
    pub data_dir: Option<PathBuf>,
}

impl From<&Config> for OpenCpnOptions {
    fn from(config: &Config) -> Self {
        Self {
            update_running: config.update_running_opencpn,
            restart: config.restart_opencpn,
            rebuild_db: config.rebuild_chart_db,
            path: config.opencpn_path.clone(),
            data_dir: config.opencpn_data_dir.clone(),
        }
    }
}

/// Result of asking a running OpenCPN to rescan its chart directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteUpdate {
    /// OpenCPN accepted the request and is updating its chart database.
    Started,
    /// No OpenCPN instance is running.
    NotRunning,
    /// OpenCPN is running but cannot start an update now (already updating,
    /// still starting up, or the settings dialog is open).
    Busy,
    /// This OpenCPN build does not know `--update_charts`.
    Unsupported,
    /// Anything else, with a description.
    Failed(String),
}

impl fmt::Display for RemoteUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Started => write!(f, "OpenCPN is updating its chart database in place"),
            Self::NotRunning => write!(f, "OpenCPN is not running"),
            Self::Busy => write!(
                f,
                "OpenCPN is busy (updating its chart database, starting up, \
                 or its settings dialog is open)"
            ),
            Self::Unsupported => write!(
                f,
                "this OpenCPN has no --update_charts (it needs a newer build)"
            ),
            Self::Failed(detail) => write!(f, "in-place chart update failed: {detail}"),
        }
    }
}

/// What to do with OpenCPN after charts changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Leave OpenCPN as it is.
    Leave,
    /// Start OpenCPN; it is not running.
    Start,
    /// Ask a running OpenCPN to quit, then start it.
    Restart,
}

/// Decide what to do after charts changed, from the options and the outcome
/// of the in-place update (`None` when none was attempted).
///
/// - In-place update not enabled: restart if `restart` is set, else leave.
/// - Started: leave; OpenCPN is loading the charts.
/// - Not running: start if `restart` is set, else leave (charts load on the
///   next start).
/// - Busy, even after the retries: leave. OpenCPN is updating its chart
///   database, still starting, or someone has its settings dialog open, and a
///   restart would interrupt that. The charts load at its next chart update or
///   start.
/// - Unsupported or failed: restart if `restart` is set, else leave.
pub(crate) fn plan(opts: &OpenCpnOptions, outcome: Option<&RemoteUpdate>) -> Action {
    let restart_or_leave = if opts.restart {
        Action::Restart
    } else {
        Action::Leave
    };
    if !opts.update_running {
        return restart_or_leave;
    }
    match outcome {
        Some(RemoteUpdate::Started | RemoteUpdate::Busy) => Action::Leave,
        Some(RemoteUpdate::NotRunning) if opts.restart => Action::Start,
        Some(RemoteUpdate::NotRunning) => Action::Leave,
        Some(RemoteUpdate::Unsupported | RemoteUpdate::Failed(_)) | None => restart_or_leave,
    }
}

/// Make OpenCPN load changed charts, as configured (see [`plan`]).
pub(crate) fn reload_charts(opts: &OpenCpnOptions) -> Result<()> {
    reload_charts_with(
        opts,
        || find_opencpn(opts.path.as_deref()),
        |opencpn| request_plugin_reload(opts, opencpn),
        |opencpn| {
            update_with_retries(
                || request_update(opencpn, REMOTE_TIMEOUT),
                BUSY_ATTEMPTS,
                BUSY_RETRY_DELAY,
            )
        },
        SystemHost::new,
        Timing::DEFAULT,
    )
}

/// [`reload_charts`] with the OpenCPN lookup, the request to the
/// chart_reload plugin (`None` when no plugin is running), the
/// `--update_charts` request (including retries), the [`Host`] for the
/// OpenCPN found, and the restart waits passed in.
fn reload_charts_with<H: Host>(
    opts: &OpenCpnOptions,
    find: impl FnOnce() -> Option<PathBuf>,
    plugin: impl FnOnce(&Path) -> Option<RemoteUpdate>,
    update: impl FnOnce(&Path) -> RemoteUpdate,
    host: impl FnOnce(&Path) -> H,
    timing: Timing,
) -> Result<()> {
    if !opts.update_running && !opts.restart {
        log::info!("OpenCPN reload disabled in config; charts load on next start");
        return Ok(());
    }
    let Some(opencpn) = find() else {
        log::warn!("OpenCPN not found; set opencpn_path in the config");
        return Ok(());
    };

    // The plugin first: it works on OpenCPN releases without --update_charts.
    let outcome = opts
        .update_running
        .then(|| plugin(&opencpn).unwrap_or_else(|| update(&opencpn)));
    match &outcome {
        Some(outcome @ (RemoteUpdate::Started | RemoteUpdate::NotRunning)) => {
            log::info!("{outcome}")
        }
        Some(outcome) => log::warn!("{outcome}"),
        None => {}
    }

    let quit_running = match plan(opts, outcome.as_ref()) {
        Action::Leave => {
            if outcome != Some(RemoteUpdate::Started) {
                log::info!(
                    "Leaving OpenCPN as it is; charts load at its next chart update or start"
                );
            }
            return Ok(());
        }
        Action::Start => false,
        Action::Restart => true,
    };
    bring_up(&mut host(&opencpn), quit_running, opts.rebuild_db, timing)
}

/// Ask the chart_reload plugin to reload, if it runs in this user's OpenCPN.
fn request_plugin_reload(opts: &OpenCpnOptions, opencpn: &Path) -> Option<RemoteUpdate> {
    let pids = match processes::running_processes(&processes::process_names(opencpn)) {
        Ok(pids) => pids,
        Err(error) => {
            log::warn!("Cannot list processes to look for OpenCPN: {error:#}");
            return None;
        }
    };
    let found = plugin::find(&plugin::data_dirs(opts.data_dir.as_deref()), &pids)?;
    log::info!(
        "Asking OpenCPN's chart_reload plugin {} (OpenCPN pid {}) to reload charts",
        found.version,
        found.pid
    );
    Some(plugin::request_reload(&found, PLUGIN_TIMEOUT, PLUGIN_POLL))
}

/// Call `request` until it returns something other than
/// [`RemoteUpdate::Busy`], at most `attempts` times, waiting `delay` between
/// attempts. Returns the last outcome.
fn update_with_retries(
    mut request: impl FnMut() -> RemoteUpdate,
    attempts: u32,
    delay: Duration,
) -> RemoteUpdate {
    let attempts = attempts.max(1);
    let mut attempt = 1;
    loop {
        let outcome = request();
        if outcome != RemoteUpdate::Busy || attempt >= attempts {
            return outcome;
        }
        log::info!(
            "{outcome}; retrying in {}s ({attempt}/{attempts})",
            delay.as_secs()
        );
        thread::sleep(delay);
        attempt += 1;
    }
}

fn request_update(opencpn: &Path, timeout: Duration) -> RemoteUpdate {
    log::info!("Asking running OpenCPN to update its chart database");
    // stderr goes to an unnamed temporary file, not a pipe: the client can
    // never block on a full pipe, and a process that keeps the file open
    // after the client exits cannot delay or blank out its message.
    let stderr = match tempfile::tempfile().and_then(|file| Ok((file.try_clone()?, file))) {
        Ok(files) => files,
        Err(error) => return RemoteUpdate::Failed(format!("cannot create stderr file: {error}")),
    };
    let (child_stderr, mut stderr) = stderr;
    let child = Command::new(opencpn)
        .args(["--remote", "--update_charts"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(child_stderr)
        .spawn();
    let child = match child {
        Ok(child) => child,
        Err(error) => return RemoteUpdate::Failed(format!("cannot run OpenCPN: {error}")),
    };
    // Bind before matching: a temporary in the tail expression trips the
    // tail_expr_drop_order lint (Rust 2024 drop-order change) in CI.
    let waited = wait_with_timeout(child, timeout);
    match waited {
        Ok(code) => classify_remote_update(code, &read_tail(&mut stderr, STDERR_TAIL)),
        Err(error) => RemoteUpdate::Failed(format!("{error:#}")),
    }
}

/// Wait for `child`, killing and reaping it after `timeout`, and return its
/// exit code. A stuck client would otherwise block an unattended run, for
/// example if OpenCPN shows a dialog.
fn wait_with_timeout(mut child: Child, timeout: Duration) -> Result<Option<i32>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().context("waiting for OpenCPN")? {
            return Ok(status.code());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("OpenCPN did not answer within {timeout:?}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// The last `limit` bytes of `file` as text (the message that matters comes
/// last); empty if it cannot be read.
fn read_tail(file: &mut File, limit: u64) -> String {
    let mut tail = Vec::new();
    let read = file
        .seek(SeekFrom::End(0))
        .and_then(|len| file.seek(SeekFrom::Start(len.saturating_sub(limit))))
        .and_then(|_| file.take(limit).read_to_end(&mut tail));
    match read {
        Ok(_) => String::from_utf8_lossy(&tail).into_owned(),
        Err(_) => String::new(),
    }
}

/// Map the exit status and stderr of `opencpn --remote --update_charts`.
pub(crate) fn classify_remote_update(exit_code: Option<i32>, stderr: &str) -> RemoteUpdate {
    if exit_code == Some(0) {
        return RemoteUpdate::Started;
    }
    if stderr.contains("No remote opencpn found") {
        return RemoteUpdate::NotRunning;
    }
    if stderr.contains("server busy") {
        return RemoteUpdate::Busy;
    }
    // wxWidgets: "Unknown long option 'update_charts'" on older OpenCPN.
    if stderr.to_lowercase().contains("unknown") && stderr.contains("update_charts") {
        return RemoteUpdate::Unsupported;
    }
    let detail = stderr.trim();
    RemoteUpdate::Failed(match (exit_code, detail.is_empty()) {
        (Some(code), true) => format!("exit code {code}"),
        (Some(code), false) => format!("exit code {code}: {detail}"),
        (None, true) => "terminated by signal".to_string(),
        (None, false) => format!("terminated by signal: {detail}"),
    })
}

/// The OpenCPN executable: `configured` if set, else the first of
/// [`install_locations`] that exists.
pub(crate) fn find_opencpn(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = configured {
        return Some(path.to_path_buf());
    }
    install_locations(std::env::var_os("PATH"))
        .into_iter()
        .find(|candidate| candidate.is_file())
}

/// Where OpenCPN may be: `opencpn` in the folders of `path` (the `PATH`
/// value), then where its installers put it: the app on macOS, Program Files
/// on Windows (64-bit OpenCPN 5.15 and later, then 32-bit), and the Flatpak
/// launchers on Linux.
fn install_locations(path: Option<OsString>) -> Vec<PathBuf> {
    let name = if cfg!(windows) {
        "opencpn.exe"
    } else {
        "opencpn"
    };
    let mut locations: Vec<PathBuf> = path
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(name))
        .collect();
    if cfg!(target_os = "macos") {
        locations.push("/Applications/OpenCPN.app/Contents/MacOS/OpenCPN".into());
        locations.push("/Applications/OpenCPN.app/Contents/MacOS/opencpn".into());
    } else if cfg!(windows) {
        for program_files in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(dir) = std::env::var_os(program_files) {
                locations.push(PathBuf::from(dir).join("OpenCPN").join(name));
            }
        }
    } else {
        let flatpak = "exports/bin/org.opencpn.OpenCPN";
        if let Some(home) = crate::config::home_dir() {
            locations.push(home.join(".local/share/flatpak").join(flatpak));
        }
        locations.push(Path::new("/var/lib/flatpak").join(flatpak));
    }
    locations
}

#[cfg(test)]
mod tests {
    use super::*;
    use restart::fake::{FakeOpenCpn, FAST};

    fn opts(update_running: bool, restart: bool) -> OpenCpnOptions {
        OpenCpnOptions {
            update_running,
            restart,
            rebuild_db: true,
            path: None,
            data_dir: None,
        }
    }

    #[test]
    fn plan_covers_every_combination() {
        use Action::{Leave, Restart, Start};

        let failed = RemoteUpdate::Failed("exit code 3".to_string());
        let outcomes: [Option<&RemoteUpdate>; 6] = [
            None,
            Some(&RemoteUpdate::Started),
            Some(&RemoteUpdate::NotRunning),
            Some(&RemoteUpdate::Busy),
            Some(&RemoteUpdate::Unsupported),
            Some(&failed),
        ];
        // (update_running, restart) → expected action for each outcome above.
        let table: [((bool, bool), [Action; 6]); 4] = [
            // No in-place update, no restart: nothing to do, whatever happened.
            ((false, false), [Leave; 6]),
            // No in-place update: restart, whatever happened.
            ((false, true), [Restart; 6]),
            // In-place update only: never start or restart.
            ((true, false), [Leave; 6]),
            // In-place update with restart fallback.
            (
                (true, true),
                [Restart, Leave, Start, Leave, Restart, Restart],
            ),
        ];
        for ((update_running, restart), expected) in table {
            for (outcome, expected) in outcomes.iter().zip(expected) {
                assert_eq!(
                    plan(&opts(update_running, restart), *outcome),
                    expected,
                    "update_running={update_running} restart={restart} outcome={outcome:?}"
                );
            }
        }
    }

    /// Runs `reload_charts_with` with OpenCPN found (or not), the in-place
    /// update returning `outcome`, and a simulated OpenCPN with `running`
    /// processes. Returns (looked up, requested, what OpenCPN was asked to do).
    fn reload(
        options: &OpenCpnOptions,
        found: bool,
        outcome: RemoteUpdate,
        running: &[u32],
    ) -> (bool, bool, Vec<String>) {
        let mut looked_up = false;
        let mut requested = false;
        let mut opencpn = FakeOpenCpn::new(running);
        reload_charts_with(
            options,
            || {
                looked_up = true;
                found.then(|| PathBuf::from("/opt/opencpn"))
            },
            |_| None,
            |_| {
                requested = true;
                outcome
            },
            |_| &mut opencpn,
            FAST,
        )
        .unwrap();
        (looked_up, requested, opencpn.events)
    }

    #[test]
    fn a_running_plugin_is_asked_before_update_charts() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        // The plugin answers: --update_charts is not tried, nothing restarts.
        let mut plugin_asked = false;
        reload_charts_with(
            &opts(true, true),
            || Some(PathBuf::from("/opt/opencpn")),
            |_| {
                plugin_asked = true;
                Some(RemoteUpdate::Started)
            },
            |_| unreachable!("--update_charts is not tried after the plugin"),
            |_| &mut opencpn,
            FAST,
        )
        .unwrap();
        assert!(plugin_asked);
        assert!(opencpn.events.is_empty());

        // A plugin that cannot update falls back to restarting, like
        // --update_charts would.
        let mut opencpn = FakeOpenCpn::new(&[100]);
        reload_charts_with(
            &opts(true, true),
            || Some(PathBuf::from("/opt/opencpn")),
            |_| Some(RemoteUpdate::Failed("chart_reload plugin: no".into())),
            |_| unreachable!("--update_charts is not tried after the plugin"),
            |_| &mut opencpn,
            FAST,
        )
        .unwrap();
        assert_eq!(opencpn.events, ["quit", "launch -D while []"]);

        // In-place updates off: the plugin is not asked either.
        let mut opencpn = FakeOpenCpn::new(&[100]);
        reload_charts_with(
            &opts(false, true),
            || Some(PathBuf::from("/opt/opencpn")),
            |_| unreachable!("the plugin is not asked when update_running is off"),
            |_| unreachable!("--update_charts is not tried when update_running is off"),
            |_| &mut opencpn,
            FAST,
        )
        .unwrap();
        assert_eq!(opencpn.events, ["quit", "launch -D while []"]);
    }

    #[test]
    fn reload_runs_the_planned_action() {
        use RemoteUpdate::{Busy, NotRunning, Started, Unsupported};
        let none: Vec<String> = Vec::new();

        // Nothing enabled: OpenCPN is not even looked up.
        assert_eq!(
            reload(&opts(false, false), true, Started, &[100]),
            (false, false, none.clone())
        );
        // Restart only: no in-place request.
        assert_eq!(
            reload(&opts(false, true), true, Started, &[100]),
            (
                true,
                false,
                vec!["quit".into(), "launch -D while []".into()]
            )
        );
        // In-place update with restart fallback.
        assert_eq!(
            reload(&opts(true, true), true, Started, &[100]),
            (true, true, none.clone())
        );
        assert_eq!(
            reload(&opts(true, true), true, Busy, &[100]),
            (true, true, none.clone())
        );
        assert_eq!(
            reload(&opts(true, true), true, NotRunning, &[]),
            (true, true, vec!["launch -D while []".into()])
        );
        // Not running by the in-place request, but running by the time it
        // would be started: left alone.
        assert_eq!(
            reload(&opts(true, true), true, NotRunning, &[100]),
            (true, true, none.clone())
        );
        assert_eq!(
            reload(&opts(true, true), true, Unsupported, &[100]),
            (true, true, vec!["quit".into(), "launch -D while []".into()])
        );
        // In-place update only.
        assert_eq!(
            reload(&opts(true, false), true, NotRunning, &[]),
            (true, true, none.clone())
        );
        assert_eq!(
            reload(&opts(true, false), true, Unsupported, &[100]),
            (true, true, none.clone())
        );
        // OpenCPN not found: nothing else happens.
        assert_eq!(
            reload(&opts(true, true), false, Started, &[100]),
            (true, false, none)
        );
        // rebuild_chart_db is passed through.
        let mut no_rebuild = opts(false, true);
        no_rebuild.rebuild_db = false;
        assert_eq!(
            reload(&no_rebuild, true, Started, &[100]),
            (true, false, vec!["quit".into(), "launch while []".into()])
        );
    }

    /// Runs `update_with_retries` against scripted outcomes with no delay and
    /// returns (result, number of requests).
    fn run_retries(script: &[RemoteUpdate], attempts: u32) -> (RemoteUpdate, usize) {
        let mut calls = 0;
        let result = update_with_retries(
            || {
                let outcome = script[calls.min(script.len() - 1)].clone();
                calls += 1;
                outcome
            },
            attempts,
            Duration::ZERO,
        );
        (result, calls)
    }

    #[test]
    fn retries_only_while_busy_and_at_most_attempts_times() {
        use RemoteUpdate::{Busy, NotRunning, Started, Unsupported};

        assert_eq!(run_retries(&[Busy], 5), (Busy, 5));
        assert_eq!(run_retries(&[Busy, Busy, Started], 5), (Started, 3));
        assert_eq!(
            run_retries(&[Busy, Busy, Busy, Busy, Started], 5),
            (Started, 5)
        );
        assert_eq!(
            run_retries(&[Busy, Busy, Busy, Busy, Busy, Started], 5),
            (Busy, 5)
        );
        assert_eq!(run_retries(&[Started], 5), (Started, 1));
        assert_eq!(run_retries(&[Unsupported], 5), (Unsupported, 1));
        assert_eq!(run_retries(&[NotRunning], 5), (NotRunning, 1));
        assert_eq!(run_retries(&[Busy], 1), (Busy, 1));
        assert_eq!(run_retries(&[Busy], 0), (Busy, 1));
    }

    #[test]
    fn display_explains_each_outcome() {
        assert!(RemoteUpdate::Busy.to_string().contains("busy"));
        assert!(RemoteUpdate::Unsupported
            .to_string()
            .contains("--update_charts"));
        assert_eq!(
            RemoteUpdate::Failed("exit code 2".to_string()).to_string(),
            "in-place chart update failed: exit code 2"
        );
    }

    #[test]
    fn exit_zero_means_started() {
        assert_eq!(classify_remote_update(Some(0), ""), RemoteUpdate::Started);
    }

    #[test]
    fn no_running_instance() {
        assert_eq!(
            classify_remote_update(Some(1), "No remote opencpn found. Giving up.\n"),
            RemoteUpdate::NotRunning
        );
    }

    #[test]
    fn busy_server() {
        assert_eq!(
            classify_remote_update(
                Some(1),
                "update_charts: Chart update not started (server busy)\n"
            ),
            RemoteUpdate::Busy
        );
    }

    #[test]
    fn older_opencpn_without_update_charts() {
        assert_eq!(
            classify_remote_update(Some(255), "Unknown long option 'update_charts'\n"),
            RemoteUpdate::Unsupported
        );
    }

    #[test]
    fn other_failures_keep_details() {
        assert_eq!(
            classify_remote_update(
                Some(1),
                "update_charts: Server error running update_charts command\n"
            ),
            RemoteUpdate::Failed(
                "exit code 1: update_charts: Server error running update_charts command"
                    .to_string()
            )
        );
        assert_eq!(
            classify_remote_update(Some(2), ""),
            RemoteUpdate::Failed("exit code 2".to_string())
        );
        assert_eq!(
            classify_remote_update(None, ""),
            RemoteUpdate::Failed("terminated by signal".to_string())
        );
    }

    #[test]
    fn configured_path_is_used_as_is() {
        let mut options = opts(true, true);
        options.path = Some(PathBuf::from("/opt/opencpn/bin/opencpn"));
        assert_eq!(
            find_opencpn(options.path.as_deref()),
            Some(PathBuf::from("/opt/opencpn/bin/opencpn"))
        );
    }

    #[test]
    fn opencpn_on_path_comes_first() {
        let dir = tempfile::TempDir::new().unwrap();
        let name = if cfg!(windows) {
            "opencpn.exe"
        } else {
            "opencpn"
        };
        let exe = dir.path().join(name);
        std::fs::write(&exe, "").unwrap();
        let path = std::env::join_paths([Path::new("nowhere"), dir.path()]).unwrap();
        let found = install_locations(Some(path))
            .into_iter()
            .find(|candidate| candidate.is_file());
        assert_eq!(found, Some(exe));
    }

    /// A fake `opencpn` shell script in a temporary directory.
    #[cfg(unix)]
    fn fake_opencpn(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join("opencpn");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// `request_update` on a helper thread, failing the test (instead of
    /// hanging it) if it has not returned after `deadline`.
    #[cfg(unix)]
    fn request_within(opencpn: PathBuf, timeout: Duration, deadline: Duration) -> RemoteUpdate {
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(request_update(&opencpn, timeout));
        });
        receiver
            .recv_timeout(deadline)
            .unwrap_or_else(|_| panic!("request_update did not return within {deadline:?}"))
    }

    #[cfg(unix)]
    #[test]
    fn large_stderr_does_not_stall_the_client() {
        // More than a pipe buffer (64 KiB) of stderr before the real message.
        let dir = tempfile::TempDir::new().unwrap();
        let opencpn = fake_opencpn(
            &dir,
            "head -c 200000 /dev/zero | tr '\\000' x >&2\n\
             echo 'update_charts: Chart update not started (server busy)' >&2\n\
             exit 1",
        );
        let outcome = request_within(opencpn, Duration::from_secs(20), Duration::from_secs(15));
        // The end of stderr is classified, so the final message counts.
        assert_eq!(outcome, RemoteUpdate::Busy);
    }

    /// Whether a process with this PID exists (a zombie counts).
    #[cfg(unix)]
    /// Panics if `kill -0` cannot be run, so the check never passes by default.
    fn process_exists(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .expect("running `kill -0` to check for the process")
            .success()
    }

    #[cfg(unix)]
    #[test]
    fn hung_client_is_killed_and_reaped_after_the_timeout() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        // exec keeps the PID, so the recorded PID is the client's.
        let opencpn = fake_opencpn(
            &dir,
            &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        );
        // Long enough for the shell to write its PID file before it is killed,
        // even on a loaded machine.
        let outcome = request_within(opencpn, Duration::from_secs(2), Duration::from_secs(10));
        assert!(
            matches!(outcome, RemoteUpdate::Failed(ref detail) if detail.contains("did not answer")),
            "{outcome:?}"
        );
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("the fake client writes its PID file")
            .trim()
            .parse()
            .expect("the PID file holds the client's PID");
        // The check can see a live process (this test's own)...
        assert!(process_exists(std::process::id()));
        // ...and the client is neither running nor an unreaped zombie.
        assert!(!process_exists(pid), "client {pid} still exists");
    }

    #[cfg(unix)]
    #[test]
    fn stderr_held_open_by_another_process_keeps_the_message() {
        // The client leaves a background process holding its stderr open for
        // 20 s, longer than the deadline below. Reading stderr to its end (as
        // a pipe reader does) would wait for that process and miss the
        // deadline, or give up and lose the message.
        let dir = tempfile::TempDir::new().unwrap();
        let opencpn = fake_opencpn(
            &dir,
            "sleep 20 &\n\
             echo 'No remote opencpn found. Giving up.' >&2\n\
             exit 1",
        );
        let outcome = request_within(opencpn, Duration::from_secs(20), Duration::from_secs(4));
        assert_eq!(outcome, RemoteUpdate::NotRunning);
    }

    #[test]
    fn busy_retry_schedule_matches_the_readme() {
        // README.md: "tries up to 5 times in all, 30 seconds apart".
        assert_eq!(BUSY_ATTEMPTS, 5);
        assert_eq!(BUSY_RETRY_DELAY, Duration::from_secs(30));
    }
}
