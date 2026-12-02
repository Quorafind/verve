export interface Metric {
  label: string;
  value: number;
}

export function summarize(metrics: readonly Metric[]): { total: number; average: number } {
  const total = metrics.reduce((acc, item) => acc + item.value, 0);
  const average = metrics.length === 0 ? 0 : total / metrics.length;
  return { total, average };
}
