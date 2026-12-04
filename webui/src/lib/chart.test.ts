import { test } from "node:test";
import assert from "node:assert/strict";
import {
  buildChartSeries,
  type ChartSnapshot,
  type ChartStats,
} from "./chart.ts";

function snapshot(
  overrides: Partial<ChartSnapshot> = {}
): ChartSnapshot {
  return {
    timestamp: 1_796_000_000,
    total_queries: 100,
    cache_hits: 80,
    interval_queries: 20,
    avg_query_time_ms: 1.5,
    cache_miss_avg_query_time_ms: 12.5,
    ...overrides,
  };
}

function stats(overrides: Partial<ChartStats> = {}): ChartStats {
  return {
    total_queries: 100,
    cache_hits: 80,
    avg_query_time_ms: 1.5,
    cache_miss_avg_query_time_ms: 12.5,
    history: [snapshot()],
    ...overrides,
  };
}

test("五条 series 按固定顺序映射历史快照", () => {
  const series = buildChartSeries(
    stats({
      history: [
        snapshot(),
        snapshot({
          timestamp: 1_796_000_010,
          total_queries: 130,
          cache_hits: 100,
          interval_queries: 30,
          avg_query_time_ms: 2.25,
          cache_miss_avg_query_time_ms: 15.75,
        }),
      ],
    })
  );

  assert.deepEqual(
    series.map((s) => s.name),
    [
      "总查询数",
      "缓存命中",
      "区间查询量（独立刻度）",
      "平均耗时 (ms)",
      "上游耗时 (ms)",
    ]
  );
  assert.deepEqual(series[0].data[0], { x: 1_796_000_000_000, y: 100 });
  assert.deepEqual(series[1].data[1], { x: 1_796_000_010_000, y: 100 });
  assert.deepEqual(series[2].data[1], { x: 1_796_000_010_000, y: 30 });
  assert.deepEqual(series[3].data[1], { x: 1_796_000_010_000, y: 2.25 });
  assert.deepEqual(series[4].data[1], {
    x: 1_796_000_010_000,
    y: 15.75,
  });
});

test("历史为空时用累计值做单点兜底，区间量为 0", () => {
  const series = buildChartSeries(stats({ history: [] }));

  for (const s of series) {
    assert.equal(s.data.length, 1);
    assert.equal(s.data[0].x, 0);
  }
  assert.equal(series[0].data[0].y, 100);
  assert.equal(series[1].data[0].y, 80);
  assert.equal(series[2].data[0].y, 0);
  assert.equal(series[3].data[0].y, 1.5);
  assert.equal(series[4].data[0].y, 12.5);
});

test("stats 为空时五条 series 都是 0 点，不抛异常", () => {
  const series = buildChartSeries(undefined);

  assert.equal(series.length, 5);
  for (const s of series) {
    assert.deepEqual(s.data, [{ x: 0, y: 0 }]);
  }
});

test("转换不修改输入的历史数组", () => {
  const history = [snapshot()];
  const before = structuredClone(history);

  buildChartSeries(stats({ history }));

  assert.deepEqual(history, before);
});
