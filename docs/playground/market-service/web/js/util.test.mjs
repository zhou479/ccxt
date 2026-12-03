import assert from "node:assert/strict";
import test from "node:test";
import { ago, amount, esc, fixed, html, num, percent, signed, toHtml, when } from "./util.js";

test("插进模板的值默认转义，嵌套模板和数组照常拼接", () => {
  const name = '<img src=x onerror="alert(1)">';
  assert.equal(esc(name), "&lt;img src=x onerror=&quot;alert(1)&quot;&gt;");
  assert.equal(toHtml(html`<b>${name}</b>`), "<b>&lt;img src=x onerror=&quot;alert(1)&quot;&gt;</b>");
  assert.equal(toHtml(html`<ul>${["a", "<b>"].map((item) => html`<li>${item}</li>`)}</ul>`), "<ul><li>a</li><li>&lt;b&gt;</li></ul>");
  assert.equal(toHtml(html`${null}${undefined}${false}${0}`), "0");
});

test("数字转不了就是未知，显示「—」而不是 0", () => {
  assert.equal(num("1.5"), 1.5);
  assert.equal(num(""), null);
  assert.equal(num("abc"), null);
  assert.equal(fixed(null), "—");
  assert.equal(fixed(1.50), "1.5");
  assert.equal(signed(0.001, 2), "0");
  assert.equal(signed(2.345, 2), "+2.35");
  assert.equal(percent(-1.2), "-1.2%");
  assert.equal(amount(250_000_000), "2.5 亿");
  assert.equal(amount(56_710_000), "5671 万");
});

test("时间按北京时间显示，多久以前写成大白话", () => {
  assert.equal(when(Date.UTC(2026, 11, 2, 7, 43, 33)), "12/2 15:43:33");
  assert.equal(ago(1_000, 31_000), "30 秒前");
  assert.equal(ago(0, 7_200_000), "2 小时前");
});
