// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! One-shot loopback server for the classifier transport tests.

mod request;

use request::read_request;
use std::io::{self, Read, Write};
use std::time::Duration;

/// Keep the original one-shot server limit for these small transport requests.
const REQUEST_CAP: u64 = 1024;

pub(crate) fn http_once(
    status: &str,
    reply: String,
) -> (String, std::thread::JoinHandle<io::Result<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let status = status.to_string();
    let server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(e) => return Err(e),
            };
            drop(listener);
            // macOS hands the accepted socket the listener's O_NONBLOCK (Linux
            // does not): without this the read below can fail with WouldBlock.
            stream.set_nonblocking(false)?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let request = read_request(&stream, REQUEST_CAP)?;
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )?;
            return Ok(request);
        }
        Err(io::Error::other("no HTTP request arrived within 5 seconds"))
    });
    (base, server)
}

#[test]
fn server_should_capture_the_endpoint_and_authorization_across_tcp_reads() {
    // Split at every byte, including inside the UTF-8 body, without timing a socket.
    for request in [
        "POST /v1/systemone HTTP/1.1\r\nAuthorization: Bearer test\r\ncontent-length: 4\r\n\r\n\"é\"",
        "GET /api/v4/secrets/KEY HTTP/1.1\r\nAuthorization: Bearer test\r\n\r\n",
    ] {
        for split in 1..request.len() {
            let (first, rest) = request.as_bytes().split_at(split);
            assert_eq!(
                read_request(first.chain(rest), REQUEST_CAP).unwrap(),
                request,
                "split at {split}"
            );
        }
    }
}

#[test]
fn server_should_explain_which_part_of_the_request_was_cut_short() {
    let headers = read_request(&b"POST "[..], REQUEST_CAP).unwrap_err();
    assert_eq!(headers.to_string(), "incomplete HTTP request headers");
    let body = read_request(
        &b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\n{"[..],
        REQUEST_CAP,
    )
    .unwrap_err();
    assert_eq!(body.to_string(), "incomplete HTTP request body");
}

#[test]
fn server_should_stop_at_content_length_and_reject_a_request_over_the_cap() {
    let request = "POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
    let cap = request.len() as u64;
    let input = format!("{request}trailing bytes");
    assert_eq!(
        read_request(input.as_bytes(), REQUEST_CAP).unwrap(),
        request
    );
    assert_eq!(read_request(request.as_bytes(), cap).unwrap(), request);
    assert!(read_request(request.as_bytes(), cap - 1).is_err());
}
