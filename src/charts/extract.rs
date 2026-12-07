//! Extracting a cell zip into a chart folder, never outside it.

use std::fs;
use std::io::{copy, Read, Seek};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Result};
use zip::read::ZipArchive;

use crate::atomic_file::Stager;

/// The folder NOAA and USACE cell zips put everything in.
const ENC_ROOT: &str = "ENC_ROOT";

/// Extract a cell zip into `chart_dir`, writing each file through `stager`.
/// Fails on the first entry whose name would leave `chart_dir`.
pub(super) fn extract_enc_zip(
    zip: impl Read + Seek,
    chart_dir: &Path,
    stager: &Stager,
) -> Result<()> {
    fs::create_dir_all(chart_dir)?;
    let mut archive = ZipArchive::new(zip)?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(dest) = entry_path(chart_dir, &entry.name()?)? else {
            continue;
        };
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

/// Where the zip entry `name` goes in `chart_dir`, without a leading
/// `ENC_ROOT`; `None` for `ENC_ROOT` itself. Only plain file and folder
/// names are joined, so the result is always inside `chart_dir`: a name with
/// `..`, a root or a drive is an error.
fn entry_path(chart_dir: &Path, name: &str) -> Result<Option<PathBuf>> {
    let mut parts = Vec::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => parts.push(part),
            Component::CurDir => {}
            _ => bail!("zip entry escapes target dir: {name}"),
        }
    }
    if parts.first().is_some_and(|first| *first == ENC_ROOT) {
        parts.remove(0);
    }
    if parts.is_empty() {
        return Ok(None);
    }
    let rel: PathBuf = parts.into_iter().collect();
    Ok(Some(chart_dir.join(rel)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::{Cursor, Write};
    use tempfile::TempDir;

    fn stager(target: &Path) -> Stager {
        Stager::for_target(target).unwrap()
    }

    #[test]
    fn entry_paths_stay_in_the_chart_folder_without_enc_root() {
        let charts = Path::new("charts");
        let path = |name| entry_path(charts, name).map_err(|error| error.to_string());
        let inside = |rel: &str| Ok(Some(charts.join(rel)));

        assert_eq!(
            path("ENC_ROOT/US5CA01M/US5CA01M.000"),
            inside("US5CA01M/US5CA01M.000")
        );
        assert_eq!(path("./ENC_ROOT/./US5CA01M/"), inside("US5CA01M"));
        // Only a leading ENC_ROOT is dropped.
        assert_eq!(path("US5CA01M/ENC_ROOT/a"), inside("US5CA01M/ENC_ROOT/a"));
        assert_eq!(path("3UABUOYS.000"), inside("3UABUOYS.000"));
        assert_eq!(path("ENC_ROOT/"), Ok(None));
        assert_eq!(path(""), Ok(None));
        for escape in ["ENC_ROOT/../x", "../x", "/x", "ENC_ROOT/US5CA01M/../../x"] {
            let error = path(escape).unwrap_err();
            assert!(error.contains("escapes target dir"), "{escape}: {error}");
        }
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
        // A folder entry becomes a folder, not an empty file.
        assert!(chart_dir.join("US5CA01M/INFO").is_dir());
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
