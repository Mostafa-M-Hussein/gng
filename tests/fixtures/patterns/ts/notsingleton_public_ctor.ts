// NEGATIVE (singleton near-miss): has a `static` field and even a `static instance`
// default, but the constructor is PUBLIC, so any number of instances can exist.
// It is just a config holder with a convenience default.

export class HttpConfig {
  static readonly DEFAULT_TIMEOUT = 30_000;
  static readonly defaultInstance = new HttpConfig("https://api.example.com");

  // PUBLIC constructor — callers can `new HttpConfig(...)` freely.
  constructor(
    public baseUrl: string,
    public timeoutMs: number = HttpConfig.DEFAULT_TIMEOUT,
  ) {}

  withTimeout(ms: number): HttpConfig {
    return new HttpConfig(this.baseUrl, ms);
  }
}
