// HALp Bridge background service worker.
// Forwards completion events from the content script to the native host,
// which signals the HALp app.
chrome.runtime.onMessage.addListener((msg) => {
  if (msg && msg.type === "haalp-done") {
    try {
      chrome.runtime.sendNativeMessage("com.haalp.bridge", { app: msg.app });
    } catch (e) {
      /* native host not installed — ignore */
    }
  }
});
