// 手画的小图表（SVG）：K 线、折线、爆仓柱。颜色走 style.css 里的类，跟着明暗主题变；不用第三方图表库。

import { esc, fixed, raw, when } from "./util.js";

function scale(values, low, high) {
  const min = Math.min(...values);
  const max = Math.max(...values);
  const span = max - min || Math.abs(max) || 1;
  return (value) => high - ((value - min) / span) * (high - low);
}

/** K 线：bars 是 [开盘时间, 开, 高, 低, 收, 成交额]。最右边标最新价。 */
export function candleChart(bars, { width = 640, height = 170 } = {}) {
  if (!bars?.length) return raw(`<div class="chart-empty">没有 K 线数据</div>`);
  const pad = { top: 8, bottom: 16, left: 4, right: 54 };
  const y = scale(bars.flatMap((bar) => [bar[2], bar[3]]), pad.top, height - pad.bottom);
  const step = (width - pad.left - pad.right) / bars.length;
  const body = Math.max(1, step * 0.65);
  const parts = bars.map((bar, index) => {
    const [, open, high, low, close] = bar;
    const x = pad.left + index * step + step / 2;
    const up = close >= open;
    const top = y(Math.max(open, close));
    const bottom = y(Math.min(open, close));
    return `<g class="${up ? "c-up" : "c-down"}"><line x1="${x}" x2="${x}" y1="${y(high)}" y2="${y(low)}"/>` +
      `<rect x="${x - body / 2}" y="${top}" width="${body}" height="${Math.max(1, bottom - top)}"/></g>`;
  }).join("");
  const last = bars[bars.length - 1][4];
  const lastY = y(last);
  const first = when(bars[0][0]).split(" ")[1]?.slice(0, 5) ?? "";
  const end = when(bars[bars.length - 1][0]).split(" ")[1]?.slice(0, 5) ?? "";
  return raw(`<svg class="chart" viewBox="0 0 ${width} ${height}" role="img" aria-label="最近 ${bars.length} 根 1 分钟 K 线">` +
    `<line class="c-grid" x1="${pad.left}" x2="${width - pad.right}" y1="${lastY}" y2="${lastY}"/>${parts}` +
    `<text class="c-label" x="${width - pad.right + 4}" y="${lastY + 4}">${esc(fixed(last, 8))}</text>` +
    `<text class="c-axis" x="${pad.left}" y="${height - 3}">${esc(first)}</text>` +
    `<text class="c-axis" x="${width - pad.right}" y="${height - 3}" text-anchor="end">${esc(end)}</text></svg>`);
}

/** 折线：points 是 [时间, 数值]。 */
export function lineChart(points, { width = 640, height = 70, label = "" } = {}) {
  if (!points?.length) return raw(`<div class="chart-empty">没有数据</div>`);
  const pad = { top: 6, bottom: 6, left: 4, right: 54 };
  const y = scale(points.map((point) => point[1]), pad.top, height - pad.bottom);
  const step = (width - pad.left - pad.right) / Math.max(1, points.length - 1);
  const path = points.map((point, index) => `${index ? "L" : "M"}${pad.left + index * step},${y(point[1])}`).join(" ");
  return raw(`<svg class="chart" viewBox="0 0 ${width} ${height}" role="img" aria-label="${esc(label)}">` +
    `<path class="c-line" d="${path}"/></svg>`);
}

/** 爆仓柱：buckets 是 [时间, 空单被强平, 多单被强平]，空单（推涨）在上、多单（推跌）在下。 */
export function liquidationBars(buckets, { width = 640, height = 70 } = {}) {
  if (!buckets?.length) return raw(`<div class="chart-empty">没有爆仓数据</div>`);
  const max = Math.max(1, ...buckets.flatMap((bucket) => [bucket[1], bucket[2]]));
  const middle = height / 2;
  const step = (width - 58) / buckets.length;
  const bar = Math.max(1, step * 0.6);
  const parts = buckets.map((bucket, index) => {
    const x = 4 + index * step + (step - bar) / 2;
    const up = (bucket[1] / max) * (middle - 4);
    const down = (bucket[2] / max) * (middle - 4);
    return `<rect class="c-up-fill" x="${x}" y="${middle - up}" width="${bar}" height="${up}"/>` +
      `<rect class="c-down-fill" x="${x}" y="${middle}" width="${bar}" height="${down}"/>`;
  }).join("");
  return raw(`<svg class="chart" viewBox="0 0 ${width} ${height}" role="img" aria-label="最近 1 小时每 5 分钟爆仓">` +
    `<line class="c-grid" x1="4" x2="${width - 54}" y1="${middle}" y2="${middle}"/>${parts}</svg>`);
}
