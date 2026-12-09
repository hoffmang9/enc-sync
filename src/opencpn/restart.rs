//! Starting and restarting OpenCPN: wait for the old process to exit before
//! starting a new one, then check that the new one is running.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use super::processes::{process_names, running_processes};
use super::{wait_with_timeout, REMOTE_TIMEOUT};

/// Waits when restarting OpenCPN. Documented in README.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Timing {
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
    pub(super) const DEFAULT: Self = Self {
        quit_timeout: Duration::from_secs(180),
        settle: Duration::from_secs(2),
        start_timeout: Duration::from_secs(30),
        poll: Duration::from_secs(1),
    };
}

/// How many times to start OpenCPN before giving up.
const START_ATTEMPTS: u32 = 2;

/// This user's OpenCPN processes, and quitting and launching OpenCPN. A trait
/// so tests can simulate OpenCPN.
pub(super) trait Host {
    /// The PIDs of this user's running OpenCPN processes.
    fn running(&mut self) -> Result<Vec<u32>>;
    /// Ask the running OpenCPN to quit.
    fn quit(&mut self);
    /// Launch OpenCPN, with `-D` if `rebuild_db`.
    fn launch(&mut self, rebuild_db: bool) -> Result<()>;
}

/// Make sure OpenCPN is running, as a new process if `quit_running`, and
/// check that it is.
///
/// - Not running: launch it.
/// - Running, and not `quit_running`: leave it alone.
/// - Running and `quit_running`: ask it to quit, wait until it has exited,
///   then launch it. If it does not exit within `timing.quit_timeout`, it is
///   left running and an error returned: starting another while it is still
///   exiting would at best do nothing (on macOS, `open` only brings the
///   exiting app to the front) and leave OpenCPN down once it has gone.
///
/// If the processes cannot be listed, nothing is quit or launched.
pub(super) fn bring_up(
    host: &mut impl Host,
    quit_running: bool,
    rebuild_db: bool,
    timing: Timing,
) -> Result<()> {
    let pids = host.running().with_context(|| {
        let action = if quit_running {
            "restarting"
        } else {
            "starting"
        };
        format!("cannot tell whether OpenCPN is running, so not {action} it")
    })?;
    if !pids.is_empty() {
        if !quit_running {
            log::info!(
                "OpenCPN is already running ({}); not starting another",
                describe_pids(&pids)
            );
            return Ok(());
        }
        let (exited, pids) = quit(host, &pids, timing)?;
        if !exited {
            bail!(
                "OpenCPN ({}) did not quit within {}s, so it was not restarted; \
                 the charts load at its next chart update or start",
                describe_pids(&pids),
                timing.quit_timeout.as_secs()
            );
        }
    }
    launch_and_check(host, rebuild_db, timing)
}

/// Run `change` with OpenCPN closed: ask the OpenCPN at `opencpn` to quit
/// first if it runs, and start it again afterwards. Only setup on macOS uses
/// it so far.
#[cfg(target_os = "macos")]
pub(crate) fn while_closed<T>(opencpn: &Path, change: impl FnOnce() -> Result<T>) -> Result<T> {
    while_closed_with(&mut SystemHost::new(opencpn), Timing::DEFAULT, change)
}

#[cfg(any(test, target_os = "macos"))]
fn while_closed_with<T>(
    host: &mut impl Host,
    timing: Timing,
    change: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let pids = host
        .running()
        .context("cannot tell whether OpenCPN is running")?;
    if !pids.is_empty() {
        let (exited, still) = quit(host, &pids, timing)?;
        if !exited {
            bail!(
                "OpenCPN ({}) did not quit within {}s; quit it, then try again",
                describe_pids(&still),
                timing.quit_timeout.as_secs()
            );
        }
    }
    let result = change();
    if !pids.is_empty() {
        launch_and_check(host, false, timing)?;
    }
    result
}

/// Ask the OpenCPN running as `pids` to quit, and wait up to
/// `timing.quit_timeout` for it to exit. Returns whether it did, and the
/// PIDs last seen.
fn quit(host: &mut impl Host, pids: &[u32], timing: Timing) -> Result<(bool, Vec<u32>)> {
    log::info!("Asking OpenCPN to quit ({})", describe_pids(pids));
    host.quit();
    let (exited, pids) = wait_for(host, timing.quit_timeout, timing.poll, |pids| {
        pids.is_empty()
    })
    .context("checking whether OpenCPN has quit; it may need starting by hand")?;
    if exited {
        log::info!("OpenCPN has quit");
        thread::sleep(timing.settle);
    }
    Ok((exited, pids))
}

/// Launch OpenCPN and wait for its process, up to [`START_ATTEMPTS`] times.
fn launch_and_check(host: &mut impl Host, rebuild_db: bool, timing: Timing) -> Result<()> {
    let mut last_error = None;
    for attempt in 1..=START_ATTEMPTS {
        if attempt > 1 {
            thread::sleep(timing.settle);
        }
        if let Err(error) = host.launch(rebuild_db) {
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
    let error = anyhow!("OpenCPN did not start after {START_ATTEMPTS} attempts; start it by hand");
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
pub(super) struct SystemHost {
    opencpn: PathBuf,
    names: Vec<String>,
    /// OpenCPN when started directly rather than with `open` (not macOS).
    child: Option<Child>,
}

impl SystemHost {
    pub(super) fn new(opencpn: &Path) -> Self {
        Self {
            opencpn: opencpn.to_path_buf(),
            names: process_names(opencpn),
            child: None,
        }
    }
}

impl Host for SystemHost {
    fn running(&mut self) -> Result<Vec<u32>> {
        // Reap an OpenCPN this run started that has already exited, so it is
        // not counted as running.
        if let Some(child) = self.child.as_mut() {
            let _ = child.try_wait();
        }
        running_processes(&self.names)
    }

    fn quit(&mut self) {
        let quit = Command::new(&self.opencpn)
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

    fn launch(&mut self, rebuild_db: bool) -> Result<()> {
        if let Some(child) = start_opencpn(&self.opencpn, rebuild_db)? {
            self.child = Some(child);
        }
        Ok(())
    }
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

/// A simulated OpenCPN for tests of [`bring_up`] and its callers.
#[cfg(test)]
pub(super) mod fake {
    use std::collections::VecDeque;
    use std::time::Duration;

    use anyhow::{bail, Result};

    use super::{Host, Timing};

    /// Short waits, so tests that time out are quick.
    pub const FAST: Timing = Timing {
        quit_timeout: Duration::from_millis(60),
        settle: Duration::ZERO,
        start_timeout: Duration::from_millis(30),
        poll: Duration::from_millis(1),
    };

    /// Exits some polls after being asked to quit (or never). Each launch
    /// starts a process, does nothing (as `open -a` does while the old app is
    /// still exiting), or fails.
    pub struct FakeOpenCpn {
        pub running: Vec<u32>,
        /// Polls of `running` after `quit` until it has exited; `None`: never.
        pub exits_after: Option<u32>,
        polls_since_quit: Option<u32>,
        /// What each launch does, in order; launches past the end start a
        /// process.
        pub launches: VecDeque<Result<bool, &'static str>>,
        pub probe_fails: bool,
        next_pid: u32,
        /// "quit", and "launch while [pids]" or "launch -D while [pids]".
        pub events: Vec<String>,
    }

    impl FakeOpenCpn {
        pub fn new(running: &[u32]) -> Self {
            Self {
                running: running.to_vec(),
                exits_after: Some(0),
                polls_since_quit: None,
                launches: VecDeque::new(),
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

        fn launch(&mut self, rebuild_db: bool) -> Result<()> {
            let flag = if rebuild_db { " -D" } else { "" };
            self.events
                .push(format!("launch{flag} while {:?}", self.running));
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

    /// So a test can keep the fake while code under test owns its host.
    impl Host for &mut FakeOpenCpn {
        fn running(&mut self) -> Result<Vec<u32>> {
            (**self).running()
        }

        fn quit(&mut self) {
            (**self).quit()
        }

        fn launch(&mut self, rebuild_db: bool) -> Result<()> {
            (**self).launch(rebuild_db)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeOpenCpn, FAST};
    use super::*;

    fn restart(opencpn: &mut FakeOpenCpn) -> Result<()> {
        bring_up(opencpn, true, false, FAST)
    }

    fn start(opencpn: &mut FakeOpenCpn) -> Result<()> {
        bring_up(opencpn, false, false, FAST)
    }

    #[test]
    fn while_closed_quits_changes_and_starts_again() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        while_closed_with(&mut opencpn, FAST, || Ok(())).unwrap();
        assert_eq!(opencpn.events, ["quit", "launch while []"]);
        assert_eq!(opencpn.running, [500]);
    }

    #[test]
    fn while_closed_leaves_a_closed_opencpn_closed() {
        let mut opencpn = FakeOpenCpn::new(&[]);
        while_closed_with(&mut opencpn, FAST, || Ok(())).unwrap();
        assert!(opencpn.events.is_empty());
    }

    #[test]
    fn while_closed_changes_nothing_if_opencpn_does_not_quit() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        opencpn.exits_after = None;
        let mut changed = false;
        let error = while_closed_with(&mut opencpn, FAST, || {
            changed = true;
            Ok(())
        })
        .unwrap_err();
        assert!(!changed);
        assert!(format!("{error:#}").contains("did not quit within"));
        assert_eq!(opencpn.events, ["quit"]);
    }

    #[test]
    fn restart_waits_for_opencpn_to_exit_before_starting_it() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        // Still running for the first 5 checks after being asked to quit.
        opencpn.exits_after = Some(5);
        restart(&mut opencpn).unwrap();
        assert_eq!(opencpn.events, ["quit", "launch while []"]);
        assert_eq!(opencpn.running, [500]);
    }

    #[test]
    fn restart_leaves_opencpn_running_if_it_does_not_quit() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        opencpn.exits_after = None;
        let started = Instant::now();
        let error = restart(&mut opencpn).unwrap_err();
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
        restart(&mut opencpn).unwrap();
        assert_eq!(opencpn.events, ["launch while []"]);
        assert_eq!(opencpn.running, [500]);
    }

    #[test]
    fn start_leaves_a_running_opencpn_alone() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        start(&mut opencpn).unwrap();
        assert!(opencpn.events.is_empty(), "{:?}", opencpn.events);

        let mut opencpn = FakeOpenCpn::new(&[]);
        start(&mut opencpn).unwrap();
        assert_eq!(opencpn.events, ["launch while []"]);
        assert_eq!(opencpn.running, [500]);
    }

    #[test]
    fn rebuild_db_is_passed_to_the_launch() {
        let mut opencpn = FakeOpenCpn::new(&[100]);
        bring_up(&mut opencpn, true, true, FAST).unwrap();
        assert_eq!(opencpn.events, ["quit", "launch -D while []"]);
    }

    #[test]
    fn nothing_is_quit_or_started_if_processes_cannot_be_listed() {
        for (quit_running, action) in [(true, "restarting"), (false, "starting")] {
            let mut opencpn = FakeOpenCpn::new(&[100]);
            opencpn.probe_fails = true;
            let result = bring_up(&mut opencpn, quit_running, false, FAST);
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.contains(&format!(
                    "cannot tell whether OpenCPN is running, so not {action} it"
                )),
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
        start(&mut opencpn).unwrap();
        assert_eq!(opencpn.events, ["launch while []", "launch while []"]);
        assert_eq!(opencpn.running, [500]);

        // Neither does: an error, after waiting for each.
        let mut opencpn = FakeOpenCpn::new(&[]);
        opencpn.launches = [Ok(false), Ok(false), Ok(true)].into();
        let started = Instant::now();
        let message = format!("{:#}", start(&mut opencpn).unwrap_err());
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
        start(&mut opencpn).unwrap();
        assert_eq!(opencpn.running, [500]);

        let mut opencpn = FakeOpenCpn::new(&[]);
        opencpn.launches = [Err("open failed"), Err("open failed again")].into();
        let message = format!("{:#}", start(&mut opencpn).unwrap_err());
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
}
