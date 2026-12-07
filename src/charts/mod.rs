//! Downloading catalogs and cells into chart folders, and what is installed
//! there ([`Installed`]).

mod extract;
mod installed;

use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::atomic_file::Stager;
use crate::catalog::Cell;
use crate::logging::{routine, LogOptions};
use extract::extract_enc_zip;
pub(crate) use installed::Installed;

const USER_AGENT: &str = "enc-sync/0.1";
/// The largest catalog or cell zip enc-sync downloads; each is held in
/// memory. ureq's default is 10 MiB, but NOAA's national catalog is larger
/// and inland cell zips come close.
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;

fn fetch_url(url: &str) -> Result<Vec<u8>> {
    let mut response = ureq::get(url)
        .header("User-Agent", USER_AGENT)
        .call()
        .with_context(|| format!("GET {url}"))?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD_BYTES)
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

pub(crate) fn download_cell(chart_dir: &Path, cell: &Cell, stager: &Stager) -> Result<()> {
    // Extract from memory: no zip file is written to chart_dir.
    let bytes = fetch_url(&cell.url)?;
    extract_enc_zip(Cursor::new(bytes), chart_dir, stager)
}
