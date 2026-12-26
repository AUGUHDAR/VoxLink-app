"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadCore, loadModule, flush, deferred, FakeEvent
} = require("./frontend-test-harness");

async function boot(handlers = {}, options = {}) {
  const env = createWindowEnv();
  const VL = loadCore(env);
  VL.__copied = [];
  VL.copy = (text) => { VL.__copied.push(text); return Promise.resolve(true); };
  VL.debounce = (fn) => {
    let timer = null;
    return function (...args) {
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => { timer = null; fn.apply(this, args); }, 5);
    };
  };
  // 重建真实页面里存在的/动态生成的 <select> 和版本输入框
  const make = (tag, id) => {
    const el = env.document.createElement(tag);
    el.id = id;
    env.document.body.appendChild(el);
    env.document.byId.set(id, el);
    return el;
  };
  const categorySelect = make("select", "lobby-category");
  const createSelect = make("select", "create-category");
  const hsSelect = make("select", "hs-category");
  const versionInput = make("input", "lobby-version");
  versionInput.value = "";
  const calls = [];
  const merged = Object.assign({
    GetCategories: async () => ({ survival: "生存", tech: "科技" }),
    ListRooms: async () => ({ rooms: [], total: 0 }),
    GetStun: async () => ({ ip: "1.2.3.4", ipv6: "2001:db8::1" }),
    JoinRoom: async (payload) => ({ room: JSON.parse(String(payload)) })
  }, handlers);
  VL.api = async function (name, ...args) {
    calls.push({ name, args });
    const handler = merged[name];
    if (!handler) throw new Error("unexpected api " + name);
    return handler(...args);
  };
  loadModule(env, "lobby.js");
  VL.initLobby();
  return { env, VL, calls, categorySelect, createSelect, hsSelect, versionInput };
}

async function settle(ms = 10) { await flush(ms); }

function room(overrides) {
  return Object.assign({
    code: "ABC234", name: "Room", category: "survival", loader: "fabric",
    gameVersion: "1.20.1", currentPlayers: 1, maxPlayers: 8,
    clientType: "app", source: "voxlink"
  }, overrides || {});
}

test("lobby: direct and wrapped category maps populate all selects", async () => {
  const { VL, calls, categorySelect, createSelect, hsSelect } = await boot();
  await settle();
  assert.equal(calls.filter((c) => c.name === "GetCategories").length, 1);
  assert.deepEqual({ ...VL.lobbyCategories() }, { survival: "生存", tech: "科技" });
  assert.match(categorySelect.innerHTML, /生存/);
  assert.match(createSelect.innerHTML, /自定义/);
  assert.match(createSelect.innerHTML, /__custom__/);
  assert.equal(VL.lobbyCategoryName("survival"), "生存");
  assert.equal(VL.lobbyCategoryName("missing"), "missing");
  assert.equal(VL.lobbyCategoryName(""), "未分类");

  const wrapped = await boot({
    GetCategories: async () => ({ categories: { pvp: "PVP" } })
  });
  await settle();
  assert.equal(wrapped.VL.lobbyCategoryName("pvp"), "PVP");
});

test("lobby: categories reload preserves create/hs selections", async () => {
  const { env, VL, createSelect, hsSelect } = await boot({
    GetCategories: async () => ({ survival: "生存", tech: "科技" })
  });
  await settle();
  createSelect.value = "tech";
  hsSelect.value = "tech";
  // 再次初始化模拟分类重新拉取；已选分类仍应保持
  VL.initLobby();
  await settle();
  assert.equal(createSelect.value, "tech");
  assert.equal(hsSelect.value, "tech");
});

test("lobby: late category failure falls back gracefully without throwing", async () => {
  const { VL, createSelect } = await boot({
    GetCategories: async () => { throw new Error("offline"); }
  });
  await settle();
  assert.deepEqual({ ...VL.lobbyCategories() }, {});
  assert.match(createSelect.innerHTML, /__custom__/);
});

test("lobby: fetchRooms race ignores stale response and renders newest rooms", async () => {
  const first = deferred();
  const second = deferred();
  let count = 0;
  const { env, VL } = await boot({
    ListRooms: () => (++count === 1 ? first.promise : second.promise)
  });
  await settle(2);
  assert.match(env.document.querySelector("#lobby-grid").innerHTML, /skel-card/);
  VL.lobbyRefresh();
  second.resolve({ rooms: [room({ name: "新房间", code: "NEW234" })], total: 1 });
  await settle();
  assert.match(env.document.querySelector("#lobby-grid").innerHTML, /新房间/);
  first.resolve({ rooms: [room({ name: "旧房间", code: "OLD234" })], total: 1 });
  await settle();
  const html = env.document.querySelector("#lobby-grid").innerHTML;
  assert.match(html, /新房间/);
  assert.doesNotMatch(html, /旧房间/);
});

test("lobby: stale fetch error does not toast over a newer successful list", async () => {
  const first = deferred();
  const second = deferred();
  let count = 0;
  const { VL } = await boot({
    ListRooms: () => (++count === 1 ? first.promise : second.promise)
  });
  const toasts = [];
  VL.toast = (msg) => toasts.push(msg);
  await settle(2);
  VL.lobbyRefresh();
  second.resolve({ rooms: [room({ name: "好房间" })], total: 1 });
  await settle();
  first.reject(Object.assign(new Error("expired"), { code: "NETWORK" }));
  await settle();
  assert.equal(toasts.length, 0);
  assert.equal(VL.$("#lobby-empty").classList.contains("hidden"), true);
});

test("lobby: room cards render tags, protocol, source badge, and empty state", async () => {
  const { env, VL } = await boot({
    ListRooms: async () => ({
      rooms: [
        room({
          name: "标签房", code: "TAG234", hasPassword: true, clientTag: "自定义端",
          protocolVersion: 3, source: "happylink", region: "华东", isp: "电信",
          gameVersion: "1.20.1"
        }),
        room({ name: "无标签", code: "NO2345", clientTag: "", clientType: "forge-app", gameVersion: "" })
      ],
      total: 2
    })
  });
  await settle();
  const html = VL.$("#lobby-grid").innerHTML;
  assert.match(html, /标签房/);
  assert.match(html, /自定义端/);
  assert.match(html, /Happy Link/);
  assert.match(html, /协议 v3/);
  assert.match(html, /1 \/ 8/);
  assert.match(html, /华东 · 电信/);
  assert.match(html, /需要密码/);
  assert.match(html, /data-has-pw="1"/);
  assert.match(html, /forge-app/);
  assert.equal(VL.$("#lobby-empty").classList.contains("hidden"), true);

  const empty = await boot();
  await settle();
  assert.equal(empty.VL.$("#lobby-empty").classList.contains("hidden"), false);
  assert.equal(empty.VL.$("#lobby-pager").classList.contains("hidden"), true);
  assert.equal(empty.VL.$("#lobby-grid").innerHTML, "");
});

test("lobby: version input filters current page including __none__ bucket", async () => {
  const { env, versionInput, VL } = await boot({
    ListRooms: async () => ({
      rooms: [
        room({ name: "R1", code: "R1C234", gameVersion: "1.20.1" }),
        room({ name: "R2", code: "R2C234", gameVersion: "1.20" }),
        room({ name: "R3", code: "R3C234", gameVersion: "1.20.2" }),
        room({ name: "R4", code: "R4C234", gameVersion: "1.19.4" }),
        room({ name: "REmpty", code: "R5C234", gameVersion: "" }),
        room({ name: "RUnknown", code: "R6C234", gameVersion: "unknown" })
      ],
      total: 6
    })
  });
  await settle();
  versionInput.value = "1.20";
  versionInput.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  let html = VL.$("#lobby-grid").innerHTML;
  assert.match(html, /R1/);
  assert.match(html, /R2/);
  assert.match(html, /R3/);
  assert.doesNotMatch(html, /R4/);
  assert.doesNotMatch(html, /REmpty/);

  versionInput.value = "__none__";
  versionInput.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  html = VL.$("#lobby-grid").innerHTML;
  assert.match(html, /REmpty/);
  assert.match(html, /RUnknown/);
  assert.doesNotMatch(html, /R1/);

  versionInput.value = "";
  versionInput.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  assert.match(VL.$("#lobby-grid").innerHTML, /R4/);
});

test("lobby: search, category, loader, and source filters send canonical payloads", async () => {
  const { env, VL, calls, categorySelect } = await boot();
  await settle();
  VL.$("#lobby-search").value = "  生存  ";
  VL.$("#lobby-search").dispatchEvent(new FakeEvent("input", { bubbles: true }));
  await settle(20);
  let last = JSON.parse(calls.filter((c) => c.name === "ListRooms").pop().args[0]);
  assert.equal(last.search, "生存");
  assert.equal(last.page, 1);

  categorySelect.value = "tech";
  categorySelect.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await settle();
  last = JSON.parse(calls.filter((c) => c.name === "ListRooms").pop().args[0]);
  assert.equal(last.category, "tech");
  assert.equal(last.page, 1);

  const loaders = VL.$("#lobby-loaders");
  const chip = env.document.createElement("button");
  chip.className = "chip";
  chip.setAttribute("data-loader", "forge");
  loaders.appendChild(chip);
  chip.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  await settle();
  last = JSON.parse(calls.filter((c) => c.name === "ListRooms").pop().args[0]);
  assert.equal(last.loader, "forge");
  assert.equal(chip.classList.contains("active"), true);

  const source = VL.$("#lobby-source");
  source.value = "happylink";
  source.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await settle();
  last = JSON.parse(calls.filter((c) => c.name === "ListRooms").pop().args[0]);
  assert.equal(last.source, "happylink");
});

test("lobby: pager renders pages and clamps page via refresh", async () => {
  const { VL, calls } = await boot({
    ListRooms: async (payload) => {
      const req = JSON.parse(String(payload));
      return { rooms: [room({ name: "P" + req.page })], total: 100 };
    }
  });
  await settle();
  assert.equal(VL.$("#lobby-pager").classList.contains("hidden"), false);
  assert.equal(VL.$("#pager-prev").disabled, true);
  assert.equal(VL.$("#pager-next").disabled, false);
  assert.match(VL.$("#pager-nums").innerHTML, /data-page="1"/);

  VL.$("#pager-next").click();
  await settle();
  let last = JSON.parse(calls.filter((c) => c.name === "ListRooms").pop().args[0]);
  assert.equal(last.page, 2);
  assert.equal(VL.$("#pager-prev").disabled, false);

  VL.lobbyRefresh();
  await settle();
  last = JSON.parse(calls.filter((c) => c.name === "ListRooms").pop().args[0]);
  assert.equal(last.page, 1);
});

test("lobby: out-of-range page response refetches clamped page", async () => {
  const pages = [];
  const { env, VL } = await boot({
    ListRooms: async (payload) => {
      const req = JSON.parse(String(payload));
      pages.push(req.page);
      if (req.page === 2) return { rooms: [], total: 6 };
      return { rooms: [room({ name: "首页房间" })], total: 24 };
    }
  });
  await settle();
  assert.equal(pages[0], 1);
  const next = env.document.querySelector("#pager-next");
  assert.equal(next.disabled, false);
  next.click();
  await settle(20);
  assert.deepEqual(pages, [1, 2, 1]);
  assert.match(VL.$("#lobby-grid").innerHTML, /首页房间/);
});

test("lobby: public IP line renders available families and failure fallback", async () => {
  const { VL } = await boot();
  await settle();
  assert.match(VL.$("#lobby-ip").textContent, /IPv4: 1\.2\.3\.4/);
  assert.match(VL.$("#lobby-ip").textContent, /IPv6: 2001:db8::1/);

  const failed = await boot({
    GetStun: async () => ({}),
    ListRooms: async () => ({ rooms: [room({ name: "x" })], total: 1 })
  });
  await settle();
  assert.match(failed.VL.$("#lobby-ip").textContent, /暂时拿不到/);
});

test("lobby: quick join non-password room invokes JoinRoom and onJoined", async () => {
  const { env, VL, calls } = await boot();
  const joined = [];
  VL.onJoined = (data) => joined.push(data);
  await settle();
  // 构造卡片与按钮以走真实委托
  const grid = VL.$("#lobby-grid");
  const card = env.document.createElement("div");
  card.className = "room-card";
  const joinBtn = env.document.createElement("button");
  joinBtn.setAttribute("data-join", "ABC234");
  joinBtn.setAttribute("data-has-pw", "0");
  card.appendChild(joinBtn);
  grid.appendChild(card);
  joinBtn.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  await settle();
  const call = calls.filter((c) => c.name === "JoinRoom").pop();
  assert.ok(call);
  assert.deepEqual(JSON.parse(call.args[0]), { code: "ABC234", password: "" });
  assert.equal(joined.length, 1);
});

test("lobby: password room opens inline pop and joins with password", async () => {
  const { env, VL, calls } = await boot();
  const joined = [];
  VL.onJoined = (data) => joined.push(data);
  await settle();
  const grid = VL.$("#lobby-grid");
  const card = env.document.createElement("div");
  card.className = "room-card";
  const joinBtn = env.document.createElement("button");
  joinBtn.setAttribute("data-join", "PWD234");
  joinBtn.setAttribute("data-has-pw", "1");
  card.appendChild(joinBtn);
  grid.appendChild(card);
  joinBtn.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  assert.equal(card.querySelector(".join-pop") !== null, true);
  const pop = card.querySelector(".join-pop");
  const input = pop.querySelector("input");
  const confirm = pop.querySelector("button");
  assert.ok(input && confirm);
  assert.equal(env.document.activeElement, input);
  input.value = "p@ss";
  confirm.click();
  await settle();
  assert.deepEqual(JSON.parse(calls.filter((c) => c.name === "JoinRoom").pop().args[0]), {
    code: "PWD234", password: "p@ss"
  });
  assert.equal(joined.length, 1);
});

test("lobby: code chip copies and empty-state buttons navigate or refresh", async () => {
  const { env, VL, calls } = await boot();
  await settle();
  const grid = VL.$("#lobby-grid");
  const chip = env.document.createElement("button");
  chip.className = "code-chip";
  chip.setAttribute("data-code", "ABC234");
  grid.appendChild(chip);
  chip.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  assert.deepEqual(VL.__copied, ["ABC234"]);

  const before = calls.filter((c) => c.name === "ListRooms").length;
  VL.$("#lobby-empty-refresh").click();
  await settle();
  assert.equal(calls.filter((c) => c.name === "ListRooms").length, before + 1);
  VL.$("#lobby-empty-create").click();
  assert.equal(VL.__pages.includes("create"), true);
  const _ = env;
});