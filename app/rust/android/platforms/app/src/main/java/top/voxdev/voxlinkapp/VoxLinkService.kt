package top.voxdev.voxlinkapp

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.os.Build
import android.os.Environment
import android.os.IBinder
import android.util.Log
import org.json.JSONObject
import java.io.BufferedReader
import java.io.File
import java.io.FileReader
import java.io.InputStreamReader
import java.util.concurrent.TimeUnit

/** 前台服务：持有引擎进程（libvoxlink.so ui serve），停服即杀进程。 */
class VoxLinkService : Service() {
    private var engine: Process? = null
    private var pumpThread: Thread? = null
    private var waitThread: Thread? = null

    override fun onCreate() {
        super.onCreate()
        val nm = getSystemService(NotificationManager::class.java)
        if (nm != null && Build.VERSION.SDK_INT >= 26) {
            val ch = NotificationChannel(
                CHANNEL_ID,
                getString(R.string.notif_channel),
                NotificationManager.IMPORTANCE_LOW
            )
            nm.createNotificationChannel(ch)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent != null && ACTION_STOP == intent.action) {
            stopEngine()
            stopSelf()
            return START_NOT_STICKY
        }
        startForeground(NOTIFY_ID, buildNotification())
        if (engine == null) {
            startEngine()
        }
        return START_STICKY
    }

    private fun startEngine() {
        val bin = File(applicationInfo.nativeLibraryDir, "libvoxlink.so")
        if (!bin.exists()) {
            Log.e(TAG, "engine binary missing: " + bin.absolutePath)
            return
        }
        val home = filesDir
        val portfile = File(home, "voxlink.port")
        if (portfile.exists() && !portfile.delete()) {
            Log.w(TAG, "stale portfile not deletable")
        }
        val pb = ProcessBuilder(
            bin.absolutePath, "ui", "serve", "--portfile", portfile.absolutePath
        )
        pb.environment()["VOXLINK_HOME"] = home.absolutePath
        pb.environment()["VOXLINK_EXT_ROOT"] = Environment.getExternalStorageDirectory().absolutePath
        pb.redirectErrorStream(true)
        val started = try {
            pb.start()
        } catch (e: Exception) {
            Log.e(TAG, "start engine failed", e)
            return
        }
        engine = started
        pumpThread = Thread({
            try {
                BufferedReader(InputStreamReader(started.inputStream)).use { r ->
                    var line = r.readLine()
                    while (line != null) {
                        Log.i(TAG, line)
                        line = r.readLine()
                    }
                }
            } catch (_: Exception) {
                // 进程退出时读流异常属正常路径
            }
        }, "voxlink-pump").also { it.start() }
        waitThread = Thread({
            for (i in 0 until 40) {
                if (engine == null) return@Thread
                if (readPortfile(portfile)) {
                    return@Thread
                }
                try {
                    Thread.sleep(250)
                } catch (_: InterruptedException) {
                    return@Thread
                }
            }
            Log.e(TAG, "engine did not report port in time")
        }, "voxlink-wait").also { it.start() }
    }

    private fun readPortfile(pf: File): Boolean {
        return try {
            if (!pf.exists() || pf.length() == 0L) {
                return false
            }
            val sb = StringBuilder()
            FileReader(pf).use { fr ->
                BufferedReader(fr).use { r ->
                    var line = r.readLine()
                    while (line != null) {
                        sb.append(line)
                        line = r.readLine()
                    }
                }
            }
            val obj = JSONObject(sb.toString())
            EngineHolder.set(obj.getInt("port"), obj.getString("token"))
            Log.i(TAG, "engine ready on port " + obj.getInt("port"))
            true
        } catch (_: Exception) {
            false
        }
    }

    private fun buildNotification(): Notification {
        val open = Intent(this, MainActivity::class.java)
            .setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP)
        val pOpen = PendingIntent.getActivity(
            this, 0, open, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val stop = Intent(this, VoxLinkService::class.java).setAction(ACTION_STOP)
        val pStop = PendingIntent.getService(
            this, 1, stop, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val b = if (Build.VERSION.SDK_INT >= 26) {
            Notification.Builder(this, CHANNEL_ID)
        } else {
            Notification.Builder(this)
        }
        return b.setContentTitle(getString(R.string.notif_title))
            .setContentText(getString(R.string.notif_text))
            .setSmallIcon(R.drawable.ic_notify)
            .setContentIntent(pOpen)
            .addAction(
                Notification.Action.Builder(null, getString(R.string.notif_stop), pStop).build()
            )
            .setOngoing(true)
            .build()
    }

    private fun stopEngine() {
        val p = engine
        engine = null
        EngineHolder.reset()
        if (p == null) {
            return
        }
        p.destroy()
        try {
            if (!p.waitFor(3, TimeUnit.SECONDS)) {
                p.destroyForcibly()
            }
        } catch (_: InterruptedException) {
            p.destroyForcibly()
            Thread.currentThread().interrupt()
        }
    }

    override fun onDestroy() {
        stopEngine()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    companion object {
        private const val TAG = "VoxLink"
        private const val CHANNEL_ID = "engine"
        private const val NOTIFY_ID = 1
        const val ACTION_STOP = "top.voxdev.voxlinkapp.STOP"
    }
}
