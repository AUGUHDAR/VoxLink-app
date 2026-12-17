# 事件参考

所有入口的事件都来自同一个 `EventBus`，但线上格式不同：

- **CLI NDJSON**（`--events ndjson`）：每个事件是 stdout 的一行，带 `event` 和 `ts`，对象字段直接摊在顶层：

  ```json
  {"event":"conn:state","address":"","detail":"","phase":"p2p","status":"trying","ts":1730000000000}
  ```

- **本地 WebSocket**（`ui serve` 的 `/ws?token=...`）：每帧文本是 `{event, data, ts}`，字段放在 `data` 里：

  ```json
  {"event":"conn:state","data":{"phase":"p2p","status":"trying","address":"","detail":""},"ts":1730000000000}
  ```

`ts` 是 Unix 毫秒时间戳。不认识的事件名和字段直接忽略，后面可能新增。

## 事件列表

| 事件 | 字段 | 何时触发 / 含义 |
|---|---|---|
| `session:state` | `state`, `room` | `state` 为 `idle`、`hosting` 或 `in_room`。建房/在房时 `room` 是房间对象；`idle` 事件没有 `room`。建房、加房、退房时都会发。 |
| `conn:state` | `phase`, `status`, `address`, `detail`, `nat`?, `progress`? | 连接进度。`phase`：`p2p`、`direct`、`prelay`、`turn`、`fed`（Happy Link）。`status`：`trying`、`success`、`failed`、`idle`。`status` 为 `success` 时 `address` 就是给游戏填的本地地址。 |
| `net:log` | `level`, `msg` | 诊断日志：STUN/NAT 结果（`stun_probe_done nat=...`）、加房重试/限流、传输连接断开等。用来排查问题，不要拿它当状态机。 |
| `signal` | `type`, `from`, `data`, `timestamp` | 原始信令消息。仅供了解细节，界面状态请跟 `session:state`/`conn:state`。 |
| `modsync:progress` | `overallPct`, `done`, `total`, `current` | ModSync 下载进度。 |
| `modsync:download` | `outcome`, `downloaded` | ModSync 下载结束（判断 `outcome == "done"`）。 |
| `modsync:resolve` | `resolving` | 开始/结束解析模组。 |
| `modsync:resolved` | `key`, `title`, `bucket` | 某个模组归入某个分区。 |
| `log:uploaded` | `scope`, `ok`, `size` | 日志上传结束。 |
| `update:progress` | `progress` | 更新下载进度。 |
| `update:failed` | `error` | 更新下载失败。 |
| `update:ready` | `version` | 更新已下好，可以安装。 |

`describe --json` 的 `events` 数组只列了 4 个 CLI 兼容事件（`session:state`、`conn:state`、`signal`、`net:log`）。CLI 和 `/ws` 实际还会转发上面的 ModSync、日志上传、更新事件。

## 一次连接的典型事件

房客用 `--events ndjson` 加房，可能看到：

```json
{"event":"session:state","room":{"code":"ABC234","isHost":false},"state":"in_room","ts":1730000000000}
{"event":"conn:state","address":"","detail":"","phase":"p2p","status":"trying","ts":1730000000100}
{"event":"net:log","level":"info","msg":"stun_probe_done nat=symmetric","ts":1730000000200}
{"event":"conn:state","address":"127.0.0.1:51234","detail":"","phase":"direct","status":"success","ts":1730000001200}
```

直连失败时 `phase` 会先变成 `prelay` 或 `turn`，再以 `status:"success"` 给出 `address`。之后后台打洞成功还可能再发一条 `phase:"direct"`、`status:"success"` 的 `conn:state`。以最新一条的 `address` 为准，同时保持隧道进程不退出。

## 稳定消费事件

- 事件是实时广播（容量 1024），不能回放。消费慢或者重连后会丢事件。
- 新起进程或重连 `/ws` 后，先用 `room status` / `GetSessionState` 和 `GetConnState` 拿当前快照，再继续跟事件。
- 安卓上给游戏填地址看 `conn:state`；`session:state` 变成 `idle` 表示已退房或会话结束。
- CLI 和 `/ws` 都没带事件序号。`ts` 只能当排序参考，关键状态变化用快照接口核对。