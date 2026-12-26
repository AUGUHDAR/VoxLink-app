"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadCore, loadModule, flush, deferred, FakeEvent
} = require("./frontend-test-harness");

async function boot(handlers = {}) {
  const env = createWindowEnv();
  const VL = loadCore(env);
  const calls = [];
  const merged = Object.assign({
    DetectMcPorts: async () => ({ ports: [] }),
    DetectGamePort: async (port) => ({ port, listening: false, isMc: false }),
    GetModSyncSettings: async () => ({
      instances: [],
      activeInstance: "",
      joinRequiredModsCheck: true,
      hostModSyncPublish: true
    }),
    SaveModSyncSettings: async (payload) => JSON.parse(String(payload)),
    CreateRoom: async (payload) => ({ code: "ABC234", ...JSON.parse(String(payload)) })
  }, handlers);
  VL.api = async function (name, ...args) {
    calls.push({ name, args });
    const handler = merged[name];
    if (!handler) throw new Error("unexpected api " + name);
    return handler(...args);
  };
  const btn = VL.$("#create-btn");
  btn.appendChild(env.document.createElement("span"));
  btn.appendChild(env.document.createElement("span"));
  loadModule(env, "create.js");
  VL.initCreate();
  return { env, VL, calls, btn };
}

async function settle(ms = 10) { await flush(ms); }

function fillCreate(VL, values) {
  VL.$("#create-name").value = values.name || "房";
  VL.$("#create-pw").value = values.pw || "";
  VL.$("#create-loader").value = values.loader || "";
  VL.$("#create-version").value = values.version || "";
  VL.$("#create-category").value = values.category || "";
  VL.$("#create-category-custom").value = values.categoryCustom || "";
  VL.$("#create-host-port").value = values.port === undefined ? "25565" : String(values.port);
  VL.$("#create-visible").checked = values.visible === undefined ? true : values.visible;
}

test("create: initial detection fills first port and renders multiple-port select", async () => {
  const { env, VL, calls } = await boot({
    DetectMcPorts: async () => ({ ports: [{ port: 65239, pid: 1 }, { port: 25565, pid: 2 }] })
  });
  await settle();
  assert.equal(calls.filter((c) => c.name === "DetectMcPorts").length, 1);
  const port = VL.$("#create-host-port");
  assert.equal(port.value, 65239);
  const select = VL.$("#create-port-select");
  assert.equal(select.classList.contains("hidden"), false);
  assert.match(select.innerHTML, /65239/);
  assert.match(select.innerHTML, /25565/);
  assert.equal(select.value, "65239");
  assert.match(VL.$("#create-port-hint").textContent, /检测到 2 个/);
  assert.equal(VL.$("#create-port-detect").disabled, false);

  select.value = "25565";
  select.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  assert.equal(port.value, "25565");
  assert.equal(VL.$("#create-port-detect").disabled, false);
});

test("create: detection failure keeps visible failure hint and re-enables button", async () => {
  const { VL } = await boot({
    DetectMcPorts: async () => { throw Object.assign(new Error("socket boom"), { code: "DETECT_FAILED" }); }
  });
  await settle();
  const hint = VL.$("#create-port-hint");
  assert.match(hint.textContent, /检测失败/);
  assert.match(hint.textContent, /socket boom/);
  assert.equal(hint.classList.contains("form-hint-neutral"), true);
  assert.equal(VL.$("#create-port-select").classList.contains("hidden"), true);
  assert.equal(VL.$("#create-port-detect").disabled, false);
});

test("create: auto detection does not overwrite a port the player edited mid-request", async () => {
  const pending = deferred();
  const { VL } = await boot({ DetectMcPorts: () => pending.promise });
  await settle(2);
  assert.equal(VL.$("#create-port-detect").disabled, true);
  const port = VL.$("#create-host-port");
  port.value = "30000";
  port.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  pending.resolve({ ports: [{ port: 65239, pid: 1 }] });
  await settle();
  assert.equal(port.value, "30000");
  assert.equal(VL.$("#create-port-detect").disabled, false);
});

test("create: MC port probe suggests detected version without overwriting player input", async () => {
  const { VL, calls } = await boot({
    DetectMcPorts: async () => ({ ports: [{ port: 25565, pid: 1 }] }),
    DetectGamePort: async (port) => ({
      port, listening: true, isMc: true, protocol: 767,
      version: "1.21.1", versionKnown: true, loader: "fabric"
    })
  });
  await settle(30);
  const probeCall = calls.find((c) => c.name === "DetectGamePort");
  assert.ok(probeCall);
  assert.deepEqual(probeCall.args, [25565]);
  const suggest = VL.$("#create-port-suggest");
  assert.equal(suggest.classList.contains("hidden"), false);
  assert.match(suggest.innerHTML, /1\.21\.1/);
  assert.match(suggest.innerHTML, /fabric/);
  // 自动检测只给建议，不替玩家填写：留空仍不会进入模组端大厅
  assert.equal(VL.$("#create-version").value, "");
  assert.equal(VL.$("#create-loader").value, "");

  const apply = suggest.querySelector("#create-suggest-apply");
  assert.ok(apply);
  apply.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  assert.equal(VL.$("#create-version").value, "1.21.1");
  assert.equal(VL.$("#create-loader").value, "fabric");
  assert.match(suggest.innerHTML, /已选择/);
});

test("create: player-entered version wins until they explicitly apply the suggestion", async () => {
  const { VL } = await boot({
    DetectGamePort: async (port) => ({
      port, listening: true, isMc: true, protocol: 763,
      version: "1.20.1", versionKnown: true
    })
  });
  const port = VL.$("#create-host-port");
  VL.$("#create-version").value = "1.20.4";
  port.value = "25565";
  port.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  await settle(450);
  assert.equal(VL.$("#create-version").value, "1.20.4");
  const suggest = VL.$("#create-port-suggest");
  assert.equal(suggest.classList.contains("hidden"), false);
  assert.match(suggest.innerHTML, /1\.20\.1/);
});

test("create: unknown MC version and non-MC service show distinct hints", async () => {
  const { VL, calls } = await boot({
    DetectGamePort: async (port) => port === 8080
      ? { port, listening: true, isMc: false }
      : { port, listening: true, isMc: true, protocol: 9999, version: "未知", versionKnown: false }
  });
  const port = VL.$("#create-host-port");
  port.value = "25570";
  port.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  await settle(450);
  let suggest = VL.$("#create-port-suggest");
  assert.match(suggest.innerHTML, /版本未知/);
  suggest.querySelector("#create-suggest-unknown").dispatchEvent(new FakeEvent("click", { bubbles: true }));
  assert.equal(VL.$("#create-version").value, "未知");

  // 换一个非 MC 端口：必须重新探测并给出“不是 Minecraft”提示
  calls.length = 0;
  port.value = "8080";
  port.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  await settle(450);
  assert.equal(calls.filter((c) => c.name === "DetectGamePort").length, 1);
  suggest = VL.$("#create-port-suggest");
  assert.match(suggest.innerHTML, /不是 Minecraft/);
});

test("create: password toggles visibility disabled and warning state", async () => {
  const { env, VL } = await boot();
  const pw = VL.$("#create-pw");
  const visible = VL.$("#create-visible");
  const warn = VL.$("#create-pw-warn");
  visible.checked = true;
  pw.value = "secret";
  pw.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  assert.equal(visible.checked, false);
  assert.equal(visible.disabled, true);
  assert.equal(warn.classList.contains("hidden"), false);

  pw.value = "";
  pw.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  assert.equal(visible.disabled, false);
  assert.equal(warn.classList.contains("hidden"), true);
  assert.equal(visible.checked, false);
});

test("create: custom category shows input and focuses it", async () => {
  const { env, VL } = await boot();
  const cat = VL.$("#create-category");
  const field = VL.$("#create-category-custom-field");
  cat.value = "__custom__";
  cat.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  assert.equal(field.classList.contains("hidden"), false);
  assert.equal(env.document.activeElement, VL.$("#create-category-custom"));
  cat.value = "tech";
  cat.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  assert.equal(field.classList.contains("hidden"), true);
});

test("create: validation rejects bad port and blank custom category", async () => {
  const { VL, calls } = await boot();
  fillCreate(VL, { port: "", category: "" });
  VL.$("#create-btn").click();
  await settle();
  assert.equal(VL.$("#create-error").classList.contains("hidden"), false);
  assert.match(VL.$("#create-error").textContent, /1024/);
  assert.equal(calls.filter((c) => c.name === "CreateRoom").length, 0);

  fillCreate(VL, { port: "70000" });
  VL.$("#create-btn").click();
  await settle();
  assert.match(VL.$("#create-error").textContent, /1024/);
  assert.equal(calls.filter((c) => c.name === "CreateRoom").length, 0);

  fillCreate(VL, { port: "25565", category: "__custom__", categoryCustom: "   " });
  VL.$("#create-btn").click();
  await settle();
  assert.match(VL.$("#create-error").textContent, /分类/);
  assert.equal(calls.filter((c) => c.name === "CreateRoom").length, 0);
});

test("create: valid submit trims fields and sends expected CreateRoom payload", async () => {
  const { VL, calls } = await boot();
  const hosted = [];
  VL.onHosted = (data) => hosted.push(data);
  fillCreate(VL, {
    name: "  我的房间  ",
    pw: "pw",
    loader: "NeoForge",
    version: "1.20.1-very-long-version-string",
    category: "__custom__",
    categoryCustom: " 超长分类名称测试一二三四五六七八九十 1234567890 ",
    port: "25565",
    visible: true
  });
  VL.$("#create-btn").click();
  await settle();
  const call = calls.find((c) => c.name === "CreateRoom");
  assert.ok(call);
  const payload = JSON.parse(call.args[0]);
  assert.equal(payload.name, "我的房间");
  assert.equal(payload.password, "pw");
  assert.equal(payload.loader, "neoforge");
  assert.equal(payload.gameVersion, "1.20.1-very-long");
  assert.equal(payload.category, "超长分类名称测试一二三四五六七八九十 12345");
  assert.equal(payload.hostPort, 25565);
  assert.equal(payload.visible, true);
  assert.equal(hosted.length, 1);
  assert.equal(hosted[0].code, "ABC234");
  assert.equal(VL.$("#create-btn").disabled, false);
});

test("create: default name and unknown loader fallback to safe values", async () => {
  const { VL, calls } = await boot();
  fillCreate(VL, { name: "   ", loader: "weird-loader", version: "", port: "1024" });
  VL.$("#create-btn").click();
  await settle();
  const payload = JSON.parse(calls.find((c) => c.name === "CreateRoom").args[0]);
  assert.equal(payload.name, "VoxLink Room");
  assert.equal(payload.loader, "");
  assert.equal(payload.gameVersion, "");
  assert.equal(payload.hostPort, 1024);
});

test("create: repeated click and Enter while creating only send one request", async () => {
  const pending = deferred();
  const { VL, calls } = await boot({ CreateRoom: () => pending.promise });
  fillCreate(VL, { port: "25565" });
  VL.$("#create-btn").click();
  VL.$("#create-btn").click();
  VL.$("#create-name").dispatchEvent(new FakeEvent("keydown", { key: "Enter" }));
  await settle();
  assert.equal(calls.filter((c) => c.name === "CreateRoom").length, 1);
  assert.equal(VL.$("#create-btn").disabled, true);
  pending.resolve({ code: "ABC234" });
  await settle();
  assert.equal(VL.$("#create-btn").disabled, false);
});

test("create: PORT_NOT_LISTENING renders inline port error; other errors top error", async () => {
  const { env, VL } = await boot({
    CreateRoom: async () => { throw Object.assign(new Error("端口 25565 没服务"), { code: "PORT_NOT_LISTENING" }); }
  });
  fillCreate(VL, { port: "25565" });
  VL.$("#create-btn").click();
  await settle();
  const portErr = VL.$("#create-port-error");
  assert.equal(portErr.classList.contains("hidden"), false);
  assert.match(portErr.textContent, /没服务/);
  assert.equal(env.document.activeElement, VL.$("#create-host-port"));
  assert.equal(VL.$("#create-btn").disabled, false);

  const second = await boot({
    CreateRoom: async () => { throw Object.assign(new Error("boom"), { code: "INVALID" }); }
  });
  fillCreate(second.VL, { port: "25565" });
  second.VL.$("#create-btn").click();
  await settle();
  assert.equal(second.VL.$("#create-error").classList.contains("hidden"), false);
  assert.match(second.VL.$("#create-error").textContent, /boom/);
});

test("create: ModSync settings autofill only fills untouched loader/version", async () => {
  const pending = deferred();
  const { env, VL } = await boot({
    GetModSyncSettings: () => pending.promise
  });
  await settle(2);
  const loader = VL.$("#create-loader");
  const version = VL.$("#create-version");
  loader.value = "fabric";
  loader.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  pending.resolve({
    instances: [],
    activeInstance: "",
    loader: "forge",
    mcVersion: "1.20.1",
    hostModSyncPublish: true,
    joinRequiredModsCheck: false
  });
  await settle();
  assert.equal(loader.value, "fabric");
  assert.equal(version.value, "1.20.1");
});

test("create: publish toggle rewrites full settings snapshot preserving join check", async () => {
  const saves = [];
  const { VL, calls } = await boot({
    GetModSyncSettings: async () => ({
      instances: [{ name: "inst", loader: "forge", gameVersion: "1.20.1" }],
      activeInstance: "inst",
      joinRequiredModsCheck: false,
      hostModSyncPublish: true
    }),
    SaveModSyncSettings: async (payload) => {
      const parsed = JSON.parse(String(payload));
      saves.push(parsed);
      return parsed;
    }
  });
  await settle();
  const publish = VL.$("#create-ms-publish");
  assert.equal(publish.checked, true);
  publish.checked = false;
  publish.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await settle();
  assert.equal(saves.length, 1);
  assert.deepEqual(saves[0], {
    instances: [{ name: "inst", loader: "forge", gameVersion: "1.20.1" }],
    activeInstance: "inst",
    joinRequiredModsCheck: false,
    hostModSyncPublish: false
  });
  assert.ok(calls.some((c) => c.name === "GetModSyncSettings"));
});

test("create: choosing an instance updates form loader and version", async () => {
  const saves = [];
  const { VL } = await boot({
    GetModSyncSettings: async () => ({
      instances: [{ name: "inst", loader: "forge", gameVersion: "1.20.1" }],
      activeInstance: "",
      joinRequiredModsCheck: true,
      hostModSyncPublish: true
    }),
    SaveModSyncSettings: async (payload) => {
      const parsed = JSON.parse(String(payload));
      saves.push(parsed);
      return parsed;
    }
  });
  await settle();
  const select = VL.$("#create-ms-instance");
  select.value = "inst";
  select.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await settle();
  assert.equal(VL.$("#create-loader").value, "forge");
  assert.equal(VL.$("#create-version").value, "1.20.1");
  assert.equal(saves[0].activeInstance, "inst");
});

test("create: resetCreateForm clears form, resets manual-port guard, and re-enables visibility", async () => {
  const { VL } = await boot();
  fillCreate(VL, { name: "x", pw: "p", version: "1.19", port: "12345", visible: false });
  VL.$("#create-loader").value = "forge";
  VL.$("#create-pw").dispatchEvent(new FakeEvent("input", { bubbles: true }));
  VL.resetCreateForm();
  assert.equal(VL.$("#create-name").value, "");
  assert.equal(VL.$("#create-pw").value, "");
  assert.equal(VL.$("#create-version").value, "");
  assert.equal(VL.$("#create-loader").value, "");
  assert.equal(VL.$("#create-host-port").value, "");
  assert.equal(VL.$("#create-visible").checked, true);
  assert.equal(VL.$("#create-visible").disabled, false);
  assert.equal(VL.$("#create-pw-warn").classList.contains("hidden"), true);
  assert.equal(VL.$("#create-error").classList.contains("hidden"), true);
});
