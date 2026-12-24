package dev.owo.osrs;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.awt.Frame;
import java.awt.Rectangle;
import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import net.runelite.client.ui.ContainableFrame;
import org.junit.jupiter.api.Test;

final class StageDockControllerTest {
    private static final class MockFrameAdapter implements FrameAdapter {
        Rectangle bounds = new Rectangle(0, 0, 765, 503);
        boolean alwaysOnTop = false;
        int extendedState = Frame.NORMAL;
        ContainableFrame.Mode containedMode = ContainableFrame.Mode.ALWAYS;
        final List<String> calls = new ArrayList<>();
        final AtomicInteger setBoundsCalls = new AtomicInteger();

        @Override
        public Rectangle getBounds() {
            return new Rectangle(bounds);
        }

        @Override
        public void setBounds(Rectangle b) {
            bounds = new Rectangle(b);
            setBoundsCalls.incrementAndGet();
            calls.add("setBounds:" + b.x + "," + b.y + "," + b.width + "," + b.height);
        }

        @Override
        public boolean isAlwaysOnTop() {
            return alwaysOnTop;
        }

        @Override
        public void setAlwaysOnTop(boolean value) {
            alwaysOnTop = value;
            calls.add("setAlwaysOnTop:" + value);
        }

        @Override
        public int getExtendedState() {
            return extendedState;
        }

        @Override
        public void setExtendedState(int state) {
            extendedState = state;
            calls.add("setExtendedState:" + state);
        }

        @Override
        public void toFront() {
            calls.add("toFront");
        }

        @Override
        public void toBack() {
            calls.add("toBack");
        }

        @Override
        public ContainableFrame.Mode getContainedInScreen() {
            return containedMode;
        }

        @Override
        public void setContainedInScreen(ContainableFrame.Mode mode) {
            containedMode = mode;
            calls.add("setContainedInScreen:" + mode);
        }

        @Override
        public void dispatchWindowClosing() {
            calls.add("dispatchWindowClosing");
        }
    }

    @Test
    void frameAdapterInterfaceForbidsDisposeSetUndecoratedAndSetVisible() {
        for (Method m : FrameAdapter.class.getMethods()) {
            String name = m.getName();
            assertFalse("dispose".equals(name), "FrameAdapter must never expose dispose()");
            assertFalse("setUndecorated".equals(name), "FrameAdapter must never expose setUndecorated()");
            assertFalse("setVisible".equals(name), "FrameAdapter must never expose setVisible()");
        }
    }

    @Test
    void threeStateMachineCoversDockFrontParkBackReleaseTopModalOverlayAndStageRemoval() {
        MockFrameAdapter frame = new MockFrameAdapter();
        frame.extendedState = Frame.ICONIFIED | Frame.MAXIMIZED_HORIZ;
        AtomicBoolean reportedDocked = new AtomicBoolean(false);
        ScheduledExecutorService sched = Executors.newSingleThreadScheduledExecutor();
        try {
            StageDockController ctrl = new StageDockController(
                () -> frame,
                Runnable::run,
                sched,
                false,
                () -> 1080,
                reportedDocked::set,
                0L
            );

            // 1. DOCK_FRONT: de-iconifies, saves ALWAYS -> NEVER, sets bounds, alwaysOnTop=true, toFront
            ctrl.applyStageNow(new StageSnapshot(
                true, false, true, true, false, true,
                100, 120, 900, 650,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertEquals(StageDockController.DockState.DOCK_FRONT, ctrl.getLastState());
            assertTrue(ctrl.isDocked());
            assertTrue(reportedDocked.get());
            assertEquals(ContainableFrame.Mode.NEVER, frame.containedMode);
            assertEquals(Frame.MAXIMIZED_HORIZ, frame.extendedState, "ICONIFIED bit must be cleared");
            assertEquals(new Rectangle(100, 120, 900, 650), frame.bounds);
            assertTrue(frame.alwaysOnTop);
            assertTrue(frame.calls.contains("toFront"));

            // 2. RELEASE_TOP via modalOverlayOpen: releases alwaysOnTop
            ctrl.applyStageNow(new StageSnapshot(
                true, false, true, true, true, true,
                100, 120, 900, 650,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertEquals(StageDockController.DockState.RELEASE_TOP, ctrl.getLastState());
            assertFalse(frame.alwaysOnTop);

            // Re-dock then test nativeFullscreen, !muxFrontmost, !muxVisible
            ctrl.applyStageNow(new StageSnapshot(
                true, false, true, true, false, true,
                100, 120, 900, 650,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertTrue(frame.alwaysOnTop);

            ctrl.applyStageNow(new StageSnapshot(
                true, true, true, true, false, true,
                100, 120, 900, 650,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertFalse(frame.alwaysOnTop);

            // 3. PARK_BACK (!selected): releases alwaysOnTop and calls toBack()
            ctrl.applyStageNow(new StageSnapshot(
                true, false, true, true, false, true,
                100, 120, 900, 650,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertTrue(frame.alwaysOnTop);
            ctrl.applyStageNow(new StageSnapshot(
                true, false, true, true, false, false,
                100, 120, 900, 650,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertEquals(StageDockController.DockState.PARK_BACK, ctrl.getLastState());
            assertFalse(frame.alwaysOnTop);
            assertFalse(ctrl.isDocked());
            assertFalse(reportedDocked.get());
            assertTrue(frame.calls.contains("toBack"));

            // 4. Re-dock then mux.stage removed -> undock & restore ContainableFrame.Mode.ALWAYS
            ctrl.applyStageNow(new StageSnapshot(
                true, false, true, true, false, true,
                100, 120, 900, 650,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertTrue(frame.alwaysOnTop);
            assertEquals(ContainableFrame.Mode.NEVER, frame.containedMode);

            ctrl.onStageRemoved();
            assertEquals(StageDockController.DockState.UNDOCKED, ctrl.getLastState());
            assertFalse(frame.alwaysOnTop);
            assertFalse(ctrl.isDocked());
            assertEquals(ContainableFrame.Mode.ALWAYS, frame.containedMode, "saved Mode must be restored");
        } finally {
            sched.shutdownNow();
        }
    }

    @Test
    void jitterDeadbandSkipsOnePointDeltasAndCoalescesRapidDragUpdates() throws Exception {
        MockFrameAdapter frame = new MockFrameAdapter();
        ScheduledExecutorService sched = Executors.newSingleThreadScheduledExecutor();
        try {
            StageDockController ctrl = new StageDockController(
                () -> frame,
                Runnable::run,
                sched,
                false,
                () -> 1080,
                null,
                16L
            );

            // Initial apply directly
            ctrl.applyStageNow(new StageSnapshot(
                true, false, true, true, false, true,
                200, 200, 800, 600,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertEquals(1, frame.setBoundsCalls.get());

            // <= 1pt jitter in every axis MUST be skipped
            ctrl.applyStageNow(new StageSnapshot(
                true, false, true, true, false, true,
                201, 199, 801, 599,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertEquals(1, frame.setBoundsCalls.get(), "<= 1pt delta must not trigger setBounds");

            // 2pt delta triggers setBounds
            ctrl.applyStageNow(new StageSnapshot(
                true, false, true, true, false, true,
                202, 200, 800, 600,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            ));
            assertEquals(2, frame.setBoundsCalls.get());

            // 16ms coalescing: burst of 15 rapid drag frames collapses to 1 final setBounds
            int beforeBurst = frame.setBoundsCalls.get();
            for (int i = 1; i <= 15; i++) {
                ctrl.onStageUpdate(new StageSnapshot(
                    true, false, true, true, false, true,
                    202 + i * 10, 200, 800, 600,
                    StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                    null
                ));
            }
            Thread.sleep(60L);
            assertEquals(beforeBurst + 1, frame.setBoundsCalls.get(), "rapid burst must coalesce to 1 apply");
            assertEquals(new Rectangle(352, 200, 800, 600), frame.bounds);
        } finally {
            sched.shutdownNow();
        }
    }
}
