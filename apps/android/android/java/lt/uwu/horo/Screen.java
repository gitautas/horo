package lt.uwu.horo;

import android.graphics.SurfaceTexture;
import android.opengl.EGL14;
import android.opengl.EGLConfig;
import android.opengl.EGLContext;
import android.opengl.EGLDisplay;
import android.opengl.EGLSurface;
import android.opengl.GLES11Ext;
import android.opengl.GLES20;
import android.os.Handler;
import android.util.Log;
import android.view.Surface;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.FloatBuffer;

/**
 * What a video plays on. Decoders keep their pictures in layouts only the
 * phone's graphics chip can read, so the chip draws each one: upright, no
 * larger than asked for and in the screen's colours. The result goes to Rust.
 * Belongs to one thread, the one it was made on and {@code handler} runs on.
 */
final class Screen {
    /** Two triangles over the whole picture: x, y. */
    private static final float[] CORNERS = {-1, -1, 1, -1, -1, 1, 1, 1};

    // Read back, a picture starts at its bottom row, so it's drawn upside
    // down; and red and blue swap places, as gpui wants them.
    private static final String VERTEX = "attribute vec2 corner; uniform mat4 place; varying vec2 at;"
            + "void main() { gl_Position = vec4(corner, 0., 1.);"
            + " at = (place * vec4((corner.x + 1.) / 2., (1. - corner.y) / 2., 0., 1.)).xy; }";
    private static final String FRAGMENT = "#extension GL_OES_EGL_image_external : require\n"
            + "precision mediump float; varying highp vec2 at; uniform samplerExternalOES video;"
            + "void main() { gl_FragColor = vec4(texture2D(video, at).bgr, 1.); }";

    final Surface surface;

    private final long sink;
    private final int longest;
    private final EGLDisplay display;
    private EGLContext context = EGL14.EGL_NO_CONTEXT;
    private EGLSurface nowhere = EGL14.EGL_NO_SURFACE;
    private final SurfaceTexture video;
    private final int place;
    private final float[] placing = new float[16];
    /** Where it's drawn, and what it's read back into. */
    private final int[] target = new int[1];
    private ByteBuffer pixels;
    private int width;
    private int height;
    private boolean closed;

    /** Pictures go to {@code sink}, their longer side at most {@code longest}. */
    Screen(long sink, int longest, Handler handler) {
        this.sink = sink;
        this.longest = longest;
        display = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY);
        int[] version = new int[2];
        if (!EGL14.eglInitialize(display, version, 0, version, 1)) throw broken("no display");
        try {
            EGLConfig[] config = new EGLConfig[1];
            int[] found = new int[1];
            int[] wanted = {EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT, EGL14.EGL_SURFACE_TYPE, EGL14.EGL_PBUFFER_BIT,
                    EGL14.EGL_RED_SIZE, 8, EGL14.EGL_GREEN_SIZE, 8, EGL14.EGL_BLUE_SIZE, 8, EGL14.EGL_NONE};
            if (!EGL14.eglChooseConfig(display, wanted, 0, config, 0, 1, found, 0) || found[0] == 0) throw broken("no config");
            context = EGL14.eglCreateContext(display, config[0], EGL14.EGL_NO_CONTEXT,
                    new int[] {EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE}, 0);
            nowhere = EGL14.eglCreatePbufferSurface(display, config[0],
                    new int[] {EGL14.EGL_WIDTH, 1, EGL14.EGL_HEIGHT, 1, EGL14.EGL_NONE}, 0);
            use();

            int program = GLES20.glCreateProgram();
            attach(program, GLES20.GL_VERTEX_SHADER, VERTEX);
            attach(program, GLES20.GL_FRAGMENT_SHADER, FRAGMENT);
            GLES20.glLinkProgram(program);
            GLES20.glUseProgram(program);
            place = GLES20.glGetUniformLocation(program, "place");
            int corner = GLES20.glGetAttribLocation(program, "corner");
            FloatBuffer corners = ByteBuffer.allocateDirect(CORNERS.length * 4).order(ByteOrder.nativeOrder()).asFloatBuffer();
            corners.put(CORNERS).position(0);
            GLES20.glEnableVertexAttribArray(corner);
            GLES20.glVertexAttribPointer(corner, 2, GLES20.GL_FLOAT, false, 0, corners);

            int[] texture = new int[1];
            GLES20.glGenTextures(1, texture, 0);
            GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, texture[0]);
            smooth(GLES11Ext.GL_TEXTURE_EXTERNAL_OES);
            check("setting up");

            video = new SurfaceTexture(texture[0]);
            video.setOnFrameAvailableListener(from -> draw(), handler);
            surface = new Surface(video);
        } catch (RuntimeException e) {
            letGo();
            throw e;
        }
    }

    /** How big the video is, standing upright. Pictures wait for this. */
    void size(int videoWidth, int videoHeight) {
        if (closed || videoWidth <= 0 || videoHeight <= 0) return;
        float scale = Math.min(1f, (float) longest / Math.max(videoWidth, videoHeight));
        int w = Math.max(1, Math.round(videoWidth * scale));
        int h = Math.max(1, Math.round(videoHeight * scale));
        if (w == width && h == height) return;
        use();
        int[] texture = new int[1];
        GLES20.glGenTextures(1, texture, 0);
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, texture[0]);
        smooth(GLES20.GL_TEXTURE_2D);
        GLES20.glTexImage2D(GLES20.GL_TEXTURE_2D, 0, GLES20.GL_RGBA, w, h, 0, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, null);
        if (target[0] == 0) GLES20.glGenFramebuffers(1, target, 0);
        GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, target[0]);
        GLES20.glFramebufferTexture2D(GLES20.GL_FRAMEBUFFER, GLES20.GL_COLOR_ATTACHMENT0, GLES20.GL_TEXTURE_2D, texture[0], 0);
        GLES20.glViewport(0, 0, w, h);
        check("making room for " + w + " by " + h);
        pixels = ByteBuffer.allocateDirect(w * h * 4);
        width = w;
        height = h;
    }

    private void draw() {
        if (closed) return;
        try {
            use();
            video.updateTexImage();
            if (pixels == null) return;
            video.getTransformMatrix(placing);
            GLES20.glUniformMatrix4fv(place, 1, false, placing, 0);
            GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4);
            GLES20.glReadPixels(0, 0, width, height, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, pixels);
            check("drawing");
            nativeDrawn(sink, pixels, width, height);
        } catch (RuntimeException e) {
            Log.w("horo", "a picture couldn't be drawn: " + e);
        }
    }

    void close() {
        if (closed) return;
        closed = true;
        surface.release();
        video.release();
        letGo();
    }

    /** The context takes everything made in it along. */
    private void letGo() {
        EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT);
        if (nowhere != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(display, nowhere);
        if (context != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(display, context);
    }

    /** Two videos may take turns on the thread. */
    private void use() {
        if (!EGL14.eglMakeCurrent(display, nowhere, nowhere, context)) throw broken("no context");
    }

    private static void smooth(int kind) {
        GLES20.glTexParameteri(kind, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR);
        GLES20.glTexParameteri(kind, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR);
        GLES20.glTexParameteri(kind, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE);
        GLES20.glTexParameteri(kind, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE);
    }

    private static void attach(int program, int kind, String source) {
        int shader = GLES20.glCreateShader(kind);
        GLES20.glShaderSource(shader, source);
        GLES20.glCompileShader(shader);
        int[] compiled = new int[1];
        GLES20.glGetShaderiv(shader, GLES20.GL_COMPILE_STATUS, compiled, 0);
        if (compiled[0] == 0) throw new IllegalStateException("a shader: " + GLES20.glGetShaderInfoLog(shader));
        GLES20.glAttachShader(program, shader);
    }

    private static void check(String doing) {
        int error = GLES20.glGetError();
        if (error != GLES20.GL_NO_ERROR) throw new IllegalStateException(doing + ": GL error " + error);
    }

    private static IllegalStateException broken(String what) {
        return new IllegalStateException(what + ": EGL error " + EGL14.eglGetError());
    }

    private static native void nativeDrawn(long sink, ByteBuffer pixels, int width, int height);
}
