package lt.uwu.horo;

import android.annotation.TargetApi;
import android.app.Activity;
import android.os.Build;
import android.window.BackEvent;
import android.window.OnBackAnimationCallback;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;

import java.lang.ref.WeakReference;

/**
 * Android's Back, by its button or by a swipe from either side of the screen.
 * horo hears every step (crates/horo-ui/src/back.rs) and always answers
 * itself: Android would close the activity where Back leads nowhere, unless
 * the home screen opened it, and gpui can't start twice in one process.
 */
public final class Back {
    private Back() {}

    /** The steps, as Rust knows them. */
    private static final int STARTED = 0, PROGRESSED = 1, COMMITTED = 2, CANCELLED = 3;

    private static WeakReference<Activity> activity = new WeakReference<>(null);

    public static void opened(Activity opened) {
        activity = new WeakReference<>(opened);
        if (Build.VERSION.SDK_INT < 33) return;
        OnBackInvokedCallback listener = Build.VERSION.SDK_INT >= 34 ? new Swipe() : new Press();
        opened.getOnBackInvokedDispatcher().registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, listener);
    }

    public static void pressed() {
        if (!nativeStep(COMMITTED, 0, 0, false)) leave();
    }

    /** Nothing to go back to: put horo in the background, still running. */
    public static void leave() {
        Activity shown = activity.get();
        if (shown != null) shown.runOnUiThread(() -> shown.moveTaskToBack(true));
    }

    @TargetApi(33)
    private static final class Press implements OnBackInvokedCallback {
        @Override public void onBackInvoked() {
            pressed();
        }
    }

    /** Also hears the finger on its way. */
    @TargetApi(34)
    private static final class Swipe implements OnBackAnimationCallback {
        @Override public void onBackStarted(BackEvent event) {
            step(STARTED, event);
        }

        @Override public void onBackProgressed(BackEvent event) {
            step(PROGRESSED, event);
        }

        @Override public void onBackCancelled() {
            nativeStep(CANCELLED, 0, 0, false);
        }

        @Override public void onBackInvoked() {
            pressed();
        }

        private static void step(int phase, BackEvent event) {
            nativeStep(phase, event.getTouchX(), event.getTouchY(), event.getSwipeEdge() == BackEvent.EDGE_RIGHT);
        }
    }

    /** False when nobody is signed in to hear it. */
    private static native boolean nativeStep(int phase, float x, float y, boolean fromRight);
}
