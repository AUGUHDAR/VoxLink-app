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
	"encoding/json"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

// 桌面、普通与 CLI 构建都必须在两条上传路径上标明各自来源；安卓壳虽用 cli 标签仍属 app。
func TestLogUploadClientTypeHeaderOnRegularAndExitUploads(t *testing.T) {
	wantClientType := logUploadBuildKind
	if runtime.GOOS == "android" {
		wantClientType = "app"
	}
	if got := logUploadClientType(); got != wantClientType {
		t.Fatalf("默认构建 logUploadClientType() = %q, want %q", got, wantClientType)
	}

	t.Run("普通上传", func(t *testing.T) {
		a, hc := newLogUploadHarness(t, nil)
		a.logUploadArm("ABC123", false)
		a.logUploadRunUpload()

		if !waitForRoute(hc, logRouteUpload, 3*time.Second) {
			t.Fatal("普通上传没有发出 /log/upload 请求")
		}
		deadline := time.Now().Add(2 * time.Second)
		for !logUploaded.Load() && time.Now().Before(deadline) {
			time.Sleep(10 * time.Millisecond)
		}
		if !logUploaded.Load() {
			t.Fatal("普通上传完成后未置 uploaded")
		}

		req, ok := hc.last(logRouteUpload)
		if !ok {
			t.Fatal("未捕获普通上传请求")
		}
		if got := req.header.Get("X-Log-Client-Type"); got != wantClientType {
			t.Errorf("普通上传 X-Log-Client-Type = %q, want %q", got, wantClientType)
		}
		if got := hc.count(logRouteUpload); got != 1 {
			t.Errorf("普通上传请求数 = %d, want 1", got)
		}
	})

	t.Run("退出上传", func(t *testing.T) {
		a, hc := newLogUploadHarness(t, nil)
		a.logUploadArm("ABC123", false)
		a.logUploadOnTerminalFailure()
		a.logUploadOnExit() // 退出路径是同步上传，返回后即可检查捕获结果

		req, ok := hc.last(logRouteUpload)
		if !ok {
			t.Fatal("失败会话退出没有发出 /log/upload 请求")
		}
		if got := req.header.Get("X-Log-Client-Type"); got != wantClientType {
			t.Errorf("退出上传 X-Log-Client-Type = %q, want %q", got, wantClientType)
		}
		if got := hc.count(logRouteUpload); got != 1 {
			t.Errorf("退出上传请求数 = %d, want 1", got)
		}
		if !logUploaded.Load() {
			t.Error("退出上传成功后未置 uploaded")
		}
	})
}

func TestLogUploadEnabledSettingsLifecycle(t *testing.T) {
	// harness 每次都会把内存开关置 true；这里额外恢复，避免关闭状态泄漏给后续测试。
	t.Cleanup(func() {
		resetLogUploadState()
		logUploadEnabled.Store(true)
	})

	t.Run("Init 恢复显式 false", func(t *testing.T) {
		a, _ := newLogUploadHarness(t, nil)
		if err := os.MkdirAll(filepath.Dir(a.settingsPath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(a.settingsPath, []byte(`{"logUploadEnabled":false}`), 0o644); err != nil {
			t.Fatal(err)
		}
		logUploadEnabled.Store(true)

		a.Init()
		if logUploadEnabled.Load() {
			t.Error("Init 应从 settings.json 恢复日志上传关闭状态")
		}
	})

	t.Run("Init 对缺失配置默认 true", func(t *testing.T) {
		a, _ := newLogUploadHarness(t, nil)
		logUploadEnabled.Store(false) // 先污染内存态，确保是 Init 恢复默认值而非碰巧为 true

		a.Init()
		if !logUploadEnabled.Load() {
			t.Error("缺少 logUploadEnabled 的历史配置应默认开启日志上传")
		}
	})

	t.Run("SetEnabled 写盘且重启仍关闭", func(t *testing.T) {
		a, _ := newLogUploadHarness(t, nil)
		a.LogUploadSetEnabled(false)
		if logUploadEnabled.Load() {
			t.Fatal("LogUploadSetEnabled(false) 未关闭内存开关")
		}

		data, err := os.ReadFile(a.settingsPath)
		if err != nil {
			t.Fatalf("读取 SetEnabled 写入的 settings.json: %v", err)
		}
		var disk struct {
			LogUploadEnabled *bool `json:"logUploadEnabled"`
		}
		if err := json.Unmarshal(data, &disk); err != nil {
			t.Fatalf("解析 settings.json: %v", err)
		}
		if disk.LogUploadEnabled == nil || *disk.LogUploadEnabled {
			t.Errorf("settings.json 应显式保存 logUploadEnabled=false，实际为 %s", data)
		}

		// 用同一配置文件创建新 App，模拟进程重启；true 是重置后的进程默认值。
		restarted := NewApp()
		restarted.settingsPath = a.settingsPath
		resetLogUploadState()
		logUploadEnabled.Store(true)
		restarted.Init()
		if logUploadEnabled.Load() {
			t.Error("重启后 Init 未保持日志上传关闭状态")
		}
	})
}

func TestLogUploadShutdownUploadsBeforeDisarm(t *testing.T) {
	type uploadState struct {
		active bool
		code   string
		failed bool
	}
	stateAtUpload := make(chan uploadState, 1)
	a, hc := newLogUploadHarness(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("route") != logRouteUpload {
			_, _ = w.Write([]byte(`{"success":true}`))
			return
		}

		// 请求到达时登记必须仍在；若 Shutdown 先 leaveInternal/disarm，这里会看到空会话。
		logUploadMu.Lock()
		state := uploadState{active: logActiveCodePtr != nil, failed: logFailureArmed}
		if logActiveCodePtr != nil {
			state.code = *logActiveCodePtr
		}
		logUploadMu.Unlock()
		select {
		case stateAtUpload <- state:
		default:
		}
		_, _ = w.Write([]byte(`{"success":true}`))
	})

	a.logUploadArm("ABC123", false)
	a.logUploadOnTerminalFailure()
	a.Shutdown()

	select {
	case state := <-stateAtUpload:
		if !state.active || state.code != "ABC123" || !state.failed {
			t.Errorf("退出上传时会话已被提前清理: %+v", state)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Shutdown 未在清理失败会话前完成退出上传")
	}

	if got := hc.count(logRouteUpload); got != 1 {
		t.Errorf("Shutdown 退出上传请求数 = %d, want 1", got)
	}
	if !logUploaded.Load() {
		t.Error("Shutdown 退出上传成功后未置 uploaded")
	}
	logUploadMu.Lock()
	cleared := logActiveCodePtr == nil && logUploadFuture == 0 && logPollFuture == 0
	logUploadMu.Unlock()
	if !cleared {
		t.Error("Shutdown 完成上传后应清空会话登记与上传排期")
	}
}

// 不调用 cli 专属 run/main，直接验证 CLI 入口使用的 openLogFiles(false) 语义。
func TestOpenLogFilesFalseCreatesAndAppends(t *testing.T) {
	t.Run("生成 latest 与 debug", func(t *testing.T) {
		a, _ := newLogUploadHarness(t, nil)
		logDir := filepath.Dir(a.logUploadLogPath())
		if err := os.RemoveAll(logDir); err != nil {
			t.Fatal(err)
		}

		a.openLogFiles(false)
		a.netLog("info", "cli-created-info")
		a.netLog("debug", "cli-created-debug")

		latest, err := os.ReadFile(filepath.Join(logDir, logFileLatest))
		if err != nil {
			t.Fatalf("openLogFiles(false) 后未生成 latest.log: %v", err)
		}
		debug, err := os.ReadFile(filepath.Join(logDir, logFileDebug))
		if err != nil {
			t.Fatalf("openLogFiles(false) 后未生成 debug.log: %v", err)
		}
		if !strings.Contains(string(latest), "cli-created-info") {
			t.Errorf("latest.log 缺 INFO 行: %s", latest)
		}
		if strings.Contains(string(latest), "cli-created-debug") {
			t.Errorf("latest.log 不应包含 DEBUG 行: %s", latest)
		}
		if !strings.Contains(string(debug), "cli-created-info") || !strings.Contains(string(debug), "cli-created-debug") {
			t.Errorf("debug.log 应同时包含 INFO 与 DEBUG 行: %s", debug)
		}
	})

	t.Run("不截断已有内容", func(t *testing.T) {
		a, _ := newLogUploadHarness(t, nil)
		logDir := filepath.Dir(a.logUploadLogPath())
		if err := os.MkdirAll(logDir, 0o755); err != nil {
			t.Fatal(err)
		}
		for _, name := range []string{logFileLatest, logFileDebug} {
			if err := os.WriteFile(filepath.Join(logDir, name), []byte("existing-"+name+"\n"), 0o644); err != nil {
				t.Fatal(err)
			}
		}

		a.openLogFiles(false)
		a.netLog("info", "cli-appended-info")

		for _, name := range []string{logFileLatest, logFileDebug} {
			data, err := os.ReadFile(filepath.Join(logDir, name))
			if err != nil {
				t.Fatal(err)
			}
			body := string(data)
			if !strings.Contains(body, "existing-"+name) {
				t.Errorf("CLI 打开日志后截断了 %s 的已有内容: %s", name, body)
			}
			if !strings.Contains(body, "cli-appended-info") {
				t.Errorf("CLI 新日志未追加到 %s: %s", name, body)
			}
		}
	})
}
