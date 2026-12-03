// 「复盘」页签（检验）：用已经发生的数据看哪些指标真的有用。所有统计都在后端算好，这里只负责显示：
// - 信号统计：异动之后追进去 / 反向操作，扣成本后能不能赚钱，在什么条件下更好（GET /api/review/signals）；
// - 告警影子记录：体检卡说加分 / 减分的告警，之后实际怎么走（GET /api/review/checkups）；
// - 成本校准：真实滑点和手续费，对比回测假设的成本（GET /api/review/costs）；
// - 持币集中度：按需现查链上（慢，点了才查）；
// - 研究数据：下载、更新、取消、删除本地的历史数据。
// 每块结论先用大白话写在最上面，明细表折叠起来；样本不够就写「样本太少」，不下结论。

import { $, delegate, latest } from "../core.js";
import { amount, emptyState, fixed, html, percent, sectionHead, toHtml, when } from "../util.js";

const COST_OPTIONS = [["tiered", "按流动性分档"], ["0.1", "0.1%"], ["0.15", "0.15%"], ["0.2", "0.2%"], ["0.3", "0.3%"]];
const VOLUME_OPTIONS = [["0", "不限"], ["20000000", "≥ 2000 万"], ["100000000", "≥ 1 亿"]];
const MULTIPLE_OPTIONS = [["0", "不限"], ["2", "≥ 2 倍"], ["3", "≥ 3 倍"], ["5", "≥ 5 倍"], ["10", "≥ 10 倍"]];
const MARKET_OPTIONS = [["all", "全部"], ["single", "个币独立（同时 ≤3 个币）"], ["mixed", "中间（4–9 个币）"], ["market", "全市场（≥10 个币）"]];
const MARKET_LABEL = { single: "个币", mixed: "中间", market: "全市场" };
const SCAN_DEFAULTS = { days: 30, top: 100, percent: 3, windowMinutes: 5, zScore: 0 };

/** 研究数据目录：每类数据可以单独更新、取消更新或删除。 */
const DATA_GROUPS = [
  { title: "小时级数据", note: "两年的历史，所有 USDT 永续合约（含已下架）", items: [
    { kind: "contracts", name: "合约列表", days: 730, scope: "重新整理交易所列表，几秒钟",
      amount: (s) => (s.contracts ? `${s.contracts} 个（已下架 ${s.delistedContracts ?? 0} 个）` : "没有数据"), use: "选币范围，包含已下架的币，避免只看「活下来的币」" },
    { kind: "hourly", name: "小时 K 线", days: 730, scope: "最近 730 天，只补缺的部分",
      amount: (s) => (s.hourBars ? `${s.hourBars.toLocaleString("zh-CN")} 根（${day(s.hourFrom)} 至 ${day(s.hourTo)}）` : "没有数据"), use: "以后回测持仓几小时到几天的策略" },
    { kind: "funding", name: "资金费率", days: 730, scope: "最近 730 天，只补缺的部分",
      amount: (s) => count(s.fundingPoints, "条"), use: "回测时计算持仓期间收付的资金费" },
  ] },
  { title: "分钟级数据", note: "异动研究用，成交额最靠前的合约", items: [
    { kind: "minute", name: "1 分钟 K 线", days: 30, scope: "最近 30 天，只补缺的部分", amount: (s) => count(s.cachedBars, "根"), use: "找出几分钟内的异动，再看之后的走势" },
    { kind: "openInterest", name: "持仓量", days: 29, scope: "最近 29 天（币安只给这么多）", amount: (s) => count(s.openInterestPoints, "条"), use: "异动前后持仓量是增加还是减少" },
  ] },
  { title: "实时存档", note: "币安不提供长期历史，程序运行时自动记录，只能删除", items: [
    { kind: "premium", name: "资金费率快照", amount: (s) => count(s.premiumSnapshots, "次"), use: "研究资金费率的变化过程" },
    { kind: "liquidation", name: "强平单", amount: (s) => count(s.liquidations, "笔"), use: "研究强平是否预示反转；体检卡的「爆仓」也用它" },
    { kind: "longShort", name: "多空比", amount: (s) => (s.longShortSymbols ? `${s.longShortSymbols} 个合约` : "没有数据"), use: "研究多空拥挤程度" },
  ] },
];

const state = {
  query: { source: "scan", direction: "all", minMultiple: "0", market: "all", minVolume: "20000000", cost: "tiered", alertedOnly: true, barrier: "1", group: "direction" },
  signals: null, signalsError: "", checkups: null, checkupsError: "", costs: null, costsError: "",
  dataset: null, datasetError: "", datasetMessage: "", holders: null, holdersError: "", holdersBusy: false,
  scanConfirm: false, scanMessage: "", open: new Set(),
};

function day(ms) {
  if (!ms) return "—";
  const date = new Date(ms + 8 * 3600_000);
  return `${date.getUTCFullYear()}/${date.getUTCMonth() + 1}/${date.getUTCDate()}`;
}

function count(value, unit) {
  return value ? `${Number(value).toLocaleString("zh-CN")} ${unit}` : "没有数据";
}

const tone = (value) => (value === null || value === undefined || value === 0 ? "" : value > 0 ? "up" : "down");
const ratio = (value) => (value === null || value === undefined ? "—" : `${fixed(value * 100, 1)}%`);
const colored = (value, digits = 2) => html`<span class="${tone(value)}">${percent(value, digits)}</span>`;
const select = (key, options) => html`<select data-query="${key}" aria-label="${key}">${options.map(([value, label]) =>
  html`<option value="${value}" ${String(state.query[key]) === value ? "selected" : ""}>${label}</option>`)}</select>`;
const fold = (id, title, body) => html`<details class="fold" data-fold="${id}" ${state.open.has(id) ? "open" : ""}><summary>${title}</summary>${body}</details>`;
const summaryBox = (lines) => html`<div class="notice">${(lines ?? []).map((line) => html`<p class="plain">${line}</p>`)}</div>`;

function skeleton() {
  return html`
    ${sectionHead({ eyebrow: "review · 复盘", title: "复盘", description: "用已经发生的数据检验：哪些异动值得追、体检卡准不准、真实成本多少。结论在每块最上面，样本不够时只写「样本太少」。" })}
    <div class="card">
      <h2 class="card-title">异动信号统计 <span class="muted">异动出现后马上追进去 / 反向操作，扣成本后的结果</span></h2>
      <div class="controls" id="review-filters"></div>
      <div id="review-scan"></div>
      <div id="review-signals"></div>
    </div>
    <div class="card">
      <h2 class="card-title">告警影子记录 <span class="muted">体检卡说加分 / 减分的告警，之后实际怎么走</span></h2>
      <div id="review-checkups"></div>
    </div>
    <div class="card">
      <h2 class="card-title">成本校准 <span class="muted">真实成交的滑点和手续费，对比回测假设</span></h2>
      <div id="review-costs"></div>
    </div>
    <div class="card">
      <h2 class="card-title">持币集中度 <span class="muted">现查链上前 200 个地址，比较慢，点了才查</span></h2>
      <form class="controls" id="holders-form" autocomplete="off">
        <input name="symbol" placeholder="例如 DOGEUSDT" aria-label="合约" spellcheck="false">
        <button type="submit" class="btn small">查询</button>
      </form>
      <div id="review-holders"></div>
    </div>
    <div class="card">
      <h2 class="card-title">研究数据 <span class="muted">都是币安的公开数据，保存在本机历史库；同一时间只能更新一类</span></h2>
      <div id="review-dataset"></div>
    </div>`;
}

function filtersView() {
  const query = state.query;
  return html`
    <span class="seg">${[["scan", "历史扫描"], ["live", "实时告警"]].map(([value, label]) =>
      html`<button type="button" class="${query.source === value ? "on" : ""}" data-source="${value}">${label}</button>`)}</span>
    <label>方向 ${select("direction", [["all", "全部"], ["up", "上涨异动"], ["down", "下跌异动"]])}</label>
    <label>成交额倍数 ${select("minMultiple", MULTIPLE_OPTIONS)}</label>
    <label>行情类型 ${select("market", MARKET_OPTIONS)}</label>
    <label>当时 24 小时成交额 ${select("minVolume", VOLUME_OPTIONS)}</label>
    <label>每笔成本 ${select("cost", COST_OPTIONS)}</label>
    ${query.source === "live" ? html`<label><input type="checkbox" data-query="alertedOnly" ${query.alertedOnly ? "checked" : ""}> 只看已告警</label>` : ""}`;
}

function scanView() {
  const data = state.signals;
  if (state.query.source !== "scan") return html`<p class="muted">实时告警在发生 4 小时后自动补算结果（需要开着异动监控、服务一直运行）。</p>`;
  const scan = data?.scan ?? {};
  const running = scan.status === "running";
  const progress = `${scan.done ?? 0} / ${scan.total ?? 0} 个合约，${scan.samples ?? 0} 个样本`;
  const status = { running: `扫描中：${progress}${scan.skipped ? `，${scan.skipped} 个读取失败已跳过` : ""}。`,
    done: `上次扫描完成于 ${when(scan.finishedAt)}：${progress}。`, failed: `扫描失败：${scan.error ?? "未知原因"}（已完成 ${progress}）。`,
    interrupted: scan.error ?? "扫描中断，请重新扫描。" }[scan.status] ?? "还没有扫描过。";
  const params = scan.params ?? SCAN_DEFAULTS;
  return fold("scan", html`历史扫描 <span class="muted">${status}</span>`, html`
    <form class="controls" id="scan-form" autocomplete="off">
      最近 <input name="days" type="number" min="1" max="365" value="${params.days ?? 30}" ${running ? "disabled" : ""} aria-label="天数"> 天，
      成交额前 <input name="top" type="number" min="10" max="300" value="${params.top ?? 100}" ${running ? "disabled" : ""} aria-label="合约数"> 个合约，
      <input name="windowMinutes" type="number" min="1" max="15" value="${params.windowMinutes ?? 5}" ${running ? "disabled" : ""} aria-label="窗口分钟"> 分钟内涨跌超过
      <input name="percent" type="number" min="1" max="50" step="0.1" value="${params.percent ?? 3}" ${running ? "disabled" : ""} aria-label="涨跌幅"> %，
      且至少是平时波动的 <input name="zScore" type="number" min="0" max="30" step="0.5" value="${params.zScore ?? 0}" ${running ? "disabled" : ""} aria-label="波动倍数"> 倍（0 = 不限）
      <button type="submit" class="btn small" ${running ? "disabled" : ""}>${running ? "扫描中…" : "开始扫描"}</button>
    </form>
    <div id="scan-confirm"></div>`);
}

function scanConfirmView() {
  if (!state.scanConfirm && !state.scanMessage) return "";
  if (state.scanMessage) return html`<div class="notice warn">${state.scanMessage}</div>`;
  const params = state.scanConfirm;
  const minutes = Math.max(1, Math.round(params.top * (1.6 * params.days + 2) * 1.4 / 60));
  return html`<div class="confirm-box">
    <p>将读取成交额前 ${params.top} 的合约最近 ${params.days} 天的 1 分钟 K 线，大约需要 ${minutes} 分钟，并<strong>替换上次的扫描结果</strong>。
      已下载过的 K 线和持仓量直接读本地缓存，重复扫描会快很多。</p>
    <div class="controls"><button type="button" class="btn primary" data-action="scan-start">确认开始</button>
      <button type="button" class="btn ghost" data-action="scan-cancel">取消</button></div>
  </div>`;
}

function outcomeCells(stats, { detail = true } = {}) {
  const few = stats.few ? html` <span class="tag missing" title="样本少于 ${state.signals?.gate?.minSamples} 个或独立事件太少，偶然性很大">少</span>` : "";
  const credible = stats.credible ? html` <span class="tag up" title="满足全部可信标准">可信</span>` : "";
  return html`<td class="num">${stats.count} / ${stats.events}${few}</td>
    <td class="num">${ratio(stats.winRate)}</td>
    <td class="num">${colored(stats.average, 3)}${credible}</td>
    <td class="num">${colored(stats.halves[0])} / ${colored(stats.halves[1])}</td>
    ${detail ? html`<td class="num">${ratio(stats.eventWinRate)}</td><td class="num">${fixed(stats.profitFactor, 2)}</td>
      <td class="num">${colored(stats.trimmed, 3)}</td><td class="num">${stats.takes} / ${stats.stops} / ${stats.times}</td>` : ""}`;
}

function signalsView() {
  const data = state.signals;
  if (state.signalsError) return html`<div class="notice error">${state.signalsError}</div>`;
  if (!data) return html`<p class="muted">正在统计…</p>`;
  if (!data.count) {
    return html`${summaryBox(data.summary)}${emptyState(data.total ? "筛选后没有样本" : "还没有样本",
      data.source === "scan" ? "展开上面的「历史扫描」开始扫描。" : "开着异动监控，告警发生 4 小时后会自动补算结果。")}`;
  }
  const gate = data.gate;
  return html`
    ${summaryBox(data.summary)}
    ${fold("plans", html`出场方式模拟 <span class="muted">${data.cost}；未注明时长的最多持仓 60 分钟</span>`, html`<div class="table-wrap"><table>
      <thead><tr><th>出场方式</th><th class="num">样本 / 事件</th><th class="num">追进去胜率</th><th class="num">追进去每笔平均</th>
        <th class="num">前半段 / 后半段</th><th class="num">盈利事件占比</th><th class="num">总盈利 ÷ 总亏损</th><th class="num">去掉最赚 ${gate.trimmed} 笔</th>
        <th class="num">止盈 / 止损 / 到期</th><th class="num">反向操作每笔平均</th></tr></thead>
      <tbody>${data.rows.map((row) => html`<tr><td>${row.label}</td>${outcomeCells(row.chase)}<td class="num">${colored(row.fade.average, 3)}</td></tr>`)}</tbody>
    </table></div>
    <p class="muted">「可信」= 独立事件 ≥ ${gate.minEvents} 个、每笔平均 ≥ +${gate.minEdge}%、前后两段都赚、总盈利 ÷ 总亏损 ≥ ${gate.minProfitFactor}、去掉最赚 ${gate.trimmed} 笔仍赚。
      ${data.split ? `前后两段以 ${when(data.split)} 为界。` : ""}同一分钟内同时碰到止损和止盈按止损计，结果偏保守。</p>`)}
    ${fold("horizons", html`异动之后的走势 <span class="muted">顺着异动方向为正，未扣成本</span>`, html`<div class="table-wrap"><table>
      <thead><tr><th>时间</th><th class="num">样本</th><th class="num">平均</th><th class="num">中位数</th><th class="num">继续顺向的比例</th></tr></thead>
      <tbody>${data.horizons.map((row) => html`<tr><td>${row.minutes} 分钟后</td><td class="num">${row.count}</td>
        <td class="num">${colored(row.average)}</td><td class="num">${colored(row.median)}</td><td class="num">${ratio(row.continued)}</td></tr>`)}</tbody>
    </table></div>`)}
    ${fold("groups", html`分组对比 <span class="muted">按 ${data.group.label}</span>`, html`
      <div class="controls"><label>按 <select data-query="group" aria-label="分组">${data.groups.map((group) =>
        html`<option value="${group.id}" ${group.id === data.group.id ? "selected" : ""}>${group.label}</option>`)}</select></label>
        <label>出场方式 <select data-query="barrier" aria-label="出场方式">${data.plans.map((plan, index) =>
          html`<option value="${index}" ${index === data.barrier ? "selected" : ""}>${plan.label}</option>`)}</select></label></div>
      <div class="table-wrap"><table>
        <thead><tr><th>分组</th><th class="num">样本 / 事件</th><th class="num">追进去胜率</th><th class="num">追进去每笔平均</th>
          <th class="num">前半段 / 后半段</th><th class="num">反向每笔平均</th><th class="num">反向前半段 / 后半段</th></tr></thead>
        <tbody>${data.group.rows.length ? data.group.rows.map((row) => html`<tr><td>${row.bucket}</td>${outcomeCells(row.chase, { detail: false })}
          <td class="num">${colored(row.fade.average, 3)}</td><td class="num">${colored(row.fade.halves[0])} / ${colored(row.fade.halves[1])}</td></tr>`)
          : html`<tr><td colspan="7" class="empty">这个维度没有数据。</td></tr>`}</tbody>
      </table></div>`)}
    ${fold("recent", html`最近样本 <span class="muted">最多 50 条</span>`, html`<div class="table-wrap"><table>
      <thead><tr><th>时间</th><th>交易对</th><th class="num">涨跌幅</th><th class="num">超额涨跌</th><th class="num">同时异动</th><th class="num">成交额倍数</th>
        <th class="num">5 分钟</th><th class="num">15 分钟</th><th class="num">60 分钟</th><th class="num">最大浮盈 / 浮亏</th></tr></thead>
      <tbody>${data.recent.map((row) => html`<tr><td class="num">${when(row.time)}</td><td><strong>${row.symbol}</strong></td>
        <td class="num">${colored(row.change)}</td><td class="num">${colored(row.excess)}</td><td class="num">${row.concurrent} 个（${MARKET_LABEL[row.market]}）</td>
        <td class="num">${row.multiple === null ? "—" : `${fixed(row.multiple, 1)} 倍`}</td>
        <td class="num">${colored(row.returns["5"])}</td><td class="num">${colored(row.returns["15"])}</td><td class="num">${colored(row.returns["60"])}</td>
        <td class="num">${colored(row.mfe)} / ${colored(row.mae)}</td></tr>`)}</tbody>
    </table></div>`)}
    <p class="muted">成本「按流动性分档」：当时 24 小时成交额 ≥5 亿每笔 0.14%，1–5 亿 0.2%，2000 万–1 亿 0.3%，更低或未知 0.5%（双边吃单手续费 0.1% 加滑点）。
      下面「成本校准」用真实成交检验这个假设。同一个币 30 分钟内只算一次；相隔 15 分钟以内的异动算同一件事。</p>
    ${data.archive ? html`<p class="muted">数据存档：资金费率快照 ${data.archive.premiumSnapshots} 次；强平单 ${data.archive.liquidations} 条；
      本地缓存 ${Number(data.archive.cachedBars ?? 0).toLocaleString("zh-CN")} 根 1 分钟 K 线。</p>` : ""}`;
}

function checkupRowCells(row) {
  return html`<td class="num">${row.count}</td><td class="num">${colored(row.r5)}</td><td class="num">${colored(row.r15)}</td><td class="num">${colored(row.r60)}</td>
    <td class="num">${ratio(row.continued15)}</td><td class="num">${colored(row.mfe)} / ${colored(row.mae)}</td><td>${row.verdict}</td>`;
}

function checkupsView() {
  const data = state.checkups;
  if (state.checkupsError) return html`<div class="notice error">${state.checkupsError}</div>`;
  if (!data) return html`<p class="muted">正在统计…</p>`;
  const head = html`<thead><tr><th>分组</th><th class="num">告警数</th><th class="num">5 分钟</th><th class="num">15 分钟</th><th class="num">60 分钟</th>
    <th class="num">15 分钟继续顺向</th><th class="num">最大浮盈 / 浮亏</th><th>和全部告警比</th></tr></thead>`;
  return html`
    ${summaryBox(data.summary)}
    ${data.count ? html`
      <div class="table-wrap"><table>${head}<tbody>
        <tr class="selected"><td><strong>全部有体检的告警</strong></td>${checkupRowCells({ ...data.baseline, verdict: "（基准）" })}</tr>
        ${data.scores.map((row) => html`<tr><td>${row.label}</td>${checkupRowCells(row)}</tr>`)}
      </tbody></table></div>
      ${fold("checkup-items", "逐项看：每一项体检的加分 / 减分准不准", html`<div class="table-wrap"><table>${head}<tbody>
        ${data.items.map((item) => item.rows.map((row, index) => html`<tr><td>${index === 0 ? html`<strong>${item.label}</strong>` : html`<span class="muted">${item.label}</span>`} ${row.label}</td>${checkupRowCells(row)}</tr>`))}
      </tbody></table></div>`)}
      <p class="muted">「加分」的告警之后走得比全部告警好、「减分」的走得更差，才说明这一项判断有用。走势都是顺着异动方向、未扣成本；
        样本少于 ${data.minSamples} 个的组不下结论。体检规则在 <code>market-service/src/checkup.rs</code>，按这里的结果调整。</p>`
      : ""}`;
}

function costsView() {
  const data = state.costs;
  if (state.costsError) return html`<div class="notice error">${state.costsError}</div>`;
  if (!data) return html`<p class="muted">正在统计…</p>`;
  return html`
    ${summaryBox(data.summary)}
    ${data.rows.length ? html`<div class="table-wrap"><table>
      <thead><tr><th>账户</th><th>24 小时成交额（现在）</th><th class="num">笔数</th><th class="num">开仓滑点</th><th class="num">平仓滑点</th>
        <th class="num">手续费</th><th class="num">实际往返成本</th><th class="num">回测假设</th><th>结论</th></tr></thead>
      <tbody>${data.rows.map((row) => html`<tr><td>${row.mode === "live" ? "实盘" : "模拟盘"}</td><td>${row.tier}</td><td class="num">${row.count}</td>
        <td class="num">${percent(row.entry, 3)}</td><td class="num">${percent(row.exit, 3)}${row.estimated ? html` <span class="tag missing" title="${row.estimated} 笔没有平仓滑点，按开仓滑点估">估</span>` : ""}</td>
        <td class="num">${fixed(row.fees, 3)}%</td><td class="num"><strong>${fixed(row.actual, 3)}%</strong></td><td class="num">${fixed(row.assumed, 2)}%</td><td>${row.verdict}</td></tr>`)}</tbody>
    </table></div>
    <p class="muted">滑点为正表示成交价比下单前的最优价差（止损止盈单对比触发价）。按<strong>现在</strong>的 24 小时成交额分档，和下单那时可能不同。</p>` : ""}`;
}

function holdersView() {
  if (state.holdersBusy) return html`<p class="muted">正在统计，链上数据可能要几十秒…</p>`;
  if (state.holdersError) return html`<div class="notice error">${state.holdersError}</div>`;
  const data = state.holders;
  if (!data) return html`<p class="muted">有供应上限时，持仓市值除以总市值；无上限时除以流通市值。成功结果缓存 6 小时，支持情况取决于这条链的数据源。</p>`;
  const rows = data.rows ?? [];
  const unlimited = data.supplyLimit === "unlimited";
  const key = unlimited ? "circulatingMarketCapPercentage" : "totalMarketCapPercentage";
  const shareLabel = unlimited ? "占流通市值" : "占总市值";
  const about = data.amountsEstimated ? "约 " : "";
  const link = (url, text) => (/^https:\/\//.test(url ?? "") ? html`<a href="${url}" target="_blank" rel="noopener noreferrer">${text}</a>` : text);
  return html`
    ${data.message ? html`<div class="notice warn">${data.message}</div>` : ""}
    ${rows.length ? html`
      <div class="stats">
        <div class="stat"><div class="stat-label">已统计地址</div><div class="stat-value">${rows.length}</div><div class="stat-note">${data.chain}</div></div>
        <div class="stat"><div class="stat-label">前 ${rows.length} 地址${shareLabel}</div><div class="stat-value">${about}${fixed(data[key], 2)}%</div>
          <div class="stat-note">合计 ${about}${amount(Number(data.totalAmount))} ${data.symbol}</div></div>
        <div class="stat"><div class="stat-label">最大供应量</div><div class="stat-value">${unlimited ? "无上限" : amount(data.maxSupply)}</div>
          <div class="stat-note">${when(data.fetchedAt)} 快照${data.stale ? "（上次保存的）" : ""}</div></div>
      </div>
      ${data.balanceScope ? html`<p class="muted">${data.balanceScope}</p>` : ""}
      ${fold("holders", `前 ${rows.length} 个地址明细`, html`<div class="table-wrap"><table>
        <thead><tr><th>排名 / 地址</th><th class="num">持仓量（${data.symbol}）</th><th class="num">${shareLabel}</th></tr></thead>
        <tbody>${rows.map((row, index) => html`<tr><td>${index + 1}. ${link(row.explorerUrl, row.address)} ${row.label ? html`<span class="muted">${row.label}</span>` : ""}</td>
          <td class="num">${about}${amount(Number(row.amount))}</td><td class="num">${about}${fixed(row[key], 4)}%</td></tr>`)}</tbody>
      </table></div>`)}
      <p class="muted">地址可能属于交易所、托管方、锁仓、销毁或其他合约，同一持有人也可能用多个地址。${data.sourceUrl ? link(data.sourceUrl, `${data.sourceName ?? ""} 地址来源`) : ""}</p>` : ""}`;
}

function datasetView() {
  if (state.datasetError) return html`<div class="notice error">${state.datasetError}</div>`;
  const data = state.dataset;
  if (!data) return html`<p class="muted">正在读取…</p>`;
  const summary = data.summary ?? {};
  const job = data.job ?? {};
  const running = job.status === "running";
  return html`
    ${state.datasetMessage ? html`<div class="notice">${state.datasetMessage}</div>` : ""}
    ${["stopped", "failed", "interrupted"].includes(job.status) && job.error ? html`<div class="notice warn">${job.label ? `${job.label}：` : ""}${job.error}</div>` : ""}
    ${DATA_GROUPS.map((group) => html`<h3 class="subhead">${group.title} <span class="muted">${group.note}</span></h3>
      <div class="table-wrap"><table>
        <thead><tr><th>数据</th><th>有多少</th><th>用来做什么</th><th>操作</th></tr></thead>
        <tbody>${group.items.map((item) => {
          const active = running && job.kind === item.kind;
          return html`<tr><td><strong>${item.name}</strong></td>
            <td>${item.amount(summary)}${active ? html`<div class="muted">更新中：${job.done ?? 0} / ${job.total ?? 0} 个合约${job.failedCount ? `，${job.failedCount} 个失败` : ""}</div>` : ""}</td>
            <td>${item.use}</td>
            <td><div class="controls">
              ${item.days ? (active ? html`<button type="button" class="btn small" data-data="cancel" data-kind="${item.kind}">取消更新</button>`
                : html`<button type="button" class="btn small" data-data="prepare" data-kind="${item.kind}" ${running ? "disabled" : ""} title="${item.scope}">更新</button>`)
                : html`<span class="muted">自动记录</span>`}
              <button type="button" class="btn small danger" data-data="delete" data-kind="${item.kind}" ${running ? "disabled" : ""}>删除</button>
            </div>${item.scope ? html`<div class="muted">${item.scope}</div>` : ""}</td></tr>`;
        })}</tbody>
      </table></div>`)}
    ${state.deleting ? html`<div class="confirm-box"><p>删除本地的全部「${state.deleting.name}」？删除后不能恢复，${state.deleting.days ? "需要时再点「更新」重新下载" : "这类数据只能等程序运行时重新记录"}。</p>
      <div class="controls"><button type="button" class="btn danger" data-data="delete-confirm">确认删除</button>
        <button type="button" class="btn ghost" data-data="delete-cancel">取消</button></div></div>` : ""}`;
}

function paint(ctx) {
  ctx.setHtmlIfChanged($("review-filters"), filtersView());
  ctx.setHtmlIfChanged($("review-scan"), scanView());
  const confirm = $("scan-confirm");
  if (confirm) ctx.setHtmlIfChanged(confirm, scanConfirmView());
  ctx.setHtmlIfChanged($("review-signals"), signalsView());
  ctx.setHtmlIfChanged($("review-checkups"), checkupsView());
  ctx.setHtmlIfChanged($("review-costs"), costsView());
  ctx.setHtmlIfChanged($("review-holders"), holdersView());
  ctx.setHtmlIfChanged($("review-dataset"), datasetView());
}

async function loadSignals(ctx) {
  const ticket = latest("review-signals");
  const query = new URLSearchParams({ ...state.query, alertedOnly: state.query.alertedOnly ? "true" : "false" });
  try {
    const data = await ctx.getJson(`/api/review/signals?${query}`, { timeout: 60_000 });
    if (!ticket.current()) return;
    state.signals = data;
    state.signalsError = "";
  } catch (error) {
    if (ticket.current()) state.signalsError = error instanceof Error ? error.message : "统计失败";
  }
}

async function load(ctx, path, key) {
  try {
    state[key] = await ctx.getJson(path, { timeout: 60_000 });
    state[`${key}Error`] = "";
  } catch (error) {
    state[`${key}Error`] = error instanceof Error ? error.message : "读取失败";
  }
}

const allItems = DATA_GROUPS.flatMap((group) => group.items);

const page = {
  id: "review",
  refreshMs: 30_000,
  mount(root, ctx) {
    root.innerHTML = toHtml(skeleton());
    // <details> 的开合记在 state 里，重画时保持（toggle 事件不冒泡，用捕获阶段监听）。
    root.addEventListener("toggle", (event) => {
      const id = event.target?.dataset?.fold;
      if (!id) return;
      if (event.target.open) state.open.add(id); else state.open.delete(id);
    }, true);
    delegate(root, "change", "[data-query]", (event, target) => {
      const key = target.dataset.query;
      state.query[key] = target.type === "checkbox" ? target.checked : target.value;
      void loadSignals(ctx).then(() => paint(ctx));
    });
    delegate(root, "click", "[data-source]", (event, target) => {
      state.query.source = target.dataset.source;
      state.signals = null;
      paint(ctx);
      void loadSignals(ctx).then(() => paint(ctx));
    });
    root.addEventListener("submit", async (event) => {
      event.preventDefault();
      const form = event.target;
      if (form.id === "scan-form") {
        const values = Object.fromEntries(new FormData(form).entries());
        state.scanConfirm = { days: Math.trunc(Number(values.days)), top: Math.trunc(Number(values.top)), percent: Number(values.percent),
          windowMinutes: Math.trunc(Number(values.windowMinutes)), zScore: Number(values.zScore) };
        state.scanMessage = Object.values(state.scanConfirm).every((value) => Number.isFinite(value) && value >= 0) ? "" : "请填写有效的数字。";
        if (state.scanMessage) state.scanConfirm = false;
        paint(ctx);
      } else if (form.id === "holders-form") {
        const symbol = String(new FormData(form).get("symbol") ?? "").trim().toUpperCase();
        if (!/^[A-Z0-9_]{2,30}$/.test(symbol)) {
          state.holdersError = "合约写成 DOGEUSDT 这样。";
          return paint(ctx);
        }
        state.holdersBusy = true;
        state.holdersError = "";
        paint(ctx);
        try {
          state.holders = await ctx.getJson(`/api/markets/holders?${new URLSearchParams({ symbol })}`, { timeout: 90_000 });
        } catch (error) {
          state.holders = null;
          state.holdersError = error instanceof Error ? error.message : "持币资料请求失败，请稍后重试。";
        }
        state.holdersBusy = false;
        paint(ctx);
      }
    });
    delegate(root, "click", "[data-action], [data-data]", (event, target) => void act(target, ctx));
    paint(ctx);
  },
  async refresh(root, ctx) {
    await Promise.all([loadSignals(ctx), load(ctx, "/api/review/checkups", "checkups"), load(ctx, "/api/review/costs", "costs"), load(ctx, "/api/dataset", "dataset")]);
    paint(ctx);
    // 扫描或下载进行中时每 5 秒看一次进度；切到别的页签就停。
    clearTimeout(page.timer);
    if (state.signals?.scan?.status === "running" || state.dataset?.job?.status === "running") {
      page.timer = setTimeout(() => {
        if (!root.hidden) void page.refresh(root, ctx);
      }, 5_000);
    }
  },
};

async function act(target, ctx) {
  const action = target.dataset.action;
  const data = target.dataset.data;
  if (action === "scan-cancel") {
    state.scanConfirm = false;
  } else if (action === "scan-start") {
    const result = await ctx.api("/api/signals/scan", "POST", state.scanConfirm);
    state.scanConfirm = false;
    state.scanMessage = result.ok ? "" : result.error;
    if (result.ok) {
      await loadSignals(ctx);
      return page.refresh(target.closest(".page"), ctx);
    }
  } else if (data === "prepare") {
    const item = allItems.find((entry) => entry.kind === target.dataset.kind);
    const result = await ctx.api("/api/dataset/prepare", "POST", { days: item.days, kind: item.kind });
    state.datasetMessage = result.ok ? `已开始更新${item.name}。` : result.error;
    await load(ctx, "/api/dataset", "dataset");
    if (result.ok) return page.refresh(target.closest(".page"), ctx);
  } else if (data === "cancel") {
    const result = await ctx.api("/api/dataset/cancel", "POST", {});
    state.datasetMessage = result.ok ? "正在取消：当前合约下载完就停，已下载的部分保留，下次接着下。" : result.error;
    await load(ctx, "/api/dataset", "dataset");
  } else if (data === "delete") {
    state.deleting = allItems.find((entry) => entry.kind === target.dataset.kind);
  } else if (data === "delete-cancel") {
    state.deleting = null;
  } else if (data === "delete-confirm") {
    const item = state.deleting;
    state.deleting = null;
    const result = await ctx.api("/api/dataset/delete", "POST", { kind: item.kind });
    state.datasetMessage = result.ok ? `已删除${item.name}。数据库文件大小不会马上变小。` : result.error;
    await load(ctx, "/api/dataset", "dataset");
  }
  paint(ctx);
}

export default page;
