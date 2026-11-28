/**
 * 图表悬浮提示的数值格式化：计数取整数（带千分位），耗时保留 1 位小数。
 * 坐标轴刻度统一取整数；抽成纯函数以便零依赖单测（node:test）。
 */
export function formatAxisTick(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "0";
  return Math.round(value).toString();
}

export function formatChartValue(
  value: number | null | undefined,
  seriesName: string
): string {
  if (value == null || Number.isNaN(value)) return "—";
  return seriesName.includes("耗时")
    ? `${value.toFixed(1)} ms`
    : Math.round(value).toLocaleString();
}
