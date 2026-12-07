//! Downloading catalogs and cells into chart folders, and what is installed
//! there ([`Installed`]).

mod extract;
mod installed;

use std::io::{Cursor, Write};
use std::path::Path;

use anyhow::{Context, Result};

use crate::atomic_file::Stager;
use crate::catalog::Cell;
use crate::logging::{routine, LogOptions};
use extract::extract_enc_zip;
pub(crate) use installed::Installed;

const USER_AGENT: &str = concat!("enc-sync/", env!("CARGO_PKG_VERSION"));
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

/// Download the catalog at `url` to `path`, replacing it only once the
/// whole catalog has arrived.
pub(crate) fn download_catalog(
    url: &str,
    path: &Path,
    log: LogOptions,
    stager: &Stager,
) -> Result<()> {
    routine(log, &format!("Downloading catalog {url}"));
    let catalog = fetch_url(url)?;
    stager.write(path, |file| Ok(file.write_all(&catalog)?))?;
    routine(log, &format!("Catalog saved to {}", path.display()));
    Ok(())
}

pub(crate) fn download_cell(chart_dir: &Path, cell: &Cell, stager: &Stager) -> Result<()> {
    // Extract from memory: no zip file is written to chart_dir.
    let bytes = fetch_url(&cell.url)?;
    extract_enc_zip(Cursor::new(bytes), chart_dir, stager)
}
