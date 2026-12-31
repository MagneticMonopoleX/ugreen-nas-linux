(function () {
  const ORIGIN = window.location.origin;
  if (!ORIGIN || !ORIGIN.startsWith("http://127.0.0.1:")) return;
  if (window.__UGREEN_LINUX_PRELOAD_DONE__) return;
  window.__UGREEN_LINUX_PRELOAD_DONE__ = true;

  window.proxyAppURL = ORIGIN;
  window.isClient = true;

  if (!window.process || typeof window.process !== "object") {
    window.process = {
      type: "renderer",
      platform: "win32",
      realPlatform: "linux",
      versions: { node: "22.12.0", electron: "43.2.0" },
      noAsar: true,
      env: {},
    };
  }

  function safeJson(val) {
    return JSON.parse(
      JSON.stringify(val, (_, v) => (typeof v === "bigint" ? Number(v) : v))
    );
  }

  function ipcSync(channel, args) {
    const xhr = new XMLHttpRequest();
    xhr.open("POST", ORIGIN + "/__ugreen_ipc__/sync", false);
    xhr.setRequestHeader("Content-Type", "application/json");
    xhr.send(JSON.stringify(safeJson({ channel, args })));
    if (xhr.status >= 200 && xhr.status < 300) {
      const parsed = JSON.parse(xhr.responseText || "{}");
      return parsed.value;
    }
    return null;
  }

  async function ipcAsync(endpoint, body) {
    const resp = await fetch(ORIGIN + endpoint, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(safeJson(body)),
    });
    return await resp.json();
  }

  const listeners = new Map();
  function dispatchLocalEvent(channel, payload) {
    const cbs = listeners.get(channel);
    if (!cbs) return;
    for (const cb of Array.from(cbs)) {
      try {
        cb({ sender: ipcRenderer }, payload);
      } catch (err) {
        console.error("[ugreen-tauri-preload] listener error:", err);
      }
    }
  }

  try {
    const es = new EventSource(ORIGIN + "/__ugreen_ipc__/events");
    es.onmessage = (ev) => {
      try {
        const msg = JSON.parse(ev.data);
        if (msg && msg.channel) {
          dispatchLocalEvent(msg.channel, msg.payload);
        }
      } catch (_) {}
    };
  } catch (err) {
    console.warn("[ugreen-tauri-preload] SSE unavailable:", err);
  }

  function normalizeOrigin(raw) {
    if (!raw || typeof raw !== "string") return "";
    try {
      return new URL(raw).origin;
    } catch (_) {
      return "";
    }
  }

  let activeNasOrigin = "";
  let syncthingPort = 8395;
  function getKnownNasOrigins() {
    const origins = new Set();
    if (activeNasOrigin) origins.add(activeNasOrigin);
    for (const key of ["coreConfig", "NASBaseUrlInfo"]) {
      try {
        const obj = JSON.parse(localStorage.getItem(key) || "null");
        const cand = obj && (obj.baseUrl || obj.url);
        const orig = normalizeOrigin(cand);
        if (orig) origins.add(orig);
      } catch (_) {}
    }
    return origins;
  }

  function encodeTargetOrigin(origin) {
    try {
      return btoa(origin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
    } catch (_) {
      return "";
    }
  }

  function rewriteNasUrl(raw) {
    if (typeof raw !== "string") return raw;
    if (
      !raw.startsWith("http://") &&
      !raw.startsWith("https://") &&
      !raw.startsWith("ws://") &&
      !raw.startsWith("wss://")
    ) {
      return raw;
    }
    try {
      const u = new URL(raw);
      const isWs = u.protocol === "ws:" || u.protocol === "wss:";
      if (
        !isWs &&
        (u.hostname === "127.0.0.1" || u.hostname === "localhost") &&
        Number(u.port || 0) === syncthingPort
      ) {
        return ORIGIN + "/__syncthing__" + u.pathname + u.search + u.hash;
      }
      const httpOrigin = isWs
        ? (u.protocol === "wss:" ? "https://" : "http://") + u.host
        : u.origin;
      if (httpOrigin === ORIGIN) return raw;
      if (getKnownNasOrigins().has(httpOrigin)) {
        const targetOrigin = isWs ? ORIGIN.replace(/^http/, "ws") : ORIGIN;
        return targetOrigin + u.pathname + u.search + u.hash;
      }
      // Proxy new local IP, discovered NAS, or domain:port probes before setBaseUrl() updates activeNasOrigin.
      if (
        !isWs &&
        (u.pathname.startsWith("/ugreen/") || u.pathname.startsWith("/desktop/"))
      ) {
        const encoded = encodeTargetOrigin(httpOrigin);
        if (encoded) {
          return ORIGIN + "/__ugreen_target__/" + encoded + u.pathname + u.search + u.hash;
        }
      }
    } catch (_) {}
    return raw;
  }

  function installProxyUrlHooks() {
    const origFetch = window.fetch;
    if (typeof origFetch === "function") {
      window.fetch = function (input, init) {
        if (typeof input === "string") {
          input = rewriteNasUrl(input);
        } else if (typeof URL !== "undefined" && input instanceof URL) {
          input = rewriteNasUrl(input.href);
        } else if (typeof Request !== "undefined" && input instanceof Request) {
          const rw = rewriteNasUrl(input.url);
          if (rw !== input.url) {
            try {
              input = new Request(rw, input);
            } catch (_) {}
          }
        }
        return origFetch.call(this, input, init);
      };
    }

    if (window.XMLHttpRequest && XMLHttpRequest.prototype.open) {
      const origOpen = XMLHttpRequest.prototype.open;
      XMLHttpRequest.prototype.open = function (method, url, ...rest) {
        if (typeof url === "string") {
          url = rewriteNasUrl(url);
        } else if (url && typeof url.href === "string") {
          url = rewriteNasUrl(url.href);
        }
        return origOpen.call(this, method, url, ...rest);
      };
    }

    const origImgSrcMap = typeof WeakMap !== "undefined" ? new WeakMap() : null;
    function setRewrittenImgSrc(el, rawVal) {
      if (typeof rawVal !== "string") return rawVal;
      const rw = rewriteNasUrl(rawVal);
      if (origImgSrcMap && typeof HTMLImageElement !== "undefined" && el instanceof HTMLImageElement) {
        if (rw !== rawVal) origImgSrcMap.set(el, rawVal);
        else origImgSrcMap.delete(el);
      }
      return rw;
    }

    if (typeof Element !== "undefined" && Element.prototype.setAttribute) {
      const origSetAttr = Element.prototype.setAttribute;
      Element.prototype.setAttribute = function (name, val) {
        if (typeof name === "string" && name.toLowerCase() === "src" && typeof val === "string") {
          val = setRewrittenImgSrc(this, val);
        }
        return origSetAttr.call(this, name, val);
      };
    }

    if (typeof Element !== "undefined" && Element.prototype.getAttribute) {
      const origGetAttr = Element.prototype.getAttribute;
      Element.prototype.getAttribute = function (name) {
        const res = origGetAttr.call(this, name);
        if (origImgSrcMap && typeof name === "string" && name.toLowerCase() === "src") {
          const orig = origImgSrcMap.get(this);
          if (orig && res === rewriteNasUrl(orig)) return orig;
        }
        return res;
      };
    }

    for (const Ctor of [
      typeof HTMLImageElement !== "undefined" ? HTMLImageElement : null,
      typeof HTMLMediaElement !== "undefined" ? HTMLMediaElement : null,
      typeof HTMLSourceElement !== "undefined" ? HTMLSourceElement : null,
      typeof HTMLIFrameElement !== "undefined" ? HTMLIFrameElement : null,
      typeof HTMLScriptElement !== "undefined" ? HTMLScriptElement : null,
    ]) {
      if (!Ctor || !Ctor.prototype) continue;
      const desc = Object.getOwnPropertyDescriptor(Ctor.prototype, "src");
      if (desc && desc.set && desc.configurable) {
        const isImgCtor = typeof HTMLImageElement !== "undefined" && Ctor === HTMLImageElement;
        Object.defineProperty(Ctor.prototype, "src", {
          configurable: true,
          enumerable: desc.enumerable,
          get() {
            const actual = desc.get.call(this);
            if (isImgCtor && origImgSrcMap) {
              const orig = origImgSrcMap.get(this);
              if (orig && actual === rewriteNasUrl(orig)) return orig;
            }
            return actual;
          },
          set(v) {
            return desc.set.call(this, typeof v === "string" ? setRewrittenImgSrc(this, v) : v);
          },
        });
      }
    }

    if (typeof HTMLImageElement !== "undefined" && HTMLImageElement.prototype) {
      const curDesc = Object.getOwnPropertyDescriptor(HTMLImageElement.prototype, "currentSrc");
      if (curDesc && curDesc.get && curDesc.configurable) {
        Object.defineProperty(HTMLImageElement.prototype, "currentSrc", {
          configurable: true,
          enumerable: curDesc.enumerable,
          get() {
            const actual = curDesc.get.call(this);
            if (origImgSrcMap) {
              const orig = origImgSrcMap.get(this);
              if (orig && actual && actual === rewriteNasUrl(orig)) return orig;
            }
            return actual;
          },
        });
      }
    }

    if (typeof window.WebSocket === "function") {
      const OrigWS = window.WebSocket;
      const WrappedWS = function (url, protocols) {
        const rw = typeof url === "string" ? rewriteNasUrl(url) : url;
        return arguments.length > 1 ? new OrigWS(rw, protocols) : new OrigWS(rw);
      };
      WrappedWS.prototype = OrigWS.prototype;
      WrappedWS.CONNECTING = OrigWS.CONNECTING;
      WrappedWS.OPEN = OrigWS.OPEN;
      WrappedWS.CLOSING = OrigWS.CLOSING;
      WrappedWS.CLOSED = OrigWS.CLOSED;
      window.WebSocket = WrappedWS;
    }

    const origWindowOpen = typeof window.open === "function" ? window.open.bind(window) : null;
    window.open = function (url, target, features) {
      const s = url == null ? "" : String(url);
      if (target === "_self" && s) {
        window.location.href = rewriteNasUrl(s);
        return window;
      }
      if (/^https?:\/\//i.test(s)) {
        ipcAsync("/__ugreen_ipc__/shell", { action: "openExternal", target: s }).catch(() => {});
        return {
          closed: false,
          location: { href: s },
          focus() {},
          close() {},
        };
      }
      return origWindowOpen ? origWindowOpen(url, target, features) : null;
    };
  }

  activeNasOrigin = normalizeOrigin(ipcSync("system", ["getUpstreamUrl"]));
  syncthingPort = Number(ipcSync("system", ["getSyncthingPort"])) || 8395;
  installProxyUrlHooks();

  const ipcRenderer = {
    on(channel, cb) {
      if (typeof cb !== "function") return;
      if (!listeners.has(channel)) listeners.set(channel, new Set());
      listeners.get(channel).add(cb);
    },
    off(channel, cb) {
      const cbs = listeners.get(channel);
      if (cbs) cbs.delete(cb);
    },
    removeListener(channel, cb) {
      this.off(channel, cb);
    },
    removeAllListeners(channel) {
      if (channel) listeners.delete(channel);
      else listeners.clear();
    },
    send(channel, ...args) {
      if (
        channel === "system" &&
        (args[0] === "nasProxy" || args[0] === "hostChange") &&
        typeof args[1] === "string"
      ) {
        const orig = normalizeOrigin(args[1]);
        if (orig) activeNasOrigin = orig;
      }
      if (channel === "system" && args[0] === "download" && args[1] && typeof args[1] === "object") {
        const dl = args[1];
        const rawUrl = typeof dl.url === "string" ? dl.url : "";
        if (rawUrl.startsWith("blob:") || rawUrl.startsWith("data:")) {
          const fname = String(dl.filename || "export.bin").replace(/[/\\]/g, "_") || "export.bin";
          const dir = String(dl.path || "");
          const dest = dir ? posixPath.join(dir, fname) : fname;
          fetch(rawUrl)
            .then((r) => r.arrayBuffer())
            .then((buf) => fsShim.promises.writeFile(dest, new Uint8Array(buf)))
            .then(() => {
              dispatchLocalEvent("system", {
                action: "downloadTask",
                data: { state: "completed", url: rawUrl, savePath: dest },
              });
            })
            .catch((err) => {
              console.error("[ugreen-tauri-preload] blob/data download failed:", err);
              dispatchLocalEvent("system", {
                action: "downloadTask",
                data: { state: "interrupted", url: rawUrl, error: String(err) },
              });
            });
          return;
        }
        const enriched = { ...dl, cookie: dl.cookie || (typeof document !== "undefined" ? document.cookie || "" : "") };
        ipcAsync("/__ugreen_ipc__/send", { channel, args: ["download", enriched] }).catch(() => {});
        return;
      }
      ipcAsync("/__ugreen_ipc__/send", { channel, args }).catch(() => {});
    },
    sendSync(channel, ...args) {
      return ipcSync(channel, args);
    },
    async invoke(channel, ...args) {
      if (
        channel === "system" &&
        (args[0] === "nasProxy" || args[0] === "hostChange") &&
        typeof args[1] === "string"
      ) {
        const orig = normalizeOrigin(args[1]);
        if (orig) activeNasOrigin = orig;
      }
      const res = await ipcAsync("/__ugreen_ipc__/invoke", { channel, args });
      return res.value;
    },
  };

  function makePosixBuffer(b64) {
    const bin = atob(b64);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    bytes.toString = function (encoding) {
      if (encoding === "base64") return b64;
      return new TextDecoder().decode(bytes);
    };
    return bytes;
  }

  if (typeof window.Buffer === "undefined") {
    const decodeB64 = (s) => {
      const bin = atob(String(s || ""));
      const out = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
      return out;
    };
    const BufferPolyfill = {
      alloc(size = 0, fill = 0) {
        const b = new Uint8Array(Math.max(0, Number(size) || 0));
        if (fill) b.fill(Number(fill) & 0xff);
        return b;
      },
      from(input, encoding = "utf8") {
        if (typeof input === "string") {
          if (encoding === "base64") return decodeB64(input);
          return new TextEncoder().encode(input);
        }
        if (input instanceof ArrayBuffer) return new Uint8Array(input);
        if (ArrayBuffer.isView(input)) return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
        return new Uint8Array(input || 0);
      },
      isBuffer(obj) {
        return obj instanceof Uint8Array;
      },
      concat(list) {
        const parts = (Array.isArray(list) ? list : []).map((p) => BufferPolyfill.from(p));
        const total = parts.reduce((acc, p) => acc + p.length, 0);
        const out = new Uint8Array(total);
        let off = 0;
        for (const p of parts) {
          out.set(p, off);
          off += p.length;
        }
        return out;
      },
      byteLength(input) {
        if (typeof input === "string") return new TextEncoder().encode(input).length;
        return input && typeof input.byteLength === "number" ? input.byteLength : 0;
      },
    };
    window.Buffer = BufferPolyfill;
    globalThis.Buffer = BufferPolyfill;
  }

  const posixPath = {
    sep: "/",
    delimiter: ":",
    join(...parts) {
      return parts
        .filter((p) => typeof p === "string" && p.length > 0)
        .join("/")
        .replace(/\/+/g, "/");
    },
    dirname(p) {
      if (!p) return ".";
      const idx = p.lastIndexOf("/");
      if (idx < 0) return ".";
      if (idx === 0) return "/";
      return p.slice(0, idx);
    },
    basename(p, ext) {
      if (!p) return "";
      const base = p.slice(p.lastIndexOf("/") + 1);
      return ext && base.endsWith(ext) ? base.slice(0, -ext.length) : base;
    },
    extname(p) {
      const base = this.basename(p);
      const idx = base.lastIndexOf(".");
      return idx > 0 ? base.slice(idx) : "";
    },
    resolve(...parts) {
      return this.join(...parts);
    },
    normalize(p) {
      return (p || ".").replace(/\/+/g, "/");
    },
    relative(from, to) {
      const norm = (s) =>
        String(s || "")
          .replace(/\\/g, "/")
          .split("/")
          .filter((x) => x && x !== ".");
      const f = norm(from);
      const t = norm(to);
      let i = 0;
      while (i < f.length && i < t.length && f[i] === t[i]) i++;
      const ups = new Array(f.length - i).fill("..");
      return ups.concat(t.slice(i)).join("/");
    },
    parse(p) {
      const s = String(p || "");
      const dir = this.dirname(s);
      const base = this.basename(s);
      const ext = this.extname(base);
      const name = ext ? base.slice(0, -ext.length) : base;
      return { root: s.startsWith("/") ? "/" : "", dir, base, ext, name };
    },
    format(obj) {
      if (!obj || typeof obj !== "object") return "";
      const dir = obj.dir || obj.root || "";
      const base = obj.base || `${obj.name || ""}${obj.ext || ""}`;
      if (!dir) return base;
      return dir.endsWith("/") ? `${dir}${base}` : `${dir}/${base}`;
    },
  };
  posixPath.posix = posixPath;

  function syncFs(op, payload) {
    const xhr = new XMLHttpRequest();
    xhr.open("POST", ORIGIN + "/__ugreen_ipc__/fs", false);
    xhr.setRequestHeader("Content-Type", "application/json");
    xhr.send(JSON.stringify({ op, ...payload }));
    return JSON.parse(xhr.responseText || "{}");
  }

  function toBase64(data) {
    if (typeof data === "string") {
      return btoa(unescape(encodeURIComponent(data)));
    }
    const view =
      data instanceof ArrayBuffer
        ? new Uint8Array(data)
        : ArrayBuffer.isView(data)
          ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
          : data;
    if (view && typeof view.length === "number") {
      let bin = "";
      for (let i = 0; i < view.length; i++) bin += String.fromCharCode(view[i]);
      return btoa(bin);
    }
    return "";
  }

  function makeStatObj(v) {
    return {
      ...v,
      isFile: () => Boolean(v.isFile),
      isDirectory: () => Boolean(v.isDirectory),
    };
  }

  function splitOptsAndCb(optsOrCb, maybeCb) {
    if (typeof optsOrCb === "function") return [{}, optsOrCb];
    return [optsOrCb && typeof optsOrCb === "object" ? optsOrCb : {}, maybeCb];
  }

  const fsShim = {
    constants: { F_OK: 0, R_OK: 4, W_OK: 2, X_OK: 1, S_IXUSR: 0o100 },
    existsSync(p) {
      return Boolean(syncFs("existsSync", { path: p }).value);
    },
    accessSync(p, mode) {
      const res = syncFs("access", { path: p, mode: typeof mode === "number" ? mode : 4 });
      if (!res.ok) throw new Error(res.error || "EACCES");
    },
    access(p, modeOrCb, cb) {
      const mode = typeof modeOrCb === "number" ? modeOrCb : 4;
      const fn = typeof modeOrCb === "function" ? modeOrCb : cb;
      ipcAsync("/__ugreen_ipc__/fs", { op: "access", path: p, mode })
        .then((res) => fn && fn(res.ok ? null : new Error(res.error || "EACCES")))
        .catch((err) => fn && fn(err));
    },
    readdirSync(p) {
      const res = syncFs("readdir", { path: p });
      if (!res.ok) throw new Error(res.error || "ENOENT");
      return Array.isArray(res.value) ? res.value : [];
    },
    readdir(p, optsOrCb, cb) {
      const [, fn] = splitOptsAndCb(optsOrCb, cb);
      ipcAsync("/__ugreen_ipc__/fs", { op: "readdir", path: p })
        .then((res) => {
          if (!res.ok) return fn && fn(new Error(res.error || "ENOENT"));
          fn && fn(null, Array.isArray(res.value) ? res.value : []);
        })
        .catch((err) => fn && fn(err));
    },
    statSync(p) {
      const res = syncFs("stat", { path: p });
      if (!res.ok) throw new Error(res.error || "ENOENT");
      return makeStatObj(res.value);
    },
    lstatSync(p) {
      return this.statSync(p);
    },
    stat(p, optsOrCb, cb) {
      const [, fn] = splitOptsAndCb(optsOrCb, cb);
      ipcAsync("/__ugreen_ipc__/fs", { op: "stat", path: p })
        .then((res) => {
          if (!res.ok) return fn && fn(new Error(res.error || "ENOENT"));
          fn && fn(null, makeStatObj(res.value));
        })
        .catch((err) => fn && fn(err));
    },
    mkdirSync(p, opts) {
      const recursive = Boolean(opts && typeof opts === "object" ? opts.recursive : true);
      const res = syncFs("mkdir", { path: p, recursive });
      if (!res.ok) throw new Error(res.error || "EACCES");
    },
    mkdir(p, optsOrCb, cb) {
      const [opts, fn] = splitOptsAndCb(optsOrCb, cb);
      const recursive = opts.recursive !== false;
      ipcAsync("/__ugreen_ipc__/fs", { op: "mkdir", path: p, recursive })
        .then((res) => fn && fn(res.ok ? null : new Error(res.error || "EACCES")))
        .catch((err) => fn && fn(err));
    },
    rmSync(p, opts) {
      const recursive = Boolean(opts && typeof opts === "object" && opts.recursive);
      const res = syncFs("rm", { path: p, recursive });
      if (!res.ok) throw new Error(res.error || "EACCES");
    },
    rm(p, optsOrCb, cb) {
      const [opts, fn] = splitOptsAndCb(optsOrCb, cb);
      const recursive = Boolean(opts.recursive);
      ipcAsync("/__ugreen_ipc__/fs", { op: "rm", path: p, recursive })
        .then((res) => fn && fn(res.ok ? null : new Error(res.error || "EACCES")))
        .catch((err) => fn && fn(err));
    },
    rmdirSync(p, opts) {
      const recursive = Boolean(opts && typeof opts === "object" && opts.recursive);
      const res = syncFs("rmdir", { path: p, recursive });
      if (!res.ok) throw new Error(res.error || "EACCES");
    },
    rmdir(p, optsOrCb, cb) {
      const [opts, fn] = splitOptsAndCb(optsOrCb, cb);
      const recursive = Boolean(opts.recursive);
      ipcAsync("/__ugreen_ipc__/fs", { op: "rmdir", path: p, recursive })
        .then((res) => fn && fn(res.ok ? null : new Error(res.error || "EACCES")))
        .catch((err) => fn && fn(err));
    },
    readFile(p, optsOrCb, cb) {
      const [, fn] = splitOptsAndCb(optsOrCb, cb);
      ipcAsync("/__ugreen_ipc__/fs", { op: "readFile", path: p })
        .then((res) => {
          if (!res.ok) return fn && fn(new Error(res.error || "Read error"));
          fn && fn(null, makePosixBuffer(res.base64));
        })
        .catch((err) => fn && fn(err));
    },
    writeFileSync(p, data) {
      const res = syncFs("writeFile", { path: p, base64: toBase64(data) });
      if (!res.ok) throw new Error(res.error || "EACCES");
    },
    writeFile(p, data, encOrOptsOrCb, cb) {
      const fn = typeof encOrOptsOrCb === "function" ? encOrOptsOrCb : cb;
      ipcAsync("/__ugreen_ipc__/fs", { op: "writeFile", path: p, base64: toBase64(data) })
        .then((res) => fn && fn(res.ok ? null : new Error(res.error || "EACCES")))
        .catch((err) => fn && fn(err));
    },
    unlinkSync(p) {
      const res = syncFs("unlink", { path: p });
      if (!res.ok) throw new Error(res.error || "EACCES");
    },
    unlink(p, cb) {
      ipcAsync("/__ugreen_ipc__/transfer/delete", { path: p })
        .then((res) => cb && cb(res.ok ? null : new Error("unlink failed")))
        .catch((err) => cb && cb(err));
    },
    readlinkSync(p) {
      const res = syncFs("readlink", { path: p });
      if (!res.ok) throw new Error(res.error || "EINVAL");
      return res.value || "";
    },
    readlink(p, optsOrCb, cb) {
      const [, fn] = splitOptsAndCb(optsOrCb, cb);
      ipcAsync("/__ugreen_ipc__/fs", { op: "readlink", path: p })
        .then((res) => {
          if (!res.ok) return fn && fn(new Error(res.error || "EINVAL"));
          fn && fn(null, res.value || "");
        })
        .catch((err) => fn && fn(err));
    },
    rename(oldP, newP, cb) {
      ipcAsync("/__ugreen_ipc__/fs", { op: "rename", path: oldP, newPath: newP })
        .then((res) => cb && cb(res.ok ? null : new Error(res.error || "rename failed")))
        .catch((err) => cb && cb(err));
    },
    chmod(p, mode, cb) {
      ipcAsync("/__ugreen_ipc__/fs", { op: "chmod", path: p, mode: Number(mode) || 0o755 })
        .then((res) => cb && cb(res.ok ? null : new Error(res.error || "chmod failed")))
        .catch((err) => cb && cb(err));
    },
    promises: {
      async mkdir(p, opts) {
        const recursive = !opts || opts.recursive !== false;
        const res = await ipcAsync("/__ugreen_ipc__/fs", { op: "mkdir", path: p, recursive });
        if (!res.ok) throw new Error(res.error || "EACCES");
      },
      async stat(p) {
        const res = await ipcAsync("/__ugreen_ipc__/fs", { op: "stat", path: p });
        if (!res.ok) throw new Error(res.error || "ENOENT");
        return makeStatObj(res.value);
      },
      async access(p, mode) {
        const res = await ipcAsync("/__ugreen_ipc__/fs", {
          op: "access",
          path: p,
          mode: typeof mode === "number" ? mode : 4,
        });
        if (!res.ok) throw new Error(res.error || "EACCES");
      },
      async readdir(p) {
        const res = await ipcAsync("/__ugreen_ipc__/fs", { op: "readdir", path: p });
        if (!res.ok) throw new Error(res.error || "ENOENT");
        return Array.isArray(res.value) ? res.value : [];
      },
      async rm(p, opts) {
        const res = await ipcAsync("/__ugreen_ipc__/fs", {
          op: "rm",
          path: p,
          recursive: Boolean(opts && opts.recursive),
        });
        if (!res.ok) throw new Error(res.error || "EACCES");
      },
      async unlink(p) {
        const res = await ipcAsync("/__ugreen_ipc__/fs", { op: "unlink", path: p });
        if (!res.ok) throw new Error(res.error || "EACCES");
      },
      async writeFile(p, data) {
        const res = await ipcAsync("/__ugreen_ipc__/fs", {
          op: "writeFile",
          path: p,
          base64: toBase64(data),
        });
        if (!res.ok) throw new Error(res.error || "EACCES");
      },
      async rename(oldP, newP) {
        const res = await ipcAsync("/__ugreen_ipc__/fs", {
          op: "rename",
          path: oldP,
          newPath: newP,
        });
        if (!res.ok) throw new Error(res.error || "rename failed");
      },
      async truncate(p, len = 0) {
        const res = await ipcAsync("/__ugreen_ipc__/fs", {
          op: "truncate",
          path: p,
          len: Number(len) || 0,
        });
        if (!res.ok) throw new Error(res.error || "truncate failed");
      },
      async utimes(p, atime, mtime) {
        const mSec = mtime instanceof Date ? mtime.getTime() / 1000 : Number(mtime);
        await ipcAsync("/__ugreen_ipc__/fs", { op: "utimes", path: p, mtime: mSec });
      },
    },
  };

  (function installFramelessDrag() {
    const DRAG_SEL =
      "[data-ugos-native-drag], .can-move-header, .task-bar, .win-menu--draggable, [data-tauri-drag-region]";
    const NO_DRAG_SEL =
      "button, a, input, select, textarea, label, [contenteditable], [role='button'], [role='menuitem'], [data-ugos-no-drag], .no-drag, .nav-center, .windows-menu-parent, .nav-operate, .cloud-window-bar-item, .win-menu__btn, .win-menu-btn, .app-item-wrapper, .desktop-group-icon-cell";
    window.addEventListener(
      "mousedown",
      (e) => {
        if (e.button !== 0 || !e.target || !e.target.closest) return;
        if (e.target.closest(NO_DRAG_SEL)) return;
        if (e.target.closest(DRAG_SEL)) {
          ipcRenderer.send("system", "windowAction", {
            action: "move",
            value: { type: "dragStart", status: true },
          });
        }
      },
      true
    );
    window.addEventListener(
      "dblclick",
      (e) => {
        if (e.button !== 0 || !e.target || !e.target.closest) return;
        if (e.target.closest(NO_DRAG_SEL)) return;
        if (e.target.closest(DRAG_SEL)) {
          ipcRenderer.send("system", "windowAction", { action: "restore" });
        }
      },
      true
    );
    window.addEventListener(
      "keydown",
      (e) => {
        if ((e.ctrlKey || e.metaKey) && !e.altKey && !e.shiftKey && e.key === ",") {
          e.preventDefault();
          ipcRenderer.send("system", "openSettings");
        }
      },
      true
    );
  })();

  async function runTransfer(kind, opts, shouldContinueFn, progressFn) {
    const tid =
      typeof crypto !== "undefined" && crypto.randomUUID
        ? crypto.randomUUID().replace(/-/g, "")
        : String(Date.now()) + Math.random().toString(16).slice(2);

    const onProgress = (_, data) => {
      if (data && data.transferId === tid && typeof progressFn === "function") {
        progressFn(null, data.delta);
      }
    };
    ipcRenderer.on("__ugreen:transfer-progress", onProgress);

    let cancelTimer = null;
    if (typeof shouldContinueFn === "function") {
      cancelTimer = setInterval(() => {
        try {
          if (!shouldContinueFn()) {
            clearInterval(cancelTimer);
            ipcAsync("/__ugreen_ipc__/transfer/cancel", { transferId: tid }).catch(() => {});
          }
        } catch (_) {}
      }, 250);
    }

    try {
      const endpoint =
        kind === "upload"
          ? "/__ugreen_ipc__/transfer/upload"
          : "/__ugreen_ipc__/transfer/download";
      const res = await ipcAsync(endpoint, { transferId: tid, opts: safeJson(opts) });
      return res.result || { code: -500, msg: "No transfer result" };
    } finally {
      if (cancelTimer) clearInterval(cancelTimer);
      ipcRenderer.off("__ugreen:transfer-progress", onProgress);
    }
  }

  window.mainProcess = {
    platform: "win32",
    realPlatform: "linux",
    hasClientCapability() {
      return false;
    },
    fs: fsShim,
    fsIsFile: async (p) => Boolean((await ipcAsync("/__ugreen_ipc__/fs", { op: "isFile", path: p })).value),
    fsIsExists: (p) => fsShim.existsSync(p),
    fsIsDirectory: async (p) => Boolean((await ipcAsync("/__ugreen_ipc__/fs", { op: "isDirectory", path: p })).value),
    fsStatSync(p) {
      const res = syncFs("stat", { path: p });
      if (!res.ok) return undefined;
      return res.value;
    },
    dialog: {
      showOpenDialog: (opts) => ipcRenderer.invoke("dialog:showOpenDialog", opts),
    },
    shell: {
      openExternal: (url) => ipcAsync("/__ugreen_ipc__/shell", { action: "openExternal", target: url }),
      openPath: async (p) => (await ipcAsync("/__ugreen_ipc__/shell", { action: "openPath", target: p })).value || "",
      trashItem: async (p) => (await ipcAsync("/__ugreen_ipc__/shell", { action: "trashItem", target: p })).value,
      showItemInFolder: (p) => ipcAsync("/__ugreen_ipc__/shell", { action: "showItemInFolder", target: p }),
      beep: () => {},
    },
    path: posixPath,
    ipcRenderer,
    transportCore: {
      uploadFile: (opts, shouldContinueFn, progressFn) => runTransfer("upload", opts, shouldContinueFn, progressFn),
      downloadFile: (opts, shouldContinueFn, progressFn) => runTransfer("download", opts, shouldContinueFn, progressFn),
      deleteFile: async (path) => Boolean((await ipcAsync("/__ugreen_ipc__/transfer/delete", { path })).ok),
    },
    systemPreferences: {
      requestDirectoryPermission: async () => true,
      isDirectoryPermissionGranted: async () => true,
    },
    clientLog: {
      info(msg) {
        ipcRenderer.send("clientLog:render", { level: "info", message: String(msg) });
      },
      error(msg) {
        ipcRenderer.send("clientLog:render", { level: "error", message: String(msg) });
      },
    },
    resolveLocalHostname: (h) => ipcRenderer.invoke("mdns:resolveLocalHostname", h),
    broadcastRequest: (sn, mac, needFeedBack = false) =>
      ipcRenderer.invoke("broadcastRequest", { sn, mac, needFeedBack }).then((res) => {
        if ((sn || mac) && !res) {
          throw new Error("broadcast failed");
        }
        return res;
      }),
    wakeOnWol(mac, cb) {
      ipcRenderer.invoke("broadcastWol", mac).then((ok) => cb && cb(ok));
    },
    getRandomPort: () => ipcRenderer.invoke("getRandomPort"),
    createReadStream(req) {
      const filePath = req.src;
      const cb = req.cb || {};
      const opts = req.options || {};
      const start = opts.start || 0;
      const end = opts.end;
      const highWaterMark = opts.highWaterMark || 262144;
      let destroyed = false;

      (async () => {
        try {
          const stRes = await ipcAsync("/__ugreen_ipc__/fs", { op: "stat", path: filePath });
          if (!stRes.ok) throw new Error(stRes.error || "stat failed");
          const total = stRes.value.size;
          const limit = typeof end === "number" ? Math.min(end + 1, total) : total;
          let pos = start;
          while (!destroyed && pos < limit) {
            const len = Math.min(highWaterMark, limit - pos);
            const r = await ipcAsync("/__ugreen_ipc__/fs", { op: "readChunk", path: filePath, start: pos, length: len });
            if (!r.ok) throw new Error(r.error || "readChunk failed");
            const buf = makePosixBuffer(r.base64);
            pos += buf.length;
            cb.onData && cb.onData(buf);
            if (buf.length === 0) break;
          }
          if (!destroyed) {
            cb.onEnd && cb.onEnd();
            cb.onClose && cb.onClose();
          }
        } catch (err) {
          cb.onError && cb.onError(err);
        }
      })();

      return {
        removeAllListeners() {},
        get destroyed() {
          return destroyed;
        },
        destroy() {
          destroyed = true;
        },
      };
    },
    getSystemInfo: (detailed = false) => ipcRenderer.invoke("getSystemInfo", detailed),
    getHomeDir: () => ipcRenderer.invoke("getHomeDir"),
    getOhosReadableSubdirectories: async () => [],
  };

  window.webUtils = {
    getPathForFile(file) {
      return (file && file.path) || "";
    },
  };

  (function installContextMenuPositionFix() {
    const isTop = window === window.top;
    function toTopViewportCoords(win, clientX, clientY) {
      let x = clientX;
      let y = clientY;
      let cur = win;
      while (cur && cur !== cur.top) {
        try {
          const fe = cur.frameElement;
          if (!fe) break;
          const r = fe.getBoundingClientRect();
          x += r.left;
          y += r.top;
          cur = cur.parent;
        } catch (_) {
          break;
        }
      }
      return { x, y };
    }

    function recordRightClick(e) {
      if (e.type === "mousedown" && e.button !== 2) return;
      const ts = Date.now();
      window.__UGREEN_LOCAL_CTX_POS__ = { x: e.clientX, y: e.clientY, ts };
      try {
        const topPos = toTopViewportCoords(window, e.clientX, e.clientY);
        window.top.__UGREEN_LAST_CTX_POS__ = { x: topPos.x, y: topPos.y, ts };
      } catch (_) {}
    }

    window.addEventListener("mousedown", recordRightClick, true);
    window.addEventListener("contextmenu", recordRightClick, true);

    function adjustMenuNearPointer(menuEl) {
      if (!menuEl || menuEl.__ugreenAdjusting) return;
      const ctx = isTop ? window.__UGREEN_LAST_CTX_POS__ : window.__UGREEN_LOCAL_CTX_POS__;
      if (!ctx || Date.now() - ctx.ts > 1500) return;
      const rect = menuEl.getBoundingClientRect();
      if (!rect || (rect.width === 0 && rect.height === 0)) return;

      const clampedX = rect.left <= 16 || rect.right >= window.innerWidth - 16;
      const clampedY = rect.top <= 16 || rect.bottom >= window.innerHeight - 16;
      const nearX = clampedX
        ? ctx.x >= rect.left - 36 && ctx.x <= rect.right + 36
        : Math.abs(rect.left - ctx.x) <= 36 || Math.abs(rect.right - ctx.x) <= 36;
      const nearY = clampedY
        ? ctx.y >= rect.top - 36 && ctx.y <= rect.bottom + 36
        : Math.abs(rect.top - ctx.y) <= 36 || Math.abs(rect.bottom - ctx.y) <= 36;
      if (nearX && nearY) return;

      const w = menuEl.offsetWidth || rect.width || 200;
      const h = menuEl.offsetHeight || rect.height || 160;
      let vx = ctx.x + 4;
      if (vx + w > window.innerWidth - 6) vx = Math.max(6, ctx.x - w - 4);
      vx = Math.max(6, Math.min(vx, Math.max(6, window.innerWidth - w - 6)));
      let vy = ctx.y + 2;
      if (vy + h > window.innerHeight - 6) vy = Math.max(6, ctx.y - h - 2);
      vy = Math.max(6, Math.min(vy, Math.max(6, window.innerHeight - h - 6)));

      const parent = menuEl.offsetParent;
      const pr =
        parent && parent !== document.body && parent !== document.documentElement
          ? parent.getBoundingClientRect()
          : { left: 0, top: 0 };

      menuEl.__ugreenAdjusting = true;
      try {
        menuEl.style.left = `${Math.round(vx - pr.left)}px`;
        menuEl.style.top = `${Math.round(vy - pr.top)}px`;
        if (menuEl.style.transform && menuEl.style.transform.includes("translate")) {
          menuEl.style.transform = "none";
        }
      } finally {
        setTimeout(() => {
          menuEl.__ugreenAdjusting = false;
        }, 0);
      }
    }

    const MENU_SEL = ".cloud-context-menu, .context-menu, .el-dropdown-menu, .arco-dropdown";
    function isMenuElement(el) {
      if (!el || el.nodeType !== 1) return false;
      if (el.matches && el.matches(MENU_SEL)) return true;
      const cls = typeof el.className === "string" ? el.className : "";
      return cls.includes("context-menu") || cls.includes("contextmenu");
    }

    function watchMenuElement(menuEl) {
      if (!menuEl) return;
      const schedule = () => {
        if (typeof requestAnimationFrame === "function") {
          requestAnimationFrame(() => adjustMenuNearPointer(menuEl));
        } else {
          setTimeout(() => adjustMenuNearPointer(menuEl), 0);
        }
      };
      schedule();
      if (menuEl.__ugreenWatched) return;
      menuEl.__ugreenWatched = true;
      if (typeof MutationObserver !== "undefined") {
        const attrObs = new MutationObserver(() => {
          if (!menuEl.__ugreenAdjusting) schedule();
        });
        attrObs.observe(menuEl, { attributes: true, attributeFilter: ["style", "class"] });
      }
    }

    function attachObservers() {
      if (isTop && document.head && !document.getElementById("__ugreen_ctx_style")) {
        const st = document.createElement("style");
        st.id = "__ugreen_ctx_style";
        st.textContent = "micro-app-body { position: relative; }";
        document.head.appendChild(st);
      }
      if (!document.body || typeof MutationObserver === "undefined") return;
      const obs = new MutationObserver((mutations) => {
        const ctx = isTop ? window.__UGREEN_LAST_CTX_POS__ : window.__UGREEN_LOCAL_CTX_POS__;
        const recentCtx = ctx && Date.now() - ctx.ts <= 1500;
        for (const m of mutations) {
          if (m.type === "attributes" && recentCtx) {
            const tgt = m.target;
            if (isMenuElement(tgt) && !tgt.__ugreenAdjusting) {
              watchMenuElement(tgt);
            }
            continue;
          }
          for (const node of m.addedNodes || []) {
            if (!node || node.nodeType !== 1) continue;
            if (isMenuElement(node)) {
              watchMenuElement(node);
            } else if (node.querySelector) {
              const nested = node.querySelector(MENU_SEL);
              if (nested) watchMenuElement(nested);
            }
          }
        }
      });
      obs.observe(document.body, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ["style", "class"],
      });
    }

    if (document.readyState === "loading") {
      document.addEventListener("DOMContentLoaded", attachObservers, { once: true });
    } else {
      attachObservers();
    }
  })();

  // Only top-level desktop/subwindow frames expose __UGOS_NATIVE_CLOUD_WINDOW__.
  // Child app <iframe>s leave it undefined so ugos-framework detects them as embedded iframes
  // (Pu=false, preserving iframe window.name and translating context menu coordinates to top).
  if (window === window.top) {
    const isHost = Boolean(window.__UGREEN_IS_HOST_WINDOW__);
    const identity = ipcSync("ugos:cloud-window:request", [
      { protocolVersion: 1, type: "identity", isHost },
    ]);
    const cwSubs = new Set();
    ipcRenderer.on("ugos:cloud-window:push", (_, msg) => {
      for (const fn of Array.from(cwSubs)) {
        try {
          fn(msg);
        } catch (_) {}
      }
    });
    const baseId = (identity && identity.value) || {
      protocolVersion: 1,
      role: isHost ? "host" : "window",
      name: isHost ? "proLauncher" : "cloudWindow",
      instanceId: isHost ? "linux-main" : "win-1",
    };
    window.__UGOS_NATIVE_CLOUD_WINDOW__ = Object.freeze({
      ...baseId,
      request(req) {
        return ipcRenderer.invoke("ugos:cloud-window:request", { ...(req || {}), protocolVersion: 1 });
      },
      send(msg) {
        ipcRenderer.send("ugos:cloud-window:message", { ...(msg || {}), protocolVersion: 1 });
      },
      subscribe(cb) {
        if (typeof cb !== "function") return () => {};
        cwSubs.add(cb);
        return () => cwSubs.delete(cb);
      },
    });
  }
})();
