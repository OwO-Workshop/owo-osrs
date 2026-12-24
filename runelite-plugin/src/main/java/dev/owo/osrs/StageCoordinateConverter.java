package dev.owo.osrs;

import java.awt.GraphicsEnvironment;
import java.awt.Rectangle;

/**
 * Converts stage logical coordinates between {@code "top_left_logical"} (AWT native) and
 * {@code "cocoa_bottom_left"} (AppKit screen coordinates) across multi-monitor layouts.
 */
public final class StageCoordinateConverter {
    private static final int DEFAULT_PRIMARY_HEIGHT = 1080;

    public enum CoordinateSystem {
        TOP_LEFT_LOGICAL,
        COCOA_BOTTOM_LEFT;

        public static CoordinateSystem parse(String raw) {
            if (raw != null && "cocoa_bottom_left".equalsIgnoreCase(raw.trim())) {
                return COCOA_BOTTOM_LEFT;
            }
            return TOP_LEFT_LOGICAL;
        }
    }

    private StageCoordinateConverter() {
    }

    public static Rectangle toAwtBounds(
        int x,
        int y,
        int width,
        int height,
        CoordinateSystem system,
        int primaryDisplayHeight
    ) {
        if (system == CoordinateSystem.COCOA_BOTTOM_LEFT) {
            int awtY = primaryDisplayHeight - (y + height);
            return new Rectangle(x, awtY, width, height);
        }
        return new Rectangle(x, y, width, height);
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
        } catch (Throwable ignored) {
            return DEFAULT_PRIMARY_HEIGHT;
        }
    }
}
