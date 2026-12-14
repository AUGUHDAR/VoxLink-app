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

// portprobe.go — CreateRoom 前的本地端口可达性探测。
//
//   - 用 net.DialTimeout("tcp","127.0.0.1:<hostPort>",1500ms) 直接拨号：
//     能连上 → 端口有服务在监听（MC / 任何 TCP 服务都算）；
//     不能连 → 拒绝建房，提示用户先在 MC 端开放局域网或先启动服务端。
//   - 探测本身纯本地，不消耗服务端配额。
//   - probeHostPort 是包级函数（不依赖 App），便于单测。

import (
	"fmt"
	"net"
	"time"
)

// portProbeTimeout 单次拨号超时。
const portProbeTimeout = 1500 * time.Millisecond

// probeHostPort 探测 127.0.0.1:hostPort 是否在监听。返回 nil 表示端口可达。
func probeHostPort(hostPort int) error {
	if hostPort < 1 || hostPort > 65535 {
		return fmt.Errorf("端口 %d 不在合法范围", hostPort)
	}
	addr := fmt.Sprintf("127.0.0.1:%d", hostPort)
	conn, err := net.DialTimeout("tcp", addr, portProbeTimeout)
	if err != nil {
		return err
	}
	_ = conn.Close()
	return nil
}
