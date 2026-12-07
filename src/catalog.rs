use std::fmt;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime};
use quick_xml::events::Event;
use quick_xml::Reader;

#[derive(Debug, Clone)]
pub struct Cell {
    pub name: String,
    pub url: String,
    /// When the cell's zip was built (NOAA) or posted (IENC), in Unix seconds.
    pub timestamp: i64,
    /// The cell's edition and update number. NOAA catalogs give them
    /// (`edtn`, `updn`); `None` for catalogs that do not (IENC).
    pub edition: Option<Edition>,
}

/// An ENC cell's edition and update number. A cell's content changes only
/// with these: NOAA rebuilds every cell's zip each night, so its zip date
/// changes even when its content does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edition {
    pub edition: u32,
    pub update: u32,
}

impl fmt::Display for Edition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "edition {} update {}", self.edition, self.update)
    }
}

/// The cells a catalog lists.
#[derive(Debug, Default)]
pub struct Catalog {
    pub cells: Vec<Cell>,
    /// Cells with an unusable name or date. They are neither downloaded nor
    /// touched, and are reported as failures.
    pub invalid: Vec<InvalidCell>,
}

/// A catalog cell that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidCell {
    /// The name as the catalog gives it; may hold any characters.
    pub name: String,
    pub reason: String,
}

impl fmt::Display for InvalidCell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "catalog cell {:?}: {}", self.name, self.reason)
    }
}

/// Whether `name` can be used as a cell's folder and file name: ENC cell
/// names are 8 letters and digits; `_` and `-` are allowed too. Anything
/// else (path separators, dots, spaces, line breaks) is refused.
fn is_valid_cell_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Parse a NOAA ENC or USACE IENC product catalog. Malformed XML is an error;
/// a cell with an unusable name or date goes to [`Catalog::invalid`] and the
/// rest of the catalog is still read.
pub fn parse_catalog(catalog_path: &Path) -> Result<Catalog> {
    let xml = fs::read_to_string(catalog_path)?;
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().allow_dangling_amp = true;

    let mut catalog = Catalog::default();
    let mut in_cell = false;
    let mut current: Option<CellBuilder> = None;
    let mut run = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Text(text)) => {
                run.push_str(text.as_ref());
                continue;
            }
            Ok(Event::GeneralRef(reference)) => {
                run.push('&');
                run.push_str(reference.as_ref());
                run.push(';');
                continue;
            }
            Ok(event) => {
                let trimmed = run.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n'));
                if in_cell && !trimmed.is_empty() {
                    if let Some(builder) = current.as_mut() {
                        builder.push_text(quick_xml::escape::unescape(trimmed)?.into_owned());
                    }
                }
                run.clear();

                match event {
                    Event::Start(tag) => match tag.name().as_ref() {
                        "cell" | "Cell" => {
                            in_cell = true;
                            current = Some(CellBuilder::default());
                        }
                        field if in_cell => {
                            if let Some(builder) = current.as_mut() {
                                builder.start_field(field);
                            }
                        }
                        _ => {}
                    },
                    Event::End(tag) => match tag.name().as_ref() {
                        "cell" | "Cell" => {
                            if let Some(builder) = current.take() {
                                match builder.finish() {
                                    Ok(Some(cell)) => catalog.cells.push(cell),
                                    Ok(None) => {}
                                    Err(invalid) => catalog.invalid.push(invalid),
                                }
                            }
                            in_cell = false;
                        }
                        field if in_cell => {
                            if let Some(builder) = current.as_mut() {
                                builder.end_field(field);
                            }
                        }
                        _ => {}
                    },
                    Event::Eof => break,
                    _ => {}
                }
            }
            Err(error) => return Err(error.into()),
        }
    }

    Ok(catalog)
}

fn parse_catalog_timestamp(raw: &str) -> Result<i64> {
    use chrono::DateTime;
    let raw = raw.trim();
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return Ok(parsed.timestamp());
    }
    if let Some(stripped) = raw.strip_suffix('Z') {
        let parsed = DateTime::parse_from_rfc3339(&format!("{stripped}+00:00"))
            .with_context(|| format!("parsing catalog timestamp '{raw}'"))?;
        return Ok(parsed.timestamp());
    }
    bail!("parsing catalog timestamp '{raw}'")
}

/// IENC `date_posted` and `time_posted`. USACE catalogs write dates as
/// `MM/DD/YYYY` and times as `HH:MM` (older ones `YYYY-MM-DD`, `HH:MM:SS`);
/// the time may be empty.
fn parse_ienc_timestamp(date: &str, time: &str) -> Result<i64> {
    let raw_date = date;
    let date = ["%m/%d/%Y", "%Y-%m-%d"]
        .iter()
        .find_map(|format| NaiveDate::parse_from_str(raw_date.trim(), format).ok())
        .with_context(|| format!("parsing IENC date '{raw_date}'"))?;
    // chrono's %Y also takes "26" (the year 26); require a full year.
    if date.year() < 1900 {
        bail!("parsing IENC date '{raw_date}': expected a four-digit year");
    }
    let time = if time.trim().is_empty() {
        NaiveTime::from_hms_opt(0, 0, 0).unwrap()
    } else {
        ["%H:%M:%S", "%H:%M"]
            .iter()
            .find_map(|format| NaiveTime::parse_from_str(time.trim(), format).ok())
            .with_context(|| format!("parsing IENC time '{time}'"))?
    };
    Ok(NaiveDateTime::new(date, time).and_utc().timestamp())
}

#[derive(Default)]
struct CellBuilder {
    name: Option<String>,
    url: Option<String>,
    timestamp: Option<i64>,
    timestamp_error: Option<anyhow::Error>,
    current_field: Option<String>,
    current_text: String,
    in_s57_file: bool,
    s57_url: Option<String>,
    s57_date: Option<String>,
    s57_time: Option<String>,
    edtn: Option<String>,
    updn: Option<String>,
}

impl CellBuilder {
    fn start_field(&mut self, field: &str) {
        if field == "s57_file" {
            self.in_s57_file = true;
        }
        self.current_field = Some(field.to_string());
        self.current_text.clear();
    }

    fn end_field(&mut self, field: &str) {
        if field == "s57_file" {
            self.in_s57_file = false;
            self.current_field = None;
            self.current_text.clear();
            return;
        }

        let Some(active) = self.current_field.as_deref() else {
            return;
        };
        if active != field {
            return;
        }
        let value = std::mem::take(&mut self.current_text);
        self.current_field = None;
        if value.trim().is_empty() {
            return;
        }
        match field {
            "name" => self.name = Some(value.trim().to_string()),
            "zipfile_location" => self.url = Some(value.trim().to_string()),
            "zipfile_datetime_iso8601" => match parse_catalog_timestamp(value.trim()) {
                Ok(timestamp) => self.timestamp = Some(timestamp),
                Err(error) => self.timestamp_error = Some(error),
            },
            "location" if self.in_s57_file => self.s57_url = Some(value.trim().to_string()),
            "date_posted" if self.in_s57_file => self.s57_date = Some(value.trim().to_string()),
            "time_posted" if self.in_s57_file => self.s57_time = Some(value.trim().to_string()),
            "edtn" => self.edtn = Some(value.trim().to_string()),
            "updn" => self.updn = Some(value.trim().to_string()),
            _ => {}
        }
    }

    fn push_text(&mut self, value: String) {
        self.current_text.push_str(&value);
    }

    /// The cell, `None` if the catalog entry has no name or no date at all,
    /// or why it cannot be used.
    fn finish(self) -> Result<Option<Cell>, InvalidCell> {
        let Some(name) = self.name else {
            return Ok(None);
        };
        let invalid = |reason: String| InvalidCell {
            name: name.clone(),
            reason,
        };
        if !is_valid_cell_name(&name) {
            return Err(invalid("not a valid ENC cell name".to_string()));
        }
        if let Some(error) = self.timestamp_error {
            return Err(invalid(format!("{error:#}")));
        }

        let url = if let Some(url) = self.url {
            url
        } else if let Some(url) = self.s57_url {
            url
        } else {
            format!("{name}.zip")
        };

        let timestamp = if let Some(timestamp) = self.timestamp {
            timestamp
        } else if let Some(date) = self.s57_date {
            parse_ienc_timestamp(&date, self.s57_time.as_deref().unwrap_or(""))
                .map_err(|error| invalid(format!("{error:#}")))?
        } else {
            return Ok(None);
        };

        let edition = match (self.edtn, self.updn) {
            (Some(edtn), Some(updn)) => match (edtn.parse(), updn.parse()) {
                (Ok(edition), Ok(update)) => Some(Edition { edition, update }),
                _ => {
                    log::warn!(
                        "Catalog cell {name} has an invalid edition ({edtn}) or update \
                         number ({updn}); comparing its zip date instead"
                    );
                    None
                }
            },
            _ => None,
        };

        Ok(Some(Cell {
            name,
            url,
            timestamp,
            edition,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn parse_catalog_xml(xml: &str) -> Result<Catalog> {
        let dir = TempDir::new().unwrap();
        let catalog_path = dir.path().join("ENCProdCat.xml");
        fs::write(&catalog_path, xml).unwrap();
        parse_catalog(&catalog_path)
    }

    /// The name of the catalog's only cell as parsed, whether usable or
    /// reported invalid (names with spaces or `&` are refused as cell names,
    /// but the XML text is still read the same way).
    fn only_name(catalog: Catalog) -> String {
        let mut names: Vec<_> = catalog.cells.into_iter().map(|cell| cell.name).collect();
        names.extend(catalog.invalid.into_iter().map(|invalid| invalid.name));
        assert_eq!(names.len(), 1, "{names:?}");
        names.remove(0)
    }

    fn catalog_with_name(name: &str) -> String {
        format!(
            r#"<catalog><cell><name>{name}</name><zipfile_location>https://example.test/x.zip</zipfile_location><zipfile_datetime_iso8601>2024-06-01T00:00:00Z</zipfile_datetime_iso8601></cell></catalog>"#
        )
    }

    #[test]
    fn parse_catalog_timestamp_accepts_rfc3339_and_z_suffix() {
        let with_offset = parse_catalog_timestamp("2024-01-15T12:00:00+00:00").unwrap();
        let with_z = parse_catalog_timestamp("2024-01-15T12:00:00Z").unwrap();
        assert_eq!(with_offset, with_z);
    }

    #[test]
    fn parse_catalog_timestamp_rejects_invalid_input() {
        assert!(parse_catalog_timestamp("not-a-date").is_err());
    }

    #[test]
    fn parse_catalog_reads_cells() {
        let dir = TempDir::new().unwrap();
        let catalog_path = dir.path().join("ENCProdCat.xml");
        fs::write(
            &catalog_path,
            r#"<?xml version="1.0"?>
<catalog>
  <cell>
    <name>US5CA01M</name>
    <zipfile_location>https://charts.noaa.gov/US5CA01M.zip</zipfile_location>
    <zipfile_datetime_iso8601>2024-06-01T00:00:00Z</zipfile_datetime_iso8601>
  </cell>
  <cell>
    <name>US5OR02M</name>
    <zipfile_location>https://charts.noaa.gov/US5OR02M.zip</zipfile_location>
    <zipfile_datetime_iso8601>2024-06-02T00:00:00Z</zipfile_datetime_iso8601>
  </cell>
  <cell>
    <name>INCOMPLETE</name>
  </cell>
</catalog>
"#,
        )
        .unwrap();

        let catalog = parse_catalog(&catalog_path).unwrap();
        assert!(catalog.invalid.is_empty(), "{:?}", catalog.invalid);
        let cells = catalog.cells;
        assert_eq!(cells.len(), 2);

        let ca = cells.iter().find(|c| c.name == "US5CA01M").unwrap();
        assert_eq!(ca.url, "https://charts.noaa.gov/US5CA01M.zip");
        assert_eq!(
            ca.timestamp,
            parse_catalog_timestamp("2024-06-01T00:00:00Z").unwrap()
        );
    }

    #[test]
    fn parse_catalog_reads_editions() {
        let dir = TempDir::new().unwrap();
        let catalog_path = dir.path().join("ENCProdCat.xml");
        let cell = |name: &str, fields: &str| {
            format!(
                "<cell><name>{name}</name>\
                 <zipfile_location>https://charts.noaa.gov/{name}.zip</zipfile_location>\
                 <zipfile_datetime_iso8601>2026-12-07T05:46:04Z</zipfile_datetime_iso8601>\
                 {fields}</cell>"
            )
        };
        let xml = [
            cell(
                "US5CA01M",
                "<edtn>10</edtn><updn>1</updn><uadt>2025-12-09</uadt>",
            ),
            cell("US5CA02M", "<edtn> 2 </edtn><updn>0</updn>"),
            cell("US5CA03M", "<edtn>3</edtn>"),
            cell("US5CA04M", "<updn>3</updn>"),
            cell("US5CA05M", "<edtn>x</edtn><updn>1</updn>"),
            cell("US5CA06M", "<edtn>1</edtn><updn>-1</updn>"),
        ]
        .concat();
        fs::write(&catalog_path, format!("<catalog>{xml}</catalog>")).unwrap();

        let editions: Vec<_> = parse_catalog(&catalog_path)
            .unwrap()
            .cells
            .into_iter()
            .map(|cell| (cell.name, cell.edition))
            .collect();
        let edition = |edition, update| Some(Edition { edition, update });
        assert_eq!(
            editions,
            [
                ("US5CA01M".to_string(), edition(10, 1)),
                ("US5CA02M".to_string(), edition(2, 0)),
                // Incomplete or invalid: no edition, so zip dates are compared.
                ("US5CA03M".to_string(), None),
                ("US5CA04M".to_string(), None),
                ("US5CA05M".to_string(), None),
                ("US5CA06M".to_string(), None),
            ]
        );
    }

    #[test]
    fn unusable_cells_are_reported_and_the_rest_still_read() {
        let dir = TempDir::new().unwrap();
        let catalog_path = dir.path().join("ENCProdCat.xml");
        let noaa = |name: &str, timestamp: &str| {
            format!(
                "<cell><name>{name}</name>\
                 <zipfile_location>https://charts.noaa.gov/x.zip</zipfile_location>\
                 <zipfile_datetime_iso8601>{timestamp}</zipfile_datetime_iso8601>\
                 </cell>"
            )
        };
        let ienc = |name: &str, date: &str| {
            format!(
                "<Cell><name>{name}</name><s57_file>\
                 <location>https://example.test/x.zip</location>\
                 <date_posted>{date}</date_posted></s57_file></Cell>"
            )
        };
        let xml = [
            noaa("US5CA01M", "2026-12-07T05:46:04Z"),
            noaa("US5CA02M", "not-a-date"),
            ienc("U37AG001", "06/30/26"),
            noaa("../../etc", "2026-12-07T05:46:04Z"),
            noaa("US5CA03M&#10;us5ca04m 99 0", "2026-12-07T05:46:04Z"),
            noaa("US5 CA05", "2026-12-07T05:46:04Z"),
            noaa("US5CA06.000", "2026-12-07T05:46:04Z"),
            ienc("U37AG002", "06/30/2026"),
        ]
        .concat();
        fs::write(&catalog_path, format!("<catalog>{xml}</catalog>")).unwrap();

        let catalog = parse_catalog(&catalog_path).unwrap();
        let names: Vec<_> = catalog
            .cells
            .iter()
            .map(|cell| cell.name.as_str())
            .collect();
        assert_eq!(names, ["US5CA01M", "U37AG002"]);
        let invalid: Vec<_> = catalog
            .invalid
            .iter()
            .map(|cell| cell.name.as_str())
            .collect();
        assert_eq!(
            invalid,
            [
                "US5CA02M",
                "U37AG001",
                "../../etc",
                "US5CA03M\nus5ca04m 99 0",
                "US5 CA05",
                "US5CA06.000"
            ]
        );
        let reasons: Vec<_> = catalog.invalid.iter().map(ToString::to_string).collect();
        assert!(reasons[0].contains("not-a-date"), "{reasons:?}");
        assert!(reasons[1].contains("four-digit year"), "{reasons:?}");
        assert!(
            reasons[2].contains("not a valid ENC cell name"),
            "{reasons:?}"
        );
        // The name is escaped, so it cannot add lines to a log.
        assert!(!reasons[3].contains('\n'), "{reasons:?}");
    }

    #[test]
    fn cell_names_are_letters_digits_underscore_and_dash() {
        for name in ["US5CA01M", "3UABUOYS", "u37ag001", "A_B-C"] {
            assert!(is_valid_cell_name(name), "{name}");
        }
        let too_long = "A".repeat(65);
        for name in [
            "",
            "..",
            "a/b",
            r"a\b",
            "a.000",
            "a b",
            "a\nb",
            "é",
            too_long.as_str(),
        ] {
            assert!(!is_valid_cell_name(name), "{name:?}");
        }
        assert!(is_valid_cell_name(&"A".repeat(64)));
    }

    #[test]
    fn parse_ienc_timestamp_accepts_current_and_older_formats() {
        let expected = NaiveDate::from_ymd_opt(2026, 6, 30)
            .unwrap()
            .and_hms_opt(9, 40, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        assert_eq!(
            parse_ienc_timestamp("06/30/2026", "09:40").unwrap(),
            expected
        );
        assert_eq!(
            parse_ienc_timestamp("2026-06-30", "09:40:00").unwrap(),
            expected
        );
        assert_eq!(
            parse_ienc_timestamp("06/30/2026", " ").unwrap(),
            expected - (9 * 3600 + 40 * 60)
        );
        assert!(parse_ienc_timestamp("30/06/2026", "").is_err());
        // Not the year 26.
        assert!(parse_ienc_timestamp("06/30/26", "").is_err());
        assert!(parse_ienc_timestamp("0026-06-30", "").is_err());
        assert!(parse_ienc_timestamp("06/30/1900", "").is_ok());
        assert!(parse_ienc_timestamp("06/30/2026", "9.40").is_err());
    }

    #[test]
    fn parse_catalog_reads_current_ienc_catalog() {
        // As USACE publishes it (IENCU37ProductsCatalog.xml, December 2026).
        let dir = TempDir::new().unwrap();
        let catalog_path = dir.path().join("IENCU37ProductsCatalog.xml");
        fs::write(
            &catalog_path,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<IENCU37ProductCatalog>
<Header>
<title>IENC U37 Product Catalog</title>
<date_created>12/01/2026</date_created>
<time_created>21:18:25</time_created>
</Header>
<Cell>
<name>U37AG001</name>
<location>
<from>Pittsburgh, PA</from>
<to>Allegheny Lock No. 8</to>
</location>
<edition>22.16</edition>
<shp_file>
<location>https://ienccloud.us/ienc/products/files/u37/ienc_shp/U37AG001_shape.zip</location>
<date_posted>07/01/2026</date_posted>
<time_posted></time_posted>
</shp_file>
<s57_file>
<location>https://ienccloud.us/ienc/products/files/u37/ienc_s57/U37AG001.zip</location>
<date_posted>06/30/2026</date_posted>
<time_posted>09:40</time_posted>
<file_size>7.7 MB</file_size>
</s57_file>
</Cell>
</IENCU37ProductCatalog>
"#,
        )
        .unwrap();

        let cells = parse_catalog(&catalog_path).unwrap().cells;
        assert_eq!(cells.len(), 1);
        assert_eq!(
            cells[0].url,
            "https://ienccloud.us/ienc/products/files/u37/ienc_s57/U37AG001.zip"
        );
        assert_eq!(
            cells[0].timestamp,
            parse_ienc_timestamp("2026-06-30", "09:40:00").unwrap()
        );
        assert_eq!(cells[0].edition, None);
    }

    #[test]
    fn parse_catalog_reads_ienc_cells() {
        let dir = TempDir::new().unwrap();
        let catalog_path = dir.path().join("IENCU37ProductsCatalog.xml");
        fs::write(
            &catalog_path,
            r#"<?xml version="1.0"?>
<IENCU37ProductCatalog>
  <Cell>
    <name>AR010001</name>
    <s57_file>
      <location>https://example.test/AR010001.zip</location>
      <date_posted>2024-06-01</date_posted>
      <time_posted>12:34:56</time_posted>
    </s57_file>
  </Cell>
</IENCU37ProductCatalog>
"#,
        )
        .unwrap();

        let cells = parse_catalog(&catalog_path).unwrap().cells;
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "AR010001");
        assert_eq!(cells[0].url, "https://example.test/AR010001.zip");
        assert_eq!(cells[0].edition, None);
    }

    #[test]
    fn parse_catalog_trims_raw_run_before_unescaping_char_ref() {
        assert_eq!(
            only_name(parse_catalog_xml(&catalog_with_name("US5 &#32;<!--c-->CA")).unwrap()),
            "US5  CA"
        );
    }

    #[test]
    fn parse_catalog_preserves_non_breaking_space_entity() {
        assert_eq!(
            only_name(parse_catalog_xml(&catalog_with_name("US5&#160;<!--c-->CA")).unwrap()),
            "US5\u{A0}CA"
        );
    }

    #[test]
    fn parse_catalog_keeps_literal_non_breaking_space_at_run_edge() {
        assert_eq!(
            only_name(parse_catalog_xml(&catalog_with_name("US5\u{A0}<!--c-->CA")).unwrap()),
            "US5\u{A0}CA"
        );
    }

    #[test]
    fn parse_catalog_trims_each_raw_run_across_cdata_and_comment() {
        let catalog =
            parse_catalog_xml(&catalog_with_name("A &amp; <![CDATA[x]]> B &#32;<!--c-->C"))
                .unwrap();
        assert_eq!(only_name(catalog), "A &B  C");
    }

    #[test]
    fn parse_catalog_accepts_dangling_amp_outside_cell() {
        let cells = parse_catalog_xml(
            r#"<catalog><title>A & B</title><cell><name>US5X</name><zipfile_location>https://example.test/x.zip</zipfile_location><zipfile_datetime_iso8601>2024-06-01T00:00:00Z</zipfile_datetime_iso8601></cell></catalog>"#,
        )
        .unwrap()
        .cells;
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "US5X");
    }

    #[test]
    fn parse_catalog_rejects_dangling_amp_inside_cell() {
        assert!(parse_catalog_xml(&catalog_with_name("A & B")).is_err());
    }

    #[test]
    fn parse_catalog_unescapes_numeric_character_refs() {
        assert_eq!(
            only_name(parse_catalog_xml(&catalog_with_name("&#65;&#x42;")).unwrap()),
            "AB"
        );
    }

    #[test]
    fn parse_catalog_rejects_invalid_character_refs() {
        for name in ["&#0;", "&#xD800;", "&#x110000;"] {
            assert!(
                parse_catalog_xml(&catalog_with_name(name)).is_err(),
                "expected {name} to fail"
            );
        }
    }

    #[test]
    fn parse_catalog_rejects_unknown_entities() {
        assert!(parse_catalog_xml(&catalog_with_name("&bogus;")).is_err());
        assert!(parse_catalog_xml(
            r#"<!DOCTYPE c [<!ENTITY x "y">]><catalog><cell><name>&x;</name><zipfile_location>https://example.test/x.zip</zipfile_location><zipfile_datetime_iso8601>2024-06-01T00:00:00Z</zipfile_datetime_iso8601></cell></catalog>"#,
        )
        .is_err());
    }

    #[test]
    fn parse_catalog_unescapes_entities_once() {
        assert_eq!(
            only_name(parse_catalog_xml(&catalog_with_name("&amp;amp;")).unwrap()),
            "&amp;"
        );
    }

    #[test]
    fn parse_catalog_ignores_cdata_only_name() {
        let catalog = parse_catalog_xml(&catalog_with_name("<![CDATA[US5CA01M]]>")).unwrap();
        assert!(catalog.cells.is_empty() && catalog.invalid.is_empty());
    }

    #[test]
    fn parse_catalog_uses_s57_location_when_zip_location_missing() {
        let cells = parse_catalog_xml(
            r#"<catalog><cell><name>US5X</name><s57_file><location>https://example.test/a?x=1&amp;y=2</location></s57_file><zipfile_datetime_iso8601>2024-06-01T00:00:00Z</zipfile_datetime_iso8601></cell></catalog>"#,
        )
        .unwrap()
        .cells;
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].url, "https://example.test/a?x=1&y=2");
    }
}
