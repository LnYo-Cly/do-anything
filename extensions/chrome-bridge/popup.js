const urlInput = document.getElementById("url");
const tokenInput = document.getElementById("token");
const autoAttachInput = document.getElementById("autoAttach");
const statusEl = document.getElementById("status");
const msgEl = document.getElementById("msg");

function setMsg(text, isError = false) {
  msgEl.textContent = text;
  msgEl.style.color = isError ? "#fca5a5" : "#93c5fd";
}

async function refreshStatus() {
  const res = await chrome.runtime.sendMessage({ cmd: "status" });
  if (!res) return;
  statusEl.textContent = res.connected ? `Connected (${res.attachedCount} tab)` : "Disconnected";
  statusEl.className = res.connected ? "badge on" : "badge";
  if (res.bridgeUrl && !urlInput.value) {
    urlInput.value = res.bridgeUrl;
  }
  autoAttachInput.checked = Boolean(res.autoAttachActive);
}

chrome.storage.local.get(["bridgeUrl"], (data) => {
  if (data && data.bridgeUrl && !urlInput.value) {
    urlInput.value = data.bridgeUrl;
  }
});

document.getElementById("connectBtn").addEventListener("click", async () => {
  const url = urlInput.value.trim();
  const token = tokenInput.value.trim();
  const res = await chrome.runtime.sendMessage({
    cmd: "connect",
    url,
    token,
    autoAttachActive: autoAttachInput.checked,
  });
  if (res && res.ok) {
    setMsg("Connecting to local da browser-bridge...");
    setTimeout(refreshStatus, 400);
  } else {
    setMsg(res?.error || "Connection failed", true);
  }
});

document.getElementById("attachBtn").addEventListener("click", async () => {
  const res = await chrome.runtime.sendMessage({ cmd: "attach_current" });
  if (res && res.ok) {
    setMsg(`Attached current tab (${res.targetId})`);
    refreshStatus();
  } else {
    setMsg(res?.error || "Could not attach current tab", true);
  }
});

document.getElementById("disconnectBtn").addEventListener("click", async () => {
  await chrome.runtime.sendMessage({ cmd: "disconnect" });
  setMsg("Disconnected and detached all tabs.");
  refreshStatus();
});

refreshStatus();
