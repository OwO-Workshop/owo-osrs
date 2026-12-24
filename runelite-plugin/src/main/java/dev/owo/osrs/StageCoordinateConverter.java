package dev.owo.osrs;

import java.awt.GraphicsEnvironment;
import java.awt.Rectangle;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Converts stage logical bounds between {@code "top_left_logical"} (AWT native) and
 * {@code "cocoa_bottom_left"} (AppKit screen coordinates) across multi-monitor layouts.
 */
public final class StageCoordinateConverter {
    private static final Logger log = LoggerFactory.getLogger(StageCoordinateConverter.class);
    // shortcut: 1080pt fallback when headless/AWT query fails and mux.stage omits primary_display_height, upgrade if headless config is needed.
    private static final int DEFAULT_PRIMARY_HEIGHT = 1080;

    private StageCoordinateConverter() {
    }

    public static boolean isCocoaBottomLeft(String coordinateSystem) {
        return coordinateSystem != null
            && "cocoa_bottom_left".equalsIgnoreCase(coordinateSystem.trim());
    }

    public static Rectangle toAwtBounds(
        int x,
        int y,
        int width,
        int height,
        String coordinateSystem,
        int primaryDisplayHeight
    ) {
        int awtY = isCocoaBottomLeft(coordinateSystem)
            ? primaryDisplayHeight - (y + height)
            : y;
        return new Rectangle(x, awtY, width, height);
    }

    public static int detectPrimaryDisplayHeight() {
        try {
            if (GraphicsEnvironment.isHeadless()) {
                return DEFAULT_PRIMARY_HEIGHT;
            }
            Rectangle bounds = GraphicsEnvironment.getLocalGraphicsEnvironment()
                .getDefaultScreenDevice()
                .getDefaultConfiguration()
                .getBounds();
            return bounds.height > 0 ? bounds.height : DEFAULT_PRIMARY_HEIGHT;
        } catch (Throwable t) {
            log.debug("Falling back to default primary display height {}: {}", DEFAULT_PRIMARY_HEIGHT, t.toString());
            return DEFAULT_PRIMARY_HEIGHT;
        }
    }
}
