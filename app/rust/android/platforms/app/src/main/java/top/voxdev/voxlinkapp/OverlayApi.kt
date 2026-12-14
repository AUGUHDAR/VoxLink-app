package top.voxdev.voxlinkapp

import android.content.Context
import android.os.Handler
import android.os.Looper
import org.json.JSONObject
import java.io.BufferedReader
import java.io.InputStreamReader
import java.io.OutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.nio.charset.StandardCharsets

/**
 * 悬浮窗用的极简 API 客户端：与主界面共用同一套本机后端（127.0.0.1 + EngineHolder token），
 * 信封格式与桌面绑定面一致（{ok,data} / {ok:false,error,message}）。
 * 刻意不引第三方库：只需 GET/POST 两个 JSON 请求。
 */
internal object OverlayApi {
    private val MAIN = Handler(Looper.getMainLooper())

    /** 最近一次失败的原因（后端 ok:false 时的 message）。调用方在拿到 null 后读它做提示。 */
    @Volatile
    var lastError: String? = null
        private set

    /** env 为 data 字段（已解包）；失败/未就绪传 null */
    fun interface Callback {
        fun onResult(env: JSONObject?)
    }

    fun get(ctx: Context, method: String, body: String?, cb: Callback?) {
        call(ctx, method, body, cb)
    }

    /**
     * @param notifyError true 时把后端返回的 message（如「端口没有服务在监听」）写进 [lastError]，
     *                    让界面显示具体原因而不是笼统的「失败」。
     */
    fun post(ctx: Context, method: String, body: String?, notifyError: Boolean = false, cb: Callback?) {
        call(ctx, method, body, cb, notifyError)
    }

    private fun call(ctx: Context, method: String, body: String?, cb: Callback?, notifyError: Boolean = false) {
        if (notifyError) lastError = null
        Thread({
            var out: JSONObject? = null
            var err: String? = null
            try {
                if (!EngineHolder.ready()) {
                    err = "联机引擎还没启动好，稍等一下再试"
                    deliver(cb, null)
                    return@Thread
                }
                val url = "http://127.0.0.1:" + EngineHolder.getPort() + "/api/" + method
                val c = URL(url).openConnection() as HttpURLConnection
                c.requestMethod = "POST"
                c.connectTimeout = 3000
                c.readTimeout = 4000
                c.doOutput = true
                c.setRequestProperty("Content-Type", "application/json")
                c.setRequestProperty("X-VoxLink-Token", EngineHolder.getToken())
                c.outputStream.use { os: OutputStream ->
                    os.write((body ?: "{}").toByteArray(StandardCharsets.UTF_8))
                }
                val code = c.responseCode
                val stream = if (code in 200..299) c.inputStream else c.errorStream
                val sb = StringBuilder()
                if (stream != null) {
                    BufferedReader(InputStreamReader(stream, StandardCharsets.UTF_8)).use { r ->
                        var line = r.readLine()
                        while (line != null) {
                            sb.append(line)
                            line = r.readLine()
                        }
                    }
                }
                val env = JSONObject(sb.toString())
                if (env.optBoolean("ok")) {
                    out = env.optJSONObject("data")
                } else {
                    // 后端信封：{ok:false, error:"CODE", message:"人话原因"}
                    err = env.optString("message", "").ifEmpty {
                        env.optString("error", "").ifEmpty { "请求失败（HTTP $code）" }
                    }
                }
            } catch (_: Exception) {
                // 引擎重启/端口未就绪时静默：悬浮窗下一轮还会再试
                err = if (err == null) "连不上联机引擎，稍后重试" else err
            }
            if (notifyError) lastError = err
            deliver(cb, out)
        }, "voxlink-overlay-api").start()
    }

    private fun deliver(cb: Callback?, data: JSONObject?) {
        if (cb == null) return
        MAIN.post { cb.onResult(data) }
    }

    fun str(o: JSONObject?, key: String): String {
        if (o == null) return ""
        return o.optString(key, "")
    }

    fun obj(o: JSONObject?, key: String): JSONObject? = o?.optJSONObject(key)
}
