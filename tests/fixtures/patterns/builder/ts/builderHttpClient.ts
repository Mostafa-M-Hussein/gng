// True Builder: chained setters returning the builder, terminal build() -> HttpClient.

export interface HttpClient {
  baseUrl: string;
  headers: Record<string, string>;
  retries: number;
  timeoutMs: number;
}

export class HttpClientBuilder {
  private baseUrl = "";
  private headers: Record<string, string> = {};
  private retries = 0;
  private timeoutMs = 30000;

  setBaseUrl(url: string): HttpClientBuilder {
    this.baseUrl = url;
    return this;
  }

  setHeader(key: string, value: string): HttpClientBuilder {
    this.headers[key] = value;
    return this;
  }

  setRetries(n: number): HttpClientBuilder {
    this.retries = n;
    return this;
  }

  setTimeout(ms: number): HttpClientBuilder {
    this.timeoutMs = ms;
    return this;
  }

  // Terminal method producing the distinct product type.
  build(): HttpClient {
    return {
      baseUrl: this.baseUrl,
      headers: { ...this.headers },
      retries: this.retries,
      timeoutMs: this.timeoutMs,
    };
  }
}
