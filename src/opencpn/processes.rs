//! Finding this user's OpenCPN processes by name.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

/// Process names that are OpenCPN: `opencpn`, and the name of the configured
/// executable, normalized by [`process_name`].
pub(super) fn process_names(opencpn: &Path) -> Vec<String> {
    let mut names = vec!["opencpn".to_string()];
    let configured = process_name(&opencpn.to_string_lossy());
    if !configured.is_empty() && !names.contains(&configured) {
        names.push(configured);
    }
    names
}

/// A process's executable name, from a path or a bare name: the last path
/// component, lowercase, without `.exe`.
fn process_name(command: &str) -> String {
    let name = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .trim()
        .to_lowercase();
    match name.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => name,
    }
}

/// The PIDs of this user's processes named one of `names`.
#[cfg(unix)]
pub(super) fn running_processes(names: &[String]) -> Result<Vec<u32>> {
    let uid = command_stdout(Command::new("id").arg("-u"))?;
    let listing =
        command_stdout(Command::new("ps").args(["-U", uid.trim(), "-o", "pid=,stat=,comm="]))?;
    Ok(parse_ps(&listing, names))
}

/// The PIDs of this user's processes named one of `names`.
#[cfg(windows)]
pub(super) fn running_processes(names: &[String]) -> Result<Vec<u32>> {
    let Ok(user) = std::env::var("USERNAME") else {
        bail!("USERNAME is not set, so this user's processes cannot be listed");
    };
    let mut tasklist = Command::new("tasklist");
    tasklist
        .args(["/FO", "CSV", "/NH", "/FI"])
        .arg(format!("USERNAME eq {user}"));
    Ok(parse_tasklist(&command_stdout(&mut tasklist)?, names))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn running_processes(_names: &[String]) -> Result<Vec<u32>> {
    bail!("listing processes is not supported on this platform")
}

/// Run `command` and return its standard output; an error if it fails.
fn command_stdout(command: &mut Command) -> Result<String> {
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("running {command:?}"))?;
    if !output.status.success() {
        bail!("{command:?} failed: {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// PIDs from `ps -o pid=,stat=,comm=` output whose command is one of
/// `names`, leaving out zombies. macOS prints the executable's path, Linux its
/// name.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse_ps(listing: &str, names: &[String]) -> Vec<u32> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let stat = fields.next()?;
            let command = fields.collect::<Vec<_>>().join(" ");
            let wanted = !stat.starts_with('Z') && names.contains(&process_name(&command));
            wanted.then_some(pid)
        })
        .collect()
}

/// PIDs from `tasklist /FO CSV /NH` output whose image name is one of `names`.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_tasklist(listing: &str, names: &[String]) -> Vec<u32> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.trim().trim_matches('"').split("\",\"");
            let image = fields.next()?;
            let pid = fields.next()?.parse().ok()?;
            names.contains(&process_name(image)).then_some(pid)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::process::Child;

    use super::*;

    #[test]
    fn process_names_cover_opencpn_and_the_configured_executable() {
        for path in [
            "/Applications/OpenCPN.app/Contents/MacOS/OpenCPN",
            "/usr/bin/opencpn",
            r"C:\Program Files (x86)\OpenCPN\opencpn.exe",
            "opencpn",
        ] {
            assert_eq!(process_names(Path::new(path)), ["opencpn"], "{path}");
        }
        assert_eq!(
            process_names(Path::new("/opt/opencpn/bin/opencpn-dev")),
            ["opencpn", "opencpn-dev"]
        );
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn ps_listing_finds_opencpn_by_name_and_skips_zombies() {
        // macOS prints executable paths (with spaces), Linux bare names.
        let listing = "  758 S    /System/Library/CoreServices/Finder.app/Contents/MacOS/Finder
39487 S    /Applications/OpenCPN.app/Contents/MacOS/OpenCPN
39500 Z    /Applications/OpenCPN.app/Contents/MacOS/OpenCPN
 5000 S    /Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude Helper (Renderer)
 4242 Sl   opencpn
 4243 S    opencpn-helper
 4244 S    enc-sync
not a process line
";
        assert_eq!(parse_ps(listing, &names(&["opencpn"])), [39487, 4242]);
        assert_eq!(
            parse_ps(listing, &names(&["claude helper (renderer)"])),
            [5000]
        );
        assert!(parse_ps("", &names(&["opencpn"])).is_empty());
    }

    #[test]
    fn tasklist_listing_finds_opencpn_by_image_name() {
        let listing = "\"System Idle Process\",\"0\",\"Services\",\"0\",\"8 K\"\r
\"opencpn.exe\",\"1234\",\"Console\",\"1\",\"150,000 K\"\r
\"OpenCPN.EXE\",\"1235\",\"Console\",\"1\",\"1 K\"\r
\"opencpn-helper.exe\",\"1236\",\"Console\",\"1\",\"1 K\"\r
INFO: No tasks are running which match the specified criteria.\r
";
        assert_eq!(parse_tasklist(listing, &names(&["opencpn"])), [1234, 1235]);
    }

    /// A long-running process with a known name, and that name.
    fn long_running_process() -> (Child, &'static str) {
        let (program, args, name): (&str, &[&str], &str) = if cfg!(windows) {
            ("ping", &["-n", "60", "127.0.0.1"], "ping")
        } else {
            ("sleep", &["60"], "sleep")
        };
        let child = Command::new(program)
            .args(args)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        (child, name)
    }

    #[test]
    fn running_processes_lists_this_users_processes() {
        let (mut child, name) = long_running_process();
        let pid = child.id();
        let found = running_processes(&names(&[name]));
        let _ = child.kill();
        let _ = child.wait();
        let found = found.unwrap();
        assert!(found.contains(&pid), "{pid} not in {found:?}");
        let after = running_processes(&names(&[name])).unwrap();
        assert!(!after.contains(&pid), "{pid} still in {after:?}");
    }

    /// PID 1 belongs to root: every user's `ps -A` lists it, but it is not
    /// this user's (unless the tests run as root).
    #[cfg(unix)]
    #[test]
    fn running_processes_leaves_out_other_users_processes() {
        if command_stdout(Command::new("id").arg("-u")).unwrap().trim() == "0" {
            return;
        }
        let comm = command_stdout(Command::new("ps").args(["-o", "comm=", "-p", "1"])).unwrap();
        let name = names(&[&process_name(&comm)]);
        let everyone =
            command_stdout(Command::new("ps").args(["-A", "-o", "pid=,stat=,comm="])).unwrap();
        assert!(parse_ps(&everyone, &name).contains(&1), "{name:?}");
        let found = running_processes(&name).unwrap();
        assert!(!found.contains(&1), "{found:?}");
    }

    /// wininit runs as SYSTEM: every user's `tasklist` lists it, but it is not
    /// this user's.
    #[cfg(windows)]
    #[test]
    fn running_processes_leaves_out_other_users_processes() {
        let name = names(&["wininit"]);
        let everyone =
            command_stdout(Command::new("tasklist").args(["/FO", "CSV", "/NH"])).unwrap();
        assert!(!parse_tasklist(&everyone, &name).is_empty());
        assert_eq!(running_processes(&name).unwrap(), Vec::<u32>::new());
    }
}
