// Zero-build Manifest V3 service worker bridging user-approved Chrome tabs to
// `da browser-bridge` over loopback `ws://127.0.0.1:<port>/extension`.

const PROTOCOL_VERSION = "1.3";
const HEARTBEAT_MS = 20000;

let ws = null;
let connected = false;
let bridgeUrl = "";
let bridgeToken = "";
let heartbeatTimer = null;
let autoAttachActive = true;
let nextSessionSeq = 1;

// tabId -> { targetId, sessions: Set<string>, ownedByBridge, attached }
const tabStates = new Map();
const targetToTab = new Map();
const sessionToTab = new Map();
// Deduplicate concurrent chrome.debugger.attach calls for the same tab.
const pendingAttaches = new Map();

function targetIdFor(tabId) {
  return `tab-${tabId}`;
}

function allocateSessionId(tabId) {
  const seq = nextSessionSeq++;
  return `ext-sess-${tabId}-${seq}`;
}

function sendJson(obj) {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(obj));
  }
}

function removeTabRecord(tabId) {
  const st = tabStates.get(tabId);
  if (!st) return null;
  tabStates.delete(tabId);
  targetToTab.delete(st.targetId);
  for (const sid of st.sessions) {
    sessionToTab.delete(sid);
  }
  st.sessions.clear();
  return st;
}

function countAttachedTabs() {
  let count = 0;
  for (const st of tabStates.values()) {
    if (st.attached) count += 1;
  }
  return count;
}

async function publishTabSummary() {
  const tabs = [];
  for (const [tabId, st] of Array.from(tabStates.entries())) {
    try {
      const info = await chrome.tabs.get(tabId);
      tabs.push({
        tabId,
        targetId: st.targetId,
        sessions: Array.from(st.sessions),
        sessionCount: st.sessions.size,
        url: info.url || "",
        title: info.title || "",
        attached: st.attached,
      });
    } catch {
      removeTabRecord(tabId);
    }
  }
  sendJson({ type: "tabs", tabs });
}

async function ensureAttached(tabId, ownedByBridge = false) {
  const existing = tabStates.get(tabId);
  if (existing && existing.attached) {
    return existing;
  }

  let inflight = pendingAttaches.get(tabId);
  if (!inflight) {
    inflight = (async () => {
      // Attach via chrome.debugger BEFORE committing any new tabStates entry so
      // restricted tabs (e.g. chrome://extensions) never leave stale records behind.
      await chrome.debugger.attach({ tabId }, PROTOCOL_VERSION);
      let st = tabStates.get(tabId);
      if (!st) {
        st = {
          targetId: targetIdFor(tabId),
          sessions: new Set(),
          ownedByBridge,
          attached: true,
        };
        tabStates.set(tabId, st);
        targetToTab.set(st.targetId, tabId);
      } else {
        st.attached = true;
      }
      await publishTabSummary();
      return st;
    })();
    pendingAttaches.set(tabId, inflight);
    try {
      return await inflight;
    } finally {
      pendingAttaches.delete(tabId);
    }
  }
  return await inflight;
}

async function detachTab(tabId) {
  const st = tabStates.get(tabId);
  if (!st) return;
  if (st.attached) {
    try {
      await chrome.debugger.detach({ tabId });
    } catch {
      // Already detached by Chrome or user.
    }
    st.attached = false;
  }
  await publishTabSummary();
}

async function handleCdpCall(msg) {
  const { id, method, params = {}, sessionId } = msg;
  try {
    // 1. Session-scoped CDP call forwarded directly to chrome.debugger.
    if (sessionId) {
      const tabId = sessionToTab.get(sessionId);
      if (tabId === undefined) {
        throw new Error(`unknown bridge sessionId: ${sessionId}`);
      }
      await ensureAttached(tabId);
      const result = await chrome.debugger.sendCommand({ tabId }, method, params);
      sendJson({ type: "reply", id, result: result || {} });
      return;
    }

    // 2. Browser-level Target.* orchestration methods.
    switch (method) {
      case "Target.setDiscoverTargets":
      case "Target.setAutoAttach": {
        sendJson({ type: "reply", id, result: {} });
        return;
      }
      case "Target.getTargets": {
        if (tabStates.size === 0 && autoAttachActive) {
          const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
          if (active.length > 0 && active[0].id !== undefined) {
            try {
              await ensureAttached(active[0].id, false);
            } catch {
              // Restricted chrome:// or internal tab cannot be debugged; return targetInfos cleanly.
            }
          }
        }
        const targetInfos = [];
        for (const [tabId, st] of Array.from(tabStates.entries())) {
          try {
            const tab = await chrome.tabs.get(tabId);
            targetInfos.push({
              targetId: st.targetId,
              type: "page",
              title: tab.title || "",
              url: tab.url || "about:blank",
              attached: st.attached,
            });
          } catch {
            removeTabRecord(tabId);
          }
        }
        sendJson({ type: "reply", id, result: { targetInfos } });
        return;
      }
      case "Target.createTarget": {
        const url =
          typeof params.url === "string" && params.url.length > 0 ? params.url : "about:blank";
        const created = await chrome.tabs.create({ url, active: true });
        if (created.id === undefined) {
          throw new Error("chrome.tabs.create returned no tab id");
        }
        const st = {
          targetId: targetIdFor(created.id),
          sessions: new Set(),
          ownedByBridge: true,
          attached: false,
        };
        tabStates.set(created.id, st);
        targetToTab.set(st.targetId, created.id);
        await publishTabSummary();
        sendJson({ type: "reply", id, result: { targetId: st.targetId } });
        return;
      }
      case "Target.attachToTarget": {
        const tabId = targetToTab.get(params.targetId);
        if (tabId === undefined) {
          throw new Error(`unknown or unauthorized targetId: ${params.targetId}`);
        }
        const st = await ensureAttached(tabId);
        const sid = allocateSessionId(tabId);
        st.sessions.add(sid);
        sessionToTab.set(sid, tabId);
        await publishTabSummary();
        sendJson({ type: "reply", id, result: { sessionId: sid } });
        return;
      }
      case "Target.detachFromTarget": {
        const sid = params.sessionId;
        const tabId = sid ? sessionToTab.get(sid) : undefined;
        if (tabId !== undefined) {
          sessionToTab.delete(sid);
          const st = tabStates.get(tabId);
          if (st) {
            st.sessions.delete(sid);
            sendJson({
              type: "target_event",
              method: "Target.detachedFromTarget",
              params: { sessionId: sid, targetId: st.targetId },
            });
            // Only detach chrome.debugger when the last attached CDP session releases this tab.
            if (st.sessions.size === 0) {
              await detachTab(tabId);
            } else {
              await publishTabSummary();
            }
          }
        }
        sendJson({ type: "reply", id, result: {} });
        return;
      }
      case "Target.activateTarget": {
        const tabId = targetToTab.get(params.targetId);
        if (tabId === undefined) {
          throw new Error(`unknown targetId: ${params.targetId}`);
        }
        await chrome.tabs.update(tabId, { active: true });
        sendJson({ type: "reply", id, result: {} });
        return;
      }
      case "Target.closeTarget": {
        const tabId = targetToTab.get(params.targetId);
        if (tabId !== undefined) {
          const st = tabStates.get(tabId);
          const detachedSessions = st ? Array.from(st.sessions) : [];
          await detachTab(tabId);
          if (st && st.ownedByBridge) {
            try {
              await chrome.tabs.remove(tabId);
            } catch {
              // Tab may already be closed.
            }
          }
          removeTabRecord(tabId);
          for (const sid of detachedSessions) {
            sendJson({
              type: "target_event",
              method: "Target.detachedFromTarget",
              params: { sessionId: sid, targetId: params.targetId },
            });
          }
          await publishTabSummary();
        }
        sendJson({ type: "reply", id, result: { success: true } });
        return;
      }
      default: {
        throw new Error(`unsupported browser-level CDP method on MV3 bridge: ${method}`);
      }
    }
  } catch (err) {
    sendJson({
      type: "reply",
      id,
      error: {
        code: -32000,
        message: err && err.message ? String(err.message) : String(err),
      },
    });
  }
}

chrome.debugger.onEvent.addListener((source, method, params) => {
  if (!connected || source.tabId === undefined) return;
  const st = tabStates.get(source.tabId);
  if (!st || st.sessions.size === 0) return;
  for (const sid of st.sessions) {
    sendJson({
      type: "cdp_event",
      sessionId: sid,
      method,
      params: params || {},
    });
  }
});

chrome.debugger.onDetach.addListener((source, reason) => {
  if (source.tabId === undefined) return;
  const st = tabStates.get(source.tabId);
  if (!st) return;
  st.attached = false;
  const detachedSessions = Array.from(st.sessions);
  for (const sid of detachedSessions) {
    sessionToTab.delete(sid);
  }
  st.sessions.clear();
  for (const sid of detachedSessions) {
    sendJson({
      type: "target_event",
      method: "Target.detachedFromTarget",
      params: { sessionId: sid, targetId: st.targetId, reason },
    });
  }
  publishTabSummary();
});

chrome.tabs.onRemoved.addListener((tabId) => {
  const st = tabStates.get(tabId);
  if (!st) return;
  const targetId = st.targetId;
  const detachedSessions = Array.from(st.sessions);
  removeTabRecord(tabId);
  for (const sid of detachedSessions) {
    sendJson({
      type: "target_event",
      method: "Target.detachedFromTarget",
      params: { sessionId: sid, targetId, reason: "target_closed" },
    });
  }
  sendJson({
    type: "target_event",
    method: "Target.targetDestroyed",
    params: { targetId },
  });
  publishTabSummary();
});

function isLoopbackBridgeUrl(raw) {
  try {
    const u = new URL(raw);
    return (
      u.protocol === "ws:" &&
      (u.hostname === "127.0.0.1" || u.hostname === "localhost" || u.hostname === "[::1]")
    );
  } catch {
    return false;
  }
}

function stopHeartbeat() {
  if (heartbeatTimer !== null) {
    clearInterval(heartbeatTimer);
    heartbeatTimer = null;
  }
}

function disconnectBridge() {
  stopHeartbeat();
  connected = false;
  if (ws) {
    try {
      ws.close();
    } catch {}
    ws = null;
  }
}

async function detachAllTabs() {
  for (const tabId of Array.from(tabStates.keys())) {
    await detachTab(tabId);
    removeTabRecord(tabId);
  }
  tabStates.clear();
  targetToTab.clear();
  sessionToTab.clear();
}

function connectBridge(url, token, attachActive) {
  if (!isLoopbackBridgeUrl(url)) {
    throw new Error("Bridge URL must be loopback ws://127.0.0.1:<port>/extension");
  }
  if (!token || token.length < 16) {
    throw new Error("Pairing token is required");
  }
  disconnectBridge();
  bridgeUrl = url;
  bridgeToken = token;
  autoAttachActive = Boolean(attachActive);

  ws = new WebSocket(url);
  ws.addEventListener("open", () => {
    sendJson({ type: "auth", token: bridgeToken });
  });
  ws.addEventListener("message", async (ev) => {
    let msg;
    try {
      msg = JSON.parse(String(ev.data));
    } catch {
      return;
    }
    if (msg.type === "ready") {
      connected = true;
      stopHeartbeat();
      heartbeatTimer = setInterval(() => sendJson({ type: "ping" }), HEARTBEAT_MS);
      if (autoAttachActive) {
        const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (active.length > 0 && active[0].id !== undefined) {
          try {
            await ensureAttached(active[0].id, false);
          } catch {
            // Restricted chrome:// tab cannot be debugged; wait for regular tab or createTarget.
          }
        }
      }
      await publishTabSummary();
    } else if (msg.type === "cdp_call") {
      // Do not serialize across messages; nested/pipelined CDP calls execute concurrently.
      void handleCdpCall(msg);
    } else if (msg.type === "error") {
      connected = false;
    }
  });
  ws.addEventListener("close", () => {
    stopHeartbeat();
    connected = false;
    ws = null;
  });
  ws.addEventListener("error", () => {
    stopHeartbeat();
    connected = false;
  });
}

chrome.runtime.onMessage.addListener((req, _sender, sendResponse) => {
  (async () => {
    if (req.cmd === "status") {
      sendResponse({
        connected,
        bridgeUrl,
        autoAttachActive,
        attachedCount: countAttachedTabs(),
      });
    } else if (req.cmd === "connect") {
      connectBridge(req.url, req.token, req.autoAttachActive);
      await chrome.storage.local.set({ bridgeUrl: req.url });
      sendResponse({ ok: true });
    } else if (req.cmd === "attach_current") {
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (active.length === 0 || active[0].id === undefined) {
        throw new Error("No active tab found");
      }
      const st = await ensureAttached(active[0].id, false);
      sendResponse({ ok: true, targetId: st.targetId });
    } else if (req.cmd === "disconnect") {
      disconnectBridge();
      await detachAllTabs();
      sendResponse({ ok: true });
    } else {
      sendResponse({ ok: false, error: "unknown command" });
    }
  })().catch((err) => {
    sendResponse({ ok: false, error: err && err.message ? err.message : String(err) });
  });
  return true;
});
