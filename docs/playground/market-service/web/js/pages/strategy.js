// 「策略」页签（规则）：左边是异动规则和交易保护规则，右边是保存前的预估、启停和钉钉开关。
// 表单只画一次，自动刷新只更新右边的状态，不会冲掉正在输入的内容；有未保存修改时，刷新也不覆盖草稿。

import { $, latest } from "../core.js";
import { html, sectionHead } from "../util.js";

const WORKER = { connected: "运行中 · 行情已连接", connecting: "运行中 · 正在连接行情", idle: "空闲", offline: "监控进程离线" };
const DINGTALK = { ready: "已配置", unconfigured: "还没配置", paused: "已暂停", invalid: "配置有误", "config-unavailable": "读不到配置" };
const LIMIT_FIELDS = [
  ["maxNotional", "单笔上限（USDT）", "每笔开仓最多多少钱"],
  ["maxOpenTrades", "同时持仓（笔）", "进行中的交易最多几笔"],
  ["maxLeverage", "杠杆上限（倍）", "1 到 20 倍"],
  ["dailyLossLimit", "每日亏损上限（USDT）", "北京时间当天已实现亏损到这个数就暂停开新仓"],
  ["symbolCooldownMinutes", "单币冷却（分钟）", "同一个币平仓后多久不再开仓，0 表示不冷却"],
  ["maxSlippagePercent", "滑点上限（%）", "限价最多比买一 / 卖一差多少，0.05 到 5"],
];

const state = {
  monitor: null, trading: null, dingTalk: null, error: "",
  ruleDirty: false, limitsDirty: false, preview: null, previewError: "", loosened: null, previewTimer: null,
};

const skeleton = () => html`
  ${sectionHead({ eyebrow: "rules · 规则", title: "策略", description: "异动规则决定什么时候告警；交易保护规则管住每一笔下单。保存前右边会按新规则预估最近 24 小时会触发几次。" })}
  <div id="strategy-error"></div>
  <div class="workspace">
    <div class="main-col">
      <form class="card form" id="rule-form" novalidate>
        <h2 class="card-title">异动规则 <span id="rule-dirty" class="tag warn" hidden>有未保存修改</span></h2>
        <div class="form-grid">
          <label for="rule-seconds">时间窗口（10–300 秒）</label>
          <input id="rule-seconds" inputmode="numeric" data-rule>
          <label class="check"><input type="checkbox" id="rule-up-on" data-rule> 上涨幅度（2%–100%）</label>
          <input id="rule-up" inputmode="decimal" data-rule aria-label="上涨幅度（%）">
          <label class="check"><input type="checkbox" id="rule-down-on" data-rule> 下跌幅度（2%–100%）</label>
          <input id="rule-down" inputmode="decimal" data-rule aria-label="下跌幅度（%）">
          <label for="rule-multiple">告警成交额倍数（2–100 倍）</label>
          <input id="rule-multiple" inputmode="decimal" data-rule>
        </div>
        <p class="muted">例：窗口 30 秒、上涨 5%、倍数 3 —— 30 秒内涨了 5% 且这 30 秒的成交额达到平时的 3 倍就告警。
          平时 = 前 1 小时 60 根 1 分钟成交额的中位数，按窗口长度换算。告警后每涨一档（再涨 5%）升一级。</p>
        <div class="controls">
          <button type="submit" class="btn primary">保存规则</button>
          <button type="button" class="btn ghost" id="rule-revert">撤销修改</button>
          <span id="rule-message" class="muted"></span>
        </div>
      </form>
      <form class="card form" id="limits-form" novalidate>
        <h2 class="card-title">交易保护规则 <span id="limits-mode" class="badge">—</span>
          <span id="limits-dirty" class="tag warn" hidden>有未保存修改</span></h2>
        <div id="limits-notice"></div>
        <div class="form-grid">
          ${LIMIT_FIELDS.map(([key, label, help]) => html`
            <label for="limit-${key}" title="${help}">${label}</label>
            <input id="limit-${key}" inputmode="decimal" data-limit="${key}" title="${help}">`)}
        </div>
        <p class="muted">模拟盘和实盘分开保存，模拟盘设的大上限不会带到实盘。收紧随时生效；放宽要先确认。保存后立即对新开仓生效，进行中的交易不受影响。</p>
        <div id="limits-confirm"></div>
        <div class="controls">
          <button type="submit" class="btn primary">保存交易保护规则</button>
          <button type="button" class="btn ghost" id="limits-revert">撤销修改</button>
          <span id="limits-message" class="muted"></span>
        </div>
      </form>
    </div>
    <aside class="side">
      <div class="card" id="rule-preview"></div>
      <div class="card" id="rule-switches"></div>
    </aside>
  </div>`;

function savedRule() {
  return state.monitor?.configured ? state.monitor.rule : null;
}

/** 从输入框读出草稿规则；不合法时返回错误说明。 */
function draftRule() {
  const seconds = Number($("rule-seconds").value);
  const upOn = $("rule-up-on").checked;
  const downOn = $("rule-down-on").checked;
  const up = Number($("rule-up").value);
  const down = Number($("rule-down").value);
  const multiple = Number($("rule-multiple").value);
  const percentOk = (value) => Number.isFinite(value) && value >= 2 && value <= 100;
  if (!Number.isInteger(seconds) || seconds < 10 || seconds > 300) return { error: "时间窗口要是 10 到 300 之间的整数秒。" };
  if (!upOn && !downOn) return { error: "上涨和下跌至少勾一个。" };
  if (upOn && !percentOk(up)) return { error: "上涨幅度要在 2% 到 100% 之间。" };
  if (downOn && !percentOk(down)) return { error: "下跌幅度要在 2% 到 100% 之间。" };
  if (!Number.isFinite(multiple) || multiple < 2 || multiple > 100) return { error: "成交额倍数要在 2 到 100 之间。" };
  const saved = savedRule();
  return { rule: { enabled: saved?.enabled ?? false, notify: saved?.notify ?? false, seconds, up: upOn ? up : null, down: downOn ? -down : null, turnoverMultiple: multiple } };
}

function fillRule(rule) {
  const value = rule ?? { seconds: 30, up: null, down: -5, turnoverMultiple: 3 };
  $("rule-seconds").value = value.seconds;
  $("rule-up-on").checked = value.up !== null;
  $("rule-up").value = value.up ?? 5;
  $("rule-down-on").checked = value.down !== null;
  $("rule-down").value = Math.abs(value.down ?? -5);
  $("rule-multiple").value = value.turnoverMultiple;
  $("rule-up").disabled = !$("rule-up-on").checked;
  $("rule-down").disabled = !$("rule-down-on").checked;
}

function draftLimits() {
  const limits = {};
  for (const [key] of LIMIT_FIELDS) limits[key] = Number($(`limit-${key}`).value);
  return limits;
}

function fillLimits(limits) {
  for (const [key] of LIMIT_FIELDS) $(`limit-${key}`).value = limits?.[key] ?? "";
}

function renderSide(ctx) {
  const saved = savedRule();
  const running = saved?.enabled === true;
  const preview = state.preview;
  ctx.setHtmlIfChanged($("rule-preview"), html`
    <h2 class="card-title">按草稿规则预估 <span class="muted">最近 24 小时</span></h2>
    ${state.previewError ? html`<div class="notice error">${state.previewError}</div>`
      : !preview ? html`<p class="muted">改动规则后这里会估算会告警几次。</p>`
      : !preview.comparable ? html`<div class="notice warn">${preview.note}</div>`
      : html`
        <div class="stats">
          <div class="stat"><div class="stat-label">草稿规则</div><div class="stat-value">${preview.lowerBound ? "≥ " : ""}${preview.matched}</div><div class="stat-note">次告警</div></div>
          <div class="stat"><div class="stat-label">现在的规则</div><div class="stat-value">${preview.current}</div><div class="stat-note">次告警</div></div>
        </div>
        <p class="muted">统计了 ${preview.considered} 次记下的异动（每轮只算第一档）。${preview.note}</p>`}`);
  const dingTalk = state.dingTalk;
  ctx.setHtmlIfChanged($("rule-switches"), html`
    <h2 class="card-title">启停</h2>
    <div class="kv"><span>异动监控</span><strong>${running ? (WORKER[state.monitor?.worker] ?? state.monitor?.worker) : "已停止"}</strong></div>
    <div class="kv"><span>钉钉通知</span><strong>${saved?.notify ? "开" : "关"}（钉钉${DINGTALK[dingTalk] ?? "状态未知"}）</strong></div>
    <div class="controls">
      <button type="button" class="btn ${running ? "danger" : "primary"}" data-switch="enabled" ${saved ? "" : "disabled"}>${running ? "停止异动监控" : "启用异动监控"}</button>
      <button type="button" class="btn ghost" data-switch="notify" ${saved ? "" : "disabled"}>${saved?.notify ? "关掉钉钉通知" : "打开钉钉通知"}</button>
    </div>
    ${saved ? "" : html`<p class="muted">先保存一次规则，才能启用。</p>`}
    ${dingTalk !== "ready" ? html`<p class="muted">钉钉要先配置 Webhook：到 <a href="#settings">「设置」页签</a> 填写。</p>` : ""}
    <p class="muted">停止只是不再告警；已经开的仓位照常由止损止盈和最长持仓时间管理。</p>`);
  const trading = state.trading;
  const mode = trading?.enabled ? trading.mode : "off";
  $("limits-mode").textContent = { demo: "模拟盘", live: "实盘", off: "未开启下单" }[mode] ?? mode;
  $("limits-mode").className = `badge${mode === "live" ? " live" : mode === "demo" ? " demo" : ""}`;
  ctx.setHtmlIfChanged($("limits-notice"), mode === "off"
    ? html`<div class="notice warn">还没登录币安账号，交易保护规则改不了。请先到 <a href="#settings">「设置」页签</a> 登录模拟盘或实盘。</div>` : html``);
  for (const input of document.querySelectorAll("[data-limit]")) input.disabled = mode === "off";
  $("rule-dirty").hidden = !state.ruleDirty;
  $("limits-dirty").hidden = !state.limitsDirty;
  ctx.setHtmlIfChanged($("strategy-error"), state.error ? html`<div class="notice error">${state.error}</div>` : html``);
}

function schedulePreview(ctx) {
  clearTimeout(state.previewTimer);
  state.previewTimer = setTimeout(async () => {
    const draft = draftRule();
    if (draft.error) {
      state.preview = null;
      state.previewError = draft.error;
      renderSide(ctx);
      return;
    }
    const ticket = latest("rule-preview");
    const result = await ctx.api("/api/markets/background-monitor/preview", "POST", draft.rule);
    if (!ticket.current()) return;
    state.preview = result.ok ? result.body : null;
    state.previewError = result.ok ? "" : result.error;
    renderSide(ctx);
  }, 400);
}

/** 保存规则。`fromForm` 为 false 时（启停、钉钉开关）不动正在编辑的草稿。 */
async function saveRule(ctx, rule, message, fromForm = true) {
  const result = await ctx.api("/api/markets/background-monitor", "PUT", rule);
  if (result.ok) {
    state.monitor = result.body;
    if (fromForm || !state.ruleDirty) {
      state.ruleDirty = false;
      fillRule(savedRule());
    }
    $("rule-message").textContent = message;
    schedulePreview(ctx);
  } else {
    $("rule-message").textContent = result.error;
  }
  renderSide(ctx);
}

async function saveLimits(ctx, confirm) {
  const limits = draftLimits();
  const result = await ctx.api("/api/trading/limits", "PUT", { ...limits, confirm });
  if (result.status === 409 && result.body?.loosened) {
    state.loosened = result.body.loosened;
    ctx.setHtmlIfChanged($("limits-confirm"), html`<div class="notice warn">
      <p>这次修改放宽了交易保护：${state.loosened.join("；")}。</p>
      <label><input type="checkbox" id="limits-ack"> 我已了解：放宽后立即对新开仓生效</label>
      <div class="controls"><button type="button" class="btn danger" id="limits-force">确认保存</button></div>
    </div>`);
    $("limits-message").textContent = "";
    return;
  }
  ctx.setHtmlIfChanged($("limits-confirm"), html``);
  state.loosened = null;
  if (result.ok) {
    state.limitsDirty = false;
    $("limits-message").textContent = "已保存，立即对新开仓生效。";
    await refreshData(ctx);
  } else {
    $("limits-message").textContent = result.error;
  }
  renderSide(ctx);
}

async function refreshData(ctx) {
  const ticket = latest("strategy");
  const [monitor, trading, dingTalk] = await Promise.allSettled([
    ctx.getJson("/api/markets/background-monitor"), ctx.getJson("/api/trading"), ctx.getJson("/api/strategy-notifications"),
  ]);
  if (!ticket.current()) return;
  const errors = [];
  if (monitor.status === "fulfilled") state.monitor = monitor.value; else errors.push(monitor.reason?.message);
  if (trading.status === "fulfilled") state.trading = trading.value; else errors.push(trading.reason?.message);
  state.dingTalk = dingTalk.status === "fulfilled" ? dingTalk.value.status : null;
  state.error = errors.filter(Boolean).join("；");
  if (!state.ruleDirty) fillRule(savedRule());
  if (!state.limitsDirty && state.trading?.limits) fillLimits(state.trading.limits);
}

export default {
  id: "strategy",
  mount(root, ctx) {
    ctx.setHtmlIfChanged(root, skeleton());
    fillRule(null);
    const ruleForm = $("rule-form");
    ruleForm.addEventListener("input", () => {
      $("rule-up").disabled = !$("rule-up-on").checked;
      $("rule-down").disabled = !$("rule-down-on").checked;
      state.ruleDirty = true;
      $("rule-message").textContent = "";
      renderSide(ctx);
      schedulePreview(ctx);
    });
    ruleForm.addEventListener("submit", (event) => {
      event.preventDefault();
      const draft = draftRule();
      if (draft.error) { $("rule-message").textContent = draft.error; return; }
      void saveRule(ctx, draft.rule, "已保存，异动监控马上按新规则运行。");
    });
    $("rule-revert").addEventListener("click", () => {
      state.ruleDirty = false;
      fillRule(savedRule());
      $("rule-message").textContent = "已撤销修改。";
      state.preview = null;
      renderSide(ctx);
    });
    const limitsForm = $("limits-form");
    limitsForm.addEventListener("input", (event) => {
      if (!(event.target instanceof HTMLInputElement) || !event.target.dataset.limit) return;
      state.limitsDirty = true;
      ctx.setHtmlIfChanged($("limits-confirm"), html``);
      $("limits-message").textContent = "";
      renderSide(ctx);
    });
    limitsForm.addEventListener("submit", (event) => { event.preventDefault(); void saveLimits(ctx, false); });
    limitsForm.addEventListener("click", (event) => {
      if (!(event.target instanceof Element) || event.target.id !== "limits-force") return;
      if (!$("limits-ack")?.checked) { $("limits-message").textContent = "请先勾选「我已了解」。"; return; }
      void saveLimits(ctx, true);
    });
    $("limits-revert").addEventListener("click", () => {
      state.limitsDirty = false;
      fillLimits(state.trading?.limits);
      ctx.setHtmlIfChanged($("limits-confirm"), html``);
      $("limits-message").textContent = "已撤销修改。";
      renderSide(ctx);
    });
    $("rule-switches").addEventListener("click", (event) => {
      const button = event.target instanceof Element ? event.target.closest("[data-switch]") : null;
      const saved = savedRule();
      if (!button || !saved) return;
      if (button.dataset.switch === "enabled") {
        void saveRule(ctx, { ...saved, enabled: !saved.enabled }, saved.enabled ? "已停止异动监控。" : "已启用异动监控。", false);
      } else {
        if (!saved.notify && state.dingTalk !== "ready") { $("rule-message").textContent = "钉钉还没配置好，先去配置 Webhook。"; return; }
        void saveRule(ctx, { ...saved, notify: !saved.notify }, saved.notify ? "已关掉钉钉通知。" : "已打开钉钉通知。", false);
      }
    });
    renderSide(ctx);
  },
  async refresh(root, ctx) {
    await refreshData(ctx);
    renderSide(ctx);
  },
};
