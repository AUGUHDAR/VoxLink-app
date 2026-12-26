"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadCore, loadModule, flush, deferred, FakeEvent
} = require("./frontend-test-harness");

async function boot(handlers = {}) {
  const env = createWindowEnv();
  const VL = loadCore(env);
  VL.debounce = (fn) => {
    let timer = null;
    return function (...args) {
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => { timer = null; fn.apply(this, args); }, 5);
    };
  };
  const box = env.document.createElement("div");
  box.id = "code-inputs";
  const inputs = [];
  for (let i = 0; i < 7; i++) {
    const input = env.document.createElement("input");
    if (i === 6) {
      input.id = "code-fed";
      input.className = "hidden";
    }
    box.appendChild(input);
    inputs.push(input);
  }
  env.document.body.appendChild(box);
  const btn = env.document.querySelector("#join-btn");
  btn.appendChild(env.document.createElement("span"));
  btn.appendChild(env.document.createElement("span"));
  const calls = [];
  const merged = Object.assign({
    RoomInfo: async () => ({ name: "测试房间", hasPassword: false }),
    JoinRoom: async (payload) => ({ room: JSON.parse(String(payload)) })
  }, handlers);
  VL.api = async function (name, ...args) {
    calls.push({ name, args });
    const handler = merged[name];
    if (!handler) throw new Error("unexpected api " + name);
    return handler(...args);
  };
  loadModule(env, "join.js");
  VL.initJoin();
  return { env, VL, inputs, calls, btn };
}

function type(input, value) {
  input.value = value;
  input.dispatchEvent(new FakeEvent("input", { bubbles: true }));
}

function fillByTyping(inputs, code) {
  code.split("").forEach((ch, i) => type(inputs[i], ch));
}

async function waitProbe() { await flush(30); }

test("join: typing sanitizes input, advances focus, and marks filled slots", async () => {
  const { env, inputs } = await boot();
  type(inputs[0], "a!");
  assert.equal(inputs[0].value, "A");
  assert.equal(env.document.activeElement, inputs[1]);
  assert.equal(inputs[0].classList.contains("filled"), true);
});

test("join: HL prefix reveals seventh slot and code helpers validate shapes", async () => {
  const { env, VL, inputs } = await boot();
  const fed = env.document.querySelector("#code-fed");
  assert.equal(fed.classList.contains("hidden"), true);
  assert.equal(VL.isFedRoomCode("hlabc12"), true);
  assert.equal(VL.isFedRoomCode("ABC123"), false);
  assert.equal(VL.isFedRoomCode("HLAB12"), false);

  type(inputs[0], "h");
  type(inputs[1], "l");
  assert.equal(fed.classList.contains("hidden"), false);
  fillByTyping(inputs.slice(2), "abc12");
  assert.equal(VL.joinPrefill("HLABC12"), undefined);
  assert.equal(inputs.map((i) => i.value).join(""), "HLABC12");
  assert.equal(inputs[5].value, "1");
  assert.equal(fed.value, "2");

  type(inputs[1], "X");
  assert.equal(fed.classList.contains("hidden"), true);
  assert.equal(fed.value, "");
});

test("join: paste distributes characters and truncated overlength safely", async () => {
  const { env, VL, inputs } = await boot();
  const paste = new FakeEvent("paste", {
    clipboardData: { getData: () => "ab-c123456789" }
  });
  inputs[0].dispatchEvent(paste);
  const visible = inputs.filter((i) => !i.classList.contains("hidden"));
  assert.equal(visible.length, 6);
  assert.equal(visible.map((i) => i.value).join(""), "ABC123");
  assert.equal(inputs[6].value, "");

  const fedPaste = new FakeEvent("paste", {
    clipboardData: { getData: () => "hlxyz12" }
  });
  VL.joinPrefill("");
  inputs[0].dispatchEvent(fedPaste);
  const visibleFed = inputs.filter((i) => !i.classList.contains("hidden"));
  assert.equal(visibleFed.length, 7);
  assert.equal(visibleFed.map((i) => i.value).join(""), "HLXYZ12");
});

test("join: incomplete submit shows tailored error and focuses first blank", async () => {
  const { env, inputs, VL, calls } = await boot();
  type(inputs[0], "A");
  VL.$("#join-btn").click();
  await flush(5);
  const err = VL.$("#join-error");
  assert.equal(err.classList.contains("hidden"), false);
  assert.match(err.textContent, /6 位/);
  assert.equal(env.document.activeElement, inputs[1]);
  assert.equal(calls.filter((c) => c.name === "JoinRoom").length, 0);

  VL.joinPrefill("HLABC");
  VL.$("#join-btn").click();
  await flush(5);
  assert.match(VL.$("#join-error").textContent, /7 位/);
  assert.equal(env.document.activeElement, inputs[5]);
});

test("join: probe shows room preview, reveals password field, and joins with password", async () => {
  const { env, VL, inputs, calls } = await boot({
    RoomInfo: async (code) => {
      assert.equal(code, "ABC234");
      return { name: "好友房", hasPassword: true };
    }
  });
  const joined = [];
  VL.onJoined = (data) => joined.push(data);
  fillByTyping(inputs, "abc234");
  await waitProbe();
  assert.equal(VL.$("#join-preview").classList.contains("hidden"), false);
  assert.equal(VL.$("#join-preview-name").textContent, "好友房");
  assert.equal(VL.$("#join-preview-lock").hidden, false);
  assert.equal(VL.$("#join-pw-field").classList.contains("hidden"), false);
  assert.equal(env.document.activeElement, VL.$("#join-pw"));

  VL.$("#join-pw").value = "secret";
  VL.$("#join-btn").click();
  await flush(20);
  const call = calls.find((c) => c.name === "JoinRoom");
  assert.ok(call);
  assert.deepEqual(JSON.parse(call.args[0]), { code: "ABC234", password: "secret" });
  assert.equal(joined.length, 1);
  assert.equal(calls.some((c) => c.name === "ModSyncClearGate"), false);
});

test("join: probe hides password field for public room and ignores non-full code", async () => {
  const { env, VL, inputs, calls } = await boot();
  type(inputs[0], "A");
  type(inputs[1], "B");
  VL.joinPrefill("AB");
  await waitProbe();
  assert.equal(calls.filter((c) => c.name === "RoomInfo").length, 0);
  assert.equal(VL.$("#join-preview").classList.contains("hidden"), true);

  VL.joinPrefill("ABCDEF");
  await waitProbe();
  assert.equal(VL.$("#join-pw-field").classList.contains("hidden"), true);
  assert.equal(VL.$("#join-preview-lock").hidden, true);
});

test("join: stale RoomInfo response cannot overwrite a newer code's preview", async () => {
  const pending = deferred();
  let callsForOld = 0;
  const { env, VL, inputs } = await boot({
    RoomInfo: (code) => {
      if (code === "ABCDEF") {
        callsForOld++;
        return pending.promise;
      }
      return Promise.resolve({ name: "新房间", hasPassword: false });
    }
  });
  VL.joinPrefill("ABCDEF");
  await flush(10);
  assert.equal(callsForOld, 1);
  VL.joinPrefill("GHIJKL");
  await flush(10);
  pending.resolve({ name: "旧房间", hasPassword: true });
  await flush(40);
  assert.equal(VL.$("#join-preview-name").textContent, "新房间");
  assert.equal(VL.$("#join-pw-field").classList.contains("hidden"), true);
});

test("join: probe errors show not-found message and handle generic failure", async () => {
  const { env, VL } = await boot({
    RoomInfo: async () => { throw Object.assign(new Error("bad"), { code: "ROOM_NOT_FOUND" }); }
  });
  VL.joinPrefill("ABCDEF");
  await waitProbe();
  assert.match(VL.$("#join-error").textContent, /找不到这个房间/);
  assert.equal(VL.$("#join-preview").classList.contains("hidden"), true);
  assert.equal(VL.$("#join-error").classList.contains("hidden"), false);
});

test("join: JoinRoom error mapping covers wrong password and full room", async () => {
  const { env, VL } = await boot({
    RoomInfo: async () => ({ name: "锁房", hasPassword: true }),
    JoinRoom: async () => { throw Object.assign(new Error("x"), { code: "ROOM_NOT_FOUND_OR_WRONG_PASSWORD" }); }
  });
  VL.joinPrefill("ABCDEF");
  VL.$("#join-btn").click();
  await flush(20);
  assert.equal(VL.$("#join-error").classList.contains("hidden"), false);
  assert.equal(VL.$("#join-pw-field").classList.contains("hidden"), false);
  assert.equal(env.document.activeElement, VL.$("#join-pw"));
  assert.equal(VL.$("#join-btn").disabled, false);

  const second = await boot({
    JoinRoom: async () => { throw Object.assign(new Error("x"), { code: "ROOM_FULL" }); }
  });
  second.VL.joinPrefill("ABCDEF");
  second.VL.$("#join-btn").click();
  await flush(20);
  assert.match(second.VL.$("#join-error").textContent, /房间满了/);
});

test("join: repeated Enter while joining sends only one JoinRoom request", async () => {
  const pending = deferred();
  const { VL, calls } = await boot({ JoinRoom: () => pending.promise });
  VL.joinPrefill("ABCDEF");
  const pw = VL.$("#join-pw");
  pw.dispatchEvent(new FakeEvent("keydown", { key: "Enter" }));
  pw.dispatchEvent(new FakeEvent("keydown", { key: "Enter" }));
  await flush(5);
  assert.equal(calls.filter((c) => c.name === "JoinRoom").length, 1);
  pending.resolve({ room: { code: "ABCDEF" } });
  await flush(10);
  assert.equal(VL.$("#join-btn").disabled, false);
});

test("join: Backspace clears previous slot and resets preview error", async () => {
  const { env, VL, inputs } = await boot();
  fillByTyping(inputs, "ABCDEF");
  await waitProbe();
  inputs[2].value = "";
  inputs[2].dispatchEvent(new FakeEvent("keydown", { key: "Backspace" }));
  assert.equal(inputs[1].value, "");
  assert.equal(env.document.activeElement, inputs[1]);

  inputs[1].dispatchEvent(new FakeEvent("keydown", { key: "ArrowLeft" }));
  assert.equal(env.document.activeElement, inputs[0]);
  inputs[0].dispatchEvent(new FakeEvent("keydown", { key: "ArrowRight" }));
  assert.equal(env.document.activeElement, inputs[1]);
});