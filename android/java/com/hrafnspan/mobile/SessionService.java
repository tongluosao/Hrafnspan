package com.hrafnspan.mobile;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;
import android.os.PowerManager;

/** 会话前台服务：让「正在串流」这个事实对系统可见——没有它，切到后台/熄屏后进程随时可能被回收、远端会话跟着断。
 *  顺带管一个 PARTIAL_WAKE_LOCK：只在界面不可见时持有（见 MainActivity.onStart/onStop），保证熄屏后网络与解码线程还能跑，回到界面立刻释放，不在前台白耗电。 */
public class SessionService extends Service {
    static final String ACTION_UPDATE = "com.hrafnspan.mobile.SESSION_UPDATE";
    static final String ACTION_SET_BACKGROUND = "com.hrafnspan.mobile.SESSION_BACKGROUND";
    static final String EXTRA_TEXT = "text";
    static final String EXTRA_BACKGROUND = "background";

    private static final String CHANNEL_ID = "hrafnspan-session";
    private static final int NOTIFICATION_ID = 0x4F52; // "OR"

    private PowerManager.WakeLock wakeLock;

    /** 界面是否不可见。这个状态必须由服务自己记住：刷新通知的 {@link #update} 每秒都会打进来一次，若每次都用 intent 里的默认值（false）覆盖，WakeLock 会在几秒内被莫名释放，熄屏后网络随即停摆。 */
    private boolean background;

    /** 启动或刷新通知。服务已在跑时再次调用只会走 onStartCommand，不会重建。 */
    static void update(Context context, String text) {
        Intent intent = new Intent(context, SessionService.class);
        intent.setAction(ACTION_UPDATE);
        intent.putExtra(EXTRA_TEXT, text);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            context.startForegroundService(intent);
        } else {
            context.startService(intent);
        }
    }

    /** 界面可见性变化：不可见时拿住 CPU，回到前台立刻放开。 */
    static void setBackground(Context context, boolean background) {
        Intent intent = new Intent(context, SessionService.class);
        intent.setAction(ACTION_SET_BACKGROUND);
        intent.putExtra(EXTRA_BACKGROUND, background);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            context.startForegroundService(intent);
        } else {
            context.startService(intent);
        }
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String text = intent == null ? "正在串流" : intent.getStringExtra(EXTRA_TEXT);
        if (text == null || text.isEmpty()) {
            text = "正在串流";
        }
        if (intent != null && intent.hasExtra(EXTRA_BACKGROUND)) {
            background = intent.getBooleanExtra(EXTRA_BACKGROUND, background);
        }

        ensureChannel();
        Notification notification = buildNotification(text);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE);
        } else {
            startForeground(NOTIFICATION_ID, notification);
        }
        applyWakeLock(background);
        // START_NOT_STICKY：会话句柄在进程内，进程被回收后重启一个空服务没有意义。
        return START_NOT_STICKY;
    }

    private void applyWakeLock(boolean hold) {
        if (hold) {
            if (wakeLock == null) {
                PowerManager pm = (PowerManager) getSystemService(Context.POWER_SERVICE);
                if (pm != null) {
                    wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "Hrafnspan:session");
                    wakeLock.setReferenceCounted(false);
                }
            }
            if (wakeLock != null && !wakeLock.isHeld()) {
                wakeLock.acquire();
            }
        } else if (wakeLock != null && wakeLock.isHeld()) {
            wakeLock.release();
        }
    }

    private void ensureChannel() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) {
            return;
        }
        NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
        if (nm == null || nm.getNotificationChannel(CHANNEL_ID) != null) {
            return;
        }
        NotificationChannel channel = new NotificationChannel(
                CHANNEL_ID, "串流会话", NotificationManager.IMPORTANCE_LOW);
        channel.setDescription("远端会话运行期间保持连接");
        channel.setShowBadge(false);
        nm.createNotificationChannel(channel);
    }

    private Notification buildNotification(String text) {
        Intent open = new Intent(this, MainActivity.class);
        open.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        int flags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            flags |= PendingIntent.FLAG_IMMUTABLE;
        }
        PendingIntent contentIntent = PendingIntent.getActivity(this, 0, open, flags);
        Notification.Builder builder;
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            builder = new Notification.Builder(this, CHANNEL_ID);
        } else {
            builder = new Notification.Builder(this);
        }
        return builder
                .setContentTitle("Hrafnspan 串流中")
                .setContentText(text)
                .setSmallIcon(android.R.drawable.ic_dialog_info)
                .setOngoing(true)
                .setContentIntent(contentIntent)
                .build();
    }

    @Override
    public void onDestroy() {
        if (wakeLock != null && wakeLock.isHeld()) {
            wakeLock.release();
        }
        wakeLock = null;
        super.onDestroy();
    }
}
