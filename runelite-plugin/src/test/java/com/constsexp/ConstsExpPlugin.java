package com.constsexp;

/**
 * Test double with the exact runtime class name {@code com.constsexp.ConstsExpPlugin}
 * to exercise zero-compile-dependency reflective integration in {@code ConstsExpReflectionHook}.
 */
public final class ConstsExpPlugin {
    public boolean alertFiring = false;
    public String activeLabel = null;
    public boolean soundMuted = false;

    public boolean isAnyAlertFiring() {
        return alertFiring;
    }

    public String getActiveAlertLabel() {
        return activeLabel;
    }

    public void setExternalSoundMuted(boolean muted) {
        this.soundMuted = muted;
    }

    public boolean isExternalSoundMuted() {
        return soundMuted;
    }
}
