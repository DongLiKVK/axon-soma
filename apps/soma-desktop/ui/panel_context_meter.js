(() => {
  "use strict";
  const UI = (window.SomaUI = window.SomaUI || {});
  if (typeof UI.refreshContextMeter !== "function") UI.refreshContextMeter = async () => {};
})();
