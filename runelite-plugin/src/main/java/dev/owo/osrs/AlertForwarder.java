package dev.owo.osrs;

import com.google.gson.JsonNull;
import com.google.gson.JsonObject;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.function.LongSupplier;
import java.util.function.Predicate;

/**
 * Forwards ordered, deduplicated {@code bridge_state} updates (attention badge, subtitle,
 * game state, world, docked) from RuneLite {@code NotificationFired}, {@code GameStateChanged},
 * {@code GameTick} (optional reflective {@code ConstsExpPlugin}), and user focus/click clears.
 */
public final class AlertForwarder {
    public static final int MAX_MESSAGE_CHARS = 256;
    public static final long NOTIFICATION_DEBOUNCE_MS = 500L;

    private final Predicate<JsonObject> stateSender;
    private final ConstsExpReflectionHook constsExpHook;
    private final LongSupplier clockMs;
    private final ScheduledExecutorService scheduler;
    private final long debounceMs;
    private final long pid;

    private final Object lock = new Object();
    private boolean bridgeConnected = false;
    private boolean closed = false;
    private boolean docked = false;
    private String gameState = null;
    private Integer world = null;
    private String subtitle = "";
    private boolean needsAttention = false;
    private String attentionReason = null;
    private boolean constsExpAlertActive = false;

    private long lastNotificationSentMs = Long.MIN_VALUE / 4;
    private ScheduledFuture<?> pendingDebounceFuture;
    private String lastSentJson = null;

    public AlertForwarder(
        Predicate<JsonObject> stateSender,
        ConstsExpReflectionHook constsExpHook,
        LongSupplier clockMs,
        ScheduledExecutorService scheduler,
        long debounceMs,
        long pid
    ) {
        this.stateSender = stateSender;
        this.constsExpHook = constsExpHook;
        this.clockMs = clockMs;
        this.scheduler = scheduler;
        this.debounceMs = Math.max(0L, debounceMs);
        this.pid = Math.max(1L, pid);
    }

    public void onConnected() {
        synchronized (lock) {
            bridgeConnected = true;
            lastSentJson = null;
            emitDedupLocked();
        }
    }

    public void onDisconnected() {
        synchronized (lock) {
            bridgeConnected = false;
            docked = false;
            lastSentJson = null;
            cancelDebounceLocked();
        }
    }

    public void invalidateDedup() {
        synchronized (lock) {
            lastSentJson = null;
        }
    }

    /**
     * Emits a best-effort disconnect update omitting {@code running} and {@code pid} so
     * {@code owo-osrsd}'s {@code on_bridge_disconnected} preserves managed-child lifecycle accurately.
     */
    public void sendDisconnectedBestEffort() {
        synchronized (lock) {
            bridgeConnected = false;
            docked = false;
            needsAttention = false;
            attentionReason = null;
            subtitle = "";
            cancelDebounceLocked();
            JsonObject args = new JsonObject();
            args.addProperty("bridge_connected", false);
            args.addProperty("docked", false);
            args.addProperty("needs_attention", false);
            args.add("attention_reason", JsonNull.INSTANCE);
            args.addProperty("subtitle", "");
            lastSentJson = null;
            stateSender.test(args);
        }
    }

    public void onDockedChanged(boolean nextDocked) {
        synchronized (lock) {
            if (this.docked == nextDocked) {
                return;
            }
            this.docked = nextDocked;
            emitDedupLocked();
        }
    }

    public void onGameStateChanged(String nextGameState, Integer nextWorld) {
        synchronized (lock) {
            this.gameState = nextGameState != null ? sanitizeAndTruncate(nextGameState, 64) : null;
            this.world = (nextWorld != null && nextWorld > 0) ? nextWorld : null;
            if (!needsAttention) {
                this.subtitle = defaultSubtitleLocked();
            }
            emitDedupLocked();
        }
    }

    /**
     * Handles {@code NotificationFired}: truncates to {@code <= 256} chars, sets
     * {@code needs_attention = true}, and coalesces bursts within {@code 500ms}.
     */
    public void onNotificationFired(String rawMessage) {
        String sanitized = sanitizeAndTruncate(rawMessage, MAX_MESSAGE_CHARS);
        if (sanitized.isEmpty()) {
            sanitized = "OSRS notification";
        }
        synchronized (lock) {
            if (closed) {
                return;
            }
            this.needsAttention = true;
            this.attentionReason = sanitized;
            this.subtitle = sanitized;
            this.constsExpAlertActive = false;

            long now = clockMs.getAsLong();
            long elapsed = now - lastNotificationSentMs;
            if (debounceMs == 0L || elapsed >= debounceMs) {
                cancelDebounceLocked();
                lastNotificationSentMs = now;
                emitDedupLocked();
            } else if (pendingDebounceFuture == null && scheduler != null) {
                long remaining = Math.max(1L, debounceMs - elapsed);
                try {
                    pendingDebounceFuture = scheduler.schedule(
                        this::flushDebouncedNotification,
                        remaining,
                        TimeUnit.MILLISECONDS
                    );
                } catch (RejectedExecutionException ignored) {
                    // Scheduler shutting down.
                }
            }
        }
    }

    /** Flushes any coalesced notification update immediately. */
    public void flushDebouncedNotification() {
        synchronized (lock) {
            pendingDebounceFuture = null;
            lastNotificationSentMs = clockMs.getAsLong();
            emitDedupLocked();
        }
    }

    /** Polls optional reflective {@code ConstsExpPlugin} alert state on {@code GameTick}. */
    public void onGameTick() {
        if (constsExpHook == null || !constsExpHook.isAvailable()) {
            return;
        }
        boolean firing = constsExpHook.isAnyAlertFiring();
        String rawLabel = firing ? constsExpHook.getActiveAlertLabel() : null;
        synchronized (lock) {
            if (firing) {
                String label = sanitizeAndTruncate(rawLabel, MAX_MESSAGE_CHARS);
                if (label.isEmpty()) {
                    label = "ConstsExp alert";
                }
                this.constsExpAlertActive = true;
                this.needsAttention = true;
                this.attentionReason = label;
                this.subtitle = label;
                emitDedupLocked();
            } else if (constsExpAlertActive) {
                this.constsExpAlertActive = false;
                this.needsAttention = false;
                this.attentionReason = null;
                this.subtitle = defaultSubtitleLocked();
                emitDedupLocked();
            }
        }
    }

    /** Clears {@code needs_attention} when the user focuses or clicks the RuneLite window. */
    public void onUserInteraction() {
        synchronized (lock) {
            cancelDebounceLocked();
            if (!needsAttention && attentionReason == null) {
                return;
            }
            this.needsAttention = false;
            this.attentionReason = null;
            this.constsExpAlertActive = false;
            this.subtitle = defaultSubtitleLocked();
            emitDedupLocked();
        }
    }

    public static String sanitizeAndTruncate(String raw, int maxChars) {
        if (raw == null || raw.isEmpty() || maxChars <= 0) {
            return "";
        }
        StringBuilder sb = new StringBuilder(Math.min(raw.length(), maxChars));
        for (int i = 0; i < raw.length(); ) {
            int cp = raw.codePointAt(i);
            int charCount = Character.charCount(cp);
            i += charCount;
            if (cp == ' ' || (!Character.isISOControl(cp) && cp != 0x7f)) {
                if (sb.length() + charCount > maxChars) {
                    break;
                }
                sb.appendCodePoint(cp);
            }
        }
        return sb.toString().trim();
    }

    public void shutdown() {
        synchronized (lock) {
            closed = true;
            cancelDebounceLocked();
        }
    }

    /** Emits under {@code lock} so updates stay strictly ordered and dedup only advances on send success. */
    private void emitDedupLocked() {
        if (!bridgeConnected) {
            return;
        }
        JsonObject payload = buildPayloadLocked();
        String encoded = OwoCtlFrameCodec.toJson(payload);
        if (encoded.equals(lastSentJson)) {
            return;
        }
        if (stateSender.test(payload)) {
            lastSentJson = encoded;
        }
    }

    private JsonObject buildPayloadLocked() {
        JsonObject args = new JsonObject();
        args.addProperty("bridge_connected", true);
        args.addProperty("running", true);
        args.addProperty("pid", pid);
        args.addProperty("docked", docked);
        args.addProperty("subtitle", subtitle != null ? subtitle : "");
        args.addProperty("needs_attention", needsAttention);
        if (attentionReason != null && !attentionReason.isEmpty()) {
            args.addProperty("attention_reason", attentionReason);
        } else {
            args.add("attention_reason", JsonNull.INSTANCE);
        }
        if (gameState != null && !gameState.isEmpty()) {
            args.addProperty("game_state", gameState);
        } else {
            args.add("game_state", JsonNull.INSTANCE);
        }
        if (world != null && world > 0) {
            args.addProperty("world", world);
        } else {
            args.add("world", JsonNull.INSTANCE);
        }
        return args;
    }

    private String defaultSubtitleLocked() {
        if (world != null && world > 0 && "LOGGED_IN".equals(gameState)) {
            return "World " + world;
        }
        return "";
    }

    private void cancelDebounceLocked() {
        if (pendingDebounceFuture != null) {
            pendingDebounceFuture.cancel(false);
            pendingDebounceFuture = null;
        }
    }
}
