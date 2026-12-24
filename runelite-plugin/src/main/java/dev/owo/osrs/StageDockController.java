package dev.owo.osrs;

import java.awt.Frame;
import java.awt.Rectangle;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Consumer;
import java.util.function.IntSupplier;
import java.util.function.Supplier;
import net.runelite.client.ui.ContainableFrame;

/**
 * Zero-TCC 3-state {@code JFrame} docking controller synchronized with {@code mux.stage}:
 * <ul>
 *   <li>{@link DockState#RELEASE_TOP}: releases {@code alwaysOnTop} when undocked, fullscreen,
 *       unfocused, hidden, or under a modal overlay.</li>
 *   <li>{@link DockState#DOCK_FRONT}: disables screen containment, de-iconifies, moves/resizes
 *       (with {@code <= 1pt} jitter deadband), enables {@code alwaysOnTop}, and calls {@code toFront()}.</li>
 *   <li>{@link DockState#PARK_BACK}: releases {@code alwaysOnTop} and calls {@code toBack()} so OSRS
 *       keeps rendering at full speed for instant tab switches and {@code DrawManager} screenshots.</li>
 * </ul>
 */
public final class StageDockController {
    public static final long COALESCE_DELAY_MS = 16L;
    public static final int JITTER_DEADBAND_PT = 1;

    public enum DockState {
        UNDOCKED,
        RELEASE_TOP,
        DOCK_FRONT,
        PARK_BACK
    }

    private final Supplier<FrameAdapter> frameSupplier;
    private final Consumer<Runnable> edtDispatcher;
    private final ScheduledExecutorService scheduler;
    private final boolean ownsScheduler;
    private final IntSupplier primaryDisplayHeightSupplier;
    private final Consumer<Boolean> dockedListener;
    private final long coalesceDelayMs;

    private final AtomicReference<StageSnapshot> pendingSnapshot = new AtomicReference<>();
    private final AtomicBoolean coalesceScheduled = new AtomicBoolean(false);
    private final AtomicReference<ScheduledFuture<?>> pendingFuture = new AtomicReference<>();

    private final Object stateLock = new Object();
    private ContainableFrame.Mode savedContainedMode;
    private DockState lastState = DockState.UNDOCKED;
    private boolean docked = false;

    public StageDockController(
        Supplier<FrameAdapter> frameSupplier,
        Consumer<Runnable> edtDispatcher,
        Consumer<Boolean> dockedListener
    ) {
        this(
            frameSupplier,
            edtDispatcher,
            createDaemonScheduler(),
            true,
            StageCoordinateConverter::detectPrimaryDisplayHeight,
            dockedListener,
            COALESCE_DELAY_MS
        );
    }

    public StageDockController(
        Supplier<FrameAdapter> frameSupplier,
        Consumer<Runnable> edtDispatcher,
        ScheduledExecutorService scheduler,
        boolean ownsScheduler,
        IntSupplier primaryDisplayHeightSupplier,
        Consumer<Boolean> dockedListener,
        long coalesceDelayMs
    ) {
        this.frameSupplier = frameSupplier;
        this.edtDispatcher = edtDispatcher;
        this.scheduler = scheduler;
        this.ownsScheduler = ownsScheduler;
        this.primaryDisplayHeightSupplier = primaryDisplayHeightSupplier;
        this.dockedListener = dockedListener != null ? dockedListener : ignored -> {};
        this.coalesceDelayMs = Math.max(0L, coalesceDelayMs);
    }

    /** Coalesces rapid drag/resize {@code mux.stage} updates on a 16ms window before applying on the EDT. */
    public void onStageUpdate(StageSnapshot snapshot) {
        if (snapshot == null) {
            return;
        }
        pendingSnapshot.set(snapshot);
        if (coalesceDelayMs == 0L) {
            flushPending();
            return;
        }
        if (coalesceScheduled.compareAndSet(false, true)) {
            ScheduledFuture<?> future = scheduler.schedule(
                this::flushPending,
                coalesceDelayMs,
                TimeUnit.MILLISECONDS
            );
            pendingFuture.set(future);
        }
    }

    /** Immediately flushes any pending coalesced snapshot onto the EDT. */
    public void flushPending() {
        coalesceScheduled.set(false);
        pendingFuture.set(null);
        StageSnapshot snap = pendingSnapshot.getAndSet(null);
        if (snap != null) {
            edtDispatcher.accept(() -> applyStageNow(snap));
        }
    }

    /** Applies a stage snapshot directly (must execute on the EDT in production). */
    public void applyStageNow(StageSnapshot snap) {
        if (snap == null) {
            return;
        }
        boolean notifyDockedChange = false;
        boolean nextDocked;
        synchronized (stateLock) {
            FrameAdapter frame = frameSupplier.get();
            if (frame == null) {
                return;
            }
            nextDocked = this.docked;

            // 1. RELEASE_TOP: !dockEnabled || nativeFullscreen || !muxFrontmost || !muxVisible || modalOverlayOpen
            if (!snap.isDockEnabled()
                || snap.isNativeFullscreen()
                || !snap.isMuxFrontmost()
                || !snap.isMuxVisible()
                || snap.isModalOverlayOpen()) {
                if (frame.isAlwaysOnTop()) {
                    frame.setAlwaysOnTop(false);
                }
                if (!snap.isDockEnabled()) {
                    restoreContainedModeLocked(frame);
                    nextDocked = false;
                }
                lastState = DockState.RELEASE_TOP;
            } else if (snap.isSelected() && snap.getWidth() > 0 && snap.getHeight() > 0) {
                // 2. DOCK_FRONT(rect)
                if (savedContainedMode == null) {
                    ContainableFrame.Mode currentMode = frame.getContainedInScreen();
                    savedContainedMode = currentMode != null ? currentMode : ContainableFrame.Mode.RESIZING;
                }
                frame.setContainedInScreen(ContainableFrame.Mode.NEVER);

                int extState = frame.getExtendedState();
                if ((extState & Frame.ICONIFIED) != 0) {
                    frame.setExtendedState(extState & ~Frame.ICONIFIED);
                }

                int primaryHeight = snap.getPrimaryDisplayHeight() != null
                    ? snap.getPrimaryDisplayHeight()
                    : primaryDisplayHeightSupplier.getAsInt();
                Rectangle target = StageCoordinateConverter.toAwtBounds(
                    snap.getX(),
                    snap.getY(),
                    snap.getWidth(),
                    snap.getHeight(),
                    snap.getCoordinateSystem(),
                    primaryHeight
                );
                Rectangle currentBounds = frame.getBounds();
                if (currentBounds == null || !withinDeadband(currentBounds, target)) {
                    frame.setBounds(target);
                }
                if (!frame.isAlwaysOnTop()) {
                    frame.setAlwaysOnTop(true);
                }
                frame.toFront();
                lastState = DockState.DOCK_FRONT;
                nextDocked = true;
            } else if (!snap.isSelected()) {
                // 3. PARK_BACK: keeps OSRS rendering at full speed for instant switches & DrawManager captures.
                if (frame.isAlwaysOnTop()) {
                    frame.setAlwaysOnTop(false);
                }
                frame.toBack();
                lastState = DockState.PARK_BACK;
                nextDocked = false;
            } else {
                // Selected with non-positive dimensions: release alwaysOnTop safely without zero-sizing the window.
                if (frame.isAlwaysOnTop()) {
                    frame.setAlwaysOnTop(false);
                }
                lastState = DockState.RELEASE_TOP;
                nextDocked = false;
            }

            if (nextDocked != this.docked) {
                this.docked = nextDocked;
                notifyDockedChange = true;
            }
        }
        if (notifyDockedChange) {
            dockedListener.accept(nextDocked);
        }
    }

    /** Undocks cleanly via the EDT (e.g. when {@code mux.stage} is removed via {@code EVFILT_PROC}). */
    public void onStageRemoved() {
        cancelPendingCoalesce();
        edtDispatcher.accept(this::releaseAndRestoreNow);
    }

    /** Synchronously releases {@code alwaysOnTop} and restores {@link ContainableFrame.Mode}. */
    public void releaseAndRestoreNow() {
        cancelPendingCoalesce();
        boolean notifyDockedChange = false;
        synchronized (stateLock) {
            FrameAdapter frame = frameSupplier.get();
            if (frame != null) {
                if (frame.isAlwaysOnTop()) {
                    frame.setAlwaysOnTop(false);
                }
                restoreContainedModeLocked(frame);
            }
            lastState = DockState.UNDOCKED;
            if (this.docked) {
                this.docked = false;
                notifyDockedChange = true;
            }
        }
        if (notifyDockedChange) {
            dockedListener.accept(false);
        }
    }

    public DockState getLastState() {
        synchronized (stateLock) {
            return lastState;
        }
    }

    public boolean isDocked() {
        synchronized (stateLock) {
            return docked;
        }
    }

    public void shutdown() {
        cancelPendingCoalesce();
        if (ownsScheduler) {
            scheduler.shutdownNow();
        }
    }

    private void cancelPendingCoalesce() {
        pendingSnapshot.set(null);
        coalesceScheduled.set(false);
        ScheduledFuture<?> future = pendingFuture.getAndSet(null);
        if (future != null) {
            future.cancel(false);
        }
    }

    private void restoreContainedModeLocked(FrameAdapter frame) {
        if (savedContainedMode != null) {
            frame.setContainedInScreen(savedContainedMode);
            savedContainedMode = null;
        }
    }

    static boolean withinDeadband(Rectangle a, Rectangle b) {
        return Math.abs(a.x - b.x) <= JITTER_DEADBAND_PT
            && Math.abs(a.y - b.y) <= JITTER_DEADBAND_PT
            && Math.abs(a.width - b.width) <= JITTER_DEADBAND_PT
            && Math.abs(a.height - b.height) <= JITTER_DEADBAND_PT;
    }

    private static ScheduledExecutorService createDaemonScheduler() {
        return Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "owo-osrs-dock-coalesce");
            t.setDaemon(true);
            return t;
        });
    }
}
