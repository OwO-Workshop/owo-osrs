package dev.owo.osrs;

import com.google.gson.JsonElement;
import com.google.gson.JsonObject;

/**
 * Immutable parsed snapshot of a {@code mux.stage} {@code StateTable} payload.
 * Accepts both snake_case and camelCase keys and both flat or nested bounds objects.
 */
public final class StageSnapshot {
    private final boolean dockEnabled;
    private final boolean nativeFullscreen;
    private final boolean muxFrontmost;
    private final boolean muxVisible;
    private final boolean modalOverlayOpen;
    private final boolean selected;
    private final int x;
    private final int y;
    private final int width;
    private final int height;
    private final StageCoordinateConverter.CoordinateSystem coordinateSystem;
    private final Integer primaryDisplayHeight;

    public StageSnapshot(
        boolean dockEnabled,
        boolean nativeFullscreen,
        boolean muxFrontmost,
        boolean muxVisible,
        boolean modalOverlayOpen,
        boolean selected,
        int x,
        int y,
        int width,
        int height,
        StageCoordinateConverter.CoordinateSystem coordinateSystem,
        Integer primaryDisplayHeight
    ) {
        this.dockEnabled = dockEnabled;
        this.nativeFullscreen = nativeFullscreen;
        this.muxFrontmost = muxFrontmost;
        this.muxVisible = muxVisible;
        this.modalOverlayOpen = modalOverlayOpen;
        this.selected = selected;
        this.x = x;
        this.y = y;
        this.width = width;
        this.height = height;
        this.coordinateSystem = coordinateSystem != null
            ? coordinateSystem
            : StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL;
        this.primaryDisplayHeight = primaryDisplayHeight;
    }

    public static StageSnapshot fromJson(JsonObject payload) {
        if (payload == null) {
            return new StageSnapshot(
                false, false, false, false, false, false,
                0, 0, 0, 0,
                StageCoordinateConverter.CoordinateSystem.TOP_LEFT_LOGICAL,
                null
            );
        }
        boolean dockEnabled = getBoolean(payload, "dock_enabled", "dockEnabled", true);
        boolean nativeFullscreen = getBoolean(payload, "native_fullscreen", "nativeFullscreen", false);
        boolean muxFrontmost = getBoolean(payload, "mux_frontmost", "muxFrontmost", true);
        boolean muxVisible = getBoolean(payload, "mux_visible", "muxVisible", true);
        boolean modalOverlayOpen = getBoolean(payload, "modal_overlay_open", "modalOverlayOpen", false);

        Boolean explicitSelected = getOptionalBoolean(payload, "selected", "osrs_selected");
        boolean selected;
        if (explicitSelected != null) {
            selected = explicitSelected;
        } else {
            String active = getString(payload, "selected_service", "selectedService",
                getString(payload, "active_tab", "activeTab", null));
            selected = "osrs".equalsIgnoreCase(active);
        }

        JsonObject rect = getNestedObject(payload, "bounds", "stage_rect", "stageRect", "rect");
        JsonObject geom = rect != null ? rect : payload;

        int x = getInt(geom, "x", null, 0);
        int y = getInt(geom, "y", null, 0);
        int width = getInt(geom, "width", "w", 0);
        int height = getInt(geom, "height", "h", 0);

        String coordRaw = getString(payload, "coordinate_system", "coordinateSystem", null);
        if (coordRaw == null && rect != null) {
            coordRaw = getString(rect, "coordinate_system", "coordinateSystem", null);
        }
        StageCoordinateConverter.CoordinateSystem coordSystem =
            StageCoordinateConverter.CoordinateSystem.parse(coordRaw);

        Integer primaryHeight = getOptionalInt(payload, "primary_display_height", "primaryDisplayHeight");

        return new StageSnapshot(
            dockEnabled,
            nativeFullscreen,
            muxFrontmost,
            muxVisible,
            modalOverlayOpen,
            selected,
            x,
            y,
            width,
            height,
            coordSystem,
            primaryHeight
        );
    }

    public boolean isDockEnabled() {
        return dockEnabled;
    }

    public boolean isNativeFullscreen() {
        return nativeFullscreen;
    }

    public boolean isMuxFrontmost() {
        return muxFrontmost;
    }

    public boolean isMuxVisible() {
        return muxVisible;
    }

    public boolean isModalOverlayOpen() {
        return modalOverlayOpen;
    }

    public boolean isSelected() {
        return selected;
    }

    public int getX() {
        return x;
    }

    public int getY() {
        return y;
    }

    public int getWidth() {
        return width;
    }

    public int getHeight() {
        return height;
    }

    public StageCoordinateConverter.CoordinateSystem getCoordinateSystem() {
        return coordinateSystem;
    }

    public Integer getPrimaryDisplayHeight() {
        return primaryDisplayHeight;
    }

    private static JsonObject getNestedObject(JsonObject obj, String... keys) {
        for (String key : keys) {
            JsonElement el = obj.get(key);
            if (el != null && el.isJsonObject()) {
                return el.getAsJsonObject();
            }
        }
        return null;
    }

    private static Boolean getOptionalBoolean(JsonObject obj, String primary, String secondary) {
        JsonElement el = obj.get(primary);
        if ((el == null || el.isJsonNull()) && secondary != null) {
            el = obj.get(secondary);
        }
        if (el != null && el.isJsonPrimitive() && el.getAsJsonPrimitive().isBoolean()) {
            return el.getAsBoolean();
        }
        return null;
    }

    private static boolean getBoolean(JsonObject obj, String primary, String secondary, boolean fallback) {
        Boolean val = getOptionalBoolean(obj, primary, secondary);
        return val != null ? val : fallback;
    }

    private static Integer getOptionalInt(JsonObject obj, String primary, String secondary) {
        JsonElement el = obj.get(primary);
        if ((el == null || el.isJsonNull()) && secondary != null) {
            el = obj.get(secondary);
        }
        if (el != null && el.isJsonPrimitive() && el.getAsJsonPrimitive().isNumber()) {
            return (int) Math.round(el.getAsDouble());
        }
        return null;
    }

    private static int getInt(JsonObject obj, String primary, String secondary, int fallback) {
        Integer val = getOptionalInt(obj, primary, secondary);
        return val != null ? val : fallback;
    }

    private static String getString(JsonObject obj, String primary, String secondary, String fallback) {
        JsonElement el = obj.get(primary);
        if ((el == null || el.isJsonNull()) && secondary != null) {
            el = obj.get(secondary);
        }
        if (el != null && el.isJsonPrimitive() && el.getAsJsonPrimitive().isString()) {
            return el.getAsString();
        }
        return fallback;
    }
}
