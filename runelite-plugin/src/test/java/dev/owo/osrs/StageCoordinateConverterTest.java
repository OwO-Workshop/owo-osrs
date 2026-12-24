package dev.owo.osrs;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.google.gson.JsonParser;
import java.awt.Rectangle;
import org.junit.jupiter.api.Test;

final class StageCoordinateConverterTest {
    private static final int PRIMARY_HEIGHT = 1080;

    @Test
    void topLeftLogicalIdentityAcrossAllMonitorPositions() {
        StageCoordinateConverter.CoordinateSystem sys =
            StageCoordinateConverter.CoordinateSystem.parse("top_left_logical");

        // Primary display
        assertEquals(
            new Rectangle(120, 80, 900, 600),
            StageCoordinateConverter.toAwtBounds(120, 80, 900, 600, sys, PRIMARY_HEIGHT)
        );
        // Secondary right
        assertEquals(
            new Rectangle(2020, 100, 800, 600),
            StageCoordinateConverter.toAwtBounds(2020, 100, 800, 600, sys, PRIMARY_HEIGHT)
        );
        // Secondary above primary (negative awtY)
        assertEquals(
            new Rectangle(200, -900, 800, 600),
            StageCoordinateConverter.toAwtBounds(200, -900, 800, 600, sys, PRIMARY_HEIGHT)
        );
        // Secondary below primary
        assertEquals(
            new Rectangle(200, 1200, 800, 600),
            StageCoordinateConverter.toAwtBounds(200, 1200, 800, 600, sys, PRIMARY_HEIGHT)
        );
    }

    @Test
    void cocoaBottomLeftConvertsMultiMonitorLayoutsAccurately() {
        StageCoordinateConverter.CoordinateSystem sys =
            StageCoordinateConverter.CoordinateSystem.parse("cocoa_bottom_left");

        // Primary display: awtY = 1080 - (200 + 600) = 280
        assertEquals(
            new Rectangle(100, 280, 800, 600),
            StageCoordinateConverter.toAwtBounds(100, 200, 800, 600, sys, PRIMARY_HEIGHT)
        );

        // Secondary monitor to the right: x >= primaryWidth, awtY = 1080 - (150 + 700) = 230
        assertEquals(
            new Rectangle(2020, 230, 900, 700),
            StageCoordinateConverter.toAwtBounds(2020, 150, 900, 700, sys, PRIMARY_HEIGHT)
        );

        // Secondary monitor above primary: cocoaY=1200, h=600 -> awtY = 1080 - 1800 = -720 (negative!)
        Rectangle above = StageCoordinateConverter.toAwtBounds(100, 1200, 800, 600, sys, PRIMARY_HEIGHT);
        assertEquals(new Rectangle(100, -720, 800, 600), above);
        assertTrue(above.y < 0, "secondary display above primary must yield negative awtY");

        // Secondary monitor below primary: cocoaY=-700, h=600 -> awtY = 1080 - (-100) = 1180
        Rectangle below = StageCoordinateConverter.toAwtBounds(100, -700, 800, 600, sys, PRIMARY_HEIGHT);
        assertEquals(new Rectangle(100, 1180, 800, 600), below);
    }

    @Test
    void stageSnapshotParsesSnakeCaseCamelCaseAndNestedBounds() {
        StageSnapshot snake = StageSnapshot.fromJson(new JsonParser().parse(
            "{\"dock_enabled\":true,\"native_fullscreen\":false,\"mux_frontmost\":true,"
                + "\"mux_visible\":true,\"modal_overlay_open\":false,\"selected\":true,"
                + "\"coordinate_system\":\"cocoa_bottom_left\",\"primary_display_height\":1440,"
                + "\"bounds\":{\"x\":50,\"y\":100,\"w\":1200,\"h\":800}}"
        ).getAsJsonObject());
        assertTrue(snake.isDockEnabled());
        assertTrue(snake.isSelected());
        assertEquals(50, snake.getX());
        assertEquals(100, snake.getY());
        assertEquals(1200, snake.getWidth());
        assertEquals(800, snake.getHeight());
        assertEquals(StageCoordinateConverter.CoordinateSystem.COCOA_BOTTOM_LEFT, snake.getCoordinateSystem());
        assertEquals(Integer.valueOf(1440), snake.getPrimaryDisplayHeight());

        StageSnapshot camel = StageSnapshot.fromJson(new JsonParser().parse(
            "{\"dockEnabled\":true,\"modalOverlayOpen\":true,\"activeTab\":\"osrs\","
                + "\"x\":10,\"y\":20,\"width\":765,\"height\":503}"
        ).getAsJsonObject());
        assertTrue(camel.isModalOverlayOpen());
        assertTrue(camel.isSelected());
        assertEquals(765, camel.getWidth());
        assertEquals(503, camel.getHeight());
    }
}
