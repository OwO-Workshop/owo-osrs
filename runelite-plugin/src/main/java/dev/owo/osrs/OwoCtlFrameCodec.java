package dev.owo.osrs;

import com.google.gson.Gson;
import com.google.gson.GsonBuilder;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.google.gson.JsonParseException;
import com.google.gson.JsonParser;
import com.google.gson.JsonPrimitive;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.CodingErrorAction;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Function;

/**
 * Framed {@code owo-ctl} v2 wire codec ({@code u32 BE} length + UTF-8 JSON, {@code <= 262_144} B,
 * no trailing CR/LF, Gson 2.8.5 compatible) plus shared JSON/path helpers.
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

    /** Returns strictly odd client request IDs ({@code 1, 3, 5, ...}) per owo-ctl v2 parity rules. */
    public static long nextOddId(AtomicLong seq) {
        return seq.getAndAdd(2L);
    }

    public static byte[] encodeFrame(JsonObject payload) throws IOException {
        if (payload == null) {
            throw new IOException("Frame payload must not be null");
        }
        byte[] body = GSON.toJson(payload).getBytes(StandardCharsets.UTF_8);
        if (body.length == 0 || body.length > MAX_FRAME_BYTES) {
            throw new IOException("Frame size " + body.length + " outside 1.." + MAX_FRAME_BYTES);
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
        out.write(encodeFrame(payload));
        out.flush();
    }

    /** Reads one {@code u32 BE} JSON object frame; returns {@code null} on clean boundary EOF. */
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
            throw new IOException("Frame length " + len + " outside 1.." + MAX_FRAME_BYTES);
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

    public static String toJson(JsonObject object) {
        return GSON.toJson(object);
    }

    static Path resolveOwoHome(Function<String, String> env, String userHome) {
        String raw = env != null ? env.apply("OWO_HOME") : null;
        if (raw != null && !raw.trim().isEmpty()) {
            return Paths.get(raw.trim());
        }
        return Paths.get(userHome != null ? userHome : ".", ".owo");
    }

    static String optString(JsonObject obj, String key, String alt) {
        JsonElement el = pick(obj, key, alt);
        return (el != null && el.isJsonPrimitive() && el.getAsJsonPrimitive().isString())
            ? el.getAsString()
            : null;
    }

    static JsonObject optObject(JsonObject obj, String... keys) {
        for (String key : keys) {
            JsonElement el = obj.get(key);
            if (el != null && el.isJsonObject()) {
                return el.getAsJsonObject();
            }
        }
        return null;
    }

    static Boolean optBoolean(JsonObject obj, String key, String alt) {
        JsonElement el = pick(obj, key, alt);
        return (el != null && el.isJsonPrimitive() && el.getAsJsonPrimitive().isBoolean())
            ? el.getAsBoolean()
            : null;
    }

    static long optLong(JsonObject obj, String key, long fallback) {
        JsonElement el = obj.get(key);
        if (el == null || !el.isJsonPrimitive() || !el.getAsJsonPrimitive().isNumber()) {
            return fallback;
        }
        try {
            return el.getAsLong();
        } catch (NumberFormatException ignored) {
            return fallback;
        }
    }

    static Integer optInt(JsonObject obj, String key, String alt) {
        JsonElement el = pick(obj, key, alt);
        if (el == null || !el.isJsonPrimitive()) {
            return null;
        }
        JsonPrimitive prim = el.getAsJsonPrimitive();
        if (!prim.isNumber()) {
            return null;
        }
        try {
            double val = prim.getAsDouble();
            if (!Double.isFinite(val) || val < Integer.MIN_VALUE || val > Integer.MAX_VALUE) {
                return null;
            }
            return (int) Math.round(val);
        } catch (NumberFormatException ignored) {
            return null;
        }
    }

    private static JsonElement pick(JsonObject obj, String key, String alt) {
        JsonElement el = obj.get(key);
        if ((el == null || el.isJsonNull()) && alt != null) {
            el = obj.get(alt);
        }
        return el;
    }

    private static JsonObject buildRequest(long id, String method, JsonObject params) {
        JsonObject req = new JsonObject();
        req.addProperty("type", "req");
        req.addProperty("id", id);
        req.addProperty("method", method);
        req.add("params", params);
        return req;
    }
}
