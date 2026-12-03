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

// tabId -> { targetId, sessionId, ownedByBridge, attached }
const tabStates = new Map();
const targetToTab = new Map();
const sessionToTab = new Map();

function targetIdFor(tabId) {
  return `tab-${tabId}`;
}

function sessionIdFor(tabId) {
  return `ext-sess-${tabId}`;
}

function sendJson(obj) {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(obj));
  }
}

async function publishTabSummary() {
  const tabs = [];
  for (const [tabId, st] of tabStates.entries()) {
    try {
      const info = await chrome.tabs.get(tabId);
      tabs.push({
        tabId,
        targetId: st.targetId,
        sessionId: st.sessionId,
        url: info.url || "",
        title: info.title || "",
        attached: st.attached,
      });
    } catch {
      tabStates.delete(tabId);
      targetToTab.delete(st.targetId);
      sessionToTab.delete(st.sessionId);
    }
  }
  sendJson({ type: "tabs", tabs });
}

async function ensureAttached(tabId, ownedByBridge = false) {
  let st = tabStates.get(tabId);
  if (!st) {
    st = {
      targetId: targetIdFor(tabId),
      sessionId: sessionIdFor(tabId),
      ownedByBridge,
      attached: false,
    };
    tabStates.set(tabId, st);
    targetToTab.set(st.targetId, tabId);
    sessionToTab.set(st.sessionId, tabId);
  }
  if (!st.attached) {
    await chrome.debugger.attach({ tabId }, PROTOCOL_VERSION);
    st.attached = true;
  }
  await publishTabSummary();
  return st;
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
            await ensureAttached(active[0].id, false);
          }
        }
        const targetInfos = [];
        for (const [tabId, st] of tabStates.entries()) {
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
            // Skip closed tab.
          }
        }
        sendJson({ type: "reply", id, result: { targetInfos } });
        return;
      }
      case "Target.createTarget": {
        const url = typeof params.url === "string" && params.url.length > 0 ? params.url : "about:blank";
        const created = await chrome.tabs.create({ url, active: true });
        if (created.id === undefined) {
          throw new Error("chrome.tabs.create returned no tab id");
        }
        const st = {
          targetId: targetIdFor(created.id),
          sessionId: sessionIdFor(created.id),
          ownedByBridge: true,
          attached: false,
        };
        tabStates.set(created.id, st);
        targetToTab.set(st.targetId, created.id);
        sessionToTab.set(st.sessionId, created.id);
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
        sendJson({ type: "reply", id, result: { sessionId: st.sessionId } });
        return;
      }
      case "Target.detachFromTarget": {
        const tabId = sessionToTab.get(params.sessionId);
        if (tabId !== undefined) {
          await detachTab(tabId);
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
          await detachTab(tabId);
          if (st && st.ownedByBridge) {
            try {
              await chrome.tabs.remove(tabId);
            } catch {
              // Tab may already be closed.
            }
          }
          tabStates.delete(tabId);
          targetToTab.delete(params.targetId);
          if (st) sessionToTab.delete(st.sessionId);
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
  if (!st) return;
  sendJson({
    type: "cdp_event",
    sessionId: st.sessionId,
    method,
    params: params || {},
  });
});

chrome.debugger.onDetach.addListener((source, reason) => {
  if (source.tabId === undefined) return;
  const st = tabStates.get(source.tabId);
  if (!st) return;
  st.attached = false;
  sendJson({
    type: "target_event",
    method: "Target.detachedFromTarget",
    params: { sessionId: st.sessionId, targetId: st.targetId, reason },
  });
  publishTabSummary();
});

chrome.tabs.onRemoved.addListener((tabId) => {
  const st = tabStates.get(tabId);
  if (!st) return;
  tabStates.delete(tabId);
  targetToTab.delete(st.targetId);
  sessionToTab.delete(st.sessionId);
  sendJson({
    type: "target_event",
    method: "Target.targetDestroyed",
    params: { targetId: st.targetId },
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
      await handleCdpCall(msg);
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
        attachedCount: tabStates.size,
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
