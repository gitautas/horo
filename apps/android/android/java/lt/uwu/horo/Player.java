package lt.uwu.horo;

import android.media.AudioAttributes;
import android.media.MediaPlayer;
import android.os.Handler;
import android.os.HandlerThread;
import android.util.Log;

import java.io.IOException;

/**
 * A video or a sound from a message, playing. Its pictures go to Rust
 * (crates/horo-ui/src/video_android.rs), its sound straight to the speaker.
 * It opens and closes on a thread of its own; the rest is called from Rust's
 * UI thread, which must see at once what it just asked for.
 */
public final class Player {
    private static final Handler HANDLER = handler();

    private final long sink;
    private MediaPlayer player;
    private Screen screen;
    /** Ready to be told to play, pause and seek. */
    private boolean ready;
    /** Playing, or about to once it's ready. */
    private boolean playing = true;
    private boolean ended;
    private boolean failed;
    private boolean closed;

    private Player(long sink) {
        this.sink = sink;
    }

    private static Handler handler() {
        HandlerThread thread = new HandlerThread("horo-player");
        thread.start();
        return new Handler(thread.getLooper());
    }

    /**
     * Play a file from the start; {@code longest} is the longer side of the
     * largest pictures wanted, 0 for only its sound.
     */
    public static Player open(String path, int longest, long sink) {
        Player opened = new Player(sink);
        HANDLER.post(() -> opened.start(path, longest));
        return opened;
    }

    private void start(String path, int longest) {
        MediaPlayer starting = new MediaPlayer();
        Screen on = null;
        try {
            starting.setAudioAttributes(new AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(longest > 0 ? AudioAttributes.CONTENT_TYPE_MOVIE : AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build());
            starting.setDataSource(path);
            if (longest > 0) {
                Screen drawing = new Screen(sink, longest, HANDLER);
                on = drawing;
                starting.setSurface(drawing.surface);
                starting.setOnVideoSizeChangedListener((from, width, height) -> drawing.size(width, height));
            }
            starting.setOnPreparedListener(this::ready);
            starting.setOnCompletionListener(done -> end());
            starting.setOnErrorListener((broken, what, extra) -> {
                fail("error " + what + ", " + extra);
                return true;
            });
        } catch (IOException | RuntimeException e) {
            starting.release();
            if (on != null) on.close();
            fail(e.toString());
            return;
        }
        synchronized (this) {
            player = starting;
            screen = on;
            if (closed) {
                release();
                return;
            }
        }
        starting.prepareAsync();
    }

    private synchronized void ready(MediaPlayer prepared) {
        if (closed) return;
        ready = true;
        if (playing) prepared.start();
    }

    private synchronized void end() {
        ended = true;
        playing = false;
    }

    private synchronized void fail(String why) {
        Log.w("horo", "couldn't play a file: " + why);
        failed = true;
        ready = false;
        playing = false;
    }

    public synchronized boolean isPlaying() {
        return playing;
    }

    public synchronized boolean hasFailed() {
        return failed;
    }

    public synchronized int position() {
        if (!ready) return 0;
        return ended ? player.getDuration() : player.getCurrentPosition();
    }

    /** In milliseconds; 0 until it's known. */
    public synchronized int length() {
        return ready ? Math.max(player.getDuration(), 0) : 0;
    }

    /** Pause, or play on: from the start again once it has ended. */
    public synchronized void toggle() {
        if (failed || closed) return;
        playing = !playing;
        if (!ready) return;
        if (playing) {
            if (ended) player.seekTo(0);
            ended = false;
            player.start();
        } else {
            player.pause();
        }
    }

    public synchronized void seek(int position) {
        if (!ready) return;
        ended = false;
        player.seekTo(position, MediaPlayer.SEEK_CLOSEST);
    }

    public void close() {
        synchronized (this) {
            closed = true;
            ready = false;
            playing = false;
        }
        HANDLER.post(this::release);
    }

    private synchronized void release() {
        if (player != null) player.release();
        if (screen != null) screen.close();
        player = null;
        screen = null;
    }
}
