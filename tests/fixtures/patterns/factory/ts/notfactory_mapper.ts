// NEGATIVE: a plain mapper/transformer. `toUserDto` returns a concrete `UserDto`
// shape and does field mapping only — no abstraction, no implementation choice,
// no construction of polymorphic objects. Not a factory.

interface UserRow {
  user_id: number;
  full_name: string;
  email_addr: string;
  created_ts: number;
}

export interface UserDto {
  id: string;
  name: string;
  email: string;
}

export class UserMapper {
  // Maps a DB row to a concrete DTO. Pure transformation, not a factory.
  toUserDto(row: UserRow): UserDto {
    return {
      id: String(row.user_id),
      name: row.full_name.trim(),
      email: row.email_addr.toLowerCase(),
    };
  }

  toUserDtos(rows: UserRow[]): UserDto[] {
    return rows.map((r) => this.toUserDto(r));
  }
}
