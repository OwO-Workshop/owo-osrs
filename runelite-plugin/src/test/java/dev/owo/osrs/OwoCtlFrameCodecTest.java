package dev.owo.osrs;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.google.gson.JsonNull;
import com.google.gson.JsonObject;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import org.junit.jupiter.api.Test;

final class OwoCtlFrameCodecTest {
    @Test
    void roundTripEncodesU32BeLengthAndPreservesNullsAndUtf8() throws Exception {
        JsonObject args = new JsonObject();
        args.addProperty("bridge_connected", true);
        args.addProperty("subtitle", "World 330 — ⚔️ GE");
        args.add("attention_reason", JsonNull.INSTANCE);
        JsonObject req = OwoCtlFrameCodec.buildServiceCallRequest(7L, "osrs", "bridge_state", args);

        ByteArrayOutputStream out = new ByteArrayOutputStream();
        OwoCtlFrameCodec.writeFrame(out, req);
        byte[] raw = out.toByteArray();

        int declaredLen = ((raw[0] & 0xFF) << 24)
            | ((raw[1] & 0xFF) << 16)
            | ((raw[2] & 0xFF) << 8)
            | (raw[3] & 0xFF);
        assertEquals(raw.length - 4, declaredLen);

        ByteArrayInputStream in = new ByteArrayInputStream(raw);
        JsonObject decoded = OwoCtlFrameCodec.readFrame(in);
        assertNotNull(decoded);
        assertEquals("req", decoded.get("type").getAsString());
        assertEquals(7L, decoded.get("id").getAsLong());
        assertEquals("service.call", decoded.get("method").getAsString());
        JsonObject decArgs = decoded.getAsJsonObject("params").getAsJsonObject("arguments");
        assertEquals("World 330 — ⚔️ GE", decArgs.get("subtitle").getAsString());
        assertTrue(decArgs.get("attention_reason").isJsonNull());
        assertNull(OwoCtlFrameCodec.readFrame(in), "clean EOF at frame boundary returns null");
    }

    @Test
    void oddRequestIdGeneratorProducesStrictlyOddMonotonicIds() {
        OwoCtlFrameCodec.OddRequestIdGenerator gen = new OwoCtlFrameCodec.OddRequestIdGenerator();
        long prev = -1L;
        for (int i = 0; i < 100; i++) {
            long id = gen.nextId();
            assertEquals(1L, id & 1L, "request ID must be odd");
            assertTrue(id > prev, "request IDs must strictly increase");
            prev = id;
        }
    }

    @Test
    void rejectsOversizedZeroLengthTrailingNewlineAndTruncatedFrames() {
        // Encode oversized (> 262_144 B)
        JsonObject huge = new JsonObject();
        huge.addProperty("blob", "x".repeat(OwoCtlFrameCodec.MAX_FRAME_BYTES));
        assertThrows(IOException.class, () -> OwoCtlFrameCodec.encodeFrame(huge));

        // Decode oversized length header (MAX_FRAME_BYTES + 1)
        int over = OwoCtlFrameCodec.MAX_FRAME_BYTES + 1;
        byte[] overHeader = new byte[] {
            (byte) ((over >>> 24) & 0xFF),
            (byte) ((over >>> 16) & 0xFF),
            (byte) ((over >>> 8) & 0xFF),
            (byte) (over & 0xFF)
        };
        assertThrows(IOException.class, () -> OwoCtlFrameCodec.readFrame(new ByteArrayInputStream(overHeader)));

        // Decode high-bit unsigned u32 length (0x80000001)
        byte[] highBit = new byte[] {(byte) 0x80, 0x00, 0x00, 0x01};
        assertThrows(IOException.class, () -> OwoCtlFrameCodec.readFrame(new ByteArrayInputStream(highBit)));

        // Decode zero-length header
        byte[] zeroHeader = new byte[] {0, 0, 0, 0};
        assertThrows(IOException.class, () -> OwoCtlFrameCodec.readFrame(new ByteArrayInputStream(zeroHeader)));

        // Decode trailing LF rejected
        byte[] bodyWithLf = "{}\n".getBytes(StandardCharsets.UTF_8);
        byte[] lfFrame = new byte[4 + bodyWithLf.length];
        lfFrame[3] = (byte) bodyWithLf.length;
        System.arraycopy(bodyWithLf, 0, lfFrame, 4, bodyWithLf.length);
        assertThrows(IOException.class, () -> OwoCtlFrameCodec.readFrame(new ByteArrayInputStream(lfFrame)));

        // Truncated header & body throw EOFException
        assertThrows(EOFException.class, () -> OwoCtlFrameCodec.readFrame(new ByteArrayInputStream(new byte[] {0, 0})));
        assertThrows(EOFException.class, () -> OwoCtlFrameCodec.readFrame(
            new ByteArrayInputStream(new byte[] {0, 0, 0, 10, '{', '}'})));

        // Non-object JSON rejected
        byte[] arrBody = "[1,2,3]".getBytes(StandardCharsets.UTF_8);
        byte[] arrFrame = new byte[4 + arrBody.length];
        arrFrame[3] = (byte) arrBody.length;
        System.arraycopy(arrBody, 0, arrFrame, 4, arrBody.length);
        assertThrows(IOException.class, () -> OwoCtlFrameCodec.readFrame(new ByteArrayInputStream(arrFrame)));
    }
}
