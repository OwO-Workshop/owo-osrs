package dev.owo.osrs;

import com.google.gson.JsonObject;
import java.awt.Graphics2D;
import java.awt.Image;
import java.awt.image.BufferedImage;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.LinkOption;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.nio.file.attribute.FileAttribute;
import java.nio.file.attribute.PosixFilePermission;
import java.nio.file.attribute.PosixFilePermissions;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.Set;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Consumer;
import javax.imageio.ImageIO;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Zero-TCC {@code DrawManager} screenshot pipeline for {@code osrs.cmd.screenshot}:
 * validates {@code out_path} strictly inside {@code <OWO_HOME>/global/captures/}, copies the
 * frame on the render thread to {@link BufferedImage#TYPE_INT_RGB}, encodes PNG off-thread,
 * writes atomically with {@code 0600} permissions + SHA-256, and guards stalls with a 3s timeout.
 */
public final class ScreenshotCaptureHandler {
    public static final long DEFAULT_TIMEOUT_MS = 3_000L;

    private static final Logger log = LoggerFactory.getLogger(ScreenshotCaptureHandler.class);
    private static final Set<PosixFilePermission> OWNER_RW_ONLY =
        PosixFilePermissions.fromString("rw-------");
    private static final FileAttribute<Set<PosixFilePermission>> OWNER_RW_ATTR =
        PosixFilePermissions.asFileAttribute(OWNER_RW_ONLY);
    private static final char[] HEX = "0123456789abcdef".toCharArray();

    private final Path capturesRoot;
    private final Consumer<Consumer<Image>> frameRequester;
    private final Consumer<JsonObject> replySender;
    private final ScheduledExecutorService timeoutScheduler;
    private final long timeoutMs;
    private final ExecutorService encodeExecutor;
    private final AtomicBoolean closed = new AtomicBoolean(false);

    public ScreenshotCaptureHandler(
        Path capturesRoot,
        Consumer<Consumer<Image>> frameRequester,
        Consumer<JsonObject> replySender,
        ScheduledExecutorService timeoutScheduler,
        long timeoutMs
    ) {
        this.capturesRoot = capturesRoot;
        this.frameRequester = frameRequester;
        this.replySender = replySender;
        this.timeoutScheduler = timeoutScheduler;
        this.timeoutMs = Math.max(1L, timeoutMs);
        this.encodeExecutor = Executors.newSingleThreadExecutor(r -> {
            Thread t = new Thread(r, "owo-osrs-png-encoder");
            t.setDaemon(true);
            return t;
        });
    }

    public static Path resolveDefaultCapturesRoot() {
        return OwoCtlFrameCodec.resolveOwoHome(System::getenv, System.getProperty("user.home"))
            .resolve("global")
            .resolve("captures");
    }

    public void handleScreenshotCommand(String requestId, String rawOutPath) {
        if (requestId == null || requestId.trim().isEmpty()) {
            log.warn("Ignoring osrs.cmd.screenshot without request_id");
            return;
        }
        if (closed.get()) {
            sendReply(requestId, false, rawOutPath, null, "Screenshot handler is shutting down");
            return;
        }
        try {
            validateOutPath(rawOutPath, capturesRoot);
        } catch (IOException | IllegalArgumentException e) {
            sendReply(requestId, false, rawOutPath, null, e.getMessage());
            return;
        }

        final AtomicBoolean completed = new AtomicBoolean(false);
        final ScheduledFuture<?> timeoutFuture;
        try {
            timeoutFuture = timeoutScheduler.schedule(() -> {
                if (completed.compareAndSet(false, true)) {
                    sendReply(
                        requestId,
                        false,
                        rawOutPath,
                        null,
                        "Timed out after " + timeoutMs + "ms waiting for RuneLite DrawManager frame"
                    );
                }
            }, timeoutMs, TimeUnit.MILLISECONDS);
        } catch (RejectedExecutionException e) {
            sendReply(requestId, false, rawOutPath, null, "Screenshot scheduler unavailable");
            return;
        }

        try {
            frameRequester.accept(image -> {
                if (!completed.compareAndSet(false, true)) {
                    return;
                }
                timeoutFuture.cancel(false);

                // Keep render-thread work strictly bounded to an in-memory RGB copy; never block on pipe I/O here.
                BufferedImage rgbCopy = null;
                String copyErr = null;
                try {
                    rgbCopy = copyToRgbOnRenderThread(image);
                } catch (Throwable t) {
                    copyErr = "Failed copying RuneLite frame: " + t.getMessage();
                }

                final BufferedImage finalCopy = rgbCopy;
                final String finalCopyErr = copyErr;
                try {
                    encodeExecutor.execute(() -> {
                        if (finalCopyErr != null) {
                            sendReply(requestId, false, rawOutPath, null, finalCopyErr);
                            return;
                        }
                        try {
                            // Re-validate immediately before temp-file creation & atomic rename to close TOCTOU window.
                            Path validatedTarget = validateOutPath(rawOutPath, capturesRoot);
                            String sha256 = encodeAndWriteAtomic0600(finalCopy, validatedTarget);
                            sendReply(requestId, true, rawOutPath, sha256, null);
                        } catch (Throwable t) {
                            sendReply(requestId, false, rawOutPath, null, "Failed writing screenshot PNG: " + t.getMessage());
                        }
                    });
                } catch (RejectedExecutionException ignored) {
                    log.debug("Screenshot encoder shut down before encoding request {}", requestId);
                }
            });
        } catch (Throwable t) {
            if (completed.compareAndSet(false, true)) {
                timeoutFuture.cancel(false);
                sendReply(requestId, false, rawOutPath, null, "DrawManager request failed: " + t.getMessage());
            }
        }
    }

    /**
     * Validates that {@code rawOutPath} is an absolute {@code .png} path strictly inside
     * {@code capturesRoot}, rejecting {@code ..}, out-of-root paths, and symlink parents/targets.
     */
    public static Path validateOutPath(String rawOutPath, Path capturesRoot) throws IOException {
        if (rawOutPath == null || rawOutPath.trim().isEmpty()) {
            throw new IllegalArgumentException("out_path is required");
        }
        for (int i = 0; i < rawOutPath.length(); i++) {
            char c = rawOutPath.charAt(i);
            if (c < 0x20 || c == 0x7f) {
                throw new IllegalArgumentException("out_path must not contain control characters");
            }
        }
        Path rawPath = Paths.get(rawOutPath);
        if (!rawPath.isAbsolute()) {
            throw new IllegalArgumentException("out_path must be absolute: " + rawOutPath);
        }
        for (Path segment : rawPath) {
            if ("..".equals(segment.toString())) {
                throw new IllegalArgumentException("out_path must not contain '..' traversal: " + rawOutPath);
            }
        }
        Path fileName = rawPath.getFileName();
        if (fileName == null || !fileName.toString().toLowerCase().endsWith(".png")) {
            throw new IllegalArgumentException("out_path must end with .png: " + rawOutPath);
        }
        if (capturesRoot == null
            || Files.isSymbolicLink(capturesRoot)
            || !Files.isDirectory(capturesRoot, LinkOption.NOFOLLOW_LINKS)) {
            throw new IOException("captures root must be a regular non-symlink directory: " + capturesRoot);
        }
        Path realRoot = capturesRoot.toRealPath();

        Path parent = rawPath.getParent();
        if (parent == null
            || !Files.exists(parent, LinkOption.NOFOLLOW_LINKS)
            || Files.isSymbolicLink(parent)
            || !Files.isDirectory(parent, LinkOption.NOFOLLOW_LINKS)) {
            throw new IOException("out_path parent must be an existing non-symlink directory: " + rawOutPath);
        }

        Path realParent = parent.toRealPath();
        if (!realParent.startsWith(realRoot)) {
            throw new IllegalArgumentException("out_path escapes captures root '" + realRoot + "': " + rawOutPath);
        }

        // Reject any symlink directory between capturesRoot and parent (including intra-root symlinks).
        Path cursor = parent;
        while (cursor != null) {
            if (Files.isSymbolicLink(cursor)) {
                throw new IOException("out_path traverses symlink directory: " + cursor);
            }
            if (cursor.equals(capturesRoot) || cursor.toRealPath().equals(realRoot)) {
                break;
            }
            cursor = cursor.getParent();
        }

        if (Files.isSymbolicLink(rawPath)) {
            throw new IOException("out_path target must not be a symlink: " + rawOutPath);
        }
        Path target = realParent.resolve(fileName);
        if (Files.isSymbolicLink(target)) {
            throw new IOException("out_path target must not be a symlink: " + target);
        }
        if (Files.exists(target, LinkOption.NOFOLLOW_LINKS)
            && !Files.isRegularFile(target, LinkOption.NOFOLLOW_LINKS)) {
            throw new IOException("out_path target must be a regular file: " + target);
        }
        return target;
    }

    static BufferedImage copyToRgbOnRenderThread(Image image) {
        if (image == null) {
            throw new IllegalArgumentException("DrawManager delivered null frame");
        }
        int width = image.getWidth(null);
        int height = image.getHeight(null);
        if (width <= 0 || height <= 0) {
            throw new IllegalArgumentException("Invalid frame dimensions: " + width + "x" + height);
        }
        BufferedImage copy = new BufferedImage(width, height, BufferedImage.TYPE_INT_RGB);
        Graphics2D g2 = copy.createGraphics();
        try {
            g2.drawImage(image, 0, 0, null);
        } finally {
            g2.dispose();
        }
        return copy;
    }

    static String encodeAndWriteAtomic0600(BufferedImage image, Path target) throws IOException {
        ByteArrayOutputStream baos = new ByteArrayOutputStream(64 * 1024);
        if (!ImageIO.write(image, "png", baos)) {
            throw new IOException("No PNG ImageIO writer available");
        }
        byte[] pngBytes = baos.toByteArray();
        String sha256 = sha256Hex(pngBytes);

        // Temp file is created 0600; ATOMIC_MOVE preserves inode permissions without post-move symlink chmod.
        Path tmp = Files.createTempFile(target.getParent(), ".owo-osrs-cap-", ".tmp", OWNER_RW_ATTR);
        try {
            Files.write(tmp, pngBytes);
            Files.setPosixFilePermissions(tmp, OWNER_RW_ONLY);
            if (Files.isSymbolicLink(target)) {
                throw new IOException("Refusing to replace symlink target: " + target);
            }
            Files.move(tmp, target, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
            return sha256;
        } catch (IOException | RuntimeException e) {
            try {
                Files.deleteIfExists(tmp);
            } catch (IOException cleanupErr) {
                log.debug("Failed deleting temp screenshot {}: {}", tmp, cleanupErr.toString());
            }
            throw e;
        }
    }

    static String sha256Hex(byte[] bytes) throws IOException {
        try {
            byte[] digest = MessageDigest.getInstance("SHA-256").digest(bytes);
            char[] hex = new char[digest.length * 2];
            for (int i = 0; i < digest.length; i++) {
                int v = digest[i] & 0xFF;
                hex[i * 2] = HEX[v >>> 4];
                hex[i * 2 + 1] = HEX[v & 0x0F];
            }
            return new String(hex);
        } catch (NoSuchAlgorithmException e) {
            throw new IOException("SHA-256 algorithm unavailable", e);
        }
    }

    private void sendReply(String requestId, boolean ok, String outPath, String sha256, String error) {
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
        replySender.accept(args);
    }

    public void shutdown() {
        closed.set(true);
        encodeExecutor.shutdownNow();
    }
}
