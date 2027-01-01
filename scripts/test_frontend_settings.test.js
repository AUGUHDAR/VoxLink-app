"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadCore, loadModule, flush, deferred, FakeEvent
} = require("./frontend-test-harness");

function clone(v) { return JSON.parse(JSON.stringify(v)); }

async function boot(opts = {}) {
  const env = createWindowEnv();
  env.document.autoCreateSkip.add("set-log-card");
  const VL = loadCore(env);
  VL.lang.setting = "zh_cn";
  const doc = env.document;
  for (const id of ["set-theme", "set-language", "set-ms-join", "set-relay", "set-auto-update",
    "set-save", "set-update-status", "set-save", "set-msi-name", "set-msi-dir", "set-msi-gv"]) {
    if (!doc.byId.has(id)) {
      const el = doc.createElement("div");
      el.id = id;
      doc.body.appendChild(el);
      doc.byId.set(id, el);
    }
  }
  const modal = doc.createElement("div");
  modal.id = "msi-modal";
  modal.className = "hidden";
  doc.body.appendChild(modal);
  doc.byId.set("msi-modal", modal);

  const settings = Object.assign({
    version: "1.0.5",
    theme: "light",
    relayEnabled: true,
    autoUpdate: true,
    language: "zh_cn",
    languages: ["zh_cn", "en_us"]
  }, opts.settings);
  let ms = clone(opts.modsync || {
    joinRequiredModsCheck: true,
    hostModSyncPublish: false,
    instances: [],
    activeInstance: ""
  });
  const logInfo = Object.assign({ dir: "C:/logs", files: ["a.log", "b.log"], sizeBytes: 2048 }, opts.logInfo);
  const calls = [];
  const toasts = [];
  const errors = [];
  VL.toast = (msg, kind) => toasts.push({ msg, kind });
  VL.errText = (e) => {
    if (e && typeof e === "object") return e.message || "服务端拒绝";
    return String(e);
  };
  const handlers = Object.assign({
    GetSettings: async () => clone(settings),
    SaveSettings: async (p) => { const d = JSON.parse(String(p)); Object.assign(settings, d); return d; },
    GetModSyncSettings: async () => clone(ms),
    SaveModSyncSettings: async (p) => { ms = JSON.parse(String(p)); calls.push({ name: "saved-ms", payload: clone(ms) }); return clone(ms); },
    LogInfo: async () => clone(logInfo),
    ClearLogs: async () => ({ removed: 2, freedBytes: 4096 }),
    SelectDirectory: async () => ({ path: "D:/newlogs" }),
    SetLogDir: async () => ({}),
    OpenLogDir: async () => ({}),
    InferInstanceFromDir: async () => ({ loader: "fabric", gameVersion: "1.20.1" }),
    CheckUpdate: async () => ({ available: false })
  }, opts.handlers || {});
  VL.api = async function (name, ...args) {
    calls.push({ name, args });
    const h = handlers[name];
    if (!h) throw new Error("unexpected api " + name);
    return h(...args);
  };
  const hydrated = [];
  const origHydrate = VL.hydrateIcons;
  VL.hydrateIcons = function (root) {
    hydrated.push(root);
    if (typeof origHydrate === "function") origHydrate(root);
  };
  loadModule(env, "settings.js");
  VL.initSettings();
  await flush(15);
  const q = (s) => VL.$(s);
  return { env, VL, calls, toasts, errors, doc, modal, q, settings, hydrated, getMs: () => ms, setMs: (v) => { ms = clone(v); } };
}

function shown(el) { return !!el && !el.classList.contains("hidden"); }

function makeCard(env, list, idx, active) {
  const card = env.document.createElement("div");
  card.className = "msi-card";
  card.setAttribute("data-idx", String(idx));
  const edit = env.document.createElement("button");
  edit.setAttribute("data-act", "edit");
  const del = env.document.createElement("button");
  del.setAttribute("data-act", "del");
  const radio = env.document.createElement("input");
  radio.setAttribute("name", "msi-active");
  radio.value = String(idx);
  radio.checked = !!active;
  card.appendChild(edit);
  card.appendChild(del);
  card.appendChild(radio);
  list.appendChild(card);
  return { card, edit, del, radio };
}

test("settings boot loads settings, modsync view and log info", async () => {
  const b = await boot({
    modsync: {
      joinRequiredModsCheck: false,
      hostModSyncPublish: false,
      activeInstance: "A",
      instances: [
        { name: "A", modsDir: "/mods/A", loader: "forge", gameVersion: "1.20.1" },
        { name: "B", modsDir: "/mods/B", loader: "fabric", gameVersion: "" }
      ]
    }
  });
  assert.equal(b.q("#settings-version").textContent, "v1.0.5");
  assert.equal(b.q("#set-theme").value, "light");
  assert.equal(b.env.document.documentElement.getAttribute("data-theme"), "light");
  assert.equal(b.q("#set-relay").checked, true);
  assert.equal(b.q("#set-auto-update").checked, true);
  assert.equal(b.q("#set-ms-join").checked, false);
  assert.equal(b.q("#set-language").value, "zh_cn");
  assert.equal(b.q("#set-msi-count").textContent, "2 个实例");
  assert.equal(shown(b.q("#set-msi-empty")), false);
  assert.match(b.q("#set-msi-list").innerHTML, /data-orig="A"/);
  assert.match(b.q("#set-msi-list").innerHTML, /msi-card-active/);
  assert.match(b.q("#set-msi-list").innerHTML, /1\.20\.1/);
  assert.ok(b.q("#set-log-card"), "log card built");
  assert.equal(b.q("#set-log-path").textContent, "C:/logs");
  assert.match(b.q("#set-log-size").textContent, /2 个文件/);
  assert.match(b.q("#set-log-size").textContent, /2\.0 KB/);
  assert.equal(typeof b.VL.refreshSettings, "function");
});

test("settings empty state and fallback version", async () => {
  const b = await boot({ settings: { version: "" } });
  assert.equal(b.q("#settings-version").textContent, "v1.0.2");
  assert.equal(b.q("#set-msi-count").textContent, "还没有实例");
  assert.equal(shown(b.q("#set-msi-empty")), true);
});

test("theme, relay and save persist with rollback on failure", async () => {
  let failRelay = false;
  const saves = [];
  const b = await boot({
    handlers: {
      SaveSettings: async (p) => {
        const d = JSON.parse(String(p));
        saves.push(d);
        if (failRelay && "relayEnabled" in d) throw { message: "boom" };
        Object.assign(b.settings, d);
        return d;
      }
    }
  });
  b.q("#set-theme").value = "dark";
  b.q("#set-theme").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await flush();
  assert.equal(saves[0].theme, "dark");
  assert.equal(b.env.document.documentElement.getAttribute("data-theme"), "dark");
  assert.equal(b.VL.themes.current, "dark");

  b.q("#set-relay").checked = false;
  failRelay = true;
  b.q("#set-relay").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await flush();
  assert.equal(b.q("#set-relay").checked, true, "failed relay toggle reverts");
  assert.ok(shown(b.q("#settings-error")));
  assert.equal(b.q("#settings-error").textContent, "boom");

  failRelay = false;
  b.q("#set-theme").value = "light";
  b.q("#set-theme").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await flush();
  b.q("#set-relay").checked = false;
  b.q("#set-auto-update").checked = false;
  b.q("#set-save").click();
  await flush();
  const last = saves[saves.length - 1];
  assert.deepEqual(last, { theme: "light", relayEnabled: false, autoUpdate: false });
  assert.equal(b.toasts.at(-1).kind, "success");
});

test("save failure shows error and re-enables button", async () => {
  const b = await boot({ handlers: { SaveSettings: async () => { throw { message: "拒绝写入" }; } } });
  b.q("#set-save").click();
  await flush();
  assert.equal(b.q("#set-save").disabled, false);
  assert.ok(shown(b.q("#settings-error")));
  assert.equal(b.q("#settings-error").textContent, "拒绝写入");
});

test("language change calls setLanguage and refreshes select", async () => {
  const picked = [];
  const b = await boot();
  b.VL.setLanguage = async (code) => { picked.push(code); b.VL.lang.setting = code; };
  b.q("#set-language").value = "en_us";
  b.q("#set-language").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await flush();
  assert.deepEqual(picked, ["en_us"]);
  assert.equal(b.q("#set-language").value, "en_us");
});

test("modsync join toggle writes fresh view payload and reverts on failure", async () => {
  let fail = false;
  const payloads = [];
  const b = await boot({
    modsync: {
      joinRequiredModsCheck: true,
      hostModSyncPublish: true,
      activeInstance: "A",
      instances: [{ name: "A", modsDir: "/a", loader: "fabric", gameVersion: "1.21" }]
    },
    handlers: {
      SaveModSyncSettings: async (p) => {
        const d = JSON.parse(String(p));
        payloads.push(d);
        if (fail) throw { message: "写失败" };
        b.setMs(d);
        return d;
      }
    }
  });
  b.q("#set-ms-join").checked = false;
  b.q("#set-ms-join").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await flush(10);
  assert.equal(payloads.length, 1);
  assert.equal(payloads[0].joinRequiredModsCheck, false);
  assert.equal(payloads[0].hostModSyncPublish, true, "preserves other flags");
  assert.equal(payloads[0].instances.length, 1, "preserves instances");
  assert.equal(payloads[0].activeInstance, "A");

  fail = true;
  b.q("#set-ms-join").checked = true;
  b.q("#set-ms-join").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await flush(10);
  assert.equal(b.q("#set-ms-join").checked, false, "reverts to previous value");
  assert.ok(shown(b.q("#settings-error")));
  assert.match(b.q("#settings-error").textContent, /写失败/);
});

test("new instance validates, saves once despite double click, and sets active", async () => {
  let gate = null;
  let saveCount = 0;
  const b = await boot({
    modsync: { joinRequiredModsCheck: true, instances: [{ name: "A", modsDir: "/a", loader: "fabric", gameVersion: "1.21" }], activeInstance: "A" },
    handlers: {
      SaveModSyncSettings: async (p) => {
        saveCount++;
        if (gate) await gate.promise;
        b.setMs(JSON.parse(String(p)));
        return clone(b.getMs());
      }
    }
  });
  b.q("#set-msi-new").click();
  assert.equal(shown(b.modal), true);
  assert.equal(b.q("#set-msi-form-title").textContent, "添加实例");
  assert.equal(b.q("#set-msi-save-new").textContent, "新建实例");
  assert.equal(b.q("#set-msi-make-active").checked, false, "not forced active when other instances exist");

  b.q("#set-msi-name").value = "  ";
  b.q("#set-msi-save-new").click();
  await flush(5);
  assert.ok(shown(b.q("#set-msi-error")));
  assert.match(b.q("#set-msi-error").textContent, /名字/);

  b.q("#set-msi-dir").value = "/mods/A";
  b.q("#set-msi-name").value = "A";
  b.q("#set-msi-save-new").click();
  await flush(5);
  assert.match(b.q("#set-msi-error").textContent, /已经有/);
  assert.equal(saveCount, 0);

  b.q("#set-msi-name").value = "B";
  b.q("#set-msi-dir").value = "/mods/B";
  b.q("#set-msi-loader").value = "neoforge";
  b.q("#set-msi-gv").value = "1.21.1";
  b.q("#set-msi-make-active").checked = true;
  gate = deferred();
  b.q("#set-msi-save-new").click();
  b.q("#set-msi-save-new").click();
  gate.resolve();
  gate = null;
  await flush(15);
  assert.equal(saveCount, 1, "busy guard blocks duplicate save");
  const saved = b.getMs();
  assert.equal(saved.instances.length, 2);
  assert.deepEqual(saved.instances[1], { name: "B", modsDir: "/mods/B", loader: "neoforge", gameVersion: "1.21.1" });
  assert.equal(saved.activeInstance, "B");
  assert.equal(shown(b.modal), false);
  assert.equal(b.toasts.at(-1).kind, "success");
});

test("new first instance defaults active and cancel closes modal", async () => {
  const b = await boot();
  b.q("#set-msi-new").click();
  assert.equal(b.q("#set-msi-make-active").checked, true);
  b.q("#set-msi-cancel-new").click();
  assert.equal(shown(b.modal), false);
  b.q("#set-msi-new").click();
  b.q("#set-msi-name").value = "Solo";
  b.q("#set-msi-dir").value = "/solo";
  b.q("#set-msi-save-new").click();
  await flush(10);
  assert.equal(b.getMs().instances.length, 1);
  assert.equal(b.getMs().activeInstance, "Solo");
  // cancel after error clears error on reopen
  assert.equal(b.q("#set-msi-name").value, "");
});

test("edit active instance renames activeInstance and supports remove confirm", async () => {
  const b = await boot({
    modsync: {
      instances: [
        { name: "A", modsDir: "/a", loader: "fabric", gameVersion: "1.21" },
        { name: "B", modsDir: "/b", loader: "forge", gameVersion: "1.20" }
      ],
      activeInstance: "A"
    }
  });
  const c = makeCard(b.env, b.q("#set-msi-list"), 0, true);
  c.edit.click();
  await flush(5);
  assert.equal(shown(b.modal), true);
  assert.equal(b.q("#set-msi-name").value, "A");
  assert.equal(b.q("#set-msi-dir").value, "/a");
  assert.equal(b.q("#set-msi-make-active").checked, false);
  assert.equal(b.q("#set-msi-make-active").disabled, true, "already active cannot be re-selected");
  b.q("#set-msi-name").value = "A2";
  b.q("#set-msi-save-new").click();
  await flush(10);
  assert.equal(b.getMs().instances[0].name, "A2");
  assert.equal(b.getMs().activeInstance, "A2");
  assert.equal(b.getMs().instances[1].name, "B");

  // delete non-active B: active stays A2
  const list = b.q("#set-msi-list");
  const c2 = makeCard(b.env, list, 1, false);
  c2.del.click();
  assert.match(c2.del.textContent, /再点一次/);
  c2.del.click();
  await flush(10);
  assert.deepEqual(b.getMs().instances.map((i) => i.name), ["A2"]);
  assert.equal(b.getMs().activeInstance, "A2");

  // delete last active: active becomes empty
  const list2 = b.q("#set-msi-list");
  const c3 = makeCard(b.env, list2, 0, true);
  c3.del.click();
  c3.del.click();
  await flush(10);
  assert.equal(b.getMs().instances.length, 0);
  assert.equal(b.getMs().activeInstance, "");
  assert.equal(b.q("#set-msi-count").textContent, "还没有实例");
  assert.equal(shown(b.q("#set-msi-empty")), true);
});

test("delete active with remaining instances activates first remaining", async () => {
  const b = await boot({
    modsync: {
      instances: [
        { name: "A", modsDir: "/a", loader: "fabric", gameVersion: "" },
        { name: "B", modsDir: "/b", loader: "fabric", gameVersion: "" }
      ],
      activeInstance: "A"
    }
  });
  const c = makeCard(b.env, b.q("#set-msi-list"), 0, true);
  c.del.click();
  c.del.click();
  await flush(10);
  assert.deepEqual(b.getMs().instances.map((i) => i.name), ["B"]);
  assert.equal(b.getMs().activeInstance, "B");
});

test("set active via radio writes activeInstance", async () => {
  const b = await boot({
    modsync: {
      instances: [
        { name: "A", modsDir: "/a", loader: "fabric", gameVersion: "" },
        { name: "B", modsDir: "/b", loader: "fabric", gameVersion: "" }
      ],
      activeInstance: "A"
    }
  });
  const c = makeCard(b.env, b.q("#set-msi-list"), 1, false);
  c.radio.checked = true;
  c.radio.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await flush(10);
  assert.equal(b.getMs().activeInstance, "B");
  assert.equal(b.toasts.at(-1).kind, "success");
});

test("inferFromDir discards stale responses and respects manual edits", async () => {
  const pending = {};
  const b = await boot({
    handlers: {
      InferInstanceFromDir: (p) => {
        const d = JSON.parse(String(p)).modsDir;
        return new Promise((resolve) => { pending[d] = resolve; });
      }
    }
  });
  b.q("#set-msi-new").click();
  b.q("#set-msi-dir").value = "A";
  b.q("#set-msi-dir").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  b.q("#set-msi-dir").value = "B";
  b.q("#set-msi-dir").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  pending.B({ modsDir: "B/mods", loader: "forge", gameVersion: "1.20.1" });
  await flush(10);
  assert.equal(b.q("#set-msi-dir").value, "B/mods");
  assert.equal(b.q("#set-msi-loader").value, "forge");
  assert.equal(b.q("#set-msi-gv").value, "1.20.1");
  assert.ok(shown(b.q("#set-msi-infer-tip")));
  assert.match(b.q("#set-msi-infer-tip").textContent, /forge/);

  pending.A({ modsDir: "A/mods", loader: "fabric", gameVersion: "1.19" });
  await flush(10);
  assert.equal(b.q("#set-msi-dir").value, "B/mods", "stale response ignored");
  assert.equal(b.q("#set-msi-loader").value, "forge");

  // manual edit wins over later inference
  b.q("#set-msi-loader").value = "fabric";
  b.q("#set-msi-loader").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  b.q("#set-msi-gv").value = "1.21";
  b.q("#set-msi-gv").dispatchEvent(new FakeEvent("input", { bubbles: true }));
  b.q("#set-msi-dir").value = "C";
  b.q("#set-msi-dir").dispatchEvent(new FakeEvent("change", { bubbles: true }));
  pending.C({ modsDir: "C/mods", loader: "neoforge", gameVersion: "1.21.4" });
  await flush(10);
  assert.equal(b.q("#set-msi-dir").value, "C/mods");
  assert.equal(b.q("#set-msi-loader").value, "fabric");
  assert.equal(b.q("#set-msi-gv").value, "1.21");
  assert.equal(shown(b.q("#set-msi-infer-tip")), false, "nothing applied hides tip");
});

test("closing editor discards in-flight infer", async () => {
  let resolveInfer;
  const b = await boot({
    handlers: { InferInstanceFromDir: () => new Promise((r) => { resolveInfer = r; }) }
  });
  b.q("#set-msi-new").click();
  b.q("#set-msi-dir").value = "X";
  b.q("#set-msi-dir").dispatchEvent(new FakeEvent("blur"));
  b.q("#set-msi-cancel-new").click();
  resolveInfer({ modsDir: "X/mods", loader: "forge", gameVersion: "1.20" });
  await flush(10);
  assert.equal(b.q("#set-msi-dir").value, "", "close resets form");
  assert.equal(b.q("#set-msi-loader").value, "fabric", "stale infer did not apply forge");
  assert.equal(shown(b.q("#set-msi-infer-tip")), false);
});

test("log card operations: open, clear confirm, move, default", async () => {
  const apiCalls = [];
  const b = await boot({
    handlers: {
      OpenLogDir: async () => { apiCalls.push("open"); },
      ClearLogs: async () => { apiCalls.push("clear"); return { removed: 3, freedBytes: 1536 }; },
      SelectDirectory: async () => { apiCalls.push("select"); return { path: "D:/newlogs" }; },
      SetLogDir: async (p) => { apiCalls.push("set:" + p); return {}; }
    }
  });
  b.q("#set-log-open").click();
  await flush(5);
  assert.ok(apiCalls.includes("open"));

  const clear = b.q("#set-log-clear");
  clear.click();
  await flush(5);
  assert.equal(apiCalls.filter((x) => x === "clear").length, 0, "first click only arms");
  assert.match(clear.textContent, /再点一次/);
  clear.click();
  await flush(10);
  assert.equal(apiCalls.filter((x) => x === "clear").length, 1);
  assert.match(b.toasts.at(-1).msg, /已清理 3 个文件/);
  assert.match(b.toasts.at(-1).msg, /1\.5 KB/);

  b.q("#set-log-move").click();
  await flush(10);
  assert.ok(apiCalls.includes("set:D:/newlogs"));
  assert.equal(b.toasts.at(-1).kind, "success");
  assert.match(b.toasts.at(-1).msg, /重启/);

  b.q("#set-log-default").click();
  await flush(10);
  assert.ok(apiCalls.includes("set:"));
  assert.match(b.toasts.at(-1).msg, /恢复默认/);
});

test("log card errors toast and cancel selection does not write", async () => {
  const calls = [];
  const b = await boot({
    handlers: {
      OpenLogDir: async () => { throw { message: "没有目录" }; },
      ClearLogs: async () => { throw { message: "删不掉" }; },
      SelectDirectory: async () => ({}),
      SetLogDir: async (p) => { calls.push(p); }
    }
  });
  b.q("#set-log-open").click();
  await flush(5);
  assert.equal(b.toasts.at(-1).kind, "error");
  assert.equal(b.toasts.at(-1).msg, "没有目录");
  b.q("#set-log-clear").click();
  b.q("#set-log-clear").click();
  await flush(5);
  assert.equal(b.toasts.at(-1).msg, "删不掉");
  b.q("#set-log-move").click();
  await flush(5);
  assert.equal(calls.length, 0);
});

test("checkUpdate manual reports failure, available and latest paths", async () => {
  let mode = "error";
  const b = await boot({
    handlers: {
      CheckUpdate: async () => {
        if (mode === "error") return { error: "timeout" };
        if (mode === "available") return { available: true, version: "2.0.0" };
        return { available: false };
      }
    }
  });
  let opened = 0;
  b.VL.update = { openModal: () => { opened++; } };
  mode = "error";
  b.q("#set-check-update").click();
  await flush(10);
  assert.match(b.q("#set-update-status").textContent, /timeout/);
  assert.equal(b.q("#set-check-update").disabled, false);

  mode = "available";
  b.q("#set-check-update").click();
  await flush(10);
  assert.equal(opened, 1);
  assert.match(b.q("#set-update-status").textContent, /2\.0\.0/);
  assert.equal(b.q("#set-check-update").disabled, false);

  mode = "latest";
  b.q("#set-check-update").click();
  await flush(10);
  assert.equal(b.toasts.at(-1).kind, "success");
  assert.equal(b.q("#set-check-update").disabled, false);
});

test("settings log card hydrates its header icon after dynamic insertion", async () => {
  const b = await boot();
  const card = b.q("#set-log-card");
  assert.ok(card);
  assert.ok(b.hydrated.includes(card), "buildLogCard must hydrate its data-ico span");
  assert.equal(b.q("#set-log-size").textContent, "2 个文件 · 2.0 KB");
});
