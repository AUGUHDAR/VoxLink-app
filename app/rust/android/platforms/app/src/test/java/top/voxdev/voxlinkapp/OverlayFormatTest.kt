package top.voxdev.voxlinkapp

import org.junit.Assert.assertEquals
import org.junit.Test

class OverlayFormatTest {
    @Test
    fun normalizeCode_trimsAndUppercases() {
        assertEquals("AB12CD", OverlayFormat.normalizeCode("  ab12cd "))
        assertEquals("", OverlayFormat.normalizeCode("   "))
    }

    @Test
    fun checkHostPort_distinguishesNotNumberAndRange() {
        assertEquals(PortCheck.Valid(25565), OverlayFormat.checkHostPort(" 25565 "))
        assertEquals(PortCheck.Valid(1024), OverlayFormat.checkHostPort("1024"))
        assertEquals(PortCheck.Valid(65535), OverlayFormat.checkHostPort("65535"))
        assertEquals(PortCheck.NotNumber, OverlayFormat.checkHostPort(""))
        assertEquals(PortCheck.NotNumber, OverlayFormat.checkHostPort("abc"))
        assertEquals(PortCheck.OutOfRange, OverlayFormat.checkHostPort("1023"))
        assertEquals(PortCheck.OutOfRange, OverlayFormat.checkHostPort("65536"))
    }

    @Test
    fun phaseLabel_coversAllKnownPhasesAndFallback() {
        assertEquals("P2P 直连", OverlayFormat.phaseLabel("p2p"))
        assertEquals("直连", OverlayFormat.phaseLabel("direct"))
        assertEquals("玩家中继", OverlayFormat.phaseLabel("prelay"))
        assertEquals("TURN 中继", OverlayFormat.phaseLabel("turn"))
        assertEquals("Happy Link 互通", OverlayFormat.phaseLabel("fed"))
        assertEquals("准备中", OverlayFormat.phaseLabel(""))
        assertEquals("custom", OverlayFormat.phaseLabel("custom"))
    }

    @Test
    fun roomTitleAndPreview() {
        assertEquals("ABC123", OverlayFormat.roomTitle("ABC123", ""))
        assertEquals("小明大厅", OverlayFormat.roomTitle("ABC123", "小明大厅"))
        assertEquals("小明大厅", OverlayFormat.joinPreview("ABC123", "小明大厅", false))
        assertEquals("ABC123 · 需要密码", OverlayFormat.joinPreview("ABC123", "", true))
    }

    @Test
    fun roomMeta_skipsUnknownFields() {
        assertEquals(
            "ABC123 · 1/8 人 · fabric · 1.21.1",
            OverlayFormat.roomMeta("ABC123", 1, 8, "fabric", "1.21.1")
        )
        assertEquals(
            "ABC123 · 0/8 人",
            OverlayFormat.roomMeta("ABC123", 0, 8, "unknown", "unknown")
        )
        assertEquals(
            "ABC123 · 2/8 人 · forge",
            OverlayFormat.roomMeta("ABC123", 2, 8, "forge", "")
        )
    }

    @Test
    fun bubbleSizesMatchRedesign() {
        assertEquals(10 to 44, OverlayFormat.bubbleSizeDp(BubbleMode.BAR))
        assertEquals(48 to 48, OverlayFormat.bubbleSizeDp(BubbleMode.ICON))
        assertEquals(1000L, OverlayFormat.AUTO_RETRACT_MS)
    }

    @Test
    fun snapAndClampKeepBubbleInsideScreen() {
        // 竖屏 1080x2400 贴左/右边缘
        assertEquals(4, OverlayFormat.snapX(10, 48, 1080, 4))
        assertEquals(1028, OverlayFormat.snapX(900, 48, 1080, 4))
        // 横屏转屏后仍贴边，不会跑到屏幕中间
        assertEquals(4, OverlayFormat.snapX(1000, 48, 2400, 4))
        assertEquals(2348, OverlayFormat.snapX(1500, 48, 2400, 4))
        // 任何拖动都不允许被甩出屏幕
        assertEquals(4, OverlayFormat.clampX(-500, 48, 1080, 4))
        assertEquals(1028, OverlayFormat.clampX(5000, 48, 1080, 4))
        assertEquals(4, OverlayFormat.clampY(-80, 48, 800, 4))
        assertEquals(748, OverlayFormat.clampY(2000, 48, 800, 4))
        // 小屏上边距不能把坐标夹反
        assertEquals(4, OverlayFormat.clampX(10, 100, 90, 4))
    }

    @Test
    fun scaledYKeepsRelativeHeightOnRotation() {
        assertEquals(432, OverlayFormat.scaledY(960, 2400, 1080, 48, 4))
        assertEquals(4, OverlayFormat.scaledY(0, 2400, 1080, 48, 4))
        assertEquals(1028, OverlayFormat.scaledY(2399, 2400, 1080, 48, 4))
        assertEquals(300, OverlayFormat.scaledY(900, 2400, 800, 44, 4))
    }

    @Test
    fun pageCount_isAtLeastOne() {
        assertEquals(1, OverlayFormat.pageCount(0, 8))
        assertEquals(1, OverlayFormat.pageCount(8, 8))
        assertEquals(2, OverlayFormat.pageCount(9, 8))
        assertEquals(3, OverlayFormat.pageCount(17, 8))
    }

    @Test
    fun overlaySession_derivesTitleRoleAndVisibilityFromOneSnapshot() {
        val idle = OverlaySession.fromSnapshot("idle", "", "", true)
        assertEquals(false, idle.inRoom)
        assertEquals("未在房间", idle.title())

        val host = OverlaySession.fromSnapshot("hosting", "ABC234", "我的房", false)
        assertEquals(true, host.inRoom)
        assertEquals(true, host.isHost)
        assertEquals("我的房", host.title())
        assertEquals("房主", host.roleLabel())
        assertEquals(false, host.visible)
        assertEquals("我的房", host.settingsName())

        val guest = OverlaySession.fromSnapshot("in_room", "XYZ789", "", true)
        assertEquals(true, guest.inRoom)
        assertEquals(false, guest.isHost)
        assertEquals("XYZ789", guest.title())
        assertEquals("房客", guest.roleLabel())
        assertEquals("XYZ789", guest.settingsName())
    }

    @Test
    fun overlaySession_normalizesTransientStatesToIdle() {
        // degraded / recovered / closed 这类过程态不是“在房里”
        for (state in listOf("degraded", "recovered", "closed", "", "error")) {
            val next = OverlaySession.fromSnapshot(state, "ABC234", "旧名", true)
            assertEquals(false, next.inRoom)
            assertEquals("idle", next.state)
            assertEquals("未在房间", next.title())
        }
        assertEquals(true, isInRoomState("hosting"))
        assertEquals(true, isInRoomState("in_room"))
    }

    @Test
    fun overlayTransition_detectsGuiSideJoinLeaveAndRoomSwap() {
        val idle = OverlaySession.fromSnapshot("idle", "", "", true)
        val host = OverlaySession.fromSnapshot("hosting", "ABC234", "房A", true)
        val guestSame = OverlaySession.fromSnapshot("in_room", "ABC234", "房A", true)
        val other = OverlaySession.fromSnapshot("in_room", "XYZ789", "房B", true)

        val joined = overlayTransition(idle, host)
        assertEquals(true, joined.enteredRoom)
        assertEquals(false, joined.leftRoom)
        assertEquals(false, joined.roomChanged)

        val left = overlayTransition(host, idle)
        assertEquals(true, left.leftRoom)
        assertEquals(false, left.enteredRoom)

        val swap = overlayTransition(host, other)
        assertEquals(true, swap.roomChanged)
        assertEquals(false, swap.enteredRoom)
        assertEquals(false, swap.leftRoom)

        val role = overlayTransition(host, guestSame)
        assertEquals(true, role.roleChanged)
        assertEquals(false, role.roomChanged)
    }

    @Test
    fun overlayConn_defaultsToEmptyIdle() {
        val idle = OverlayConn()
        assertEquals("", idle.status)
        assertEquals("", idle.phase)
        assertEquals("", idle.address)
        assertEquals("", idle.detail)
    }
}