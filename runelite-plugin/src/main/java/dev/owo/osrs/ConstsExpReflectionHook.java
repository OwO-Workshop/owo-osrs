package dev.owo.osrs;

import java.lang.reflect.Method;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Supplier;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Optional, zero-compile-dependency reflective hook for {@code com.constsexp.ConstsExpPlugin}.
 * Wraps every lookup and call in {@code try/catch (Throwable)} with a one-shot warn log so stock
 * RuneLite without {@code ConstsExpPlugin} runs cleanly with zero errors.
 */
public final class ConstsExpReflectionHook {
    public static final String TARGET_CLASS_NAME = "com.constsexp.ConstsExpPlugin";

    private static final Logger log = LoggerFactory.getLogger(ConstsExpReflectionHook.class);

    private final Supplier<Iterable<?>> pluginSupplier;
    private final String targetClassName;
    private final AtomicBoolean warnLogged = new AtomicBoolean(false);
    private final Object chimeLock = new Object();

    // shortcut: cached plugin instance is not invalidated on hot-reload; restart bridge plugin if ConstsExpPlugin reloads.
    private volatile Object cachedInstance;
    private volatile Method isAnyAlertFiringMethod;
    private volatile Method getActiveAlertLabelMethod;
    private volatile Method setExternalSoundMutedMethod;
    private volatile Method isExternalSoundMutedMethod;
    private boolean mutedByBridge = false;

    public ConstsExpReflectionHook(Supplier<Iterable<?>> pluginSupplier) {
        this(pluginSupplier, TARGET_CLASS_NAME);
    }

    ConstsExpReflectionHook(Supplier<Iterable<?>> pluginSupplier, String targetClassName) {
        this.pluginSupplier = pluginSupplier;
        this.targetClassName = targetClassName;
    }

    public boolean isAvailable() {
        return resolveInstance() != null;
    }

    public boolean isAnyAlertFiring() {
        return Boolean.TRUE.equals(invoke(isAnyAlertFiringMethod, "isAnyAlertFiring"));
    }

    public String getActiveAlertLabel() {
        Object res = invoke(getActiveAlertLabelMethod, "getActiveAlertLabel");
        return res instanceof String ? (String) res : null;
    }

    public boolean isExternalSoundMuted() {
        return Boolean.TRUE.equals(invoke(isExternalSoundMutedMethod, "isExternalSoundMuted"));
    }

    public boolean setExternalSoundMuted(boolean muted) {
        Object instance = resolveInstance();
        Method method = setExternalSoundMutedMethod;
        if (instance == null || method == null) {
            return false;
        }
        try {
            method.invoke(instance, muted);
            return true;
        } catch (Throwable t) {
            logWarnOnce("ConstsExpPlugin.setExternalSoundMuted(" + muted + ") failed", t);
            return false;
        }
    }

    /** Mutes ConstsExp chimes while connected to OwO (only if not already muted by the user). */
    public void muteChimesForBridge() {
        synchronized (chimeLock) {
            if (resolveInstance() == null || mutedByBridge) {
                return;
            }
            if (!isExternalSoundMuted() && setExternalSoundMuted(true)) {
                mutedByBridge = true;
            }
        }
    }

    /** Restores ConstsExp chimes if they were muted by this bridge. */
    public void restoreChimes() {
        synchronized (chimeLock) {
            if (!mutedByBridge) {
                return;
            }
            mutedByBridge = false;
            setExternalSoundMuted(false);
        }
    }

    public boolean isMutedByBridge() {
        synchronized (chimeLock) {
            return mutedByBridge;
        }
    }

    public boolean wasWarnLogged() {
        return warnLogged.get();
    }

    private Object invoke(Method method, String name) {
        Object instance = resolveInstance();
        if (instance == null || method == null) {
            return null;
        }
        try {
            return method.invoke(instance);
        } catch (Throwable t) {
            logWarnOnce("ConstsExpPlugin." + name + "() failed", t);
            return null;
        }
    }

    private Object resolveInstance() {
        Object existing = cachedInstance;
        if (existing != null) {
            return existing;
        }
        try {
            Iterable<?> plugins = pluginSupplier != null ? pluginSupplier.get() : null;
            if (plugins == null) {
                return null;
            }
            for (Object plugin : plugins) {
                if (plugin != null && targetClassName.equals(plugin.getClass().getName())) {
                    Class<?> cls = plugin.getClass();
                    isAnyAlertFiringMethod = findMethod(cls, "isAnyAlertFiring");
                    getActiveAlertLabelMethod = findMethod(cls, "getActiveAlertLabel");
                    setExternalSoundMutedMethod = findMethod(cls, "setExternalSoundMuted", boolean.class);
                    isExternalSoundMutedMethod = findMethod(cls, "isExternalSoundMuted");
                    cachedInstance = plugin;
                    return plugin;
                }
            }
            return null;
        } catch (Throwable t) {
            logWarnOnce("Failed inspecting RuneLite plugins for " + targetClassName, t);
            return null;
        }
    }

    private Method findMethod(Class<?> cls, String name, Class<?>... params) {
        try {
            Method m = cls.getMethod(name, params);
            m.setAccessible(true);
            return m;
        } catch (Throwable t) {
            logWarnOnce("Optional ConstsExpPlugin method '" + name + "' not found", t);
            return null;
        }
    }

    private void logWarnOnce(String message, Throwable cause) {
        if (warnLogged.compareAndSet(false, true)) {
            log.warn("{}: {}", message, cause.toString());
        }
    }
}
