// HALp Bridge content script.
//
// Detects when a web ChatGPT/Claude response finishes by watching for the
// "stop" button (shown while streaming) to disappear, then tells the
// background worker — which forwards it to the HALp native host.
//
// Content-blind: we only look at button labels, never the conversation.
(function () {
  const host = location.host;
  const SITE =
    host.includes("openai") || host.includes("chatgpt") ? "chatgpt" : "claude";

  let wasStreaming = false;

  // A "stop generating" control is present only while a response streams.
  function stopButtonPresent() {
    const els = document.querySelectorAll('button, [role="button"]');
    for (const el of els) {
      const label = (
        (el.getAttribute("aria-label") || "") +
        " " +
        (el.textContent || "")
      ).toLowerCase();
      // Whole word only: "Desktop" / "Get the desktop app" is not a Stop control.
      if (/\bstop\b/.test(label)) return true;
    }
    return false;
  }

  function check() {
    const now = stopButtonPresent();
    if (wasStreaming && !now) {
      try {
        chrome.runtime.sendMessage({ type: "haalp-done", app: SITE });
      } catch (e) {
        /* extension context invalidated — ignore */
      }
    }
    wasStreaming = now;
  }

  const observer = new MutationObserver(check);
  observer.observe(document.documentElement, {
    childList: true,
    subtree: true,
    attributes: true,
  });
  // Backstop poll in case mutations are missed.
  setInterval(check, 1000);
})();
