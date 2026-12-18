// 「策略」页签（参考 arb-bot 的策略页）：一张表列出最近的告警（同一个币 15 分钟内连续的合成一行），
// 每行除了告警数字和体检，还有「条件」（候选条件过没过）和「追 / 反」（后台预检能不能下单）。
// 候选条件有总开关：开着时表里显示有效时间内的全部候选，通过条件才可下单；关掉时显示全部告警，V1.1 顺势准入和硬否决仍有效。
// 左边表格只放价格对比和状态（告警价、现价、告警后涨跌；状态 ✓ 预检 / ✗ 预检）；右边常驻「开仓计划」栏（参考 arb-bot，跟着页面滚动时贴在顶栏下面），点一行在这里看详情，
// 再点同一行、点「✕」或按 Esc 取消选中。详情栏里：关键数字 → 候选条件 → 选方向（追 / 反）→ 预检和下单计划 → 下单 → 告警和体检分析 → 走势和盘口 → 持币集中度（点了才查）。
// 判断都在后端（src/desk.rs），这里只排版。条件和参数的表单只画一次，自动刷新不会冲掉正在输入的内容。

import { $, delegate, latest } from "../core.js";
import { ago, emptyState, fixed, html, percent, sectionHead } from "../util.js";
import { ALERT_HEAD, alertCells, alertFactsView, alertGroups, alertSummaryView, coinView, loadCoin } from "./alerts.js";
import { holdersView, loadHolders, rememberHoldersFold } from "./holders.js";

const MODE = { off: "未开启下单", demo: "模拟盘", live: "实盘" };
const PAGE = 20;
/** 预检结果超过这么久就不能直接下单，要重新预检。 */
const PLAN_FRESH_MS = 30_000;
const SIDE = { long: "做多", short: "做空" };

const state = {
  data: null, error: "", monitor: null, monitorError: "",
  direction: "all", passedOnly: false, plusOnly: false, shadowOnly: false, shadowSlot: null, shown: PAGE,
  selected: null, side: null,
  dirty: false, saving: false, formMessage: "",
  plan: null, planAt: 0, planError: "", busy: false, confirm: "", result: null,
};

const CONDITIONS = [
  ["freshMinutes", "告警", "分钟内", "多久之内的告警能下单（5–120）"],
  ["minPlus", "加分 ≥", "项", "体检加分至少几项（0–9）"],
  ["maxMinus", "减分 ≤", "项", "体检减分最多几项（0–9）"],
  ["maxFundingPercent", "资金费率 ≤", "%", "顺势看绝对值，限定反手方向时只看预计支付的费率"],
  ["minTurnoverWan", "24h 成交 ≥", "万", "24 小时成交额下限（万 USDT）"],
];
const ORDER = [
  ["notional", "金额上限", "USDT"],
  ["leverage", "杠杆", "倍"],
  ["stopLossPercent", "固定止损", "%"],
  ["takeProfitPercent", "固定止盈", "%"],
  ["holdMinutes", "最长持有", "分钟"],
  ["targetRr", "顺势毛目标", "R"],
  ["riskUsdt", "风险预算", "USDT"],
  ["minNetRr", "最低净盈亏比", "R"],
];

const skeleton = () => html`
  ${sectionHead({ eyebrow: "strategy · 策略", title: "策略", description: "最近的告警和体检都在这张表里，后台轮流预检能不能下单。点一行，从右边看条件、选方向、看下单计划再下单，下面还有体检分析、走势和盘口。条件是经验判断，没经过历史检验，只做手动下单。" })}
  <form class="card rule-bar" id="desk-form" novalidate>
    <div class="controls">
      <button type="button" class="btn small" id="desk-toggle" disabled>候选条件</button>
      <span id="desk-conditions" class="controls">
        ${CONDITIONS.map(([key, label, unit, help]) => html`<label title="${help}">${label} <input class="mini" data-field="${key}" inputmode="decimal" aria-label="${help}"> ${unit}</label>`)}
        <label><input type="checkbox" data-field="requireDecision"> 旧版只按体检方向</label>
        <label><input type="checkbox" data-field="requireOiUp"> 顺势增仓 ≥ 1%</label>
        <label><input type="checkbox" data-field="skipBtcDriven"> 排除跟大盘走的</label>
      </span>
    </div>
    <div class="controls">
      <strong>下单参数</strong>
      ${ORDER.map(([key, label, unit]) => html`<label>${label} <input class="mini" data-field="${key}" inputmode="decimal" aria-label="${label}（${unit}）"> ${unit}</label>`)}
      <label><input type="checkbox" data-field="dynamicTpSl"> 动态止盈止损</label>
      <label><input type="checkbox" data-field="depthFit"> 薄盘口缩量</label>
      <label><input type="checkbox" data-field="breakeven1r"> 影子对照 · 净 1R 移保本</label>
      <span class="muted">预算填 0 按金额上限测算，最低净盈亏比填 0 关闭该门槛。保本对照仅用于复盘。</span>
      <button type="submit" class="btn small primary" id="desk-save" hidden>保存</button>
      <button type="button" class="btn small ghost" id="desk-revert" hidden>撤销</button>
      <span id="desk-message" class="muted"></span>
    </div>
  </form>
  <div class="desk-layout" id="desk-layout">
    <div id="desk-list"></div>
    <aside id="desk-drawer" class="card desk-side" aria-label="开仓计划"></aside>
  </div>`;

/** 表单 ↔ 配置。成交额在页面上用「万」，存的是 USDT。条件开关不在表单里，点按钮马上保存。 */
function fillForm(config) {
  const values = { ...config.conditions, ...config.order, minTurnoverWan: config.conditions.minTurnover24h / 1e4 };
  for (const input of document.querySelectorAll("#desk-form [data-field]")) {
    const value = values[input.dataset.field];
    if (input.type === "checkbox") input.checked = Boolean(value); else input.value = value ?? "";
  }
}

function readForm() {
  const value = (key) => {
    const input = document.querySelector(`#desk-form [data-field="${key}"]`);
    return input.type === "checkbox" ? input.checked : input.value.trim() === "" ? NaN : Number(input.value);
  };
  return {
    conditions: {
      ...state.data.config.conditions,
      requireDecision: value("requireDecision"),
      freshMinutes: Math.trunc(value("freshMinutes")), minPlus: Math.trunc(value("minPlus")), maxMinus: Math.trunc(value("maxMinus")),
      requireOiUp: value("requireOiUp"), maxFundingPercent: value("maxFundingPercent"),
      minTurnover24h: value("minTurnoverWan") * 1e4, skipBtcDriven: value("skipBtcDriven"),
    },
    order: {
      ...state.data.config.order,
      dynamicTpSl: value("dynamicTpSl"), targetRr: value("targetRr"), minNetRr: value("minNetRr"),
      riskUsdt: value("riskUsdt"), depthFit: value("depthFit"), breakeven1r: value("breakeven1r"),
      notional: value("notional"), leverage: Math.trunc(value("leverage")), stopLossPercent: value("stopLossPercent"),
      takeProfitPercent: value("takeProfitPercent"), holdMinutes: Math.trunc(value("holdMinutes")),
    },
  };
}

/** 追 = 顺着异动方向，反 = 反着做。和后端 desk::side_for 一致。 */
const sideFor = (change, follow) => ((change > 0) === follow ? "long" : "short");
const conditionsOn = () => state.data?.config.conditions.enabled !== false;

function precheckTag(precheck, label) {
  if (!precheck) return html`<span class="tag missing">${label}</span>`;
  return precheck.ok ? html`<span class="tag up">✓ ${label}</span>` : html`<span class="tag down">✗ ${label}</span>`;
}

/** 告警组 + 对应的候选（只有有效时间内、每个币最新那一组告警才有候选）。按筛选条件过滤。 */
// 复盘时按告警编号逐条展开，避免同币后续告警遮住先前的影子结果。
function displayedGroups() {
  if (!state.shadowOnly) return alertGroups(state.monitor?.records);
  return (state.monitor?.records ?? []).map((record) => ({ id: String(record.id), symbol: record.event.symbol, records: [record] }));
}

function rows() {
  const candidates = new Map((state.data?.candidates ?? []).map((candidate) => [String(candidate.alertId), candidate]));
  return displayedGroups().map((group) => ({ group, candidate: candidates.get(String(group.records[0].id)) ?? null }))
    .filter(({ group, candidate }) => {
      const event = group.records[0].event;
      if (state.direction === "up" && event.change <= 0) return false;
      if (state.direction === "down" && event.change >= 0) return false;
      if (state.plusOnly) {
        const checkup = candidate ?? event.context?.checkup;
        if (!checkup || checkup.plus <= checkup.minus) return false;
      }
      if (state.shadowOnly) return Boolean(state.data?.shadow?.[group.records[0].id]) && (!state.passedOnly || candidate?.passed === true);
      return state.passedOnly ? candidate?.passed === true : !conditionsOn() || Boolean(candidate);
    });
}

/** 状态（参考 arb-bot）：✓ 预检 = 追或反任一方向能下单；✗ 预检 = 两个方向都不能；还没查完是「预检中」，过了有效时间是「已过期」。 */
function statusView(candidate, trading) {
  if (!candidate) return html`<span class="tag missing">已过期</span>`;
  if (!trading.enabled) return html`<span class="tag missing">仅测算</span>`;
  if (!candidate.passed) return html`<span class="tag down">✗ 条件</span>`;
  if (candidate.decision?.side && candidate.calc?.[candidate.decision.side]?.problem) return html`<span class="tag warn">待复核</span>`;
  const checks = candidate.requiredSide ? [candidate.prechecks[candidate.requiredSide]] : [candidate.prechecks.long, candidate.prechecks.short];
  if (checks.some((check) => check?.ok)) return html`<span class="tag up">✓ 预检</span>`;
  if (checks.every(Boolean)) return html`<span class="tag down">✗ 预检</span>`;
  return html`<span class="tag missing">预检中</span>`;
}

function rowView({ group, candidate }, trading) {
  const series = state.data?.shadow?.[group.records[0].id] ?? [];
  const admitted = series.find((s) => s.chase?.admitted || s.fade?.admitted);
  const verdict = candidate?.decision ?? series.findLast((s) => s.decision)?.decision;
  const invalid = verdict?.side && candidate?.calc?.[verdict.side]?.problem;
  return html`<tr class="alert-tr${state.selected === group.id ? " open" : ""}${candidate ? "" : " dim"}" data-action="select" data-id="${group.id}">
    ${alertCells(group, state.data?.prices)}
    <td>${candidate?.missed ? "复查缺样" : candidate?.stale ? "等新体检" : invalid ? html`<span class="tag warn" title="${invalid}">结构失效</span>` : verdict?.label ?? "—"}</td><td>${statusView(candidate, trading)} ${admitted ? html`<span class="tag sky">影子准入 · ${admitted.slot ? "+" + admitted.slot + "s" : "首检"}</span>` : ""}</td>
  </tr>`;
}

function listView() {
  if (state.error) return html`<div class="notice error">${state.error}</div>`;
  if (state.monitorError) return html`<div class="notice error">${state.monitorError}</div>`;
  const data = state.data;
  if (!data || !state.monitor) return html`<div class="card"><p class="muted">正在读取…</p></div>`;
  const trading = data.trading;
  const order = data.config.order;
  const fresh = data.config.conditions.freshMinutes;
  const list = rows();
  const meets = data.candidates.filter((candidate) => candidate.meets).length;
  const checked = data.candidates.flatMap((row) => [row.prechecks.long, row.prechecks.short]).filter(Boolean);
  const seg = (value, label) => html`<button type="button" class="${state.direction === value ? "on" : ""}" data-action="direction" data-value="${value}">${label}</button>`;
  return html`<div class="card">
    <div class="controls">
      <span class="seg">${seg("all", "全部")}${seg("up", "上涨")}${seg("down", "下跌")}</span>
      <label><input type="checkbox" data-action="passed-only" ${state.passedOnly ? "checked" : ""}> 只看符合条件</label>
      <label><input type="checkbox" data-action="plus-only" ${state.plusOnly ? "checked" : ""}> 只看加分多于减分</label>
      <a class="btn small ghost" href="#shadow">影子交易记录</a>
      <label><input type="checkbox" data-action="shadow-only" ${state.shadowOnly ? "checked" : ""}> 影子复盘（含过期）</label>
      <span class="grow"></span>
      <span class="muted">${conditionsOn()
        ? `最近 ${fresh} 分钟 · 符合条件 ${meets} / ${data.candidates.length} 个币`
        : `条件关着：显示全部告警，最近 ${fresh} 分钟内的 ${data.candidates.length} 个币可测算，硬否决仍有效`}</span>
    </div>
    <p class="muted">${trading.enabled
      ? html`后台预检（${fixed(order.notional, 2)} USDT · ${order.leverage}x · ${MODE[trading.mode]}）：按允许的方向检查，
        走一遍和下单前一样的检查。已查 ${checked.length} 个，✓ 能下单 ${checked.filter((item) => item.ok).length} · ✗ 不能 ${checked.filter((item) => !item.ok).length}；
        能下单的 90 秒重查，其余 3 分钟重查，下单前会再查一遍。`
      : html`<span class="down">还没开启下单，不做交易预检。</span>仍可查看体检和参考价测算。`}</p>
    ${list.length ? html`<div class="table-wrap alert-table"><table>
      <thead><tr>${ALERT_HEAD}<th>体检结论</th><th>状态</th></tr></thead>
      <tbody>${list.slice(0, state.shown).map((row) => rowView(row, trading))}</tbody>
    </table></div>
    ${list.length > state.shown ? html`<div class="controls"><button type="button" class="btn" data-action="more">再显示 ${Math.min(PAGE, list.length - state.shown)} 行</button></div>` : ""}`
      : emptyState(conditionsOn() ? "现在没有满足条件的告警" : "没有告警",
        conditionsOn() ? `最近 ${fresh} 分钟内没有满足全部候选条件的告警。可以放宽条件，或关掉条件开关看全部告警。`
          : "异动监控运行后，价格和成交额都达标的异动会出现在这里，每条附一份体检。异动监控在「异动」页签启停。")}
  </div>`;
}

function sizingView(c, book = false) {
  if (!c?.sizeBasis || c.problem) return "";
  const limited = c.spacePercent != null && c.desiredTargetPercent > c.spacePercent;
  return html`
    ${c.anchor != null ? html`<div class="kv"><span>${c.stage ?? "结构"} · 参考位 / 止损依据</span><strong>${fixed(c.anchor,8)} / ${c.stopBasis}</strong></div>` : ""}
    ${c.atrFloorPercent != null ? html`<div class="kv"><span>1.8 × ATR / 最小距离</span><strong>${fixed(c.atrFloorPercent,2)}% / 0.8%</strong></div>` : ""}
    ${c.spacePercent != null ? html`<div class="kv"><span>毛目标 / 剩余空间</span><strong>${fixed(c.desiredTargetPercent,2)}% / ${fixed(c.spacePercent,2)}%</strong></div>
      <p class="muted">按初始脉冲再延伸一段估算。${limited ? "目标已按剩余空间收窄。" : ""}</p>` : ""}
    ${c.riskCap != null ? html`<div class="kv"><span>风险预算允许的金额</span><strong>${fixed(c.riskCap,2)} USDT</strong></div>` : ""}
    ${c.riskUsagePercent != null ? html`<div class="kv"><span>预计使用风险预算</span><strong>${fixed(c.riskUsagePercent,1)}%</strong></div>` : ""}
    ${c.rrHeadroomPercent != null ? html`<div class="kv"><span>目标比最低要求${c.rrHeadroomPercent < 0 ? "少" : "多"}</span><strong class="${c.rrHeadroomPercent < 0 ? "down" : "up"}">${fixed(Math.abs(c.rrHeadroomPercent),3)} 个百分点</strong></div>` : ""}
    ${c.breakEvenWinRate != null ? html`<div class="kv"><span>盈亏平衡胜率（仅止盈或止损）</span><strong>${fixed(c.breakEvenWinRate,1)}%</strong></div>` : ""}
    <div class="kv"><span>仓位受限于</span><strong>${c.sizeBasis}</strong></div>
    <div class="kv"><span>预计净盈利 / 净亏损</span><strong>${fixed(c.rewardUsdt,3)} / ${fixed(c.riskUsdt,3)} USDT</strong></div>
    ${book ? html`<p class="muted">均价已含入场滑点。净盈亏另扣 ${fixed(c.remainingCostPercent,3)}% 双边手续费和退出预留。</p>`
      : html`<div class="kv"><span>估算数量 / 保证金</span><strong>${fixed(c.quantity,8)} / ${fixed(c.margin,3)} USDT</strong></div>`}
    ${c.activationPercent != null && c.activationPercent < c.takeProfitPercent ? html`<p class="muted">影子对照 · 收盘浮盈达 ${fixed(c.activationPercent,3)}% 后，下一根起按 ${fixed(c.breakevenPrice,8)} 模拟保本。跳空仍可能亏损。</p>` : ""}`;
}

function planView(plan) {
  return html`<div class="confirm-box">
    <div class="kv"><span>${plan.symbol} ${SIDE[plan.side]} · ${MODE[plan.mode]}</span><strong>${fixed(plan.amount, 6)} 个 ≈ ${fixed(plan.notional, 2)} USDT</strong></div>
    <div class="kv"><span>最优价 / 限价（最多差 ${fixed(plan.maxSlippagePercent, 2)}%）</span><strong>${fixed(plan.bestPrice, 8)} / ${fixed(plan.limitPrice, 8)}</strong></div>
    <div class="kv"><span>按盘口预估成交价</span><strong>${fixed(plan.expectedPrice, 8)}（滑点 ${percent(plan.expectedSlippagePercent, 3)}）</strong></div>
    <div class="kv"><span>保证金 / 账户可用</span><strong>${fixed(plan.margin, 2)} / ${plan.available === null ? "读不到" : fixed(plan.available, 2)} USDT · ${plan.leverage} 倍</strong></div>
    <div class="kv"><span>止损 / 止盈（按预估价算）</span><strong>${fixed(plan.stopLoss, 8)} / ${fixed(plan.takeProfit, 8)}</strong></div>
    <div class="kv"><span>预计往返成本 / 净盈亏比</span><strong>${fixed(plan.estimatedCostPercent, 3)}% / ${fixed(plan.netRiskReward, 2)}R</strong></div>
    ${plan.calculation ? sizingView(plan.calculation, true) : html`<div class="kv"><span>含成本预计亏损</span><strong>${fixed(plan.estimatedMaxLossUsdt, 3)} USDT</strong></div>`}
    <div class="kv"><span>最长持有</span><strong>${plan.maxHoldMinutes} 分钟</strong></div>
    ${(plan.warnings ?? []).map((warning) => html`<div class="notice warn">${warning}</div>`)}
  </div>`;
}

/** 选中的告警组和它的候选。 */
function selection() {
  const group = displayedGroups().find((item) => item.id === state.selected);
  if (!group) return null;
  const candidate = (state.data?.candidates ?? []).find((item) => String(item.alertId) === String(group.records[0].id)) ?? null;
  return { group, candidate };
}

function estimateView(candidate, side) {
  const c = candidate.calc?.[side];
  if (!c) return "";
  const min = state.data.config.order.minNetRr;
  const below = min > 0 && c.netRr < min;
  if (c.problem) return html`<h3 class="panel-title">V1.2 · ${SIDE[side]}测算</h3><div class="notice warn">${c.problem}</div>`;
  return html`<h3 class="panel-title">V1.2 · ${SIDE[side]} · ${c.source === "dynamic" ? "动态" : "固定"}测算</h3>
    <div class="confirm-box">
      <div class="kv"><span>${candidate.referenceTime ? "行情参考价" : "告警价（无新报价）"}</span><strong>${fixed(c.price,8)}</strong></div>
      <div class="kv"><span>止损 · ${fixed(c.stopLossPercent,2)}%</span><strong class="down">${fixed(c.stopLoss,8)}</strong></div>
      <div class="kv"><span>止盈 · ${fixed(c.takeProfitPercent,2)}%</span><strong class="up">${fixed(c.takeProfit,8)}</strong></div>
      <div class="kv"><span>参考名义金额</span><strong>${fixed(c.notional,2)} USDT</strong></div>
      ${sizingView(c)}
      <div class="kv"><span>净盈亏比</span><strong class="${below ? "down" : ""}">${fixed(c.netRr,2)}R</strong></div>
      <p class="muted">${c.note}。试算预留 ${fixed(c.costPercent,2)}% 往返成本，实际预检按盘口重算。</p>
      ${below ? html`<div class="notice warn">按此成本，毛止盈需达到 ${fixed(c.requiredTargetPercent,2)}% 才能满足 ${min}R。</div>` : ""}
    </div>`;
}

/** 实时体检和影子快照使用相同口径，旧样本没有此段。 */
function chaseView(metrics, baseLabel) {
  if (!metrics) return "";
  const f = metrics.flow;
  const ratio = (n) => n == null ? "—" : fixed(100 * n, 1) + "%";
  return html`<div class="confirm-box">
    <strong>V1.1 追单体检 · ${metrics.stage ?? "等待有效成交"}</strong>
    ${baseLabel ? html`<p class="muted">基础剧本 · ${baseLabel}</p>` : ""}
    ${metrics.recentMultiple == null ? "" : html`<p>触发时 ${fixed(metrics.triggerMultiple, 1)} 倍 · 近 30 秒 ${fixed(metrics.recentMultiple, 1)} 倍（复查用）</p>`}
    ${metrics.closedMinuteTrades != null ? html`<p>上一完整分钟 ${metrics.closedMinuteTrades} 笔${metrics.countMultiple == null ? "" : " · 近期中位数的 " + fixed(metrics.countMultiple, 1) + " 倍"}</p>` : ""}
    ${f ? html`<p>近 30 秒 · ${f.groups} 组聚合成交 · 活跃 ${f.activeSeconds} 秒 · 最大单组占 ${ratio(f.topShare)}</p>
      <p>平均 ${fixed(f.groupsPerSecond, 1)} 组/秒 · 末 10 秒 ${fixed(f.tailGroupsPerSecond, 1)} 组/秒</p>
      <p>CVD 净额 ${fixed(f.cvd?.at(-1), 0)} USDT · 斜率 ${fixed(f.slope, 1)} USDT/s</p>
      <p class="${metrics.divergence ? "down" : ""}">末 10 秒 · 价格 ${percent(f.tailPricePct)} · 净主动买额 ${fixed(f.tailDelta, 0)} USDT${metrics.divergence ? " · 背离" : ""}</p>
      ${metrics.progress == null ? "" : html`<p>当前幅度为初始脉冲的 ${fixed(metrics.progress, 2)} 倍 · 相对已观测峰值回吐 ${ratio(metrics.pullback)}</p>`}
      <p class="muted">末笔 ${ago(f.lastAt)} · 正值为主动买入占优，负值为主动卖出占优。</p>` : html`<p class="muted">${metrics.missing ?? "成交缺样"}</p>`}
  </div>`;
}

function orderView(candidate) {
  const trading = state.data.trading;
  const follow = sideFor(candidate.change, true);
  const fade = sideFor(candidate.change, false);
  const precheck = state.side ? candidate.prechecks[state.side] : null;
  const permitted = (side) => candidate.passed && (!candidate.requiredSide || candidate.requiredSide === side);
  const viewSide = state.side ?? candidate.decision?.side ?? follow;
  const fresh = state.plan && state.plan.alertId === candidate.alertId && state.plan.side === state.side && Date.now() - state.planAt < PLAN_FRESH_MS;
  const canOrder = trading.enabled && permitted(state.side) && fresh && !state.busy && !state.dirty;
  const blocked = !trading.enabled ? "还没开启下单：先在顶栏「模式」选择模拟盘或实盘。"
    : !permitted(state.side) ? "当前方向未通过策略条件，仅供测算。"
    : state.dirty ? "下单参数改了还没保存，先保存。" : "";
  return html`
    <h3 class="panel-title">${candidate.missed || candidate.stale ? "上次有效体检" : candidate.slot ? "最近复查" : "告警时"} · ${candidate.decision?.label ?? "暂无体检结论"}</h3>
    ${candidate.missed ? html`<div class="notice warn">${candidate.missed}，下方为历史判断。</div>` : ""}
    ${(candidate.decision?.reasons ?? []).map((reason) => html`<p class="muted">${reason}</p>`)}
    ${candidate.stale ? html`<div class="notice warn">上次通过已失效，等待新的成交样本。</div>` : ""}
    ${chaseView(candidate.facts?.chase, candidate.baseLabel)}
    ${estimateView(candidate,viewSide)}
    <h3 class="panel-title">候选条件 ${candidate.meets ? html`<span class="tag up">全部满足</span>` : html`<span class="tag down">有不满足的</span>`}
      ${conditionsOn() ? "" : html`<span class="muted">条件开关关着，只作参考</span>`}</h3>
    <ul class="check-list">${candidate.checks.map((check) => html`<li class="${check.pass ? "pass" : "fail"}"><span>${check.pass ? "✓" : "✗"}</span><span class="muted">${check.label}</span><span>${check.text}</span></li>`)}</ul>
    <h3 class="panel-title">方向 ${trading.enabled ? html`<span class="alert-score">${precheckTag(candidate.prechecks[follow], `追${SIDE[follow].slice(1)}`)}${precheckTag(candidate.prechecks[fade], `反${SIDE[fade].slice(1)}`)}</span>
      <span class="muted">后台预检</span>` : ""}</h3>
    <div class="controls">
      <span class="seg">
        <button type="button" class="${state.side === follow ? "on" : ""}" data-action="side" data-side="${follow}">追 · ${SIDE[follow]}</button>
        <button type="button" class="${state.side === fade ? "on" : ""}" data-action="side" data-side="${fade}">反 · ${SIDE[fade]}</button>
      </span>
      ${state.side && trading.enabled && permitted(state.side) ? html`<button type="button" class="btn small" data-action="preview" ${state.busy || state.dirty ? "disabled" : ""}>${state.busy && !state.plan ? "正在预检…" : "重新预检"}</button>` : ""}
    </div>
    ${!state.side || candidate.decision?.version === "1.1" ? html`<p class="muted">${candidate.decision?.version === "1.1" ? "仅 Pass 的顺势方向可预检。反手只作影子对照，关闭候选条件也不放行。" : "上方为参考测算。选方向可切换追单或反手，符合条件时再进行盘口预检。"}</p>` : ""}
    ${state.side && trading.enabled && !state.plan && !state.planError && precheck
      ? html`<p class="muted">后台预检（${ago(precheck.at)}）：${precheck.ok ? "能下单" : precheck.reason}</p>` : ""}
    ${state.planError ? html`<div class="notice error">预检不过：${state.planError}</div>` : ""}
    ${state.plan && state.plan.side === state.side ? html`
      <h3 class="panel-title">下单计划 <span class="muted">${fresh ? "刚刚预检" : "已经超过 30 秒，下单前要重新预检"}</span></h3>
      ${planView(state.plan)}
      ${state.plan.confirmRequired ? html`<p><label for="desk-confirm">实盘，请输入 ${candidate.symbol} 确认：</label> <input id="desk-confirm" autocomplete="off" value="${state.confirm}"></p>` : ""}
      <div class="controls">
        <button type="button" class="btn danger" data-action="order" ${canOrder ? "" : "disabled"}>${state.busy ? "正在下单…" : `确认${SIDE[state.side]}`}</button>
        <span class="muted">限价 IOC：吃不到就不成交；成交后马上挂止损止盈，挂不上会立刻平掉。</span>
      </div>` : ""}
    ${state.side && blocked ? html`<div class="notice warn">${blocked}</div>` : ""}
    ${state.result ? html`<div class="notice ${state.result.kind}">${state.result.text}</div>` : ""}`;
}

function shadowView(series) {
  if (!series?.length) return "";
  const latest = series.findLast((point) => point.status !== "waiting") ?? series[0];
  const admitted = series.find((p) => p.chase?.admitted || p.fade?.admitted);
  const selected = series.find((point) => state.shadowSlot === point.slot) ?? admitted ?? latest;
  const stage = { waiting: "待采样", missed: "错过采样", pending: "等待结算", done: "已复盘", gap: "行情缺口", invalid: "无法模拟" };
  const label = (slot) => slot === 0 ? "首检" : slot < 60 ? `+${slot}秒` : `+${slot / 60}分`;
  const path = (key) => {
    const leg = selected[key];
    if (!leg) return "";
    const out = leg.outcome;
    const exit = { stop: "止损", take: "止盈", time: "到期" };
    return html`<div class="kv"><strong>${key === "chase" ? "追" : "反"} · ${SIDE[leg.side]} ${leg.admitted ? "准入" : "对照"}</strong>
        ${out ? html`<strong class="${out.net > 0 ? "up" : "down"}">${exit[out.exit]} · 净 ${percent(out.net, 3)}</strong>` : ""}</div>
      ${leg.price && (!selected.planVersion || leg.notional > 0) ? html`<p class="muted">入 ${fixed(leg.price,8)} · 损 ${fixed(leg.stop,8)} · 盈 ${fixed(leg.take,8)} · 净 ${fixed(leg.rr,2)}R</p>` : ""}
      ${leg.notional > 0 ? html`<p class="muted">${leg.sizeBasis} · 金额 ${fixed(leg.notional,2)} USDT · 预计盈 / 亏 ${fixed(leg.reward,3)} / ${fixed(leg.risk,3)} USDT</p>` : ""}
      ${out?.netR != null ? html`<p>实际回放 · ${fixed(out.netR,2)}R · ${fixed(out.netUsdt,3)} USDT</p>` : ""}
      ${out?.breakeven ? html`<p class="muted">保本对照 · ${out.breakeven.armedAt == null ? "未激活" : out.breakeven.exit === "breakeven" ? "已触发" : "已激活未触发"} · 净 ${percent(out.breakeven.net,3)} · 相差 ${fixed(out.breakeven.delta,3)} 个百分点</p>` : ""}
      ${leg.reason ? html`<p class="muted">${leg.reason}</p>` : ""}
      ${out ? html`<p class="muted">最大浮盈 ${percent(out.mfe)} · 最大浮亏 ${percent(out.mae)}</p>` : ""}`;
  };
  return html`<h3 class="panel-title">持续跟踪 · 影子复盘</h3>
    <div class="controls">${series.map((point) => html`<button type="button" data-action="shadow-slot" data-slot="${point.slot}"
      class="btn small" aria-pressed="${point.slot === selected.slot}" ${point.status === "waiting" ? "disabled" : ""}>
      ${point.slot === selected.slot ? "● " : ""}${label(point.slot)}${point.chase?.admitted || point.fade?.admitted ? " ✓准入" : ""} · ${{chase:"追",fade:"反",skip:"看",veto:"拒"}[point.decision?.action] ?? (point.status === "waiting" ? "待" : "缺")}</button>`)}</div>
    <div class="confirm-box">
      <strong>${selected.planVersion ? "V" + selected.planVersion + " · " : ""}${label(selected.slot)} · ${stage[selected.status]} ${selected.at ? ago(selected.at) : ""}</strong>
      ${selected.reason ? html`<div class="notice warn">${selected.reason}</div>` : ""}
      ${selected.decision ? html`<p>${selected.decision.label} · OI ${percent(selected.oi)} · 主动买入 ${selected.buy == null ? "—" : fixed(100 * selected.buy,1)+"%"}</p>
        <p class="muted">${selected.decision.reasons?.[0]}</p>` : ""}
      ${chaseView(selected.chaseMetrics, selected.baseLabel)}
      ${path("chase")}${path("fade")}
      ${selected.latencyMs != null ? html`<p class="muted">实际采样在告警后 ${fixed(selected.latencyMs / 1000, 1)} 秒。</p>` : ""}
      <p class="muted">公开盘口模拟，含预估手续费和滑点，不含资金费。追与反独立对照，不下单。切换时点只影响复盘。</p>
    </div>`;
}

function drawerView() {
  if (!state.selected) {
    return html`<div class="side-empty"><h2 class="card-title">开仓计划</h2>
      <p class="muted">在左边选一个币，这里会给出关键数字、候选条件、追 / 反两个方向的预检和下单计划，以及体检分析、走势和盘口。</p></div>`;
  }
  const picked = selection();
  if (!picked) return html`<div class="drawer-head"><span class="muted">这串告警已经不在列表里了。</span><span class="grow"></span>
    <button type="button" class="drawer-close" data-action="close" aria-label="取消选中">✕</button></div>`;
  const { group, candidate } = picked;
  const event = group.records[0].event;
  return html`<div class="drawer-head">
      <h2 class="card-title">${event.symbol}</h2>
      <span class="${event.change > 0 ? "up" : "down"}">${percent(event.change)}</span>
      <span class="muted">${event.seconds}s·${event.level}级 · ${ago(event.time)}</span>
      <span class="grow"></span>
      <button type="button" class="drawer-close" data-action="close" aria-label="取消选中">✕</button>
    </div>
    ${alertFactsView(group)}
    ${shadowView(state.data?.shadow?.[group.records[0].id])}
    ${candidate ? orderView(candidate)
      : html`<div class="notice">该告警已过期或被同币新告警替代，仅供复盘。</div>`}
    <h3 class="panel-title">告警时的原始体检</h3>
    ${alertSummaryView(group)}
    <h3 class="panel-title">走势和盘口</h3>
    ${coinView(event.symbol)}
    <h3 class="panel-title">持币集中度</h3>
    ${holdersView(event.symbol)}`;
}

function paint(ctx) {
  ctx.setHtmlIfChanged($("desk-list"), listView());
  const drawer = $("desk-drawer");
  drawer.classList.toggle("empty", !state.selected);
  // 正在输入实盘确认词时不重画面板，免得输入框被换掉、光标丢失。
  if (document.activeElement?.id !== "desk-confirm") ctx.setHtmlIfChanged(drawer, drawerView());
  const on = conditionsOn();
  const toggle = $("desk-toggle");
  toggle.textContent = `候选条件：${on ? "开" : "关"}`;
  toggle.className = `btn small ${on ? "primary" : "ghost"}`;
  toggle.disabled = !state.data || state.saving;
  $("desk-conditions").classList.toggle("off", !on);
  for (const input of document.querySelectorAll("#desk-conditions [data-field]")) input.disabled = !on;
  $("desk-save").hidden = !state.dirty;
  $("desk-revert").hidden = !state.dirty;
  $("desk-save").disabled = state.saving;
  $("desk-message").textContent = state.formMessage;
}

async function load(ctx) {
  const ticket = latest("desk");
  const [desk, monitor] = await Promise.allSettled([ctx.getJson("/api/desk"), ctx.getJson("/api/markets/background-monitor")]);
  if (!ticket.current()) return;
  if (desk.status === "fulfilled") {
    if (state.plan && (state.plan.accountRevision !== desk.value.trading.accountRevision ||
        JSON.stringify(state.data?.config) !== JSON.stringify(desk.value.config) ||
        !desk.value.candidates.some((row) => row.alertId === state.plan.alertId && row.passed && row.checkedAt === state.plan.checkedAt && (!row.requiredSide || row.requiredSide === state.side)))) resetPlan();
    state.data = desk.value;
    state.error = "";
    if (!state.dirty) fillForm(desk.value.config);
  } else {
    state.error = desk.reason instanceof Error ? desk.reason.message : "读取失败";
  }
  if (monitor.status === "fulfilled") {
    state.monitor = monitor.value;
    state.monitorError = "";
  } else {
    state.monitorError = monitor.reason instanceof Error ? monitor.reason.message : "告警读取失败";
  }
  paint(ctx);
  const picked = selection();
  if (picked) void loadCoin(ctx, () => paint(ctx), picked.group.records[0].event.symbol);
}

function resetPlan() {
  state.plan = null;
  state.planError = "";
  state.confirm = "";
}

async function saveConfig(ctx, config, message) {
  state.saving = true;
  paint(ctx);
  const result = await ctx.api("/api/desk/config", "PUT", config);
  state.saving = false;
  if (result.ok) {
    state.data = result.body;
    state.formMessage = message;
    resetPlan();
    return true;
  }
  state.formMessage = result.error;
  paint(ctx);
  return false;
}

async function preview(ctx) {
  const picked = selection();
  if (!state.side || !picked?.candidate) return;
  if (!state.data?.trading.enabled || !picked.candidate.passed || (picked.candidate.requiredSide && picked.candidate.requiredSide !== state.side)) {
    resetPlan();
    paint(ctx);
    return;
  }
  state.busy = true;
  resetPlan();
  state.result = null;
  paint(ctx);
  const request = { alertId: picked.candidate.alertId, symbol: picked.candidate.symbol, side: state.side, accountRevision: state.data.trading.accountRevision };
  const result = await ctx.api("/api/desk/preview", "POST", request);
  state.busy = false;
  if (result.ok && selection()?.candidate?.alertId === request.alertId && request.side === state.side) {
    state.plan = { ...result.body.plan, alertId: request.alertId, accountRevision: request.accountRevision };
    state.planAt = Date.now();
  } else if (!result.ok) {
    state.planError = result.error;
  }
  await load(ctx);
}

async function order(ctx) {
  const plan = state.plan;
  if (!plan || state.busy || state.dirty || plan.alertId !== selection()?.candidate?.alertId || Date.now() - state.planAt >= PLAN_FRESH_MS) return;
  const confirm = state.confirm.trim().toUpperCase();
  if (plan.confirmRequired && confirm !== plan.symbol) {
    state.result = { kind: "warn", text: `实盘下单请先输入 ${plan.symbol} 确认。` };
    return paint(ctx);
  }
  state.busy = true;
  paint(ctx);
  const result = await ctx.api("/api/desk/order", "POST", {
    alertId: plan.alertId, checkedAt: plan.checkedAt, symbol: plan.symbol, side: state.side, accountRevision: plan.accountRevision,
    confirm: plan.confirmRequired ? confirm : undefined,
  }, { timeout: 120_000 });
  state.busy = false;
  resetPlan();
  if (result.ok) {
    const trade = result.body.trade;
    state.result = trade.status === "unfilled"
      ? { kind: "warn", text: trade.exitReason ?? "限价内没有成交，没有开仓。" }
      : { kind: "ok", text: "已下单并挂好止损止盈，到「持仓」页查看。" };
  } else {
    state.result = { kind: "error", text: `下单没有完成：${result.error}。先到「持仓」页和币安核对。` };
  }
  await load(ctx);
}

function close(ctx) {
  state.shadowSlot = null;
  state.selected = null;
  state.side = null;
  state.result = null;
  resetPlan();
  paint(ctx);
}

export default {
  id: "strategy",
  refreshMs: 5_000,
  mount(root, ctx) {
    ctx.setHtmlIfChanged(root, skeleton());
    const form = $("desk-form");
    form.addEventListener("input", () => { state.dirty = true; state.formMessage = ""; paint(ctx); });
    form.addEventListener("submit", async (event) => {
      event.preventDefault();
      if (await saveConfig(ctx, readForm(), "已保存，后台预检按新参数重查。")) {
        state.dirty = false;
        fillForm(state.data.config);
        paint(ctx);
      }
    });
    $("desk-revert").addEventListener("click", () => {
      state.dirty = false;
      state.formMessage = "已撤销修改。";
      if (state.data) fillForm(state.data.config);
      paint(ctx);
    });
    // 条件开关：沿用已保存的条件和参数，只翻开关，不动正在编辑的草稿。
    $("desk-toggle").addEventListener("click", async () => {
      const saved = state.data?.config;
      if (!saved) return;
      const on = !saved.conditions.enabled;
      if (await saveConfig(ctx, { ...saved, conditions: { ...saved.conditions, enabled: on } },
        on ? "条件已打开：只有满足全部条件的告警能下单。" : "已关闭附加筛选，可查看全部告警。硬否决仍然有效。")) {
        state.shown = PAGE;
        paint(ctx);
      }
    });
    delegate(root, "click", "[data-action]", (event, target) => {
      const action = target.dataset.action;
      if (action === "shadow-slot") { state.shadowSlot = Number(target.dataset.slot); return paint(ctx); }
      if (action === "select") {
        // 再点一次已经选中的行就收起。
        if (state.selected === target.dataset.id) return close(ctx);
        state.shadowSlot = null;
        state.selected = target.dataset.id;
        state.side = null;
        state.result = null;
        resetPlan();
        paint(ctx);
        $("desk-drawer").scrollTop = 0;
        const picked = selection();
        if (picked) void loadCoin(ctx, () => paint(ctx), picked.group.records[0].event.symbol);
      } else if (action === "close") close(ctx);
      else if (action === "holders") void loadHolders(ctx, () => paint(ctx), target.dataset.symbol);
      else if (action === "direction") { state.direction = target.dataset.value; state.shown = PAGE; paint(ctx); }
      else if (action === "more") { state.shown += PAGE; paint(ctx); }
      else if (action === "side") {
        state.side = target.dataset.side;
        state.result = null;
        void preview(ctx);
      } else if (action === "preview") void preview(ctx);
      else if (action === "order") void order(ctx);
    });
    delegate(root, "change", "[data-action]", (event, target) => {
      if (target.dataset.action === "shadow-only") { state.shadowOnly = target.checked; state.shown = PAGE; close(ctx); }
      if (target.dataset.action === "passed-only") { state.passedOnly = target.checked; state.shown = PAGE; paint(ctx); }
      if (target.dataset.action === "plus-only") { state.plusOnly = target.checked; state.shown = PAGE; paint(ctx); }
    });
    delegate(root, "input", "#desk-confirm", (event, target) => { state.confirm = target.value; });
    root.addEventListener("toggle", rememberHoldersFold, true);
    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape" && state.selected && !$("page-strategy").hidden) close(ctx);
    });
    paint(ctx);
  },
  async refresh(root, ctx) {
    await load(ctx);
  },
};
