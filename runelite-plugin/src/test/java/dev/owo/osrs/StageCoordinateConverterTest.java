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
        String sys = "top_left_logical";

        assertEquals(
            new Rectangle(120, 80, 900, 600),
            StageCoordinateConverter.toAwtBounds(120, 80, 900, 600, sys, PRIMARY_HEIGHT)
        );
        assertEquals(
            new Rectangle(2020, 100, 800, 600),
            StageCoordinateConverter.toAwtBounds(2020, 100, 800, 600, sys, PRIMARY_HEIGHT)
        );
        assertEquals(
            new Rectangle(200, -900, 800, 600),
            StageCoordinateConverter.toAwtBounds(200, -900, 800, 600, sys, PRIMARY_HEIGHT)
        );
        assertEquals(
            new Rectangle(200, 1200, 800, 600),
            StageCoordinateConverter.toAwtBounds(200, 1200, 800, 600, sys, PRIMARY_HEIGHT)
        );
    }

    @Test
    void cocoaBottomLeftConvertsMultiMonitorLayoutsAccurately() {
        String sys = "cocoa_bottom_left";

        // Primary display: awtY = 1080 - (200 + 600) = 280
        assertEquals(
            new Rectangle(100, 280, 800, 600),
            StageCoordinateConverter.toAwtBounds(100, 200, 800, 600, sys, PRIMARY_HEIGHT)
        );
        // Secondary right: x >= primaryWidth, awtY = 1080 - (150 + 700) = 230
        assertEquals(
            new Rectangle(2020, 230, 900, 700),
            StageCoordinateConverter.toAwtBounds(2020, 150, 900, 700, sys, PRIMARY_HEIGHT)
        );
        // Secondary above primary: cocoaY=1200, h=600 -> awtY = 1080 - 1800 = -720 (negative!)
        Rectangle above = StageCoordinateConverter.toAwtBounds(100, 1200, 800, 600, sys, PRIMARY_HEIGHT);
        assertEquals(new Rectangle(100, -720, 800, 600), above);
        assertTrue(above.y < 0, "secondary display above primary must yield negative awtY");
        // Secondary below primary: cocoaY=-700, h=600 -> awtY = 1080 - (-100) = 1180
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
        assertTrue(snake.dockEnabled);
        assertTrue(snake.selected);
        assertEquals(50, snake.x);
        assertEquals(100, snake.y);
        assertEquals(1200, snake.width);
        assertEquals(800, snake.height);
        assertTrue(StageCoordinateConverter.isCocoaBottomLeft(snake.coordinateSystem));
        assertEquals(Integer.valueOf(1440), snake.primaryDisplayHeight);

        StageSnapshot camel = StageSnapshot.fromJson(new JsonParser().parse(
            "{\"dockEnabled\":true,\"modalOverlayOpen\":true,\"activeTab\":\"osrs\","
                + "\"x\":10,\"y\":20,\"width\":765,\"height\":503}"
        ).getAsJsonObject());
        assertTrue(camel.modalOverlayOpen);
        assertTrue(camel.selected);
        assertEquals(765, camel.width);
        assertEquals(503, camel.height);
    }
}
