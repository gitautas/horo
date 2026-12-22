package lt.uwu.horo;

import android.content.Context;
import android.graphics.ImageFormat;
import android.hardware.camera2.CameraAccessException;
import android.hardware.camera2.CameraCaptureSession;
import android.hardware.camera2.CameraCharacteristics;
import android.hardware.camera2.CameraDevice;
import android.hardware.camera2.CameraManager;
import android.hardware.camera2.CaptureRequest;
import android.hardware.camera2.params.StreamConfigurationMap;
import android.media.ImageReader;
import android.os.Handler;
import android.os.HandlerThread;
import android.util.Log;
import android.util.Range;
import android.util.Size;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/**
 * A camera, running, its pictures going to Rust
 * (crates/horo-ui/src/camera_android.rs). Everything here happens on one
 * thread shared by all of them, so one is shut before the next opens.
 */
public final class Camera {
    /** 720p: plenty for a call, and what the encoder can keep up with. */
    private static final int LONG = 1280, SHORT = 720;
    /** Pictures between looks at how the phone is held. */
    private static final int LOOK_EVERY = 10;

    private static final Handler HANDLER = handler();
    /** Every camera not closed yet. Only touched on the thread. */
    private static final List<Camera> OPEN = new ArrayList<>();

    private final Context context;
    private final String id;
    private final long sink;
    private CameraDevice device;
    private ImageReader reader;
    private boolean front;
    private int sensor;
    private int turn;
    private int pictures;

    private Camera(Context context, String id, long sink) {
        this.context = context;
        this.id = id;
        this.sink = sink;
    }

    private static Handler handler() {
        HandlerThread thread = new HandlerThread("horo-camera");
        thread.start();
        return new Handler(thread.getLooper());
    }

    /** The phone's cameras, one a line: its id, then "front", "back" or "external". */
    public static String list(Context context) throws CameraAccessException {
        CameraManager manager = context.getSystemService(CameraManager.class);
        StringBuilder lines = new StringBuilder();
        for (String id : manager.getCameraIdList()) {
            Integer facing = manager.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_FACING);
            String name = facing == null || facing == CameraCharacteristics.LENS_FACING_EXTERNAL ? "external"
                    : facing == CameraCharacteristics.LENS_FACING_FRONT ? "front" : "back";
            lines.append(id).append('\t').append(name).append('\n');
        }
        return lines.toString();
    }

    public static Camera open(Context context, String id, long sink) {
        Camera camera = new Camera(context, id, sink);
        HANDLER.post(() -> {
            OPEN.add(camera);
            camera.start();
        });
        return camera;
    }

    public void close() {
        HANDLER.post(() -> {
            OPEN.remove(this);
            shut();
            // One it was taken from (settings' preview, from a call) has it back.
            reviveNow();
        });
    }

    /** Start again those Android took the camera from. */
    static void revive() {
        HANDLER.post(Camera::reviveNow);
    }

    private static void reviveNow() {
        for (Camera camera : new ArrayList<>(OPEN)) {
            if (camera.reader == null) camera.start();
        }
    }

    @SuppressWarnings("deprecation") // createCaptureSession's newer form needs Android 9.
    private void start() {
        try {
            CameraManager manager = context.getSystemService(CameraManager.class);
            CameraCharacteristics traits = manager.getCameraCharacteristics(id);
            Integer facing = traits.get(CameraCharacteristics.LENS_FACING);
            Integer orientation = traits.get(CameraCharacteristics.SENSOR_ORIENTATION);
            front = facing != null && facing == CameraCharacteristics.LENS_FACING_FRONT;
            sensor = orientation == null ? 0 : orientation;
            pictures = 0;
            Size size = size(traits);
            reader = ImageReader.newInstance(size.getWidth(), size.getHeight(), ImageFormat.YUV_420_888, 3);
            reader.setOnImageAvailableListener(this::picture, HANDLER);
            manager.openCamera(id, new CameraDevice.StateCallback() {
                @Override public void onOpened(CameraDevice opened) {
                    device = opened;
                    if (!OPEN.contains(Camera.this)) {
                        shut();
                        return;
                    }
                    record(traits);
                }

                @Override public void onDisconnected(CameraDevice gone) {
                    device = gone;
                    lost("something else is using it");
                }

                @Override public void onError(CameraDevice gone, int error) {
                    device = gone;
                    lost(why(error));
                }
            }, HANDLER);
        } catch (CameraAccessException | RuntimeException e) {
            lost(String.valueOf(e.getMessage()));
        }
    }

    @SuppressWarnings("deprecation")
    private void record(CameraCharacteristics traits) {
        try {
            CaptureRequest.Builder request = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD);
            request.addTarget(reader.getSurface());
            Range<Integer> rate = rate(traits);
            if (rate != null) request.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, rate);
            device.createCaptureSession(Collections.singletonList(reader.getSurface()), new CameraCaptureSession.StateCallback() {
                @Override public void onConfigured(CameraCaptureSession session) {
                    if (device == null) return;
                    try {
                        session.setRepeatingRequest(request.build(), null, HANDLER);
                    } catch (CameraAccessException | RuntimeException e) {
                        lost(String.valueOf(e.getMessage()));
                    }
                }

                @Override public void onConfigureFailed(CameraCaptureSession session) {
                    lost("it wouldn't start");
                }
            }, HANDLER);
        } catch (CameraAccessException | RuntimeException e) {
            lost(String.valueOf(e.getMessage()));
        }
    }

    private void picture(ImageReader from) {
        if (from != reader) return;
        if (pictures++ % LOOK_EVERY == 0) {
            int turned = Phone.turned();
            turn = front ? (sensor + turned) % 360 : (sensor - turned + 360) % 360;
        }
        Pictures.hand(from, sink, turn);
    }

    private void lost(String why) {
        Log.w("horo", "camera " + id + " stopped: " + why);
        shut();
        nativeLost(sink, why);
    }

    private void shut() {
        if (device != null) device.close();
        if (reader != null) reader.close();
        device = null;
        reader = null;
    }

    /** The largest it offers within 720p, wide ones first; else its smallest. */
    private static Size size(CameraCharacteristics traits) {
        StreamConfigurationMap map = traits.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP);
        Size[] sizes = map == null ? null : map.getOutputSizes(ImageFormat.YUV_420_888);
        if (sizes == null || sizes.length == 0) return new Size(LONG, SHORT);
        Size best = null, smallest = sizes[0];
        for (Size size : sizes) {
            if (area(size) < area(smallest)) smallest = size;
            boolean fits = size.getWidth() <= LONG && size.getHeight() <= SHORT;
            if (fits && (best == null || area(size) > area(best))) best = size;
        }
        return best == null ? smallest : best;
    }

    private static int area(Size size) {
        return size.getWidth() * size.getHeight();
    }

    /** 30 a second, slower in the dark if it can be. */
    private static Range<Integer> rate(CameraCharacteristics traits) {
        Range<Integer>[] rates = traits.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES);
        Range<Integer> best = null;
        if (rates == null) return null;
        for (Range<Integer> rate : rates) {
            if (rate.getUpper() != 30 || rate.getLower() < 10) continue;
            if (best == null || rate.getLower() < best.getLower()) best = rate;
        }
        return best;
    }

    private static String why(int error) {
        switch (error) {
            case CameraDevice.StateCallback.ERROR_CAMERA_IN_USE:
            case CameraDevice.StateCallback.ERROR_MAX_CAMERAS_IN_USE:
                return "something else is using it";
            case CameraDevice.StateCallback.ERROR_CAMERA_DISABLED:
                return "the phone has turned it off";
            default:
                return "the camera had a problem (" + error + ")";
        }
    }

    private static native void nativeLost(long sink, String why);
}
