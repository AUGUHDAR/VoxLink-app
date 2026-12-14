const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");

function element() {
  const classes = new Set();
  return {
    textContent: "",
    style: {},
    disabled: false,
    classList: {
      add(...xs) { xs.forEach(x => classes.add(x)); },
      remove(...xs) { xs.forEach(x => classes.delete(x)); },
      contains(x) { return classes.has(x); }
    },
    addEventListener(type, fn) { this[type] = fn; },
    click() { return this.clickHandler(); }
  };
}

const elements = new Map();
const calls = [];
const listeners = new Map();
const VL = {
  $(selector) {
    if (!elements.has(selector)) elements.set(selector, element());
    return elements.get(selector);
  },
  t(key, fallback, ...args) {
    let i = 0;
    return String(fallback).replace(/%s/g, () => String(args[i++] ?? ""));
  },
  async api(name) {
    calls.push(name);
    return name === "ApplyUpdate" ? { ok: true } : { started: true };
  },
  on(name, fn) { listeners.set(name, fn); },
  toast() {}
};
const window = { VL };
const document = { addEventListener() {} };
const file = path.join(__dirname, "..", "frontend", "dist", "assets", "js", "update.js");
vm.runInNewContext(fs.readFileSync(file, "utf8"), { window, document, console });

VL.update.bind();
VL.update.bindEvents();
VL.update.openModal({ current: "1.0.2", version: "1.0.3", notes: "test" });

(async () => {
  const click = VL.$("#upd-now");
  await click.click();
  assert.deepStrictEqual(calls, ["StartUpdateDownload"]);

  listeners.get("update:ready")({ data: { version: "1.0.3" } });
  assert.strictEqual(click.disabled, false);
  assert.strictEqual(click.textContent, "安装并重启");

  await click.click();
  assert.deepStrictEqual(calls, ["StartUpdateDownload", "ApplyUpdate"]);
  console.log("update confirmation regression: PASS");
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
