# Observer pattern — labeled fixture corpus

Detector signature for a **true Observer** (all three must be present):
1. A FIELD that is a collection of trait-objects or callbacks (Rust `Vec<Box<dyn Observer>>`,
   `Vec<Box<dyn Fn(..)>>`, `HashMap<_, Vec<Box<dyn Fn..>>>`; TS an array/`Map` of an interface or callbacks).
2. A REGISTER method (`subscribe` / `register` / `add_observer` / `add_listener` / `on` / `observe` / `connect`).
3. A NOTIFY method (`notify` / `emit` / `publish` / `fire` / `broadcast` / `dispatch`) that iterates the collection.

`labels.json` maps every file (repo-relative) to its primary type and `observer` boolean.

## True positives (8)
- `rust/observer_event_bus.rs` — `EventBus`: `Vec<Box<dyn Observer>>` + `subscribe` + `notify`.
- `rust/observer_signal.rs` — `Signal`: `Vec<Box<dyn Fn(&T)>>` + `connect` + `emit`.
- `rust/observer_subject.rs` — `Subject`: `Vec<Rc<RefCell<dyn Listener>>>` + `add_observer` + `broadcast`.
- `rust/observer_typed_emitter.rs` — `TypedEmitter`: `HashMap<String, Vec<Box<dyn Fn>>>` + `on` + `dispatch`.
- `ts/observer_event_emitter.ts` — `EventEmitter`: `Listener[]` + `on` + `emit`.
- `ts/observer_store.ts` — `Store`: `Subscriber<S>[]` + `subscribe` + `publish`.
- `ts/observer_subject.ts` — `Subject`: `Observer[]` + `addObserver` + `notify`.
- `ts/observer_pubsub.ts` — `PubSub`: `Map<string, Handler[]>` + `subscribe` + `broadcast`.

## Near-miss negatives (6) — must NOT be flagged
- `rust/notobserver_single_callback.rs` — `ProgressReporter`: a SINGLE callback field (not a collection) with a `notify`; Strategy-ish callback, not Observer.
- `rust/notobserver_concrete_vec.rs` — `Invoice`: a `Vec` of CONCRETE line items iterated only to sum; ordinary collection, not observers.
- `rust/notobserver_register_no_notify.rs` — `FeatureGate`: has a `register` method but no observer collection and no notify.
- `rust/notobserver_notify_no_collection.rs` — `Mailer`: has a `notify` method but no observer collection and no register.
- `ts/notobserver_event_name_map.ts` — `EventCatalog`: event-name -> string label map; no listener collection, nothing notified.
- `ts/notobserver_pubsub_dto.ts` — `PubSubMessage`: pub/sub-named DTO with fields only; no register/notify methods.
