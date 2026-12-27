(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});

  function setupDialogLightDismiss(dlg) {
    if (!dlg || "closedBy" in HTMLDialogElement.prototype) return;
    const outside = (event) => {
      const r = dlg.getBoundingClientRect();
      return (
        event.clientX < r.left ||
        event.clientX > r.right ||
        event.clientY < r.top ||
        event.clientY > r.bottom
      );
    };
    let pressedOutside = false;
    dlg.addEventListener("pointerdown", (event) => {
      pressedOutside = outside(event);
    });
    dlg.addEventListener("pointerup", (event) => {
      if (pressedOutside && outside(event)) dlg.close();
      pressedOutside = false;
    });
  }

  async function copyTextWithFallback(text) {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      try {
        await navigator.clipboard.writeText(text);
        return true;
      } catch {
        // Fallback below for restricted webview clipboard permissions.
      }
    }
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch {
      ok = false;
    } finally {
      ta.remove();
    }
    return ok;
  }

  Object.assign(UI, {
    setupDialogLightDismiss,
    copyTextWithFallback,
  });
})();
