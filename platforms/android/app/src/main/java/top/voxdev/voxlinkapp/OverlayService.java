package top.voxdev.voxlinkapp;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.graphics.Color;
import android.graphics.PixelFormat;
import android.net.Uri;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.provider.Settings;
import android.text.InputType;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowManager;

import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

/**
 * 游戏内悬浮窗：玩家在 MC（FCL/Pojav 全屏）里**不切换应用**就能建房/加房/看连接地址。
 *
 * 设计要点（这是与"跳转工具"的根本区别）：
 *   - 面板里直接有「建房」「加房」两个快捷操作，就地发起，不需要回主界面；
 *   - 已在房里时显示房号 + 127.0.0.1 地址（可复制） + 离开房间；
 *   - **应用在前台时不显示**，切出（进 MC）才浮出来（Activity onResume/onPause 驱动）；
 *   - 缩小态是贴边小球，松手自动吸附到最近的左右边缘。
 */
public class OverlayService extends Service {
    private static final String TAG = "VoxLinkOverlay";
    private static final String CHANNEL_ID = "overlay";
    private static final int NOTIFY_ID = 2;

    public static final String ACTION_SHOW = "top.voxdev.voxlinkapp.OVERLAY_SHOW";
    public static final String ACTION_HIDE = "top.voxdev.voxlinkapp.OVERLAY_HIDE";
    /** 应用回到前台 → 收起悬浮窗；切到后台（进游戏）→ 显示 */
    public static final String ACTION_SET_FOREGROUND = "top.voxdev.voxlinkapp.OVERLAY_FG";

    private WindowManager wm;
    // 双窗口架构：小球与面板各占一个窗口。
    // 单全屏 root 容器在 TYPE_APPLICATION_OVERLAY 下会与子 View 争抢触摸，
    // 实测小球收不到点击；拆开后每个窗口尺寸等于内容，命中天然正确。
    private LinearLayout bubbleWin;
    private FrameLayout panelWin;
    private LinearLayout bubble;
    private FrameLayout panel;
    private TextView tvRoom, tvState, tvAddr, tvHint;
    private View dot;
    private LinearLayout actionBox;

    private int lastPanelX = -1, lastPanelY = -1;
    private WindowManager.LayoutParams bubbleParams;
    private WindowManager.LayoutParams panelParams;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private boolean expanded = false;
    private boolean attached = false;
    private boolean foreground = false;   // 应用是否在前台（前台时整体隐藏）
    private long foregroundAt = 0;        // 上次"收帘"时刻（防 onPause/onResume 回声）
    private boolean polling = false;

    private int screenW, screenH;
    private int bubbleX, bubbleY;
    /** 小球直径：40dp（48dp 曾被批"还是太大"） */
    private static final int BUBBLE_DP = 40;
    /** 面板宽度 */
    private static final int PANEL_W_DP = 320;
    /** 面板最大高度估算（仅用于未测量时的贴底判断） */
    private static final int PANEL_MAX_H_DP = 420;
    /** 吸附后缩进屏幕的比例：露 1/3、藏 2/3 */
    private static final float HIDE_RATIO = 2f / 3f;
    /** 是否处于"已缩进"状态（此时第一次点击只是弹回完整态） */
    private boolean tucked = false;
    /** 吸边后延迟缩进的定时器 */
    private final Runnable tuckTask = this::tuckToEdge;
    private float downX, downY;
    private int startX, startY;
    private boolean dragging = false;
    /** 小球可视件（圆圈+图标）：缩进只平移它，触摸区保持完整 */
    private View bubbleContent;


    // 快捷操作的对话框（内联在面板里，避免跳转）
    private LinearLayout compose;
    /** 大厅弹窗容器（点「大厅」按钮才显示，不常驻面板） */
    private LinearLayout lobbyHost;
    private ScrollView lobbyScroll;
    private ScrollView lobbyPopup;
    private EditText etName, etPort, etCode, etPw;
    private TextView btnCreate, btnJoin;

    @Override
    public void onCreate() {
        super.onCreate();
        wm = (WindowManager) getSystemService(Context.WINDOW_SERVICE);
        createChannel();
        buildViews();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String action = intent == null ? ACTION_SHOW : intent.getAction();
        if (ACTION_HIDE.equals(action)) {
            detach();
            stopSelf();
            return START_NOT_STICKY;
        }
        if (ACTION_SET_FOREGROUND.equals(action)) {
            // 应用回到前台：降下窗帘（不销毁服务，下次切出去还能立刻浮出来）
            foreground = true;
            if (attached) {
                collapse();
                detach();
            }
            foregroundAt = android.os.SystemClock.elapsedRealtime();
            try {
                startForeground(NOTIFY_ID, buildNotification());
                stopForeground(false);
            } catch (Throwable ignored) { }
            return START_STICKY;
        }
        if (!Settings.canDrawOverlays(this)) {
            Toast.makeText(this, "需要「显示在其他应用上层」权限", Toast.LENGTH_LONG).show();
            stopSelf();
            return START_NOT_STICKY;
        }
        startForeground(NOTIFY_ID, buildNotification());
        if (bubbleWin == null) buildViews();
        // 防抖：onPause→onResume 在 HOME/任务切换时可能连续来回，
        // 若刚被前端收帘（<120ms），这次 SHOW 多半是同一轮切换的回声，忽略。
        long now = android.os.SystemClock.elapsedRealtime();
        if (now - foregroundAt < 120) {
            return START_STICKY;
        }
        foreground = false;
        attach();
        startPolling();
        return START_STICKY;
    }

    /* ---------------- 视图 ---------------- */

    private void buildViews() {
        android.util.DisplayMetrics dm = getResources().getDisplayMetrics();
        screenW = dm.widthPixels;
        screenH = dm.heightPixels;

        buildBubble();
        buildPanel();

        bubbleX = screenW - dp(BUBBLE_DP + 4);
        bubbleY = (int) (screenH * 0.4);

        bubbleParams = new WindowManager.LayoutParams(
            dp(BUBBLE_DP), dp(BUBBLE_DP),
            WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
            WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE
                | WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS,
            PixelFormat.TRANSLUCENT);
        bubbleParams.gravity = Gravity.TOP | Gravity.START;

        panelParams = new WindowManager.LayoutParams(
            dp(300), WindowManager.LayoutParams.WRAP_CONTENT,
            WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
            WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE
                | WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL,
            PixelFormat.TRANSLUCENT);
        panelParams.gravity = Gravity.TOP | Gravity.START;
        // 键盘弹出时窗口上移而不是被压扁：悬浮窗在 MC 上，玩家不能失去提交按钮
        panelParams.softInputMode =
            WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE
                | WindowManager.LayoutParams.SOFT_INPUT_STATE_UNSPECIFIED;
    }

    /** 缩小态：吸附边缘的小球 */
    private void buildBubble() {
        int size = dp(BUBBLE_DP);
        bubble = new LinearLayout(this);
        bubble.setOrientation(LinearLayout.VERTICAL);
        bubble.setGravity(Gravity.CENTER);

        FrameLayout box = new FrameLayout(this);

        ImageView bg = new ImageView(this);
        android.graphics.drawable.GradientDrawable shape = new android.graphics.drawable.GradientDrawable();
        shape.setShape(android.graphics.drawable.GradientDrawable.OVAL);
        shape.setColor(0xF2FFFFFF);
        shape.setStroke(dp(1), 0x1A000000);
        bg.setBackground(shape);
        FrameLayout.LayoutParams bgLp = new FrameLayout.LayoutParams(size, size);
        box.addView(bg, bgLp);

        // 用官方图标 assets 里的 icon.png（打包进 res/drawable 时改名 ic_voxlink）
        ImageView logo = new ImageView(this);
        try {
            logo.setImageResource(getResources().getIdentifier(
                "ic_voxlink", "drawable", getPackageName()));
        } catch (Exception e) {
            logo.setImageResource(android.R.drawable.ic_menu_share);
        }
        int ls = dp(22);
        box.addView(logo, new FrameLayout.LayoutParams(ls, ls, Gravity.CENTER));

        dot = new View(this);
        setDot(0xFF9AA5B1);
        int ds = dp(8);
        FrameLayout.LayoutParams dotLp = new FrameLayout.LayoutParams(ds, ds,
            Gravity.TOP | Gravity.END);
        box.addView(dot, dotLp);

        bubble.addView(box);
        // 必须 clickable：否则窗口内的 View 收不到完整 ACTION_DOWN→UP 序列，
        // 表现就是"球在屏幕上但点了没反应"
        bubble.setClickable(true);
        bubble.setFocusable(false);
        bubbleContent = box;   // 视觉件：缩进时只平移它，外层窗口与触摸区永不移动
        bubbleWin = bubble;    // 小球自己就是一个窗口根视图（触摸挂在这一层）

        bubble.setOnTouchListener((v, e) -> {
            android.util.Log.i(TAG, "bubble touch action=" + e.getAction()
                + " raw=(" + (int) e.getRawX() + "," + (int) e.getRawY() + ")"
                + " tucked=" + tucked + " winXY=" + bubbleParams.x + "," + bubbleParams.y);
            switch (e.getAction()) {
                case MotionEvent.ACTION_DOWN:
                    downX = e.getRawX();
                    downY = e.getRawY();
                    startX = bubbleX;
                    startY = bubbleY;
                    dragging = false;
                    ui.removeCallbacks(tuckTask);   // 玩家碰它了，撤销待执行的缩进
                    cancelBubbleMove();             // 取消在途位移动画，否则会跟玩家抢位置
                    return true;
                case MotionEvent.ACTION_MOVE: {
                    float dx = e.getRawX() - downX;
                    float dy = e.getRawY() - downY;
                    if (Math.abs(dx) > dp(5) || Math.abs(dy) > dp(5)) {
                        if (!dragging) {
                            dragging = true;
                            // 拖动开始时若处于缩进态，先恢复到完整可见（否则手感是从屏幕外拽）
                            if (tucked) {
                                tucked = false;
                                applyBubblePos();
                            }
                        }
                    }
                    if (dragging) {
                        bubbleX = clamp(startX + (int) dx, 0, Math.max(0, screenW - dp(BUBBLE_DP)));
                        bubbleY = clamp(startY + (int) dy, 0, Math.max(0, screenH - dp(BUBBLE_DP)));
                        bubbleParams.x = bubbleX;
                        bubbleParams.y = bubbleY;
                        try {
                            wm.updateViewLayout(bubbleWin, bubbleParams);
                        } catch (Throwable ignored) { }
                    }
                    return true;
                }
                case MotionEvent.ACTION_UP:
                    if (dragging) {
                        snapToEdge(/*scheduleTuck*/ true);   // 松手吸边，1 秒后缩进
                    } else if (tucked) {
                        // 缩进态第一次点击：弹回完整小球浮在边缘（不展开），
                        // 但和吸边一样，1 秒后重新缩回去（否则会一直挡着游戏画面）
                        tucked = false;
                        bounce();
                        snapToEdge(/*scheduleTuck*/ true);
                    } else {
                        expand();
                    }
                    return true;
            }
            return false;
        });
    }

    /** 展开态：面板（含就地建房/加房） */
    private void buildPanel() {
        panel = new FrameLayout(this);
        panelWin = panel;   // 面板自身即窗口根视图（见 panelParams）
        android.graphics.drawable.GradientDrawable ps = new android.graphics.drawable.GradientDrawable();
        ps.setShape(android.graphics.drawable.GradientDrawable.RECTANGLE);
        ps.setCornerRadius(dp(16));
        ps.setColor(0xF7FFFFFF);
        ps.setStroke(dp(1), 0x1A000000);
        panel.setBackground(ps);
        // 面板默认"在窗口外"（未 addView），不需要 setVisibility

        ScrollView scroll = new ScrollView(this);
        scroll.setFillViewport(true);
        panel.addView(scroll, new FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT));

        LinearLayout col = new LinearLayout(this);
        col.setOrientation(LinearLayout.VERTICAL);
        int pad = dp(14);
        col.setPadding(pad, dp(10), pad, pad);
        scroll.addView(col);

        // 标题行 + 收起
        LinearLayout titleRow = new LinearLayout(this);
        titleRow.setOrientation(LinearLayout.HORIZONTAL);
        titleRow.setGravity(Gravity.CENTER_VERTICAL);

        tvRoom = new TextView(this);
        tvRoom.setTextSize(TypedValue.COMPLEX_UNIT_SP, 18);
        tvRoom.setTextColor(0xFF1C2733);
        tvRoom.setTypeface(android.graphics.Typeface.DEFAULT_BOLD);
        tvRoom.setText("VoxLink");
        titleRow.addView(tvRoom, new LinearLayout.LayoutParams(0,
            LinearLayout.LayoutParams.WRAP_CONTENT, 1f));

        TextView btnCollapse = new TextView(this);
        btnCollapse.setText("收起");
        btnCollapse.setTextSize(TypedValue.COMPLEX_UNIT_SP, 12);
        btnCollapse.setTextColor(0xFF5C6B7A);
        btnCollapse.setPadding(dp(10), dp(6), 0, dp(6));
        btnCollapse.setOnClickListener(v -> collapse());
        titleRow.addView(btnCollapse);
        col.addView(titleRow);

        tvState = new TextView(this);
        tvState.setTextSize(TypedValue.COMPLEX_UNIT_SP, 13);
        tvState.setTextColor(0xFF5C6B7A);
        tvState.setText("正在读取…");
        LinearLayout.LayoutParams stLp = new LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT);
        stLp.topMargin = dp(4);
        col.addView(tvState, stLp);

        // 地址（只在已连通时有内容，可点复制）
        tvAddr = new TextView(this);
        tvAddr.setTextSize(TypedValue.COMPLEX_UNIT_SP, 15);
        tvAddr.setTextColor(0xFF2A57B8);
        tvAddr.setTypeface(android.graphics.Typeface.MONOSPACE);
        tvAddr.setGravity(Gravity.CENTER);
        tvAddr.setPadding(dp(8), dp(10), dp(8), dp(10));
        android.graphics.drawable.GradientDrawable as = new android.graphics.drawable.GradientDrawable();
        as.setShape(android.graphics.drawable.GradientDrawable.RECTANGLE);
        as.setCornerRadius(dp(10));
        as.setColor(0xFFEAF0FB);
        tvAddr.setBackground(as);
        tvAddr.setVisibility(View.GONE);
        LinearLayout.LayoutParams asLp = new LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT);
        asLp.topMargin = dp(10);
        col.addView(tvAddr, asLp);

        // ---- 就地操作区：无房时是「建房 / 加房」，有房时是「离开房间」 ----
        // 具体内容由 rebuildActions() 按会话状态生成（见 refresh）。
        actionBox = new LinearLayout(this);
        actionBox.setOrientation(LinearLayout.VERTICAL);
        LinearLayout.LayoutParams abLp = new LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT);
        abLp.topMargin = dp(10);
        col.addView(actionBox, abLp);

        // 大厅弹窗容器：默认隐藏；点「大厅」按钮才填入房间列表
        lobbyHost = new LinearLayout(this);
        lobbyHost.setOrientation(LinearLayout.VERTICAL);
        lobbyHost.setVisibility(View.GONE);
        LinearLayout.LayoutParams lbLp = new LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT);
        lbLp.topMargin = dp(10);
        col.addView(lobbyHost, lbLp);

        // 提示行（建房/加房失败原因），常驻，由 rebuildActions 放回 actionBox
        tvHint = new TextView(this);
        tvHint.setTextSize(TypedValue.COMPLEX_UNIT_SP, 11);
        tvHint.setTextColor(0xFFDC2626);
        tvHint.setPadding(dp(2), dp(6), 0, 0);
        tvHint.setVisibility(View.GONE);
    }

    private EditText makeInput(String hint, int type) {
        EditText e = new EditText(this);
        e.setHint(hint);
        e.setInputType(type);
        e.setTextSize(TypedValue.COMPLEX_UNIT_SP, 15);
        e.setSingleLine(true);
        android.graphics.drawable.GradientDrawable s = new android.graphics.drawable.GradientDrawable();
        s.setShape(android.graphics.drawable.GradientDrawable.RECTANGLE);
        s.setCornerRadius(dp(8));
        s.setColor(0xFFF2F5FA);
        s.setStroke(dp(1), 0xFFDDE5EC);
        e.setBackground(s);
        e.setPadding(dp(12), dp(11), dp(12), dp(11));
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT);
        lp.bottomMargin = dp(6);
        e.setLayoutParams(lp);
        return e;
    }

    private TextView makeButton(String text, int bg, int fg) {
        return makeButton(text, bg, fg, 0);
    }

    private TextView makeButton(String text, int bg, int fg, int stroke) {
        TextView t = new TextView(this);
        t.setText(text);
        // 15sp + 左右 10dp 内边距：避免"字缩在扁条中间"的局促感（曾配 13sp/44dp 被批压得扁）
        t.setTextSize(TypedValue.COMPLEX_UNIT_SP, 15);
        t.setPadding(dp(10), 0, dp(10), 0);
        t.setGravity(Gravity.CENTER);
        t.setTextColor(fg);
        t.setClickable(true);
        android.graphics.drawable.GradientDrawable s = new android.graphics.drawable.GradientDrawable();
        s.setShape(android.graphics.drawable.GradientDrawable.RECTANGLE);
        s.setCornerRadius(dp(10));
        s.setColor(bg);
        if (stroke != 0) s.setStroke(dp(1), stroke);
        t.setBackground(s);
        return t;
    }

    /* ---------------- 交互 ---------------- */

    private void expand() {
        expanded = true;
        positionPanel();
        if (attached) {
            try { wm.removeView(bubbleWin); } catch (Throwable ignored) { }
        }
        try {
            if (panelWin.getParent() == null) {
                // 入场：透明度 0→1 + 从下方 12dp 滑入，250ms Decelerate（Material 节奏）
                panelWin.setAlpha(0f);
                panelWin.setTranslationY(dp(12));
                wm.addView(panelWin, panelParams);
                panelWin.animate().alpha(1f).translationY(0f)
                    .setDuration(250)
                    .setInterpolator(new android.view.animation.DecelerateInterpolator())
                    .start();
            } else {
                panelWin.animate().alpha(1f).translationY(0f).setDuration(250).start();
            }
        } catch (Throwable e) {
            android.util.Log.e(TAG, "panel addView failed: " + e, e);
        }
        refresh();
    }

    private void collapse() {
        // 出场：透明度 1→0 + 下移 8dp，200ms，动画结束再真正移除窗口
        // （直接 removeView 会"啪"一下消失，缺少收尾感）
        if (panelWin != null && panelWin.getParent() != null) {
            panelWin.animate().alpha(0f).translationY(dp(8))
                .setDuration(200)
                .setInterpolator(new android.view.animation.AccelerateInterpolator())
                .withEndAction(() -> {
                    expanded = false;
                    if (compose != null) compose.setVisibility(View.GONE);
                    setFocusable(false);
                    if (tvHint != null) tvHint.setVisibility(View.GONE);
                    if (attached) {
                        try { wm.removeView(panelWin); } catch (Throwable ignored) { }
                        try {
                            if (bubbleWin.getParent() == null) {
                                wm.addView(bubbleWin, bubbleParams);
                                applyBubblePos();
                                // 小球回场：缩放 0.9→1 + 透明度 0→1
                                bubbleWin.setAlpha(0f);
                                bubbleWin.setScaleX(0.9f);
                                bubbleWin.setScaleY(0.9f);
                                bubbleWin.animate().alpha(1f).scaleX(1f).scaleY(1f)
                                    .setDuration(180)
                                    .setInterpolator(new android.view.animation.DecelerateInterpolator())
                                    .start();
                            }
                        } catch (Throwable ignored) { }
                    }
                }).start();
        } else {
            expanded = false;
            if (compose != null) compose.setVisibility(View.GONE);
            setFocusable(false);
            if (tvHint != null) tvHint.setVisibility(View.GONE);
        }
    }

    private void showCompose(boolean create) {
        hideLobbyPopup();   // 建房/加房表单与大厅列表互斥，避免面板同时挤两块
        compose.setVisibility(View.VISIBLE);
        tvHint.setVisibility(View.GONE);
        // 输入需要键盘：悬浮窗默认 FLAG_NOT_FOCUSABLE 无法弹输入法，
        // 这里临时切成可聚焦（会消费返回键，所以收起时立刻换回来）
        setFocusable(true);
        if (create) {
            etName.setVisibility(View.VISIBLE);
            etPort.setVisibility(View.VISIBLE);
            etCode.setVisibility(View.GONE);
            btnCreate.setVisibility(View.VISIBLE);
            btnJoin.setVisibility(View.GONE);
            etPort.setText(String.valueOf(lastHostPort));
            etName.requestFocus();
        } else {
            etName.setVisibility(View.GONE);
            etPort.setVisibility(View.GONE);
            etCode.setVisibility(View.VISIBLE);
            btnCreate.setVisibility(View.GONE);
            btnJoin.setVisibility(View.VISIBLE);
            etCode.requestFocus();
        }
        positionPanel();
    }

    /** 切换窗口可聚焦性（输入法需要）；收起/切走时务必回到不可聚焦，避免抢走游戏按键 */
    private void setFocusable(boolean focusable) {
        if (panelParams == null || !attached || panelWin == null) return;
        int base = WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL
            | WindowManager.LayoutParams.FLAG_ALT_FOCUSABLE_IM;
        panelParams.flags = focusable ? base
            : (base | WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE);
        try {
            wm.updateViewLayout(panelWin, panelParams);
        } catch (Throwable ignored) { }
    }

    private static final int RID_QUICK = 1001;
    private static final int RID_LEAVE = 1002;
    private int actionsBuilt = 0;   // 0 = 尚未构建；用于首帧渲染

    private int lastHostPort = 25565;

    /* ---------------- 快捷操作：就地建房 / 加房 ---------------- */

    private void doCreate() {
        String name = etName.getText().toString().trim();
        int port;
        try {
            port = Integer.parseInt(etPort.getText().toString().trim());
        } catch (Exception e) {
            hint("端口要填数字");
            return;
        }
        if (name.isEmpty()) { hint("先填房间名"); return; }
        if (port < 1024 || port > 65535) { hint("端口超出范围"); return; }
        lastHostPort = port;
        hint("");
        btnCreate.setEnabled(false);
        btnCreate.setText("建房中…");
        OverlayApi.post(this, "CreateRoom", buildCreateBody(name, port), env -> {
            btnCreate.setEnabled(true);
            btnCreate.setText("立即建房");
            if (env == null) {
                // env==null 有两种：网络失败 或 后端返回 ok:false（后者在 OverlayApi 里被吞了）
                hint("建房失败：端口是否已开放？或该端口没有 MC 在监听");
                return;
            }
            String code = OverlayApi.str(OverlayApi.obj(env, "room"), "code");
            hint("");
            Toast.makeText(this, "房间已创建 " + code, Toast.LENGTH_SHORT).show();
            refresh();
        });
    }

    private String buildCreateBody(String name, int port) {
        org.json.JSONObject o = new org.json.JSONObject();
        try {
            o.put("name", name);
            o.put("hostPort", port);
            o.put("password", etPw.getText().toString().trim());
            o.put("category", "other");
            o.put("loader", "unknown");
            o.put("gameVersion", "unknown");
            o.put("visible", true);
        } catch (Exception ignored) { }
        return o.toString();
    }

    private void doJoin() {
        String code = etCode.getText().toString().trim().toUpperCase();
        if (code.isEmpty()) { hint("先填房号"); return; }
        hint("");
        btnJoin.setEnabled(false);
        btnJoin.setText("加入中…");
        org.json.JSONObject o = new org.json.JSONObject();
        try {
            o.put("code", code);
            o.put("password", etPw.getText().toString().trim());
        } catch (Exception ignored) { }
        OverlayApi.post(this, "JoinRoom", o.toString(), env -> {
            btnJoin.setEnabled(true);
            btnJoin.setText("立即加入");
            if (env == null) {
                hint("加入失败：房号或密码不对，或房间已满");
                return;
            }
            hint("");
            Toast.makeText(this, "已加入 " + code, Toast.LENGTH_SHORT).show();
            refresh();
        });
    }

    private void hint(String msg) {
        if (tvHint == null) return;
        if (msg == null || msg.isEmpty()) {
            tvHint.setVisibility(View.GONE);
        } else {
            tvHint.setText(msg);
            tvHint.setVisibility(View.VISIBLE);
        }
        positionPanel();
    }

    /* ---------------- 落位 ---------------- */

    /**
     * 把 bubbleX/bubbleY 写进窗口。
     *
     * 缩进态（tucked）时靠边的那一侧会被推到屏幕外 2/3，只留 1/3 露出来：
     * 贴左侧 → x = -2/3·D；贴右侧 → x = screenW - 1/3·D。
     * 用动画过渡而不是瞬移，才有"滑回边缘"的手感。
     */
    private void applyBubblePos() {
        applyBubblePos(true);
    }

    /**
     * 唯一的位置真源就是 bubbleX/bubbleY，直接写进窗口。
     *
     * 刻意不使用任何 View translation：窗口位移 + 内容平移叠加会让坐标系错乱
     * （拖出屏幕消失、视觉上像多了个边框）。缩进也只移动窗口本身。
     */
    /**
     * 位置真源 = bubbleX/bubbleY（窗口坐标），永远夹在屏幕内 → 触摸区永远完整。
     * 缩进只是把**内层视觉件**平移出去（外层窗口与 touch 监听不动），
     * 这样"看起来藏了 2/3"但点到露出的那一小片（甚至原位置的整圆）都还有效。
     */
    private void applyBubblePos(boolean animate) {
        if (bubbleParams == null) return;
        int oldX = bubbleParams.x;
        bubbleParams.x = bubbleX;
        bubbleParams.y = bubbleY;

        int shift = 0;
        if (tucked) {
            boolean leftSide = bubbleX + dp(BUBBLE_DP) / 2 < screenW / 2;
            shift = leftSide ? -(int) (dp(BUBBLE_DP) * HIDE_RATIO)
                             : (int) (dp(BUBBLE_DP) * HIDE_RATIO);
        }
        if (!attached) {
            if (bubbleContent != null) bubbleContent.setTranslationX(shift);
            return;
        }
        try {
            if (animate && oldX != bubbleX) {
                animateBubbleX(oldX, bubbleX);
            } else {
                wm.updateViewLayout(bubbleWin, bubbleParams);
            }
            if (bubbleContent != null) {
                if (animate) {
                    bubbleContent.animate().translationX(shift).setDuration(220)
                        .setInterpolator(new android.view.animation.DecelerateInterpolator())
                        .start();
                } else {
                    bubbleContent.setTranslationX(shift);
                }
            }
        } catch (Throwable ignored) { }
    }

    /** 位移动画代际：拖动开始时自增，旧动画帧发现代际变了就停 */
    private int bubbleMoveToken = 0;

    private void cancelBubbleMove() {
        bubbleMoveToken++;
        ui.removeCallbacksAndMessages(MOVE_TAG);
    }

    private static final Object MOVE_TAG = new Object();

    /** 逐帧推移窗口 x（ViewPropertyAnimator 不作用于 WindowManager 布局参数） */
    private void animateBubbleX(int from, int to) {
        final int token = ++bubbleMoveToken;
        final int dur = 220;
        final long t0 = android.os.SystemClock.elapsedRealtime();
        final android.view.animation.Interpolator ease =
            new android.view.animation.DecelerateInterpolator();
        final Runnable step = new Runnable() {
            @Override
            public void run() {
                if (token != bubbleMoveToken) return;   // 已被拖动/新动画取代：立刻停
                long el = android.os.SystemClock.elapsedRealtime() - t0;
                float f = el >= dur ? 1f : ease.getInterpolation(el / (float) dur);
                bubbleParams.x = from + (int) ((to - from) * f);
                try {
                    if (bubbleWin != null && bubbleWin.getParent() != null) {
                        wm.updateViewLayout(bubbleWin, bubbleParams);
                    }
                } catch (Throwable ignored) { }
                if (el < dur) ui.postDelayed(this, 16);
            }
        };
        ui.post(step);
    }

    /**
     * 松手吸附到最近的左右边缘。
     * scheduleTuck=true 时：1 秒不动就把小球缩进屏幕 2/3（玩家在游戏里不该被常驻遮挡）。
     */
    private void snapToEdge(boolean scheduleTuck) {
        int size = dp(BUBBLE_DP);
        int margin = dp(4);
        boolean toLeft = bubbleX + size / 2 < screenW / 2;
        // 吸边时先把 tucked 复位成"完整可见"，动画到边缘
        tucked = false;
        bubbleX = toLeft ? margin : screenW - size - margin;
        applyBubblePos(true);
        if (expanded) positionPanel();
        ui.removeCallbacks(tuckTask);
        if (scheduleTuck) {
            ui.postDelayed(tuckTask, 1000);   // 1 秒后缩进（用户给的规则）
        }
    }

    /** 缩进到屏幕边缘：只露 1/3 */
    private void tuckToEdge() {
        if (!attached || expanded) return;
        tucked = true;
        applyBubblePos(true);
    }

    /** 弹回时给一点缩放，让"从屏幕外回来"有被唤醒的反馈 */
    private void bounce() {
        if (bubbleWin == null) return;
        bubbleWin.setScaleX(1.12f);
        bubbleWin.setScaleY(1.12f);
        bubbleWin.animate().scaleX(1f).scaleY(1f)
            .setDuration(220)
            .setInterpolator(new android.view.animation.OvershootInterpolator(1.6f))
            .start();
    }

    /**
     * 面板落位：**顶端锚点固定**，向下展开。
     *
     * 之前用"面板垂直居中于小球"（y = 球心 - 高度/2），三个子面板高度各不相同，
     * 一切换 建房/加房/大厅 整块窗口就上下跳一次，观感极差。
     * 现在 y 只由小球位置决定，与面板内容高度完全无关 → 切换时只有底部在变。
     */
    private void positionPanel() {
        if (panel == null) return;
        int margin = dp(8);
        int d = dp(BUBBLE_DP);
        int panelW = Math.min(dp(PANEL_W_DP), screenW - margin * 2);

        int x;
        boolean onLeft = bubbleX + d / 2 < screenW / 2;
        x = onLeft ? bubbleX : bubbleX + d - panelW;
        if (x < margin) x = margin;
        if (x + panelW > screenW - margin) x = screenW - margin - panelW;
        // 固定横向锚点：贴边那一侧对齐，另一侧随面板宽度变化（不随高度变）
        lastPanelX = x;

        // 纵向：顶端对齐小球顶端，面板向下长；贴底时上翻（但上翻基线也只由小球决定）
        int y = bubbleY;
        int panelH = panel.getMeasuredHeight();
        if (panelH <= 0) panelH = dp(PANEL_MAX_H_DP);
        if (y + panelH > screenH - margin) {
            y = screenH - margin - panelH;
            if (y < margin) y = margin;
        }
        lastPanelY = y;

        panelParams.width = panelW;
        if (panelParams.x != x || panelParams.y != y) {
            panelParams.x = x;
            panelParams.y = y;
            if (attached && panelWin != null && panelWin.getParent() != null) {
                try {
                    wm.updateViewLayout(panelWin, panelParams);
                } catch (Throwable ignored) { }
            }
        }
    }

    private boolean hit(View v, float x, float y) {
        if (v == null || v.getVisibility() != View.VISIBLE) return false;
        int[] loc = new int[2];
        v.getLocationInWindow(loc);
        return x >= loc[0] && x <= loc[0] + v.getWidth()
            && y >= loc[1] && y <= loc[1] + v.getHeight();
    }

    /* ---------------- 附加 / 移除 ---------------- */

    private void attach() {
        if (attached) return;
        try {
            bubbleParams.x = bubbleX;
            bubbleParams.y = bubbleY;
            wm.addView(bubbleWin, bubbleParams);
            attached = true;
            android.util.Log.i(TAG, "overlay attached");
            // 首次出现 1 秒后自动缩进到屏幕边缘（玩家在游戏里不该被常驻遮挡）
            ui.removeCallbacks(tuckTask);
            ui.postDelayed(tuckTask, 1000);
            if (expanded) {
                wm.addView(panelWin, panelParams);
            }
        } catch (Throwable e) {
            android.util.Log.e(TAG, "addView failed: " + e, e);
            attached = false;
        }
    }

    private void detach() {
        if (attached) {
            try { wm.removeView(panelWin); } catch (Throwable ignored) { }
            try { wm.removeView(bubbleWin); } catch (Throwable ignored) { }
            attached = false;
        }
    }

    /* ---------------- 状态刷新 ---------------- */

    private void startPolling() {
        if (polling) return;
        polling = true;
        ui.post(refreshTask);
    }

    private final Runnable refreshTask = new Runnable() {
        @Override
        public void run() {
            if (attached) {
                refresh();
                ui.postDelayed(this, expanded ? 1200 : 2500);
            } else {
                ui.postDelayed(this, 2500);
            }
        }
    };

    private static final int RID_LEAVE_BTN = 1003;

    private void refresh() {
        OverlayApi.post(this, "GetSessionState", "{}", sess -> {
            String state = OverlayApi.str(sess, "state");
            String code = OverlayApi.str(OverlayApi.obj(sess, "room"), "code");
            boolean inRoom = !("idle".equals(state) || state.isEmpty());

            if (inRoom) {
                boolean host = "hosting".equals(state);
                tvRoom.setText((code.isEmpty() ? "—" : code) + (host ? " · 房主" : " · 房客"));
                tvState.setText(host ? "等好友加入 · 把房号发给他们" : "已加入房间");
                setDot(0xFF16A34A);
            } else {
                tvRoom.setText("VoxLink");
                tvState.setText("未在房间 · 可直接建房或加房");
                tvAddr.setVisibility(View.GONE);
                setDot(0xFF9AA5B1);
            }
            // 只在"是否在房"翻转时重建操作区：否则轮询会把玩家正在填的表单清空
            boolean wasInRoom = actionBox.getTag() != null && (Boolean) actionBox.getTag();
            if (actionsBuilt == 0 || wasInRoom != inRoom) {
                actionBox.setTag(inRoom);
                rebuildActions(inRoom);
                actionsBuilt++;
            }
            if (expanded) positionPanel();
        });
        // 地址：只在连通后才有
        OverlayApi.post(this, "GetConnState", "{}", conn -> {
            String addr = OverlayApi.str(conn, "address");
            String st = OverlayApi.str(conn, "status");
            if ("success".equals(st) && !addr.isEmpty()) {
                tvAddr.setText(addr + "  点按复制");
                tvAddr.setVisibility(View.VISIBLE);
                tvAddr.setOnClickListener(v -> copy(addr));
                setDot(0xFF16A34A);
            } else if ("trying".equals(st)) {
                tvAddr.setText("连接中 " + phaseLabel(OverlayApi.str(conn, "phase")));
                tvAddr.setVisibility(View.VISIBLE);
                tvAddr.setOnClickListener(null);
                setDot(0xFFD97706);
            } else if ("failed".equals(st)) {
                tvAddr.setText("连接失败 · 打开应用看详情");
                tvAddr.setVisibility(View.VISIBLE);
                setDot(0xFFDC2626);
            }
        });
    }

    /** 重建操作区：有房 → 离开房间；无房 → 建房/加房 + 大厅房间列表 */
    private void rebuildActions(boolean inRoom) {
        actionBox.removeAllViews();
        actionBox.addView(tvHint);

        if (inRoom) {
            TextView leave = makeButton("离开房间", 0x00000000, 0xFFDC2626, 0xFFDC2626);
            leave.setId(RID_LEAVE);
            leave.setOnClickListener(v -> leaveRoom());
            actionBox.addView(leave, 0, new LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, dp(46)));
            return;
        }

        // 三个入口是平级的（建房 / 加房 / 大厅）：等分 1:1:1。
        // 之前做成 2:1 主次是被否掉的——玩家在游戏里想"看看有没有房可进"
        // 和"自己开一间"同样常见，把大厅挤成一行小链接等于降级它。
        LinearLayout quick = new LinearLayout(this);
        quick.setOrientation(LinearLayout.HORIZONTAL);
        quick.setId(RID_QUICK);

        TextView bCreate = makeButton("建房", 0xFF2A57B8, Color.WHITE);
        bCreate.setOnClickListener(v -> showCompose(true));
        TextView bJoin = makeButton("加房", 0x00000000, 0xFF2A57B8, 0xFF2A57B8);
        bJoin.setOnClickListener(v -> showCompose(false));
        TextView bLobby = makeButton("大厅", 0xFFF2F5FA, 0xFF5C6B7A);
        bLobby.setOnClickListener(v -> showLobbyPopup());

        // 三个入口平级、等分 1:1:1，46dp 高配 15sp（比例 ≈ 2.9:1，饱满而不臃肿）
        LinearLayout.LayoutParams q1 = new LinearLayout.LayoutParams(0, dp(46), 1f);
        q1.rightMargin = dp(8);
        LinearLayout.LayoutParams q2 = new LinearLayout.LayoutParams(0, dp(46), 1f);
        q2.rightMargin = dp(8);
        quick.addView(bCreate, q1);
        quick.addView(bJoin, q2);
        quick.addView(bLobby, new LinearLayout.LayoutParams(0, dp(46), 1f));

        actionBox.addView(quick, 0);
        ensureCompose();
        actionBox.addView(compose);
        compose.setVisibility(View.GONE);
        // 大厅不再是常驻列表（面板太长）：点「大厅」按钮弹出列表
    }

    /** 大厅弹窗：列出房间，点条目直接加入（面板里不常驻，避免撑长） */
    private void showLobbyPopup() {
        LinearLayout box = buildRoomList();
        lobbyScroll = new ScrollView(this);
        lobbyScroll.setVerticalScrollBarEnabled(false);
        lobbyScroll.addView(box);
        lobbyPopup = lobbyScroll;
        lobbyHost.removeAllViews();
        lobbyHost.addView(lobbyScroll);
        lobbyHost.setVisibility(View.VISIBLE);
        compose.setVisibility(View.GONE);
        positionPanel();
    }

    private void hideLobbyPopup() {
        if (lobbyHost != null) lobbyHost.setVisibility(View.GONE);
        positionPanel();
    }

    /** 悬浮窗内的大厅列表：拉前 6 间房，点一下就加入 */
    private LinearLayout buildRoomList() {
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT);
        lp.topMargin = dp(12);
        box.setLayoutParams(lp);

        LinearLayout head = new LinearLayout(this);
        head.setOrientation(LinearLayout.HORIZONTAL);
        head.setGravity(Gravity.CENTER_VERTICAL);
        TextView title = new TextView(this);
        title.setText("大厅");
        title.setTextSize(TypedValue.COMPLEX_UNIT_SP, 13);
        title.setTextColor(0xFF1C2733);
        title.setTypeface(android.graphics.Typeface.DEFAULT_BOLD);
        head.addView(title, new LinearLayout.LayoutParams(0,
            LinearLayout.LayoutParams.WRAP_CONTENT, 1f));

        TextView refresh = new TextView(this);
        refresh.setText("刷新");
        refresh.setTextSize(TypedValue.COMPLEX_UNIT_SP, 11);
        refresh.setTextColor(0xFF2A57B8);
        refresh.setPadding(dp(8), dp(4), 0, dp(4));
        head.addView(refresh);
        box.addView(head);

        final LinearLayout list = new LinearLayout(this);
        list.setOrientation(LinearLayout.VERTICAL);
        // 限高 + 滚动：房间多时面板不能无限长（会把提交按钮顶出屏幕）
        ScrollView listScroll = new ScrollView(this);
        listScroll.setVerticalScrollBarEnabled(false);
        LinearLayout.LayoutParams lLp = new LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, dp(190));
        lLp.topMargin = dp(6);
        listScroll.addView(list);
        box.addView(listScroll, lLp);

        final Runnable load = () -> {
            list.removeAllViews();
            TextView loading = new TextView(OverlayService.this);
            loading.setText("正在加载房间…");
            loading.setTextSize(TypedValue.COMPLEX_UNIT_SP, 11);
            loading.setTextColor(0xFF8A96A3);
            loading.setPadding(dp(2), dp(6), 0, dp(6));
            list.addView(loading);

            OverlayApi.post(OverlayService.this, "ListRooms",
                "{\"page\":1,\"size\":6}", env -> {
                    list.removeAllViews();
                    org.json.JSONArray arr = env == null ? null : env.optJSONArray("rooms");
                    if (arr == null && env != null) arr = env.optJSONArray("list");
                    if (arr == null || arr.length() == 0) {
                        TextView empty = new TextView(OverlayService.this);
                        empty.setText("暂时没有房间");
                        empty.setTextSize(TypedValue.COMPLEX_UNIT_SP, 11);
                        empty.setTextColor(0xFF8A96A3);
                        empty.setPadding(dp(2), dp(6), 0, dp(6));
                        list.addView(empty);
                        if (expanded) positionPanel();
                        return;
                    }
                    for (int i = 0; i < arr.length(); i++) {
                        org.json.JSONObject r = arr.optJSONObject(i);
                        if (r == null) continue;
                        list.addView(buildRoomRow(r));
                    }
                    if (expanded) positionPanel();
                });
        };
        refresh.setOnClickListener(v -> v.animate().alpha(0.4f).setDuration(120)
            .withEndAction(() -> {
                v.animate().alpha(1f).setDuration(160).start();
                load.run();
            }).start());
        load.run();
        return box;
    }

    /** 一行房间：房名 · 人数 · [加入] */
    private View buildRoomRow(org.json.JSONObject r) {
        String code = r.optString("code", "");
        String name = r.optString("name", "");
        int cur = r.optInt("currentPlayers", 0);
        int max = r.optInt("maxPlayers", 0);
        boolean hasPw = r.optBoolean("hasPassword", false);

        LinearLayout wrap = new LinearLayout(this);
        wrap.setOrientation(LinearLayout.VERTICAL);

        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setPadding(dp(2), dp(7), dp(2), dp(7));

        String label = name.isEmpty() ? code : name;
        if (label.length() > 9) label = label.substring(0, 9) + "…";
        TextView tv = new TextView(this);
        tv.setText(label + (hasPw ? " [锁]" : ""));
        tv.setTextSize(TypedValue.COMPLEX_UNIT_SP, 14);
        tv.setTextColor(0xFF1C2733);
        tv.setSingleLine(true);
        row.addView(tv, new LinearLayout.LayoutParams(0,
            LinearLayout.LayoutParams.WRAP_CONTENT, 1f));

        TextView cnt = new TextView(this);
        cnt.setText(cur + "/" + max);
        cnt.setTextSize(TypedValue.COMPLEX_UNIT_SP, 12);
        cnt.setTextColor(0xFF8A96A3);
        cnt.setPadding(0, 0, dp(8), 0);
        row.addView(cnt);

        TextView join = makeButton("加入", 0xFFEAF0FB, 0xFF2A57B8);
        join.setTextSize(TypedValue.COMPLEX_UNIT_SP, 13);
        join.setOnClickListener(v -> {
            v.animate().scaleX(0.94f).scaleY(0.94f).setDuration(90).withEndAction(() ->
                v.animate().scaleX(1f).scaleY(1f).setDuration(120).start()).start();
            joinRoomByCode(code);
        });
        row.addView(join, new LinearLayout.LayoutParams(dp(64), dp(34)));
        wrap.addView(row);

        // 分隔线：行与行要有边界感，否则整块糊成一团
        View divider = new View(this);
        divider.setBackgroundColor(0xFFEDF1F6);
        wrap.addView(divider, new LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, dp(1)));
        return wrap;
    }

    /** 大厅一键加入 */
    private void joinRoomByCode(String code) {
        hint("");
        org.json.JSONObject o = new org.json.JSONObject();
        try { o.put("code", code); } catch (Exception ignored) { }
        OverlayApi.post(this, "JoinRoom", o.toString(), env -> {
            if (env != null) {
                Toast.makeText(this, "已加入 " + code, Toast.LENGTH_SHORT).show();
                refresh();
            } else {
                hint("加入失败 · 该房间可能需要密码，用「加房」填密码试试");
            }
        });
    }

    /** 懒构建内联表单（只建一次，字段复用） */
    private void ensureCompose() {
        if (compose != null && compose.getParent() == actionBox) return;
        compose = new LinearLayout(this);
        compose.setOrientation(LinearLayout.VERTICAL);
        compose.setVisibility(View.GONE);

        etName = makeInput("房间名（如：小明的大厅）", InputType.TYPE_CLASS_TEXT);
        etPort = makeInput("本地端口（25565）", InputType.TYPE_CLASS_NUMBER);
        etPort.setText(String.valueOf(lastHostPort));
        etCode = makeInput("房号或互通码", InputType.TYPE_CLASS_TEXT |
            InputType.TYPE_TEXT_FLAG_CAP_CHARACTERS);
        etPw = makeInput("密码（可空）", InputType.TYPE_CLASS_TEXT |
            InputType.TYPE_TEXT_VARIATION_PASSWORD);

        btnCreate = makeButton("立即建房", 0xFF2A57B8, Color.WHITE);
        btnCreate.setOnClickListener(v -> doCreate());
        btnJoin = makeButton("立即加入", 0xFF2A57B8, Color.WHITE);
        btnJoin.setOnClickListener(v -> doJoin());

        compose.addView(etName);
        compose.addView(etCode);
        compose.addView(etPort);
        compose.addView(etPw);
        compose.addView(btnCreate);
        compose.addView(btnJoin);
    }

    private void copy(String text) {
        try {
            android.content.ClipboardManager cm =
                (android.content.ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
            cm.setPrimaryClip(android.content.ClipData.newPlainText("VoxLink 地址", text));
            Toast.makeText(this, "已复制 " + text, Toast.LENGTH_SHORT).show();
        } catch (Exception ignored) { }
    }

    private void leaveRoom() {
        OverlayApi.post(this, "LeaveRoom", "{}", env -> {
            Toast.makeText(this, "已离开房间", Toast.LENGTH_SHORT).show();
            refresh();
        });
    }

    private String phaseLabel(String phase) {
        if (phase == null) return "";
        switch (phase) {
            case "p2p": return "P2P";
            case "direct": return "直连";
            case "prelay": return "玩家中继";
            case "turn": return "TURN";
            case "fed": return "互通";
            default: return phase;
        }
    }

    private void setDot(int color) {
        if (dot == null) return;
        android.graphics.drawable.GradientDrawable s = new android.graphics.drawable.GradientDrawable();
        s.setShape(android.graphics.drawable.GradientDrawable.OVAL);
        s.setColor(color);
        dot.setBackground(s);
    }

    /* ---------------- 通知等 ---------------- */

    private int dp(int v) {
        return (int) (v * getResources().getDisplayMetrics().density);
    }

    private int clamp(int v, int lo, int hi) {
        return v < lo ? lo : (v > hi ? hi : v);
    }

    private void createChannel() {
        NotificationManager nm = getSystemService(NotificationManager.class);
        if (nm != null) {
            NotificationChannel ch = new NotificationChannel(CHANNEL_ID,
                getString(R.string.notif_overlay), NotificationManager.IMPORTANCE_MIN);
            nm.createNotificationChannel(ch);
        }
    }

    private Notification buildNotification() {
        Intent open = new Intent(this, MainActivity.class).setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP);
        PendingIntent pi = PendingIntent.getActivity(this, 0, open,
            PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        return new Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.notif_overlay))
            .setContentText("游戏内可直接建房/加房")
            .setSmallIcon(R.drawable.ic_notify)
            .setContentIntent(pi)
            .setOngoing(true)
            .build();
    }

    @Override
    public void onDestroy() {
        ui.removeCallbacks(refreshTask);
        detach();
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    public static boolean canOverlay(Context ctx) {
        return Settings.canDrawOverlays(ctx);
    }

    public static void requestOverlay(Context ctx) {
        try {
            ctx.startActivity(new Intent(Settings.ACTION_MANAGE_OVERLAY_PERMISSION,
                Uri.parse("package:" + ctx.getPackageName()))
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        } catch (Exception e) {
            try {
                ctx.startActivity(new Intent(Settings.ACTION_MANAGE_OVERLAY_PERMISSION)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            } catch (Exception ignored) { }
        }
    }
}
