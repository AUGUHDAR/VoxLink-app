# 快速开始

## 选接入方式

- 桌面启动器或脚本：用 CLI（发布包叫 `VoxLink-CLI-<os>-<arch>`，本地构建产物叫 `voxlink`）。
- 安卓启动器：把 `VoxLink-CLI-android-arm64` 放进 `jniLibs/arm64-v8a/libvoxlink.so`，用 `ProcessBuilder` 启动。见 [安卓接入](android.md)。
- 自己写界面：跑 `ui serve`，用 [安卓接入](android.md) 里的本地 HTTP/WS API。

## 建房

`--port` 是游戏正在监听的本地 TCP 端口，先开存档局域网或者启动服务端。端口必须在 `127.0.0.1` 上可连接，范围 1024–65535。

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room create ^
  --name "My Server" --port 25565 ^
  --client-tag MyLauncher ^
  --events ndjson --timeout 0
```

stdout 按行输出 JSON。命令结果带 `ok`，事件带 `event`。两种行可能交错出现，按每行的字段判断类型，别依赖行号：

```json
{"data":{"code":"ABC234","expiresIn":300,"hostIp":"...","hostPort":25565,"hostToken":"...","name":"My Server"},"ok":true}
{"event":"session:state","room":{"code":"ABC234","isHost":true},"state":"hosting","ts":1730000000000}
```

把 `data.code` 显示给用户。这个进程要一直活着，房间才在。退出时发 Ctrl+C/SIGINT 让它请求 `/room/leave`；如果直接强杀，房间会等到服务端心跳过期（大约 5 分钟）才消失。

## 加房

```
VoxLink-CLI-windows-amd64-v1.0.3.exe room join --code ABC234 --events ndjson --timeout 0
```

`--modsync` 默认是 `gate`。缺必装模组时命令仍返回 `ok:true`：

```json
{"data":{"gate":{...},"joined":false,"next":[...],"reason":"MODSYNC_CHOOSE"},"ok":true}
```

把 `gate` 的各分区展示给用户，然后按情况重跑：`--modsync apply`（下载可自动装的模组，完成后加入）、`--modsync skip`（标记本房跳过并直接加入）、`--modsync off`（完全不检查）。

隧道连上后会收到 `conn:state`，`status` 为 `success`，里面有一个 `address`，例如 `127.0.0.1:51234`，填进游戏的服务器地址即可。`phase` 可能先是 `p2p`，失败后变 `prelay`/`turn`，之后直连打通则切回 `direct`。始终使用最新的 `conn:state.address`。

## 安卓启动器最小示例

```java
ProcessBuilder pb = new ProcessBuilder(
    new File(getApplicationInfo().nativeLibraryDir, "libvoxlink.so").getAbsolutePath(),
    "room", "join", "--code", "ABC234", "--events", "ndjson", "--timeout", "0");
pb.environment().put("VOXLINK_HOME", getFilesDir().getAbsolutePath());
pb.environment().put("VOXLINK_EXT_ROOT", Environment.getExternalStorageDirectory().getAbsolutePath());
pb.redirectErrorStream(true);
Process process = pb.start();
```

要持续读取 stdout；stderr 也要消费或合并，否则管道写满会把引擎卡住。打包方式和环境变量见 [安卓接入](android.md)。

## 版本检查

运行时用 `--version` 或 `describe --json` 获取能力，不要写死命令表。`describe --json` 会返回 `protocolVersion`（当前为 `7`）、`capabilities`、带参数信息的 `commands`，以及 `knownDefects`。遇到不认识的、或者更大的 `protocolVersion` 就按不兼容处理，提示用户更新 CLI。

需要自己构建二进制的话，看 [工程约定](engineering.md) 最后的构建说明。