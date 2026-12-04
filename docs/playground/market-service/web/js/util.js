// 不碰页面的纯函数：转义与模板、数字格式化、时间。可以直接在 Node 里测试（web/js/util.test.mjs）。

const SAFE = Symbol("safe-html");

/** HTML 转义。凡是来自服务端或第三方的文字，拼进页面前都要经过它（html 模板会自动做）。 */
export function esc(value) {
  return String(value).replace(/[&<>"']/g, (character) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  })[character]);
}

/** 标记一段已经确认安全的 HTML，不再转义。只用于自己写死的片段。 */
export function raw(text) {
  return { [SAFE]: String(text) };
}

function render(value) {
  if (value === null || value === undefined || value === false) return "";
  if (Array.isArray(value)) return value.map(render).join("");
  if (typeof value === "object" && SAFE in value) return value[SAFE];
  return esc(value);
}

/** 模板：插进去的值默认转义；数组逐个拼接；null / undefined / false 不显示；html`` 的结果可以嵌套。 */
export function html(strings, ...values) {
  let output = strings[0];
  values.forEach((value, index) => { output += render(value) + strings[index + 1]; });
  return raw(output);
}

/** 模板结果转成字符串。 */
export function toHtml(fragment) {
  return render(fragment);
}

/** 数字或数字字符串转数字；转不了是 null（显示成「—」，不会显示成 0）。 */
export function num(value) {
  if (value === null || value === undefined || value === "") return null;
  const number = typeof value === "number" ? value : Number(value);
  return Number.isFinite(number) ? number : null;
}

/** 固定小数位，去掉多余的 0；未知显示「—」。 */
export function fixed(value, digits = 2) {
  const number = num(value);
  if (number === null) return "—";
  const text = number.toFixed(digits);
  return text.includes(".") ? text.replace(/\.?0+$/, "") : text;
}

/** 带正负号；0 不带号。 */
export function signed(value, digits = 2) {
  const number = num(value);
  if (number === null) return "—";
  const text = fixed(number, digits);
  return number > 0 && text !== "0" ? `+${text}` : text;
}

/** 已经是百分数的值（1.5 表示 1.5%）。 */
export function percent(value, digits = 2) {
  const text = signed(value, digits);
  return text === "—" ? text : `${text}%`;
}

/** 金额写成「x 亿」「x 万」。 */
export function amount(value) {
  const number = num(value);
  if (number === null) return "—";
  const absolute = Math.abs(number);
  if (absolute >= 1e8) return `${fixed(number / 1e8, 2)} 亿`;
  if (absolute >= 1e4) return `${fixed(number / 1e4, 0)} 万`;
  return fixed(number, 2);
}

/** 北京时间，例如 12/2 15:43:33。 */
export function when(ms) {
  const time = num(ms);
  if (time === null) return "—";
  const date = new Date(time + 8 * 3600_000);
  const pad = (value) => String(value).padStart(2, "0");
  return `${date.getUTCMonth() + 1}/${date.getUTCDate()} ${pad(date.getUTCHours())}:${pad(date.getUTCMinutes())}:${pad(date.getUTCSeconds())}`;
}

/** 多久以前：3 秒前、2 分钟前、1 小时前。 */
export function ago(ms, now = Date.now()) {
  const time = num(ms);
  if (time === null) return "—";
  const seconds = Math.max(0, Math.round((now - time) / 1000));
  if (seconds < 60) return `${seconds} 秒前`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)} 分钟前`;
  if (seconds < 86_400) return `${Math.floor(seconds / 3600)} 小时前`;
  return `${Math.floor(seconds / 86_400)} 天前`;
}

/** 区块标题：眉标 + 标题 + 一句说明。 */
export function sectionHead({ eyebrow, title, description, coral = false }) {
  return html`<div class="section-head">
    <span class="eyebrow${coral ? " coral" : ""}">${eyebrow}</span>
    <h1>${title}</h1>
    ${description ? html`<p>${description}</p>` : ""}
  </div>`;
}

/** 空状态：写清楚为什么是空的、下一步做什么。 */
export function emptyState(title, text) {
  return html`<div class="card empty"><strong>${title}</strong>${text}</div>`;
}

/**
 * 把同一个币连续的告警合成一组：和这个币上一条告警相隔不超过 gapMs 就算连续。
 * records 要按时间从新到旧传入；返回的组也是从新到旧，组里的告警同样从新到旧。
 * 组的 id 取最早那条告警的 id，后面再来新告警时 id 不变，展开状态不会丢。
 */
export function groupAlerts(records, gapMs) {
  const open = new Map();
  const groups = [];
  for (const record of records) {
    const symbol = record.event.symbol;
    const group = open.get(symbol);
    const oldest = group?.records[group.records.length - 1];
    if (group && oldest.event.time - record.event.time <= gapMs) {
      group.records.push(record);
      group.id = String(record.id);
    } else {
      const fresh = { symbol, id: String(record.id), records: [record] };
      open.set(symbol, fresh);
      groups.push(fresh);
    }
  }
  return groups;
}
