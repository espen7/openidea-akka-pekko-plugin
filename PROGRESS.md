# Develop Progress Log (`v0.2.0`)

Branch: `develop` (branched from `master` at `v0.1.0`)

## Checklist

- [x] **Plugin Branding**: Download Akka SVG (`icons/plugin.svg`) & declare `icon = "icons/plugin.svg"` in `plugin.toml`.
- [x] **Phase 1 — Factory-Method Spawn Tracking & Cluster Sharding**:
  - [x] Parse `Props` factory methods (`static Props props(...)`, Kotlin `companion object`, Scala `object`)
  - [x] Parse `actorOf(...)` (`context` / `getContext()` / `system` / `actorSystem`) & `ClusterSharding.start` / `startProxy` / `shardRegion`
  - [x] Update `find_spawn_sites`, `compute_definitions` (`Xxx.props(...)`), and `DocumentIndexer`
  - [x] Tests & commit
- [x] **Phase 2 — Custom `props(...)` Helper & `become(...)` Navigation**:
  - [x] HOCON mailbox index (`mailboxes`) & `.withMailbox(...)` (`HoconRefKind::Mailbox`)
  - [x] Custom `props(...)` helper parameter mapping (positional & named args, default values) -> HOCON completion, `⌘B`, diagnostics
  - [x] Parse `become(...)` / `unbecome()` & `StateHandlerMethod` (`Receive` methods/vals)
  - [x] `become` `⌘B` navigation, `show-behavior-transitions` gutter/command, and diagnostics inside state handlers
  - [x] Tests & commit
- [x] **Phase 3 — Cross-File Message Flow (M3)**:
  - [x] Enrich `SendCall` (`tell`, `tellNoSender`, `ask`, `!`, `?`, singleton messages, `target_ref_hint` / `shardRegion`)
  - [x] Parse `MessageHandler` (`receiveBuilder().match`/`matchEquals`, `instanceof`, Kotlin `when is`, Scala `case`)
  - [x] Bidirectional Gutter icons + `show-message-senders` / `show-message-handlers` + `DocumentIndexer` anchors
  - [x] Tests & commit
- [x] **Phase 4 — Actor Overview Tool Window (M3) & Release Prep**:
  - [x] Implement `src/overview.rs` (`ActorOverviewCache`, `Views` tree with `Actor Hierarchy` / `Cluster Sharding` / `Standalone Actors`, `Flat` mode, `Refresh`, jump-to-location)
  - [x] Register `[[contributes.views]]` (`location = "right"`) & `open-actor-overview` command
  - [x] Bump version to `0.2.0`, update `README.md`, run `cargo test --offline`, `openidea-plugin build`, `openidea-plugin check .`
  - [x] Final tests & commit

- [x] **Phase 5 — Cluster Singleton**:
  - [x] Parse `ClusterSingletonManager.props(...)` & `ClusterSingletonProxy.props(...)`
  - [x] Group `Cluster Singletons` in Tool Window & link Proxy -> Manager -> Singleton Actor
  - [x] Tests & commit
- [x] **Phase 6 — EventStream / EventBus**:
  - [x] Parse `eventStream.publish` / `subscribe` / `unsubscribe` & `EventBus` publish/subscribe
  - [x] Integrate with bidirectional Gutter navigation, `DocumentIndexer`, and Tool Window
  - [x] Tests & commit
- [x] **Phase 7 — Tool Window Subproject `Scope` Selector**:
  - [x] Auto-detect subprojects (`pom.xml` / `build.gradle*` / `build.sbt`) & add `Scope` toolbar switcher
  - [x] Update `README.md`, run `cargo test --offline`, `openidea-plugin build`, `openidea-plugin check .`
  - [x] Tests & commit
- [x] **Phase 8 — Lightweight Router Overview**:
  - [x] Detect `FromConfig`, `*Pool`, `*Group` & `.conf` deployment `router = ...`
  - [x] Show `Routers` group & router count in Tool Window status bar
  - [x] Role-specific native IDE icons for hierarchy groups, Actor roles, proxies, events, and routers
  - [x] Tests & commit

## Notes
- Last updated: 2026-12-11
