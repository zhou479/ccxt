// 异动页顶部的规则条：启停、钉钉开关和规则参数都在这里改，不用跳到别的页签（参考 arb-bot：开关放在监控列表上方）。
// 表单只画一次；自动刷新只更新状态和按钮，有未保存修改时不会覆盖正在输入的参数。

import { $, latest } from "../core.js";
import { html } from "../util.js";

const WORKER = { connected: "运行中 · 行情已连接", connecting: "运行中 · 正在连接行情", idle: "空闲", offline: "监控进程离线" };
const DINGTALK = { ready: "已配置", unconfigured: "还没配置", paused: "已暂停", invalid: "配置有误", "config-unavailable": "读不到配置" };
const DEFAULT_RULE = { seconds: 30, up: null, down: -5, turnoverMultiple: 3 };

const state = { monitor: null, dingTalk: null, dirty: false, busy: false, preview: null, previewError: "", timer: null };
let onSaved = () => {};

export const ruleSkeleton = () => html`
  <form class="card rule-bar" id="rule-form" novalidate>
    <div class="controls">
      <span id="rule-status" class="chip stale">读取中</span>
      <button type="button" class="btn small primary" id="rule-toggle" disabled>启用监控</button>
      <button type="button" class="btn small ghost" id="rule-notify" disabled>钉钉通知：关</button>
      <span class="grow"></span>
      <span id="rule-preview" class="muted"></span>
    </div>
    <div class="controls rule-fields">
      <label title="10–300 秒">窗口 <input id="rule-seconds" class="mini" inputmode="numeric" aria-label="时间窗口（秒）"> 秒内</label>
      <label title="2%–100%"><input type="checkbox" id="rule-up-on" aria-label="监控上涨"> 涨 <input id="rule-up" class="mini" inputmode="decimal" aria-label="上涨幅度（%）"> %</label>
      <label title="2%–100%"><input type="checkbox" id="rule-down-on" aria-label="监控下跌"> 跌 <input id="rule-down" class="mini" inputmode="decimal" aria-label="下跌幅度（%）"> %</label>
      <label title="2–100 倍。平时 = 前 1 小时 60 根 1 分钟成交额的中位数，按窗口长度换算">成交额 ≥ 平时的 <input id="rule-multiple" class="mini" inputmode="decimal" aria-label="成交额倍数"> 倍</label>
      <button type="submit" class="btn small primary" id="rule-save" hidden>保存参数</button>
      <button type="button" class="btn small ghost" id="rule-revert" hidden>撤销</button>
      <span id="rule-message" class="muted"></span>
    </div>
  </form>`;

function savedRule() {
  return state.monitor?.configured ? state.monitor.rule : null;
}

/** 从输入框读出草稿规则；不合法时返回错误说明。启停和钉钉开关沿用已保存的值。 */
function draftRule() {
  const seconds = Number($("rule-seconds").value);
  const upOn = $("rule-up-on").checked;
  const downOn = $("rule-down-on").checked;
  const up = Number($("rule-up").value);
  const down = Number($("rule-down").value);
  const multiple = Number($("rule-multiple").value);
  const percentOk = (value) => Number.isFinite(value) && value >= 2 && value <= 100;
  if (!Number.isInteger(seconds) || seconds < 10 || seconds > 300) return { error: "窗口要是 10 到 300 之间的整数秒。" };
  if (!upOn && !downOn) return { error: "涨和跌至少勾一个。" };
  if (upOn && !percentOk(up)) return { error: "上涨幅度要在 2% 到 100% 之间。" };
  if (downOn && !percentOk(down)) return { error: "下跌幅度要在 2% 到 100% 之间。" };
  if (!Number.isFinite(multiple) || multiple < 2 || multiple > 100) return { error: "成交额倍数要在 2 到 100 之间。" };
  const saved = savedRule();
  return { rule: { enabled: saved?.enabled ?? false, notify: saved?.notify ?? false, seconds, up: upOn ? up : null, down: downOn ? -down : null, turnoverMultiple: multiple } };
}

function fillRule(rule) {
  const value = rule ?? DEFAULT_RULE;
  $("rule-seconds").value = value.seconds;
  $("rule-up-on").checked = value.up !== null;
  $("rule-up").value = value.up ?? 5;
  $("rule-down-on").checked = value.down !== null;
  $("rule-down").value = Math.abs(value.down ?? -5);
  $("rule-multiple").value = value.turnoverMultiple;
  syncDisabled();
}

function syncDisabled() {
  $("rule-up").disabled = !$("rule-up-on").checked;
  $("rule-down").disabled = !$("rule-down-on").checked;
}

function paint(ctx) {
  const saved = savedRule();
  const running = saved?.enabled === true;
  const status = $("rule-status");
  status.textContent = running ? (WORKER[state.monitor?.worker] ?? state.monitor?.worker ?? "运行中") : (saved ? "异动监控已停止" : "还没有保存过规则");
  status.className = `chip${running ? (state.monitor?.worker === "offline" ? " bad" : "") : " stale"}`;
  const toggle = $("rule-toggle");
  toggle.textContent = running ? "停止监控" : "启用监控";
  toggle.className = `btn small ${running ? "danger" : "primary"}`;
  toggle.disabled = state.busy || !state.monitor;
  const notify = $("rule-notify");
  const dingTalk = state.dingTalk === "ready" ? "" : `（钉钉${DINGTALK[state.dingTalk] ?? "状态未知"}）`;
  notify.textContent = `钉钉通知：${saved?.notify ? "开" : "关"}${dingTalk}`;
  notify.disabled = state.busy || !saved;
  $("rule-save").hidden = !state.dirty;
  $("rule-revert").hidden = !state.dirty;
  $("rule-save").disabled = state.busy;
  const preview = state.preview;
  ctx.setHtmlIfChanged($("rule-preview"), !state.dirty ? html``
    : state.previewError ? html`<span class="down">${state.previewError}</span>`
    : !preview ? html`正在按新参数估算…`
    : !preview.comparable ? html`${preview.note}`
    : html`按新参数，最近 24 小时会告警 <strong>${preview.lowerBound ? "≥ " : ""}${preview.matched}</strong> 次（现在 ${preview.current} 次）`);
}

function schedulePreview(ctx) {
  clearTimeout(state.timer);
  state.timer = setTimeout(async () => {
    const draft = draftRule();
    if (draft.error) {
      state.preview = null;
      state.previewError = draft.error;
      paint(ctx);
      return;
    }
    const ticket = latest("rule-preview");
    const result = await ctx.api("/api/markets/background-monitor/preview", "POST", draft.rule);
    if (!ticket.current()) return;
    state.preview = result.ok ? result.body : null;
    state.previewError = result.ok ? "" : result.error;
    paint(ctx);
  }, 400);
}

/** 保存规则。`fromForm` 为 false 时（启停、钉钉开关）不动正在编辑的参数。 */
async function save(ctx, rule, message, fromForm) {
  state.busy = true;
  paint(ctx);
  const result = await ctx.api("/api/markets/background-monitor", "PUT", rule);
  state.busy = false;
  if (result.ok) {
    state.monitor = result.body;
    if (fromForm || !state.dirty) {
      state.dirty = false;
      state.preview = null;
      fillRule(savedRule());
    }
    $("rule-message").textContent = message;
    onSaved(result.body);
  } else {
    $("rule-message").textContent = result.error;
  }
  paint(ctx);
}

export function mountRule(ctx, saved) {
  onSaved = saved;
  fillRule(null);
  const form = $("rule-form");
  form.addEventListener("input", () => {
    syncDisabled();
    state.dirty = true;
    state.preview = null;
    state.previewError = "";
    $("rule-message").textContent = "";
    paint(ctx);
    schedulePreview(ctx);
  });
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    const draft = draftRule();
    if (draft.error) { $("rule-message").textContent = draft.error; return; }
    void save(ctx, draft.rule, savedRule()?.enabled ? "已保存，马上按新参数监控。" : "已保存（监控还没启用）。", true);
  });
  $("rule-revert").addEventListener("click", () => {
    state.dirty = false;
    state.preview = null;
    fillRule(savedRule());
    $("rule-message").textContent = "已撤销修改。";
    paint(ctx);
  });
  $("rule-toggle").addEventListener("click", () => {
    const current = savedRule();
    if (!current) {
      // 第一次用：按输入框里的参数保存并启用。
      const draft = draftRule();
      if (draft.error) { $("rule-message").textContent = draft.error; return; }
      void save(ctx, { ...draft.rule, enabled: true }, "已保存并启用异动监控。", true);
      return;
    }
    void save(ctx, { ...current, enabled: !current.enabled }, current.enabled ? "已停止异动监控。" : "已启用异动监控。", false);
  });
  $("rule-notify").addEventListener("click", () => {
    const current = savedRule();
    if (!current) return;
    if (!current.notify && state.dingTalk !== "ready") {
      $("rule-message").innerHTML = '钉钉还没配置好，先到 <a href="#settings">「设置」页签</a> 填写 Webhook。';
      return;
    }
    void save(ctx, { ...current, notify: !current.notify }, current.notify ? "已关掉钉钉通知。" : "已打开钉钉通知。", false);
  });
  paint(ctx);
}

/** 定时刷新时调用：更新状态和按钮；没有未保存修改时，输入框跟着已保存的规则走。 */
export function updateRule(ctx, monitor, dingTalk) {
  if (monitor) state.monitor = monitor;
  if (dingTalk !== undefined) state.dingTalk = dingTalk;
  if (!state.dirty && !state.busy) fillRule(savedRule());
  paint(ctx);
}
