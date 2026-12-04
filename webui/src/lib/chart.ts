/**
 * Dashboard 查询趋势图的纯数据转换。
 *
 * 抽出来是为了让「快照 → 五条 series」的映射可以被零依赖单测覆盖；
 * 组件只负责把结果交给 ApexCharts。
 */
export interface ChartSnapshot {
  timestamp: number;
  total_queries: number;
  cache_hits: number;
  interval_queries: number;
  avg_query_time_ms: number;
  cache_miss_avg_query_time_ms: number;
}

export interface ChartStats {
  total_queries: number;
  cache_hits: number;
  avg_query_time_ms: number;
  cache_miss_avg_query_time_ms: number;
  history?: ChartSnapshot[];
}

export interface ChartPoint {
  x: number;
  y: number;
}

export interface ChartSeries {
  name: string;
  data: ChartPoint[];
}

function fallbackSnapshot(stats?: ChartStats | null): ChartSnapshot {
  return {
    timestamp: 0,
    total_queries: stats?.total_queries ?? 0,
    cache_hits: stats?.cache_hits ?? 0,
    interval_queries: 0,
    avg_query_time_ms: stats?.avg_query_time_ms ?? 0,
    cache_miss_avg_query_time_ms:
      stats?.cache_miss_avg_query_time_ms ?? 0,
  };
}

/** 历史为空时保留一个兜底点，避免首帧曲线完全空白。 */
export function buildChartSeries(
  stats?: ChartStats | null
): ChartSeries[] {
  const history = stats?.history?.length
    ? stats.history
    : [fallbackSnapshot(stats)];

  return [
    {
      name: "总查询数",
      data: history.map((p) => ({
        x: p.timestamp * 1000,
        y: p.total_queries,
      })),
    },
    {
      name: "缓存命中",
      data: history.map((p) => ({
        x: p.timestamp * 1000,
        y: p.cache_hits,
      })),
    },
    {
      name: "区间查询量（独立刻度）",
      data: history.map((p) => ({
        x: p.timestamp * 1000,
        y: p.interval_queries,
      })),
    },
    {
      name: "平均耗时 (ms)",
      data: history.map((p) => ({
        x: p.timestamp * 1000,
        y: p.avg_query_time_ms,
      })),
    },
    {
      name: "上游耗时 (ms)",
      data: history.map((p) => ({
        x: p.timestamp * 1000,
        y: p.cache_miss_avg_query_time_ms,
      })),
    },
  ];
}
