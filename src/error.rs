// SPDX-License-Identifier: Apache-2.0

//! Typed error hierarchy for `owo-osrsd` service actions and the `owod` daemon transport.

use std::io;

use owo_ctl::error::CtlError;
use owo_ctl::is_security_error;
use thiserror::Error;

/// Domain error returned by `OsrsService` actions, mapped to canonical `SCREAMING_SNAKE_CASE`
/// `owo-ctl` error codes.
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
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("timed out: {0}")]
    Timeout(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl OsrsError {
    /// Returns the canonical `SCREAMING_SNAKE_CASE` wire error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidParams(_) => "INVALID_PARAMS",
            Self::NotFound(_) => "NOT_FOUND",
            Self::MethodNotFound(_) => "METHOD_NOT_FOUND",
            Self::Unavailable(_) => "UNAVAILABLE",
            Self::Conflict(_) => "CONFLICT",
            Self::Timeout(_) => "TIMEOUT",
            Self::PermissionDenied(_) => "PERMISSION_DENIED",
            Self::Internal(_) => "INTERNAL_ERROR",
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
