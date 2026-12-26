"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const DESKTOP = path.resolve(__dirname, "..", "app", "rust", "desktop");
const MOBILE_JS = path.join(DESKTOP, "frontend-mobile", "dist", "assets", "js");
const SHIM_PATH = path.join(MOBILE_JS, "mobile-shim.js");

function loadShim(options = {}) {
  const els = {};
  function makeEl(id) {
    if (!els[id]) {
      els[id] = {
        id,
        textContent: "",
        disabled: false,
        style: {},
        classList: {
          hidden: id === "upd-progress",
          add() {},
          remove() { this.hidden = false; },
          contains() { return this.hidden; }
        },
        querySelector() { return null; }
      };
    }
    return els[id];
  }
  ["upd-modal", "upd-now", "upd-later", "upd-progress", "upd-progress-text", "upd-progress-fill"]
    .forEach(makeEl);
  els["upd-modal"].classList.hidden = false;
  const win = {
    addEventListener() {},
    VoxLinkNative: {
      overlayAvailable() { return false; },
      overlayRunning() { return false; },
      installUpdate(apkPath) { options.installed.push(apkPath); }
    }
  };
  const document = {
    cookie: "",
    hidden: false,
    getElementById(id) { return els[id] || null; },
    querySelector() { return null; },
    querySelectorAll() { return []; },
    addEventListener() {},
    createElement() {
      return {
        style: {},
        classList: { add() {}, remove() {}, contains() { return false; } },
        appendChild() {},
        removeChild() {}
      };
    },
    body: { appendChild() {}, removeChild() {} },
    head: { appendChild() {} }
  };
  const sandbox = {
    console, setTimeout, clearTimeout, setInterval, clearInterval,
    URLSearchParams, Promise, JSON, Object, Array, String, RegExp, Date, Math, Error,
    encodeURIComponent, decodeURIComponent, parseInt, isNaN,
    location: { search: "?token=t", pathname: "/", host: "localhost", protocol: "http:", hash: "" },
    history: { replaceState() {} },
    sessionStorage: { getItem() { return ""; }, setItem() {} },
    document,
    fetch: async () => ({
      ok: true,
      status: 200,
      text: async () => JSON.stringify({
        ok: true,
        data: { android: true, apkPath: "/files/update/app.apk" }
      })
    }),
    WebSocket: function () { this.readyState = 0; },
    navigator: { userAgent: "Android" }
  };
  for (const key of Object.getOwnPropertyNames(win)) sandbox[key] = win[key];
  win.window = win;
  win.document = document;
  win.location = sandbox.location;
  win.history = sandbox.history;
  win.sessionStorage = sandbox.sessionStorage;
  win.fetch = sandbox.fetch;
  win.WebSocket = sandbox.WebSocket;
  win.navigator = sandbox.navigator;
  win.setTimeout = setTimeout;
  win.setInterval = setInterval;
  win.clearInterval = clearInterval;
  win.addEventListener = () => {};
  win.open = () => {};
  win.go = undefined;
  sandbox.window = win;
  vm.createContext(sandbox);
  vm.runInContext(fs.readFileSync(SHIM_PATH, "utf8"), sandbox, { filename: "mobile-shim.js" });
  return { sandbox, els };
}

test("mobile shim exposes every literal App method used by shared frontend", () => {
  const shim = fs.readFileSync(SHIM_PATH, "utf8");
  const methodsBlock = shim.match(/var APP_METHODS = \[(.*?)\];/s);
  assert.ok(methodsBlock);
  const appMethods = new Set([...methodsBlock[1].matchAll(/"([^"]+)"/g)].map((m) => m[1]));
  // 弹窗/文件选择类方法在 shim 里以 App.X = ... 单独覆盖
  const custom = new Set([...shim.matchAll(/App\.([A-Z][A-Za-z0-9_]+)\s*=/g)].map((m) => m[1]));
  const missing = [];
  for (const file of fs.readdirSync(MOBILE_JS)) {
    if (!file.endsWith(".js") || file === "mobile-shim.js") continue;
    const source = fs.readFileSync(path.join(MOBILE_JS, file), "utf8");
    for (const match of source.matchAll(/VL\.api\(\s*["']([^"']+)["']/g)) {
      const name = match[1];
      if (name === "X") continue; // 错误映射表里的占位示例
      if (!appMethods.has(name) && !custom.has(name)) missing.push(`${file}:${name}`);
    }
  }
  assert.deepEqual(missing, []);
  for (const name of ["LogInfo", "ClearLogs", "OpenLogDir", "SetLogDir", "DetectGamePort"]) {
    assert.ok(appMethods.has(name), `${name} missing from mobile APP_METHODS`);
  }
});

test("mobile ApplyUpdate hands staged APK to native installer", async () => {
  const installed = [];
  const { sandbox } = loadShim({ installed });
  const raw = await sandbox.window.go.main.App.ApplyUpdate();
  const envelope = JSON.parse(raw);
  assert.equal(envelope.ok, true);
  assert.equal(envelope.data.android, true);
  assert.deepEqual(installed, ["/files/update/app.apk"]);
});

test("mobile update:ready updates controls and auto-opens installer once", async () => {
  const installed = [];
  const { sandbox, els } = loadShim({ installed });
  sandbox.window.runtime.EventsEmit("update:ready", { version: "1.0.5" });
  await new Promise((resolve) => setTimeout(resolve, 260));
  assert.equal(els["upd-now"].textContent, "安装 APK");
  assert.equal(els["upd-later"].textContent, "稍后安装");
  assert.match(els["upd-progress-text"].textContent, /正在调起系统安装器/);
  assert.deepEqual(installed, ["/files/update/app.apk"]);
});

test("mobile shim rewrites log hint to drop desktop-only directory-change copy", async () => {
  const { sandbox } = loadShim({ installed: [] });
  const fakeVL = { lang: { strings: { "voxlink.app.ms.dir_ph": "old" } } };
  sandbox.window.VL = fakeVL;
  sandbox.VL = fakeVL;
  await new Promise((resolve) => setTimeout(resolve, 220));
  assert.equal(
    fakeVL.lang.strings["voxlink.app.settings.log_hint"],
    "出问题时把这里的文件发出来就能定位。"
  );
});


test("lobby card footer keeps player count on one line and truncates region only", () => {
  const main = fs.readFileSync(path.join(DESKTOP, "frontend", "assets", "css", "main.css"), "utf8");
  const playersRule = main.match(/\.room-players-mini\s*\{([^}]*)\}/s);
  assert.ok(playersRule);
  assert.match(playersRule[1], /flex:\s*none/);
  assert.match(playersRule[1], /white-space:\s*nowrap/);
  const regionRule = main.match(/\.room-region\s*\{([^}]*)\}/s);
  assert.ok(regionRule);
  assert.match(regionRule[1], /flex:\s*1/);
  assert.match(regionRule[1], /min-width:\s*0/);
  const btnRule = main.match(/\.room-card-bottom \.btn\s*\{([^}]*)\}/s);
  assert.ok(btnRule);
  assert.match(btnRule[1], /flex:\s*none/);
});
