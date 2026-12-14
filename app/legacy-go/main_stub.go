//go:build !desktop && !cli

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

// main_stub.go — 没带构建标签时的兜底入口。
// 两个产物共用这一个包：UI 版要 -tags desktop,production（webview + embed 前端），
// CLI 版要 -tags cli（零 GUI 依赖）。裸 `go build .` 两个都不是，这里明确说清该怎么构建，
// 而不是让编译期报"function main is undeclared"。

import (
	"fmt"
	"os"
)

const logUploadBuildKind = "app"

func main() {
	fmt.Fprintln(os.Stderr, "VoxLink 需要指定构建哪个版本：")
	fmt.Fprintln(os.Stderr, "  UI 版: go build -tags \"desktop,production\" -ldflags \"-s -w -H windowsgui\" -o VoxLink-UI.exe .")
	fmt.Fprintln(os.Stderr, "  CLI 版: go build -tags cli -ldflags \"-s -w\" -o VoxLink-CLI.exe .")
	fmt.Fprintln(os.Stderr, "（开发调试用 wails dev 会自动带上 desktop 标签）")
	os.Exit(2)
}
