"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadModule, flush
} = require("./frontend-test-harness");

function boot(opts = {}) {
  const env = createWindowEnv();
  const invokes = [];
  const nativeListeners = Object.create(null);
  const unlistened = [];
  const errors = [];
  const winListeners = Object.create(null);
  let nextRaw = opts.invokeResult;
  env.context.console = { log() {}, warn() {}, error: (...a) => errors.push(a) };
  env.window.addEventListener = (type, fn) => {
    (winListeners[type] || (winListeners[type] = [])).push(fn);
  };
  env.window.getComputedStyle = (el) => ({
    getPropertyValue: (name) => (el && el.style && el.style.getPropertyValue
      ? el.style.getPropertyValue(name) : "")
  });
  env.window.__TAURI__ = {
    core: {
      invoke: async (cmd, args) => {
        invokes.push({ cmd, args });
        if (cmd === "bridge_call" && args.method) {
          const method = args.method;
          if (typeof nextRaw === "function") return nextRaw(method, args.args);
          if (nextRaw !== undefined) return nextRaw;
          return JSON.stringify({ ok: true, method });
        }
        return "";
      }
    },
    event: {
      listen: (event, cb) => {
        (nativeListeners[event] || (nativeListeners[event] = [])).push(cb);
        let un = null;
        const off = () => { unlistened.push({ event, cb }); };
        if (opts.asyncUnlisten) un = Promise.resolve(off);
        else un = off;
        return un;
      }
    }
  };
  loadModule(env, "tauri-shim.js");
  const emitNative = (event, payload) => {
    (nativeListeners[event] || []).forEach((cb) => cb({ payload }));
  };
  const emitWindow = (type, ev) => {
    (winListeners[type] || []).forEach((fn) => fn(ev));
  };
  const setInvokeResult = (v) => { nextRaw = v; };
  const bridgeCalls = (method) => invokes.filter((i) => i.cmd === "bridge_call" && i.args.method === method);
  return {
    env, invokes, nativeListeners, unlistened, errors, winListeners,
    emitNative, emitWindow, setInvokeResult, bridgeCalls,
    runtime: env.window.runtime,
    go: env.window.go
  };
}

async function readyBoot(opts) {
  const b = boot(opts);
  b.emitNative("voxlink:ready", null);
  await flush(70);
  return b;
}

test("shim: exposes wails-shaped App proxy over bridge_call", async () => {
  const b = await readyBoot();
  assert.ok(b.bridgeCalls("Ready").length >= 1, "Ready sent after voxlink:ready");
  const res = await b.go.main.App.GetThing("a", { b: 1 });
  assert.equal(res, JSON.stringify({ ok: true, method: "GetThing" }));
  const call = b.bridgeCalls("GetThing")[0];
  assert.equal(call.args.method, "GetThing");
  assert.deepEqual(JSON.parse(JSON.stringify(call.args.args)), ["a", { b: 1 }]);

  b.setInvokeResult((method) => "raw-string-" + method);
  assert.equal(await b.go.main.App.Raw(), "raw-string-Raw");
  b.setInvokeResult((method) => ({ ok: true, data: 1 }));
  assert.equal(await b.go.main.App.Obj(), JSON.stringify({ ok: true, data: 1 }));
  assert.equal(await b.go.main.App["then"], undefined, "then property is not a method");

  await b.runtime.WindowMinimize();
  await b.runtime.WindowToggleMaximize();
  await b.runtime.WindowClose();
  await b.runtime.Quit();
  assert.equal(b.bridgeCalls("MinimizeWindow").length, 1);
  assert.equal(b.bridgeCalls("ToggleMaximizeWindow").length, 1);
  assert.equal(b.bridgeCalls("CloseWindow").length, 1);
  assert.equal(b.bridgeCalls("QuitApp").length, 1);
  assert.equal(b.runtime.CanResolveFilePaths(), true);
});

test("shim: EventsOn/EventsEmit/EventsOff/EventsOnce dispatch and unsubscribe", async () => {
  const b = await readyBoot();
  const seen = [];
  const seen2 = [];
  const off1 = b.runtime.EventsOn("evt:a", (p) => seen.push(p));
  b.runtime.EventsOn("evt:a", (p) => seen2.push(p));
  b.runtime.EventsEmit("evt:a", { n: 1 });
  assert.deepEqual(seen, [{ n: 1 }]);
  assert.deepEqual(seen2, [{ n: 1 }]);

  // native listener path wraps payload
  b.emitNative("evt:a", { n: 2 });
  assert.deepEqual(seen, [{ n: 1 }, { n: 2 }]);

  off1();
  assert.ok(b.unlistened.some((u) => u.event === "evt:a"));
  b.emitNative("evt:a", { n: 3 });
  assert.deepEqual(seen, [{ n: 1 }, { n: 2 }], "unsubscribed callback stops");
  assert.deepEqual(seen2.at(-1), { n: 3 });

  const onceSeen = [];
  b.runtime.EventsOnce("evt:once", (p) => onceSeen.push(p));
  b.emitNative("evt:once", "first");
  b.emitNative("evt:once", "second");
  assert.deepEqual(onceSeen, ["first"]);

  const before = seen2.length;
  b.runtime.EventsOff("evt:a");
  b.emitNative("evt:a", { n: 4 });
  assert.equal(seen2.length, before);

  // throwing callback is isolated and does not block others
  const good = [];
  b.runtime.EventsOn("evt:err", () => { throw new Error("boom"); });
  b.runtime.EventsOn("evt:err", (p) => good.push(p));
  b.emitNative("evt:err", "ok");
  assert.deepEqual(good, ["ok"]);
  assert.ok(b.errors.length >= 1);
  // non-function callback ignored
  b.runtime.EventsOn("evt:none", null);
  b.runtime.EventsEmit("evt:none", 1);
});

test("shim: EventsOnce async unlisten resolves then unsubscribes", async () => {
  const b = await readyBoot({ asyncUnlisten: true });
  const seen = [];
  const off = b.runtime.EventsOn("evt:p", (p) => seen.push(p));
  off();
  await flush(5);
  assert.ok(b.unlistened.some((u) => u.event === "evt:p"));
  b.emitNative("evt:p", 1);
  assert.deepEqual(seen, []);
});

function dragoverAt(b, x, y, marker) {
  b.env.document.elementFromPoint = () => marker;
  let prevented = 0;
  b.emitWindow("dragover", { clientX: x, clientY: y, preventDefault: () => { prevented++; } });
  return prevented;
}

function makeTarget(b) {
  const doc = b.env.document;
  const box = doc.createElement("div");
  box.style.setProperty("--wails-drop-target", "drop");
  const inner = doc.createElement("span");
  box.appendChild(inner);
  return { box, inner };
}

test("shim: file drop respects target, resolves once, and skips non-target drops", async () => {
  const b = await readyBoot();
  const got = [];
  b.runtime.OnFileDrop((x, y, paths) => got.push({ x, y, paths }));
  const { box, inner } = makeTarget(b);

  // no target under cursor
  assert.equal(dragoverAt(b, 50, 50, null), 1);
  b.emitNative("voxlink:file-drop", { position: { x: 50, y: 50 }, paths: ["C:/nope"] });
  assert.equal(got.length, 0, "non-target drop ignored");
  assert.equal(b.bridgeCalls("ResolveFileDropTarget").length, 0);

  // nested element resolves parent marker
  assert.equal(dragoverAt(b, 10, 20, inner), 1);
  b.emitNative("voxlink:file-drop", JSON.stringify({ position: { x: 10, y: 20 }, paths: ["C:/mods/A"] }));
  const resolves = b.bridgeCalls("ResolveFileDropTarget");
  assert.equal(resolves.length, 1, "raw drop asks backend to resolve target");
  assert.equal(got.length, 0, "OnFileDrop waits for backend acceptance");
  const req = resolves[0].args.args[0];
  assert.equal(typeof req.requestId, "string");
  assert.equal(req.accepted, true);
  assert.deepEqual(JSON.parse(JSON.stringify(req.position)), { x: 10, y: 20 });
  assert.deepEqual(JSON.parse(JSON.stringify(req.paths)), ["C:/mods/A"]);

  // backend accepts
  b.emitNative("voxlink:file-drop-target", JSON.stringify({
    requestId: req.requestId, accepted: true, position: req.position, paths: req.paths
  }));
  assert.equal(got.length, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(got[0])), { x: 10, y: 20, paths: ["C:/mods/A"] });

  // duplicate accepted event for same requestId must not fire again
  b.emitNative("voxlink:file-drop-target", {
    requestId: req.requestId, accepted: true, position: req.position, paths: req.paths
  });
  assert.equal(got.length, 1);

  // unknown requestId accepted must not invoke with empty paths
  b.emitNative("voxlink:file-drop-target", { requestId: "drop-unknown", accepted: true });
  assert.equal(got.length, 1);

  // target consumed: next raw drop without dragover is ignored
  b.emitNative("voxlink:file-drop", { position: { x: 10, y: 20 }, paths: ["C:/again"] });
  assert.equal(b.bridgeCalls("ResolveFileDropTarget").length, 1);
});

test("shim: rejected drop, disabled handler, unsubscribe and EventsOff", async () => {
  const b = await readyBoot();
  const got = [];
  const off = b.runtime.OnFileDrop((x, y, paths) => got.push(paths));
  const disabled = [];
  b.runtime.OnFileDrop((x, y, paths) => disabled.push(paths), false);
  const { inner } = makeTarget(b);

  dragoverAt(b, 1, 2, inner);
  b.emitNative("voxlink:file-drop", { position: { x: 1, y: 2 }, paths: ["C:/reject"] });
  let req = b.bridgeCalls("ResolveFileDropTarget").at(-1).args.args[0];
  b.emitNative("voxlink:file-drop-target", { requestId: req.requestId, accepted: false });
  assert.equal(got.length, 0);

  dragoverAt(b, 3, 4, inner);
  b.emitNative("voxlink:file-drop", { position: { x: 3, y: 4 }, paths: ["C:/ok"] });
  req = b.bridgeCalls("ResolveFileDropTarget").at(-1).args.args[0];
  b.emitNative("voxlink:file-drop-target", { requestId: req.requestId, accepted: true });
  assert.deepEqual(JSON.parse(JSON.stringify(got)), [["C:/ok"]]);
  assert.equal(disabled.length, 0, "enable=false handler skipped");

  off();
  dragoverAt(b, 5, 6, inner);
  b.emitNative("voxlink:file-drop", { position: { x: 5, y: 6 }, paths: ["C:/after-off"] });
  req = b.bridgeCalls("ResolveFileDropTarget").at(-1).args.args[0];
  b.emitNative("voxlink:file-drop-target", { requestId: req.requestId, accepted: true });
  assert.equal(got.length, 1);

  const got2 = [];
  b.runtime.OnFileDrop((x, y, paths) => got2.push(paths));
  b.runtime.EventsOff("voxlink:file-drop");
  dragoverAt(b, 7, 8, inner);
  b.emitNative("voxlink:file-drop", { position: { x: 7, y: 8 }, paths: ["C:/clear"] });
  req = b.bridgeCalls("ResolveFileDropTarget").at(-1).args.args[0];
  b.emitNative("voxlink:file-drop-target", { requestId: req.requestId, accepted: true });
  assert.equal(got2.length, 0, "EventsOff clears drop handlers");
});

test("shim: window-close event forwards to local listeners", async () => {
  const b = await readyBoot();
  const seen = [];
  b.runtime.EventsOn("window-close", (p) => seen.push(p));
  b.emitNative("voxlink:window-close", { window: "main" });
  assert.deepEqual(seen, [{ window: "main" }]);
});

test("shim: malformed drop payload is caught, not thrown", async () => {
  const b = await readyBoot();
  const got = [];
  b.runtime.OnFileDrop((x, y, paths) => got.push(paths));
  const { inner } = makeTarget(b);
  dragoverAt(b, 1, 1, inner);
  b.emitNative("voxlink:file-drop", "{bad json");
  b.emitNative("voxlink:file-drop-target", "{bad json");
  assert.equal(got.length, 0);
  assert.ok(b.errors.length >= 1);
});