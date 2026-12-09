//! Installing the chart_reload_pi plugin from its release tarball as
//! OpenCPN's "Import plugin..." does on macOS (`PluginHandler` in OpenCPN's
//! model/src/plugin_handler.cpp): the files under `Contents/PlugIns`,
//! `Contents/Resources` and `Contents/SharedSupport` go to the same folders
//! under `~/Library/Application Support/OpenCPN`, and
//! `plugins/install_data` in OpenCPN's data folder records the install, so
//! OpenCPN lists the plugin as imported and can update or remove it.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use tempfile::TempDir;

const FOLDERS: [&str; 3] = [
    "Contents/Resources",
    "Contents/SharedSupport",
    "Contents/PlugIns",
];

/// A plugin tarball, extracted to a temporary folder.
pub(super) struct Tarball {
    _extracted: TempDir,
    /// `Application Support/OpenCPN`, where the files go.
    app_support: PathBuf,
    /// The plugin's name and version, from its `metadata.xml`.
    pub name: String,
    pub version: String,
    metadata: String,
    /// Each file in the tarball, and where it is installed.
    files: Vec<(PathBuf, PathBuf)>,
}

impl Tarball {
    pub(super) fn open(path: &Path, app_support: &Path) -> Result<Self> {
        let extracted = TempDir::new()?;
        let status = Command::new("tar")
            .arg("-xzf")
            .arg(path)
            .arg("-C")
            .arg(extracted.path())
            .status()
            .context("running tar")?;
        if !status.success() {
            bail!("cannot extract the plugin tarball {}", path.display());
        }
        let root = fs::read_dir(extracted.path())?
            .find_map(|entry| Some(entry.ok()?.path()).filter(|path| path.is_dir()))
            .with_context(|| format!("{} has no folder", path.display()))?;
        let metadata = fs::read_to_string(root.join("metadata.xml"))
            .with_context(|| format!("{} has no metadata.xml", path.display()))?;
        let mut files = Vec::new();
        for file in walk(extracted.path())? {
            let relative = file.strip_prefix(extracted.path())?;
            if let Some(dest) = destination(relative, app_support)? {
                files.push((file, dest));
            }
        }
        Ok(Self {
            name: tag(&metadata, "name")?,
            version: tag(&metadata, "version")?,
            metadata,
            files,
            app_support: app_support.to_path_buf(),
            _extracted: extracted,
        })
    }

    /// The plugin libraries' file names, as OpenCPN's `[PlugIns/<name>]`
    /// settings name them.
    pub(super) fn libraries(&self) -> Vec<String> {
        let plugins = self.app_support.join("Contents/PlugIns");
        self.files
            .iter()
            .filter(|(_, dest)| dest.parent() == Some(plugins.as_path()))
            .filter_map(|(_, dest)| Some(dest.file_name()?.to_string_lossy().into_owned()))
            .collect()
    }

    /// Whether this version or a later one is installed, with all its files.
    pub(super) fn is_installed(&self, data_dir: &Path) -> bool {
        let installed = fs::read_to_string(self.record(data_dir, "version")).ok();
        installed.is_some_and(|installed| version_key(&installed) >= version_key(&self.version))
            && self.files.iter().all(|(_, dest)| dest.is_file())
    }

    /// Copy the files and record the install in `data_dir`, OpenCPN's data
    /// folder. OpenCPN must not be running.
    pub(super) fn install(&self, data_dir: &Path) -> Result<()> {
        for (source, dest) in &self.files {
            fs::create_dir_all(dest.parent().unwrap_or(dest))?;
            fs::copy(source, dest)
                .with_context(|| format!("copying the plugin to {}", dest.display()))?;
        }
        // A load stamp left by a crash at the last load stops OpenCPN loading
        // the library again.
        for library in self.libraries() {
            let stem = Path::new(&library).file_stem().unwrap_or_default();
            let _ = fs::remove_file(data_dir.join("load_stamps").join(stem));
        }

        fs::create_dir_all(data_dir.join("plugins/install_data/imports"))?;
        let list: String = self
            .files
            .iter()
            .map(|(_, dest)| format!("{}\n", dest.display()))
            .collect();
        fs::write(self.record(data_dir, "files"), list)?;
        let contents = self.app_support.join("Contents");
        let plugins = contents.join("PlugIns");
        fs::write(
            self.record(data_dir, "dirs"),
            format!(
                "share: {}\nlib64: {p}\nlib: {p}\nbin: {p}\n",
                contents.display(),
                p = plugins.display()
            ),
        )?;
        fs::write(self.record(data_dir, "version"), &self.version)?;
        let imported = self.metadata.replacen(
            "</plugin>",
            "  <is-imported>true</is-imported>\n</plugin>",
            1,
        );
        fs::write(
            data_dir.join(format!(
                "plugins/install_data/imports/{}.xml",
                self.name.to_lowercase()
            )),
            imported,
        )?;
        Ok(())
    }

    /// `plugins/install_data/<name>.<kind>` in OpenCPN's data folder.
    fn record(&self, data_dir: &Path, kind: &str) -> PathBuf {
        data_dir.join(format!(
            "plugins/install_data/{}.{kind}",
            self.name.to_lowercase()
        ))
    }
}

/// Where the tarball file at `relative` (its top folder first) is installed:
/// nowhere for files near the top, such as `metadata.xml`.
fn destination(relative: &Path, app_support: &Path) -> Result<Option<PathBuf>> {
    if relative.components().count() < 4 {
        return Ok(None);
    }
    let text = relative.to_string_lossy();
    for folder in FOLDERS {
        if let Some((_, rest)) = text.split_once(folder) {
            let rest = Path::new(rest.trim_start_matches('/'));
            if rest
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            {
                bail!("unexpected path {text} in the plugin tarball");
            }
            return Ok(Some(app_support.join(folder).join(rest)));
        }
    }
    bail!("unexpected file {text} in the plugin tarball")
}

/// The files under `dir`, in all its folders.
fn walk(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            files.extend(walk(&path)?);
        } else {
            files.push(path);
        }
    }
    Ok(files)
}

/// The text of `<tag>` in plugin metadata, trimmed.
fn tag(xml: &str, tag: &str) -> Result<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split_once(&open)
        .and_then(|(_, rest)| rest.split_once(&close))
        .map(|(value, _)| value.trim().to_string())
        .with_context(|| format!("the plugin's metadata.xml has no <{tag}>"))
}

/// `0.1.10` as `[0, 1, 10]`, to compare versions.
fn version_key(version: &str) -> Vec<u64> {
    version
        .trim()
        .split(['.', '-'])
        .map_while(|part| part.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOP: &str = "chart_reload_pi-0.1.1-darwin-wx32-11";
    const METADATA: &str = "<plugin version=\"1\">\n  <name> Chart Reload </name>\n  \
                            <version> 0.1.1 </version>\n</plugin>\n";

    /// A tarball shaped like chart_reload_pi's macOS release.
    fn tarball(dir: &Path) -> PathBuf {
        let top = dir.join("src").join(TOP);
        let plugins = top.join("OpenCPN.app/Contents/PlugIns");
        fs::create_dir_all(&plugins).unwrap();
        fs::write(top.join("metadata.xml"), METADATA).unwrap();
        fs::write(plugins.join("libchart_reload_pi.dylib"), "library").unwrap();
        let path = dir.join("plugin.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&path)
            .arg("-C")
            .arg(dir.join("src"))
            .arg(TOP)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    #[test]
    fn installs_like_opencpn_import() {
        let dir = TempDir::new().unwrap();
        let app_support = dir.path().join("Application Support/OpenCPN");
        let data_dir = dir.path().join("opencpn");
        fs::create_dir_all(data_dir.join("load_stamps")).unwrap();
        fs::write(data_dir.join("load_stamps/libchart_reload_pi"), "").unwrap();

        let plugin = Tarball::open(&tarball(dir.path()), &app_support).unwrap();
        assert_eq!(
            (plugin.name.as_str(), plugin.version.as_str()),
            ("Chart Reload", "0.1.1")
        );
        assert_eq!(plugin.libraries(), ["libchart_reload_pi.dylib"]);
        assert!(!plugin.is_installed(&data_dir));

        plugin.install(&data_dir).unwrap();
        let library = app_support.join("Contents/PlugIns/libchart_reload_pi.dylib");
        assert_eq!(fs::read_to_string(&library).unwrap(), "library");
        assert!(!data_dir.join("load_stamps/libchart_reload_pi").exists());
        let records = data_dir.join("plugins/install_data");
        assert_eq!(
            fs::read_to_string(records.join("chart reload.files")).unwrap(),
            format!("{}\n", library.display())
        );
        assert_eq!(
            fs::read_to_string(records.join("chart reload.version")).unwrap(),
            "0.1.1"
        );
        assert!(fs::read_to_string(records.join("imports/chart reload.xml"))
            .unwrap()
            .contains("<is-imported>true</is-imported>\n</plugin>"));
        assert!(plugin.is_installed(&data_dir));

        fs::write(records.join("chart reload.version"), "0.1.10").unwrap();
        assert!(plugin.is_installed(&data_dir));
        fs::write(records.join("chart reload.version"), "0.1.0").unwrap();
        assert!(!plugin.is_installed(&data_dir));
    }

    #[test]
    fn rejects_files_outside_the_plugin_folders() {
        let base = Path::new("/base");
        assert_eq!(
            destination(Path::new("top/metadata.xml"), base).unwrap(),
            None
        );
        assert!(destination(Path::new("top/OpenCPN.app/Contents/Other/x"), base).is_err());
        assert!(destination(Path::new("top/OpenCPN.app/Contents/PlugIns/../../x"), base).is_err());
    }
}
