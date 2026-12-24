package dev.owo.osrs;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.constsexp.ConstsExpPlugin;
import com.google.gson.JsonObject;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import org.junit.jupiter.api.Test;

final class AlertsAndConstsExpTest {
    public static final class BrokenConstsExpMock {
        public boolean isAnyAlertFiring() {
            throw new IllegalStateException("simulated reflective failure");
        }
    }

    @Test
    void notificationCoalescingTruncationFocusClearDeduplicationAndDisconnectPayload() {
        List<JsonObject> sent = new ArrayList<>();
        AtomicBoolean sendSucceeds = new AtomicBoolean(true);
        AtomicLong nowMs = new AtomicLong(1_000L);
        ScheduledExecutorService sched = Executors.newSingleThreadScheduledExecutor();
        try {
            AlertForwarder forwarder = new AlertForwarder(
                payload -> {
                    if (!sendSucceeds.get()) {
                        return false;
                    }
                    sent.add(payload);
                    return true;
                },
                new ConstsExpReflectionHook(Collections::emptyList),
                nowMs::get,
                sched,
                500L,
                4242L
            );

            forwarder.onConnected();
            assertEquals(1, sent.size());
            forwarder.onGameStateChanged("LOGGED_IN", 330);
            assertEquals(2, sent.size());
            assertEquals("World 330", sent.get(1).get("subtitle").getAsString());

            // Duplicate identical game state is suppressed
            forwarder.onGameStateChanged("LOGGED_IN", 330);
            assertEquals(2, sent.size(), "identical bridge_state must be deduplicated");

            // Failed send must NOT advance dedup cache
            sendSucceeds.set(false);
            forwarder.onDockedChanged(true);
            assertEquals(2, sent.size());
            sendSucceeds.set(true);
            forwarder.onGameStateChanged("LOGGED_IN", 330);
            assertEquals(3, sent.size(), "retry after failed send must emit");
            assertTrue(sent.get(2).get("docked").getAsBoolean());

            // Notification > 256 chars + control chars -> truncated to <= 256 chars
            String longMsg = "Alert:\u0007\n" + "A".repeat(400);
            forwarder.onNotificationFired(longMsg);
            assertEquals(4, sent.size());
            String reason = sent.get(3).get("attention_reason").getAsString();
            assertTrue(reason.length() <= AlertForwarder.MAX_MESSAGE_CHARS);
            assertFalse(reason.contains("\n"));
            assertFalse(reason.contains("\u0007"));
            assertTrue(sent.get(3).get("needs_attention").getAsBoolean());

            // Rapid second notification within 500ms coalesces instead of emitting immediately
            nowMs.addAndGet(100L);
            forwarder.onNotificationFired("Idle warning 2");
            assertEquals(4, sent.size(), "notification inside 500ms window must coalesce");
            nowMs.addAndGet(450L);
            forwarder.flushDebouncedNotification();
            assertEquals(5, sent.size());
            assertEquals("Idle warning 2", sent.get(4).get("attention_reason").getAsString());

            // Focus / mouse click clears attention and restores World subtitle
            forwarder.onUserInteraction();
            assertEquals(6, sent.size());
            assertFalse(sent.get(5).get("needs_attention").getAsBoolean());
            assertTrue(sent.get(5).get("attention_reason").isJsonNull());
            assertEquals("World 330", sent.get(5).get("subtitle").getAsString());

            // Repeat clear is a deduplicated no-op
            forwarder.onUserInteraction();
            assertEquals(6, sent.size());

            // Disconnect best-effort omits running and pid so owo-osrsd preserves managed-child state
            forwarder.sendDisconnectedBestEffort();
            assertEquals(7, sent.size());
            JsonObject disc = sent.get(6);
            assertFalse(disc.get("bridge_connected").getAsBoolean());
            assertFalse(disc.has("running"), "disconnect payload must omit running");
            assertFalse(disc.has("pid"), "disconnect payload must omit pid");
        } finally {
            sched.shutdownNow();
        }
    }

    @Test
    void reflectiveConstsExpPresentForwardsAlertsAndMutesRestoresChimes() {
        ConstsExpPlugin mockPlugin = new ConstsExpPlugin();
        ConstsExpReflectionHook hook = new ConstsExpReflectionHook(() -> Collections.singletonList(mockPlugin));

        assertTrue(hook.isAvailable());
        assertFalse(hook.isExternalSoundMuted());

        hook.muteChimesForBridge();
        assertTrue(mockPlugin.soundMuted);
        assertTrue(hook.isMutedByBridge());
        hook.restoreChimes();
        assertFalse(mockPlugin.soundMuted);
        assertFalse(hook.isMutedByBridge());

        // Pre-existing user mute must be preserved
        mockPlugin.soundMuted = true;
        hook.muteChimesForBridge();
        assertFalse(hook.isMutedByBridge());
        hook.restoreChimes();
        assertTrue(mockPlugin.soundMuted, "pre-existing user mute must be preserved");

        List<JsonObject> sent = new ArrayList<>();
        AlertForwarder forwarder = new AlertForwarder(
            payload -> {
                sent.add(payload);
                return true;
            },
            hook,
            System::currentTimeMillis,
            null,
            0L,
            100L
        );
        forwarder.onConnected();
        int baseCount = sent.size();

        mockPlugin.alertFiring = true;
        mockPlugin.activeLabel = "Low Prayer (12)";
        forwarder.onGameTick();
        assertEquals(baseCount + 1, sent.size());
        assertTrue(sent.get(sent.size() - 1).get("needs_attention").getAsBoolean());
        assertEquals("Low Prayer (12)", sent.get(sent.size() - 1).get("attention_reason").getAsString());

        forwarder.onGameTick();
        assertEquals(baseCount + 1, sent.size());

        mockPlugin.alertFiring = false;
        mockPlugin.activeLabel = null;
        forwarder.onGameTick();
        assertEquals(baseCount + 2, sent.size());
        assertFalse(sent.get(sent.size() - 1).get("needs_attention").getAsBoolean());
    }

    @Test
    void reflectiveConstsExpAbsentAndBrokenAreSafeWithOneShotWarnLog() {
        ConstsExpReflectionHook absent = new ConstsExpReflectionHook(Collections::emptyList);
        assertFalse(absent.isAvailable());
        assertFalse(absent.isAnyAlertFiring());
        assertNull(absent.getActiveAlertLabel());
        absent.muteChimesForBridge();
        absent.restoreChimes();
        assertFalse(absent.wasWarnLogged());

        ConstsExpReflectionHook broken = new ConstsExpReflectionHook(
            () -> Collections.singletonList(new BrokenConstsExpMock()),
            BrokenConstsExpMock.class.getName()
        );
        assertTrue(broken.isAvailable());
        assertFalse(broken.isAnyAlertFiring());
        assertTrue(broken.wasWarnLogged(), "reflective failure should log one-shot warning");
        assertFalse(broken.isAnyAlertFiring());
        assertNull(broken.getActiveAlertLabel());
    }
}
