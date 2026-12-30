(function () {
  "use strict";

  var logEl = document.getElementById("log-out");
  var micEl = document.getElementById("mic-out");
  var mediaPathEl = document.getElementById("media-path");
  var activeMicTestId = null;

  function show(label, value) {
    var text = typeof value === "string" ? value : JSON.stringify(value, null, 2);
    logEl.textContent = "[" + label + "]\n" + text;
  }

  function tauriCore() {
    if (!window.__TAURI__ || !window.__TAURI__.core) {
      throw new Error("Tauri bridge indisponivel");
    }
    return window.__TAURI__.core;
  }

  function invokeCmd(cmd, args) {
    return tauriCore()
      .invoke(cmd, args || {})
      .then(function (res) {
        show(cmd, res);
        return res;
      })
      .catch(function (err) {
        show(cmd + " ERROR", String(err));
      });
  }

  document.getElementById("btn-snapshot").addEventListener("click", function () {
    invokeCmd("get_snapshot");
  });

  document.getElementById("btn-config").addEventListener("click", function () {
    invokeCmd("get_config");
  });

  document.getElementById("btn-timeline").addEventListener("click", function () {
    var now = Date.now();
    invokeCmd("query_timeline", {
      query: {
        fromUtcMs: String(now - 7200000),
        toUtcMs: String(now + 60000),
        limit: 64
      }
    });
  });

  document.getElementById("btn-exports").addEventListener("click", function () {
    invokeCmd("list_exports", { limit: 20 });
  });

  document.getElementById("btn-windows").addEventListener("click", function () {
    invokeCmd("list_windows");
  });

  document.getElementById("btn-mic-start").addEventListener("click", function () {
    try {
      var core = tauriCore();
      var ch = new core.Channel();
      ch.onmessage = function (msg) {
        micEl.textContent = "mic: " + JSON.stringify(msg);
      };
      core
        .invoke("start_mic_test", {
          draftGain: 1.0,
          draftMuted: false,
          onLevel: ch
        })
        .then(function (res) {
          activeMicTestId = res && res.testId ? res.testId : null;
          show("start_mic_test", res);
        })
        .catch(function (err) {
          show("start_mic_test ERROR", String(err));
        });
    } catch (err) {
      show("start_mic_test ERROR", String(err));
    }
  });

  document.getElementById("btn-mic-stop").addEventListener("click", function () {
    invokeCmd("stop_mic_test", { testId: activeMicTestId }).then(function () {
      activeMicTestId = null;
      micEl.textContent = "mic: parado";
    });
  });

  document.getElementById("btn-tray").addEventListener("click", function () {
    invokeCmd("send_to_tray");
  });

  function probeMedia(method) {
    var path = mediaPathEl.value || "/v1/1/1/video/init.mp4";
    var url = "http://izanagi-media.localhost" + path;
    fetch(url, { method: method })
      .then(function (res) {
        return res.arrayBuffer().then(function (buf) {
          var headers = {};
          res.headers.forEach(function (v, k) {
            headers[k] = v;
          });
          show("izanagi-media " + method, {
            url: url,
            status: res.status,
            byteLength: buf.byteLength,
            headers: headers
          });
        });
      })
      .catch(function (err) {
        show("izanagi-media " + method + " ERROR", String(err));
      });
  }

  document.getElementById("btn-media-fetch").addEventListener("click", function () {
    probeMedia("GET");
  });

  document.getElementById("btn-media-options").addEventListener("click", function () {
    probeMedia("OPTIONS");
  });

  if (window.__TAURI__ && window.__TAURI__.event) {
    var events = [
      "capture-changed",
      "segment-sealed",
      "storage-changed",
      "export-progress",
      "export-finished",
      "config-changed",
      "diagnostic"
    ];
    events.forEach(function (name) {
      window.__TAURI__.event.listen(name, function (ev) {
        show("event:" + name, ev.payload);
      });
    });
  }
})();
