// 和页面、请求打交道的小框架（参考 arb-bot 的 app.js，只拿与业务无关的部分）：
// - getJson 用于读：出错就抛异常，由页面在当前区块显示红色提示；
// - api 用于写：从不抛异常，返回 {ok, status, body}，因为交易接口的错误响应里常带着要展示的内容；
// - 令牌放在请求头 Authorization: Bearer，不放地址栏、不写 cookie；
// - setHtmlIfChanged 内容没变就不动页面，定时刷新不会打断选中、滚动和悬停提示；
// - latest() 给每次请求编号，慢回来的旧响应直接丢掉。

import { toHtml } from "./util.js";

export const $ = (id) => document.getElementById(id);

/** 本地记忆：隐私模式下存不了时退回内存，不影响使用。 */
const memory = new Map();
export const store = {
  get(key, fallback = null) {
    try {
      const value = window.localStorage.getItem(`workbench.${key}`);
      return value === null ? (memory.has(key) ? memory.get(key) : fallback) : value;
    } catch {
      return memory.has(key) ? memory.get(key) : fallback;
    }
  },
  set(key, value) {
    memory.set(key, value);
    try {
      if (value === null) window.localStorage.removeItem(`workbench.${key}`);
      else window.localStorage.setItem(`workbench.${key}`, value);
    } catch { /* 存不了就只记在内存里 */ }
  },
};

/** 当前令牌：手动填过的优先，否则用页面里嵌的。 */
export function token() {
  const saved = store.get("token");
  if (saved) return saved;
  const embedded = document.querySelector('meta[name="workbench-token"]')?.content ?? "";
  return /^[0-9a-f]{64}$/i.test(embedded) ? embedded : "";
}

export function setToken(value) {
  store.set("token", value || null);
}

/**
 * 内容没变就不动页面。重画会换掉里面的横向滚动表格（.table-wrap），先记住滚动位置、画完按顺序恢复，
 * 不然定时刷新会把滚到右边的宽表格弹回最左边；节点自己是滚动容器时（策略页的侧边面板）也保留纵向位置。
 */
export function setHtmlIfChanged(node, fragment) {
  const text = toHtml(fragment);
  if (node.__html === text) return;
  const scrolls = [...node.querySelectorAll(".table-wrap")].map((wrap) => wrap.scrollLeft);
  const top = node.scrollTop;
  node.innerHTML = text;
  node.__html = text;
  if (top) node.scrollTop = top;
  if (scrolls.some(Boolean)) {
    node.querySelectorAll(".table-wrap").forEach((wrap, index) => { if (scrolls[index]) wrap.scrollLeft = scrolls[index]; });
  }
}

/** 事件委托：在容器上绑一次，表格反复重画也不用重新绑。 */
export function delegate(root, event, selector, handler) {
  root.addEventListener(event, (domEvent) => {
    const target = domEvent.target instanceof Element ? domEvent.target.closest(selector) : null;
    if (target && root.contains(target)) handler(domEvent, target);
  });
}

/** 请求编号：const ticket = latest(key); ...; if (!ticket.current()) return; */
const tickets = new Map();
export function latest(key) {
  const number = (tickets.get(key) ?? 0) + 1;
  tickets.set(key, number);
  return { current: () => tickets.get(key) === number };
}

function headers(json) {
  const result = {};
  const value = token();
  if (value) result.Authorization = `Bearer ${value}`;
  if (json) result["Content-Type"] = "application/json";
  return result;
}

function explain(status, body, fallback) {
  const message = (body && typeof body === "object" && typeof body.error === "string") ? body.error : fallback;
  return status === 401 || status === 403 ? `${message} 可以刷新页面，或点右上角「模式」重新填写令牌。` : message;
}

/** 读接口：出错抛异常（带可以直接显示的中文说明）。 */
export async function getJson(path, { signal, timeout = 20_000 } = {}) {
  const response = await fetch(path, {
    headers: headers(false), cache: "no-store",
    signal: signal ? AbortSignal.any([signal, AbortSignal.timeout(timeout)]) : AbortSignal.timeout(timeout),
  });
  const body = await response.json().catch(() => null);
  if (!response.ok) {
    const error = new Error(explain(response.status, body, `请求失败（${response.status}）。`));
    error.status = response.status;
    error.body = body;
    throw error;
  }
  return body;
}

/** 写接口：从不抛异常，返回 {ok, status, body}。 */
export async function api(path, method, body, { timeout = 60_000 } = {}) {
  try {
    const response = await fetch(path, {
      method, headers: headers(true), body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(timeout),
    });
    const parsed = await response.json().catch(() => null);
    const result = { ok: response.ok, status: response.status, body: parsed };
    if (!response.ok) result.error = explain(response.status, parsed, `操作失败（${response.status}）。`);
    return result;
  } catch (error) {
    return { ok: false, status: 0, body: null, error: `连不上本机服务：${error instanceof Error ? error.message : error}` };
  }
}
