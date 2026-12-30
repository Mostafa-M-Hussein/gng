# Factory / Factory-Method — labeled fixture corpus

Labeled fixtures for detecting the Factory / Factory-Method design pattern in Rust and TypeScript.
Each file has one primary type/function. Ground-truth labels are in `labels.json`
(repo-relative path → `{ type, factory }`). Files are inert test data and need not compile.

## Detection signature (true positive)
A type whose NAME contains `Factory`, OR a method/function named `create*`/`make*`/`from*`/`new_*`
whose RETURN TYPE is an abstraction — Rust `Box<dyn T>` / `impl T` / `Rc<dyn T>` / `Arc<dyn T>`,
TS an interface/abstract type — and which constructs one of several concrete implementations
(usually chosen by an argument).

## True factories (9)
- `rust/factory_shape.rs` — `ShapeFactory::create` → `Box<dyn Shape>`
- `rust/factory_logger.rs` — `LoggerRegistry::make_logger` → `Box<dyn Logger>`
- `rust/factory_parser_impl_trait.rs` — `create_parser` → `impl Parser`
- `rust/factory_arc_service.rs` — `ServiceFactory::from_config` → `Arc<dyn Service>`
- `rust/factory_rc_widget.rs` — `WidgetFactory::new_widget` → `Rc<dyn Widget>`
- `ts/factory_notifier.ts` — `NotifierFactory.create` → `Notifier` interface
- `ts/factory_transport.ts` — `createTransport` → `Transport` interface
- `ts/factory_payment.ts` — `PaymentProcessorFactory.from` → abstract `PaymentProcessor`
- `ts/factory_repository.ts` — `makeRepository` → `Repository<T>` interface

## Near-miss negatives (6) — must NOT be flagged
- `rust/notfactory_constructor.rs` — `create`/`make_unit_x` return `Self`/concrete `Vector3`; ordinary named constructor, no abstraction.
- `rust/notfactory_singleton_getter.rs` — returns `&dyn Clock` but only hands back a stored singleton; accessor, not construction.
- `rust/notfactory_new.rs` — plain `Connection::new()` returning the concrete struct; no polymorphic return.
- `rust/notfactory_factory_floor.rs` — type name `FactoryFloor` contains "Factory" by coincidence; data record with fields only (name-only false-positive trap).
- `ts/notfactory_create_concrete.ts` — `Session.create()` returns the concrete `Session` class, not an interface; static constructor.
- `ts/notfactory_mapper.ts` — `UserMapper.toUserDto` is a field-mapping transformer returning a concrete DTO; no abstraction or implementation choice.
