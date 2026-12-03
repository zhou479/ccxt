// 「异动」页签（发现）：监控状态和今天的数字 → 最近告警的体检卡（可筛选，点开就地看币种详情）
// → 实时雷达（折叠，展开才加载）→ 全部异动记录（可隐藏）。所有判断都由后端算好，这里只排版。

import { delegate, latest } from "../core.js";
import { candleChart, lineChart, liquidationBars } from "../charts.js";
import { ago, amount, emptyState, fixed, html, percent, sectionHead, when } from "../util.js";

const PAGE = 6;
const BEIJING_MS = 8 * 3600_000;
const DAY_MS = 86_400_000;
const TONES = { plus: ["加分", "up"], minus: ["减分", "down"], neutral: ["中性", ""], missing: ["缺数据", "missing"] };
const SPIKE_STATUS = {
  pending: "排队核验", alerted: "已告警", upgraded: "已升级", "below-threshold": "成交额没达标",
  unavailable: "成交额查不到", skipped: "队列满了没核验", interrupted: "核验中断",
};
const WORKER = { connected: "运行中 · 行情已连接", connecting: "运行中 · 正在连接行情", idle: "空闲", offline: "监控进程离线" };

const state = {
  data: null, error: "", direction: "all", plusOnly: false, shown: PAGE, expanded: null,
  details: new Map(), radarOpen: false, radar: null, radarError: "", selected: new Set(), message: "",
};

const beijingDay = (now) => Math.floor((now + BEIJING_MS) / DAY_MS) * DAY_MS - BEIJING_MS;
const spikeKey = (spike) => `${spike.symbol}|${spike.time}|${spike.threshold}`;

function checkupOf(record, now) {
  const context = record.event.context;
  if (context && typeof context === "object" && context.checkup?.items) return { kind: "ready", checkup: context.checkup };
  if (context === "request-failed" || context === "queue-skipped") return { kind: "failed" };
  if (context && typeof context === "object") return { kind: "none" };
  return now - record.confirmedAt < 60_000 ? { kind: "pending" } : { kind: "none" };
}

function ruleText(rule) {
  const sides = [rule.up !== null ? `涨 ${rule.up}%` : null, rule.down !== null ? `跌 ${Math.abs(rule.down)}%` : null].filter(Boolean);
  return `${rule.seconds} 秒内${sides.join(" / ")} · 成交额 ≥ ${rule.turnoverMultiple} 倍`;
}

function statusView(data) {
  const rule = data?.configured ? data.rule : null;
  const running = rule?.enabled === true;
  return html`<div class="card status-card">
    <div class="controls">
      <span class="chip ${running ? (data.worker === "offline" ? "bad" : "") : "stale"}">${running ? (WORKER[data.worker] ?? data.worker) : "异动监控已停止"}</span>
      <span class="muted">${rule ? `规则：${ruleText(rule)}` : "还没有保存过规则"}</span>
      <span class="muted">钉钉通知 ${rule?.notify ? "开" : "关"}</span>
      <span class="grow"></span>
      <button type="button" class="btn ghost small" data-action="strategy">启停与规则设置</button>
    </div>
  </div>`;
}

function statsView(data, now) {
  const today = beijingDay(now);
  const spikes = (data?.spikes ?? []).filter((spike) => spike.time >= today);
  const alerted = (data?.records ?? []).filter((record) => record.event.time >= today);
  const better = alerted.filter((record) => {
    const checkup = record.event.context?.checkup;
    return checkup && checkup.plus > checkup.minus;
  });
  const latestSpike = [...(data?.spikes ?? [])].sort((a, b) => b.time - a.time)[0];
  return html`<div class="stats">
    <div class="stat"><div class="stat-label">今日告警</div><div class="stat-value">${alerted.length}</div>
      <div class="stat-note">价格达到阈值、成交额也达标</div></div>
    <div class="stat"><div class="stat-label">其中加分多于减分</div><div class="stat-value">${better.length}</div>
      <div class="stat-note">体检是经验判断，还没用历史数据检验</div></div>
    <div class="stat"><div class="stat-label">今日异动</div><div class="stat-value">${spikes.length}</div>
      <div class="stat-note">包括成交额没达标、没告警的</div></div>
    <div class="stat"><div class="stat-label">最近一次异动</div><div class="stat-value small">${latestSpike ? latestSpike.symbol : "—"}</div>
      <div class="stat-note">${latestSpike ? `${ago(latestSpike.time, now)} · ${percent(latestSpike.change)}` : "还没有异动"}</div></div>
  </div>`;
}

function detailView(entry) {
  if (!entry || entry.loading) return html`<div class="detail"><p class="muted">正在读取这个币的走势、持仓量、资金费率、盘口和基本面…</p></div>`;
  if (entry.error) return html`<div class="detail"><div class="notice error">${entry.error}</div></div>`;
  const data = entry.data;
  const oi = data.openInterest;
  const funding = data.funding;
  const book = data.book;
  const liquidations = data.liquidations;
  const fundamentals = data.fundamentals;
  const unlock = fundamentals?.nextUnlock;
  const atLeast = (truncated) => (truncated ? "≥ " : "");
  return html`<div class="detail">
    <div class="detail-charts">
      <div class="chart-title">最近 2 小时（1 分钟 K 线）${data.ticker ? html` · 24 小时 <span class="${data.ticker.changePercent >= 0 ? "up" : "down"}">${percent(data.ticker.changePercent)}</span>` : ""}</div>
      ${candleChart(data.bars)}
      <div class="chart-title">持仓金额（最近 4 小时，每 5 分钟）</div>
      ${lineChart(oi?.points, { label: "持仓金额" })}
      <div class="chart-title">爆仓（最近 1 小时，每 5 分钟；上面是空单被强平、下面是多单被强平）</div>
      ${liquidations ? liquidationBars(liquidations.buckets) : html`<div class="chart-empty">没有数据：实时存档没开，或开了不到 1 小时</div>`}
    </div>
    <div class="detail-facts">
      <div class="kv"><span>24 小时成交额</span><strong>${amount(data.ticker?.turnover)}</strong></div>
      <div class="kv"><span>持仓金额</span><strong>${amount(oi?.value)}</strong></div>
      <div class="kv"><span>持仓 15 分钟 / 1 小时</span><strong><span class="${(oi?.change15m ?? 0) >= 0 ? "up" : "down"}">${percent(oi?.change15m)}</span> / <span class="${(oi?.change1h ?? 0) >= 0 ? "up" : "down"}">${percent(oi?.change1h)}</span></strong></div>
      <div class="kv"><span>资金费率</span><strong>${percent(funding?.rate, 4)}</strong></div>
      <div class="kv"><span>下次结算</span><strong>${funding?.nextAt ? when(funding.nextAt) : "—"}</strong></div>
      <div class="kv"><span title="标记价相对指数价">基差</span><strong>${percent(funding?.basis, 3)}</strong></div>
      <div class="kv"><span>买卖价差</span><strong>${percent(book?.spreadPercent, 3)}</strong></div>
      <div class="kv"><span title="中间价上下 1% 以内的挂单金额">±1% 深度（买 / 卖）</span><strong>${amount(book?.bids1)} / ${amount(book?.asks1)}</strong></div>
      <div class="kv"><span title="拉到的档位不够 2% 时显示「≥」">±2% 深度（买 / 卖）</span><strong>${atLeast(book?.bidsTruncated)}${amount(book?.bids2)} / ${atLeast(book?.asksTruncated)}${amount(book?.asks2)}</strong></div>
      <div class="kv"><span>1 小时爆仓（空单 / 多单）</span><strong>${liquidations ? `${amount(liquidations.short)} / ${amount(liquidations.long)}` : "—"}</strong></div>
      <div class="kv"><span>流通市值</span><strong>${amount(fundamentals?.circulatingMarketCap)}</strong></div>
      <div class="kv"><span>下一次解锁</span><strong>${unlock ? `${when(unlock.time)} · ${amount(unlock.value)}` : "—"}</strong></div>
      <div class="kv"><span>解锁占流通市值</span><strong>${unlock?.ofCirculatingPercent === null || unlock?.ofCirculatingPercent === undefined ? "—" : `${fixed(unlock.ofCirculatingPercent, 3)}%`}</strong></div>
      ${data.missing?.length ? html`<p class="muted">没取到：${data.missing.join("、")}</p>` : ""}
      <p class="muted">${ago(data.fetchedAt)}读取</p>
    </div>
  </div>`;
}

function cardView(record, now) {
  const { event } = record;
  const up = event.change > 0;
  const result = checkupOf(record, now);
  const open = state.expanded === record.id;
  return html`<article class="card checkup${open ? " open" : ""}">
    <header class="checkup-head">
      <div><strong class="checkup-symbol">${event.symbol}</strong>
        <span class="muted"> ${when(event.time)} · ${event.seconds} 秒内 · ${event.level} 级</span></div>
      <span class="checkup-change ${up ? "up" : "down"}">${percent(event.change)}</span>
    </header>
    <p class="muted num">${fixed(event.previous, 8)} → ${fixed(event.price, 8)} USDT · 成交额是平时的 ${fixed(event.volume?.multiple, 1)} 倍</p>
    ${result.kind === "ready" ? html`
      <ul class="checkup-items">${result.checkup.items.map((item) => {
        const [label, tone] = TONES[item.tone] ?? TONES.missing;
        return html`<li><span class="muted">${item.label}</span><span>${item.text}</span><span class="tag ${tone}">${label}</span></li>`;
      })}</ul>
      <footer class="checkup-foot"><strong>${result.checkup.plus} 项加分 · ${result.checkup.minus} 项减分</strong>
        <span class="muted">经验判断，还没用历史数据检验，不构成下单建议</span></footer>`
      : html`<p class="muted">${result.kind === "pending" ? "正在体检，通常 10 秒内完成…"
        : result.kind === "failed" ? "这条告警的体检没有完成（请求失败或告警太多排不上）。"
        : "这条告警发生在体检功能上线之前，没有体检数据。"}</p>`}
    <div class="controls"><button type="button" class="btn small" data-action="expand" data-id="${record.id}" data-symbol="${event.symbol}" aria-expanded="${open}">
      ${open ? "收起详情" : "展开详情：走势、持仓量、盘口、基本面"}</button></div>
    ${open ? detailView(state.details.get(event.symbol)) : ""}
  </article>`;
}

function cardsView(data, now) {
  const records = [...(data?.records ?? [])].sort((a, b) => b.event.time - a.event.time).filter((record) => {
    if (state.direction === "up" && record.event.change <= 0) return false;
    if (state.direction === "down" && record.event.change >= 0) return false;
    if (state.plusOnly) {
      const checkup = record.event.context?.checkup;
      if (!checkup || checkup.plus <= checkup.minus) return false;
    }
    return true;
  });
  const seg = (value, label) => html`<button type="button" class="${state.direction === value ? "on" : ""}" data-action="direction" data-value="${value}">${label}</button>`;
  return html`
    <div class="controls">
      <span class="seg">${seg("all", "全部")}${seg("up", "上涨")}${seg("down", "下跌")}</span>
      <label><input type="checkbox" data-action="plus-only" ${state.plusOnly ? "checked" : ""}> 只看加分多于减分</label>
      <span class="grow"></span>
      <span class="muted">共 ${records.length} 条（最近 100 条告警）</span>
    </div>
    ${records.length ? html`<div class="checkup-grid">${records.slice(0, state.shown).map((record) => cardView(record, now))}</div>`
      : emptyState(data?.records?.length ? "没有符合筛选条件的告警" : "还没有告警",
        data?.records?.length ? "换个筛选条件看看。" : "异动监控运行后，价格和成交额都达标的异动会出现在这里，每条附一份体检。没有在运行的话，去「策略」页启用。")}
    ${records.length > state.shown ? html`<div class="controls"><button type="button" class="btn" data-action="more">再显示 ${Math.min(PAGE, records.length - state.shown)} 条</button></div>` : ""}`;
}

function radarView() {
  if (!state.radarOpen) return "";
  if (state.radarError) return html`<div class="notice error">${state.radarError}</div>`;
  const radar = state.radar;
  if (!radar) return html`<p class="muted">正在读取…</p>`;
  const temperature = radar.temperature ?? [];
  const windowCell = (window) => window?.change === null || window?.change === undefined ? html`<td class="num">—</td>`
    : html`<td class="num"><span class="${window.change >= 0 ? "up" : "down"}">${percent(window.change)}</span>${window.z !== null ? html` <span class="muted">${fixed(window.z, 1)} 倍</span>` : ""}</td>`;
  return html`
    <p class="muted">统计 ${radar.coverage?.eligible ?? 0} 个合约（${radar.coverage?.ready ?? 0} 个有前 24 小时分钟数据）。只用来看盘，没有经过历史检验，不会下单。${ago(radar.updatedAt)}更新。</p>
    <div class="stats">
      ${temperature.map((row) => html`<div class="stat"><div class="stat-label">${row.minutes} 分钟异动合约</div>
        <div class="stat-value"><span class="up">${row.up}</span> / <span class="down">${row.down}</span></div><div class="stat-note">涨 / 跌超过自身正常波动 3 倍</div></div>`)}
      <div class="stat"><div class="stat-label">BTC 5 分钟 / 1 小时</div><div class="stat-value small">${percent(radar.btc?.change5)} / ${percent(radar.btc?.change60)}</div></div>
      <div class="stat"><div class="stat-label">15 分钟强平（多 / 空）</div><div class="stat-value small">${amount(radar.liquidations?.long)} / ${amount(radar.liquidations?.short)}</div></div>
    </div>
    <div class="table-wrap"><table>
      <thead><tr><th>异动最强</th><th class="num">成交额</th><th class="num">5 分钟</th><th class="num">15 分钟</th><th class="num">1 小时</th></tr></thead>
      <tbody>${(radar.movers ?? []).slice(0, 10).map((row) => html`<tr><td>${row.symbol}</td><td class="num">${amount(row.turnover)}</td>${row.windows.map(windowCell)}</tr>`)}</tbody>
    </table></div>
    <div class="table-wrap"><table>
      <thead><tr><th>持仓量异动（15 分钟）</th><th class="num">持仓量</th><th class="num">价格</th><th class="num">60 分钟振幅</th><th class="num">持仓金额</th></tr></thead>
      <tbody>${(radar.openInterest?.rows ?? []).slice(0, 10).map((row) => html`<tr><td>${row.symbol}${row.quiet ? html` <span class="tag sky" title="价格横盘、持仓量明显增加">横盘增仓</span>` : ""}</td>
        <td class="num"><span class="${row.oiChange >= 0 ? "up" : "down"}">${percent(row.oiChange)}</span></td><td class="num">${percent(row.priceChange)}</td>
        <td class="num">${fixed(row.range60, 2)}%</td><td class="num">${amount(row.oiValue)}</td></tr>`)}</tbody>
    </table></div>`;
}

function recordsView(data) {
  const spikes = [...(data?.spikes ?? [])].sort((a, b) => b.time - a.time);
  const selected = spikes.filter((spike) => state.selected.has(spikeKey(spike))).length;
  return html`<details class="card fold" data-fold="records">
    <summary>全部异动记录 <span class="muted">最近 ${spikes.length} 条，包括成交额没达标、没告警的</span></summary>
    <div class="controls">
      <span class="muted">已选 ${selected} 条</span>
      <button type="button" class="btn small" data-action="hide" ${selected ? "" : "disabled"}>隐藏选中记录</button>
      ${state.message ? html`<span class="muted">${state.message}</span>` : ""}
    </div>
    <div class="table-wrap"><table>
      <thead><tr><th></th><th>时间</th><th>交易对</th><th class="num">涨跌 / 阈值</th><th class="num">窗口</th><th class="num">成交额倍数</th><th>结果</th></tr></thead>
      <tbody>${spikes.length ? spikes.map((spike) => html`<tr>
        <td><input type="checkbox" data-action="select" data-key="${spikeKey(spike)}" ${state.selected.has(spikeKey(spike)) ? "checked" : ""} aria-label="选择这条记录"></td>
        <td class="num">${when(spike.time)}</td><td>${spike.symbol}</td>
        <td class="num"><span class="${spike.change >= 0 ? "up" : "down"}">${percent(spike.change)}</span> / ${percent(spike.threshold, 1)}</td>
        <td class="num">${spike.seconds} 秒</td><td class="num">${fixed(spike.volume?.multiple, 1)}</td>
        <td><span class="tag ${spike.status === "alerted" || spike.status === "upgraded" ? "up" : ""}">${SPIKE_STATUS[spike.status] ?? spike.status}</span></td>
      </tr>`) : html`<tr><td colspan="7" class="empty">还没有异动记录。</td></tr>`}</tbody>
    </table></div>
  </details>`;
}

function view() {
  const now = Date.now();
  return html`
    ${sectionHead({ eyebrow: "discover · 发现", title: "异动", description: "监控到异动后看体检：这个币的成交量、持仓量、爆仓、资金费率、大盘和流动性各算加分还是减分。点开卡片看走势和盘口。" })}
    ${state.error ? html`<div class="notice error">${state.error}</div>` : ""}
    ${statusView(state.data)}
    ${statsView(state.data, now)}
    ${cardsView(state.data, now)}
    <details class="card fold" data-fold="radar" ${state.radarOpen ? "open" : ""}>
      <summary>实时雷达 <span class="muted">全市场异动强度、强平、持仓量变化，只看不下单</span></summary>
      ${radarView()}
    </details>
    ${recordsView(state.data)}`;
}

async function loadDetail(root, ctx, symbol, force = false) {
  const cached = state.details.get(symbol);
  if (!force && cached && !cached.error && Date.now() - (cached.at ?? 0) < 60_000) return;
  if (!cached?.data) state.details.set(symbol, { loading: true });
  render(root, ctx);
  const ticket = latest(`detail:${symbol}`);
  try {
    const data = await ctx.getJson(`/api/markets/coin?symbol=${encodeURIComponent(symbol)}`, { timeout: 30_000 });
    if (ticket.current()) state.details.set(symbol, { data, at: Date.now() });
  } catch (error) {
    if (ticket.current()) state.details.set(symbol, { error: error instanceof Error ? error.message : "读取失败" });
  }
  render(root, ctx);
}

async function loadRadar(root, ctx) {
  const ticket = latest("radar");
  try {
    const radar = await ctx.getJson("/api/monitor/radar?minTurnover=0");
    if (ticket.current()) { state.radar = radar; state.radarError = ""; }
  } catch (error) {
    if (ticket.current()) state.radarError = error instanceof Error ? error.message : "读取失败";
  }
  render(root, ctx);
}

function render(root, ctx) {
  // 重画会重建 <details>，先记住「全部异动记录」有没有展开。
  const records = root.querySelector('details[data-fold="records"]');
  const recordsOpen = records?.open ?? false;
  ctx.setHtmlIfChanged(root, view());
  const fresh = root.querySelector('details[data-fold="records"]');
  if (fresh && recordsOpen) fresh.open = true;
}

export default {
  id: "spikes",
  refreshMs: 10_000,
  mount(root, ctx) {
    render(root, ctx);
    delegate(root, "click", "[data-action]", (event, target) => {
      const action = target.dataset.action;
      if (action === "strategy") ctx.showPage("strategy");
      else if (action === "direction") { state.direction = target.dataset.value; state.shown = PAGE; render(root, ctx); }
      else if (action === "more") { state.shown += PAGE; render(root, ctx); }
      else if (action === "expand") {
        const id = target.dataset.id;
        state.expanded = state.expanded === id ? null : id;
        if (state.expanded) void loadDetail(root, ctx, target.dataset.symbol);
        else render(root, ctx);
      } else if (action === "hide") void hideSelected(root, ctx);
    });
    delegate(root, "change", "[data-action]", (event, target) => {
      if (target.dataset.action === "plus-only") { state.plusOnly = target.checked; state.shown = PAGE; render(root, ctx); }
      else if (target.dataset.action === "select") {
        if (target.checked) state.selected.add(target.dataset.key); else state.selected.delete(target.dataset.key);
        render(root, ctx);
      }
    });
    root.addEventListener("toggle", (event) => {
      const fold = event.target instanceof HTMLDetailsElement ? event.target.dataset.fold : null;
      // 重画时新建的折叠区也会触发 toggle；状态没变就不理，免得重复请求。
      if (fold !== "radar" || event.target.open === state.radarOpen) return;
      state.radarOpen = event.target.open;
      if (state.radarOpen) void loadRadar(root, ctx); else render(root, ctx);
    }, true);
  },
  async refresh(root, ctx) {
    const ticket = latest("spikes");
    try {
      const data = await ctx.getJson("/api/markets/background-monitor");
      if (!ticket.current()) return;
      state.data = data;
      state.error = "";
    } catch (error) {
      if (ticket.current()) state.error = error instanceof Error ? error.message : "读取失败";
    }
    render(root, ctx);
    if (state.radarOpen) void loadRadar(root, ctx);
    const expanded = state.data?.records?.find((record) => record.id === state.expanded);
    if (expanded) void loadDetail(root, ctx, expanded.event.symbol);
  },
};

async function hideSelected(root, ctx) {
  const rows = (state.data?.spikes ?? []).filter((spike) => state.selected.has(spikeKey(spike)))
    .map(({ symbol, time, threshold }) => ({ symbol, time, threshold }));
  if (!rows.length) return;
  const result = await ctx.api("/api/markets/background-monitor", "DELETE", rows);
  if (result.ok) {
    state.data = result.body;
    state.selected.clear();
    state.message = `已隐藏 ${rows.length} 条（只是不显示）。`;
  } else {
    state.message = result.error;
  }
  render(root, ctx);
}
