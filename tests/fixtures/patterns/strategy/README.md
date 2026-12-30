# Strategy pattern — labeled test fixture corpus

A detector should flag the **true positives** (a context type holding a SINGLE swappable
behavior object behind an abstraction — `Box<dyn Trait>` / `&dyn Trait` / `Rc<dyn>` / `Arc<dyn>`
/ generic `impl Trait`, or a TS field typed as an interface/abstract class — and delegating to
it) and must NOT flag the negatives. Ground truth is in `labels.json`.

## True positives (9)

- `rust/strategy_compressor.rs` — `Compressor` holds `Box<dyn CompressionStrategy>`, setter-injected, delegates.
- `rust/strategy_payment.rs` — `PaymentProcessor` holds `Box<dyn PaymentStrategy>`, constructor-injected, delegates.
- `rust/strategy_sorter.rs` — `Sorter<S: SortStrategy>` holds a single generic `impl Trait` field, delegates (static dispatch).
- `rust/strategy_cache_eviction.rs` — `Cache` holds `Arc<dyn EvictionPolicy>`, delegates eviction.
- `rust/strategy_text_formatter.rs` — `ReportWriter<'a>` holds `&'a dyn Formatter`, delegates per line.
- `ts/strategy_discount.ts` — `Cart` holds a single `DiscountStrategy` interface field, delegates.
- `ts/strategy_validator.ts` — `FormField` holds a single `ValidationStrategy` abstract-class field, delegates.
- `ts/strategy_serializer.ts` — `ExportService` holds a single `Serializer` interface field, delegates.
- `ts/strategy_pathfinder.ts` — `NavAgent` holds a single `PathStrategy` interface field, setter-injected, delegates.

## Near-miss negatives (7) — must NOT be flagged

- `rust/notstrategy_observer_list.rs` — `EventBus` holds `Vec<Box<dyn Listener>>` (a COLLECTION of trait objects): Observer-shaped, not Strategy.
- `rust/notstrategy_concrete_field.rs` — `ApiGateway` holds `Box<HttpClient>` (CONCRETE type, not `dyn`): plain composition, not Strategy.
- `rust/notstrategy_dto.rs` — `UserProfile` is a DTO with only concrete-typed fields: no behavior, no trait field.
- `rust/notstrategy_stored_undelegated.rs` — `PluginHolder` stores a single `Box<dyn Plugin>` but NEVER delegates to it: borderline, not Strategy.
- `rust/notstrategy_enum_dispatch.rs` — `Calculator` selects behavior via `match` over an enum, NO trait field: enum dispatch, not the strategy-object pattern.
- `ts/notstrategy_concrete_dep.ts` — `UserRepository` holds a CONCRETE `MysqlConnection` class (not an interface): composition, not Strategy.
- `ts/notstrategy_observer_array.ts` — `Notifier` holds `Subscriber[]` (an ARRAY of interface objects), broadcasts to all: Observer-shaped, not Strategy.
