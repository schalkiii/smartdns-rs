import { test } from "node:test";
import assert from "node:assert/strict";
import { formatAxisTick, formatChartValue } from "./format.ts";

test("计数系列取整数并带千分位，避免原始浮点的一长串 0", () => {
  assert.equal(formatChartValue(46611, "总查询数"), "46,611");
  assert.equal(formatChartValue(1234.7, "缓存命中"), "1,235");
  assert.equal(formatChartValue(0, "总查询数"), "0");
});

test("耗时系列保留 1 位小数并带单位", () => {
  assert.equal(formatChartValue(0.07215714285714285, "平均耗时 (ms)"), "0.1 ms");
  assert.equal(formatChartValue(1286.39085, "上游耗时 (ms)"), "1286.4 ms");
  assert.equal(formatChartValue(2.06, "耗时"), "2.1 ms");
  // 2.05 的二进制浮点表示略小于 2.05，toFixed 向下取 2.0（记录真实行为）
  assert.equal(formatChartValue(2.05, "耗时"), "2.0 ms");
});

test("坐标轴刻度全部取整数，不保留浮点尾零", () => {
  assert.equal(formatAxisTick(25000.000000000004), "25000");
  assert.equal(formatAxisTick(1000.04), "1000");
  assert.equal(formatAxisTick(0.6), "1");
  assert.equal(formatAxisTick(0), "0");
  assert.equal(formatAxisTick(null), "0");
  assert.equal(formatAxisTick(Number.NaN), "0");
});

test("空值与 NaN 显示为占位符，不抛异常", () => {
  assert.equal(formatChartValue(null, "总查询数"), "—");
  assert.equal(formatChartValue(undefined, "平均耗时 (ms)"), "—");
  assert.equal(formatChartValue(Number.NaN, "耗时"), "—");
});
