package dev.owo.osrs;

import java.awt.Component;
import java.awt.Rectangle;
import java.awt.Window;
import java.awt.event.WindowEvent;
import java.lang.reflect.Field;
import javax.swing.JFrame;
import javax.swing.SwingUtilities;
import net.runelite.client.ui.ContainableFrame;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Narrow window seam for RuneLite's main {@link JFrame}/{@link ContainableFrame}.
 * Intentionally omits {@code dispose()}, {@code setUndecorated()}, and {@code setVisible(false)}
 * so runtime docking can never destroy or hide the game window.
 */
public interface FrameAdapter {
    Rectangle getBounds();

    void setBounds(Rectangle bounds);

    boolean isAlwaysOnTop();

    void setAlwaysOnTop(boolean alwaysOnTop);

    int getExtendedState();

    void setExtendedState(int state);

    void toFront();

    void toBack();

    ContainableFrame.Mode getContainedInScreen();

    void setContainedInScreen(ContainableFrame.Mode mode);

    void dispatchWindowClosing();

    /** Production Swing/AWT adapter backed by RuneLite's {@link JFrame}. */
    final class AwtFrameAdapter implements FrameAdapter {
        private static final Logger log = LoggerFactory.getLogger(AwtFrameAdapter.class);
        private final JFrame frame;
        private ContainableFrame.Mode lastWrittenMode;

        public AwtFrameAdapter(JFrame frame) {
            this.frame = frame;
            this.lastWrittenMode = readLiveMode(frame);
        }

        public static JFrame locateJFrame(Component canvas) {
            if (canvas != null) {
                Window ancestor = SwingUtilities.getWindowAncestor(canvas);
                if (ancestor instanceof JFrame) {
                    return (JFrame) ancestor;
                }
            }
            JFrame fallback = null;
            for (Window window : Window.getWindows()) {
                if (window instanceof ContainableFrame) {
                    if (window.isDisplayable()) {
                        return (JFrame) window;
                    }
                    fallback = (JFrame) window;
                } else if (fallback == null && window instanceof JFrame && window.isDisplayable()) {
                    fallback = (JFrame) window;
                }
            }
            return fallback;
        }

        public JFrame getFrame() {
            return frame;
        }

        @Override
        public Rectangle getBounds() {
            return frame.getBounds();
        }

        @Override
        public void setBounds(Rectangle bounds) {
            frame.setBounds(bounds);
        }

        @Override
        public boolean isAlwaysOnTop() {
            return frame.isAlwaysOnTop();
        }

        @Override
        public void setAlwaysOnTop(boolean alwaysOnTop) {
            frame.setAlwaysOnTop(alwaysOnTop);
        }

        @Override
        public int getExtendedState() {
            return frame.getExtendedState();
        }

        @Override
        public void setExtendedState(int state) {
            frame.setExtendedState(state);
        }

        @Override
        public void toFront() {
            frame.toFront();
        }

        @Override
        public void toBack() {
            frame.toBack();
        }

        @Override
        public ContainableFrame.Mode getContainedInScreen() {
            ContainableFrame.Mode live = readLiveMode(frame);
            return live != null ? live : lastWrittenMode;
        }

        @Override
        public void setContainedInScreen(ContainableFrame.Mode mode) {
            if (mode == null) {
                return;
            }
            if (frame instanceof ContainableFrame) {
                ((ContainableFrame) frame).setContainedInScreen(mode);
            }
            lastWrittenMode = mode;
        }

        @Override
        public void dispatchWindowClosing() {
            frame.dispatchEvent(new WindowEvent(frame, WindowEvent.WINDOW_CLOSING));
        }

        private static ContainableFrame.Mode readLiveMode(JFrame frame) {
            if (frame instanceof ContainableFrame) {
                try {
                    Field field = ContainableFrame.class.getDeclaredField("containedInScreen");
                    field.setAccessible(true);
                    Object value = field.get(frame);
                    if (value instanceof ContainableFrame.Mode) {
                        return (ContainableFrame.Mode) value;
                    }
                } catch (Throwable t) {
                    log.debug("Could not reflect ContainableFrame.containedInScreen: {}", t.toString());
                }
            }
            return ContainableFrame.Mode.RESIZING;
        }
    }
}
