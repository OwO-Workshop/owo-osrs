// SPDX-License-Identifier: Apache-2.0

//! Compact `osrs.session` `StateTable` model (`<= 4_096` B JSON) and lifecycle FSM.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Canonical `owod` service identifier.
pub const OSRS_SERVICE_ID: &str = "osrs";

/// Canonical `owod` `StateTable` key for the local OSRS session.
pub const OSRS_SESSION_STATE_KEY: &str = "osrs.session";

/// Canonical session identifier published in `osrs.session`.
pub const OSRS_SESSION_ID: &str = "osrs:main";

/// Canonical human title published in `osrs.session`.
pub const OSRS_SESSION_TITLE: &str = "Old School RuneScape";

/// Hard upper bound for serialized `osrs.session` JSON (`4 KiB`, `SPEC.md` §6.8).
pub const OSRS_STATE_MAX_BYTES: usize = owo_ctl::MAX_STATE_PAYLOAD_BYTES;

const MAX_SUBTITLE_BYTES: usize = 256;
const MAX_ATTENTION_REASON_BYTES: usize = 256;
const MAX_GAME_STATE_BYTES: usize = 64;

/// Lifecycle state of the managed local RuneLite process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionLifecycleState {
    Stopped,
    Launching,
    Running,
    Stopping,
    Error,
}

/// Optional fields reported by the in-process RuneLite bridge (`bridge_state`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeStateUpdate {
    pub bridge_connected: Option<bool>,
    pub subtitle: Option<String>,
    pub needs_attention: Option<bool>,
    pub attention_reason: Option<Option<String>>,
    pub game_state: Option<Option<String>>,
    pub world: Option<Option<u32>>,
    pub docked: Option<bool>,
    pub pid: Option<u32>,
    pub running: Option<bool>,
}

/// Live `osrs.session` payload published to `owod` `StateTable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsrsSessionState {
    pub session_id: String,
    pub title: String,
    pub service_id: String,
    pub pid: u32,
    pub running: bool,
    pub bridge_connected: bool,
    pub state: SessionLifecycleState,
    pub subtitle: String,
    pub needs_attention: bool,
    pub attention_reason: Option<String>,
    pub game_state: Option<String>,
    pub world: Option<u32>,
    pub docked: bool,
    pub updated_at_unix_ms: u64,
}

impl Default for OsrsSessionState {
    fn default() -> Self {
        Self::stopped(0)
    }
}

impl OsrsSessionState {
    /// Creates an initial stopped session state with the given timestamp.
    #[must_use]
    pub fn stopped(now_unix_ms: u64) -> Self {
        Self {
            session_id: OSRS_SESSION_ID.to_owned(),
            title: OSRS_SESSION_TITLE.to_owned(),
            service_id: OSRS_SERVICE_ID.to_owned(),
            pid: 0,
            running: false,
            bridge_connected: false,
            state: SessionLifecycleState::Stopped,
            subtitle: String::new(),
            needs_attention: false,
            attention_reason: None,
            game_state: None,
            world: None,
            docked: false,
            updated_at_unix_ms: now_unix_ms,
        }
    }

    /// Transitions into `launching` before spawning the RuneLite JRE.
    pub fn on_launching(&mut self, now_unix_ms: u64) {
        self.state = SessionLifecycleState::Launching;
        self.running = false;
        self.pid = 0;
        self.bridge_connected = false;
        self.docked = false;
        self.needs_attention = false;
        self.attention_reason = None;
        self.game_state = None;
        self.world = None;
        self.subtitle = "Launching RuneLite...".to_owned();
        self.updated_at_unix_ms = now_unix_ms;
    }

    /// Transitions into `running` after spawning the child process.
    pub fn on_running(&mut self, pid: u32, now_unix_ms: u64) {
        self.pid = pid;
        self.running = true;
        self.state = SessionLifecycleState::Running;
        if self.subtitle == "Launching RuneLite..." {
            self.subtitle.clear();
        }
        self.updated_at_unix_ms = now_unix_ms;
    }

    /// Transitions into `stopping` while waiting for graceful / PGID shutdown.
    pub fn on_stopping(&mut self, now_unix_ms: u64) {
        self.state = SessionLifecycleState::Stopping;
        self.subtitle = "Closing RuneLite...".to_owned();
        self.updated_at_unix_ms = now_unix_ms;
    }

    /// Transitions into `stopped` after the managed process exits cleanly or is closed.
    pub fn on_stopped(&mut self, now_unix_ms: u64) {
        self.pid = 0;
        self.running = false;
        self.bridge_connected = false;
        self.state = SessionLifecycleState::Stopped;
        self.subtitle.clear();
        self.needs_attention = false;
        self.attention_reason = None;
        self.game_state = None;
        self.world = None;
        self.docked = false;
        self.updated_at_unix_ms = now_unix_ms;
    }

    /// Clears transient bridge-owned fields when the bridge or `owod` session disconnects.
    pub fn on_bridge_disconnected(&mut self, has_managed_child: bool, now_unix_ms: u64) {
        self.bridge_connected = false;
        self.docked = false;
        self.world = None;
        self.game_state = None;
        self.needs_attention = false;
        self.attention_reason = None;
        self.subtitle.clear();
        if !has_managed_child {
            self.pid = 0;
            self.running = false;
            if self.state == SessionLifecycleState::Running {
                self.state = SessionLifecycleState::Stopped;
            }
        }
        self.updated_at_unix_ms = now_unix_ms;
    }

    /// Transitions into `error` when launch fails.
    pub fn on_error(&mut self, detail: &str, now_unix_ms: u64) {
        self.pid = 0;
        self.running = false;
        self.bridge_connected = false;
        self.state = SessionLifecycleState::Error;
        self.subtitle = truncate_utf8(detail, MAX_SUBTITLE_BYTES);
        self.needs_attention = true;
        self.attention_reason = Some(truncate_utf8(detail, MAX_ATTENTION_REASON_BYTES));
        self.game_state = None;
        self.world = None;
        self.docked = false;
        self.updated_at_unix_ms = now_unix_ms;
    }

    /// Applies an incremental update pushed by the in-process RuneLite bridge.
    pub fn apply_bridge_update(
        &mut self,
        update: BridgeStateUpdate,
        has_managed_child: bool,
        now_unix_ms: u64,
    ) {
        if let Some(connected) = update.bridge_connected {
            if !connected {
                self.on_bridge_disconnected(has_managed_child, now_unix_ms);
            } else {
                self.bridge_connected = true;
            }
        }
        if let Some(running) = update.running {
            self.running = running;
            if running
                && matches!(
                    self.state,
                    SessionLifecycleState::Stopped
                        | SessionLifecycleState::Launching
                        | SessionLifecycleState::Error
                )
            {
                self.state = SessionLifecycleState::Running;
            } else if !running && !has_managed_child {
                self.pid = 0;
                self.bridge_connected = false;
                self.docked = false;
                self.world = None;
                self.game_state = None;
                self.needs_attention = false;
                self.attention_reason = None;
                self.subtitle.clear();
                self.state = SessionLifecycleState::Stopped;
            }
        }
        if let Some(pid) = update.pid
            && pid > 0
        {
            self.pid = pid;
        }
        if let Some(subtitle) = update.subtitle {
            self.subtitle = truncate_utf8(&subtitle, MAX_SUBTITLE_BYTES);
        }
        if let Some(needs_attention) = update.needs_attention {
            self.needs_attention = needs_attention;
        }
        if let Some(reason_opt) = update.attention_reason {
            self.attention_reason = reason_opt
                .map(|r| truncate_utf8(&r, MAX_ATTENTION_REASON_BYTES))
                .filter(|r| !r.is_empty());
        }
        if !self.needs_attention {
            self.attention_reason = None;
        }
        if let Some(game_state_opt) = update.game_state {
            self.game_state = game_state_opt
                .map(|g| truncate_utf8(&g, MAX_GAME_STATE_BYTES))
                .filter(|g| !g.is_empty());
        }
        if let Some(world_opt) = update.world {
            self.world = world_opt;
        }
        if let Some(docked) = update.docked {
            self.docked = docked;
        }
        if self.bridge_connected
            && matches!(
                self.state,
                SessionLifecycleState::Stopped
                    | SessionLifecycleState::Launching
                    | SessionLifecycleState::Error
            )
        {
            self.running = true;
            self.state = SessionLifecycleState::Running;
        }
        self.updated_at_unix_ms = now_unix_ms;
    }

    /// Serializes this state into a JSON object strictly bounded to `<= OSRS_STATE_MAX_BYTES`.
    /// Because variable strings are capped at 256 + 256 + 64 UTF-8 bytes with control chars
    /// stripped, the serialized object is structurally well below the 4 KiB wire cap.
    #[must_use]
    pub fn to_bounded_json_map(&self) -> Map<String, Value> {
        let mut bounded = self.clone();
        bounded.subtitle = truncate_utf8(&bounded.subtitle, MAX_SUBTITLE_BYTES);
        bounded.attention_reason = bounded
            .attention_reason
            .as_deref()
            .map(|s| truncate_utf8(s, MAX_ATTENTION_REASON_BYTES))
            .filter(|s| !s.is_empty());
        bounded.game_state = bounded
            .game_state
            .as_deref()
            .map(|s| truncate_utf8(s, MAX_GAME_STATE_BYTES))
            .filter(|s| !s.is_empty());

        match serde_json::to_value(&bounded) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        }
    }
}

/// Returns the current UNIX timestamp in milliseconds.
#[must_use]
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Strips control bytes (except space) and truncates safely at a UTF-8 char boundary.
#[must_use]
pub fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    let cleaned: String = input
        .chars()
        .filter(|&c| c == ' ' || (!c.is_control() && c != '\u{7f}'))
        .collect();
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let mut end = max_bytes;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_matches_wire_contract() {
        let state = OsrsSessionState::stopped(1_700_000_000_000);
        let map = state.to_bounded_json_map();
        assert_eq!(map["session_id"], Value::String("osrs:main".to_owned()));
        assert_eq!(
            map["title"],
            Value::String("Old School RuneScape".to_owned())
        );
        assert_eq!(map["service_id"], Value::String("osrs".to_owned()));
        assert_eq!(map["pid"], Value::from(0));
        assert_eq!(map["running"], Value::Bool(false));
        assert_eq!(map["bridge_connected"], Value::Bool(false));
        assert_eq!(map["state"], Value::String("stopped".to_owned()));
        assert_eq!(map["subtitle"], Value::String(String::new()));
        assert_eq!(map["needs_attention"], Value::Bool(false));
        assert_eq!(map["attention_reason"], Value::Null);
        assert_eq!(map["game_state"], Value::Null);
        assert_eq!(map["world"], Value::Null);
        assert_eq!(map["docked"], Value::Bool(false));
        assert_eq!(map["updated_at_unix_ms"], Value::from(1_700_000_000_000u64));
    }

    #[test]
    fn fsm_transitions_and_bridge_updates() {
        let mut s = OsrsSessionState::stopped(10);
        s.on_error("previous launch failed", 15);
        assert_eq!(s.state, SessionLifecycleState::Error);

        // External bridge connect transitions cleanly out of Error into Running.
        s.apply_bridge_update(
            BridgeStateUpdate {
                bridge_connected: Some(true),
                subtitle: Some("World 330 - GE".to_owned()),
                needs_attention: Some(false),
                attention_reason: Some(Some("ignored when needs_attention is false".to_owned())),
                game_state: Some(Some("LOGGED_IN".to_owned())),
                world: Some(Some(330)),
                docked: Some(true),
                pid: Some(4242),
                running: None,
            },
            false,
            40,
        );
        assert_eq!(s.state, SessionLifecycleState::Running);
        assert!(s.running);
        assert!(s.bridge_connected);
        assert!(s.docked);
        assert_eq!(s.world, Some(330));
        assert!(!s.needs_attention);
        assert!(s.attention_reason.is_none());

        // Bridge disconnect without managed child clears transient fields and stops session.
        s.apply_bridge_update(
            BridgeStateUpdate {
                bridge_connected: Some(false),
                running: Some(false),
                ..BridgeStateUpdate::default()
            },
            false,
            50,
        );
        assert_eq!(s.state, SessionLifecycleState::Stopped);
        assert!(!s.running);
        assert!(!s.bridge_connected);
        assert_eq!(s.pid, 0);
        assert!(s.world.is_none());
        assert!(s.game_state.is_none());
    }

    #[test]
    fn serialized_state_always_fits_within_4096_bytes_for_oversized_utf8_inputs() {
        for mult in [1usize, 10, 100, 1000] {
            let mut s = OsrsSessionState::stopped(99);
            let big = "⚔️".repeat(mult * 100);
            s.apply_bridge_update(
                BridgeStateUpdate {
                    bridge_connected: Some(true),
                    subtitle: Some(big.clone()),
                    needs_attention: Some(true),
                    attention_reason: Some(Some(big.clone())),
                    game_state: Some(Some(big)),
                    world: Some(Some(301)),
                    docked: Some(true),
                    pid: Some(9999),
                    running: Some(true),
                },
                true,
                100,
            );
            let map = s.to_bounded_json_map();
            let bytes = serde_json::to_vec(&map).unwrap_or_default();
            assert!(!bytes.is_empty());
            assert!(
                bytes.len() <= OSRS_STATE_MAX_BYTES,
                "serialized osrs.session exceeded {} bytes: {}",
                OSRS_STATE_MAX_BYTES,
                bytes.len()
            );
        }
    }
}
