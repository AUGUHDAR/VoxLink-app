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
    StartUpdateDownload: async () => ({ started: true }),
    ApplyUpdate: async () => ({ scheduled: true, version: "1.0.5" }),
    RememberUpdateChoice: async () => ({}),
    AutoUpdateOnBoot: async () => ({ prompt: false, info: null })
  }, handlers);
  VL.api = async function (name, ...args) {
    calls.push({ name, args });
    const handler = merged[name];
    if (!handler) throw new Error("unexpected api " + name);
    return handler(...args);
  };
  loadModule(env, "update.js");
  VL.update.bind();
  VL.update.bindEvents();
  env.document.querySelector("#upd-modal").classList.add("hidden");
  return { env, VL, calls };
}

async function settle() { await flush(5); }

test("update: openModal fills version info and closeModal toggles visibility", async () => {
  const { env, VL } = await boot();
  assert.equal(VL.update.isOpen(), false);
  VL.update.openModal({
    current: "1.0.2", version: "1.0.5", notes: "修复 bug", source: "gitee"
  });
  assert.equal(VL.update.isOpen(), true);
  assert.equal(env.document.querySelector("#upd-current").textContent, "v1.0.2");
  assert.equal(env.document.querySelector("#upd-latest").textContent, "v1.0.5");
  assert.equal(env.document.querySelector("#upd-notes").textContent, "修复 bug");
  assert.match(env.document.querySelector("#upd-src").textContent, /Gitee/);
  VL.update.closeModal();
  assert.equal(VL.update.isOpen(), false);
});

test("update: checkOnBoot opens prompt only when available", async () => {
  const { env, VL, calls } = await boot({
    AutoUpdateOnBoot: async () => ({
      prompt: true, info: { current: "1.0.2", version: "1.0.5", notes: "" }
    })
  });
  await VL.update.checkOnBoot();
  assert.equal(calls[0].name, "AutoUpdateOnBoot");
  assert.equal(VL.update.isOpen(), true);
  assert.equal(env.document.querySelector("#upd-notes").textContent, "本次更新没有额外说明");
});

test("update: checkOnBoot swallows backend failures", async () => {
  const { VL } = await boot({
    AutoUpdateOnBoot: async () => { throw new Error("offline"); }
  });
  await assert.doesNotReject(() => VL.update.checkOnBoot());
  assert.equal(VL.update.isOpen(), false);
});

test("update: startNow guards duplicate calls and renders direct progress payloads", async () => {
  const first = deferred();
  const { env, VL, calls } = await boot({
    StartUpdateDownload: () => first.promise
  });
  VL.update.openModal({ current: "1.0.2", version: "1.0.5", notes: "x" });
  const now = env.document.querySelector("#upd-now");
  const clickPromise = now.click();
  await settle();
  assert.equal(calls.filter((c) => c.name === "StartUpdateDownload").length, 1);
  assert.equal(now.disabled, true);
  // busy 状态下重复触发被忽略
  env.runtimeHandlers["update:progress"]({ progress: 42 });
  assert.equal(env.document.querySelector("#upd-progress-fill").style.width, "42%");
  assert.match(env.document.querySelector("#upd-progress-text").textContent, /42%/);
  env.runtimeHandlers["update:progress"]({ data: { progress: 55 } });
  assert.equal(env.document.querySelector("#upd-progress-fill").style.width, "55%");
  first.resolve({ started: true });
  await clickPromise;
  env.runtimeHandlers["update:ready"]({ version: "1.0.5" });
  assert.equal(now.disabled, false);
  assert.equal(now.textContent, "安装并重启");
  await now.click();
  await settle();
  assert.deepEqual(calls.map((c) => c.name), ["StartUpdateDownload", "ApplyUpdate"]);
});

test("update: direct update:failed payload resets busy and shows real error", async () => {
  const { env, VL } = await boot({
    StartUpdateDownload: async () => ({ started: true })
  });
  const toasts = [];
  VL.toast = (msg, type) => toasts.push({ msg, type });
  VL.update.openModal({ current: "1.0.2", version: "1.0.5", notes: "x" });
  const now = env.document.querySelector("#upd-now");
  const later = env.document.querySelector("#upd-later");
  await now.click();
  await settle();
  assert.equal(now.disabled, true);
  assert.equal(later.disabled, true);
  env.runtimeHandlers["update:failed"]({ error: "SHA256 校验失败" });
  assert.equal(now.disabled, false);
  assert.equal(later.disabled, false);
  assert.equal(env.document.querySelector("#upd-progress").classList.contains("hidden"), true);
  assert.ok(toasts.some((t) => t.msg.includes("SHA256 校验失败")));
});

test("update: StartUpdateDownload refusal re-enables buttons", async () => {
  const { env, VL } = await boot({
    StartUpdateDownload: async () => ({ started: false, error: "NO_UPDATE" })
  });
  const toasts = [];
  VL.toast = (msg) => toasts.push(msg);
  VL.update.openModal({ current: "1.0.2", version: "1.0.5", notes: "x" });
  await env.document.querySelector("#upd-now").click();
  await settle();
  assert.equal(env.document.querySelector("#upd-now").disabled, false);
  assert.equal(env.document.querySelector("#upd-later").disabled, false);
  assert.ok(toasts.some((m) => m.includes("NO_UPDATE")));
});

test("update: later records choice with version and closes modal", async () => {
  const { env, VL, calls } = await boot();
  VL.update.openModal({ current: "1.0.2", version: "1.0.5", notes: "x" });
  await env.document.querySelector("#upd-later").click();
  await settle();
  const call = calls.find((c) => c.name === "RememberUpdateChoice");
  assert.ok(call);
  assert.deepEqual(call.args, ["later", "1.0.5"]);
  assert.equal(VL.update.isOpen(), false);
});

test("update: later still closes modal if RememberUpdateChoice fails", async () => {
  const { env, VL } = await boot({
    RememberUpdateChoice: async () => { throw new Error("offline"); }
  });
  VL.update.openModal({ current: "1.0.2", version: "1.0.5", notes: "x" });
  await env.document.querySelector("#upd-later").click();
  await settle();
  assert.equal(VL.update.isOpen(), false);
});

test("update: overlay and Escape trigger later when idle, ignored while busy", async () => {
  const pending = deferred();
  const { env, VL, calls } = await boot({
    StartUpdateDownload: () => pending.promise
  });
  VL.update.openModal({ current: "1.0.2", version: "1.0.5", notes: "x" });
  const modal = env.document.querySelector("#upd-modal");
  // busy 时点击遮罩无效
  const clickPromise = env.document.querySelector("#upd-now").click();
  await settle();
  modal.dispatchEvent(new FakeEvent("click", { bubbles: false }));
  await settle();
  assert.equal(VL.update.isOpen(), true);
  pending.resolve({ started: true });
  await clickPromise;
  // ready 后按 Escape 触发 later
  env.runtimeHandlers["update:ready"]({ version: "1.0.5" });
  env.document.dispatchEvent(new FakeEvent("keydown", { key: "Escape" }));
  await settle();
  assert.equal(VL.update.isOpen(), false);
  assert.equal(calls.filter((c) => c.name === "RememberUpdateChoice").length, 1);
});

test("update: applying update reports failure when backend returns ok=false shape", async () => {
  const { env, VL } = await boot({
    ApplyUpdate: async () => ({ ok: false, error: "安装失败" })
  });
  const toasts = [];
  VL.toast = (msg) => toasts.push(msg);
  VL.update.openModal({ current: "1.0.2", version: "1.0.5", notes: "x" });
  env.runtimeHandlers["update:ready"]({ version: "1.0.5" });
  await env.document.querySelector("#upd-now").click();
  await settle();
  assert.ok(toasts.some((m) => m.includes("安装失败")));
});