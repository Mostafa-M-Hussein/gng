// Singleton: lazily-initialized static instance behind a getter accessor.

export class Logger {
  private static _instance?: Logger;

  private buffer: string[] = [];

  private constructor(private readonly level: number) {}

  /** Static accessor — creates the instance on first access, reuses thereafter. */
  static get shared(): Logger {
    if (!Logger._instance) {
      Logger._instance = new Logger(3);
    }
    return Logger._instance;
  }

  log(line: string): void {
    if (this.level >= 3) {
      this.buffer.push(line);
    }
  }

  flush(): string[] {
    const out = this.buffer.slice();
    this.buffer.length = 0;
    return out;
  }
}
