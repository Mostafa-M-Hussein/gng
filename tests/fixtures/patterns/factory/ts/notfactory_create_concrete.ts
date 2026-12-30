// NEGATIVE: a TS class whose `create()` returns a CONCRETE class instance
// (the same concrete `Session` type), not an interface/abstract type, and with
// no selection among implementations. An ordinary static constructor, not a factory.

export class Session {
  private constructor(
    public readonly id: string,
    public readonly createdAt: number,
  ) {}

  // Returns the concrete `Session` type — a named constructor, not a factory.
  static create(id: string): Session {
    return new Session(id, Date.now());
  }

  isExpired(now: number, ttlMs: number): boolean {
    return now - this.createdAt > ttlMs;
  }
}
