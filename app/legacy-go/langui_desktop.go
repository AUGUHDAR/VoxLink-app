//go:build desktop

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

// 13 份语言包 embed 进带界面的产物。CLI 不带这个文件，也就不为多语言付体积
// （lang/ 目录约 260KB，且 UPX 对 Mach-O 无效，mac 那格尤其要省）。

import (
	"embed"
	"strings"
)

//go:embed lang/*.json
var embeddedLangFS embed.FS

func init() {
	entries, err := embeddedLangFS.ReadDir("lang")
	if err != nil {
		return
	}
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		raw, err := embeddedLangFS.ReadFile("lang/" + e.Name())
		if err != nil {
			continue
		}
		code := strings.TrimSuffix(e.Name(), ".json")
		registerLangPack(code, raw)
	}
	langsEmbedded = true
}
