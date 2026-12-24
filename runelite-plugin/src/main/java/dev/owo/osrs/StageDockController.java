package dev.owo.osrs;

import java.awt.Frame;
import java.awt.Rectangle;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Consumer;
import java.util.function.IntSupplier;
import java.util.function.Supplier;
import net.runelite.client.ui.ContainableFrame;

/**
 * Zero-TCC 3-state {@code JFrame} docking controller synchronized with {@code mux.stage}
 * ({@code RELEASE_TOP}, {@code DOCK_FRONT}, {@code PARK_BACK}), with 16ms drag coalescing,
 * {@code <= 1pt} jitter deadband, and {@link ContainableFrame.Mode} save/restore.
 */
public final class StageDockController {
    public static final long COALESCE_DELAY_MS = 16L;
    public static final int JITTER_DEADBAND_PT = 1;

    private final Supplier<FrameAdapter> frameSupplier;
    private final Consumer<Runnable> edtDispatcher;
    private final ScheduledExecutorService scheduler;
    private final IntSupplier primaryDisplayHeightSupplier;
    private final Consumer<Boolean> dockedListener;
    private final long coalesceDelayMs;

    private final AtomicReference<StageSnapshot> pendingSnapshot = new AtomicReference<>();
    private final AtomicBoolean coalesceScheduled = new AtomicBoolean(false);
    private final AtomicReference<ScheduledFuture<?>> pendingFuture = new AtomicReference<>();
    private final AtomicLong generation = new AtomicLong(0L);
    private final AtomicBoolean closed = new AtomicBoolean(false);

    private final Object stateLock = new Object();
    private ContainableFrame.Mode savedContainedMode;
    private boolean docked = false;

    public StageDockController(
        Supplier<FrameAdapter> frameSupplier,
        Consumer<Runnable> edtDispatcher,
        ScheduledExecutorService scheduler,
        IntSupplier primaryDisplayHeightSupplier,
        Consumer<Boolean> dockedListener,
        long coalesceDelayMs
    ) {
        this.frameSupplier = frameSupplier;
        this.edtDispatcher = edtDispatcher;
        this.scheduler = scheduler;
        this.primaryDisplayHeightSupplier = primaryDisplayHeightSupplier;
        this.dockedListener = dockedListener != null ? dockedListener : ignored -> {};
        this.coalesceDelayMs = Math.max(0L, coalesceDelayMs);
    }

    /** Coalesces rapid drag/resize {@code mux.stage} updates on a 16ms window before applying on the EDT. */
    public void onStageUpdate(StageSnapshot snapshot) {
        if (snapshot == null || closed.get()) {
            return;
        }
        pendingSnapshot.set(snapshot);
        if (coalesceDelayMs == 0L) {
            flushPending();
            return;
        }
        if (coalesceScheduled.compareAndSet(false, true)) {
            try {
                ScheduledFuture<?> future = scheduler.schedule(
                    this::flushPending,
                    coalesceDelayMs,
                    TimeUnit.MILLISECONDS
                );
                pendingFuture.set(future);
            } catch (RejectedExecutionException ignored) {
                coalesceScheduled.set(false);
            }
        }
    }

    /** Dispatches an EDT task that drains the latest pending snapshot atomically under the current generation. */
    public void flushPending() {
        coalesceScheduled.set(false);
        pendingFuture.set(null);
        long gen = generation.get();
        edtDispatcher.accept(() -> {
            if (gen != generation.get()) {
                return;
            }
            StageSnapshot snap = pendingSnapshot.getAndSet(null);
            if (snap != null) {
                applyStageNow(snap);
            }
        });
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
            if (!snap.dockEnabled
                || snap.nativeFullscreen
                || !snap.muxFrontmost
                || !snap.muxVisible
                || snap.modalOverlayOpen) {
                if (frame.isAlwaysOnTop()) {
                    frame.setAlwaysOnTop(false);
                }
                if (!snap.dockEnabled) {
                    restoreContainedModeLocked(frame);
                    nextDocked = false;
                }
            } else if (snap.selected && snap.width > 0 && snap.height > 0) {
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

                int primaryHeight = snap.primaryDisplayHeight != null
                    ? snap.primaryDisplayHeight
                    : primaryDisplayHeightSupplier.getAsInt();
                Rectangle target = StageCoordinateConverter.toAwtBounds(
                    snap.x,
                    snap.y,
                    snap.width,
                    snap.height,
                    snap.coordinateSystem,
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
                nextDocked = true;
            } else if (!snap.selected) {
                // 3. PARK_BACK: keeps OSRS rendering at full speed for instant switches & DrawManager captures.
                if (frame.isAlwaysOnTop()) {
                    frame.setAlwaysOnTop(false);
                }
                frame.toBack();
                nextDocked = false;
            } else {
                // Selected with non-positive dimensions: release alwaysOnTop safely without zero-sizing.
                if (frame.isAlwaysOnTop()) {
                    frame.setAlwaysOnTop(false);
                }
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
        generation.incrementAndGet();
        cancelPendingCoalesce();
        edtDispatcher.accept(this::releaseAndRestoreNow);
    }

    /** Releases {@code alwaysOnTop} and restores {@link ContainableFrame.Mode} synchronously. */
    public void releaseAndRestoreNow() {
        generation.incrementAndGet();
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
            if (this.docked) {
                this.docked = false;
                notifyDockedChange = true;
            }
        }
        if (notifyDockedChange) {
            dockedListener.accept(false);
        }
    }

    public boolean isDocked() {
        synchronized (stateLock) {
            return docked;
        }
    }

    public void shutdown() {
        closed.set(true);
        generation.incrementAndGet();
        cancelPendingCoalesce();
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
}
