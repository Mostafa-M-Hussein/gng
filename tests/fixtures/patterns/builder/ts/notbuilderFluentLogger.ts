// NEGATIVE: fluent class whose setters return `this`, but there is NO terminal
// build()/finish()/done() and no distinct product. It configures and logs in
// place. Fluent interface, not a Builder.

export class FluentLogger {
  private level = "info";
  private prefix = "";
  private timestamps = false;

  setLevel(level: string): this {
    this.level = level;
    return this;
  }

  setPrefix(prefix: string): this {
    this.prefix = prefix;
    return this;
  }

  withTimestamps(on: boolean): this {
    this.timestamps = on;
    return this;
  }

  // Acts on itself; nothing is built and returned.
  log(message: string): void {
    const ts = this.timestamps ? new Date().toISOString() + " " : "";
    // eslint-disable-next-line no-console
    console.log(`${ts}[${this.level}] ${this.prefix}${message}`);
  }
}
