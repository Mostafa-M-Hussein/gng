// True Builder: chained setters, terminal method named done() -> Url (distinct product).

export interface Url {
  href: string;
  protocol: string;
  host: string;
  path: string;
  query: Record<string, string>;
}

export class UrlBuilder {
  private protocol = "https";
  private host = "";
  private path = "/";
  private query: Record<string, string> = {};

  protocol(protocol: string): UrlBuilder {
    this.protocol = protocol;
    return this;
  }

  host(host: string): UrlBuilder {
    this.host = host;
    return this;
  }

  path(path: string): UrlBuilder {
    this.path = path;
    return this;
  }

  param(key: string, value: string): UrlBuilder {
    this.query[key] = value;
    return this;
  }

  // Terminal method producing the distinct `Url` product.
  done(): Url {
    const qs = Object.entries(this.query)
      .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`)
      .join("&");
    const href = `${this.protocol}://${this.host}${this.path}${qs ? "?" + qs : ""}`;
    return {
      href,
      protocol: this.protocol,
      host: this.host,
      path: this.path,
      query: { ...this.query },
    };
  }
}
