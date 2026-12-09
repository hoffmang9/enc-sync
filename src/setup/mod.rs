//! `enc-sync setup`, which the macOS app runs when opened from Finder: set
//! enc-sync up to keep OpenCPN's charts current.
//!
//! On every platform it first checks that OpenCPN is installed and has an
//! ENC chart from its Chart Downloader (`ENC/US_WA` and the like), which is
//! what enc-sync updates, and otherwise says which to install first. The
//! rest only works on macOS so far (see `macos.rs`).

// Its editing is only used on macOS so far.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod ini;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod plugin;

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::opencpn::{data_dirs, find_opencpn};
use ini::{chart_dirs, find_chart_dir, Ini};

/// An installed OpenCPN with ENC charts enc-sync updates.
struct OpenCpn {
    exe: PathBuf,
    /// Its settings file, in its data folder.
    settings: PathBuf,
    /// The folder holding the `ENC` folder with the charts.
    chart_dir: PathBuf,
}

const INSTALL_OPENCPN: &str = "Please install OpenCPN first.\n\n\
    Download it from opencpn.org, then open enc-sync again.";
const INSTALL_ENC: &str = "Please install an ENC chart first.\n\n\
    In OpenCPN, open Options > Charts > Chart Downloader and download the \
    NOAA ENC charts for your area, then open enc-sync again.";

/// Run setup, with the chart_reload_pi tarball at `plugin` (default: the
/// one in the app). Errors are also shown in a dialog.
#[cfg(target_os = "macos")]
pub fn setup(plugin: Option<PathBuf>) -> Result<()> {
    let result = find_opencpn_with_charts().and_then(|opencpn| macos::run(&opencpn, plugin));
    if let Err(error) = &result {
        let _ = macos::message(&format!("{error:#}"));
    }
    result
}

/// Check that OpenCPN and its ENC charts are in place; the rest of setup
/// only works on macOS so far.
#[cfg(not(target_os = "macos"))]
pub fn setup(_plugin: Option<PathBuf>) -> Result<()> {
    let opencpn = find_opencpn_with_charts()?;
    anyhow::bail!(
        "Found OpenCPN ({}), its settings ({}) and ENC charts in {}, but the rest \
         of enc-sync setup only works on macOS so far. README.md describes setting \
         enc-sync up by hand.",
        opencpn.exe.display(),
        opencpn.settings.display(),
        opencpn.chart_dir.display()
    )
}

/// OpenCPN, if it is installed and has an ENC chart enc-sync updates;
/// otherwise an error saying which to install first.
fn find_opencpn_with_charts() -> Result<OpenCpn> {
    let exe = find_opencpn(None).context(INSTALL_OPENCPN)?;
    // OpenCPN writes its settings when it first runs.
    let settings = settings_file().context(INSTALL_ENC)?;
    let ini = Ini::parse(&String::from_utf8_lossy(&fs::read(&settings)?));
    let chart_dir = find_chart_dir(&chart_dirs(&ini)).context(INSTALL_ENC)?;
    Ok(OpenCpn {
        exe,
        settings,
        chart_dir,
    })
}

/// OpenCPN's settings file, in the first of its data folders that has one.
fn settings_file() -> Option<PathBuf> {
    let name = if cfg!(any(windows, target_os = "macos")) {
        "opencpn.ini"
    } else {
        "opencpn.conf"
    };
    data_dirs(None)
        .into_iter()
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_env::EnvGuard;

    #[test]
    fn finds_the_settings_file_in_any_opencpn_data_folder() {
        let home = tempfile::TempDir::new().unwrap();
        let _home = EnvGuard::override_home_dirs(home.path());
        assert_eq!(settings_file(), None);

        // The last data folder: the Flatpak one on Linux.
        let dir = data_dirs(None).pop().unwrap();
        let name = if cfg!(target_os = "macos") {
            "opencpn.ini"
        } else {
            "opencpn.conf"
        };
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), "").unwrap();
        assert_eq!(settings_file(), Some(dir.join(name)));
    }
}
