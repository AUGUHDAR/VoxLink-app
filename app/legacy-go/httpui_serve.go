//go:build cli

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

// httpui_serve.go — `ui serve`：移动端 Web UI 的宿主（安卓壳与 Termux 浏览器共用）。
//
// 与桌面 CLI 同一个二进制：127.0.0.1 上起 HTTP + WS，静态页是 embed 的
// frontend-mobile/dist，/api/* 白名单转发到 App 的既有方法（与桌面绑定面同信封），
// 事件经 wsHub 广播（eventSink 的第三个实现）。鉴权靠随机 token，只听回环。

import (
	"context"
	"crypto/rand"
	"crypto/subtle"
	"embed"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"io/fs"
	"log"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/coder/websocket"
)

//go:embed all:frontend-mobile/dist
var embeddedMobileFS embed.FS

func init() {
	cliCommands = append(cliCommands, cliCommand{
		Path:    "ui serve",
		Summary: "本机回环起移动端 Web UI（安卓壳/Termux 浏览器用）",
		Params: []cliParam{
			{Name: "port", Field: "port", Kind: "int", Default: 0, Help: "HTTP 监听端口，0=随机"},
			{Name: "portfile", Field: "portfile", Kind: "string", Help: "握手文件：写入 {port,token} 供壳读取"},
			{Name: "token", Field: "token", Kind: "string", Help: "固定访问令牌（缺省随机生成）"},
		},
		Run: runUIServe,
	})
}

// runUIServe 阻塞到收到信号（SIGTERM/SIGINT）才返回；返回前 leaveInternal + 关服务器。
func runUIServe(app *App, ctx context.Context, payload string) (string, error) {
	var req struct {
		Port     int    `json:"port"`
		Portfile string `json:"portfile"`
		Token    string `json:"token"`
	}
	if err := parseParams(payload, &req); err != nil {
		return wrapErr("INVALID_PARAMS", err.Error()), nil
	}
	token := strings.TrimSpace(req.Token)
	if token == "" {
		b := make([]byte, 16)
		if _, err := rand.Read(b); err != nil {
			return wrapErr("INTERNAL", "生成令牌失败: "+err.Error()), nil
		}
		token = hex.EncodeToString(b)
	}

	ln, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", req.Port))
	if err != nil {
		return wrapErr("BIND_FAILED", err.Error()), nil
	}
	if req.Portfile != "" {
		if err := writePortfile(req.Portfile, ln.Addr().(*net.TCPAddr).Port, token); err != nil {
			ln.Close()
			return wrapErr("IO", "写握手文件失败: "+err.Error()), nil
		}
	}

	srv := &uiServer{app: app, token: token, hub: wsHub{conns: map[*wsConn]struct{}{}}}
	app.AttachSink(&srv.hub, nil) // 事件第三出口：WS 广播；Web UI 无对话框，附件走 /api/upload
	app.openLogFiles(true)       // 与桌面 UI 同语义：一次 serve 一场日志

	httpSrv := &http.Server{Handler: srv.mux(), ReadHeaderTimeout: 10 * time.Second}
	serveErr := make(chan error, 1)
	go func() { serveErr <- httpSrv.Serve(ln) }()

	log.Printf("VoxLink UI 已就绪: http://127.0.0.1:%d/?token=%s", ln.Addr().(*net.TCPAddr).Port, token)

	select {
	case <-ctx.Done():
	case err := <-serveErr:
		if err != nil && err != http.ErrServerClosed {
			return wrapErr("INTERNAL", err.Error()), nil
		}
	}
	shutdownCtx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	_ = httpSrv.Shutdown(shutdownCtx)
	srv.hub.closeAll()
	app.Shutdown() // 对齐桌面/CLI：退出前必发 /room/leave，不留幽灵房
	return wrapOK(map[string]any{"stopped": true}), nil
}

// writePortfile 原子写握手文件：壳轮询读取拿到端口与令牌后再加载 WebView。
func writePortfile(path string, port int, token string) error {
	data, err := json.Marshal(map[string]any{"port": port, "token": token})
	if err != nil {
		return err
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, data, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

// ---- HTTP 装配 ----

type uiServer struct {
	app   *App
	token string
	hub   wsHub
}

func (s *uiServer) mux() *http.ServeMux {
	mux := http.NewServeMux()
	static, _ := fs.Sub(embeddedMobileFS, "frontend-mobile/dist")
	mux.Handle("/", noStore(http.FileServerFS(static)))
	mux.HandleFunc("/ws", s.auth(s.handleWS))
	mux.HandleFunc("/api/upload", s.auth(s.handleUpload))
	mux.HandleFunc("/api/", s.auth(s.handleAPI))
	return mux
}

// noStore 静态页禁缓存：UI 改一轮马上能看到，本地回环没有带宽顾虑。
func noStore(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-store")
		next.ServeHTTP(w, r)
	})
}

// auth 校验 token（query 或 X-VoxLink-Token 头），恒定时间比较。
func (s *uiServer) auth(next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		tok := r.URL.Query().Get("token")
		if tok == "" {
			tok = r.Header.Get("X-VoxLink-Token")
		}
		if subtle.ConstantTimeCompare([]byte(tok), []byte(s.token)) != 1 {
			w.Header().Set("Content-Type", "application/json; charset=utf-8")
			w.WriteHeader(http.StatusUnauthorized)
			_, _ = w.Write([]byte(wrapErr("UNAUTHORIZED", "缺少或错误的访问令牌")))
			return
		}
		next(w, r)
	}
}

// httpUIMethods 暴露给移动 UI 的方法白名单（签名全部是 App 的既有导出方法，
// 信封与桌面绑定面逐字节一致）。新增能力只加这里。
var httpUIMethods = map[string]func(a *App, body string) string{
	"GetSettings":     func(a *App, _ string) string { return a.GetSettings() },
	"GetLangPack":     func(a *App, b string) string { return a.GetLangPack(singleOf(b, "code")) },
	"SaveSettings":    func(a *App, b string) string { return a.SaveSettings(b) },
	"GetCategories":   func(a *App, _ string) string { return a.GetCategories() },
	"ListRooms":       func(a *App, b string) string { return a.ListRooms(b) },
	"RoomInfo":        func(a *App, b string) string { return a.RoomInfo(singleOf(b, "code")) },
	"CreateRoom":      func(a *App, b string) string { return a.CreateRoom(b) },
	"JoinRoom":        func(a *App, b string) string { return a.JoinRoom(b) },
	"LeaveRoom":       func(a *App, _ string) string { return a.LeaveRoom() },
	"GetSessionState": func(a *App, _ string) string { return a.GetSessionState() },
	"GetConnState":    func(a *App, _ string) string { return a.GetConnState() },
	"SendRoomUpdate":  func(a *App, b string) string { return a.SendRoomUpdate(b) },
	"GetRoomMods":     func(a *App, b string) string { return a.GetRoomMods(singleOf(b, "code")) },
	"RelayStatus":     func(a *App, _ string) string { return a.RelayStatus() },
	"RelayList":       func(a *App, _ string) string { return a.RelayList() },
	"GetStun":         func(a *App, _ string) string { return a.GetStun() },
	"DetectMcPorts":   func(a *App, _ string) string { return a.DetectMcPorts() },

	"TicketList":    func(a *App, _ string) string { return a.TicketList() },
	"TicketPoll":    func(a *App, _ string) string { return a.TicketPoll() },
	"TicketSubmit":  func(a *App, b string) string { return a.TicketSubmit(b) },
	"TicketDetail":  func(a *App, b string) string { return a.TicketDetail(singleOf(b, "id")) },
	"TicketReply":   func(a *App, b string) string { return a.TicketReply(b) },
	"TicketRetract": func(a *App, b string) string { return a.TicketRetract(b) },
	"TicketViewed":  func(a *App, b string) string { return a.TicketViewed(singleOf(b, "id")) },
	"TicketDelete":  func(a *App, b string) string { return a.TicketDelete(singleOf(b, "id")) },

	"FeedbackSubmit": func(a *App, b string) string { return a.FeedbackSubmit(b) },

	"GetModSyncSettings":   func(a *App, _ string) string { return a.GetModSyncSettings() },
	"SaveModSyncSettings":  func(a *App, b string) string { return a.SaveModSyncSettings(b) },
	"InferInstanceFromDir": func(a *App, b string) string { return a.InferInstanceFromDir(b) },
	"ModSyncGate":          func(a *App, b string) string { return a.ModSyncGate(b) },
	"ModSyncBypass":        func(a *App, b string) string { return a.ModSyncBypass(fieldOrRaw(b, "roomCode")) },
	"ModSyncClearGate":     func(a *App, b string) string { return a.ModSyncClearGate(fieldOrRaw(b, "roomCode")) },
	"ModSyncMarkSkipped":   func(a *App, b string) string { return a.ModSyncMarkSkipped(b) },
	"ModSyncTakePendingNote": func(a *App, _ string) string {
		return a.ModSyncTakePendingNote()
	},
	"ModSyncDownload":       func(a *App, b string) string { return a.ModSyncDownload(b) },
	"ModSyncCancelDownload": func(a *App, _ string) string { return a.ModSyncCancelDownload() },
	"ModSyncDownloadState":  func(a *App, _ string) string { return a.ModSyncDownloadState() },
	"ModSyncHostStatus":     func(a *App, _ string) string { return a.ModSyncHostStatus() },
	"ModSyncRebuild":        func(a *App, _ string) string { return a.ModSyncRebuild() },

	"LogUploadStatus": func(a *App, _ string) string { return a.LogUploadStatus() },
	"LogUploadSetEnabled": func(a *App, b string) string {
		var req struct {
			Enabled bool `json:"enabled"`
		}
		_ = parseParams(b, &req)
		return a.LogUploadSetEnabled(req.Enabled)
	},
	"CheckUpdate":    func(a *App, _ string) string { return a.CheckUpdate() },
	"GetUpdateState": func(a *App, _ string) string { return a.GetUpdateState() },
	"AutoUpdateOnBoot": func(a *App, _ string) string {
		return a.AutoUpdateOnBoot()
	},
	"StartUpdateDownload": func(a *App, _ string) string { return a.StartUpdateDownload() },
	"RememberUpdateChoice": func(a *App, b string) string {
		var req struct {
			Choice  string `json:"choice"`
			Version string `json:"version"`
		}
		_ = parseParams(b, &req)
		return a.RememberUpdateChoice(req.Choice, req.Version)
	},

	"FsList": httpFsList,
}

// fieldOrRaw 参数兼容两种传法：JSON 对象取指定字段，裸字符串原样返回。
// 对齐桌面端直呼方法传裸值的习惯（如 ModSyncBypass("ABC123")）。
func fieldOrRaw(body, field string) string {
	if v := singleOf(body, field); v != "" {
		return v
	}
	raw := strings.TrimSpace(body)
	if strings.HasPrefix(raw, "{") {
		return ""
	}
	return raw
}

func (s *uiServer) handleAPI(w http.ResponseWriter, r *http.Request) {	name := strings.TrimPrefix(r.URL.Path, "/api/")
	if name == "lang" { // GET /api/lang?code=xx
		s.writeEnvelope(w, s.app.GetLangPack(r.URL.Query().Get("code")))
		return
	}
	fn, ok := httpUIMethods[name]
	if !ok {
		s.writeEnvelopeStatus(w, http.StatusNotFound, wrapErr("NO_SUCH_METHOD", "未知方法 "+name))
		return
	}
	body, err := io.ReadAll(http.MaxBytesReader(w, r.Body, 1<<20))
	if err != nil {
		s.writeEnvelope(w, wrapErr("INVALID_PARAMS", "读取请求体失败: "+err.Error()))
		return
	}
	s.writeEnvelope(w, fn(s.app, string(body)))
}

func (s *uiServer) writeEnvelope(w http.ResponseWriter, env string) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	_, _ = w.Write([]byte(env))
}

func (s *uiServer) writeEnvelopeStatus(w http.ResponseWriter, status int, env string) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.WriteHeader(status)
	_, _ = w.Write([]byte(env))
}

// ---- 附件上传 ----

// handleUpload multipart 收一个 file 字段落盘到 <home>/attachments，
// 返回 {path}；工单/反馈的 files 参数直接吃这个路径。
func (s *uiServer) handleUpload(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		s.writeEnvelopeStatus(w, http.StatusMethodNotAllowed, wrapErr("USAGE", "仅支持 POST"))
		return
	}
	if err := r.ParseMultipartForm(200 << 20); err != nil {
		s.writeEnvelope(w, wrapErr("INVALID_PARAMS", "解析上传失败: "+err.Error()))
		return
	}
	file, header, err := r.FormFile("file")
	if err != nil {
		s.writeEnvelope(w, wrapErr("INVALID_PARAMS", "缺少 file 字段"))
		return
	}
	defer file.Close()

	dir := filepath.Join(voxlinkHomeDir(), "attachments")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		s.writeEnvelope(w, wrapErr("IO", "创建附件目录失败: "+err.Error()))
		return
	}
	base := filepath.Base(filepath.FromSlash(header.Filename))
	base = strings.Map(func(r rune) rune {
		if r == '/' || r == '\\' || r == ':' || r == '*' || r == '?' || r == '"' || r == '<' || r == '>' || r == '|' {
			return '_'
		}
		return r
	}, base)
	if base == "" || base == "." {
		base = "attachment.bin"
	}
	name := fmt.Sprintf("%d_%s", time.Now().UnixMilli(), base)
	dst := filepath.Join(dir, name)
	out, err := os.Create(dst)
	if err != nil {
		s.writeEnvelope(w, wrapErr("IO", "创建附件文件失败: "+err.Error()))
		return
	}
	defer out.Close()
	if _, err := io.Copy(out, file); err != nil {
		s.writeEnvelope(w, wrapErr("IO", "写入附件失败: "+err.Error()))
		return
	}
	s.writeEnvelope(w, wrapOK(map[string]any{"path": dst, "name": header.Filename}))
}

// ---- 目录浏览器（实例目录选择） ----

// fsAllowedRoots 浏览器可及的根：公共存储（安卓壳注入）、生效家目录、用户家目录。
func fsAllowedRoots() []string {
	var roots []string
	if ext := voxlinkExtRoot(); ext != "" {
		roots = append(roots, filepath.Clean(ext))
	}
	roots = append(roots, filepath.Clean(voxlinkHomeDir()))
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		roots = append(roots, filepath.Clean(home))
	}
	return roots
}

// pathUnderAnyRoot 包含性判断（Windows 大小写不敏感，统一折小写比）。
func pathUnderAnyRoot(p string, roots []string) bool {
	lp := strings.ToLower(filepath.Clean(p))
	for _, r := range roots {
		lr := strings.ToLower(filepath.Clean(r))
		rel, err := filepath.Rel(lr, lp)
		if err != nil {
			continue
		}
		if rel == "." || (rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator))) {
			return true
		}
	}
	return false
}

// httpFsList POST {path}：空 path 返回根清单；其余列目录（目录在前）。
// 不隐藏点开头目录——.minecraft 恰恰是目标。
func httpFsList(a *App, body string) string {
	var req struct {
		Path string `json:"path"`
	}
	_ = parseParams(body, &req)
	roots := fsAllowedRoots()
	target := strings.TrimSpace(req.Path)
	if target == "" {
		return wrapOK(map[string]any{"roots": roots, "entries": []map[string]any{}})
	}
	dir := filepath.Clean(filepath.FromSlash(target))
	if !pathUnderAnyRoot(dir, roots) {
		return wrapErr("FORBIDDEN", "目录不在允许访问的范围内")
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return wrapErr("IO", err.Error())
	}
	type fsItem struct {
		Name  string `json:"name"`
		IsDir bool   `json:"isDir"`
		Size  int64  `json:"size,omitempty"`
	}
	dirs, files := []fsItem{}, []fsItem{}
	for _, e := range entries {
		if e.IsDir() {
			dirs = append(dirs, fsItem{Name: e.Name(), IsDir: true})
			continue
		}
		size := int64(0)
		if info, err := e.Info(); err == nil {
			size = info.Size()
		}
		files = append(files, fsItem{Name: e.Name(), Size: size})
	}
	sort.Slice(dirs, func(i, j int) bool { return dirs[i].Name < dirs[j].Name })
	sort.Slice(files, func(i, j int) bool { return files[i].Name < files[j].Name })
	out := append(dirs, files...)
	return wrapOK(map[string]any{
		"path":    filepath.ToSlash(dir),
		"parent":  filepath.ToSlash(filepath.Dir(dir)),
		"entries": out,
	})
}

// ---- WebSocket 事件广播 ----

// wsHub eventSink 的第三个实现：把引擎事件按 {event,data,ts} 帧广播给所有连接。
// Emit 永不阻塞：缓冲满即丢帧（事件流可重放价值低，慢客户端不值得拖垮引擎）。
type wsHub struct {
	mu    sync.Mutex
	conns map[*wsConn]struct{}
}

type wsConn struct {
	c    *websocket.Conn
	send chan []byte
}

func (h *wsHub) add(c *wsConn) {
	h.mu.Lock()
	if h.conns == nil {
		h.conns = map[*wsConn]struct{}{}
	}
	h.conns[c] = struct{}{}
	h.mu.Unlock()
}

func (h *wsHub) remove(c *wsConn) {
	h.mu.Lock()
	delete(h.conns, c)
	h.mu.Unlock()
}

func (h *wsHub) Emit(event string, data any) {
	frame := map[string]any{"event": event, "data": data, "ts": time.Now().UnixMilli()}
	b, err := json.Marshal(frame)
	if err != nil {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	for c := range h.conns {
		select {
		case c.send <- b:
		default: // 慢客户端丢帧
		}
	}
}

func (h *wsHub) closeAll() {
	h.mu.Lock()
	defer h.mu.Unlock()
	for c := range h.conns {
		_ = c.c.Close(websocket.StatusGoingAway, "server shutdown")
	}
	h.conns = nil
}

// broadcast 供 handler 之外主动推帧（当前无调用点，保留给以后的服务端主动事件）
func (h *wsHub) broadcast(frame []byte) {
	h.mu.Lock()
	defer h.mu.Unlock()
	for c := range h.conns {
		select {
		case c.send <- frame:
		default:
		}
	}
}

// handleWS 升级并挂上广播。注意 coder/websocket 的 CloseRead 是"立即返回连接
// 作用域 ctx"，不是阻塞读——必须 <-ctx.Done() 留在 handler 里，否则 handler 一返回
// 连接就被回收，浏览器侧表现为握手成功后立刻 1006。
func (s *uiServer) handleWS(w http.ResponseWriter, r *http.Request) {
	c, err := websocket.Accept(w, r, nil)
	if err != nil {
		return
	}
	conn := &wsConn{c: c, send: make(chan []byte, 256)}
	s.hub.add(conn)
	defer s.hub.remove(conn)
	defer func() { _ = c.CloseNow() }()

	ctx := c.CloseRead(r.Context()) // 读泵：上行只有心跳/关闭，一律丢弃
	pumpDone := make(chan struct{})
	go func() {
		defer close(pumpDone)
		for {
			select {
			case msg, ok := <-conn.send:
				if !ok {
					return
				}
				wctx, cancel := context.WithTimeout(ctx, 5*time.Second)
				err := c.Write(wctx, websocket.MessageText, msg)
				cancel()
				if err != nil {
					return
				}
			case <-ctx.Done():
				return
			}
		}
	}()
	<-ctx.Done()
	<-pumpDone
}
