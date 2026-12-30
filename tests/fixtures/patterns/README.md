# Design-Pattern Detector — Labeled Fixture Corpus

Hand-labeled test data for measuring a design-pattern detector on two patterns:

- **Singleton** — single-instance storage + private/absent public constructor + static accessor returning the one instance.
- **God-Object** (anti-pattern) — one type with too many methods AND too many fields AND high fan-in/fan-out (does everything).

These files are **inert test data**. They are deliberately NOT wired into `Cargo.toml`
or any `tsconfig.json` and do not need to compile. Do not add them to the build.

## Layout

```
tests/fixtures/patterns/
  rust/   # Rust fixtures (.rs)
  ts/     # TypeScript fixtures (.ts)
  labels.json   # ground truth, repo-relative path -> labels
  README.md
```

Each file contains exactly **one primary type** so labeling is unambiguous.
Filename prefixes encode the intended label:
`singleton_*` (positive), `godobject_*` (positive), `notsingleton_*` / `notgod_*` (negative).

## Labeling schema (`labels.json`)

```json
{
  "tests/fixtures/patterns/rust/singleton_oncelock.rs": {
    "type": "Config", "singleton": true, "god_object": false
  }
}
```

- `type` — exact primary type name, used as the anchor to match a detected instance.
- `singleton`, `god_object` — booleans. A file is a positive for **at most one** pattern;
  negatives are `false`/`false`.

## Counts

- **10 true Singletons** — Rust: `singleton_oncelock`, `singleton_lazy_static`,
  `singleton_static_mut`, `singleton_arc_mutex`, `singleton_thread_local`;
  TS: `singleton_getinstance`, `singleton_module_const`, `singleton_lazy_logger`,
  `singleton_registry`, `singleton_db_client`.
- **10 true God-Objects** — Rust: `godobject_app_manager`, `godobject_game_engine`,
  `godobject_system_controller`, `godobject_kitchen_sink`, `godobject_mega_service`;
  TS: `godobject_manager`, `godobject_app_state`, `godobject_super_controller`,
  `godobject_everything_service`, `godobject_god_store`.
- **13 negatives** (the precision guard — must NOT be flagged).

## Why each negative is a near-miss

Singleton near-misses:
- `rust/notsingleton_public_ctor.rs` (Settings) — has a `static` item but a PUBLIC constructor; just a config holder, many instances allowed.
- `rust/notsingleton_factory_new.rs` (RequestBuilder) — public `new()` returns a fresh instance each call; a builder, no shared static storage.
- `rust/notsingleton_static_const.rs` (Palette) — has `static` items but none is an instance of Self; plain constants + public ctor.
- `rust/notsingleton_instance_field.rs` (WidgetHandle) — has a field named `instance` but it is a per-object id; public ctor mints distinct handles.
- `ts/notsingleton_public_ctor.ts` (HttpConfig) — `static` default field but PUBLIC constructor; a config holder, not a single instance.
- `ts/notsingleton_factory.ts` (Connection) — static `create()` returns a NEW object each call; factory, not a getInstance accessor.
- `ts/notsingleton_instance_field.ts` (Particle) — `instance` field + static counter, but every `new` is a distinct object.

God-Object near-misses:
- `rust/notgod_util_module.rs` (MathUtils) — many methods but ZERO fields, no state/coupling; stateless pure-function bag.
- `rust/notgod_small_focused.rs` (Point) — small, cohesive, one responsibility, few fields/methods.
- `rust/notgod_dto.rs` (UserProfileDto) — many fields but ZERO methods; a DTO, not a behavior god.
- `ts/notgod_util_module.ts` (StringUtils) — many static methods, ZERO instance fields, no coupling; util bag.
- `ts/notgod_dto.ts` (OrderRecordDto) — many fields, ZERO methods; data holder only.
- `ts/notgod_small_focused.ts` (Counter) — small focused class, one responsibility, low coupling.
