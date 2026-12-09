use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Config {
    /// OpenCPN base chart directory (`BaseChartDir`). ENC sources live under
    /// `{chart_dir}/ENC/…` using OpenCPN's default folder names.
    pub chart_dir: PathBuf,
    /// Two-letter state codes → at least sync matching `ENC/US_XX` folders.
    #[serde(default)]
    pub states: Vec<String>,
    /// NOAA region numbers as strings → at least sync matching `ENC/US_REGIONxx` folders.
    #[serde(default)]
    pub regions: Vec<String>,
    /// Coast Guard district numbers as strings → at least sync matching `ENC/US_CGDxx` folders.
    #[serde(default)]
    pub coast_guard_districts: Vec<String>,
    /// At least sync the national `ENC/US` folder (`ENCProdCat.xml`).
    #[serde(default)]
    pub all_enc: bool,
    /// At least sync US Army Corps inland ENC folders (`US_INLAND`, `US_INLAND_BUOYS`,
    /// `US_INLAND_OVERLAYS`).
    #[serde(default)]
    pub inland: bool,
    /// Optional base URL for catalog downloads (testing or mirrors). When set,
    /// each source loads `{catalog_base_url}/{catalog_filename}` instead of its
    /// default NOAA/ACE URL.
    #[serde(default)]
    pub catalog_base_url: Option<String>,
    /// After charts change, ask a running OpenCPN to rescan its chart
    /// directories in place: through the chart_reload_pi plugin if it runs,
    /// else with `opencpn --remote --update_charts`.
    #[serde(default = "default_true")]
    pub update_running_opencpn: bool,
    /// Quit and relaunch OpenCPN to load changed charts: always when
    /// `update_running_opencpn` is off, otherwise only as a fallback when the
    /// running OpenCPN cannot update in place. Also starts OpenCPN if it is
    /// not running.
    #[serde(default = "default_true")]
    pub restart_opencpn: bool,
    /// Pass `-D` (full chart database rebuild) when (re)starting OpenCPN.
    #[serde(default = "default_true")]
    pub rebuild_chart_db: bool,
    /// OpenCPN executable to run. Defaults to `opencpn` on `PATH`, then where
    /// OpenCPN's installers put it: `/Applications/OpenCPN.app` on macOS,
    /// `Program Files\OpenCPN` on Windows, a Flatpak install on Linux.
    #[serde(default)]
    pub opencpn_path: Option<PathBuf>,
    /// OpenCPN's data folder (the one holding `opencpn.ini`), where the
    /// chart_reload_pi plugin takes requests. Defaults to the platform's
    /// usual folder; set it for `--configdir` or portable installs.
    #[serde(default)]
    pub opencpn_data_dir: Option<PathBuf>,
}

fn default_true() -> bool {
    true
}

pub fn load_config(path: &Path) -> Result<Config> {
    let text =
        fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))?;
    let mut config: Config =
        toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?;
    config.chart_dir = validate_chart_dir(&config.chart_dir)?;
    if let Some(path) = &config.opencpn_path {
        config.opencpn_path = Some(validate_opencpn_path(path)?);
    }
    if let Some(dir) = &config.opencpn_data_dir {
        config.opencpn_data_dir = Some(expand_path(dir)?);
    }
    Ok(config)
}

/// Expand `~` and require an existing file, so a typo fails before any
/// download instead of after.
fn validate_opencpn_path(path: &Path) -> Result<PathBuf> {
    let expanded = expand_path(path)?;
    if !expanded.is_file() {
        bail!(
            "opencpn_path {} does not exist or is not a file",
            expanded.display()
        );
    }
    Ok(expanded)
}

#[cfg(any(test, feature = "test-helpers"))]
impl Config {
    /// A config syncing nothing extra and never touching OpenCPN.
    pub fn for_tests(chart_dir: PathBuf) -> Self {
        Self {
            chart_dir,
            states: vec![],
            regions: vec![],
            coast_guard_districts: vec![],
            all_enc: false,
            inland: false,
            catalog_base_url: None,
            update_running_opencpn: false,
            restart_opencpn: false,
            rebuild_chart_db: false,
            opencpn_path: None,
            opencpn_data_dir: None,
        }
    }
}

fn validate_chart_dir(path: &Path) -> Result<PathBuf> {
    let expanded = expand_path(path)?;
    if chart_dir_is_blank(&expanded) {
        bail!("chart_dir must not be empty");
    }
    if expanded.is_file() {
        bail!(
            "chart_dir {} is a file, not a directory",
            expanded.display()
        );
    }
    if let Some(message) = legacy_chart_dir_message(&expanded) {
        bail!("{message}");
    }
    Ok(expanded)
}

fn legacy_chart_dir_message(path: &Path) -> Option<String> {
    let folder = path.file_name()?.to_str()?;
    let parent = path.parent()?;
    if !parent
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("ENC"))
    {
        return None;
    }

    if folder.eq_ignore_ascii_case("US") {
        return Some(format!(
            "chart_dir {} looks like the pre-2.x single-catalog path (.../ENC/US); \
             set chart_dir to the OpenCPN base directory (parent of ENC/) instead",
            path.display()
        ));
    }

    if folder.starts_with("US_") {
        return Some(format!(
            "chart_dir {} points at ENC/{folder}; \
             set chart_dir to the OpenCPN base directory (parent of ENC/) instead",
            path.display()
        ));
    }

    None
}

pub(crate) fn prepare_chart_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("creating chart directory {}", path.display()))
}

fn chart_dir_is_blank(path: &Path) -> bool {
    path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty())
}

pub fn expand_path(path: &Path) -> Result<PathBuf> {
    let Some(raw) = path.to_str() else {
        return Ok(path.to_path_buf());
    };
    if !raw.starts_with('~') {
        return Ok(path.to_path_buf());
    }
    if home_dir().is_none() {
        anyhow::bail!("cannot expand '{raw}': home directory is not set");
    }
    Ok(PathBuf::from(shellexpand::tilde(raw).into_owned()))
}

/// User home directory, matching [`shellexpand::tilde`] (`USERPROFILE` on Windows, `HOME` elsewhere).
pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn toml_path(path: &Path) -> String {
        path.display().to_string().replace('\\', "/")
    }

    #[test]
    fn load_config_expands_tilde_in_chart_dir() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
chart_dir = "~/Documents/Charts"
"#,
        )
        .unwrap();

        #[cfg(not(windows))]
        {
            let _home = crate::test_env::EnvGuard::override_home(dir.path());
            let config = load_config(&path).unwrap();
            assert_eq!(config.chart_dir, dir.path().join("Documents/Charts"));
        }

        #[cfg(windows)]
        {
            let config = load_config(&path).unwrap();
            let expected = home_dir()
                .expect("Windows profile directory")
                .join("Documents/Charts");
            assert_eq!(config.chart_dir, expected);
        }
    }

    #[test]
    fn load_config_parses_example_fields() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path().join("Documents/Charts");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            format!(
                r#"
chart_dir = "{}"
states = ["CA", "OR"]
regions = ["14"]
coast_guard_districts = ["11"]
all_enc = true
inland = true
restart_opencpn = false
"#,
                toml_path(&chart_dir)
            ),
        )
        .unwrap();

        let config = load_config(&path).unwrap();
        assert_eq!(config.chart_dir, chart_dir);
        assert_eq!(config.states, vec!["CA", "OR"]);
        assert_eq!(config.regions, vec!["14"]);
        assert_eq!(config.coast_guard_districts, vec!["11"]);
        assert!(config.all_enc);
        assert!(config.inland);
        assert!(!config.restart_opencpn);
        assert!(config.rebuild_chart_db);
        assert!(config.update_running_opencpn);
        assert_eq!(config.opencpn_path, None);
    }

    #[test]
    fn load_config_parses_opencpn_reload_fields() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path().join("Charts");
        let opencpn = dir.path().join("opencpn");
        fs::write(&opencpn, b"").unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            format!(
                r#"
chart_dir = "{}"
update_running_opencpn = false
opencpn_path = "{}"
"#,
                toml_path(&chart_dir),
                toml_path(&opencpn)
            ),
        )
        .unwrap();

        let config = load_config(&path).unwrap();
        assert!(!config.update_running_opencpn);
        assert!(config.restart_opencpn);
        assert_eq!(config.opencpn_path, Some(opencpn));
    }

    #[test]
    fn load_config_rejects_missing_opencpn_path() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path().join("Charts");
        let missing = dir.path().join("no-such-opencpn");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            format!(
                r#"
chart_dir = "{}"
opencpn_path = "{}"
"#,
                toml_path(&chart_dir),
                toml_path(&missing)
            ),
        )
        .unwrap();

        let error = load_config(&path).unwrap_err();
        assert!(
            format!("{error:#}").contains("no-such-opencpn"),
            "{error:#}"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn load_config_expands_tilde_in_opencpn_path() {
        let dir = TempDir::new().unwrap();
        let _home = crate::test_env::EnvGuard::override_home(dir.path());
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        fs::write(dir.path().join("bin/opencpn"), b"").unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
chart_dir = "~/Charts"
opencpn_path = "~/bin/opencpn"
"#,
        )
        .unwrap();

        let config = load_config(&path).unwrap();
        assert_eq!(config.opencpn_path, Some(dir.path().join("bin/opencpn")));
    }

    #[test]
    fn load_config_rejects_empty_chart_dir() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, r#"chart_dir = """#).unwrap();

        let error = load_config(&path).unwrap_err();
        assert!(
            error.to_string().contains("chart_dir must not be empty"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn load_config_rejects_legacy_enc_us_path() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let legacy = dir.path().join("Documents/Charts/ENC/US");
        fs::write(
            &path,
            format!(
                r#"
chart_dir = "{}"
"#,
                toml_path(&legacy)
            ),
        )
        .unwrap();

        let error = load_config(&path).unwrap_err();
        assert!(
            error.to_string().contains("pre-2.x single-catalog path"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn load_config_rejects_legacy_state_subfolder_path() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let legacy = dir.path().join("Documents/Charts/ENC/US_CA");
        fs::write(
            &path,
            format!(
                r#"
chart_dir = "{}"
"#,
                toml_path(&legacy)
            ),
        )
        .unwrap();

        let error = load_config(&path).unwrap_err();
        assert!(
            error.to_string().contains("points at ENC/US_CA"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn prepare_chart_dir_creates_missing_path() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path().join("Documents/Charts/ENC/US_CA");
        assert!(!chart_dir.exists());

        prepare_chart_dir(&chart_dir).unwrap();
        assert!(chart_dir.is_dir());
    }
}
