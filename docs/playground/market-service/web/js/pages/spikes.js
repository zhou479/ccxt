// 「异动」页签（发现）：只管全市场异动监控——规则条（启停、钉钉、参数）→ 今天的数字 → 实时雷达（默认展开）
// → 全部异动记录（可隐藏）。告警表、体检和下单在「策略」页签（alerts.js、strategy.js）。所有判断都由后端算好，这里只排版。

import { $, delegate, latest } from "../core.js";
import { ago, amount, fixed, html, percent, sectionHead, when } from "../util.js";
import { mountRule, ruleSkeleton, updateRule } from "./spike-rule.js";

const BEIJING_MS = 8 * 3600_000;
const DAY_MS = 86_400_000;
const SPIKE_STATUS = {
  pending: "排队核验", alerted: "已告警", upgraded: "已升级", "below-threshold": "成交额没达标",
  unavailable: "成交额查不到", skipped: "队列满了没核验", interrupted: "核验中断",
};

const state = {
  data: null, error: "", radarOpen: true, radar: null, radarError: "", selected: new Set(), message: "",
};

const beijingDay = (now) => Math.floor((now + BEIJING_MS) / DAY_MS) * DAY_MS - BEIJING_MS;
const spikeKey = (spike) => `${spike.symbol}|${spike.time}|${spike.threshold}`;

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
      <div class="stat-note">价格和成交额都达标；告警表在「策略」页</div></div>
    <div class="stat"><div class="stat-label">其中加分多于减分</div><div class="stat-value">${better.length}</div>
      <div class="stat-note">体检是经验判断，还没用历史数据检验</div></div>
    <div class="stat"><div class="stat-label">今日异动</div><div class="stat-value">${spikes.length}</div>
      <div class="stat-note">包括成交额没达标、没告警的</div></div>
    <div class="stat"><div class="stat-label">最近一次异动</div><div class="stat-value small">${latestSpike ? latestSpike.symbol : "—"}</div>
      <div class="stat-note">${latestSpike ? `${ago(latestSpike.time, now)} · ${percent(latestSpike.change)}` : "还没有异动"}</div></div>
  </div>`;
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

const skeleton = () => html`
  ${sectionHead({ eyebrow: "discover · 发现", title: "异动", description: "全市场异动监控：在这里启停监控、改规则；下面是今天的数字、实时雷达和全部异动记录。告警的体检、挑币和下单在「策略」页签。" })}
  ${ruleSkeleton()}
  <div id="spikes-body" class="page-body"></div>`;

function view() {
  const now = Date.now();
  return html`
    ${state.error ? html`<div class="notice error">${state.error}</div>` : ""}
    ${statsView(state.data, now)}
    <details class="card fold" data-fold="radar" ${state.radarOpen ? "open" : ""}>
      <summary>实时雷达 <span class="muted">全市场异动强度、强平、持仓量变化，只看不下单</span></summary>
      ${radarView()}
    </details>
    ${recordsView(state.data)}`;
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
  // 规则条只画一次（不冲掉正在输入的参数），这里只重画下面的部分。
  // 重画会重建 <details>，先记住「全部异动记录」有没有展开。
  const records = root.querySelector('details[data-fold="records"]');
  const recordsOpen = records?.open ?? false;
  ctx.setHtmlIfChanged($("spikes-body"), view());
  const fresh = root.querySelector('details[data-fold="records"]');
  if (fresh && recordsOpen) fresh.open = true;
}

export default {
  id: "spikes",
  refreshMs: 10_000,
  mount(root, ctx) {
    ctx.setHtmlIfChanged(root, skeleton());
    mountRule(ctx, (data) => { state.data = data; render(root, ctx); });
    render(root, ctx);
    delegate(root, "click", "[data-action]", (event, target) => {
      const action = target.dataset.action;
      if (action === "hide") void hideSelected(root, ctx);
    });
    delegate(root, "change", "[data-action]", (event, target) => {
      if (target.dataset.action === "select") {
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
    const [monitor, dingTalk] = await Promise.allSettled([
      ctx.getJson("/api/markets/background-monitor"), ctx.getJson("/api/strategy-notifications"),
    ]);
    if (!ticket.current()) return;
    if (monitor.status === "fulfilled") {
      state.data = monitor.value;
      state.error = "";
    } else {
      state.error = monitor.reason instanceof Error ? monitor.reason.message : "读取失败";
    }
    updateRule(ctx, monitor.status === "fulfilled" ? monitor.value : null, dingTalk.status === "fulfilled" ? dingTalk.value.status : null);
    render(root, ctx);
    if (state.radarOpen) void loadRadar(root, ctx);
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
