// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! `pixel workspace` — a named set of repositories that graph ops can fan
//! out across, and the `--workspace` flag that uses it.
//!
//! `.pixel/workspace.json` holds canonicalized member paths. `impact` and
//! `who-calls` accept `--workspace`: the op runs against every member's own
//! index (each repo's daemon or in-process service answers independently)
//! and the results are merged with per-repo attribution. There is no
//! cross-repo edge — a member that never indexed the symbol simply reports
//! none — so the union answers "which repos' graphs reach this symbol",
//! which is the honest multi-repo version of the question.

use std::fs::File;
use std::path::{Path, PathBuf};

use fs2::FileExt;

use pixel_index::index::SHARD_DIR;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use pixel_daemon::api::Request;

const WORKSPACE_FILE: &str = "workspace.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    members: Vec<PathBuf>,
}

fn registry_path(root: &Path) -> PathBuf {
    root.join(SHARD_DIR).join(WORKSPACE_FILE)
}

fn load(root: &Path) -> Result<Registry, String> {
    let path = registry_path(root);
    match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("workspace {}: {e}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
        Err(e) => Err(format!("workspace {}: {e}", path.display())),
    }
}

fn save(root: &Path, registry: &Registry) -> Result<(), String> {
    let path = registry_path(root);
    let bytes = serde_json::to_vec_pretty(registry).map_err(|e| e.to_string())?;
    // A fresh temporary file renamed over the name: a link committed at
    // either name is replaced, never written through.
    pixel_git::nofollow::write_replace(&path, &bytes, pixel_git::nofollow::PRIVATE_MODE)
        .map_err(|e| format!("workspace write: {e}"))
}

/// Canonicalized member list. Members that vanished from disk are reported
/// to the caller as part of the fan-out, not silently dropped here.
pub fn members(root: &Path) -> Result<Vec<PathBuf>, String> {
    Ok(load(root)?.members)
}

/// Every member's answer to the same op, in registry order. A failing
/// member is captured as an error entry — one broken checkout must not
/// hide the rest of the workspace.
pub fn fan_out(root: &Path, op: &dyn Fn() -> Request) -> Result<Vec<Value>, String> {
    let members = members(root)?;
    if members.is_empty() {
        return Err("no workspace members — `pixel workspace add <repo>` first".to_string());
    }
    Ok(members
        .iter()
        .map(|member| match crate::execute(member, op(), false) {
            Ok(data) => json!({"repo": member.display().to_string(), "ok": true, "data": data}),
            Err(e) => {
                json!({"repo": member.display().to_string(), "ok": false, "error": e})
            }
        })
        .collect())
}

/// Merged output for a fanned-out op: text prints one section per member,
/// json emits the structured envelope.
pub fn print_fan_out(results: &[Value], json: bool) -> Result<(), String> {
    if json {
        let out = json!({"results": results});
        println!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    for result in results {
        let repo = result["repo"].as_str().unwrap_or("?");
        println!("== {repo} ==");
        match result["ok"].as_bool() {
            Some(true) => println!(
                "{}",
                serde_json::to_string_pretty(&result["data"]).map_err(|e| e.to_string())?
            ),
            _ => println!("error: {}", result["error"].as_str().unwrap_or("unknown")),
        }
    }
    Ok(())
}

pub fn run(cmd: WorkspaceCmd) -> Result<(), String> {
    run_with_lock(cmd, FileExt::lock_exclusive)
}

fn run_with_lock(
    cmd: WorkspaceCmd,
    acquire: impl FnOnce(&File) -> std::io::Result<()>,
) -> Result<(), String> {
    // The registry itself is replaced by rename. Keep the lock on a
    // persistent sibling from before load through publication, including
    // clear. Readers can use either complete snapshot without writing.
    let _writer = match &cmd {
        WorkspaceCmd::List { .. } => None,
        WorkspaceCmd::Add { path, .. }
        | WorkspaceCmd::Remove { path, .. }
        | WorkspaceCmd::Clear { path } => {
            let dir = path.join(SHARD_DIR);
            pixel_git::sidecar::private_dir(&dir).map_err(|e| format!("workspace dir: {e}"))?;
            let file = pixel_git::nofollow::open_lock(&dir.join("workspace.lock"))
                .map_err(|e| format!("workspace lock: {e}"))?;
            acquire(&file).map_err(|e| format!("workspace lock: {e}"))?;
            Some(file)
        }
    };
    match cmd {
        WorkspaceCmd::Add { member, path } => {
            let member = member
                .canonicalize()
                .map_err(|e| format!("workspace add: {}: {e}", member.display()))?;
            let mut registry = load(&path)?;
            if !registry.members.contains(&member) {
                registry.members.push(member.clone());
                save(&path, &registry)?;
            }
            println!("workspace: added {}", member.display());
            Ok(())
        }
        WorkspaceCmd::Remove { member, path } => {
            let member = member
                .canonicalize()
                .map_err(|e| format!("workspace remove: {}: {e}", member.display()))?;
            let mut registry = load(&path)?;
            let before = registry.members.len();
            registry.members.retain(|m| m != &member);
            if registry.members.len() == before {
                return Err(format!("workspace: {} is not a member", member.display()));
            }
            save(&path, &registry)?;
            println!("workspace: removed {}", member.display());
            Ok(())
        }
        WorkspaceCmd::List { path, json } => {
            let members = members(&path)?;
            if json {
                let out = json!({"members": members.iter().map(|m| m.display().to_string()).collect::<Vec<_>>()});
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
                );
            } else if members.is_empty() {
                println!("workspace: no members — `pixel workspace add <repo>`");
            } else {
                for m in &members {
                    println!("{}", m.display());
                }
            }
            Ok(())
        }
        WorkspaceCmd::Clear { path } => {
            save(&path, &Registry::default())?;
            println!("workspace: cleared");
            Ok(())
        }
    }
}

#[derive(clap::Subcommand)]
pub enum WorkspaceCmd {
    /// Register a member repository (canonicalized at add time).
    Add {
        /// Repository to add.
        member: PathBuf,
        /// Repository holding the workspace registry.
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Remove a member repository.
    Remove {
        member: PathBuf,
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// List member repositories.
    List {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Remove every member.
    Clear {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory removed when the guard drops, so a failed assert cleans up too.
    fn scratch(tag: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("px-ws-{tag}-"))
            .tempdir()
            .unwrap()
    }

    #[test]
    fn add_dedups_and_remove_reports_non_members() {
        let root = scratch("members");
        let member = scratch("member");
        let (root_path, member_path) = (root.path(), member.path());
        run(WorkspaceCmd::Add {
            member: member_path.to_path_buf(),
            path: root_path.to_path_buf(),
        })
        .unwrap();
        run(WorkspaceCmd::Add {
            member: member_path.to_path_buf(),
            path: root_path.to_path_buf(),
        })
        .unwrap();
        assert_eq!(members(root_path).unwrap().len(), 1);
        let stranger = scratch("stranger");
        assert!(
            run(WorkspaceCmd::Remove {
                member: stranger.path().to_path_buf(),
                path: root_path.to_path_buf(),
            })
            .is_err()
        );
        run(WorkspaceCmd::Remove {
            member: member_path.to_path_buf(),
            path: root_path.to_path_buf(),
        })
        .unwrap();
        assert!(members(root_path).unwrap().is_empty());
    }

    #[test]
    fn waiting_writers_observe_the_registry_published_before_unlock() {
        let root = scratch("writers");
        let path = root.path().to_path_buf();
        let first = scratch("first");
        let second = scratch("second");
        let a = first.path().canonicalize().unwrap();
        let b = second.path().canonicalize().unwrap();
        let dir = path.join(".pixel");
        std::fs::create_dir(&dir).unwrap();
        let lock = dir.join("workspace.lock");
        // Pause the previous writer after it has decided what to save.
        // Publish only when the contender actually encounters its lock.
        let overlap = |cmd, next: Vec<PathBuf>| {
            let previous = pixel_git::nofollow::open_lock(&lock).unwrap();
            previous.lock_exclusive().unwrap();
            let mut waited = false;
            run_with_lock(cmd, |file| {
                assert_eq!(
                    file.try_lock_exclusive().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                waited = true;
                save(&path, &Registry { members: next }).unwrap();
                drop(previous);
                file.lock_exclusive()
            })
            .unwrap();
            assert!(waited);
            members(&path).unwrap()
        };
        let add = WorkspaceCmd::Add {
            path: path.clone(),
            member: b.clone(),
        };
        assert_eq!(overlap(add, vec![a.clone()]), [a.clone(), b.clone()]);
        let remove = WorkspaceCmd::Remove {
            path: path.clone(),
            member: a.clone(),
        };
        // The previous writer has just removed b. A stale read resurrects it.
        assert!(overlap(remove, vec![a.clone()]).is_empty());
        let clear = WorkspaceCmd::Clear { path: path.clone() };
        assert!(overlap(clear, vec![a, b]).is_empty());
    }

    #[test]
    fn registry_writers_refuse_a_symlink_lock_but_listing_is_read_only() {
        let root = scratch("lock-link");
        let path = root.path().to_path_buf();
        let directory = path.join(".pixel");
        std::fs::create_dir(&directory).unwrap();
        let other = path.join("other");
        std::fs::write(&other, "other").unwrap();
        std::os::unix::fs::symlink(&other, directory.join("workspace.lock")).unwrap();
        assert!(
            run(WorkspaceCmd::List {
                path: path.clone(),
                json: true
            })
            .is_ok()
        );
        assert!(run(WorkspaceCmd::Clear { path: path.clone() }).is_err());
        assert!(
            run(WorkspaceCmd::Add {
                member: other.clone(),
                path: path.clone()
            })
            .is_err()
        );
        assert!(!registry_path(&path).exists());
        assert_eq!(std::fs::read_to_string(other).unwrap(), "other");
    }

    #[test]
    fn empty_workspace_fans_out_to_an_error() {
        let root = scratch("empty");
        let result = fan_out(root.path(), &|| Request::Status {});
        assert!(result.is_err());
    }
}
