// TRUE FACTORY: makeRepository returns the `Repository<T>` interface,
// dispatching to one of several concrete storage backends by driver name.

export interface Repository<T> {
  get(id: string): Promise<T | null>;
  save(id: string, value: T): Promise<void>;
}

class MemoryRepository<T> implements Repository<T> {
  private store = new Map<string, T>();
  async get(id: string): Promise<T | null> {
    return this.store.get(id) ?? null;
  }
  async save(id: string, value: T): Promise<void> {
    this.store.set(id, value);
  }
}

class RedisRepository<T> implements Repository<T> {
  constructor(private readonly url: string) {}
  async get(id: string): Promise<T | null> {
    void [this.url, id];
    return null;
  }
  async save(id: string, value: T): Promise<void> {
    void [id, value];
  }
}

class SqlRepository<T> implements Repository<T> {
  constructor(private readonly dsn: string) {}
  async get(id: string): Promise<T | null> {
    void [this.dsn, id];
    return null;
  }
  async save(id: string, value: T): Promise<void> {
    void [id, value];
  }
}

export type Driver = "memory" | "redis" | "sql";

// Factory function: concrete repo behind the `Repository<T>` interface.
export function makeRepository<T>(driver: Driver, conn = ""): Repository<T> {
  switch (driver) {
    case "redis":
      return new RedisRepository<T>(conn);
    case "sql":
      return new SqlRepository<T>(conn);
    default:
      return new MemoryRepository<T>();
  }
}
