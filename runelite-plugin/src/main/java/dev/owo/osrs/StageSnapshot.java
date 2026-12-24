package dev.owo.osrs;

import com.google.gson.JsonObject;

/**
 * Immutable parsed snapshot of a {@code mux.stage} {@code StateTable} payload.
 * Accepts both snake_case and camelCase keys and both flat or nested bounds objects.
 */
final class StageSnapshot {
    final boolean dockEnabled;
    final boolean nativeFullscreen;
    final boolean muxFrontmost;
    final boolean muxVisible;
    final boolean modalOverlayOpen;
    final boolean selected;
    final int x;
    final int y;
    final int width;
    final int height;
    final String coordinateSystem;
    final Integer primaryDisplayHeight;

    StageSnapshot(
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
        String coordinateSystem,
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
        this.coordinateSystem = coordinateSystem != null ? coordinateSystem : "top_left_logical";
        this.primaryDisplayHeight = primaryDisplayHeight;
    }

    static StageSnapshot fromJson(JsonObject payload) {
        if (payload == null) {
            return new StageSnapshot(
                false, false, false, false, false, false,
                0, 0, 0, 0, "top_left_logical", null
            );
        }
        boolean dockEnabled = boolOr(payload, "dock_enabled", "dockEnabled", true);
        boolean nativeFullscreen = boolOr(payload, "native_fullscreen", "nativeFullscreen", false);
        boolean muxFrontmost = boolOr(payload, "mux_frontmost", "muxFrontmost", true);
        boolean muxVisible = boolOr(payload, "mux_visible", "muxVisible", true);
        boolean modalOverlayOpen = boolOr(payload, "modal_overlay_open", "modalOverlayOpen", false);

        Boolean explicitSelected = OwoCtlFrameCodec.optBoolean(payload, "selected", "osrs_selected");
        boolean selected;
        if (explicitSelected != null) {
            selected = explicitSelected;
        } else {
            String active = OwoCtlFrameCodec.optString(payload, "selected_service", "selectedService");
            if (active == null) {
                active = OwoCtlFrameCodec.optString(payload, "active_tab", "activeTab");
            }
            selected = "osrs".equalsIgnoreCase(active);
        }

        JsonObject rect = OwoCtlFrameCodec.optObject(payload, "bounds", "stage_rect", "stageRect", "rect");
        JsonObject geom = rect != null ? rect : payload;

        int x = intOr(geom, "x", null, 0);
        int y = intOr(geom, "y", null, 0);
        int width = intOr(geom, "width", "w", 0);
        int height = intOr(geom, "height", "h", 0);

        String coord = OwoCtlFrameCodec.optString(payload, "coordinate_system", "coordinateSystem");
        if (coord == null && rect != null) {
            coord = OwoCtlFrameCodec.optString(rect, "coordinate_system", "coordinateSystem");
        }
        Integer primaryHeight = OwoCtlFrameCodec.optInt(payload, "primary_display_height", "primaryDisplayHeight");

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
            coord,
            primaryHeight
        );
    }

    private static boolean boolOr(JsonObject obj, String k1, String k2, boolean fallback) {
        Boolean v = OwoCtlFrameCodec.optBoolean(obj, k1, k2);
        return v != null ? v : fallback;
    }

    private static int intOr(JsonObject obj, String k1, String k2, int fallback) {
        Integer v = OwoCtlFrameCodec.optInt(obj, k1, k2);
        return v != null ? v : fallback;
    }
}
