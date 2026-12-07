use std::io::{Cursor, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use zip::write::SimpleFileOptions;
use zip::ZipWriter;

#[cfg(not(windows))]
#[allow(dead_code)]
#[path = "../../src/test_env.rs"]
mod test_env;
#[cfg(not(windows))]
pub use test_env::TestHome;

pub fn toml_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// A zip with `entries` as (name, contents), in order.
#[allow(dead_code)]
pub fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buffer = Vec::new();
    {
        let mut zip = ZipWriter::new(Cursor::new(&mut buffer));
        for (name, contents) in entries {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(contents).unwrap();
        }
        zip.finish().unwrap();
    }
    buffer
}

pub fn build_cell_zip(cell_name: &str, payload: &[u8]) -> Vec<u8> {
    let mut buffer = Vec::new();
    {
        let cursor = Cursor::new(&mut buffer);
        let mut zip = ZipWriter::new(cursor);
        let options = SimpleFileOptions::default();
        let entry = format!("ENC_ROOT/{cell_name}/{cell_name}.000");
        zip.start_file(entry, options).unwrap();
        zip.write_all(payload).unwrap();
        zip.finish().unwrap();
    }
    buffer
}

pub fn catalog_xml(base_url: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<catalog>
  <cell>
    <name>US5CA01M</name>
    <zipfile_location>{base_url}/US5CA01M.zip</zipfile_location>
    <zipfile_datetime_iso8601>2024-06-01T00:00:00Z</zipfile_datetime_iso8601>
    <state>CA</state>
  </cell>
</catalog>
"#
    )
}

/// A one-cell CA catalog in NOAA's current form, with an edition and update
/// number. `timestamp` is the zip date (RFC 3339).
#[allow(dead_code)]
pub fn noaa_catalog_xml(base_url: &str, timestamp: &str, edtn: u32, updn: u32) -> String {
    format!(
        r#"<?xml version="1.0"?>
<EncProductCatalogCA>
  <cell>
    <name>US5CA01M</name>
    <status>Active</status>
    <zipfile_location>{base_url}/US5CA01M.zip</zipfile_location>
    <zipfile_datetime_iso8601>{timestamp}</zipfile_datetime_iso8601>
    <edtn>{edtn}</edtn>
    <updn>{updn}</updn>
  </cell>
</EncProductCatalogCA>
"#
    )
}

pub fn two_cell_catalog_xml(base_url: &str, second_name: &str, second_timestamp: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<catalog>
  <cell>
    <name>US5CA01M</name>
    <zipfile_location>{base_url}/US5CA01M.zip</zipfile_location>
    <zipfile_datetime_iso8601>2024-06-01T00:00:00Z</zipfile_datetime_iso8601>
    <state>CA</state>
  </cell>
  <cell>
    <name>{second_name}</name>
    <zipfile_location>{base_url}/{second_name}.zip</zipfile_location>
    <zipfile_datetime_iso8601>{second_timestamp}</zipfile_datetime_iso8601>
    <state>CA</state>
  </cell>
</catalog>
"#
    )
}

pub struct MockHttpServer {
    pub zip_downloads: Arc<AtomicUsize>,
    pub base_url: String,
    catalog: Arc<Mutex<String>>,
    ca_zip: Arc<Mutex<Vec<u8>>>,
    _handle: JoinHandle<()>,
}

impl MockHttpServer {
    pub fn start(ca_zip: Vec<u8>, fl_zip: Vec<u8>) -> Self {
        let zip_downloads = Arc::new(AtomicUsize::new(0));
        let counts = zip_downloads.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");
        let catalog = Arc::new(Mutex::new(catalog_xml(&base_url)));
        let served_catalog = catalog.clone();
        let ca_zip = Arc::new(Mutex::new(ca_zip));
        let served_ca_zip = ca_zip.clone();
        let server = tiny_http::Server::from_listener(listener, None).unwrap();

        let handle = thread::spawn(move || {
            for request in server.incoming_requests() {
                let path = request.url().split('?').next().unwrap_or("");
                let response = if path.ends_with("CA_ENCProdCat.xml") {
                    let catalog = served_catalog.lock().unwrap().clone();
                    tiny_http::Response::from_string(catalog).with_status_code(200)
                } else if path.ends_with("US5CA01M.zip") {
                    counts.fetch_add(1, Ordering::SeqCst);
                    let zip = served_ca_zip.lock().unwrap().clone();
                    tiny_http::Response::from_data(zip).with_status_code(200)
                } else if path.ends_with("US5FL01M.zip") {
                    counts.fetch_add(1, Ordering::SeqCst);
                    tiny_http::Response::from_data(fl_zip.clone()).with_status_code(200)
                } else {
                    tiny_http::Response::from_string("not found").with_status_code(404)
                };
                let _ = request.respond(response);
            }
        });

        Self {
            zip_downloads,
            base_url,
            catalog,
            ca_zip,
            _handle: handle,
        }
    }

    /// Serve `zip` as US5CA01M.zip from now on.
    #[allow(dead_code)]
    pub fn set_ca_zip(&self, zip: Vec<u8>) {
        *self.ca_zip.lock().unwrap() = zip;
    }

    /// Serve `xml` as the CA catalog from now on.
    #[allow(dead_code)]
    pub fn set_catalog(&self, xml: String) {
        *self.catalog.lock().unwrap() = xml;
    }

    /// Serves a two-cell CA catalog; the first cell zip succeeds, the second returns 404.
    pub fn start_with_second_cell_failing(ca_zip: Vec<u8>) -> Self {
        let zip_downloads = Arc::new(AtomicUsize::new(0));
        let counts = zip_downloads.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");
        let catalog = two_cell_catalog_xml(&base_url, "US5CA02M", "2024-06-02T00:00:00Z");
        let unused_catalog = Arc::new(Mutex::new(String::new()));
        let server = tiny_http::Server::from_listener(listener, None).unwrap();

        let handle = thread::spawn(move || {
            for request in server.incoming_requests() {
                let path = request.url().split('?').next().unwrap_or("");
                let response = if path.ends_with("CA_ENCProdCat.xml") {
                    tiny_http::Response::from_string(catalog.clone()).with_status_code(200)
                } else if path.ends_with("US5CA01M.zip") {
                    counts.fetch_add(1, Ordering::SeqCst);
                    tiny_http::Response::from_data(ca_zip.clone()).with_status_code(200)
                } else if path.ends_with("US5CA02M.zip") {
                    counts.fetch_add(1, Ordering::SeqCst);
                    tiny_http::Response::from_string("not found").with_status_code(404)
                } else {
                    tiny_http::Response::from_string("not found").with_status_code(404)
                };
                let _ = request.respond(response);
            }
        });

        Self {
            zip_downloads,
            base_url,
            catalog: unused_catalog,
            ca_zip: Arc::new(Mutex::new(Vec::new())),
            _handle: handle,
        }
    }
}
