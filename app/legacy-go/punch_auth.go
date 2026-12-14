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

// punch_auth.go — punchAuthV1 认证工具（对齐模组 PunchAuth.java）：
// key = SHA-256("VOXLINK-PUNCH-AUTH-V1" || roomCode || 0x00 || joinerClientId)；
// 报文尾附 4 字节截断 HMAC-SHA256（覆盖 [2..len)），双方声明 punchAuthV1 才启用。

import (
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/binary"
)

func cryptRandRead(b []byte) (int, error) { return rand.Read(b) }

var punchAuthTag = []byte("VOXLINK-PUNCH-AUTH-V1")

// punchAuthDeriveDirectKey 直接 host↔joiner 链路密钥；任一输入为空返回 nil。
func punchAuthDeriveDirectKey(roomCode, joinerClientID string) []byte {
	if roomCode == "" || joinerClientID == "" {
		return nil
	}
	h := sha256.New()
	h.Write(punchAuthTag)
	h.Write([]byte(roomCode))
	h.Write([]byte{0})
	h.Write([]byte(joinerClientID))
	return h.Sum(nil)
}

// punchAuthTruncated4 计算 buf[off..off+len) 的 4 字节截断 HMAC-SHA256。
func punchAuthTruncated4(key, buf []byte, off, l int) []byte {
	mac := hmac.New(sha256.New, key)
	mac.Write(buf[off : off+l])
	sum := mac.Sum(nil)
	return sum[:4]
}

// punchAuthAppendTrailer4 给帧追加 4 字节截断 MAC（覆盖 frame[2..len)）。
func punchAuthAppendTrailer4(key, frame []byte) []byte {
	out := make([]byte, len(frame)+4)
	copy(out, frame)
	copy(out[len(frame):], punchAuthTruncated4(key, frame, 2, len(frame)-2))
	return out
}

// punchAuthVerifyTrailer4 校验帧尾 4 字节截断 MAC（覆盖 [2..len-4)）。
func punchAuthVerifyTrailer4(key, buf []byte) bool {
	if len(buf) < 4+3 {
		return false
	}
	expect := punchAuthTruncated4(key, buf, 2, len(buf)-2-4)
	for i := 0; i < 4; i++ {
		if expect[i] != buf[len(buf)-4+i] {
			return false
		}
	}
	return true
}

// punchAuthNonce 从 5 字节明文控制包取 nonce（大端）。
func punchAuthNonce(b []byte) uint16 { return binary.BigEndian.Uint16(b[3:5]) }
