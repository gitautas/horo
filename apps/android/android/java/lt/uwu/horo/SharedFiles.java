package lt.uwu.horo;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.Context;
import android.content.pm.ProviderInfo;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import android.webkit.MimeTypeMap;

import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.util.Locale;

/**
 * Lets another app read a file in horo's cache once Opener hands it over:
 * what AndroidX's FileProvider does, which horo builds without. It isn't
 * exported, so an app sees only the files it was given.
 */
public final class SharedFiles extends ContentProvider {
    /** The type of a file whose name doesn't say. */
    static final String UNKNOWN = "application/octet-stream";

    /** From the manifest: each package horo is built as has its own. */
    private static volatile String authority;

    @Override public void attachInfo(Context context, ProviderInfo info) {
        super.attachInfo(context, info);
        authority = info.authority;
    }

    @Override public boolean onCreate() {
        return true;
    }

    /** content://authority/path-inside-the-cache */
    static Uri uri(Context context, File file) throws IOException {
        String cache = context.getCacheDir().getCanonicalPath() + "/";
        String path = file.getCanonicalPath();
        if (!path.startsWith(cache)) throw new IOException("not in the cache");
        return new Uri.Builder().scheme("content").authority(authority).path(path.substring(cache.length())).build();
    }

    private File file(Uri uri) throws FileNotFoundException {
        try {
            File cache = getContext().getCacheDir().getCanonicalFile();
            File file = new File(cache, uri.getPath()).getCanonicalFile();
            if (file.getPath().startsWith(cache.getPath() + "/") && file.isFile()) return file;
        } catch (IOException error) {
            // Said below, as for any other file that isn't there.
        }
        throw new FileNotFoundException("no such file");
    }

    /** The MIME type its extension stands for. */
    static String type(String name) {
        String extension = name.substring(name.lastIndexOf('.') + 1).toLowerCase(Locale.ROOT);
        String type = MimeTypeMap.getSingleton().getMimeTypeFromExtension(extension);
        return type == null ? UNKNOWN : type;
    }

    @Override public String getType(Uri uri) {
        return type(uri.getPath());
    }

    @Override public ParcelFileDescriptor openFile(Uri uri, String mode) throws FileNotFoundException {
        if (!mode.equals("r")) throw new FileNotFoundException("read only");
        return ParcelFileDescriptor.open(file(uri), ParcelFileDescriptor.MODE_READ_ONLY);
    }

    /** Its name and size, the two things apps ask about a file. */
    @Override public Cursor query(Uri uri, String[] columns, String where, String[] args, String order) {
        File file;
        try {
            file = file(uri);
        } catch (FileNotFoundException error) {
            return null;
        }
        if (columns == null) columns = new String[] {OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE};
        MatrixCursor found = new MatrixCursor(columns, 1);
        MatrixCursor.RowBuilder row = found.newRow();
        for (String column : columns) {
            if (OpenableColumns.DISPLAY_NAME.equals(column)) row.add(file.getName());
            else if (OpenableColumns.SIZE.equals(column)) row.add(file.length());
            else row.add(null);
        }
        return found;
    }

    @Override public Uri insert(Uri uri, ContentValues values) {
        throw new UnsupportedOperationException("read only");
    }

    @Override public int update(Uri uri, ContentValues values, String where, String[] args) {
        throw new UnsupportedOperationException("read only");
    }

    @Override public int delete(Uri uri, String where, String[] args) {
        throw new UnsupportedOperationException("read only");
    }
}
