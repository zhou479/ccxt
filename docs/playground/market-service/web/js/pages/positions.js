// 「持仓」页签（管理）：账户、交易保护状态、每笔持仓一张卡、累计盈亏曲线和交易记录。
// 平仓和一键全平都要先预览（后端现拉盘口算出能平多少、预估盈亏）再确认；实盘要手输确认词。
// 正在确认或执行时暂停自动刷新，不会冲掉正在输入的确认词；出错就锁住按钮，先去核对。

import { delegate, latest } from "../core.js";
import { lineChart } from "../charts.js";
import { amount, emptyState, fixed, html, percent, sectionHead, signed, when } from "../util.js";

const STATUS = {
  opening: ["开仓中", "sky"], checking: ["待核对", "warn"], open: ["持仓中", "sky"], closing: ["平仓中", "warn"],
  closed: ["已平仓", ""], failed: ["失败", "down"], unfilled: ["未成交", "missing"],
};
const ORDER_STATUS = { sending: "发送中", unknown: "结果未知", placed: "已挂单", filled: "已成交", expired: "没成交", canceled: "已撤销", triggered: "已触发", failed: "失败" };
const ORDER_KIND = { entry: "开仓", exit: "平仓", "stop-loss": "止损", "take-profit": "止盈" };
const RANGES = [["7d", "7 天", 7 * 86_400_000], ["30d", "30 天", 30 * 86_400_000], ["all", "全部", null]];
const ISSUE_LEVEL = { critical: ["严重", "down"], warning: ["提醒", "warn"] };

const state = {
  overview: null, status: null, records: null, error: "",
  filters: { status: "all", mode: "all", hidden: false, page: 1 }, selected: new Set(), expanded: null, range: "30d",
  closing: null, closeAll: null, message: "", locked: false,
};

const signClass = (value) => (value === null || value === undefined || value === 0 ? "" : value > 0 ? "up" : "down");
const busy = () => Boolean(state.closing || state.closeAll);

function accountView() {
  const overview = state.overview;
  const status = state.status;
  if (status && !status.enabled) {
    return html`<div class="notice warn">还没开启下单${status.problem ? `（${status.problem}）` : ""}。在顶栏「模式」选择模拟盘或实盘后，这里会显示账户和持仓。
      密钥在 .env 里配置，检查结果见 <a href="#settings">「设置」页签</a>。</div>`;
  }
  const account = overview?.account;
  const pnl = overview?.pnl;
  const unrealized = (overview?.positions ?? []).reduce((sum, position) => sum + (position.unrealized ?? 0), 0);
  const limit = status?.limits?.dailyLossLimit ?? 0;
  const loss = status?.guard?.dailyLoss ?? 0;
  const ratio = limit > 0 ? Math.min(1, loss / limit) : 0;
  return html`
    ${account?.error ? html`<div class="notice error">账户资金读取失败：${account.error}</div>` : ""}
    <div class="stats">
      <div class="stat"><div class="stat-label">账户权益</div><div class="stat-value">${fixed(account?.equity, 2)}</div><div class="stat-note">USDT</div></div>
      <div class="stat"><div class="stat-label">可用余额</div><div class="stat-value">${fixed(account?.available, 2)}</div><div class="stat-note">USDT</div></div>
      <div class="stat"><div class="stat-label">今日已实现</div><div class="stat-value ${signClass(pnl?.today)}">${signed(pnl?.today, 2)}</div><div class="stat-note">北京时间，扣手续费</div></div>
      <div class="stat"><div class="stat-label">持仓浮动盈亏</div><div class="stat-value ${signClass(unrealized)}">${signed(unrealized, 2)}</div><div class="stat-note">${overview?.positions?.length ?? 0} 个持仓</div></div>
      <div class="stat"><div class="stat-label">累计已实现</div><div class="stat-value ${signClass(pnl?.total)}">${signed(pnl?.total, 2)}</div><div class="stat-note">${pnl?.trades ?? 0} 笔 · 赚 ${pnl?.wins ?? 0} 笔</div></div>
    </div>
    <div class="card">
      <div class="kv"><span>今日亏损额度</span><strong>${fixed(loss, 2)} / ${fixed(limit, 2)} USDT</strong></div>
      <div class="bar"><i class="${ratio >= 1 ? "danger" : ratio >= 0.6 ? "caution" : "healthy"}" data-width="${Math.round(ratio * 100)}"></i></div>
      <p class="muted">今天（北京时间）已实现亏损达到上限就暂停开新仓，明天 0 点自动恢复。上限在「设置」页的交易保护规则里改。</p>
    </div>`;
}

function guardView() {
  const guard = state.status?.guard;
  if (!state.status?.enabled || !guard) return "";
  const report = guard.reconciliation;
  const issues = report?.issues ?? [];
  return html`<div class="card">
    <h2 class="card-title">交易保护 <span class="muted">${report?.time ? `${when(report.time)} 对账` : "还没对账"}</span></h2>
    ${guard.pause ? html`<div class="notice warn">已暂停开新仓：${guard.pause.reason}（${when(guard.pause.at)}）</div>`
      : guard.blocked ? html`<div class="notice warn">${guard.blocked}</div>` : html`<div class="notice ok">可以开新仓。</div>`}
    ${report?.error ? html`<div class="notice error">${report.error}</div>` : ""}
    ${issues.length ? html`<ul class="issues">${issues.map((issue) => {
      const [label, tone] = ISSUE_LEVEL[issue.level] ?? ["提醒", "warn"];
      return html`<li><span class="tag ${tone}">${label}</span> ${issue.message}</li>`;
    })}</ul>` : report && !report.error ? html`<p class="muted">对账没发现问题：交易所的持仓、挂单和本地记录一致。</p>` : ""}
    <div class="controls">
      ${guard.pause ? html`<button type="button" class="btn primary" data-action="resume" ${state.locked ? "disabled" : ""}>恢复开仓</button>` : ""}
      <button type="button" class="btn danger" data-action="close-all-preview" ${state.locked || busy() ? "disabled" : ""}>一键全平…</button>
      <span class="muted">一键全平会先暂停开新仓，再逐笔限价平掉所有策略交易。</span>
    </div>
    ${closeAllView()}
  </div>`;
}

function closeAllView() {
  const flow = state.closeAll;
  if (!flow) return "";
  if (flow.loading) return html`<p class="muted">正在按盘口估算每笔现在平掉的结果…</p>`;
  if (flow.error) return html`<div class="notice error">${flow.error}</div>`;
  const plan = flow.plan;
  return html`<div class="confirm-box">
    ${plan.trades.length ? html`<div class="table-wrap"><table>
      <thead><tr><th>交易对</th><th>方向</th><th class="num">数量</th><th class="num">预估成交价</th><th class="num">预估盈亏</th><th>说明</th></tr></thead>
      <tbody>${plan.trades.map((row) => html`<tr><td>${row.symbol}</td><td>${row.side === "long" ? "做多" : "做空"}</td>
        <td class="num">${fixed(row.amount, 6)}</td><td class="num">${fixed(row.expectedPrice ?? row.bestPrice, 8)}</td>
        <td class="num"><span class="${signClass(row.expectedPnl)}">${signed(row.expectedPnl, 2)}</span></td><td class="muted">${row.error ?? row.note ?? ""}</td></tr>`)}</tbody>
    </table></div><p>预估合计 <strong class="${signClass(plan.total)}">${signed(plan.total, 2)} USDT</strong>（按现在的盘口，扣估算手续费）。</p>`
      : html`<p class="muted">当前账户没有进行中的策略交易；确认后只会暂停开新仓。</p>`}
    ${flow.hint ? html`<div class="notice warn">${flow.hint}</div>` : ""}
    ${plan.confirmRequired ? html`<p><label for="close-all-confirm">实盘，请输入「${plan.confirmText}」确认：</label> <input id="close-all-confirm" autocomplete="off" value="${flow.confirm ?? ""}"></p>` : ""}
    <div class="controls">
      <button type="button" class="btn danger" data-action="close-all-confirm" ${flow.running ? "disabled" : ""}>${flow.running ? "正在平仓…" : "确认一键全平"}</button>
      <button type="button" class="btn ghost" data-action="close-all-cancel" ${flow.running ? "disabled" : ""}>取消</button>
    </div>
  </div>`;
}

function closePanel(position) {
  const flow = state.closing;
  if (!flow || flow.tradeId !== position.tradeId) return "";
  if (flow.loading) return html`<p class="muted">正在按盘口估算…</p>`;
  if (flow.error) return html`<div class="notice error">${flow.error}</div>`;
  const plan = flow.plan;
  return html`<div class="confirm-box">
    <div class="kv"><span>剩余持仓</span><strong>${fixed(plan.amount, 6)}</strong></div>
    <div class="kv"><span>最优价 / 限价</span><strong>${fixed(plan.bestPrice, 8)} / ${fixed(plan.limitPrice, 8)}</strong></div>
    <div class="kv"><span>预估成交价</span><strong>${fixed(plan.expectedPrice, 8)}</strong></div>
    <div class="kv"><span>预估盈亏</span><strong class="${signClass(plan.expectedPnl)}">${signed(plan.expectedPnl, 2)} USDT</strong></div>
    ${plan.note ? html`<p class="muted">${plan.note}</p>` : ""}
    ${flow.hint ? html`<div class="notice warn">${flow.hint}</div>` : ""}
    ${plan.confirmRequired ? html`<p><label for="close-confirm">实盘，请输入 ${plan.confirmText} 确认：</label> <input id="close-confirm" autocomplete="off" value="${flow.confirm ?? ""}"></p>` : ""}
    <div class="controls">
      <button type="button" class="btn danger" data-action="close-confirm" ${flow.running ? "disabled" : ""}>${flow.running ? "正在平仓…" : "确认平仓"}</button>
      <button type="button" class="btn ghost" data-action="close-cancel" ${flow.running ? "disabled" : ""}>取消</button>
    </div>
  </div>`;
}

function positionsView() {
  const positions = state.overview?.positions ?? [];
  if (!state.status?.enabled) return "";
  if (!positions.length) return emptyState("现在没有持仓", "策略开仓、或在「设置」里测试下单后，每笔持仓会在这里显示一张卡。");
  return html`<div class="position-grid">${positions.map((position) => {
    const left = position.deadline ? Math.max(0, Math.round((position.deadline - Date.now()) / 60_000)) : null;
    return html`<article class="card position">
      <header class="position-head"><div><strong class="position-symbol">${position.symbol}</strong>
        <span class="tag ${position.side === "long" ? "up" : "down"}">${position.side === "long" ? "做多" : "做空"}</span>
        <span class="tag">${position.strategy ?? "手动下单"}</span></div>
        <span class="position-change ${signClass(position.unrealized)}">${signed(position.unrealized, 2)}</span></header>
      <div class="kv"><span>数量 / 金额</span><strong>${fixed(position.amount, 6)} / ${amount(position.notional)}</strong></div>
      <div class="kv"><span>开仓价 / 标记价</span><strong>${fixed(position.entryPrice, 8)} / ${fixed(position.markPrice, 8)}</strong></div>
      <div class="kv"><span>止损 / 止盈</span><strong>${fixed(position.stopLoss, 8)} / ${fixed(position.takeProfit, 8)}</strong></div>
      <div class="kv"><span>强平价</span><strong>${fixed(position.liquidationPrice, 8)}${position.isolated ? "（逐仓）" : ""}</strong></div>
      <div class="kv"><span>到期平仓</span><strong>${left === null ? "—" : `${left} 分钟后`}</strong></div>
      ${position.tradeId ? html`<div class="controls"><button type="button" class="btn small danger" data-action="close-preview" data-id="${position.tradeId}"
        ${state.locked || busy() ? "disabled" : ""}>平仓…</button></div>${closePanel(position)}`
        : html`<p class="muted">这笔不是策略开的，请到币安处理。</p>`}
    </article>`;
  })}</div>`;
}

function curveView() {
  const curve = state.overview?.pnl?.curve ?? [];
  const range = RANGES.find(([key]) => key === state.range) ?? RANGES[1];
  const from = range[2] ? Date.now() - range[2] : 0;
  const points = curve.filter((point) => point.time >= from).map((point) => [point.time, point.cumulative]);
  return html`<div class="card">
    <h2 class="card-title">累计已实现盈亏 <span class="grow"></span>
      <span class="seg">${RANGES.map(([key, label]) => html`<button type="button" class="${state.range === key ? "on" : ""}" data-action="range" data-value="${key}">${label}</button>`)}</span></h2>
    ${points.length >= 2 ? lineChart(points, { height: 120, label: "累计已实现盈亏" }) : html`<div class="chart-empty">这段时间平仓的交易不到两笔，画不出曲线。</div>`}
    <p class="muted">每笔平仓时跳到新的累计值；核对过的交易用交易所的实际数字，没核对的按估算手续费算；标了「不计入统计」的不算。</p>
  </div>`;
}

function detailRow(trade) {
  const report = trade.report;
  const verification = trade.verification;
  return html`<tr class="detail-row"><td colspan="8">
    <div class="trade-detail">
      <div>
        <div class="kv"><span>策略</span><strong>${trade.strategy?.name ?? "—"}</strong></div>
        <div class="kv"><span>止损 / 止盈</span><strong>${fixed(trade.stopLoss, 8)} / ${fixed(trade.takeProfit, 8)}</strong></div>
        <div class="kv"><span>平仓原因</span><strong>${trade.exitReason ?? "—"}</strong></div>
        ${trade.error ? html`<div class="notice warn">${trade.error}</div>` : ""}
        ${trade.abnormal ? html`<div class="notice error">异常：${trade.abnormal}</div>` : ""}
        ${report ? html`<div class="kv"><span>执行报告</span><strong>最优价 ${fixed(report.bestPrice, 8)} · 预估 ${fixed(report.expectedPrice, 8)} · 成交 ${fixed(report.fillPrice, 8)}</strong></div>
          <div class="kv"><span>滑点（比最优价 / 比预估）</span><strong>${percent(report.slippageVsBestPercent, 3)} / ${percent(report.slippageVsExpectedPercent, 3)}</strong></div>
          <div class="kv"><span>耗时（报价到成交 / 到挂好止损）</span><strong>${report.quoteToFillMs} / ${report.totalMs} 毫秒</strong></div>` : ""}
        ${verification?.net !== undefined ? html`<div class="kv"><span>盈亏核对</span><strong>实际 ${signed(verification.net, 2)}（估算 ${signed(verification.estimated, 2)}，手续费 ${fixed(verification.fees, 3)}${verification.funding ? `，资金费 ${signed(verification.funding, 3)}` : ""}）</strong></div>`
          : verification?.failed ? html`<div class="kv"><span>盈亏核对</span><strong>核不出：${verification.failed}</strong></div>`
          : trade.status === "closed" ? html`<p class="muted">平仓 10 分钟后会按交易所成交与资金费记录核对一次盈亏。</p>` : ""}
      </div>
      <div class="table-wrap"><table>
        <thead><tr><th>订单</th><th>方向</th><th class="num">数量</th><th class="num">限价 / 触发价</th><th class="num">成交均价</th><th>状态</th></tr></thead>
        <tbody>${(trade.orders ?? []).map((order) => html`<tr><td>${ORDER_KIND[order.kind] ?? order.kind}</td><td>${order.side === "buy" ? "买" : "卖"}</td>
          <td class="num">${fixed(order.amount, 6)}</td><td class="num">${fixed(order.price ?? order.triggerPrice, 8)}</td><td class="num">${fixed(order.average, 8)}</td>
          <td>${ORDER_STATUS[order.status] ?? order.status}${order.error ? html` <span class="muted" title="${order.error}">（${order.error}）</span>` : ""}</td></tr>`)}</tbody>
      </table></div>
    </div>
  </td></tr>`;
}

function recordsView() {
  const records = state.records;
  if (!state.status) return "";
  const filters = state.filters;
  const finished = (records?.rows ?? []).filter((trade) => ["closed", "failed", "unfilled"].includes(trade.status));
  const selected = finished.filter((trade) => state.selected.has(trade.id)).length;
  const option = (value, label, current) => html`<option value="${value}" ${current === value ? "selected" : ""}>${label}</option>`;
  return html`<div class="card">
    <h2 class="card-title">交易记录 <span class="muted">共 ${records?.total ?? 0} 条</span></h2>
    <div class="controls">
      <select data-filter="status" aria-label="按状态筛选">${option("all", "全部状态", filters.status)}${option("active", "进行中", filters.status)}${option("closed", "已平仓", filters.status)}${option("failed", "失败", filters.status)}${option("unfilled", "未成交", filters.status)}</select>
      <select data-filter="mode" aria-label="按账户筛选">${option("all", "全部账户", filters.mode)}${option("demo", "模拟盘", filters.mode)}${option("live", "实盘", filters.mode)}</select>
      <label><input type="checkbox" data-filter="hidden" ${filters.hidden ? "checked" : ""}> 只看隐藏了的</label>
      <span class="grow"></span>
      <span class="muted">已选 ${selected} 条</span>
      <button type="button" class="btn small" data-mark="${filters.hidden ? "restore" : "hide"}" ${selected ? "" : "disabled"}>${filters.hidden ? "找回" : "隐藏"}</button>
      <button type="button" class="btn small" data-mark="exclude" ${selected ? "" : "disabled"} title="盈亏曲线和胜率不算它；每日亏损上限照样算">不计入统计</button>
      <button type="button" class="btn small" data-mark="include" ${selected ? "" : "disabled"}>恢复计入</button>
    </div>
    ${state.message ? html`<p class="muted">${state.message}</p>` : ""}
    <div class="table-wrap"><table>
      <thead><tr><th></th><th>交易对</th><th>状态</th><th class="num">净盈亏</th><th class="num">开仓 / 平仓价</th><th class="num">滑点</th><th>开仓时间</th><th></th></tr></thead>
      <tbody>${(records?.rows ?? []).length ? records.rows.map((trade) => {
        const [label, tone] = STATUS[trade.status] ?? [trade.status, ""];
        const done = ["closed", "failed", "unfilled"].includes(trade.status);
        return html`<tr class="${state.expanded === trade.id ? "selected" : ""}">
          <td>${done ? html`<input type="checkbox" data-select="${trade.id}" ${state.selected.has(trade.id) ? "checked" : ""} aria-label="选择这条记录">` : ""}</td>
          <td><strong>${trade.symbol}</strong> <span class="muted">${trade.side === "long" ? "做多" : "做空"} · ${trade.leverage}x · ${trade.mode === "live" ? "实盘" : "模拟盘"}</span>
            ${trade.excluded ? html` <span class="tag missing">不计入统计</span>` : ""}</td>
          <td><span class="tag ${tone}">${label}</span></td>
          <td class="num"><span class="${signClass(trade.pnl)}">${trade.pnl === undefined ? "—" : signed(trade.pnl, 2)}</span>${trade.pnlVerified ? html` <span class="tag up" title="已按交易所成交记录核对">核</span>` : ""}</td>
          <td class="num">${fixed(trade.entryPrice, 8)} / ${fixed(trade.exitPrice, 8)}</td>
          <td class="num">${trade.report ? percent(trade.report.slippageVsBestPercent, 3) : "—"}</td>
          <td class="num">${when(trade.openedAt)}</td>
          <td><button type="button" class="btn small ghost" data-action="expand" data-id="${trade.id}">${state.expanded === trade.id ? "收起" : "详情"}</button></td>
        </tr>${state.expanded === trade.id ? detailRow(trade) : ""}`;
      }) : html`<tr><td colspan="8" class="empty">没有符合条件的交易记录。</td></tr>`}</tbody>
    </table></div>
    ${records && records.pages > 1 ? html`<div class="controls">
      <button type="button" class="btn small" data-page="${records.page - 1}" ${records.page <= 1 ? "disabled" : ""}>上一页</button>
      <span class="muted">第 ${records.page} / ${records.pages} 页</span>
      <button type="button" class="btn small" data-page="${records.page + 1}" ${records.page >= records.pages ? "disabled" : ""}>下一页</button></div>` : ""}
    <p class="muted">隐藏只是不显示，每日亏损上限和熔断照样算进去；刚平仓先按估算扣手续费，10 分钟核对后计入实际手续费与资金费。</p>
  </div>`;
}

function view() {
  return html`
    ${sectionHead({ eyebrow: "manage · 管理", title: "持仓", description: "账户、每笔持仓和交易记录。平仓和一键全平都要先预览、再确认；实盘要手输确认词。" })}
    ${state.error ? html`<div class="notice error">${state.error}</div>` : ""}
    ${state.locked ? html`<div class="notice error">${state.message || "上一笔操作出错或结果未知。"} 请先在下面的交易记录和币安核对，确认没问题后点
      <button type="button" class="btn small" data-action="unlock">解锁</button></div>` : ""}
    ${accountView()}
    ${guardView()}
    ${positionsView()}
    ${state.status?.enabled ? curveView() : ""}
    ${recordsView()}`;
}

function render(root, ctx) {
  ctx.setHtmlIfChanged(root, view());
  // 进度条宽度用属性记、在这里设，不写内联样式（页面安全策略不允许）。
  for (const bar of root.querySelectorAll(".bar > i[data-width]")) bar.style.width = `${bar.dataset.width}%`;
}

async function loadRecords(ctx) {
  const { status, mode, hidden, page } = state.filters;
  const query = new URLSearchParams({ status, mode, hidden: hidden ? "1" : "0", page: String(page), perPage: "10" });
  state.records = await ctx.getJson(`/api/trading/records?${query}`);
}

async function refreshData(root, ctx) {
  const ticket = latest("positions");
  try {
    const [overview, status] = await Promise.all([ctx.getJson("/api/trading/overview"), ctx.getJson("/api/trading")]);
    await loadRecords(ctx);
    if (!ticket.current()) return;
    state.overview = overview;
    state.status = status;
    state.error = "";
  } catch (error) {
    if (ticket.current()) state.error = error instanceof Error ? error.message : "读取失败";
  }
  if (!busy()) render(root, ctx);
}

export default {
  id: "positions",
  refreshMs: 5_000,
  mount(root, ctx) {
    render(root, ctx);
    delegate(root, "click", "[data-action], [data-mark], [data-page]", (event, target) => void handleClick(root, ctx, target));
    delegate(root, "change", "[data-filter], [data-select]", (event, target) => {
      if (target.dataset.select) {
        if (target.checked) state.selected.add(target.dataset.select); else state.selected.delete(target.dataset.select);
        render(root, ctx);
        return;
      }
      const key = target.dataset.filter;
      state.filters[key] = key === "hidden" ? target.checked : target.value;
      state.filters.page = 1;
      state.selected.clear();
      void loadRecords(ctx).then(() => render(root, ctx), (error) => { state.message = error.message; render(root, ctx); });
    });
    delegate(root, "input", "#close-confirm, #close-all-confirm", (event, target) => {
      if (target.id === "close-confirm" && state.closing) state.closing.confirm = target.value;
      if (target.id === "close-all-confirm" && state.closeAll) state.closeAll.confirm = target.value;
    });
  },
  async refresh(root, ctx) {
    if (busy()) return;
    await refreshData(root, ctx);
  },
};

async function handleClick(root, ctx, target) {
  const action = target.dataset.action;
  if (target.dataset.page) {
    state.filters.page = Number(target.dataset.page);
    await loadRecords(ctx).catch((error) => { state.message = error.message; });
    render(root, ctx);
  } else if (target.dataset.mark) {
    const ids = [...state.selected];
    const result = await ctx.api("/api/trading/records", "POST", { action: target.dataset.mark, tradeIds: ids });
    state.message = result.ok ? `已处理 ${ids.length} 条。` : result.error;
    if (result.ok) state.selected.clear();
    await refreshData(root, ctx);
  } else if (action === "range") { state.range = target.dataset.value; render(root, ctx); }
  else if (action === "expand") { state.expanded = state.expanded === target.dataset.id ? null : target.dataset.id; render(root, ctx); }
  else if (action === "unlock") { state.locked = false; state.message = ""; render(root, ctx); }
  else if (action === "resume") {
    const result = await ctx.api("/api/trading/resume", "POST", { accountRevision: state.status?.accountRevision });
    state.message = result.ok ? "已恢复开仓。" : result.error;
    await refreshData(root, ctx);
  } else if (action === "close-preview") {
    state.closing = { tradeId: target.dataset.id, loading: true };
    render(root, ctx);
    const result = await ctx.api("/api/trading/close/preview", "POST", { tradeId: target.dataset.id });
    state.closing = result.ok ? { tradeId: target.dataset.id, plan: result.body.plan } : { tradeId: target.dataset.id, error: result.error };
    render(root, ctx);
  } else if (action === "close-cancel") { state.closing = null; await refreshData(root, ctx); }
  else if (action === "close-confirm") {
    const flow = state.closing;
    if (flow.plan.confirmRequired && (flow.confirm ?? "").trim().toUpperCase() !== flow.plan.confirmText) {
      flow.hint = `请输入 ${flow.plan.confirmText} 确认。`;
      render(root, ctx);
      return;
    }
    flow.running = true;
    render(root, ctx);
    const result = await ctx.api("/api/trading/close", "POST", { tradeId: flow.tradeId, confirm: (flow.confirm ?? "").trim().toUpperCase() || undefined });
    state.closing = null;
    if (result.ok) state.message = "已平仓。";
    else { state.locked = true; state.message = `平仓没有完成：${result.error}`; }
    await refreshData(root, ctx);
  } else if (action === "close-all-preview") {
    state.closeAll = { loading: true };
    render(root, ctx);
    try {
      const { plan } = await ctx.getJson("/api/trading/close-all/preview", { timeout: 60_000 });
      state.closeAll = { plan };
    } catch (error) {
      state.closeAll = { error: error instanceof Error ? error.message : "估算失败" };
    }
    render(root, ctx);
  } else if (action === "close-all-cancel") { state.closeAll = null; await refreshData(root, ctx); }
  else if (action === "close-all-confirm") {
    const flow = state.closeAll;
    if (flow.plan.confirmRequired && (flow.confirm ?? "").trim() !== flow.plan.confirmText) {
      flow.hint = `请输入「${flow.plan.confirmText}」确认。`;
      render(root, ctx);
      return;
    }
    flow.running = true;
    render(root, ctx);
    const result = await ctx.api("/api/trading/close-all", "POST", { accountRevision: state.status?.accountRevision, confirm: (flow.confirm ?? "").trim() || undefined }, { timeout: 180_000 });
    state.closeAll = null;
    if (result.ok) {
      const failed = result.body?.failed ?? [];
      state.message = `已平仓 ${result.body?.closed ?? 0} 笔，已暂停开新仓。`;
      if (failed.length) { state.locked = true; state.message += ` ${failed.length} 笔没平完：${failed.map((item) => `${item.symbol} ${item.error}`).join("；")}`; }
    } else { state.locked = true; state.message = `一键全平没有完成：${result.error}`; }
    await refreshData(root, ctx);
  }
}
