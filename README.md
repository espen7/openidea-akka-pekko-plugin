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

### Milestone 2.5 — Factory Spawns, Custom `props(...)` Helpers & `become(...)`
- **Factory, Sharding & Singleton Spawn Tracking**: Recognizes `context.actorOf(Xxx.props(...))`, `XxxActor.props()` / `createProps()` factories, `system.actorOf(...)`, `ClusterSharding.get(system).start(...)`, and `ClusterSingletonManager.props(...)` / `ClusterSingletonProxy.props(...)` registrations as spawn sites alongside direct `Props.create(...)`, with `⌘B` navigation to both the Actor class and factory method.
- **Custom `props(...)` & Mailbox Resolution**: Supports `.withMailbox(...)`, HOCON mailbox sections/completions, and dispatcher/mailbox constant resolution in custom `props(...)` helper signatures (both positional and named arguments, same-file and cross-file).
- **Classic `become(...)` Navigation**: `⌘B` and Gutter navigation between `context.become(state)` calls and `Receive` state handlers (`createReceive` / `fun state(): Receive` / `def state: Receive`), plus static diagnostics inside state handler bodies.

### Milestone 3 — Cross-File Message Flow, EventStream & Actor Overview
- **Cross-File Message Flow & EventStream/EventBus**: Bidirectional Gutter navigation and `DocumentIndexer` edges between `tell` / `tellNoSender` / `!` / `ask` / `?` / `eventStream.publish(...)` call sites and `receiveBuilder().match(...)` / `matchEquals(...)` / `instanceof` / `when is` / Scala `case` / `eventStream.subscribe(...)` handlers.
- **Actor Overview Tool Window**: Right-sidebar **Akka & Pekko** panel (`Hierarchy` / `Flat` modes, `All Project` / `Current Module` / subproject `Scope` switcher) displaying `actorOf` parent-child trees, **Cluster Sharding** (`ShardRegion` entities, `shardRegion(...)` senders, `*Shard*` base Actors), **Cluster Singletons** (Manager ↔ Proxy ↔ Singleton Actor), **EventStream / EventBus** channels, lightweight **Routers** (`FromConfig`, `*Pool`, `*Group`, and `.conf` deployment routers), assigned dispatchers/mailboxes, handled/sent message protocols, and `become` states with click-to-jump navigation.

## Permissions

- `project.read` (required, Low risk): Used only for read-only cross-file `Props`/factory spawn search, `.conf` lookup, constant value resolution, Actor Overview scanning, and background `DocumentIndexer` indexing. No network, process execution, or filesystem write capabilities are requested.

## Development

```sh
cargo test --offline
openidea-plugin build
openidea-plugin check .
openidea-plugin link .
```
