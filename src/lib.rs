// SPDX-License-Identifier: Apache-2.0

//! `owo-osrsd`: Old School RuneScape (RuneLite) control daemon, `--bridge-stdio` signed IPC
//! helper, safe direct-JRE PGID launcher, and zero-TCC `DrawManager` screenshot orchestration
//! over `owod.sock`.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod bridge_stdio;
pub mod capture;
pub mod daemon;
pub mod error;
pub mod launcher;
pub mod service;
pub mod state;
