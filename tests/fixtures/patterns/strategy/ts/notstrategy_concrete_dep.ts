// NEGATIVE (composition, not strategy): the class holds a CONCRETE dependency (a concrete
// class, not an interface/abstract type). No swappable abstraction — plain has-a composition.

export class MysqlConnection {
  constructor(private readonly dsn: string) {}
  query(sql: string): unknown[] {
    return [this.dsn, sql];
  }
}

// NOT a strategy: `db` is typed as the concrete MysqlConnection class, not an interface.
export class UserRepository {
  private db: MysqlConnection;

  constructor(db: MysqlConnection) {
    this.db = db;
  }

  findById(id: number): unknown[] {
    return this.db.query(`SELECT * FROM users WHERE id = ${id}`);
  }
}
