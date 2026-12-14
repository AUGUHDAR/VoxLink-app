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

// 隐藏子进程控制台（不闪黑框）之后，最坏的回退是"标准输出也拿不到了"——
// 那在界面上表现为"没检测到 MC 端口"，和真的没开 MC 长得一模一样。
// 所以这里直接用真实命令验证：窗口藏起来了，输出还在。

import (
	"runtime"
	"testing"
)

func TestHideChildConsoleStillCapturesStdout(t *testing.T) {
	if runtime.GOOS != "windows" {
		t.Skip("netstat/wmic 这条路径是 Windows 专属")
	}
	// 任何开着的 Windows 机器都至少有一个 LISTENING 端口；拿到 0 条就说明输出被吞了。
	entries, err := netstatListening()
	if err != nil {
		t.Fatalf("netstatListening 失败（隐藏控制台后拿不到输出？）：%v", err)
	}
	if len(entries) == 0 {
		t.Fatal("netstat 一条 LISTENING 都没解析出来：输出捕获被 HideWindow/CREATE_NO_WINDOW 破坏了")
	}

	// java 进程枚举同理：没在跑 MC 时应当是"空列表 + 无错误"，而不是报错或卡住。
	procs, err := listJavaProcesses()
	if err != nil {
		t.Fatalf("listJavaProcesses 失败：%v", err)
	}
	t.Logf("本机 LISTENING 端口 %d 个、java 进程 %d 个", len(entries), len(procs))
}
