"use strict";

const fs = require("fs");
const path = require("path");
const vm = require("vm");

const JS_DIR = path.join(
  __dirname, "..", "app", "rust", "desktop", "frontend", "assets", "js"
);

class FakeClassList {
  constructor(el) {
    this.el = el;
    this.set = new Set();
  }
  add(...names) { names.forEach((n) => n && this.set.add(n)); this._sync(); }
  remove(...names) { names.forEach((n) => this.set.delete(n)); this._sync(); }
  toggle(name, force) {
    const on = force === undefined ? !this.set.has(name) : !!force;
    if (on) this.set.add(name); else this.set.delete(name);
    this._sync();
    return on;
  }
  contains(name) { return this.set.has(name); }
  _sync() { this.el._className = Array.from(this.set).join(" "); }
  _load(value) {
    this.set = new Set(String(value || "").split(/\s+/).filter(Boolean));
  }
}

class FakeEvent {
  constructor(type, init) {
    this.type = type;
    this.bubbles = !!(init && init.bubbles);
    this.defaultPrevented = false;
    this.propagationStopped = false;
    Object.assign(this, init || {});
    this.target = null;
  }
  preventDefault() { this.defaultPrevented = true; }
  stopPropagation() { this.propagationStopped = true; }
}

function parseAttributes(tag) {
  const attrs = {};
  const re = /([a-zA-Z_:][-a-zA-Z0-9_:.]*)\s*=\s*"([^"]*)"|([a-zA-Z_:][-a-zA-Z0-9_:.]*)\s*=\s*'([^']*)'/g;
  let m;
  while ((m = re.exec(tag))) {
    if (m[1]) attrs[m[1]] = m[2];
    else attrs[m[3]] = m[4];
  }
  return attrs;
}

function queryDescendants(root, selector) {
  const parts = String(selector || "").trim().split(/\s+/).filter(Boolean);
  if (!parts.length) return [];
  let roots = [root];
  let matched = [];
  for (const part of parts) {
    const next = [];
    const seen = new Set();
    for (const base of roots) {
      const walk = (node) => {
        for (const child of node.children) {
          if (child.matches && child.matches(part) && !seen.has(child)) {
            seen.add(child);
            next.push(child);
          }
          walk(child);
        }
      };
      walk(base);
    }
    matched = next;
    roots = next;
  }
  return matched;
}

class FakeElement {
  constructor(tagName, document) {
    this.tagName = String(tagName || "div").toUpperCase();
    this.nodeType = 1;
    this.ownerDocument = document;
    this.children = [];
    this.parentNode = null;
    this.parentElement = null;
    this.attributes = {};
    this.dataset = {};
    this.style = {
      setProperty: (key, value) => { this.style[key] = value; },
      getPropertyValue: (key) => this.style[key] || ""
    };
    this.classList = new FakeClassList(this);
    this._className = "";
    this._textContent = "";
    this._innerHTML = "";
    this.value = "";
    this.checked = false;
    this.disabled = false;
    this.hidden = false;
    this.title = "";
    this.placeholder = "";
    this.type = "";
    this.id = "";
    this.firstChild = null;
    this.lastChild = null;
    this.listeners = Object.create(null);
    this.onselect = null;
  }
  get className() { return this._className; }
  set className(v) { this._className = String(v || ""); this.classList._load(this._className); }
  get textContent() { return this._textContent; }
  set textContent(v) { this._textContent = String(v == null ? "" : v); }
  get innerHTML() { return this._innerHTML; }
  set innerHTML(v) {
    this._innerHTML = String(v == null ? "" : v);
    this.children = [];
    this.firstChild = null;
    this.lastChild = null;
    if (this.tagName === "SELECT") {
      const options = [];
      const re = /<option\b([^>]*)>([\s\S]*?)<\/option>/gi;
      let m;
      while ((m = re.exec(this._innerHTML))) {
        const attrs = parseAttributes(m[1]);
        const option = new FakeElement("option", this.ownerDocument);
        option.value = attrs.value === undefined ? m[2] : attrs.value;
        option.textContent = m[2];
        if ("selected" in attrs) option.selected = true;
        this.appendChild(option);
        options.push(option);
      }
      this._parsedOptions = null;
      const selected = options.find((o) => o.selected);
      if (selected) this.value = selected.value;
      else if (!options.some((o) => o.value === this.value)) this.value = options[0] ? options[0].value : "";
    } else {
      const re = /<(input|button|span|div|a|label|img|textarea)\b([^>]*)>/gi;
      let m;
      while ((m = re.exec(this._innerHTML))) {
        const child = new FakeElement(m[1], this.ownerDocument);
        const attrs = parseAttributes(m[2]);
        Object.keys(attrs).forEach((key) => child.setAttribute(key, attrs[key]));
        if (attrs.class) child.className = attrs.class;
        this.appendChild(child);
      }
    }
  }
  get options() {
    return this.children.filter((c) => c.tagName === "OPTION");
  }
  get nodeValue() { return this._textContent; }
  set nodeValue(v) { this._textContent = String(v == null ? "" : v); }
  get nextSibling() {
    if (!this.parentNode) return null;
    const arr = this.parentNode.children;
    return arr[arr.indexOf(this) + 1] || null;
  }
  get previousSibling() {
    if (!this.parentNode) return null;
    const arr = this.parentNode.children;
    const idx = arr.indexOf(this);
    return idx > 0 ? arr[idx - 1] : null;
  }
  appendChild(child) {
    child.parentNode = this;
    child.parentElement = this;
    this.children.push(child);
    this.firstChild = this.children[0];
    this.lastChild = this.children[this.children.length - 1];
    if (this.tagName === "SELECT" && this._parsedOptions) this._parsedOptions.push(child);
    return child;
  }
  insertBefore(child, ref) {
    child.parentNode = this;
    child.parentElement = this;
    const idx = ref ? this.children.indexOf(ref) : -1;
    if (idx >= 0) this.children.splice(idx, 0, child);
    else this.children.push(child);
    this.firstChild = this.children[0];
    this.lastChild = this.children[this.children.length - 1];
    return child;
  }
  removeChild(child) {
    const idx = this.children.indexOf(child);
    if (idx >= 0) this.children.splice(idx, 1);
    child.parentNode = null;
    child.parentElement = null;
    this.firstChild = this.children[0] || null;
    this.lastChild = this.children[this.children.length - 1] || null;
    return child;
  }
  remove() { if (this.parentNode) this.parentNode.removeChild(this); }
  focus() { if (this.ownerDocument) this.ownerDocument.activeElement = this; }
  select() { this.selected = true; }
  click() {
    if (this.disabled) return;
    this.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  }
  setAttribute(name, value) {
    name = String(name);
    const valueStr = String(value == null ? "" : value);
    this.attributes[name] = valueStr;
    if (name === "id") this.id = valueStr;
    if (name === "class") this.className = valueStr;
    if (name === "value") this.value = valueStr;
    if (name === "title") this.title = valueStr;
    if (name === "placeholder") this.placeholder = valueStr;
    if (name === "type") this.type = valueStr;
    if (name.startsWith("data-")) {
      const key = name.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      this.dataset[key] = valueStr;
    }
  }
  getAttribute(name) {
    if (name === "id") return this.id || null;
    if (name === "class") return this._className || null;
    if (name === "value") return this.value;
    if (name.startsWith("data-")) {
      const key = name.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      return this.dataset[key] !== undefined ? this.dataset[key] : (this.attributes[name] ?? null);
    }
    return this.attributes[name] !== undefined ? this.attributes[name] : null;
  }
  hasAttribute(name) { return this.getAttribute(name) !== null; }
  matches(selector) {
    selector = String(selector || "").trim();
    return selector.split(",").some((part) => {
      part = part.trim();
      if (part.endsWith(":last-child")) {
        const base = part.slice(0, -":last-child".length);
        return (!base || this.matches(base)) && this.parentNode &&
          this.parentNode.children[this.parentNode.children.length - 1] === this;
      }
      if (!part) return false;
      const attrMatch = part.match(/^([a-zA-Z0-9_-]*)\[([^\]=]+)(?:="([^"]*)")?\]$/);
      if (attrMatch) {
        if (attrMatch[1] && this.tagName !== attrMatch[1].toUpperCase()) return false;
        const got = this.getAttribute(attrMatch[2]);
        if (got === null) return false;
        return attrMatch[3] === undefined ? true : got === attrMatch[3];
      }
      if (part.startsWith("#")) return this.id === part.slice(1);
      if (part.startsWith(".")) return this.classList.contains(part.slice(1));
      return this.tagName === part.toUpperCase();
    });
  }
  closest(selector) {
    let node = this;
    while (node) {
      if (node.matches && node.matches(selector)) return node;
      node = node.parentNode;
    }
    return null;
  }
  contains(other) {
    let node = other;
    while (node) {
      if (node === this) return true;
      node = node.parentNode;
    }
    return false;
  }
  querySelector(selector) {
    const all = this.querySelectorAll(selector);
    return all.length ? all[0] : null;
  }
  querySelectorAll(selector) {
    return queryDescendants(this, selector);
  }
  addEventListener(type, fn) {
    (this.listeners[type] || (this.listeners[type] = [])).push(fn);
  }
  removeEventListener(type, fn) {
    const arr = this.listeners[type];
    if (!arr) return;
    const idx = arr.indexOf(fn);
    if (idx >= 0) arr.splice(idx, 1);
  }
  dispatchEvent(event) {
    if (!event.target) event.target = this;
    let node = this;
    while (node) {
      const arr = node.listeners && node.listeners[event.type];
      if (arr) {
        for (const fn of arr.slice()) fn.call(node, event);
      }
      if (typeof node["on" + event.type] === "function") {
        node["on" + event.type].call(node, event);
      }
      if (event.propagationStopped || !event.bubbles) break;
      node = node.parentNode || (node.ownerDocument && node !== node.ownerDocument ? node.ownerDocument : null);
    }
    return !event.defaultPrevented;
  }
}

class FakeDocument {
  constructor() {
    this.listeners = Object.create(null);
    this.readyState = "complete";
    this.documentElement = new FakeElement("html", this);
    this.head = new FakeElement("head", this);
    this.body = new FakeElement("body", this);
    this.documentElement.appendChild(this.head);
    this.documentElement.appendChild(this.body);
    this.byId = new Map();
    this.autoCreate = true;
    this.autoCreateSkip = new Set();
    this.activeElement = null;
  }
  createElement(tag) { return new FakeElement(tag, this); }
  getElementById(id) {
    if (this.byId.has(id)) return this.byId.get(id);
    const found = this.documentElement.querySelector("#" + id);
    if (found) { this.byId.set(id, found); return found; }
    if (!this.autoCreate || this.autoCreateSkip.has(id)) return null;
    const el = this.createElement("div");
    el.id = id;
    this.body.appendChild(el);
    this.byId.set(id, el);
    return el;
  }
  register(el) {
    if (el && el.id) {
      this.byId.set(el.id, el);
      this.body.appendChild(el);
    }
    return el;
  }
  querySelector(selector) {
    if (selector.startsWith("#") && !selector.includes(" ")) {
      const id = selector.slice(1);
      if (this.byId.has(id)) return this.byId.get(id);
    }
    const found = this.documentElement.querySelector(selector);
    if (found) return found;
    if (this.autoCreate && selector.startsWith("#") && !selector.includes(" ") &&
        !this.autoCreateSkip.has(selector.slice(1))) {
      const el = this.createElement("div");
      el.id = selector.slice(1);
      this.body.appendChild(el);
      this.byId.set(el.id, el);
      return el;
    }
    return null;
  }
  querySelectorAll(selector) {
    return queryDescendants(this.documentElement, selector);
  }
  addEventListener(type, fn) {
    (this.listeners[type] || (this.listeners[type] = [])).push(fn);
  }
  removeEventListener(type, fn) {
    const arr = this.listeners[type];
    if (!arr) return;
    const idx = arr.indexOf(fn);
    if (idx >= 0) arr.splice(idx, 1);
  }
  dispatchEvent(event) {
    if (!event.target) event.target = this.body;
    for (const fn of (this.listeners[event.type] || []).slice()) fn.call(this, event);
    return !event.defaultPrevented;
  }
}

function createWindowEnv(options = {}) {
  const document = new FakeDocument();
  const timers = [];
  const runtimeHandlers = Object.create(null);
  const VL = {
    $: (sel, root) => (root ? root.querySelector(sel) : document.querySelector(sel)),
    $$: (sel, root) => Array.from((root || document).querySelectorAll(sel)),
    t(key, fallback, ...args) {
      let i = 0;
      const str = fallback === undefined ? key : String(fallback);
      return str.replace(/%%|%(?:(\d+)\$)?([sd])/g, (all, pos, type) => {
        if (all === "%%") return "%";
        const idx = pos ? Number(pos) - 1 : i++;
        const v = args[idx];
        if (v === undefined || v === null) return "";
        return type === "d" ? String(Math.round(Number(v))) : String(v);
      });
    },
    esc(s) {
      if (s === undefined || s === null) return "";
      return String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;")
        .replace(/"/g, "&quot;").replace(/'/g, "&#39;");
    },
    relTime(ts) { return ts ? "刚刚" : ""; },
    iconSvg() { return "<svg></svg>"; },
    fmtSize(n) { return String(n) + "B"; },
    fmtBytes(n) { return String(n); },
    toast(msg, type) { VL.__toasts.push({ msg, type }); },
    api() { return Promise.resolve({}); },
    on(name, fn) { VL.__events[name] = fn; },
    onLangChange(fn) { VL.__langHooks.push(fn); },
    showPage(name) { VL.__pages.push(name); },
    copy(text) { VL.__copied.push(text); return Promise.resolve(true); },
    errText(e) { return (e && (e.message || e.code)) || "错误"; },
    applyTheme(theme) { return theme; },
    hydrateIcons() {},
    applyI18n() {},
    bindBrowserGuards() {},
    currentPage() { return "lobby"; },
    debounce(fn, wait) {
      let timer = null;
      return function (...args) {
        if (timer) clearTimeout(timer);
        timer = setTimeout(() => { timer = null; fn.apply(this, args); }, wait);
      };
    },
    __toasts: [],
    __events: Object.create(null),
    __langHooks: [],
    __pages: [],
    __copied: []
  };
  const window = {
    VL,
    runtime: {
      EventsOn(name, fn) { runtimeHandlers[name] = fn; },
      EventsOff(name) { delete runtimeHandlers[name]; },
      EventsEmit(name, payload) { if (runtimeHandlers[name]) runtimeHandlers[name](payload); }
    },
    addEventListener() {},
    getComputedStyle() { return { getPropertyValue: () => "" }; }
  };
  const context = {
    window,
    document,
    navigator: { language: "zh-CN", languages: ["zh-CN"], clipboard: null },
    console,
    Event: FakeEvent,
    setTimeout, clearTimeout, setInterval, clearInterval,
    requestAnimationFrame: (fn) => setTimeout(fn, 0),
    innerWidth: 1280,
    innerHeight: 800
  };
  if (options.documentReady === false) document.readyState = "loading";
  return { window, document, VL, context, runtimeHandlers, ...options };
}

function loadModule(env, file) {
  const full = path.isAbsolute(file) ? file : path.join(JS_DIR, file);
  const source = fs.readFileSync(full, "utf8");
  vm.runInNewContext(source, env.context, { filename: full });
}

function loadCore(env) {
  loadModule(env, "core.js");
  env.VL = env.window.VL;
  return env.VL;
}

function flush(ms = 0) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function flushMicrotasks() {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
}

function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

module.exports = {
  JS_DIR, FakeElement, FakeDocument, FakeEvent, FakeClassList, createWindowEnv,
  loadModule, loadCore, flush, flushMicrotasks, deferred
};