# Akka & Pekko Plugin for OpenIDEA

Classic Actor and HOCON support for **Akka** and **Apache Pekko** across **Java**, **Kotlin**, and **Scala** in [OpenIDEA](https://github.com/l0ng-ai/openidea).

## Features

### Milestone 1 — Classic Actor Core
- **Gutter Icons & Spawn Navigation**
  - Visualizes Classic Actors (`AbstractActor`, `AbstractActorWithTimers`, `AbstractLoggingActor`, `UntypedAbstractActor`, `Actor`, and custom Actor subclasses) and Persistent Actors (`PersistentActor`, `AbstractPersistentActor`) in the editor gutter.
  - Click the gutter icon to find and jump directly to `Props.create(...)` / `Props[...]` / `Props(classOf[...])` spawn sites across the project.
  - Cross-file `DocumentIndexer` and Go to Definition (`⌘B`) from `Props` references to Actor declarations.
- **Static Diagnostics & Quick Fixes**
  - `akka-pekko/sender-in-async`: Flags `sender()` / `getSender()` / Kotlin `sender` captured inside async callbacks (`CompletableFuture`, `CompletionStage`, Scala `Future`) with a Quick Fix to extract `replyTo` before the async chain.
  - `akka-pekko/blocking-call`: Warns on `Thread.sleep`, `Await.result`, `Await.ready`, `Future.get`, `CompletableFuture.join`, and `CountDownLatch.await` inside Actor message handling.
  - `akka-pekko/unsafe-props`: Detects non-static inner Actor classes in `Props.create`, anonymous `Creator` lambdas capturing `this` (outside `static` / `companion object` factories), and Scala `Props(new ...)` inside classes, with Quick Fixes to make Java inner classes `static` or remove Kotlin `inner`.
  - `akka-pekko/log-placeholder-mismatch` & `akka-pekko/log-concatenation`: Checks `LoggingAdapter` `{}` placeholder counts (including `(Throwable, String, ...)` overloads) and string `+` concatenation.

### Milestone 2 — HOCON Bidirectional Support
- **Code → HOCON**
  - Go to Definition (`⌘B`), completion, and missing-key diagnostics (`akka-pekko/missing-hocon-key`) for `withDispatcher(...)`, `dispatchers.lookup(...)`, `DispatcherSelector.fromConfig(...)`, and `Config` path lookups (`getConfig`, `getString`, etc.), supporting both string literals and `const val` / `static final String` constants.
- **HOCON → Code**
  - Go to Definition (`⌘B`), `DocumentIndexer` edges, and unresolved-class checks (`akka-pekko/unresolved-hocon-class`) for FQNs in `serialization-bindings`, `serializers`, `mailbox-type`, `router`, `provider`, and `class`.
  - Gutter icons on custom dispatchers and `serialization-bindings` in `.conf` files to jump to code usages (including constant-backed usages).
  - `akka-pekko/unregistered-serialization`: Warns when `allow-java-serialization = off` is configured and a message class without matching `serialization-bindings` (directly or via supertypes) is sent via `tell` / `ask` / `!`.

## Permissions

- `project.read` (required, Low risk): Used only for read-only cross-file `Props` spawn search, `.conf` lookup, constant value resolution, and background `DocumentIndexer` indexing. No network, process execution, or filesystem write capabilities are requested.

## TODO

- **Factory-method spawn tracking**: Recognize `context.actorOf(Xxx.props(...))` / `XxxActor.props()` factory calls as spawn sites in addition to direct `Props.create(...)`.
- **Custom `props(...)` helper & `become(...)` navigation**: Support dispatcher/mailbox constant resolution in custom helper signatures (e.g. `Worker.props(name, DISPATCHER, MAILBOX)`) and navigation across Classic `context.become(state)` behavior transitions.
- **Cross-file message flow (M3)**: Bidirectional Gutter navigation and indexing between `tell` / `tellNoSender` / `!` / `ask` call sites and `receiveBuilder().match(...)` / `case msg: Msg =>` handlers.
- **Actor overview Tool Window (M3)**: Project-wide panel listing Classic Actors, parent-child `actorOf` hierarchy, assigned dispatchers, and message protocols.

## Development

```sh
cargo test --offline
openidea-plugin build
openidea-plugin check .
openidea-plugin link .
```
