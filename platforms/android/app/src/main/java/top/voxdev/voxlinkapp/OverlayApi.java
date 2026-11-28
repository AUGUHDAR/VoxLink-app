package top.voxdev.voxlinkapp;

import android.content.Context;
import android.os.Handler;
import android.os.Looper;

import org.json.JSONObject;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;

/**
 * 悬浮窗用的极简 API 客户端：与主界面共用同一套本机后端（127.0.0.1 + EngineHolder token），
 * 信封格式与桌面绑定面一致（{ok,data} / {ok:false,error,message}）。
 * 刻意不引第三方库：只需 GET/POST 两个 JSON 请求。
 */
final class OverlayApi {
    private static final Handler MAIN = new Handler(Looper.getMainLooper());

    interface Callback {
        /** env 为 data 字段（已解包）；失败/未就绪传 null */
        void onResult(JSONObject env);
    }

    private OverlayApi() {
    }

    static void get(Context ctx, String method, String body, Callback cb) {
        call(ctx, method, body, cb);
    }

    static void post(Context ctx, String method, String body, Callback cb) {
        call(ctx, method, body, cb);
    }

    private static void call(Context ctx, String method, String body, Callback cb) {
        new Thread(() -> {
            JSONObject out = null;
            try {
                if (!EngineHolder.ready()) {
                    deliver(cb, null);
                    return;
                }
                String url = "http://127.0.0.1:" + EngineHolder.getPort() + "/api/" + method;
                HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
                c.setRequestMethod("POST");
                c.setConnectTimeout(2500);
                c.setReadTimeout(2500);
                c.setDoOutput(true);
                c.setRequestProperty("Content-Type", "application/json");
                c.setRequestProperty("X-VoxLink-Token", EngineHolder.getToken());
                try (OutputStream os = c.getOutputStream()) {
                    os.write((body == null ? "{}" : body).getBytes(StandardCharsets.UTF_8));
                }
                StringBuilder sb = new StringBuilder();
                try (BufferedReader r = new BufferedReader(
                        new InputStreamReader(c.getInputStream(), StandardCharsets.UTF_8))) {
                    String line;
                    while ((line = r.readLine()) != null) sb.append(line);
                }
                JSONObject env = new JSONObject(sb.toString());
                if (env.optBoolean("ok")) {
                    out = env.optJSONObject("data");
                }
            } catch (Exception ignored) {
                // 引擎重启/端口未就绪时静默：悬浮窗下一轮还会再试
            }
            deliver(cb, out);
        }, "voxlink-overlay-api").start();
    }

    private static void deliver(Callback cb, JSONObject data) {
        if (cb == null) return;
        MAIN.post(() -> cb.onResult(data));
    }

    static String str(JSONObject o, String key) {
        if (o == null) return "";
        String v = o.optString(key, "");
        return v == null ? "" : v;
    }

    static JSONObject obj(JSONObject o, String key) {
        return o == null ? null : o.optJSONObject(key);
    }
}
