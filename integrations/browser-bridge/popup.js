const pill = document.getElementById("pill");
const portInput = document.getElementById("port");
const tokenInput = document.getElementById("token");
const saveBtn = document.getElementById("save");
const meta = document.getElementById("meta");

function refresh() {
  chrome.runtime.sendMessage({ type: "get_status" }, (st) => {
    if (chrome.runtime.lastError || !st) {
      pill.textContent = "OFF";
      pill.className = "pill";
      return;
    }
    portInput.value = String(st.port || 18203);
    if (st.connected) {
      pill.textContent = "CONNECTED";
      pill.className = "pill on";
      meta.textContent = `Connected to ws://127.0.0.1:${st.port}/ws · Queries served: ${st.inspectCount || 0}. Form values & passwords are never read.`;
    } else {
      pill.textContent = "WAITING";
      pill.className = "pill";
      meta.textContent = st.lastError || `Waiting for KV-Dive on 127.0.0.1:${st.port}. Start kv-dive to connect automatically.`;
    }
  });
}

saveBtn.addEventListener("click", async () => {
  const port = Math.max(1, Math.min(65535, Number(portInput.value) || 18203));
  const token = tokenInput.value.trim();
  await chrome.storage.local.set({ bridgePort: port, bridgeToken: token });
  chrome.runtime.sendMessage({ type: "reconnect" }, () => {
    setTimeout(refresh, 400);
  });
});

chrome.storage.local.get(["bridgePort", "bridgeToken"], (res) => {
  if (res.bridgePort) portInput.value = String(res.bridgePort);
  if (res.bridgeToken) tokenInput.value = String(res.bridgeToken);
  refresh();
});
