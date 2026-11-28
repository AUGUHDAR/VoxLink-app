package top.voxdev.voxlinkapp;

import android.Manifest;
import android.app.Activity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.webkit.JavascriptInterface;
import android.webkit.ValueCallback;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceRequest;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.Toast;

/** WebView 壳：等引擎报端口后加载移动 UI；附件走系统文件选择；外部链接交系统浏览器。 */
public class MainActivity extends Activity {
    private static final int REQ_FILE = 41;
    private static final int REQ_NOTIF = 42;

    private WebView web;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private ValueCallback<Uri[]> filePick;
    private int pollCount = 0;
    private boolean overlayOn = false;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        if (Build.VERSION.SDK_INT >= 33) {
            requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, REQ_NOTIF);
        }
        web = new WebView(this);
        WebSettings ws = web.getSettings();
        ws.setJavaScriptEnabled(true);
        ws.setDomStorageEnabled(true);
        ws.setAllowFileAccess(false);
        ws.setAllowContentAccess(false);
        web.setBackgroundColor(0xFFEEF2F5);
        web.setWebViewClient(new WebViewClient() {
            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest req) {
                Uri u = req.getUrl();
                if ("127.0.0.1".equals(u.getHost()) || "localhost".equals(u.getHost())) {
                    return false; // 本机 UI 自家处理
                }
                try {
                    startActivity(new Intent(Intent.ACTION_VIEW, u));
                } catch (Exception ignored) {
                    // 无浏览器可用的极端环境，忽略即可
                }
                return true;
            }
        });
        web.setWebChromeClient(new WebChromeClient() {
            @Override
            public boolean onShowFileChooser(WebView v, ValueCallback<Uri[]> cb,
                                             FileChooserParams params) {
                if (filePick != null) {
                    filePick.onReceiveValue(null);
                }
                filePick = cb;
                try {
                    startActivityForResult(params.createIntent(), REQ_FILE);
                } catch (Exception e) {
                    filePick = null;
                    return false;
                }
                return true;
            }
        });
        web.addJavascriptInterface(new Native(), "VoxLinkNative");
        setContentView(web);

        startForegroundService(new Intent(this, VoxLinkService.class));
        pollReady();
    }

    private void pollReady() {
        if (EngineHolder.ready()) {
            web.loadUrl("http://127.0.0.1:" + EngineHolder.getPort()
                + "/?token=" + EngineHolder.getToken());
            return;
        }
        pollCount++;
        if (pollCount > 60) { // 约 15s 还没就绪：给一页说明，服务继续在后台等
            web.loadData("<html><body style='font-family:sans-serif;padding:24px'>"
                + "<h3>VoxLink</h3><p>" + getString(R.string.engine_slow)
                + "</p></body></html>", "text/html; charset=utf-8", null);
            return;
        }
        ui.postDelayed(this::pollReady, 250);
    }

    /** 暴露给移动 UI 的原生能力：存储权限引导 + 悬浮窗开关。 */
    public class Native {
        @JavascriptInterface
        public boolean hasStorage() {
            return Build.VERSION.SDK_INT < 30 || Environment.isExternalStorageManager();
        }

        @JavascriptInterface
        public void openStorageSettings() {
            if (Build.VERSION.SDK_INT < 30) {
                return;
            }
            Intent i = new Intent(android.provider.Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                Uri.parse("package:" + getPackageName()));
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            try {
                startActivity(i);
            } catch (Exception ignored) {
                // 个别 ROM 不认该 action：退到总设置页
            }
        }

        /* ---- 悬浮窗 ---- */

        @JavascriptInterface
        public boolean overlayAvailable() {
            return OverlayService.canOverlay(MainActivity.this);
        }

        @JavascriptInterface
        public boolean overlayRunning() {
            return overlayOn && OverlayService.canOverlay(MainActivity.this);
        }

        /** 开悬浮窗：没权限先跳授权页；应用在前台时只记下意愿，切出游戏才真正浮出 */
        @JavascriptInterface
        public void overlayEnable() {
            if (!OverlayService.canOverlay(MainActivity.this)) {
                OverlayService.requestOverlay(MainActivity.this);
                MainActivity.this.runOnUiThread(() -> Toast.makeText(MainActivity.this,
                    "授权后回到这里再点一次「开启」", Toast.LENGTH_LONG).show());
                return;
            }
            overlayOn = true;
            // 前台状态下只把服务拉起来停在"降帘"态：不 attach，避免浮窗盖住自己的界面。
            // 真正的浮出发生在 onPause（切到 MC）那一刻。
            try {
                startForegroundService(new Intent(MainActivity.this, OverlayService.class)
                    .setAction(OverlayService.ACTION_SET_FOREGROUND));
            } catch (Exception ignored) { }
            MainActivity.this.runOnUiThread(() -> Toast.makeText(MainActivity.this,
                "已开启：切到游戏后会在画面边缘出现", Toast.LENGTH_SHORT).show());
        }

        @JavascriptInterface
        public void overlayDisable() {
            overlayOn = false;
            startService(new Intent(MainActivity.this, OverlayService.class)
                .setAction(OverlayService.ACTION_HIDE));
        }

        /** 直接跳系统悬浮窗授权页（UI 上的「去授权」按钮） */
        @JavascriptInterface
        public void overlayRequestPermission() {
            OverlayService.requestOverlay(MainActivity.this);
        }
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode == REQ_FILE && filePick != null) {
            Uri[] out = null;
            if (resultCode == RESULT_OK && data != null && data.getClipData() == null
                && data.getData() != null) {
                out = new Uri[]{data.getData()};
            } else if (resultCode == RESULT_OK && data != null && data.getClipData() != null) {
                int n = data.getClipData().getItemCount();
                out = new Uri[n];
                for (int i = 0; i < n; i++) {
                    out[i] = data.getClipData().getItemAt(i).getUri();
                }
            }
            filePick.onReceiveValue(out);
            filePick = null;
            return;
        }
        super.onActivityResult(requestCode, resultCode, data);
    }

    @Override
    protected void onResume() {
        super.onResume();
        // 应用在前台：玩家能直接用完整界面，悬浮窗收起来（否则挡住自己也干扰操作）。
        // 这里只是把服务叫起来"降下窗帘"，服务自身保持存活以便 onPause 时再浮出。
        if (overlayOn && OverlayService.canOverlay(this)) {
            try {
                startForegroundService(new Intent(this, OverlayService.class)
                    .setAction(OverlayService.ACTION_SET_FOREGROUND));
            } catch (Exception ignored) {
                // 极端 ROM 限制后台起服务：悬浮窗留着也不影响主界面操作
            }
        }
    }

    @Override
    protected void onPause() {
        super.onPause();
        // 切出去了（多半是进 MC）：如果玩家开过悬浮窗，在这里重新浮出来
        if (overlayOn && OverlayService.canOverlay(this)) {
            try {
                startForegroundService(new Intent(this, OverlayService.class)
                    .setAction(OverlayService.ACTION_SHOW));
            } catch (Exception ignored) { }
        }
    }

    @Override
    public void onBackPressed() {
        // 服务与引擎继续在后台跑（房里挂着呢）：回桌面不退房
        moveTaskToBack(true);
    }

    @Override
    protected void onDestroy() {
        // 不停服务：引擎生命周期归 VoxLinkService 管
        super.onDestroy();
    }
}
