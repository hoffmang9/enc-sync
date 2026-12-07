mod common;

use std::path::Path;

use common::{build_cell_zip, build_zip, noaa_catalog_xml, MockHttpServer};
use enc_sync::{load_config, run, run_with_options, RunOptions};
use tempfile::TempDir;

const CA_TIMESTAMP: i64 = 1_717_200_000;

fn write_config(config_path: &Path, chart_dir: &str, catalog_base_url: &str) {
    let chart_dir = common::toml_path(Path::new(chart_dir));
    let text = format!(
        r#"
chart_dir = "{chart_dir}"
catalog_base_url = "{catalog_base_url}"
states = ["CA"]
update_running_opencpn = false
restart_opencpn = false
rebuild_chart_db = false
"#
    );
    std::fs::write(config_path, text).unwrap();
}

/// Every path under `root` that looks like a download zip or a temporary
/// file (dot-prefixed), recursively. The test's own config file is ignored.
fn transient_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                pending.push(path.clone());
            }
            if name.ends_with(".zip") || name.starts_with('.') {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

#[test]
fn sync_downloads_state_folder_and_skips_when_up_to_date() {
    let chart_home = TempDir::new().unwrap();
    let chart_base = chart_home.path().to_path_buf();
    let server = MockHttpServer::start(
        build_cell_zip("US5CA01M", b"ca-chart-bytes"),
        build_cell_zip("US5FL01M", b"fl-chart-bytes"),
    );
    let config_path = chart_home.path().join("enc-sync.toml");
    write_config(
        &config_path,
        &chart_base.display().to_string(),
        &server.base_url,
    );
    let config = load_config(&config_path).unwrap();

    run(&config).expect("first sync should download the CA cell");

    let chart_file = chart_base.join("ENC/US_CA/US5CA01M/US5CA01M.000");
    assert!(chart_file.is_file(), "expected extracted chart file");
    assert_eq!(std::fs::read(&chart_file).unwrap(), b"ca-chart-bytes");
    assert!(!chart_base.join("ENC/US_FL").exists());

    let dat = std::fs::read_to_string(chart_base.join("ENC/US_CA/chartdldr_pi.dat")).unwrap();
    assert!(dat.contains(&format!("us5ca01m {CA_TIMESTAMP}")));
    assert!(chart_base.join("ENC/US_CA/CA_ENCProdCat.xml").is_file());

    // Nothing transient anywhere under chart_dir (it may be synced by iCloud
    // Drive or similar): no zips, no temporary or probe files.
    let leftovers = transient_files(&chart_base);
    assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");

    assert_eq!(
        server
            .zip_downloads
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    run(&config).expect("second sync should succeed with nothing to do");
    assert_eq!(
        server
            .zip_downloads
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

fn downloads(server: &MockHttpServer) -> usize {
    server
        .zip_downloads
        .load(std::sync::atomic::Ordering::SeqCst)
}

/// Point `config` at a fake `opencpn` in `dir` that accepts every in-place
/// chart update request and appends its arguments to the returned file.
#[cfg(unix)]
fn fake_opencpn(dir: &TempDir, config: &mut enc_sync::Config) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let calls = dir.path().join("opencpn-calls.txt");
    let script = dir.path().join("opencpn");
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", calls.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    config.update_running_opencpn = true;
    config.opencpn_path = Some(script);
    // An empty data folder: a chart_reload plugin in a real OpenCPN on this
    // machine must not answer instead of the fake.
    let data_dir = dir.path().join("opencpn-data");
    std::fs::create_dir_all(&data_dir).unwrap();
    config.opencpn_data_dir = Some(data_dir);
    calls
}

/// A CA sync against `server`, with charts under a new temporary directory.
fn ca_sync(server: &MockHttpServer) -> (TempDir, enc_sync::Config) {
    let chart_home = TempDir::new().unwrap();
    let config_path = chart_home.path().join("enc-sync.toml");
    write_config(
        &config_path,
        &chart_home.path().display().to_string(),
        &server.base_url,
    );
    let config = load_config(&config_path).unwrap();
    (chart_home, config)
}

#[test]
fn nightly_zip_rebuilds_are_not_downloaded_but_new_updates_are() {
    let server = MockHttpServer::start(
        build_cell_zip("US5CA01M", b"edition-12-update-3"),
        build_cell_zip("US5FL01M", b"unused"),
    );
    let (chart_home, config) = ca_sync(&server);
    let ca = chart_home.path().join("ENC/US_CA");
    let base_url = &server.base_url;

    server.set_catalog(noaa_catalog_xml(base_url, "2026-12-07T05:46:04Z", 12, 3));
    run(&config).expect("first sync");
    assert_eq!(downloads(&server), 1);
    let editions = std::fs::read_to_string(ca.join("enc-sync-editions.dat")).unwrap();
    assert!(editions.contains("\nus5ca01m 12 3\n"), "{editions}");

    // NOAA rebuilt the zip overnight: newer zip date, same edition and update.
    server.set_catalog(noaa_catalog_xml(base_url, "2026-12-08T05:46:04Z", 12, 3));
    run(&config).expect("sync after a rebuild");
    assert_eq!(downloads(&server), 1, "a rebuilt zip was downloaded");
    // chartdldr_pi.dat follows the catalog, so Chart Downloader sees the cell
    // as current too.
    let dat = std::fs::read_to_string(ca.join("chartdldr_pi.dat")).unwrap();
    assert!(dat.contains("us5ca01m 1796708764"), "{dat}");

    // A new update is downloaded, and so is a new edition.
    server.set_catalog(noaa_catalog_xml(base_url, "2026-12-09T05:46:04Z", 12, 4));
    run(&config).expect("sync after an update");
    assert_eq!(downloads(&server), 2);
    server.set_catalog(noaa_catalog_xml(base_url, "2026-12-10T05:46:04Z", 13, 0));
    run(&config).expect("sync after a new edition");
    assert_eq!(downloads(&server), 3);
    let editions = std::fs::read_to_string(ca.join("enc-sync-editions.dat")).unwrap();
    assert!(editions.contains("\nus5ca01m 13 0\n"), "{editions}");

    // A cell missing from disk is downloaded again.
    std::fs::remove_dir_all(ca.join("US5CA01M")).unwrap();
    run(&config).expect("sync after the cell was removed");
    assert_eq!(downloads(&server), 4);
    assert!(ca.join("US5CA01M/US5CA01M.000").is_file());
}

#[test]
fn installs_without_recorded_editions_use_the_previous_catalog() {
    let server = MockHttpServer::start(
        build_cell_zip("US5CA01M", b"edition-12-update-3"),
        build_cell_zip("US5FL01M", b"unused"),
    );
    let (chart_home, config) = ca_sync(&server);
    let ca = chart_home.path().join("ENC/US_CA");
    let base_url = &server.base_url;

    // Installed by an enc-sync that did not record editions (or by Chart
    // Downloader): chartdldr_pi.dat and the catalog it used, nothing else.
    server.set_catalog(noaa_catalog_xml(base_url, "2026-12-07T05:46:04Z", 12, 3));
    run(&config).expect("first sync");
    std::fs::remove_file(ca.join("enc-sync-editions.dat")).unwrap();

    // Rebuilt overnight: the previous catalog shows the edition is unchanged.
    server.set_catalog(noaa_catalog_xml(base_url, "2026-12-08T05:46:04Z", 12, 3));
    run(&config).expect("sync after a rebuild");
    assert_eq!(downloads(&server), 1, "a rebuilt zip was downloaded");
    let editions = std::fs::read_to_string(ca.join("enc-sync-editions.dat")).unwrap();
    assert!(editions.contains("\nus5ca01m 12 3\n"), "{editions}");

    // Same again, but the cell was updated since the previous catalog.
    std::fs::remove_file(ca.join("enc-sync-editions.dat")).unwrap();
    server.set_catalog(noaa_catalog_xml(base_url, "2026-12-09T05:46:04Z", 12, 4));
    run(&config).expect("sync after an update");
    assert_eq!(downloads(&server), 2);
}

#[test]
fn a_cell_left_half_extracted_is_downloaded_again() {
    // A zip whose first file extracts and whose second entry is refused,
    // as a crash or a bad download part way through would leave things.
    let half = build_zip(&[
        ("ENC_ROOT/US5CA01M/US5CA01M.000", b"half"),
        ("ENC_ROOT/../../escape.txt", b"refused"),
    ]);
    let server = MockHttpServer::start(half, build_cell_zip("US5FL01M", b"unused"));
    let (chart_home, config) = ca_sync(&server);
    let ca = chart_home.path().join("ENC/US_CA");
    // An old zip date: the half-extracted folder is newer than it.
    server.set_catalog(noaa_catalog_xml(
        &server.base_url,
        "2024-06-01T00:00:00Z",
        12,
        3,
    ));

    let error = run(&config).unwrap_err();
    assert!(error.to_string().contains("US_CA"), "{error:#}");
    assert!(ca.join("US5CA01M/US5CA01M.000").is_file());
    assert_eq!(downloads(&server), 1);

    // Same catalog, good zip: the cell is downloaded again, not taken as
    // current because its folder exists.
    server.set_ca_zip(build_cell_zip("US5CA01M", b"whole"));
    run(&config).expect("sync with a good zip");
    assert_eq!(downloads(&server), 2);
    assert_eq!(
        std::fs::read(ca.join("US5CA01M/US5CA01M.000")).unwrap(),
        b"whole"
    );
}

#[test]
fn an_unreadable_catalog_cell_is_reported_and_the_rest_synced() {
    let server = MockHttpServer::start(
        build_cell_zip("US5CA01M", b"good-cell"),
        build_cell_zip("US5FL01M", b"unused"),
    );
    #[allow(unused_mut)]
    let (chart_home, mut config) = ca_sync(&server);
    #[cfg(unix)]
    let opencpn_calls = fake_opencpn(&chart_home, &mut config);
    let ca = chart_home.path().join("ENC/US_CA");
    let base_url = &server.base_url;
    server.set_catalog(format!(
        r#"<catalog>
  <cell><name>US5CA01M</name>
    <zipfile_location>{base_url}/US5CA01M.zip</zipfile_location>
    <zipfile_datetime_iso8601>2026-12-07T05:46:04Z</zipfile_datetime_iso8601>
    <edtn>1</edtn><updn>0</updn></cell>
  <cell><name>US5CA02M</name>
    <zipfile_location>{base_url}/US5CA02M.zip</zipfile_location>
    <zipfile_datetime_iso8601>not-a-date</zipfile_datetime_iso8601></cell>
</catalog>"#
    ));

    let error = run(&config).unwrap_err();
    assert!(
        error.to_string().contains("chart source(s) failed: US_CA"),
        "{error:#}"
    );
    assert_eq!(downloads(&server), 1);
    assert_eq!(
        std::fs::read(ca.join("US5CA01M/US5CA01M.000")).unwrap(),
        b"good-cell"
    );
    let editions = std::fs::read_to_string(ca.join("enc-sync-editions.dat")).unwrap();
    assert!(editions.contains("\nus5ca01m 1 0\n"), "{editions}");
    // OpenCPN is still asked to load the cell that was downloaded.
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_to_string(opencpn_calls).unwrap(),
        "--remote --update_charts\n"
    );
}

/// `len` bytes that do not compress, so a zip of them is about as large.
fn incompressible(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

#[test]
fn catalogs_and_cell_zips_over_10_mib_are_downloaded() {
    // NOAA's national catalog is over 10 MiB, the HTTP client's default
    // limit for a response, and inland cell zips come close to it.
    const SIZE: usize = 11 * 1024 * 1024;
    let chart = incompressible(SIZE);
    let server = MockHttpServer::start(
        build_cell_zip("US5CA01M", &chart),
        build_cell_zip("US5FL01M", b"unused"),
    );
    let (chart_home, config) = ca_sync(&server);
    let ca = chart_home.path().join("ENC/US_CA");
    let catalog = noaa_catalog_xml(&server.base_url, "2026-12-07T05:46:04Z", 1, 0);
    server.set_catalog(format!("{catalog}<!-- {} -->\n", "x".repeat(SIZE)));

    run(&config).expect("sync");
    assert!(
        std::fs::metadata(ca.join("CA_ENCProdCat.xml"))
            .unwrap()
            .len()
            > SIZE as u64
    );
    assert_eq!(downloads(&server), 1);
    assert!(std::fs::read(ca.join("US5CA01M/US5CA01M.000")).unwrap() == chart);
}

#[cfg(not(windows))]
#[test]
fn sync_uses_tilde_chart_dir_from_home_config() {
    let home = TempDir::new().unwrap();
    let _home_guard = common::TestHome::set(home.path());

    let config_dir = home.path().join(".enc-sync");
    std::fs::create_dir_all(&config_dir).unwrap();
    let chart_base = home.path().join("Documents/Charts");

    let server = MockHttpServer::start(
        build_cell_zip("US5CA01M", b"tilde-home-chart"),
        build_cell_zip("US5FL01M", b"unused"),
    );
    let config_path = config_dir.join("config.toml");
    write_config(&config_path, "~/Documents/Charts", &server.base_url);

    let config = load_config(&config_path).expect("tilde chart_dir should expand");
    assert_eq!(config.chart_dir, chart_base);

    run(&config).expect("sync should succeed with expanded chart dir");

    let chart_file = chart_base.join("ENC/US_CA/US5CA01M/US5CA01M.000");
    assert!(chart_file.is_file());
    assert_eq!(std::fs::read(chart_file).unwrap(), b"tilde-home-chart");
}

#[test]
fn catalog_only_downloads_catalog_without_cells() {
    let chart_home = TempDir::new().unwrap();
    let chart_base = chart_home.path().to_path_buf();
    let server = MockHttpServer::start(
        build_cell_zip("US5CA01M", b"unused"),
        build_cell_zip("US5FL01M", b"unused"),
    );
    let config_path = chart_home.path().join("enc-sync.toml");
    write_config(
        &config_path,
        &chart_base.display().to_string(),
        &server.base_url,
    );
    let config = load_config(&config_path).unwrap();

    run_with_options(
        &config,
        RunOptions {
            catalog_only: true,
            ..Default::default()
        },
    )
    .expect("catalog-only sync");

    assert!(chart_base.join("ENC/US_CA/CA_ENCProdCat.xml").is_file());
    assert!(!chart_base.join("ENC/US_CA/US5CA01M").exists());
    assert_eq!(
        server
            .zip_downloads
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[test]
fn catalog_only_overwrites_stale_local_catalog() {
    let chart_home = TempDir::new().unwrap();
    let chart_base = chart_home.path().to_path_buf();
    let server = MockHttpServer::start(
        build_cell_zip("US5CA01M", b"unused"),
        build_cell_zip("US5FL01M", b"unused"),
    );
    let config_path = chart_home.path().join("enc-sync.toml");
    write_config(
        &config_path,
        &chart_base.display().to_string(),
        &server.base_url,
    );
    let config = load_config(&config_path).unwrap();

    let catalog_path = chart_base.join("ENC/US_CA/CA_ENCProdCat.xml");
    std::fs::create_dir_all(catalog_path.parent().unwrap()).unwrap();
    std::fs::write(&catalog_path, "<catalog>stale</catalog>").unwrap();

    run_with_options(
        &config,
        RunOptions {
            catalog_only: true,
            ..Default::default()
        },
    )
    .expect("catalog-only sync");

    let catalog = std::fs::read_to_string(&catalog_path).unwrap();
    assert!(
        catalog.contains("US5CA01M"),
        "expected fresh catalog from server"
    );
    assert!(!catalog.contains("stale"));
}

#[test]
fn sync_continues_after_cell_failure_and_saves_partial_update_data() {
    let chart_home = TempDir::new().unwrap();
    let chart_base = chart_home.path().to_path_buf();
    let server = MockHttpServer::start_with_second_cell_failing(build_cell_zip(
        "US5CA01M",
        b"partial-success-bytes",
    ));
    let config_path = chart_home.path().join("enc-sync.toml");
    write_config(
        &config_path,
        &chart_base.display().to_string(),
        &server.base_url,
    );
    let config = load_config(&config_path).unwrap();

    let error = run(&config).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("chart source(s) failed: US_CA"),
        "unexpected error: {message}"
    );

    let chart_file = chart_base.join("ENC/US_CA/US5CA01M/US5CA01M.000");
    assert!(chart_file.is_file(), "expected first cell to download");
    assert_eq!(
        std::fs::read(&chart_file).unwrap(),
        b"partial-success-bytes"
    );
    assert!(!chart_base.join("ENC/US_CA/US5CA02M").exists());

    let dat = std::fs::read_to_string(chart_base.join("ENC/US_CA/chartdldr_pi.dat")).unwrap();
    assert!(dat.contains("us5ca01m 1717200000"));
    assert!(!dat.contains("us5ca02m"));

    assert_eq!(
        server
            .zip_downloads
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}
