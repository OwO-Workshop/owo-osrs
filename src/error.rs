// SPDX-License-Identifier: Apache-2.0

//! Typed error hierarchy for `owo-osrsd` service actions and the `owod` daemon transport.

use std::io;

use owo_ctl::error::{CtlError, ErrorCode};
use owo_ctl::is_security_error;
use thiserror::Error;

/// Domain error returned by `OsrsService` actions, mapped at compile time to canonical
/// `owo_ctl::ErrorCode` wire variants.
#[derive(Debug, Error)]
pub enum OsrsError {
    #[error("invalid parameters: {0}")]
    InvalidParams(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("method not found: {0}")]
    MethodNotFound(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("timed out: {0}")]
    Timeout(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl OsrsError {
    /// Returns the canonical `owo-ctl` v2 wire [`ErrorCode`].
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidParams(_) => ErrorCode::InvalidParams,
            Self::NotFound(_) | Self::Unavailable(_) => ErrorCode::Unavailable,
            Self::MethodNotFound(_) => ErrorCode::MethodNotFound,
            Self::Timeout(_) => ErrorCode::Timeout,
            Self::PermissionDenied(_) => ErrorCode::Forbidden,
            Self::Internal(_) => ErrorCode::InternalError,
        }
    }
}

/// Errors returned by the `owod` daemon transport, handshake, and `--bridge-stdio` relay.
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("owo-ctl error: {0}")]
    Ctl(CtlError),
    #[error("security halted (will not retry): {0}")]
    SecurityHalted(CtlError),
    #[error("protocol error: {0}")]
    Protocol(String),
}

impl DaemonError {
    /// Returns `true` when this error is a terminal host-security violation (`SecurityHalted`).
    #[must_use]
    pub const fn is_security_halted(&self) -> bool {
        matches!(self, Self::SecurityHalted(_))
    }
}

impl From<CtlError> for DaemonError {
    fn from(err: CtlError) -> Self {
        if is_security_error(&err) {
            Self::SecurityHalted(err)
        } else {
            Self::Ctl(err)
        }
    }
}
