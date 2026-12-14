//go:build windows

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

import (
	"os/exec"
	"strings"
)

// OpenInBrowser 用系统默认浏览器打开 http/https 链接（Windows：rundll32）。
// 校验只允许 http/https：链接来自前端，不能把任意字符串交给 shell。
func (a *App) OpenInBrowser(rawURL string) {
	u := strings.TrimSpace(rawURL)
	if !validateServerURL(u) {
		a.netLog("warn", "拒绝打开非 http/https 链接: "+rawURL)
		return
	}
	// cmd /c start 会吃掉 & 等字符，因此走 url.dll,FileProtocolHandler。
	if err := openWith(u, "rundll32", "url.dll,FileProtocolHandler"); err != nil {
		a.netLog("error", "打开浏览器失败: "+err.Error())
	}
}

// openWith 启动外部程序打开链接；Start 后必须 Wait 回收，否则每次调用留一个僵尸子进程句柄。
// rundll32 把链接交给 shell 后立即退出，异步回收不阻塞界面。
func openWith(url string, name string, prefix ...string) error {
	args := append(append([]string{}, prefix...), url)
	cmd := exec.Command(name, args...)
	hideChildConsole(cmd)
	if err := cmd.Start(); err != nil {
		return err
	}
	go func() { _ = cmd.Wait() }()
	return nil
}
