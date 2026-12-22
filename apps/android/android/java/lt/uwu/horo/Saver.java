package lt.uwu.horo;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.provider.DocumentsContract;
import android.provider.OpenableColumns;
import android.util.Log;

import java.io.File;
import java.io.IOException;
import java.io.OutputStream;
import java.nio.file.Files;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Saves a copy of a file wherever the user says, in Android's own dialog.
 * What they pick is a document, perhaps in another app, not a path. Rust asks
 * from crates/horo-rtc/src/android.rs; GpuiInputActivity passes on the answer.
 */
public final class Saver {
    private Saver() {}

    /** The files whose dialogs are open, by request. */
    private static final Map<Integer, File> waiting = new ConcurrentHashMap<>();

    /**
     * Ask where to save the file at `path`, offering `name`. `type` is what it
     * looks like inside, for a name that doesn't say: the dialog adds the
     * extension. nativeSaved hears how it went.
     */
    public static void ask(String path, String name, String type, int request) {
        Activity asking = Phone.shown();
        if (asking == null) {
            nativeSaved(request, false, "horo isn't open");
            return;
        }
        String named = SharedFiles.type(name);
        Intent create = new Intent(Intent.ACTION_CREATE_DOCUMENT);
        create.addCategory(Intent.CATEGORY_OPENABLE);
        create.setType(named.equals(SharedFiles.UNKNOWN) ? type : named);
        create.putExtra(Intent.EXTRA_TITLE, name);
        waiting.put(request, new File(path));
        asking.runOnUiThread(() -> {
            try {
                asking.startActivityForResult(create, request);
            } catch (RuntimeException error) {
                Log.w("horo", "no dialog to save with: " + error.getClass().getSimpleName());
                waiting.remove(request);
                nativeSaved(request, false, "this phone has no app to save files with");
            }
        });
    }

    /** The dialog closed. */
    public static void answered(Context context, int request, int result, Intent data) {
        File file = waiting.remove(request);
        Uri chosen = result == Activity.RESULT_OK && data != null ? data.getData() : null;
        if (chosen == null) {
            if (file != null) nativeSaved(request, false, null);
            return;
        }
        // Where they picked may be slow, or somewhere online.
        new Thread(() -> {
            if (file == null) {
                // Android closed horo under the dialog, and what was to be
                // saved went with it.
                discard(context, chosen, false);
                return;
            }
            String why = copy(context, file, chosen);
            nativeSaved(request, why == null, why);
        }, "horo save").start();
    }

    /** Null once it's there, or else why it isn't, worded for the user. */
    private static String copy(Context context, File file, Uri to) {
        boolean begun = false;
        // "t": they may have picked a file that's there already, and longer.
        try (OutputStream out = context.getContentResolver().openOutputStream(to, "wt")) {
            if (out == null) throw new IOException("nothing to write to");
            begun = true;
            Files.copy(file.toPath(), out);
            return null;
        } catch (IOException | RuntimeException error) {
            Log.w("horo", "saving a file: " + error);
            discard(context, to, begun);
            return full(error) ? "there's no room for it" : "it couldn't be written there";
        }
    }

    private static boolean full(Exception error) {
        return String.valueOf(error.getMessage()).contains("ENOSPC");
    }

    /**
     * Take away the document the dialog made, which would look saved. One
     * nothing was written to goes only if it's empty: it may be a file of the
     * user's own that they meant to replace.
     */
    private static void discard(Context context, Uri document, boolean begun) {
        try {
            if (begun || empty(context, document)) DocumentsContract.deleteDocument(context.getContentResolver(), document);
        } catch (IOException | RuntimeException error) {
            Log.w("horo", "leaving an unfinished file behind: " + error);
        }
    }

    private static boolean empty(Context context, Uri document) {
        try (Cursor found = context.getContentResolver().query(document, new String[] {OpenableColumns.SIZE}, null, null, null)) {
            return found != null && found.moveToFirst() && !found.isNull(0) && found.getLong(0) == 0;
        }
    }

    /** `why` is null when it was saved, and when the user thought better of it. */
    private static native void nativeSaved(int request, boolean saved, String why);
}
