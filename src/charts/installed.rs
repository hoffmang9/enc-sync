//! What is installed in a chart folder: `chartdldr_pi.dat` (shared with
//! OpenCPN's Chart Downloader), `enc-sync-editions.dat`, and the cell folders,
//! and from that, which catalog cells need downloading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result};

use crate::atomic_file::Stager;
use crate::catalog::{parse_catalog, Cell, Edition};

const UPDATE_DATA_FILENAME: &str = "chartdldr_pi.dat";
/// Per chart folder, the edition and update of each cell enc-sync installed.
const EDITIONS_FILENAME: &str = "enc-sync-editions.dat";
const EDITIONS_HEADER: &str = "# enc-sync: cell, edition, update number of each installed cell";

fn cell_key(cell_name: &str) -> String {
    cell_name.to_ascii_lowercase()
}

/// What is installed in one chart folder. Loaded before any downloads.
#[derive(Debug, Default)]
pub(crate) struct Installed {
    /// `chartdldr_pi.dat`, shared with OpenCPN's Chart Downloader: the zip
    /// timestamp of each installed cell.
    timestamps: BTreeMap<String, i64>,
    /// `enc-sync-editions.dat`: the edition and update of each installed cell.
    editions: BTreeMap<String, Edition>,
    /// The cell folders in the chart folder, by [`cell_key`].
    folders: BTreeSet<String>,
    /// Both files as last read or written, so [`Installed::save`] writes only
    /// what changed. `saved_editions` is `None` while there is no
    /// `enc-sync-editions.dat`.
    saved_timestamps: BTreeMap<String, i64>,
    saved_editions: Option<BTreeMap<String, Edition>>,
}

impl Installed {
    /// Load what is installed in `chart_dir`.
    ///
    /// The first time (no `enc-sync-editions.dat` yet: the cells came from an
    /// older enc-sync or from Chart Downloader), editions are seeded from
    /// `previous_catalog`, the catalog the last run left in the folder (see
    /// [`seed_editions`]). Read it before it is replaced.
    pub(crate) fn load(chart_dir: &Path, previous_catalog: &Path) -> Result<Self> {
        let timestamps = load_update_data(chart_dir)?;
        let saved_editions = load_editions(chart_dir)?;
        let editions = match &saved_editions {
            Some(editions) => editions.clone(),
            None => seed_editions(&timestamps, &read_previous_catalog(previous_catalog)),
        };
        Ok(Self {
            folders: cell_folders(chart_dir)?,
            saved_timestamps: timestamps.clone(),
            timestamps,
            editions,
            saved_editions,
        })
    }

    /// The cells that need downloading. The others are current, and are
    /// recorded as current.
    pub(crate) fn pending(&mut self, cells: Vec<Cell>) -> Vec<Cell> {
        let mut pending = Vec::new();
        for cell in cells {
            if self.is_current(&cell) {
                self.record_current(&cell);
            } else {
                pending.push(cell);
            }
        }
        pending
    }

    /// Whether the installed copy of `cell` is current, so it need not be
    /// downloaded.
    ///
    /// With an edition in the catalog (NOAA), the cell's folder must exist
    /// and its recorded edition must match; zip dates are ignored, since NOAA
    /// rebuilds every zip each night. Without one (IENC), its zip date in
    /// `chartdldr_pi.dat` must be at least the catalog's.
    fn is_current(&self, cell: &Cell) -> bool {
        let key = cell_key(&cell.name);
        match cell.edition {
            Some(edition) => {
                self.editions.get(&key) == Some(&edition) && self.folders.contains(&key)
            }
            None => self
                .timestamps
                .get(&key)
                .is_some_and(|&installed| installed >= cell.timestamp),
        }
    }

    /// Record that the installed copy of `cell` is current. Its timestamp
    /// moves up to the catalog's, so Chart Downloader sees it as current too.
    fn record_current(&mut self, cell: &Cell) {
        let key = cell_key(&cell.name);
        let timestamp = self
            .timestamps
            .get(&key)
            .map_or(cell.timestamp, |&local| local.max(cell.timestamp));
        self.record(key, timestamp, cell.edition);
    }

    /// Record that `cell` was just downloaded from the catalog.
    pub(crate) fn record_download(&mut self, cell: &Cell) {
        self.record(cell_key(&cell.name), cell.timestamp, cell.edition);
    }

    fn record(&mut self, key: String, timestamp: i64, edition: Option<Edition>) {
        if let Some(edition) = edition {
            self.editions.insert(key.clone(), edition);
        }
        self.timestamps.insert(key, timestamp);
    }

    /// Write each file whose content changed since it was read or written.
    /// `enc-sync-editions.dat` is not written while empty, so that a later
    /// run can still seed it.
    pub(crate) fn save(&mut self, chart_dir: &Path, stager: &Stager) -> Result<()> {
        if self.timestamps != self.saved_timestamps {
            save_update_data(chart_dir, &self.timestamps, stager)?;
            self.saved_timestamps.clone_from(&self.timestamps);
        }
        if !self.editions.is_empty() && self.saved_editions.as_ref() != Some(&self.editions) {
            save_editions(chart_dir, &self.editions, stager)?;
            self.saved_editions = Some(self.editions.clone());
        }
        Ok(())
    }
}

/// Editions for cells installed before enc-sync recorded them, from
/// `previous`, the catalog the last run left.
///
/// A cell gets the edition `previous` lists for it if its zip in
/// `chartdldr_pi.dat` (`timestamps`) is at least as new as `previous` lists.
/// Editions only go up, so that zip holds at least that edition; recording
/// that edition can at worst cause one extra download, never a missed one.
/// Other cells get no edition and are downloaded once.
fn seed_editions(
    timestamps: &BTreeMap<String, i64>,
    previous: &[Cell],
) -> BTreeMap<String, Edition> {
    previous
        .iter()
        .filter_map(|cell| {
            let key = cell_key(&cell.name);
            let installed = *timestamps.get(&key)?;
            let edition = cell.edition?;
            (installed >= cell.timestamp).then_some((key, edition))
        })
        .collect()
}

/// The cells of the catalog at `path`; none if there is no catalog or it
/// cannot be read.
fn read_previous_catalog(path: &Path) -> Vec<Cell> {
    if !path.is_file() {
        return Vec::new();
    }
    match parse_catalog(path) {
        Ok(catalog) => catalog.cells,
        Err(error) => {
            log::warn!(
                "Cannot read the previous catalog {}: {error:#}",
                path.display()
            );
            Vec::new()
        }
    }
}

/// The folders in `chart_dir` (following links), by [`cell_key`], so a cell
/// is found in any letter case; none if `chart_dir` does not exist.
fn cell_folders(chart_dir: &Path) -> Result<BTreeSet<String>> {
    let listing = || format!("listing {}", chart_dir.display());
    let entries = match fs::read_dir(chart_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error).with_context(listing),
    };
    let mut folders = BTreeSet::new();
    for entry in entries {
        let entry = entry.with_context(listing)?;
        if entry.path().is_dir() {
            folders.insert(cell_key(&entry.file_name().to_string_lossy()));
        }
    }
    Ok(folders)
}

fn load_update_data(chart_dir: &Path) -> Result<BTreeMap<String, i64>> {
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

fn save_update_data(chart_dir: &Path, data: &BTreeMap<String, i64>, stager: &Stager) -> Result<()> {
    let path = chart_dir.join(UPDATE_DATA_FILENAME);
    stager.write(&path, |file| {
        for (key, value) in data {
            writeln!(file, "{key} {value}")?;
        }
        Ok(())
    })
}

/// The recorded editions, or `None` if `enc-sync-editions.dat` does not exist.
fn load_editions(chart_dir: &Path) -> Result<Option<BTreeMap<String, Edition>>> {
    let path = chart_dir.join(EDITIONS_FILENAME);
    if !path.is_file() {
        return Ok(None);
    }
    let mut editions = BTreeMap::new();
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
    Ok(Some(editions))
}

fn save_editions(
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

#[cfg(test)]
mod tests {
    use super::*;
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

    /// An `Installed` with these `chartdldr_pi.dat` timestamps, recorded
    /// editions and cell folders.
    fn installed(
        timestamps: &[(&str, i64)],
        editions: &[(&str, Edition)],
        folders: &[&str],
    ) -> Installed {
        Installed {
            timestamps: timestamps
                .iter()
                .map(|(key, value)| (key.to_string(), *value))
                .collect(),
            editions: editions
                .iter()
                .map(|(key, value)| (key.to_string(), *value))
                .collect(),
            folders: folders.iter().map(|key| key.to_string()).collect(),
            ..Installed::default()
        }
    }

    /// Write a NOAA-style catalog listing `cells` as (name, zip timestamp,
    /// edition) to `path`.
    fn write_catalog(path: &Path, cells: &[(&str, i64, Option<Edition>)]) {
        let body: String = cells
            .iter()
            .map(|(name, timestamp, edition)| {
                let zip_date = chrono::DateTime::from_timestamp(*timestamp, 0)
                    .unwrap()
                    .to_rfc3339();
                let edition = edition
                    .map(|e| format!("<edtn>{}</edtn><updn>{}</updn>", e.edition, e.update))
                    .unwrap_or_default();
                format!(
                    "<cell><name>{name}</name>\
                     <zipfile_location>https://example.test/{name}.zip</zipfile_location>\
                     <zipfile_datetime_iso8601>{zip_date}</zipfile_datetime_iso8601>\
                     {edition}</cell>"
                )
            })
            .collect();
        fs::write(path, format!("<catalog>{body}</catalog>")).unwrap();
    }

    #[test]
    fn cells_without_an_edition_compare_dates_in_chartdldr_pi_dat() {
        let cell = sample_cell("US5CA01M");
        let ts = cell.timestamp;

        assert!(!installed(&[], &[], &[]).is_current(&cell));
        assert!(!installed(&[("us5ca01m", ts - 1)], &[], &[]).is_current(&cell));
        assert!(installed(&[("us5ca01m", ts)], &[], &[]).is_current(&cell));
        assert!(installed(&[("us5ca01m", ts + 1)], &[], &[]).is_current(&cell));
        // A recorded edition does not count without one in the catalog.
        assert!(
            !installed(&[("us5ca01m", ts - 1)], &[("us5ca01m", EDITION)], &[]).is_current(&cell)
        );
        // A folder alone does not count, however new: it may be left over
        // from an extraction that failed part way.
        assert!(!installed(&[], &[], &["us5ca01m"]).is_current(&cell));
    }

    #[test]
    fn cells_with_an_edition_need_their_folder_and_the_same_edition() {
        let old = 1_700_000_000;
        // NOAA rebuilt the zip: newer zip date, same edition.
        let cell = noaa_cell("US5CA01M", old + 86_400, EDITION);
        let recorded = [("us5ca01m", EDITION)];

        // Recorded, but the cell is not on disk.
        assert!(!installed(&[("us5ca01m", old)], &recorded, &[]).is_current(&cell));
        let current = installed(&[("us5ca01m", old)], &recorded, &["us5ca01m"]);
        assert!(current.is_current(&cell));
        // Recorded in chartdldr_pi.dat only: no edition, so download.
        assert!(!installed(&[("us5ca01m", old + 86_400)], &[], &["us5ca01m"]).is_current(&cell));
        // A new update is downloaded, whatever the zip date.
        let update = Edition {
            edition: 12,
            update: 4,
        };
        assert!(!current.is_current(&noaa_cell("US5CA01M", old, update)));
    }

    #[test]
    fn a_new_edition_at_update_0_is_downloaded() {
        let new_edition = Edition {
            edition: 13,
            update: 0,
        };
        let cell = noaa_cell("US5CA01M", 1_700_000_000, new_edition);
        let timestamps = [("us5ca01m", 1_700_000_000)];

        // Installed: edition 12 update 3. Edition 13 starts again at update 0.
        let old = installed(&timestamps, &[("us5ca01m", EDITION)], &["us5ca01m"]);
        assert!(!old.is_current(&cell));
        let new = installed(&timestamps, &[("us5ca01m", new_edition)], &["us5ca01m"]);
        assert!(new.is_current(&cell));
    }

    #[test]
    fn pending_returns_cells_to_download_and_records_the_rest() {
        let mut state = installed(
            &[("us5ca01m", 100)],
            &[("us5ca01m", EDITION)],
            &["us5ca01m"],
        );
        let pending = state.pending(vec![
            noaa_cell("US5CA01M", 200, EDITION),
            noaa_cell("US5CA02M", 200, EDITION),
        ]);
        let names: Vec<_> = pending.iter().map(|cell| cell.name.as_str()).collect();
        assert_eq!(names, ["US5CA02M"]);
        // The current cell's timestamp moved up to the catalog's.
        assert_eq!(state.timestamps["us5ca01m"], 200);
        assert!(!state.timestamps.contains_key("us5ca02m"));
    }

    #[test]
    fn editions_are_seeded_from_the_previous_catalog_once() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        let previous = chart_dir.join("CA_ENCProdCat.xml");
        let installed_at = 1_700_000_000;
        let other = Edition {
            edition: 12,
            update: 4,
        };
        write_catalog(
            &previous,
            &[
                // Installed from this catalog: seeded.
                ("US5CA01M", installed_at, Some(EDITION)),
                // Installed from an earlier catalog: seeded (at least that edition).
                ("US5CA02M", installed_at - 86_400, Some(EDITION)),
                // The catalog's zip is newer than the installed one (for
                // example after a catalog-only run): not seeded.
                ("US5CA03M", installed_at + 1, Some(EDITION)),
                // Not in chartdldr_pi.dat, even with its folder on disk (a
                // failed extraction leaves one): not seeded.
                ("US5CA04M", installed_at, Some(EDITION)),
                // No edition in the catalog: nothing to seed.
                ("US5CA05M", installed_at, None),
            ],
        );
        let dat = ["us5ca01m", "us5ca02m", "us5ca03m", "us5ca05m"]
            .map(|key| format!("{key} {installed_at}\n"))
            .concat();
        fs::write(chart_dir.join(UPDATE_DATA_FILENAME), dat).unwrap();
        for name in ["US5CA01M", "US5CA02M", "US5CA03M", "US5CA04M", "US5CA05M"] {
            fs::create_dir_all(chart_dir.join(name)).unwrap();
        }

        let mut state = Installed::load(chart_dir, &previous).unwrap();
        let seeded: Vec<_> = state.editions.keys().cloned().collect();
        assert_eq!(seeded, ["us5ca01m", "us5ca02m"]);
        assert_eq!(state.editions["us5ca01m"], EDITION);

        // Rebuilt overnight with the same edition: current. Changed: not.
        let rebuilt = installed_at + 86_400;
        assert!(state.is_current(&noaa_cell("US5CA01M", rebuilt, EDITION)));
        assert!(state.is_current(&noaa_cell("US5CA02M", rebuilt, EDITION)));
        assert!(!state.is_current(&noaa_cell("US5CA02M", rebuilt, other)));
        assert!(!state.is_current(&noaa_cell("US5CA03M", rebuilt, EDITION)));
        assert!(!state.is_current(&noaa_cell("US5CA04M", rebuilt, EDITION)));

        // The seeded editions are saved, even with nothing else recorded.
        let editions_file = chart_dir.join(EDITIONS_FILENAME);
        state.save(chart_dir, &stager(chart_dir)).unwrap();
        assert!(editions_file.is_file());

        // Once enc-sync-editions.dat exists, the previous catalog is not read
        // again, even for cells it has no edition for, and an unchanged file
        // is not written again.
        write_catalog(&previous, &[("US5CA03M", installed_at, Some(EDITION))]);
        let mut reloaded = Installed::load(chart_dir, &previous).unwrap();
        assert_eq!(reloaded.editions, state.editions);
        fs::remove_file(&editions_file).unwrap();
        reloaded.save(chart_dir, &stager(chart_dir)).unwrap();
        assert!(!editions_file.exists());
    }

    #[test]
    fn a_missing_or_broken_previous_catalog_seeds_nothing() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        fs::write(chart_dir.join(UPDATE_DATA_FILENAME), "us5ca01m 100\n").unwrap();
        let previous = chart_dir.join("CA_ENCProdCat.xml");

        let state = Installed::load(chart_dir, &previous).unwrap();
        assert!(state.editions.is_empty());

        fs::write(&previous, "<catalog><cell>").unwrap();
        let state = Installed::load(chart_dir, &previous).unwrap();
        assert!(state.editions.is_empty());
        assert_eq!(state.timestamps["us5ca01m"], 100);
    }

    #[test]
    fn recording_updates_timestamps_and_editions() {
        let mut state = installed(&[("us5ca01m", 100)], &[], &[]);
        let cell = noaa_cell("US5CA01M", 200, EDITION);

        // Current: the timestamp moves up to the catalog's, never down.
        state.record_current(&cell);
        assert_eq!(state.timestamps["us5ca01m"], 200);
        assert_eq!(state.editions["us5ca01m"], EDITION);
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
        let no_catalog = chart_dir.join("none.xml");

        // Nothing recorded, nothing written.
        let mut state = Installed::load(chart_dir, &no_catalog).unwrap();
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
        let loaded = Installed::load(chart_dir, &no_catalog).unwrap();
        assert_eq!(loaded.editions, state.editions);
    }

    #[test]
    fn editions_file_roundtrip_skips_comments_and_bad_lines() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        assert_eq!(load_editions(chart_dir).unwrap(), None);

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
        assert_eq!(load_editions(chart_dir).unwrap(), Some(editions));

        fs::write(
            chart_dir.join(EDITIONS_FILENAME),
            "# comment\nUS5CA01M 12 3\nus5or02m 1\nus5wa01m x 2\nus5wa02m 1 2 3\n\n",
        )
        .unwrap();
        let loaded = load_editions(chart_dir).unwrap().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["us5ca01m"], EDITION);
    }

    #[test]
    fn cell_folders_are_found_in_any_letter_case_and_only_as_folders() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        assert!(cell_folders(&chart_dir.join("missing")).unwrap().is_empty());

        fs::write(chart_dir.join("US5CA01M"), b"a file, not a folder").unwrap();
        fs::create_dir_all(chart_dir.join("us5or02m")).unwrap();
        fs::create_dir_all(chart_dir.join("US5WA03M")).unwrap();
        let folders: Vec<_> = cell_folders(chart_dir).unwrap().into_iter().collect();
        assert_eq!(folders, ["us5or02m", "us5wa03m"]);

        // Loaded with the rest, and matched in any letter case.
        let state = Installed::load(chart_dir, &chart_dir.join("none.xml")).unwrap();
        let mut state = Installed {
            editions: [("us5wa03m".to_string(), EDITION)].into(),
            ..state
        };
        assert!(state.is_current(&noaa_cell("US5WA03M", 1, EDITION)));
        assert!(state
            .pending(vec![noaa_cell("us5wa03m", 1, EDITION)])
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_cell_folder_counts() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path().join("charts");
        fs::create_dir_all(&chart_dir).unwrap();
        fs::create_dir_all(dir.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), chart_dir.join("US5CA01M"))
            .unwrap();
        let folders: Vec<_> = cell_folders(&chart_dir).unwrap().into_iter().collect();
        assert_eq!(folders, ["us5ca01m"]);
    }
}
