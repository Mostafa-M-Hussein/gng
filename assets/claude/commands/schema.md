---
description: Show a database table's schema (columns, types, relations)
---
Show the schema for table **$ARGUMENTS**.

Run `code_schema(table="$ARGUMENTS")` and present columns, types, and relations. If no table name
is given, run `code_schema()` for the full schema overview.

> These tools are not listed by default. Call read-only ones through `gng_run`, e.g. `return gng.code.schema({table: "x"})`.
