package lt.uwu.horo;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.util.Log;
import android.widget.Toast;

import java.io.File;
import java.io.IOException;

/**
 * Hands links and files to the phone's other apps. Both answer null once
 * Android has taken it, or else why it can't be opened, worded for the user.
 */
public final class Opener {
    private Opener() {}

    /** Open a link in the browser, the mail app, or whichever app it's for. */
    public static String link(Context context, String url) {
        Intent view = new Intent(Intent.ACTION_VIEW, Uri.parse(url).normalizeScheme());
        // Links come from messages: only what other apps let a web page open.
        view.addCategory(Intent.CATEGORY_BROWSABLE);
        view.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        return start(context, view) ? null : "no app on this phone can open this link";
    }

    /** Open a file from the app's cache; the other app may only read it. */
    public static String file(Context context, String path) {
        Uri uri;
        try {
            uri = SharedFiles.uri(context, new File(path));
        } catch (IOException error) {
            Log.w("horo", "sharing a file: " + error);
            return "this file can't be opened in another app";
        }
        Intent view = new Intent(Intent.ACTION_VIEW);
        view.setDataAndType(uri, SharedFiles.type(path));
        view.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        return start(context, view) ? null : "no app on this phone can open this file";
    }

    /** Tell the user why something didn't open; nothing when it did. */
    public static void say(Activity activity, String why) {
        if (why == null) return;
        activity.runOnUiThread(() -> Toast.makeText(activity, why, Toast.LENGTH_LONG).show());
    }

    private static boolean start(Context context, Intent intent) {
        try {
            context.startActivity(intent);
            return true;
        } catch (RuntimeException error) {
            // Nothing handles it (ActivityNotFoundException), or what does
            // won't let us in (SecurityException).
            Log.w("horo", "nothing opened it: " + error.getClass().getSimpleName());
            return false;
        }
    }
}
