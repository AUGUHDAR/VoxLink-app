package top.voxdev.voxlinkapp

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.graphics.PixelFormat
import android.graphics.Typeface
import android.net.Uri
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.provider.Settings
import android.text.Editable
import android.text.InputType
import android.text.TextWatcher
import android.util.Log
import android.util.TypedValue
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.WindowManager
import android.view.animation.AccelerateInterpolator
import android.view.animation.DecelerateInterpolator
import android.view.animation.Interpolator
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject

/**
 * 游戏内悬浮窗：玩家在 MC（FCL/Pojav 全屏）里**不切换应用**就能建房/加房/看大厅。
 *
 * 与「跳转工具」的根本区别：面板里就地发起建房、加房、浏览大厅、看连接地址，
 * 全程不需要回到主界面。
 *
 * 三态设计：
 *   - **细条 BAR**：贴边 10×44dp 细小竖条，不遮挡画面，点一下变成方形图标。
 *   - **图标 ICON**：48×48dp 方形 VoxLink 图标，再点一下展开面板；贴边 1 秒自动收回细条。
 *   - **展开 PANEL**：Tab 分页面板（建房/加房/大厅/房内），收起后回到细条态。
 *
 * 双窗口架构：竖条与面板各占一个 WindowManager 窗口。
 * 单全屏 root 容器在 TYPE_APPLICATION_OVERLAY 下会与子 View 争抢触摸（实测点击无响应），
 * 拆开后每个窗口尺寸等于内容，命中天然正确。
 *
 * 应用在前台时整体隐藏（Activity onPause 才浮出），避免挡自己的界面。
 */
class OverlayService : Service() {

    private lateinit var wm: WindowManager
    private lateinit var theme: OverlayTheme

    // ---- 窗口与根视图 ----
    private var bubbleWin: FrameLayout? = null
    private var panelWin: FrameLayout? = null
    private var bubble: FrameLayout? = null
    private var panel: FrameLayout? = null
    private var bubbleParams: WindowManager.LayoutParams? = null
    private var panelParams: WindowManager.LayoutParams? = null

    // ---- 收起态三态：BAR(细条) → ICON(方形图标) → 展开面板 ----
    private var bubbleMode = BubbleMode.BAR
    private var barView: FrameLayout? = null
    private var iconView: LinearLayout? = null
    private var barGrip: View? = null
    private var dot: View? = null
    private var bubbleWidthPx = 0
    private var bubbleHeightPx = 0
    private var autoRetract: Runnable? = null

    // ---- 展开态：Tab 骨架 ----
    private var tabBar: LinearLayout? = null
    private var contentHost: FrameLayout? = null
    private var tabCreate: TextView? = null
    private var tabJoin: TextView? = null
    private var tabLobby: TextView? = null
    private var tabRoom: TextView? = null
    private var tabIndicator: View? = null
    private var activeTab = TAB_CREATE

    // ---- 状态 ----
    private val ui = Handler(Looper.getMainLooper())
    private var expanded = false
    private var attached = false
    private var foreground = false
    private var foregroundAt = 0L
    private var polling = false
    private var session = OverlaySession()
    private var conn = OverlayConn()
    private var refreshEpoch = 0L
    private var latestConnEpoch = 0L
    private var refreshInFlight = false
    private var refreshQueued = false
    private var autoRoomOnExpand = false
    private var lastHostPort = 25565

    // ---- 位置 ----
    private var screenW = 0
    private var screenH = 0
    private var bubbleX = 0
    private var bubbleY = 0
    private var downX = 0f
    private var downY = 0f
    private var startX = 0
    private var startY = 0
    private var dragging = false
    private var bubbleMoveToken = 0

    // ---- 各 Tab 的页面容器（懒构建，切回来保留输入内容） ----
    private var pageCreate: ScrollView? = null
    private var pageJoin: ScrollView? = null
    private var pageLobby: ScrollView? = null
    private var pageRoom: ScrollView? = null

    // ---- 建房页控件 ----
    private var etName: EditText? = null
    private var etPort: EditText? = null
    private var btnDetectPort: TextView? = null
    private var portHint: TextView? = null
    private var etPw: EditText? = null
    private var selCategory: TextView? = null
    private var etVersion: EditText? = null
    private var selLoader: TextView? = null
    private var chkVisible: TextView? = null
    private var btnCreateSubmit: TextView? = null
    private var createError: TextView? = null
    private var createAdvancedHost: LinearLayout? = null
    private var advancedOpen = false

    // ---- 加房页控件 ----
    private val codeDigits = ArrayList<EditText>()
    private var etJoinPw: EditText? = null
    private var joinPwHost: View? = null
    private var joinPreview: LinearLayout? = null
    private var joinPreviewName: TextView? = null
    private var btnJoinSubmit: TextView? = null
    private var joinError: TextView? = null

    // ---- 大厅页控件 ----
    private var etSearch: EditText? = null
    private var lobbyListHost: LinearLayout? = null
    private var lobbyLoaderChips: LinearLayout? = null
    private var lobbyState: TextView? = null
    private var lobbyPage = 1
    private var lobbyLoader = ""
    private var lobbyCategory = ""
    private var lobbyTotal = 0
    private var lobbyPageSize = 8

    // ---- 房内页控件 ----
    private var roomCodeView: TextView? = null
    private var roomNameView: TextView? = null
    private var roomPill: TextView? = null
    private var addrView: TextView? = null
    private var phaseView: TextView? = null
    private var connDetail: TextView? = null
    private var roomSettingsHost: LinearLayout? = null
    private var settingsNameInput: EditText? = null
    private var settingsVisSwitch: TextView? = null
    private var settingsNameDirty = false
    private var settingsVisDirty = false
    private var settingsSyncing = false

    override fun onCreate() {
        super.onCreate()
        wm = getSystemService(Context.WINDOW_SERVICE) as WindowManager
        theme = OverlayTheme(this)
        createChannel()
        buildViews()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val action = intent?.action ?: ACTION_SHOW

        if (ACTION_HIDE == action) {
            detach()
            stopSelf()
            return START_NOT_STICKY
        }

        if (ACTION_SET_FOREGROUND == action) {
            // 应用回到前台：降帘（不销毁服务，切出去还能立刻浮出）
            foreground = true
            if (attached) {
                collapse(animate = false)
                setBubbleMode(BubbleMode.BAR)
                detach()
            }
            foregroundAt = SystemClock.elapsedRealtime()
            try {
                startForeground(NOTIFY_ID, buildNotification())
                @Suppress("DEPRECATION")
                stopForeground(false)
            } catch (_: Throwable) {
            }
            return START_STICKY
        }

        if (!Settings.canDrawOverlays(this)) {
            Toast.makeText(this, "需要「显示在其他应用上层」权限", Toast.LENGTH_LONG).show()
            stopSelf()
            return START_NOT_STICKY
        }

        startForeground(NOTIFY_ID, buildNotification())
        if (bubbleWin == null) buildViews()

        // 防抖：HOME/任务切换时 onPause→onResume 可能连续来回，刚收帘 120ms 内的 SHOW 视为回声
        if (SystemClock.elapsedRealtime() - foregroundAt < 120) {
            return START_STICKY
        }

        foreground = false
        attach()
        startPolling()
        return START_STICKY
    }

    /* ==================== 视图构建 ==================== */

    /**
     * 刷新屏幕尺寸。
     *
     * 用 WindowManager 的 currentWindowMetrics 而不是 resources.displayMetrics：
     * 后者在 wm size 覆盖、分屏、折叠屏等场景下会滞后，导致面板按旧尺寸算高度、
     * 底部被推出屏幕。这个 API 拿到的就是窗口真实可用边界。
     */
    private fun refreshScreenSize() {
        val bounds = if (android.os.Build.VERSION.SDK_INT >= 30) {
            wm.currentWindowMetrics.bounds
        } else {
            val dm = resources.displayMetrics
            android.graphics.Rect(0, 0, dm.widthPixels, dm.heightPixels)
        }
        screenW = bounds.width()
        screenH = bounds.height()
    }

    /** 是否横屏：大部分玩家在横屏 MC 里用悬浮窗，布局要按横屏优化。 */
    private fun isLandscape(): Boolean = screenW > screenH

    /**
     * 面板宽度：竖屏用固定 330dp，横屏没有侧向空间压力，
     * 反而要更宽来减少纵向滚动（横屏最缺的是高度）。
     */
    private fun panelWidthPx(marginPx: Int): Int {
        val wanted = if (isLandscape()) theme.dp(PANEL_W_LAND_DP) else theme.dp(PANEL_W_DP)
        return minOf(wanted, screenW - marginPx * 2)
    }

    /**
     * 内容区可用高度：横竖屏都要扣掉"面板固定开销 + 上下留白"，
     * 保证内容区 + chrome 永远塞进屏幕。
     */
    private fun contentCapPx(): Int {
        val chrome = theme.dp(PANEL_CHROME_DP)
        val margin = theme.dp(PANEL_SCREEN_MARGIN_DP)
        // 横屏要给状态栏/手势条额外让位：横屏时这两者占屏比例远高于竖屏，
        // 不让出来面板下沿会被手势条压住。
        val extra = if (isLandscape()) theme.dp(STATUS_BAR_ALLOWANCE_DP) else 0
        val room = (screenH - chrome - margin * 2 - extra).coerceAtLeast(theme.dp(120))
        return minOf(theme.dp(PANEL_CONTENT_MAX_DP), room)
    }

    /** 品牌 logo；drawable 缺失时退回系统图标。 */
    private fun brandLogo(): ImageView = ImageView(this).apply {
        val id = resources.getIdentifier("ic_voxlink", "drawable", packageName)
        setImageResource(if (id != 0) id else android.R.drawable.ic_menu_share)
    }

    private fun buildViews() {
        refreshScreenSize()

        buildBubble()
        buildPanel()

        bubbleX = OverlayFormat.snapX(screenW, theme.dp(OverlayFormat.BAR_W_DP), screenW, theme.dp(OverlayFormat.EDGE_MARGIN_DP))
        // 横屏时屏幕矮：放在偏上的 35%，避免压到底部手势区
        bubbleY = (screenH * if (isLandscape()) 0.35 else 0.42).toInt()
        bubbleMode = BubbleMode.BAR
        bubbleWidthPx = theme.dp(OverlayFormat.BAR_W_DP)
        bubbleHeightPx = theme.dp(OverlayFormat.BAR_H_DP)

        bubbleParams = WindowManager.LayoutParams(
            bubbleWidthPx, bubbleHeightPx,
            WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
            WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE,
            PixelFormat.TRANSLUCENT
        ).apply { gravity = Gravity.TOP or Gravity.START }

        panelParams = WindowManager.LayoutParams(
            theme.dp(PANEL_W_DP), WindowManager.LayoutParams.WRAP_CONTENT,
            WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
            WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE
                or WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL,
            PixelFormat.TRANSLUCENT
        ).apply {
            gravity = Gravity.TOP or Gravity.START
            // 键盘弹出时窗口上移而非压扁：在 MC 上层不能让提交按钮被输入法吞掉
            softInputMode = WindowManager.LayoutParams.SOFT_INPUT_ADJUST_PAN or
                WindowManager.LayoutParams.SOFT_INPUT_STATE_UNSPECIFIED
        }
    }

    /**
     * 收起态三态中的前两态共用同一个窗口：
     *   BAR  = 10×44dp 细小竖条（半透明底 + 状态色细线），不遮挡游戏；
     *   ICON = 48×48dp 方形 VoxLink 图标（logo + 状态点）。
     * 窗口自身只做触摸/拖动容器，子视图切换可见性，尺寸随模式更新。
     */
    private fun buildBubble() {
        val host = FrameLayout(this).apply {
            isClickable = true
            isFocusable = false
        }

        val bar = FrameLayout(this).apply {
            background = theme.roundRect(0xCCFFFFFF.toInt(), 5, 1, 0x1F000000)
            elevation = theme.dp(2).toFloat()
        }
        val grip = View(this)
        val gripW = theme.dp(3)
        val gripH = theme.dp(24)
        bar.addView(grip, FrameLayout.LayoutParams(gripW, gripH).apply {
            gravity = Gravity.CENTER
        })
        barGrip = grip

        val icon = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            background = theme.roundRect(0xF2FFFFFF.toInt(), 14, 1, 0x1A000000)
            elevation = theme.dp(3).toFloat()
        }
        val logo = brandLogo()
        val ls = theme.dp(28)
        icon.addView(logo, LinearLayout.LayoutParams(ls, ls).apply {
            gravity = Gravity.CENTER_HORIZONTAL
        })
        val statusDot = View(this)
        dot = statusDot
        icon.addView(statusDot, LinearLayout.LayoutParams(theme.dp(7), theme.dp(7)).apply {
            gravity = Gravity.CENTER_HORIZONTAL
            topMargin = theme.dp(3)
        })

        barView = bar
        iconView = icon
        host.addView(bar, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT
        ))
        host.addView(icon, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT
        ))
        bubbleWin = host
        bubble = host
        applyBubbleModeVisual()
        setDot(theme.inkMuted)

        host.setOnTouchListener { _, e ->
            when (e.action) {
                MotionEvent.ACTION_DOWN -> {
                    refreshScreenSize()
                    downX = e.rawX
                    downY = e.rawY
                    startX = bubbleX
                    startY = bubbleY
                    dragging = false
                    cancelBubbleMove()
                    cancelAutoRetract()
                    true
                }

                MotionEvent.ACTION_MOVE -> {
                    val dx = e.rawX - downX
                    val dy = e.rawY - downY
                    if (!dragging &&
                        (Math.abs(dx) > theme.dp(5) || Math.abs(dy) > theme.dp(5))
                    ) {
                        dragging = true
                    }
                    if (dragging) {
                        val margin = theme.dp(OverlayFormat.EDGE_MARGIN_DP)
                        bubbleX = OverlayFormat.clampX(startX + dx.toInt(), bubbleWidthPx, screenW, margin)
                        bubbleY = OverlayFormat.clampY(startY + dy.toInt(), bubbleHeightPx, screenH, margin)
                        bubbleParams?.let {
                            it.x = bubbleX
                            it.y = bubbleY
                            safeUpdate(bubbleWin, it)
                        }
                    }
                    true
                }

                MotionEvent.ACTION_UP -> {
                    if (dragging) {
                        snapToEdge()
                    } else {
                        onBubbleClick()
                    }
                    true
                }

                MotionEvent.ACTION_CANCEL -> {
                    if (dragging) snapToEdge()
                    else if (bubbleMode == BubbleMode.ICON) armAutoRetract()
                    true
                }

                else -> false
            }
        }
    }

    private fun onBubbleClick() {
        if (bubbleMode == BubbleMode.BAR) {
            setBubbleMode(BubbleMode.ICON)
            armAutoRetract()
        } else {
            cancelAutoRetract()
            expand()
        }
    }

    private fun applyBubbleModeVisual() {
        val showIcon = bubbleMode == BubbleMode.ICON
        barView?.visibility = if (showIcon) View.GONE else View.VISIBLE
        iconView?.visibility = if (showIcon) View.VISIBLE else View.GONE
        val (wDp, hDp) = OverlayFormat.bubbleSizeDp(bubbleMode)
        bubbleWidthPx = theme.dp(wDp)
        bubbleHeightPx = theme.dp(hDp)
    }

    private fun setBubbleMode(mode: BubbleMode) {
        if (bubbleMode == mode && bubbleWidthPx > 0) {
            if (mode == BubbleMode.ICON) armAutoRetract() else cancelAutoRetract()
            return
        }
        refreshScreenSize()
        val margin = theme.dp(OverlayFormat.EDGE_MARGIN_DP)
        val oldW = if (bubbleWidthPx > 0) bubbleWidthPx else theme.dp(OverlayFormat.BAR_W_DP)
        val goLeft = bubbleX + oldW / 2 < screenW / 2
        bubbleMode = mode
        applyBubbleModeVisual()
        bubbleX = if (goLeft) margin else maxOf(margin, screenW - bubbleWidthPx - margin)
        bubbleY = OverlayFormat.clampY(bubbleY, bubbleHeightPx, screenH, margin)
        bubbleParams?.let {
            it.width = bubbleWidthPx
            it.height = bubbleHeightPx
            it.x = bubbleX
            it.y = bubbleY
            if (attached && bubbleWin?.parent != null) safeUpdate(bubbleWin, it)
        }
        if (mode == BubbleMode.ICON) armAutoRetract() else cancelAutoRetract()
    }

    private fun armAutoRetract() {
        cancelAutoRetract()
        val task = Runnable {
            autoRetract = null
            if (!expanded && bubbleMode == BubbleMode.ICON) setBubbleMode(BubbleMode.BAR)
        }
        autoRetract = task
        ui.postDelayed(task, OverlayFormat.AUTO_RETRACT_MS)
    }

    private fun cancelAutoRetract() {
        autoRetract?.let { ui.removeCallbacks(it) }
        autoRetract = null
    }

    /** 展开态：Tab 骨架 + 内容宿主。每个 Tab 页独立懒构建。 */
    private fun buildPanel() {
        panel = FrameLayout(this)
        panelWin = panel
        panel!!.background = theme.roundRect(theme.surface, 20, 1, 0x14000000)
        // 子内容超出时裁掉，别让它"画"到窗口外（安卓窗口默认不裁子视图）。
        panel!!.clipToOutline = true
        panel!!.clipChildren = true

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            clipChildren = true
        }
        panel!!.addView(
            root,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.WRAP_CONTENT
            )
        )

        // ---- 标题行：品牌 + 收起 ----
        val head = theme.row().apply {
            setPadding(theme.dp(14), theme.dp(10), theme.dp(8), theme.dp(4))
        }
        val brand = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        val logo = brandLogo()
        val ls = theme.dp(18)
        brand.addView(logo, LinearLayout.LayoutParams(ls, ls))
        val brandName = TextView(this).apply {
            text = "VoxLink"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
            setTextColor(theme.ink)
            typeface = Typeface.DEFAULT_BOLD
            setPadding(theme.dp(7), 0, 0, 0)
        }
        brand.addView(brandName)
        head.addView(brand, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))

        val btnCollapse = theme.ghostButton("收起", 30, 12f).apply {
            layoutParams = LinearLayout.LayoutParams(theme.dp(52), theme.dp(30))
            setOnClickListener { collapse() }
        }
        head.addView(btnCollapse)
        // 标题栏是拖动手柄：面板展开后玩家可能想把它挪开看游戏画面。
        // 只挂在标题行上（不挂整块面板），否则列表滚动/输入框滑动会被当成拖动。
        attachPanelDrag(head)
        root.addView(head)

        // ---- Tab 条 ----
        tabBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            background = theme.roundRect(theme.field, 11, 1, theme.border)
            setPadding(theme.dp(3), theme.dp(3), theme.dp(3), theme.dp(3))
        }
        val barLp = LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(40)
        ).apply {
            leftMargin = theme.dp(12)
            rightMargin = theme.dp(12)
            topMargin = theme.dp(4)
        }

        // 滑动指示块先加（在下层），Tab 文字后加（在上层）。
        // 顺序反了白色指示块会盖住 tab 文字——上一版"字被白块糊掉"就是这个原因。
        val tabHost = FrameLayout(this)
        tabIndicator = View(this).apply {
            background = theme.roundRect(0xFFFFFFFF.toInt(), 8, 1, theme.border)
            alpha = 0f
        }
        tabHost.addView(tabIndicator, FrameLayout.LayoutParams(theme.dp(60), theme.dp(34)).apply {
            leftMargin = theme.dp(3)
            topMargin = theme.dp(3)
        })
        tabHost.addView(tabBar, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT
        ))

        tabCreate = makeTab("建房") { switchTab(TAB_CREATE) }
        tabJoin = makeTab("加房") { switchTab(TAB_JOIN) }
        tabLobby = makeTab("大厅") { switchTab(TAB_LOBBY) }
        tabRoom = makeTab("房间") { switchTab(TAB_ROOM) }
        tabBar!!.addView(tabCreate, theme.weightLp(1f, 34))
        tabBar!!.addView(tabJoin, theme.weightLp(1f, 34))
        tabBar!!.addView(tabLobby, theme.weightLp(1f, 34))
        tabBar!!.addView(tabRoom, theme.weightLp(1f, 34))

        root.addView(tabHost, barLp)

        // ---- 内容宿主 ----
        // 高度自适应内容（WRAP_CONTENT），配合每页自带的 ScrollView：
        // 内容短时面板自然收窄，不留大片空白；内容长时滚到上限。
        // 上一版钉死 460dp，加房页只有一行输入也撑出一屏白，看着像没做完。
        contentHost = FrameLayout(this)
        root.addView(contentHost, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
        ))

        // 面板高度随 Tab 内容变化 → 每次布局完成后重新落位（贴底/上翻才跟得上）
        panel!!.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
            if (expanded) clampPanelIntoScreen()
        }

        // 首次进入：建房页
        showPage(TAB_CREATE)
    }

    /* ---------------- 面板拖动 ---------------- */

    private var panelDragStartX = 0
    private var panelDragStartY = 0
    private var panelDragDownX = 0f
    private var panelDragDownY = 0f
    private var panelDragging = false

    /**
     * 标题栏作为拖动手柄。
     * 面板固定 "顶端锚点" 落位，但玩家可能需要把它挪开看游戏画面，
     * 所以允许整块面板跟着手指走，松手后仍夹在屏幕内。
     */
    private fun attachPanelDrag(handle: View) {
        handle.isClickable = true
        handle.setOnTouchListener { v, e ->
            val params = panelParams ?: return@setOnTouchListener false
            when (e.action) {

                MotionEvent.ACTION_DOWN -> {
                    panelDragDownX = e.rawX
                    panelDragDownY = e.rawY
                    panelDragStartX = params.x
                    panelDragStartY = params.y
                    panelDragging = false
                    // 立刻向所有祖先要"别拦"：顶部栏是拖动手柄，
                    // 不这么做的话外层 ScrollView 会把竖向滑动当滚动吃掉，
                    // 表现就是"手在动、面板不动"或"一拖就闪回"。
                    var parent = v.parent
                    while (parent != null) {
                        parent.requestDisallowInterceptTouchEvent(true)
                        parent = parent.parent
                    }
                    // DOWN 交给子 View，让「收起」按钮保留按压反馈
                    false
                }

                MotionEvent.ACTION_MOVE -> {
                    val dx = e.rawX - panelDragDownX
                    val dy = e.rawY - panelDragDownY
                    if (!panelDragging &&
                        (Math.abs(dx) > theme.dp(4) || Math.abs(dy) > theme.dp(4))
                    ) {
                        panelDragging = true
                    }
                    if (panelDragging) {
                        // 直接跟随手指位移，不做任何吸附/贴边/自动回位：
                        // 面板原点就是玩家拖到的位置。
                        val maxX = maxOf(0, screenW - (panel?.width ?: 0))
                        val maxY = maxOf(0, screenH - (panel?.height ?: 0))
                        params.x = clamp(panelDragStartX + dx.toInt(), 0, maxX)
                        params.y = clamp(panelDragStartY + dy.toInt(), 0, maxY)
                        safeUpdate(panelWin, params)
                        true
                    } else {
                        false
                    }
                }

                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    val wasDragging = panelDragging
                    panelDragging = false
                    var parent = v.parent
                    while (parent != null) {
                        parent.requestDisallowInterceptTouchEvent(false)
                        parent = parent.parent
                    }
                    wasDragging
                }

                else -> false
            }
        }
    }

    private fun makeTab(label: String, onClick: () -> Unit): TextView = TextView(this).apply {
        text = label
        setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
        setTextColor(theme.inkSoft)
        // 与 chip 同样的居中三件套，否则 tab 文字在滑动白块里会偏
        gravity = Gravity.CENTER
        setPadding(0, 0, 0, 0)
        includeFontPadding = false
        isSingleLine = true
        isClickable = true
        setOnClickListener { onClick() }
    }

    /* ==================== Tab 切换 ==================== */

    private fun switchTab(tab: Int) {
        val pageAlreadyShown = (contentHost?.childCount ?: 0) > 0
        if (tab == activeTab && pageAlreadyShown) {
            // 重复点当前页：客厅页顺手刷新一次，其他页不动（避免清掉正在填的表单）
            if (tab == TAB_LOBBY) loadLobby(resetPage = true)
            return
        }
        activeTab = tab
        showPage(tab)
        refreshTabStyles()
        clampPanelIntoScreen()
    }

    private fun showPage(tab: Int) {
        val host = contentHost ?: return
        host.removeAllViews()
        val page = when (tab) {
            TAB_CREATE -> pageCreate ?: buildCreatePage().also { pageCreate = it }
            TAB_JOIN -> pageJoin ?: buildJoinPage().also { pageJoin = it }
            TAB_LOBBY -> pageLobby ?: buildLobbyPage().also { pageLobby = it }
            else -> pageRoom ?: buildRoomPage().also { pageRoom = it }
        }
        // 页面高度必须 WRAP_CONTENT：宿主也是 WRAP_CONTENT，
        // 若这里给 MATCH_PARENT，宿主会反过来被撑满，形成"永远顶到上限"的假高度。
        host.addView(page, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT,
            FrameLayout.LayoutParams.WRAP_CONTENT
        ))
        // 换页时把键盘收回，否则上一页的输入焦点会留在新页上
        clearFocusRecursive(page)
        when (tab) {
            TAB_LOBBY -> if ((lobbyListHost?.childCount ?: 0) == 0) loadLobby(resetPage = true)
            TAB_ROOM -> refreshRoomPage()
        }
    }

    private fun clearFocusRecursive(v: View) {
        if (v is EditText) v.clearFocus()
        if (v is android.view.ViewGroup) {
            for (i in 0 until v.childCount) clearFocusRecursive(v.getChildAt(i))
        }
    }

    private fun refreshTabStyles() {
        val tabs = listOf(tabCreate, tabJoin, tabLobby, tabRoom)
        tabs.forEachIndexed { i, t ->
            val active = i == activeTab
            t?.setTextColor(if (active) theme.accent else theme.inkSoft)
            t?.typeface = if (active) Typeface.DEFAULT_BOLD else Typeface.DEFAULT
        }
        // 房内页只在有房时可用：无房时灰掉但仍可点进去看说明
        tabRoom?.alpha = if (session.inRoom) 1f else 0.45f
        applyTabIndicator()
    }

    private fun applyTabIndicator() {
        val bar = tabBar ?: return
        val ind = tabIndicator ?: return
        val idx = activeTab.coerceIn(0, 3)
        val cellW = (bar.width - theme.dp(6)) / 4f
        if (cellW <= 0) {
            ind.post { applyTabIndicator() }
            return
        }
        ind.alpha = 1f
        ind.animate()
            .x(theme.dp(3) + cellW * idx)
            .setDuration(220)
            .setInterpolator(DecelerateInterpolator())
            .start()
        val lp = ind.layoutParams as FrameLayout.LayoutParams
        lp.width = cellW.toInt()
        ind.layoutParams = lp
    }

    /* ==================== 建房页 ==================== */

    private fun buildCreatePage(): ScrollView {
        val (scroll, col) = newPageScroll()

        // ---- 必填 ----
        val required = theme.card()
        required.addView(theme.sectionLabel("必填"))

        required.addView(theme.fieldLabel("房间名"))
        etName = theme.input("例如：小明的大厅")
        required.addView(etName)

        required.addView(theme.fieldLabel("游戏端口"))
        val portRow = theme.row()
        etPort = theme.input("25565", InputType.TYPE_CLASS_NUMBER).apply {
            layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            setText("25565")
        }
        portRow.addView(etPort)
        btnDetectPort = theme.ghostButton("检测", 42).apply {
            layoutParams = LinearLayout.LayoutParams(theme.dp(58), theme.dp(42)).apply {
                leftMargin = theme.dp(6)
            }
            setOnClickListener { detectPort() }
        }
        portRow.addView(btnDetectPort)
        required.addView(portRow)
        portHint = theme.hint("点「检测」自动找本机正在监听的游戏端口")
        required.addView(portHint)
        col.addView(required)

        // ---- 常用 ----
        val common = theme.card()
        common.addView(theme.sectionLabel("常用"))

        common.addView(theme.fieldLabel("密码（可选）"))
        etPw = theme.input("不填则无需密码", InputType.TYPE_CLASS_TEXT)
        common.addView(etPw)

        val verLoader = theme.row()
        val verCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        verCol.layoutParams = theme.weightLp(1f, 88, 5)
        verCol.addView(theme.fieldLabel("游戏版本"))
        etVersion = theme.input("如 1.21.1")
        verCol.addView(etVersion)
        verLoader.addView(verCol)

        val loaderCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        loaderCol.layoutParams = LinearLayout.LayoutParams(
            0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f
        ).apply { leftMargin = theme.dp(5) }
        loaderCol.addView(theme.fieldLabel("加载器"))
        selLoader = pickerField("不指定") { showPicker("Mod 加载器", LOADERS, selectedLoader) { setLoader(it) } }
        loaderCol.addView(selLoader)
        verLoader.addView(loaderCol)
        common.addView(verLoader)

        col.addView(common)

        // ---- 更多选项（折叠）----
        val adv = theme.card()
        val advHead = theme.row().apply {
            isClickable = true
            setOnClickListener {
                advancedOpen = !advancedOpen
                createAdvancedHost?.visibility = if (advancedOpen) View.VISIBLE else View.GONE
                clampPanelIntoScreen()
            }
        }
        val advTitle = theme.sectionLabel("更多选项（分类 / 大厅显示）").apply {
            setPadding(0, 0, 0, 0)
            setTextColor(theme.inkSoft)
        }
        advHead.addView(advTitle, LinearLayout.LayoutParams(0, theme.dp(28), 1f))
        val advArrow = TextView(this).apply {
            text = "▾"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
            setTextColor(theme.inkMuted)
        }
        advHead.addView(advArrow)
        adv.addView(advHead)

        createAdvancedHost = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = if (advancedOpen) View.VISIBLE else View.GONE
        }

        createAdvancedHost!!.addView(theme.fieldLabel("分类"))
        selCategory = pickerField("未分类") { showCategoryPicker() }
        createAdvancedHost!!.addView(selCategory)

        val visRow = theme.row().apply { setPadding(0, theme.dp(10), 0, 0) }
        val visLabel = theme.fieldLabel("在大厅显示").apply { setPadding(0, 0, 0, 0) }
        visRow.addView(visLabel, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        chkVisible = makeSwitch(true)
        visRow.addView(chkVisible)
        createAdvancedHost!!.addView(visRow)
        createAdvancedHost!!.addView(
            theme.hint("设了密码的房间会自动隐藏，避免被猜房号")
        )
        adv.addView(createAdvancedHost)
        col.addView(adv)

        // ---- 提交 ----
        createError = theme.hint("", theme.danger).apply { visibility = View.GONE }
        col.addView(createError, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { topMargin = theme.dp(8) })

        btnCreateSubmit = theme.primaryButton("立即建房", 48).apply {
            setOnClickListener { doCreate() }
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(48)
            ).apply { topMargin = theme.dp(8) }
        }
        col.addView(btnCreateSubmit)

        return scroll
    }

    private var selectedLoader = ""
    private var selectedCategory = ""

    private fun setLoader(v: String) {
        selectedLoader = v
        selLoader?.text = if (v.isEmpty()) "不指定" else v
    }

    private fun doCreate() {
        val name = etName?.text?.toString()?.trim().orEmpty()
        if (name.isEmpty()) {
            showCreateError("先填房间名")
            return
        }
        val port = when (val check = OverlayFormat.checkHostPort(etPort?.text?.toString().orEmpty())) {
            is PortCheck.Valid -> check.port
            PortCheck.NotNumber -> {
                showCreateError("端口要填数字")
                return
            }
            PortCheck.OutOfRange -> {
                showCreateError("端口需在 1024–65535 之间")
                return
            }
        }
        lastHostPort = port
        val createdVisible = chkVisible?.tag as? Boolean ?: true
        hideCreateError()
        btnCreateSubmit?.isEnabled = false
        btnCreateSubmit?.text = "建房中…"

        val body = JSONObject().apply {
            put("name", name)
            put("hostPort", port)
            put("password", etPw?.text?.toString()?.trim().orEmpty())
            put("category", selectedCategory)
            put("loader", selectedLoader.ifEmpty { "unknown" })
            put("gameVersion", etVersion?.text?.toString()?.trim().orEmpty().ifEmpty { "unknown" })
            put("visible", createdVisible)
        }
        OverlayApi.post(this, "CreateRoom", body.toString(), notifyError = true) { result ->
            btnCreateSubmit?.isEnabled = true
            btnCreateSubmit?.text = "立即建房"
            if (result == null) {
                showCreateError(lastApiError ?: "建房失败：端口是否已开放？该端口没有游戏在监听？")
                return@post
            }
            // CreateRoom 返回顶层 {code,hostToken,name,...}（见 session/coordinator.rs），
            // 不是嵌套 room 对象。取错层级会让提示恒为空房号。
            val code = OverlayApi.str(result, "code")
            Toast.makeText(this, "房间已创建 $code", Toast.LENGTH_SHORT).show()
            setLocalSession(
                OverlaySession(
                    state = "hosting",
                    code = code,
                    name = OverlayApi.str(result, "name"),
                    visible = createdVisible
                )
            )
            refresh(force = true)
            switchTab(TAB_ROOM)
        }
    }

    private fun showCreateError(msg: String) {
        createError?.text = msg
        createError?.visibility = View.VISIBLE
        clampPanelIntoScreen()
    }

    private fun hideCreateError() {
        createError?.visibility = View.GONE
    }

    private fun detectPort() {
        btnDetectPort?.isEnabled = false
        btnDetectPort?.text = "…"
        portHint?.text = "正在检测本机游戏端口…"
        OverlayApi.post(this, "DetectMcPorts", "{}") { data ->
            btnDetectPort?.isEnabled = true
            btnDetectPort?.text = "检测"
            if (data == null) {
                portHint?.text = "检测失败，请手动填写（安卓上通常填 19132 或启动器显示的端口）"
                portHint?.setTextColor(theme.warn)
                return@post
            }
            val arr = data.optJSONArray("ports")
            if (arr == null || arr.length() == 0) {
                portHint?.text = "没找到正在监听的游戏端口。先在游戏里开好局域网，再点检测"
                portHint?.setTextColor(theme.warn)
                return@post
            }
            val first = arr.optJSONObject(0)?.optInt("port", 0) ?: 0
            if (first > 0) {
                etPort?.setText(first.toString())
                lastHostPort = first
                portHint?.text = "已找到端口 $first（共 ${arr.length()} 个）"
                portHint?.setTextColor(theme.ok)
            } else {
                portHint?.text = "检测到了端口但无法解析，请手动填写"
                portHint?.setTextColor(theme.warn)
            }
        }
    }

    /* ==================== 加房页 ==================== */

    private fun buildJoinPage(): ScrollView {
        val (scroll, col) = newPageScroll()

        val card = theme.card()
        card.addView(theme.sectionLabel("输入 6 位房号"))

        joinPreview = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = theme.roundRect(theme.accentWeak, 10)
            setPadding(theme.dp(12), theme.dp(10), theme.dp(12), theme.dp(10))
            visibility = View.GONE
        }
        joinPreviewName = TextView(this).apply {
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
            setTextColor(theme.accent)
            typeface = Typeface.DEFAULT_BOLD
        }
        joinPreview!!.addView(joinPreviewName, LinearLayout.LayoutParams(
            0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f
        ))
        card.addView(joinPreview, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { bottomMargin = theme.dp(8) })

        // 6 格分格输入（对齐桌面版的房间代码手输手感）
        codeDigits.clear()
        val codeRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
        }
        for (i in 0 until OverlayFormat.ROOM_CODE_LEN) {
            val e = EditText(this).apply {
                inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_CAP_CHARACTERS
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 20f)
                setTextColor(theme.ink)
                gravity = Gravity.CENTER
                isSingleLine = true
                maxEms = 1
                background = theme.roundRect(theme.field, 9, 1, theme.border)
                setPadding(0, theme.dp(8), 0, theme.dp(8))
                filters = arrayOf(android.text.InputFilter.LengthFilter(1))
                tag = i
                addTextChangedListener(object : android.text.TextWatcher {
                    override fun beforeTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) {}
                    override fun onTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) {}
                    override fun afterTextChanged(s: android.text.Editable?) {
                        val txt = OverlayFormat.normalizeCode(s?.toString().orEmpty())
                        if (txt.isNotEmpty() && txt != s?.toString()) {
                            setText(txt)
                            setSelection(txt.length)
                        }
                        if (txt.isNotEmpty() && i < 5) {
                            codeDigits.getOrNull(i + 1)?.requestFocus()
                        }
                        onCodeChanged()
                    }
                })
                setOnKeyListener { _, keyCode, event ->
                    if (event.action == MotionEvent.ACTION_DOWN &&
                        keyCode == android.view.KeyEvent.KEYCODE_DEL &&
                        text.isEmpty() && i > 0
                    ) {
                        codeDigits.getOrNull(i - 1)?.let {
                            it.requestFocus()
                            it.setText("")
                        }
                        true
                    } else false
                }
            }
            val lp = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            if (i < 5) lp.rightMargin = theme.dp(5)
            codeRow.addView(e, lp)
            codeDigits.add(e)
        }
        card.addView(codeRow)

        // 密码（仅在房间需要时显示）
        joinPwHost = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
        }
        (joinPwHost as LinearLayout).addView(theme.fieldLabel("房间密码"))
        etJoinPw = theme.input("这个房间设置了密码", InputType.TYPE_CLASS_TEXT)
        (joinPwHost as LinearLayout).addView(etJoinPw)
        card.addView(joinPwHost)

        joinError = theme.hint("", theme.danger).apply { visibility = View.GONE }
        card.addView(joinError)
        col.addView(card)

        btnJoinSubmit = theme.primaryButton("立即加入", 48).apply {
            setOnClickListener { doJoin() }
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(48)
            ).apply { topMargin = theme.dp(8) }
        }
        col.addView(btnJoinSubmit)

        col.addView(theme.hint("支持 6 位 VoxLink 房号，也支持 Happy Link 互通码").apply {
            setPadding(theme.dp(8), theme.dp(8), theme.dp(8), 0)
        })

        return scroll
    }

    /** 6 格填满后自动查房间信息，能查到时显示房名与是否需要密码 */
    private fun onCodeChanged() {
        val code = currentCode()
        hideJoinError()
        if (code.length < OverlayFormat.ROOM_CODE_LEN) {
            joinPreview?.visibility = View.GONE
            return
        }
        OverlayApi.post(this, "RoomInfo", JSONObject().put("code", code).toString()) { data ->
            if (data == null) {
                joinPreview?.visibility = View.GONE
                return@post
            }
            val name = data.optString("name", "")
            val hasPw = data.optBoolean("hasPassword", false)
            joinPreviewName?.text = OverlayFormat.joinPreview(code, name, hasPw)
            joinPreview?.visibility = View.VISIBLE
            joinPwHost?.visibility = if (hasPw) View.VISIBLE else View.GONE
            clampPanelIntoScreen()
        }
    }

    private fun currentCode(): String {
        val sb = StringBuilder()
        codeDigits.forEach { sb.append(OverlayFormat.normalizeCode(it.text.toString())) }
        return sb.toString()
    }

    private fun doJoin() {
        val code = currentCode()
        if (code.length < OverlayFormat.ROOM_CODE_LEN) {
            showJoinError("房号不足 6 位")
            return
        }
        hideJoinError()
        btnJoinSubmit?.isEnabled = false
        btnJoinSubmit?.text = "加入中…"
        val body = JSONObject().apply {
            put("code", code)
            put("password", etJoinPw?.text?.toString()?.trim().orEmpty())
        }
        OverlayApi.post(this, "JoinRoom", body.toString(), notifyError = true) { result ->
            btnJoinSubmit?.isEnabled = true
            btnJoinSubmit?.text = "立即加入"
            if (result == null) {
                showJoinError(lastApiError ?: "加入失败：房号或密码不对，或房间已满")
                return@post
            }
            Toast.makeText(this, "已加入 $code", Toast.LENGTH_SHORT).show()
            setLocalSession(localJoinedSession(result, code))
            refresh(force = true)
            switchTab(TAB_ROOM)
        }
    }

    private fun localJoinedSession(result: JSONObject, fallbackCode: String): OverlaySession {
        val room = OverlayApi.obj(result, "room")
        val joinedCode = OverlayApi.str(room, "code").ifEmpty { fallbackCode }
        return OverlaySession(
            state = "in_room",
            code = joinedCode,
            name = OverlayApi.str(room, "name"),
            visible = room?.optBoolean("visible", true) ?: true
        )
    }

    private fun showJoinError(msg: String) {
        joinError?.text = msg
        joinError?.visibility = View.VISIBLE
        clampPanelIntoScreen()
    }

    private fun hideJoinError() {
        joinError?.visibility = View.GONE
    }

    /* ==================== 大厅页 ==================== */

    private fun buildLobbyPage(): ScrollView {
        val (scroll, col) = newPageScroll()

        // 搜索行
        val searchRow = theme.row().apply {
            setPadding(0, theme.dp(8), 0, 0)
        }
        etSearch = theme.input("搜索房间名…").apply {
            layoutParams = LinearLayout.LayoutParams(0, theme.dp(42), 1f)
            imeOptions = android.view.inputmethod.EditorInfo.IME_ACTION_SEARCH
            setOnEditorActionListener { _, actionId, _ ->
                if (actionId == android.view.inputmethod.EditorInfo.IME_ACTION_SEARCH) {
                    loadLobby(resetPage = true)
                    true
                } else false
            }
        }
        searchRow.addView(etSearch)
        val btnRefresh = theme.secondaryButton("刷新", 42).apply {
            layoutParams = LinearLayout.LayoutParams(theme.dp(58), theme.dp(42)).apply {
                leftMargin = theme.dp(6)
            }
            setOnClickListener { loadLobby(resetPage = true) }
        }
        searchRow.addView(btnRefresh)
        col.addView(searchRow)

        // 加载器分段
        lobbyLoaderChips = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            background = theme.roundRect(theme.field, 11, 1, theme.border)
            setPadding(theme.dp(3), theme.dp(3), theme.dp(3), theme.dp(3))
        }
        val chipDefs = listOf("" to "全部", "fabric" to "fabric", "forge" to "forge", "neoforge" to "neoforge")
        chipDefs.forEach { (value, label) ->
            val chip = TextView(this).apply {
                text = label
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                // 居中的三个必要条件，缺一个文字就会在白块里偏：
                //   1. gravity 水平+垂直都 CENTER
                //   2. 显式清零 padding（TextView 默认带内部留白）
                //   3. 关掉 includeFontPadding（否则汉字会被字体上下留白顶偏）
                gravity = Gravity.CENTER
                setPadding(0, 0, 0, 0)
                includeFontPadding = false
                isSingleLine = true
                isClickable = true
                tag = value
                setOnClickListener {
                    lobbyLoader = value
                    refreshLoaderChips()
                    loadLobby(resetPage = true)
                }
            }
            lobbyLoaderChips!!.addView(chip, theme.weightLp(1f, 38))
        }
        // 容器高 = chip 高 + 上下 padding(3+3) + 余量，避免内容被挤压后第一个格子被拉宽
        col.addView(lobbyLoaderChips, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(38 + 6)
        ).apply { topMargin = theme.dp(8) })
        refreshLoaderChips()

        // 列表容器
        lobbyListHost = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, theme.dp(4), 0, theme.dp(4))
        }
        col.addView(lobbyListHost)

        lobbyState = theme.hint("正在加载房间…").apply {
            gravity = Gravity.CENTER
            setPadding(0, theme.dp(24), 0, theme.dp(24))
        }
        col.addView(lobbyState)

        return scroll
    }

    private fun refreshLoaderChips() {
        val chips = lobbyLoaderChips ?: return
        for (i in 0 until chips.childCount) {
            val c = chips.getChildAt(i) as? TextView ?: continue
            val active = (c.tag as? String).orEmpty() == lobbyLoader
            c.setTextColor(if (active) theme.accent else theme.inkMuted)
            c.typeface = if (active) Typeface.DEFAULT_BOLD else Typeface.DEFAULT
            c.background = if (active) theme.roundRect(0xFFFFFFFF.toInt(), 8, 1, theme.border)
            else null
            // 加重设一次：换字体（BOLD↔NORMAL）会改变文字测量宽度，
            // 不重设居中参数的话，选中/取消时文字会在自己格子里左右挪。
            c.gravity = Gravity.CENTER
            c.setPadding(0, 0, 0, 0)
            c.includeFontPadding = false
        }
    }

    private fun loadLobby(resetPage: Boolean) {
        if (resetPage) lobbyPage = 1
        lobbyState?.text = "正在加载房间…"
        lobbyState?.visibility = View.VISIBLE
        lobbyListHost?.removeAllViews()

        val body = JSONObject().apply {
            put("page", lobbyPage)
            put("size", lobbyPageSize)
            put("search", etSearch?.text?.toString()?.trim().orEmpty())
            put("loader", lobbyLoader)
            put("category", lobbyCategory)
            put("source", "")
        }
        OverlayApi.post(this, "ListRooms", body.toString()) { data ->
            val arr = data?.optJSONArray("rooms")
            lobbyTotal = data?.optInt("total", 0) ?: 0
            if (arr == null || arr.length() == 0) {
                lobbyState?.text = if (lobbyPage > 1) "这一页没有房间了" else "现在还没人开房\n先在游戏里开个局域网世界，再回来建房"
                lobbyState?.visibility = View.VISIBLE
                clampPanelIntoScreen()
                return@post
            }
            lobbyState?.visibility = View.GONE
            for (i in 0 until arr.length()) {
                val r = arr.optJSONObject(i) ?: continue
                lobbyListHost?.addView(buildRoomRow(r))
            }
            // 分页条
            if (lobbyTotal > lobbyPageSize) {
                lobbyListHost?.addView(buildPager())
            }
            clampPanelIntoScreen()
        }
    }

    private fun buildPager(): View {
        val row = theme.row().apply {
            setPadding(0, theme.dp(8), 0, theme.dp(8))
        }
        val totalPages = OverlayFormat.pageCount(lobbyTotal, lobbyPageSize)
        val prev = theme.ghostButton("上一页", 34, 12f).apply {
            layoutParams = LinearLayout.LayoutParams(0, theme.dp(34), 1f)
            isEnabled = lobbyPage > 1
            alpha = if (lobbyPage > 1) 1f else 0.4f
            setOnClickListener {
                if (lobbyPage > 1) {
                    lobbyPage--
                    loadLobby(resetPage = false)
                }
            }
        }
        val label = TextView(this).apply {
            text = "$lobbyPage / $totalPages"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
            setTextColor(theme.inkMuted)
            gravity = Gravity.CENTER
        }
        val next = theme.ghostButton("下一页", 34, 12f).apply {
            layoutParams = LinearLayout.LayoutParams(0, theme.dp(34), 1f)
            isEnabled = lobbyPage < totalPages
            alpha = if (lobbyPage < totalPages) 1f else 0.4f
            setOnClickListener {
                if (lobbyPage < totalPages) {
                    lobbyPage++
                    loadLobby(resetPage = false)
                }
            }
        }
        row.addView(prev)
        row.addView(label, LinearLayout.LayoutParams(0, theme.dp(34), 1f))
        row.addView(next)
        return row
    }

    private fun buildRoomRow(r: JSONObject): View {
        val code = r.optString("code", "")
        val name = r.optString("name", "")
        val cur = r.optInt("currentPlayers", 0)
        val max = r.optInt("maxPlayers", 0)
        val hasPw = r.optBoolean("hasPassword", false)
        val version = r.optString("gameVersion", "")
        val loader = r.optString("loader", "")

        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = theme.roundRect(theme.card, 12, 1, theme.hairline)
            setPadding(theme.dp(11), theme.dp(9), theme.dp(11), theme.dp(9))
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = theme.dp(7) }
        }

        val top = theme.row()
        val title = TextView(this).apply {
            text = OverlayFormat.roomTitle(code, name)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
            setTextColor(theme.ink)
            typeface = Typeface.DEFAULT_BOLD
            isSingleLine = true
            ellipsize = android.text.TextUtils.TruncateAt.END
        }
        top.addView(title, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))

        val join = theme.secondaryButton(if (hasPw) "带密码" else "加入", 40).apply {
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
            layoutParams = LinearLayout.LayoutParams(theme.dp(74), theme.dp(40))
            setOnClickListener {
                if (hasPw) {
                    // 有密码的房间：把房号自动填进加房页，让玩家补密码
                    fillCode(code)
                    switchTab(TAB_JOIN)
                    etJoinPw?.requestFocus()
                } else {
                    joinByCode(code)
                }
            }
        }
        top.addView(join)
        card.addView(top)

        val meta = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, theme.dp(5), 0, 0)
        }
        val metaText = TextView(this).apply {
            text = OverlayFormat.roomMeta(code, cur, max, loader, version)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
            setTextColor(theme.inkMuted)
            isSingleLine = true
            ellipsize = android.text.TextUtils.TruncateAt.END
        }
        meta.addView(metaText, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        card.addView(meta)

        return card
    }

    private fun fillCode(code: String) {
        val clean = OverlayFormat.normalizeCode(code)
        for (i in 0 until OverlayFormat.ROOM_CODE_LEN) {
            codeDigits.getOrNull(i)?.setText(clean.getOrNull(i)?.toString().orEmpty())
        }
        onCodeChanged()
    }

    private fun joinByCode(code: String) {
        OverlayApi.post(this, "JoinRoom", JSONObject().put("code", code).toString(), notifyError = true) { data ->
            if (data != null) {
                Toast.makeText(this, "已加入 $code", Toast.LENGTH_SHORT).show()
                setLocalSession(localJoinedSession(data, code))
                refresh(force = true)
                switchTab(TAB_ROOM)
            } else {
                Toast.makeText(
                    this,
                    lastApiError ?: "加入失败 · 该房间可能需要密码，去「加房」填密码",
                    Toast.LENGTH_LONG
                ).show()
            }
        }
    }

    /* ==================== 房内页 ==================== */

    private fun buildRoomPage(): ScrollView {
        val (scroll, col) = newPageScroll()

        // ---- 房间卡 ----
        val head = theme.card()
        val titleRow = theme.row()
        roomNameView = TextView(this).apply {
            text = "未在房间"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
            setTextColor(theme.ink)
            typeface = Typeface.DEFAULT_BOLD
            isSingleLine = true
            ellipsize = android.text.TextUtils.TruncateAt.END
        }
        titleRow.addView(roomNameView, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        roomPill = TextView(this).apply {
            text = "空闲"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
            setTextColor(theme.inkMuted)
            setPadding(theme.dp(8), theme.dp(3), theme.dp(8), theme.dp(3))
            background = theme.roundRect(theme.field, 8)
        }
        titleRow.addView(roomPill)
        head.addView(titleRow)

        // 房号（大号等宽，可点复制）
        roomCodeView = TextView(this).apply {
            text = "------"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 26f)
            setTextColor(theme.accent)
            typeface = Typeface.MONOSPACE
            letterSpacing = 0.14f
            gravity = Gravity.CENTER
            setPadding(0, theme.dp(10), 0, theme.dp(10))
            isClickable = true
            setOnClickListener {
                if (session.inRoom && session.code.isNotEmpty()) copy(session.code)
            }
        }
        head.addView(roomCodeView)

        addrView = TextView(this).apply {
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
            setTextColor(theme.accent)
            typeface = Typeface.MONOSPACE
            gravity = Gravity.CENTER
            background = theme.roundRect(theme.accentWeak, 9)
            setPadding(theme.dp(10), theme.dp(10), theme.dp(10), theme.dp(10))
            visibility = View.GONE
            isClickable = true
            setOnClickListener {
                if (session.inRoom && conn.address.isNotEmpty()) copy(conn.address)
            }
        }
        head.addView(addrView, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { topMargin = theme.dp(6) })

        phaseView = theme.hint("")
        head.addView(phaseView)
        connDetail = theme.hint("", theme.inkMuted)
        head.addView(connDetail)
        col.addView(head)

        // ---- 房主设置（仅房主可见） ----
        roomSettingsHost = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
        }
        col.addView(roomSettingsHost)

        // ---- 操作 ----
        val leave = theme.dangerButton("离开房间", 44).apply {
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(44)
            ).apply { topMargin = theme.dp(16) }
            setOnClickListener { leaveRoom() }
        }
        col.addView(leave)

        return scroll
    }

    private fun refreshRoomPage() {
        if (!session.inRoom) {
            roomNameView?.text = "未在房间"
            roomPill?.text = "空闲"
            roomPill?.setTextColor(theme.inkMuted)
            roomPill?.background = theme.roundRect(theme.field, 8)
            roomCodeView?.text = "------"
            addrView?.visibility = View.GONE
            phaseView?.text = "去「建房」或「加房」开一局吧"
            phaseView?.setTextColor(theme.inkMuted)
            connDetail?.text = ""
            roomSettingsHost?.visibility = View.GONE
            updateDot()
            return
        }
        // 房名/房号/身份全部来自同一份 session 快照，
        // 在完整 GUI 里建房/加房后，这里轮询到的也是同一间房。
        roomNameView?.text = session.title()
        val isHost = session.isHost
        roomPill?.text = session.roleLabel()
        roomPill?.setTextColor(if (isHost) theme.ok else theme.accent)
        roomPill?.background = theme.roundRect(
            if (isHost) 0xFFE8F7EE.toInt() else theme.accentWeak, 8
        )
        roomCodeView?.text = if (session.code.isEmpty()) "------" else session.code

        if (isHost) {
            val host = roomSettingsHost
            if (host != null) {
                if (host.childCount == 0) buildRoomSettings()
                host.visibility = View.VISIBLE
                syncHostSettings()
            }
        } else {
            roomSettingsHost?.visibility = View.GONE
        }
        renderConnection()
    }

    /** 仅按当前快照刷新房主设置；正在编辑的字段不硬覆盖，等保存后再对齐。 */
    private fun syncHostSettings(force: Boolean = false) {
        val nameInput = settingsNameInput ?: return
        if (force) {
            settingsNameDirty = false
            settingsVisDirty = false
        }
        if (!settingsNameDirty) {
            val desired = session.settingsName()
            if (nameInput.text.toString() != desired) {
                settingsSyncing = true
                nameInput.setText(desired)
                nameInput.setSelection(desired.length)
                settingsSyncing = false
            }
        }
        val sw = settingsVisSwitch
        if (sw != null && !settingsVisDirty) {
            if ((sw.tag as? Boolean) != session.visible) {
                sw.tag = session.visible
                renderSwitch(sw)
            }
        }
    }

    private fun buildRoomSettings() {
        val host = roomSettingsHost ?: return
        val card = theme.card()
        card.addView(theme.sectionLabel("房间设置"))

        card.addView(theme.fieldLabel("房间名"))
        val nameInput = theme.input("房间名").apply {
            setText(session.settingsName())
            addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
                override fun afterTextChanged(s: Editable?) {
                    if (!settingsSyncing) settingsNameDirty = true
                }
            })
        }
        settingsNameInput = nameInput
        card.addView(nameInput)

        val visRow = theme.row().apply { setPadding(0, theme.dp(8), 0, 0) }
        val visLabel = theme.fieldLabel("在大厅显示").apply { setPadding(0, 0, 0, 0) }
        visRow.addView(visLabel, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        val visSwitch = makeSwitch(session.visible).apply {
            setOnClickListener {
                tag = !(tag as? Boolean ?: false)
                settingsVisDirty = true
                renderSwitch(this)
            }
        }
        settingsVisSwitch = visSwitch
        visRow.addView(visSwitch)
        card.addView(visRow)

        val save = theme.secondaryButton("保存设置", 40).apply {
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(40)
            ).apply { topMargin = theme.dp(10) }
            setOnClickListener {
                val body = JSONObject().apply {
                    val n = nameInput.text.toString().trim()
                    if (n.isNotEmpty()) put("name", n)
                    put("visible", visSwitch.tag as? Boolean ?: true)
                }
                OverlayApi.post(this@OverlayService, "SendRoomUpdate", body.toString(), notifyError = true) { result ->
                    if (result == null) {
                        Toast.makeText(
                            this@OverlayService,
                            lastApiError ?: "保存失败",
                            Toast.LENGTH_SHORT
                        ).show()
                        return@post
                    }
                    settingsNameDirty = false
                    settingsVisDirty = false
                    Toast.makeText(this@OverlayService, "已保存", Toast.LENGTH_SHORT).show()
                    refresh(force = true)
                }
            }
        }
        card.addView(save)
        host.addView(card)
    }

    private fun leaveRoom() {
        OverlayApi.post(this, "LeaveRoom", "{}", notifyError = true) { result ->
            if (result == null) {
                Toast.makeText(this, lastApiError ?: "离开失败，请稍后再试", Toast.LENGTH_SHORT).show()
                refresh(force = true)
                return@post
            }
            Toast.makeText(this, "已离开房间", Toast.LENGTH_SHORT).show()
            setLocalSession(OverlaySession())
            refresh(force = true)
            switchTab(TAB_CREATE)
        }
    }

    /* ==================== 通用控件 ==================== */

    /**
     * Tab 页的滚动容器：内容少 → 高度跟随内容；内容多 → 封顶并滚动。
     * ScrollView 原生没有 maxHeight，所以这里用子类量完后夹一次高度。
     */
    private fun newPageScroll(): Pair<ScrollView, LinearLayout> {
        val scroll = newScroll()
        val col = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(theme.dp(PAGE_PAD), 0, theme.dp(PAGE_PAD), theme.dp(PAGE_PAD))
        }
        scroll.addView(col, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT
        ))
        return scroll to col
    }

    private fun newScroll(): ScrollView {
        // 内容上限 = min(配置上限, 屏幕能给面板的空间)
        //
        // 关键：要扣掉「标题栏 + Tab 条 + 面板上下留白」这些固定开销，
        // 而不是只按屏幕高度估。之前少扣了这部分，内容区比面板实际可用高度
        // 高出约 100dp，结果底部按钮被面板下沿整齐砍掉一截。
        return CappedScrollView(this, contentCapPx())
    }

    /** 选择器样式的字段（点击弹选项），右边带 ▾ */
    private fun pickerField(current: String, onClick: () -> Unit): TextView = TextView(this).apply {
        text = current
        setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
        setTextColor(theme.ink)
        gravity = Gravity.CENTER_VERTICAL
        isClickable = true
        background = theme.roundRect(theme.field, 9, 1, theme.border)
        setPadding(theme.dp(12), 0, theme.dp(12), 0)
        layoutParams = LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(42)
        )
        setOnClickListener { onClick() }
    }

    /** 开关（用 tag 存布尔，外观是胶囊+圆点） */
    private fun makeSwitch(initial: Boolean): TextView = TextView(this).apply {
        tag = initial
        setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
        gravity = Gravity.CENTER
        setPadding(theme.dp(10), theme.dp(4), theme.dp(10), theme.dp(4))
        fun render() {
            val on = tag as? Boolean ?: false
            text = if (on) "已开启" else "已关闭"
            setTextColor(if (on) Color.WHITE else theme.inkMuted)
            background = theme.roundRect(if (on) theme.accent else theme.field, 20, 1, theme.border)
        }
        render()
        isClickable = true
        setOnClickListener {
            tag = !(tag as? Boolean ?: false)
            render()
        }
        layoutParams = LinearLayout.LayoutParams(theme.dp(84), theme.dp(36))
    }

    private fun renderSwitch(sw: TextView) {
        val on = sw.tag as? Boolean ?: false
        sw.text = if (on) "已开启" else "已关闭"
        sw.setTextColor(if (on) Color.WHITE else theme.inkMuted)
        sw.background = theme.roundRect(if (on) theme.accent else theme.field, 20, 1, theme.border)
    }

    /**
     * 通用选项弹层（分类 / 加载器）。
     *
     * 关键点：它挂在**面板内部**（panel 这个 FrameLayout）而不是另开一个 WindowManager 窗口。
     * 上一版是另开窗口并复用 panelParams，结果窗口和面板一样大、背景不透明，
     * 直接把面板文字盖住了。挂在面板内部后，遮罩只覆盖面板范围，尺寸天然正确。
     */
    private fun showPicker(
        title: String,
        options: List<Pair<String, String>>,
        current: String,
        onPick: (String) -> Unit
    ) {
        closePicker()

        val mask = FrameLayout(this).apply {
            // 半透明压暗：让下面的表单仍可见（知道自己在选什么），但不抢注意力
            setBackgroundColor(0x99000000.toInt())
            isClickable = true
            setOnClickListener { closePicker() }
        }

        val sheet = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = theme.roundRect(0xFFFFFFFF.toInt(), 16)
            setPadding(theme.dp(14), theme.dp(12), theme.dp(14), theme.dp(14))
        }

        val titleView = TextView(this).apply {
            text = title
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
            setTextColor(theme.ink)
            typeface = Typeface.DEFAULT_BOLD
            setPadding(0, 0, 0, theme.dp(8))
        }
        sheet.addView(titleView)

        val listScroll = ScrollView(this).apply { hideScrollbar() }
        val list = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        listScroll.addView(list)
        options.forEach { (value, label) ->
            val item = TextView(this).apply {
                text = label
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                setTextColor(if (value == current) theme.accent else theme.ink)
                typeface = if (value == current) Typeface.DEFAULT_BOLD else Typeface.DEFAULT
                setPadding(theme.dp(10), theme.dp(12), theme.dp(10), theme.dp(12))
                isClickable = true
                setOnClickListener {
                    onPick(value)
                    closePicker()
                }
            }
            list.addView(item, LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
            ))
            list.addView(View(this).apply { setBackgroundColor(theme.divider) },
                LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(1)))
        }
        sheet.addView(listScroll, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(240)
        ))

        val cancel = theme.plainButton("取消", 40).apply {
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT, theme.dp(40)
            ).apply { topMargin = theme.dp(10) }
            setOnClickListener { closePicker() }
        }
        sheet.addView(cancel)

        mask.addView(sheet, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT
        ).apply { gravity = Gravity.BOTTOM })

        // 挂到面板最上层：面板是 FrameLayout，后加的自然盖在前面内容上面
        panel?.addView(mask, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT
        ))
        pickerMask = mask
    }

    private var pickerMask: FrameLayout? = null

    private fun closePicker() {
        val mask = pickerMask ?: return
        try {
            panel?.removeView(mask)
        } catch (_: Throwable) {
        }
        pickerMask = null
    }

    private fun showCategoryPicker() {
        OverlayApi.post(this, "GetCategories", "{}") { data ->
            val opts = ArrayList<Pair<String, String>>()
            opts.add("" to "未分类")
            if (data != null) {
                val keys = data.keys()
                while (keys.hasNext()) {
                    val k = keys.next()
                    opts.add(k to data.optString(k, k))
                }
            }
            if (opts.size == 1) {
                // 拉不到分类表时给一套常用兜底，别让下拉只有一个选项
                CATEGORY_FALLBACK.forEach { (k, label) -> opts.add(k to label) }
            }
            showPicker("房间分类", opts, selectedCategory) { v ->
                selectedCategory = v
                selCategory?.text = if (v.isEmpty()) "未分类"
                else opts.firstOrNull { it.first == v }?.second ?: v
            }
        }
    }

    /* ==================== 位置与窗口 ==================== */

    private fun applyBubblePos(animate: Boolean = true) {
        val params = bubbleParams ?: return
        val oldX = params.x
        params.x = bubbleX
        params.y = bubbleY

        if (!attached) return
        try {
            if (animate && oldX != bubbleX) animateBubbleX(oldX, bubbleX)
            else safeUpdate(bubbleWin, params)
        } catch (_: Throwable) {
        }
    }

    private fun cancelBubbleMove() {
        bubbleMoveToken++
        ui.removeCallbacksAndMessages(MOVE_TAG)
    }

    private fun animateBubbleX(from: Int, to: Int) {
        val token = ++bubbleMoveToken
        val dur = 200
        val t0 = SystemClock.elapsedRealtime()
        val ease: Interpolator = DecelerateInterpolator()
        val step = object : Runnable {
            override fun run() {
                if (token != bubbleMoveToken) return
                val el = SystemClock.elapsedRealtime() - t0
                val f = if (el >= dur) 1f else ease.getInterpolation(el / dur.toFloat())
                bubbleParams!!.x = from + ((to - from) * f).toInt()
                safeUpdate(bubbleWin, bubbleParams)
                if (el < dur) ui.postDelayed(this, 16)
            }
        }
        ui.post(step)
    }

    /** 松手吸附到最近的左右边缘；BAR/ICON 都不许被甩出屏幕。 */
    private fun snapToEdge() {
        refreshScreenSize()
        val margin = theme.dp(OverlayFormat.EDGE_MARGIN_DP)
        if (bubbleWidthPx <= 0) applyBubbleModeVisual()
        bubbleX = OverlayFormat.snapX(bubbleX, bubbleWidthPx, screenW, margin)
        bubbleY = OverlayFormat.clampY(bubbleY, bubbleHeightPx, screenH, margin)
        applyBubblePos(true)
        if (bubbleMode == BubbleMode.ICON) armAutoRetract() else cancelAutoRetract()
        if (expanded) clampPanelIntoScreen()
    }

    /**
     * 面板「初始落位」：**只在展开的那一刻算一次**。
     *
     * 之后位置完全属于玩家——拖动就是拖动，任何后续布局变化
     * （切 Tab、内容变高、键盘弹出）都**不许**再调用本函数，
     * 否则玩家往西拖、容器往东闪，就是"死活不跟手"。
     * 唯一例外：面板比屏幕还大时夹进屏幕（见 clampPanelIntoScreen）。
     */
    private fun positionPanel() {
        val p = panel ?: return
        val params = panelParams ?: return
        val margin = theme.dp(PANEL_SCREEN_MARGIN_DP)
        val panelW = panelWidthPx(margin)

        // 横向：贴长条哪一侧就对齐哪一侧，并留边距
        val barCx = bubbleX + bubbleWidthPx / 2
        var x = if (barCx < screenW / 2) bubbleX else bubbleX + bubbleWidthPx - panelW
        x = clamp(x, margin, maxOf(margin, screenW - margin - panelW))

        // 纵向：先按可用高度给面板"封顶"，再决定往下展开还是上翻。
        //
        // 之前只 clamp y、不限制高度：面板比屏幕还高时，
        // 无论怎么夹都会有一截（通常是底部的提交按钮）被屏幕砍掉。
        // 可用高度：屏幕高减去上下留白
        val availH = (screenH - margin * 2).coerceAtLeast(theme.dp(240))
        // 窗口高度 = 固定开销(chrome) + 内容上限，再与屏幕可用高度取小。
        //
        // 不能直接用 panel.measuredHeight：它是"内容想要多高"，
        // 内容超长时这个值本身就大于屏幕，拿它当窗口高度只会把底部推出屏幕。
        val wantsH = theme.dp(PANEL_CHROME_DP) + contentCapPx()
        val measured = if (p.measuredHeight > 0) p.measuredHeight else wantsH
        val panelH = minOf(measured, wantsH, availH)
        var y = bubbleY
        if (y + panelH > screenH - margin) y = bubbleY + bubbleHeightPx - panelH
        y = clamp(y, margin, maxOf(margin, screenH - margin - panelH))

        params.width = panelW
        params.x = x
        params.y = y
        // 显式给窗口高度上限：WRAP_CONTENT 下窗口会跟着内容长到屏幕外，
        // 系统不会替你裁，结果就是底部按钮"消失"在屏幕下沿。
        // 用 EXACTLY 语义的像素值把窗口钉在可用高度内，超出部分交给内部 ScrollView。
        params.height = panelH
        if (attached && panelWin?.parent != null) safeUpdate(panelWin, params)
    }

    /**
     * 只夹紧、不重排：面板变大或被拖出屏幕时把它拉回来，
     * 但**绝不改变玩家已经选好的位置**（除非真的越界了）。
     */
    private fun clampPanelIntoScreen() {
        val params = panelParams ?: return
        val p = panel ?: return
        val maxX = maxOf(0, screenW - p.width)
        val maxY = maxOf(0, screenH - p.height)
        val nx = clamp(params.x, 0, maxX)
        val ny = clamp(params.y, 0, maxY)
        if (nx != params.x || ny != params.y) {
            params.x = nx
            params.y = ny
            if (attached && panelWin?.parent != null) safeUpdate(panelWin, params)
        }
    }

    private fun safeUpdate(view: View?, params: WindowManager.LayoutParams?) {
        if (view == null || params == null) return
        try {
            if (view.parent != null) wm.updateViewLayout(view, params)
        } catch (_: Throwable) {
        }
    }

    /* ==================== 展开 / 收起 ==================== */

    private fun expand() {
        if (expanded) return
        cancelAutoRetract()
        // 展开前校准一次屏幕尺寸：从竖屏游戏切到横屏全屏，尺寸可能刚变过
        refreshScreenSize()
        expanded = true
        positionPanel()
        refreshTabStyles()
        if (attached) {
            try {
                wm.removeView(bubbleWin)
            } catch (_: Throwable) {
            }
        }
        try {
            panelWin!!.alpha = 0f
            panelWin!!.translationY = theme.dp(10).toFloat()
            if (panelWin!!.parent == null) wm.addView(panelWin, panelParams)
            // 面板开着时必须可聚焦：否则 EditText 拿不到焦点、输入法弹不出来。
            // 配合 FLAG_NOT_TOUCH_MODAL，面板外的触摸仍然穿透给游戏。
            setFocusable(true)
            // 返回键收起面板（可聚焦窗口会先收到按键）
            panelWin!!.isFocusableInTouchMode = true
            panelWin!!.setOnKeyListener { _, keyCode, event ->
                if (keyCode == android.view.KeyEvent.KEYCODE_BACK &&
                    event.action == android.view.KeyEvent.ACTION_UP
                ) {
                    collapse()
                    true
                } else false
            }
            panelWin!!.animate().alpha(1f).translationY(0f)
                .setDuration(220)
                .setInterpolator(DecelerateInterpolator())
                .start()
            panelWin!!.post {
                applyTabIndicator()
                // 首帧测量完成后再落一次位：展开瞬间 measuredHeight 还是 0，
                // 用的是估算上限，不校正的话面板会顶到屏幕外。
                positionPanel()
            }
        } catch (e: Throwable) {
            Log.e(TAG, "panel addView failed: $e", e)
        }
        // 收着时后台在 GUI 进了房：展开直接落到房内页；停在房内页则按最新快照重画一次
        if (autoRoomOnExpand) {
            autoRoomOnExpand = false
            if (session.inRoom) {
                if (activeTab != TAB_ROOM) switchTab(TAB_ROOM) else refreshRoomPage()
            }
        } else if (activeTab == TAB_ROOM) {
            refreshRoomPage()
        }
        ui.removeCallbacks(refreshTask)
        refresh(force = true)
        ui.postDelayed(refreshTask, if (expanded) 1500 else 3000)
    }

    private fun collapse(animate: Boolean = true) {
        if (!expanded) return
        expanded = false
        setFocusable(false)
        // 弹层若还开着，一并收掉，否则会留在屏幕上
        closePicker()

        val doRemove = {
            if (attached) {
                try {
                    wm.removeView(panelWin)
                } catch (_: Throwable) {
                }
                try {
                    if (bubbleWin!!.parent == null) {
                        setBubbleMode(BubbleMode.BAR)
                        bubbleParams!!.x = bubbleX
                        bubbleParams!!.y = bubbleY
                        wm.addView(bubbleWin, bubbleParams)
                        applyBubblePos(false)
                        bubbleWin!!.alpha = 0f
                        bubbleWin!!.scaleX = 0.9f
                        bubbleWin!!.scaleY = 0.9f
                        bubbleWin!!.animate().alpha(1f).scaleX(1f).scaleY(1f)
                            .setDuration(160)
                            .setInterpolator(DecelerateInterpolator())
                            .start()
                    }
                } catch (_: Throwable) {
                }
            }
        }

        if (animate && panelWin?.parent != null) {
            panelWin!!.animate().alpha(0f).translationY(theme.dp(8).toFloat())
                .setDuration(180)
                .setInterpolator(AccelerateInterpolator())
                .withEndAction { doRemove() }
                .start()
        } else {
            doRemove()
        }
    }

    /** 输入框需要键盘时临时切成可聚焦；收起必须换回来，否则会吞掉游戏按键 */
    private fun setFocusable(focusable: Boolean) {
        val params = panelParams ?: return
        if (panelWin == null) return
        val base = WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL or
            WindowManager.LayoutParams.FLAG_ALT_FOCUSABLE_IM
        params.flags = if (focusable) base else base or WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE
        safeUpdate(panelWin, params)
    }

    private fun attach() {
        if (attached) return
        try {
            if (bubbleWidthPx <= 0) applyBubbleModeVisual()
            val margin = theme.dp(OverlayFormat.EDGE_MARGIN_DP)
            bubbleX = OverlayFormat.clampX(bubbleX, bubbleWidthPx, screenW, margin)
            bubbleY = OverlayFormat.clampY(bubbleY, bubbleHeightPx, screenH, margin)
            bubbleParams!!.width = bubbleWidthPx
            bubbleParams!!.height = bubbleHeightPx
            bubbleParams!!.x = bubbleX
            bubbleParams!!.y = bubbleY
            wm.addView(bubbleWin, bubbleParams)
            attached = true
            if (bubbleMode == BubbleMode.ICON) armAutoRetract()
            if (expanded) wm.addView(panelWin, panelParams)
        } catch (e: Throwable) {
            Log.e(TAG, "addView failed: $e", e)
            attached = false
        }
    }

    private fun detach() {
        if (!attached) return
        cancelAutoRetract()
        closePicker()
        try {
            wm.removeView(panelWin)
        } catch (_: Throwable) {
        }
        try {
            wm.removeView(bubbleWin)
        } catch (_: Throwable) {
        }
        attached = false
    }

    /* ==================== 状态轮询 ==================== */

    private fun startPolling() {
        polling = true
        // 每次浮出（从应用切回游戏）立即拉一次，不受旧轮询排期影响。
        ui.removeCallbacks(refreshTask)
        refresh(force = true)
        ui.postDelayed(refreshTask, if (expanded) 1500 else 3000)
    }

    private val refreshTask = object : Runnable {
        override fun run() {
            if (attached) {
                refresh()
                ui.postDelayed(this, if (expanded) 1500 else 3000)
            } else {
                ui.postDelayed(this, 3000)
            }
        }
    }

    /**
     * 拉一次会话 + 连接快照。
     * 同一时间只允许一批请求在飞：慢网络下不会堆叠；force=true 时作废在飞结果并补拉最新
     * （本地建房/加房/离房/保存后必须用，避免旧响应把界面盖回旧状态）。
     */
    private fun refresh(force: Boolean = false) {
        if (refreshInFlight) {
            if (force) {
                refreshEpoch++
                refreshQueued = true
            }
            return
        }
        refreshInFlight = true
        val epoch = ++refreshEpoch
        var remaining = 2
        val finish: () -> Unit = {
            remaining--
            if (remaining == 0) {
                refreshInFlight = false
                if (refreshQueued) {
                    refreshQueued = false
                    refresh(force = true)
                }
            }
        }
        OverlayApi.post(this, "GetSessionState", "{}") { sess ->
            try {
                // 迟到的旧轮询结果直接丢弃，避免网络抖动把新状态盖回旧状态。
                if (epoch == refreshEpoch && sess != null) {
                    val room = OverlayApi.obj(sess, "room")
                    val next = OverlaySession.fromSnapshot(
                        state = OverlayApi.str(sess, "state"),
                        code = OverlayApi.str(room, "code"),
                        name = OverlayApi.str(room, "name"),
                        visible = room?.optBoolean("visible", true) ?: true
                    )
                    applySessionSnapshot(next, epoch)
                }
            } finally {
                finish()
            }
        }
        // 连接状态：地址在连通后才有，阶段在连接中显示
        OverlayApi.post(this, "GetConnState", "{}") { data ->
            try {
                if (epoch == refreshEpoch && data != null) {
                    conn = OverlayConn(
                        status = OverlayApi.str(data, "status"),
                        phase = OverlayApi.str(data, "phase"),
                        address = OverlayApi.str(data, "address"),
                        detail = OverlayApi.str(data, "detail")
                    )
                    latestConnEpoch = epoch
                    if (expanded && activeTab == TAB_ROOM) {
                        renderConnection()
                        clampPanelIntoScreen()
                    } else {
                        updateDot()
                    }
                }
            } finally {
                finish()
            }
        }
    }

    /** 本地刚完成建房/加房/离房时先落到同一份 session，页面立刻有正确数据，随后再拉服务端快照。 */
    private fun setLocalSession(next: OverlaySession) {
        val prev = session
        val transition = overlayTransition(prev, next)
        session = next
        if (transition.enteredRoom || transition.leftRoom || transition.roomChanged || transition.roleChanged) {
            conn = OverlayConn()
            latestConnEpoch = 0
            settingsNameDirty = false
            settingsVisDirty = false
        }
        if (transition.leftRoom) autoRoomOnExpand = false
        updateDot()
    }

    private fun applySessionSnapshot(next: OverlaySession, epoch: Long) {
        val prev = session
        val transition = overlayTransition(prev, next)
        session = next
        if (transition.leftRoom) {
            conn = OverlayConn()
            latestConnEpoch = 0
            autoRoomOnExpand = false
            settingsNameDirty = false
            settingsVisDirty = false
        }
        if (transition.enteredRoom || transition.roomChanged || transition.roleChanged) {
            // 同批 GetConnState 已回来就复用；否则先清掉上一局的残留连接信息。
            if (latestConnEpoch != epoch) conn = OverlayConn()
            settingsNameDirty = false
            settingsVisDirty = false
        }
        refreshTabStyles()
        if (!next.inRoom) {
            if (expanded && activeTab == TAB_ROOM) refreshRoomPage() else updateDot()
            return
        }
        if (transition.enteredRoom) {
            // 在完整 GUI 里进了房：浮窗展开着就直接切到房内页；收起着就等展开时切。
            if (expanded) {
                if (activeTab != TAB_ROOM) switchTab(TAB_ROOM) else refreshRoomPage()
            } else {
                autoRoomOnExpand = true
            }
        } else if (expanded && activeTab == TAB_ROOM) {
            refreshRoomPage()
        }
        updateDot()
    }

    /** 连接卡完全由 session + conn 两份快照派生，不再各自直接改控件。 */
    private fun renderConnection() {
        if (!session.inRoom) {
            addrView?.visibility = View.GONE
            phaseView?.text = "去「建房」或「加房」开一局吧"
            phaseView?.setTextColor(theme.inkMuted)
            connDetail?.text = ""
            updateDot()
            return
        }
        when (conn.status) {
            "success" -> {
                if (conn.address.isNotEmpty()) {
                    addrView?.text = "${conn.address}  点按复制"
                    addrView?.visibility = View.VISIBLE
                } else {
                    addrView?.visibility = View.GONE
                }
                phaseView?.text = "已连通 · ${OverlayFormat.phaseLabel(conn.phase)}"
                phaseView?.setTextColor(theme.ok)
                connDetail?.text = ""
            }
            "trying" -> {
                addrView?.visibility = View.GONE
                phaseView?.text = "正在连接 · ${OverlayFormat.phaseLabel(conn.phase)}"
                phaseView?.setTextColor(theme.warn)
                connDetail?.text = conn.detail
            }
            "failed" -> {
                addrView?.visibility = View.GONE
                phaseView?.text = "连接失败"
                phaseView?.setTextColor(theme.danger)
                connDetail?.text = if (conn.detail.isEmpty()) "打开应用看详细原因" else conn.detail
            }
            else -> {
                addrView?.visibility = View.GONE
                phaseView?.text = "等待连接…"
                phaseView?.setTextColor(theme.inkMuted)
                connDetail?.text = ""
            }
        }
        updateDot()
    }

    /** 气泡/竖条颜色唯一出口：无房恒灰；有房才看连接态。 */
    private fun updateDot() {
        if (!session.inRoom) {
            setDot(theme.inkMuted)
            return
        }
        val color = when (conn.status) {
            "success" -> theme.ok
            "trying" -> theme.warn
            "failed" -> theme.danger
            else -> if (session.isHost) theme.ok else theme.accent
        }
        setDot(color)
    }

    /**
     * 后端返回的错误原因。OverlayApi 在 notifyError=true 时把 message 写进
     * OverlayApi.lastError；这里直接转发，避免维护一个永远为 null 的死字段
     * （三处提示此前因此永远走兜底文案）。
     */
    private val lastApiError: String?
        get() = OverlayApi.lastError

    private fun copy(text: String) {
        try {
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            cm.setPrimaryClip(ClipData.newPlainText("VoxLink", text))
            Toast.makeText(this, "已复制 $text", Toast.LENGTH_SHORT).show()
        } catch (_: Exception) {
        }
    }

    private fun setDot(color: Int) {
        dot?.background = theme.oval(color)
        barGrip?.background = theme.roundRect(color, 2)
    }

    private fun clamp(v: Int, lo: Int, hi: Int): Int = if (v < lo) lo else minOf(v, hi)

    /* ==================== 通知 ==================== */

    private fun createChannel() {
        val nm = getSystemService(NotificationManager::class.java) ?: return
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, getString(R.string.notif_overlay), NotificationManager.IMPORTANCE_MIN)
        )
    }

    private fun buildNotification(): Notification {
        val open = Intent(this, MainActivity::class.java).setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP)
        val pi = PendingIntent.getActivity(
            this, 0, open, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.notif_overlay))
            .setContentText("游戏内可直接建房 / 加房 / 看大厅")
            .setSmallIcon(R.drawable.ic_notify)
            .setContentIntent(pi)
            .setOngoing(true)
            .build()
    }

    /**
     * 横竖屏切换。
     *
     * 玩家在 MC 里进出全屏、转屏都会触发这里。旧实现完全没处理：
     * screenW/screenH 只在 buildViews 里读一次，转屏后就全错——
     * 长条落在屏幕外、面板按旧宽度算、内容区按旧高度算，整个错位。
     */
    override fun onConfigurationChanged(newConfig: android.content.res.Configuration) {
        super.onConfigurationChanged(newConfig)
        val oldW = screenW
        val oldH = screenH
        val oldBubbleW = if (bubbleWidthPx > 0) bubbleWidthPx else theme.dp(OverlayFormat.BAR_W_DP)
        val wasLeft = bubbleX + oldBubbleW / 2 < oldW / 2
        refreshScreenSize()
        if (screenW == oldW && screenH == oldH) return
        if (bubbleWidthPx <= 0) applyBubbleModeVisual()
        val margin = theme.dp(OverlayFormat.EDGE_MARGIN_DP)
        Log.i(TAG, "config changed: ${screenW}x${screenH} landscape=${isLandscape()} cap=${contentCapPx()}")

        // 转屏后始终保持原来的左右贴边侧与相对高度，绝不把气泡留在新屏幕正中间
        bubbleX = if (wasLeft) margin else maxOf(margin, screenW - bubbleWidthPx - margin)
        bubbleY = OverlayFormat.scaledY(bubbleY, oldH, screenH, bubbleHeightPx, margin)
        bubbleParams?.let { params ->
            params.width = bubbleWidthPx
            params.height = bubbleHeightPx
            params.x = bubbleX
            params.y = bubbleY
            if (bubbleWin?.parent != null) safeUpdate(bubbleWin, params)
        }

        if (expanded) {
            refreshScrollCaps()
            positionPanel()
            panel?.post { if (expanded) positionPanel() }
        }
    }

    /** 转屏只更新滚动区高度上限，保留各页已输入内容与已选状态。 */
    private fun refreshScrollCaps() {
        val cap = contentCapPx()
        (pageCreate as? CappedScrollView)?.updateMaxHeight(cap)
        (pageJoin as? CappedScrollView)?.updateMaxHeight(cap)
        (pageLobby as? CappedScrollView)?.updateMaxHeight(cap)
        (pageRoom as? CappedScrollView)?.updateMaxHeight(cap)
        pageCreate?.requestLayout()
        pageJoin?.requestLayout()
        pageLobby?.requestLayout()
        pageRoom?.requestLayout()
    }

    override fun onDestroy() {
        cancelAutoRetract()
        ui.removeCallbacks(refreshTask)
        detach()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null


    companion object {
        private const val TAG = "VoxLinkOverlay"
        private const val CHANNEL_ID = "overlay"
        private const val NOTIFY_ID = 2

        const val ACTION_SHOW = "top.voxdev.voxlinkapp.OVERLAY_SHOW"
        const val ACTION_HIDE = "top.voxdev.voxlinkapp.OVERLAY_HIDE"
        const val ACTION_SET_FOREGROUND = "top.voxdev.voxlinkapp.OVERLAY_FG"

        // 收起态细条 10×44dp / 图标 48×48dp，常量统一放 OverlayFormat 便于单测

        private const val PANEL_W_DP = 330

        /** 横屏面板宽度：横屏最缺高度，给更宽的版式减少纵向滚动 */
        private const val PANEL_W_LAND_DP = 400

        /** 面板与屏幕边缘的留白 */
        private const val PANEL_SCREEN_MARGIN_DP = 12

        /** 横屏额外让位：状态栏 + 手势条 */
        private const val STATUS_BAR_ALLOWANCE_DP = 32

        /** 页面左右内边距：所有内容离面板边缘的统一留白（14dp，别让按钮啃边） */
        private const val PAGE_PAD = 16
        private const val PANEL_CONTENT_MAX_DP = 560

        /** 面板固定开销：标题栏 + Tab 条 + 上下留白（不含内容区） */
        private const val PANEL_CHROME_DP = 112

        private const val TAB_CREATE = 0
        private const val TAB_JOIN = 1
        private const val TAB_LOBBY = 2
        private const val TAB_ROOM = 3

        private val MOVE_TAG = Any()

        private val LOADERS = listOf(
            "" to "不指定",
            "fabric" to "fabric",
            "forge" to "forge",
            "neoforge" to "neoforge",
            "unknown" to "其他/未知"
        )

        private val CATEGORY_FALLBACK = listOf(
            "survival" to "生存",
            "build" to "建筑",
            "tech" to "科技",
            "modpack" to "整合包",
            "mini" to "小游戏",
            "adventure" to "冒险",
            "pvp" to "PVP",
            "creative" to "创造",
            "redstone" to "红石",
            "other" to "其他"
        )

        fun canOverlay(ctx: Context): Boolean = Settings.canDrawOverlays(ctx)

        fun requestOverlay(ctx: Context) {
            try {
                ctx.startActivity(
                    Intent(
                        Settings.ACTION_MANAGE_OVERLAY_PERMISSION,
                        Uri.parse("package:" + ctx.packageName)
                    ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                )
            } catch (_: Exception) {
                try {
                    ctx.startActivity(
                        Intent(Settings.ACTION_MANAGE_OVERLAY_PERMISSION)
                            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    )
                } catch (_: Exception) {
                }
            }
        }
    }
}

/** 彻底隐藏滚动条：不显示、不淡入、不占位。 */
private fun ScrollView.hideScrollbar() {
    isVerticalScrollBarEnabled = false
    isHorizontalScrollBarEnabled = false
    isScrollbarFadingEnabled = true
    scrollBarStyle = View.SCROLLBARS_INSIDE_OVERLAY
    overScrollMode = View.OVER_SCROLL_NEVER
}

/** 带高度上限的 ScrollView：内容不足上限时按内容高度，超出则封顶可滚。 */
private class CappedScrollView(context: android.content.Context, private var maxHeightPx: Int) :
    ScrollView(context) {

    init {
        // 悬浮窗里不需要滚动条：窄面板上那根竖条又细又扎眼，
        // 而且安卓的滚动条会淡入淡出、在游戏画面上闪。内容能滚就够了。
        hideScrollbar()
    }

    fun updateMaxHeight(px: Int) {
        if (px == maxHeightPx) return
        maxHeightPx = px
        requestLayout()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        // 先按"不限高"量一次，拿到内容真实高度
        val unlimited = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED)
        super.onMeasure(widthMeasureSpec, unlimited)
        val contentHeight = measuredHeight
        if (contentHeight > maxHeightPx) {
            // 超上限：用精确高度重新量，ScrollView 内部就会开启滚动
            super.onMeasure(
                widthMeasureSpec,
                MeasureSpec.makeMeasureSpec(maxHeightPx, MeasureSpec.EXACTLY)
            )
        }
    }
}
