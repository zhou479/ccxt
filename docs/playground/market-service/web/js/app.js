// 页面外壳：页签切换、定时刷新、健康状态、明暗主题、令牌面板。各页签的内容在 pages/ 里，
// 每页导出 { id, mount(root, ctx), refresh?(root, ctx), refreshMs? }。

import { $, api, getJson, setHtmlIfChanged, setToken, store, token } from "./core.js";
import { ago, html } from "./util.js";
import spikes from "./pages/spikes.js";
import strategy from "./pages/strategy.js";
import positions from "./pages/positions.js";
import review from "./pages/review.js";
import settings from "./pages/settings.js";

const PAGES = [spikes, strategy, positions, review, settings];
/** 全局刷新间隔：只刷新当前页签；页面在后台标签页时不发请求。 */
const REFRESH_MS = 30_000;
const HEALTH_MS = 10_000;
const MODE_LABELS = { off: "未开启下单", demo: "模拟盘", live: "实盘" };

const state = { page: null, mounted: new Set(), timer: null, auto: store.get("autoRefresh", "1") === "1" };
const ctx = { api, getJson, setHtmlIfChanged, store, showPage: (id) => showPage(id) };

function pageOf(id) {
  return PAGES.find((page) => page.id === id) ?? PAGES[0];
}

function showPage(id) {
  const page = pageOf(id);
  state.page = page;
  for (const item of PAGES) $(`page-${item.id}`).hidden = item.id !== page.id;
  for (const button of document.querySelectorAll(".nav-item")) {
    button.classList.toggle("active", button.dataset.page === page.id);
  }
  if (location.hash !== `#${page.id}`) history.replaceState(null, "", `#${page.id}`);
  store.set("page", page.id);
  const root = $(`page-${page.id}`);
  if (!state.mounted.has(page.id)) {
    state.mounted.add(page.id);
    page.mount(root, ctx);
  }
  refreshPage();
  schedule();
}

function refreshPage() {
  const page = state.page;
  if (page?.refresh) page.refresh($(`page-${page.id}`), ctx);
}

function schedule() {
  clearInterval(state.timer);
  if (!state.auto) return;
  state.timer = setInterval(() => {
    if (!document.hidden) refreshPage();
  }, state.page?.refreshMs ?? REFRESH_MS);
}

/** 顶栏的服务状态：正常是绿点，有问题变红并在页面顶部出横幅。 */
async function checkHealth() {
  const chip = $("freshness");
  const banner = $("banner");
  try {
    const health = await getJson("/healthz", { timeout: 8_000 });
    chip.className = health.ok ? "chip" : "chip bad";
    chip.textContent = health.ok ? `服务正常 · ${ago(health.checkedAt)}` : "服务有问题";
    banner.hidden = health.ok;
    if (!health.ok) setHtmlIfChanged(banner, html`后台服务有问题：${(health.problems ?? []).join("；")}`);
  } catch (error) {
    if (error?.status === 503 && error.body) {
      chip.className = "chip bad";
      chip.textContent = "服务有问题";
      banner.hidden = false;
      setHtmlIfChanged(banner, html`后台服务有问题：${(error.body.problems ?? []).join("；")}`);
    } else {
      chip.className = "chip bad";
      chip.textContent = "连不上服务";
      banner.hidden = false;
      setHtmlIfChanged(banner, html`连不上本机服务，请确认程序还在运行。`);
    }
  }
}

/** 顶栏徽章和令牌面板里的交易模式（实盘时变红）。 */
async function checkMode() {
  const badge = $("mode-badge");
  try {
    const status = await getJson("/api/trading");
    const mode = status.enabled ? status.mode : "off";
    badge.textContent = MODE_LABELS[mode] ?? mode;
    badge.className = `badge${mode === "live" ? " live" : mode === "demo" ? " demo" : ""}`;
    $("token-mode").textContent = status.problem ? `${MODE_LABELS[mode]}（${status.problem}）` : MODE_LABELS[mode];
    document.documentElement.dataset.mode = mode;
    $("token-state").textContent = "已连接";
  } catch (error) {
    badge.textContent = "未连接";
    badge.className = "badge";
    $("token-mode").textContent = "—";
    $("token-state").textContent = error instanceof Error ? error.message : "读取失败";
  }
}

function setTheme(theme) {
  document.documentElement.setAttribute("data-theme", theme);
  store.set("theme", theme);
}

function wire() {
  $("nav").addEventListener("click", (event) => {
    const button = event.target instanceof Element ? event.target.closest(".nav-item") : null;
    if (button) showPage(button.dataset.page);
  });
  $("theme-toggle").addEventListener("click", () => {
    setTheme(document.documentElement.getAttribute("data-theme") === "light" ? "dark" : "light");
  });
  const auto = $("auto-refresh");
  auto.checked = state.auto;
  auto.addEventListener("change", () => {
    state.auto = auto.checked;
    store.set("autoRefresh", state.auto ? "1" : "0");
    schedule();
  });
  const panel = $("token-panel");
  $("token-toggle").addEventListener("click", () => {
    panel.hidden = !panel.hidden;
    $("token-toggle").setAttribute("aria-expanded", String(!panel.hidden));
  });
  $("token-save").addEventListener("click", () => {
    const value = $("token-input").value.trim();
    if (!/^[0-9a-f]{64}$/i.test(value)) {
      $("token-state").textContent = "令牌要是 64 位十六进制字符。";
      return;
    }
    setToken(value);
    $("token-input").value = "";
    void checkMode();
    refreshPage();
  });
  $("token-clear").addEventListener("click", () => {
    setToken(null);
    void checkMode();
    refreshPage();
  });
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) refreshPage();
  });
  window.addEventListener("hashchange", () => showPage(location.hash.slice(1)));
}

function main() {
  wire();
  $("token-state").textContent = token() ? "已带上" : "没有令牌";
  showPage(location.hash.slice(1) || store.get("page", "spikes"));
  void checkHealth();
  void checkMode();
  setInterval(() => { if (!document.hidden) void checkHealth(); }, HEALTH_MS);
  setInterval(() => { if (!document.hidden) void checkMode(); }, REFRESH_MS);
}

main();
