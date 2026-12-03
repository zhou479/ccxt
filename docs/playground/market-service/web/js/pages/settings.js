// 「设置」页签：币安账号（模拟盘 / 实盘）、钉钉推送、测试下单和后台服务状态。
// 表单骨架只画一次，定时刷新只更新各区块里的状态，不会冲掉正在输入的内容。
// 密钥只发给本机服务保存，页面不回显、不存浏览器；测试下单和策略下单走同一套检查：先预览、再确认，实盘手输币种名。

import { amount, ago, emptyState, fixed, html, percent, sectionHead, toHtml, when } from "../util.js";
import { $, delegate, latest } from "../core.js";

const MODE = { off: "未登录", demo: "模拟盘", live: "实盘" };
const DINGTALK = {
  ready: ["已开启", "up"], paused: ["已暂停", "warn"], unconfigured: ["还没设置", "missing"],
  invalid: ["地址或签名无效", "down"], "config-unavailable": ["配置文件读不出来", "down"],
  "rate-limited": ["发得太频繁，稍后再试", "warn"], failed: ["钉钉没收到，检查机器人设置", "down"], sent: ["已发送", "up"],
};

const state = { trading: null, dingtalk: null, plan: null, request: null, confirm: "", locked: false, orderBusy: false };

function skeleton() {
  return html`
    ${sectionHead({ eyebrow: "settings · 设置", title: "设置", description: "币安账号、钉钉推送和测试下单。密钥只保存在本机服务里，页面不会再显示出来。" })}
    <div class="card">
      <h2 class="card-title">币安账号</h2>
      <div id="set-account"></div>
      <form class="form" id="account-form" autocomplete="off">
        <div class="form-grid">
          <label for="account-mode">账户</label>
          <select id="account-mode" name="mode"><option value="demo">模拟盘（demo-fapi，假钱）</option><option value="live">实盘（真实资金）</option></select>
          <label for="account-key">API Key</label><input id="account-key" name="apiKey" type="password" autocomplete="off" spellcheck="false">
          <label for="account-secret">API Secret</label><input id="account-secret" name="secret" type="password" autocomplete="off" spellcheck="false">
          <span id="account-live-label" hidden>实盘确认</span>
          <label class="check" id="account-live" hidden><input type="checkbox" name="confirmLive"> 我知道这会用真实资金下单</label>
        </div>
        <p class="muted">只需要「读取」和「合约交易」权限，不要开提现；最好绑定本机 IP。登录时会先用这把钥匙读一次账户，读不到就不保存。</p>
        <div class="controls"><button type="submit" class="btn primary">登录</button><span class="muted" id="account-message" role="status"></span></div>
      </form>
    </div>
    <div class="card">
      <h2 class="card-title">钉钉推送</h2>
      <div id="set-dingtalk"></div>
      <form class="form" id="dingtalk-form" autocomplete="off">
        <div class="form-grid">
          <label for="dingtalk-webhook">机器人 Webhook</label><input id="dingtalk-webhook" name="webhook" type="password" placeholder="https://oapi.dingtalk.com/robot/send?access_token=…" spellcheck="false">
          <label for="dingtalk-secret">加签密钥</label><input id="dingtalk-secret" name="secret" type="password" placeholder="SEC…" spellcheck="false">
        </div>
        <div class="controls"><button type="submit" class="btn primary">保存</button><span class="muted" id="dingtalk-message" role="status"></span></div>
      </form>
      <form class="form" id="dingtalk-test" autocomplete="off">
        <div class="controls">
          <input name="text" maxlength="500" placeholder="测试内容（可不填）" aria-label="测试内容">
          <button type="submit" class="btn small">发一条测试</button>
        </div>
      </form>
    </div>
    <div class="card">
      <h2 class="card-title">测试下单 <span class="muted">手动指定方向，检查和策略下单完全一样</span></h2>
      <div id="set-order"></div>
      <form class="form" id="order-form" autocomplete="off">
        <div class="form-grid">
          <label for="order-symbol">交易对</label><input id="order-symbol" name="symbol" value="DOGEUSDT" spellcheck="false">
          <label for="order-direction">方向</label><select id="order-direction" name="direction"><option value="long">做多</option><option value="short">做空</option></select>
          <label for="order-notional">金额（USDT，名义价值）</label><input id="order-notional" name="notional" type="number" min="1" step="any" value="20">
          <label for="order-leverage">杠杆</label><input id="order-leverage" name="leverage" type="number" min="1" step="1" value="2">
          <label for="order-stop">止损 %</label><input id="order-stop" name="stopLossPercent" type="number" min="0.1" step="any" value="1">
          <label for="order-take">止盈 %</label><input id="order-take" name="takeProfitPercent" type="number" min="0.1" step="any" value="1">
          <label for="order-hold">最长持仓（分钟）</label><input id="order-hold" name="holdMinutes" type="number" min="1" step="1" value="5">
        </div>
        <div class="controls"><button type="submit" class="btn" id="order-preview">预览</button></div>
      </form>
      <div id="set-order-plan" role="status"></div>
    </div>
    <div id="set-system"></div>`;
}

function accountView() {
  const status = state.trading;
  if (!status) return html`<p class="muted">正在读取…</p>`;
  const balance = status.balance;
  return html`<div class="controls">
      <span class="badge ${status.mode}">${MODE[status.mode] ?? status.mode}</span>
      ${status.enabled ? html`<span class="tag up">已连接</span>` : html`<span class="tag missing">未就绪</span>`}
      ${balance?.available !== undefined ? html`<span class="muted">可用 ${fixed(balance.available, 2)} USDT</span>` : ""}
      ${balance?.error ? html`<span class="tag down" title="${balance.error}">余额读取失败</span>` : ""}
      <span class="grow"></span>
      ${status.mode !== "off" ? html`<button type="button" class="btn small" data-action="logout">退出登录</button>` : ""}
    </div>
    ${status.problem ? html`<div class="notice warn">${status.problem}</div>` : ""}
    ${status.mode === "live" ? html`<div class="notice error">现在是实盘：下单用的是真实资金，平仓和一键全平都要手输确认词。</div>` : ""}`;
}

function dingtalkView() {
  const [label, tone] = DINGTALK[state.dingtalk] ?? [state.dingtalk ?? "正在读取", ""];
  const configured = state.dingtalk === "ready" || state.dingtalk === "paused";
  return html`<div class="controls">
    <span class="tag ${tone}">${label}</span>
    ${configured ? html`<button type="button" class="btn small" data-action="dingtalk-toggle">${state.dingtalk === "paused" ? "恢复推送" : "暂停推送"}</button>` : ""}
    <span class="muted">异动告警、开平仓和交易保护都推到这里；同一件事 30 分钟内只推一次，每分钟最多 20 条。</span>
  </div>`;
}

function orderStatusView() {
  const status = state.trading;
  if (!status) return "";
  if (!status.enabled) return html`<div class="notice warn">先在上面登录币安账号。</div>`;
  const limits = status.limits;
  return html`<p class="muted">${MODE[status.mode]} · 单笔不超过 ${amount(limits.maxNotional)} USDT · 杠杆不超过 ${limits.maxLeverage} 倍 ·
    同时最多 ${limits.maxOpenTrades} 笔 · 价格保护 ${fixed(limits.maxSlippagePercent, 2)}%（在「策略」页改）</p>`;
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
          <div class="stat-note">在「策略」页启停</div></div>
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
  ctx.setHtmlIfChanged($("set-dingtalk"), dingtalkView());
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
  const result = await ctx.api("/api/strategy-notifications", "GET");
  state.dingtalk = result.body?.status ?? "config-unavailable";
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
    const liveToggle = () => {
      const live = $("account-mode").value === "live";
      $("account-live").hidden = !live;
      $("account-live-label").hidden = !live;
    };
    $("account-mode").addEventListener("change", liveToggle);
    liveToggle();

    $("account-form").addEventListener("submit", async (event) => {
      event.preventDefault();
      const form = event.currentTarget;
      const values = formValues(form);
      if (!values.apiKey.trim() || !values.secret.trim()) return say("account-message", "请填写 API Key 和 Secret。");
      if (values.mode === "live" && !values.confirmLive) return say("account-message", "实盘需要勾选确认。");
      say("account-message", "正在验证…");
      const result = await ctx.api("/api/trading/account", "PUT", {
        action: "login", mode: values.mode, apiKey: values.apiKey.trim(), secret: values.secret.trim(), confirmLive: Boolean(values.confirmLive),
      });
      if (result.ok) {
        form.reset();
        liveToggle();
        state.trading = result.body;
        say("account-message", `已登录${MODE[result.body.mode] ?? ""}。`);
        invalidatePlan(ctx);
        paint(ctx);
      } else say("account-message", result.error);
    });

    $("dingtalk-form").addEventListener("submit", async (event) => {
      event.preventDefault();
      const form = event.currentTarget;
      const values = formValues(form);
      if (!values.webhook.trim() || !values.secret.trim()) return say("dingtalk-message", "请填写 Webhook 和加签密钥。");
      const result = await ctx.api("/api/strategy-notifications", "PUT", { webhook: values.webhook.trim(), secret: values.secret.trim() });
      // 保存失败时原来的设置不变，状态标签也不跟着变。
      if (result.ok) {
        state.dingtalk = result.body.status;
        form.reset();
      }
      say("dingtalk-message", result.ok ? "已保存，可以发一条测试看看。" : (DINGTALK[result.body?.status]?.[0] ?? result.error));
      paint(ctx);
    });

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
    paint(ctx, false);
    ctx.setHtmlIfChanged($("set-system"), systemView(health, error));
  },
};

async function act(action, ctx) {
  if (action === "logout") {
    const result = await ctx.api("/api/trading/account", "PUT", { action: "logout", accountRevision: state.trading?.accountRevision });
    if (result.ok) state.trading = result.body;
    say("account-message", result.ok ? "已退出登录，本机保存的密钥已删除。" : result.error);
    invalidatePlan(ctx);
    paint(ctx);
  } else if (action === "dingtalk-toggle") {
    const result = await ctx.api("/api/strategy-notifications", "PUT", { enabled: state.dingtalk === "paused" });
    state.dingtalk = result.body?.status ?? state.dingtalk;
    say("dingtalk-message", result.ok ? "" : (DINGTALK[result.body?.status]?.[0] ?? result.error));
    paint(ctx);
  } else if (action === "unlock") {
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
