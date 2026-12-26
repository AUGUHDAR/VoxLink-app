package top.voxdev.voxlinkapp

/** 端口校验结果：区分「不是数字」和「超出范围」，保留原有提示语义。 */
internal sealed interface PortCheck {
    data class Valid(val port: Int) : PortCheck
    data object NotNumber : PortCheck
    data object OutOfRange : PortCheck
}

internal enum class BubbleMode { BAR, ICON }

internal fun isInRoomState(state: String): Boolean = state == "hosting" || state == "in_room"

/**
 * 悬浮窗视图用的会话快照（只收展示需要的最小字段）。
 * 所有界面刷新都从这一份状态派生，避免散落的 inRoom / sessionState / roomCode 各说各话。
 */
internal data class OverlaySession(
    val state: String = "",
    val code: String = "",
    val name: String = "",
    val visible: Boolean = true
) {
    val inRoom: Boolean get() = isInRoomState(state)
    val isHost: Boolean get() = state == "hosting"

    fun title(): String = when {
        !inRoom -> "未在房间"
        name.isNotEmpty() -> name
        code.isNotEmpty() -> code
        else -> "房间"
    }

    fun roleLabel(): String = if (isHost) "房主" else "房客"

    /** 房主设置里的房间名默认值：没有正式名时退回房号，避免空输入框。 */
    fun settingsName(): String = if (name.isNotEmpty()) name else code

    companion object {
        fun fromSnapshot(state: String, code: String, name: String, visible: Boolean): OverlaySession {
            // 快照只认 hosting / in_room；degraded / recovered / closed 等过程态一律按空闲处理。
            val normalized = if (isInRoomState(state)) state else "idle"
            return OverlaySession(normalized, code, name, visible)
        }
    }
}

internal data class OverlayTransition(
    val enteredRoom: Boolean,
    val leftRoom: Boolean,
    val roomChanged: Boolean,
    val roleChanged: Boolean
)

internal fun overlayTransition(prev: OverlaySession, next: OverlaySession): OverlayTransition =
    OverlayTransition(
        enteredRoom = !prev.inRoom && next.inRoom,
        leftRoom = prev.inRoom && !next.inRoom,
        roomChanged = prev.inRoom && next.inRoom && prev.code != next.code,
        roleChanged = next.inRoom && prev.isHost != next.isHost
    )

/** 悬浮窗连接卡快照（后端 GetConnState 的同构最小版本）。 */
internal data class OverlayConn(
    val status: String = "",
    val phase: String = "",
    val address: String = "",
    val detail: String = ""
)

/** 悬浮窗纯展示/校验逻辑，脱离 Android 控件便于单测。 */
internal object OverlayFormat {
    const val ROOM_CODE_LEN = 6
    const val BAR_W_DP = 10
    const val BAR_H_DP = 44
    const val ICON_SIZE_DP = 48
    const val EDGE_MARGIN_DP = 4
    const val AUTO_RETRACT_MS = 1000L

    fun bubbleSizeDp(mode: BubbleMode): Pair<Int, Int> =
        if (mode == BubbleMode.ICON) ICON_SIZE_DP to ICON_SIZE_DP else BAR_W_DP to BAR_H_DP

    fun snapX(x: Int, widthPx: Int, screenW: Int, marginPx: Int): Int =
        if (x + widthPx / 2 < screenW / 2) marginPx
        else maxOf(marginPx, screenW - widthPx - marginPx)

    fun clampX(x: Int, widthPx: Int, screenW: Int, marginPx: Int): Int =
        x.coerceIn(marginPx, maxOf(marginPx, screenW - widthPx - marginPx))

    fun clampY(y: Int, heightPx: Int, screenH: Int, marginPx: Int): Int =
        y.coerceIn(marginPx, maxOf(marginPx, screenH - heightPx - marginPx))

    fun scaledY(y: Int, oldScreenH: Int, newScreenH: Int, heightPx: Int, marginPx: Int): Int {
        val ratio = if (oldScreenH > 0) y.toDouble() / oldScreenH.toDouble() else 0.42
        return clampY((ratio * newScreenH).toInt(), heightPx, newScreenH, marginPx)
    }

    fun normalizeCode(raw: String): String = raw.trim().uppercase()

    fun checkHostPort(raw: String): PortCheck {
        val port = raw.trim().toIntOrNull() ?: return PortCheck.NotNumber
        return if (port in 1024..65535) PortCheck.Valid(port) else PortCheck.OutOfRange
    }

    fun phaseLabel(phase: String): String = when (phase) {
        "p2p" -> "P2P 直连"
        "direct" -> "直连"
        "prelay" -> "玩家中继"
        "turn" -> "TURN 中继"
        "fed" -> "Happy Link 互通"
        else -> if (phase.isEmpty()) "准备中" else phase
    }

    fun roomTitle(code: String, name: String): String = if (name.isEmpty()) code else name

    fun joinPreview(code: String, name: String, hasPassword: Boolean): String =
        roomTitle(code, name) + if (hasPassword) " · 需要密码" else ""

    fun roomMeta(code: String, current: Int, max: Int, loader: String, version: String): String =
        buildList {
            add(code)
            add("$current/$max 人")
            if (loader.isNotEmpty() && loader != "unknown") add(loader)
            if (version.isNotEmpty() && version != "unknown") add(version)
        }.joinToString(" · ")

    fun pageCount(total: Int, pageSize: Int): Int =
        ((total + pageSize - 1) / pageSize).coerceAtLeast(1)
}