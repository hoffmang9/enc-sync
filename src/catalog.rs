use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use quick_xml::events::Event;
use quick_xml::Reader;

#[derive(Debug, Clone)]
pub struct Cell {
    pub name: String,
    pub url: String,
    pub timestamp: i64,
}

pub fn parse_catalog(catalog_path: &Path) -> Result<Vec<Cell>> {
    let xml = fs::read_to_string(catalog_path)?;
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().allow_dangling_amp = true;

    let mut cells = Vec::new();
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
                                if let Some(cell) = builder.finish()? {
                                    cells.push(cell);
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

    Ok(cells)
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

fn parse_ienc_timestamp(date: &str, time: &str) -> Result<i64> {
    let date = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d")
        .with_context(|| format!("parsing IENC date '{date}'"))?;
    let time = if time.trim().is_empty() {
        NaiveTime::from_hms_opt(0, 0, 0).unwrap()
    } else {
        NaiveTime::parse_from_str(time.trim(), "%H:%M:%S")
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
            _ => {}
        }
    }

    fn push_text(&mut self, value: String) {
        self.current_text.push_str(&value);
    }

    fn finish(self) -> Result<Option<Cell>> {
        if let Some(error) = self.timestamp_error {
            let name = self.name.as_deref().unwrap_or("<unknown>");
            return Err(error.context(format!("invalid timestamp for catalog cell {name}")));
        }

        let Some(name) = self.name else {
            return Ok(None);
        };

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
            parse_ienc_timestamp(&date, self.s57_time.as_deref().unwrap_or(""))?
        } else {
            return Ok(None);
        };

        Ok(Some(Cell {
            name,
            url,
            timestamp,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn parse_catalog_xml(xml: &str) -> Result<Vec<Cell>> {
        let dir = TempDir::new().unwrap();
        let catalog_path = dir.path().join("ENCProdCat.xml");
        fs::write(&catalog_path, xml).unwrap();
        parse_catalog(&catalog_path)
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

        let cells = parse_catalog(&catalog_path).unwrap();
        assert_eq!(cells.len(), 2);

        let ca = cells.iter().find(|c| c.name == "US5CA01M").unwrap();
        assert_eq!(ca.url, "https://charts.noaa.gov/US5CA01M.zip");
        assert_eq!(
            ca.timestamp,
            parse_catalog_timestamp("2024-06-01T00:00:00Z").unwrap()
        );
    }

    #[test]
    fn parse_catalog_reports_invalid_required_timestamp() {
        let dir = TempDir::new().unwrap();
        let catalog_path = dir.path().join("ENCProdCat.xml");
        fs::write(
            &catalog_path,
            r#"<?xml version="1.0"?>
<catalog>
  <cell>
    <name>US5CA01M</name>
    <zipfile_location>https://charts.noaa.gov/US5CA01M.zip</zipfile_location>
    <zipfile_datetime_iso8601>not-a-date</zipfile_datetime_iso8601>
  </cell>
</catalog>
"#,
        )
        .unwrap();

        let error = parse_catalog(&catalog_path).unwrap_err();
        assert!(
            error.to_string().contains("invalid timestamp"),
            "unexpected error: {error:#}"
        );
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

        let cells = parse_catalog(&catalog_path).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "AR010001");
        assert_eq!(cells[0].url, "https://example.test/AR010001.zip");
    }

    #[test]
    fn parse_catalog_trims_raw_run_before_unescaping_char_ref() {
        let cells = parse_catalog_xml(&catalog_with_name("US5 &#32;<!--c-->CA")).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "US5  CA");
    }

    #[test]
    fn parse_catalog_preserves_non_breaking_space_entity() {
        let cells = parse_catalog_xml(&catalog_with_name("US5&#160;<!--c-->CA")).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "US5\u{A0}CA");
    }

    #[test]
    fn parse_catalog_keeps_literal_non_breaking_space_at_run_edge() {
        let cells = parse_catalog_xml(&catalog_with_name("US5\u{A0}<!--c-->CA")).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "US5\u{A0}CA");
    }

    #[test]
    fn parse_catalog_trims_each_raw_run_across_cdata_and_comment() {
        let cells = parse_catalog_xml(&catalog_with_name("A &amp; <![CDATA[x]]> B &#32;<!--c-->C"))
            .unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "A &B  C");
    }

    #[test]
    fn parse_catalog_accepts_dangling_amp_outside_cell() {
        let cells = parse_catalog_xml(
            r#"<catalog><title>A & B</title><cell><name>US5X</name><zipfile_location>https://example.test/x.zip</zipfile_location><zipfile_datetime_iso8601>2024-06-01T00:00:00Z</zipfile_datetime_iso8601></cell></catalog>"#,
        )
        .unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "US5X");
    }

    #[test]
    fn parse_catalog_rejects_dangling_amp_inside_cell() {
        assert!(parse_catalog_xml(&catalog_with_name("A & B")).is_err());
    }

    #[test]
    fn parse_catalog_unescapes_numeric_character_refs() {
        let cells = parse_catalog_xml(&catalog_with_name("&#65;&#x42;")).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "AB");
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
        let cells = parse_catalog_xml(&catalog_with_name("&amp;amp;")).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].name, "&amp;");
    }

    #[test]
    fn parse_catalog_ignores_cdata_only_name() {
        let cells = parse_catalog_xml(&catalog_with_name("<![CDATA[US5CA01M]]>")).unwrap();
        assert!(cells.is_empty());
    }

    #[test]
    fn parse_catalog_uses_s57_location_when_zip_location_missing() {
        let cells = parse_catalog_xml(
            r#"<catalog><cell><name>US5X</name><s57_file><location>https://example.test/a?x=1&amp;y=2</location></s57_file><zipfile_datetime_iso8601>2024-06-01T00:00:00Z</zipfile_datetime_iso8601></cell></catalog>"#,
        )
        .unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].url, "https://example.test/a?x=1&y=2");
    }
}
