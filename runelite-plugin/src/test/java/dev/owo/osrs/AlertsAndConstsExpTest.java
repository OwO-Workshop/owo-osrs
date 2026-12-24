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
import java.util.concurrent.atomic.AtomicLong;
import org.junit.jupiter.api.Test;

final class AlertsAndConstsExpTest {
    public static final class BrokenConstsExpMock {
        public boolean isAnyAlertFiring() {
            throw new IllegalStateException("simulated reflective failure");
        }
    }

    @Test
    void notificationCoalescingTruncationFocusClearAndDeduplication() {
        List<JsonObject> sent = new ArrayList<>();
        AtomicLong nowMs = new AtomicLong(1_000L);
        ScheduledExecutorService sched = Executors.newSingleThreadScheduledExecutor();
        try {
            AlertForwarder forwarder = new AlertForwarder(
                sent::add,
                new ConstsExpReflectionHook(Collections::emptyList),
                nowMs::get,
                sched,
                false,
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

            // Notification > 256 chars + control chars -> truncated to <= 256 chars
            String longMsg = "Alert:\u0007\n" + "A".repeat(400);
            forwarder.onNotificationFired(longMsg);
            assertEquals(3, sent.size());
            String reason = sent.get(2).get("attention_reason").getAsString();
            assertTrue(reason.length() <= AlertForwarder.MAX_MESSAGE_CHARS);
            assertFalse(reason.contains("\n"));
            assertFalse(reason.contains("\u0007"));
            assertTrue(sent.get(2).get("needs_attention").getAsBoolean());

            // Rapid second notification within 500ms coalesces instead of emitting immediately
            nowMs.addAndGet(100L);
            forwarder.onNotificationFired("Idle warning 2");
            assertEquals(3, sent.size(), "notification inside 500ms window must coalesce");
            nowMs.addAndGet(450L);
            forwarder.flushDebouncedNotification();
            assertEquals(4, sent.size());
            assertEquals("Idle warning 2", sent.get(3).get("attention_reason").getAsString());

            // Focus / mouse click clears attention and restores World subtitle
            forwarder.onUserInteraction();
            assertEquals(5, sent.size());
            assertFalse(sent.get(4).get("needs_attention").getAsBoolean());
            assertTrue(sent.get(4).get("attention_reason").isJsonNull());
            assertEquals("World 330", sent.get(4).get("subtitle").getAsString());

            // Repeat clear is a deduplicated no-op
            forwarder.onUserInteraction();
            assertEquals(5, sent.size());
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

        // Bridge mutes chimes when unmuted, then restores on disconnect/shutdown
        hook.muteChimesForBridge();
        assertTrue(mockPlugin.soundMuted);
        assertTrue(hook.isMutedByBridge());
        hook.restoreChimes();
        assertFalse(mockPlugin.soundMuted);
        assertFalse(hook.isMutedByBridge());

        // If user already muted chimes, bridge must NOT unmute them on restore
        mockPlugin.soundMuted = true;
        hook.muteChimesForBridge();
        assertFalse(hook.isMutedByBridge());
        hook.restoreChimes();
        assertTrue(mockPlugin.soundMuted, "pre-existing user mute must be preserved");

        // Alert forwarding on GameTick + clear when alert stops
        List<JsonObject> sent = new ArrayList<>();
        AlertForwarder forwarder = new AlertForwarder(sent::add, hook, System::currentTimeMillis, null, false, 0L, 100L);
        forwarder.onConnected();
        int baseCount = sent.size();

        mockPlugin.alertFiring = true;
        mockPlugin.activeLabel = "Low Prayer (12)";
        forwarder.onGameTick();
        assertEquals(baseCount + 1, sent.size());
        assertTrue(sent.get(sent.size() - 1).get("needs_attention").getAsBoolean());
        assertEquals("Low Prayer (12)", sent.get(sent.size() - 1).get("attention_reason").getAsString());

        // Same firing alert on next tick is deduplicated
        forwarder.onGameTick();
        assertEquals(baseCount + 1, sent.size());

        // Alert stops -> clears attention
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
        // Repeated invocations continue to return safely without throwing
        assertFalse(broken.isAnyAlertFiring());
        assertNull(broken.getActiveAlertLabel());
    }
}
