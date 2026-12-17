// 告警的共用小组件（「策略」页签用）：合并连续告警、体检数字格、体检文字分析、这一串告警、币种详情（走势、持仓量、
// 爆仓、资金费率、盘口和基本面）。所有判断都由后端算好，这里只排版。

import { latest } from "../core.js";
import { candleChart, lineChart, liquidationBars } from "../charts.js";
import { ago, amount, fixed, groupAlerts, html, percent, when } from "../util.js";

/** 同一个币和上一条告警相隔不超过这么久，算连续告警，合成一行。和后端钉钉冷却（store.rs 的 NOTIFY_COOLDOWN_MS）一致。 */
const MERGE_GAP = 15 * 60_000;
export const TONES = { plus: ["加分", "up"], minus: ["减分", "down"], neutral: ["中性", ""], missing: ["缺数据", "missing"] };

/** 币种详情缓存：symbol → { loading } / { data, at } / { error }。超过 10 分钟没再读的丢掉，免得看的币多了越占越多。 */
const details = new Map();
const DETAIL_KEEP_MS = 10 * 60_000;

function pruneDetails(now) {
  for (const [symbol, entry] of details) {
    if (!entry.loading && now - (entry.at ?? 0) > DETAIL_KEEP_MS) details.delete(symbol);
  }
}

/** 告警按时间从新到旧，同一个币连续的合成一组（组的 id 是最早那条告警的 id）。 */
export function alertGroups(records) {
  return groupAlerts([...(records ?? [])].sort((a, b) => b.event.time - a.event.time), MERGE_GAP);
}

export function checkupOf(record, now) {
  const context = record.event.context;
  if (context && typeof context === "object" && context.checkup?.items) return { kind: "ready", checkup: context.checkup };
  if (context === "request-failed" || context === "queue-skipped") return { kind: "failed" };
  if (context && typeof context === "object") return { kind: "none" };
  return now - record.confirmedAt < 60_000 ? { kind: "pending" } : { kind: "none" };
}

export function detailView(entry) {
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

export function scoreView(result) {
  if (result.kind === "ready") {
    return html`<span class="alert-score"><span class="tag up">${result.checkup.plus} 加</span><span class="tag down">${result.checkup.minus} 减</span></span>`;
  }
  const text = { pending: "体检中", failed: "没完成", none: "无体检" }[result.kind];
  return html`<span class="tag missing">${text}</span>`;
}

/** 每条告警的钉钉推送结果；没开钉钉通知（disabled）时不显示。冷却规则见后端 store.rs 的 NOTIFY_COOLDOWN_MS。 */
const DELIVERY = { sent: ["已推钉钉", "up"], cooldown: ["冷却中没推", "missing"], queued: ["等待推送", ""], sending: ["正在推送", ""] };

function deliveryTag(record) {
  if (!record.delivery || record.delivery === "disabled") return "";
  const [label, tone] = DELIVERY[record.delivery] ?? ["没推成", "down"];
  return html`<span class="tag ${tone}">${label}</span>`;
}

/** 合并行展开后列出这一串告警，每条一行。 */
export function chainView(group, now) {
  const ups = group.records.filter((record) => record.event.change > 0).length;
  const downs = group.records.length - ups;
  return html`<p class="muted">这一串共 ${group.records.length} 条告警（涨 ${ups} · 跌 ${downs}），下面的体检是最新一条的。钉钉每个币 15 分钟只推一次，级别更高的照推。</p>
    <table class="chain-table"><tbody>${group.records.map((record) => html`<tr>
      <td class="num alert-time">${when(record.event.time)}</td>
      <td class="num"><span class="${record.event.change > 0 ? "up" : "down"}">${percent(record.event.change)}</span> <span class="muted">${record.event.seconds}s·${record.event.level}级</span></td>
      <td class="num">${fixed(record.event.volume?.multiple, 1)} 倍</td>
      <td>${scoreView(checkupOf(record, now))}</td>
      <td>${deliveryTag(record)}</td>
    </tr>`)}</tbody></table>`;
}

/** 体检的逐条文字分析（每项一行：指标、说明、加分 / 减分）。策略页右侧面板也用。 */
export function checkupItemsView(items) {
  return html`<ul class="checkup-items">${items.map((item) => {
    const [label, tone] = TONES[item.tone] ?? TONES.missing;
    return html`<li><span class="muted">${item.label}</span><span>${item.text}</span><span class="tag ${tone}">${label}</span></li>`;
  })}</ul>`;
}

/** 读币种详情；1 分钟内读过就不再读（force 时照读）。 */
export async function loadCoin(ctx, rerender, symbol, force = false) {
  pruneDetails(Date.now());
  const cached = details.get(symbol);
  if (!force && cached && !cached.error && Date.now() - (cached.at ?? 0) < 60_000) return;
  if (!cached?.data) details.set(symbol, { loading: true });
  rerender();
  const ticket = latest(`detail:${symbol}`);
  try {
    const data = await ctx.getJson(`/api/markets/coin?symbol=${encodeURIComponent(symbol)}`, { timeout: 30_000 });
    if (ticket.current()) details.set(symbol, { data, at: Date.now() });
  } catch (error) {
    if (ticket.current()) details.set(symbol, { error: error instanceof Error ? error.message : "读取失败" });
  }
  rerender();
}


/** 告警时间：今天的只写时分秒，更早的写日期和时分。 */
function shortTime(ms) {
  const [day, time] = when(ms).split(" ");
  return day === when(Date.now()).split(" ")[0] ? time : `${day} ${time.slice(0, 5)}`;
}

/** 策略页左边表格的告警列（只放价格对比）：时间、交易对（连续几次）、异动幅度、告警价、现价、告警后涨跌。
 * 体检、条件、成交额这些在右边的详情栏。 */
export const ALERT_HEAD = html`<th>时间</th><th>交易对</th><th class="num">异动</th><th class="num">告警价</th><th class="num">现价</th><th class="num">告警后</th>`;

/** `prices` 是后端给的现价 `{symbol: {price, time}}`，行情断开时没有这个币。 */
export function alertCells(group, prices) {
  const record = group.records[0];
  const count = group.records.length;
  const first = group.records[count - 1];
  const { event } = record;
  const now = prices?.[event.symbol]?.price;
  const since = now && event.price ? (now / event.price - 1) * 100 : null;
  return html`<td class="num alert-time">${shortTime(event.time)}</td>
    <td><strong>${event.symbol}</strong>${count > 1 ? html` <span class="tag sky">连续 ${count} 次</span>` : ""}</td>
    <td class="num"><span class="alert-change ${event.change > 0 ? "up" : "down"}">${percent(event.change)}</span> <span class="muted">${event.seconds}s</span></td>
    <td class="num">${fixed(event.price, 8)}</td>
    <td class="num">${now ? fixed(now, 8) : "—"}</td>
    <td class="num">${since === null ? "—" : html`<span class="${since >= 0 ? "up" : "down"}">${percent(since)}</span>`}</td>`;
}

/** 详情栏的关键数字：按体检结论上色（绿 = 加分，红 = 减分）。 */
export function alertFactsView(group, now = Date.now()) {
  const record = group.records[0];
  const result = checkupOf(record, now);
  const checkup = result.kind === "ready" ? result.checkup : null;
  const facts = checkup?.facts ?? {};
  const tone = (key) => {
    const item = checkup?.items?.find((entry) => entry.key === key);
    return item?.tone === "plus" ? "up" : item?.tone === "minus" ? "down" : "";
  };
  const liquidations = (facts.longLiquidations ?? 0) + (facts.shortLiquidations ?? 0);
  const fact = (label, key, text) => html`<div class="kv"><span>${label}</span><strong class="${tone(key)}">${checkup ? text : "—"}</strong></div>`;
  return html`<div class="fact-grid">
    ${fact("成交额倍数", "volume", `${fixed(record.event.volume?.multiple, 1)} 倍`)}
    ${fact("窗口成交额", "volume", amount(facts.windowTurnover))}
    ${fact("持仓 15 分", "openInterest", percent(facts.openInterestChange))}
    ${fact("爆仓 5 分", "liquidation", liquidations > 0 ? amount(liquidations) : "无")}
    ${fact("资金费率", "funding", percent(facts.fundingRate, 4))}
    ${fact("BTC 同期", "market", percent(facts.btcChange))}
    ${fact("24h 成交额", "liquidity", amount(facts.turnover24h))}
    ${fact("体检", "", checkup ? `${checkup.plus} 加 · ${checkup.minus} 减` : "")}
  </div>`;
}

/** 一组告警的说明：这一串告警（连续时）、价格变化、体检文字分析。 */
export function alertSummaryView(group, now = Date.now()) {
  const record = group.records[0];
  const { event } = record;
  const result = checkupOf(record, now);
  const checkup = result.kind === "ready" ? result.checkup : null;
  return html`${group.records.length > 1 ? chainView(group, now) : ""}
    <p class="muted num">${fixed(event.previous, 8)} → ${fixed(event.price, 8)} USDT · ${event.seconds} 秒内 · ${event.level} 级 ·
      窗口成交额 ${amount(checkup?.facts?.windowTurnover)}，是平时的 ${fixed(event.volume?.multiple, 1)} 倍</p>
    ${checkup?.decision?.version === "1.1" ? html`<p><strong>首检 · ${checkup.decision.label}</strong> · ${checkup.decision.reasons?.[0]}</p>` : ""}
    ${checkup ? html`${checkupItemsView(checkup.items)}
      <p class="muted">${checkup.plus} 项加分 · ${checkup.minus} 项减分。体检按「顺着异动方向」判断，经验规则，还没用历史数据检验，不构成下单建议。</p>`
      : html`<p class="muted">${result.kind === "pending" ? "正在体检，通常 10 秒内完成…"
        : result.kind === "failed" ? "这条告警的体检没有完成（请求失败或告警太多排不上）。"
        : "这条告警发生在体检功能上线之前，没有体检数据。"}</p>`}`;
}

/** 币种详情（读过的缓存）。 */
export function coinView(symbol) {
  return detailView(details.get(symbol));
}
