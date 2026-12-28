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

#[test]
fn rust_callback_callers_follow_the_supplied_parameter_without_renaming_it() {
    const SOURCE: &str = "fn fetch() {}
fn other() {}
fn leaf(fetch: &dyn Fn()) {
    fetch();
    let fetch = || {};
    fetch();
}
fn pass(unused: fn(), cb: &dyn Fn()) { leaf(cb); }
fn run() {
    pass(other, &fetch);
    pass(other, &fetch);
    fetch();
}
fn alternate() {
    let fetch = || {};
    pass(other, &fetch);
}
fn reassign(mut fetch: fn()) { fetch = || {}; fetch(); }
fn unused() { reassign(other); }
fn hop(fetch: fn()) { pass(other, &fetch); }
fn deep() { hop(other); }
";
    let dir = Scratch::for_test("graph-via", "rust");
    std::fs::create_dir(dir.join("src")).unwrap();
    let file = dir.join("src/lib.rs");
    std::fs::write(&file, SOURCE).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    std::fs::write(dir.join(".gitignore"), ".pixel/\n").unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "baseline"]);
    let get = |args: &[&str]| {
        let out = pixel_command()
            .current_dir(&*dir)
            .env("PIXEL_GRAPH_SOURCE_RUST", "mvp")
            .env("PIXEL_DAEMON_AUTO_START", "0")
            .args(args)
            .args(["--metrics", "off", "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let query = ["who-calls", "src/lib.rs#fetch#function"];
    let result = get(&query);
    assert_eq!(result["total_edges"], 2, "{result}");
    let hit = &result["edges"][0];
    assert_eq!(hit["site_line"], 4);
    assert_eq!(hit["symbol"]["uid"], "src/lib.rs#leaf#function");
    assert_eq!(hit["via"], "pass(cb) -> leaf(fetch)");
    assert_eq!(hit["tier"], "probable");
    assert_eq!(result["edges"][1]["site_line"], 12);
    assert_eq!(result["edges"][1]["tier"], "exact");
    // The unused slot, reassigned parameter and third hop are not evidence.
    assert_eq!(get(&["who-calls", "other"])["total_edges"], 0);
    assert_eq!(
        get(&["who-calls", "leaf", "--role", "callees"])["total_edges"],
        0
    );
    let rename = get(&["rename", "fetch", "read", "--uid", query[1], "--dry-run"]);
    let lines: Vec<_> = rename["edits"][0]["edits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edit| edit["line"].as_u64().unwrap())
        .collect();
    assert_eq!(lines, [1, 10, 11, 12]);
    std::fs::write(
        &file,
        SOURCE.replace(
            "pass(other, &fetch);\n    pass(other, &fetch);",
            "pass(other, &other);",
        ),
    )
    .unwrap();
    let changed = get(&query);
    assert_eq!(changed["total_edges"], 1, "{changed}");
    assert_eq!(changed["edges"][0]["tier"], "exact");
    assert_eq!(
        get(&["who-calls", "other"])["edges"][0]["via"],
        "pass(cb) -> leaf(fetch)"
    );

    std::fs::write(
        &file,
        SOURCE.replace("leaf(cb);", "let cb = || {}; leaf(&cb);"),
    )
    .unwrap();
    assert_eq!(get(&query)["total_edges"], 1);
    // MVP retains unresolved names with a symbol in the graph.
    std::fs::write(
        &file,
        format!("{}fn cb() {{}}\n", SOURCE.replace("leaf(cb);", "cb();")),
    )
    .unwrap();
    assert_eq!(get(&query)["edges"][0]["via"], "pass(cb)");
}

#[test]
fn view_delegation_survives_an_unpaired_generated_method_without_widening_rename() {
    // Anonymous block forwarding can leave the older parser with a
    // top-level function and no generated delegate. The Ruby index still
    // sees the exact call to the presenter's own generated method.
    const PRESENTER: &str = r#"class Messages::Presenter
  attr_reader :context
  delegate :link_to, :preview_tag, to: :context
  def render
    preview_tag("thumb")
    preview_tag("full")
  end
  def html(x, y, &)
    tag.div class: "t", &
  end
  def links(&)
    link_to image, data: { x: 1 }, &
  end
end
"#;
    const TARGET: &str = "app/helpers/images_helper.rb#ImagesHelper#preview_tag#method";
    let dir = Scratch::for_test("graph-via", "delegate");
    let helpers = dir.join("app/helpers");
    std::fs::create_dir_all(helpers.join("messages")).unwrap();
    let file = helpers.join("messages/presenter.rb");
    std::fs::write(&file, PRESENTER).unwrap();
    std::fs::write(
        helpers.join("images_helper.rb"),
        "module ImagesHelper\n  def preview_tag(image)\n    image_tag(image)\n  end\nend\n",
    )
    .unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "app"]);
    git(&dir, &["commit", "-qm", "presenter"]);
    let get = |args: &[&str]| {
        let out = pixel_command()
            .current_dir(&*dir)
            .env("PIXEL_GRAPH_SOURCE_RUBY", "hybrid")
            .env("PIXEL_DAEMON_AUTO_START", "0")
            .args(args)
            .args(["--metrics", "off", "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let callers = || get(&["who-calls", TARGET]);
    let hits = callers();
    assert_eq!(hits["total_edges"], 2, "{hits}");
    for (i, line) in [5, 6].into_iter().enumerate() {
        let hit = &hits["edges"][i];
        assert_eq!(hit["site_line"], line);
        assert_eq!(
            hit["symbol"]["uid"],
            "app/helpers/messages/presenter.rb#render#function"
        );
        assert_eq!(hit["tier"], "probable");
        assert_eq!(hit["via"], "Messages::Presenter#preview_tag → context");
    }
    let preview = get(&[
        "rename",
        "preview_tag",
        "new_tag",
        "--uid",
        TARGET,
        "--dry-run",
    ]);
    assert_eq!(preview["edit_count"], 1, "{preview}");
    assert_eq!(preview["edits"][0]["path"], "app/helpers/images_helper.rb");

    // Rebuild incrementally with the same spelling and a different receiver.
    std::fs::write(&file, PRESENTER.replace("to: :context", "to: :record")).unwrap();
    assert_eq!(callers()["total_edges"], 0);
    // Two co-located calls could bind to different objects. The Ruby
    // index has no byte offset to distinguish them.
    std::fs::write(
        &file,
        PRESENTER.replace("preview_tag(\"thumb\")", "preview_tag(1); preview_tag(2)"),
    )
    .unwrap();
    let ambiguous = callers();
    // The merge leaves both older guesses in place on that line.
    assert_eq!(ambiguous["total_edges"], 3, "{ambiguous}");
    for hit in &ambiguous["edges"].as_array().unwrap()[..2] {
        assert_eq!(hit["site_line"], 5);
        assert!(hit.get("via").is_none());
    }
    assert_eq!(ambiguous["edges"][2], hits["edges"][1]);
    std::fs::write(&file, PRESENTER).unwrap();
    assert_eq!(callers()["edges"], hits["edges"]);
}
