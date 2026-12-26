"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadCore, loadModule, flush
} = require("./frontend-test-harness");

async function boot() {
  const env = createWindowEnv();
  const VL = loadCore(env);
  VL.lang.setting = "zh_cn";
  const calls = [];
  const toasts = [];
  const langHooks = [];
  VL.toast = (msg, kind) => toasts.push({ msg, kind });
  VL.onLangChange = (fn) => langHooks.push(fn);
  let handler = async () => ({});
  VL.api = async (name, ...args) => {
    calls.push({ name, args });
    return handler(name, ...args);
  };
  loadModule(env, "links.js");
  VL.initLinks();
  return {
    env, VL, calls, toasts, langHooks,
    setApi: (fn) => { handler = fn; },
    q: (s) => VL.$(s)
  };
}

test("links: renders all 10 cards with escaped urls", async () => {
  const b = await boot();
  const html = b.q("#links-grid").innerHTML;
  const buttons = html.match(/data-open="/g) || [];
  assert.equal(buttons.length, 10);
  assert.match(html, /MC百科/);
  assert.match(html, /GitHub（模组）/);
  assert.match(html, /GitHub（应用端）/);
  assert.match(html, /Gitee（应用端）/);
  assert.match(html, /mcmod\.cn\/class\/28295\.html/);
  assert.match(html, /github\.com\/AUGUHDAR\/VoxLink-app/);
  assert.match(html, /qm\.qq\.com/);
});

test("links: click opens in browser and errors toast except NO_BACKEND", async () => {
  const b = await boot();
  const grid = b.q("#links-grid");
  const btn = b.env.document.createElement("button");
  btn.setAttribute("data-url", "https://example.com/a?x=1&y=2");
  grid.appendChild(btn);
  btn.click();
  await flush(5);
  assert.equal(b.calls.length, 1);
  assert.equal(b.calls[0].name, "OpenInBrowser");
  assert.deepEqual(b.calls[0].args, ["https://example.com/a?x=1&y=2"]);

  b.setApi(async () => { throw { message: "打不开" }; });
  btn.click();
  await flush(5);
  assert.equal(b.toasts.at(-1).kind, "error");
  assert.equal(b.toasts.at(-1).msg, "打不开");

  const before = b.toasts.length;
  b.setApi(async () => { const e = new Error("no"); e.code = "NO_BACKEND"; throw e; });
  btn.click();
  await flush(5);
  assert.equal(b.toasts.length, before);
});

test("links: language change rerenders with active translations", async () => {
  const b = await boot();
  b.VL.lang.strings["voxlink.app.links.open"] = "OPEN";
  b.VL.lang.strings["voxlink.links.site"] = "Site!";
  b.langHooks.forEach((fn) => fn());
  assert.match(b.q("#links-grid").innerHTML, /OPEN/);
  assert.match(b.q("#links-grid").innerHTML, /Site!/);
});

test("links: missing grid is a no-op", async () => {
  const env = createWindowEnv();
  const VL = loadCore(env);
  env.document.autoCreateSkip.add("links-grid");
  loadModule(env, "links.js");
  VL.initLinks();
  assert.equal(env.document.getElementById("links-grid"), null);
});