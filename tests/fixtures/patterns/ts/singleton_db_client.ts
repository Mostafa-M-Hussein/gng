// Singleton: a database client exposed only through a module-level shared instance,
// with a frozen accessor function and a private constructor guard.

class DatabaseClient {
  private static created = false;
  private pool: number[] = [];

  constructor() {
    if (DatabaseClient.created) {
      throw new Error("DatabaseClient is a singleton; use getDatabase()");
    }
    DatabaseClient.created = true;
  }

  query(sql: string): number {
    return sql.length;
  }
}

let _db: DatabaseClient | undefined;

/** Static accessor returning the single DatabaseClient instance. */
export function getDatabase(): DatabaseClient {
  if (!_db) {
    _db = new DatabaseClient();
  }
  return _db;
}
