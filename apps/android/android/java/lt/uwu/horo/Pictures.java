package lt.uwu.horo;

import android.graphics.Rect;
import android.hardware.DataSpace;
import android.media.Image;
import android.media.ImageReader;
import android.os.Build;
import android.util.Log;

import java.nio.ByteBuffer;

/** Hands the camera's pictures (YUV_420_888) to Rust, which copies them. */
final class Pictures {
    private Pictures() {}

    /**
     * The newest picture in {@code reader}, if there is one, to {@code sink};
     * {@code turn} is how far to turn it clockwise to stand upright.
     */
    static void hand(ImageReader reader, long sink, int turn) {
        try (Image image = reader.acquireLatestImage()) {
            if (image == null) return;
            Image.Plane[] planes = image.getPlanes();
            // A buffer may be larger than its picture.
            Rect crop = image.getCropRect();
            nativePicture(sink, planes[0].getBuffer(), planes[1].getBuffer(), planes[2].getBuffer(),
                    planes[0].getRowStride(), planes[1].getRowStride(), planes[1].getPixelStride(),
                    crop.left, crop.top, crop.width(), crop.height(), turn, fullRange(image));
        } catch (RuntimeException e) {
            // The reader just closed.
            Log.w("horo", "a picture couldn't be read: " + e);
        }
    }

    /**
     * Whether black is 0 and white 255, as in a JPEG, not 16 and 235, as in a
     * video. Cameras do the first unless they say otherwise.
     */
    private static boolean fullRange(Image image) {
        return Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU
                || DataSpace.getRange(image.getDataSpace()) != DataSpace.RANGE_LIMITED;
    }

    private static native void nativePicture(long sink, ByteBuffer y, ByteBuffer u, ByteBuffer v,
            int yStride, int uvStride, int uvStep, int left, int top, int width, int height, int turn, boolean fullRange);
}
