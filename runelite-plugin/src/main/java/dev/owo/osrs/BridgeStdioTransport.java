package dev.owo.osrs;

import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.InvalidPathException;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Function;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Framed stdio IPC transport to {@code owo-osrsd --bridge-stdio --socket <owod.sock>}.
 * Runs on a daemon reconnect loop with exponential backoff ({@code 250ms} -> {@code 30s}),
 * zero side sockets, and zero TCP listeners.
 */
public final class BridgeStdioTransport {
    public static final String DEFAULT_APP_OSRSD_BIN =
        "/Applications/OwO OSRS.app/Contents/MacOS/owo-osrsd";
    public static final long INITIAL_BACKOFF_MS = 250L;
    public static final long MAX_BACKOFF_MS = 30_000L;
    public static final String TOPIC_CMD_CLOSE = "osrs.cmd.close";
    public static final String TOPIC_CMD_SCREENSHOT = "osrs.cmd.screenshot";

    private static final Logger log = LoggerFactory.getLogger(BridgeStdioTransport.class);
    private static final AtomicLong INSTANCE_SEQ = new AtomicLong(1L);

    public interface Listener {
        void onConnected();

        void onDisconnected();

        void onCallError();

        void onStageUpdate(StageSnapshot snapshot);

        void onStageRemoved();

        void onScreenshotCommand(String requestId, String outPath);

        void onCloseCommand(boolean force);
    }

    /** Seam for spawning {@code owo-osrsd --bridge-stdio} (or injecting pipes in tests). */
    public interface ChildConnection extends AutoCloseable {
        InputStream input();

        OutputStream output();

        @Override
        void close();
    }

    @FunctionalInterface
    public interface ConnectionFactory {
        ChildConnection open() throws IOException;
    }

    private final Listener listener;
    private final ConnectionFactory connectionFactory;
    private final String pluginVersion;
    private final long pid;

    private final AtomicBoolean running = new AtomicBoolean(false);
    private final Object writeLock = new Object();
    private final AtomicLong nextOddId = new AtomicLong(1L);

    private volatile OutputStream activeOut;
    private volatile ChildConnection activeConn;
    private volatile Thread loopThread;

    public BridgeStdioTransport(Listener listener, String pluginVersion, long pid) {
        this(listener, () -> openRealProcess(System::getenv, System.getProperty("user.home")), pluginVersion, pid);
    }

    public BridgeStdioTransport(
        Listener listener,
        ConnectionFactory connectionFactory,
        String pluginVersion,
        long pid
    ) {
        this.listener = listener;
        this.connectionFactory = connectionFactory;
        this.pluginVersion = pluginVersion != null ? pluginVersion : OwoCtlFrameCodec.PROTOCOL_VERSION;
        this.pid = Math.max(1L, pid);
    }

    /**
     * Resolves {@code owo-osrsd} binary in order: {@code OWO_OSRSD_BIN} ->
     * {@code /Applications/OwO OSRS.app/Contents/MacOS/owo-osrsd} ->
     * {@code <OWO_HOME>/global/releases/current/libexec/owo-osrsd}.
     */
    public static Path resolveOsrsdBinary(Function<String, String> env, String userHome) {
        String envBin = env != null ? env.apply("OWO_OSRSD_BIN") : null;
        Path validatedEnv = parseSafeAbsoluteExecutable(envBin);
        if (validatedEnv != null) {
            return validatedEnv;
        }
        Path appBin = Paths.get(DEFAULT_APP_OSRSD_BIN);
        if (isUsableExecutable(appBin)) {
            return appBin;
        }
        Path releaseBin = OwoCtlFrameCodec.resolveOwoHome(env, userHome)
            .resolve("global/releases/current/libexec/owo-osrsd");
        return isUsableExecutable(releaseBin) ? releaseBin : null;
    }

    public static Path resolveSocketPath(Function<String, String> env, String userHome) {
        String envSock = env != null ? env.apply("OWO_CTL_SOCK") : null;
        if (envSock != null && !envSock.trim().isEmpty()) {
            try {
                Path p = Paths.get(envSock.trim());
                if (p.isAbsolute()) {
                    return p;
                }
            } catch (InvalidPathException e) {
                log.warn("Ignoring invalid OWO_CTL_SOCK '{}': {}", envSock, e.getMessage());
            }
        }
        return OwoCtlFrameCodec.resolveOwoHome(env, userHome).resolve("global/run/owod.sock");
    }

    static long nextBackoffMs(long currentMs) {
        long base = currentMs <= 0 ? INITIAL_BACKOFF_MS : currentMs;
        long doubled = base > MAX_BACKOFF_MS / 2 ? MAX_BACKOFF_MS : base * 2L;
        return Math.min(MAX_BACKOFF_MS, Math.max(INITIAL_BACKOFF_MS, doubled));
    }

    public void start() {
        if (!running.compareAndSet(false, true)) {
            return;
        }
        Thread t = new Thread(this::reconnectLoop, "owo-osrs-bridge-transport");
        t.setDaemon(true);
        loopThread = t;
        t.start();
    }

    public void stop() {
        if (!running.compareAndSet(true, false)) {
            return;
        }
        ChildConnection conn = activeConn;
        if (conn != null) {
            conn.close();
        }
        Thread t = loopThread;
        if (t != null) {
            t.interrupt();
        }
    }

    public boolean sendServiceCall(String serviceId, String action, JsonObject arguments) {
        long id = OwoCtlFrameCodec.nextOddId(nextOddId);
        JsonObject req = OwoCtlFrameCodec.buildServiceCallRequest(id, serviceId, action, arguments);
        synchronized (writeLock) {
            OutputStream out = activeOut;
            if (out == null) {
                return false;
            }
            try {
                OwoCtlFrameCodec.writeFrame(out, req);
                return true;
            } catch (IOException e) {
                log.debug("Failed writing {} to bridge-stdio: {}", action, e.getMessage());
                return false;
            }
        }
    }

    private void reconnectLoop() {
        long backoffMs = INITIAL_BACKOFF_MS;
        while (running.get()) {
            boolean connected = false;
            try (ChildConnection conn = connectionFactory.open()) {
                activeConn = conn;
                List<JsonObject> bufferedNotifications = new ArrayList<>();
                List<StageSnapshot> initialSnapshots = new ArrayList<>();

                // Keep activeOut private during handshake so concurrent service.call writes cannot precede hello.
                performHandshake(conn.input(), conn.output(), initialSnapshots, bufferedNotifications);

                synchronized (writeLock) {
                    activeOut = conn.output();
                }
                connected = true;
                backoffMs = INITIAL_BACKOFF_MS;
                listener.onConnected();

                for (StageSnapshot snap : initialSnapshots) {
                    listener.onStageUpdate(snap);
                }
                for (JsonObject notifyFrame : bufferedNotifications) {
                    if (!dispatchNotification(notifyFrame)) {
                        throw new IOException("hub.draining received during handshake");
                    }
                }

                readLoop(conn.input(), conn.output());
            } catch (IOException e) {
                if (running.get()) {
                    log.debug("owo-osrs-bridge transport disconnected: {}", e.getMessage());
                }
            } catch (Throwable t) {
                if (running.get()) {
                    log.warn("owo-osrs-bridge transport unexpected error: {}", t.toString());
                }
            } finally {
                synchronized (writeLock) {
                    activeOut = null;
                }
                activeConn = null;
                if (connected) {
                    listener.onDisconnected();
                }
            }

            if (!running.get()) {
                break;
            }
            try {
                Thread.sleep(backoffMs);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                break;
            }
            backoffMs = nextBackoffMs(backoffMs);
        }
    }

    private void performHandshake(
        InputStream in,
        OutputStream out,
        List<StageSnapshot> initialSnapshots,
        List<JsonObject> bufferedNotifications
    ) throws IOException {
        String instanceId = "owo-osrs-bridge-" + pid + "-" + INSTANCE_SEQ.getAndIncrement();

        long helloId = OwoCtlFrameCodec.nextOddId(nextOddId);
        writeLocked(out, OwoCtlFrameCodec.buildHelloRequest(helloId, pluginVersion, pid, instanceId));
        awaitOkResponse(in, out, helloId, "hello", bufferedNotifications);

        long watchId = OwoCtlFrameCodec.nextOddId(nextOddId);
        writeLocked(out, OwoCtlFrameCodec.buildStateWatchRequest(watchId, "mux", "mux.stage"));
        JsonObject watchRes = awaitOkResponse(in, out, watchId, "state.watch", bufferedNotifications);
        collectWatchSnapshot(watchRes, initialSnapshots);

        // Exact topics match owo-ctl::is_valid_topic_pattern (multi-segment `osrs.cmd.*` is rejected by owod).
        long subId = OwoCtlFrameCodec.nextOddId(nextOddId);
        writeLocked(out, OwoCtlFrameCodec.buildEventsSubscribeRequest(subId, TOPIC_CMD_CLOSE, TOPIC_CMD_SCREENSHOT));
        awaitOkResponse(in, out, subId, "events.subscribe", bufferedNotifications);
    }

    private void readLoop(InputStream in, OutputStream out) throws IOException {
        while (running.get()) {
            JsonObject frame = OwoCtlFrameCodec.readFrame(in);
            if (frame == null) {
                return;
            }
            if (!handleFrame(frame, out, null)) {
                return;
            }
        }
    }

    private JsonObject awaitOkResponse(
        InputStream in,
        OutputStream out,
        long expectedId,
        String method,
        List<JsonObject> bufferedNotifications
    ) throws IOException {
        while (running.get()) {
            JsonObject frame = OwoCtlFrameCodec.readFrame(in);
            if (frame == null) {
                throw new IOException("EOF waiting for '" + method + "' response");
            }
            if ("res".equals(OwoCtlFrameCodec.optString(frame, "type", null))
                && OwoCtlFrameCodec.optLong(frame, "id", -1L) == expectedId) {
                if (!Boolean.TRUE.equals(OwoCtlFrameCodec.optBoolean(frame, "ok", null))) {
                    throw new IOException("'" + method + "' rejected by owod: " + OwoCtlFrameCodec.toJson(frame));
                }
                return frame;
            }
            if (!handleFrame(frame, out, bufferedNotifications)) {
                throw new IOException("hub.draining received while awaiting '" + method + "' response");
            }
        }
        throw new IOException("Transport stopped while awaiting '" + method + "' response");
    }

    /** Returns {@code false} when {@code hub.draining} requests a clean reconnect. */
    private boolean handleFrame(JsonObject frame, OutputStream out, List<JsonObject> buffer) throws IOException {
        String type = OwoCtlFrameCodec.optString(frame, "type", null);
        if ("ping".equals(type)) {
            long tsMs = OwoCtlFrameCodec.optLong(frame, "ts_ms", 0L);
            writeLocked(out, OwoCtlFrameCodec.buildPongFrame(tsMs));
            return true;
        }
        if ("res".equals(type)) {
            if (!Boolean.TRUE.equals(OwoCtlFrameCodec.optBoolean(frame, "ok", null))) {
                log.warn("owo-ctl request {} failed: {}", OwoCtlFrameCodec.optLong(frame, "id", -1L), frame.get("error"));
                listener.onCallError();
            }
            return true;
        }
        if ("notify".equals(type)) {
            if (buffer != null) {
                if ("hub.draining".equals(OwoCtlFrameCodec.optString(frame, "method", null))) {
                    return false;
                }
                buffer.add(frame);
                return true;
            }
            return dispatchNotification(frame);
        }
        return true;
    }

    private boolean dispatchNotification(JsonObject frame) {
        String method = OwoCtlFrameCodec.optString(frame, "method", null);
        if ("hub.draining".equals(method)) {
            return false;
        }
        JsonObject params = OwoCtlFrameCodec.optObject(frame, "params");
        if (params == null) {
            return true;
        }
        if ("state.delta".equals(method)) {
            if ("mux".equals(OwoCtlFrameCodec.optString(params, "service_id", null))
                && "mux.stage".equals(OwoCtlFrameCodec.optString(params, "key", null))) {
                boolean removed = Boolean.TRUE.equals(OwoCtlFrameCodec.optBoolean(params, "removed", null));
                JsonObject payload = OwoCtlFrameCodec.optObject(params, "payload");
                if (removed || payload == null) {
                    listener.onStageRemoved();
                } else {
                    listener.onStageUpdate(StageSnapshot.fromJson(payload));
                }
            }
        } else if ("event.emit".equals(method) || "events.emit".equals(method)) {
            String topic = OwoCtlFrameCodec.optString(params, "topic", null);
            JsonObject payload = OwoCtlFrameCodec.optObject(params, "payload");
            if (TOPIC_CMD_SCREENSHOT.equals(topic) && payload != null) {
                listener.onScreenshotCommand(
                    OwoCtlFrameCodec.optString(payload, "request_id", null),
                    OwoCtlFrameCodec.optString(payload, "out_path", null)
                );
            } else if (TOPIC_CMD_CLOSE.equals(topic)) {
                boolean force = payload != null
                    && Boolean.TRUE.equals(OwoCtlFrameCodec.optBoolean(payload, "force", null));
                listener.onCloseCommand(force);
            }
        }
        return true;
    }

    private static void collectWatchSnapshot(JsonObject watchResponse, List<StageSnapshot> out) {
        JsonObject result = OwoCtlFrameCodec.optObject(watchResponse, "result");
        if (result == null) {
            return;
        }
        JsonElement snapEl = result.get("snapshot");
        if (snapEl == null || !snapEl.isJsonArray()) {
            return;
        }
        JsonArray snapshot = snapEl.getAsJsonArray();
        for (JsonElement elem : snapshot) {
            if (!elem.isJsonObject()) {
                continue;
            }
            JsonObject entry = elem.getAsJsonObject();
            if ("mux".equals(OwoCtlFrameCodec.optString(entry, "service_id", null))
                && "mux.stage".equals(OwoCtlFrameCodec.optString(entry, "key", null))) {
                JsonObject payload = OwoCtlFrameCodec.optObject(entry, "payload");
                if (payload != null) {
                    out.add(StageSnapshot.fromJson(payload));
                }
            }
        }
    }

    private void writeLocked(OutputStream out, JsonObject frame) throws IOException {
        synchronized (writeLock) {
            OwoCtlFrameCodec.writeFrame(out, frame);
        }
    }

    private static ChildConnection openRealProcess(Function<String, String> env, String userHome)
        throws IOException {
        Path bin = resolveOsrsdBinary(env, userHome);
        if (bin == null) {
            throw new IOException("owo-osrsd binary not found (checked OWO_OSRSD_BIN, /Applications, OWO_HOME)");
        }
        Path sock = resolveSocketPath(env, userHome);
        ProcessBuilder pb = new ProcessBuilder(bin.toString(), "--bridge-stdio", "--socket", sock.toString());
        pb.redirectErrorStream(false);
        Process proc = pb.start();
        drainStderrAsync(proc.getErrorStream());
        return new ProcessConnection(proc);
    }

    private static void drainStderrAsync(InputStream errStream) {
        Thread t = new Thread(() -> {
            try (BufferedReader reader = new BufferedReader(
                new InputStreamReader(errStream, StandardCharsets.UTF_8))) {
                String line;
                while ((line = reader.readLine()) != null) {
                    log.debug("[owo-osrsd --bridge-stdio] {}", line);
                }
            } catch (IOException ignored) {
                // Stream closed on child exit.
            }
        }, "owo-osrs-bridge-stderr");
        t.setDaemon(true);
        t.start();
    }

    private static Path parseSafeAbsoluteExecutable(String raw) {
        if (raw == null || raw.trim().isEmpty()) {
            return null;
        }
        String trimmed = raw.trim();
        for (int i = 0; i < trimmed.length(); i++) {
            char c = trimmed.charAt(i);
            if (c < 0x20 || c == 0x7f) {
                return null;
            }
        }
        try {
            Path p = Paths.get(trimmed);
            if (!p.isAbsolute()) {
                return null;
            }
            for (Path seg : p) {
                if ("..".equals(seg.toString())) {
                    return null;
                }
            }
            return isUsableExecutable(p) ? p : null;
        } catch (InvalidPathException e) {
            log.warn("Ignoring invalid OWO_OSRSD_BIN '{}': {}", trimmed, e.getMessage());
            return null;
        }
    }

    private static boolean isUsableExecutable(Path path) {
        return path != null && Files.isRegularFile(path) && Files.isExecutable(path);
    }

    private static final class ProcessConnection implements ChildConnection {
        private final Process process;

        ProcessConnection(Process process) {
            this.process = process;
        }

        @Override
        public InputStream input() {
            return process.getInputStream();
        }

        @Override
        public OutputStream output() {
            return process.getOutputStream();
        }

        @Override
        public void close() {
            // Close stdin first so owo-osrsd --bridge-stdio flushes any final frame and exits cleanly on EOF.
            try {
                process.getOutputStream().close();
            } catch (IOException ignored) {
                // Already closed.
            }
            try {
                if (!process.waitFor(200L, TimeUnit.MILLISECONDS)) {
                    process.destroy();
                    if (!process.waitFor(200L, TimeUnit.MILLISECONDS)) {
                        process.destroyForcibly();
                    }
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                process.destroyForcibly();
            }
            try {
                process.getInputStream().close();
            } catch (IOException ignored) {
                // Best-effort close.
            }
            try {
                process.getErrorStream().close();
            } catch (IOException ignored) {
                // Best-effort close.
            }
        }
    }
}
