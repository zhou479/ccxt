import assert from "node:assert/strict";
import test from "node:test";
import { ledgerView } from "./pages/shadow.js";
import { toHtml } from "./util.js";

const base = {
  since: 0, until: 5000, page: 0, pageSize: 25, groups: {},
  total: { count: 1, wins: 0, settled: 0, gaps: 0, pending: 1, netUsdt: 0, netSum: 0 },
  records: [{ id: "a", symbol: "TESTUSDT", slot: 30, version: "1.1", side: "long", name: "chase",
    status: "pending", plan: { price: 100, note: "<script>untrusted</script>" }, at: 3000, started: 0 }],
};

test("首次准入即使还未回放也显示详情，不把待结算当亏损或零收益", () => {
  const text = toHtml(ledgerView(base, "admitted", "a/30/chase"));
  assert.match(text, /TESTUSDT/);
  assert.match(text, /V1.1 · 顺势做多/);
  assert.match(text, /\+30 秒/);
  assert.match(text, /等待回放/);
  assert.match(text, /模拟净盈亏<\/div>\s*<div[^>]*>—/);
  assert.doesNotMatch(text, /<script>|NaN|undefined/);
});

test("不同对照时点只展示均值，准入台账才展示合计", () => {
  const text = toHtml(ledgerView(base, "fade"));
  assert.match(text, /未准入对照/);
  assert.doesNotMatch(text, /模拟净盈亏/);
});

test("没有旧版阶段时钟时不显示零延迟", () => {
  const text = toHtml(ledgerView({ count: 0, stages: [], flow: 0, timeouts: 0, reused: 0 }, "timing"));
  assert.match(text, /暂无首检记录/);
  assert.doesNotMatch(text, /NaN|undefined|>0 秒/);
});
