// SPDX-License-Identifier: Apache-2.0

//! Outbound-only `AF_UNIX` `owod` v2 daemon session (`u32 BE` length-prefixed JSON):
//! verified `owo-ctl` transport connect (`0700`/`0600` modes, symlink refusal, `SO_NOSIGPIPE`,
//! `getpeereid`/`LOCAL_PEERTOKEN`/Team-ID peer auth, cold-`launchd` post-`hello` re-verification,
//! terminal `SecurityHalted`) -> `hello` -> `service.register` -> `config.get` -> `state.publish`
//! -> concurrent `service.call` + reactive `events.emit` / `state.publish` loop.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::error::{CtlError, ErrorObject};
use owo_ctl::peer::{PeerAuthPolicy, VerifiedPeer};
use owo_ctl::stream::{StreamFdKind, StreamTransport};
use owo_ctl::{
    MAX_INFLIGHT_REQUESTS, StreamOpenNotify, is_conflict_error,
    is_launchd_socket_activation_peer,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use tokio::net::UnixStream;
use tokio::sync::{Semaphore, mpsc, watch};

use crate::error::DaemonError;
use crate::service::{OsrsService, OutgoingEvent, osrs_ability_manifest};
use crate::state::{OSRS_SERVICE_ID, OSRS_SESSION_STATE_KEY, OsrsSessionState};

/// `owo-ctl` v2 protocol identifier.
pub const OWO_CTL_PROTOCOL: &str = owo_ctl::PROTOCOL_NAME;

/// `owo-ctl` v2 wire protocol version.
pub const OWO_CTL_VERSION: &str = owo_ctl::PROTOCOL_VERSION_STR;

/// Maximum control-plane frame payload size (`256 KiB`).
pub const MAX_FRAME_BYTES: usize = owo_ctl::MAX_FRAME_BYTES;

/// Maximum JSON nesting depth enforced before invoking `serde_json` (`64`).
pub const MAX_JSON_DEPTH: usize = owo_ctl::MAX_JSON_DEPTH;

const OWO_CTL_CAPABILITIES: [&str; 3] = ["commands", "events.emit", "state.publish"];
const MAX_ERROR_MESSAGE_BYTES: usize = 1_024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_FD_RECV_TIMEOUT: Duration = Duration::from_secs(2);
const OUTBOUND_QUEUE_CAP: usize = 64;

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);
static SHUTDOWN_PIPE_WR_FD: AtomicI32 = AtomicI32::new(-1);
static SHUTDOWN_SIGNALLED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_PIPE: OnceLock<(
    std::os::unix::net::UnixStream,
    std::os::unix::net::UnixStream,
)> = OnceLock::new();

/// Exponential-backoff configuration for `owod` socket reconnection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectConfig {
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(10),
        }
    }
}

fn next_backoff(current: Duration, max_backoff: Duration) -> Duration {
    let floor = if current.is_zero() {
        Duration::from_millis(1)
    } else {
        current
    };
    let cap = max_backoff.max(floor);
    floor.saturating_mul(2).min(cap)
}

/// Resolves the `owod.sock` path via `owo_ctl::transport` (fail-closed, zero `/tmp` fallback).
pub fn resolve_socket_path(cli_socket: Option<&Path>) -> Result<PathBuf, DaemonError> {
    if let Some(p) = cli_socket {
        owo_ctl::transport::validate_socket_path(p)?;
        return Ok(p.to_path_buf());
    }
    Ok(owo_ctl::transport::resolve_socket_path()?)
}

/// Resolves the build-appropriate [`PeerAuthPolicy`] via `owo_ctl::resolve_current_build_peer_auth`.
pub fn default_peer_auth_policy() -> Result<PeerAuthPolicy, DaemonError> {
    Ok(owo_ctl::resolve_current_build_peer_auth()?.peer_policy)
}

pub(crate) async fn default_peer_auth_policy_async() -> Result<PeerAuthPolicy, DaemonError> {
    tokio::task::spawn_blocking(default_peer_auth_policy)
        .await
        .map_err(|err| DaemonError::Protocol(format!("peer-auth policy task join error: {err}")))?
}

fn build_hello_params(pid: u32, version: &str, instance_id: &str) -> Value {
    json!({
        "protocol": OWO_CTL_PROTOCOL,
        "protocol_version": OWO_CTL_VERSION,
        "min_protocol_version": OWO_CTL_VERSION,
        "max_frame_bytes": MAX_FRAME_BYTES,
        "role": "product",
        "client": {
            "service_id": OSRS_SERVICE_ID,
            "version": version,
            "pid": pid,
            "instance_id": instance_id,
        },
        "features": [],
        "capabilities": OWO_CTL_CAPABILITIES,
    })
}

fn build_register_params(pid: u32, version: &str) -> Value {
    json!({
        "service_id": OSRS_SERVICE_ID,
        "version": version,
        "pid": pid,
        "capabilities": OWO_CTL_CAPABILITIES,
        "abilities": osrs_ability_manifest(),
    })
}

fn build_state_publish_notify(payload: &Map<String, Value>) -> Value {
    json!({
        "type": "notify",
        "method": "state.publish",
        "params": {
            "service_id": OSRS_SERVICE_ID,
            "key": OSRS_SESSION_STATE_KEY,
            "payload": payload,
        },
    })
}

fn build_event_emit_notify(evt: &OutgoingEvent) -> Value {
    json!({
        "type": "notify",
        "method": "events.emit",
        "params": {
            "topic": evt.topic,
            "source_service": OSRS_SERVICE_ID,
            "payload": evt.payload,
        },
    })
}

fn generate_instance_id(pid: u32) -> String {
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{OSRS_SERVICE_ID}-{pid}-{ts_ms:x}-{seq}")
}

fn truncate_error_message(msg: &str) -> &str {
    if msg.is_empty() {
        return "error";
    }
    if msg.len() <= MAX_ERROR_MESSAGE_BYTES {
        return msg;
    }
    let mut end = MAX_ERROR_MESSAGE_BYTES;
    while end > 0 && !msg.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 { "error" } else { &msg[..end] }
}

fn decode_json_frame_payload(buf: &[u8]) -> Result<Value, DaemonError> {
    if buf.is_empty() {
        return Err(CtlError::InvalidFrame("zero-length payload is forbidden".into()).into());
    }
    if matches!(buf.last(), Some(b'\n' | b'\r')) {
        return Err(
            CtlError::InvalidFrame("trailing CR/LF is forbidden on wire frames".into()).into(),
        );
    }
    let text = std::str::from_utf8(buf)
        .map_err(|err| CtlError::InvalidUtf8(format!("invalid UTF-8 payload: {err}")))?;
    owo_ctl::codec::check_json_depth(buf, MAX_JSON_DEPTH)?;
    Ok(serde_json::from_str(text)?)
}

/// Writes a single `u32 BE` length-prefixed JSON frame validated via `owo_ctl::codec`.
pub async fn write_json_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &Value,
) -> Result<(), DaemonError> {
    let bytes = serde_json::to_vec(value)?;
    let len = u32::try_from(bytes.len()).map_err(|_| CtlError::FrameTooLarge {
        len: bytes.len(),
        max: MAX_FRAME_BYTES,
    })?;
    let _ = owo_ctl::codec::validate_frame_len(len, MAX_FRAME_BYTES)?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single `u32 BE` length-prefixed JSON frame, returning `Ok(None)` on clean EOF.
pub async fn read_json_frame(stream: &mut UnixStream) -> Result<Option<Value>, DaemonError> {
    FrameReader::new().next_frame(stream).await
}

struct FrameReader {
    header: [u8; 4],
    header_pos: usize,
    body: Vec<u8>,
    body_pos: usize,
}

impl FrameReader {
    fn new() -> Self {
        Self {
            header: [0u8; 4],
            header_pos: 0,
            body: Vec::new(),
            body_pos: 0,
        }
    }

    async fn next_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Value>, DaemonError> {
        loop {
            if self.header_pos < 4 {
                let n = reader.read(&mut self.header[self.header_pos..]).await?;
                if n == 0 {
                    if self.header_pos == 0 {
                        return Ok(None);
                    }
                    return Err(DaemonError::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated JSON frame header at EOF",
                    )));
                }
                self.header_pos += n;
                if self.header_pos < 4 {
                    continue;
                }
                let word = u32::from_be_bytes(self.header);
                let len = match owo_ctl::codec::validate_frame_len(word, MAX_FRAME_BYTES) {
                    Ok(len) => len,
                    Err(err) => {
                        self.header_pos = 0;
                        return Err(err.into());
                    }
                };
                self.body.resize(len, 0);
                self.body_pos = 0;
            }

            let n = reader.read(&mut self.body[self.body_pos..]).await?;
            if n == 0 {
                return Err(DaemonError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated JSON frame body at EOF",
                )));
            }
            self.body_pos += n;
            if self.body_pos == self.body.len() {
                let res = decode_json_frame_payload(&self.body);
                self.header_pos = 0;
                self.body_pos = 0;
                self.body.clear();
                return res.map(Some);
            }
        }
    }
}

async fn try_ctl_read_async<T>(
    stream: &UnixStream,
    mut op: impl FnMut(RawFd) -> Result<T, CtlError>,
) -> Result<T, DaemonError> {
    loop {
        stream.readable().await?;
        let mut ctl_err: Option<CtlError> = None;
        let res = stream.try_io(Interest::READABLE, || match op(stream.as_raw_fd()) {
            Ok(val) => Ok(val),
            Err(CtlError::Timeout(_)) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
            Err(err) => {
                ctl_err = Some(err);
                Err(io::Error::other("owo-ctl stream read failed"))
            }
        });
        match res {
            Ok(val) => return Ok(val),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => {
                if let Some(ctl) = ctl_err {
                    return Err(ctl.into());
                }
                return Err(DaemonError::Io(err));
            }
        }
    }
}

fn resolve_stream_fd_kind(notify: &StreamOpenNotify) -> Option<StreamFdKind> {
    if let Some(fd_kind) = notify.fd_kind {
        return Some(fd_kind);
    }
    match notify.transport {
        Some(StreamTransport::Shm) => Some(StreamFdKind::Shm),
        Some(StreamTransport::Fd) => Some(StreamFdKind::Socket),
        _ => None,
    }
}

async fn drain_unexpected_stream_open(
    stream: &UnixStream,
    params: Map<String, Value>,
) -> Result<(), DaemonError> {
    let notify: StreamOpenNotify = serde_json::from_value(Value::Object(params))
        .map_err(|err| CtlError::InvalidParams(format!("malformed stream.open notify: {err}")))?;
    notify.validate()?;
    if let Some(expected_kind) = resolve_stream_fd_kind(&notify) {
        let _ = tokio::time::timeout(
            STREAM_FD_RECV_TIMEOUT,
            try_ctl_read_async(stream, |fd| {
                owo_ctl::stream::drain_stream_fd(fd, expected_kind)
            }),
        )
        .await
        .map_err(|_| {
            DaemonError::Protocol("timed out draining unexpected stream.open SCM_RIGHTS FD".into())
        })??;
    }
    Ok(())
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|&v| v).await;
}

/// Re-verifies peer credentials after `hello` completes when the initial connect landed on a cold
/// macOS `launchd` socket-activation stub (`uid == 0, pid == 1`).
fn reverify_post_hello_peer(
    initial_peer: &VerifiedPeer,
    policy: &PeerAuthPolicy,
    reverify: impl FnOnce(&PeerAuthPolicy) -> Result<VerifiedPeer, CtlError>,
) -> Result<VerifiedPeer, DaemonError> {
    if !is_launchd_socket_activation_peer(initial_peer.euid, initial_peer.pid) {
        return Ok(initial_peer.clone());
    }
    let refreshed = reverify(policy)?;
    if is_launchd_socket_activation_peer(refreshed.euid, refreshed.pid) {
        return Err(CtlError::PeerAuth(
            "cold launchd peer did not transition to user-UID daemon after hello handshake".into(),
        )
        .into());
    }
    if policy.verify_code_signing && refreshed.code_signing.is_none() {
        return Err(CtlError::PeerAuth(
            "post-handshake re-verification omitted required code-signing identity".into(),
        )
        .into());
    }
    Ok(refreshed)
}

pub(crate) async fn reverify_post_hello_peer_async(
    stream: &UnixStream,
    initial_peer: &VerifiedPeer,
    policy: &PeerAuthPolicy,
) -> Result<VerifiedPeer, DaemonError> {
    if !is_launchd_socket_activation_peer(initial_peer.euid, initial_peer.pid) {
        return Ok(initial_peer.clone());
    }
    // SAFETY: `F_DUPFD_CLOEXEC` atomically duplicates a live socket descriptor with `FD_CLOEXEC`.
    let dup_raw = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_raw < 0 {
        return Err(DaemonError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `dup_raw` is a fresh descriptor returned by `fcntl`.
    let dup_fd = unsafe { OwnedFd::from_raw_fd(dup_raw) };
    let peer_clone = initial_peer.clone();
    let policy_clone = policy.clone();
    tokio::task::spawn_blocking(move || {
        reverify_post_hello_peer(&peer_clone, &policy_clone, |p| {
            owo_ctl::verify_client_peer_with_policy(dup_fd.as_raw_fd(), p)
        })
    })
    .await
    .map_err(|err| DaemonError::Protocol(format!("peer re-verification task join error: {err}")))?
}

pub(crate) async fn connect_verified_async(
    socket_path: &Path,
    policy: &PeerAuthPolicy,
) -> Result<(UnixStream, VerifiedPeer), DaemonError> {
    let path = socket_path.to_path_buf();
    let policy = policy.clone();
    let (std_stream, peer) = tokio::task::spawn_blocking(move || {
        let (stream, peer) =
            owo_ctl::transport::connect_verified_with_policy(&path, CONNECT_TIMEOUT, &policy)?;
        stream
            .set_read_timeout(None)
            .map_err(|err| CtlError::io("clear read timeout", err))?;
        stream
            .set_write_timeout(None)
            .map_err(|err| CtlError::io("clear write timeout", err))?;
        stream
            .set_nonblocking(true)
            .map_err(|err| CtlError::io("set_nonblocking", err))?;
        Ok::<_, CtlError>((stream, peer))
    })
    .await
    .map_err(|err| DaemonError::Protocol(format!("connect task join error: {err}")))??;

    let stream = UnixStream::from_std(std_stream)?;
    Ok((stream, peer))
}

async fn send_request_expect_ok(
    frame_reader: &mut FrameReader,
    stream: &mut UnixStream,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, DaemonError> {
    let req = json!({
        "type": "req",
        "id": id,
        "method": method,
        "params": params,
    });
    write_json_frame(stream, &req).await?;
    loop {
        let resp = frame_reader
            .next_frame(stream)
            .await?
            .ok_or_else(|| DaemonError::Protocol(format!("EOF waiting for '{method}' response")))?;
        match resp.get("type").and_then(Value::as_str) {
            Some("ping") => {
                let ts_ms = resp.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
                write_json_frame(stream, &json!({ "type": "pong", "ts_ms": ts_ms })).await?;
            }
            Some("notify") => {
                if resp.get("method").and_then(Value::as_str) == Some("stream.open") {
                    let params = resp
                        .get("params")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    drain_unexpected_stream_open(stream, params).await?;
                }
            }
            Some("res") if resp.get("id").and_then(Value::as_u64) == Some(id) => {
                let ok = resp.get("ok").and_then(Value::as_bool).unwrap_or(false);
                if !ok {
                    if let Some(err_val) = resp.get("error")
                        && let Ok(err_obj) = serde_json::from_value::<ErrorObject>(err_val.clone())
                    {
                        return Err(CtlError::Remote(err_obj).into());
                    }
                    return Err(DaemonError::Protocol(format!(
                        "'{method}' rejected by owod: {resp}"
                    )));
                }
                return Ok(resp);
            }
            _ => {
                return Err(DaemonError::Protocol(format!(
                    "unexpected frame waiting for '{method}' (id={id}): {resp}"
                )));
            }
        }
    }
}

enum SessionOutcome {
    Shutdown,
    Disconnected,
}

async fn perform_handshake(
    frame_reader: &mut FrameReader,
    stream: &mut UnixStream,
    service: &Arc<OsrsService>,
    peer_ctx: Option<(&VerifiedPeer, &PeerAuthPolicy)>,
) -> Result<(watch::Receiver<OsrsSessionState>, Map<String, Value>), DaemonError> {
    let pid = std::process::id();
    let version = env!("CARGO_PKG_VERSION");
    let instance_id = generate_instance_id(pid);

    // Client request IDs must be strictly odd (1, 3, 5, ...) per owo-ctl v2 parity rules.
    send_request_expect_ok(
        frame_reader,
        stream,
        1,
        "hello",
        build_hello_params(pid, version, &instance_id),
    )
    .await?;

    if let Some((initial_peer, policy)) = peer_ctx {
        let _verified = reverify_post_hello_peer_async(stream, initial_peer, policy).await?;
    }

    send_request_expect_ok(
        frame_reader,
        stream,
        3,
        "service.register",
        build_register_params(pid, version),
    )
    .await?;

    // Best-effort initial fetch of `osrs.*` config overrides from owod.
    if let Ok(cfg_resp) =
        send_request_expect_ok(frame_reader, stream, 5, "config.get", json!({})).await
        && let Some(cfg_map) = cfg_resp
            .get("result")
            .and_then(|r| r.get("config"))
            .and_then(Value::as_object)
    {
        service.apply_owod_config(cfg_map);
    }

    let mut state_rx = service.state_receiver();
    let _ = state_rx.borrow_and_update();
    let initial_payload = service.current_session_payload();
    write_json_frame(stream, &build_state_publish_notify(&initial_payload)).await?;

    Ok((state_rx, initial_payload))
}

async fn run_daemon_session_inner(
    mut stream: UnixStream,
    service: &Arc<OsrsService>,
    peer_ctx: Option<(&VerifiedPeer, &PeerAuthPolicy)>,
    shutdown: &mut watch::Receiver<bool>,
    handshaken: &mut bool,
) -> Result<SessionOutcome, DaemonError> {
    if *shutdown.borrow() {
        service.shutdown_child().await;
        return Ok(SessionOutcome::Shutdown);
    }

    let mut frame_reader = FrameReader::new();
    let (mut state_rx, mut last_published) = tokio::select! {
        biased;
        () = wait_shutdown(shutdown) => {
            service.shutdown_child().await;
            let _ = stream.shutdown().await;
            return Ok(SessionOutcome::Shutdown);
        }
        res = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            perform_handshake(&mut frame_reader, &mut stream, service, peer_ctx),
        ) => {
            res.map_err(|_| DaemonError::Protocol("owod handshake timed out".to_owned()))??
        }
    };
    *handshaken = true;

    let (evt_tx, mut evt_rx) = mpsc::channel::<OutgoingEvent>(OUTBOUND_QUEUE_CAP);
    let (res_tx, mut res_rx) = mpsc::channel::<Value>(OUTBOUND_QUEUE_CAP);
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_REQUESTS));
    service.attach_event_sink(evt_tx);

    let outcome = loop {
        tokio::select! {
            biased;
            () = wait_shutdown(shutdown) => {
                // Emit `osrs.cmd.close` on the live socket before tearing down the process group.
                let svc_for_shutdown = Arc::clone(service);
                let shutdown_task = tokio::spawn(async move {
                    svc_for_shutdown.shutdown_child().await;
                });
                // Pump outbound `osrs.cmd.close` events briefly while shutdown completes.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
                while !shutdown_task.is_finished() && tokio::time::Instant::now() < deadline {
                    tokio::select! {
                        Some(evt) = evt_rx.recv() => {
                            let _ = write_json_frame(&mut stream, &build_event_emit_notify(&evt)).await;
                        }
                        _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                    }
                }
                let _ = shutdown_task.await;
                let _ = stream.shutdown().await;
                break Ok(SessionOutcome::Shutdown);
            }
            Some(evt) = evt_rx.recv() => {
                if let Err(err) = write_json_frame(&mut stream, &build_event_emit_notify(&evt)).await {
                    break Err(err);
                }
            }
            Some(res_frame) = res_rx.recv() => {
                if let Err(err) = write_json_frame(&mut stream, &res_frame).await {
                    break Err(err);
                }
            }
            state_res = state_rx.changed() => {
                if state_res.is_ok() {
                    let next_payload = service.current_session_payload();
                    if next_payload != last_published {
                        if let Err(err) = write_json_frame(
                            &mut stream,
                            &build_state_publish_notify(&next_payload),
                        )
                        .await
                        {
                            break Err(err);
                        }
                        last_published = next_payload;
                    }
                }
            }
            frame_res = frame_reader.next_frame(&mut stream) => {
                let frame = match frame_res {
                    Ok(Some(f)) => f,
                    Ok(None) => break Ok(SessionOutcome::Disconnected),
                    Err(err) => break Err(err),
                };
                let frame_type = frame.get("type").and_then(Value::as_str).unwrap_or("");
                match frame_type {
                    "ping" => {
                        let ts_ms = frame.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
                        if let Err(err) = write_json_frame(
                            &mut stream,
                            &json!({ "type": "pong", "ts_ms": ts_ms }),
                        )
                        .await
                        {
                            break Err(err);
                        }
                    }
                    "notify" => {
                        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = frame
                            .get("params")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        match method {
                            "stream.open" => {
                                if let Err(err) = drain_unexpected_stream_open(&stream, params).await {
                                    break Err(err);
                                }
                            }
                            "config.changed" => {
                                apply_config_changed_notify(service, &params);
                            }
                            "hub.draining" => {
                                break Ok(SessionOutcome::Disconnected);
                            }
                            "lifecycle.quit" => {
                                let svc_for_quit = Arc::clone(service);
                                let quit_task = tokio::spawn(async move {
                                    svc_for_quit.shutdown_child().await;
                                });
                                let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
                                while !quit_task.is_finished() && tokio::time::Instant::now() < deadline {
                                    tokio::select! {
                                        Some(evt) = evt_rx.recv() => {
                                            let _ = write_json_frame(&mut stream, &build_event_emit_notify(&evt)).await;
                                        }
                                        _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                                    }
                                }
                                let _ = quit_task.await;
                                let _ = stream.shutdown().await;
                                break Ok(SessionOutcome::Shutdown);
                            }
                            _ => {}
                        }
                    }
                    "req" => {
                        let Some(id) = frame.get("id").and_then(Value::as_u64).filter(|&v| v >= 1) else {
                            continue;
                        };
                        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = frame
                            .get("params")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();

                        if method == "service.call" {
                            let action = params
                                .get("action")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let arguments = params
                                .get("arguments")
                                .and_then(Value::as_object)
                                .cloned()
                                .unwrap_or_else(Map::new);

                            // Spawn each `service.call` concurrently (bounded by `MAX_INFLIGHT_REQUESTS`)
                            // so `osrs.capture` can await `bridge_screenshot_ready` without deadlocking
                            // the socket read loop.
                            let Ok(permit) = Arc::clone(&inflight).try_acquire_owned() else {
                                if let Err(err) = write_json_frame(
                                    &mut stream,
                                    &json!({
                                        "type": "res",
                                        "id": id,
                                        "ok": false,
                                        "error": {
                                            "code": "UNAVAILABLE",
                                            "message": "too many concurrent in-flight service.call requests",
                                        },
                                    }),
                                )
                                .await
                                {
                                    break Err(err);
                                }
                                continue;
                            };

                            let svc = Arc::clone(service);
                            let tx = res_tx.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let resp = match svc.handle_call(&action, &arguments).await {
                                    Ok(result) => json!({
                                        "type": "res",
                                        "id": id,
                                        "ok": true,
                                        "result": result,
                                    }),
                                    Err(err) => {
                                        let msg = err.to_string();
                                        json!({
                                            "type": "res",
                                            "id": id,
                                            "ok": false,
                                            "error": {
                                                "code": err.code(),
                                                "message": truncate_error_message(&msg),
                                            },
                                        })
                                    }
                                };
                                let _ = tx.send(resp).await;
                            });
                        } else {
                            let msg = format!("unsupported inbound method '{method}'");
                            if let Err(err) = write_json_frame(
                                &mut stream,
                                &json!({
                                    "type": "res",
                                    "id": id,
                                    "ok": false,
                                    "error": {
                                        "code": "METHOD_NOT_FOUND",
                                        "message": truncate_error_message(&msg),
                                    },
                                }),
                            )
                            .await
                            {
                                break Err(err);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    };

    service.detach_event_sink();
    outcome
}

fn apply_config_changed_notify(service: &Arc<OsrsService>, params: &Map<String, Value>) {
    if let Some(patch) = params.get("values").and_then(Value::as_object) {
        service.apply_owod_config(patch);
        return;
    }
    if let Some(key) = params.get("key").and_then(Value::as_str)
        && let Some(val) = params.get("value")
    {
        let mut single = Map::new();
        single.insert(key.to_owned(), val.clone());
        service.apply_owod_config(&single);
    }
}

async fn sleep_or_shutdown(delay: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        biased;
        () = wait_shutdown(shutdown) => true,
        () = tokio::time::sleep(delay) => false,
    }
}

/// Connects outbound-only to `socket_path` with verified `owo-ctl` transport + build peer auth
/// and exponential-backoff reconnection until `shutdown` fires, `CONFLICT` exits cleanly,
/// or a security violation halts without retry.
pub async fn connect_and_run_with_shutdown(
    socket_path: &Path,
    service: Arc<OsrsService>,
    config: ReconnectConfig,
    shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    let policy = default_peer_auth_policy_async().await?;
    connect_and_run_with_shutdown_and_policy(socket_path, service, config, policy, shutdown).await
}

/// Connects outbound-only to `socket_path` using an explicit [`PeerAuthPolicy`].
pub async fn connect_and_run_with_shutdown_and_policy(
    socket_path: &Path,
    service: Arc<OsrsService>,
    config: ReconnectConfig,
    policy: PeerAuthPolicy,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    owo_ctl::transport::validate_socket_path(socket_path)?;
    service.set_socket_path(socket_path.to_path_buf());
    let mut backoff = config.initial_backoff;

    loop {
        if *shutdown.borrow() {
            service.shutdown_child().await;
            return Ok(());
        }

        let (stream, peer) = tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => {
                service.shutdown_child().await;
                return Ok(());
            }
            res = connect_verified_async(socket_path, &policy) => match res {
                Ok(pair) => pair,
                Err(err) if err.is_security_halted() => {
                    eprintln!(
                        "owo-osrsd: security halt connecting to {}: {err}",
                        socket_path.display()
                    );
                    return Err(err);
                }
                Err(err) => {
                    eprintln!(
                        "owo-osrsd: connect to {} failed ({err}); retrying in {}ms",
                        socket_path.display(),
                        backoff.as_millis()
                    );
                    if sleep_or_shutdown(backoff, &mut shutdown).await {
                        service.shutdown_child().await;
                        return Ok(());
                    }
                    backoff = next_backoff(backoff, config.max_backoff);
                    continue;
                }
            }
        };

        let mut handshaken = false;
        match run_daemon_session_inner(
            stream,
            &service,
            Some((&peer, &policy)),
            &mut shutdown,
            &mut handshaken,
        )
        .await
        {
            Ok(SessionOutcome::Shutdown) => return Ok(()),
            Err(err) if err.is_security_halted() => {
                eprintln!(
                    "owo-osrsd: security halt during owod session on {}: {err}",
                    socket_path.display()
                );
                return Err(err);
            }
            Err(DaemonError::Ctl(ref ctl)) if is_conflict_error(ctl) => {
                eprintln!(
                    "owo-osrsd: duplicate service registration conflict on {}; exiting cleanly ({ctl})",
                    socket_path.display()
                );
                return Ok(());
            }
            outcome => {
                if handshaken {
                    backoff = config.initial_backoff;
                }
                if let Err(err) = outcome {
                    eprintln!(
                        "owo-osrsd: owod session ended ({err}); reconnecting in {}ms",
                        backoff.as_millis()
                    );
                }
                if sleep_or_shutdown(backoff, &mut shutdown).await {
                    service.shutdown_child().await;
                    return Ok(());
                }
                backoff = next_backoff(backoff, config.max_backoff);
            }
        }
    }
}

#[cfg(target_os = "macos")]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: macOS libc exports `__error` returning thread-local errno storage.
    unsafe { libc::__error() }
}

#[cfg(not(target_os = "macos"))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: POSIX/Linux libc exports `__errno_location` returning thread-local errno storage.
    unsafe { libc::__errno_location() }
}

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    // SAFETY: preserving thread-local errno across async-signal-safe `libc::write`.
    let saved_errno = unsafe { *errno_ptr() };
    SHUTDOWN_SIGNALLED.store(true, Ordering::SeqCst);
    let fd = SHUTDOWN_PIPE_WR_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = [1u8];
        // SAFETY: `libc::write` is POSIX async-signal-safe; `fd` is a process-lifetime non-blocking
        // local socket write end stored in `SHUTDOWN_PIPE`.
        unsafe {
            let _ = libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
    // SAFETY: restoring thread-local errno before returning from signal handler.
    unsafe {
        *errno_ptr() = saved_errno;
    }
}

struct ShutdownSignalGuard {
    watcher_task: tokio::task::JoinHandle<()>,
}

impl Drop for ShutdownSignalGuard {
    fn drop(&mut self) {
        self.watcher_task.abort();
    }
}

// shortcut: uses raw libc::sigaction + self-pipe because Cargo.toml keeps tokio's "signal" feature off;
// upgrade to tokio::signal::unix when Cargo.toml enables tokio's "signal" feature.
fn install_shutdown_signal_watcher() -> io::Result<(ShutdownSignalGuard, watch::Receiver<bool>)> {
    let (read_ref, write_ref) = match SHUTDOWN_PIPE.get() {
        Some(pair) => pair,
        None => {
            let (read_std, write_std) = std::os::unix::net::UnixStream::pair()?;
            read_std.set_nonblocking(true)?;
            write_std.set_nonblocking(true)?;
            SHUTDOWN_PIPE.get_or_init(|| (read_std, write_std))
        }
    };
    let mut read_async = UnixStream::from_std(read_ref.try_clone()?)?;
    SHUTDOWN_PIPE_WR_FD.store(write_ref.as_raw_fd(), Ordering::Release);

    // SAFETY: `handle_shutdown_signal` performs only async-signal-safe atomic ops, errno
    // save/restore, and non-blocking `libc::write`.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        let mut prev_term: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_shutdown_signal as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut sa.sa_mask);
        if libc::sigaction(libc::SIGTERM, &raw const sa, &raw mut prev_term) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut()) != 0 {
            let err = io::Error::last_os_error();
            let _ = libc::sigaction(libc::SIGTERM, &raw const prev_term, std::ptr::null_mut());
            return Err(err);
        }
    }

    let already_signalled = SHUTDOWN_SIGNALLED.load(Ordering::SeqCst);
    let (shutdown_tx, shutdown_rx) = watch::channel(already_signalled);

    let watcher_task = tokio::spawn(async move {
        let mut buf = [0u8; 16];
        loop {
            match read_async.read(&mut buf).await {
                Ok(n) if n > 0 => {
                    let _ = shutdown_tx.send(true);
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Ok(_) | Err(_) => break,
            }
        }
    });

    Ok((ShutdownSignalGuard { watcher_task }, shutdown_rx))
}

/// Connects outbound-only to `socket_path` over `AF_UNIX`, reconnects with exponential backoff,
/// and exits cleanly on `SIGTERM` or `SIGINT` after stopping any managed RuneLite process group.
pub async fn connect_and_run(
    socket_path: &Path,
    service: Arc<OsrsService>,
) -> Result<(), DaemonError> {
    let (_guard, shutdown_rx) = install_shutdown_signal_watcher()?;
    connect_and_run_with_shutdown(socket_path, service, ReconnectConfig::default(), shutdown_rx)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::peer::{CallerOrigin, PeerCodeSigningIdentity};

    #[test]
    fn hello_and_register_params_conform_to_owod_v2_contract() {
        let hello = build_hello_params(1234, "2.0.0", "osrs-1234-1");
        assert_eq!(hello["protocol"], json!("owo-ctl"));
        assert_eq!(hello["protocol_version"], json!("2.0.0"));
        assert_eq!(hello["role"], json!("product"));
        assert_eq!(hello["client"]["service_id"], json!("osrs"));
        assert_eq!(hello["client"]["pid"], json!(1234));

        let reg = build_register_params(1234, "2.0.0");
        assert_eq!(reg["service_id"], json!("osrs"));
        assert_eq!(reg["abilities"]["surfaces"][0]["surface"], json!("osrs"));
        assert_eq!(reg["abilities"]["surfaces"][0]["supports_capture"], json!(true));
    }

    #[test]
    fn cold_launchd_post_hello_reverification_fails_closed() -> Result<(), DaemonError> {
        let launchd_peer = VerifiedPeer {
            euid: 0,
            egid: 0,
            pid: 1,
            pidversion: 1,
            audit_token: [0, 0, 0, 0, 0, 1, 0, 1],
            code_signing: None,
            origin: CallerOrigin::LocalCli,
        };
        let signed_user_peer = VerifiedPeer {
            euid: 501,
            egid: 20,
            pid: 9999,
            pidversion: 1,
            audit_token: [0, 501, 20, 0, 0, 9999, 0, 1],
            code_signing: Some(PeerCodeSigningIdentity {
                signing_identifier: Some("dev.owo.owod".into()),
                team_identifier: Some("TEAM123456".into()),
                is_adhoc: false,
                is_valid: true,
            }),
            origin: CallerOrigin::LocalCli,
        };
        let strict_policy = PeerAuthPolicy {
            verify_code_signing: true,
            required_team_id: Some("TEAM123456".into()),
            ..PeerAuthPolicy::default()
        };

        assert!(matches!(
            reverify_post_hello_peer(&launchd_peer, &strict_policy, |_| Ok(launchd_peer.clone())),
            Err(DaemonError::SecurityHalted(_))
        ));
        assert!(matches!(
            reverify_post_hello_peer(&launchd_peer, &strict_policy, |_| Err(CtlError::PeerAuth(
                "team mismatch".into()
            ))),
            Err(DaemonError::SecurityHalted(_))
        ));
        let ok = reverify_post_hello_peer(&launchd_peer, &strict_policy, |_| {
            Ok(signed_user_peer.clone())
        })?;
        assert_eq!(ok.pid, 9999);
        Ok(())
    }
}
