// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Repository-declared test inputs. A file read suggests a test without
//! claiming an indexed call or changing what reaches a symbol.

use super::FileDiff;
use crate::concept::is_test_path;
use pixel_git::{nofollow, repo_path};
use pixel_index::path_filter::PathFilter;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
use std::path::Path;

const CONFIG: &str = ".pixel-tests.json";
/// Bound work on untrusted repository configuration.
const MAX_BYTES: u64 = 65_536;
const MAX_RULES: usize = 256;
const INVALID: &str = "invalid .pixel-tests.json entry or missing test";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    test: String,
    globs: Vec<String>,
}

#[derive(Default)]
pub(super) struct Reads {
    pub(super) inputs: BTreeMap<String, String>,
    pub(super) warning: Option<String>,
}

impl Reads {
    pub(super) fn load(root: &Path, changes: &[FileDiff]) -> Self {
        let mut reads = Self::default();
        if reads.scan(root, changes).is_err() {
            reads.warning = Some(INVALID.into());
        }
        reads
    }

    fn scan(&mut self, root: &Path, changes: &[FileDiff]) -> Result<(), ()> {
        let path = root.join(CONFIG);
        match path.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Ok(meta) if meta.is_file() && meta.len() <= MAX_BYTES => {}
            _ => return Err(()),
        }
        let mut bytes = Vec::new();
        nofollow::open_read(&path)
            .map_err(|_| ())?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| ())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(());
        }
        let rules: Vec<Rule> = serde_json::from_slice(&bytes).map_err(|_| ())?;
        if rules.len() > MAX_RULES {
            return Err(());
        }
        for Rule { test, globs } in rules {
            let valid = !test.starts_with('-')
                && !test.chars().any(char::is_control)
                && !test.contains("//")
                && is_test_path(&test)
                && repo_path::confine(root, &test)
                    .and_then(|p| p.symlink_metadata())
                    .is_ok_and(|m| m.is_file());
            let filter = PathFilter::new(&globs, &[]);
            let (true, Ok(Some(filter))) = (valid, filter) else {
                self.warning = Some(INVALID.into());
                continue;
            };
            if let Some(input) = changes
                .iter()
                .flat_map(|f| [&f.path, &f.old_path])
                .find(|path| filter.keeps(path))
            {
                self.inputs.entry(test).or_insert_with(|| input.to_owned());
            }
        }
        Ok(())
    }
}
