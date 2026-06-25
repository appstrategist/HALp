# Haalp Browser Bridge

Detects when **ChatGPT or Claude finishes responding in a browser tab** and
signals the Haalp app — so you get the same completion sound/notification for
web usage as for the desktop apps. Requires `python3` (ships with the Xcode
Command Line Tools).

It is content-blind: the content script only inspects button labels (to spot
the "stop" control disappearing), and the native host writes nothing but the
app name (`claude`/`chatgpt`) to `~/.config/haalp/.browser_done`.

## How it works

```
content.js (MutationObserver on the Stop button)
   → background.js (sendNativeMessage)
      → haalp-bridge.py (touch ~/.config/haalp/.browser_done)
         → Haalp's BrowserBridge detector (watches that file's mtime)
            → notification
```

## Install (Chrome / Chromium)

1. **Load the extension** — open `chrome://extensions`, enable *Developer
   mode*, click *Load unpacked*, and select this `browser-extension/` folder.
   Copy the **extension ID** Chrome shows.

2. **Register the native host:**
   ```bash
   chmod +x browser-extension/haalp-bridge.py
   mkdir -p ~/Library/Application\ Support/Google/Chrome/NativeMessagingHosts
   sed -e "s#REPLACE_WITH_ABSOLUTE_PATH_TO#$(pwd)/browser-extension#" \
       -e "s#REPLACE_WITH_EXTENSION_ID#YOUR_EXTENSION_ID#" \
       browser-extension/com.haalp.bridge.json.template \
       > ~/Library/Application\ Support/Google/Chrome/NativeMessagingHosts/com.haalp.bridge.json
   ```
   (For Chrome Canary/Chromium/Edge, use the matching
   `NativeMessagingHosts` directory.)

3. **Enable the detector** in Haalp: it's on by default; the `Detect via
   browser` item lives under the menu bar **AI Watcher** submenu.

## Notes

- Web ChatGPT/Claude DOM changes over time; if detection stops working, the
  "stop button" heuristic in `content.js` may need updating.
- The bridge only writes a tiny marker file locally — nothing leaves your
  machine.
