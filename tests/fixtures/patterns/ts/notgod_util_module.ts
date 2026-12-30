// NEGATIVE (god-object near-miss): a stateless string-util bag. Many static
// methods, ZERO instance fields, no coupling. Not a god object.

export class StringUtils {
  static capitalize(s: string): string { return s.charAt(0).toUpperCase() + s.slice(1); }
  static lower(s: string): string { return s.toLowerCase(); }
  static upper(s: string): string { return s.toUpperCase(); }
  static trim(s: string): string { return s.trim(); }
  static reverse(s: string): string { return [...s].reverse().join(""); }
  static isEmpty(s: string): boolean { return s.length === 0; }
  static isBlank(s: string): boolean { return s.trim().length === 0; }
  static repeat(s: string, n: number): string { return s.repeat(n); }
  static padLeft(s: string, n: number): string { return s.padStart(n); }
  static padRight(s: string, n: number): string { return s.padEnd(n); }
  static truncate(s: string, n: number): string { return s.length > n ? s.slice(0, n) : s; }
  static contains(s: string, sub: string): boolean { return s.includes(sub); }
  static count(s: string, sub: string): number { return s.split(sub).length - 1; }
  static slugify(s: string): string { return s.toLowerCase().replace(/\s+/g, "-"); }
  static words(s: string): string[] { return s.split(/\s+/).filter(Boolean); }
}
