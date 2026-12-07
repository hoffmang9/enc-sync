use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::config::expand_path;
use crate::Config;

/// How long to wait for `opencpn --remote --update_charts` to answer.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(60);
/// Attempts while a running OpenCPN reports its chart database busy.
const BUSY_ATTEMPTS: u32 = 5;
const BUSY_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Result of asking a running OpenCPN to rescan its chart directories.
#[derive(Debug, PartialEq, Eq)]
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

/// Make OpenCPN load changed charts, as configured.
///
/// Prefers `opencpn --remote --update_charts`, which updates the chart
/// database of a running OpenCPN in place. Falls back to quitting and
/// relaunching OpenCPN when `restart_opencpn` is set and the running OpenCPN
/// cannot do that.
pub fn reload_charts(config: &Config) -> Result<()> {
    if !config.update_running_opencpn && !config.restart_opencpn {
        log::info!("OpenCPN reload disabled in config; charts load on next start");
        return Ok(());
    }
    let Some(opencpn) = find_opencpn(config) else {
        log::warn!("OpenCPN not found; set opencpn_path in the config");
        return Ok(());
    };

    if !config.update_running_opencpn {
        return restart_opencpn(&opencpn, config.rebuild_chart_db);
    }

    match update_with_retries(&opencpn) {
        RemoteUpdate::Started => {
            log::info!("OpenCPN is updating its chart database in place");
            Ok(())
        }
        RemoteUpdate::NotRunning if config.restart_opencpn => {
            log::info!("OpenCPN is not running; starting it");
            start_opencpn(&opencpn, config.rebuild_chart_db)
        }
        RemoteUpdate::NotRunning => {
            log::info!("OpenCPN is not running; charts load on next start");
            Ok(())
        }
        outcome if config.restart_opencpn => {
            log::warn!("In-place chart update failed ({outcome:?}); restarting OpenCPN");
            restart_opencpn(&opencpn, config.rebuild_chart_db)
        }
        outcome => {
            log::warn!(
                "In-place chart update failed ({outcome:?}); \
                 charts load on next OpenCPN start"
            );
            Ok(())
        }
    }
}

fn update_with_retries(opencpn: &Path) -> RemoteUpdate {
    let mut attempt = 1;
    loop {
        let outcome = request_update(opencpn);
        if outcome != RemoteUpdate::Busy || attempt >= BUSY_ATTEMPTS {
            return outcome;
        }
        log::info!(
            "OpenCPN chart database busy; retrying in {}s ({attempt}/{BUSY_ATTEMPTS})",
            BUSY_RETRY_DELAY.as_secs()
        );
        thread::sleep(BUSY_RETRY_DELAY);
        attempt += 1;
    }
}

fn request_update(opencpn: &Path) -> RemoteUpdate {
    log::info!("Asking running OpenCPN to update its chart database");
    let child = Command::new(opencpn)
        .args(["--remote", "--update_charts"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let child = match child {
        Ok(child) => child,
        Err(error) => return RemoteUpdate::Failed(format!("cannot run OpenCPN: {error}")),
    };
    // Bind before matching: a temporary in the tail expression trips the
    // tail_expr_drop_order lint (Rust 2024 drop-order change) in CI.
    let waited = wait_with_timeout(child, REMOTE_TIMEOUT);
    match waited {
        Ok((code, stderr)) => classify_remote_update(code, &stderr),
        Err(error) => RemoteUpdate::Failed(format!("{error:#}")),
    }
}

/// Wait for `child`, killing it after `timeout`. A stuck client would
/// otherwise block an unattended run, for example if OpenCPN shows a dialog.
fn wait_with_timeout(mut child: Child, timeout: Duration) -> Result<(Option<i32>, String)> {
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().context("waiting for OpenCPN")? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("OpenCPN did not answer within {}s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(100));
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    Ok((status.code(), stderr))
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

fn restart_opencpn(opencpn: &Path, rebuild_db: bool) -> Result<()> {
    log::info!("Requesting running OpenCPN to quit");
    let _ = Command::new(opencpn)
        .args(["--remote", "-q"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    thread::sleep(Duration::from_secs(3));
    start_opencpn(opencpn, rebuild_db)
}

fn start_opencpn(opencpn: &Path, rebuild_db: bool) -> Result<()> {
    if rebuild_db {
        log::info!("Starting OpenCPN with chart database rebuild (-D)");
    } else {
        log::info!("Starting OpenCPN");
    }

    if let Some(app) = macos_app_bundle(opencpn) {
        let mut command = Command::new("open");
        command.arg("-a").arg(app);
        if rebuild_db {
            command.args(["--args", "-D"]);
        }
        command.spawn()?;
    } else {
        let mut command = Command::new(opencpn);
        if rebuild_db {
            command.arg("-D");
        }
        command.spawn()?;
    }

    Ok(())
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

fn find_opencpn(config: &Config) -> Option<PathBuf> {
    if let Some(path) = &config.opencpn_path {
        let path = expand_path(path).ok()?;
        return path.is_file().then_some(path);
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
}
