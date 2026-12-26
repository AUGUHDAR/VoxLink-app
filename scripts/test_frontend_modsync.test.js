"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadCore, loadModule, flush, flushMicrotasks
} = require("./frontend-test-harness");

async function boot(options = {}) {
  const env = createWindowEnv();
  const VL = loadCore(env);
  const calls = [];
  const entered = [];
  const settingsView = Object.assign({
    configured: true,
    joinRequiredModsCheck: true,
    hostModSyncPublish: true,
    activeInstance: "inst",
    instances: [{ name: "inst", loader: "fabric", gameVersion: "1.20.1", modsDir: "C:/mods" }]
  }, options.settings || {});
  const handlers = Object.assign({
    GetModSyncSettings: async () => settingsView,
    GetRoomMods: async () => ({ supported: true, ready: true, mods: [{ fileName: "a.jar" }], unknownMods: [] }),
    ModSyncClearGate: async () => ({ cleared: true }),
    ModSyncGate: async () => ({ action: "proceed", outcome: "manifest" }),
    ModSyncHostStatus: async () => ({ configured: false }),
    JoinRoom: async (payload) => {
      const parsed = JSON.parse(String(payload));
      assert.ok(parsed.code);
      return { room: { code: parsed.code, isHost: false } };
    }
  }, options.handlers || {});
  VL.api = async function (name, ...args) {
    calls.push({ name, args });
    const handler = handlers[name];
    if (!handler) throw new Error("unexpected api " + name);
    return handler(...args);
  };
  VL.enterRoomPage = (room, opts) => entered.push({ room, opts });
  loadModule(env, "modsync.js");
  await flush(5);
  return { env, VL, calls, entered, handlers, settingsView };
}

function called(calls, name) {
  return calls.filter((c) => c.name === name);
}

test("modsync: JoinRoom precheck parses direct GetRoomMods data and enters gate", async () => {
  const { env, VL, calls } = await boot();
  const pending = VL.api("JoinRoom", JSON.stringify({ code: "abc234" }));
  await flush(5);
  const clearIdx = calls.findIndex((c) => c.name === "ModSyncClearGate");
  assert.ok(clearIdx >= 0, "gate cleanup should run");
  assert.equal(calls[clearIdx].args[0], "ABC234");
  const roomModsCall = called(calls, "GetRoomMods")[0];
  assert.equal(roomModsCall.args[0], "ABC234");

  // 进入选范围弹窗；点“仅检查必装模组”继续到 ModSyncGate。
  env.document.querySelector("#ms-required").click();
  await flush(5);
  const gateCall = called(calls, "ModSyncGate")[0];
  assert.ok(gateCall, "ModSyncGate should be called");
  assert.deepEqual(JSON.parse(gateCall.args[0]), { code: "ABC234", scope: "required" });
  assert.ok(calls.indexOf(gateCall) > clearIdx, "ClearGate must settle before ModSyncGate");

  await pending;
  const joinCall = called(calls, "JoinRoom")[0];
  assert.ok(joinCall);
  assert.deepEqual(JSON.parse(joinCall.args[0]), { code: "abc234" });
  const modal = env.document.querySelector("#modsync-overlay");
  assert.equal(modal.classList.contains("hidden"), true, "proceed response must close modal");
});

test("modsync: empty manifest and unsupported host skip gate entirely", async () => {
  for (const roomMods of [
    { supported: true, mods: [], unknownMods: [] },
    { supported: false, mods: [], unknownMods: [] }
  ]) {
    const { VL, calls } = await boot({
      handlers: { GetRoomMods: async () => roomMods }
    });
    await VL.api("JoinRoom", JSON.stringify({ code: "ABC234" }));
    assert.equal(called(calls, "ModSyncGate").length, 0);
    assert.equal(called(calls, "ModSyncClearGate").length, 0);
    assert.equal(called(calls, "JoinRoom").length, 1);
  }
});

test("modsync: JoinRoom honors joinRequiredModsCheck=false", async () => {
  const { VL, calls } = await boot({ settings: { joinRequiredModsCheck: false } });
  await VL.api("JoinRoom", JSON.stringify({ code: "ABC234" }));
  assert.equal(called(calls, "GetRoomMods").length, 0);
  assert.equal(called(calls, "ModSyncGate").length, 0);
  assert.equal(called(calls, "JoinRoom").length, 1);
});

test("modsync: GetRoomMods failure still opens gate and allows fallback proceed", async () => {
  const { env, VL, calls } = await boot({
    handlers: {
      GetRoomMods: async () => { throw new Error("network down"); },
      ModSyncGate: async () => { throw Object.assign(new Error("gate failed"), { code: "BOOM" }); }
    }
  });
  const pending = VL.api("JoinRoom", JSON.stringify({ code: "ABC234" }));
  await flush(5);
  env.document.querySelector("#ms-skip").click();
  await flush(5);
  await pending;
  assert.equal(called(calls, "ModSyncGate").length, 0);
  assert.equal(called(calls, "JoinRoom").length, 1);
  const modal = env.document.querySelector("#modsync-overlay");
  assert.equal(modal.classList.contains("hidden"), true);
});

test("modsync: gate error closes checking modal and proceeds with pending warning", async () => {
  const { env, VL, calls, handlers } = await boot({
    handlers: {
      ModSyncGate: async () => { throw Object.assign(new Error("boom"), { code: "INTERNAL" }); }
    }
  });
  const pending = VL.api("JoinRoom", JSON.stringify({ code: "ABC234" }));
  await flush(5);
  env.document.querySelector("#ms-required").click();
  await flush(5);
  await pending;
  assert.equal(called(calls, "JoinRoom").length, 1);
  const modal = env.document.querySelector("#modsync-overlay");
  assert.equal(modal.classList.contains("hidden"), true, "error path must not leave modal open");
});

test("modsync: proceed response clears pending joinFlow and closes modal", async () => {
  const { env, VL, calls } = await boot({
    handlers: { ModSyncGate: async () => ({ action: "proceed", outcome: "bypassed" }) }
  });
  const pending = VL.api("JoinRoom", JSON.stringify({ code: "ABC234" }));
  await flush(5);
  env.document.querySelector("#ms-required").click();
  await flush(5);
  await pending;
  assert.equal(called(calls, "JoinRoom").length, 1);
  assert.equal(env.document.querySelector("#modsync-overlay").classList.contains("hidden"), true);
});

test("modsync: skip during checking bypasses and resolves only once", async () => {
  const { env, VL, calls } = await boot({
    handlers: {
      ModSyncGate: () => new Promise((resolve) => setTimeout(() => resolve({ action: "proceed" }), 20))
    }
  });
  const pending = VL.api("JoinRoom", JSON.stringify({ code: "ABC234" }));
  await flush(5);
  env.document.querySelector("#ms-required").click();
  await flush(5);
  env.document.querySelector("#ms-skip2").click();
  await pending;
  await flush(30);
  assert.equal(called(calls, "ModSyncBypass").length, 1);
  assert.equal(called(calls, "JoinRoom").length, 1);
});

test("modsync: pending gate note flushes into netlog when entering room", async () => {
  const { env, VL, calls } = await boot({
    handlers: {
      ModSyncGate: async () => ({
        action: "proceed",
        pendingNote: { key: "voxlink.modsync.gate_failed_warn" },
        noteLevel: 2
      })
    }
  });
  const pending = VL.api("JoinRoom", JSON.stringify({ code: "ABC234" }));
  await flush(5);
  env.document.querySelector("#ms-required").click();
  await flush(5);
  await pending;
  VL.enterRoomPage({ code: "ABC234", isHost: false }, { silent: true });
  const body = env.document.querySelector("#netlog-body");
  assert.equal(body.children.length, 1);
  assert.match(body.children[0].innerHTML, /modsync|模组|加入|检查|VoxLink/i);
  assert.ok(calls.some((c) => c.name === "JoinRoom"));
});

test("modsync: modsyncLine renders string and {key,args} envelopes", async () => {
  const { VL } = await boot();
  assert.equal(VL.modsyncLine("raw"), "raw");
  assert.equal(VL.modsyncLine(null), "");
  const text = VL.modsyncLine({ key: "voxlink.modsync.subtitle", args: ["ABC234"] });
  assert.match(text, /ABC234/);
});

test("modsync: state and open setup persist a new instance through settings merge", async () => {
  const saved = [];
  const { env, VL, calls, handlers } = await boot({
    settings: {
      configured: false,
      activeInstance: "",
      instances: [],
      joinRequiredModsCheck: true,
      hostModSyncPublish: true
    },
    handlers: {
      SaveModSyncSettings: async (payload) => {
        saved.push(JSON.parse(String(payload)));
        return JSON.parse(String(payload));
      }
    }
  });
  await flush(5);
  assert.equal(VL.modsyncState().configured, false);

  const setup = VL.openModSyncSetup("abc234");
  await flush(5);
  const dir = env.document.querySelector("#ms-new-dir");
  dir.value = "D:/mc/mods";
  env.document.querySelector("#ms-required").click();
  await setup;
  await flush(5);
  assert.equal(saved.length, 1);
  assert.equal(saved[0].activeInstance, "MC 实例");
  assert.equal(saved[0].instances[0].modsDir, "D:/mc/mods");
  assert.equal(saved[0].joinRequiredModsCheck, true);
  assert.equal(saved[0].hostModSyncPublish, true);
  assert.ok(calls.some((c) => c.name === "GetModSyncSettings"));
  assert.equal(VL.modsyncState().configured, false, "fake backend view does not flip configured");
});
