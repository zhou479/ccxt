// 「设置」页里的交易保护规则（原来的「策略」页签）：单笔上限、同时持仓、杠杆、每日亏损、单币冷却、滑点上限。
// 表单只画一次，自动刷新只更新模式和提示，不会冲掉正在输入的内容；有未保存修改时，刷新也不覆盖草稿。

import { $ } from "../core.js";
import { html } from "../util.js";

const FIELDS = [
  ["maxNotional", "单笔上限", "USDT", "每笔开仓最多多少钱"],
  ["maxOpenTrades", "同时持仓", "笔", "进行中的交易最多几笔"],
  ["maxLeverage", "杠杆上限", "倍", "1 到 20 倍"],
  ["dailyLossLimit", "每日亏损上限", "USDT", "北京时间当天已实现亏损到这个数就暂停开新仓"],
  ["symbolCooldownMinutes", "单币冷却", "分钟", "同一个币平仓后多久不再开仓，0 表示不冷却"],
  ["maxSlippagePercent", "滑点上限", "%", "限价最多比买一 / 卖一差多少，0.05 到 5"],
];
const MODE = { demo: "模拟盘", live: "实盘", off: "未开启下单" };

const state = { trading: null, dirty: false };
let onSaved = async () => {};

export const limitsSkeleton = () => html`
  <form class="card form" id="limits-form" novalidate>
    <h2 class="card-title">交易保护规则 <span id="limits-mode" class="badge">—</span>
      <span id="limits-dirty" class="tag warn" hidden>有未保存修改</span></h2>
    <div id="limits-notice"></div>
    <div class="inline-fields">
      ${FIELDS.map(([key, label, unit, help]) => html`
        <label title="${help}">${label} <input id="limit-${key}" class="mini" inputmode="decimal" data-limit="${key}" aria-label="${label}（${unit}）"> ${unit}</label>`)}
    </div>
    <div id="limits-confirm"></div>
    <div class="controls">
      <button type="submit" class="btn small primary">保存</button>
      <button type="button" class="btn small ghost" id="limits-revert">撤销修改</button>
      <span id="limits-message" class="muted"></span>
    </div>
    <p class="muted">模拟盘和实盘分开保存，模拟盘设的大上限不会带到实盘。收紧随时生效；放宽要先确认。保存后立即对新开仓生效，进行中的交易不受影响。</p>
  </form>`;

function draftLimits() {
  const limits = {};
  for (const [key] of FIELDS) limits[key] = Number($(`limit-${key}`).value);
  return limits;
}

function fillLimits(limits) {
  for (const [key] of FIELDS) $(`limit-${key}`).value = limits?.[key] ?? "";
}

function paint(ctx) {
  const trading = state.trading;
  const mode = trading?.enabled ? trading.mode : "off";
  $("limits-mode").textContent = MODE[mode] ?? mode;
  $("limits-mode").className = `badge${mode === "live" ? " live" : mode === "demo" ? " demo" : ""}`;
  ctx.setHtmlIfChanged($("limits-notice"), mode === "off"
    ? html`<div class="notice warn">还没开启下单，交易保护规则改不了。先在顶栏「模式」选择模拟盘或实盘。</div>` : html``);
  for (const input of document.querySelectorAll("[data-limit]")) input.disabled = mode === "off";
  $("limits-dirty").hidden = !state.dirty;
}

async function save(ctx, confirm) {
  const result = await ctx.api("/api/trading/limits", "PUT", { ...draftLimits(), confirm });
  if (result.status === 409 && result.body?.loosened) {
    ctx.setHtmlIfChanged($("limits-confirm"), html`<div class="notice warn">
      <p>这次修改放宽了交易保护：${result.body.loosened.join("；")}。</p>
      <label><input type="checkbox" id="limits-ack"> 我已了解：放宽后立即对新开仓生效</label>
      <div class="controls"><button type="button" class="btn small danger" id="limits-force">确认保存</button></div>
    </div>`);
    $("limits-message").textContent = "";
    return;
  }
  ctx.setHtmlIfChanged($("limits-confirm"), html``);
  if (result.ok) {
    state.dirty = false;
    $("limits-message").textContent = "已保存，立即对新开仓生效。";
    await onSaved();
  } else {
    $("limits-message").textContent = result.error;
  }
  paint(ctx);
}

export function mountLimits(ctx, saved) {
  onSaved = saved;
  const form = $("limits-form");
  form.addEventListener("input", (event) => {
    if (!(event.target instanceof HTMLInputElement) || !event.target.dataset.limit) return;
    state.dirty = true;
    ctx.setHtmlIfChanged($("limits-confirm"), html``);
    $("limits-message").textContent = "";
    paint(ctx);
  });
  form.addEventListener("submit", (event) => { event.preventDefault(); void save(ctx, false); });
  form.addEventListener("click", (event) => {
    if (!(event.target instanceof Element) || event.target.id !== "limits-force") return;
    if (!$("limits-ack")?.checked) { $("limits-message").textContent = "请先勾选「我已了解」。"; return; }
    void save(ctx, true);
  });
  $("limits-revert").addEventListener("click", () => {
    state.dirty = false;
    fillLimits(state.trading?.limits);
    ctx.setHtmlIfChanged($("limits-confirm"), html``);
    $("limits-message").textContent = "已撤销修改。";
    paint(ctx);
  });
  paint(ctx);
}

/** 定时刷新时调用：没有未保存修改时，输入框跟着已保存的规则走。 */
export function updateLimits(ctx, trading) {
  state.trading = trading;
  if (!state.dirty && trading?.limits) fillLimits(trading.limits);
  paint(ctx);
}
