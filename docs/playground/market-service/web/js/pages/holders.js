// 持币集中度（原来在「复盘」页签）：现查链上前 200 个地址占多少市值。策略页侧边面板里点了才查。
// 有供应上限时，持仓市值除以总市值；无上限时除以流通市值。支持情况取决于这条链的数据源。

import { amount, fixed, html, when } from "../util.js";

/** symbol → { busy } / { data } / { error }。 */
const holders = new Map();
/** 地址明细展开着的币。详情栏每次刷新都会重画，靠这里记住展开状态，不然过一会儿就自己收起来了。 */
const openFolds = new Set();

/** 详情栏里 <details> 开合时调用（toggle 事件不冒泡，页面用捕获阶段监听）。 */
export function rememberHoldersFold(event) {
  const target = event.target;
  if (!(target instanceof HTMLDetailsElement) || !target.dataset.holders) return;
  if (target.open) openFolds.add(target.dataset.holders); else openFolds.delete(target.dataset.holders);
}

/** 地址缩写：前 6 位 + … + 后 4 位，完整地址放在悬停提示和链接里。 */
export function shortAddress(address) {
  const text = String(address ?? "");
  return text.length > 14 ? `${text.slice(0, 6)}…${text.slice(-4)}` : text;
}

/** 公认的销毁地址，数据源不给标签时也能认出来。 */
const BURN = new Set(["0x000000000000000000000000000000000000dead", "0x0000000000000000000000000000000000000000"]);

function labelOf(row) {
  if (row.label) return row.label;
  return BURN.has(String(row.address ?? "").toLowerCase()) ? "销毁地址" : "";
}

export async function loadHolders(ctx, rerender, symbol) {
  if (holders.get(symbol)?.busy) return;
  holders.set(symbol, { busy: true });
  rerender();
  try {
    holders.set(symbol, { data: await ctx.getJson(`/api/markets/holders?${new URLSearchParams({ symbol })}`, { timeout: 90_000 }) });
  } catch (error) {
    holders.set(symbol, { error: error instanceof Error ? error.message : "持币资料请求失败，请稍后重试。" });
  }
  rerender();
}

export function holdersView(symbol) {
  const state = holders.get(symbol) ?? {};
  if (state.busy) return html`<p class="muted">正在统计，链上数据可能要几十秒…</p>`;
  if (state.error) return html`<div class="notice error">${state.error}</div>`;
  const data = state.data;
  if (!data) return html`<div class="controls"><button type="button" class="btn small" data-action="holders" data-symbol="${symbol}">查持币集中度</button>
    <span class="muted">现查链上前 200 个地址，比较慢（几十秒）；成功结果缓存 6 小时。</span></div>`;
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
      <details class="fold" data-holders="${symbol}" ${openFolds.has(symbol) ? "open" : ""}><summary>前 ${rows.length} 个地址明细</summary><div class="table-wrap"><table>
        <thead><tr><th class="num">#</th><th>地址</th><th>标签</th><th class="num">持仓量</th><th class="num">${shareLabel}</th></tr></thead>
        <tbody>${rows.map((row, index) => {
          const label = labelOf(row);
          return html`<tr><td class="num muted">${index + 1}</td>
            <td class="num"><span title="${row.address}">${link(row.explorerUrl, shortAddress(row.address))}</span></td>
            <td>${label ? html`<span class="tag sky">${label}</span>` : html`<span class="muted">—</span>`}</td>
            <td class="num">${about}${amount(Number(row.amount))}</td><td class="num">${about}${fixed(row[key], 2)}%</td></tr>`;
        })}</tbody>
      </table></div></details>
      <p class="muted">地址可能属于交易所、托管方、锁仓、销毁或其他合约，同一持有人也可能用多个地址。${data.sourceUrl ? link(data.sourceUrl, `${data.sourceName ?? ""} 地址来源`) : ""}</p>` : ""}`;
}
