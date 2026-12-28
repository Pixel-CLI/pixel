// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! A wrapper called by two jobs must not turn each job's tests into the
//! other's callers. The actual call site names the wrapper for rename.

use crate::support::{Scratch, git, pixel_command};
use serde_json::Value;

#[test]
fn a_forwarded_caller_is_searchable_but_is_not_a_rename_site() {
    const WRAPPER: &str = "module Tracking
  module Wrapper
    def perform
      around { super }
    end
  end
  def self.included(base)
    base.prepend(Wrapper)
  end
end
";
    let dir = Scratch::for_test("graph-via", "ruby");
    let file = dir.join("tracking.rb");
    std::fs::write(&file, WRAPPER).unwrap();
    std::fs::write(
        dir.join("jobs.rb"),
        "class Report
  include Tracking
  def perform; end
end
class Upload
  include Tracking
  def perform; end
end
",
    )
    .unwrap();
    std::fs::write(
        dir.join("run.rb"),
        "def report
  Report.new.perform
end
def upload
  Upload.new.perform
end
",
    )
    .unwrap();
    std::fs::write(dir.join(".gitignore"), ".pixel/\n").unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "baseline"]);
    let run = |args: &[&str]| {
        let out = pixel_command()
            .current_dir(&*dir)
            .env("PIXEL_GRAPH_SOURCE_RUBY", "hybrid")
            .args(args)
            .env("PIXEL_DAEMON_AUTO_START", "0")
            .args(["--metrics", "off"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let get = |args: &[&str]| serde_json::from_str::<Value>(&run(args)).unwrap();
    let report = ["who-calls", "jobs.rb#Report#perform#method", "--json"];
    let direct = get(&[
        "who-calls",
        "tracking.rb#Tracking::Wrapper#perform#method",
        "--json",
    ]);
    assert_eq!(direct["total_edges"], 2, "{direct}");
    for edge in direct["edges"].as_array().unwrap() {
        assert_eq!(edge["tier"], "exact");
        assert!(edge.get("via").is_none());
    }
    let outgoing = get(&[
        "who-calls",
        "run.rb#report#function",
        "--role",
        "callees",
        "--json",
    ]);
    assert_eq!(outgoing["total_edges"], 1);
    assert_eq!(
        outgoing["edges"][0]["symbol"]["uid"],
        "tracking.rb#Tracking::Wrapper#perform#method"
    );
    assert!(outgoing["edges"][0].get("via").is_none());
    let got = get(&report);
    assert_eq!(got["total_edges"], 1, "{got}");
    let hit = &got["edges"][0];
    assert_eq!(hit["tier"], "probable");
    assert_eq!(hit["via"], "Tracking::Wrapper#perform");
    assert_eq!(hit["site_line"], 2);
    assert_eq!(hit["symbol"]["path"], "run.rb");
    assert!(run(&report[..2]).contains("via Tracking::Wrapper#perform"));
    let preview = get(&[
        "rename",
        "perform",
        "send_report",
        "--uid",
        report[1],
        "--dry-run",
        "--json",
    ]);
    assert_eq!(preview["edit_count"], 1, "{preview}");
    assert_eq!(preview["edits"][0]["path"], "jobs.rb");
    std::fs::write(&file, WRAPPER.replace("around { super }", "puts 'super'")).unwrap();
    assert_eq!(get(&report)["total_edges"], 0);
    std::fs::write(file, WRAPPER.replace("around { super }", "super()")).unwrap();
    assert_eq!(get(&report)["edges"][0]["via"], "Tracking::Wrapper#perform");
}
