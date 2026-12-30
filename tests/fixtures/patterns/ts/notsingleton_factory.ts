// NEGATIVE (singleton near-miss): a factory. getInstance-LOOKALIKE method `create`
// returns a NEW object each call. Public constructor, no shared static storage.

export class Connection {
  constructor(public readonly host: string, public readonly port: number) {}

  // Returns a fresh Connection every call — NOT a singleton accessor.
  static create(host: string, port: number): Connection {
    return new Connection(host, port);
  }

  describe(): string {
    return `${this.host}:${this.port}`;
  }
}
