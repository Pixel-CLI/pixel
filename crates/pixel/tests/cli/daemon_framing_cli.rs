// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Exercise both ends of the daemon protocol across real Unix streams.

use crate::support::{Scratch, accept_within, git, pixel_command};
use pixel_daemon::api::{PROTOCOL_VERSION, Response};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const PATTERN: &str = "café 💡";
const TIMEOUT: Duration = Duration::from_secs(5);

struct Fixture {
    repo: Scratch,
    runtime: tempfile::TempDir,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let repo = Scratch::for_test("pixel-framing", tag);
        git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("sample.txt"), format!("{PATTERN}\n")).unwrap();
        git(&repo, &["add", "sample.txt"]);
        git(&repo, &["commit", "-qm", "seed"]);
        // Keep the socket path short even with a long macOS TMPDIR.
        let runtime = tempfile::tempdir_in("/tmp").unwrap();
        let fixture = Self { repo, runtime };
        let build = fixture.pixel().args(["build-index", "."]).output().unwrap();
        assert!(build.status.success(), "{build:?}");
        fixture
    }

    fn pixel(&self) -> Command {
        let mut cmd = pixel_command();
        cmd.current_dir(&self.repo)
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("XDG_CACHE_HOME", self.runtime.path())
            .env("PIXEL_METRICS", "0");
        cmd
    }

    fn socket(&self) -> PathBuf {
        self.runtime
            .path()
            .join(pixel_daemon::socket_path(&self.repo).file_name().unwrap())
    }
}

fn bounded(stream: UnixStream) -> UnixStream {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    stream
}

fn read_frame(reader: &mut impl BufRead) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.ends_with('\n'), "missing frame delimiter in {line:?}");
    serde_json::from_str(&line).unwrap()
}

/// Align the middle of the four-byte bulb with a reader boundary. Legal
/// JSON whitespace forces multiple reads even when the kernel coalesces
/// both writes. Leave room below the daemon's 64 KiB request limit.
fn write_prefix<'a>(stream: &mut UnixStream, line: &'a str) -> &'a [u8] {
    const BOUNDARY: usize = 32 * 1024;
    let cut = line.find('💡').unwrap() + 2;
    let (prefix, tail) = line.as_bytes().split_at(cut);
    let mut bytes = vec![b' '; BOUNDARY - cut];
    bytes.extend_from_slice(prefix);
    stream.write_all(&bytes).unwrap();
    tail
}

/// Reap the foreground process even if a framing assertion panics.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn daemon_reassembles_utf8_search_and_preserves_the_next_request() {
    let fixture = Fixture::new("request");
    let mut daemon = Daemon(
        fixture
            .pixel()
            .args(["daemon", "start"])
            .arg(&*fixture.repo)
            .arg("--foreground")
            .spawn()
            .unwrap(),
    );
    let socket = fixture.socket();
    let start = Instant::now();
    let mut stream = loop {
        if let Ok(stream) = UnixStream::connect(&socket) {
            break bounded(stream);
        }
        assert_eq!(
            daemon.0.try_wait().unwrap(),
            None,
            "daemon exited during startup"
        );
        assert!(start.elapsed() < TIMEOUT, "daemon did not bind {socket:?}");
        std::thread::sleep(Duration::from_millis(10));
    };

    let search = json!({"op":"search", "pattern":PATTERN, "json":true, "limit":1});
    let frames = format!("{search}\n{{\"op\":\"ping\"}}\n");
    let tail = write_prefix(&mut stream, &frames);
    stream.write_all(tail).unwrap();

    let mut reader = BufReader::new(stream);
    let reply = read_frame(&mut reader);
    assert_eq!(reply["op"], "search", "{reply}");
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(
        reply["result"]["matches"],
        json!([{"path":"sample.txt","line":1,"text":PATTERN}])
    );
    let pong = read_frame(&mut reader);
    assert_eq!(pong["op"], "ping");
    assert_eq!(pong["result"]["pong"], true);
}

fn serve_search(listener: &UnixListener, complete: bool) {
    // The CLI probes the protocol on a separate connection.
    let mut probe = bounded(accept_within(listener, TIMEOUT));
    assert_eq!(read_frame(&mut BufReader::new(&probe))["op"], "ping");
    let pong = Response::success(
        "ping",
        json!({"pong":true, "protocol_version":PROTOCOL_VERSION}),
    );
    writeln!(probe, "{}", serde_json::to_string(&pong).unwrap()).unwrap();
    drop(probe);

    let mut stream = bounded(accept_within(listener, TIMEOUT));
    let request = read_frame(&mut BufReader::new(&stream));
    assert_eq!(request["op"], "search");
    assert_eq!(request["pattern"], PATTERN);
    let reply = Response::success(
        "search",
        json!({
            "matches":[{"path":"via-daemon.txt","line":42,"text":PATTERN}],
            "match_count":1,"truncated":false
        }),
    );
    let line = format!("{}\n", serde_json::to_string(&reply).unwrap());
    let tail = write_prefix(&mut stream, &line);
    if complete {
        stream.write_all(tail).unwrap();
    }
}

fn cli_matches(tag: &str, complete: bool) -> Vec<Value> {
    let fixture = Fixture::new(tag);
    let listener = UnixListener::bind(fixture.socket()).unwrap();
    let peer = std::thread::spawn(move || serve_search(&listener, complete));
    let out = fixture
        .pixel()
        .args(["search-content", "--json", PATTERN, "."])
        .output()
        .unwrap();
    peer.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    // search-content emits one line per match followed by metadata.
    out.stdout
        .as_slice()
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .filter(|row| row.get("path").is_some())
        .collect()
}

#[test]
fn cli_uses_the_fragmented_reply_instead_of_silently_searching_locally() {
    assert_eq!(
        cli_matches("reply", true),
        [json!({"path":"via-daemon.txt","line":42,"text":PATTERN})]
    );
}

#[test]
fn cli_falls_back_to_the_local_file_when_eof_splits_a_character() {
    assert_eq!(
        cli_matches("truncated", false),
        [json!({"path":"sample.txt","line":1,"text":PATTERN})]
    );
}
