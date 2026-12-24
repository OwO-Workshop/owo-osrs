package dev.owo.osrs;

import com.google.gson.JsonObject;
import java.awt.Component;
import java.awt.event.MouseAdapter;
import java.awt.event.MouseEvent;
import java.awt.event.WindowAdapter;
import java.awt.event.WindowEvent;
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
public final class OwoOsrsBridgePlugin extends Plugin {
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

    private StageDockController dockController;
    private ScreenshotCaptureHandler screenshotHandler;
    private ConstsExpReflectionHook constsExpHook;
    private AlertForwarder alertForwarder;
    private BridgeStdioTransport transport;

    private FrameAdapter.AwtFrameAdapter attachedFrameAdapter;
    private Component attachedCanvas;
    private MouseAdapter canvasMouseListener;
    private WindowAdapter frameFocusListener;
    private Thread shutdownHook;
    private final AtomicBoolean cleanedUp = new AtomicBoolean(false);

    @Override
    protected void startUp() {
        cleanedUp.set(false);
        long pid = ProcessHandle.current().pid();

        constsExpHook = new ConstsExpReflectionHook(() -> pluginManager.getPlugins());
        alertForwarder = new AlertForwarder(
            this::sendBridgeState,
            constsExpHook,
            pid
        );
        dockController = new StageDockController(
            this::resolveFrameAdapter,
            SwingUtilities::invokeLater,
            docked -> alertForwarder.onDockedChanged(docked)
        );
        screenshotHandler = new ScreenshotCaptureHandler(
            callback -> drawManager.requestNextFrameListener(callback),
            this::sendScreenshotReady
        );
        transport = new BridgeStdioTransport(
            new BridgeListener(),
            PLUGIN_VERSION,
            pid
        );

        installInteractionListeners();

        GameState initialGameState = client.getGameState();
        alertForwarder.onGameStateChanged(
            initialGameState != null ? initialGameState.name() : null,
            client.getWorld() > 0 ? client.getWorld() : null
        );

        shutdownHook = new Thread(this::cleanupOnShutdown, "owo-osrs-bridge-shutdown");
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
        removeInteractionListeners();
        cleanupOnShutdown();
        if (dockController != null) {
            dockController.shutdown();
        }
        if (screenshotHandler != null) {
            screenshotHandler.shutdown();
        }
        if (alertForwarder != null) {
            alertForwarder.shutdown();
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
            alertForwarder.onGameStateChanged(
                gs != null ? gs.name() : null,
                world > 0 ? world : null
            );
        }
    }

    @Subscribe
    public void onGameTick(GameTick event) {
        if (alertForwarder != null) {
            alertForwarder.onGameTick();
        }
    }

    private void handleCloseCommand(boolean force) {
        if (constsExpHook != null) {
            constsExpHook.restoreChimes();
        }
        if (alertForwarder != null) {
            alertForwarder.sendDisconnectedBestEffort();
        }

        SwingUtilities.invokeLater(() -> {
            if (dockController != null) {
                dockController.releaseAndRestoreNow();
            }
            FrameAdapter adapter = resolveFrameAdapter();
            if (adapter != null) {
                if (adapter.isAlwaysOnTop()) {
                    adapter.setAlwaysOnTop(false);
                }
                adapter.dispatchWindowClosing();
            }
            if (force) {
                if (eventBus != null) {
                    eventBus.post(new ClientShutdown());
                }
                System.exit(0);
            }
        });
    }

    private void cleanupOnShutdown() {
        if (!cleanedUp.compareAndSet(false, true)) {
            return;
        }
        try {
            if (constsExpHook != null) {
                constsExpHook.restoreChimes();
            }
        } catch (Throwable ignored) {
        }
        try {
            if (dockController != null) {
                dockController.releaseAndRestoreNow();
            }
        } catch (Throwable ignored) {
        }
        try {
            if (alertForwarder != null) {
                alertForwarder.sendDisconnectedBestEffort();
            }
        } catch (Throwable ignored) {
        }
        try {
            if (transport != null) {
                transport.stop();
            }
        } catch (Throwable ignored) {
        }
    }

    private FrameAdapter resolveFrameAdapter() {
        if (attachedFrameAdapter != null) {
            return attachedFrameAdapter;
        }
        Component canvas = client != null ? client.getCanvas() : null;
        JFrame frame = FrameAdapter.AwtFrameAdapter.locateJFrame(canvas);
        if (frame != null) {
            attachedFrameAdapter = new FrameAdapter.AwtFrameAdapter(frame);
        }
        return attachedFrameAdapter;
    }

    private void installInteractionListeners() {
        SwingUtilities.invokeLater(() -> {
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
            Component canvas = client != null ? client.getCanvas() : null;
            if (canvas != null) {
                canvas.addMouseListener(canvasMouseListener);
                attachedCanvas = canvas;
            }
            FrameAdapter adapter = resolveFrameAdapter();
            if (adapter instanceof FrameAdapter.AwtFrameAdapter) {
                ((FrameAdapter.AwtFrameAdapter) adapter).getFrame()
                    .addWindowFocusListener(frameFocusListener);
            }
        });
    }

    private void removeInteractionListeners() {
        SwingUtilities.invokeLater(() -> {
            if (attachedCanvas != null && canvasMouseListener != null) {
                attachedCanvas.removeMouseListener(canvasMouseListener);
            }
            if (attachedFrameAdapter != null && frameFocusListener != null) {
                attachedFrameAdapter.getFrame().removeWindowFocusListener(frameFocusListener);
            }
            attachedCanvas = null;
            attachedFrameAdapter = null;
            canvasMouseListener = null;
            frameFocusListener = null;
        });
    }

    private void sendBridgeState(JsonObject args) {
        BridgeStdioTransport t = transport;
        if (t != null) {
            t.sendServiceCall("osrs", "bridge_state", args);
        }
    }

    private void sendScreenshotReady(
        String requestId,
        boolean ok,
        String outPath,
        String sha256,
        String error
    ) {
        BridgeStdioTransport t = transport;
        if (t == null) {
            return;
        }
        JsonObject args = new JsonObject();
        args.addProperty("request_id", requestId);
        args.addProperty("ok", ok);
        if (outPath != null) {
            args.addProperty("out_path", outPath);
        }
        if (sha256 != null) {
            args.addProperty("sha256", sha256);
        }
        if (error != null) {
            args.addProperty("error", error);
        }
        t.sendServiceCall("osrs", "bridge_screenshot_ready", args);
    }

    private final class BridgeListener implements BridgeStdioTransport.Listener {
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
            handleCloseCommand(force);
        }
    }
}
