// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Comparing Pixel versions, and the record of the one that last configured
//! this machine, so an older build cannot quietly take its place.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::{InstallError, Result};

/// The version of this build.
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// Where a global `pixel setup` records its version, under the home.
const RECORD: &str = ".pixel/setup-version";

/// `major.minor.patch` of a release tag or a crate version, a leading `v`
/// allowed. A pre-release (`1.0.0-rc.1`) or anything else is `None`.
#[must_use]
pub fn parse(text: &str) -> Option<(u64, u64, u64)> {
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((major, minor, patch))
}

/// Whether `candidate` is a stable version above `reference`. An unparsable
/// side is never newer: a local `0.6.0-dev` build is left alone.
#[must_use]
pub fn is_newer(candidate: &str, reference: &str) -> bool {
    match (parse(candidate), parse(reference)) {
        (Some(candidate), Some(reference)) => candidate > reference,
        _ => false,
    }
}

/// The version in `pixel --version` output, whose first line is
/// `pixel <version>`.
fn from_output(output: &str) -> Option<&str> {
    output.lines().next()?.strip_prefix("pixel ").map(str::trim)
}

/// The version the binary at `path` prints. `None` when it does not run,
/// fails, or prints something else.
#[must_use]
pub fn of_binary(path: &Path) -> Option<String> {
    let output = Command::new(path).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    from_output(&String::from_utf8_lossy(&output.stdout)).map(str::to_owned)
}

/// Record this build as the one that configured `home`.
pub(crate) fn record(home: &Path) -> Result<()> {
    let path = home.join(RECORD);
    fs::create_dir_all(home.join(".pixel"))?;
    fs::write(path, format!("{CURRENT}\n"))?;
    Ok(())
}

/// Delete the record; `Ok` when there is none.
pub(crate) fn forget(home: &Path) -> Result<()> {
    match fs::remove_file(home.join(RECORD)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Fail when a Pixel newer than `current` configured `home`. An older one
/// would write hooks and instructions the newer one has retired. A missing or
/// unreadable record refuses nothing.
pub fn refuse_older_setup(home: &Path, current: &str) -> Result<()> {
    let recorded = fs::read_to_string(home.join(RECORD)).unwrap_or_default();
    let recorded = recorded.trim();
    if is_newer(recorded, current) {
        return Err(InstallError::Setup(format!(
            "Pixel {recorded} configured this machine and this is Pixel {current}: an older \
             version would rewrite its hooks and settings. Run the newer `pixel setup`, or pass \
             `--allow-downgrade` to go back to {current}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_should_take_stable_triples_only() {
        assert_eq!(parse("0.5.2"), Some((0, 5, 2)));
        assert_eq!(parse("v12.0.31"), Some((12, 0, 31)));
        assert_eq!(parse("1.0.0-rc.1"), None);
        assert_eq!(parse("1.0"), None);
        assert_eq!(parse("1.0.0.1"), None);
        assert_eq!(parse("vx.1.2"), None);
    }

    #[test]
    fn is_newer_should_compare_numerically_and_refuse_unparsable_sides() {
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(!is_newer("v0.5.2", "0.5.2"));
        assert!(!is_newer("v0.5.1", "0.5.2"));
        assert!(!is_newer("v0.6.0-rc.1", "0.5.2"));
        assert!(!is_newer("v0.6.0", "0.6.0-dev"));
    }

    #[test]
    fn from_output_should_read_the_first_line_of_pixel_only() {
        assert_eq!(from_output("pixel 0.2.6\ncommit: abc\n"), Some("0.2.6"));
        assert_eq!(from_output("other 0.2.6\n"), None);
        assert_eq!(from_output(""), None);
    }

    #[test]
    fn of_binary_should_be_none_for_a_file_that_does_not_run_or_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let good = script("good", "#!/bin/sh\necho \"pixel 0.2.6\"\n");
        let failing = script("failing", "#!/bin/sh\necho \"pixel 0.2.6\"\nexit 1\n");
        assert_eq!(of_binary(&good).as_deref(), Some("0.2.6"));
        assert_eq!(of_binary(&failing), None);
        assert_eq!(of_binary(&dir.path().join("missing")), None);
    }

    #[test]
    fn an_older_pixel_should_not_set_up_a_home_a_newer_one_configured() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        refuse_older_setup(home, "0.0.1").expect("no record, nothing to protect");
        record(home).unwrap();
        refuse_older_setup(home, CURRENT).expect("a reinstall of the same version");
        refuse_older_setup(home, "999.0.0").expect("an upgrade");
        let refusal = refuse_older_setup(home, "0.0.1").unwrap_err().to_string();
        for part in [CURRENT, "0.0.1", "--allow-downgrade"] {
            assert!(refusal.contains(part), "{refusal}");
        }
        fs::write(home.join(RECORD), "not a version\n").unwrap();
        refuse_older_setup(home, "0.0.1").expect("an unreadable record refuses nothing");
        forget(home).unwrap();
        assert!(!home.join(RECORD).exists());
        forget(home).expect("forgetting twice is not an error");
    }
}
