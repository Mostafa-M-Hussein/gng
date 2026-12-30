export class SettingsStore {
  values: Record<string, string> = {};
  dirty: boolean = false;
  constructor() {}
}
export function x() { return new SettingsStore(); }
export function y() { return new SettingsStore(); }
export function z() { return new SettingsStore(); }
