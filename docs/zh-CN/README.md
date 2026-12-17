# VoxLink App 接入文档

给要接入 VoxLink App 的第三方启动器、工具和安卓应用看的。想改 VoxLink 本身的代码、看工程约定和构建方式，去 [工程约定](engineering.md)。

对外有三块可以接：

- **CLI**：一条命令一行 JSON，长任务用 NDJSON 持续推事件。支持建房/加房、大厅、工单、ModSync、更新，是桌面启动器和脚本的主要接入面。
- **安卓 sidecar**：把安卓版 CLI 改名成 `libvoxlink.so`，作为子进程从启动器里启动。
- **本地 HTTP/WebSocket API**：`ui serve` 在 `127.0.0.1` 上提供 `/api/{method}`、`/ws` 和静态页面。官方安卓应用和悬浮窗用的就是这套，你也可以拿来做自己的安卓界面。

| 页面 | 内容 |
|---|---|
| [快速开始](quickstart.md) | 最小建房/加房流程和安卓 sidecar 示例 |
| [CLI 参考](cli.md) | 调用方式、全局参数、命令表、返回格式、退出码、会话生命周期 |
| [事件参考](events.md) | 事件列表、字段、CLI/WS 格式差异、连接状态变化 |
| [安卓接入](android.md) | 打包 `libvoxlink.so`、ProcessBuilder、环境变量、本地 HTTP/WS API、限制 |
| [报错与排查](errors.md) | 错误码、退出码、常见接入问题、日志位置 |
| [工程约定](engineering.md) | 源码布局、内部约定、简短构建/测试说明 |

返回：[项目主页](../../README.md) · [English](../en/README.md)