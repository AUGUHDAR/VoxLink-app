package top.voxdev.voxlinkapp;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.os.Environment;
import android.os.IBinder;
import android.util.Log;

import org.json.JSONObject;

import java.io.BufferedReader;
import java.io.File;
import java.io.InputStreamReader;

/** 前台服务：持有引擎进程（libvoxlink.so ui serve），停服即杀进程。 */
public class VoxLinkService extends Service {
    private static final String TAG = "VoxLink";
    private static final String CHANNEL_ID = "engine";
    private static final int NOTIFY_ID = 1;
    public static final String ACTION_STOP = "top.voxdev.voxlinkapp.STOP";

    private Process engine;
    private Thread pumpThread;
    private Thread waitThread;

    @Override
    public void onCreate() {
        super.onCreate();
        NotificationManager nm = getSystemService(NotificationManager.class);
        if (nm != null && android.os.Build.VERSION.SDK_INT >= 26) {
            NotificationChannel ch = new NotificationChannel(CHANNEL_ID,
                getString(R.string.notif_channel), NotificationManager.IMPORTANCE_LOW);
            nm.createNotificationChannel(ch);
        }
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_STOP.equals(intent.getAction())) {
            stopEngine();
            stopSelf();
            return START_NOT_STICKY;
        }
        startForeground(NOTIFY_ID, buildNotification());
        if (engine == null) {
            startEngine();
        }
        return START_STICKY;
    }

    private void startEngine() {
        File bin = new File(getApplicationInfo().nativeLibraryDir, "libvoxlink.so");
        if (!bin.exists()) {
            Log.e(TAG, "engine binary missing: " + bin.getAbsolutePath());
            return;
        }
        File home = getFilesDir();
        File portfile = new File(home, "voxlink.port");
        if (portfile.exists() && !portfile.delete()) {
            Log.w(TAG, "stale portfile not deletable");
        }
        ProcessBuilder pb = new ProcessBuilder(
            bin.getAbsolutePath(), "ui", "serve", "--portfile", portfile.getAbsolutePath());
        pb.environment().put("VOXLINK_HOME", home.getAbsolutePath());
        pb.environment().put("VOXLINK_EXT_ROOT",
            Environment.getExternalStorageDirectory().getAbsolutePath());
        pb.redirectErrorStream(true);
        try {
            engine = pb.start();
        } catch (Exception e) {
            Log.e(TAG, "start engine failed", e);
            return;
        }
        pumpThread = new Thread(() -> {
            try (BufferedReader r = new BufferedReader(
                    new InputStreamReader(engine.getInputStream()))) {
                String line;
                while ((line = r.readLine()) != null) {
                    Log.i(TAG, line);
                }
            } catch (Exception ignored) {
                // 进程退出时读流异常属正常路径
            }
        }, "voxlink-pump");
        pumpThread.start();
        waitThread = new Thread(() -> {
            File pf = portfile;
            for (int i = 0; i < 40 && engine != null; i++) {
                if (readPortfile(pf)) {
                    return;
                }
                try {
                    Thread.sleep(250);
                } catch (InterruptedException e) {
                    return;
                }
            }
            Log.e(TAG, "engine did not report port in time");
        }, "voxlink-wait");
        waitThread.start();
    }

    private boolean readPortfile(File pf) {
        try {
            if (!pf.exists() || pf.length() == 0) {
                return false;
            }
            StringBuilder sb = new StringBuilder();
            try (BufferedReader r = new BufferedReader(new java.io.FileReader(pf))) {
                String line;
                while ((line = r.readLine()) != null) {
                    sb.append(line);
                }
            }
            JSONObject obj = new JSONObject(sb.toString());
            EngineHolder.set(obj.getInt("port"), obj.getString("token"));
            Log.i(TAG, "engine ready on port " + obj.getInt("port"));
            return true;
        } catch (Exception e) {
            return false;
        }
    }

    private Notification buildNotification() {
        Intent open = new Intent(this, MainActivity.class)
            .setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP);
        PendingIntent pOpen = PendingIntent.getActivity(
            this, 0, open, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Intent stop = new Intent(this, VoxLinkService.class).setAction(ACTION_STOP);
        PendingIntent pStop = PendingIntent.getService(
            this, 1, stop, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Notification.Builder b = android.os.Build.VERSION.SDK_INT >= 26
            ? new Notification.Builder(this, CHANNEL_ID)
            : new Notification.Builder(this);
        return b.setContentTitle(getString(R.string.notif_title))
            .setContentText(getString(R.string.notif_text))
            .setSmallIcon(R.drawable.ic_notify)
            .setContentIntent(pOpen)
            .addAction(new Notification.Action.Builder(
                null, getString(R.string.notif_stop), pStop).build())
            .setOngoing(true)
            .build();
    }

    private void stopEngine() {
        Process p = engine;
        engine = null;
        EngineHolder.reset();
        if (p == null) {
            return;
        }
        p.destroy();
        try {
            if (!p.waitFor(3, java.util.concurrent.TimeUnit.SECONDS)) {
                p.destroyForcibly();
            }
        } catch (InterruptedException e) {
            p.destroyForcibly();
            Thread.currentThread().interrupt();
        }
    }

    @Override
    public void onDestroy() {
        stopEngine();
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
