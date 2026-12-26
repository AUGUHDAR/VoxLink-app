"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const {
  createWindowEnv, loadCore, loadModule, flush, deferred, FakeEvent
} = require("./frontend-test-harness");

const LIST_DATA = {
  unread: 2,
  tickets: [
    { id: "T-1", timeMs: 1700000000000, lastTimeMs: 1700000100000, hasUnread: true, replyCount: 1 },
    { id: "T-2", timeMs: 1700000200000, replyCount: 2 }
  ]
};

async function boot(handlers = {}) {
  const env = createWindowEnv();
  const VL = loadCore(env);
  VL.lang.setting = "zh_cn";
  const calls = [];
  const toasts = [];
  const pages = [];
  const langHooks = [];
  VL.toast = (msg, kind) => toasts.push({ msg, kind });
  VL.showPage = (p) => pages.push(p);
  VL.onLangChange = (fn) => langHooks.push(fn);
  env.window.confirm = () => true;
  const base = {
    TicketPoll: async () => JSON.parse(JSON.stringify(LIST_DATA)),
    TicketList: async () => JSON.parse(JSON.stringify(LIST_DATA)),
    TicketDetail: async (id) => ({
      id,
      time: 1700000000,
      description: "详情-" + id,
      attachments: [{ name: "a.log", size: 2048 }],
      messages: [
        { id: "m1", from: "user", text: "我的追问", time: 1700000010 },
        { id: "m2", from: "admin", text: "官方回复", time: 1700000020, attachments: [{ name: "b.txt", size: 512000 }] }
      ]
    }),
    TicketPickFiles: async () => ({ files: ["C:/tmp/x.log"] }),
    TicketSubmit: async () => ({ id: "T-9" }),
    TicketReply: async () => ({}),
    TicketRetract: async () => ({}),
    TicketDelete: async () => ({})
  };
  const merged = Object.assign({}, base, handlers);
  VL.api = async function (name, ...args) {
    calls.push({ name, args });
    const h = merged[name];
    if (!h) throw new Error("unexpected api " + name);
    return h(...args);
  };
  const notice = env.document.createElement("div");
  notice.id = "ticket-notice";
  notice.className = "hidden";
  env.document.body.appendChild(notice);
  env.document.byId.set("ticket-notice", notice);

  loadModule(env, "ticket.js");
  VL.initTicket();
  await flush(15);
  const q = (s) => VL.$(s);
  const shown = (el) => !!el && !el.classList.contains("hidden");
  return { env, VL, calls, toasts, pages, langHooks, q, shown };
}

function apiNames(calls) { return calls.map((c) => c.name); }

test("ticket: initial list renders rows, unread badge and detail view", async () => {
  const b = await boot();
  assert.equal(b.shown(b.q("#ticket-view-list")), true);
  assert.equal(b.shown(b.q("#ticket-view-detail")), false);
  assert.match(b.q("#ticket-list").innerHTML, /T-1/);
  assert.match(b.q("#ticket-list").innerHTML, /有新回复/);
  assert.match(b.q("#ticket-list").innerHTML, /2 条回复/);
  assert.equal(b.q("#ticket-empty").classList.contains("hidden"), true);
  assert.equal(b.q("#ticket-badge").textContent, "2");
  assert.equal(b.q("#ticket-badge").classList.contains("hidden"), false);

  const item = b.env.document.createElement("div");
  item.setAttribute("data-tid", "T-1");
  const span = b.env.document.createElement("span");
  item.appendChild(span);
  b.q("#ticket-list").appendChild(item);
  span.click();
  await flush(15);
  assert.equal(b.shown(b.q("#ticket-view-detail")), true);
  assert.match(b.q("#ticket-thread").innerHTML, /详情-T-1/);
  assert.match(b.q("#ticket-thread").innerHTML, /a\.log · 2\.0 KB/);
  assert.match(b.q("#ticket-thread").innerHTML, /官方回复/);
  assert.match(b.q("#ticket-thread").innerHTML, /b\.txt · 500\.0 KB/);
  assert.match(b.q("#ticket-thread").innerHTML, /ticket-msg-admin/);
  assert.match(b.q("#ticket-thread").innerHTML, /data-mid="m1"/);
  assert.doesNotMatch(b.q("#ticket-thread").innerHTML, /data-mid="m2"/);
  assert.ok(apiNames(b.calls).includes("TicketList"), "detail refreshes list");
});

test("ticket: empty list shows empty state and hides badge", async () => {
  const b = await boot({ TicketPoll: async () => ({ unread: 0, tickets: [] }) });
  assert.equal(b.q("#ticket-empty").classList.contains("hidden"), false);
  assert.equal(b.q("#ticket-list").innerHTML, "");
  assert.equal(b.q("#ticket-badge").classList.contains("hidden"), true);
});

test("ticket: new form validates, dedupes picked files and submits once", async () => {
  const gate = deferred();
  let submits = 0;
  const b = await boot({
    TicketPickFiles: async () => ({ files: ["C:/tmp/x.log", "C:/tmp/y.log"] }),
    TicketSubmit: async (p) => {
      submits++;
      b.calls.push({ name: "TicketSubmit-payload", args: [p] });
      await gate.promise;
      return { id: "T-9" };
    }
  });
  b.q("#ticket-new").click();
  assert.equal(b.shown(b.q("#ticket-view-new")), true);
  b.q("#ticket-submit").click();
  await flush(5);
  assert.ok(b.shown(b.q("#ticket-new-error")));
  assert.match(b.q("#ticket-new-error").textContent, /写点什么/);
  assert.equal(submits, 0);

  b.q("#ticket-pick").click();
  await flush(5);
  b.q("#ticket-pick").click();
  await flush(5);
  const picked = b.calls.find((c) => c.name === "TicketSubmit-payload");
  assert.equal(picked, undefined);
  assert.equal(b.q("#ticket-new-files").innerHTML.match(/class="chip\b/g).length, 2, "two chips after dedupe then re-render");

  b.q("#ticket-desc").value = "  我的问题  ";
  b.q("#ticket-submit").click();
  b.q("#ticket-submit").click();
  assert.equal(b.q("#ticket-submit").disabled, true);
  gate.resolve();
  await flush(20);
  assert.equal(submits, 1, "double click submits once");
  assert.equal(b.q("#ticket-submit").disabled, false);
  const payload = JSON.parse(b.calls.find((c) => c.name === "TicketSubmit-payload").args[0]);
  assert.equal(payload.description, "我的问题");
  assert.deepEqual(payload.files, ["C:/tmp/x.log", "C:/tmp/y.log"]);
  assert.equal(b.q("#ticket-desc").value, "");
  assert.equal(b.shown(b.q("#ticket-view-detail")), true);
  assert.match(b.q("#ticket-thread").innerHTML, /详情-T-9/);
  assert.match(b.toasts.at(-1).msg, /工单已提交：T-9/);
});

test("ticket: picker errors toast except DIALOG/NO_BACKEND", async () => {
  let mode = "err";
  const b = await boot({
    TicketPickFiles: async () => {
      if (mode === "err") throw { message: "权限不足" };
      if (mode === "dialog") { const e = new Error("x"); e.code = "DIALOG"; throw e; }
      const e = new Error("x"); e.code = "NO_BACKEND"; throw e;
    }
  });
  const before = b.toasts.length;
  b.q("#ticket-pick").click();
  await flush(5);
  assert.equal(b.toasts.length, before + 1);
  assert.equal(b.toasts.at(-1).kind, "error");
  mode = "dialog";
  b.q("#ticket-pick").click();
  await flush(5);
  assert.equal(b.toasts.length, before + 1);
  mode = "no";
  b.q("#ticket-pick").click();
  await flush(5);
  assert.equal(b.toasts.length, before + 1);
});

test("ticket: reply validates, sends once, resets and reloads detail", async () => {
  const gate = deferred();
  let replies = 0;
  const b = await boot({
    TicketReply: async (p) => {
      replies++;
      b.calls.push({ name: "TicketReply-payload", args: [p] });
      await gate.promise;
    }
  });
  const item = b.env.document.createElement("div");
  item.setAttribute("data-tid", "T-1");
  b.q("#ticket-list").appendChild(item);
  item.click();
  await flush(15);
  const detailCallsBefore = apiNames(b.calls).filter((n) => n === "TicketDetail").length;
  b.q("#ticket-reply-send").click();
  await flush(5);
  assert.match(b.q("#ticket-reply-error").textContent, /写点什么/);

  b.q("#ticket-reply-text").value = "  补充一下  ";
  b.q("#ticket-reply-pick").click();
  await flush(5);
  b.q("#ticket-reply-send").click();
  b.q("#ticket-reply-send").click();
  assert.equal(b.q("#ticket-reply-send").disabled, true);
  gate.resolve();
  await flush(20);
  assert.equal(replies, 1);
  const payload = JSON.parse(b.calls.find((c) => c.name === "TicketReply-payload").args[0]);
  assert.equal(payload.id, "T-1");
  assert.equal(payload.text, "补充一下");
  assert.deepEqual(payload.files, ["C:/tmp/x.log"]);
  assert.equal(b.q("#ticket-reply-text").value, "");
  assert.equal(b.q("#ticket-reply-send").disabled, false);
  assert.equal(apiNames(b.calls).filter((n) => n === "TicketDetail").length, detailCallsBefore + 1);
});

test("ticket: detail response race keeps newest ticket open", async () => {
  const pending = {};
  const b = await boot({
    TicketDetail: (id) => new Promise((resolve) => {
      pending[id] = () => resolve({
        id, time: 1700000000, description: "详情-" + id, attachments: [], messages: []
      });
    })
  });
  for (const id of ["T-1", "T-2"]) {
    const item = b.env.document.createElement("div");
    item.setAttribute("data-tid", id);
    b.q("#ticket-list").appendChild(item);
  }
  const items = b.q("#ticket-list").children.filter((c) => c.getAttribute("data-tid"));
  items[0].click();
  items[1].click();
  pending["T-2"]();
  await flush(10);
  assert.match(b.q("#ticket-thread").innerHTML, /详情-T-2/);
  pending["T-1"]();
  await flush(10);
  assert.match(b.q("#ticket-thread").innerHTML, /详情-T-2/, "stale T-1 must not overwrite");
  assert.doesNotMatch(b.q("#ticket-thread").innerHTML, /详情-T-1/);
  b.q("#ticket-reply-text").value = "回复给 B";
  b.q("#ticket-reply-send").click();
  await flush(15);
  const payload = JSON.parse(b.calls.find((c) => c.name === "TicketReply").args[0]);
  assert.equal(payload.id, "T-2");
});

test("ticket: going back ignores late detail and blocks stale reply", async () => {
  const gate = deferred();
  const replyGate = deferred();
  const b = await boot({
    TicketDetail: async (id) => {
      if (id === "T-SLOW") await gate.promise;
      return { id, time: 1700000000, description: "详情-" + id, attachments: [], messages: [] };
    },
    TicketReply: async () => { await replyGate.promise; }
  });
  const item = b.env.document.createElement("div");
  item.setAttribute("data-tid", "T-SLOW");
  b.q("#ticket-list").appendChild(item);
  item.click();
  await flush(5);
  b.q("#ticket-detail-back").click();
  gate.resolve();
  await flush(10);
  assert.equal(b.shown(b.q("#ticket-view-detail")), false);
  assert.doesNotMatch(b.q("#ticket-thread").innerHTML, /详情-T-SLOW/);
  b.q("#ticket-reply-send").click();
  await flush(5);
  assert.equal(apiNames(b.calls).includes("TicketReply"), false, "no current ticket after back");
  void replyGate;
});

test("ticket: reply finishing after switching tickets does not hijack draft", async () => {
  const replyGate = deferred();
  const b = await boot({
    TicketDetail: async (id) => ({
      id, time: 1700000000, description: "详情-" + id, attachments: [], messages: []
    }),
    TicketReply: async () => { await replyGate.promise; }
  });
  for (const id of ["T-1", "T-2"]) {
    const item = b.env.document.createElement("div");
    item.setAttribute("data-tid", id);
    b.q("#ticket-list").appendChild(item);
  }
  const items = b.q("#ticket-list").children.filter((c) => c.getAttribute("data-tid"));
  items[0].click();
  await flush(10);
  b.q("#ticket-reply-text").value = "给 T-1";
  b.q("#ticket-reply-send").click();
  b.q("#ticket-detail-back").click();
  items[1].click();
  await flush(10);
  b.q("#ticket-reply-text").value = "给 T-2 的草稿";
  const detailBefore = apiNames(b.calls).filter((n) => n === "TicketDetail").length;
  replyGate.resolve();
  await flush(10);
  assert.equal(apiNames(b.calls).filter((n) => n === "TicketDetail").length, detailBefore, "does not reload/hijack T-2");
  assert.equal(b.q("#ticket-reply-text").value, "给 T-2 的草稿");
  assert.match(b.q("#ticket-thread").innerHTML, /详情-T-2/);
});

test("ticket: retract confirmation, failure re-enable and reload", async () => {
  let confirmOk = false;
  let fail = false;
  const gate = deferred();
  const b = await boot({
    TicketRetract: async () => {
      if (fail) throw { message: "撤回失败" };
      await gate.promise;
    }
  });
  b.env.window.confirm = () => confirmOk;
  const item = b.env.document.createElement("div");
  item.setAttribute("data-tid", "T-1");
  b.q("#ticket-list").appendChild(item);
  item.click();
  await flush(15);
  const thread = b.q("#ticket-thread");
  assert.ok(thread.children.length > 0, "thread html parsed into children");
  const retract = b.env.document.createElement("button");
  retract.className = "ticket-msg-retract";
  retract.setAttribute("data-mid", "m1");
  thread.appendChild(retract);
  let confirmCount = 0;
  b.env.window.confirm = () => { confirmCount++; return confirmOk; };
  retract.click();
  await flush(5);
  assert.equal(confirmCount, 1);
  assert.equal(apiNames(b.calls).includes("TicketRetract"), false, "cancel does nothing");

  confirmOk = true;
  fail = true;
  retract.click();
  await flush(10);
  assert.equal(b.toasts.at(-1).kind, "error");
  assert.equal(b.toasts.at(-1).msg, "撤回失败");
  assert.equal(retract.disabled, false);

  fail = false;
  retract.click();
  await flush(5);
  assert.equal(retract.disabled, true);
  gate.resolve();
  await flush(15);
  const payload = JSON.parse(b.calls.find((c) => c.name === "TicketRetract").args[0]);
  assert.deepEqual(payload, { id: "T-1", msg: "m1" });
  assert.match(b.toasts.at(-1).msg, /已撤回/);
});

test("ticket: delete requires two clicks and navigates back on success", async () => {
  let fail = false;
  const b = await boot({
    TicketDelete: async () => { if (fail) throw { message: "删不掉" }; }
  });
  const item = b.env.document.createElement("div");
  item.setAttribute("data-tid", "T-1");
  b.q("#ticket-list").appendChild(item);
  item.click();
  await flush(15);
  fail = true;
  b.q("#ticket-delete").click();
  await flush(5);
  assert.equal(apiNames(b.calls).includes("TicketDelete"), false);
  assert.match(b.q("#ticket-delete").textContent, /再点一次/);
  b.q("#ticket-delete").click();
  await flush(10);
  assert.equal(apiNames(b.calls).filter((n) => n === "TicketDelete").length, 1);
  assert.equal(b.q("#ticket-delete").disabled, false);
  assert.match(b.q("#ticket-reply-error").textContent, /删不掉/);
  assert.equal(b.shown(b.q("#ticket-view-detail")), true);
  assert.doesNotMatch(b.q("#ticket-delete").textContent, /再点一次/);

  fail = false;
  b.q("#ticket-delete").click();
  await flush(5);
  b.q("#ticket-delete").click();
  await flush(15);
  assert.equal(apiNames(b.calls).filter((n) => n === "TicketDelete").length, 2);
  assert.equal(b.shown(b.q("#ticket-view-list")), true);
  assert.match(b.toasts.at(-1).msg, /已删除/);
  assert.deepEqual(b.calls.find((c) => c.name === "TicketDelete" && c.args[0] === "T-1").args, ["T-1"]);
  // current cleared: reply hidden cannot send
  b.q("#ticket-reply-text").value = "x";
  b.q("#ticket-reply-send").click();
  await flush(5);
  assert.equal(apiNames(b.calls).filter((n) => n === "TicketReply").length, 0);
});

test("ticket: refresh failure preserves badge and stale list response ignored", async () => {
  let pollMode = "ok";
  let gate = null;
  const b = await boot({
    TicketPoll: async () => {
      if (pollMode === "fail") throw { message: "网络中断" };
      if (pollMode === "slow") { await gate.promise; return { unread: 1, tickets: [{ id: "T-OLD", hasUnread: true }] }; }
      if (pollMode === "fast") return { unread: 4, tickets: [{ id: "T-B", hasUnread: true }] };
      return { unread: 3, tickets: [{ id: "T-A", hasUnread: true }] };
    }
  });
  assert.equal(b.q("#ticket-badge").textContent, "3");
  pollMode = "fail";
  b.q("#ticket-refresh").click();
  await flush(10);
  assert.equal(b.q("#ticket-badge").textContent, "3", "failure keeps previous badge");
  assert.match(b.q("#ticket-list").innerHTML, /T-A/);

  pollMode = "slow";
  gate = deferred();
  b.q("#ticket-refresh").click();
  await flush(5);
  pollMode = "fast";
  b.q("#ticket-refresh").click();
  await flush(10);
  assert.match(b.q("#ticket-list").innerHTML, /T-B/);
  gate.resolve();
  await flush(10);
  assert.match(b.q("#ticket-list").innerHTML, /T-B/, "stale poll ignored");
  assert.equal(b.q("#ticket-badge").textContent, "4");
});

test("ticket: language change rerenders last data without refetching", async () => {
  const b = await boot();
  const count = b.calls.length;
  b.VL.lang.strings["voxlink.app.ticket.has_reply"] = "NEW-REPLY";
  b.langHooks.forEach((fn) => fn());
  assert.equal(b.calls.length, count, "no extra API calls");
  assert.match(b.q("#ticket-list").innerHTML, /NEW-REPLY/);
  assert.equal(b.q("#ticket-badge").textContent, "2", "badge preserved");
});

test("ticket: boot notice shows unread, view jumps to ticket and hides", async () => {
  const b = await boot({ TicketPoll: async () => ({ unread: 3, tickets: [] }) });
  b.VL.checkTicketReplies();
  await flush(10);
  assert.equal(b.shown(b.q("#ticket-notice")), true);
  assert.match(b.q("#ticket-notice-sub").textContent, /3 个工单/);
  assert.equal(b.q("#ticket-badge").textContent, "3");

  // updateTicketBadge caps at 99+
  b.VL.updateTicketBadge(120);
  assert.equal(b.q("#ticket-badge").textContent, "99+");
  b.q("#ticket-notice-view").click();
  assert.equal(b.shown(b.q("#ticket-notice")), false);
  assert.deepEqual(b.pages, ["ticket"]);
  await flush(10);

  b.VL.checkTicketReplies();
  await flush(10);
  assert.equal(b.shown(b.q("#ticket-notice")), true);
  b.q("#ticket-notice-later").click();
  assert.equal(b.shown(b.q("#ticket-notice")), false);
});

test("ticket: boot notice quiet when no unread or poll fails", async () => {
  const b = await boot({
    TicketPoll: async () => { throw { message: "offline" }; }
  });
  b.VL.checkTicketReplies();
  await flush(10);
  assert.equal(b.shown(b.q("#ticket-notice")), false);
});

test("ticket: ticketBoot refreshes via poll", async () => {
  const b = await boot();
  const before = b.calls.length;
  b.VL.ticketBoot();
  await flush(10);
  assert.equal(b.calls[before].name, "TicketPoll");
});

test("ticket: error mapping prefers ticket codes over generic message", async () => {
  const b = await boot({ TicketDetail: async () => { throw { code: "TICKET_FORBIDDEN", message: "raw" }; } });
  const item = b.env.document.createElement("div");
  item.setAttribute("data-tid", "T-X");
  b.q("#ticket-list").appendChild(item);
  item.click();
  await flush(15);
  assert.match(b.q("#ticket-thread").innerHTML, /没有这条工单的查询凭证/);
  assert.doesNotMatch(b.q("#ticket-thread").innerHTML, /raw/);
});

test("ticket: clicking attachment × removes the file and re-renders remaining chips", async () => {
  const b = await boot({
    TicketPickFiles: async () => ({ files: ["C:/tmp/x.log", "C:/tmp/y.log"] })
  });
  b.q("#ticket-new").click();
  b.q("#ticket-pick").click();
  await flush(5);
  let box = b.q("#ticket-new-files");
  assert.equal(box.innerHTML.match(/ticket-chip-rm/g).length, 2);
  assert.match(box.innerHTML, /x\.log/);
  assert.match(box.innerHTML, /y\.log/);

  box.querySelector(".ticket-chip-rm").click();
  await flush(2);
  box = b.q("#ticket-new-files");
  assert.equal(box.innerHTML.match(/ticket-chip-rm/g).length, 1, "one chip remains after removing first");
  assert.doesNotMatch(box.innerHTML, /x\.log/);
  assert.match(box.innerHTML, /y\.log/);
  assert.equal(box.querySelector(".ticket-chip-rm").getAttribute("data-rm"), "0", "remaining index is renumbered");

  box.querySelector(".ticket-chip-rm").click();
  await flush(2);
  assert.equal(b.q("#ticket-new-files").innerHTML, "", "removing last file clears the chip list");
});
