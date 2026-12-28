// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Read one fixture request without waiting for the client to close the connection.

use std::io::{self, BufRead, BufReader, Read};

/// These clients send a GET or a JSON POST with a byte-counted Content-Length.
pub(crate) fn read_request(stream: impl Read, max_bytes: u64) -> io::Result<String> {
    let mut reader = BufReader::new(stream.take(max_bytes));
    let mut request = String::new();
    let mut length = 0;
    loop {
        let start = request.len();
        if reader.read_line(&mut request)? == 0 {
            return Err(io::Error::other("incomplete HTTP request headers"));
        }
        let line = &request[start..];
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<u64>().map_err(io::Error::other)?;
        }
    }
    if reader.take(length).read_to_string(&mut request)? as u64 != length {
        return Err(io::Error::other("incomplete HTTP request body"));
    }
    Ok(request)
}
