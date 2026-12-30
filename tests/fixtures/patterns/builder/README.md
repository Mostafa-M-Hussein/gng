# Builder pattern — labeled test fixture corpus

A Builder constructs a **different** product object step-by-step: a struct/class
(often `*Builder`) with several chained setters returning `Self`/`&mut Self`/`this`/the
builder type, PLUS a terminal method (`build`/`finish`/`done`) that returns a distinct
product type.

`labels.json` maps every fixture (repo-relative path) to its primary type name and
`builder: true|false`.

## True builders (8)

- `rust/builder_http_request.rs` — `HttpRequestBuilder` → `HttpRequest` (`build`, `self` chaining)
- `rust/builder_pizza.rs` — `PizzaBuilder` → `Pizza` (`build`)
- `rust/builder_server_config.rs` — `ServerConfigBuilder` → `ServerConfig` (`build`, `&mut Self` chaining)
- `rust/builder_sql_query.rs` — `SqlQueryBuilder` → `SqlQuery` (terminal `finish`)
- `ts/builderHttpClient.ts` — `HttpClientBuilder` → `HttpClient` (`build`)
- `ts/builderNotification.ts` — `NotificationBuilder` → `Notification` (`build`, `this` chaining)
- `ts/builderFormConfig.ts` — `FormConfigBuilder` → `FormConfig` (`build`)
- `ts/builderUrl.ts` — `UrlBuilder` → `Url` (terminal `done`)

## Near-miss negatives (6) — must NOT be flagged

- `rust/notbuilder_fluent_query.rs` — `Query`: fluent chain returns `Self` but **no terminal build** and no distinct product; mutates in place.
- `rust/notbuilder_named_builder.rs` — `StringBuilder`: name is a decoy; plain accumulator with **no chained setters and no build/terminal**.
- `rust/notbuilder_plain_setters.rs` — `Account`: simple setters return `&mut self` but there is **no terminal `build()`** and no separate product.
- `rust/notbuilder_single_shot.rs` — `WidgetFactory`: has a `build()` but **no chained setters** — single-shot factory, not step-by-step.
- `ts/notbuilderFluentLogger.ts` — `FluentLogger`: fluent setters return `this` but **no terminal build**; acts on itself.
- `ts/notbuilderDto.ts` — `UserDto`: plain DTO with fields + constructor, **no chaining, no build**.
