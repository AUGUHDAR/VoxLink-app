/* VoxLink Tauri 2 compatibility bridge.
 * Loaded before core.js; exposes the Wails-shaped globals without importing npm.
 */
(function () {
  "use strict";

  if (window.__voxlinkTauriShimInstalled) return;
  window.__voxlinkTauriShimInstalled = true;

  var api = window.__TAURI__;
  var core = api && api.core;
  var eventApi = api && api.event;
  if (!core || typeof core.invoke !== "function") {
    throw new Error("VoxLink Tauri bridge unavailable");
  }

  var handlers = Object.create(null);
  var dropHandlers = Object.create(null);
  var ready = false;

  function call(method, args) {
    return core.invoke("bridge_call", { method: method, args: args || [] })
      .then(function (raw) {
        return typeof raw === "string" ? raw : JSON.stringify(raw);
      });
  }

  var App = new Proxy(Object.create(null), {
    get: function (_target, method) {
      if (typeof method !== "string" || method === "then") return undefined;
      return function () {
        var args = Array.prototype.slice.call(arguments);
        return call(method, args);
      };
    }
  });
  window.go = window.go || {};
  window.go.main = window.go.main || {};
  window.go.main.App = App;

  function parsePayload(payload) {
    return typeof payload === "string" ? JSON.parse(payload) : payload;
  }

  function register(map, event, callback) {
    if (typeof callback !== "function") return function () {};
    var key = "k" + Math.random().toString(36).slice(2);
    (map[event] || (map[event] = Object.create(null)))[key] = callback;
    return function () { delete (map[event] || {})[key]; };
  }

  function subscribe(map, event, callback) {
    if (typeof callback !== "function") return function () {};
    var key = "k" + Math.random().toString(36).slice(2);
    (map[event] || (map[event] = Object.create(null)))[key] = callback;
    var unlisten = null;
    if (eventApi && typeof eventApi.listen === "function") {
      unlisten = eventApi.listen(event, function (nativeEvent) {
        var payload = nativeEvent && nativeEvent.payload;
        var fn = (map[event] || {})[key];
        if (!fn) return;
        try { fn(payload); } catch (error) { console.error("event handler failed", event, error); }
      });
    }
    return function () {
      delete (map[event] || {})[key];
      if (unlisten && typeof unlisten.then === "function") unlisten.then(function (fn) { fn(); });
      else if (typeof unlisten === "function") unlisten();
    };
  }

  window.runtime = {
    EventsOn: function (event, callback) { return subscribe(handlers, event, callback); },
    EventsOff: function (event) {
      var current = handlers[event];
      if (current) Object.keys(current).forEach(function (key) { delete current[key]; });
      var drops = dropHandlers[event];
      if (drops) Object.keys(drops).forEach(function (key) { delete drops[key]; });
    },
    EventsOnce: function (event, callback) {
      var off = subscribe(handlers, event, function (payload) {
        off();
        callback(payload);
      });
      return off;
    },
    EventsEmit: function (event, payload) {
      var current = handlers[event];
      if (current) Object.keys(current).forEach(function (key) {
        try { current[key](payload); } catch (error) { console.error("event handler failed", event, error); }
      });
      return Promise.resolve();
    },
    OnFileDrop: function (callback, enable) {
      return register(dropHandlers, "voxlink:file-drop", function (x, y, paths) {
        if (enable === false) return;
        callback(Number(x) || 0, Number(y) || 0, paths || []);
      });
    },
    CanResolveFilePaths: function () { return true; },
    WindowMinimize: function () { return call("MinimizeWindow", []); },
    WindowToggleMaximize: function () { return call("ToggleMaximizeWindow", []); },
    WindowClose: function () { return call("CloseWindow", []); },
    Quit: function () { return call("QuitApp", []); }
  };

  var interval = setInterval(function () {
    if (!ready) return;
    clearInterval(interval);
    call("Ready", []);
  }, 50);

  subscribe(handlers, "voxlink:ready", function () { ready = true; });

  // Before the first drag event, discover the marked target. Wails dispatches
  // a native drop to the registered target; Tauri reports it window-wide.
  // Dispatch at the exact drop coordinates so unrelated pages never receive it.
  window.addEventListener("dragover", function (event) {
    event.preventDefault();
    var marker = document.elementFromPoint(event.clientX, event.clientY);
    while (marker && marker.nodeType === 1) {
      if (window.getComputedStyle(marker).getPropertyValue("--wails-drop-target").trim() === "drop") {
        dropHandlers.__target = marker;
        return;
      }
      marker = marker.parentElement;
    }
    dropHandlers.__target = null;
  }, true);

  var dropRequests = Object.create(null);

  subscribe(handlers, "voxlink:file-drop", function (rawPayload) {
    var payload = parsePayload(rawPayload || "{}");
    var target = dropHandlers.__target;
    delete dropHandlers.__target;
    if (!target) return;
    var requestId = "drop-" + Date.now() + "-" + Math.random().toString(36).slice(2);
    dropRequests[requestId] = payload;
    call("ResolveFileDropTarget", [{
      requestId: requestId,
      position: payload.position || {},
      paths: payload.paths || [],
      accepted: true
    }]);
  });

  subscribe(handlers, "voxlink:file-drop-target", function (rawPayload) {
    var payload = parsePayload(rawPayload || "{}");
    var requestId = payload.requestId;
    var original = dropRequests[requestId];
    if (!original) return;
    delete dropRequests[requestId];
    var accepted = payload.accepted === true;
    if (!accepted) return;
    var current = dropHandlers["voxlink:file-drop"];
    if (!current) return;
    Object.keys(current).forEach(function (key) {
      var position = original.position || {};
      current[key](Number(position.x) || 0, Number(position.y) || 0, original.paths || []);
    });
  });

  subscribe(handlers, "voxlink:window-close", function (payload) {
    var current = handlers["window-close"];
    if (current) Object.keys(current).forEach(function (key) {
      try { current[key](payload); } catch (error) { console.error("event handler failed", "window-close", error); }
    });
  });
})();
