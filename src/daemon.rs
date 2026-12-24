// SPDX-License-Identifier: Apache-2.0

//! Outbound-only `AF_UNIX` `owod` v2 daemon session (`u32 BE` length-prefixed JSON):
//! verified `owo-ctl` transport connect (`0700`/`0600` modes, symlink refusal, `SO_NOSIGPIPE`,
//! `getpeereid`/`LOCAL_PEERTOKEN`/Team-ID peer auth, cold-`launchd` post-`hello` re-verification,
//! terminal `SecurityHalted`) -> `hello` -> `config.get` -> `events.subscribe` (`config.changed`)
//! -> `service.register` -> `state.publish` -> concurrent `service.call` + reactive
//! `events.emit` / `state.publish` / live `config.changed` loop.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::error::{CtlError, ErrorCode, ErrorObject};
use owo_ctl::peer::{PeerAuthPolicy, VerifiedPeer};
use owo_ctl::stream::{StreamFdKind, StreamTransport};
use owo_ctl::{
    MAX_INFLIGHT_REQUESTS, StreamOpenNotify, is_conflict_error,
    is_launchd_socket_activation_peer,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, Interest};
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, mpsc, watch};

use crate::bridge_stdio::{RawFrameReader, write_raw_frame};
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
const SHUTDOWN_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const OUTBOUND_QUEUE_CAP: usize = 64;

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

// shortcut: unjittered exponential backoff without EVFILT_VNODE socket wake is sufficient for a
// single on-demand local daemon; upgrade to `owo_ctl::ReconnectMachine` if fleet jitter is needed.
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

/// Writes a single `u32 BE` length-prefixed JSON frame via the shared raw codec.
pub async fn write_json_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &Value,
) -> Result<(), DaemonError> {
    let bytes = serde_json::to_vec(value)?;
    write_raw_frame(writer, &bytes).await
}

struct FrameReader {
    raw: RawFrameReader,
}

impl FrameReader {
    fn new() -> Self {
        Self {
            raw: RawFrameReader::new(),
        }
    }

    async fn next_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Value>, DaemonError> {
        let Some(bytes) = self.raw.next_frame(reader).await? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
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

    // Client request IDs must be strictly odd (1, 3, 5, 7, ...) per owo-ctl v2 parity rules.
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

    // Fetch `osrs.*` config overrides and subscribe to `config.changed` BEFORE `service.register`
    // so no inbound `service.call` can race ahead of handshake responses, and propagate any
    // security or transport error fail-closed.
    match send_request_expect_ok(frame_reader, stream, 3, "config.get", json!({})).await {
        Ok(cfg_resp) => apply_config_get_response(service, &cfg_resp),
        Err(err) if err.is_security_halted() || matches!(err, DaemonError::Io(_) | DaemonError::Protocol(_)) => {
            return Err(err);
        }
        Err(_) => {}
    }

    match send_request_expect_ok(
        frame_reader,
        stream,
        5,
        "events.subscribe",
        json!({ "topics": ["config.changed"] }),
    )
    .await
    {
        Ok(_) => {}
        Err(err) if err.is_security_halted() || matches!(err, DaemonError::Io(_) | DaemonError::Protocol(_)) => {
            return Err(err);
        }
        Err(_) => {}
    }

    send_request_expect_ok(
        frame_reader,
        stream,
        7,
        "service.register",
        build_register_params(pid, version),
    )
    .await?;

    let mut state_rx = service.state_receiver();
    let _ = state_rx.borrow_and_update();
    let initial_payload = service.current_session_payload();
    write_json_frame(stream, &build_state_publish_notify(&initial_payload)).await?;

    Ok((state_rx, initial_payload))
}

fn apply_config_get_response(service: &Arc<OsrsService>, resp: &Value) {
    if let Some(cfg_map) = resp
        .get("result")
        .and_then(|r| r.get("config"))
        .and_then(Value::as_object)
    {
        service.apply_owod_config(cfg_map);
    }
}

fn config_changed_touches_osrs(params: &Map<String, Value>) -> bool {
    let payload = params
        .get("payload")
        .and_then(Value::as_object)
        .unwrap_or(params);
    let Some(keys) = payload.get("changed_keys").and_then(Value::as_array) else {
        return true;
    };
    keys.iter()
        .filter_map(Value::as_str)
        .any(|k| k.starts_with("osrs."))
}

/// Runs `service.shutdown_child()` while reliably draining any queued `osrs.cmd.close` events
/// onto `stream` (with bounded write timeouts) before closing the socket.
async fn shutdown_session_and_drain(
    service: &Arc<OsrsService>,
    stream: &mut UnixStream,
    evt_rx: &mut mpsc::Receiver<OutgoingEvent>,
) {
    let svc = Arc::clone(service);
    let mut shutdown_task = tokio::spawn(async move {
        svc.shutdown_child().await;
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        tokio::select! {
            biased;
            Some(evt) = evt_rx.recv() => {
                let _ = tokio::time::timeout(
                    SHUTDOWN_WRITE_TIMEOUT,
                    write_json_frame(stream, &build_event_emit_notify(&evt)),
                )
                .await;
            }
            _ = &mut shutdown_task => break,
            _ = tokio::time::sleep_until(deadline) => {
                shutdown_task.abort();
                break;
            }
        }
    }

    // Drain any final queued `osrs.cmd.close` / `osrs.session.changed` events emitted right before
    // `shutdown_task` completed.
    while let Ok(evt) = evt_rx.try_recv() {
        let _ = tokio::time::timeout(
            SHUTDOWN_WRITE_TIMEOUT,
            write_json_frame(stream, &build_event_emit_notify(&evt)),
        )
        .await;
    }
    let _ = stream.shutdown().await;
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
    let mut next_client_req_id: u64 = 9;
    let mut pending_config_get_id: Option<u64> = None;
    service.attach_event_sink(evt_tx);

    let outcome = loop {
        tokio::select! {
            biased;
            () = wait_shutdown(shutdown) => {
                shutdown_session_and_drain(service, &mut stream, &mut evt_rx).await;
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
                    "res" => {
                        if let Some(id) = frame.get("id").and_then(Value::as_u64)
                            && pending_config_get_id == Some(id)
                        {
                            pending_config_get_id = None;
                            if frame.get("ok").and_then(Value::as_bool) == Some(true) {
                                apply_config_get_response(service, &frame);
                            }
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
                            "event.emit" | "events.emit" => {
                                if params.get("topic").and_then(Value::as_str) == Some("config.changed")
                                    && config_changed_touches_osrs(&params)
                                    && pending_config_get_id.is_none()
                                {
                                    let req_id = next_client_req_id;
                                    next_client_req_id = next_client_req_id.saturating_add(2);
                                    pending_config_get_id = Some(req_id);
                                    let req = json!({
                                        "type": "req",
                                        "id": req_id,
                                        "method": "config.get",
                                        "params": {},
                                    });
                                    if let Err(err) = write_json_frame(&mut stream, &req).await {
                                        break Err(err);
                                    }
                                }
                            }
                            "hub.draining" => {
                                break Ok(SessionOutcome::Disconnected);
                            }
                            "lifecycle.quit" => {
                                shutdown_session_and_drain(service, &mut stream, &mut evt_rx).await;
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

                            let Ok(permit) = Arc::clone(&inflight).try_acquire_owned() else {
                                if let Err(err) = write_json_frame(
                                    &mut stream,
                                    &json!({
                                        "type": "res",
                                        "id": id,
                                        "ok": false,
                                        "error": {
                                            "code": ErrorCode::TooManyInflight.as_str(),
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
                                                "code": err.code().as_str(),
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
                                        "code": ErrorCode::MethodNotFound.as_str(),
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

    service.on_owod_disconnected();
    outcome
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

    let final_res = loop {
        if *shutdown.borrow() {
            break Ok(());
        }

        let (stream, peer) = tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => break Ok(()),
            res = connect_verified_async(socket_path, &policy) => match res {
                Ok(pair) => pair,
                Err(err) if err.is_security_halted() => {
                    eprintln!(
                        "owo-osrsd: security halt connecting to {}: {err}",
                        socket_path.display()
                    );
                    break Err(err);
                }
                Err(err) => {
                    eprintln!(
                        "owo-osrsd: connect to {} failed ({err}); retrying in {}ms",
                        socket_path.display(),
                        backoff.as_millis()
                    );
                    if sleep_or_shutdown(backoff, &mut shutdown).await {
                        break Ok(());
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
            Ok(SessionOutcome::Shutdown) => break Ok(()),
            Err(err) if err.is_security_halted() => {
                eprintln!(
                    "owo-osrsd: security halt during owod session on {}: {err}",
                    socket_path.display()
                );
                break Err(err);
            }
            Err(DaemonError::Ctl(ref ctl)) if is_conflict_error(ctl) => {
                eprintln!(
                    "owo-osrsd: duplicate service registration conflict on {}; exiting cleanly ({ctl})",
                    socket_path.display()
                );
                break Ok(());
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
                    break Ok(());
                }
                backoff = next_backoff(backoff, config.max_backoff);
            }
        }
    };

    // Always clean up any managed RuneLite process group on daemon exit (shutdown, CONFLICT, or SecurityHalted).
    service.shutdown_child().await;
    final_res
}

fn spawn_shutdown_signal_watcher() -> io::Result<watch::Receiver<bool>> {
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
        let _ = shutdown_tx.send(true);
    });
    Ok(shutdown_rx)
}

/// Connects outbound-only to `socket_path` over `AF_UNIX`, reconnects with exponential backoff,
/// and exits cleanly on `SIGTERM` or `SIGINT` after stopping any managed RuneLite process group.
pub async fn connect_and_run(
    socket_path: &Path,
    service: Arc<OsrsService>,
) -> Result<(), DaemonError> {
    let shutdown_rx = spawn_shutdown_signal_watcher()?;
    connect_and_run_with_shutdown(socket_path, service, ReconnectConfig::default(), shutdown_rx)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::LauncherConfig;
    use owo_ctl::peer::{CallerOrigin, PeerCodeSigningIdentity};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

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

    #[tokio::test]
    async fn security_halted_symlink_socket_halts_immediately_without_retry()
    -> Result<(), Box<dyn std::error::Error>> {
        let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/owo-osrs-sec-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;

        let real_sock = dir.join("real.sock");
        fs::write(&real_sock, b"")?;
        let sym_sock = dir.join("owod.sock");
        symlink(&real_sock, &sym_sock)?;

        let svc = Arc::new(OsrsService::new(LauncherConfig::default()));
        let (_tx, rx) = watch::channel(false);
        let cfg = ReconnectConfig {
            initial_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(60),
        };
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            connect_and_run_with_shutdown_and_policy(
                &sym_sock,
                svc,
                cfg,
                PeerAuthPolicy::default(),
                rx,
            ),
        )
        .await?;
        assert!(
            matches!(res, Err(DaemonError::SecurityHalted(_))),
            "expected SecurityHalted on symlink socket, got {res:?}"
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
