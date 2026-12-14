package top.voxdev.voxlinkapp

import android.content.Context
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.text.InputType
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView

/**
 * 悬浮窗的视觉基元：颜色、圆角、按钮/输入框/卡片的构造。
 *
 * 单独抽出来是因为 OverlayService 已经承担了「窗口生命周期 + 状态机 + 网络轮询」，
 * 再把每个按钮怎么画塞进去就没法读了。这里的函数全部是纯构造器：
 * 不持有窗口引用、不碰 WindowManager，调用方拿到 View 自己决定挂哪里。
 */
internal class OverlayTheme(private val ctx: Context) {

    fun dp(v: Int): Int = (v * ctx.resources.displayMetrics.density).toInt()

    // ---- 色板：与桌面网页端同一套（浅色） ----
    val ink = 0xFF1C2733.toInt()        // 主文字
    val inkSoft = 0xFF5C6B7A.toInt()    // 次级文字
    val inkMuted = 0xFF8A96A3.toInt()   // 提示文字
    val accent = 0xFF2A57B8.toInt()     // 品牌蓝
    val accentWeak = 0xFFEAF0FB.toInt() // 品牌蓝淡底
    val card = 0xFFF7F9FC.toInt()       // 卡片底
    val field = 0xFFF2F5FA.toInt()      // 输入框底
    val border = 0xFFDDE5EC.toInt()     // 描边
    /** 极弱分割线：白底卡片才需要（对齐"去描边牢笼"，≤ 8% 强度） */
    val hairline = 0x14000000
    val divider = 0xFFEDF1F6.toInt()
    val ok = 0xFF16A34A.toInt()
    val warn = 0xFFD97706.toInt()
    val danger = 0xFFDC2626.toInt()
    val surface = 0xFAFBFCFF.toInt()    // 面板底色

    fun roundRect(fill: Int, radiusDp: Int, strokeDp: Int = 0, strokeColor: Int = 0): GradientDrawable =
        GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = dp(radiusDp).toFloat()
            setColor(fill)
            if (strokeDp > 0) setStroke(dp(strokeDp), strokeColor)
        }

    fun oval(fill: Int): GradientDrawable = GradientDrawable().apply {
        shape = GradientDrawable.OVAL
        setColor(fill)
    }

    /** 小标题（分区标题，如「必填」「更多选项」） */
    fun sectionLabel(text: String): TextView = TextView(ctx).apply {
        this.text = text
        setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
        setTextColor(inkMuted)
        typeface = Typeface.DEFAULT_BOLD
        letterSpacing = 0.04f
        setPadding(dp(2), dp(10), 0, dp(4))
    }

    /** 字段标签 */
    fun fieldLabel(text: String): TextView = TextView(ctx).apply {
        this.text = text
        setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
        setTextColor(inkSoft)
        setPadding(dp(2), dp(6), 0, dp(3))
    }

    /** 提示/错误行 */
    fun hint(text: String = "", color: Int = inkMuted): TextView = TextView(ctx).apply {
        this.text = text
        setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
        setTextColor(color)
        setPadding(dp(2), dp(3), dp(2), dp(3))
    }

    fun input(hintText: String, type: Int = InputType.TYPE_CLASS_TEXT): EditText =
        EditText(ctx).apply {
            hint = hintText
            inputType = type
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
            setTextColor(ink)
            setHintTextColor(inkMuted)
            isSingleLine = true
            background = roundRect(field, 9, 1, border)
            setPadding(dp(12), dp(10), dp(12), dp(10))
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            )
        }

    /** 主按钮 / 次按钮 / 幽灵按钮 三种语调 */
    fun primaryButton(text: String, heightDp: Int = 44): TextView =
        button(text, accent, 0xFFFFFFFF.toInt(), heightDp, 11)

    fun secondaryButton(text: String, heightDp: Int = 40): TextView =
        button(text, accentWeak, accent, heightDp, 10)

    fun ghostButton(text: String, heightDp: Int = 36, textSizeSp: Float = 13f): TextView =
        button(text, 0x00000000, inkSoft, heightDp, 9, 1, border, textSizeSp)

    fun dangerButton(text: String, heightDp: Int = 42): TextView =
        button(text, 0x00000000, danger, heightDp, 10, 1, danger)

    fun plainButton(text: String, heightDp: Int = 40): TextView =
        button(text, field, inkSoft, heightDp, 9)

    private fun button(
        text: String,
        bg: Int,
        fg: Int,
        heightDp: Int,
        radiusDp: Int,
        strokeDp: Int = 0,
        strokeColor: Int = 0,
        textSizeSp: Float = 15f
    ): TextView = TextView(ctx).apply {
        this.text = text
        setTextSize(TypedValue.COMPLEX_UNIT_SP, textSizeSp)
        setTextColor(fg)
        gravity = Gravity.CENTER
        includeFontPadding = false
        isSingleLine = true
        typeface = Typeface.DEFAULT_BOLD
        isClickable = true
        isFocusable = false
        background = roundRect(bg, radiusDp, strokeDp, strokeColor)
        setPadding(dp(10), 0, dp(10), 0)
        layoutParams = LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, dp(heightDp)
        )
    }

    /** 卡片容器（浅底 + 描边 + 内边距），承载一组相关字段 */
    fun card(padDp: Int = 12): LinearLayout = LinearLayout(ctx).apply {
        orientation = LinearLayout.VERTICAL
        background = roundRect(card, 12, 1, border)
        setPadding(dp(padDp), dp(padDp), dp(padDp), dp(padDp))
        layoutParams = LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT,
            LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { topMargin = dp(10) }
    }

    fun vgap(heightDp: Int): View = View(ctx).apply {
        layoutParams = LinearLayout.LayoutParams(1, dp(heightDp))
    }

    /** 1dp 分隔线 */
    fun divider(): View = View(ctx).apply {
        setBackgroundColor(this@OverlayTheme.divider)
        layoutParams = LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, dp(1)
        ).apply { topMargin = dp(6); bottomMargin = dp(6) }
    }

    fun row(): LinearLayout = LinearLayout(ctx).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
    }

    /** 均分一行的权重布局参数（n 等分） */
    fun weightLp(weight: Float, heightDp: Int, gapRightDp: Int = 0): LinearLayout.LayoutParams =
        LinearLayout.LayoutParams(0, dp(heightDp), weight).apply {
            if (gapRightDp > 0) rightMargin = dp(gapRightDp)
        }
}
