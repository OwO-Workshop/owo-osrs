// SPDX-License-Identifier: Apache-2.0

//! `OsrsService`: `AbilityManifest` for `service_id: "osrs"`, idempotent RuneLite PGID
//! lifecycle (`osrs.launch`, `osrs.close`, `osrs.status`), zero-TCC screenshot orchestration
//! (`osrs.capture`, `osrs.screenshot`, `capture` alias), and internal bridge callbacks
//! (`bridge_state`, `bridge_screenshot_ready`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use owo_ctl::{AbilityManifest, CommandSpec, EventSpec, RiskTier, SurfaceSpec};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::capture::{
    allocate_capture_path, build_capture_result, validate_png_file, validate_requested_out_path,
};
use crate::error::OsrsError;
use crate::launcher::{
    LauncherConfig, ManagedChild, StopEscalation, build_launch_plan, spawn_managed_child,
    stop_managed_child,
};
use crate::state::{
    BridgeStateUpdate, OSRS_SERVICE_ID, OsrsSessionState, SessionLifecycleState, now_unix_ms,
};

/// Canonical list of advertised `osrs.*` commands in `AbilityManifest`.
pub const OSRS_TOOL_NAMES: [&str; 5] = [
    "osrs.launch",
    "osrs.close",
    "osrs.status",
    "osrs.capture",
    "osrs.screenshot",
];

/// Event topic asking the in-process RuneLite bridge to save and exit cleanly.
pub const EVENT_CMD_CLOSE: &str = "osrs.cmd.close";

/// Event topic requesting an in-process `DrawManager` PNG screenshot from the RuneLite bridge.
pub const EVENT_CMD_SCREENSHOT: &str = "osrs.cmd.screenshot";

/// Event topic emitted whenever `osrs.session` lifecycle or bridge state changes.
pub const EVENT_SESSION_CHANGED: &str = "osrs.session.changed";

/// Default timeout awaiting `bridge_screenshot_ready` from the RuneLite plugin.
pub const DEFAULT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

static CAPTURE_REQ_SEQ: AtomicU64 = AtomicU64::new(1);

/// Outgoing `events.emit` payload queued by [`OsrsService`] for the active `owod` session.
#[derive(Debug, Clone)]
pub struct OutgoingEvent {
    pub topic: String,
    pub payload: Map<String, Value>,
}

#[derive(Debug)]
struct BridgeScreenshotOutcome {
    ok: bool,
    error: Option<String>,
}

struct PendingCapture {
    expected_path: PathBuf,
    tx: oneshot::Sender<BridgeScreenshotOutcome>,
}

struct PendingCaptureGuard {
    map: Arc<Mutex<HashMap<String, PendingCapture>>>,
    request_id: String,
}

impl Drop for PendingCaptureGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            let _ = guard.remove(&self.request_id);
        }
    }
}

fn empty_object_schema() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("type".to_owned(), Value::String("object".to_owned()));
    map.insert("properties".to_owned(), Value::Object(Map::new()));
    map
}

fn object_schema(properties: Value) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("type".to_owned(), Value::String("object".to_owned()));
    map.insert("properties".to_owned(), properties);
    map
}

fn command_spec(
    name: &str,
    description: &str,
    input_schema: Map<String, Value>,
    risk_tier: RiskTier,
    idempotent: bool,
) -> CommandSpec {
    CommandSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema,
        output_schema: empty_object_schema(),
        risk_tier,
        requires_approval: false,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: Some("2.0.0".to_owned()),
        reversibility: None,
        extra: Map::new(),
    }
}

fn event_spec(topic: &str, description: &str) -> EventSpec {
    EventSpec {
        topic: topic.to_owned(),
        description: description.to_owned(),
        payload_schema: None,
        extra: Map::new(),
    }
}

/// Builds the `AbilityManifest` registered with `owod` under `service_id: "osrs"`.
#[must_use]
pub fn osrs_ability_manifest() -> AbilityManifest {
    let capture_schema = object_schema(json!({
        "out_path": { "type": "string", "description": "Optional absolute .png output path" },
        "surface": { "type": "string" },
        "width": { "type": "integer", "minimum": 1, "maximum": 4096 },
        "height": { "type": "integer", "minimum": 1, "maximum": 4096 },
        "scale": { "type": "number", "minimum": 0.25, "maximum": 8.0 }
    }));

    AbilityManifest {
        commands: vec![
            command_spec(
                "osrs.launch",
                "Launch Old School RuneScape (RuneLite) locally in an isolated process group (idempotent).",
                empty_object_schema(),
                RiskTier::Write,
                true,
            ),
            command_spec(
                "osrs.close",
                "Close the local Old School RuneScape (RuneLite) session cleanly via osrs.cmd.close with PGID fallback (idempotent).",
                object_schema(json!({
                    "force": { "type": "boolean", "description": "Skip graceful wait and kill process group immediately" }
                })),
                RiskTier::Write,
                true,
            ),
            command_spec(
                "osrs.status",
                "Get the current Old School RuneScape (RuneLite) session lifecycle, bridge, docking, and attention status.",
                empty_object_schema(),
                RiskTier::ReadOnly,
                true,
            ),
            command_spec(
                "osrs.capture",
                "Capture an in-process zero-TCC PNG screenshot of Old School RuneScape via RuneLite DrawManager.",
                capture_schema.clone(),
                RiskTier::ReadOnly,
                false,
            ),
            command_spec(
                "osrs.screenshot",
                "Alias for osrs.capture: capture an in-process zero-TCC PNG screenshot of Old School RuneScape.",
                capture_schema,
                RiskTier::ReadOnly,
                false,
            ),
        ],
        events: vec![
            event_spec(
                EVENT_CMD_CLOSE,
                "Command emitted by owo-osrsd asking the RuneLite bridge to exit cleanly.",
            ),
            event_spec(
                EVENT_CMD_SCREENSHOT,
                "Command emitted by owo-osrsd requesting an in-process DrawManager PNG capture.",
            ),
            event_spec(
                EVENT_SESSION_CHANGED,
                "Emitted whenever the local OSRS / RuneLite session state changes.",
            ),
        ],
        surfaces: vec![SurfaceSpec {
            surface: OSRS_SERVICE_ID.to_owned(),
            path: None,
            title: "Old School RuneScape (OSRS)".to_owned(),
            description: "Old School RuneScape (RuneLite) game viewport".to_owned(),
            route_params: Vec::new(),
            supports_capture: true,
            supports_inject: false,
            extra: Map::new(),
        }],
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
}

/// Core stateful service handling `osrs.*` actions, RuneLite child process lifecycle,
/// zero-TCC screenshots, and `osrs.session` state publishing.
pub struct OsrsService {
    config: Mutex<LauncherConfig>,
    state_tx: watch::Sender<OsrsSessionState>,
    state_rx: watch::Receiver<OsrsSessionState>,
    lifecycle_lock: tokio::sync::Mutex<()>,
    child: Arc<tokio::sync::Mutex<Option<ManagedChild>>>,
    event_tx: Mutex<Option<mpsc::Sender<OutgoingEvent>>>,
    pending_captures: Arc<Mutex<HashMap<String, PendingCapture>>>,
    capture_timeout: Duration,
}

impl OsrsService {
    /// Creates a new [`OsrsService`] with the given launcher configuration.
    #[must_use]
    pub fn new(config: LauncherConfig) -> Self {
        let initial = OsrsSessionState::stopped(now_unix_ms());
        let (state_tx, state_rx) = watch::channel(initial);
        Self {
            config: Mutex::new(config),
            state_tx,
            state_rx,
            lifecycle_lock: tokio::sync::Mutex::new(()),
            child: Arc::new(tokio::sync::Mutex::new(None)),
            event_tx: Mutex::new(None),
            pending_captures: Arc::new(Mutex::new(HashMap::new())),
            capture_timeout: DEFAULT_CAPTURE_TIMEOUT,
        }
    }

    /// Overrides the bounded screenshot wait timeout (primarily for fast tests).
    #[must_use]
    pub fn with_capture_timeout(mut self, timeout: Duration) -> Self {
        self.capture_timeout = timeout;
        self
    }

    /// Returns a watch receiver for reactive `StateTable` (`osrs.session`) publishing.
    #[must_use]
    pub fn state_receiver(&self) -> watch::Receiver<OsrsSessionState> {
        self.state_rx.clone()
    }

    /// Returns a snapshot of the current `osrs.session` state.
    #[must_use]
    pub fn current_state(&self) -> OsrsSessionState {
        self.state_rx.borrow().clone()
    }

    /// Returns the bounded `<= 4_096` B JSON object for `StateTable` key `osrs.session`.
    #[must_use]
    pub fn current_session_payload(&self) -> Map<String, Value> {
        self.state_rx.borrow().to_bounded_json_map()
    }

    /// Attaches an active `owod` event sink for `events.emit` notifications.
    pub fn attach_event_sink(&self, tx: mpsc::Sender<OutgoingEvent>) {
        if let Ok(mut slot) = self.event_tx.lock() {
            *slot = Some(tx);
        }
    }

    /// Detaches the active `owod` event sink, cancels in-flight captures, and resets
    /// `bridge_connected` so reconnects never republish stale bridge presence.
    pub fn on_owod_disconnected(&self) {
        if let Ok(mut slot) = self.event_tx.lock() {
            *slot = None;
        }
        self.cancel_all_pending_captures();
        let has_child = self
            .child
            .try_lock()
            .map(|guard| guard.is_some())
            .unwrap_or(true);
        if self.current_state().bridge_connected {
            self.update_state(|s| s.on_bridge_disconnected(has_child, now_unix_ms()));
        }
    }

    /// Updates the socket path propagated as `OWO_CTL_SOCK` to spawned RuneLite children.
    pub fn set_socket_path(&self, socket_path: PathBuf) {
        if let Ok(mut cfg) = self.config.lock() {
            cfg.socket_path = Some(socket_path);
        }
    }

    /// Applies `osrs.*` config overrides from `owod` `config.get` (supporting both flat
    /// `"osrs.jre_path"` KV entries and nested `{"osrs": {"jre_path": ...}}` objects).
    pub fn apply_owod_config(&self, config_map: &Map<String, Value>) {
        let Ok(mut cfg) = self.config.lock() else {
            return;
        };
        let nested = config_map.get("osrs").and_then(Value::as_object);
        let lookup = |short: &str, flat: &str| -> Option<&Value> {
            config_map
                .get(flat)
                .or_else(|| nested.and_then(|n| n.get(short)))
        };
        if let Some(v) = lookup("jre_path", "osrs.jre_path") {
            cfg.jre_path = parse_optional_path_value(v);
        }
        if let Some(v) = lookup("runelite_path", "osrs.runelite_path") {
            cfg.runelite_path = parse_optional_path_value(v);
        }
        if let Some(v) = lookup("repo_dir", "osrs.repo_dir") {
            cfg.repo_dir = parse_optional_path_value(v);
        }
        if let Some(v) = lookup("play_kit_jar", "osrs.play_kit_jar") {
            cfg.play_kit_jar = parse_optional_path_value(v);
        }
    }

    fn snapshot_config(&self) -> LauncherConfig {
        self.config
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    fn cancel_all_pending_captures(&self) {
        if let Ok(mut map) = self.pending_captures.lock() {
            map.clear();
        }
    }

    fn update_state(&self, mutate: impl FnOnce(&mut OsrsSessionState)) -> OsrsSessionState {
        let mut next = OsrsSessionState::default();
        self.state_tx.send_modify(|s| {
            mutate(s);
            next = s.clone();
        });
        let payload = next.to_bounded_json_map();
        self.try_emit_event(EVENT_SESSION_CHANGED, payload);
        next
    }

    fn try_emit_event(&self, topic: &str, payload: Map<String, Value>) {
        let sender = self.event_tx.lock().ok().and_then(|s| s.clone());
        if let Some(tx) = sender {
            let _ = tx.try_send(OutgoingEvent {
                topic: topic.to_owned(),
                payload,
            });
        }
    }

    async fn emit_event_reliable(&self, topic: &str, payload: Map<String, Value>) -> bool {
        let sender = self.event_tx.lock().ok().and_then(|s| s.clone());
        let Some(tx) = sender else {
            return false;
        };
        matches!(
            tokio::time::timeout(
                Duration::from_secs(1),
                tx.send(OutgoingEvent {
                    topic: topic.to_owned(),
                    payload,
                }),
            )
            .await,
            Ok(Ok(()))
        )
    }

    /// Dispatches a `service.call` action (accepting `"osrs.<action>"`, `"<action>"`,
    /// `"capture"` alias, and internal `"bridge_state"` / `"bridge_screenshot_ready"` callbacks).
    pub async fn handle_call(
        self: &Arc<Self>,
        action: &str,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OsrsError> {
        let canonical = action.strip_prefix("osrs.").unwrap_or(action);
        match canonical {
            "launch" => self.call_launch().await,
            "close" => self.call_close(args).await,
            "status" => Ok(self.current_session_payload()),
            "capture" | "screenshot" => self.call_capture(args).await,
            "bridge_state" => self.call_bridge_state(args).await,
            "bridge_screenshot_ready" => self.call_bridge_screenshot_ready(args),
            other => Err(OsrsError::MethodNotFound(format!(
                "unknown osrs action '{other}'"
            ))),
        }
    }

    /// Terminates any active managed RuneLite process group cleanly on daemon shutdown
    /// (`lifecycle.quit`, `SIGTERM`/`SIGINT`, `SecurityHalted`, or `CONFLICT`).
    pub async fn shutdown_child(self: &Arc<Self>) {
        let _ = self.close_inner(false).await;
    }

    async fn call_launch(self: &Arc<Self>) -> Result<Map<String, Value>, OsrsError> {
        let _guard = self.lifecycle_lock.lock().await;

        {
            let mut slot = self.child.lock().await;
            if let Some(ref mut existing) = *slot {
                match existing.try_wait() {
                    Ok(None) => {
                        let session = self.current_session_payload();
                        let mut out = Map::new();
                        out.insert("launched".to_owned(), Value::Bool(false));
                        out.insert("already_running".to_owned(), Value::Bool(true));
                        out.insert("pid".to_owned(), Value::from(existing.pid));
                        out.insert("session".to_owned(), Value::Object(session));
                        return Ok(out);
                    }
                    Ok(Some(_)) | Err(_) => {
                        *slot = None;
                    }
                }
            }
        }

        // If an externally launched RuneLite bridge is already connected, stay idempotent.
        let current = self.current_state();
        if current.bridge_connected && current.running {
            let mut out = Map::new();
            out.insert("launched".to_owned(), Value::Bool(false));
            out.insert("already_running".to_owned(), Value::Bool(true));
            out.insert("pid".to_owned(), Value::from(current.pid));
            out.insert(
                "session".to_owned(),
                Value::Object(current.to_bounded_json_map()),
            );
            return Ok(out);
        }

        self.update_state(|s| s.on_launching(now_unix_ms()));
        let cfg = self.snapshot_config();
        let plan = match tokio::task::spawn_blocking(move || build_launch_plan(&cfg)).await {
            Ok(Ok(plan)) => plan,
            Ok(Err(err)) => {
                let msg = err.to_string();
                self.update_state(|s| s.on_error(&msg, now_unix_ms()));
                return Err(err);
            }
            Err(join_err) => {
                let msg = format!("launch preparation task failed: {join_err}");
                self.update_state(|s| s.on_error(&msg, now_unix_ms()));
                return Err(OsrsError::Internal(msg));
            }
        };

        let managed = match spawn_managed_child(&plan) {
            Ok(child) => child,
            Err(err) => {
                let msg = err.to_string();
                self.update_state(|s| s.on_error(&msg, now_unix_ms()));
                return Err(err);
            }
        };
        let pid = managed.pid;
        let pgid = managed.pgid;
        {
            let mut slot = self.child.lock().await;
            *slot = Some(managed);
        }

        let state = self.update_state(|s| s.on_running(pid, now_unix_ms()));
        self.spawn_exit_monitor(pid);

        let mut out = Map::new();
        out.insert("launched".to_owned(), Value::Bool(true));
        out.insert("already_running".to_owned(), Value::Bool(false));
        out.insert("pid".to_owned(), Value::from(pid));
        out.insert("pgid".to_owned(), Value::from(pgid));
        if let Some(ref staged) = plan.staged_bridge_jar {
            out.insert(
                "staged_bridge_jar".to_owned(),
                Value::String(staged.to_string_lossy().into_owned()),
            );
        }
        out.insert("session".to_owned(), Value::Object(state.to_bounded_json_map()));
        Ok(out)
    }

    // shortcut: 100ms try_wait poll so `osrs.close` can take ownership of `ManagedChild`;
    // upgrade to a dedicated actor task owning `Child` if sub-100ms exit detection is ever needed.
    fn spawn_exit_monitor(self: &Arc<Self>, expected_pid: u32) {
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut slot = svc.child.lock().await;
                match slot.as_mut() {
                    Some(managed) if managed.pid == expected_pid => match managed.try_wait() {
                        Ok(Some(_)) | Err(_) => {
                            *slot = None;
                            svc.cancel_all_pending_captures();
                            let _ = svc.update_state(|s| {
                                if s.pid == expected_pid
                                    && s.state != SessionLifecycleState::Stopping
                                {
                                    s.on_stopped(now_unix_ms());
                                }
                            });
                            return;
                        }
                        Ok(None) => {}
                    },
                    _ => return,
                }
            }
        });
    }

    async fn call_close(
        self: &Arc<Self>,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OsrsError> {
        let force = match args.get("force") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(OsrsError::InvalidParams(
                    "field 'force' must be a boolean".to_owned(),
                ));
            }
        };
        self.close_inner(force).await
    }

    async fn close_inner(
        self: &Arc<Self>,
        force: bool,
    ) -> Result<Map<String, Value>, OsrsError> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_all_pending_captures();

        let taken = {
            let mut slot = self.child.lock().await;
            slot.take()
        };

        let Some(mut managed) = taken else {
            let current = self.current_state();
            if current.bridge_connected || current.running {
                let mut payload = Map::new();
                payload.insert("force".to_owned(), Value::Bool(force));
                payload.insert("reason".to_owned(), Value::String("osrs.close".to_owned()));
                let _ = self.emit_event_reliable(EVENT_CMD_CLOSE, payload).await;
                let stopped = self.update_state(|s| s.on_stopped(now_unix_ms()));
                let mut out = Map::new();
                out.insert("closed".to_owned(), Value::Bool(true));
                out.insert("already_stopped".to_owned(), Value::Bool(false));
                out.insert(
                    "escalation".to_owned(),
                    Value::String("graceful_event".to_owned()),
                );
                out.insert(
                    "session".to_owned(),
                    Value::Object(stopped.to_bounded_json_map()),
                );
                return Ok(out);
            }
            let mut out = Map::new();
            out.insert("closed".to_owned(), Value::Bool(false));
            out.insert("already_stopped".to_owned(), Value::Bool(true));
            out.insert(
                "session".to_owned(),
                Value::Object(current.to_bounded_json_map()),
            );
            return Ok(out);
        };

        self.update_state(|s| s.on_stopping(now_unix_ms()));

        let mut close_payload = Map::new();
        close_payload.insert("force".to_owned(), Value::Bool(force));
        close_payload.insert("pid".to_owned(), Value::from(managed.pid));
        let _ = self
            .emit_event_reliable(EVENT_CMD_CLOSE, close_payload)
            .await;

        let cfg = self.snapshot_config();
        let escalation =
            stop_managed_child(&mut managed, force, cfg.close_grace, cfg.sigterm_grace).await?;
        let stopped = self.update_state(|s| s.on_stopped(now_unix_ms()));

        let escalation_str = match escalation {
            StopEscalation::AlreadyExited => "already_exited",
            StopEscalation::GracefulEvent => "graceful_event",
            StopEscalation::SigTerm => "sigterm",
            StopEscalation::SigKill => "sigkill",
        };

        let mut out = Map::new();
        out.insert("closed".to_owned(), Value::Bool(true));
        out.insert("already_stopped".to_owned(), Value::Bool(false));
        out.insert(
            "escalation".to_owned(),
            Value::String(escalation_str.to_owned()),
        );
        out.insert(
            "session".to_owned(),
            Value::Object(stopped.to_bounded_json_map()),
        );
        Ok(out)
    }

    async fn call_capture(
        self: &Arc<Self>,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OsrsError> {
        let requested_out = match args.get("out_path") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(OsrsError::InvalidParams(
                    "field 'out_path' must be a string".to_owned(),
                ));
            }
        };

        let owo_home = self.snapshot_config().effective_owo_home().ok_or_else(|| {
            OsrsError::Unavailable("cannot resolve OWO_HOME for capture storage".to_owned())
        })?;

        if let Some(ref raw) = requested_out {
            let _ = validate_requested_out_path(raw)?;
        }

        if !self.current_state().bridge_connected {
            return Err(OsrsError::Unavailable(
                "RuneLite bridge is not connected; launch OSRS before capturing".to_owned(),
            ));
        }

        let started = Instant::now();
        let allocated = tokio::task::spawn_blocking(move || {
            allocate_capture_path(&owo_home, requested_out.as_deref())
        })
        .await
        .map_err(|err| OsrsError::Internal(format!("capture path task failed: {err}")))??;

        let cleanup_allocated = || {
            if allocated.auto_allocated {
                remove_regular_file_best_effort(&allocated.path);
            }
        };

        let seq = CAPTURE_REQ_SEQ.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("osrs-cap-{}-{seq}", now_unix_ms());
        let (tx, rx) = oneshot::channel();

        {
            let mut map = self
                .pending_captures
                .lock()
                .map_err(|_| OsrsError::Internal("pending capture lock poisoned".to_owned()))?;
            map.insert(
                request_id.clone(),
                PendingCapture {
                    expected_path: allocated.path.clone(),
                    tx,
                },
            );
        }
        let _cleanup_guard = PendingCaptureGuard {
            map: Arc::clone(&self.pending_captures),
            request_id: request_id.clone(),
        };

        let mut evt = Map::new();
        evt.insert("request_id".to_owned(), Value::String(request_id.clone()));
        evt.insert(
            "out_path".to_owned(),
            Value::String(allocated.path.to_string_lossy().into_owned()),
        );
        if !self.emit_event_reliable(EVENT_CMD_SCREENSHOT, evt).await {
            cleanup_allocated();
            return Err(OsrsError::Unavailable(
                "owod event sink disconnected before screenshot command could be queued".to_owned(),
            ));
        }

        let outcome = match tokio::time::timeout(self.capture_timeout, rx).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => {
                cleanup_allocated();
                return Err(OsrsError::Unavailable(
                    "capture cancelled before RuneLite bridge responded".to_owned(),
                ));
            }
            Err(_) => {
                cleanup_allocated();
                return Err(OsrsError::Timeout(format!(
                    "timed out after {}ms waiting for RuneLite bridge screenshot '{request_id}'",
                    self.capture_timeout.as_millis()
                )));
            }
        };

        if !outcome.ok {
            cleanup_allocated();
            let msg = outcome
                .error
                .unwrap_or_else(|| "RuneLite bridge screenshot failed".to_owned());
            return Err(OsrsError::Internal(msg));
        }

        let path_for_validate = allocated.path.clone();
        let validated = match tokio::task::spawn_blocking(move || validate_png_file(&path_for_validate))
            .await
            .map_err(|err| OsrsError::Internal(format!("PNG validation task failed: {err}")))?
        {
            Ok(v) => v,
            Err(err) => {
                cleanup_allocated();
                return Err(err);
            }
        };

        let render_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let docked = self.current_state().docked;
        let capture_result = build_capture_result(&allocated.path, &validated, docked, render_ms)?;

        match serde_json::to_value(&capture_result) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(OsrsError::Internal(
                "CaptureResult did not serialize to JSON object".to_owned(),
            )),
            Err(err) => Err(OsrsError::Internal(format!(
                "failed serializing CaptureResult: {err}"
            ))),
        }
    }

    async fn call_bridge_state(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OsrsError> {
        let update = BridgeStateUpdate {
            bridge_connected: parse_opt_bool(args, "bridge_connected")?,
            subtitle: parse_opt_string(args, "subtitle")?,
            needs_attention: parse_opt_bool(args, "needs_attention")?,
            attention_reason: parse_nullable_string(args, "attention_reason")?,
            game_state: parse_nullable_string(args, "game_state")?,
            world: parse_nullable_u32(args, "world")?,
            docked: parse_opt_bool(args, "docked")?,
            pid: parse_opt_u32(args, "pid")?,
            running: parse_opt_bool(args, "running")?,
        };
        if update.bridge_connected == Some(false) {
            self.cancel_all_pending_captures();
        }
        let has_managed_child = self.child.lock().await.is_some();
        let next =
            self.update_state(|s| s.apply_bridge_update(update, has_managed_child, now_unix_ms()));
        let mut out = Map::new();
        out.insert("ok".to_owned(), Value::Bool(true));
        out.insert("session".to_owned(), Value::Object(next.to_bounded_json_map()));
        Ok(out)
    }

    fn call_bridge_screenshot_ready(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OsrsError> {
        let request_id = args
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                OsrsError::InvalidParams("field 'request_id' is required".to_owned())
            })?;

        let ok = parse_opt_bool(args, "ok")?.unwrap_or(true);
        let error = parse_opt_string(args, "error")?;
        let reported_path = parse_opt_string(args, "out_path")?;

        let pending = {
            let mut map = self
                .pending_captures
                .lock()
                .map_err(|_| OsrsError::Internal("pending capture lock poisoned".to_owned()))?;
            if let Some(entry) = map.get(request_id)
                && let Some(ref rep) = reported_path
                && !paths_match_allocated(Path::new(rep), &entry.expected_path)
            {
                return Err(OsrsError::InvalidParams(format!(
                    "reported out_path '{rep}' does not match allocated capture path"
                )));
            }
            map.remove(request_id)
        };

        let Some(entry) = pending else {
            return Err(OsrsError::NotFound(format!(
                "no pending screenshot request '{request_id}'"
            )));
        };

        let _ = entry.tx.send(BridgeScreenshotOutcome { ok, error });
        let mut out = Map::new();
        out.insert("accepted".to_owned(), Value::Bool(true));
        out.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
        Ok(out)
    }
}

fn paths_match_allocated(reported: &Path, expected: &Path) -> bool {
    if reported == expected {
        return true;
    }
    match (fs::canonicalize(reported), fs::canonicalize(expected)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn remove_regular_file_best_effort(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let _ = fs::remove_file(path);
    }
}

fn parse_optional_path_value(val: &Value) -> Option<PathBuf> {
    match val {
        Value::String(s) if !s.trim().is_empty() => Some(PathBuf::from(s.trim())),
        _ => None,
    }
}

fn parse_opt_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, OsrsError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(OsrsError::InvalidParams(format!(
            "field '{key}' must be a boolean"
        ))),
    }
}

fn parse_opt_string(args: &Map<String, Value>, key: &str) -> Result<Option<String>, OsrsError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(OsrsError::InvalidParams(format!(
            "field '{key}' must be a string"
        ))),
    }
}

fn parse_nullable_string(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<String>>, OsrsError> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => Ok(Some(Some(s.clone()))),
        Some(_) => Err(OsrsError::InvalidParams(format!(
            "field '{key}' must be a string or null"
        ))),
    }
}

fn parse_opt_u32(args: &Map<String, Value>, key: &str) -> Result<Option<u32>, OsrsError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| OsrsError::InvalidParams(format!("field '{key}' must be a valid u32"))),
        Some(_) => Err(OsrsError::InvalidParams(format!(
            "field '{key}' must be an integer"
        ))),
    }
}

fn parse_nullable_u32(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<u32>>, OsrsError> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(|v| Some(Some(v)))
            .ok_or_else(|| OsrsError::InvalidParams(format!("field '{key}' must be a valid u32"))),
        Some(_) => Err(OsrsError::InvalidParams(format!(
            "field '{key}' must be an integer or null"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::synthetic_png;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn ability_manifest_validates_strictly_with_owo_ctl() -> Result<(), Box<dyn std::error::Error>> {
        let manifest = osrs_ability_manifest();
        manifest.validate()?;
        let names: Vec<&str> = manifest.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, OSRS_TOOL_NAMES);
        assert_eq!(manifest.surfaces.len(), 1);
        assert_eq!(manifest.surfaces[0].surface, "osrs");
        assert!(manifest.surfaces[0].supports_capture);
        assert!(!manifest.surfaces[0].supports_inject);
        let topics: Vec<&str> = manifest.events.iter().map(|e| e.topic.as_str()).collect();
        assert_eq!(
            topics,
            vec![EVENT_CMD_CLOSE, EVENT_CMD_SCREENSHOT, EVENT_SESSION_CHANGED]
        );
        Ok(())
    }

    #[test]
    fn component_manifest_parses_strictly_via_owo_ctl() -> Result<(), Box<dyn std::error::Error>> {
        let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("owo-component.json");
        let bytes = fs::read(&manifest_path)?;
        let parsed = owo_ctl::manifest::parse_component_manifest_bytes(
            &bytes,
            &manifest_path,
            Path::new(env!("CARGO_MANIFEST_DIR")),
            None,
            owo_ctl::manifest::ManifestParseMode::StrictV2,
        )?;
        assert_eq!(parsed.service_id, "osrs");
        assert_eq!(parsed.name.as_deref(), Some("OwO OSRS"));
        assert_eq!(parsed.display_name, "Old School RuneScape (OSRS)");
        let launch = parsed.launch.as_ref().ok_or("missing launch section")?;
        assert!(launch.on_demand);
        assert!(!launch.run_at_load);
        assert_eq!(launch.label.as_deref(), Some("dev.owo.osrsd"));
        assert_eq!(launch.bundle_name.as_deref(), Some("OwO OSRS.app"));
        Ok(())
    }

    #[test]
    fn apply_owod_config_handles_flat_and_nested_overrides_and_clears() {
        let svc = OsrsService::new(LauncherConfig::default());
        let mut flat = Map::new();
        flat.insert("osrs.jre_path".into(), json!("/custom/java"));
        flat.insert("osrs.repo_dir".into(), json!("/custom/repo"));
        svc.apply_owod_config(&flat);
        let snap1 = svc.snapshot_config();
        assert_eq!(snap1.jre_path.as_deref(), Some(Path::new("/custom/java")));
        assert_eq!(snap1.repo_dir.as_deref(), Some(Path::new("/custom/repo")));

        let mut nested = Map::new();
        nested.insert(
            "osrs".into(),
            json!({ "jre_path": null, "play_kit_jar": "/custom/kit.jar" }),
        );
        svc.apply_owod_config(&nested);
        let snap2 = svc.snapshot_config();
        assert!(snap2.jre_path.is_none());
        assert_eq!(
            snap2.play_kit_jar.as_deref(),
            Some(Path::new("/custom/kit.jar"))
        );
    }

    #[tokio::test]
    async fn concurrent_launch_is_idempotent_single_spawn_and_close_when_stopped_is_idempotent()
    -> Result<(), Box<dyn std::error::Error>> {
        let seq = CAPTURE_REQ_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "owo-osrs-svc-idemp-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;

        let spawn_log = root.join("spawns.log");
        let fake_jre = root.join("fake-java");
        let script = format!(
            "#!/bin/sh\necho $$ >> \"{}\"\nwhile true; do sleep 1; done\n",
            spawn_log.display()
        );
        fs::write(&fake_jre, script)?;
        fs::set_permissions(&fake_jre, fs::Permissions::from_mode(0o700))?;

        let rl_home = root.join("runelite");
        let repo_dir = rl_home.join("repository2");
        fs::create_dir_all(&repo_dir)?;
        fs::write(repo_dir.join("client.jar"), b"jar")?;

        let svc = Arc::new(OsrsService::new(LauncherConfig {
            jre_path: Some(fake_jre),
            runelite_home: Some(rl_home),
            repo_dir: Some(repo_dir),
            owo_home: Some(root.join("owo")),
            close_grace: Duration::from_millis(50),
            sigterm_grace: Duration::from_millis(100),
            ..LauncherConfig::default()
        }));

        let closed_idle = svc.handle_call("osrs.close", &Map::new()).await?;
        assert_eq!(closed_idle["already_stopped"], Value::Bool(true));

        let empty = Map::new();
        let (r1, r2, r3, r4) = tokio::join!(
            svc.handle_call("osrs.launch", &empty),
            svc.handle_call("osrs.launch", &empty),
            svc.handle_call("osrs.launch", &empty),
            svc.handle_call("osrs.launch", &empty),
        );
        let results = [r1?, r2?, r3?, r4?];
        let launched_count = results
            .iter()
            .filter(|r| r["launched"] == Value::Bool(true))
            .count();
        assert_eq!(launched_count, 1);
        let pid0 = results[0]["pid"].as_u64().ok_or("missing pid")?;
        assert!(pid0 > 0);
        assert!(results.iter().all(|r| r["pid"].as_u64() == Some(pid0)));

        let closed = svc.handle_call("osrs.close", &Map::new()).await?;
        assert_eq!(closed["closed"], Value::Bool(true));
        let closed_again = svc.handle_call("osrs.close", &Map::new()).await?;
        assert_eq!(closed_again["already_stopped"], Value::Bool(true));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[tokio::test]
    async fn capture_round_trip_validates_png_cleans_bad_auto_files_and_preserves_existing_out_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let seq = CAPTURE_REQ_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "owo-osrs-svc-cap-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;

        let svc = Arc::new(
            OsrsService::new(LauncherConfig {
                owo_home: Some(root.join("owo")),
                ..LauncherConfig::default()
            })
            .with_capture_timeout(Duration::from_millis(250)),
        );
        let (evt_tx, mut evt_rx) = mpsc::channel(16);
        svc.attach_event_sink(evt_tx);

        let mut bs = Map::new();
        bs.insert("bridge_connected".to_owned(), Value::Bool(true));
        bs.insert("docked".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &bs).await?;
        let _ = evt_rx.try_recv();

        // 1. Valid PNG round-trip via `capture` alias.
        let svc_clone = Arc::clone(&svc);
        let cap_task = tokio::spawn(async move { svc_clone.handle_call("capture", &Map::new()).await });

        let cmd_evt = loop {
            let e = evt_rx.recv().await.ok_or("event sink closed")?;
            if e.topic == EVENT_CMD_SCREENSHOT {
                break e;
            }
        };
        let req_id = cmd_evt.payload["request_id"]
            .as_str()
            .ok_or("missing request_id")?
            .to_owned();
        let out_path = cmd_evt.payload["out_path"]
            .as_str()
            .ok_or("missing out_path")?
            .to_owned();
        let png = synthetic_png(800, 600);
        fs::write(&out_path, &png)?;

        let mut ready = Map::new();
        ready.insert("request_id".to_owned(), Value::String(req_id));
        ready.insert("ok".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_screenshot_ready", &ready).await?;

        let cap_res = cap_task.await??;
        assert_eq!(cap_res["width"], Value::from(800));
        assert_eq!(cap_res["height"], Value::from(600));
        assert_eq!(cap_res["display_mode"], Value::String("docked".to_owned()));
        assert_eq!(cap_res["sha256"], Value::String(owo_ctl::sha256_hex(&png)));

        // 2. Corrupt auto-allocated PNG is rejected AND cleaned up from disk.
        let svc_clone2 = Arc::clone(&svc);
        let cap_task2 =
            tokio::spawn(async move { svc_clone2.handle_call("osrs.screenshot", &Map::new()).await });
        let cmd_evt2 = loop {
            let e = evt_rx.recv().await.ok_or("event sink closed")?;
            if e.topic == EVENT_CMD_SCREENSHOT {
                break e;
            }
        };
        let req_id2 = cmd_evt2.payload["request_id"]
            .as_str()
            .ok_or("missing request_id")?
            .to_owned();
        let out_path2 = cmd_evt2.payload["out_path"]
            .as_str()
            .ok_or("missing out_path")?
            .to_owned();
        fs::write(&out_path2, b"not-a-valid-png")?;
        let mut ready2 = Map::new();
        ready2.insert("request_id".to_owned(), Value::String(req_id2));
        ready2.insert("ok".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_screenshot_ready", &ready2).await?;
        assert!(cap_task2.await?.is_err());
        assert!(!Path::new(&out_path2).exists(), "corrupt auto-allocated PNG should be removed");

        // 3. Pre-existing user `--out` PNG is preserved if capture times out.
        let user_png = root.join("keep-me.png");
        fs::write(&user_png, &png)?;
        let mut out_args = Map::new();
        out_args.insert(
            "out_path".to_owned(),
            Value::String(user_png.to_string_lossy().into_owned()),
        );
        assert!(svc.handle_call("osrs.capture", &out_args).await.is_err());
        assert_eq!(fs::read(&user_png)?, png);

        // 4. Detached event sink fails fast with Unavailable (not Timeout).
        svc.on_owod_disconnected();
        let mut bs2 = Map::new();
        bs2.insert("bridge_connected".to_owned(), Value::Bool(true));
        let _ = svc.handle_call("bridge_state", &bs2).await?;
        let err = svc
            .handle_call("osrs.capture", &Map::new())
            .await
            .err()
            .ok_or("expected unavailable error")?;
        assert_eq!(err.code(), owo_ctl::ErrorCode::Unavailable);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
