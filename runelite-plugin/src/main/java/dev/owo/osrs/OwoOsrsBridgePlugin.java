package dev.owo.osrs;

import com.google.gson.JsonObject;
import java.awt.Component;
import java.awt.event.MouseAdapter;
import java.awt.event.MouseEvent;
import java.awt.event.WindowAdapter;
import java.awt.event.WindowEvent;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.atomic.AtomicBoolean;
import javax.inject.Inject;
import javax.swing.JFrame;
import javax.swing.SwingUtilities;
import net.runelite.api.Client;
import net.runelite.api.GameState;
import net.runelite.api.events.GameStateChanged;
import net.runelite.api.events.GameTick;
import net.runelite.client.eventbus.EventBus;
import net.runelite.client.eventbus.Subscribe;
import net.runelite.client.events.ClientShutdown;
import net.runelite.client.events.NotificationFired;
import net.runelite.client.plugins.Plugin;
import net.runelite.client.plugins.PluginDescriptor;
import net.runelite.client.plugins.PluginManager;
import net.runelite.client.ui.DrawManager;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * RuneLite plugin connecting to {@code owo-osrsd --bridge-stdio} for zero-TCC {@code JFrame}
 * stage docking, zero-TCC {@code DrawManager} screenshots, alert forwarding, and clean shutdown.
 */
@PluginDescriptor(
    name = "OwO OSRS Bridge",
    description = "Zero-TCC stage docking, DrawManager capture, and alert forwarding for The OwO Line v2",
    tags = {"owo", "mux", "dock", "bridge", "capture"}
)
public final class OwoOsrsBridgePlugin extends Plugin implements BridgeStdioTransport.Listener {
    private static final Logger log = LoggerFactory.getLogger(OwoOsrsBridgePlugin.class);
    private static final String PLUGIN_VERSION = "2.0.0";

    @Inject
    private Client client;

    @Inject
    private DrawManager drawManager;

    @Inject
    private EventBus eventBus;

    @Inject
    private PluginManager pluginManager;

    private ScheduledExecutorService sharedScheduler;
    private StageDockController dockController;
    private ScreenshotCaptureHandler screenshotHandler;
    private ConstsExpReflectionHook constsExpHook;
    private AlertForwarder alertForwarder;
    private BridgeStdioTransport transport;

    private volatile FrameAdapter.AwtFrameAdapter attachedFrameAdapter;
    private volatile Component attachedCanvas;
    private MouseAdapter canvasMouseListener;
    private WindowAdapter frameFocusListener;
    private Thread shutdownHook;
    private final AtomicBoolean cleanedUp = new AtomicBoolean(false);

    @Override
    protected void startUp() {
        cleanedUp.set(false);
        long pid = ProcessHandle.current().pid();
        sharedScheduler = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "owo-osrs-bridge-scheduler");
            t.setDaemon(true);
            return t;
        });

        constsExpHook = new ConstsExpReflectionHook(this::enabledPlugins);
        alertForwarder = new AlertForwarder(
            args -> sendServiceCall("bridge_state", args),
            constsExpHook,
            System::currentTimeMillis,
            sharedScheduler,
            AlertForwarder.NOTIFICATION_DEBOUNCE_MS,
            pid
        );
        dockController = new StageDockController(
            this::resolveFrameAdapterOnEdt,
            SwingUtilities::invokeLater,
            sharedScheduler,
            StageCoordinateConverter::detectPrimaryDisplayHeight,
            docked -> alertForwarder.onDockedChanged(docked),
            StageDockController.COALESCE_DELAY_MS
        );
        screenshotHandler = new ScreenshotCaptureHandler(
            ScreenshotCaptureHandler.resolveDefaultCapturesRoot(),
            callback -> drawManager.requestNextFrameListener(callback),
            args -> sendServiceCall("bridge_screenshot_ready", args),
            sharedScheduler,
            ScreenshotCaptureHandler.DEFAULT_TIMEOUT_MS
        );
        transport = new BridgeStdioTransport(this, PLUGIN_VERSION, pid);

        canvasMouseListener = new MouseAdapter() {
            @Override
            public void mousePressed(MouseEvent e) {
                if (alertForwarder != null) {
                    alertForwarder.onUserInteraction();
                }
            }
        };
        frameFocusListener = new WindowAdapter() {
            @Override
            public void windowGainedFocus(WindowEvent e) {
                if (alertForwarder != null) {
                    alertForwarder.onUserInteraction();
                }
            }
        };
        SwingUtilities.invokeLater(this::resolveFrameAdapterOnEdt);

        GameState initialGameState = client.getGameState();
        alertForwarder.onGameStateChanged(
            initialGameState != null ? initialGameState.name() : null,
            client.getWorld() > 0 ? client.getWorld() : null
        );

        shutdownHook = new Thread(() -> cleanup(true), "owo-osrs-bridge-shutdown");
        Runtime.getRuntime().addShutdownHook(shutdownHook);
        transport.start();
        log.info("OwO OSRS Bridge started (pid={})", pid);
    }

    @Override
    protected void shutDown() {
        Thread hook = shutdownHook;
        shutdownHook = null;
        if (hook != null) {
            try {
                Runtime.getRuntime().removeShutdownHook(hook);
            } catch (IllegalStateException ignored) {
                // JVM is already shutting down.
            }
        }
        cleanup(false);
        if (dockController != null) {
            dockController.shutdown();
        }
        if (screenshotHandler != null) {
            screenshotHandler.shutdown();
        }
        if (alertForwarder != null) {
            alertForwarder.shutdown();
        }
        if (sharedScheduler != null) {
            sharedScheduler.shutdownNow();
        }
        log.info("OwO OSRS Bridge stopped");
    }

    @Subscribe
    public void onNotificationFired(NotificationFired event) {
        if (alertForwarder != null && event != null) {
            alertForwarder.onNotificationFired(event.getMessage());
        }
    }

    @Subscribe
    public void onGameStateChanged(GameStateChanged event) {
        if (alertForwarder != null && event != null) {
            GameState gs = event.getGameState();
            int world = client != null ? client.getWorld() : 0;
            alertForwarder.onGameStateChanged(gs != null ? gs.name() : null, world > 0 ? world : null);
        }
    }

    @Subscribe
    public void onGameTick(GameTick event) {
        if (alertForwarder != null) {
            alertForwarder.onGameTick();
        }
    }

    @Override
    public void onConnected() {
        if (constsExpHook != null) {
            constsExpHook.muteChimesForBridge();
        }
        if (alertForwarder != null) {
            alertForwarder.onConnected();
        }
    }

    @Override
    public void onDisconnected() {
        if (constsExpHook != null) {
            constsExpHook.restoreChimes();
        }
        if (dockController != null) {
            dockController.onStageRemoved();
        }
        if (alertForwarder != null) {
            alertForwarder.onDisconnected();
        }
    }

    @Override
    public void onCallError() {
        if (alertForwarder != null) {
            alertForwarder.invalidateDedup();
        }
    }

    @Override
    public void onStageUpdate(StageSnapshot snapshot) {
        if (dockController != null) {
            dockController.onStageUpdate(snapshot);
        }
    }

    @Override
    public void onStageRemoved() {
        if (dockController != null) {
            dockController.onStageRemoved();
        }
    }

    @Override
    public void onScreenshotCommand(String requestId, String outPath) {
        if (screenshotHandler != null) {
            screenshotHandler.handleScreenshotCommand(requestId, outPath);
        }
    }

    @Override
    public void onCloseCommand(boolean force) {
        if (constsExpHook != null) {
            constsExpHook.restoreChimes();
        }
        if (force) {
            // Skip WINDOW_CLOSING on force=true so RuneLite's modal exit confirm dialog cannot hang the EDT.
            runOnEdtBestEffort(() -> {
                if (dockController != null) {
                    dockController.releaseAndRestoreNow();
                }
            });
            if (alertForwarder != null) {
                alertForwarder.sendDisconnectedBestEffort();
            }
            if (eventBus != null) {
                ClientShutdown shutdownEvent = new ClientShutdown();
                eventBus.post(shutdownEvent);
                shutdownEvent.waitForAllConsumers(Duration.ofSeconds(2));
            }
            System.exit(0);
            return;
        }
        // Graceful close: release docking and dispatch WINDOW_CLOSING; actual shutdown emits disconnect.
        SwingUtilities.invokeLater(() -> {
            if (dockController != null) {
                dockController.releaseAndRestoreNow();
            }
            FrameAdapter adapter = resolveFrameAdapterOnEdt();
            if (adapter != null) {
                if (adapter.isAlwaysOnTop()) {
                    adapter.setAlwaysOnTop(false);
                }
                adapter.dispatchWindowClosing();
            }
        });
    }

    private void cleanup(boolean fromJvmShutdownHook) {
        if (!cleanedUp.compareAndSet(false, true)) {
            return;
        }
        try {
            if (constsExpHook != null) {
                constsExpHook.restoreChimes();
            }
        } catch (Throwable t) {
            log.debug("Failed restoring ConstsExp chimes on shutdown: {}", t.toString());
        }
        try {
            if (fromJvmShutdownHook) {
                // shortcut: best-effort off-EDT release in JVM shutdown hook to avoid exit deadlock, upgrade if RuneLite adds a pre-exit EDT hook.
                if (dockController != null) {
                    dockController.releaseAndRestoreNow();
                }
            } else {
                runOnEdtBestEffort(() -> {
                    if (dockController != null) {
                        dockController.releaseAndRestoreNow();
                    }
                    detachInteractionListenersOnEdt();
                });
            }
        } catch (Throwable t) {
            log.debug("Failed releasing frame docking on shutdown: {}", t.toString());
        }
        try {
            if (alertForwarder != null) {
                alertForwarder.sendDisconnectedBestEffort();
            }
        } catch (Throwable t) {
            log.debug("Failed sending final bridge_state on shutdown: {}", t.toString());
        }
        try {
            if (transport != null) {
                transport.stop();
            }
        } catch (Throwable t) {
            log.debug("Failed stopping bridge-stdio transport on shutdown: {}", t.toString());
        }
    }

    private FrameAdapter resolveFrameAdapterOnEdt() {
        Component canvas = client != null ? client.getCanvas() : null;
        if (canvas != null && canvas != attachedCanvas && canvasMouseListener != null) {
            if (attachedCanvas != null) {
                attachedCanvas.removeMouseListener(canvasMouseListener);
            }
            canvas.addMouseListener(canvasMouseListener);
            attachedCanvas = canvas;
        }
        if (attachedFrameAdapter != null) {
            return attachedFrameAdapter;
        }
        JFrame frame = FrameAdapter.AwtFrameAdapter.locateJFrame(canvas);
        if (frame != null) {
            attachedFrameAdapter = new FrameAdapter.AwtFrameAdapter(frame);
            if (frameFocusListener != null) {
                frame.addWindowFocusListener(frameFocusListener);
            }
        }
        return attachedFrameAdapter;
    }

    private void detachInteractionListenersOnEdt() {
        if (attachedCanvas != null && canvasMouseListener != null) {
            attachedCanvas.removeMouseListener(canvasMouseListener);
        }
        if (attachedFrameAdapter != null && frameFocusListener != null) {
            attachedFrameAdapter.getFrame().removeWindowFocusListener(frameFocusListener);
        }
        attachedCanvas = null;
        attachedFrameAdapter = null;
    }

    private Iterable<?> enabledPlugins() {
        List<Plugin> enabled = new ArrayList<>();
        if (pluginManager != null) {
            for (Plugin plugin : pluginManager.getPlugins()) {
                if (pluginManager.isPluginEnabled(plugin)) {
                    enabled.add(plugin);
                }
            }
        }
        return enabled;
    }

    private boolean sendServiceCall(String action, JsonObject args) {
        BridgeStdioTransport t = transport;
        return t != null && t.sendServiceCall("osrs", action, args);
    }

    private static void runOnEdtBestEffort(Runnable task) {
        if (SwingUtilities.isEventDispatchThread()) {
            task.run();
            return;
        }
        try {
            SwingUtilities.invokeAndWait(task);
        } catch (Throwable t) {
            log.debug("EDT invokeAndWait fell back to invokeLater: {}", t.toString());
            SwingUtilities.invokeLater(task);
        }
    }
}
