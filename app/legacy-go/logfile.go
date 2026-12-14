// 日志落盘：模组不写日志文件，它把 VoxLinkMod.LOGGER 交给 Minecraft 的 log4j2 配置，
// 由 vanilla 的 AppenderRefs 落成 <游戏目录>/logs/latest.log（INFO 起、每次启动截断）
// 与 logs/debug.log（DEBUG 起、按天滚动、maxHistory 个历史文件）。
//
// 两个下游功能只认这两个文件名：
//   - LogUploader 读 latest.log 尾部上传（本端 logupload.go 的 logUploadLogPath）
//   - FeedbackUploader 收录 latest.log + debug.log 作附件（本端 feedback.go 的日志目录枚举）
//
// App 侧没有 log4j，由 a.netLog 统一写入这两个文件。
//
// 每次写都 open-append-close 而不是常开句柄：常开句柄在 Windows 上会挡住同目录的
// 外部改写与测试的 TempDir 清理，而本端的日志量（一场连接几千行）用不起也犯不着缓冲。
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
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"
)

const (
	// logRollMax 与 vanilla 的 maxHistory 同数：滚动下来的历史文件最多留 7 个。
	logRollMax = 7
	// logFileThread vanilla 的 pattern 是 "[%d{dd:MM:yyyy HH:mm:ss}] [%t/%level]: %msg%n"；
	// 本端没有 MC 的线程名，%t 位置固定写 "VoxLink"。两个消费者都只原样存/展示文本，不解析它。
	logFileThread = "VoxLink"

	logFileLatest = "latest.log"
	logFileDebug  = "debug.log"
)

// logFiles 一对文件（latest.log / debug.log）的写入器。
//
// truncateLatest 决定 latest.log 的开法，两个入口不同：
//   - UI 版传 true：vanilla 的 File appender 无 append，首次写时截断——"latest = 当前这一场"。
//   - CLI 版传 false：启动器可能把 `voxlink status` 调上千次，截断会把 UI 那一场的
//     latest.log 抹掉（日志上传读的就是它），所以 CLI 只追加，跨天按天滚动防无限增长。
//     模组没有 CLI，这一条是本端自己的裁决，不是移植偏差。
type logFiles struct {
	dir            string
	truncateLatest bool

	mu      sync.Mutex
	started bool
	failed  bool
	day     string // 当前文件归属的那天，跨天即滚动
	nowFn   func() time.Time
}

func newLogFiles(dir string, truncateLatest bool) *logFiles {
	return &logFiles{dir: dir, truncateLatest: truncateLatest}
}

// logFileLevelName 把本端的 level 字符串归一到 vanilla 的全大写 %level。
func logFileLevelName(level string) string {
	switch strings.ToLower(strings.TrimSpace(level)) {
	case "debug", "trace":
		return "DEBUG"
	case "warn", "warning":
		return "WARN"
	case "error", "err", "fatal":
		return "ERROR"
	default:
		return "INFO"
	}
}

// logFileInLatest 对应 vanilla 的 StripFilter：latest.log 不收 DEBUG/TRACE。
func logFileInLatest(level string) bool {
	return logFileLevelName(level) != "DEBUG"
}

func logFileLine(t time.Time, level, msg string) string {
	return fmt.Sprintf("[%02d:%02d:%04d %02d:%02d:%02d] [%s/%s]: %s\n",
		t.Day(), int(t.Month()), t.Year(), t.Hour(), t.Minute(), t.Second(),
		logFileThread, logFileLevelName(level), strings.TrimRight(msg, "\r\n"))
}

func (f *logFiles) now() time.Time {
	if f.nowFn != nil {
		return f.nowFn()
	}
	return time.Now()
}

// Write 追加一行。写失败一律不报也不重试：日志落盘是辅助通道，不能反过来影响调用点。
func (f *logFiles) Write(level, msg string) {
	if f == nil || f.dir == "" {
		return
	}
	now := f.now()
	line := logFileLine(now, level, msg)

	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failed {
		return
	}
	if !f.started {
		if err := f.prepareLocked(now); err != nil {
			f.failed = true // 建目录失败就不再重试，免得每条日志都撞一次磁盘
			return
		}
	} else if day := now.Format("2006-01-02"); day != f.day {
		f.day = day
		f.rollLocked(now) // 跨天滚动；失败只影响历史文件命名，继续往当前文件写
	}

	// debug.log：DEBUG 起全收（vanilla File appender level=DEBUG）
	f.appendLocked(logFileDebug, line)
	// latest.log：INFO 起（StripFilter 掉 DEBUG/TRACE）
	if logFileInLatest(level) {
		f.appendLocked(logFileLatest, line)
	}
}

// prepareLocked 建目录 + 首次归属日期；UI 模式下把 latest.log 截断（vanilla 语义）。
func (f *logFiles) prepareLocked(now time.Time) error {
	if err := os.MkdirAll(f.dir, 0o755); err != nil {
		return err
	}
	f.started = true
	f.day = now.Format("2006-01-02")
	_ = f.rollFileLocked(logFileDebug, "debug", now)
	if f.truncateLatest { // vanilla：latest.log 每次启动截断，不滚动（上一场的正文由 debug.log 留着）
		return os.WriteFile(filepath.Join(f.dir, logFileLatest), nil, 0o644)
	}
	// 滚动失败只影响历史文件的命名，不阻断本次写，所以错误一律忽略
	_ = f.rollFileLocked(logFileLatest, "latest", now)
	return nil
}

// rollLocked 跨天滚动两个追加型文件（latest.log 在 UI 模式下是"当前这一场"，不滚它）。
func (f *logFiles) rollLocked(now time.Time) {
	if !f.truncateLatest {
		_ = f.rollFileLocked(logFileLatest, "latest", now)
	}
	_ = f.rollFileLocked(logFileDebug, "debug", now)
}

// rollFileLocked 把不属于今天的 <name> 改名为 <prefix>-<该文件当天时刻>.log，
// 再把该前缀的历史裁到 logRollMax 个（vanilla TimeBasedRollingPolicy + maxHistory）。
func (f *logFiles) rollFileLocked(name, prefix string, now time.Time) error {
	cur := filepath.Join(f.dir, name)
	st, err := os.Stat(cur)
	if err != nil {
		if os.IsNotExist(err) {
			return nil
		}
		return err
	}
	if st.ModTime().Format("2006-01-02") == now.Format("2006-01-02") {
		return nil // 还是同一天：继续追加
	}
	rolled := filepath.Join(f.dir, prefix+"-"+st.ModTime().Format("2006-01-02_15-04-05")+".log")
	if err := os.Rename(cur, rolled); err != nil {
		return err
	}
	f.pruneLocked(prefix)
	return nil
}

func (f *logFiles) appendLocked(name, line string) {
	file, err := os.OpenFile(filepath.Join(f.dir, name),
		os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return
	}
	_, _ = file.WriteString(line)
	_ = file.Close()
}

func (f *logFiles) pruneLocked(prefix string) {
	matches, err := filepath.Glob(filepath.Join(f.dir, prefix+"-*.log"))
	if err != nil || len(matches) <= logRollMax {
		return
	}
	sort.Slice(matches, func(i, j int) bool {
		si, e1 := os.Stat(matches[i])
		sj, e2 := os.Stat(matches[j])
		if e1 != nil || e2 != nil {
			return matches[i] < matches[j]
		}
		return si.ModTime().Before(sj.ModTime())
	})
	for _, p := range matches[:len(matches)-logRollMax] {
		_ = os.Remove(p)
	}
}
