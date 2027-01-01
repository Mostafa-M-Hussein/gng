---
description: Trace an HTTP route end-to-end — handler → service → DB
---
Trace the route **$ARGUMENTS** end-to-end.

Parse `$ARGUMENTS` as an optional METHOD followed by a path (default method GET). Run
`code_route_trace(route="<path>", method="<METHOD>")` and present the full chain: route →
controller/handler → service → DB. If the handler isn't found, fall back to
`code_route(route="<path>")` to locate it.

> These tools are not listed by default. Call read-only ones through `gng_run`, e.g. `return gng.code.route_trace({route: "/api/x", method: "GET"})`.
