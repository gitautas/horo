package lt.uwu.horo;

import android.app.Activity;
import android.content.Context;
import android.content.pm.PackageManager;
import android.view.WindowManager;

import java.lang.ref.WeakReference;

/**
 * What horo asks of the phone itself: permissions, and keeping the screen on
 * during a call. Rust calls in from crates/horo-rtc/src/android.rs;
 * GpuiInputActivity says when it opens, comes back and is answered.
 */
public final class Phone {
    private Phone() {}

    private static volatile WeakReference<Activity> activity = new WeakReference<>(null);
    private static volatile boolean screenOn;

    public static void opened(Activity opened) {
        activity = new WeakReference<>(opened);
        if (screenOn) keepScreenOn(true);
    }

    /** horo's window; null while there is none. */
    static Activity shown() {
        return activity.get();
    }

    /** Back on screen: Android takes the camera away from an app that isn't. */
    public static void resumed() {
        Camera.revive();
    }

    public static boolean allowed(Context context, String permission) {
        return context.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED;
    }

    /** Have Android ask the user; nativeAnswered hears what they said. */
    public static void ask(String permission, int request) {
        Activity asking = activity.get();
        if (asking == null) {
            nativeAnswered(request, false);
            return;
        }
        asking.runOnUiThread(() -> asking.requestPermissions(new String[] {permission}, request));
    }

    public static void answered(int request, int[] results) {
        nativeAnswered(request, results.length > 0 && results[0] == PackageManager.PERMISSION_GRANTED);
    }

    public static void keepScreenOn(boolean on) {
        screenOn = on;
        Activity shown = activity.get();
        if (shown == null) return;
        shown.runOnUiThread(() -> {
            if (screenOn) shown.getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
            else shown.getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        });
    }

    /** How far the screen is turned from its usual way up, in degrees. */
    @SuppressWarnings("deprecation") // What replaces it needs Android 11.
    static int turned() {
        Activity shown = activity.get();
        return shown == null ? 0 : shown.getWindowManager().getDefaultDisplay().getRotation() * 90;
    }

    private static native void nativeAnswered(int request, boolean allowed);
}
