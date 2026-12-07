// Copyright 2026 Gene Hoffman
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Sync NOAA ENC charts for OpenCPN.
//!
//! NOAA publishes ENC updates every weekday evening; run after that (most days
//! the binary exits quickly when nothing changed). Example cron:
//!   0 23 * * 1-5 enc-sync --config ~/.enc-sync/config.toml --cron \
//!     >>/tmp/enc-sync.log 2>&1
//!
//! Chart folders follow OpenCPN Chart Downloader defaults under
//! `{chart_dir}/ENC/` (states, regions, Coast Guard districts, national,
//! and US Army Corps inland catalogs).

mod atomic_file;
mod catalog;
mod charts;
mod config;
pub mod logging;
mod opencpn;
mod source_taxonomy;
mod sources;
#[cfg(any(test, feature = "test-helpers"))]
pub mod test_env;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::thread;

use anyhow::{anyhow, bail, Result};

pub use catalog::{parse_catalog, Cell};
pub use config::{home_dir, load_config, Config};
pub use sources::ChartSource;

use atomic_file::Stager;
use charts::{
    cell_key, download_catalog, download_cell, load_update_data, needs_update, save_update_data,
};
use config::prepare_chart_dir;
use logging::{routine, LogOptions};
use opencpn::{reload_charts, OpenCpnOptions};
use sources::{enc_root, select_sources};

/// Controls whether enc-sync downloads chart cells or only refreshes catalogs.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunOptions {
    /// Download catalogs for selected sources, but do not download chart cells
    /// or reload charts in OpenCPN.
    pub catalog_only: bool,
    /// Reduce routine progress logs for cron; errors and download activity stay at info.
    pub cron: bool,
}

/// Maximum chart sources synced concurrently (catalog fetch + cell downloads).
const MAX_CONCURRENT_SOURCES: usize = 4;

pub fn run(config: &Config) -> Result<()> {
    run_with_options(config, RunOptions::default())
}

pub fn run_with_options(config: &Config, options: RunOptions) -> Result<()> {
    let enc_root = enc_root(config);
    prepare_chart_dir(&enc_root)?;
    // Decide once per run where temporary files are staged (see atomic_file).
    let stager = Stager::for_target(&enc_root)?;
    if stager.dir() == enc_root.as_path() {
        log::warn!(
            "System temp directory is on another filesystem than {}; \
             staging downloads inside it",
            enc_root.display()
        );
    }
    let selected = select_sources(config)?;
    let log = LogOptions::from(options);

    if let Some(summary) = selected.minimum_summary {
        log::info!("Config minimum: {summary}");
    }
    log::info!(
        "Syncing {} chart source(s): {}",
        selected.sources.len(),
        selected
            .sources
            .iter()
            .map(|source| source.folder)
            .collect::<Vec<_>>()
            .join(", ")
    );

    let mut failed = Vec::new();
    let mut updated = 0usize;

    for chunk in selected.sources.chunks(MAX_CONCURRENT_SOURCES) {
        thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|source| {
                    let folder = source.folder;
                    let enc_root = enc_root.clone();
                    let stager = &stager;
                    let handle = scope.spawn(move || {
                        catch_unwind(AssertUnwindSafe(|| {
                            routine(log, &format!("Source {} → {}", source.name, folder));
                            sync_source(config, &enc_root, source, options, log, stager)
                        }))
                        .unwrap_or_else(|_| Err(anyhow!("sync worker panicked for {folder}")))
                    });
                    (folder, handle)
                })
                .collect();

            for (folder, handle) in handles {
                let result = match handle.join() {
                    Ok(result) => result,
                    Err(_) => {
                        log::error!("Sync worker thread panicked for {folder}");
                        failed.push(folder.to_string());
                        continue;
                    }
                };
                match result {
                    Ok(count) => updated += count,
                    Err(error) => {
                        log::error!("Failed syncing {folder}: {error:#}");
                        failed.push(folder.to_string());
                    }
                }
            }
        });
    }

    if options.catalog_only {
        routine(log, "Catalog-only mode; skipping OpenCPN chart reload");
        return finalize(failed);
    }

    if updated > 0 {
        reload_charts(&OpenCpnOptions::from(config))?;
    } else {
        log::info!("No chart files changed; leaving OpenCPN running");
    }

    finalize(failed)
}

fn sync_source(
    config: &Config,
    enc_root: &std::path::Path,
    source: &ChartSource,
    options: RunOptions,
    log: LogOptions,
    stager: &Stager,
) -> Result<usize> {
    let chart_dir = source.chart_dir(enc_root);
    prepare_chart_dir(&chart_dir)?;

    let catalog_path = download_catalog(
        &source.resolve_catalog_url(config),
        &chart_dir,
        source.catalog_filename,
        log,
        stager,
    )?;

    if options.catalog_only {
        return Ok(0);
    }

    let cells = parse_catalog(&catalog_path)?;
    routine(
        log,
        &format!(
            "{} lists {} chart cells",
            source.catalog_filename,
            cells.len()
        ),
    );

    let mut update_data = load_update_data(&chart_dir)?;
    let pending: Vec<_> = cells
        .into_iter()
        .filter(|cell| needs_update(&chart_dir, cell, &update_data))
        .collect();

    if pending.is_empty() {
        routine(
            log,
            &format!("All cells up to date in {}", chart_dir.display()),
        );
        return Ok(0);
    }

    let total = pending.len();
    log::info!(
        "Downloading {total} updated or new cells into {}",
        source.folder
    );
    let mut updated = 0usize;
    let mut cell_failed = Vec::new();
    for (index, cell) in pending.into_iter().enumerate() {
        log::info!(
            "[{}] Downloading {} ({} of {total})",
            source.folder,
            cell.name,
            index + 1
        );
        let download_result = download_cell(&chart_dir, &cell, stager);
        match download_result {
            Ok(()) => {
                update_data.insert(cell_key(&cell.name), cell.timestamp);
                updated += 1;
            }
            Err(error) => {
                log::error!(
                    "[{}] Failed to update {} ({} of {total}): {error:#}",
                    source.folder,
                    cell.name,
                    index + 1
                );
                cell_failed.push(cell.name);
            }
        }
    }
    if updated > 0 {
        save_update_data(&chart_dir, &update_data, stager)?;
    }
    if cell_failed.is_empty() {
        return Ok(updated);
    }

    let preview: Vec<_> = cell_failed.iter().take(10).cloned().collect();
    let mut message = format!(
        "{} cell(s) failed in {}: {}",
        cell_failed.len(),
        source.folder,
        preview.join(", ")
    );
    if cell_failed.len() > 10 {
        message.push_str(&format!(" ... and {} more", cell_failed.len() - 10));
    }
    Err(anyhow!(message))
}

fn finalize(failed: Vec<String>) -> Result<()> {
    if failed.is_empty() {
        Ok(())
    } else {
        bail!(
            "{} chart source(s) failed: {}",
            failed.len(),
            failed.join(", ")
        )
    }
}
