use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, copy, Cursor, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use tempfile::NamedTempFile;
use zip::read::ZipArchive;

use crate::catalog::Cell;
use crate::logging::{routine, LogOptions};

pub(crate) const UPDATE_DATA_FILENAME: &str = "chartdldr_pi.dat";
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

pub(crate) fn save_update_data(chart_dir: &Path, data: &BTreeMap<String, i64>) -> Result<()> {
    let path = chart_dir.join(UPDATE_DATA_FILENAME);
    write_atomically(&path, |file| {
        for (key, value) in data {
            writeln!(file, "{key} {value}")?;
        }
        Ok(())
    })
}

/// Replace `path` atomically and durably (flushed to disk before the rename).
pub(crate) fn write_atomically(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    replace_file(path, true, write)
}

/// Write `path` through a temporary file and a rename, so readers such as a
/// running OpenCPN never see a partly written file.
///
/// The temporary file lives in the system temp directory: `chart_dir` may be
/// synced by iCloud Drive or similar, which turns short-lived files there into
/// numbered conflict copies. If the rename from the temp directory fails (for
/// example, it is on another filesystem), the data is copied to a temporary
/// file next to `path` and renamed from there.
fn replace_file(
    path: &Path,
    sync: bool,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    let mut staged = temp_file_in(&std::env::temp_dir())
        .context("creating temporary file in the system temp directory")?;
    write(staged.as_file_mut())?;
    if sync {
        staged
            .as_file_mut()
            .sync_all()
            .with_context(|| format!("flushing temporary file for {}", path.display()))?;
    }
    match staged.persist(path) {
        Ok(_) => Ok(()),
        Err(error) => copy_into_place(error.file, path, sync),
    }
}

/// Fallback for [`replace_file`]: copy `staged` next to `path`, then rename.
fn copy_into_place(staged: NamedTempFile, path: &Path, sync: bool) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut sibling = temp_file_in(parent)
        .with_context(|| format!("creating temporary file near {}", path.display()))?;
    copy(&mut staged.reopen()?, sibling.as_file_mut())?;
    if sync {
        sibling
            .as_file_mut()
            .sync_all()
            .with_context(|| format!("flushing temporary file for {}", path.display()))?;
    }
    sibling
        .persist(path)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// A temporary file in `dir`, readable like a normally created file
/// (0644 before umask) rather than tempfile's default 0600.
fn temp_file_in(dir: &Path) -> io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".enc-sync-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o644));
    }
    builder.tempfile_in(dir)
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

pub(crate) fn exists_locally(
    chart_dir: &Path,
    cell_name: &str,
    update_data: &BTreeMap<String, i64>,
) -> bool {
    if update_data.contains_key(&cell_key(cell_name)) {
        return true;
    }
    local_cell_mtime(chart_dir, cell_name).is_some()
}

pub(crate) fn needs_update(
    chart_dir: &Path,
    cell: &Cell,
    update_data: &BTreeMap<String, i64>,
) -> bool {
    if !exists_locally(chart_dir, &cell.name, update_data) {
        return true;
    }
    let key = cell_key(&cell.name);
    let local_ts = update_data
        .get(&key)
        .copied()
        .or_else(|| local_cell_mtime(chart_dir, &cell.name));
    match local_ts {
        None => true,
        Some(local_ts) => cell.timestamp > local_ts,
    }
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
) -> Result<PathBuf> {
    let catalog_path = chart_dir.join(catalog_filename);

    routine(log, &format!("Downloading catalog {catalog_url}"));
    let catalog_url = catalog_url.to_string();
    write_atomically(&catalog_path, |file| {
        file.write_all(&fetch_url(&catalog_url)?)?;
        Ok(())
    })?;
    routine(log, &format!("Catalog saved to {}", catalog_path.display()));
    Ok(catalog_path)
}

fn extract_enc_zip(zip: impl Read + Seek, target_dir: &Path) -> Result<()> {
    fs::create_dir_all(target_dir)?;
    let target_dir = target_dir
        .canonicalize()
        .unwrap_or_else(|_| target_dir.to_path_buf());

    let mut archive = ZipArchive::new(zip)?;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let rel_components = zip_entry_rel_components(entry.name())?;
        if rel_components.is_empty() {
            continue;
        }

        let mut dest = target_dir.clone();
        for component in &rel_components {
            match component {
                Component::Normal(part) => dest.push(part),
                Component::CurDir => {}
                _ => bail!("zip entry escapes target dir: {}", entry.name()),
            }
        }
        if !dest.starts_with(&target_dir) {
            bail!("zip entry escapes target dir: {}", entry.name());
        }

        if entry.is_dir() || entry.name().ends_with('/') {
            fs::create_dir_all(&dest)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        replace_file(&dest, false, |file| {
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

pub(crate) fn download_cell(chart_dir: &Path, cell: &Cell) -> Result<()> {
    // Extract from memory: no zip file is written to chart_dir.
    let bytes = fetch_url(&cell.url)?;
    extract_enc_zip(Cursor::new(bytes), chart_dir)?;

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
    use crate::catalog::Cell;
    use tempfile::TempDir;

    fn sample_cell(name: &str) -> Cell {
        Cell {
            name: name.to_string(),
            url: format!("https://example.test/{name}.zip"),
            timestamp: 1_700_000_000,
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
        save_update_data(chart_dir, &data).unwrap();

        let loaded = load_update_data(chart_dir).unwrap();
        assert_eq!(loaded, data);

        let dat_path = chart_dir.join(UPDATE_DATA_FILENAME);
        let text = fs::read_to_string(dat_path).unwrap();
        assert!(text.contains("us5ca01m 1700000000"));
    }

    #[test]
    fn needs_update_when_cell_missing_or_stale() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();
        let cell = sample_cell("US5CA01M");

        let update_data = BTreeMap::new();
        assert!(needs_update(chart_dir, &cell, &update_data));

        let mut update_data = BTreeMap::new();
        update_data.insert("us5ca01m".to_string(), cell.timestamp - 1);
        assert!(needs_update(chart_dir, &cell, &update_data));

        update_data.insert("us5ca01m".to_string(), cell.timestamp);
        assert!(!needs_update(chart_dir, &cell, &update_data));

        update_data.insert("us5ca01m".to_string(), cell.timestamp + 1);
        assert!(!needs_update(chart_dir, &cell, &update_data));
    }

    #[test]
    fn exists_locally_from_update_data_or_directory() {
        let dir = TempDir::new().unwrap();
        let chart_dir = dir.path();

        let update_data = BTreeMap::new();
        assert!(!exists_locally(chart_dir, "US5CA01M", &update_data));

        let mut update_data = BTreeMap::new();
        update_data.insert("us5ca01m".to_string(), 1);
        assert!(exists_locally(chart_dir, "US5CA01M", &update_data));

        update_data.clear();
        fs::create_dir_all(chart_dir.join("us5ca01m")).unwrap();
        assert!(exists_locally(chart_dir, "US5CA01M", &update_data));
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

        extract_enc_zip(File::open(&zip_path).unwrap(), &chart_dir).unwrap();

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

        extract_enc_zip(Cursor::new(bytes), &chart_dir).unwrap();

        assert_eq!(entry_names(&chart_dir), vec!["US5CA01M"]);
        assert_eq!(
            entry_names(&chart_dir.join("US5CA01M")),
            vec!["US5CA01M.000", "US5CA01M.001"]
        );
    }

    #[test]
    fn write_atomically_stages_outside_target_dir() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("catalog.xml");
        fs::write(&path, b"old").unwrap();

        write_atomically(&path, |file| {
            // While the content is written, nothing new appears in the
            // target directory (it may be synced by iCloud Drive).
            assert_eq!(entry_names(dir.path()), vec!["catalog.xml"]);
            file.write_all(b"new")?;
            Ok(())
        })
        .unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(entry_names(dir.path()), vec!["catalog.xml"]);
    }

    #[test]
    fn copy_into_place_fallback_replaces_file_without_leftovers() {
        let staging = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let path = target.path().join("US5CA01M.000");
        fs::write(&path, b"old").unwrap();
        let mut staged = temp_file_in(staging.path()).unwrap();
        staged.as_file_mut().write_all(b"new").unwrap();

        copy_into_place(staged, &path, true).unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(entry_names(target.path()), vec!["US5CA01M.000"]);
        assert!(entry_names(staging.path()).is_empty());
    }

    #[test]
    fn extract_enc_zip_rejects_path_traversal() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("bad.zip");
        let chart_dir = dir.path().join("charts");

        for entry in [
            ("ENC_ROOT/../../outside.txt", b"nope" as &[u8]),
            ("../escape.txt", b"nope"),
        ] {
            write_zip(&zip_path, &[entry]);
            let error = extract_enc_zip(File::open(&zip_path).unwrap(), &chart_dir).unwrap_err();
            assert!(
                error.to_string().contains("escapes target dir"),
                "expected rejection for {}, got: {error:#}",
                entry.0
            );
        }
    }
}
