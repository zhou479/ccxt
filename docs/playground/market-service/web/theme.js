// 首帧之前确定明暗主题：先看本机记住的选择，否则跟随系统。读不到本地存储（隐私模式）时也照常显示。
(function () {
  var theme = null;
  try { theme = window.localStorage.getItem("workbench.theme"); } catch (error) { theme = null; }
  if (theme !== "light" && theme !== "dark") {
    theme = window.matchMedia && window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
  }
  document.documentElement.setAttribute("data-theme", theme);
})();
