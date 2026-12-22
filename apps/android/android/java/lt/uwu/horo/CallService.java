package lt.uwu.horo;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.os.IBinder;
import android.util.Log;

/**
 * Runs for as long as a call does. Without it Android silences the microphone
 * and cuts the network off as soon as horo isn't on screen.
 */
public final class CallService extends Service {
    private static final String CHANNEL = "calls";

    public static void start(Context context) {
        try {
            // Not startForegroundService: that crashes the app if the call
            // ends before the service has run.
            context.startService(new Intent(context, CallService.class));
        } catch (RuntimeException e) {
            Log.w("horo", "the call will only last while horo is open: " + e);
        }
    }

    public static void stop(Context context) {
        context.stopService(new Intent(context, CallService.class));
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        try {
            getSystemService(NotificationManager.class)
                    .createNotificationChannel(new NotificationChannel(CHANNEL, "calls", NotificationManager.IMPORTANCE_LOW));
            Intent open = getPackageManager().getLaunchIntentForPackage(getPackageName());
            startForeground(1, new Notification.Builder(this, CHANNEL)
                    .setSmallIcon(android.R.drawable.stat_sys_phone_call)
                    .setContentTitle("in a call")
                    .setContentText("tap to go back to horo")
                    .setContentIntent(PendingIntent.getActivity(this, 0, open, PendingIntent.FLAG_IMMUTABLE))
                    .setCategory(Notification.CATEGORY_CALL)
                    .setOngoing(true)
                    .build());
        } catch (RuntimeException e) {
            Log.w("horo", "the call will only last while horo is open: " + e);
            stopSelf();
        }
        return START_NOT_STICKY;
    }

    @Override public IBinder onBind(Intent intent) {
        return null;
    }
}
