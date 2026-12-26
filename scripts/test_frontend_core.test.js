"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadCore, flushMicrotasks
} = require("./frontend-test-harness");

function boot() {
  const env = createWindowEnv();
  const VL = loadCore(env);
  return { env, VL };
}

test("core: string and DOM helpers escape and hydrate safely", () => {
  const { env, VL } = boot();
  assert.equal(VL.esc("<b a=\"x\">&'</b>"), "&lt;b a=&quot;x&quot;&gt;&amp;&#39;&lt;/b&gt;");
  assert.equal(VL.esc(null), "");
  assert.equal(VL.esc(undefined), "");
  assert.match(VL.iconSvg("copy"), /<svg/);
  assert.match(VL.iconSvg("no-such-icon"), /<svg/);

  const node = env.document.createElement("span");
  node.setAttribute("data-ico", "home");
  env.document.body.appendChild(node);
  VL.hydrateIcons(env.document.body);
  assert.match(node.innerHTML, /<svg/);
});

test("core: size and relative time helpers cover boundaries", () => {
  const { VL } = boot();
  assert.equal(VL.fmtSize(-1), "-");
  assert.equal(VL.fmtSize(0), "-");
  assert.equal(VL.fmtSize("abc"), "-");
  assert.equal(VL.fmtSize(1), "1 B");
  assert.equal(VL.fmtSize(1023), "1023 B");
  assert.equal(VL.fmtSize(1024), "1.0 KB");
  assert.equal(VL.fmtSize(1024 * 1024), "1.00 MB");
  assert.equal(VL.fmtSize(1024 * 1024 * 1.5), "1.50 MB");
  assert.equal(VL.relTime(0), "");
  assert.equal(VL.relTime(-1), "");
  assert.equal(VL.relTime(Date.now()), "刚刚");
});

test("core: translations support fallback and positional placeholders", () => {
  const { VL } = boot();
  assert.equal(VL.t("missing.key", "默认 %s", "值"), "默认 值");
  assert.equal(VL.t("missing.key", "数字 %d", 3.6), "数字 4");
  assert.equal(VL.t("missing.key", "百分号 %% %s", "x"), "百分号 % x");
  assert.equal(VL.t("missing.key", "%2$s-%1$s", "a", "b"), "b-a");
  assert.equal(VL.t("missing.key", "缺省 %s %s", "only"), "缺省 only ");
  assert.equal(VL.t("only.key"), "only.key");
  VL.lang.strings["test.hello"] = "你好 %s";
  assert.equal(VL.t("test.hello", "回退", "世界"), "你好 世界");
});

test("core: errText prefers known codes then message then fallback", () => {
  const { VL } = boot();
  assert.equal(VL.errText({ code: "RATE_LIMITED" }), "请求太快啦，休息一下再试 qwq");
  assert.equal(VL.errText({ code: "ROOM_FULL" }), "房间满了，稍后再来吧 :(");
  assert.equal(VL.errText({ code: "UNKNOWN", message: "自定义错误" }), "自定义错误");
  assert.equal(VL.errText(null), "出了点小问题");
});

test("core: api unwraps success envelopes and errors reject with code", async () => {
  const { env, VL } = boot();
  const calls = [];
  env.window.go = {
    main: {
      App: {
        GetThing: async (...args) => {
          calls.push(args);
          return JSON.stringify({ ok: true, data: { supported: false, mods: [] } });
        },
        Broken: async () => JSON.stringify({ ok: false, error: "ROOM_FULL", message: "满了" }),
        RawText: async () => "not json"
      }
    }
  };
  const data = await VL.api("GetThing", "ABC234");
  assert.deepEqual(JSON.parse(JSON.stringify(data)), { supported: false, mods: [] });
  assert.equal(data.data, undefined);
  assert.deepEqual(calls, [["ABC234"]]);

  await assert.rejects(() => VL.api("Broken"), (error) => {
    assert.equal(error.code, "ROOM_FULL");
    assert.equal(error.message, "满了");
    return true;
  });
  assert.equal(await VL.api("RawText"), "not json");
});

test("core: api rejects with NO_BACKEND when bridge method is missing", async () => {
  const { VL } = boot();
  await assert.rejects(() => VL.api("Nope"), (error) => {
    assert.equal(error.code, "NO_BACKEND");
    return true;
  });
});

test("core: debounce collapses rapid calls and preserves last arguments", async () => {
  const { VL } = boot();
  const calls = [];
  const fn = VL.debounce((value) => calls.push(value), 15);
  fn(1);
  fn(2);
  fn(3);
  assert.deepEqual(calls, []);
  await new Promise((resolve) => setTimeout(resolve, 30));
  assert.deepEqual(calls, [3]);
});

test("core: applyI18n updates text without removing icon children", () => {
  const { env, VL } = boot();
  VL.lang.strings["test.label"] = "新文案";
  const button = env.document.createElement("button");
  button.setAttribute("data-i18n", "test.label");
  const icon = env.document.createElement("span");
  button.appendChild(icon);
  const text = env.document.createElement("i");
  text.nodeType = 3;
  text.textContent = "旧文案";
  button.appendChild(text);
  env.document.body.appendChild(button);
  VL.applyI18n(env.document);
  assert.equal(text.textContent, "新文案");
  assert.equal(button.children[0], icon);
});

test("core: api calls surface bridge exceptions as BRIDGE_ERROR", async () => {
  const { env, VL } = boot();
  env.window.go = {
    main: {
      App: {
        Boom: async () => { throw new Error("boom"); }
      }
    }
  };
  await assert.rejects(() => VL.api("Boom"), (error) => {
    assert.equal(error.code, "BRIDGE_ERROR");
    assert.match(error.message, /boom/);
    return true;
  });
});

test("core: applyTheme only accepts light and dark", () => {
  const { env, VL } = boot();
  assert.equal(VL.applyTheme("dark"), "dark");
  assert.equal(env.document.documentElement.getAttribute("data-theme"), "dark");
  assert.equal(VL.applyTheme("weird"), "light");
  assert.equal(env.document.documentElement.getAttribute("data-theme"), "light");
});