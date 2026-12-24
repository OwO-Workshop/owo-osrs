package dev.owo.osrs;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.google.gson.JsonArray;
import com.google.gson.JsonObject;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.PipedInputStream;
import java.io.PipedOutputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.PosixFilePermissions;
import java.util.HashMap;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

final class BridgeStdioTransportTest {
    @Test
    void binaryResolutionPrefersEnvFallsBackOnInvalidPathAndBackoffCapsAt30s(@TempDir Path tempDir) throws Exception {
        Path envBin = tempDir.resolve("env-osrsd");
        Files.writeString(envBin, "#!/bin/sh\nexit 0\n");
        Files.setPosixFilePermissions(envBin, PosixFilePermissions.fromString("rwxr-xr-x"));

        Path fallbackBin = tempDir.resolve("owo-home/global/releases/current/libexec/owo-osrsd");
        Files.createDirectories(fallbackBin.getParent());
        Files.writeString(fallbackBin, "#!/bin/sh\nexit 0\n");
        Files.setPosixFilePermissions(fallbackBin, PosixFilePermissions.fromString("rwxr-xr-x"));

        Map<String, String> env = new HashMap<>();
        env.put("OWO_OSRSD_BIN", envBin.toString());
        env.put("OWO_HOME", tempDir.resolve("owo-home").toString());
        assertEquals(envBin, BridgeStdioTransport.resolveOsrsdBinary(env::get, tempDir.toString()));

        // Invalid relative / NUL OWO_OSRSD_BIN safely skips to fallback (never throws)
        env.put("OWO_OSRSD_BIN", "../relative\u0000bad");
        Path resolved = BridgeStdioTransport.resolveOsrsdBinary(env::get, tempDir.toString());
        assertNotNull(resolved);
        assertTrue(Files.isExecutable(resolved));

        // Verify backoff schedule: 250 -> 500 -> ... -> 30_000 cap
        long b = BridgeStdioTransport.INITIAL_BACKOFF_MS;
        assertEquals(250L, b);
        b = BridgeStdioTransport.nextBackoffMs(b);
        assertEquals(500L, b);
        for (int i = 0; i < 20; i++) {
            b = BridgeStdioTransport.nextBackoffMs(b);
        }
        assertEquals(BridgeStdioTransport.MAX_BACKOFF_MS, b);
    }

    @Test
    void fullHandshakeBufferedSnapshotStageDeltaEventsPingPongAndCallError() throws Exception {
        PipedOutputStream clientToServer = new PipedOutputStream();
        PipedInputStream serverRead = new PipedInputStream(clientToServer, 64 * 1024);
        PipedOutputStream serverToClient = new PipedOutputStream();
        PipedInputStream clientRead = new PipedInputStream(serverToClient, 64 * 1024);

        CompletableFuture<Boolean> connected = new CompletableFuture<>();
        CompletableFuture<StageSnapshot> initialStage = new CompletableFuture<>();
        CompletableFuture<Boolean> stageRemoved = new CompletableFuture<>();
        CompletableFuture<String> screenshotReq = new CompletableFuture<>();
        CompletableFuture<Boolean> closeForce = new CompletableFuture<>();
        CompletableFuture<Boolean> callErrorSeen = new CompletableFuture<>();

        AtomicBoolean opened = new AtomicBoolean(false);
        BridgeStdioTransport transport = new BridgeStdioTransport(
            new BridgeStdioTransport.Listener() {
                @Override
                public void onConnected() {
                    connected.complete(true);
                }

                @Override
                public void onDisconnected() {
                }

                @Override
                public void onCallError() {
                    callErrorSeen.complete(true);
                }

                @Override
                public void onStageUpdate(StageSnapshot snapshot) {
                    assertTrue(connected.isDone(), "stage update must not fire before handshake completes");
                    initialStage.complete(snapshot);
                }

                @Override
                public void onStageRemoved() {
                    stageRemoved.complete(true);
                }

                @Override
                public void onScreenshotCommand(String requestId, String outPath) {
                    screenshotReq.complete(requestId + "|" + outPath);
                }

                @Override
                public void onCloseCommand(boolean force) {
                    closeForce.complete(force);
                }
            },
            () -> {
                if (!opened.compareAndSet(false, true)) {
                    throw new IOException("stop after single test session");
                }
                return new BridgeStdioTransport.ChildConnection() {
                    @Override
                    public InputStream input() {
                        return clientRead;
                    }

                    @Override
                    public OutputStream output() {
                        return clientToServer;
                    }

                    @Override
                    public void close() {
                        try {
                            clientToServer.close();
                        } catch (IOException ignored) {
                        }
                        try {
                            clientRead.close();
                        } catch (IOException ignored) {
                        }
                    }
                };
            },
            "2.0.0",
            9999L
        );

        transport.start();
        try {
            // 1. Expect hello (role: "client", odd id=1)
            JsonObject hello = OwoCtlFrameCodec.readFrame(serverRead);
            assertNotNull(hello);
            assertEquals("hello", hello.get("method").getAsString());
            assertEquals(1L, hello.get("id").getAsLong());
            assertEquals("client", hello.getAsJsonObject("params").get("role").getAsString());
            sendOkRes(serverToClient, 1L, new JsonObject());

            // 2. Expect state.watch (mux / mux.stage, id=3) and return initial snapshot
            JsonObject watch = OwoCtlFrameCodec.readFrame(serverRead);
            assertEquals("state.watch", watch.get("method").getAsString());
            assertEquals(3L, watch.get("id").getAsLong());
            assertEquals("mux", watch.getAsJsonObject("params").get("service_id").getAsString());
            assertEquals("mux.stage", watch.getAsJsonObject("params").get("key").getAsString());

            JsonObject stagePayload = new JsonObject();
            stagePayload.addProperty("dock_enabled", true);
            stagePayload.addProperty("selected", true);
            stagePayload.addProperty("x", 10);
            stagePayload.addProperty("y", 20);
            stagePayload.addProperty("width", 800);
            stagePayload.addProperty("height", 600);
            JsonObject snapEntry = new JsonObject();
            snapEntry.addProperty("service_id", "mux");
            snapEntry.addProperty("key", "mux.stage");
            snapEntry.add("payload", stagePayload);
            JsonArray snapshot = new JsonArray();
            snapshot.add(snapEntry);
            JsonObject watchResult = new JsonObject();
            watchResult.addProperty("subscribed", true);
            watchResult.add("snapshot", snapshot);
            sendOkRes(serverToClient, 3L, watchResult);

            // 3. Expect events.subscribe (id=5) with valid exact topics
            JsonObject sub = OwoCtlFrameCodec.readFrame(serverRead);
            assertEquals("events.subscribe", sub.get("method").getAsString());
            assertEquals(5L, sub.get("id").getAsLong());
            JsonArray topics = sub.getAsJsonObject("params").getAsJsonArray("topics");
            assertEquals(2, topics.size());
            assertEquals("osrs.cmd.close", topics.get(0).getAsString());
            assertEquals("osrs.cmd.screenshot", topics.get(1).getAsString());
            sendOkRes(serverToClient, 5L, new JsonObject());

            assertTrue(connected.get(3, TimeUnit.SECONDS));
            StageSnapshot snap = initialStage.get(3, TimeUnit.SECONDS);
            assertEquals(800, snap.width);

            // 4. Send ping -> expect pong with matching ts_ms
            JsonObject ping = new JsonObject();
            ping.addProperty("type", "ping");
            ping.addProperty("ts_ms", 123456789L);
            OwoCtlFrameCodec.writeFrame(serverToClient, ping);
            JsonObject pong = OwoCtlFrameCodec.readFrame(serverRead);
            assertEquals("pong", pong.get("type").getAsString());
            assertEquals(123456789L, pong.get("ts_ms").getAsLong());

            // 5. Send state.delta removed:true -> expect onStageRemoved
            JsonObject deltaParams = new JsonObject();
            deltaParams.addProperty("service_id", "mux");
            deltaParams.addProperty("key", "mux.stage");
            deltaParams.addProperty("removed", true);
            JsonObject delta = new JsonObject();
            delta.addProperty("type", "notify");
            delta.addProperty("method", "state.delta");
            delta.add("params", deltaParams);
            OwoCtlFrameCodec.writeFrame(serverToClient, delta);
            assertTrue(stageRemoved.get(3, TimeUnit.SECONDS));

            // 6. Send events.emit osrs.cmd.screenshot and osrs.cmd.close
            JsonObject capPayload = new JsonObject();
            capPayload.addProperty("request_id", "cap-42");
            capPayload.addProperty("out_path", "/tmp/fake.png");
            sendEventEmit(serverToClient, "osrs.cmd.screenshot", capPayload);
            assertEquals("cap-42|/tmp/fake.png", screenshotReq.get(3, TimeUnit.SECONDS));

            JsonObject closePayload = new JsonObject();
            closePayload.addProperty("force", true);
            sendEventEmit(serverToClient, "osrs.cmd.close", closePayload);
            assertTrue(closeForce.get(3, TimeUnit.SECONDS));

            // 7. Outbound service.call uses next odd ID (7); non-OK response triggers onCallError
            JsonObject bsArgs = new JsonObject();
            bsArgs.addProperty("bridge_connected", true);
            assertTrue(transport.sendServiceCall("osrs", "bridge_state", bsArgs));
            JsonObject callFrame = OwoCtlFrameCodec.readFrame(serverRead);
            assertEquals(7L, callFrame.get("id").getAsLong());
            assertEquals("service.call", callFrame.get("method").getAsString());
            assertEquals("bridge_state", callFrame.getAsJsonObject("params").get("action").getAsString());

            JsonObject errRes = new JsonObject();
            errRes.addProperty("type", "res");
            errRes.addProperty("id", 7L);
            errRes.addProperty("ok", false);
            errRes.addProperty("error", "UNAVAILABLE");
            OwoCtlFrameCodec.writeFrame(serverToClient, errRes);
            assertTrue(callErrorSeen.get(3, TimeUnit.SECONDS));
        } finally {
            transport.stop();
            serverToClient.close();
            serverRead.close();
        }
    }

    private static void sendOkRes(OutputStream out, long id, JsonObject result) throws IOException {
        JsonObject res = new JsonObject();
        res.addProperty("type", "res");
        res.addProperty("id", id);
        res.addProperty("ok", true);
        res.add("result", result);
        OwoCtlFrameCodec.writeFrame(out, res);
    }

    private static void sendEventEmit(OutputStream out, String topic, JsonObject payload) throws IOException {
        JsonObject params = new JsonObject();
        params.addProperty("topic", topic);
        params.addProperty("source_service", "osrs");
        params.add("payload", payload);
        JsonObject frame = new JsonObject();
        frame.addProperty("type", "notify");
        frame.addProperty("method", "events.emit");
        frame.add("params", params);
        OwoCtlFrameCodec.writeFrame(out, frame);
    }
}
