package dev.owo.osrs;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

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
import java.util.concurrent.TimeUnit;
import java.util.function.Consumer;
import javax.imageio.ImageIO;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

final class ScreenshotCaptureHandlerTest {
    private static final class CaptureReply {
        final String requestId;
        final boolean ok;
        final String outPath;
        final String sha256;
        final String error;

        CaptureReply(String requestId, boolean ok, String outPath, String sha256, String error) {
            this.requestId = requestId;
            this.ok = ok;
            this.outPath = outPath;
            this.sha256 = sha256;
            this.error = error;
        }
    }

    @Test
    void syntheticBufferedImageWritesAtomic0600PngWithVerifiedSha256(@TempDir Path tempDir) throws Exception {
        Path capturesRoot = tempDir.resolve("global/captures");
        Files.createDirectories(capturesRoot);
        Path outFile = capturesRoot.resolve("osrs-test-1.png");
        // Pre-allocate empty 0600 file just like owo-osrsd allocate_capture_path()
        Files.createFile(outFile, PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rw-------")));

        BufferedImage synthetic = new BufferedImage(64, 48, BufferedImage.TYPE_INT_ARGB);
        Graphics2D g = synthetic.createGraphics();
        g.setColor(new Color(0x22, 0x88, 0xCC));
        g.fillRect(0, 0, 64, 48);
        g.dispose();

        CompletableFuture<CaptureReply> replyFuture = new CompletableFuture<>();
        ScreenshotCaptureHandler handler = new ScreenshotCaptureHandler(
            capturesRoot,
            cb -> cb.accept(synthetic),
            (reqId, ok, path, sha, err) -> replyFuture.complete(new CaptureReply(reqId, ok, path, sha, err)),
            3_000L
        );
        try {
            handler.handleScreenshotCommand("req-1", outFile.toString());
            CaptureReply reply = replyFuture.get(5, TimeUnit.SECONDS);

            assertTrue(reply.ok, "expected ok capture, got error: " + reply.error);
            assertEquals("req-1", reply.requestId);
            assertEquals(outFile.toString(), reply.outPath);
            assertNull(reply.error);
            assertNotNull(reply.sha256);
            assertEquals(64, reply.sha256.length());

            byte[] diskBytes = Files.readAllBytes(outFile);
            assertArrayEquals(
                new byte[] {(byte) 0x89, 'P', 'N', 'G', '\r', '\n', 0x1a, '\n'},
                java.util.Arrays.copyOf(diskBytes, 8)
            );
            assertEquals(ScreenshotCaptureHandler.sha256Hex(diskBytes), reply.sha256);

            Set<PosixFilePermission> perms = Files.getPosixFilePermissions(outFile);
            assertEquals(PosixFilePermissions.fromString("rw-------"), perms);

            BufferedImage decoded = ImageIO.read(outFile.toFile());
            assertEquals(64, decoded.getWidth());
            assertEquals(48, decoded.getHeight());
        } finally {
            handler.shutdown();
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

        for (String bad : badPaths) {
            CompletableFuture<CaptureReply> replyFuture = new CompletableFuture<>();
            ScreenshotCaptureHandler handler = new ScreenshotCaptureHandler(
                capturesRoot,
                cb -> {
                    throw new AssertionError("DrawManager must not be invoked for rejected path: " + bad);
                },
                (reqId, ok, path, sha, err) -> replyFuture.complete(new CaptureReply(reqId, ok, path, sha, err)),
                3_000L
            );
            try {
                handler.handleScreenshotCommand("bad-req", bad);
                CaptureReply reply = replyFuture.get(2, TimeUnit.SECONDS);
                assertFalse(reply.ok, "path must be rejected: " + bad);
                assertNotNull(reply.error);
            } finally {
                handler.shutdown();
            }
        }
    }

    @Test
    void timeoutGuardFiresWhenDrawManagerStallsAndIgnoresLateFrame(@TempDir Path tempDir) throws Exception {
        Path capturesRoot = tempDir.resolve("global/captures");
        Files.createDirectories(capturesRoot);
        Path outFile = capturesRoot.resolve("stalled.png");

        CompletableFuture<Consumer<Image>> capturedCb = new CompletableFuture<>();
        CompletableFuture<CaptureReply> replyFuture = new CompletableFuture<>();
        ScreenshotCaptureHandler handler = new ScreenshotCaptureHandler(
            capturesRoot,
            capturedCb::complete,
            (reqId, ok, path, sha, err) -> replyFuture.complete(new CaptureReply(reqId, ok, path, sha, err)),
            100L
        );
        try {
            assertEquals(3_000L, ScreenshotCaptureHandler.DEFAULT_TIMEOUT_MS);
            handler.handleScreenshotCommand("req-timeout", outFile.toString());
            CaptureReply reply = replyFuture.get(2, TimeUnit.SECONDS);

            assertFalse(reply.ok);
            assertEquals("req-timeout", reply.requestId);
            assertNotNull(reply.error);
            assertTrue(reply.error.contains("Timed out"));

            // Late delivery after timeout must not write the file
            Consumer<Image> cb = capturedCb.get(1, TimeUnit.SECONDS);
            cb.accept(new BufferedImage(16, 16, BufferedImage.TYPE_INT_RGB));
            Thread.sleep(50L);
            assertFalse(Files.exists(outFile));
        } finally {
            handler.shutdown();
        }
    }
}
