"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const {
  JS_DIR, createWindowEnv, loadCore, flush, deferred, FakeEvent
} = require("./frontend-test-harness");

function loadRoomWithHooks(env) {
  const full = path.join(JS_DIR, "room.js");
  let source = fs.readFileSync(full, "utf8");
  source = source.replace(
    "})(window.VL);",
    `VL.__roomTest = {
      state: function () { return conn; },
      session: function () { return session; },
      signals: function () { return signals; },
      reset: connReset,
      start: connStart,
      setSession: function (value) { session = value; },
      renderMods: renderMods,
      pushNetLog: pushNetLog
    };
  })(window.VL);`
  );
  vm.runInNewContext(source, env.context, { filename: full });
  env.VL = env.window.VL;
}

async function boot(handlers = {}) {
  const env = createWindowEnv();
  const VL = loadCore(env);
  env.context.setInterval = (fn, ms) => { const t = setInterval(fn, ms); if (t.unref) t.unref(); return t; };
  env.context.setTimeout = (fn, ms) => { const t = setTimeout(fn, ms); if (t.unref) t.unref(); return t; };
  // 真实的 select 节点，用于验证分类回显
  const hsCategory = env.document.createElement("select");
  hsCategory.id = "hs-category";
  hsCategory.innerHTML = '<option value="">未分类</option><option value="survival">生存</option>';
  env.document.body.appendChild(hsCategory);
  env.document.byId.set("hs-category", hsCategory);

  const calls = [];
  const merged = Object.assign({
    GetSessionState: async () => ({ state: "idle" }),
    GetRoomMods: async () => ({ supported: false }),
    SendRoomUpdate: async () => ({ saved: true }),
    LeaveRoom: async () => ({ ok: true })
  }, handlers);
  VL.api = async function (name, ...args) {
    calls.push({ name, args });
    const handler = merged[name];
    if (!handler) throw new Error("unexpected api " + name);
    return handler(...args);
  };
  VL.copy = (text) => { (VL.__copied || (VL.__copied = [])).push(text); };
  loadRoomWithHooks(env);
  VL.initRoom();
  await flush(5);
  return { env, VL, calls, hsCategory };
}

async function settle(ms = 10) { await flush(ms); }

function setupGuest(VL, overrides) {
  const T = VL.__roomTest;
  T.reset();
  T.setSession(Object.assign({
    state: "in_room", code: "ABC234", name: "测试房", isHost: false,
    currentPlayers: 1, maxPlayers: 8, gameVersion: "1.20.1", loader: "fabric",
    clientType: "app"
  }, overrides || {}));
  T.start();
  return T;
}

test("room: lane transitions, progress updates, exhausted and hint lifecycle", async () => {
  const { env, VL } = await boot();
  const T = setupGuest(VL);
  VL.onConnStateEvent({ phase: "turn", status: "trying", detail: "直连未通，自动使用中继…" });
  VL.onConnStateEvent({ phase: "prelay", status: "trying", detail: "自动使用玩家中继…" });
  VL.onConnStateEvent({ phase: "p2p", status: "trying", detail: "中继均不可用，继续打洞…", progress: { round: 2, relayTried: ["prelay", "turn"], predOff: 3 } });
  const st = T.state();
  assert.equal(st.lanes.turn, true);
  assert.equal(st.lanes.prelay, true);
  assert.equal(st.phase, "p2p");
  assert.equal(st.detail, "中继均不可用，继续打洞…");
  assert.equal(st.progress.round, 2);
  assert.match(VL.$("#conn-phase-text").textContent, /继续打洞/);
  assert.match(VL.$("#conn-timer").textContent, /第 2 轮重试/);
  assert.match(VL.$("#conn-timer").textContent, /已试过：玩家中继 → 服务器中继/);
  assert.match(VL.$("#conn-timer").textContent, /端口预测失效 3 次/);
  assert.equal(VL.$("#conn-spinner").classList.contains("hidden"), false);

  // 同阶段重复播报：刷新进度但不重置 detail（沿用旧叙述）
  VL.onConnStateEvent({ phase: "p2p", status: "trying", detail: "", progress: { round: 3 } });
  assert.equal(T.state().progress.round, 3);
  assert.equal(T.state().detail, "中继均不可用，继续打洞…");
  assert.match(VL.$("#conn-phase-text").textContent, /继续打洞/);

  // 瞬态提示在沿检测后保持可见（3 秒窗口由 connShowHint 控制）
  const hint = VL.$("#conn-hint");
  assert.equal(hint.classList.contains("hidden"), false);
  assert.match(hint.textContent, /中继失败/);
});

test("room: lane switch shows transient failure hint and success card", async () => {
  const { env, VL } = await boot();
  const T = setupGuest(VL);
  VL.onConnStateEvent({ phase: "prelay", status: "trying" });
  VL.onConnStateEvent({ phase: "turn", status: "trying" });
  const hint = VL.$("#conn-hint");
  assert.equal(hint.classList.contains("hidden"), false);
  assert.match(hint.textContent, /中继失败/);

  VL.onConnStateEvent({ phase: "turn", status: "success", address: "127.0.0.1:50000" });
  assert.equal(T.state().status, "success");
  assert.equal(VL.$("#conn-card").classList.contains("hidden"), false);
  assert.equal(VL.$("#conn-phase-box").classList.contains("hidden"), true);
  assert.equal(VL.$("#conn-success").classList.contains("hidden"), false);
  assert.equal(VL.$("#conn-addr").textContent, "127.0.0.1:50000");
  assert.match(VL.$("#conn-success-extra").textContent, /本地映射端口/);
  assert.equal(VL.$("#conn-success-soft").classList.contains("hidden"), false);
  assert.match(VL.$("#conn-success-soft").textContent, /其他游戏/);

  // 复制连接地址
  VL.$("#conn-copy").click();
  assert.deepEqual(VL.__copied, ["127.0.0.1:50000"]);
  assert.ok(env);
});

test("room: success then link_lost returns to trying and restarts elapsed tick", async () => {
  const { VL } = await boot();
  const T = setupGuest(VL);
  VL.onConnStateEvent({ phase: "turn", status: "success", address: "127.0.0.1:50000" });
  assert.equal(T.state().status, "success");
  const oldTick = T.state().tick;
  const oldStarted = T.state().startedAt;
  await settle(15);
  VL.onConnStateEvent({ phase: "turn", status: "trying", detail: "link_lost" });
  const st = T.state();
  assert.equal(st.status, "trying");
  assert.equal(st.address, "");
  assert.equal(st.detail, "");
  assert.ok(st.tick, "link_lost must restart elapsed timer");
  assert.notEqual(st.tick, oldTick);
  assert.ok(st.startedAt >= oldStarted);
  assert.equal(VL.$("#conn-success").classList.contains("hidden"), true);
  assert.equal(VL.$("#conn-phase-box").classList.contains("hidden"), false);
});

test("room: success then lane failed on turn marks lane and shows relayDead hint", async () => {
  const { VL } = await boot();
  const T = setupGuest(VL);
  VL.onConnStateEvent({ phase: "turn", status: "success", address: "127.0.0.1:50000" });
  VL.onConnStateEvent({ phase: "turn", status: "failed" });
  assert.equal(T.state().status, "success");
  assert.equal(T.state().lanes.turn, true);
  assert.match(VL.$("#conn-hint").textContent, /中继通道无响应/);
  assert.equal(VL.$("#conn-success").classList.contains("hidden"), false);
});

test("room: failed phase renders app/mod specific messages and exhausted state", async () => {
  const { VL } = await boot();
  const T = setupGuest(VL, { clientType: "mod" });
  VL.onConnStateEvent({ phase: "direct", status: "failed" });
  assert.equal(VL.$("#conn-phase-box").classList.contains("is-failed"), true);
  assert.match(VL.$("#conn-phase-text").textContent, /版本不兼容/);
  assert.equal(VL.$("#conn-spinner").classList.contains("hidden"), true);

  const app = await boot();
  const A = setupGuest(app.VL, { clientType: "app" });
  app.VL.onConnStateEvent({ phase: "direct", status: "failed" });
  assert.match(app.VL.$("#conn-phase-text").textContent, /其他游戏/);
  assert.equal(A.state().status, "failed");

  // 两条中继道都试过 → exhausted 文案，保留 spinner
  const T2 = setupGuest(VL);
  VL.onConnStateEvent({ phase: "prelay", status: "trying" });
  VL.onConnStateEvent({ phase: "turn", status: "trying" });
  VL.onConnStateEvent({ phase: "turn", status: "failed" });
  VL.onConnStateEvent({ phase: "p2p", status: "trying" });
  VL.onConnStateEvent({ phase: "p2p", status: "failed" });
  assert.equal(VL.$("#conn-phase-box").classList.contains("is-failed"), false);
  assert.match(VL.$("#conn-phase-text").textContent, /中继均不可用/);
  assert.equal(VL.$("#conn-spinner").classList.contains("hidden"), false);
  assert.equal(T2.state().status, "failed");
});

test("room: enterRoomPage fills header, host settings and loads mods", async () => {
  const { env, VL, calls, hsCategory } = await boot({
    GetRoomMods: async () => ({
      supported: true, ready: true, loader: "fabric", mcVersion: "1.20.1",
      mods: [{ title: "Sodium", fileName: "sodium.jar", versionNumber: "0.5", size: 2048 }]
    })
  });
  VL.onHosted = () => {};
  VL.enterRoomPage({
    code: "HOST23", name: "我的主机", isHost: true, category: "weird\"cat",
    visible: false, currentPlayers: 1, maxPlayers: 4, clientType: "app"
  });
  await settle();
  assert.equal(VL.$("#room-name").textContent, "我的主机");
  assert.equal(VL.$("#room-code").textContent, "HOST23");
  assert.match(VL.$("#room-players").innerHTML, /1 \/ 4/);
  assert.equal(VL.$("#room-status-pill").textContent, "等待玩家");
  assert.equal(VL.$("#host-settings-card").classList.contains("hidden"), false);
  assert.equal(VL.$("#hs-name").value, "我的主机");
  assert.equal(hsCategory.value, 'weird"cat');
  const custom = hsCategory.children.find((c) => c.value === 'weird"cat');
  assert.ok(custom, "custom category option should be appended safely");
  assert.equal(env.document.createElement !== undefined, true);
  assert.equal(VL.$("#mods-body").innerHTML.includes("Sodium"), true);
  assert.equal(VL.$("#mods-body").innerHTML.includes("sodium.jar"), true);
  const modsCall = calls.find((c) => c.name === "GetRoomMods");
  assert.ok(modsCall);
  assert.equal(modsCall.args[0], "HOST23");
});

test("room: guest enter hides host settings, starts connection card and logs welcome", async () => {
  const { VL } = await boot();
  VL.enterRoomPage({ code: "GUEST2", name: "客", isHost: false, clientType: "app" });
  await settle();
  assert.equal(VL.$("#host-settings-card").classList.contains("hidden"), true);
  assert.equal(VL.$("#room-status-pill").textContent, "已连接");
  assert.equal(VL.$("#conn-card").classList.contains("hidden"), false);
  assert.equal(VL.__roomTest.state().status, "trying");
  assert.equal(VL.__roomTest.signals().length, 1);
  assert.match(VL.$("#signal-list").innerHTML, /已连接/);
});

test("room: renderMods covers unsupported, unpublished, empty, and unconfigured states", async () => {
  const { VL } = await boot();
  const T = VL.__roomTest;
  T.renderMods({ supported: false });
  assert.match(VL.$("#mods-body").innerHTML, /未开启 ModSync/);
  T.renderMods({ supported: true, ready: false });
  assert.match(VL.$("#mods-body").innerHTML, /未发布必装清单/);
  T.renderMods({ supported: true, ready: true, mods: [] });
  assert.match(VL.$("#mods-body").innerHTML, /空清单/);
  T.renderMods({ supported: true, ready: true, mods: [{ fileName: "x.jar" }] });
  assert.match(VL.$("#mods-body").innerHTML, /x\.jar/);

  VL.modsyncState = () => ({ configured: false });
  let opened = null;
  VL.openModSyncSetup = (code) => { opened = code; };
  VL.__roomTest.setSession({ state: "in_room", code: "ABC234", isHost: false });
  T.renderMods({ supported: true, ready: true, mods: [] });
  assert.match(VL.$("#mods-body").innerHTML, /未配置 MC 实例/);
  VL.$("#mods-setup").click();
  assert.equal(opened, "ABC234");
});

test("room: signal rendering maps known types and caps history at 100", async () => {
  const { VL } = await boot();
  const T = setupGuest(VL);
  VL.onSignalEvent({ type: "join_request", data: { playerName: "Alice", gameVersion: "1.20.1" } });
  VL.onSignalEvent({ type: "disconnect", data: { playerName: "Bob" } });
  VL.onSignalEvent({ type: "host_closing" });
  VL.onSignalEvent({ type: "turn_ready", data: { node: "n1", state: "ok" } });
  VL.onSignalEvent({ type: "mystery" });
  const html = VL.$("#signal-list").innerHTML;
  assert.match(html, /玩家请求加入/);
  assert.match(html, /Alice · 1\.20\.1/);
  assert.match(html, /玩家断开/);
  assert.match(html, /房主把房间关了/);
  assert.match(html, /TURN 中继活动/);
  assert.match(html, /n1 · ok/);
  assert.match(html, /mystery/);
  for (let i = 0; i < 120; i++) VL.onSignalEvent({ type: "connected", data: { playerName: "P" + i } });
  assert.equal(T.signals().length, 100);
  assert.ok(T.signals()[0].data.playerName, "newest signal kept");
  assert.equal(VL.$("#signal-count").textContent, "100 条");
});

test("room: netlog filters IP/port lines, caps 200, and ignores events outside session", async () => {
  const { env, VL } = await boot();
  const T = setupGuest(VL);
  VL.$("#netlog-body").innerHTML = '<div class="netlog-line netlog-faint">暂无日志</div>';
  assert.ok(VL.$("#netlog-body").querySelector(".netlog-faint"));
  VL.onNetLogEvent({ level: "info", msg: "加入房间成功" });
  const body = VL.$("#netlog-body");
  assert.equal(body.querySelector(".netlog-faint"), null);
  assert.equal(body.children.length, 1);
  assert.match(body.children[0].innerHTML, /加入房间成功/);

  VL.onNetLogEvent({ level: "warn", msg: "连接 192.168.1.10:25565 失败" });
  VL.onNetLogEvent({ level: "warn", msg: "端口 :50000 已关闭" });
  assert.equal(body.children.length, 1);
  assert.equal(T.signals().length >= 0, true);

  for (let i = 0; i < 210; i++) T.pushNetLog({ msg: "line " + i });
  assert.equal(body.children.length, 200);

  T.setSession({ state: "idle", code: "" });
  const signalsBefore = T.signals().length;
  const netBefore = body.children.length;
  VL.onNetLogEvent({ msg: "ignored" });
  VL.onSignalEvent({ type: "connected" });
  assert.equal(T.signals().length, signalsBefore);
  assert.equal(body.children.length, netBefore);
  assert.ok(env);
});

test("room: session events navigate, toast closed/error/idle, and leave resets state", async () => {
  const { VL, calls } = await boot();
  const T = VL.__roomTest;
  const toasts = [];
  VL.toast = (msg, type) => toasts.push({ msg, type });
  VL.$("#host-settings-card").classList.add("hidden");
  VL.showPage = (name) => { VL.__pages.push(name); };
  VL.lobbyRefresh = () => { VL.__lobbyRefreshes = (VL.__lobbyRefreshes || 0) + 1; };
  VL.resetCreateForm = () => { VL.__createResets = (VL.__createResets || 0) + 1; };

  VL.onSessionStateEvent({ state: "in_room", room: { code: "ABC234", name: "房", isHost: false, clientType: "app" } });
  assert.equal(T.session().state, "in_room");
  assert.equal(VL.$("#room-name").textContent, "房");
  assert.equal(VL.__pages.includes("room"), true);

  VL.onSessionStateEvent({ state: "closed" });
  assert.equal(toasts[toasts.length - 1].type, "info");
  assert.equal(T.session().state, "idle");
  assert.equal(VL.__pages[VL.__pages.length - 1], "lobby");
  assert.equal(VL.__lobbyRefreshes, 1);
  assert.equal(VL.__createResets, 1);

  VL.onSessionStateEvent({ state: "error", message: "坏了" });
  assert.equal(toasts[toasts.length - 1].msg, "坏了");
  assert.equal(toasts[toasts.length - 1].type, "error");

  const before = VL.__pages.length;
  VL.onSessionStateEvent({ state: "idle" });
  assert.equal(VL.__pages.length, before, "idle outside room should not navigate");
  assert.equal(calls.some((c) => c.name === "LeaveRoom"), false);
});

test("room: leave button requires second confirmation and re-enables after error", async () => {
  const { VL, calls } = await boot({
    LeaveRoom: async () => { throw Object.assign(new Error("no net"), { code: "NETWORK" }); }
  });
  const T = setupGuest(VL);
  const btn = VL.$("#room-leave");
  btn.appendChild(envSpan(VL));
  btn.click();
  await settle();
  assert.equal(btn.classList.contains("armed"), true);
  assert.equal(calls.filter((c) => c.name === "LeaveRoom").length, 0);
  assert.match(VL.$("#room-leave-text").textContent, /确认离开/);

  // 房间状态刷新（如有人进出/改名）会收回二次确认并清掉 armed 样式
  VL.currentPage = () => "room";
  VL.onSessionStateEvent({
    state: "in_room",
    room: { code: "ABC234", name: "测试房", isHost: false, currentPlayers: 2, maxPlayers: 8 }
  });
  assert.equal(btn.classList.contains("armed"), false, "armed class cleared on header rerender");
  assert.equal(VL.$("#room-leave-text").textContent, "离开房间");
  assert.equal(T.session().currentPlayers, 2);

  btn.click();
  await settle();
  assert.equal(btn.classList.contains("armed"), true);
  btn.click();
  await settle();
  assert.equal(calls.filter((c) => c.name === "LeaveRoom").length, 1);
  assert.equal(btn.disabled, false);
  assert.equal(btn.classList.contains("armed"), false, "armed cleared after failed leave");
  assert.equal(VL.$("#room-leave-text").textContent, "离开房间");
  assert.equal(T.session().state, "in_room");
});

function envSpan(VL) {
  const doc = VL.$("#room-leave").ownerDocument;
  const span = doc.createElement("span");
  span.id = "room-leave-text";
  VL.$("#room-leave").appendChild(span);
  return span;
}

test("room: host settings save payload omits blank password and resets on save", async () => {
  const { VL, calls } = await boot();
  setupGuest(VL, { isHost: true });
  VL.$("#host-settings-card").classList.remove("hidden");
  VL.$("#hs-name").value = "  改名后  ";
  VL.$("#hs-category").value = "survival";
  VL.$("#hs-visible").checked = true;
  VL.$("#hs-pw").value = "";
  await VL.$("#hs-save").click();
  await settle();
  let call = calls.filter((c) => c.name === "SendRoomUpdate").pop();
  assert.ok(call);
  let payload = JSON.parse(call.args[0]);
  assert.deepEqual(payload, { name: "改名后", category: "survival", visible: true });

  VL.$("#hs-pw").value = "newpw";
  await VL.$("#hs-save").click();
  await settle();
  call = calls.filter((c) => c.name === "SendRoomUpdate").pop();
  payload = JSON.parse(call.args[0]);
  assert.equal(payload.password, "newpw");
  assert.equal(VL.$("#hs-pw").value, "");
});

test("room: init bindings copy code, toggle netlog, and restore session from backend", async () => {
  const { VL } = await boot({
    GetSessionState: async () => ({
      state: "hosting",
      room: { code: "REST23", name: "恢复房", isHost: true, currentPlayers: 1, maxPlayers: 4 }
    })
  });
  assert.equal(VL.roomInSession(), true);
  assert.equal(VL.$("#room-name").textContent, "恢复房");
  VL.$("#room-code").click();
  assert.deepEqual(VL.__copied, ["REST23"]);

  const body = VL.$("#netlog-body");
  assert.equal(body.classList.contains("collapsed"), false);
  VL.$("#netlog-toggle").click();
  assert.equal(body.classList.contains("collapsed"), true);
  assert.equal(VL.$("#netlog-arrow").classList.contains("collapsed"), true);
  VL.$("#netlog-toggle").click();
  assert.equal(body.classList.contains("collapsed"), false);
});

test("room: applyConnSnapshot overwrites stale connection card after resume", async () => {
  const { VL } = await boot();
  const T = setupGuest(VL);
  VL.onConnStateEvent({ phase: "turn", status: "success", address: "127.0.0.1:50000" });
  assert.equal(T.state().status, "success");

  // 后台期间连接从 P2P 成功回退到重连：快照必须能覆盖旧的 success 卡
  VL.applyConnSnapshot({ status: "trying", phase: "p2p", detail: "直连中", progress: { round: 1 } });
  assert.equal(T.state().status, "trying");
  assert.equal(T.state().address, "");
  assert.equal(T.state().phase, "p2p");
  assert.equal(VL.$("#conn-success").classList.contains("hidden"), true);
  assert.match(VL.$("#conn-phase-text").textContent, /P2P|直连/);

  VL.applyConnSnapshot({ status: "success", phase: "turn", address: "127.0.0.1:60001" });
  assert.equal(T.state().status, "success");
  assert.equal(VL.$("#conn-addr").textContent, "127.0.0.1:60001");

  VL.applyConnSnapshot({ status: "failed", phase: "direct" });
  assert.equal(T.state().status, "failed");

  // 会话已切到别的房时旧连接快照不得套用
  T.setSession({ state: "in_room", code: "OTHER9", isHost: false });
  VL.applyConnSnapshot({ status: "success", phase: "turn", address: "127.0.0.1:60002" });
  assert.equal(T.state().status, "failed");
});