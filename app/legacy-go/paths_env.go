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

// paths_env.go — 宿主环境注入的路径覆盖（安卓壳经 ProcessBuilder.environment() 传入）。
//
//	VOXLINK_HOME      设置/日志/工单/ModSync 配置的根目录（缺省沿用 os.UserConfigDir 桌面逻辑）
//	VOXLINK_EXT_ROOT  公共存储根（如 /storage/emulated/0），目录浏览器与启动器候选目录的边界
//
// 桌面/CLI 构建不设这两个变量时行为与 1.0.2 完全一致。

import (
	"os"
	"path/filepath"
	"strings"
)

// voxlinkHomeOverride 宿主指定的家目录；未设置或为空返回空串。
func voxlinkHomeOverride() string {
	return strings.TrimSpace(os.Getenv("VOXLINK_HOME"))
}

// voxlinkExtRoot 公共存储根；未设置返回空串。安卓上由壳传真实值，
// 其余平台恒空（目录浏览器与启动器候选都按"无公共存储"处理）。
func voxlinkExtRoot() string {
	return strings.TrimSpace(os.Getenv("VOXLINK_EXT_ROOT"))
}

// voxlinkModsDirOverride 宿主显式指定的 mods 目录（安卓启动器最可靠的一条：
// 它自己的目录布局它最清楚）。优先级高于一切自动探测。
func voxlinkModsDirOverride() string {
	return strings.TrimSpace(os.Getenv("VOXLINK_MODS_DIR"))
}

// voxlinkHomeDir 生效的家目录：注入值优先，否则落回桌面惯例。
// 设置文件、logs、tickets.json、modsync.json 全部以此为锚。
func voxlinkHomeDir() string {
	if h := voxlinkHomeOverride(); h != "" {
		return h
	}
	if dir, err := os.UserConfigDir(); err == nil && dir != "" {
		return filepath.Join(dir, "VoxLinkApp")
	}
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		return filepath.Join(home, "VoxLinkApp")
	}
	return "."
}
