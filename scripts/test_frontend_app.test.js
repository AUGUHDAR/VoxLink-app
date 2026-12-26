"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadCore, loadModule, flush, FakeEvent
} = require("./frontend-test-harness");

function makeEl(doc, tag, opts = {}) {
  const el = doc.createElement(tag);
  if (opts.id) { el.id = opts.id; doc.body.appendChild(el); doc.byId.set(opts.id, el); }
  if (opts.cls) el.className = opts.cls;
  if (opts.attrs) for (const [k, v] of Object.entries(opts.attrs)) el.setAttribute(k, v);
  return el;
}

async function boot(opts = {}) {
  const env = createWindowEnv();
  const doc = env.document;
  const VL = loadCore(env);
  const calls = [];
  const toasts = [];
  const log = [];
  const updates = { bind: 0, bindEvents: 0, checkOnBoot: 0 };
  let inSession = !!opts.inSession;
  VL.toast = (msg, kind) => toasts.push({ msg, kind });

  // 页面骨架
  const nav = makeEl(doc, "div", { id: "nav" });
  const pages = {};
  for (const p of ["lobby", "create", "room", "ticket", "settings"]) {
    pages[p] = makeEl(doc, "div", { id: "page-" + p, cls: "page" + (p === "lobby" ? " active" : "") });
    const item = makeEl(doc, "div", { cls: "nav-item", attrs: { "data-page": p } });
    if (p === "lobby") item.classList.add("active");
    nav.appendChild(item);
  }
  const navRoom = makeEl(doc, "div", { cls: "nav-room hidden" });
  doc.body.appendChild(navRoom);
  const hideEls = [
    makeEl(doc, "div", { cls: "nav-hide-on-session" }),
    makeEl(doc, "div", { cls: "nav-hide-on-session" })
  ];
  hideEls.forEach((el) => doc.body.appendChild(el));
  const pill = makeEl(doc, "div", { id: "room-pill", cls: "hidden" });
  const pillCode = makeEl(doc, "span", { id: "room-pill-code" });
  pill.appendChild(pillCode);
  makeEl(doc, "div", { id: "main" });
  makeEl(doc, "input", { id: "set-theme" });

  const stubs = {
    initLang: async () => { log.push("initLang"); },
    hydrateIcons: () => {},
    applyI18n: () => {},
    bindBrowserGuards: () => {},
    initLobby: () => log.push("initLobby"),
    initJoin: () => {},
    initCreate: () => {},
    initRoom: () => {},
    initTicket: () => {},
    initLinks: () => {},
    initSettings: () => {},
    createAutoDetect: () => { log.push("createAutoDetect"); },
    refreshSettings: () => { log.push("refreshSettings"); },
    roomInSession: () => inSession,
    enterRoomPage: (room, o) => { log.push(["enterRoom", room, o]); },
    onSessionStateEvent: (p) => log.push(["session", p]),
    onSignalEvent: (p) => log.push(["signal", p]),
    onNetLogEvent: (p) => log.push(["netlog", p]),
    onConnStateEvent: (p) => log.push(["conn", p]),
    applyConnSnapshot: (p) => log.push(["connsnap", p]),
    checkTicketReplies: () => { log.push("checkTickets"); },
    ticketBoot: () => { log.push("ticketBoot"); },
    update: {
      bind: () => { updates.bind++; },
      bindEvents: () => { updates.bindEvents++; },
      checkOnBoot: () => { updates.checkOnBoot++; }
    }
  };
  Object.assign(VL, stubs);

  let sessionState = opts.sessionState || { state: "idle" };
  let connState = opts.connState || { status: "idle" };
  VL.api = async function (name) {
    calls.push(name);
    if (name === "GetSettings") return { theme: opts.theme || "light" };
    if (name === "GetSessionState") {
      if (opts.sessionError) throw new Error("offline");
      return sessionState;
    }
    if (name === "GetConnState") return connState;
    return {};
  };

  loadModule(env, "app.js");
  await flush(25);
  const pageActive = (p) => pages[p].classList.contains("active");
  const navActive = (p) => nav.children.slice(0, 5).find((n) => n.getAttribute("data-page") === p).classList.contains("active");
  const navItem = (p) => nav.children.slice(0, 5).find((n) => n.getAttribute("data-page") === p);
  return {
    env, doc, VL, calls, toasts, log, updates, pages, nav, pill, pillCode,
    pageActive, navActive, navItem,
    setInSession: (v) => { inSession = v; },
    setSessionState: (v) => { sessionState = v; },
    setConnState: (v) => { connState = v; },
    runtime: env.runtimeHandlers
  };
}

test("app: boot initializes modules, applies theme and checks updates", async () => {
  const b = await boot({ theme: "dark" });
  assert.equal(b.log[0], "initLang");
  assert.ok(b.log.includes("initLobby"));
  assert.equal(b.updates.bind, 1);
  assert.equal(b.updates.bindEvents, 1);
  assert.equal(b.updates.checkOnBoot, 1);
  assert.equal(b.log.filter((x) => x === "checkTickets").length, 1);
  assert.equal(b.doc.documentElement.getAttribute("data-theme"), "dark");
  assert.equal(b.VL.$("#set-theme").value, "dark");
  assert.equal(b.pageActive("lobby"), true);
  assert.equal(b.pill.classList.contains("hidden"), true);
  assert.deepEqual(b.calls, ["GetSettings", "GetSessionState"]);
});

test("app: restored session still checks tickets and updates", async () => {
  const b = await boot({
    inSession: true,
    sessionState: { state: "in_room", room: { code: "ABC234", name: "测试房" } }
  });
  const enter = b.log.find((x) => Array.isArray(x) && x[0] === "enterRoom");
  assert.ok(enter, "enters restored room");
  assert.equal(enter[1].code, "ABC234");
  assert.deepEqual(JSON.parse(JSON.stringify(enter[2])), { silent: true });
  assert.equal(b.log.filter((x) => x === "checkTickets").length, 1, "tickets checked after restore");
  assert.equal(b.updates.checkOnBoot, 1, "update checked after restore");
  assert.equal(b.pill.classList.contains("hidden"), false);
  assert.equal(b.pillCode.textContent, "ABC234");
  assert.equal(b.VL.$(".nav-room").classList.contains("hidden"), false);
});

test("app: boot tolerates session backend failure", async () => {
  const b = await boot({ sessionError: true });
  assert.equal(b.pill.classList.contains("hidden"), true);
  assert.equal(b.log.filter((x) => x === "checkTickets").length, 1);
  assert.equal(b.updates.checkOnBoot, 1);
});

test("app: showPage toggles active page/nav and refreshes settings/create hooks", async () => {
  const b = await boot();
  b.VL.showPage("settings");
  assert.equal(b.pageActive("settings"), true);
  assert.equal(b.pageActive("lobby"), false);
  assert.equal(b.navActive("settings"), true);
  assert.equal(b.navActive("lobby"), false);
  assert.ok(b.log.includes("refreshSettings"));
  b.VL.showPage("create");
  assert.equal(b.pageActive("create"), true);
  assert.ok(b.log.includes("createAutoDetect"));
  assert.equal(b.VL.$("#main").scrollTop, 0);
});

test("app: nav guards room entry and opens ticket bootstrap", async () => {
  const b = await boot();
  b.navItem("room").click();
  assert.equal(b.toasts.at(-1).kind, "warn");
  assert.equal(b.VL.currentPage(), "lobby");

  b.setInSession(true);
  b.navItem("room").click();
  assert.equal(b.VL.currentPage(), "room");

  b.navItem("ticket").click();
  assert.equal(b.VL.currentPage(), "ticket");
  assert.ok(b.log.includes("ticketBoot"));
});

test("app: room pill navigates only while in session", async () => {
  const b = await boot();
  b.pill.click();
  assert.equal(b.VL.currentPage(), "lobby");
  b.setInSession(true);
  b.pill.click();
  assert.equal(b.VL.currentPage(), "room");
});

test("app: onHosted and onJoined update session chrome and enter room", async () => {
  const b = await boot();
  b.VL.onHosted({ code: "HOST01", name: "我的房" });
  assert.equal(b.pill.classList.contains("hidden"), false);
  assert.equal(b.pillCode.textContent, "HOST01");
  assert.match(b.pill.title, /我的房/);
  assert.equal(b.VL.$(".nav-room").classList.contains("hidden"), false);
  assert.equal(b.VL.$$(".nav-hide-on-session").every((n) => n.classList.contains("hidden")), true);
  let enter = b.log.filter((x) => Array.isArray(x) && x[0] === "enterRoom").at(-1);
  assert.equal(enter[1].isHost, true);

  b.VL.onJoined({ room: { code: "JOIN02", name: "别人的房" } });
  enter = b.log.filter((x) => Array.isArray(x) && x[0] === "enterRoom").at(-1);
  assert.equal(enter[1].code, "JOIN02");
  assert.equal(enter[1].isHost, false);
});

test("app: runtime session events update chrome and forward to room", async () => {
  const b = await boot();
  assert.equal(typeof b.runtime["session:state"], "function");
  b.runtime["session:state"]({ state: "hosting", room: { code: "EVT001", name: "事件房" } });
  assert.equal(b.pill.classList.contains("hidden"), false);
  assert.equal(b.pillCode.textContent, "EVT001");
  assert.ok(b.log.some((x) => Array.isArray(x) && x[0] === "session" && x[1].state === "hosting"));

  b.VL.showPage("room");
  b.runtime["session:state"]({ state: "closed" });
  assert.equal(b.pill.classList.contains("hidden"), true);
  assert.equal(b.VL.$$(".nav-hide-on-session").some((n) => n.classList.contains("hidden")), false);
  assert.equal(b.VL.currentPage(), "lobby", "leaving room returns to lobby");

  b.runtime["signal"]({ type: "offer" });
  b.runtime["net:log"]({ line: "hello" });
  b.runtime["conn:state"]({ phase: "p2p", status: "trying" });
  assert.ok(b.log.some((x) => Array.isArray(x) && x[0] === "signal"));
  assert.ok(b.log.some((x) => Array.isArray(x) && x[0] === "netlog"));
  assert.ok(b.log.some((x) => Array.isArray(x) && x[0] === "conn"));
});

test("app: nav room hidden and pill hidden after idle session event", async () => {
  const b = await boot({ inSession: true });
  b.VL.showPage("room");
  b.runtime["session:state"]({ state: "idle" });
  assert.equal(b.pill.classList.contains("hidden"), true);
  assert.equal(b.VL.currentPage(), "lobby");
  assert.equal(b.VL.$(".nav-room").classList.contains("hidden"), true);
});

test("app: foreground sync pulls session and connection snapshot changed by overlay", async () => {
  const b = await boot();
  b.setSessionState({
    state: "in_room",
    room: { code: "OVL001", name: "浮窗进的房", isHost: false }
  });
  b.setConnState({ status: "success", phase: "turn", address: "127.0.0.1:50000" });
  await b.VL.syncSessionFromBackend();
  assert.equal(b.pill.classList.contains("hidden"), false);
  assert.equal(b.pillCode.textContent, "OVL001");
  const sessionEvent = b.log.filter((x) => Array.isArray(x) && x[0] === "session").at(-1);
  assert.equal(sessionEvent[1].state, "in_room");
  assert.equal(sessionEvent[1].room.code, "OVL001");
  const connSnap = b.log.filter((x) => Array.isArray(x) && x[0] === "connsnap").at(-1);
  assert.deepEqual(connSnap[1], { status: "success", phase: "turn", address: "127.0.0.1:50000" });
});

test("app: foreground sync exits room when overlay left or host closed it", async () => {
  const b = await boot({
    inSession: true,
    sessionState: { state: "in_room", room: { code: "ABC234", name: "旧房" } }
  });
  b.setSessionState({ state: "idle" });
  await b.VL.syncSessionFromBackend();
  assert.equal(b.pill.classList.contains("hidden"), true);
  assert.equal(b.VL.$(".nav-room").classList.contains("hidden"), true);
  const sessionEvent = b.log.filter((x) => Array.isArray(x) && x[0] === "session").at(-1);
  assert.equal(sessionEvent[1].state, "idle");
});

test("app: foreground sync refreshes room name after rename without re-entering", async () => {
  const b = await boot({
    inSession: true,
    sessionState: { state: "hosting", room: { code: "ABC234", name: "旧房名", isHost: true } }
  });
  b.setSessionState({ state: "hosting", room: { code: "ABC234", name: "新房名", isHost: true } });
  await b.VL.syncSessionFromBackend();
  const sessionEvent = b.log.filter((x) => Array.isArray(x) && x[0] === "session").at(-1);
  assert.equal(sessionEvent[1].room.name, "新房名");
  assert.match(b.pill.title, /新房名/);
});