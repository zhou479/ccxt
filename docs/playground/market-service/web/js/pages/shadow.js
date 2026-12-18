// 独立的只读台账。筛选只作用于影子快照，不复用策略页的实时候选或账户持仓。
import { delegate, latest } from "../core.js";
import { emptyState, fixed, html, percent, sectionHead, signed, when } from "../util.js";

const slotLabel = (s) => s === 0 ? "首检" : s < 60 ? `+${s} 秒` : `+${s / 60} 分`;
const color = (v) => v > 0 ? "up" : v < 0 ? "down" : "";
const rate = (s) => s.settled ? `${fixed(100 * s.wins / s.settled, 1)}%` : "—";
const mean = (s) => s.settled ? percent(s.netSum / s.settled, 3) : "—";
const exit = { take: "止盈", stop: "止损", time: "到期", breakeven: "保本" };
const metric = (label, value, note, tone = "") => html`<div class="stat"><div class="stat-label">${label}</div>
  <div class="stat-value ${tone}">${value}</div><div class="stat-note">${note}</div></div>`;

function detail(r) {
  const p = r.plan, o = r.outcome, t = r.timing;
  const delta = r.price > 0 ? 100 * (p.price / r.price - 1) : null;
  const phase = [["持仓量", t?.oiMs], ["基差", t?.premiumMs], ["BTC", t?.btcMs], ["成交额", t?.tickerMs],
    ["K 线", t?.klinesMs], ["强平", t?.liquidationMs], ["聚合成交请求", r.requestMs], ["等待盘口任务", r.dispatchMs], ["盘口", r.depthMs]];
  return html`<div class="shadow-detail">
    <div><strong>体检与采样 · ${slotLabel(r.slot)}</strong>
      <p>V${r.version} · ${r.name === "chase" ? "顺势" : "反手"}${r.side === "long" ? "做多" : "做空"} · ${fixed(p.netRr)}R</p>
      <p>${r.decision?.label} · ${r.decision?.reasons?.join(" / ")}</p>
      ${r.reason ? html`<p class="muted">${r.reason}</p>` : ""}
      <p>告警 ${when(r.started)} · ${fixed(r.price, 8)}<br>模拟入场 ${when(r.at)} · ${fixed(p.price, 8)} · 价格变化 ${percent(delta, 3)}</p>
      <p>告警至采样 ${fixed(r.latencyMs == null ? null : r.latencyMs / 1000, 2)} 秒${r.slot ? "（含计划等待）" : ""}</p>
      ${t ? html`<p>${t.confirmMs != null ? `确认 ${t.confirmMs} ms · 排队 ${t.queueMs} ms · ` : ""}采集 ${t.gatherMs} ms</p>
        <p class="muted">${phase.filter(([, v]) => v != null).map(([k, v]) => `${k} ${v} ms`).join(" / ")} · 复用 ${r.reusedGroups ?? 0} 组成交</p>` : ""}
      ${r.missing ? html`<p class="warn">${r.missing}</p>` : ""}
    </div>
    <div><strong>冻结计划</strong>
      <p>${p.note}</p>
      <p>止损 ${fixed(p.stopLoss, 8)}（${fixed(p.stopLossPercent)}%）<br>止盈 ${fixed(p.takeProfit, 8)}（${fixed(p.takeProfitPercent)}%）</p>
      <p>${p.sizeBasis ?? "模拟名义金额"} · ${fixed(p.notional, 3)} USDT<br>预计亏损 ${fixed(p.riskUsdt, 4)} USDT · 往返成本 ${fixed(p.costPercent, 3)}%</p>
      ${p.spacePercent != null ? html`<p>剩余空间 ${fixed(p.spacePercent, 3)}% · 最低目标 ${fixed(p.requiredTargetPercent, 3)}%</p>` : ""}
    </div>
    <div><strong>回放结果</strong>
      ${o ? html`<p>回放至 ${when(o.through)} · ${exit[o.exit] ?? "已结算"}</p>
        <p>最大浮盈 ${percent(o.mfe, 3)} · 最大浮亏 ${percent(o.mae, 3)}</p>
        <p>净收益 ${signed(o.netUsdt, 4)} USDT · ${percent(o.net, 3)}${o.netR == null ? "" : ` · ${signed(o.netR)}R`}</p>
        ${o.breakeven ? html`<p>1R 保本对照 · ${o.breakeven.armedAt == null ? "未激活" : exit[o.breakeven.exit]} · ${percent(o.breakeven.net, 3)}<br>相差 ${signed(o.breakeven.delta, 3)} 个百分点</p>` : ""}`
        : html`<p>${r.gap || `等待回放，计划截止 ${when(r.end)}`}</p>`}
    </div></div>`;
}

function entry(r, selected) {
  const o = r.outcome;
  const label = o ? exit[o.exit] ?? "已结算" : r.status === "pending" ? "待结算" : "缺行情";
  const key = `${r.id}/${r.slot}/${r.name}`;
  const active = selected === key;
  return html`<tr class="${active ? "selected" : ""}">
    <td><button class="btn small ghost" data-detail="${key}" aria-expanded="${active}">${active ? "收起" : "详情"}</button> <strong>${r.symbol}</strong></td>
    <td>${when(r.started)}</td><td>${slotLabel(r.slot)}</td><td>V${r.version} · ${r.name === "chase" ? "顺势" : "反手"}${r.side === "long" ? "做多" : "做空"}</td>
    <td class="num">${fixed(r.plan.price, 8)}</td><td class="num">${fixed(r.plan.netRr)}R</td>
    <td><span class="tag ${color(o?.net)}">${label}</span></td>
    <td class="num ${color(o?.net)}">${percent(o?.net, 3)}</td><td class="num ${color(o?.netUsdt)}">${signed(o?.netUsdt, 4)}</td>
  </tr>${active ? html`<tr><td colspan="9">${detail(r)}</td></tr>` : ""}`;
}

export function ledgerView(data, mode, selected) {
  if (mode === "timing") {
    const stage = (name) => data.stages.find((item) => item.name === name);
    const latency = (name) => {
      const t = stage(name);
      return metric(name, t ? `${fixed(t.median / 1000, 3)} 秒` : "—",
        t ? `中位数 · P95 ${fixed(t.p95 / 1000, 3)} 秒` : "暂无有效数据");
    };
    return html`<div class="stats">
      ${metric("完成首检", data.count, `含聚合成交校验 ${data.flow} 次`)}
      ${latency("告警至体检完成")}${latency("告警至首次盘口")}
      ${metric("聚合成交超时", data.flow ? `${fixed(100 * data.timeouts / data.flow)}%` : "—", `${data.timeouts} 次超时 · ${data.reused} 次复用`)}
    </div>
    <div class="controls"><strong>首检分段耗时</strong><span class="grow"></span>
      <span class="muted">${when(data.since)} 至 ${when(data.until)} · 北京时间</span></div>
    ${data.count ? html`<div class="table-wrap"><table><thead><tr><th>阶段</th><th class="num">样本</th><th class="num">中位数 ms</th><th class="num">P95 ms</th></tr></thead>
      <tbody>${data.stages.map((t) => html`<tr><td>${t.name}</td><td class="num">${t.count}</td>
        <td class="num">${t.median}</td><td class="num">${t.p95}</td></tr>`)}</tbody></table></div>` : emptyState("暂无首检记录", "请检查筛选范围和当前工作台的采样状态。")}
    <p class="muted">已完成的首检均计入，包括未准入或错过盘口的信号。各阶段并行，耗时不能相加。旧版没有分段记录的项目不计入该阶段。盘口耗时不含下单。</p>`;
  }
  const s = data.total;
  const control = mode !== "admitted";
  const pages = Math.max(1, Math.ceil(s.count / data.pageSize));
  return html`<div class="stats">
    ${metric(control ? "对照样本" : "首次准入", s.count, control ? "指定方向和时点" : "每次告警最多一笔")}
    ${metric("待结算", s.pending, `行情缺口 ${s.gaps} 笔`)}
    ${metric("已结算", s.settled, `盈利 ${s.wins} 笔`)}
    ${metric("胜率", rate(s), `平均净收益 ${mean(s)}`)}
    ${metric(control ? "对照均值" : "模拟净盈亏", control ? mean(s) : s.settled ? signed(s.netUsdt, 4) : "—", control ? "按名义金额计算收益率" : "USDT · 仅已结算", color(control ? s.netSum : s.netUsdt))}
  </div>
  <div class="controls"><strong>${control ? "未准入对照" : "准入记录"}</strong><span class="grow"></span>
    <span class="muted">${when(data.since)} 至 ${when(data.until)} · 北京时间</span>
  </div>
  ${!s.count ? emptyState(control ? "所选条件下没有可回放的对照" : "所选条件下暂无影子准入",
      "请检查时间范围、合约和版本。只读取当前工作台数据库，可切换到对照查看未准入的样本。")
    : html`<div class="table-wrap"><table class="shadow-entries"><thead><tr><th>合约</th><th>告警时间</th><th>节点</th><th>版本与方向</th>
      <th class="num">模拟入场</th><th class="num">净盈亏比</th><th>结果</th><th class="num">净收益</th><th class="num">盈亏 USDT</th></tr></thead>
      <tbody>${data.records.map((r) => entry(r, selected))}</tbody></table></div>`}
  ${pages > 1 || data.page ? html`<div class="controls"><button class="btn small" data-page-step="-1" ${data.page ? "" : "disabled"}>上一页</button>
    ${data.page + 1} / ${pages}<button class="btn small" data-page-step="1" ${data.page + 1 >= pages ? "disabled" : ""}>下一页</button></div>` : ""}
  ${s.count ? html`<div class="card"><h3 class="card-title">按版本与方向分析 <span class="muted">全部筛选结果</span></h3>
    ${Object.entries(data.groups).map(([key, g]) => html`<p class="controls"><strong>${key}</strong><span class="grow"></span>
      <span>已结算 ${g.settled} / ${g.count} · 胜率 ${rate(g)} · 平均净收益 ${mean(g)}</span></p>`)}
    </div>` : ""}
  <div class="muted">${control ? "仅统计有模拟计划、未准入的方向。不同节点共享行情，不能累加为独立交易。" : "仅计每条告警最早的准入节点。后续体检变化不会覆盖这笔记录。"}
  公开盘口模拟，成交价代理触发，含预估手续费和滑点，未计资金费。到期后统一回放，待结算不代表有实际持仓。</div>`;
}

let page = 0, selected = null, data = null;
let filters = { mode: "admitted", days: "1", version: "", symbol: "", slot: "0" };

function paint(root, ctx) {
  if (data) ctx.setHtmlIfChanged(root.querySelector(".shadow-body"), ledgerView(data, filters.mode, selected));
}

async function refresh(root, ctx) {
  const ticket = latest("shadow-ledger");
  const { mode, ...args } = filters;
  const params = new URLSearchParams({ ...args, control: mode === "admitted" ? "" : mode, page });
  const body = root.querySelector(".shadow-body");
  if (!data) ctx.setHtmlIfChanged(body, html`<span class="muted">正在读取影子记录…</span>`);
  try {
    const result = await ctx.getJson(`/api/desk/shadow?${params}`);
    if (!ticket.current()) return;
    if (mode !== "timing" && page > 0 && page * result.pageSize >= result.total.count) {
      page = Math.max(0, Math.ceil(result.total.count / result.pageSize) - 1);
      return refresh(root, ctx);
    }
    data = result;
    paint(root, ctx);
  } catch (e) {
    if (!ticket.current()) return;
    data = null;
    ctx.setHtmlIfChanged(body, html`<div class="notice error">${e.message}</div>`);
  }
}

export default {
  id: "shadow", refresh,
  mount(root, ctx) {
    ctx.setHtmlIfChanged(root, html`
      ${sectionHead({ eyebrow: "SHADOW TRADING", title: "影子交易", description: "按告警时间回看冻结计划与模拟结果。这里不会提交订单。" })}
      <form class="controls" role="search">
        <select name="mode" aria-label="记录类型"><option value="admitted">准入交易</option><option value="chase">顺势对照</option><option value="fade">反手对照</option><option value="timing">首检耗时</option></select>
        <select name="slot" aria-label="对照节点" hidden>${[0, 30, 60, 180, 300, 900].map((s) => html`<option value="${s}">${slotLabel(s)}</option>`)}</select>
        <select name="days" aria-label="时间范围"><option value="1">近 24 小时</option><option value="7">近 7 天</option><option value="30">近 30 天</option></select>
        <select name="version" aria-label="策略版本"><option value="">全部版本</option><option value="1.2">V1.2</option><option value="1.1">V1.1</option><option value="1.0">旧版</option></select>
        <input type="search" name="symbol" aria-label="合约" placeholder="合约，如 AKEUSDT" maxlength="40">
        <button class="btn small" type="submit">查询</button>
      </form><div class="shadow-body" aria-live="polite"></div>`);
    const form = root.querySelector("form");
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      filters = Object.fromEntries(new FormData(form));
      filters.symbol = filters.symbol.trim();
      form.elements.slot.hidden = !["chase", "fade"].includes(filters.mode);
      page = 0;
      data = selected = null;
      refresh(root, ctx);
    });
    delegate(root, "change", "select", () => form.requestSubmit());
    delegate(root, "click", "[data-detail]", (_, button) => {
      selected = button.dataset.detail === selected ? null : button.dataset.detail;
      paint(root, ctx);
    });
    delegate(root, "click", "[data-page-step]", (_, button) => {
      page += Number(button.dataset.pageStep);
      data = selected = null;
      refresh(root, ctx);
    });
  },
};
