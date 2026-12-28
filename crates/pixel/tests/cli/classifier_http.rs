// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Loopback classifiers count decisions, never reachability probes or abandoned requests.

use std::io::{Read, Write};

#[path = "../../src/test_http/request.rs"]
mod request;

/// CLI requests include prompt text and label criteria. Allow up to 1 MiB per fixture request.
const REQUEST_CAP: u64 = 1_048_576;
const ALIVE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Only return a body once the client has sent the entire classification request.
pub(super) fn decision_body(input: impl Read, mut output: impl Write) -> Option<String> {
    // The warm probe closes immediately. A timed-out client can also leave a partial POST.
    let request = request::read_request(input, REQUEST_CAP).ok()?;
    if request.starts_with("GET ") {
        // A liveness probe can disconnect before the reply.
        let _ = output.write_all(ALIVE);
        return None;
    }
    let (head, body) = request.split_once("\r\n\r\n")?;
    assert!(head.starts_with("POST /v1/systemone HTTP/1.1"), "{head}");
    (!body.is_empty()).then(|| body.to_owned())
}

#[test]
fn only_a_complete_post_should_trigger_a_decision_or_a_simulated_delay() {
    let request = "POST /v1/systemone HTTP/1.1\r\nContent-Length: 4\r\n\r\n\"é\"";
    for split in 1..request.len() {
        let (first, rest) = request.as_bytes().split_at(split);
        let mut reply = Vec::new();
        assert_eq!(decision_body(first, &mut reply), None, "EOF at {split}");
        assert_eq!(
            decision_body(first.chain(rest), &mut reply).as_deref(),
            Some("\"é\""),
            "split at {split}"
        );
        assert!(reply.is_empty(), "only a GET gets a probe response");
    }
}

#[test]
fn a_timeout_mid_body_should_not_count_as_a_decision() {
    struct Timeout;
    impl Read for Timeout {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::TimedOut.into())
        }
    }

    let partial = b"POST /v1/systemone HTTP/1.1\r\nContent-Length: 2\r\n\r\n{";
    let mut reply = Vec::new();
    assert_eq!(
        decision_body(partial.as_slice().chain(Timeout), &mut reply),
        None
    );
    assert!(reply.is_empty());
}

#[test]
fn probes_should_only_get_a_response_after_the_last_header() {
    let get = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    for split in 0..get.len() {
        let (first, rest) = get.split_at(split);
        let mut reply = Vec::new();
        assert_eq!(decision_body(first, &mut reply), None);
        assert!(reply.is_empty(), "answered a probe cut at {split}");
        assert_eq!(decision_body(first.chain(rest), &mut reply), None);
        assert_eq!(
            reply,
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
}
