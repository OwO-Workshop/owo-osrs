package dev.owo.osrs;

import com.google.gson.Gson;
import com.google.gson.GsonBuilder;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.google.gson.JsonParseException;
import com.google.gson.JsonParser;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.CodingErrorAction;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Framed {@code owo-ctl} v2 wire codec: {@code u32 BE} length prefix + UTF-8 JSON object
 * ({@code <= 262_144} bytes, no trailing CR/LF, Gson 2.8.5 compatible).
 */
public final class OwoCtlFrameCodec {
    public static final int MAX_FRAME_BYTES = 262_144;
    public static final String PROTOCOL_NAME = "owo-ctl";
    public static final String PROTOCOL_VERSION = "2.0.0";

    private static final Gson GSON = new GsonBuilder()
        .serializeNulls()
        .disableHtmlEscaping()
        .create();

    private OwoCtlFrameCodec() {
    }

    /** Generates strictly odd client request IDs ({@code 1, 3, 5, ...}) per owo-ctl v2 parity rules. */
    public static final class OddRequestIdGenerator {
        private final AtomicLong next = new AtomicLong(1L);

        public long nextId() {
            return next.getAndAdd(2L);
        }
    }

    public static byte[] encodeFrame(JsonObject payload) throws IOException {
        if (payload == null) {
            throw new IOException("Frame payload must not be null");
        }
        String json = GSON.toJson(payload);
        byte[] body = json.getBytes(StandardCharsets.UTF_8);
        if (body.length == 0) {
            throw new IOException("Zero-length frame payload is forbidden");
        }
        if (body.length > MAX_FRAME_BYTES) {
            throw new IOException("Frame size " + body.length + " exceeds cap " + MAX_FRAME_BYTES);
        }
        byte last = body[body.length - 1];
        if (last == '\n' || last == '\r') {
            throw new IOException("Trailing CR/LF is forbidden on owo-ctl wire frames");
        }
        byte[] frame = new byte[4 + body.length];
        int len = body.length;
        frame[0] = (byte) ((len >>> 24) & 0xFF);
        frame[1] = (byte) ((len >>> 16) & 0xFF);
        frame[2] = (byte) ((len >>> 8) & 0xFF);
        frame[3] = (byte) (len & 0xFF);
        System.arraycopy(body, 0, frame, 4, body.length);
        return frame;
    }

    public static void writeFrame(OutputStream out, JsonObject payload) throws IOException {
        byte[] frame = encodeFrame(payload);
        out.write(frame);
        out.flush();
    }

    /**
     * Reads one {@code u32 BE} length-prefixed JSON object from {@code in}.
     * Returns {@code null} on clean EOF at a frame boundary.
     */
    public static JsonObject readFrame(InputStream in) throws IOException {
        byte[] header = new byte[4];
        int headerRead = 0;
        while (headerRead < 4) {
            int n = in.read(header, headerRead, 4 - headerRead);
            if (n < 0) {
                if (headerRead == 0) {
                    return null;
                }
                throw new EOFException("Truncated u32 BE frame header at EOF");
            }
            headerRead += n;
        }

        long len = ((header[0] & 0xFFL) << 24)
            | ((header[1] & 0xFFL) << 16)
            | ((header[2] & 0xFFL) << 8)
            | (header[3] & 0xFFL);

        if (len <= 0 || len > MAX_FRAME_BYTES) {
            throw new IOException("Frame length " + len + " outside valid range 1.." + MAX_FRAME_BYTES);
        }

        byte[] body = new byte[(int) len];
        int bodyRead = 0;
        while (bodyRead < body.length) {
            int n = in.read(body, bodyRead, body.length - bodyRead);
            if (n < 0) {
                throw new EOFException("Truncated JSON frame body at EOF");
            }
            bodyRead += n;
        }

        byte last = body[body.length - 1];
        if (last == '\n' || last == '\r') {
            throw new IOException("Trailing CR/LF is forbidden on owo-ctl wire frames");
        }

        String text;
        try {
            text = StandardCharsets.UTF_8.newDecoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT)
                .decode(ByteBuffer.wrap(body))
                .toString();
        } catch (CharacterCodingException e) {
            throw new IOException("Invalid UTF-8 frame payload", e);
        }

        JsonElement parsed;
        try {
            parsed = new JsonParser().parse(text);
        } catch (JsonParseException e) {
            throw new IOException("Invalid JSON frame payload", e);
        }
        if (parsed == null || !parsed.isJsonObject()) {
            throw new IOException("Expected JSON object frame");
        }
        return parsed.getAsJsonObject();
    }

    public static JsonObject buildHelloRequest(long id, String version, long pid, String instanceId) {
        JsonObject client = new JsonObject();
        client.addProperty("version", version);
        client.addProperty("pid", Math.max(1L, pid));
        client.addProperty("instance_id", instanceId);

        JsonObject params = new JsonObject();
        params.addProperty("protocol", PROTOCOL_NAME);
        params.addProperty("protocol_version", PROTOCOL_VERSION);
        params.addProperty("min_protocol_version", PROTOCOL_VERSION);
        params.addProperty("max_frame_bytes", MAX_FRAME_BYTES);
        params.addProperty("role", "client");
        params.add("client", client);
        params.add("capabilities", new JsonArray());
        params.add("features", new JsonArray());

        return buildRequest(id, "hello", params);
    }

    public static JsonObject buildStateWatchRequest(long id, String serviceId, String key) {
        JsonObject params = new JsonObject();
        params.addProperty("service_id", serviceId);
        params.addProperty("key", key);
        return buildRequest(id, "state.watch", params);
    }

    public static JsonObject buildEventsSubscribeRequest(long id, String... topics) {
        JsonArray arr = new JsonArray();
        for (String topic : topics) {
            arr.add(topic);
        }
        JsonObject params = new JsonObject();
        params.add("topics", arr);
        return buildRequest(id, "events.subscribe", params);
    }

    public static JsonObject buildServiceCallRequest(
        long id,
        String serviceId,
        String action,
        JsonObject arguments
    ) {
        JsonObject params = new JsonObject();
        params.addProperty("service_id", serviceId);
        params.addProperty("action", action);
        params.add("arguments", arguments != null ? arguments : new JsonObject());
        return buildRequest(id, "service.call", params);
    }

    public static JsonObject buildPongFrame(long tsMs) {
        JsonObject frame = new JsonObject();
        frame.addProperty("type", "pong");
        frame.addProperty("ts_ms", tsMs);
        return frame;
    }

    private static JsonObject buildRequest(long id, String method, JsonObject params) {
        JsonObject req = new JsonObject();
        req.addProperty("type", "req");
        req.addProperty("id", id);
        req.addProperty("method", method);
        req.add("params", params);
        return req;
    }

    public static String toJson(JsonObject object) {
        return GSON.toJson(object);
    }
}
