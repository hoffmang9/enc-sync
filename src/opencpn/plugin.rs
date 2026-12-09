//! Asking OpenCPN's chart_reload_pi plugin to load changed charts.
//!
//! The plugin keeps `<OpenCPN data folder>/chart_reload/alive` while it runs
//! and answers request files dropped into `chart_reload/requests/` by
//! starting an in-place chart database update. See the plugin's PROTOCOL.md
//! (https://github.com/hoffmang9/chart_reload_pi). The folder is OpenCPN's
//! local data folder, never the (possibly synced) chart folder, so a request
//! cannot reach another computer's OpenCPN.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::RemoteUpdate;

/// The protocol version this client speaks.
const PROTOCOL: &str = "1";
const FOLDER: &str = "chart_reload";

/// A running plugin, found by [`find`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Plugin {
    /// `<OpenCPN data folder>/chart_reload`.
    pub dir: PathBuf,
    /// The OpenCPN process the plugin runs in.
    pub pid: u32,
    /// The plugin's version, as it reports it.
    pub version: String,
}

/// OpenCPN data folders to look in, most likely first: `configured` alone
/// if set, else the platform defaults (see the plugin's PROTOCOL.md).
pub(crate) fn data_dirs(configured: Option<&Path>) -> Vec<PathBuf> {
    if let Some(dir) = configured {
        return vec![dir.to_path_buf()];
    }
    if cfg!(windows) {
        let program_data =
            std::env::var_os("PROGRAMDATA").unwrap_or_else(|| "C:\\ProgramData".into());
        return vec![PathBuf::from(program_data).join("opencpn")];
    }
    let Some(home) = crate::config::home_dir() else {
        return Vec::new();
    };
    if cfg!(target_os = "macos") {
        vec![home.join("Library/Preferences/opencpn")]
    } else {
        vec![
            home.join(".opencpn"),
            home.join(".var/app/org.opencpn.OpenCPN/config/opencpn"),
        ]
    }
}

/// The plugin, if one of `data_dirs` has an `alive` file for our protocol
/// whose OpenCPN is one of `opencpn_pids` (a crash leaves a stale file).
pub(super) fn find(data_dirs: &[PathBuf], opencpn_pids: &[u32]) -> Option<Plugin> {
    data_dirs.iter().find_map(|data_dir| {
        let dir = data_dir.join(FOLDER);
        let alive = fs::read_to_string(dir.join("alive")).ok()?;
        if field(&alive, "protocol")? != PROTOCOL {
            return None;
        }
        let pid: u32 = field(&alive, "pid")?.parse().ok()?;
        if !opencpn_pids.contains(&pid) {
            return None;
        }
        let version = field(&alive, "version").unwrap_or("unknown").to_string();
        Some(Plugin { dir, pid, version })
    })
}

/// The value of `key` in `key=value` lines.
fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, value)| value.trim())
}

/// Drop a request for the plugin and wait up to `timeout` for its answer,
/// checking every `poll`.
///
/// - `started` or `queued`: [`RemoteUpdate::Started`]; OpenCPN loads the
///   charts.
/// - `failed`: [`RemoteUpdate::Failed`] with the plugin's message.
/// - The request is gone with no result: [`RemoteUpdate::Failed`] at once.
///   The plugin always writes the result before deleting the request, so
///   this means it could not write one (a full disk, say) and no answer is
///   coming; its reason is in OpenCPN's log.
/// - No answer in time: [`RemoteUpdate::Busy`]. The plugin holds requests
///   while OpenCPN cannot update (its settings dialog is open, say), and the
///   request is left in place so it still runs later.
pub(super) fn request_reload(plugin: &Plugin, timeout: Duration, poll: Duration) -> RemoteUpdate {
    let requests = plugin.dir.join("requests");
    if let Err(error) = fs::create_dir_all(&requests) {
        return RemoteUpdate::Failed(format!("cannot create {}: {error}", requests.display()));
    }
    let id = format!(
        "{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or_default(),
        std::process::id()
    );
    let request = requests.join(format!("{id}.request"));
    let tmp = requests.join(format!("{id}.request.tmp"));
    let body = format!("from=enc-sync {}\n", env!("CARGO_PKG_VERSION"));
    if let Err(error) = fs::write(&tmp, body).and_then(|()| fs::rename(&tmp, &request)) {
        let _ = fs::remove_file(&tmp);
        return RemoteUpdate::Failed(format!("cannot write {}: {error}", request.display()));
    }

    let result = requests.join(format!("{id}.result"));
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(outcome) = take_result(&result) {
            return outcome;
        }
        // The plugin writes the result before deleting the request, so a
        // request gone with no result was removed unanswered. Look for the
        // result once more: it may have landed between the two checks.
        if matches!(request.try_exists(), Ok(false)) {
            return take_result(&result).unwrap_or_else(|| {
                RemoteUpdate::Failed(
                    "chart_reload plugin removed the request without answering; \
                     see OpenCPN's log"
                        .to_string(),
                )
            });
        }
        if Instant::now() >= deadline {
            log::warn!(
                "OpenCPN's chart_reload plugin did not answer within {}s; \
                 it will reload the charts when it can",
                timeout.as_secs()
            );
            return RemoteUpdate::Busy;
        }
        thread::sleep(poll);
    }
}

/// The outcome in `result`, deleting the file, if the plugin has written it.
fn take_result(result: &Path) -> Option<RemoteUpdate> {
    let text = fs::read_to_string(result).ok()?;
    let _ = fs::remove_file(result);
    Some(classify(&text))
}

/// Map a result file to an outcome.
fn classify(result: &str) -> RemoteUpdate {
    match field(result, "status") {
        Some("started" | "queued") => RemoteUpdate::Started,
        Some("failed") => RemoteUpdate::Failed(format!(
            "chart_reload plugin: {}",
            field(result, "message").unwrap_or("no reason given")
        )),
        other => RemoteUpdate::Failed(format!(
            "chart_reload plugin answered with unknown status {other:?}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_alive(data_dir: &Path, text: &str) {
        let dir = data_dir.join(FOLDER);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("alive"), text).unwrap();
    }

    #[test]
    fn finds_a_plugin_in_a_running_opencpn() {
        let data = tempfile::TempDir::new().unwrap();
        write_alive(data.path(), "pid=4242\nprotocol=1\nversion=0.1.0\n");
        let dirs = vec![PathBuf::from("/no/such/dir"), data.path().to_path_buf()];
        assert_eq!(
            find(&dirs, &[17, 4242]),
            Some(Plugin {
                dir: data.path().join(FOLDER),
                pid: 4242,
                version: "0.1.0".to_string()
            })
        );
    }

    #[test]
    fn ignores_stale_or_foreign_alive_files() {
        let data = tempfile::TempDir::new().unwrap();
        let dirs = vec![data.path().to_path_buf()];
        // No file.
        assert_eq!(find(&dirs, &[4242]), None);
        // Its OpenCPN is gone (a crash left the file).
        write_alive(data.path(), "pid=4242\nprotocol=1\n");
        assert_eq!(find(&dirs, &[17]), None);
        // A protocol this client does not speak.
        write_alive(data.path(), "pid=4242\nprotocol=2\n");
        assert_eq!(find(&dirs, &[4242]), None);
        // Garbage.
        write_alive(data.path(), "pid=many\nprotocol=1\n");
        assert_eq!(find(&dirs, &[4242]), None);
    }

    #[test]
    fn configured_data_dir_replaces_the_defaults() {
        assert_eq!(
            data_dirs(Some(Path::new("/srv/opencpn"))),
            vec![PathBuf::from("/srv/opencpn")]
        );
        assert!(!data_dirs(None).is_empty());
    }

    #[test]
    fn classifies_results() {
        assert_eq!(classify("status=started\n"), RemoteUpdate::Started);
        assert_eq!(classify("status=queued\n"), RemoteUpdate::Started);
        assert_eq!(
            classify("status=failed\nmessage=no charts\n"),
            RemoteUpdate::Failed("chart_reload plugin: no charts".to_string())
        );
        assert!(matches!(
            classify("status=maybe\n"),
            RemoteUpdate::Failed(_)
        ));
        assert!(matches!(classify(""), RemoteUpdate::Failed(_)));
    }

    fn plugin_in(dir: &tempfile::TempDir) -> Plugin {
        Plugin {
            dir: dir.path().join(FOLDER),
            pid: 1,
            version: "test".to_string(),
        }
    }

    /// Answer the first request that appears with `result`, as the plugin
    /// does: write the result, then delete the request. With no `result`,
    /// delete it unanswered, as the plugin does when it cannot write one.
    fn answer_once(requests: PathBuf, result: Option<&'static str>) -> thread::JoinHandle<String> {
        thread::spawn(move || loop {
            let found = fs::read_dir(&requests).ok().and_then(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .find(|path| path.extension().is_some_and(|ext| ext == "request"))
            });
            if let Some(request) = found {
                let body = fs::read_to_string(&request).unwrap();
                if let Some(result) = result {
                    // Like the plugin: write aside, then rename, so the
                    // result never appears half-written.
                    let tmp = request.with_extension("result.tmp");
                    fs::write(&tmp, result).unwrap();
                    fs::rename(&tmp, request.with_extension("result")).unwrap();
                }
                fs::remove_file(&request).unwrap();
                return body;
            }
            thread::sleep(Duration::from_millis(10));
        })
    }

    #[test]
    fn a_request_is_answered_and_cleaned_up() {
        let data = tempfile::TempDir::new().unwrap();
        let plugin = plugin_in(&data);
        let requests = plugin.dir.join("requests");
        fs::create_dir_all(&requests).unwrap();
        let answerer = answer_once(requests.clone(), Some("status=started\n"));
        let outcome = request_reload(&plugin, Duration::from_secs(10), Duration::from_millis(10));
        assert_eq!(outcome, RemoteUpdate::Started);
        assert!(answerer.join().unwrap().starts_with("from=enc-sync "));
        assert_eq!(
            fs::read_dir(&requests).unwrap().count(),
            0,
            "files left behind"
        );
    }

    #[test]
    fn a_failed_answer_keeps_the_message() {
        let data = tempfile::TempDir::new().unwrap();
        let plugin = plugin_in(&data);
        fs::create_dir_all(plugin.dir.join("requests")).unwrap();
        let answerer = answer_once(
            plugin.dir.join("requests"),
            Some("status=failed\nmessage=busy\n"),
        );
        let outcome = request_reload(&plugin, Duration::from_secs(10), Duration::from_millis(10));
        answerer.join().unwrap();
        assert_eq!(
            outcome,
            RemoteUpdate::Failed("chart_reload plugin: busy".to_string())
        );
    }

    #[test]
    fn a_request_removed_unanswered_fails_at_once() {
        let data = tempfile::TempDir::new().unwrap();
        let plugin = plugin_in(&data);
        let requests = plugin.dir.join("requests");
        fs::create_dir_all(&requests).unwrap();
        let answerer = answer_once(requests.clone(), None);
        let started = Instant::now();
        let outcome = request_reload(&plugin, Duration::from_secs(60), Duration::from_millis(10));
        answerer.join().unwrap();
        assert!(
            matches!(&outcome, RemoteUpdate::Failed(message) if message.contains("without answering")),
            "{outcome:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "waited for the timeout"
        );
        assert_eq!(
            fs::read_dir(&requests).unwrap().count(),
            0,
            "files left behind"
        );
    }

    #[test]
    fn no_answer_is_busy_and_leaves_the_request_queued() {
        let data = tempfile::TempDir::new().unwrap();
        let plugin = plugin_in(&data);
        let outcome = request_reload(
            &plugin,
            Duration::from_millis(50),
            Duration::from_millis(10),
        );
        assert_eq!(outcome, RemoteUpdate::Busy);
        let left: Vec<_> = fs::read_dir(plugin.dir.join("requests"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 1);
        assert!(left[0].ends_with(".request"), "{left:?}");
    }
}
