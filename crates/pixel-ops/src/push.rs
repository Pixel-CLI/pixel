// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! `push` — leased push with crash-safe journaling.
//!
//! Phases: started → push_started → terminal
//! From push_started until completion, confirm only the recorded object
//! at its exact remote ref. Otherwise report NETWORK_AMBIGUITY.

use std::path::Path;

use serde_json::{Value, json};

use pixel_git::GitRunner;

use crate::durable::{sha256_hex, state_root};
use crate::journal::{BeginOutcome, JournalOperation, JournalPhase, OperationJournal};
use crate::lock::RepositoryLock;
use crate::repo::repo_identity;

#[derive(Debug, Clone)]
pub struct PushOptions {
    pub remote: String,
    pub refspec: String,
    pub request_id: String,
    pub force_with_lease: bool,
}

pub type PushProbe = Box<dyn FnMut(&str) -> Result<(), String>>;

/// Split a refspec into its (source, destination) halves.
///
/// `main` → (`main`, `main`); `src:dst` → (`src`, `dst`). A leading `+`
/// (git's own force marker) is stripped from the source side — pixel expresses
/// force through `force_with_lease`, never through refspec syntax.
fn split_refspec(refspec: &str) -> (String, String) {
    match refspec.split_once(':') {
        Some((src, dst)) => (
            src.trim_start_matches('+').to_string(),
            dst.trim_start_matches('+').to_string(),
        ),
        None => {
            let one = refspec.trim_start_matches('+').to_string();
            (one.clone(), one)
        }
    }
}

/// Validate both halves of a refspec independently.
///
/// `validate_ref` rejects `:` because a colon is not legal *inside* a ref name.
/// A refspec is two ref names joined by one, so validating the whole string
/// rejected every `src:dst` push. Split first, then validate each side.
fn validate_refspec(refspec: &str) -> Result<(), String> {
    let (src, dst) = split_refspec(refspec);
    pixel_git::validate_ref(&src).map_err(|e| e.to_string())?;
    pixel_git::validate_ref(&dst).map_err(|e| e.to_string())?;
    Ok(())
}

/// The exact object, remote endpoint identity and full destination recorded
/// before dispatch. A missing lease means ordinary fast-forward rules.
/// An empty lease requires the destination to be absent.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PushPlan {
    source_oid: String,
    destination: String,
    endpoint_hash: String,
    lease: Option<String>,
}

/// Query the push endpoint even when the fetch URL differs. Never persist
/// the URL, which may contain credentials, or guess between multiple URLs.
fn push_endpoint(runner: &GitRunner, remote: &str) -> Result<String, String> {
    let output = runner
        .run_opt(&["remote", "get-url", "--push", "--all", remote])
        .or_else(|| runner.run_opt(&["ls-remote", "--get-url", remote]))
        .ok_or("cannot resolve push endpoint")?;
    let url = std::str::from_utf8(&output)
        .map_err(|_| "invalid push endpoint")?
        .trim_end_matches('\n');
    if url.is_empty() || url.contains('\n') {
        return Err("push requires a single endpoint".into());
    }
    Ok(url.into())
}

fn resolve_remote_oid(
    runner: &GitRunner,
    endpoint: &str,
    dst: &str,
) -> Result<Option<String>, String> {
    // The push URL can contain credentials. Supply it to Git through
    // the child environment, outside argv and any captured error text.
    let alias = format!("pixel-{}", uuid::Uuid::new_v4());
    let config = format!("--config-env=remote.{alias}.url=PIXEL_PUSH_LOOKUP_URL");
    let output = runner
        .run_output(
            &[
                &config,
                "ls-remote",
                "--refs",
                "--end-of-options",
                &alias,
                dst,
            ],
            &[("PIXEL_PUSH_LOOKUP_URL", endpoint)],
        )
        .map_err(|_| "cannot read remote ref for push")?;
    if !output.success() {
        return Err("cannot read remote ref for push".into());
    }
    // ls-remote patterns also match suffixes. Only an exact full ref counts.
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let (oid, name) = line.split_once('\t')?;
            (name == dst).then(|| oid.to_owned())
        }))
}

impl PushPlan {
    fn resolve(runner: &GitRunner, opts: &PushOptions) -> Result<Self, String> {
        validate_refspec(&opts.refspec)?;
        let (src, dst) = split_refspec(&opts.refspec);
        let reference = runner
            .run_output(
                &[
                    "-c",
                    "core.warnAmbiguousRefs=true",
                    "rev-parse",
                    "--verify",
                    "--symbolic-full-name",
                    "--end-of-options",
                    &src,
                ],
                &[],
            )
            .map_err(|e| format!("cannot resolve push source: {e}"))?;
        // Git may exit successfully with empty stdout on an ambiguous
        // short name. A literal OID also has no symbolic name, but no warning.
        if !reference.success() || (reference.stdout.is_empty() && !reference.stderr.is_empty()) {
            return Err(format!("missing or ambiguous push source: {src}"));
        }
        let name = std::str::from_utf8(&reference.stdout)
            .map_err(|_| "invalid push source")?
            .trim_end();
        let oid = if name.starts_with("refs/") {
            runner.run(&["show-ref", "--hash", "--verify", name])
        } else {
            runner.run(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{src}^{{object}}"),
            ])
        }
        .map_err(|_| format!("missing push source: {src}"))?;
        let source_oid = String::from_utf8_lossy(&oid).trim().to_owned();
        let destination = if !opts.refspec.contains(':') && name.starts_with("refs/") {
            name.to_owned()
        } else if dst.starts_with("refs/") {
            dst
        } else if name.starts_with("refs/tags/") {
            format!("refs/tags/{dst}")
        } else if name.starts_with("refs/heads/") || opts.refspec.contains(':') {
            format!("refs/heads/{dst}")
        } else {
            return Err("push requires an explicit destination for this source".into());
        };
        runner
            .run(&["check-ref-format", &destination])
            .map_err(|_| "invalid push destination")?;
        let endpoint = push_endpoint(runner, &opts.remote)?;
        let lease = if opts.force_with_lease {
            Some(resolve_remote_oid(runner, &endpoint, &destination)?.unwrap_or_default())
        } else {
            None
        };
        Ok(Self {
            source_oid,
            destination,
            endpoint_hash: sha256_hex(&endpoint),
            lease,
        })
    }

    fn dispatch(&self, runner: &GitRunner, remote: &str) -> Result<(), String> {
        if sha256_hex(&push_endpoint(runner, remote)?) != self.endpoint_hash {
            return Err("push endpoint changed before dispatch".into());
        }
        let mut args = vec!["push"];
        let lease;
        if let Some(expected) = &self.lease {
            lease = format!("--force-with-lease={}:{expected}", self.destination);
            args.push(&lease);
        }
        let refspec = format!("{}:{}", self.source_oid, self.destination);
        args.extend(["--end-of-options", remote, &refspec]);
        runner.run(&args).map_err(|e| format!("git push: {e}"))?;
        Ok(())
    }
}

pub fn push(root: &Path, opts: &PushOptions, probe: Option<PushProbe>) -> Result<Value, String> {
    let state_root = state_root();
    push_with_state(root, opts, probe, &state_root)
}

pub fn push_with_state(
    root: &Path,
    opts: &PushOptions,
    mut probe: Option<PushProbe>,
    state_root: &Path,
) -> Result<Value, String> {
    let runner = GitRunner::new(root);
    let repo_key = repo_identity(root);
    let input_hash = push_input_hash(opts);

    let journal = OperationJournal::with_state_root(state_root.to_path_buf());
    let _lock = RepositoryLock::acquire_with_state_root(&repo_key, state_root)
        .map_err(|_| "repository is busy".to_string())?;

    let outcome = journal.begin(
        &opts.request_id,
        JournalOperation::Push,
        &repo_key,
        &input_hash,
    )?;

    pixel_git::validate_ref(&opts.remote).map_err(|e| e.to_string())?;
    let plan = match outcome {
        BeginOutcome::Replay(result) => return Ok(result),
        BeginOutcome::Resume {
            phase: JournalPhase::PushStarted,
            result,
        } => {
            let ambiguous = "NETWORK_AMBIGUITY: cannot confirm the recorded push";
            let plan: PushPlan =
                serde_json::from_value(result.ok_or(ambiguous)?).map_err(|_| ambiguous)?;
            let endpoint = push_endpoint(&runner, &opts.remote).map_err(|_| ambiguous)?;
            if sha256_hex(&endpoint) != plan.endpoint_hash
                || resolve_remote_oid(&runner, &endpoint, &plan.destination)
                    .map_err(|_| ambiguous)?
                    .as_deref()
                    != Some(&plan.source_oid)
            {
                return Err(ambiguous.into());
            }
            plan
        }
        BeginOutcome::Start
        | BeginOutcome::Resume {
            phase: JournalPhase::Started,
            ..
        } => {
            if let Some(p) = probe.as_mut() {
                p("journal:started")?;
            }
            let plan = PushPlan::resolve(&runner, opts)?;
            journal.transition(
                &opts.request_id,
                &repo_key,
                JournalPhase::PushStarted,
                Some(json!(&plan)),
            )?;
            if let Some(p) = probe.as_mut() {
                p("journal:push_started")?;
            }
            plan.dispatch(&runner, &opts.remote)?;
            if let Some(p) = probe.as_mut() {
                p("remote:returned")?;
            }
            plan
        }
        BeginOutcome::Resume { .. } => return Err("unexpected phase for push".into()),
    };

    let result = json!({
        "pushed": true,
        "source_oid": plan.source_oid,
        "remote": opts.remote,
        "refspec": opts.refspec,
    });
    journal.complete(&opts.request_id, &repo_key, result.clone())?;

    // Probe: journal:terminal
    if let Some(p) = probe.as_mut() {
        p("journal:terminal")?;
    }

    Ok(result)
}

fn push_input_hash(opts: &PushOptions) -> String {
    sha256_hex(&format!(
        "{}\u{0}{}\u{0}{}",
        opts.remote, opts.refspec, opts.force_with_lease
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn init_repo_with_remote(root: &Path, remote: &Path) {
        // `-b main`: never rely on the machine's init.defaultBranch — the
        // push tests below use the literal refspec "main".
        std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .arg("-b")
            .arg("main")
            .arg(root)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["config", "user.email", "t@t"])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["config", "user.name", "t"])
            .status()
            .unwrap();
        std::fs::write(root.join("a.txt"), b"base").unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["add", "."])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["commit", "-qm", "base"])
            .status()
            .unwrap();
        // Create bare remote.
        std::process::Command::new("git")
            .arg("init")
            .arg("--bare")
            .arg("-q")
            .arg(remote)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["remote", "add", "origin", remote.to_str().unwrap()])
            .status()
            .unwrap();
    }

    #[test]
    fn push_succeeds() {
        let dir = tempdir().unwrap();
        let remote = tempdir().unwrap();
        init_repo_with_remote(dir.path(), remote.path());

        // Make a new commit.
        std::fs::write(dir.path().join("b.txt"), b"new").unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["add", "."])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["commit", "-qm", "new"])
            .status()
            .unwrap();

        let opts = PushOptions {
            remote: "origin".to_string(),
            refspec: "main".to_string(),
            request_id: format!("push-{}", uuid::Uuid::new_v4()),
            force_with_lease: false,
        };
        let result = push(dir.path(), &opts, None).unwrap();
        assert_eq!(result["pushed"], json!(true));
    }

    #[test]
    fn push_idempotent_replay() {
        let dir = tempdir().unwrap();
        let remote = tempdir().unwrap();
        init_repo_with_remote(dir.path(), remote.path());

        std::fs::write(dir.path().join("b.txt"), b"new").unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["add", "."])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["commit", "-qm", "new"])
            .status()
            .unwrap();

        let opts = PushOptions {
            remote: "origin".to_string(),
            refspec: "main".to_string(),
            request_id: format!("replay-{}", uuid::Uuid::new_v4()),
            force_with_lease: false,
        };
        let r1 = push(dir.path(), &opts, None).unwrap();
        let r2 = push(dir.path(), &opts, None).unwrap();
        assert_eq!(r1["source_oid"], r2["source_oid"]);
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn split_refspec_handles_both_forms() {
        assert_eq!(split_refspec("main"), ("main".into(), "main".into()));
        assert_eq!(split_refspec("src:dst"), ("src".into(), "dst".into()));
        assert_eq!(split_refspec("+src:dst"), ("src".into(), "dst".into()));
    }

    #[test]
    fn validate_refspec_accepts_src_colon_dst() {
        // `validate_ref` alone rejects a colon, which used to make every
        // `src:dst` push fail with "invalid git ref".
        assert!(validate_refspec("refs/heads/main:refs/heads/main").is_ok());
        assert!(validate_refspec("main").is_ok());
        assert!(validate_refspec("--upload-pack=evil").is_err());
    }

    /// A rewritten history must be pushable even though the remote-tracking
    /// ref is gone — this is exactly the state `git filter-repo` leaves behind,
    /// and bare `--force-with-lease` fails it with "stale info".
    #[test]
    fn force_with_lease_pushes_rewritten_history_without_tracking_ref() {
        let dir = tempdir().unwrap();
        let remote = tempdir().unwrap();
        init_repo_with_remote(dir.path(), remote.path());

        let branch = git(dir.path(), &["rev-parse", "--abbrev-ref", "HEAD"]);
        let opts_plain = PushOptions {
            remote: "origin".to_string(),
            refspec: branch.clone(),
            request_id: format!("base-{}", uuid::Uuid::new_v4()),
            force_with_lease: false,
        };
        push(dir.path(), &opts_plain, None).unwrap();

        // Rewrite history, then destroy the remote-tracking refs the way
        // git-filter-repo does.
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["commit", "-q", "--amend", "-m", "rewritten"])
            .status()
            .unwrap();
        for r in git(
            dir.path(),
            &["for-each-ref", "--format=%(refname)", "refs/remotes"],
        )
        .lines()
        {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["update-ref", "-d", r])
                .status()
                .unwrap();
        }
        assert_eq!(
            git(dir.path(), &["for-each-ref", "refs/remotes"]),
            "",
            "precondition: no remote-tracking refs"
        );

        let opts = PushOptions {
            remote: "origin".to_string(),
            refspec: branch.clone(),
            request_id: format!("rw-{}", uuid::Uuid::new_v4()),
            force_with_lease: true,
        };
        let result = push(dir.path(), &opts, None).unwrap();
        assert_eq!(result["pushed"], json!(true));

        let local = git(dir.path(), &["rev-parse", &branch]);
        let pushed = git(remote.path(), &["rev-parse", &branch]);
        assert_eq!(local, pushed, "remote must hold the rewritten commit");
        assert_eq!(
            result["source_oid"],
            json!(local),
            "source_oid must be the pushed ref's OID"
        );
    }

    /// `source_oid` used to report HEAD, so pushing any branch other than the
    /// checked-out one described the wrong commit.
    #[test]
    fn source_oid_tracks_the_pushed_ref_not_head() {
        let dir = tempdir().unwrap();
        let remote = tempdir().unwrap();
        init_repo_with_remote(dir.path(), remote.path());

        let head_branch = git(dir.path(), &["rev-parse", "--abbrev-ref", "HEAD"]);
        // A side branch, then move HEAD forward so the two differ.
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["branch", "side"])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["commit", "-q", "--allow-empty", "-m", "moves HEAD only"])
            .status()
            .unwrap();

        let side_oid = git(dir.path(), &["rev-parse", "side"]);
        let head_oid = git(dir.path(), &["rev-parse", &head_branch]);
        assert_ne!(side_oid, head_oid, "precondition: HEAD moved past side");

        let opts = PushOptions {
            remote: "origin".to_string(),
            refspec: "side".to_string(),
            request_id: format!("side-{}", uuid::Uuid::new_v4()),
            force_with_lease: false,
        };
        let result = push(dir.path(), &opts, None).unwrap();
        assert_eq!(result["source_oid"], json!(side_oid));
        assert_eq!(git(remote.path(), &["rev-parse", "side"]), side_oid);
    }

    #[test]
    fn resume_push_should_replay_a_terminal_record_result() {
        let dir = tempdir().unwrap();
        let remote = tempdir().unwrap();
        let state = tempdir().unwrap();
        init_repo_with_remote(dir.path(), remote.path());
        let opts = PushOptions {
            remote: "origin".to_string(),
            refspec: "main".to_string(),
            request_id: "terminal-replay".to_string(),
            force_with_lease: false,
        };
        let journal = OperationJournal::with_state_root(state.path().to_path_buf());
        let repo_key = repo_identity(dir.path());
        journal
            .begin(
                &opts.request_id,
                JournalOperation::Push,
                &repo_key,
                &push_input_hash(&opts),
            )
            .unwrap();
        let stored = json!({"pushed": true, "source_oid": "abc"});
        journal
            .complete(&opts.request_id, &repo_key, stored.clone())
            .unwrap();
        let replay = push_with_state(dir.path(), &opts, None, state.path());
        assert_eq!(replay, Ok(stored));
    }
}
