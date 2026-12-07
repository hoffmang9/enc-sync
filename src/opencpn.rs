use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::Config;

/// How long to wait for `opencpn --remote --update_charts` to answer.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(60);
/// Attempts (first try plus retries) while a running OpenCPN reports its
/// chart database busy, and the wait between them. Documented in README.md.
const BUSY_ATTEMPTS: u32 = 5;
const BUSY_RETRY_DELAY: Duration = Duration::from_secs(30);
/// How much of the end of the remote client's stderr is classified.
const STDERR_TAIL: u64 = 64 * 1024;

/// Waits when restarting OpenCPN. Documented in README.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Timing {
    /// How long OpenCPN may take to exit after `opencpn --remote -q`. It saves
    /// its settings and closes its charts first, which can take over a minute.
    quit_timeout: Duration,
    /// Pause between the old OpenCPN exiting and starting the new one.
    settle: Duration,
    /// How long a started OpenCPN may take to show up as a process.
    start_timeout: Duration,
    /// How often the processes are checked while waiting.
    poll: Duration,
}

impl Timing {
    const DEFAULT: Self = Self {
        quit_timeout: Duration::from_secs(180),
        settle: Duration::from_secs(2),
        start_timeout: Duration::from_secs(30),
        poll: Duration::from_secs(1),
    };
}

/// How many times to start OpenCPN before giving up.
const START_ATTEMPTS: u32 = 2;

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
}

impl From<&Config> for OpenCpnOptions {
    fn from(config: &Config) -> Self {
        Self {
            update_running: config.update_running_opencpn,
            restart: config.restart_opencpn,
            rebuild_db: config.rebuild_chart_db,
            path: config.opencpn_path.clone(),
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

/// Starts and restarts OpenCPN. A trait so tests can record the calls.
trait Launcher {
    fn start(&mut self, opencpn: &Path, rebuild_db: bool) -> Result<()>;
    fn restart(&mut self, opencpn: &Path, rebuild_db: bool) -> Result<()>;
}

struct ProcessLauncher;

impl Launcher for ProcessLauncher {
    fn start(&mut self, opencpn: &Path, rebuild_db: bool) -> Result<()> {
        start_with(&mut SystemHost::new(opencpn, rebuild_db), Timing::DEFAULT)
    }

    fn restart(&mut self, opencpn: &Path, rebuild_db: bool) -> Result<()> {
        restart_with(&mut SystemHost::new(opencpn, rebuild_db), Timing::DEFAULT)
    }
}

/// This user's OpenCPN processes, and quitting and launching OpenCPN. A trait
/// so tests can script them.
trait Host {
    /// The PIDs of this user's running OpenCPN processes.
    fn running(&mut self) -> Result<Vec<u32>>;
    /// Ask the running OpenCPN to quit.
    fn quit(&mut self);
    /// Launch OpenCPN.
    fn launch(&mut self) -> Result<()>;
}

/// Quit the running OpenCPN, wait until it has exited, then start it again
/// and check that it is running.
///
/// If OpenCPN does not exit within `timing.quit_timeout`, it is left running
/// and an error returned: starting another while it is still exiting would
/// at best do nothing (on macOS, `open` only brings the exiting app to the
/// front) and leave OpenCPN down once it has gone.
fn restart_with(host: &mut impl Host, timing: Timing) -> Result<()> {
    let pids = host
        .running()
        .context("cannot tell whether OpenCPN is running, so not restarting it")?;
    if pids.is_empty() {
        log::info!("OpenCPN is not running");
        return launch_and_check(host, timing);
    }

    log::info!("Asking OpenCPN to quit ({})", describe_pids(&pids));
    host.quit();
    let (exited, pids) = wait_for(host, timing.quit_timeout, timing.poll, |pids| {
        pids.is_empty()
    })
    .context("checking whether OpenCPN has quit; it may need starting by hand")?;
    if !exited {
        bail!(
            "OpenCPN ({}) did not quit within {}s, so it was not restarted; \
             the charts load at its next chart update or start",
            describe_pids(&pids),
            timing.quit_timeout.as_secs()
        );
    }
    log::info!("OpenCPN has quit");
    thread::sleep(timing.settle);
    launch_and_check(host, timing)
}

/// Start OpenCPN, unless it is already running, and check that it is running.
fn start_with(host: &mut impl Host, timing: Timing) -> Result<()> {
    let pids = host
        .running()
        .context("cannot tell whether OpenCPN is running, so not starting it")?;
    if !pids.is_empty() {
        log::info!(
            "OpenCPN is already running ({}); not starting another",
            describe_pids(&pids)
        );
        return Ok(());
    }
    launch_and_check(host, timing)
}

/// Launch OpenCPN and wait for its process, up to [`START_ATTEMPTS`] times.
fn launch_and_check(host: &mut impl Host, timing: Timing) -> Result<()> {
    let mut last_error = None;
    for attempt in 1..=START_ATTEMPTS {
        if attempt > 1 {
            thread::sleep(timing.settle);
        }
        if let Err(error) = host.launch() {
            log::warn!(
                "Starting OpenCPN failed (attempt {attempt} of {START_ATTEMPTS}): {error:#}"
            );
            last_error = Some(error);
            continue;
        }
        let (started, pids) = wait_for(host, timing.start_timeout, timing.poll, |pids| {
            !pids.is_empty()
        })?;
        if started {
            log::info!("OpenCPN is running ({})", describe_pids(&pids));
            return Ok(());
        }
        log::warn!(
            "OpenCPN did not start within {}s (attempt {attempt} of {START_ATTEMPTS})",
            timing.start_timeout.as_secs()
        );
    }
    let error =
        anyhow::anyhow!("OpenCPN did not start after {START_ATTEMPTS} attempts; start it by hand");
    Err(match last_error {
        Some(cause) => cause.context(error),
        None => error,
    })
}

/// Check `host.running()` every `poll` until `done` accepts the PIDs or
/// `timeout` has passed. Returns whether `done` accepted them, and the last
/// PIDs seen.
fn wait_for(
    host: &mut impl Host,
    timeout: Duration,
    poll: Duration,
    done: impl Fn(&[u32]) -> bool,
) -> Result<(bool, Vec<u32>)> {
    let deadline = Instant::now() + timeout;
    loop {
        let pids = host.running()?;
        if done(&pids) {
            return Ok((true, pids));
        }
        if Instant::now() >= deadline {
            return Ok((false, pids));
        }
        thread::sleep(poll);
    }
}

fn describe_pids(pids: &[u32]) -> String {
    let list: Vec<_> = pids.iter().map(u32::to_string).collect();
    match pids.len() {
        1 => format!("pid {}", list[0]),
        _ => format!("pids {}", list.join(", ")),
    }
}

/// The real [`Host`]: the OpenCPN at `opencpn`, found among this user's
/// processes by name.
struct SystemHost<'a> {
    opencpn: &'a Path,
    rebuild_db: bool,
    names: Vec<String>,
    /// OpenCPN when started directly rather than with `open` (not macOS).
    child: Option<Child>,
}

impl<'a> SystemHost<'a> {
    fn new(opencpn: &'a Path, rebuild_db: bool) -> Self {
        Self {
            opencpn,
            rebuild_db,
            names: process_names(opencpn),
            child: None,
        }
    }
}

impl Host for SystemHost<'_> {
    fn running(&mut self) -> Result<Vec<u32>> {
        // Reap an OpenCPN this run started that has already exited, so it is
        // not counted as running.
        if let Some(child) = self.child.as_mut() {
            let _ = child.try_wait();
        }
        running_processes(&self.names)
    }

    fn quit(&mut self) {
        let quit = Command::new(self.opencpn)
            .args(["--remote", "-q"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("running OpenCPN")
            .and_then(|child| wait_with_timeout(child, REMOTE_TIMEOUT));
        if let Err(error) = quit {
            log::warn!("Asking OpenCPN to quit failed: {error:#}");
        }
    }

    fn launch(&mut self) -> Result<()> {
        if let Some(child) = start_opencpn(self.opencpn, self.rebuild_db)? {
            self.child = Some(child);
        }
        Ok(())
    }
}

/// Process names that are OpenCPN: `opencpn`, and the name of the configured
/// executable, normalized by [`process_name`].
fn process_names(opencpn: &Path) -> Vec<String> {
    let mut names = vec!["opencpn".to_string()];
    let configured = process_name(&opencpn.to_string_lossy());
    if !configured.is_empty() && !names.contains(&configured) {
        names.push(configured);
    }
    names
}

/// A process's executable name, from a path or a bare name: the last path
/// component, lowercase, without `.exe`.
fn process_name(command: &str) -> String {
    let name = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .trim()
        .to_lowercase();
    match name.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => name,
    }
}

/// The PIDs of this user's processes named one of `names`.
#[cfg(unix)]
fn running_processes(names: &[String]) -> Result<Vec<u32>> {
    let uid = command_stdout(Command::new("id").arg("-u"))?;
    let listing =
        command_stdout(Command::new("ps").args(["-U", uid.trim(), "-o", "pid=,stat=,comm="]))?;
    Ok(parse_ps(&listing, names))
}

/// The PIDs of the processes named one of `names`.
#[cfg(windows)]
fn running_processes(names: &[String]) -> Result<Vec<u32>> {
    let listing = command_stdout(Command::new("tasklist").args(["/FO", "CSV", "/NH"]))?;
    Ok(parse_tasklist(&listing, names))
}

#[cfg(not(any(unix, windows)))]
fn running_processes(_names: &[String]) -> Result<Vec<u32>> {
    anyhow::bail!("listing processes is not supported on this platform")
}

/// Run `command` and return its standard output; an error if it fails.
fn command_stdout(command: &mut Command) -> Result<String> {
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("running {command:?}"))?;
    if !output.status.success() {
        bail!("{command:?} failed: {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// PIDs from `ps -o pid=,stat=,comm=` output whose command is one of
/// `names`, leaving out zombies. macOS prints the executable's path, Linux its
/// name.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse_ps(listing: &str, names: &[String]) -> Vec<u32> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let stat = fields.next()?;
            let command = fields.collect::<Vec<_>>().join(" ");
            let wanted = !stat.starts_with('Z') && names.contains(&process_name(&command));
            wanted.then_some(pid)
        })
        .collect()
}

/// PIDs from `tasklist /FO CSV /NH` output whose image name is one of `names`.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_tasklist(listing: &str, names: &[String]) -> Vec<u32> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.trim().trim_matches('"').split("\",\"");
            let image = fields.next()?;
            let pid = fields.next()?.parse().ok()?;
            names.contains(&process_name(image)).then_some(pid)
        })
        .collect()
}

/// Make OpenCPN load changed charts, as configured (see [`plan`]).
pub(crate) fn reload_charts(opts: &OpenCpnOptions) -> Result<()> {
    reload_charts_with(
        opts,
        || find_opencpn(opts),
        |opencpn| {
            update_with_retries(
                || request_update(opencpn, REMOTE_TIMEOUT),
                BUSY_ATTEMPTS,
                BUSY_RETRY_DELAY,
            )
        },
        &mut ProcessLauncher,
    )
}

/// [`reload_charts`] with the OpenCPN lookup, the in-place update request
/// (including retries) and the launcher passed in.
fn reload_charts_with(
    opts: &OpenCpnOptions,
    find: impl FnOnce() -> Option<PathBuf>,
    update: impl FnOnce(&Path) -> RemoteUpdate,
    launcher: &mut impl Launcher,
) -> Result<()> {
    if !opts.update_running && !opts.restart {
        log::info!("OpenCPN reload disabled in config; charts load on next start");
        return Ok(());
    }
    let Some(opencpn) = find() else {
        log::warn!("OpenCPN not found; set opencpn_path in the config");
        return Ok(());
    };

    let outcome = opts.update_running.then(|| update(&opencpn));
    match &outcome {
        Some(outcome @ (RemoteUpdate::Started | RemoteUpdate::NotRunning)) => {
            log::info!("{outcome}")
        }
        Some(outcome) => log::warn!("{outcome}"),
        None => {}
    }

    match plan(opts, outcome.as_ref()) {
        Action::Leave => {
            if outcome != Some(RemoteUpdate::Started) {
                log::info!(
                    "Leaving OpenCPN as it is; charts load at its next chart update or start"
                );
            }
            Ok(())
        }
        Action::Start => launcher.start(&opencpn, opts.rebuild_db),
        Action::Restart => launcher.restart(&opencpn, opts.rebuild_db),
    }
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

/// Launch OpenCPN, with `-D` if `rebuild_db`. On macOS the app bundle is
/// opened with `open -a`, which returns once it has launched; elsewhere the
/// executable is started directly and returned.
fn start_opencpn(opencpn: &Path, rebuild_db: bool) -> Result<Option<Child>> {
    if rebuild_db {
        log::info!("Starting OpenCPN with chart database rebuild (-D)");
    } else {
        log::info!("Starting OpenCPN");
    }

    if let Some(app) = macos_app_bundle(opencpn) {
        let mut command = Command::new("open");
        command.arg("-a").arg(&app);
        if rebuild_db {
            command.args(["--args", "-D"]);
        }
        let child = command
            .stdin(Stdio::null())
            .spawn()
            .with_context(|| format!("running open -a {}", app.display()))?;
        match wait_with_timeout(child, REMOTE_TIMEOUT)? {
            Some(0) => Ok(None),
            code => bail!("open -a {} failed (exit code {code:?})", app.display()),
        }
    } else {
        let mut command = Command::new(opencpn);
        if rebuild_db {
            command.arg("-D");
        }
        let child = command
            .stdin(Stdio::null())
            .spawn()
            .with_context(|| format!("running {}", opencpn.display()))?;
        Ok(Some(child))
    }
}

/// On macOS, the `.app` bundle containing `opencpn`, launched with `open -a`.
fn macos_app_bundle(opencpn: &Path) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    opencpn
        .ancestors()
        .find(|path| path.extension().is_some_and(|ext| ext == "app"))
        .map(Path::to_path_buf)
}

fn find_opencpn(opts: &OpenCpnOptions) -> Option<PathBuf> {
    if let Some(path) = &opts.path {
        return Some(path.clone());
    }
    [
        which_opencpn(),
        Some(PathBuf::from(
            "/Applications/OpenCPN.app/Contents/MacOS/OpenCPN",
        )),
        Some(PathBuf::from(
            "/Applications/OpenCPN.app/Contents/MacOS/opencpn",
        )),
    ]
    .into_iter()
    .flatten()
    .find(|candidate| candidate.is_file())
}

fn which_opencpn() -> Option<PathBuf> {
    Command::new("sh")
        .arg("-c")
        .arg("command -v opencpn")
        .stdout(Stdio::piped())
        .output()
        .ok()
        .and_then(|output| {
            if output.status.success() {
                Some(PathBuf::from(
                    String::from_utf8_lossy(&output.stdout).trim(),
                ))
            } else {
                None
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(update_running: bool, restart: bool) -> OpenCpnOptions {
        OpenCpnOptions {
            update_running,
            restart,
            rebuild_db: true,
            path: None,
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

    /// Records what `reload_charts_with` did.
    #[derive(Default)]
    struct Recorder {
        launches: Vec<(&'static str, bool)>,
    }

    impl Launcher for Recorder {
        fn start(&mut self, _: &Path, rebuild_db: bool) -> Result<()> {
            self.launches.push(("start", rebuild_db));
            Ok(())
        }

        fn restart(&mut self, _: &Path, rebuild_db: bool) -> Result<()> {
            self.launches.push(("restart", rebuild_db));
            Ok(())
        }
    }

    /// Runs `reload_charts_with` with OpenCPN found (or not) and the in-place
    /// update returning `outcome`. Returns (looked up, requested, launches).
    fn reload(
        options: &OpenCpnOptions,
        found: bool,
        outcome: RemoteUpdate,
    ) -> (bool, bool, Vec<(&'static str, bool)>) {
        let mut looked_up = false;
        let mut requested = false;
        let mut recorder = Recorder::default();
        reload_charts_with(
            options,
            || {
                looked_up = true;
                found.then(|| PathBuf::from("/opt/opencpn"))
            },
            |_| {
                requested = true;
                outcome
            },
            &mut recorder,
        )
        .unwrap();
        (looked_up, requested, recorder.launches)
    }

    #[test]
    fn reload_runs_the_planned_action() {
        use RemoteUpdate::{Busy, NotRunning, Started, Unsupported};

        // Nothing enabled: OpenCPN is not even looked up.
        assert_eq!(
            reload(&opts(false, false), true, Started),
            (false, false, vec![])
        );
        // Restart only: no in-place request.
        assert_eq!(
            reload(&opts(false, true), true, Started),
            (true, false, vec![("restart", true)])
        );
        // In-place update with restart fallback.
        assert_eq!(
            reload(&opts(true, true), true, Started),
            (true, true, vec![])
        );
        assert_eq!(reload(&opts(true, true), true, Busy), (true, true, vec![]));
        assert_eq!(
            reload(&opts(true, true), true, NotRunning),
            (true, true, vec![("start", true)])
        );
        assert_eq!(
            reload(&opts(true, true), true, Unsupported),
            (true, true, vec![("restart", true)])
        );
        // In-place update only.
        assert_eq!(
            reload(&opts(true, false), true, NotRunning),
            (true, true, vec![])
        );
        assert_eq!(
            reload(&opts(true, false), true, Unsupported),
            (true, true, vec![])
        );
        // OpenCPN not found: nothing else happens.
        assert_eq!(
            reload(&opts(true, true), false, Started),
            (true, false, vec![])
        );
        // rebuild_chart_db is passed through.
        let mut no_rebuild = opts(false, true);
        no_rebuild.rebuild_db = false;
        assert_eq!(
            reload(&no_rebuild, true, Started),
            (true, false, vec![("restart", false)])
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
    fn macos_bundle_detection() {
        let bundle = macos_app_bundle(Path::new(
            "/Applications/OpenCPN.app/Contents/MacOS/OpenCPN",
        ));
        let plain = macos_app_bundle(Path::new("/usr/bin/opencpn"));
        if cfg!(target_os = "macos") {
            assert_eq!(bundle, Some(PathBuf::from("/Applications/OpenCPN.app")));
        } else {
            assert_eq!(bundle, None);
        }
        assert_eq!(plain, None);
    }

    #[test]
    fn configured_path_is_used_as_is() {
        let mut options = opts(true, true);
        options.path = Some(PathBuf::from("/opt/opencpn/bin/opencpn"));
        assert_eq!(
            find_opencpn(&options),
            Some(PathBuf::from("/opt/opencpn/bin/opencpn"))
        );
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

    /// A simulated OpenCPN for [`Host`]: it exits some polls after being
    /// asked to quit (or never), and each launch starts a process, does
    /// nothing (as `open -a` does while the old app is still exiting), or
    /// fails.
    struct FakeOpenCpn {
        running: Vec<u32>,
        /// Polls of `running` after `quit` until it has exited; `None`: never.
        exits_after: Option<u32>,
        polls_since_quit: Option<u32>,
        /// What each launch does, in order; launches past the end start a
        /// process.
        launches: std::collections::VecDeque<Result<bool, &'static str>>,
        probe_fails: bool,
        next_pid: u32,
        events: Vec<String>,
    }

    impl FakeOpenCpn {
        fn new(running: &[u32]) -> Self {
            Self {
                running: running.to_vec(),
                exits_after: Some(0),
                polls_since_quit: None,
                launches: Default::default(),
                probe_fails: false,
                next_pid: 500,
                events: Vec::new(),
            }
        }
    }

    impl Host for FakeOpenCpn {
        fn running(&mut self) -> Result<Vec<u32>> {
            if self.probe_fails {
                bail!("ps failed");
            }
            if let Some(polls) = self.polls_since_quit.as_mut() {
                *polls += 1;
                if self.exits_after.is_some_and(|after| *polls > after) {
                    self.running.clear();
                    self.polls_since_quit = None;
                }
            }
            Ok(self.running.clone())
        }

        fn quit(&mut self) {
            self.events.push("quit".to_string());
            self.polls_since_quit = Some(0);
        }

        fn launch(&mut self) -> Result<()> {
            self.events.push(format!("launch while {:?}", self.running));
            match self.launches.pop_front().unwrap_or(Ok(true)) {
                Ok(true) => {
                    self.running.push(self.next_pid);
                    self.next_pid += 1;
                    Ok(())
                }
                Ok(false) => Ok(()),
                Err(error) => bail!(error),
            }
        }
    }

    const FAST: Timing = Timing {
        quit_timeout: Duration::from_millis(60),
        settle: Duration::ZERO,
        start_timeout: Duration::from_millis(30),
        poll: Duration::from_millis(1),
    };

    #[test]
    fn restart_waits_for_opencpn_to_exit_before_starting_it() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        // Still running for the first 5 checks after being asked to quit.
        opencpn.exits_after = Some(5);
        restart_with(&mut opencpn, FAST).unwrap();
        assert_eq!(opencpn.events, ["quit", "launch while []"]);
        assert_eq!(opencpn.running, [500]);
    }

    #[test]
    fn restart_leaves_opencpn_running_if_it_does_not_quit() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        opencpn.exits_after = None;
        let started = Instant::now();
        let error = restart_with(&mut opencpn, FAST).unwrap_err();
        assert!(started.elapsed() >= FAST.quit_timeout);
        let message = format!("{error:#}");
        assert!(message.contains("did not quit within"), "{message}");
        assert!(message.contains("pid 100"), "{message}");
        assert_eq!(opencpn.events, ["quit"]);
        assert_eq!(opencpn.running, [100]);
    }

    #[test]
    fn restart_starts_opencpn_that_is_not_running() {
        let mut opencpn = FakeOpenCpn::new(&[]);
        restart_with(&mut opencpn, FAST).unwrap();
        assert_eq!(opencpn.events, ["launch while []"]);
        assert_eq!(opencpn.running, [500]);
    }

    #[test]
    fn start_leaves_a_running_opencpn_alone() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        start_with(&mut opencpn, FAST).unwrap();
        assert!(opencpn.events.is_empty(), "{:?}", opencpn.events);

        let mut opencpn = FakeOpenCpn::new(&[]);
        start_with(&mut opencpn, FAST).unwrap();
        assert_eq!(opencpn.events, ["launch while []"]);
        assert_eq!(opencpn.running, [500]);
    }

    #[test]
    fn nothing_is_quit_or_started_if_processes_cannot_be_listed() {
        for restart in [true, false] {
            let mut opencpn = FakeOpenCpn::new(&[100]);
            opencpn.probe_fails = true;
            let result = if restart {
                restart_with(&mut opencpn, FAST)
            } else {
                start_with(&mut opencpn, FAST)
            };
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.contains("cannot tell whether OpenCPN is running"),
                "{message}"
            );
            assert!(message.contains("ps failed"), "{message}");
            assert!(opencpn.events.is_empty(), "{:?}", opencpn.events);
        }
    }

    #[test]
    fn a_launch_that_starts_nothing_is_retried_once() {
        // The first launch starts nothing, the second does.
        let mut opencpn = FakeOpenCpn::new(&[]);
        opencpn.launches = [Ok(false), Ok(true)].into();
        start_with(&mut opencpn, FAST).unwrap();
        assert_eq!(opencpn.events, ["launch while []", "launch while []"]);
        assert_eq!(opencpn.running, [500]);

        // Neither does: an error, after waiting for each.
        let mut opencpn = FakeOpenCpn::new(&[]);
        opencpn.launches = [Ok(false), Ok(false), Ok(true)].into();
        let started = Instant::now();
        let message = format!("{:#}", start_with(&mut opencpn, FAST).unwrap_err());
        assert!(started.elapsed() >= FAST.start_timeout * 2);
        assert!(
            message.contains("did not start after 2 attempts"),
            "{message}"
        );
        assert_eq!(opencpn.events.len(), 2, "{:?}", opencpn.events);
        assert!(opencpn.running.is_empty());
    }

    #[test]
    fn a_failed_launch_is_retried_once() {
        let mut opencpn = FakeOpenCpn::new(&[]);
        opencpn.launches = [Err("open failed"), Ok(true)].into();
        start_with(&mut opencpn, FAST).unwrap();
        assert_eq!(opencpn.running, [500]);

        let mut opencpn = FakeOpenCpn::new(&[]);
        opencpn.launches = [Err("open failed"), Err("open failed again")].into();
        let message = format!("{:#}", start_with(&mut opencpn, FAST).unwrap_err());
        assert!(
            message.contains("did not start after 2 attempts"),
            "{message}"
        );
        assert!(message.contains("open failed again"), "{message}");
        assert_eq!(opencpn.events.len(), 2, "{:?}", opencpn.events);
    }

    #[test]
    fn restart_timing_matches_the_readme() {
        // README.md: waits up to 3 minutes for OpenCPN to quit, then checks
        // it started within 30 seconds, trying twice.
        assert_eq!(
            Timing::DEFAULT,
            Timing {
                quit_timeout: Duration::from_secs(180),
                settle: Duration::from_secs(2),
                start_timeout: Duration::from_secs(30),
                poll: Duration::from_secs(1),
            }
        );
        assert_eq!(START_ATTEMPTS, 2);
    }

    #[test]
    fn process_names_cover_opencpn_and_the_configured_executable() {
        for path in [
            "/Applications/OpenCPN.app/Contents/MacOS/OpenCPN",
            "/usr/bin/opencpn",
            r"C:\Program Files (x86)\OpenCPN\opencpn.exe",
            "opencpn",
        ] {
            assert_eq!(process_names(Path::new(path)), ["opencpn"], "{path}");
        }
        assert_eq!(
            process_names(Path::new("/opt/opencpn/bin/opencpn-dev")),
            ["opencpn", "opencpn-dev"]
        );
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn ps_listing_finds_opencpn_by_name_and_skips_zombies() {
        // macOS prints executable paths (with spaces), Linux bare names.
        let listing = "  758 S    /System/Library/CoreServices/Finder.app/Contents/MacOS/Finder
39487 S    /Applications/OpenCPN.app/Contents/MacOS/OpenCPN
39500 Z    /Applications/OpenCPN.app/Contents/MacOS/OpenCPN
 5000 S    /Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude Helper (Renderer)
 4242 Sl   opencpn
 4243 S    opencpn-helper
 4244 S    enc-sync
not a process line
";
        assert_eq!(parse_ps(listing, &names(&["opencpn"])), [39487, 4242]);
        assert_eq!(
            parse_ps(listing, &names(&["claude helper (renderer)"])),
            [5000]
        );
        assert!(parse_ps("", &names(&["opencpn"])).is_empty());
    }

    #[test]
    fn tasklist_listing_finds_opencpn_by_image_name() {
        let listing = "\"System Idle Process\",\"0\",\"Services\",\"0\",\"8 K\"\r
\"opencpn.exe\",\"1234\",\"Console\",\"1\",\"150,000 K\"\r
\"OpenCPN.EXE\",\"1235\",\"Console\",\"1\",\"1 K\"\r
\"opencpn-helper.exe\",\"1236\",\"Console\",\"1\",\"1 K\"\r
INFO: No tasks are running which match the specified criteria.\r
";
        assert_eq!(parse_tasklist(listing, &names(&["opencpn"])), [1234, 1235]);
    }

    /// A long-running process with a known name, and that name.
    fn long_running_process() -> (Child, &'static str) {
        let (program, args, name): (&str, &[&str], &str) = if cfg!(windows) {
            ("ping", &["-n", "60", "127.0.0.1"], "ping")
        } else {
            ("sleep", &["60"], "sleep")
        };
        let child = Command::new(program)
            .args(args)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        (child, name)
    }

    #[test]
    fn running_processes_lists_this_users_processes() {
        let (mut child, name) = long_running_process();
        let pid = child.id();
        let found = running_processes(&names(&[name]));
        let _ = child.kill();
        let _ = child.wait();
        let found = found.unwrap();
        assert!(found.contains(&pid), "{pid} not in {found:?}");
        let after = running_processes(&names(&[name])).unwrap();
        assert!(!after.contains(&pid), "{pid} still in {after:?}");
    }

    #[test]
    fn busy_retry_schedule_matches_the_readme() {
        // README.md: "tries up to 5 times in all, 30 seconds apart".
        assert_eq!(BUSY_ATTEMPTS, 5);
        assert_eq!(BUSY_RETRY_DELAY, Duration::from_secs(30));
    }
}
