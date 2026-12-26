package top.voxdev.voxlinkapp

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.webkit.JavascriptInterface
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast

/** WebView 壳：等引擎报端口后加载移动 UI；附件走系统文件选择；外部链接交系统浏览器。 */
class MainActivity : Activity() {
    private lateinit var web: WebView
    private val ui = Handler(Looper.getMainLooper())
    private var filePick: ValueCallback<Array<Uri>>? = null
    private var pollCount = 0
    private var overlayOn = false
    private var pendingInstall: java.io.File? = null

    private fun overlayPrefs() = getSharedPreferences(OVERLAY_PREFS, MODE_PRIVATE)

    private fun persistOverlay(on: Boolean) {
        overlayOn = on
        overlayPrefs().edit()
            .putBoolean(KEY_OVERLAY_ENABLED, on)
            .putBoolean(KEY_OVERLAY_PENDING, false)
            .apply()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        overlayOn = overlayPrefs().getBoolean(KEY_OVERLAY_ENABLED, false)
        if (Build.VERSION.SDK_INT >= 33) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), REQ_NOTIF)
        }
        web = WebView(this)
        val ws: WebSettings = web.settings
        ws.javaScriptEnabled = true
        ws.domStorageEnabled = true
        ws.allowFileAccess = false
        ws.allowContentAccess = false
        web.setBackgroundColor(0xFFEEF2F5.toInt())
        web.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(view: WebView, req: WebResourceRequest): Boolean {
                val u = req.url
                if ("127.0.0.1" == u.host || "localhost" == u.host) {
                    return false // 本机 UI 自家处理
                }
                try {
                    startActivity(Intent(Intent.ACTION_VIEW, u))
                } catch (_: Exception) {
                    // 无浏览器可用的极端环境，忽略即可
                }
                return true
            }
        }
        web.webChromeClient = object : WebChromeClient() {
            override fun onShowFileChooser(
                v: WebView,
                cb: ValueCallback<Array<Uri>>,
                params: FileChooserParams
            ): Boolean {
                filePick?.onReceiveValue(null)
                filePick = cb
                return try {
                    startActivityForResult(params.createIntent(), REQ_FILE)
                    true
                } catch (_: Exception) {
                    filePick = null
                    false
                }
            }
        }
        showStorageAccessGate()
        web.addJavascriptInterface(Native(), "VoxLinkNative")
        setContentView(web)

        startForegroundService(Intent(this, VoxLinkService::class.java))
        pollReady()
    }

    private var storageGate: LinearLayout? = null
    private var storageGateButton: Button? = null
    private var storageGateStatus: TextView? = null

    /**
     * Android 11+ 浏览公共目录需要「所有文件访问」。先解释用途再跳系统设置，
     * 已授权或低版本不拦截；拒绝时仍显示界面并保留可重试入口。
     */
    private fun showStorageAccessGate() {
        if (Build.VERSION.SDK_INT < 30 || Environment.isExternalStorageManager()) {
            return
        }
        val density = resources.displayMetrics.density
        fun dp(value: Int) = (value * density).toInt()
        val pad = dp(24)
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = android.view.Gravity.CENTER
            setPadding(pad, pad, pad, pad)
            setBackgroundColor(0xFFEEF2F5.toInt())
        }
        val title = TextView(this).apply {
            text = "允许访问游戏文件"
            textSize = 22f
            setTextColor(0xFF18222E.toInt())
        }
        val body = TextView(this).apply {
            text = "用于在设置中选择 Minecraft 整合包的 mods 目录。只读取你主动选择的目录，" +
                "不会上传文件。你可以随时在系统设置中撤销。"
            textSize = 16f
            setTextColor(0xFF44515F.toInt())
            setPadding(0, dp(16), 0, dp(24))
        }
        val button = Button(this).apply {
            text = "去授权"
            minHeight = dp(48)
            setOnClickListener { openStorageSettings() }
        }
        val later = Button(this).apply {
            text = "暂不授权"
            minHeight = dp(48)
            setOnClickListener { setContentView(web) }
        }
        root.addView(title)
        root.addView(body)
        root.addView(button)
        root.addView(later)
        storageGate = root
        storageGateButton = button
        storageGateStatus = body
        setContentView(root)
    }

    /** 跳系统「所有文件访问」授权页。Activity 与 JavascriptInterface 两处都要用，所以放在外层。 */
    private fun openStorageSettings() {
        if (Build.VERSION.SDK_INT < 30) {
            return
        }
        val i = Intent(
            android.provider.Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
            Uri.parse("package:$packageName")
        )
        i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        try {
            startActivity(i)
        } catch (_: Exception) {
            runOnUiThread {
                Toast.makeText(
                    this@MainActivity,
                    "请在系统设置中开启「所有文件访问」",
                    Toast.LENGTH_LONG
                ).show()
            }
        }
    }

    private fun pollReady() {
        if (EngineHolder.ready()) {
            web.loadUrl(
                "http://127.0.0.1:" + EngineHolder.getPort() + "/?token=" + EngineHolder.getToken()
            )
            return
        }
        pollCount++
        if (pollCount > 60) { // 约 15s 还没就绪：给一页说明，服务继续在后台等
            web.loadData(
                "<html><body style='font-family:sans-serif;padding:24px'>" +
                    "<h3>VoxLink</h3><p>" + getString(R.string.engine_slow) +
                    "</p></body></html>",
                "text/html; charset=utf-8",
                null
            )
            return
        }
        ui.postDelayed({ pollReady() }, 250)
    }

    /** 暴露给移动 UI 的原生能力：存储权限引导 + 悬浮窗开关。 */
    inner class Native {
        @JavascriptInterface
        fun storageAvailable(): Boolean = hasStorage()

        @JavascriptInterface
        fun requestStorage(): Boolean {
            if (hasStorage()) return true
            openStorageSettings()
            return false
        }

        @JavascriptInterface
        fun hasStorage(): Boolean =
            Build.VERSION.SDK_INT < 30 || Environment.isExternalStorageManager()

        @JavascriptInterface
        fun openStorageSettings() {
            this@MainActivity.openStorageSettings()
        }

        /* ---- 悬浮窗 ---- */

        @JavascriptInterface
        fun overlayAvailable(): Boolean = OverlayService.canOverlay(this@MainActivity)

        @JavascriptInterface
        fun overlayRunning(): Boolean = overlayOn && OverlayService.canOverlay(this@MainActivity)

        /** 开悬浮窗：没权限先跳授权页；授权返回后自动生效；应用在前台时只记下意愿，切出游戏才真正浮出 */
        @JavascriptInterface
        fun overlayEnable() {
            if (!OverlayService.canOverlay(this@MainActivity)) {
                overlayPrefs().edit().putBoolean(KEY_OVERLAY_PENDING, true).apply()
                OverlayService.requestOverlay(this@MainActivity)
                runOnUiThread {
                    Toast.makeText(
                        this@MainActivity,
                        "授权后返回即可自动开启悬浮窗",
                        Toast.LENGTH_LONG
                    ).show()
                }
                return
            }
            persistOverlay(true)
            // 前台状态下只把服务拉起来停在"降帘"态：不 attach，避免浮窗盖住自己的界面。
            // 真正的浮出发生在 onPause（切到 MC）那一刻。
            try {
                startForegroundService(
                    Intent(this@MainActivity, OverlayService::class.java)
                        .setAction(OverlayService.ACTION_SET_FOREGROUND)
                )
            } catch (_: Exception) {
            }
            runOnUiThread {
                Toast.makeText(
                    this@MainActivity,
                    "已开启：切到游戏后会在画面边缘出现",
                    Toast.LENGTH_SHORT
                ).show()
            }
        }

        @JavascriptInterface
        fun overlayDisable() {
            persistOverlay(false)
            startService(
                Intent(this@MainActivity, OverlayService::class.java)
                    .setAction(OverlayService.ACTION_HIDE)
            )
        }

        /** 直接跳系统悬浮窗授权页（UI 上的「去授权」按钮） */
        @JavascriptInterface
        fun overlayRequestPermission() {
            OverlayService.requestOverlay(this@MainActivity)
        }

        /** 安装已下载并校验通过的 APK（路径来自 Rust update:ready / ApplyUpdate） */
        @JavascriptInterface
        fun installUpdate(apkPath: String) {
            runOnUiThread { this@MainActivity.installApk(apkPath) }
        }
    }

    private fun installApk(apkPath: String) {
        val updateDir = java.io.File(filesDir, "update").canonicalFile
        val file = if (apkPath.isNotBlank()) {
            java.io.File(updateDir, java.io.File(apkPath).name)
        } else {
            updateDir.listFiles()
                ?.filter { it.isFile && it.name.lowercase().endsWith(".apk") }
                ?.maxByOrNull { it.lastModified() }
        }
        if (file == null || !file.isFile) {
            Toast.makeText(this, "更新包不存在，请重新下载", Toast.LENGTH_SHORT).show()
            return
        }
        if (!packageManager.canRequestPackageInstalls()) {
            pendingInstall = file
            Toast.makeText(this, "请允许 VoxLink 安装未知来源应用后返回", Toast.LENGTH_LONG).show()
            try {
                startActivity(
                    Intent(
                        Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                        Uri.parse("package:$packageName")
                    ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                )
            } catch (_: Exception) {
                startActivity(
                    Intent(Settings.ACTION_SECURITY_SETTINGS)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                )
            }
            return
        }
        try {
            val uri = UpdateFileProvider.uriFor(file.name)
            val intent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, "application/vnd.android.package-archive")
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            startActivity(intent)
        } catch (e: Exception) {
            Toast.makeText(this, "无法打开系统安装器：${e.message ?: "未知错误"}", Toast.LENGTH_LONG)
                .show()
        }
    }

    @Deprecated("Android 平台回调，保留重写")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode == REQ_FILE && filePick != null) {
            var out: Array<Uri>? = null
            val clip = data?.clipData
            if (resultCode == RESULT_OK && data != null && clip == null && data.data != null) {
                out = arrayOf(data.data!!)
            } else if (resultCode == RESULT_OK && clip != null) {
                val n = clip.itemCount
                out = Array(n) { i -> clip.getItemAt(i).uri }
            }
            filePick?.onReceiveValue(out)
            filePick = null
            return
        }
        @Suppress("DEPRECATION")
        super.onActivityResult(requestCode, resultCode, data)
    }

    override fun onResume() {
        super.onResume()
        val prefs = overlayPrefs()
        if (prefs.getBoolean(KEY_OVERLAY_PENDING, false) && OverlayService.canOverlay(this)) {
            persistOverlay(true)
        }
        val pendingApk = pendingInstall
        if (pendingApk != null && packageManager.canRequestPackageInstalls()) {
            pendingInstall = null
            installApk(pendingApk.absolutePath)
        }
        if (Build.VERSION.SDK_INT >= 30 && Environment.isExternalStorageManager()) {
            storageGateButton?.text = "已授权，继续"
            storageGateButton?.setOnClickListener { setContentView(web) }
            storageGateStatus?.text = "存储权限已开启，可以浏览游戏目录。"
        }
        // 应用在前台：玩家能直接用完整界面，悬浮窗收起来（否则挡住自己也干扰操作）。
        // 这里只是把服务叫起来"降下窗帘"，服务自身保持存活以便 onPause 时再浮出。
        if (overlayOn && OverlayService.canOverlay(this)) {
            try {
                startForegroundService(
                    Intent(this, OverlayService::class.java)
                        .setAction(OverlayService.ACTION_SET_FOREGROUND)
                )
            } catch (_: Exception) {
                // 极端 ROM 限制后台起服务：悬浮窗留着也不影响主界面操作
            }
        }
        // WebView 后台可能被冻结/漏收 WS 事件：回到前台强制重连并拉一次会话/连接快照，
        // 与悬浮窗里刚做的建房/加房/离房/改名对齐。
        try {
            web.evaluateJavascript(
                "(function(){try{" +
                    "window.dispatchEvent(new Event('focus'));" +
                    "if(window.VL&&window.VL.syncSessionFromBackend)window.VL.syncSessionFromBackend();" +
                    "}catch(e){}})()",
                null
            )
        } catch (_: Throwable) {
        }
    }

    override fun onPause() {
        super.onPause()
        // 切出去了（多半是进 MC）：如果玩家开过悬浮窗，在这里重新浮出来
        if (overlayOn && OverlayService.canOverlay(this)) {
            try {
                startForegroundService(
                    Intent(this, OverlayService::class.java)
                        .setAction(OverlayService.ACTION_SHOW)
                )
            } catch (_: Exception) {
            }
        }
    }

    @Deprecated("Android 平台回调，保留重写")
    override fun onBackPressed() {
        // 服务与引擎继续在后台跑（房里挂着呢）：回桌面不退房
        moveTaskToBack(true)
    }

    override fun onDestroy() {
        // 不停服务：引擎生命周期归 VoxLinkService 管
        super.onDestroy()
    }

    companion object {
        private const val REQ_FILE = 41
        private const val REQ_NOTIF = 42
        const val OVERLAY_PREFS = "voxlink_prefs"
        const val KEY_OVERLAY_ENABLED = "overlay_enabled"
        const val KEY_OVERLAY_PENDING = "overlay_pending"
    }
}
