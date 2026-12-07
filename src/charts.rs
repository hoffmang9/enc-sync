use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{copy, Cursor, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use zip::read::ZipArchive;

use crate::atomic_file::Stager;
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
        let rel = zip_entry_rel_path(&entry_name)?;
        if rel.as_os_str().is_empty() {
            continue;
        }

        let dest = target_dir.join(&rel);

        if entry.is_dir() {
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

fn zip_entry_rel_path(entry_name: &str) -> Result<PathBuf> {
    let mut components = Path::new(entry_name).components().peekable();
    if components.peek() == Some(&Component::Normal(OsStr::new(ENC_ROOT))) {
        components.next();
    }
    components
        .filter(|c| *c != Component::CurDir)
        .map(|c| match c {
            // Re-parse so `C:x` (a drive prefix on Windows) is rejected mid-path.
            Component::Normal(p)
                if matches!(Path::new(p).components().next(), Some(Component::Normal(_))) =>
            {
                Ok(p)
            }
            _ => bail!("zip entry escapes target dir: {entry_name}"),
        })
        .collect()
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
    use crate::catalog::Cell;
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
            ("ENC_ROOT/US5CA01M/C:escape.txt", b"nope"),
            ("x/D:sub/escape.txt", b"nope"),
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

    #[test]
    fn extract_enc_zip_creates_directories_and_files() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("dirs.zip");
        let chart_dir = dir.path().join("charts");
        write_zip(
            &zip_path,
            &[
                ("ENC_ROOT/US5CA01M/INFO/", &[]),
                ("ENC_ROOT/US5CA01M/INFO/readme.txt", b"readme-content"),
                ("ENC_ROOT/US5CA01M/EMPTY/", &[]),
            ],
        );

        extract_enc_zip(
            File::open(&zip_path).unwrap(),
            &chart_dir,
            &stager(dir.path()),
        )
        .unwrap();

        let info_dir = chart_dir.join("US5CA01M/INFO");
        assert!(info_dir.is_dir());
        let readme = info_dir.join("readme.txt");
        assert!(readme.is_file());
        assert_eq!(fs::read(&readme).unwrap(), b"readme-content");
        assert!(chart_dir.join("US5CA01M/EMPTY").is_dir());
    }

    #[test]
    fn extract_enc_zip_skips_bare_enc_root_entries() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("bare-root.zip");
        let chart_dir = dir.path().join("charts");
        write_zip(
            &zip_path,
            &[
                ("ENC_ROOT/", &[]),
                ("ENC_ROOT", b"ignored"),
                ("ENC_ROOT/US5CA01M/US5CA01M.000", b"chart-data"),
            ],
        );

        extract_enc_zip(
            File::open(&zip_path).unwrap(),
            &chart_dir,
            &stager(dir.path()),
        )
        .unwrap();

        assert!(chart_dir.join("US5CA01M/US5CA01M.000").is_file());
        assert_eq!(entry_names(&chart_dir), vec!["US5CA01M"]);
    }

    #[test]
    fn zip_entry_rel_path_strips_root_and_rejects_escapes() {
        assert_eq!(
            zip_entry_rel_path("ENC_ROOT/US5CA01M/a.000").unwrap(),
            Path::new("US5CA01M").join("a.000")
        );
        assert_eq!(
            zip_entry_rel_path("./ENC_ROOT/x").unwrap(),
            Path::new("ENC_ROOT").join("x")
        );
        assert_eq!(
            zip_entry_rel_path("US5CA01M/./a").unwrap(),
            Path::new("US5CA01M").join("a")
        );
        assert_eq!(zip_entry_rel_path("ENC_ROOT/").unwrap(), PathBuf::new());

        for entry in ["../x", "a/../b", "/abs"] {
            let error = zip_entry_rel_path(entry).unwrap_err();
            assert!(
                error.to_string().contains("escapes target dir"),
                "expected rejection for {entry}, got: {error:#}"
            );
        }
    }
}
