/* ============================================================
 * VoxLink Mobile — mobile-shim.js
 *
 * 唯一职责：把桌面前端依赖的 Wails 运行时替换成 HTTP/WS，**不改任何业务代码**。
 *   window.go.main.App.<方法>(参数…) → POST /api/<方法>，返回 JSON 字符串（与 Wails 同契约）
 *   window.runtime.EventsOn(事件, cb)  → WS 帧分发
 *   window.runtime.WindowSetTitle 等     → 空实现
 *
 * 必须在所有 assets/js/*.js 之前加载：core.js 在文件顶层就会读 window.go。
 * ============================================================ */
(function () {
  "use strict";

  /* ---------- token：URL → sessionStorage → cookie ---------- */
  function readCookie(name) {
    var m = document.cookie.match(new RegExp("(?:^|;\\s*)" + name + "=([^;]*)"));
    return m ? decodeURIComponent(m[1]) : "";
  }

  var TOKEN = "";
  try {
    var qs = new URLSearchParams(location.search);
    TOKEN = qs.get("token") || sessionStorage.getItem("vl-token") || readCookie("vl_token") || "";
    if (TOKEN) {
      sessionStorage.setItem("vl-token", TOKEN);
      // cookie 是渲染器被回收重载后唯一的兜底（sessionStorage 不一定活下来）
      document.cookie = "vl_token=" + encodeURIComponent(TOKEN) +
        "; path=/; max-age=86400; SameSite=Strict";
    }
    if (qs.get("token")) {
      qs.delete("token");
      var rest = qs.toString();
      history.replaceState(null, "", location.pathname + (rest ? "?" + rest : "") + location.hash);
    }
  } catch (e) { /* 隐私模式：留空，请求会 401 */ }

  /* ---------- 方法调用：与 Wails 一样返回 "JSON 字符串" ---------- */
  var APP_METHODS = [
    "AutoUpdateOnBoot", "CheckUpdate", "CreateRoom", "DetectGamePort", "DetectMcPorts", "FeedbackSubmit",
    "GetCategories", "GetConnState", "GetLangPack", "GetModSyncSettings", "GetRoomMods", "GetSessionState",
    "GetSettings", "GetStun", "GetUpdateState", "InferInstanceFromDir", "JoinRoom",
    "LogInfo", "OpenLogDir", "ClearLogs", "SetLogDir",
    "LeaveRoom", "ListRooms", "LogUploadSetEnabled", "LogUploadStatus",
    "ModSyncBypass", "ModSyncCancelDownload", "ModSyncClearGate", "ModSyncDownload",
    "ModSyncDownloadState", "ModSyncGate", "ModSyncHostStatus", "ModSyncMarkSkipped",
    "ModSyncRebuild", "ModSyncTakePendingNote", "OpenInBrowser", "RelayList", "RelayStatus",
    "RememberUpdateChoice", "RoomInfo", "SaveModSyncSettings", "SaveSettings",
    "SendRoomUpdate", "StartUpdateDownload", "TicketDelete", "TicketDetail", "TicketList",
    "TicketPoll", "TicketReply", "TicketRetract", "TicketSubmit", "TicketViewed"
  ];

  // 单选/目录对话框走本机桥：桌面版是 Go 系统对话框，这里换 WebView 的文件选择与内置浏览器
  var DIALOG_METHODS = ["SelectDirectory", "SelectModsDir", "TicketPickFiles"];

  function apiURL(name) {
    return "/api/" + name + "?token=" + encodeURIComponent(TOKEN);
  }

  async function callMethod(name, args) {
    // 多参数调用（如 RememberUpdateChoice("later", version)）整组序列化传过去，
    // 只发 args[0] 会把后面的参数丢掉（后端按 [choice, version] 数组解析）。
    var body = args.length > 1
      ? JSON.stringify(Array.prototype.slice.call(args))
      : (args.length ? String(args[0]) : "{}");
    try {
      var res = await fetch(apiURL(name), {
        method: "POST",
        headers: { "Content-Type": "application/json", "X-VoxLink-Token": TOKEN },
        body: body
      });
      var text = await res.text();
      if (!res.ok && text === "") {
        throw new Error("HTTP " + res.status);
      }
      return text; // Wails 契约：返回 JSON 字符串，由 core.js 自己 JSON.parse
    } catch (e) {
      // 网络层error 也包成信封，让 core.js 的 VL.api 走统一错误分支
      return JSON.stringify({ ok: false, error: "NETWORK_ERROR", message: e.message || "网络错误" });
    }
  }

  function joinPath(parent, name) {
    return String(parent || "").replace(/[\\/]+$/, "") + "/" + name;
  }

  /* ---------- 目录选择：内置浏览器（FsList） ---------- */
  function pickDirWithBrowser() {
    return new Promise(function (resolve) {
      var picked = "";
      var denied = false;
      function browse(path) {
        fetch(apiURL("FsList"), {
          method: "POST",
          headers: { "Content-Type": "application/json", "X-VoxLink-Token": TOKEN },
          body: JSON.stringify({ path: path })
        }).then(function (r) { return r.json(); }).then(function (env) {
          if (env.ok === false) {
            if (!denied) {
              denied = true;
              VL.toast("目录不可访问，请检查存储权限后重试", "error");
            }
            resolve(JSON.stringify({ ok: true, data: { path: "" } }));
            return;
          }
          denied = false;
          render(env.data);
        }).catch(function () {
          resolve(JSON.stringify({ ok: true, data: { path: "" } }));
        });
      }
      function render(d) {
        var mask = document.createElement("div");
        mask.style.cssText = "position:fixed;inset:0;background:rgba(10,16,22,.5);z-index:9999;display:flex;align-items:flex-end";
        var sheet = document.createElement("div");
        sheet.style.cssText = "width:100%;max-height:80vh;overflow:auto;background:var(--card,#fff);border-radius:18px 18px 0 0;padding:16px";
        var title = document.createElement("div");
        title.textContent = "选择目录";
        title.style.cssText = "font-weight:700;font-size:16px;margin-bottom:8px";
        sheet.appendChild(title);
        var list = document.createElement("div");
        list.style.cssText = "border:1px solid var(--border,#ddd);border-radius:10px;overflow:auto;max-height:52vh";
        var roots = d.roots || [];
        var entries = d.entries || [];
        var rows = [];
        var browsingRoots = !d.path;
        if (browsingRoots) {
          roots.forEach(function (r) {
            var path = typeof r === "string" ? r : r.path;
            if (path) rows.push({ label: path, path: path });
          });
        } else {
          if (d.parent && d.parent !== d.path) rows.push({ label: "..", path: d.parent });
          entries.forEach(function (e) {
            if (e.isDir) rows.push({ label: e.name, path: e.path || joinPath(d.path, e.name) });
          });
        }
        rows.forEach(function (it) {
          var b = document.createElement("button");
          b.textContent = it.label;
          b.style.cssText = "display:block;width:100%;text-align:left;padding:12px;border:0;border-bottom:1px solid var(--border,#eee);background:none;font:inherit;cursor:pointer";
          b.onclick = function () { browse(it.path); };
          list.appendChild(b);
        });
        if (!rows.length) {
          var empty = document.createElement("div");
          empty.textContent = "（空目录）";
          empty.style.cssText = "padding:12px;color:var(--muted,#777)";
          list.appendChild(empty);
        }
        sheet.appendChild(list);
        var acts = document.createElement("div");
        acts.style.cssText = "display:flex;gap:8px;margin-top:14px";
        var pick = document.createElement("button");
        pick.textContent = "就选这个目录";
        pick.style.cssText = "flex:1;padding:11px;border:0;border-radius:10px;background:var(--accent,#3b6fd9);color:#fff;font:inherit;font-weight:600";
        pick.onclick = function () {
          if (d.path) picked = d.path;
          close();
          resolve(JSON.stringify({ ok: true, data: { path: picked } }));
        };
        var cancel = document.createElement("button");
        cancel.textContent = "取消";
        cancel.style.cssText = "flex:1;padding:11px;border:1px solid var(--border,#ddd);border-radius:10px;background:none;color:inherit;font:inherit";
        cancel.onclick = function () {
          close();
          resolve(JSON.stringify({ ok: true, data: { path: "" } }));
        };
        acts.appendChild(pick);
        acts.appendChild(cancel);
        sheet.appendChild(acts);
        mask.appendChild(sheet);
        document.body.appendChild(mask);
        function close() { if (mask.parentNode) mask.parentNode.removeChild(mask); }
      }
      browse("");
    });
  }

  /* ---------- 附件选择：WebView 原生文件选择 ---------- */
  function pickFilesWithInput() {
    return new Promise(function (resolve) {
      var input = document.createElement("input");
      input.type = "file";
      input.multiple = true;
      input.style.display = "none";
      document.body.appendChild(input);
      var settled = false;
      function done(files) {
        if (settled) return;
        settled = true;
        try { document.body.removeChild(input); } catch (e) { }
        // 逐个上传落盘，拿回本机路径交给后端（与桌面 Go 对话框返回绝对路径同语义）
      var paths = [];
      var failed = [];
      var i = 0;
      var selected = Array.prototype.slice.call(files || []);
        (function next() {
          if (i >= selected.length) {
            var data = { files: paths };
            var env = { ok: true, data: data };
            if (failed.length) {
              env = { ok: false, code: "ATTACHMENT_UPLOAD_FAILED",
                message: "以下附件保存失败：" + failed.join("、") + "。请重试或缩小附件。" };
            }
            resolve(JSON.stringify(env));
            return;
          }
          var file = selected[i++];
          uploadOne(file).then(function (p) {
            if (p) paths.push(p); else failed.push(file.name);
            next();
          });
        })();
      }
      input.onchange = function () { done(Array.prototype.slice.call(input.files || [])); };
      input.click();
    });
  }

  function uploadOne(file) {
    var fd = new FormData();
    fd.append("file", file, file.name);
    return fetch("/api/upload?token=" + encodeURIComponent(TOKEN), { method: "POST", body: fd })
      .then(function (r) { return r.json(); })
      .then(function (env) { return (env && env.ok && env.data && env.data.path) || ""; })
      .catch(function () { return ""; });
  }

  /* ---------- window.go.main.App ---------- */
  var App = {};
  APP_METHODS.forEach(function (name) {
    App[name] = function () {
      return callMethod(name, Array.prototype.slice.call(arguments));
    };
  });
  App.SelectModsDir = pickDirWithBrowser;
  App.SelectDirectory = pickDirWithBrowser;
  App.TicketPickFiles = pickFilesWithInput;
  App.ApplyUpdate = function () {
    return callMethod("ApplyUpdate", []).then(function (raw) {
      var envelope;
      try { envelope = JSON.parse(raw); } catch (e) { return raw; }
      if (envelope && envelope.ok === false) {
        var progress = document.getElementById("upd-progress");
        var text = document.getElementById("upd-progress-text");
        if (progress) progress.classList.remove("hidden");
        if (text) text.textContent = envelope.message || "安装失败，原版本已保留。请重试或稍后再试。";
        var now = document.getElementById("upd-now");
        if (now) now.disabled = false;
      } else if (envelope && envelope.ok === true && envelope.data &&
                 envelope.data.android) {
        // 安卓：Rust 已把校验通过的 APK 暂存到 filesDir/update，调起系统安装器
        var native = window.VoxLinkNative;
        if (native && typeof native.installUpdate === "function") {
          native.installUpdate(envelope.data.apkPath || "");
        } else {
          var p = document.getElementById("upd-progress");
          var t = document.getElementById("upd-progress-text");
          if (p) p.classList.remove("hidden");
          if (t) t.textContent = "当前环境无法调起系统安装器";
        }
      }
      return raw;
    });
  };
  App.OpenInBrowser = function (url) {
    try { window.open(String(url), "_blank"); } catch (e) { }
    return Promise.resolve("");
  };

  window.go = window.go || {};
  window.go.main = { App: App };

  /* ---------- window.runtime ---------- */
  var listeners = {};
  var ws = null;
  var backoff = 1000;

  function dispatch(name, payload) {
    if (name === "update:ready") showMobileUpdateReady();
    var list = listeners[name] || [];
    for (var i = 0; i < list.length; i++) {
      try { list[i](payload); } catch (e) { /* 单个订阅者异常不拖垮其他 */ }
    }
  }

  function connect() {
    if (!TOKEN) return;
    if (ws && (ws.readyState === 0 || ws.readyState === 1)) return;
    try {
      ws = new WebSocket((location.protocol === "https:" ? "wss://" : "ws://") +
        location.host + "/ws?token=" + encodeURIComponent(TOKEN));
    } catch (e) { schedule(); return; }
    ws.onopen = function () { backoff = 1000; };
    ws.onmessage = function (ev) {
      var frame;
      try { frame = JSON.parse(ev.data); } catch (e) { return; }
      if (frame && frame.event) dispatch(frame.event, frame.data);
    };
    ws.onclose = function () { schedule(); };
    ws.onerror = function () { try { ws.close(); } catch (e) { } };
  }
  function schedule() { setTimeout(connect, backoff); backoff = Math.min(backoff * 2, 8000); }

  window.runtime = {
    EventsOn: function (name, cb) {
      (listeners[name] = listeners[name] || []).push(cb);
      // 后端一旦有事件就分发；连接是全局单条，首次订阅时拉起
      connect();
    },
    EventsOff: function (name) { delete listeners[name]; },
    EventsEmit: function (name, data) { dispatch(name, data); },
    WindowSetTitle: function () { },
    WindowShow: function () { },
    WindowHide: function () { },
    Quit: function () { },
    BrowserOpenURL: function (u) { try { window.open(u, "_blank"); } catch (e) { } },
    ClipboardSetText: function (t) {
      try { navigator.clipboard.writeText(String(t)); } catch (e) { }
      return Promise.resolve(true);
    }
  };

  connect();

  // 回到前台：后台可能被系统冻结 WebSocket，立即重建连接，避免错过后续会话事件。
  function reconnectNow() {
    backoff = 1000;
    if (ws) {
      var old = ws;
      ws = null;
      old.onopen = null;
      old.onmessage = null;
      old.onclose = null;
      old.onerror = null;
      try { old.close(); } catch (e) { }
    }
    connect();
  }
  document.addEventListener("visibilitychange", function () {
    if (!document.hidden) reconnectNow();
  });
  window.addEventListener("focus", reconnectNow);

  /* ---------- 移动端文案纠正 ----------
   * 桌面的「把 mods 文件夹拖到这里」在触屏上没有对应手势（手机/平板无拖拽），
   * 照搬会让玩家对着输入框尝试拖拽后卡住。这里只改移动端文案，入口仍是同一个「浏览」按钮。
   * 覆盖发生在语言包读取之后（core.js 的 VL.t 每次查表，改写 strings 即可全局生效）。 */
  function patchMobileWording() {
    var tries = 0;
    var timer = setInterval(function () {
      tries++;
      if (tries > 40) { clearInterval(timer); return; }
      if (!window.VL || !VL.lang || !VL.lang.strings) return;
      var s = VL.lang.strings;
      if (!Object.keys(s).length) return;   // 等语言包就位
      s["voxlink.app.ms.dir_ph"] = "点右侧「浏览」选择 mods 文件夹，或直接输入路径";
      s["voxlink.app.ms.drop_hint"] = "松手即选中（本机不支持拖拽）";
      s["voxlink.app.settings.log_hint"] = "出问题时把这里的文件发出来就能定位。";
      clearInterval(timer);
    }, 150);
  }
  var mobileUpdateWatchTimer = null;
  function showMobileUpdateReady() {
    if (mobileUpdateWatchTimer) return;
    var tries = 0;
    mobileUpdateWatchTimer = setInterval(function () {
      tries++;
      if (tries > 60) {
        clearInterval(mobileUpdateWatchTimer);
        mobileUpdateWatchTimer = null;
        return;
      }
      var modal = document.getElementById("upd-modal");
      if (!modal || modal.classList.contains("hidden")) return;
      clearInterval(mobileUpdateWatchTimer);
      mobileUpdateWatchTimer = null;
      var progress = document.getElementById("upd-progress");
      var text = document.getElementById("upd-progress-text");
      if (progress) {
        progress.classList.remove("hidden");
        var fill = document.getElementById("upd-progress-fill");
        if (fill) fill.style.width = "100%";
      }
      if (text) text.textContent = "APK 已下载并校验完成，正在调起系统安装器…";
      var now = document.getElementById("upd-now");
      var later = document.getElementById("upd-later");
      if (now) {
        now.disabled = false;
        now.textContent = "安装 APK";
        now._voxlinkDownloadedUpdate = true;
      }
      if (later) {
        later.disabled = false;
        later.textContent = "稍后安装";
        later._voxlinkDownloadedUpdate = true;
      }
      // 玩家已经点过「更新」：下载校验完成后自动进入系统安装流程；取消后可再点按钮重试
      if (!window.__voxlinkMobileAutoInstall) {
        window.__voxlinkMobileAutoInstall = true;
        try { App.ApplyUpdate(); } catch (e) { /* 失败文案由 App.ApplyUpdate 展示 */ }
      }
    }, 100);
  }

  window.addEventListener("voxlink:update-downloaded", showMobileUpdateReady);

  patchMobileWording();

  /* ---------- 竖屏版式微调（纯排版，不动任何功能） ----------
   * 分类（select）与版本（JS 动态插入的 #lobby-version）都是"范围限定"类控件，
   * 按 UX 文档「同类控件同排等长」并成一行；来源是低频筛选，留在最后。
   * 只在移动端做包装，桌面 DOM 不受影响。 */
  function layoutLobbyToolbar() {
    var tries = 0;
    var timer = setInterval(function () {
      tries++;
      if (tries > 60) { clearInterval(timer); return; }
      var tb = document.querySelector("#page-lobby .toolbar");
      var cat = document.getElementById("lobby-category");
      var ver = document.getElementById("lobby-version");
      if (!tb || !cat || !ver) return;
      if (tb.querySelector(".toolbar-row-2")) { clearInterval(timer); return; }
      var row = document.createElement("div");
      row.className = "toolbar-row-2";
      cat.parentNode.insertBefore(row, cat);
      row.appendChild(cat);
      row.appendChild(ver);        // 版本框从原位置挪进来
      // 来源（低频）移到加载器之后：容器内顺序 = 加载器 → 来源
      var src = document.getElementById("lobby-source");
      var loaders = document.getElementById("lobby-loaders");
      if (src && loaders && loaders.parentNode === tb) {
        tb.insertBefore(src, loaders.nextSibling);
      }
      clearInterval(timer);
    }, 150);
  }
  layoutLobbyToolbar();

  /* ---------- 加载器筛选的滑动指示块 ----------
   * 桌面版 chip 是"选中的那一个变底色"，没有过渡也不贴合文字。
   * 移动端改成共享指示块：量取当前 active chip 的几何位置写进 .chip-indicator，
   * 由 CSS 的 transform/width 过渡负责动画；文字与指示块天生同宽同高，对齐问题不存在。
   * 只观察 class 变化，不改任何业务逻辑（点击仍由桌面 lobby.js 处理）。 */
  function setupChipIndicator() {
    var tries = 0;
    var timer = setInterval(function () {
      tries++;
      if (tries > 60) { clearInterval(timer); return; }
      var group = document.getElementById("lobby-loaders");
      if (!group) return;
      clearInterval(timer);
      syncIndicator(group);

      var ind = document.createElement("span");
      ind.className = "chip-indicator";
      group.insertBefore(ind, group.firstChild);

      function paints(nowAnimate) {
        // 首帧不要动画（避免从 0 宽度滑进来）
        if (!nowAnimate) ind.style.transition = "none";
        moveTo(ind, group);
        if (!nowAnimate) {
          // 强制一次重排后再恢复过渡
          void ind.offsetWidth;
          ind.style.transition = "";
        }
      }

      moveTo(ind, group);
      ind.classList.add("ready");

      // class 变化（桌面 JS 切 active）时重新量取
      var mo = new MutationObserver(function () { moveTo(ind, group); });
      Array.prototype.forEach.call(group.children, function (c) {
        if (c.classList && c.classList.contains("chip")) {
          mo.observe(c, { attributes: true, attributeFilter: ["class"] });
        }
      });
      // 屏幕旋转/字体变化后几何会变
      window.addEventListener("resize", function () { moveTo(ind, group); });
      window.addEventListener("orientationchange", function () {
        setTimeout(function () { moveToNoAnim(ind, group); }, 120);
      });
      // 语言切换会重写 chip 文案，宽度随之变化
      if (window.VL && VL.onLangChange) VL.onLangChange(function () { moveToNoAnim(ind, group); });

      function moveToNoAnim(el, g) {
        var prev = el.style.transition;
        el.style.transition = "none";
        moveTo(el, g);
        void el.offsetWidth;
        el.style.transition = prev;
      }
      void paints;
    }, 150);
  }

  // syncIndicator 防止重复插入
  function syncIndicator(group) {
    var old = group.querySelector(".chip-indicator");
    if (old) old.parentNode.removeChild(old);
  }

  // moveTo：把指示块移到当前 active chip 的位置
  // 用 getBoundingClientRect 差值：不依赖 offsetParent 链，滚动/嵌套都不会算错
  function moveTo(ind, group) {
    var active = group.querySelector(".chip.active");
    if (!active) { ind.style.opacity = "0"; ind.classList.remove("ready"); return; }
    var gRect = group.getBoundingClientRect();
    var aRect = active.getBoundingClientRect();
    ind.style.width = aRect.width + "px";
    ind.style.transform = "translateX(" + (aRect.left - gRect.left - group.clientLeft) + "px)";
    ind.style.opacity = "1";
    ind.classList.add("ready");
  }

  setupChipIndicator();

  /* 把追加卡片插到页头之后：直接 insertBefore(page.firstChild) 会跑到
   * <h1>设置</h1> 上面去，看起来像"这两个选项不属于本页"。 */
  function insertAfterPageHead(page, card) {
    var head = page.querySelector(".page-head");
    if (head && head.parentNode === page) {
      page.insertBefore(card, head.nextSibling);
    } else {
      page.appendChild(card);
    }
  }

  /* ---------- 设置页追加「悬浮窗」开关 ----------
   * 只追加一个卡片，不改动桌面设置页任何既有项（主题/语言/中继/必装检查/自动更新全保留）。
   * 悬挂理由：这是联机 App，玩家人在 MC 里；要切出游戏建房/看连接状态再切回来，
   * 启动器重载世界要好几十秒，等于功能不可用。悬浮窗是刚需入口，不是可选项装饰。 */
  function injectOverlayCard() {
    var n = window.VoxLinkNative;
    if (!n || typeof n.overlayAvailable !== "function") return;

    var tries = 0;
    var timer = setInterval(function () {
      tries++;
      if (tries > 60) { clearInterval(timer); return; }
      var page = document.getElementById("page-settings");
      if (!page) return;
      if (page.querySelector("#vl-overlay-card")) {
        clearInterval(timer);
        return;
      }
      var host = page.querySelector(".settings-card, .card, .section");
      if (!host) host = page;

      var card = document.createElement("div");
      card.id = "vl-overlay-card";
      card.className = host.className || "card";
      card.style.marginBottom = "16px";
      card.innerHTML =
        '<div class="vl-row" style="display:flex;align-items:center;justify-content:space-between;gap:12px;min-height:48px">' +
        '  <div style="min-width:0">' +
        '    <div style="font-weight:600">游戏内悬浮窗</div>' +
        '    <div id="vl-overlay-status" style="font-size:12px;color:var(--text-muted);margin-top:4px;line-height:1.5">' +
        '      在游戏画面上显示房号与连接状态；贴边细条 → 点一下变方形图标 → 再点展开，1 秒后自动收回细条' +
        '    </div>' +
        '  </div>' +
        '  <button id="vl-overlay-toggle" class="btn btn-ghost" style="flex:none;min-width:92px;min-height:48px">' +
        '  </button>' +
        '</div>';

      var btn = card.querySelector("#vl-overlay-toggle");
      function refreshOverlay() {
        var can = n.overlayAvailable();
        var running = can && n.overlayRunning();
        if (!can) btn.textContent = "去授权";
        else btn.textContent = running ? "关闭悬浮窗" : "开启悬浮窗";
        btn.disabled = false;
      }
      btn.addEventListener("click", function () {
        if (!n.overlayAvailable()) {
          n.overlayRequestPermission();
          btn.textContent = "授权后自动开启";
          return;
        }
        if (n.overlayRunning()) {
          n.overlayDisable();
          btn.textContent = "开启悬浮窗";
        } else {
          n.overlayEnable();
          btn.textContent = "关闭悬浮窗";
        }
      });
      document.addEventListener("visibilitychange", function () {
        if (!document.hidden) refreshOverlay();
      });
      window.addEventListener("focus", refreshOverlay);

      insertAfterPageHead(page, card);
      refreshOverlay();
      clearInterval(timer);
    }, 150);
  }
  /* ---------- 安卓存储权限入口：说明用途，状态变化即时反馈 ---------- */
  function injectStorageCard() {
    var nativeApi = window.VoxLinkNative;
    if (!nativeApi || typeof nativeApi.hasStorage !== "function") return;
    var tries = 0;
    var timer = setInterval(function () {
      tries++;
      if (tries > 60) { clearInterval(timer); return; }
      var page = document.getElementById("page-settings");
      if (!page) return;
      if (page.querySelector("#vl-storage-card")) { clearInterval(timer); return; }
      var host = page.querySelector(".settings-card, .card, .section") || page;
      var card = document.createElement("div");
      card.id = "vl-storage-card";
      card.className = host.className || "card";
      card.style.marginBottom = "16px";
      card.innerHTML =
        '<div class="vl-row" style="display:flex;align-items:center;justify-content:space-between;gap:12px;min-height:48px">' +
        '  <div style="min-width:0">' +
        '    <div style="font-weight:600">' + VL.t("voxlink.mobile.storage_title", "游戏文件访问权限") + '</div>' +
        '    <div id="vl-storage-status" role="status" aria-live="polite" style="font-size:14px;color:var(--text-muted);margin-top:4px;line-height:1.5"></div>' +
        '  </div>' +
        '  <button id="vl-storage-open" class="btn btn-ghost" style="flex:none;min-width:96px;min-height:48px"></button>' +
        '</div>';
      var button = card.querySelector("#vl-storage-open");
      var status = card.querySelector("#vl-storage-status");
      function refresh() {
        var granted = nativeApi.hasStorage();
        button.textContent = granted ? VL.t("voxlink.mobile.storage_granted", "已授权") : VL.t("voxlink.mobile.storage_btn", "去授权");
        button.disabled = granted;
        status.textContent = granted
          ? VL.t("voxlink.mobile.storage_ready", "已允许访问游戏目录，可浏览 mods 文件夹")
          : VL.t("voxlink.mobile.storage_missing", "未授权：可浏览游戏目录不可用；点右侧按钮前往系统设置");
      }
      button.addEventListener("click", function () {
        button.disabled = true;
        button.textContent = "请在系统设置中授权";
        if (typeof nativeApi.requestStorage === "function") nativeApi.requestStorage();
        else if (typeof nativeApi.openStorageSettings === "function") nativeApi.openStorageSettings();
      });
      document.addEventListener("visibilitychange", function () {
        if (!document.hidden) refresh();
      });
      window.addEventListener("focus", refresh);
      insertAfterPageHead(page, card);
      refresh();
      clearInterval(timer);
    }, 150);
  }
  injectStorageCard();

  injectOverlayCard();
})();
