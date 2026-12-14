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

// events.go — 核心层与界面/命令行之间的唯一耦合点。
//
// 引擎（conn_engine/session/relay/turn…）只认识 eventSink 与 filePicker 这两个接口：
//   - UI 版把事件转成 Wails EventsEmit、把附件选择转成系统文件对话框；
//   - CLI 版把事件按 NDJSON 写 stdout、附件路径由 --file 直接给出（无对话框）。
// 这样核心层不再 import wails，CLI 产物才能不含 webview 而把体积压到 UI 版一半以下。

// eventSink 接收引擎广播。实现必须自身保证并发安全且不得阻塞事件源。
type eventSink interface {
	Emit(event string, data any)
}

// pickFilter 一组文件过滤器（显示名 + 扩展名模式），与 UI 对话框的过滤器一一对应。
type pickFilter struct {
	Name     string
	Patterns []string
}

// filePicker 由 UI 层提供的附件选择对话框；CLI 版为 nil（改用命令行给出的路径）。
type filePicker interface {
	PickFiles(title string, filters []pickFilter) ([]string, error)
}

// dirPicker 是 filePicker 的可选扩展：只有 UI 版实现了它，
// CLI 版 picker 为 nil，调用处按"没有对话框"降级。
type dirPicker interface {
	PickDir(title string) (string, error)
}

// nullSink 丢弃全部事件：单元测试与不需要事件的调用方使用。
type nullSink struct{}

func (nullSink) Emit(string, any) {}
