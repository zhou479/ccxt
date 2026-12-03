// 「设置」页签：账号与推送的配置状态（密钥和钉钉都在 .env 里，这里只读，不显示变量名）、交易保护规则、测试下单和后台服务状态。
// 表单骨架只画一次，定时刷新只更新各区块里的状态，不会冲掉正在输入的内容。
// 页面上不填、不保存任何密钥；切换模拟盘 / 实盘在顶栏「模式」。测试下单和策略下单走同一套检查：先预览、再确认，实盘手输币种名。

import { amount, ago, emptyState, fixed, html, percent, sectionHead, toHtml, when } from "../util.js";
import { $, delegate, latest } from "../core.js";
import { limitsSkeleton, mountLimits, updateLimits } from "./limits.js";

const MODE = { off: "关闭下单", demo: "模拟盘", live: "实盘" };
const DINGTALK = {
  ready: ["已配置", "up"], unconfigured: ["没配置", "missing"],
  invalid: ["Webhook 格式不对", "down"],
  "rate-limited": ["发得太频繁，稍后再试", "warn"], failed: ["钉钉没收到，检查机器人设置", "down"], sent: ["已发送", "up"],
};

const state = { trading: null, dingtalk: null, plan: null, request: null, confirm: "", locked: false, orderBusy: false };

function skeleton() {
  return html`
    ${sectionHead({ eyebrow: "settings · 设置", title: "设置", description: "账号与推送的状态、交易保护规则和测试下单。密钥和钉钉在 .env 里配置，改完重启服务；切换模拟盘 / 实盘在顶栏「模式」。" })}
    <div class="card">
      <h2 class="card-title">账号与推送</h2>
      <div id="set-account"></div>
      <form class="controls" id="dingtalk-test" autocomplete="off">
        <input name="text" maxlength="500" class="grow-input" placeholder="钉钉测试内容（可不填）" aria-label="钉钉测试内容">
        <button type="submit" class="btn small">发一条钉钉测试</button>
        <span class="muted" id="dingtalk-message" role="status"></span>
      </form>
    </div>
    ${limitsSkeleton()}
    <div class="card">
      <h2 class="card-title">测试下单 <span class="muted">手动指定方向，检查和策略下单完全一样</span></h2>
      <div id="set-order"></div>
      <form class="form" id="order-form" autocomplete="off">
        <div class="inline-fields">
          <label>交易对 <input name="symbol" class="mid" value="DOGEUSDT" spellcheck="false" aria-label="交易对"></label>
          <label>方向 <select name="direction" aria-label="方向"><option value="long">做多</option><option value="short">做空</option></select></label>
          <label>金额 <input name="notional" class="mini" type="number" min="1" step="any" value="20" aria-label="金额（USDT，名义价值）"> USDT</label>
          <label>杠杆 <input name="leverage" class="mini" type="number" min="1" step="1" value="2" aria-label="杠杆"> 倍</label>
          <label>止损 <input name="stopLossPercent" class="mini" type="number" min="0.1" step="any" value="1" aria-label="止损 %"> %</label>
          <label>止盈 <input name="takeProfitPercent" class="mini" type="number" min="0.1" step="any" value="1" aria-label="止盈 %"> %</label>
          <label>最长持仓 <input name="holdMinutes" class="mini" type="number" min="1" step="1" value="5" aria-label="最长持仓（分钟）"> 分钟</label>
          <button type="submit" class="btn small" id="order-preview">预览</button>
        </div>
      </form>
      <div id="set-order-plan" role="status"></div>
    </div>
    <div id="set-system"></div>`;
}

function readyTag(ready) {
  return ready ? html`<span class="tag up">已配置</span>` : html`<span class="tag missing">没配置</span>`;
}

function accountView() {
  const status = state.trading;
  if (!status) return html`<p class="muted">正在读取…</p>`;
  const balance = status.balance;
  const modes = status.modes ?? {};
  const [dingLabel, dingTone] = DINGTALK[state.dingtalk] ?? [state.dingtalk ?? "正在读取", ""];
  return html`<div class="config-list">
      <span class="muted">当前模式</span>
      <span><span class="badge ${status.mode}">${MODE[status.mode] ?? status.mode}</span>
        ${status.mode === "off" ? "" : status.enabled ? html`<span class="tag up">已连接</span>` : html`<span class="tag missing">未就绪</span>`}</span>
      <span class="muted">${balance?.available !== undefined ? `可用 ${fixed(balance.available, 2)} USDT · ` : ""}在顶栏「模式」切换</span>
      <span class="muted">模拟盘</span><span>${readyTag(modes.demo?.ready)}</span><span class="muted">${modes.demo?.ready ? "" : modes.demo?.problem ?? ""}</span>
      <span class="muted">实盘</span><span>${readyTag(modes.live?.ready)}</span><span class="muted">${modes.live?.ready ? "" : modes.live?.problem ?? ""}</span>
      <span class="muted">钉钉推送</span><span><span class="tag ${dingTone}">${dingLabel}</span></span>
      <span class="muted">${state.dingtalk === "ready" ? "推不推送由「异动」页的钉钉开关决定" : "没配置时告警只在页面上显示"}</span>
    </div>
    ${balance?.error ? html`<div class="notice warn">余额读取失败：${balance.error}</div>` : ""}
    ${status.problem && status.mode !== "off" ? html`<div class="notice warn">${MODE[status.mode]}没配置好：${status.problem}</div>` : ""}
    ${status.mode === "live" ? html`<div class="notice error">现在是实盘：下单用的是真实资金，平仓和一键全平都要手输确认词。</div>` : ""}
    <p class="muted">币安 API 只开「读取」和「合约交易」权限，不要开提现，最好绑定本机 IP。缺哪些配置，启动时终端里会写明。</p>`;
}

function orderStatusView() {
  const status = state.trading;
  if (!status) return "";
  if (!status.enabled) return html`<div class="notice warn">先在顶栏「模式」选择模拟盘或实盘（密钥在 .env 里配置）。</div>`;
  const limits = status.limits;
  return html`<p class="muted">${MODE[status.mode]} · 单笔不超过 ${amount(limits.maxNotional)} USDT · 杠杆不超过 ${limits.maxLeverage} 倍 ·
    同时最多 ${limits.maxOpenTrades} 笔 · 价格保护 ${fixed(limits.maxSlippagePercent, 2)}%（在上面的交易保护规则里改）</p>`;
}

function planView() {
  if (state.locked) {
    return html`<div class="notice error">${state.message} 请先到「持仓」页的交易记录和币安核对，确认没问题后点
      <button type="button" class="btn small" data-action="unlock">再下一笔</button></div>`;
  }
  const plan = state.plan;
  const message = state.message ? html`<div class="notice ${state.messageKind ?? "warn"}">${state.message}</div>` : "";
  if (!plan) return message;
  const long = plan.side === "long";
  return html`${message}<div class="confirm-box">
    <div class="kv"><span>${plan.symbol} ${long ? "做多" : "做空"} · ${MODE[plan.mode]}</span><strong>${fixed(plan.amount, 6)} 个 ≈ ${fixed(plan.notional, 2)} USDT</strong></div>
    <div class="kv"><span>最优价 / 限价（最多差 ${fixed(plan.maxSlippagePercent, 2)}%）</span><strong>${fixed(plan.bestPrice, 8)} / ${fixed(plan.limitPrice, 8)}</strong></div>
    <div class="kv"><span>按盘口预估成交价</span><strong>${fixed(plan.expectedPrice, 8)}（滑点 ${percent(plan.expectedSlippagePercent, 3)}）</strong></div>
    <div class="kv"><span>保证金 / 账户可用</span><strong>${fixed(plan.margin, 2)} / ${plan.available === null ? "读不到" : fixed(plan.available, 2)} USDT · ${plan.leverage} 倍</strong></div>
    <div class="kv"><span>止损 / 止盈（按预估价算）</span><strong>${fixed(plan.stopLoss, 8)} / ${fixed(plan.takeProfit, 8)}</strong></div>
    <div class="kv"><span>最长持仓</span><strong>${plan.maxHoldMinutes} 分钟</strong></div>
    ${(plan.warnings ?? []).map((warning) => html`<div class="notice warn">${warning}</div>`)}
    ${plan.confirmRequired ? html`<p><label for="order-confirm">实盘，请输入 ${plan.symbol} 确认：</label> <input id="order-confirm" autocomplete="off" value="${state.confirm}"></p>` : ""}
    <div class="controls">
      <button type="button" class="btn danger" data-action="order-confirm" ${state.orderBusy ? "disabled" : ""}>${state.orderBusy ? "正在下单…" : "确认下单"}</button>
      <button type="button" class="btn ghost" data-action="order-cancel" ${state.orderBusy ? "disabled" : ""}>取消</button>
      <span class="muted">限价 IOC：吃不到就不成交；成交后马上挂止损止盈，挂不上会立刻平掉。</span>
    </div>
  </div>`;
}

function systemView(health, error) {
  const tasks = health?.tasks ?? [];
  const running = tasks.filter((task) => task.running).length;
  return html`<div class="card">
    <h2 class="card-title">后台服务</h2>
    ${error ? html`<div class="notice error">${error}</div>` : ""}
    ${health ? html`
      <div class="stats">
        <div class="stat"><div class="stat-label">服务状态</div>
          <div class="stat-value ${health.ok ? "up" : "down"}">${health.ok ? "正常" : "有问题"}</div>
          <div class="stat-note">${ago(health.checkedAt)}检查</div></div>
        <div class="stat"><div class="stat-label">后台任务</div>
          <div class="stat-value">${running} / ${tasks.length}</div>
          <div class="stat-note">崩溃会在 5 秒后自动重启</div></div>
        <div class="stat"><div class="stat-label">币安限频冷却</div>
          <div class="stat-value ${health.binanceCooldownSeconds > 0 ? "down" : ""}">${health.binanceCooldownSeconds > 0 ? `${health.binanceCooldownSeconds} 秒` : "无"}</div>
          <div class="stat-note">碰到限频会暂停请求，避免被封 IP</div></div>
        <div class="stat"><div class="stat-label">异动监控</div>
          <div class="stat-value">${health.monitor?.enabled ? (health.monitor.worker === "connected" ? "运行中" : health.monitor.worker) : "已停止"}</div>
          <div class="stat-note">在「异动」页启停</div></div>
      </div>
      ${(health.problems ?? []).length ? html`<div class="notice warn">${health.problems.join("；")}</div>` : ""}
      <div class="table-wrap"><table>
        <thead><tr><th>后台任务</th><th>状态</th><th class="num">重启次数</th><th>最近一次出错</th></tr></thead>
        <tbody>${tasks.length ? tasks.map((task) => html`<tr>
          <td>${task.name}</td>
          <td>${task.running ? html`<span class="tag up">运行中</span>` : html`<span class="tag down">已停止</span>`}</td>
          <td class="num">${amount(task.restarts)}</td>
          <td>${task.lastError ? html`<span class="tag warn" title="${task.lastError}">${when(task.lastErrorAt)}</span> ${task.lastError}` : html`<span class="muted">—</span>`}</td>
        </tr>`) : html`<tr><td colspan="4" class="empty">没有后台任务（不是本机模式启动的）。</td></tr>`}</tbody>
      </table></div>` : (error ? "" : emptyState("正在读取", "稍等一下。"))}
  </div>`;
}

/** 定时刷新只画状态区块（plan=false），确认框只在操作时重画，不会打断正在输入的确认词。 */
function paint(ctx, plan = true) {
  ctx.setHtmlIfChanged($("set-account"), accountView());
  ctx.setHtmlIfChanged($("set-order"), orderStatusView());
  if (plan) ctx.setHtmlIfChanged($("set-order-plan"), planView());
}

function say(id, text) {
  $(id).textContent = text;
}

function formValues(form) {
  return Object.fromEntries(new FormData(form).entries());
}

async function loadTrading(ctx) {
  try {
    state.trading = await ctx.getJson("/api/trading");
  } catch (error) {
    state.trading = { mode: "off", enabled: false, problem: error instanceof Error ? error.message : "读取失败", limits: {} };
  }
}

async function loadDingtalk(ctx) {
  try {
    state.dingtalk = (await ctx.getJson("/api/strategy-notifications")).status;
  } catch {
    state.dingtalk = null;
  }
}

function invalidatePlan(ctx) {
  if (!state.plan && !state.message) return;
  state.plan = null;
  state.request = null;
  state.message = "";
  paint(ctx);
}

export default {
  id: "settings",
  refreshMs: 10_000,
  mount(root, ctx) {
    root.innerHTML = toHtml(skeleton());
    mountLimits(ctx, async () => { await loadTrading(ctx); updateLimits(ctx, state.trading); paint(ctx, false); });
    $("dingtalk-test").addEventListener("submit", async (event) => {
      event.preventDefault();
      const result = await ctx.api("/api/strategy-notifications", "POST", { kind: "test", text: formValues(event.currentTarget).text ?? "" });
      const status = result.body?.status;
      say("dingtalk-message", result.ok ? "已发送，去钉钉看看。" : (DINGTALK[status]?.[0] ?? result.error));
    });

    const orderForm = $("order-form");
    orderForm.addEventListener("input", () => invalidatePlan(ctx));
    orderForm.addEventListener("submit", async (event) => {
      event.preventDefault();
      if (state.locked || state.orderBusy || !state.trading?.enabled) return;
      const values = formValues(orderForm);
      const request = {
        accountRevision: state.trading.accountRevision,
        symbol: values.symbol.trim().toUpperCase(),
        direction: values.direction,
        notional: Number(values.notional),
        leverage: Math.trunc(Number(values.leverage)),
        stopLossPercent: Number(values.stopLossPercent),
        takeProfitPercent: Number(values.takeProfitPercent),
        holdMinutes: Math.trunc(Number(values.holdMinutes)),
      };
      if (!/^[A-Z0-9]{2,20}USDT$/.test(request.symbol)) {
        state.message = "交易对写成 DOGEUSDT 这样。";
        return paint(ctx);
      }
      if (![request.notional, request.leverage, request.stopLossPercent, request.takeProfitPercent, request.holdMinutes].every((value) => Number.isFinite(value) && value > 0)) {
        state.message = "金额、杠杆、止损止盈和持仓时间都要填正数。";
        return paint(ctx);
      }
      state.orderBusy = true;
      state.plan = null;
      state.message = "正在检查并按盘口估算…";
      state.messageKind = "";
      paint(ctx);
      const result = await ctx.api("/api/trading/preview", "POST", request);
      state.orderBusy = false;
      if (result.ok) {
        state.plan = result.body.plan;
        state.request = request;
        state.confirm = "";
        state.message = "";
      } else {
        state.message = result.error;
        state.messageKind = "error";
      }
      paint(ctx);
    });

    delegate(root, "input", "#order-confirm", (event, target) => { state.confirm = target.value; });
    delegate(root, "click", "[data-action]", (event, target) => void act(target.dataset.action, ctx));
  },
  async refresh(root, ctx) {
    const ticket = latest("settings");
    await Promise.all([loadTrading(ctx), loadDingtalk(ctx)]);
    let health = null;
    let error = "";
    try {
      health = await ctx.getJson("/healthz");
    } catch (caught) {
      // 有问题时 /healthz 返回 503，正文里照样有各项状态。
      if (caught?.status === 503 && caught.body) health = caught.body;
      else error = caught instanceof Error ? caught.message : "读取失败";
    }
    if (!ticket.current()) return;
    updateLimits(ctx, state.trading);
    paint(ctx, false);
    ctx.setHtmlIfChanged($("set-system"), systemView(health, error));
  },
};

async function act(action, ctx) {
  if (action === "unlock") {
    state.locked = false;
    state.message = "";
    paint(ctx);
  } else if (action === "order-cancel") {
    invalidatePlan(ctx);
  } else if (action === "order-confirm") {
    const plan = state.plan;
    if (!plan || state.orderBusy) return;
    const confirm = state.confirm.trim().toUpperCase();
    if (plan.confirmRequired && confirm !== plan.symbol) {
      state.message = `实盘下单请先输入 ${plan.symbol} 确认。`;
      state.messageKind = "warn";
      return paint(ctx);
    }
    state.orderBusy = true;
    paint(ctx);
    const result = await ctx.api("/api/trading/test-order", "POST", { ...state.request, confirm: plan.confirmRequired ? confirm : undefined }, { timeout: 120_000 });
    state.orderBusy = false;
    state.plan = null;
    if (result.ok) {
      const trade = result.body.trade;
      state.message = trade.status === "unfilled" ? (trade.exitReason ?? "限价内没有成交，没有开仓。") : "已下单并挂好止损止盈，到「持仓」页查看。";
      state.messageKind = trade.status === "unfilled" ? "warn" : "ok";
    } else {
      state.locked = true;
      state.message = `下单没有完成：${result.error}`;
    }
    paint(ctx);
  }
}
