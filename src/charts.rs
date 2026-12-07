use std::collections::BTreeMap;
use std::fs;
use std::io::{copy, Cursor, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use zip::read::ZipArchive;

use crate::atomic_file::Stager;
use crate::catalog::{Cell, Edition};
use crate::logging::{routine, LogOptions};

pub(crate) const UPDATE_DATA_FILENAME: &str = "chartdldr_pi.dat";
/// Per chart folder, the edition and update of each cell enc-sync installed.
pub(crate) const EDITIONS_FILENAME: &str = "enc-sync-editions.dat";
const EDITIONS_HEADER: &str = "# enc-sync: cell, edition, update number of each installed cell";
const USER_AGENT: &str = "enc-sync/0.1";
const ENC_ROOT: &str = "ENC_ROOT";

pub(crate) fn cell_key(cell_name: &str) -> String {
    cell_name.to_ascii_lowercase()
}

pub(crate) fn load_update_data(chart_dir: &Path) -> Result<BTreeMap<String, i64>> {
    let path = chart_dir.join(UPDATE_DATA_FILENAME);
    let mut data = BTreeMap::new();
    if !path.is_file() {
        return Ok(data);
    }
    for line in fs::read_to_string(&path)?.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(key), Some(value)) = (parts.next(), parts.next()) {
            if let Ok(timestamp) = value.parse::<i64>() {
                data.insert(cell_key(key), timestamp);
            }
        }
    }
    Ok(data)
}

pub(crate) fn save_update_data(
    chart_dir: &Path,
    data: &BTreeMap<String, i64>,
    stager: &Stager,
) -> Result<()> {
    let path = chart_dir.join(UPDATE_DATA_FILENAME);
    stager.write(&path, |file| {
        for (key, value) in data {
            writeln!(file, "{key} {value}")?;
        }
        Ok(())
    })
}

pub(crate) fn local_cell_mtime(chart_dir: &Path, cell_name: &str) -> Option<i64> {
    fn mtime(path: &Path) -> Option<i64> {
        path.metadata()
            .ok()?
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs() as i64)
    }

    let direct = chart_dir.join(cell_name);
    if direct.is_dir() {
        return mtime(&direct);
    }

    let lower = cell_key(cell_name);
    fs::read_dir(chart_dir)
        .ok()?
        .filter_map(Result::ok)
        .find_map(|entry| {
            if entry.file_type().ok()?.is_dir()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&lower)
            {
                mtime(&entry.path())
            } else {
                None
            }
        })
}

/// What is known about the cells installed in one chart folder, and whether
/// each of its files needs saving.
#[derive(Debug, Default)]
pub(crate) struct Installed {
    /// `chartdldr_pi.dat`, shared with OpenCPN's Chart Downloader: the zip
    /// timestamp of each installed cell.
    timestamps: BTreeMap<String, i64>,
    /// `enc-sync-editions.dat`: the edition and update of each installed cell.
    editions: BTreeMap<String, Edition>,
    timestamps_changed: bool,
    editions_changed: bool,
}

impl Installed {
    pub(crate) fn load(chart_dir: &Path) -> Result<Self> {
        Ok(Self {
            timestamps: load_update_data(chart_dir)?,
            editions: load_editions(chart_dir)?,
            ..Self::default()
        })
    }

    /// Whether any cell's edition is recorded.
    pub(crate) fn has_editions(&self) -> bool {
        !self.editions.is_empty()
    }

    /// Whether the installed copy of `cell` is current, so it need not be
    /// downloaded. `previous` is the cell as listed in the catalog the last
    /// run left behind, if any.
    ///
    /// With an edition in the catalog (NOAA), the cell must be on disk and
    /// its recorded edition must match; the zip date is ignored, since NOAA
    /// rebuilds every zip each night. With no edition recorded (installed by
    /// an older enc-sync or by Chart Downloader), the cell is current if its
    /// zip is at least as new as the catalog's, or at least as new as the
    /// previous catalog's and the edition has not changed since. Without an
    /// edition in the catalog (IENC), only zip dates are compared.
    pub(crate) fn is_current(
        &self,
        chart_dir: &Path,
        cell: &Cell,
        previous: Option<&Cell>,
    ) -> bool {
        let key = cell_key(&cell.name);
        let on_disk = local_cell_mtime(chart_dir, &cell.name);
        let Some(edition) = cell.edition else {
            return self
                .timestamps
                .get(&key)
                .copied()
                .or(on_disk)
                .is_some_and(|local| local >= cell.timestamp);
        };
        let Some(mtime) = on_disk else {
            return false;
        };
        if let Some(installed) = self.editions.get(&key) {
            return *installed == edition;
        }
        let local = self.timestamps.get(&key).copied().unwrap_or(mtime);
        local >= cell.timestamp
            || previous.is_some_and(|previous| {
                previous.edition == Some(edition) && local >= previous.timestamp
            })
    }

    /// Record that the installed copy of `cell` is current. Its timestamp
    /// moves up to the catalog's, so Chart Downloader sees it as current too.
    pub(crate) fn record_current(&mut self, cell: &Cell) {
        let key = cell_key(&cell.name);
        let timestamp = self
            .timestamps
            .get(&key)
            .map_or(cell.timestamp, |&local| local.max(cell.timestamp));
        self.set(key, timestamp, cell.edition);
    }

    /// Record that `cell` was just downloaded from the catalog.
    pub(crate) fn record_download(&mut self, cell: &Cell) {
        self.set(cell_key(&cell.name), cell.timestamp, cell.edition);
    }

    fn set(&mut self, key: String, timestamp: i64, edition: Option<Edition>) {
        if self.timestamps.get(&key) != Some(&timestamp) {
            self.timestamps.insert(key.clone(), timestamp);
            self.timestamps_changed = true;
        }
        if let Some(edition) = edition {
            if self.editions.get(&key) != Some(&edition) {
                self.editions.insert(key, edition);
                self.editions_changed = true;
            }
        }
    }

    /// Write the files whose content changed since they were loaded.
    pub(crate) fn save(&mut self, chart_dir: &Path, stager: &Stager) -> Result<()> {
        if self.timestamps_changed {
            save_update_data(chart_dir, &self.timestamps, stager)?;
            self.timestamps_changed = false;
        }
        if self.editions_changed {
            save_editions(chart_dir, &self.editions, stager)?;
            self.editions_changed = false;
        }
        Ok(())
    }
}

pub(crate) fn load_editions(chart_dir: &Path) -> Result<BTreeMap<String, Edition>> {
    let path = chart_dir.join(EDITIONS_FILENAME);
    let mut editions = BTreeMap::new();
    if !path.is_file() {
        return Ok(editions);
    }
    for line in fs::read_to_string(&path)?.lines() {
        if line.starts_with('#') {
            continue;
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        if let [key, edition, update] = fields[..] {
            if let (Ok(edition), Ok(update)) = (edition.parse(), update.parse()) {
                editions.insert(cell_key(key), Edition { edition, update });
            }
        }
    }
    Ok(editions)
}

pub(crate) fn save_editions(
    chart_dir: &Path,
    editions: &BTreeMap<String, Edition>,
    stager: &Stager,
) -> Result<()> {
    let path = chart_dir.join(EDITIONS_FILENAME);
    stager.write(&path, |file| {
        writeln!(file, "{EDITIONS_HEADER}")?;
        for (key, edition) in editions {
            writeln!(file, "{key} {} {}", edition.edition, edition.update)?;
        }
        Ok(())
    })
}

fn fetch_url(url: &str) -> Result<Vec<u8>> {
    let mut response = ureq::get(url)
        .header("User-Agent", USER_AGENT)
        .call()
        .with_context(|| format!("GET {url}"))?;
    response
        .body_mut()
        .read_to_vec()
        .with_context(|| format!("reading response body from {url}"))
}

pub(crate) fn download_catalog(
    catalog_url: &str,
    chart_dir: &Path,
    catalog_filename: &str,
    log: LogOptions,
    stager: &Stager,
) -> Result<PathBuf> {
    let catalog_path = chart_dir.join(catalog_filename);

    routine(log, &format!("Downloading catalog {catalog_url}"));
    let catalog_url = catalog_url.to_string();
    stager.write(&catalog_path, |file| {
        file.write_all(&fetch_url(&catalog_url)?)?;
        Ok(())
    })?;
    routine(log, &format!("Catalog saved to {}", catalog_path.display()));
    Ok(catalog_path)
}

fn extract_enc_zip(zip: impl Read + Seek, target_dir: &Path, stager: &Stager) -> Result<()> {
    fs::create_dir_all(target_dir)?;
    let target_dir = target_dir
        .canonicalize()
        .unwrap_or_else(|_| target_dir.to_path_buf());

    let mut archive = ZipArchive::new(zip)?;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let entry_name = entry.name()?;
        let rel_components = zip_entry_rel_components(&entry_name)?;
        if rel_components.is_empty() {
            continue;
        }

        let mut dest = target_dir.clone();
        for component in &rel_components {
            match component {
                Component::Normal(part) => dest.push(part),
                Component::CurDir => {}
                _ => bail!("zip entry escapes target dir: {}", entry_name),
            }
        }
        if !dest.starts_with(&target_dir) {
            bail!("zip entry escapes target dir: {}", entry_name);
        }

        if entry.is_dir() || entry_name.ends_with('/') {
            fs::create_dir_all(&dest)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        stager.write(&dest, |file| {
            copy(&mut entry, file)?;
            Ok(())
        })?;
    }

    Ok(())
}

fn zip_entry_rel_components(entry_name: &str) -> Result<Vec<Component<'_>>> {
    let components: Vec<_> = Path::new(entry_name).components().collect();
    for component in &components {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            _ => bail!("zip entry escapes target dir: {entry_name}"),
        }
    }
    let rel = if matches!(
        components.first(),
        Some(Component::Normal(name)) if name.to_str() == Some(ENC_ROOT)
    ) {
        components[1..].to_vec()
    } else {
        components
    };
    Ok(rel)
}

pub(crate) fn download_cell(chart_dir: &Path, cell: &Cell, stager: &Stager) -> Result<()> {
    // Extract from memory: no zip file is written to chart_dir.
    let bytes = fetch_url(&cell.url)?;
    extract_enc_zip(Cursor::new(bytes), chart_dir, stager)?;

    let cell_dir = chart_dir.join(&cell.name);
    if cell_dir.is_dir() {
        filetime::set_file_mtime(&cell_dir, file_time_from_timestamp(cell.timestamp))?;
    }

    Ok(())
}

fn file_time_from_timestamp(timestamp: i64) -> filetime::FileTime {
    filetime::FileTime::from_unix_time(timestamp, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::TempDir;

    fn stager(target: &Path) -> Stager {
        Stager::for_target(target).unwrap()
    }

    fn sample_cell(name: &str) -> Cell {
        Cell {
            name: name.to_string(),
            url: format!("https://example.test/{name}.zip"),
            timestamp: 1_700_000_000,
            edition: None,
        }
    }

    #[test]
    fn update_data_roundtrip_and_missing_file() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();

        let empty = load_update_data(chart_dir).unwrap();
        assert!(empty.is_empty());

        let mut data = BTreeMap::new();
        data.insert("us5ca01m".to_string(), 1_700_000_000);
        data.insert("us5or02m".to_string(), 1_700_000_001);
        save_update_data(chart_dir, &data, &Stager::for_target(chart_dir).unwrap()).unwrap();

        let loaded = load_update_data(chart_dir).unwrap();
        assert_eq!(loaded, data);

        let dat_path = chart_dir.join(UPDATE_DATA_FILENAME);
        let text = fs::read_to_string(dat_path).unwrap();
        assert!(text.contains("us5ca01m 1700000000"));
    }

    const EDITION: Edition = Edition {
        edition: 12,
        update: 3,
    };

    /// A NOAA cell: `sample_cell` with an edition.
    fn noaa_cell(name: &str, timestamp: i64, edition: Edition) -> Cell {
        Cell {
            timestamp,
            edition: Some(edition),
            ..sample_cell(name)
        }
    }

    fn installed(timestamps: &[(&str, i64)], editions: &[(&str, Edition)]) -> Installed {
        Installed {
            timestamps: timestamps
                .iter()
                .map(|(key, value)| (key.to_string(), *value))
                .collect(),
            editions: editions
                .iter()
                .map(|(key, value)| (key.to_string(), *value))
                .collect(),
            ..Installed::default()
        }
    }

    #[test]
    fn cells_without_an_edition_compare_zip_dates() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        let cell = sample_cell("US5CA01M");
        let ts = cell.timestamp;

        // Not installed.
        assert!(!installed(&[], &[]).is_current(chart_dir, &cell, None));
        // Recorded in chartdldr_pi.dat: current unless the catalog's zip is newer.
        assert!(!installed(&[("us5ca01m", ts - 1)], &[]).is_current(chart_dir, &cell, None));
        assert!(installed(&[("us5ca01m", ts)], &[]).is_current(chart_dir, &cell, None));
        assert!(installed(&[("us5ca01m", ts + 1)], &[]).is_current(chart_dir, &cell, None));
        // A recorded edition does not count without one in the catalog.
        assert!(
            !installed(&[("us5ca01m", ts - 1)], &[("us5ca01m", EDITION)])
                .is_current(chart_dir, &cell, None)
        );

        // Not recorded: the cell directory's modification time counts.
        let cell_dir = chart_dir.join("us5ca01m");
        fs::create_dir_all(&cell_dir).unwrap();
        filetime::set_file_mtime(&cell_dir, file_time_from_timestamp(ts - 1)).unwrap();
        assert!(!installed(&[], &[]).is_current(chart_dir, &cell, None));
        filetime::set_file_mtime(&cell_dir, file_time_from_timestamp(ts)).unwrap();
        assert!(installed(&[], &[]).is_current(chart_dir, &cell, None));
    }

    #[test]
    fn cells_with_a_recorded_edition_compare_editions_not_zip_dates() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        let old = 1_700_000_000;
        // NOAA rebuilt the zip: newer zip date, same edition.
        let cell = noaa_cell("US5CA01M", old + 86_400, EDITION);
        let current = installed(&[("us5ca01m", old)], &[("us5ca01m", EDITION)]);

        // Recorded, but the cell is not on disk.
        assert!(!current.is_current(chart_dir, &cell, None));

        fs::create_dir_all(chart_dir.join("US5CA01M")).unwrap();
        assert!(current.is_current(chart_dir, &cell, None));

        // A new update or a new edition is downloaded, whatever the zip date.
        for edition in [
            Edition {
                edition: 12,
                update: 4,
            },
            Edition {
                edition: 13,
                update: 0,
            },
        ] {
            let changed = noaa_cell("US5CA01M", old, edition);
            assert!(!current.is_current(chart_dir, &changed, None), "{edition}");
        }
    }

    #[test]
    fn cells_installed_before_editions_were_recorded() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        fs::create_dir_all(chart_dir.join("US5CA01M")).unwrap();
        let installed_at = 1_700_000_000;
        let legacy = installed(&[("us5ca01m", installed_at)], &[]);
        let previous = noaa_cell("US5CA01M", installed_at, EDITION);
        let rebuilt = noaa_cell("US5CA01M", installed_at + 86_400, EDITION);

        // The installed zip is at least as new as the catalog's.
        let same_zip = noaa_cell("US5CA01M", installed_at, EDITION);
        assert!(legacy.is_current(chart_dir, &same_zip, None));

        // Newer zip, no previous catalog: download to be sure.
        assert!(!legacy.is_current(chart_dir, &rebuilt, None));

        // The previous catalog listed the same edition with a zip no newer
        // than the installed one: current.
        assert!(legacy.is_current(chart_dir, &rebuilt, Some(&previous)));
        let earlier_previous = noaa_cell("US5CA01M", installed_at - 86_400, EDITION);
        assert!(legacy.is_current(chart_dir, &rebuilt, Some(&earlier_previous)));

        // The previous catalog's zip is newer than the installed one (for
        // example after a catalog-only run): its edition proves nothing.
        let later_previous = noaa_cell("US5CA01M", installed_at + 1, EDITION);
        assert!(!legacy.is_current(chart_dir, &rebuilt, Some(&later_previous)));

        // The edition changed since the previous catalog.
        let new_edition = noaa_cell(
            "US5CA01M",
            installed_at + 86_400,
            Edition {
                edition: 12,
                update: 4,
            },
        );
        assert!(!legacy.is_current(chart_dir, &new_edition, Some(&previous)));

        // The previous catalog had no edition for the cell.
        let previous_without = Cell {
            edition: None,
            ..previous.clone()
        };
        assert!(!legacy.is_current(chart_dir, &rebuilt, Some(&previous_without)));

        // Not on disk: downloaded, whatever the records say.
        fs::remove_dir(chart_dir.join("US5CA01M")).unwrap();
        assert!(!legacy.is_current(chart_dir, &same_zip, Some(&previous)));
    }

    #[test]
    fn recording_updates_timestamps_and_editions() {
        let mut state = installed(&[("us5ca01m", 100)], &[]);
        let cell = noaa_cell("US5CA01M", 200, EDITION);

        // Current: the timestamp moves up to the catalog's, never down.
        state.record_current(&cell);
        assert_eq!(state.timestamps["us5ca01m"], 200);
        assert_eq!(state.editions["us5ca01m"], EDITION);
        assert!(state.timestamps_changed && state.editions_changed);
        state.record_current(&noaa_cell("US5CA01M", 150, EDITION));
        assert_eq!(state.timestamps["us5ca01m"], 200);

        // Downloaded: exactly the catalog's timestamp and edition.
        let next = Edition {
            edition: 13,
            update: 0,
        };
        state.record_download(&noaa_cell("US5CA01M", 150, next));
        assert_eq!(state.timestamps["us5ca01m"], 150);
        assert_eq!(state.editions["us5ca01m"], next);

        // A cell without an edition leaves the recorded one alone.
        state.record_download(&sample_cell("US5CA01M"));
        assert_eq!(state.editions["us5ca01m"], next);
    }

    #[test]
    fn save_writes_only_changed_files() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        let stager = stager(chart_dir);
        let dat = chart_dir.join(UPDATE_DATA_FILENAME);
        let editions = chart_dir.join(EDITIONS_FILENAME);

        // Nothing recorded, nothing written.
        let mut state = Installed::load(chart_dir).unwrap();
        state.save(chart_dir, &stager).unwrap();
        assert!(!dat.exists() && !editions.exists());

        // A cell without an edition only touches chartdldr_pi.dat.
        state.record_download(&sample_cell("US5OR01M"));
        state.save(chart_dir, &stager).unwrap();
        assert!(dat.is_file() && !editions.exists());

        // Recording the same values again changes nothing.
        let cell = noaa_cell("US5CA01M", 200, EDITION);
        state.record_download(&cell);
        state.save(chart_dir, &stager).unwrap();
        fs::remove_file(&dat).unwrap();
        fs::remove_file(&editions).unwrap();
        state.record_current(&cell);
        state.save(chart_dir, &stager).unwrap();
        assert!(!dat.exists() && !editions.exists());

        // Each file is written when its own content changes.
        state.record_current(&noaa_cell("US5CA01M", 300, EDITION));
        state.save(chart_dir, &stager).unwrap();
        assert!(dat.is_file() && !editions.exists());
        fs::remove_file(&dat).unwrap();
        let next = Edition {
            edition: 13,
            update: 0,
        };
        state.record_current(&noaa_cell("US5CA01M", 300, next));
        state.save(chart_dir, &stager).unwrap();
        assert!(!dat.exists() && editions.is_file());

        // What was saved loads back.
        let loaded = Installed::load(chart_dir).unwrap();
        assert_eq!(loaded.editions, state.editions);
    }

    #[test]
    fn editions_file_roundtrip_skips_comments_and_bad_lines() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        assert!(load_editions(chart_dir).unwrap().is_empty());

        let mut editions = BTreeMap::new();
        editions.insert("us5ca01m".to_string(), EDITION);
        editions.insert(
            "us5or02m".to_string(),
            Edition {
                edition: 1,
                update: 0,
            },
        );
        save_editions(chart_dir, &editions, &stager(chart_dir)).unwrap();
        let text = fs::read_to_string(chart_dir.join(EDITIONS_FILENAME)).unwrap();
        assert!(text.starts_with("# "), "{text}");
        assert!(text.contains("\nus5ca01m 12 3\n"), "{text}");
        assert_eq!(load_editions(chart_dir).unwrap(), editions);

        fs::write(
            chart_dir.join(EDITIONS_FILENAME),
            "# comment\nUS5CA01M 12 3\nus5or02m 1\nus5wa01m x 2\nus5wa02m 1 2 3\n\n",
        )
        .unwrap();
        let loaded = load_editions(chart_dir).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["us5ca01m"], EDITION);
    }

    #[test]
    fn local_cell_mtime_finds_case_insensitive_directory() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        let cell_dir = chart_dir.join("us5ca01m");
        fs::create_dir_all(&cell_dir).unwrap();

        let expected = 1_700_000_000_i64;
        filetime::set_file_mtime(&cell_dir, file_time_from_timestamp(expected)).unwrap();

        let mtime = local_cell_mtime(chart_dir, "US5CA01M").unwrap();
        assert_eq!(mtime, expected);
    }

    #[test]
    fn file_time_from_timestamp_roundtrip() {
        let timestamp = 1_700_000_000_i64;
        let ft = file_time_from_timestamp(timestamp);
        assert_eq!(ft.unix_seconds(), timestamp);
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        use zip::write::SimpleFileOptions;
        use zip::ZipWriter;

        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        for (name, contents) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(contents).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn extract_enc_zip_strips_enc_root_prefix() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("cell.zip");
        let chart_dir = dir.path().join("charts");
        write_zip(
            &zip_path,
            &[
                ("ENC_ROOT/US5CA01M/US5CA01M.000", b"chart-data"),
                ("ENC_ROOT/US5CA01M/INFO/", &[]),
            ],
        );

        extract_enc_zip(
            File::open(&zip_path).unwrap(),
            &chart_dir,
            &stager(dir.path()),
        )
        .unwrap();

        let chart_file = chart_dir.join("US5CA01M/US5CA01M.000");
        assert!(chart_file.is_file());
        assert_eq!(fs::read(&chart_file).unwrap(), b"chart-data");
    }

    fn entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn extract_enc_zip_from_memory_leaves_no_transient_files() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("cell.zip");
        write_zip(
            &zip_path,
            &[
                ("ENC_ROOT/US5CA01M/US5CA01M.000", b"chart-data"),
                ("ENC_ROOT/US5CA01M/US5CA01M.001", b"update-1"),
            ],
        );
        let chart_dir = dir.path().join("charts");
        let bytes = fs::read(&zip_path).unwrap();

        extract_enc_zip(Cursor::new(bytes), &chart_dir, &stager(dir.path())).unwrap();

        assert_eq!(entry_names(&chart_dir), vec!["US5CA01M"]);
        assert_eq!(
            entry_names(&chart_dir.join("US5CA01M")),
            vec!["US5CA01M.000", "US5CA01M.001"]
        );
    }

    #[test]
    fn extract_enc_zip_writes_symlink_entry_as_regular_file() {
        use zip::write::SimpleFileOptions;
        use zip::ZipWriter;

        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("symlink.zip");
        let chart_dir = dir.path().join("charts");

        {
            let file = File::create(&zip_path).unwrap();
            let mut zip = ZipWriter::new(file);
            zip.add_symlink(
                "ENC_ROOT/US5CA01M/link",
                "../../outside",
                SimpleFileOptions::default(),
            )
            .unwrap();
            zip.finish().unwrap();
        }

        extract_enc_zip(
            File::open(&zip_path).unwrap(),
            &chart_dir,
            &stager(dir.path()),
        )
        .unwrap();

        let link_path = chart_dir.join("US5CA01M/link");
        let metadata = fs::symlink_metadata(&link_path).unwrap();
        assert!(metadata.file_type().is_file());
        assert!(!metadata.file_type().is_symlink());
        assert_eq!(fs::read(&link_path).unwrap(), b"../../outside");
    }

    #[test]
    fn extract_enc_zip_uses_central_directory_name_not_local_name() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("cloaked.zip");
        let chart_dir = dir.path().join("a/b/c/charts");
        let safe_name = "ENC_ROOT/US5CA01M/abcd.txt";
        let local_name = "../../../../outside/ab.txt";
        assert_eq!(safe_name.len(), local_name.len());

        write_zip(&zip_path, &[(safe_name, b"safe-content")]);

        let mut bytes = fs::read(&zip_path).unwrap();
        let local_start = find_signature(&bytes, [0x50, 0x4b, 0x03, 0x04]);
        let name_len = u16::from_le_bytes(
            bytes[local_start + 26..local_start + 28]
                .try_into()
                .unwrap(),
        ) as usize;
        assert_eq!(name_len, safe_name.len());
        assert_eq!(
            &bytes[local_start + 30..local_start + 30 + name_len],
            safe_name.as_bytes()
        );
        bytes[local_start + 30..local_start + 30 + name_len].copy_from_slice(local_name.as_bytes());

        extract_enc_zip(Cursor::new(bytes), &chart_dir, &stager(dir.path())).unwrap();

        let safe_path = chart_dir.join("US5CA01M/abcd.txt");
        assert!(safe_path.is_file());
        assert_eq!(fs::read(&safe_path).unwrap(), b"safe-content");
        assert!(!dir.path().join("outside").exists());
    }

    #[test]
    fn extract_enc_zip_rejects_oversize_entry_and_leaves_no_file() {
        use zip::write::SimpleFileOptions;
        use zip::ZipWriter;

        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("oversize.zip");
        let chart_dir = dir.path().join("charts");
        let staging = dir.path().join("staging");
        fs::create_dir_all(&chart_dir).unwrap();
        fs::create_dir_all(&staging).unwrap();
        let stager = Stager::in_dir(staging.clone());
        assert_eq!(stager.dir(), staging);

        let real = b"this is more data than the header declares";
        {
            let file = File::create(&zip_path).unwrap();
            let mut zip = ZipWriter::new(file);
            let options =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("ENC_ROOT/US5CA01M/oversize.txt", options)
                .unwrap();
            zip.write_all(real).unwrap();
            zip.finish().unwrap();
        }

        let mut bytes = fs::read(&zip_path).unwrap();
        let local_start = find_signature(&bytes, [0x50, 0x4b, 0x03, 0x04]);
        let central_start = find_signature(&bytes, [0x50, 0x4b, 0x01, 0x02]);
        let real_len = u32::try_from(real.len()).unwrap();
        assert_eq!(
            u32::from_le_bytes(
                bytes[local_start + 22..local_start + 26]
                    .try_into()
                    .unwrap()
            ),
            real_len
        );
        assert_eq!(
            u32::from_le_bytes(
                bytes[central_start + 24..central_start + 28]
                    .try_into()
                    .unwrap()
            ),
            real_len
        );
        let declared = real_len - 4;
        bytes[local_start + 22..local_start + 26].copy_from_slice(&declared.to_le_bytes());
        bytes[central_start + 24..central_start + 28].copy_from_slice(&declared.to_le_bytes());

        extract_enc_zip(Cursor::new(bytes), &chart_dir, &stager).unwrap_err();

        assert!(!chart_dir.join("US5CA01M/oversize.txt").exists());
        assert_eq!(entry_names(&chart_dir), vec!["US5CA01M"]);
        assert!(entry_names(&chart_dir.join("US5CA01M")).is_empty());
        assert!(entry_names(&staging).is_empty());
    }

    fn find_signature(bytes: &[u8], signature: [u8; 4]) -> usize {
        bytes
            .windows(signature.len())
            .position(|window| window == signature)
            .unwrap()
    }

    #[test]
    fn extract_enc_zip_rejects_path_traversal() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("bad.zip");
        let chart_dir = dir.path().join("charts");

        for entry in [
            ("ENC_ROOT/../../outside.txt", b"nope" as &[u8]),
            ("../escape.txt", b"nope"),
            ("/absolute/escape.txt", b"nope"),
        ] {
            write_zip(&zip_path, &[entry]);
            let error = extract_enc_zip(
                File::open(&zip_path).unwrap(),
                &chart_dir,
                &stager(dir.path()),
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("escapes target dir"),
                "expected rejection for {}, got: {error:#}",
                entry.0
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn extract_enc_zip_rejects_windows_paths_that_escape() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("bad-windows.zip");
        let chart_dir = dir.path().join("charts");

        for entry in [
            ("..\\escape.txt", b"nope" as &[u8]),
            ("C:\\escape.txt", b"nope"),
            ("C:escape.txt", b"nope"),
        ] {
            write_zip(&zip_path, &[entry]);
            let error = extract_enc_zip(
                File::open(&zip_path).unwrap(),
                &chart_dir,
                &stager(dir.path()),
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("escapes target dir"),
                "expected rejection for {}, got: {error:#}",
                entry.0
            );
        }
    }
}
