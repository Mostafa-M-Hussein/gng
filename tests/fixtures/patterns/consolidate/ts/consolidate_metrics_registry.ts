export class MetricsRegistry {
  counters: Record<string, number> = {};
  total: number = 0;
  constructor() {}
}
export function p() { return new MetricsRegistry(); }
export function q() { return new MetricsRegistry(); }
export function r() { return new MetricsRegistry(); }
