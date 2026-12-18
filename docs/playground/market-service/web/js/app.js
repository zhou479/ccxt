// 页面外壳：页签切换、定时刷新、健康状态、明暗主题、顶栏的「模式」长条（切换交易模式、令牌）。各页签的内容在 pages/ 里，
// 每页导出 { id, mount(root, ctx), refresh?(root, ctx), refreshMs? }。

import { $, api, getJson, setHtmlIfChanged, setToken, store, token } from "./core.js";
import { ago, html } from "./util.js";
import spikes from "./pages/spikes.js";
import strategy from "./pages/strategy.js";
import positions from "./pages/positions.js";
import settings from "./pages/settings.js";

// 调试模式从磁盘读取页面，但资源清单编译在服务中。老进程缺少新模块时其余页签仍可用。
const shadow = {
  id: "shadow",
  mount(root, ctx) {
    this.ready = import("./pages/shadow.js").then(({ default: page }) => {
      page.mount(root, ctx);
      return page;
    }).catch(() => {
      ctx.setHtmlIfChanged(root, html`<div class="notice warn">未能加载影子交易页。若刚更新了代码，请重新编译并启动本机工作台，再刷新页面。</div>`);
    });
  },
  async refresh(root, ctx) {
    const page = await this.ready;
    if (page && !root.hidden) return page.refresh(root, ctx);
  },
};
const PAGES = [spikes, strategy, shadow, positions, settings];
/** 全局刷新间隔：只刷新当前页签；页面在后台标签页时不发请求。 */
const REFRESH_MS = 30_000;
const HEALTH_MS = 10_000;
const MODE_LABELS = { off: "未开启下单", demo: "模拟盘", live: "实盘" };
const DINGTALK = { unconfigured: "钉钉推送没配置，告警不会推送", invalid: "钉钉 Webhook 格式不对" };

const state = { page: null, mounted: new Set(), timer: null, auto: store.get("autoRefresh", "1") === "1", trading: null, switching: false, message: "" };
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

/** 顶栏徽章和「模式」长条：当前模式（实盘时变红）、哪些模式在 .env 里配好了、钉钉有没有配置。 */
async function checkMode() {
  const badge = $("mode-badge");
  const [trading, dingTalk] = await Promise.allSettled([getJson("/api/trading"), getJson("/api/strategy-notifications")]);
  if (trading.status !== "fulfilled") {
    state.trading = null;
    badge.textContent = "未连接";
    badge.className = "badge";
    $("token-state").textContent = trading.reason instanceof Error ? trading.reason.message : "读取失败";
    paintStrip([]);
    return;
  }
  const status = trading.value;
  state.trading = status;
  const mode = status.enabled ? status.mode : "off";
  badge.textContent = MODE_LABELS[mode] ?? mode;
  badge.className = `badge${mode === "live" ? " live" : mode === "demo" ? " demo" : ""}`;
  badge.title = status.problem ?? "";
  document.documentElement.dataset.mode = mode;
  $("token-state").textContent = "已连接";
  const warnings = [];
  if (status.problem) warnings.push(`${MODE_LABELS[status.mode] ?? status.mode}没配置好：${status.problem}`);
  const dingStatus = dingTalk.status === "fulfilled" ? dingTalk.value.status : null;
  if (DINGTALK[dingStatus]) warnings.push(DINGTALK[dingStatus]);
  paintStrip(warnings);
}

function paintStrip(warnings) {
  const status = state.trading;
  const current = status ? (status.problem ? null : status.mode) : null;
  for (const button of document.querySelectorAll("#mode-seg [data-mode]")) {
    const mode = button.dataset.mode;
    const info = status?.modes?.[mode];
    const ready = mode === "off" || info?.ready === true;
    button.classList.toggle("on", mode === current);
    button.classList.toggle("live", mode === "live" && mode === current);
    button.disabled = !status || state.switching || !ready;
    button.title = ready ? "" : `没配置：${info?.problem ?? "密钥没配置（.env）。"}填写后重启服务。`;
    button.setAttribute("aria-pressed", String(mode === current));
  }
  const missing = ["demo", "live"].filter((mode) => status?.modes?.[mode] && !status.modes[mode].ready).map((mode) => MODE_LABELS[mode]);
  const notes = [
    state.message,
    ...warnings,
    missing.length ? `${missing.join("、")}没配置（密钥在 .env 里填，改完重启服务）` : "",
  ].filter(Boolean);
  $("mode-note").textContent = notes.join(" · ");
  $("mode-note").className = `strip-note ${warnings.length ? "warn-text" : "muted"}`;
  const toggle = $("token-toggle");
  toggle.classList.toggle("warn", warnings.length > 0);
}

async function switchMode(mode, confirm) {
  const status = state.trading;
  if (!status) return;
  state.switching = true;
  state.message = "正在切换…";
  paintStrip([]);
  const result = await api("/api/trading/mode", "PUT", { mode, accountRevision: status.accountRevision, confirm });
  state.switching = false;
  state.message = result.ok ? `已切换到${mode === "off" ? "关闭下单" : MODE_LABELS[mode]}。` : `没切换成功：${result.error}`;
  if (result.ok) {
    $("mode-confirm").hidden = true;
    $("mode-confirm-input").value = "";
  }
  await checkMode();
  refreshPage();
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
  $("mode-seg").addEventListener("click", (event) => {
    const button = event.target instanceof Element ? event.target.closest("[data-mode]") : null;
    if (!button || button.disabled || button.classList.contains("on")) return;
    if (button.dataset.mode === "live") {
      $("mode-confirm").hidden = false;
      $("mode-confirm-input").focus();
      return;
    }
    $("mode-confirm").hidden = true;
    void switchMode(button.dataset.mode);
  });
  $("mode-confirm-ok").addEventListener("click", () => {
    const text = $("mode-confirm-input").value.trim();
    if (text !== "实盘") {
      state.message = "要输入「实盘」两个字才能切换。";
      void checkMode();
      return;
    }
    void switchMode("live", text);
  });
  $("mode-confirm-cancel").addEventListener("click", () => {
    $("mode-confirm").hidden = true;
    $("mode-confirm-input").value = "";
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
