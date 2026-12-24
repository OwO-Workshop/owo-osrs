package dev.owo.osrs;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.google.gson.JsonObject;
import java.awt.Color;
import java.awt.Graphics2D;
import java.awt.Image;
import java.awt.image.BufferedImage;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.PosixFilePermission;
import java.nio.file.attribute.PosixFilePermissions;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;
import java.util.function.Consumer;
import javax.imageio.ImageIO;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

final class ScreenshotCaptureHandlerTest {
    @Test
    void syntheticBufferedImageWritesAtomic0600PngWithVerifiedSha256(@TempDir Path tempDir) throws Exception {
        Path capturesRoot = tempDir.resolve("global/captures");
        Files.createDirectories(capturesRoot);
        Path outFile = capturesRoot.resolve("osrs-test-1.png");
        Files.createFile(outFile, PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rw-------")));

        BufferedImage synthetic = new BufferedImage(64, 48, BufferedImage.TYPE_INT_ARGB);
        Graphics2D g = synthetic.createGraphics();
        g.setColor(new Color(0x22, 0x88, 0xCC));
        g.fillRect(0, 0, 64, 48);
        g.dispose();

        ScheduledExecutorService sched = Executors.newSingleThreadScheduledExecutor();
        CompletableFuture<JsonObject> replyFuture = new CompletableFuture<>();
        ScreenshotCaptureHandler handler = new ScreenshotCaptureHandler(
            capturesRoot,
            cb -> cb.accept(synthetic),
            replyFuture::complete,
            sched,
            3_000L
        );
        try {
            handler.handleScreenshotCommand("req-1", outFile.toString());
            JsonObject reply = replyFuture.get(5, TimeUnit.SECONDS);

            assertTrue(reply.get("ok").getAsBoolean(), "expected ok capture, got: " + reply);
            assertEquals("req-1", reply.get("request_id").getAsString());
            assertEquals(outFile.toString(), reply.get("out_path").getAsString());
            assertFalse(reply.has("error"));
            String sha = reply.get("sha256").getAsString();
            assertEquals(64, sha.length());

            byte[] diskBytes = Files.readAllBytes(outFile);
            assertArrayEquals(
                new byte[] {(byte) 0x89, 'P', 'N', 'G', '\r', '\n', 0x1a, '\n'},
                java.util.Arrays.copyOf(diskBytes, 8)
            );
            assertEquals(ScreenshotCaptureHandler.sha256Hex(diskBytes), sha);

            Set<PosixFilePermission> perms = Files.getPosixFilePermissions(outFile);
            assertEquals(PosixFilePermissions.fromString("rw-------"), perms);

            BufferedImage decoded = ImageIO.read(outFile.toFile());
            assertEquals(64, decoded.getWidth());
            assertEquals(48, decoded.getHeight());
        } finally {
            handler.shutdown();
            sched.shutdownNow();
        }
    }

    @Test
    void rejectsTraversalOutOfRootAndSymlinks(@TempDir Path tempDir) throws Exception {
        Path capturesRoot = tempDir.resolve("global/captures");
        Files.createDirectories(capturesRoot);
        Path outside = tempDir.resolve("outside");
        Files.createDirectories(outside);

        Path symlinkFile = capturesRoot.resolve("evil-link.png");
        Files.createSymbolicLink(symlinkFile, outside.resolve("secret.png"));

        Path symlinkSubdir = capturesRoot.resolve("linkdir");
        Files.createSymbolicLink(symlinkSubdir, outside);

        Path realSubdir = capturesRoot.resolve("real-sub/nested");
        Files.createDirectories(realSubdir);
        Path intraRootSymlink = capturesRoot.resolve("link-to-sub");
        Files.createSymbolicLink(intraRootSymlink, capturesRoot.resolve("real-sub"));

        String[] badPaths = new String[] {
            capturesRoot.toString() + "/../escape.png",
            outside.resolve("escape.png").toString(),
            "relative.png",
            capturesRoot.resolve("not-png.jpg").toString(),
            symlinkFile.toString(),
            symlinkSubdir.resolve("via-link.png").toString(),
            intraRootSymlink.resolve("nested/via-intra-link.png").toString()
        };

        ScheduledExecutorService sched = Executors.newSingleThreadScheduledExecutor();
        try {
            for (String bad : badPaths) {
                CompletableFuture<JsonObject> replyFuture = new CompletableFuture<>();
                ScreenshotCaptureHandler handler = new ScreenshotCaptureHandler(
                    capturesRoot,
                    cb -> {
                        throw new AssertionError("DrawManager must not be invoked for rejected path: " + bad);
                    },
                    replyFuture::complete,
                    sched,
                    3_000L
                );
                try {
                    handler.handleScreenshotCommand("bad-req", bad);
                    JsonObject reply = replyFuture.get(2, TimeUnit.SECONDS);
                    assertFalse(reply.get("ok").getAsBoolean(), "path must be rejected: " + bad);
                    assertNotNull(reply.get("error"));
                } finally {
                    handler.shutdown();
                }
            }
        } finally {
            sched.shutdownNow();
        }
    }

    @Test
    void timeoutGuardFiresWhenDrawManagerStallsAndIgnoresLateFrame(@TempDir Path tempDir) throws Exception {
        Path capturesRoot = tempDir.resolve("global/captures");
        Files.createDirectories(capturesRoot);
        Path outFile = capturesRoot.resolve("stalled.png");

        ScheduledExecutorService sched = Executors.newSingleThreadScheduledExecutor();
        CompletableFuture<Consumer<Image>> capturedCb = new CompletableFuture<>();
        CompletableFuture<JsonObject> replyFuture = new CompletableFuture<>();
        ScreenshotCaptureHandler handler = new ScreenshotCaptureHandler(
            capturesRoot,
            capturedCb::complete,
            replyFuture::complete,
            sched,
            100L
        );
        try {
            assertEquals(3_000L, ScreenshotCaptureHandler.DEFAULT_TIMEOUT_MS);
            handler.handleScreenshotCommand("req-timeout", outFile.toString());
            JsonObject reply = replyFuture.get(2, TimeUnit.SECONDS);

            assertFalse(reply.get("ok").getAsBoolean());
            assertEquals("req-timeout", reply.get("request_id").getAsString());
            assertTrue(reply.get("error").getAsString().contains("Timed out"));

            Consumer<Image> cb = capturedCb.get(1, TimeUnit.SECONDS);
            cb.accept(new BufferedImage(16, 16, BufferedImage.TYPE_INT_RGB));
            Thread.sleep(50L);
            assertFalse(Files.exists(outFile));
        } finally {
            handler.shutdown();
            sched.shutdownNow();
        }
    }
}
