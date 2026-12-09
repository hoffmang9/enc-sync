//! `enc-sync setup` on macOS, once OpenCPN and its charts are found: with
//! one click,
//!
//! - finds the charts: an existing `~/.enc-sync/config.toml`, else the
//!   folder holding OpenCPN's `ENC` chart folder;
//! - installs the chart_reload_pi plugin bundled with the app, if this
//!   version is not installed, and enables it. OpenCPN saves its settings
//!   when it quits, so a running OpenCPN is closed for this and started
//!   again;
//! - has launchd run enc-sync every night, and runs it once now, so macOS
//!   asks for any folder access while someone is there to allow it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::Serialize;

use super::ini::{add_chart_dir, Ini};
use super::plugin::Tarball;
use super::OpenCpn;
use crate::opencpn::while_closed;
use crate::{home_dir, load_config};

const LABEL: &str = "io.github.hoffmang9.enc-sync";

/// A new `~/.enc-sync/config.toml`.
#[derive(Serialize)]
struct NewConfig {
    chart_dir: PathBuf,
}

/// Set enc-sync up for `opencpn`, with the chart_reload_pi tarball at
/// `plugin` (default: the one in the app).
pub(super) fn run(opencpn: &OpenCpn, plugin: Option<PathBuf>) -> Result<()> {
    let exe = installed_exe()?;
    let home = home_dir().context("home directory is not set")?;
    let plugin = plugin
        .or_else(|| bundled_plugin(&exe))
        .context("no chart_reload_pi tarball in the app; pass --plugin")?;
    let plugin = Tarball::open(&plugin, &home.join("Library/Application Support/OpenCPN"))?;
    let config_path = home.join(".enc-sync/config.toml");
    let log = home.join("Library/Logs/enc-sync.log");

    let data_dir = opencpn.settings.parent().unwrap_or(&home);
    let ini_path = &opencpn.settings;
    let ini = Ini::parse(&fs::read_to_string(ini_path)?);

    let (chart_dir, new_config) = if config_path.is_file() {
        (load_config(&config_path)?.chart_dir, None)
    } else {
        let chart_dir = opencpn.chart_dir.clone();
        (chart_dir.clone(), Some(NewConfig { chart_dir }))
    };
    let enc = chart_dir.join("ENC");

    let plugin_needed = !plugin.is_installed(data_dir);
    let opencpn_needed = plugin_needed || edit_opencpn_settings(&mut ini.clone(), &plugin, &enc);
    let mut summary = format!(
        "enc-sync will download NOAA chart updates to\n{}\nevery night at 3:15.",
        enc.display()
    );
    if opencpn_needed {
        summary += &format!(
            "\n\nIt also adds the {} {} plugin to OpenCPN, which then loads new \
             charts without restarting. If OpenCPN is open, it closes and opens again.",
            plugin.name, plugin.version
        );
    }
    if !confirm(&summary, "Set Up")? {
        return Ok(());
    }

    if opencpn_needed {
        while_closed(&opencpn.exe, || {
            if plugin_needed {
                plugin.install(data_dir)?;
            }
            // Read again: OpenCPN saved its settings as it quit.
            let mut ini = Ini::parse(&fs::read_to_string(ini_path)?);
            if edit_opencpn_settings(&mut ini, &plugin, &enc) {
                fs::copy(ini_path, ini_path.with_extension("ini.bak-enc-sync"))?;
                fs::write(ini_path, ini.text())?;
            }
            Ok(())
        })?;
    }
    if let Some(config) = new_config {
        fs::create_dir_all(config_path.parent().unwrap_or(&home))?;
        fs::write(&config_path, toml::to_string(&config)?)?;
    }
    schedule(&exe, &config_path, &log)?;
    run_now()?;
    message(&format!(
        "enc-sync is set up.\n\nThe first chart update is running now. \
         If macOS asks whether enc-sync may use a folder, click Allow.\n\n\
         Its log is {}.",
        log.display()
    ))
}

/// Enable the plugin and add `enc` to OpenCPN's chart folders, if needed;
/// true if anything changed.
fn edit_opencpn_settings(ini: &mut Ini, plugin: &Tarball, enc: &Path) -> bool {
    let mut changed = add_chart_dir(ini, enc);
    for library in plugin.libraries() {
        let section = format!("PlugIns/{library}");
        if ini.get(&section, "bEnabled").as_deref() != Some("1") {
            ini.set(&section, "bEnabled", "1");
            changed = true;
        }
    }
    changed
}

/// This executable, where the LaunchAgent can keep running it: not on a
/// mounted disk image, nor where macOS runs a quarantined app it has not
/// moved (App Translocation).
pub(super) fn installed_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let text = exe.to_string_lossy();
    if text.starts_with("/Volumes/") || text.contains("/AppTranslocation/") {
        bail!("Drag enc-sync to the Applications folder, then open it from there.");
    }
    Ok(exe)
}

/// The chart_reload_pi tarball in the app's `Resources` folder.
pub(super) fn bundled_plugin(exe: &Path) -> Option<PathBuf> {
    let resources = exe.parent()?.parent()?.join("Resources");
    fs::read_dir(resources).ok()?.find_map(|entry| {
        let path = entry.ok()?.path();
        let name = path.file_name()?.to_str()?;
        (name.starts_with("chart_reload_pi-") && name.ends_with(".tar.gz")).then_some(path)
    })
}

/// Have launchd run `exe --cron --config <config>` every night at 03:15
/// (or at wake, if the Mac was asleep), as this user, logging to `log`.
pub(super) fn schedule(exe: &Path, config: &Path, log: &Path) -> Result<()> {
    let home = home_dir().context("home directory is not set")?;
    let plist = home.join(format!("Library/LaunchAgents/{LABEL}.plist"));
    fs::create_dir_all(plist.parent().unwrap_or(&home))?;
    fs::write(&plist, launch_agent(exe, config, log))?;
    let domain = format!("gui/{}", uid()?);
    // Replace a loaded older copy; fails harmlessly when none is loaded.
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("{domain}/{LABEL}")])
        .output();
    launchctl(&["bootstrap", &domain, &plist.to_string_lossy()])
}

/// Start the scheduled job now, as launchd will every night.
pub(super) fn run_now() -> Result<()> {
    launchctl(&["kickstart", &format!("gui/{}/{LABEL}", uid()?)])
}

fn launch_agent(exe: &Path, config: &Path, log: &Path) -> String {
    let [exe, config, log] = [exe, config, log].map(|path| xml_escape(&path.to_string_lossy()));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>--cron</string>
    <string>--config</string>
    <string>{config}</string>
  </array>
  <key>StartCalendarInterval</key>
  <dict>
    <key>Hour</key>
    <integer>3</integer>
    <key>Minute</key>
    <integer>15</integer>
  </dict>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn uid() -> Result<String> {
    let output = Command::new("id").arg("-u").output()?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn launchctl(args: &[&str]) -> Result<()> {
    let output = Command::new("launchctl").args(args).output()?;
    if !output.status.success() {
        bail!(
            "launchctl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Show `text` with an OK button.
pub(super) fn message(text: &str) -> Result<()> {
    osascript(
        r#"display dialog (item 1 of argv) with title "enc-sync" buttons {"OK"} default button 1"#,
        &[text],
    )
    .map(|_| ())
}

/// Ask with Cancel and `button`; true for `button`.
pub(super) fn confirm(text: &str, button: &str) -> Result<bool> {
    Ok(osascript(
        r#"display dialog (item 1 of argv) with title "enc-sync" buttons {"Cancel", item 2 of argv} default button 2 cancel button 1"#,
        &[text, button],
    )?
    .is_some())
}

/// Run AppleScript `body` with `args` as `argv`, in front of other windows.
/// `None` when the user cancels.
fn osascript(body: &str, args: &[&str]) -> Result<Option<String>> {
    let script = format!("on run argv\nactivate\n{body}\nend run");
    let output = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .args(args)
        .output()
        .context("running osascript")?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        ))
    } else if stderr.contains("(-128)") {
        Ok(None)
    } else {
        bail!("osascript failed: {}", stderr.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_agent_runs_the_app_nightly_with_escaped_paths() {
        let plist = launch_agent(
            Path::new("/Applications/enc-sync.app/Contents/MacOS/enc-sync"),
            Path::new("/Users/me/.enc-sync/config.toml"),
            Path::new("/Users/me/Library/Logs/R&D enc-sync.log"),
        );
        assert!(plist.contains(
            "<string>/Applications/enc-sync.app/Contents/MacOS/enc-sync</string>\n    <string>--cron</string>"
        ));
        assert!(plist.contains("<string>/Users/me/Library/Logs/R&amp;D enc-sync.log</string>"));
        assert!(plist.contains("<key>Hour</key>\n    <integer>3</integer>"));
    }

    #[test]
    fn finds_the_bundled_plugin() {
        let dir = tempfile::TempDir::new().unwrap();
        let contents = dir.path().join("enc-sync.app/Contents");
        fs::create_dir_all(contents.join("MacOS")).unwrap();
        fs::create_dir_all(contents.join("Resources")).unwrap();
        let tarball = contents.join("Resources/chart_reload_pi-0.1.1_darwin-wx32-11.tar.gz");
        fs::write(&tarball, "").unwrap();
        assert_eq!(
            bundled_plugin(&contents.join("MacOS/enc-sync")),
            Some(tarball)
        );
        assert_eq!(bundled_plugin(Path::new("/usr/local/bin/enc-sync")), None);
    }
}
