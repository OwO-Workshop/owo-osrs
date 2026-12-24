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
import java.nio.file.Path;
import java.nio.file.Paths;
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
    private final OwoCtlFrameCodec.OddRequestIdGenerator idGenerator =
        new OwoCtlFrameCodec.OddRequestIdGenerator();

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
     * Resolves {@code owo-osrsd} binary in strict order:
     * <ol>
     *   <li>{@code OWO_OSRSD_BIN} environment variable</li>
     *   <li>{@code /Applications/OwO OSRS.app/Contents/MacOS/owo-osrsd}</li>
     *   <li>{@code <OWO_HOME>/global/releases/current/libexec/owo-osrsd}</li>
     * </ol>
     */
    public static Path resolveOsrsdBinary(Function<String, String> env, String userHome) {
        String envBin = env != null ? env.apply("OWO_OSRSD_BIN") : null;
        if (envBin != null && !envBin.trim().isEmpty()) {
            Path p = Paths.get(envBin.trim());
            if (isUsableExecutable(p)) {
                return p;
            }
        }
        Path appBin = Paths.get(DEFAULT_APP_OSRSD_BIN);
        if (isUsableExecutable(appBin)) {
            return appBin;
        }
        Path owoHome = resolveOwoHome(env, userHome);
        Path releaseBin = owoHome.resolve("global/releases/current/libexec/owo-osrsd");
        if (isUsableExecutable(releaseBin)) {
            return releaseBin;
        }
        return null;
    }

    public static Path resolveSocketPath(Function<String, String> env, String userHome) {
        String envSock = env != null ? env.apply("OWO_CTL_SOCK") : null;
        if (envSock != null && !envSock.trim().isEmpty()) {
            return Paths.get(envSock.trim());
        }
        return resolveOwoHome(env, userHome).resolve("global/run/owod.sock");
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
        long id = idGenerator.nextId();
        JsonObject req = OwoCtlFrameCodec.buildServiceCallRequest(id, serviceId, action, arguments);
        return sendFrame(req);
    }

    public boolean sendFrame(JsonObject frame) {
        synchronized (writeLock) {
            OutputStream out = activeOut;
            if (out == null) {
                return false;
            }
            try {
                OwoCtlFrameCodec.writeFrame(out, frame);
                return true;
            } catch (IOException e) {
                log.debug("Failed writing frame to owo-osrsd bridge-stdio: {}", e.getMessage());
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
                synchronized (writeLock) {
                    activeOut = conn.output();
                }

                performHandshake(conn.input());
                connected = true;
                backoffMs = INITIAL_BACKOFF_MS;
                listener.onConnected();

                readLoop(conn.input());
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

    private void performHandshake(InputStream in) throws IOException {
        String instanceId = "owo-osrs-bridge-" + pid + "-" + INSTANCE_SEQ.getAndIncrement();

        // 1. hello (role: "client", odd id)
        long helloId = idGenerator.nextId();
        writeOrThrow(OwoCtlFrameCodec.buildHelloRequest(helloId, pluginVersion, pid, instanceId));
        awaitOkResponse(in, helloId, "hello");

        // 2. state.watch { service_id: "mux", key: "mux.stage" }
        long watchId = idGenerator.nextId();
        writeOrThrow(OwoCtlFrameCodec.buildStateWatchRequest(watchId, "mux", "mux.stage"));
        JsonObject watchRes = awaitOkResponse(in, watchId, "state.watch");
        applyWatchSnapshot(watchRes);

        // 3. events.subscribe { topics: ["osrs.cmd.close", "osrs.cmd.screenshot"] }
        // Exact topics match owo-ctl::is_valid_topic_pattern (which allows only single-segment `ns.*`).
        long subId = idGenerator.nextId();
        writeOrThrow(OwoCtlFrameCodec.buildEventsSubscribeRequest(
            subId,
            TOPIC_CMD_CLOSE,
            TOPIC_CMD_SCREENSHOT
        ));
        awaitOkResponse(in, subId, "events.subscribe");
    }

    private void readLoop(InputStream in) throws IOException {
        while (running.get()) {
            JsonObject frame = OwoCtlFrameCodec.readFrame(in);
            if (frame == null) {
                return;
            }
            String type = getString(frame, "type");
            if ("ping".equals(type)) {
                long tsMs = getLong(frame, "ts_ms", 0L);
                sendFrame(OwoCtlFrameCodec.buildPongFrame(tsMs));
                continue;
            }
            if (!"notify".equals(type)) {
                continue;
            }
            String method = getString(frame, "method");
            JsonObject params = getObject(frame, "params");
            if ("hub.draining".equals(method)) {
                return;
            }
            if ("state.delta".equals(method) && params != null) {
                handleStateDelta(params);
            } else if (("event.emit".equals(method) || "events.emit".equals(method)) && params != null) {
                handleEventEmit(params);
            }
        }
    }

    private JsonObject awaitOkResponse(InputStream in, long expectedId, String method) throws IOException {
        while (running.get()) {
            JsonObject frame = OwoCtlFrameCodec.readFrame(in);
            if (frame == null) {
                throw new IOException("EOF waiting for '" + method + "' response");
            }
            String type = getString(frame, "type");
            if ("ping".equals(type)) {
                long tsMs = getLong(frame, "ts_ms", 0L);
                writeOrThrow(OwoCtlFrameCodec.buildPongFrame(tsMs));
                continue;
            }
            if ("notify".equals(type)) {
                String notifyMethod = getString(frame, "method");
                JsonObject params = getObject(frame, "params");
                if ("state.delta".equals(notifyMethod) && params != null) {
                    handleStateDelta(params);
                } else if (("event.emit".equals(notifyMethod) || "events.emit".equals(notifyMethod))
                    && params != null) {
                    handleEventEmit(params);
                }
                continue;
            }
            if ("res".equals(type) && getLong(frame, "id", -1L) == expectedId) {
                boolean ok = getBoolean(frame, "ok", false);
                if (!ok) {
                    throw new IOException("'" + method + "' rejected by owod: " + OwoCtlFrameCodec.toJson(frame));
                }
                return frame;
            }
        }
        throw new IOException("Transport stopped while awaiting '" + method + "' response");
    }

    private void applyWatchSnapshot(JsonObject watchResponse) {
        JsonObject result = getObject(watchResponse, "result");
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
            if ("mux".equals(getString(entry, "service_id"))
                && "mux.stage".equals(getString(entry, "key"))) {
                JsonObject payload = getObject(entry, "payload");
                if (payload != null) {
                    listener.onStageUpdate(StageSnapshot.fromJson(payload));
                }
            }
        }
    }

    private void handleStateDelta(JsonObject params) {
        if (!"mux".equals(getString(params, "service_id"))
            || !"mux.stage".equals(getString(params, "key"))) {
            return;
        }
        boolean removed = getBoolean(params, "removed", false);
        JsonObject payload = getObject(params, "payload");
        if (removed || payload == null) {
            listener.onStageRemoved();
            return;
        }
        listener.onStageUpdate(StageSnapshot.fromJson(payload));
    }

    private void handleEventEmit(JsonObject params) {
        String topic = getString(params, "topic");
        JsonObject payload = getObject(params, "payload");
        if (TOPIC_CMD_SCREENSHOT.equals(topic) && payload != null) {
            String requestId = getString(payload, "request_id");
            String outPath = getString(payload, "out_path");
            listener.onScreenshotCommand(requestId, outPath);
        } else if (TOPIC_CMD_CLOSE.equals(topic)) {
            boolean force = payload != null && getBoolean(payload, "force", false);
            listener.onCloseCommand(force);
        }
    }

    private void writeOrThrow(JsonObject frame) throws IOException {
        synchronized (writeLock) {
            OutputStream out = activeOut;
            if (out == null) {
                throw new IOException("Bridge stdio output stream closed");
            }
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
        ProcessBuilder pb = new ProcessBuilder(
            bin.toString(),
            "--bridge-stdio",
            "--socket",
            sock.toString()
        );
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

    private static Path resolveOwoHome(Function<String, String> env, String userHome) {
        String raw = env != null ? env.apply("OWO_HOME") : null;
        if (raw != null && !raw.trim().isEmpty()) {
            return Paths.get(raw.trim());
        }
        return Paths.get(userHome != null ? userHome : ".", ".owo");
    }

    private static boolean isUsableExecutable(Path path) {
        return path != null && Files.isRegularFile(path) && Files.isExecutable(path);
    }

    private static String getString(JsonObject obj, String key) {
        JsonElement el = obj.get(key);
        return (el != null && el.isJsonPrimitive() && el.getAsJsonPrimitive().isString())
            ? el.getAsString()
            : null;
    }

    private static JsonObject getObject(JsonObject obj, String key) {
        JsonElement el = obj.get(key);
        return (el != null && el.isJsonObject()) ? el.getAsJsonObject() : null;
    }

    private static long getLong(JsonObject obj, String key, long fallback) {
        JsonElement el = obj.get(key);
        return (el != null && el.isJsonPrimitive() && el.getAsJsonPrimitive().isNumber())
            ? el.getAsLong()
            : fallback;
    }

    private static boolean getBoolean(JsonObject obj, String key, boolean fallback) {
        JsonElement el = obj.get(key);
        return (el != null && el.isJsonPrimitive() && el.getAsJsonPrimitive().isBoolean())
            ? el.getAsBoolean()
            : fallback;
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
            try {
                process.getOutputStream().close();
            } catch (IOException ignored) {
                // Best-effort close to trigger graceful EOF exit in owo-osrsd --bridge-stdio.
            }
            process.destroy();
        }
    }
}
