// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

#![cfg_attr(
    test,
    expect(clippy::disallowed_methods, reason = "fixtures run real subprocesses")
)]

//! pixel-daemon — transport-agnostic service (`api`) and the Unix-socket
//! NDJSON daemon with fs watching (`daemon`).

pub mod api;
pub mod cycles;
pub mod daemon;
pub mod evaluate;
pub mod evidence;
mod meaning;
mod plane;
pub mod recall_service;
pub mod relevance;
pub mod wire;

pub use api::{Request, Response, ServeError, Service};
pub use daemon::{pid_path, run, socket_path};
pub use recall_service::RecallService;
