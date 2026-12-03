# do-anything (`da`) Zero-Build MV3 Chrome Bridge

Drive tabs in your regular, already-logged-in Chrome profile without starting Chrome with `--remote-debugging-port` (which Chrome 136+ refuses on default profiles).

## Zero-Build Setup (3 Steps)

1. Open `chrome://extensions`, enable **Developer mode**, click **Load unpacked**, and select this `extensions/chrome-bridge/` directory.
2. Start the loopback bridge in a terminal:
   ```sh
   da browser-bridge --port 9224
   ```
   Copy the printed `extension_ws_url` (`ws://127.0.0.1:9224/extension`) and 256-bit pairing `token`.
3. Click the **do-anything Bridge** extension icon in Chrome, paste the WebSocket URL and pairing token, and click **Connect**.

Now every `da` command can connect directly to your Chrome session over loopback:

```sh
# Use in `da playground`, `da session`, `da repair`, or `da run`
da playground --connect http://127.0.0.1:9224 --url https://example.com

# Or set DA_BROWSER_CONNECT for `browser.open: { connect: "auto", ... }`
export DA_BROWSER_CONNECT=http://127.0.0.1:9224
da run cases/logged-in-flow.yaml
```

## Security Model

- `da browser-bridge` binds strictly to `127.0.0.1` (never `0.0.0.0`).
- The `/extension` WebSocket refuses non-extension/non-loopback `Origin` headers (`403`) and verifies the 256-bit CSPRNG pairing token in constant time before activating.
- The pairing token is kept only in extension memory (never written to `chrome.storage`).
- Only tabs explicitly attached by the user or created by the bridge are debugged; clicking **Disconnect & Detach All** immediately detaches `chrome.debugger` from every tab.
