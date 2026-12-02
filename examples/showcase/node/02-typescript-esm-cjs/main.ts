import assert from 'node:assert/strict';
import { summarize, type Metric } from './math.mts';
import fmt from './format.cts';

enum Scale {
  Normal = 1,
  Double = 2,
}

class Report {
  constructor(
    public readonly name: string,
    private readonly factor: Scale
  ) {}

  render(metrics: readonly Metric[]): string {
    const { total, average } = summarize(metrics);
    return `${this.name}: ${fmt.formatBadge('total', total * this.factor)}, ${fmt.formatBadge('avg', average)}`;
  }
}

const sample: Metric[] = [
  { label: 'parse', value: 12.5 },
  { label: 'layout', value: 17.5 },
  { label: 'paint', value: 10.0 },
];

const report = new Report('Verve TS', Scale.Double);
const line = report.render(sample);

assert.equal(line, 'Verve TS: [TOTAL] 80.0, [AVG] 13.3');
console.log(`[02-typescript-esm-cjs] PASS -> ${line}`);
