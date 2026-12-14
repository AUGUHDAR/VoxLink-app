package main

//
// ============================================================================
// DEPRECATED —— 已废弃，请勿修改 / 请勿作为实现参考
// ============================================================================
// 这是 VoxLink 应用端的**旧 Go 实现**，早已被 Rust 实现取代（当前真源：
//   crates/voxlink-core/   —— 协议、传输、桥、中继、打洞
//   crates/voxlink-cli/    —— 命令行入口
//   src-tauri/             —— 桌面外壳
// ）。本目录下的 .go 文件仅为历史留存，**不参与构建、不随版本发布**。
//
// 踩坑警示：本目录代码存在已被修复的严重缺陷，任何照抄都会把 bug 带回来。
// 已知最典型的几处（均已在 Rust 实现中修复，勿按本目录写法回流）：
//   1. guest 本地桥只 accept 一次，端口在第一条 MC 连接（含服务器列表状态 ping）
//      之后即消失 → 玩家拿到 127.0.0.1:xxxx 却根本连不进去。
//   2. MC 断开时直接 carrier.Close()，把整条 rudp 载具销毁，中继链路连带垮掉。
//   3. 中继验证窗 25s 内无下行即判死换道，玩家还没连上就被判死。
//   4. 中继建桥即停掉打洞，无法与直连并行、无法直连胜出后热切升级。
//
// 修改本目录不会影响任何发布产物。要改行为，请改 crates/voxlink-core。
// ============================================================================

// nat_display.go — 加入过程中的三行 NAT 文案与房主版本行。
// 对位模组 ui/AttemptingJoinScreen.java:900-933：
//   本端/对端标签走 NatLabels.displayName（network/NatLabels.java:86-91）
//   对端原始串只在房客侧取（:912 的 !natRoom.isHost() 条件）
//   难度键走 ConnectionManager.getConnectionDifficultyKey（CM:1064-1120）
//   任一侧未知时难度文案后加 voxlink.nat.doubt（:917-919）
//   房主版本行未上报时显示 voxlink.host_version_unknown（:930-932）
//
// 本端只出"键 + 是否存疑"，不拼句子：界面用 VL.t 渲染（13 语言），CLI 按裁决不渲染文案。

// connectionDifficultyKey = CM:1064-1120，分支顺序照抄。
func connectionDifficultyKey(l, r natClass) string {
	if l == natUnknown || r == natUnknown {
		known := l // CM:1074 三元的另一支
		if l == natUnknown {
			known = r
		}
		if known == natCone {
			return "voxlink.nat.diff_medium" // CM:1078
		}
		if known.symmetric() {
			return "voxlink.nat.diff_hell" // CM:1082
		}
		return "voxlink.nat.diff_medium" // CM:1086
	}
	switch {
	case l == natCone && r == natCone:
		return "voxlink.nat.diff_easy" // CM:1096
	case l == natHardSym && r == natHardSym:
		return "voxlink.nat.diff_hell" // CM:1100
	case l == natHardSym || r == natHardSym:
		return "voxlink.nat.diff_hard" // CM:1104
	case l.symmetric() && r.symmetric():
		return "voxlink.nat.diff_hard" // CM:1108
	case l.symmetric() || r.symmetric():
		return "voxlink.nat.diff_medium" // CM:1112
	}
	return "voxlink.nat.diff_medium" // CM:1116
}

// natDisplaySnapshot 组装三行文案的键。local/remote 是本端与对端的 NAT 归类，
// hostModVersion 从房间记录取（服务端字段名就是 modVersion，roommanager.go:521）。
func (e *connEngine) natDisplaySnapshot(local, remote natClass) map[string]any {
	localRaw := natRawKeyOfProbe(stunGetCachedResult()) // :913 rawKey(cm.getStunProbeResult())
	remoteRaw := ""
	isHost := false
	if e != nil {
		e.mu.Lock()
		isHost = e.isHost
		e.mu.Unlock()
	}
	if !isHost { // :912 只有房客侧取房间 natType（房主侧那行显示自己的）
		if e != nil && e.app != nil {
			remoteRaw = e.roomNatType()
		}
	}
	l, r := local, remote
	anyUnknown := l == natUnknown || r == natUnknown // :908
	snap := map[string]any{
		"labelOpponentKey":   "voxlink.nat.label_opponent",   // :924
		"labelMineKey":       "voxlink.nat.label_mine",       // :925
		"labelDifficultyKey": "voxlink.nat.label_difficulty", // :926
		"opponentKey":        natDisplayNameKey(&r, remoteRaw),
		"mineKey":            natDisplayNameKey(&l, localRaw),
		"difficultyKey":      connectionDifficultyKey(l, r),
		"doubt":              anyUnknown, // :917-919 追加"存疑"
	}
	if e != nil && e.app != nil {
		if hv := e.app.roomHostModVersion(); hv != "" {
			snap["hostModVersion"] = hv
			snap["hostModVersionKey"] = "" // 有值时不需要"未知"文案键
		} else {
			snap["hostModVersionKey"] = "voxlink.host_version_unknown" // :931
		}
		snap["labelHostVersionKey"] = "voxlink.host_version_label" // :932
	}
	return snap
}

// roomHostModVersion 取房间记录里房主上报的模组版本（房主自己那侧同样有这个键，取不到给空）。
func (a *App) roomHostModVersion() string {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.room == nil {
		return ""
	}
	return roomStr(a.room, "modVersion")
}
