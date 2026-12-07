//! Atomic file replacement, staged outside the target tree when possible.
//!
//! Every file is written to a temporary file, flushed, and renamed into
//! place, so readers such as a running OpenCPN never see a partly written
//! file. `chart_dir` may be synced by iCloud Drive or similar, which turns
//! short-lived files there into numbered conflict copies (`US5CA1KE 2.zip`),
//! so temporary files live in the system temp directory whenever a rename
//! from there into the target tree works. [`Stager::for_target`] decides that
//! once per run.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tempfile::NamedTempFile;

/// Writes files atomically through temporary files in one staging directory.
#[derive(Debug, Clone)]
pub(crate) struct Stager {
    dir: PathBuf,
}

impl Stager {
    /// Choose where to stage files that end up under `target_root`.
    ///
    /// Probes by renaming a temporary file from the system temp directory
    /// into `target_root` (and removing it). If that works, files are staged
    /// in the system temp directory. Only if the rename fails because the two
    /// are on different filesystems are files staged in `target_root` itself
    /// (logged as a warning). Any other error, such as a read-only
    /// `target_root`, is returned.
    pub(crate) fn for_target(target_root: &Path) -> Result<Self> {
        let stager = Self::probe(&std::env::temp_dir(), target_root)?;
        if stager.dir() == target_root {
            log::warn!(
                "System temp directory is on another filesystem than {}; \
                 staging downloads inside it",
                target_root.display()
            );
        }
        Ok(stager)
    }

    fn probe(candidate: &Path, target_root: &Path) -> Result<Self> {
        let probe = temp_file_in(candidate)
            .with_context(|| format!("creating temporary file in {}", candidate.display()))?;
        let name = probe
            .path()
            .file_name()
            .map(ToOwned::to_owned)
            .context("temporary file has no name")?;
        let dest = target_root.join(name);
        let renamed = probe.persist(&dest).map(drop).map_err(|error| error.error);
        if renamed.is_ok() {
            if let Err(error) = fs::remove_file(&dest) {
                log::warn!("Cannot remove probe file {}: {error}", dest.display());
            }
        }
        let dir = staging_dir_after_probe(renamed, candidate, target_root)?;
        Ok(Self { dir })
    }

    /// Directory where temporary files are created.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    #[cfg(test)]
    pub(crate) fn in_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Replace `path` atomically: write through `write` into a temporary
    /// file, flush it to disk, then rename it over `path`.
    pub(crate) fn write(
        &self,
        path: &Path,
        write: impl FnOnce(&mut File) -> Result<()>,
    ) -> Result<()> {
        let mut staged = temp_file_in(&self.dir).with_context(|| {
            format!(
                "creating temporary file in {} for {}",
                self.dir.display(),
                path.display()
            )
        })?;
        write(staged.as_file_mut()).with_context(|| format!("writing {}", path.display()))?;
        staged
            .as_file_mut()
            .sync_all()
            .with_context(|| format!("flushing {}", path.display()))?;
        staged
            .persist(path)
            .map_err(|error| error.error)
            .with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }
}

/// Staging directory implied by the probe rename from `candidate` into
/// `target_root`: `candidate` if it worked, `target_root` on a
/// cross-filesystem error, and an error (naming `target_root`) otherwise.
fn staging_dir_after_probe(
    renamed: io::Result<()>,
    candidate: &Path,
    target_root: &Path,
) -> Result<PathBuf> {
    match renamed {
        Ok(()) => Ok(candidate.to_path_buf()),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            Ok(target_root.to_path_buf())
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "cannot rename files into {} (checked from {})",
                target_root.display(),
                candidate.display()
            )
        }),
    }
}

/// A temporary file in `dir`, readable like a normally created chart file
/// (0644) rather than tempfile's default 0600.
fn temp_file_in(dir: &Path) -> io::Result<NamedTempFile> {
    let file = tempfile::Builder::new()
        .prefix(".enc-sync-")
        .tempfile_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn probe_on_one_filesystem_stages_in_candidate_and_cleans_up() {
        let candidate = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();

        let stager = Stager::probe(candidate.path(), target.path()).unwrap();

        assert_eq!(stager.dir(), candidate.path());
        assert!(entry_names(candidate.path()).is_empty());
        assert!(entry_names(target.path()).is_empty());
    }

    #[test]
    fn cross_filesystem_probe_falls_back_to_target() {
        let renamed = Err(io::Error::from(io::ErrorKind::CrossesDevices));
        let dir =
            staging_dir_after_probe(renamed, Path::new("/tmp"), Path::new("/charts/ENC")).unwrap();
        assert_eq!(dir, Path::new("/charts/ENC"));
    }

    #[test]
    fn other_probe_errors_are_returned_with_the_target() {
        let renamed = Err(io::Error::from(io::ErrorKind::PermissionDenied));
        let error = staging_dir_after_probe(renamed, Path::new("/tmp"), Path::new("/charts/ENC"))
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("/charts/ENC"), "{message}");
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn write_stages_outside_target_dir_and_replaces_file() {
        let target = TempDir::new().unwrap();
        let stager = Stager::for_target(target.path()).unwrap();
        let path = target.path().join("catalog.xml");
        fs::write(&path, b"old").unwrap();

        stager
            .write(&path, |file| {
                // While the content is written, nothing new appears in the
                // target directory (it may be synced by iCloud Drive).
                assert_eq!(entry_names(target.path()), vec!["catalog.xml"]);
                file.write_all(b"new")?;
                Ok(())
            })
            .unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(entry_names(target.path()), vec!["catalog.xml"]);
    }

    #[test]
    fn write_in_target_staging_leaves_no_leftovers() {
        // The cross-filesystem fallback stages next to the target.
        let target = TempDir::new().unwrap();
        let stager = Stager {
            dir: target.path().to_path_buf(),
        };
        let path = target.path().join("US5CA01M.000");

        stager
            .write(&path, |file| {
                file.write_all(b"cell")?;
                Ok(())
            })
            .unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"cell");
        assert_eq!(entry_names(target.path()), vec!["US5CA01M.000"]);
    }

    #[cfg(unix)]
    #[test]
    fn written_files_are_mode_0644() {
        use std::os::unix::fs::PermissionsExt;

        let target = TempDir::new().unwrap();
        let stager = Stager::for_target(target.path()).unwrap();
        let path = target.path().join("US5CA01M.000");

        stager
            .write(&path, |file| {
                file.write_all(b"cell")?;
                Ok(())
            })
            .unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "mode {mode:o}");
    }

    /// Make `dir` read-only; returns false when that does not stop writes
    /// (for example when running as root), so the caller can skip.
    #[cfg(unix)]
    fn make_read_only(dir: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        File::create(dir.join("probe-write")).is_err()
    }

    #[cfg(unix)]
    #[test]
    fn read_only_target_reports_the_target_not_a_temp_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDir::new().unwrap();
        let target = root.path().join("ENC");
        fs::create_dir(&target).unwrap();
        if !make_read_only(&target) {
            return;
        }

        let probe_error = Stager::for_target(&target).unwrap_err();
        let stager = Stager::for_target(root.path()).unwrap();
        let write_error = stager
            .write(&target.join("US5CA01M.000"), |file| {
                file.write_all(b"cell")?;
                Ok(())
            })
            .unwrap_err();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();

        let probe_message = format!("{probe_error:#}");
        assert!(
            probe_message.contains(&*target.to_string_lossy()),
            "{probe_message}"
        );
        assert_eq!(
            probe_error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
        let write_message = format!("{write_error:#}");
        assert!(
            write_message.contains("replacing") && write_message.contains("US5CA01M.000"),
            "{write_message}"
        );
        assert_eq!(
            write_error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::PermissionDenied)
        );
    }
}
