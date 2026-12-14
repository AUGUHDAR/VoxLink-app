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

// desktop_bridge.go — UI 版与核心层之间的那一层薄适配：事件出口、文件对话框、生命周期回调。
// 只有这个文件（和 main.go）允许 import wails，其余核心层保持无 GUI 依赖，
// 这样 CLI 版才能不带上 webview 编译、体积压到 UI 版一半以下。

import (
	"context"
	"fmt"
	"strings"

	wailsrt "github.com/wailsapp/wails/v2/pkg/runtime"
)

// wailsSink 把核心层事件转成前端事件。ctx 为空时静默丢弃（窗口已关闭的收尾期）。
type wailsSink struct{ ctx context.Context }

func (s wailsSink) Emit(event string, data any) {
	if s.ctx == nil {
		return
	}
	wailsrt.EventsEmit(s.ctx, event, data)
}

// wailsPicker 系统文件多选框，过滤器与工单附件的三档一致。
type wailsPicker struct{ ctx context.Context }

func (p wailsPicker) PickFiles(title string, filters []pickFilter) ([]string, error) {
	if p.ctx == nil {
		return nil, fmt.Errorf("窗口尚未就绪，无法打开文件对话框")
	}
	opts := wailsrt.OpenDialogOptions{Title: title}
	for _, f := range filters {
		opts.Filters = append(opts.Filters, wailsrt.FileFilter{
			DisplayName: f.Name,
			Pattern:     strings.Join(f.Patterns, ";"),
		})
	}
	return wailsrt.OpenMultipleFilesDialog(p.ctx, opts)
}

// PickDir 系统目录选择框（mods 目录、实例目录用）。工单附件只要文件，
// 目录这一档只有界面层用得到，所以单独一个方法，不塞进 filePicker 的必选契约。
func (p wailsPicker) PickDir(title string) (string, error) {
	if p.ctx == nil {
		return "", fmt.Errorf("窗口尚未就绪，无法打开目录对话框")
	}
	return wailsrt.OpenDirectoryDialog(p.ctx, wailsrt.OpenDialogOptions{Title: title})
}

// startup 由 Wails OnStartup 调用：先接上事件出口，再加载设置
// （loadSettings 期间若有日志要出口，此时 sink 已就位）。
func (a *App) startup(ctx context.Context) {
	a.AttachSink(wailsSink{ctx: ctx}, wailsPicker{ctx: ctx})
	a.openLogFiles(true) // 在任何日志之前就绪（log4j 在 MC 启动早期就挂好 AppenderRef）
	a.Init()
}

// shutdown 由 Wails OnShutdown 调用。
func (a *App) shutdown(ctx context.Context) { a.Shutdown() }
