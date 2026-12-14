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
	"strings"
	"testing"
)

// 语言包：文件名 → 代码、auto 解析、兜底链，都必须可预测（前端整片文案依赖它）。
func TestLangPackResolution(t *testing.T) {
	if len(availableLangs()) != 13 {
		t.Fatalf("应有 13 份语言包，实际 %d：%v", len(availableLangs()), availableLangs())
	}
	if p := langPackOf("zh_cn"); p == nil || len(p) < 400 {
		t.Fatalf("zh_cn 没加载或键太少：%d", len(p))
	}
	cases := []struct{ setting, sys, want string }{
		{"zh_tw", "en-US", "zh_tw"}, // 用户显式选择优先于系统语言
		{"auto", "en-US", "en_us"},
		{"auto", "zh-TW", "zh_tw"},
		{"auto", "zh-HK", "zh_tw"},
		{"auto", "ja", "ja_jp"},
		{"auto", "pt-BR", "pt_br"},
		{"auto", "de", "de_de"},
		{"auto", "zz_ZZ", "zh_cn"}, // 认不出的系统语言 → 回落中文
		{"乱写的", "en", "en_us"},     // 非法设置 → 按 auto 走
	}
	for _, c := range cases {
		if got := resolveLangCode(c.setting, c.sys); got != c.want {
			t.Errorf("resolveLangCode(%q,%q)=%q want %q", c.setting, c.sys, got, c.want)
		}
	}
	a := NewApp()
	a.settingsPath = "/tmp/does-not-matter/settings.json"
	a.settings.Language = "auto"
	if !jsonOKish(a.GetSettings(), `"language":"auto"`) {
		t.Error("GetSettings 没带 language")
	}
	if !jsonOKish(a.GetSettings(), `"languages"`) {
		t.Error("GetSettings 没带可选语言清单")
	}
	if got := a.SaveSettings(`{"language":"fr_fr"}`); !jsonOKish(got, `"language":"fr_fr"`) {
		t.Errorf("保存合法语言失败：%s", snippet(got))
	}
	a.settings.Language = "auto"
	if got := a.SaveSettings(`{"language":"不存在的语言"}`); !jsonOKish(got, `"language":"auto"`) {
		t.Errorf("非法语言应被忽略而不是写进去：%s", snippet(got))
	}
}

func jsonOKish(s, needle string) bool { return strings.Contains(s, needle) }

// snippet 只截前 160 字节用于报错，避免把整份语言表打进测试输出。
func snippet(s string) string {
	r := []rune(s)
	if len(r) > 160 {
		return string(r[:160]) + "…"
	}
	return s
}
