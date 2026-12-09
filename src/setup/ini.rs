//! Reading and editing OpenCPN's settings file (`opencpn.ini`, or
//! `opencpn.conf` on Linux; wxFileConfig format) line by line, leaving every
//! other line as it is.

use std::fs;
use std::path::{Path, PathBuf};

use crate::source_taxonomy::recognized_enc_folder;

#[derive(Clone)]
pub(super) struct Ini {
    lines: Vec<String>,
}

impl Ini {
    pub(super) fn parse(text: &str) -> Self {
        Self {
            lines: text.lines().map(str::to_string).collect(),
        }
    }

    /// The `key=value` entries of `[section]`.
    pub(super) fn entries(&self, section: &str) -> Vec<(String, String)> {
        let Some((start, end)) = self.section(section) else {
            return Vec::new();
        };
        self.lines[start + 1..end]
            .iter()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.trim().to_string(), unescape(value.trim())))
            .collect()
    }

    /// The value of `key` in `[section]`.
    pub(super) fn get(&self, section: &str, key: &str) -> Option<String> {
        self.entries(section)
            .into_iter()
            .find_map(|(name, value)| (name == key).then_some(value))
    }

    /// Set `key=value` in `[section]`, adding the section or key if missing.
    pub(super) fn set(&mut self, section: &str, key: &str, value: &str) {
        let line = format!("{key}={}", escape(value));
        let Some((start, end)) = self.section(section) else {
            self.lines.push(format!("[{section}]"));
            self.lines.push(line);
            return;
        };
        let existing = (start + 1..end).find(|&index| {
            self.lines[index]
                .split_once('=')
                .is_some_and(|(name, _)| name.trim() == key)
        });
        match existing {
            Some(index) => self.lines[index] = line,
            None => self.lines.insert(end, line),
        }
    }

    pub(super) fn text(&self) -> String {
        self.lines.join("\n") + "\n"
    }

    /// The line of `[section]` and the line after its last entry.
    fn section(&self, section: &str) -> Option<(usize, usize)> {
        let header = format!("[{section}]");
        let start = self.lines.iter().position(|line| line.trim() == header)?;
        let end = (start + 1..self.lines.len())
            .find(|&index| self.lines[index].trim_start().starts_with('['))
            .unwrap_or(self.lines.len());
        // Leave blank lines before the next section where they are.
        let end = (start + 1..end)
            .rev()
            .find(|&index| !self.lines[index].trim().is_empty())
            .map_or(start + 1, |index| index + 1);
        Some((start, end))
    }
}

/// A value as wxFileConfig reads it (`FilterInValue` in wxWidgets'
/// fileconf.cpp): without the quotes around it, and with `\\`, `\"`, `\n`,
/// `\r` and `\t` unescaped. So OpenCPN on Windows stores `C:\\Charts`.
fn unescape(value: &str) -> String {
    let quoted = value.len() > 1 && value.starts_with('"') && value.ends_with('"');
    let value = if quoted {
        &value[1..value.len() - 1]
    } else {
        value
    };
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            result.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => result.push('\n'),
            Some('r') => result.push('\r'),
            Some('t') => result.push('\t'),
            Some(c @ ('\\' | '"')) => result.push(c),
            _ => {}
        }
    }
    result
}

/// A value as wxFileConfig writes it (`FilterOutValue`): quoted if it starts
/// with a space or a quote, with backslashes and control characters escaped.
fn escape(value: &str) -> String {
    let quoted = value.starts_with([' ', '\t', '"']);
    let mut result = String::with_capacity(value.len() + 2);
    if quoted {
        result.push('"');
    }
    for c in value.chars() {
        match c {
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\\' => result.push_str("\\\\"),
            '"' if quoted => result.push_str("\\\""),
            c => result.push(c),
        }
    }
    if quoted {
        result.push('"');
    }
    result
}

/// OpenCPN's chart folders. An entry is `ChartDirN=<path>^<number>`.
pub(super) fn chart_dirs(ini: &Ini) -> Vec<PathBuf> {
    ini.entries("ChartDirectories")
        .into_iter()
        .map(|(_, value)| PathBuf::from(value.split('^').next().unwrap_or_default()))
        .collect()
}

/// The `chart_dir` for enc-sync among OpenCPN's chart folders: the folder
/// holding an `ENC` folder with a chart folder enc-sync updates (Chart
/// Downloader's layout, such as `ENC/US_WA`), found from a chart folder that
/// is or is in that `ENC` folder, or holds it.
pub(super) fn find_chart_dir(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .filter_map(|dir| {
            if dir.join("ENC").is_dir() {
                return Some(dir.clone());
            }
            dir.ancestors()
                .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "ENC"))
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        })
        .find(|chart_dir| has_enc_charts(chart_dir))
}

fn has_enc_charts(chart_dir: &Path) -> bool {
    fs::read_dir(chart_dir.join("ENC")).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry.path().is_dir() && recognized_enc_folder(&entry.file_name().to_string_lossy())
        })
    })
}

/// Add `dir` to OpenCPN's chart folders unless one of them is it, or is in
/// it or above it. OpenCPN fills in the `^<number>` part when it next scans.
pub(super) fn add_chart_dir(ini: &mut Ini, dir: &Path) -> bool {
    if chart_dirs(ini)
        .iter()
        .any(|existing| dir.starts_with(existing) || existing.starts_with(dir))
    {
        return false;
    }
    let next = ini
        .entries("ChartDirectories")
        .iter()
        .filter_map(|(key, _)| key.strip_prefix("ChartDir")?.parse::<u32>().ok())
        .max()
        .unwrap_or(0)
        + 1;
    ini.set(
        "ChartDirectories",
        &format!("ChartDir{next}"),
        &dir.to_string_lossy(),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
[Settings]
ConfigVersionString=5.14.0

[ChartDirectories]
ChartDir1=/Users/me/Documents/Charts/ENC^12806529955362842132

[PlugIns]
LatestCatalogDownloaded=master
[PlugIns/libgrib_pi.dylib]
bEnabled=1
";

    #[test]
    fn reads_chart_dirs_without_the_number() {
        assert_eq!(
            chart_dirs(&Ini::parse(SAMPLE)),
            vec![PathBuf::from("/Users/me/Documents/Charts/ENC")]
        );
    }

    #[test]
    fn finds_the_chart_dir_only_with_an_enc_chart_folder() {
        let charts = tempfile::TempDir::new().unwrap();
        let enc = charts.path().join("ENC");
        let raster = charts.path().join("Raster");
        fs::create_dir_all(enc.join("Other")).unwrap();
        fs::create_dir_all(&raster).unwrap();
        for dirs in [vec![], vec![raster.clone()], vec![enc.clone()]] {
            assert_eq!(find_chart_dir(&dirs), None);
        }

        fs::create_dir_all(enc.join("US_WA")).unwrap();
        let found = Some(charts.path().to_path_buf());
        for dir in [charts.path().to_path_buf(), enc.clone(), enc.join("US_WA")] {
            assert_eq!(find_chart_dir(&[raster.clone(), dir]), found);
        }
    }

    #[test]
    fn values_are_escaped_as_wxfileconfig_does() {
        let mut ini = Ini::parse("[ChartDirectories]\nChartDir1=C:\\\\Charts\\\\ENC^123\n");
        assert_eq!(chart_dirs(&ini), vec![PathBuf::from(r"C:\Charts\ENC")]);
        ini.set("S", "path", r"C:\Charts");
        ini.set("S", "spaced", " a \"b\"");
        assert_eq!(ini.get("S", "path").as_deref(), Some(r"C:\Charts"));
        assert_eq!(ini.get("S", "spaced").as_deref(), Some(" a \"b\""));
        assert!(ini
            .text()
            .ends_with("[S]\npath=C:\\\\Charts\nspaced=\" a \\\"b\\\"\"\n"));
    }

    #[test]
    fn set_adds_a_section_or_key_and_replaces_a_value() {
        let mut ini = Ini::parse(SAMPLE);
        ini.set("PlugIns/libchart_reload_pi.dylib", "bEnabled", "1");
        ini.set("PlugIns/libgrib_pi.dylib", "bEnabled", "0");
        ini.set("Settings", "Extra", "x");
        let text = ini.text();
        assert!(text.ends_with("[PlugIns/libchart_reload_pi.dylib]\nbEnabled=1\n"));
        assert!(text.contains("[PlugIns/libgrib_pi.dylib]\nbEnabled=0\n"));
        assert!(text.contains("ConfigVersionString=5.14.0\nExtra=x\n\n[ChartDirectories]"));
    }

    #[test]
    fn add_chart_dir_only_when_not_covered() {
        let mut ini = Ini::parse(SAMPLE);
        assert!(!add_chart_dir(
            &mut ini,
            Path::new("/Users/me/Documents/Charts/ENC")
        ));
        assert!(!add_chart_dir(&mut ini, Path::new("/Users/me/Documents")));
        assert!(add_chart_dir(&mut ini, Path::new("/Users/me/Charts/ENC")));
        assert!(ini
            .text()
            .contains("ChartDir1=/Users/me/Documents/Charts/ENC^12806529955362842132\nChartDir2=/Users/me/Charts/ENC\n"));
    }
}
