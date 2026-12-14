use openidea_akka_pekko_plugin::AkkaPekkoPlugin;
use openidea_akka_pekko_plugin::diagnostics::{
    CODE_BLOCKING_CALL, CODE_LOG_CONCAT, CODE_LOG_PLACEHOLDER, CODE_MISSING_HOCON_KEY,
    CODE_SENDER_IN_ASYNC, CODE_UNREGISTERED_SERIALIZATION, CODE_UNRESOLVED_HOCON_CLASS,
    CODE_UNSAFE_PROPS,
};
use openidea_plugin::diagnostics::DiagnosticsProvider;
use openidea_plugin::indexing::{Document as IndexDocument, DocumentIndexer};
use openidea_plugin::language_features::{Document as FeatureDocument, LanguageFeatures};
use openidea_plugin::mock::MockHost;
use openidea_plugin::providers::{Document, Providers};
use openidea_plugin::text::offset;
use openidea_plugin::views::{Body, ViewEvent, Views};
use openidea_plugin::{Plugin, Position, Range, SymbolInfo, TextEdit};

fn apply_edits(text: &str, edits: &[TextEdit]) -> String {
    let mut byte_edits: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let start = offset(text, e.range.start).expect("valid start offset");
            let end = offset(text, e.range.end).expect("valid end offset");
            (start, end, e.text.as_str())
        })
        .collect();
    byte_edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut out = text.to_owned();
    for (start, end, replacement) in byte_edits {
        out.replace_range(start..end, replacement);
    }
    out
}

#[test]
fn java_akka_diagnostics_and_quick_fixes() {
    let _host = MockHost::install();
    let src = r#"package com.acme;

import akka.actor.AbstractLoggingActor;
import akka.actor.ActorRef;
import akka.actor.Props;
import java.util.concurrent.CompletableFuture;

public class PaymentActor extends AbstractLoggingActor {
    class InnerWorker extends AbstractLoggingActor {
        @Override
        public Receive createReceive() {
            return receiveBuilder().build();
        }
    }

    @Override
    public Receive createReceive() {
        return receiveBuilder()
            .match(String.class, cmd -> {
                CompletableFuture.supplyAsync(() -> cmd)
                    .thenAccept(res -> getSender().tell(res, getSelf()));
                Thread.sleep(25);
                Props.create(InnerWorker.class);
                log().info("never matched");
                getLog().info("Order {} status {}", cmd);
                getLog().debug("raw " + cmd);
                getLog().error(new RuntimeException("x"), "valid {}", cmd);
            })
            .build();
    }
}
"#;
    let doc = Document {
        path: "/proj/src/main/java/com/acme/PaymentActor.java".into(),
        language: "java".into(),
        version: 1,
        text: src.into(),
    };

    let mut plugin = AkkaPekkoPlugin::default();
    let diags = plugin.diagnostics(&doc);
    let codes: Vec<&str> = diags.iter().filter_map(|d| d.code.as_deref()).collect();

    assert!(codes.contains(&CODE_SENDER_IN_ASYNC), "missing sender diag: {diags:?}");
    assert!(codes.contains(&CODE_BLOCKING_CALL), "missing blocking diag: {diags:?}");
    assert!(codes.contains(&CODE_UNSAFE_PROPS), "missing unsafe-props diag: {diags:?}");
    assert!(codes.contains(&CODE_LOG_PLACEHOLDER), "missing log placeholder diag: {diags:?}");
    assert!(codes.contains(&CODE_LOG_CONCAT), "missing log concat diag: {diags:?}");
    // Valid error(Throwable, "valid {}", cmd) must not trigger a second placeholder mismatch.
    assert_eq!(codes.iter().filter(|&&c| c == CODE_LOG_PLACEHOLDER).count(), 1);

    // Quick fix 1: extract replyTo before CompletableFuture chain.
    let sender_diag = diags.iter().find(|d| d.code.as_deref() == Some(CODE_SENDER_IN_ASYNC)).unwrap();
    let actions = plugin.code_actions(&doc, sender_diag.range);
    assert_eq!(actions.len(), 1);
    let fixed = apply_edits(src, &actions[0].edits[0].1);
    assert!(fixed.contains("final ActorRef replyTo = getSender();"), "{fixed}");
    assert!(fixed.contains(".thenAccept(res -> replyTo.tell(res, getSelf()))"), "{fixed}");

    // Quick fix 2: make inner Actor class static.
    let props_diag = diags.iter().find(|d| d.code.as_deref() == Some(CODE_UNSAFE_PROPS)).unwrap();
    let props_actions = plugin.code_actions(&doc, props_diag.range);
    assert_eq!(props_actions.len(), 1);
    let fixed_props = apply_edits(src, &props_actions[0].edits[0].1);
    assert!(fixed_props.contains("static class InnerWorker"), "{fixed_props}");
}

#[test]
fn kotlin_diagnostics_accept_unfinished_props_factory_bodies() {
    let _host = MockHost::install();
    for return_type in [": Props", ""] {
        for suffix in ["", "\n", "\n}"] {
            let source = format!("import akka.actor.Props\nobject Factory {{ fun props(){return_type} ={suffix}");
            let doc = Document {
                path: "/proj/src/main/kotlin/com/acme/Factory.kt".into(),
                language: "kotlin".into(),
                version: 1,
                text: source,
            };

            let mut plugin = AkkaPekkoPlugin::default();
            assert!(plugin.diagnostics(&doc).is_empty(), "{}", doc.text);
        }
    }
}

#[test]
fn kotlin_pekko_diagnostics_quickfix_and_gutter() {
    let _host = MockHost::install();
    let src = r#"package com.acme

import org.apache.pekko.actor.AbstractActor
import org.apache.pekko.actor.Props
import java.util.concurrent.CompletableFuture

class Gateway {
    inner class ChildActor : AbstractActor() {
        override fun createReceive(): Receive = receiveBuilder()
            .match(String::class.java) { msg ->
                CompletableFuture.runAsync {
                    sender.tell(msg, self)
                }
            }
            .build()
    }

    fun buildProps(): Props = Props.create(ChildActor::class.java)
}
"#;
    let doc = Document {
        path: "/proj/src/main/kotlin/com/acme/Gateway.kt".into(),
        language: "kotlin".into(),
        version: 1,
        text: src.into(),
    };

    let mut plugin = AkkaPekkoPlugin::default();
    let diags = plugin.diagnostics(&doc);
    let sender_diag = diags
        .iter()
        .find(|d| d.code.as_deref() == Some(CODE_SENDER_IN_ASYNC))
        .expect("kotlin sender diag");
    let sender_actions = plugin.code_actions(&doc, sender_diag.range);
    let fixed_sender = apply_edits(src, &sender_actions[0].edits[0].1);
    assert!(fixed_sender.contains("val replyTo = sender\n"), "{fixed_sender}");
    assert!(fixed_sender.contains("replyTo.tell(msg, self)"), "{fixed_sender}");

    let props_diag = diags
        .iter()
        .find(|d| d.code.as_deref() == Some(CODE_UNSAFE_PROPS))
        .expect("kotlin unsafe props");
    let props_actions = plugin.code_actions(&doc, props_diag.range);
    let fixed_props = apply_edits(src, &props_actions[0].edits[0].1);
    assert!(fixed_props.contains("    class ChildActor : AbstractActor()"), "{fixed_props}");

    let markers = plugin.gutter_actions(&FeatureDocument {
        path: doc.path.clone(),
        language: "kotlin".into(),
        version: 1,
        text: src.into(),
    });
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].icon.as_deref(), Some("icons/actor.svg"));
    assert!(markers[0].tooltip.contains("Apache Pekko Classic Actor"));
}

#[test]
fn scala_tapio_persistent_actor_indexing_and_definition() {
    let _host = MockHost::install();
    let actor_src = r#"package com.acme

import io.github.espen7.tapio.actor.{Actor, Props}
import io.github.espen7.tapio.persistence.PersistentActor
import scala.concurrent.{Await, Future}
import scala.concurrent.duration._

class JournalActor extends PersistentActor {
  override def receiveCommand: Receive = {
    case "ping" =>
      Future {
        sender() ! "pong"
      }
      Await.result(Future.successful(1), 1.second)
      Props(new HelperActor)
  }
}

class HelperActor extends Actor {
  override def receive: Receive = {
    case _ => Props[JournalActor]
  }
}
"#;

    let mut plugin = AkkaPekkoPlugin::default();
    let markers = plugin.gutter_actions(&FeatureDocument {
        path: "/proj/src/main/scala/com/acme/JournalActor.scala".into(),
        language: "scala".into(),
        version: 1,
        text: actor_src.into(),
    });
    assert_eq!(markers.len(), 2);
    assert_eq!(markers[0].icon.as_deref(), Some("icons/persistent_actor.svg"));
    assert!(markers[0].tooltip.contains("Apache Pekko Persistent Actor"));
    assert_eq!(markers[1].icon.as_deref(), Some("icons/actor.svg"));

    let diags = plugin.diagnostics(&Document {
        path: "/proj/src/main/scala/com/acme/JournalActor.scala".into(),
        language: "scala".into(),
        version: 1,
        text: actor_src.into(),
    });
    let codes: Vec<&str> = diags.iter().filter_map(|d| d.code.as_deref()).collect();
    assert!(codes.contains(&CODE_SENDER_IN_ASYNC));
    assert!(codes.contains(&CODE_BLOCKING_CALL));
    assert!(codes.contains(&CODE_UNSAFE_PROPS));

    // Indexing publishes Actor definitions and Props references.
    let edges = plugin.index(&IndexDocument {
        path: "/proj/src/main/scala/com/acme/JournalActor.scala".into(),
        text: actor_src.into(),
        symbols: vec![],
    });
    assert!(edges.definitions.iter().any(|a| a.key == "actor#JournalActor"));
    assert!(edges.definitions.iter().any(|a| a.key == "actor#com.acme.JournalActor"));
    assert!(edges.references.iter().any(|a| a.key == "actor#JournalActor"));

    // Go to Definition on `Props[JournalActor]` jumps to `JournalActor`.
    let line_20 = actor_src.lines().nth(20).unwrap();
    let col = line_20.find("JournalActor").unwrap() as u32 + 2;
    let locs = plugin.definition(
        &Document {
            path: "/proj/src/main/scala/com/acme/JournalActor.scala".into(),
            language: "scala".into(),
            version: 1,
            text: actor_src.into(),
        },
        Position::new(20, col),
    );
    assert_eq!(locs.len(), 1);
    assert_eq!(locs[0].range.start.line, 7);
}

#[test]
fn gutter_command_finds_spawn_sites_across_project() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let actor_path = "/proj/src/main/java/com/acme/OrderActor.java";
    let actor_src = r#"package com.acme;
import akka.actor.AbstractActor;
public class OrderActor extends AbstractActor {
    @Override public Receive createReceive() { return receiveBuilder().build(); }
}
"#;
    let main_path = "/proj/src/main/java/com/acme/AppMain.java";
    let main_src = r#"package com.acme;
import akka.actor.Props;
public class AppMain {
    void boot() {
        Props.create(OrderActor.class);
        Props.create(OrderActor.class, "arg");
    }
}
"#;

    host.add_file(actor_path, actor_src);
    host.add_file(main_path, main_src);
    host.open_editor(actor_path, "java", actor_src, &[]);
    host.set_symbols(
        "/proj",
        vec![SymbolInfo {
            name: "OrderActor".into(),
            kind: "class".into(),
            container: Some("com.acme".into()),
            location: openidea_plugin::Location {
                path: actor_path.into(),
                range: Range::new(Position::new(2, 13), Position::new(2, 23)),
            },
        }],
    );
    host.on_search(move |query, _limit| {
        assert_eq!(query.pattern, "OrderActor");
        Ok(openidea_plugin::TextSearch {
            matches: vec![
                openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: main_path.into(),
                        range: Range::new(Position::new(4, 21), Position::new(4, 31)),
                    },
                    line: "        Props.create(OrderActor.class);".into(),
                },
                openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: main_path.into(),
                        range: Range::new(Position::new(5, 21), Position::new(5, 31)),
                    },
                    line: "        Props.create(OrderActor.class, \"arg\");".into(),
                },
            ],
            limit_hit: false,
        })
    });

    // Pick the second spawn site in the anchored picker.
    host.answer_next_prompt(Some(&["1"]));

    let mut plugin = AkkaPekkoPlugin::default();
    let markers = plugin.gutter_actions(&FeatureDocument {
        path: actor_path.into(),
        language: "java".into(),
        version: 1,
        text: actor_src.into(),
    });
    assert_eq!(markers.len(), 1);

    plugin
        .run_command(
            &markers[0].command,
            &host.invocation(),
            markers[0].argument.as_deref(),
        )
        .unwrap();

    let pick_calls = host.pick_at_calls();
    assert_eq!(pick_calls.len(), 1);
    assert_eq!(pick_calls[0].path, actor_path);
    assert_eq!(pick_calls[0].line, 2);
    assert_eq!(pick_calls[0].keys, vec!["1"]);

    let active = host.invocation().editor().unwrap();
    assert_eq!(active.path(), main_path);
    assert!(host.editor_text().contains("Props.create(OrderActor.class, \"arg\")"));
}

#[test]
fn code_to_hocon_and_hocon_to_code_bidirectional_support() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let conf_path = "/proj/src/main/resources/application.conf";
    let conf_src = r#"pekko {
  actor {
    allow-java-serialization = off
    serializers {
      jackson-cbor = "org.apache.pekko.serialization.jackson.JacksonCborSerializer"
    }
    serialization-bindings {
      "com.acme.CborSerializable" = jackson-cbor
      "com.acme.OrderPlaced" = jackson-cbor
      "com.acme.GhostMessage" = jackson-cbor
    }
    deployment {
      /orders {
        dispatcher = missing-disp
      }
    }
  }
}

my-io-dispatcher {
  type = Dispatcher
  executor = "thread-pool-executor"
}
"#;

    let scala_path = "/proj/src/main/scala/com/acme/Orders.scala";
    let scala_src = r#"package com.acme
import org.apache.pekko.actor.{Actor, ActorRef, Props}

trait CborSerializable
case class OrderPlaced(id: String)
case class MarkedCmd(id: String) extends CborSerializable
case class UnboundCmd(id: String)

class OrderActor(worker: ActorRef) extends Actor {
  override def receive: Receive = {
    case "go" =>
      Props[OrderActor].withDispatcher("my-io-dispatcher")
      Props[OrderActor].withDispatcher("default-dispatcher")
      Props[OrderActor].withDispatcher("no-such-dispatcher")
      worker ! OrderPlaced("1")
      worker ! MarkedCmd("2")
      worker ! UnboundCmd("3")
  }
}
"#;

    host.add_file(conf_path, conf_src);
    host.add_file(scala_path, scala_src);
    host.set_symbols(
        "/proj",
        vec![
            SymbolInfo {
                name: "CborSerializable".into(),
                kind: "interface".into(),
                container: Some("com.acme".into()),
                location: openidea_plugin::Location {
                    path: scala_path.into(),
                    range: Range::new(Position::new(3, 6), Position::new(3, 22)),
                },
            },
            SymbolInfo {
                name: "OrderPlaced".into(),
                kind: "class".into(),
                container: Some("com.acme".into()),
                location: openidea_plugin::Location {
                    path: scala_path.into(),
                    range: Range::new(Position::new(4, 11), Position::new(4, 22)),
                },
            },
        ],
    );

    let mut plugin = AkkaPekkoPlugin::default();

    // 1. Scala diagnostics: missing dispatcher key + unbound serialization message only.
    let scala_doc = Document {
        path: scala_path.into(),
        language: "scala".into(),
        version: 1,
        text: scala_src.into(),
    };
    let scala_diags = plugin.diagnostics(&scala_doc);
    let missing_keys: Vec<_> = scala_diags
        .iter()
        .filter(|d| d.code.as_deref() == Some(CODE_MISSING_HOCON_KEY))
        .collect();
    assert_eq!(missing_keys.len(), 1, "expected 1 missing HOCON key: {scala_diags:?}");
    assert!(missing_keys[0].message.contains("no-such-dispatcher"));

    let ser_diags: Vec<_> = scala_diags
        .iter()
        .filter(|d| d.code.as_deref() == Some(CODE_UNREGISTERED_SERIALIZATION))
        .collect();
    assert_eq!(ser_diags.len(), 1, "expected only UnboundCmd flagged: {scala_diags:?}");
    assert!(ser_diags[0].message.contains("UnboundCmd"));

    // 2. Code -> HOCON Go to Definition on `"my-io-dispatcher"`.
    let line_11 = scala_src.lines().nth(11).unwrap();
    let disp_col = line_11.find("my-io-dispatcher").unwrap() as u32 + 2;
    let hocon_locs = plugin.definition(&scala_doc, Position::new(11, disp_col));
    assert_eq!(hocon_locs.len(), 1);
    assert_eq!(hocon_locs[0].path, conf_path);
    assert_eq!(hocon_locs[0].range.start.line, 19);

    // 3. Code -> HOCON Completion inside `withDispatcher("my-io-dispatcher")`.
    let completions = plugin.completion(&scala_doc, Position::new(11, disp_col), None);
    assert!(completions.iter().any(|c| c.label == "my-io-dispatcher"));

    // 4. HOCON diagnostics: unresolved GhostMessage & missing deployment dispatcher, no false positive on pekko JacksonCborSerializer.
    let conf_doc = Document {
        path: conf_path.into(),
        language: "ini".into(),
        version: 1,
        text: conf_src.into(),
    };
    let conf_diags = plugin.diagnostics(&conf_doc);
    let unresolved: Vec<_> = conf_diags
        .iter()
        .filter(|d| d.code.as_deref() == Some(CODE_UNRESOLVED_HOCON_CLASS))
        .collect();
    assert_eq!(unresolved.len(), 1, "expected only GhostMessage unresolved: {conf_diags:?}");
    assert!(unresolved[0].message.contains("GhostMessage"));
    assert!(conf_diags
        .iter()
        .any(|d| d.code.as_deref() == Some(CODE_MISSING_HOCON_KEY) && d.message.contains("missing-disp")));

    // 5. HOCON -> Code Go to Definition on `"com.acme.OrderPlaced"`.
    let line_8 = conf_src.lines().nth(8).unwrap();
    let order_col = line_8.find("com.acme.OrderPlaced").unwrap() as u32 + 4;
    let code_locs = plugin.definition(&conf_doc, Position::new(8, order_col));
    assert_eq!(code_locs.len(), 1);
    assert_eq!(code_locs[0].path, scala_path);
    assert_eq!(code_locs[0].range.start.line, 4);

    // 6. DocumentIndexer on `.conf` publishes hocon keys & class references.
    let conf_edges = plugin.index(&IndexDocument {
        path: conf_path.into(),
        text: conf_src.into(),
        symbols: vec![],
    });
    assert!(conf_edges.definitions.iter().any(|a| a.key == "hocon#my-io-dispatcher"));
    assert!(conf_edges.references.iter().any(|a| a.key == "class#com.acme.OrderPlaced"));

    // 7. HOCON Gutter actions + show-hocon-usages command.
    let conf_markers = plugin.gutter_actions(&FeatureDocument {
        path: conf_path.into(),
        language: "ini".into(),
        version: 1,
        text: conf_src.into(),
    });
    let disp_marker = conf_markers
        .iter()
        .find(|m| m.tooltip.contains("my-io-dispatcher"))
        .expect("dispatcher gutter marker");
    assert_eq!(disp_marker.icon.as_deref(), Some("icons/hocon_ref.svg"));

    host.on_search(move |query, _limit| {
        assert_eq!(query.pattern, "my-io-dispatcher");
        Ok(openidea_plugin::TextSearch {
            matches: vec![openidea_plugin::TextMatch {
                location: openidea_plugin::Location {
                    path: scala_path.into(),
                    range: Range::new(Position::new(11, 38), Position::new(11, 54)),
                },
                line: "      Props[OrderActor].withDispatcher(\"my-io-dispatcher\")".into(),
            }],
            limit_hit: false,
        })
    });
    plugin
        .run_command(
            &disp_marker.command,
            &host.invocation(),
            disp_marker.argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().path(), scala_path);
}

#[test]
fn constant_backed_hocon_bidirectional_navigation() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let conf_path = "/proj/src/main/resources/application.conf";
    let conf_src = r#"player-actor-dispatcher {
  type = Dispatcher
  executor = "fork-join-executor"
}
"#;
    let consts_path = "/proj/src/main/kotlin/com/acme/Consts.kt";
    let consts_src = r#"package com.acme

const val PLAYER_ACTOR_DISPATCHER = "player-actor-dispatcher"
"#;
    let actor_path = "/proj/src/main/kotlin/com/acme/PlayerActor.kt";
    let actor_src = r#"package com.acme

import org.apache.pekko.actor.Props

class PlayerActor : ShardManagedActor() {
    companion object {
        private const val MISSING_LOCAL_DISP = "missing-local-disp"

        fun props(): Props {
            return Props.create(PlayerActor::class.java) {
                PlayerActor()
            }.withDispatcher(PLAYER_ACTOR_DISPATCHER)
        }

        fun badProps(): Props {
            return Props.create(PlayerActor::class.java).withDispatcher(MISSING_LOCAL_DISP)
        }
    }

    override fun createReceive(): Receive = receiveBuilder().build()
}
"#;

    host.add_file(conf_path, conf_src);
    host.add_file(consts_path, consts_src);
    host.add_file(actor_path, actor_src);

    host.on_search(move |query, _limit| {
        if query.pattern == "PLAYER_ACTOR_DISPATCHER" {
            Ok(openidea_plugin::TextSearch {
                matches: vec![
                    openidea_plugin::TextMatch {
                        location: openidea_plugin::Location {
                            path: consts_path.into(),
                            range: Range::new(Position::new(2, 10), Position::new(2, 33)),
                        },
                        line: "const val PLAYER_ACTOR_DISPATCHER = \"player-actor-dispatcher\"".into(),
                    },
                    openidea_plugin::TextMatch {
                        location: openidea_plugin::Location {
                            path: actor_path.into(),
                            range: Range::new(Position::new(11, 30), Position::new(11, 53)),
                        },
                        line: "            }.withDispatcher(PLAYER_ACTOR_DISPATCHER)".into(),
                    },
                ],
                limit_hit: false,
            })
        } else if query.pattern == "player-actor-dispatcher" {
            Ok(openidea_plugin::TextSearch {
                matches: vec![openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: consts_path.into(),
                        range: Range::new(Position::new(2, 37), Position::new(2, 60)),
                    },
                    line: "const val PLAYER_ACTOR_DISPATCHER = \"player-actor-dispatcher\"".into(),
                }],
                limit_hit: false,
            })
        } else {
            Ok(openidea_plugin::TextSearch { matches: vec![], limit_hit: false })
        }
    });

    let mut plugin = AkkaPekkoPlugin::default();
    let actor_doc = Document {
        path: actor_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: actor_src.into(),
    };

    // 1. Diagnostics: same-file missing constant flags missing-hocon-key; cross-file constant does not false-positive.
    let diags = plugin.diagnostics(&actor_doc);
    let missing: Vec<_> = diags
        .iter()
        .filter(|d| d.code.as_deref() == Some(CODE_MISSING_HOCON_KEY))
        .collect();
    assert_eq!(missing.len(), 1);
    assert!(missing[0].message.contains("missing-local-disp"));

    // 2. Code -> HOCON Go to Definition on `PLAYER_ACTOR_DISPATCHER` jumps through Consts.kt to application.conf.
    let line_11 = actor_src.lines().nth(11).unwrap();
    let col = line_11.find("PLAYER_ACTOR_DISPATCHER").unwrap() as u32 + 4;
    let locs = plugin.definition(&actor_doc, Position::new(11, col));
    assert_eq!(locs.len(), 1);
    assert_eq!(locs[0].path, conf_path);
    assert_eq!(locs[0].range.start.line, 0);

    // 3. HOCON -> Code Gutter command discovers Consts.kt + PlayerActor.kt usages and opens chosen PlayerActor.kt.
    let markers = plugin.gutter_actions(&FeatureDocument {
        path: conf_path.into(),
        language: "ini".into(),
        version: 1,
        text: conf_src.into(),
    });
    assert_eq!(markers.len(), 1);
    host.answer_next_prompt(Some(&["1"]));
    plugin
        .run_command(
            &markers[0].command,
            &host.invocation(),
            markers[0].argument.as_deref(),
        )
        .unwrap();
    let pick_calls = host.pick_at_calls();
    assert_eq!(pick_calls.len(), 1);
    assert_eq!(host.invocation().editor().unwrap().path(), actor_path);
}

#[test]
fn factory_spawns_actor_of_and_cluster_sharding_navigation() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let player_path = "/proj/src/main/kotlin/com/acme/PlayerActor.kt";
    let player_src = r#"package com.acme

import org.apache.pekko.actor.AbstractActor
import org.apache.pekko.actor.Props

class PlayerActor : AbstractActor() {
    companion object {
        fun props(): Props = Props.create(PlayerActor::class.java)
    }

    override fun createReceive(): Receive {
        context.actorOf(WorkerActor.props("w1"), "worker-1")
        return receiveBuilder().build()
    }
}
"#;

    let worker_path = "/proj/src/main/kotlin/com/acme/WorkerActor.kt";
    let worker_src = r#"package com.acme

import org.apache.pekko.actor.AbstractActor
import org.apache.pekko.actor.Props

class WorkerActor(val name: String) : AbstractActor() {
    companion object {
        fun props(name: String): Props = Props.create(WorkerActor::class.java, name)
    }

    override fun createReceive(): Receive = receiveBuilder().build()
}
"#;

    let boot_path = "/proj/src/main/kotlin/com/acme/ClusterBoot.kt";
    let boot_src = r#"package com.acme

import org.apache.pekko.actor.ActorSystem
import org.apache.pekko.cluster.sharding.ClusterSharding

object ClusterBoot {
    fun start(system: ActorSystem) {
        ClusterSharding.get(system).start("Player", PlayerActor.props(), settings, extractor)
    }
}
"#;

    host.add_file(player_path, player_src);
    host.add_file(worker_path, worker_src);
    host.add_file(boot_path, boot_src);
    host.set_symbols(
        "/proj",
        vec![
            SymbolInfo {
                name: "PlayerActor".into(),
                kind: "class".into(),
                container: Some("com.acme".into()),
                location: openidea_plugin::Location {
                    path: player_path.into(),
                    range: Range::new(Position::new(5, 6), Position::new(5, 17)),
                },
            },
            SymbolInfo {
                name: "WorkerActor".into(),
                kind: "class".into(),
                container: Some("com.acme".into()),
                location: openidea_plugin::Location {
                    path: worker_path.into(),
                    range: Range::new(Position::new(5, 6), Position::new(5, 17)),
                },
            },
        ],
    );

    host.on_search(move |query, _limit| {
        if query.pattern == "PlayerActor" {
            Ok(openidea_plugin::TextSearch {
                matches: vec![
                    openidea_plugin::TextMatch {
                        location: openidea_plugin::Location {
                            path: boot_path.into(),
                            range: Range::new(Position::new(7, 52), Position::new(7, 63)),
                        },
                        line: "        ClusterSharding.get(system).start(\"Player\", PlayerActor.props(), settings, extractor)".into(),
                    },
                ],
                limit_hit: false,
            })
        } else if query.pattern == "WorkerActor" {
            Ok(openidea_plugin::TextSearch {
                matches: vec![
                    openidea_plugin::TextMatch {
                        location: openidea_plugin::Location {
                            path: player_path.into(),
                            range: Range::new(Position::new(11, 24), Position::new(11, 35)),
                        },
                        line: "        context.actorOf(WorkerActor.props(\"w1\"), \"worker-1\")".into(),
                    },
                ],
                limit_hit: false,
            })
        } else {
            Ok(openidea_plugin::TextSearch { matches: vec![], limit_hit: false })
        }
    });

    let mut plugin = AkkaPekkoPlugin::default();

    // 1. WorkerActor gutter finds `context.actorOf(WorkerActor.props("w1"), "worker-1")` in PlayerActor.kt.
    let worker_markers = plugin.gutter_actions(&FeatureDocument {
        path: worker_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: worker_src.into(),
    });
    assert_eq!(worker_markers.len(), 1);
    plugin
        .run_command(
            &worker_markers[0].command,
            &host.invocation(),
            worker_markers[0].argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().path(), player_path);

    // 2. PlayerActor gutter finds `ClusterSharding.get(system).start("Player", PlayerActor.props(), ...)`.
    let player_markers = plugin.gutter_actions(&FeatureDocument {
        path: player_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: player_src.into(),
    });
    assert_eq!(player_markers.len(), 1);
    plugin
        .run_command(
            &player_markers[0].command,
            &host.invocation(),
            player_markers[0].argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().path(), boot_path);

    // 3. Go to Definition on `WorkerActor` vs `props` in `WorkerActor.props("w1")`.
    let player_doc = Document {
        path: player_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: player_src.into(),
    };
    let line_11 = player_src.lines().nth(11).unwrap();
    let actor_col = line_11.find("WorkerActor").unwrap() as u32 + 2;
    let actor_locs = plugin.definition(&player_doc, Position::new(11, actor_col));
    assert_eq!(actor_locs.len(), 1);
    assert_eq!(actor_locs[0].path, worker_path);
    assert_eq!(actor_locs[0].range.start.line, 5);

    let props_col = line_11.find("props").unwrap() as u32 + 1;
    let factory_locs = plugin.definition(&player_doc, Position::new(11, props_col));
    assert_eq!(factory_locs.len(), 1);
    assert_eq!(factory_locs[0].path, worker_path);
    assert_eq!(factory_locs[0].range.start.line, 7);

    // 4. DocumentIndexer publishes `actor#PlayerActor` and `actor#WorkerActor` for factory/sharding calls.
    let boot_edges = plugin.index(&IndexDocument {
        path: boot_path.into(),
        text: boot_src.into(),
        symbols: vec![],
    });
    assert!(boot_edges.references.iter().any(|a| a.key == "actor#PlayerActor"));
}

#[test]
fn custom_props_helper_mailbox_and_become_navigation() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let conf_path = "/proj/src/main/resources/application.conf";
    let conf_src = r#"worker-disp {
  type = Dispatcher
  executor = "fork-join-executor"
}

worker-mailbox {
  mailbox-type = "org.apache.pekko.dispatch.BoundedMailbox"
  mailbox-capacity = 100
}
"#;

    let worker_path = "/proj/src/main/kotlin/com/acme/WorkerActor.kt";
    let worker_src = r#"package com.acme

import org.apache.pekko.actor.{AbstractActor, Props}

class WorkerActor : AbstractActor() {
    companion object {
        fun props(name: String, disp: String, mb: String): Props {
            return Props.create(WorkerActor::class.java)
                .withDispatcher(disp)
                .withMailbox(mb)
        }
    }

    override fun createReceive(): Receive = idle()

    private fun idle(): Receive = receiveBuilder()
        .match(String::class.java) { _ -> context.become(active()) }
        .build()

    private fun active(): Receive = receiveBuilder()
        .match(Int::class.java) { _ ->
            Thread.sleep(5)
            context.unbecome()
        }
        .build()
}
"#;

    let caller_path = "/proj/src/main/kotlin/com/acme/Caller.kt";
    let caller_src = r#"package com.acme

import org.apache.pekko.actor.Props

const val WORKER_DISP = "worker-disp"
const val WORKER_MB = "worker-mailbox"

object Caller {
    fun buildOk(): Props = WorkerActor.props("w1", WORKER_DISP, WORKER_MB)
    fun buildBad(): Props = WorkerActor.props("w2", "missing-disp", "missing-mb")
    fun completeBlank(): Props = WorkerActor.props("w3", "worker-disp", "")
}
"#;

    host.add_file(conf_path, conf_src);
    host.add_file(worker_path, worker_src);
    host.add_file(caller_path, caller_src);
    host.set_symbols(
        "/proj",
        vec![SymbolInfo {
            name: "WorkerActor".into(),
            kind: "class".into(),
            container: Some("com.acme".into()),
            location: openidea_plugin::Location {
                path: worker_path.into(),
                range: Range::new(Position::new(4, 6), Position::new(4, 17)),
            },
        }],
    );

    host.on_search(move |query, _limit| {
        if query.pattern == "WORKER_DISP" {
            Ok(openidea_plugin::TextSearch {
                matches: vec![openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: caller_path.into(),
                        range: Range::new(Position::new(4, 10), Position::new(4, 21)),
                    },
                    line: "const val WORKER_DISP = \"worker-disp\"".into(),
                }],
                limit_hit: false,
            })
        } else if query.pattern == "WORKER_MB" {
            Ok(openidea_plugin::TextSearch {
                matches: vec![openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: caller_path.into(),
                        range: Range::new(Position::new(5, 10), Position::new(5, 19)),
                    },
                    line: "const val WORKER_MB = \"worker-mailbox\"".into(),
                }],
                limit_hit: false,
            })
        } else {
            Ok(openidea_plugin::TextSearch { matches: vec![], limit_hit: false })
        }
    });

    let mut plugin = AkkaPekkoPlugin::default();

    // 1. Cross-file custom `props(...)` helper diagnostics flag missing dispatcher & mailbox, not valid constants or `"w1"`.
    let caller_doc = Document {
        path: caller_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: caller_src.into(),
    };
    let diags = plugin.diagnostics(&caller_doc);
    let missing: Vec<_> = diags
        .iter()
        .filter(|d| d.code.as_deref() == Some(CODE_MISSING_HOCON_KEY))
        .collect();
    assert_eq!(missing.len(), 2, "expected 2 missing keys (disp + mb): {diags:?}");
    assert!(missing.iter().any(|d| d.message.contains("missing-disp")));
    assert!(missing.iter().any(|d| d.message.contains("missing-mb")));

    // 2. Cross-file `⌘B` on `WORKER_MB` jumps to `worker-mailbox` in `application.conf`.
    let line_8 = caller_src.lines().nth(8).unwrap();
    let mb_col = line_8.find("WORKER_MB").unwrap() as u32 + 2;
    let mb_locs = plugin.definition(&caller_doc, Position::new(8, mb_col));
    assert_eq!(mb_locs.len(), 1);
    assert_eq!(mb_locs[0].path, conf_path);
    assert_eq!(mb_locs[0].range.start.line, 5);

    // 3. Cross-file completion inside `WorkerActor.props("w3", "worker-disp", "")` suggests `worker-mailbox`.
    let line_10 = caller_src.lines().nth(10).unwrap();
    let blank_col = line_10.rfind("\"\"").unwrap() as u32 + 1;
    let completions = plugin.completion(&caller_doc, Position::new(10, blank_col), None);
    assert!(
        completions.iter().any(|c| c.label == "worker-mailbox"),
        "expected mailbox completion: {completions:?}"
    );

    // 4. `become(active())` `⌘B` jumps to `private fun active()`, and Gutter finds `become(active())` caller.
    let worker_doc = Document {
        path: worker_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: worker_src.into(),
    };
    let line_16 = worker_src.lines().nth(16).unwrap();
    let active_col = line_16.find("active()").unwrap() as u32 + 2;
    let state_locs = plugin.definition(&worker_doc, Position::new(16, active_col));
    assert_eq!(state_locs.len(), 1);
    assert_eq!(state_locs[0].path, worker_path);
    assert_eq!(state_locs[0].range.start.line, 19);

    let worker_diags = plugin.diagnostics(&worker_doc);
    assert!(worker_diags
        .iter()
        .any(|d| d.code.as_deref() == Some(CODE_BLOCKING_CALL)));

    let markers = plugin.gutter_actions(&FeatureDocument {
        path: worker_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: worker_src.into(),
    });
    let to_callers = markers
        .iter()
        .find(|m| m.tooltip.contains("Actor state `active`"))
        .expect("state handler gutter");
    assert_eq!(to_callers.icon.as_deref(), Some("icons/state_handler.svg"));
    let to_state = markers
        .iter()
        .find(|m| m.tooltip.contains("Transition `become(active)`"))
        .expect("become transition gutter");
    assert_eq!(to_state.icon.as_deref(), Some("icons/state_become.svg"));
    host.open_editor(worker_path, "kotlin", worker_src, &[]);
    plugin
        .run_command(
            &to_callers.command,
            &host.invocation(),
            to_callers.argument.as_deref(),
        )
        .unwrap();
    let active_editor = host.invocation().editor().unwrap();
    assert_eq!(active_editor.path(), worker_path);
    assert_eq!(active_editor.selections().unwrap()[0].start.line, 16);
}

#[test]
fn cross_file_message_flow_bidirectional_gutter_and_indexing() {
    let host = MockHost::install().with_capabilities(&["project.read"]);
    host.set_project_root(Some("/proj"));

    let gateway_path = "/proj/src/main/java/com/acme/Gateway.java";
    let gateway_src = r#"package com.acme;
import akka.actor.ActorRef;
import akka.pattern.Patterns;

public class Gateway {
    public void submit(ActorRef orderActor) {
        orderActor.tell(new PlaceOrder("42"), ActorRef.noSender());
    }
}
"#;

    let order_path = "/proj/src/main/kotlin/com/acme/OrderActor.kt";
    let order_src = r#"package com.acme

import akka.actor.AbstractActor

class OrderActor : AbstractActor() {
    override fun createReceive(): Receive = receiveBuilder()
        .match(PlaceOrder::class.java) { _ -> }
        .build()
}
"#;

    host.add_file(gateway_path, gateway_src);
    host.add_file(order_path, order_src);
    host.on_search(move |query, _limit| {
        assert_eq!(query.pattern, "PlaceOrder");
        Ok(openidea_plugin::TextSearch {
            matches: vec![
                openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: gateway_path.into(),
                        range: Range::new(Position::new(6, 28), Position::new(6, 38)),
                    },
                    line: "        orderActor.tell(new PlaceOrder(\"42\"), ActorRef.noSender());".into(),
                },
                openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: order_path.into(),
                        range: Range::new(Position::new(6, 15), Position::new(6, 25)),
                    },
                    line: "        .match(PlaceOrder::class.java) { _ -> }".into(),
                },
            ],
            limit_hit: false,
        })
    });

    let mut plugin = AkkaPekkoPlugin::default();

    // 1. Send site gutter action -> jumps to OrderActor handler.
    let gateway_markers = plugin.gutter_actions(&FeatureDocument {
        path: gateway_path.into(),
        language: "java".into(),
        version: 1,
        text: gateway_src.into(),
    });
    let send_marker = gateway_markers
        .iter()
        .find(|m| m.tooltip.contains("Sends `PlaceOrder`"))
        .expect("send gutter");
    assert_eq!(send_marker.icon.as_deref(), Some("icons/msg_send.svg"));
    plugin
        .run_command(
            &send_marker.command,
            &host.invocation(),
            send_marker.argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().path(), order_path);

    // 2. Handler site gutter action -> jumps back to Gateway send site.
    let order_markers = plugin.gutter_actions(&FeatureDocument {
        path: order_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: order_src.into(),
    });
    let handler_marker = order_markers
        .iter()
        .find(|m| m.tooltip.contains("Handles `PlaceOrder`"))
        .expect("handler gutter");
    assert_eq!(handler_marker.icon.as_deref(), Some("icons/msg_handle.svg"));
    plugin
        .run_command(
            &handler_marker.command,
            &host.invocation(),
            handler_marker.argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().path(), gateway_path);

    // 3. DocumentIndexer publishes `msg-send#PlaceOrder` and `msg-handler#PlaceOrder`.
    let gw_edges = plugin.index(&IndexDocument {
        path: gateway_path.into(),
        text: gateway_src.into(),
        symbols: vec![],
    });
    assert!(gw_edges.definitions.iter().any(|a| a.key == "msg-send#PlaceOrder"));

    let ord_edges = plugin.index(&IndexDocument {
        path: order_path.into(),
        text: order_src.into(),
        symbols: vec![],
    });
    assert!(ord_edges.definitions.iter().any(|a| a.key == "msg-handler#PlaceOrder"));
}

#[test]
fn actor_overview_tool_window_hierarchy_sharding_and_protocols() {
    let host = MockHost::install().with_capabilities(&["project.read"]);
    host.set_project_root(Some("/proj"));

    let conf_path = "/proj/src/main/resources/application.conf";
    let conf_src = r#"player-dispatcher {
  type = Dispatcher
  executor = "fork-join-executor"
}
"#;

    let supervisor_path = "/proj/src/main/kotlin/com/acme/SupervisorActor.kt";
    let supervisor_src = r#"package com.acme

import org.apache.pekko.actor.{AbstractActor, ActorSystem, Props}

class SupervisorActor : AbstractActor() {
    companion object {
        fun props(): Props = Props.create(SupervisorActor::class.java)
    }

    override fun createReceive(): Receive {
        context.actorOf(WorkerActor.props(), "worker-1")
        return receiveBuilder().build()
    }
}

class WorkerActor : AbstractActor() {
    companion object {
        fun props(): Props = Props.create(WorkerActor::class.java)
    }

    override fun createReceive(): Receive = idle()

    private fun idle(): Receive = receiveBuilder()
        .match(DoWork::class.java) { _ ->
            sender.tell(WorkDone(), self)
        }
        .build()
}

fun bootAll(system: ActorSystem) {
    system.actorOf(SupervisorActor.props(), "supervisor")
}
"#;

    let sharding_path = "/proj/src/main/kotlin/com/acme/PlayerSharding.kt";
    let sharding_src = r#"package com.acme

import org.apache.pekko.actor.{AbstractActor, ActorSystem, Props}
import org.apache.pekko.cluster.sharding.ClusterSharding

object KeepAlive

class PlayerActor : ShardManagedActor() {
    companion object {
        fun props(): Props = Props.create(PlayerActor::class.java)
            .withDispatcher("player-dispatcher")
    }

    override fun createReceive(): Receive = receiveBuilder()
        .matchEquals(KeepAlive) { }
        .build()
}

class InventoryActor : ShardManagedActor() {
    override fun createReceive(): Receive = receiveBuilder().build()
}

fun startSharding(system: ActorSystem) {
    ClusterSharding.get(system).start("Player", PlayerActor.props(), settings, extractor)
    val playerRegion = ClusterSharding.get(system).shardRegion("Player")
    playerRegion.tell(KeepAlive, null)
}
"#;

    host.add_file(conf_path, conf_src);
    host.add_file(supervisor_path, supervisor_src);
    host.add_file(sharding_path, sharding_src);

    let mut plugin = AkkaPekkoPlugin::default();

    // 1. Initial render in Hierarchy mode shows Actor Hierarchy, Cluster Sharding, and status summary.
    let view = plugin.render("actors", None, &host.invocation()).unwrap();
    assert_eq!(
        view.status.as_deref(),
        Some("4 Actors · 0 Persistent · 1 ShardRegions")
    );
    let Body::Tree(items) = view.body else {
        panic!("expected tree body");
    };
    assert!(items.iter().any(|i| i.key == "group:hierarchy" && i.label == "Actor Hierarchy" && i.icon.as_deref() == Some("hierarchy")));
    assert!(items.iter().any(|i| i.key == "group:sharding" && i.label == "Cluster Sharding" && i.icon.as_deref() == Some("layers")));
    assert!(items.iter().any(|i| i.label == "SupervisorActor" && i.icon.as_deref() == Some("toolwindow-services")));
    assert!(items.iter().any(|i| {
        i.label == "PlayerActor"
            && !i.expandable
            && i.parent.as_deref() == Some("group:sharding")
            && i.icon.as_deref() == Some("class")
    }));
    assert!(items.iter().any(|i| i.label == "InventoryActor" && !i.expandable && i.icon.as_deref() == Some("class") && i.detail.as_deref().unwrap_or("").contains("ShardManagedActor")));

    // 2. Clicking a Shard Actor (`PlayerActor` / `InventoryActor`) or parent Actor (`SupervisorActor`) jumps directly to class.
    let player_key = items.iter().find(|i| i.label == "PlayerActor").unwrap().key.clone();
    plugin.handle("actors", ViewEvent::Activate(player_key), &host.invocation()).unwrap();
    assert_eq!(host.opened_locations().last().unwrap().0, sharding_path);

    let inv_key = items.iter().find(|i| i.label == "InventoryActor").unwrap().key.clone();
    plugin.handle("actors", ViewEvent::Activate(inv_key), &host.invocation()).unwrap();
    assert_eq!(host.opened_locations().last().unwrap().0, sharding_path);

    let sup_key = items.iter().find(|i| i.label == "SupervisorActor").unwrap().key.clone();
    plugin.handle("actors", ViewEvent::Select(sup_key.clone()), &host.invocation()).unwrap();
    assert_eq!(host.opened_locations().last().unwrap().0, supervisor_path);

    // 3. Expand `SupervisorActor` -> shows child `WorkerActor` as a direct leaf node, no Dispatchers/Handles clutter.
    plugin.handle("actors", ViewEvent::Expand(sup_key.clone()), &host.invocation()).unwrap();
    let view3 = plugin.render("actors", None, &host.invocation()).unwrap();
    let Body::Tree(items3) = view3.body else { panic!() };
    let worker_node = items3
        .iter()
        .find(|i| i.parent.as_deref() == Some(&sup_key) && i.label == "WorkerActor")
        .expect("WorkerActor child");
    assert!(!worker_node.expandable);
    let worker_key = worker_node.key.clone();
    plugin.handle("actors", ViewEvent::Activate(worker_key), &host.invocation()).unwrap();
    assert_eq!(host.opened_locations().last().unwrap().0, supervisor_path);

    // 4. Toggle to Flat mode and refresh.
    plugin.handle("actors", ViewEvent::Button("toggle-mode".into()), &host.invocation()).unwrap();
    let flat_view = plugin.render("actors", None, &host.invocation()).unwrap();
    let Body::Tree(flat_items) = flat_view.body else { panic!() };
    assert!(flat_items.iter().all(|i| !i.key.starts_with("group:")));
    assert!(flat_items.iter().any(|i| i.label == "InventoryActor"));
}

#[test]
fn cluster_singleton_manager_proxy_and_overview() {
    let host = MockHost::install().with_capabilities(&["project.read"]);
    host.set_project_root(Some("/proj"));

    let singleton_path = "/proj/src/main/kotlin/com/acme/GlobalClockActor.kt";
    let singleton_src = r#"package com.acme

import org.apache.pekko.actor.{AbstractActor, ActorSystem, PoisonPill, Props}
import org.apache.pekko.cluster.singleton.{ClusterSingletonManager, ClusterSingletonProxy}

class GlobalClockActor : AbstractActor() {
    companion object {
        fun props(): Props = Props.create(GlobalClockActor::class.java)
    }

    override fun createReceive(): Receive = receiveBuilder().build()
}

fun startSingleton(system: ActorSystem) {
    system.actorOf(
        ClusterSingletonManager.props(GlobalClockActor.props(), PoisonPill.getInstance(), settings),
        "globalClock"
    )
    system.actorOf(
        ClusterSingletonProxy.props("/user/globalClock", proxySettings),
        "globalClockProxy"
    )
}
"#;
    host.add_file(singleton_path, singleton_src);

    let mut plugin = AkkaPekkoPlugin::default();
    let view = plugin.render("actors", None, &host.invocation()).unwrap();
    assert_eq!(
        view.status.as_deref(),
        Some("1 Actors · 0 Persistent · 0 ShardRegions · 1 Singletons")
    );
    let Body::Tree(items) = view.body else { panic!() };
    assert!(items.iter().any(|i| i.key == "group:singletons" && i.label == "Cluster Singletons" && i.icon.as_deref() == Some("pin")));
    let s_item = items
        .iter()
        .find(|i| {
            i.label == "GlobalClockActor"
                && i.parent.as_deref() == Some("group:singletons")
                && i.detail.as_deref().unwrap_or("").contains("globalClock")
        })
        .expect("Singleton node");
    assert_eq!(s_item.icon.as_deref(), Some("class"));
    let skey = s_item.key.clone();

    // Clicking Singleton Actor (`GlobalClockActor`) jumps directly to its class definition (line 5).
    plugin.handle("actors", ViewEvent::Select(skey.clone()), &host.invocation()).unwrap();
    assert_eq!(host.opened_locations().last().unwrap().0, singleton_path);
    assert_eq!(host.opened_locations().last().unwrap().1, 5);

    plugin.handle("actors", ViewEvent::Expand(skey.clone()), &host.invocation()).unwrap();
    let view2 = plugin.render("actors", None, &host.invocation()).unwrap();
    let Body::Tree(items2) = view2.body else { panic!() };
    let proxy_item = items2
        .iter()
        .find(|i| i.parent.as_deref() == Some(&skey) && i.label == "globalClockProxy")
        .expect("linked proxy node");
    assert_eq!(proxy_item.icon.as_deref(), Some("external-link"));
    plugin.handle("actors", ViewEvent::Activate(proxy_item.key.clone()), &host.invocation()).unwrap();
    assert_eq!(host.opened_locations().last().unwrap().0, singleton_path);
    assert_eq!(host.opened_locations().last().unwrap().1, 18);
}

#[test]
fn event_stream_bidirectional_gutter_and_overview() {
    let host = MockHost::install().with_capabilities(&["project.read"]);
    host.set_project_root(Some("/proj"));

    let pub_path = "/proj/src/main/java/com/acme/OrderService.java";
    let pub_src = r#"package com.acme;
import akka.actor.ActorSystem;

public class OrderService {
    public void emit(ActorSystem system) {
        system.eventStream().publish(new OrderPaid("100"));
    }
}
"#;

    let sub_path = "/proj/src/main/kotlin/com/acme/AuditActor.kt";
    let sub_src = r#"package com.acme

import akka.actor.AbstractActor

class AuditActor : AbstractActor() {
    override fun preStart() {
        context.system.eventStream.subscribe(self, OrderPaid::class.java)
    }

    override fun createReceive(): Receive = receiveBuilder()
        .match(OrderPaid::class.java) { _ -> }
        .build()
}
"#;

    host.add_file(pub_path, pub_src);
    host.add_file(sub_path, sub_src);
    host.on_search(move |query, _limit| {
        assert_eq!(query.pattern, "OrderPaid");
        Ok(openidea_plugin::TextSearch {
            matches: vec![
                openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: pub_path.into(),
                        range: Range::new(Position::new(5, 41), Position::new(5, 50)),
                    },
                    line: "        system.eventStream().publish(new OrderPaid(\"100\"));".into(),
                },
                openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: sub_path.into(),
                        range: Range::new(Position::new(6, 51), Position::new(6, 60)),
                    },
                    line: "        context.system.eventStream.subscribe(self, OrderPaid::class.java)".into(),
                },
            ],
            limit_hit: false,
        })
    });

    let mut plugin = AkkaPekkoPlugin::default();

    // 1. Publish gutter jumps to AuditActor subscriber/handler (chooser or direct if 2 in same file).
    let pub_markers = plugin.gutter_actions(&FeatureDocument {
        path: pub_path.into(),
        language: "java".into(),
        version: 1,
        text: pub_src.into(),
    });
    let pub_marker = pub_markers
        .iter()
        .find(|m| m.tooltip.contains("Publishes `OrderPaid`"))
        .expect("publish gutter");
    assert_eq!(pub_marker.icon.as_deref(), Some("icons/event_publish.svg"));
    host.answer_next_prompt(Some(&["1"]));
    plugin
        .run_command(
            &pub_marker.command,
            &host.invocation(),
            pub_marker.argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().path(), sub_path);

    // 2. Subscribe gutter jumps back to OrderService publish site.
    let sub_markers = plugin.gutter_actions(&FeatureDocument {
        path: sub_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: sub_src.into(),
    });
    let sub_marker = sub_markers
        .iter()
        .find(|m| m.tooltip.contains("Subscribes `OrderPaid`"))
        .expect("subscribe gutter");
    assert_eq!(sub_marker.icon.as_deref(), Some("icons/event_subscribe.svg"));
    plugin
        .run_command(
            &sub_marker.command,
            &host.invocation(),
            sub_marker.argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().path(), pub_path);

    // 3. Tool Window shows EventStream / EventBus group and expands pub/sub nodes.
    let view = plugin.render("actors", None, &host.invocation()).unwrap();
    let Body::Tree(items) = view.body else { panic!() };
    assert!(items.iter().any(|i| i.key == "group:events" && i.label == "EventStream / EventBus" && i.icon.as_deref() == Some("bell")));
    let ev_item = items.iter().find(|i| i.label == "OrderPaid").unwrap();
    assert_eq!(ev_item.icon.as_deref(), Some("db-trigger"));
    assert_eq!(ev_item.detail.as_deref(), Some("1 pub · 1 sub"));
    let ev_key = ev_item.key.clone();
    plugin.handle("actors", ViewEvent::Expand(ev_key.clone()), &host.invocation()).unwrap();
    let view2 = plugin.render("actors", None, &host.invocation()).unwrap();
    let Body::Tree(items2) = view2.body else { panic!() };
    assert!(items2.iter().any(|i| i.parent.as_deref() == Some(&ev_key) && i.label == "Pub: OrderService.java" && i.icon.as_deref() == Some("arrow-right")));
    assert!(items2.iter().any(|i| i.parent.as_deref() == Some(&ev_key) && i.label == "Sub: AuditActor" && i.icon.as_deref() == Some("arrow-left")));
}

#[test]
fn actor_overview_subproject_scope_switching() {
    let host = MockHost::install().with_capabilities(&["project.read"]);
    host.set_project_root(Some("/proj"));

    host.add_file("/proj/home/build.gradle.kts", "");
    host.add_file("/proj/battle/build.gradle.kts", "");

    let home_actor_path = "/proj/home/src/main/kotlin/com/acme/HomeActor.kt";
    let home_actor_src = r#"package com.acme
import org.apache.pekko.actor.AbstractActor
class HomeActor : AbstractActor() {
    override fun createReceive(): Receive = receiveBuilder().build()
}
"#;
    let battle_actor_path = "/proj/battle/src/main/kotlin/com/acme/BattleActor.kt";
    let battle_actor_src = r#"package com.acme
import org.apache.pekko.actor.AbstractActor
class BattleActor : AbstractActor() {
    override fun createReceive(): Receive = receiveBuilder().build()
}
"#;

    host.add_file(home_actor_path, home_actor_src);
    host.add_file(battle_actor_path, battle_actor_src);
    host.open_editor(home_actor_path, "kotlin", home_actor_src, &[]);

    let mut plugin = AkkaPekkoPlugin::default();

    // 1. Default `Current File Module` auto-scopes to `home` (`HomeActor` only).
    let view_cur = plugin.render("actors", None, &host.invocation()).unwrap();
    assert!(view_cur.toolbar.iter().any(|b| b.id == "scope" && b.label == "Scope: home (Auto)"));
    let Body::Tree(cur_items) = view_cur.body else { panic!() };
    assert!(cur_items.iter().any(|i| i.label == "HomeActor"));
    assert!(!cur_items.iter().any(|i| i.label == "BattleActor"));

    // 2. Switch active editor to `BattleActor.kt` -> auto-scopes to `battle` (`BattleActor` only).
    host.open_editor(battle_actor_path, "kotlin", battle_actor_src, &[]);
    let view_auto_bat = plugin.render("actors", None, &host.invocation()).unwrap();
    assert!(view_auto_bat.toolbar.iter().any(|b| b.id == "scope" && b.label == "Scope: battle (Auto)"));
    let Body::Tree(auto_bat_items) = view_auto_bat.body else { panic!() };
    assert!(!auto_bat_items.iter().any(|i| i.label == "HomeActor"));
    assert!(auto_bat_items.iter().any(|i| i.label == "BattleActor"));

    // 3. Switch Scope explicitly to `All Project` -> shows both `HomeActor` and `BattleActor`.
    host.answer_next_prompt(Some(&["all"]));
    plugin
        .handle("actors", ViewEvent::Button("scope".into()), &host.invocation())
        .unwrap();
    let view_all = plugin.render("actors", None, &host.invocation()).unwrap();
    assert!(view_all.toolbar.iter().any(|b| b.id == "scope" && b.label == "Scope: All"));
    let Body::Tree(all_items) = view_all.body else { panic!() };
    assert!(all_items.iter().any(|i| i.label == "HomeActor"));
    assert!(all_items.iter().any(|i| i.label == "BattleActor"));

    // 4. Switch Scope explicitly to `home` -> shows `HomeActor` only.
    host.answer_next_prompt(Some(&["mod:home"]));
    plugin
        .handle("actors", ViewEvent::Button("scope".into()), &host.invocation())
        .unwrap();
    let view_home = plugin.render("actors", None, &host.invocation()).unwrap();
    assert!(view_home.toolbar.iter().any(|b| b.id == "scope" && b.label == "Scope: home"));
    let Body::Tree(home_items) = view_home.body else { panic!() };
    assert!(home_items.iter().any(|i| i.label == "HomeActor"));
    assert!(!home_items.iter().any(|i| i.label == "BattleActor"));
}

#[test]
fn overview_displays_code_and_hocon_routers_and_status_count() {
    let host = MockHost::install().with_capabilities(&["project.read"]);
    host.set_project_root(Some("/proj"));

    let conf_path = "/proj/src/main/resources/application.conf";
    let conf_src = r#"pekko.actor.deployment {
  /cfgRouter {
    router = round-robin-pool
    nr-of-instances = 4
  }
  /groupRouter {
    router = broadcast-group
  }
}
"#;

    let boot_path = "/proj/src/main/kotlin/com/acme/RouterBoot.kt";
    let boot_src = r#"package com.acme
import org.apache.pekko.actor.{AbstractActor, ActorSystem, Props}
import org.apache.pekko.routing.{FromConfig, ConsistentHashingPool}

class TaskWorker : AbstractActor() {
    companion object { fun props(): Props = Props.create(TaskWorker::class.java) }
    override fun createReceive(): Receive = receiveBuilder().build()
}

fun bootRouters(system: ActorSystem) {
    system.actorOf(FromConfig.getInstance().props(TaskWorker.props()), "cfgRouter")
    system.actorOf(ConsistentHashingPool(8).props(TaskWorker.props()), "hashRouter")
}
"#;

    host.add_file(conf_path, conf_src);
    host.add_file(boot_path, boot_src);

    let mut plugin = AkkaPekkoPlugin::default();
    let view = plugin.render("actors", None, &host.invocation()).unwrap();
    assert_eq!(
        view.status.as_deref(),
        Some("1 Actors · 0 Persistent · 0 ShardRegions · 3 Routers")
    );
    let Body::Tree(items) = view.body else { panic!() };
    assert!(items.iter().any(|i| i.key == "group:routers" && i.label == "Routers" && i.icon.as_deref() == Some("toolwindow-ports")));
    assert!(items.iter().any(|i| i.label == "cfgRouter" && i.detail.as_deref() == Some("FromConfig -> TaskWorker")));
    assert!(items.iter().any(|i| i.label == "hashRouter" && i.detail.as_deref() == Some("ConsistentHashingPool -> TaskWorker")));
    let conf_router = items
        .iter()
        .find(|i| i.label == "groupRouter" && i.detail.as_deref() == Some("broadcast-group (.conf)"))
        .expect("conf router node");
    plugin.handle("actors", ViewEvent::Activate(conf_router.key.clone()), &host.invocation()).unwrap();
    assert_eq!(host.opened_locations().last().unwrap().0, conf_path);
}

#[test]
fn edit_path_diagnostics_and_completion_never_run_text_search() {
    let host = MockHost::install().with_capabilities(&["project.read"]);
    host.set_project_root(Some("/proj"));

    let conf_path = "/proj/src/main/resources/application.conf";
    let conf_src = r#"my-disp {
  type = Dispatcher
  executor = "fork-join-executor"
}

pekko.actor.deployment {
  /w {
    dispatcher = my-disp
  }
}

pekko.actor.serialization-bindings {
  "com.acme.MissingMsg" = jackson-cbor
  "nl.pragmasoft.pekko.sensors.PekkoSensorsExtension" = jackson-cbor
}
"#;
    let plain_kt = "/proj/src/main/kotlin/com/acme/Plain.kt";
    let plain_src = "package com.acme\ndata class Plain(val id: String)\n";

    let pekko_kt = "/proj/src/main/kotlin/com/acme/HelperCaller.kt";
    let pekko_src = r#"package com.acme
import org.apache.pekko.actor.Props
object HelperCaller {
    fun build(): Props = ExternalHelper.props("worker", "missing-disp")
}
"#;

    host.add_file(conf_path, conf_src);
    host.add_file(plain_kt, plain_src);
    host.add_file(pekko_kt, pekko_src);
    host.set_symbols("/proj", vec![]);
    host.on_search(|query, _| {
        panic!("unexpected edit-path search_text call: {query:?}");
    });

    let mut plugin = AkkaPekkoPlugin::default();

    // 1. Plain JVM file returns immediately without hitting search_text.
    let plain_diags = plugin.diagnostics(&Document {
        path: plain_kt.into(),
        language: "kotlin".into(),
        version: 1,
        text: plain_src.into(),
    });
    assert!(plain_diags.is_empty());

    // 2. Helper caller in JVM file does not fall back to project-wide search_text.
    let _ = plugin.diagnostics(&Document {
        path: pekko_kt.into(),
        language: "kotlin".into(),
        version: 1,
        text: pekko_src.into(),
    });
    let _ = plugin.completion(
        &Document {
            path: pekko_kt.into(),
            language: "kotlin".into(),
            version: 1,
            text: pekko_src.into(),
        },
        Position::new(3, 10),
        None,
    );

    // 3. `.conf` file checks symbols only (without search_text) and ignores external library FQCNs.
    let conf_diags = plugin.diagnostics(&Document {
        path: conf_path.into(),
        language: "ini".into(),
        version: 1,
        text: conf_src.into(),
    });
    let unresolved: Vec<_> = conf_diags
        .iter()
        .filter(|d| d.code.as_deref() == Some(CODE_UNRESOLVED_HOCON_CLASS))
        .collect();
    assert_eq!(unresolved.len(), 1, "expected only MissingMsg flagged: {conf_diags:?}");
    assert!(unresolved[0].message.contains("MissingMsg"));
}

#[test]
fn overview_displays_actor_classes_for_sharding_and_singletons_without_project_enums() {
    let host = MockHost::install().with_capabilities(&["project.read"]);
    host.set_project_root(Some("/proj"));

    let path = "/proj/fc-world/src/main/kotlin/com/acme/ComWorld.kt";
    let src = r#"package com.acme
import org.apache.pekko.actor.{AbstractActor, ActorSystem, PoisonPill, Props}
import org.apache.pekko.cluster.singleton.{ClusterSingletonManager, ClusterSingletonProxy}

abstract class ShardManagedActor : AbstractActor()
class Worker : AbstractActor() {
    companion object { fun props(n: String): Props = Props.create(Worker::class.java) }
    override fun createReceive(): Receive = receiveBuilder().build()
}
class WorldActor : ShardManagedActor() {
    companion object { fun props(): Props = Props.create(WorldActor::class.java) }
    override fun preStart() { context.actorOf(Worker.props("db")) }
    override fun createReceive(): Receive = receiveBuilder().build()
}
class AlliCoordinatorActor : AbstractActor() {
    companion object { fun props(): Props = Props.create(AlliCoordinatorActor::class.java) }
    override fun createReceive(): Receive = receiveBuilder().build()
}
class MetricsActor : AbstractActor() {
    override fun createReceive(): Receive = receiveBuilder().build()
}
fun boot(actorSystem: ActorSystem) {
    startShardRegion(SlotEntityType.WORLD, WorldActor.props(), 1, 0.1)
    val playerProxy = shardRef(SlotEntityType.PLAYER)
    val alliCoordinatorManager = actorSystem.actorOf(
        ClusterSingletonManager.props(AlliCoordinatorActor.props(), PoisonPill.getInstance(), mgrSettings),
        AlliCoordinatorRef.MANAGER_NAME,
    )
    val alliCoordinatorProxy = actorSystem.actorOf(
        ClusterSingletonProxy.props(AlliCoordinatorRef.MANAGER_PATH, proxySettings),
        AlliCoordinatorRef.PROXY_NAME,
    )
}
"#;
    host.add_file("/proj/fc-world/build.gradle.kts", "");
    host.add_file(path, src);
    host.open_editor(path, "kotlin", src, &[]);

    let mut plugin = AkkaPekkoPlugin::default();
    let view = plugin.render("actors", None, &host.invocation()).unwrap();
    let Body::Tree(items) = view.body else { panic!() };

    assert!(items.iter().any(|i| {
        i.parent.as_deref() == Some("group:sharding")
            && i.label == "WorldActor"
            && i.icon.as_deref() == Some("class")
    }));
    assert!(items.iter().any(|i| {
        i.parent.as_deref() == Some("group:singletons")
            && i.label == "AlliCoordinatorActor"
            && !i.expandable
            && i.icon.as_deref() == Some("class")
    }));
    assert!(items.iter().all(|i| {
        !i.label.contains("SlotEntityType") && !i.label.contains("AlliCoordinatorRef")
    }));
    assert!(items.iter().any(|i| i.key == "group:standalone" && i.label == "Other Actors" && i.icon.as_deref() == Some("list")));
}

fn apply_utf16_edits(text: &str, edits: &[openidea_plugin::TextEdit]) -> String {
    fn offset_of(text: &str, pos: Position) -> usize {
        let mut idx = 0usize;
        for (line, segment) in text.split_inclusive('\n').enumerate() {
            if line as u32 == pos.line {
                let mut col_u16 = 0u32;
                for (b, ch) in segment.char_indices() {
                    if col_u16 >= pos.character {
                        return idx + b;
                    }
                    col_u16 += ch.len_utf16() as u32;
                }
                return idx + segment.len();
            }
            idx += segment.len();
        }
        text.len()
    }

    let mut indexed: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| (offset_of(text, e.range.start), offset_of(text, e.range.end), e.text.as_str()))
        .collect();
    indexed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut out = text.to_owned();
    for (s, e, rep) in indexed {
        out.replace_range(s..e, rep);
    }
    out
}

#[test]
fn extract_reply_to_hoists_outside_block_callback_and_replaces_qualified_receiver() {
    let _host = MockHost::install();
    let mut plugin = AkkaPekkoPlugin::default();

    // 1. Block callback `{ getSender().tell(...); }`: `replyTo` must be hoisted BEFORE `CompletableFuture.supplyAsync`.
    let block_path = "/proj/src/main/java/com/acme/BlockActor.java";
    let block_src = r#"package com.acme;

import akka.actor.AbstractActor;
import java.util.concurrent.CompletableFuture;

public class BlockActor extends AbstractActor {
    @Override
    public Receive createReceive() {
        return receiveBuilder()
            .match(String.class, msg -> {
                CompletableFuture.supplyAsync(() -> msg).thenAccept(res -> {
                    getSender().tell(res, getSelf());
                });
            })
            .build();
    }
}
"#;
    let block_doc = Document {
        path: block_path.into(),
        language: "java".into(),
        version: 1,
        text: block_src.into(),
    };
    let diags = plugin.diagnostics(&block_doc);
    let cap_diag = diags
        .iter()
        .find(|d| d.code.as_deref() == Some(CODE_SENDER_IN_ASYNC))
        .expect("block callback sender diagnostic");
    let actions = plugin.code_actions(&block_doc, cap_diag.range);
    assert_eq!(actions.len(), 1);
    let edited_block = apply_utf16_edits(block_src, &actions[0].edits[0].1);

    let decl_pos = edited_block.find("final akka.actor.ActorRef replyTo = getSender();").expect("replyTo decl");
    let async_pos = edited_block.find("CompletableFuture.supplyAsync").expect("async call");
    assert!(decl_pos < async_pos, "replyTo must be hoisted before async call:\n{edited_block}");
    assert!(edited_block.contains("replyTo.tell(res, getSelf());"));
    assert!(!edited_block.contains("getSender().tell"));

    let rechecked_block = plugin.diagnostics(&Document {
        path: block_path.into(),
        language: "java".into(),
        version: 2,
        text: edited_block,
    });
    assert!(
        !rechecked_block.iter().any(|d| d.code.as_deref() == Some(CODE_SENDER_IN_ASYNC)),
        "expected 0 sender-in-async diagnostics after quick fix: {rechecked_block:?}"
    );

    // 2. Qualified sender receiver `this.getSender()` / `getContext().sender()`: replaces entire qualified expression.
    let qual_path = "/proj/src/main/java/com/acme/QualifiedActor.java";
    let qual_src = r#"package com.acme;

import akka.actor.AbstractActor;
import java.util.concurrent.CompletableFuture;

public class QualifiedActor extends AbstractActor {
    @Override
    public Receive createReceive() {
        return receiveBuilder()
            .match(String.class, msg -> {
                CompletableFuture.supplyAsync(() -> msg).thenAccept(res -> this.getSender().tell(res, getSelf()));
            })
            .build();
    }
}
"#;
    let qual_doc = Document {
        path: qual_path.into(),
        language: "java".into(),
        version: 1,
        text: qual_src.into(),
    };
    let q_diags = plugin.diagnostics(&qual_doc);
    let q_cap = q_diags
        .iter()
        .find(|d| d.code.as_deref() == Some(CODE_SENDER_IN_ASYNC))
        .expect("qualified sender diagnostic");
    let q_actions = plugin.code_actions(&qual_doc, q_cap.range);
    let edited_qual = apply_utf16_edits(qual_src, &q_actions[0].edits[0].1);

    assert!(edited_qual.contains("replyTo.tell(res, getSelf())"));
    assert!(!edited_qual.contains("this.replyTo"), "must replace `this.` too:\n{edited_qual}");
    assert!(!edited_qual.contains("this.getSender()"));
    let rechecked_qual = plugin.diagnostics(&Document {
        path: qual_path.into(),
        language: "java".into(),
        version: 2,
        text: edited_qual,
    });
    assert!(!rechecked_qual.iter().any(|d| d.code.as_deref() == Some(CODE_SENDER_IN_ASYNC)));
}

#[test]
fn overview_prefilters_large_project_via_search_text() {
    let host = MockHost::install();
    host.set_project_root(Some("/proj"));

    for i in 0..130 {
        host.add_file(
            &format!("/proj/src/main/java/com/acme/PlainDto{i}.java"),
            &format!("package com.acme;\npublic class PlainDto{i} {{ int id = {i}; }}\n"),
        );
    }

    let actor_path = "/proj/src/main/java/com/acme/BillingActor.java";
    let actor_src = r#"package com.acme;

import org.apache.pekko.actor.AbstractActor;

public class BillingActor extends AbstractActor {
    @Override
    public Receive createReceive() {
        return receiveBuilder().build();
    }
}
"#;
    host.add_file(actor_path, actor_src);

    let search_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let search_calls_ref = search_calls.clone();
    host.on_search(move |query, _limit| {
        assert!(query.regex, "overview prefilter must use regex search");
        search_calls_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(openidea_plugin::TextSearch {
            matches: vec![openidea_plugin::TextMatch {
                location: openidea_plugin::Location {
                    path: actor_path.into(),
                    range: Range::new(Position::new(4, 0), Position::new(4, 18)),
                },
                line: "public class BillingActor extends AbstractActor {".into(),
            }],
            limit_hit: false,
        })
    });

    let mut plugin = AkkaPekkoPlugin::default();
    let view = plugin
        .render("actors", None, &host.invocation())
        .expect("render actors view");

    assert_eq!(
        search_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "large project (>120 files) should prefilter via search_text once"
    );
    let Body::Tree(items) = view.body else {
        panic!("expected tree body");
    };
    assert!(
        items.iter().any(|i| i.label.contains("BillingActor")),
        "expected BillingActor in overview: {items:?}"
    );
    assert_eq!(view.status.as_deref(), Some("1 Actors · 0 Persistent · 0 ShardRegions"));
}

#[test]
fn indexing_fast_path_handles_plain_and_oversized_files() {
    let mut plugin = AkkaPekkoPlugin::default();

    let plain_edges = plugin.index(&IndexDocument {
        path: "/proj/src/main/java/com/acme/OrderDto.java".into(),
        text: "package com.acme;\npublic class OrderDto { public static final int V = 1; }\n".into(),
        symbols: vec![],
    });
    assert!(plain_edges.definitions.iter().any(|a| a.key == "class#OrderDto"));
    assert!(plain_edges.definitions.iter().any(|a| a.key == "class#com.acme.OrderDto"));
    assert!(plain_edges.references.is_empty());

    let mut huge_text = String::from("package com.acme;\npublic class GeneratedProto {\n");
    huge_text.push_str(&"// generated line\n".repeat(32_000));
    huge_text.push_str("}\n");
    assert!(huge_text.len() > 512 * 1024);

    let huge_edges = plugin.index(&IndexDocument {
        path: "/proj/src/main/java/com/acme/GeneratedProto.java".into(),
        text: huge_text,
        symbols: vec![openidea_plugin::indexing::Symbol {
            name: "GeneratedProto".into(),
            kind: "class".into(),
            container: Some("com.acme".into()),
            range: Range::new(Position::new(1, 13), Position::new(1, 27)),
        }],
    });
    assert!(huge_edges.definitions.iter().any(|a| a.key == "class#GeneratedProto"));
    assert!(huge_edges.definitions.iter().any(|a| a.key == "class#com.acme.GeneratedProto"));
}

#[test]
fn edit_path_reuses_parse_cache_and_skips_unrelated_files() {
    let _host = MockHost::install();
    let mut plugin = AkkaPekkoPlugin::default();

    let plain_doc = Document {
        path: "/proj/src/main/java/com/acme/OrderDto.java".into(),
        language: "java".into(),
        version: 1,
        text: "package com.acme;\npublic class OrderDto { private String id; }\n".into(),
    };
    let plain_feat = FeatureDocument {
        path: plain_doc.path.clone(),
        language: plain_doc.language.clone(),
        version: 1,
        text: plain_doc.text.clone(),
    };
    assert!(plugin.diagnostics(&plain_doc).is_empty());
    assert!(plugin.gutter_actions(&plain_feat).is_empty());
    assert!(plugin.code_actions(&plain_doc, Range::new(Position::new(1, 0), Position::new(1, 5))).is_empty());
    assert!(plugin.completion(&plain_doc, Position::new(1, 10), None).is_empty());
    assert!(plugin.definition(&plain_doc, Position::new(1, 13)).is_empty());
    assert_eq!(plugin.parse_cache_count(), 0, "unrelated files must skip parse_source");

    let actor_src = r#"package com.acme;
import org.apache.pekko.actor.AbstractActor;
public class CacheActor extends AbstractActor {
    @Override
    public Receive createReceive() {
        return receiveBuilder().build();
    }
}
"#;
    let actor_doc = Document {
        path: "/proj/src/main/java/com/acme/CacheActor.java".into(),
        language: "java".into(),
        version: 1,
        text: actor_src.into(),
    };
    let actor_feat = FeatureDocument {
        path: actor_doc.path.clone(),
        language: actor_doc.language.clone(),
        version: 1,
        text: actor_doc.text.clone(),
    };

    let _ = plugin.diagnostics(&actor_doc);
    let gutter = plugin.gutter_actions(&actor_feat);
    assert!(!gutter.is_empty());
    let _ = plugin.code_actions(&actor_doc, Range::new(Position::new(2, 0), Position::new(2, 10)));
    let _ = plugin.completion(&actor_doc, Position::new(4, 10), None);
    let _ = plugin.definition(&actor_doc, Position::new(2, 13));
    assert_eq!(
        plugin.parse_cache_count(),
        1,
        "five edit-path calls on unchanged document must parse only once"
    );

    let updated_doc = Document {
        version: 2,
        text: format!("{actor_src}\n// edited\n"),
        ..actor_doc
    };
    let _ = plugin.diagnostics(&updated_doc);
    assert_eq!(plugin.parse_cache_count(), 2, "edited document must invalidate cache entry");
}

#[test]
fn hocon_substitution_and_full_key_constant_dispatcher_gutter_navigation() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let shared_path = "/proj/fc-common/src/main/resources/shared.conf";
    let home_path = "/proj/fc-home/src/main/resources/home.conf";
    let disp_path = "/proj/fc-common/src/main/kotlin/top/sololab/fc/common/pekko/dispatcher.kt";
    let actor_path = "/proj/fc-home/src/main/kotlin/top/sololab/fc/home/actor/BattleTaskConsumeActor.kt";

    let shared_conf = r#"
pekko {
  actor {
    scriptd-dispatcher {
      type = Dispatcher
      executor = "fork-join-executor"
      fork-join-executor {
        parallelism-min = 1
        parallelism-max = 1
      }
      throughput = 1000
    }

    battle-task-consume {
      type = PinnedDispatcher
      executor = "thread-pool-executor"
      thread-pool-executor {
        fixed-pool-size = 1
      }
    }
  }
}
"#;

    let home_conf = r#"
pekko {
  actor {
    h-shard = ${pekko.sensors.fork-join-dispatcher}
    h-shard {
      fork-join-executor {
        parallelism-min = 2
      }
      throughput = 5
    }
  }
}
"#;

    let disp_kt = r#"package top.sololab.fc.common.pekko
const val BATTLE_TASK_CONSUME_DISPATCHER = "pekko.actor.battle-task-consume"
"#;

    let actor_kt = r#"package top.sololab.fc.home.actor
import org.apache.pekko.actor.AbstractActor
import org.apache.pekko.actor.Props
import top.sololab.fc.common.pekko.BATTLE_TASK_CONSUME_DISPATCHER

class BattleTaskConsumeActor : AbstractActor() {
    companion object {
        fun props(): Props = Props.create(BattleTaskConsumeActor::class.java) { BattleTaskConsumeActor() }
            .withDispatcher(BATTLE_TASK_CONSUME_DISPATCHER)
    }
    override fun createReceive(): Receive = receiveBuilder().build()
}
"#;

    host.add_file(shared_path, shared_conf);
    host.add_file(home_path, home_conf);
    host.add_file(disp_path, disp_kt);
    host.add_file(actor_path, actor_kt);

    let mut plugin = AkkaPekkoPlugin::default();

    let shared_markers = plugin.gutter_actions(&FeatureDocument {
        path: shared_path.into(),
        language: "hocon".into(),
        version: 1,
        text: shared_conf.into(),
    });
    assert!(shared_markers
        .iter()
        .any(|m| m.tooltip.contains("Dispatcher `scriptd-dispatcher`")));
    let battle_marker = shared_markers
        .iter()
        .find(|m| m.tooltip.contains("Dispatcher `battle-task-consume`"))
        .expect("battle-task-consume gutter marker");

    // `h-shard` defined via `${...}` + override block produces a single gutter marker on the block.
    let home_markers = plugin.gutter_actions(&FeatureDocument {
        path: home_path.into(),
        language: "hocon".into(),
        version: 1,
        text: home_conf.into(),
    });
    let h_shard_markers: Vec<_> = home_markers
        .iter()
        .filter(|m| m.tooltip.contains("Dispatcher `h-shard`"))
        .collect();
    assert_eq!(h_shard_markers.len(), 1);
    assert_eq!(h_shard_markers[0].line, 4);

    // Clicking `battle-task-consume` resolves `pekko.actor.battle-task-consume` constant -> BattleTaskConsumeActor.kt.
    host.on_search(move |query, _limit| {
        if query.pattern == "battle-task-consume" {
            Ok(openidea_plugin::TextSearch {
                matches: vec![openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: disp_path.into(),
                        range: Range::new(Position::new(1, 44), Position::new(1, 75)),
                    },
                    line: "const val BATTLE_TASK_CONSUME_DISPATCHER = \"pekko.actor.battle-task-consume\"".into(),
                }],
                limit_hit: false,
            })
        } else if query.pattern == "BATTLE_TASK_CONSUME_DISPATCHER" {
            Ok(openidea_plugin::TextSearch {
                matches: vec![openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: actor_path.into(),
                        range: Range::new(Position::new(8, 28), Position::new(8, 58)),
                    },
                    line: "            .withDispatcher(BATTLE_TASK_CONSUME_DISPATCHER)".into(),
                }],
                limit_hit: false,
            })
        } else {
            Ok(openidea_plugin::TextSearch::default())
        }
    });
    host.answer_next_prompt(Some(&["1"]));

    host.open_editor(shared_path, "hocon", shared_conf, &[]);
    plugin
        .run_command(
            &battle_marker.command,
            &host.invocation(),
            battle_marker.argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().path(), actor_path);
}

#[test]
fn kotlin_var_receive_state_and_late_init_become_navigation() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let player_path = "/proj/src/main/kotlin/PlayerActor.kt";
    let player_src = r#"package top.sololab.fc.home.actor.player
import org.apache.pekko.actor.AbstractActor

class PlayerActor : AbstractActor() {
    private val behUp = PlayerBehUp()
    private val behPending = PlayerBehPending()

    var state: Receive = behUp.beh

    fun enterPendingState() {
        state = behPending.beh
        context.become(state)
    }

    override fun createReceive(): Receive = state
}
"#;

    let channel_path = "/proj/src/main/kotlin/ChannelActor.kt";
    let channel_src = r#"package top.sololab.fc.gate.pekko.channel
import org.apache.pekko.actor.AbstractActor

class ChannelActor : AbstractActor() {
    private var currentReceive: Receive
    private var currentState: Int = 0

    init {
        currentReceive = receiveBuilder().build()
    }

    private fun chgState() {
        context.become(currentReceive)
    }

    override fun createReceive(): Receive = currentReceive
}
"#;

    host.add_file(player_path, player_src);
    host.add_file(channel_path, channel_src);
    host.open_editor(player_path, "kotlin", player_src, &[]);

    let mut plugin = AkkaPekkoPlugin::default();

    // 1. `PlayerActor`: `context.become(state)` -> jumps to `var state: Receive = behUp.beh`.
    let player_markers = plugin.gutter_actions(&FeatureDocument {
        path: player_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: player_src.into(),
    });
    let become_state = player_markers
        .iter()
        .find(|m| m.tooltip.contains("Transition `become(state)`"))
        .expect("become(state) gutter marker");
    plugin
        .run_command(
            &become_state.command,
            &host.invocation(),
            become_state.argument.as_deref(),
        )
        .unwrap();
    let editor = host.invocation().editor().unwrap();
    assert_eq!(editor.path(), player_path);
    assert_eq!(editor.selections().unwrap()[0].start.line, 7);

    // Go to definition on `state` inside `context.become(state)`.
    let state_col = player_src.lines().nth(11).unwrap().find("state)").unwrap() as u32;
    let defs = plugin.definition(
        &Document {
            path: player_path.into(),
            language: "kotlin".into(),
            version: 1,
            text: player_src.into(),
        },
        Position::new(11, state_col + 1),
    );
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].range.start.line, 7);

    // 2. `ChannelActor`: `private var currentReceive: Receive` without `= ...` does not leak to next property.
    host.open_editor(channel_path, "kotlin", channel_src, &[]);
    let channel_markers = plugin.gutter_actions(&FeatureDocument {
        path: channel_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: channel_src.into(),
    });
    let become_cur = channel_markers
        .iter()
        .find(|m| m.tooltip.contains("Transition `become(currentReceive)`"))
        .expect("become(currentReceive) gutter marker");
    plugin
        .run_command(
            &become_cur.command,
            &host.invocation(),
            become_cur.argument.as_deref(),
        )
        .unwrap();
    let ch_editor = host.invocation().editor().unwrap();
    assert_eq!(ch_editor.path(), channel_path);
    assert_eq!(ch_editor.selections().unwrap()[0].start.line, 4);
}

#[test]
fn actor_ref_declarations_get_actor_gutter_and_navigate_to_usages() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let home_path = "/proj/fc-home/src/main/kotlin/ComPekko4Home.kt";
    let gate_path = "/proj/fc-gate/src/main/kotlin/ComPekko4Gate.kt";
    let player_path = "/proj/fc-home/src/main/kotlin/PlayerActor.kt";
    let invoker_path = "/proj/fc-home/src/main/kotlin/TellHomeInvoker.kt";
    let channel_path = "/proj/fc-gate/src/main/kotlin/ChannelActor.kt";

    let home_src = r#"package top.sololab.fc.home.actor
import org.apache.pekko.actor.ActorRef
import org.apache.pekko.actor.ActorSystem

data class HolderParam(val actor: ActorRef)

class ComPekko4Home {
    lateinit var playerShardRegionProxy: ActorRef
    lateinit var worldShardRegionProxy: ActorRef
    private var hostedShardRegions: List<ActorRef> = emptyList()
    private val directWorker: ActorRef = context.actorOf(PlayerActor.props(), "w")

    fun initPekkoActors(actorSystem: ActorSystem) {
        playerShardRegionProxy = startShardRegion(PlayerActor.props())
        worldShardRegionProxy = shardRef()
    }
}
"#;
    let player_src = r#"package top.sololab.fc.home.actor
import org.apache.pekko.actor.AbstractActor
import org.apache.pekko.actor.Props

class PlayerActor : AbstractActor() {
    companion object {
        fun props(): Props = Props.create(PlayerActor::class.java) { PlayerActor() }
    }
    override fun createReceive(): Receive = receiveBuilder().build()
}
"#;
    let invoker_src = r#"package top.sololab.fc.home.remote
import org.apache.pekko.actor.ActorRef
import top.sololab.fc.home.actor.ComPekko4Home

class TellHomeInvoker(private val comPekko4Home: ComPekko4Home) {
    fun send(msg: Any) {
        comPekko4Home.playerShardRegionProxy.tell(msg, ActorRef.noSender())
    }
}
"#;
    let gate_src = r#"package top.sololab.fc.gate.pekko
import org.apache.pekko.actor.ActorRef

class ComPekko4Gate {
    lateinit var playerShardRegionProxy: ActorRef
}
"#;
    let channel_src = r#"package top.sololab.fc.gate.pekko
class ChannelActor(private val comPekko4Gate: ComPekko4Gate) {
    fun forward(msg: Any) {
        comPekko4Gate.playerShardRegionProxy.tell(msg, null)
    }
}
"#;

    host.add_file(home_path, home_src);
    host.add_file(player_path, player_src);
    host.add_file(invoker_path, invoker_src);
    host.add_file(gate_path, gate_src);
    host.add_file(channel_path, channel_src);

    let mut plugin = AkkaPekkoPlugin::default();
    let markers = plugin.gutter_actions(&FeatureDocument {
        path: home_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: home_src.into(),
    });

    // Only `playerShardRegionProxy`, `worldShardRegionProxy`, and `directWorker` get Actor gutters (not `HolderParam` or `List<ActorRef>`).
    let actor_ref_markers: Vec<_> = markers
        .iter()
        .filter(|m| m.command == openidea_akka_pekko_plugin::navigation::CMD_SHOW_ACTOR_REF_USAGES)
        .collect();
    assert_eq!(actor_ref_markers.len(), 3);
    assert!(actor_ref_markers.iter().all(|m| m.icon.as_deref() == Some("icons/actor.svg")));

    let player_ref_marker = actor_ref_markers
        .iter()
        .find(|m| m.tooltip.contains("playerShardRegionProxy"))
        .expect("playerShardRegionProxy gutter");
    let world_ref_marker = actor_ref_markers
        .iter()
        .find(|m| m.tooltip.contains("worldShardRegionProxy"))
        .expect("worldShardRegionProxy gutter");
    let direct_marker = actor_ref_markers
        .iter()
        .find(|m| m.tooltip.contains("directWorker"))
        .expect("directWorker gutter");

    host.on_search(move |query, _limit| {
        if query.pattern == "PlayerActor" {
            Ok(openidea_plugin::TextSearch {
                matches: vec![openidea_plugin::TextMatch {
                    location: openidea_plugin::Location {
                        path: player_path.into(),
                        range: Range::new(Position::new(4, 6), Position::new(4, 17)),
                    },
                    line: "class PlayerActor : AbstractActor() {".into(),
                }],
                limit_hit: false,
            })
        } else {
            Ok(openidea_plugin::TextSearch::default())
        }
    });

    // 1. `worldShardRegionProxy` has a single assignment -> jumps directly without picker.
    host.open_editor(home_path, "kotlin", home_src, &[]);
    plugin
        .run_command(
            &world_ref_marker.command,
            &host.invocation(),
            world_ref_marker.argument.as_deref(),
        )
        .unwrap();
    let w_editor = host.invocation().editor().unwrap();
    assert_eq!(w_editor.path(), home_path);
    assert_eq!(w_editor.selections().unwrap()[0].start.line, 14);

    // 2. `directWorker` has inline initializer -> jumps directly to `PlayerActor`.
    host.open_editor(home_path, "kotlin", home_src, &[]);
    plugin
        .run_command(
            &direct_marker.command,
            &host.invocation(),
            direct_marker.argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().path(), player_path);

    // 3. `playerShardRegionProxy` offers only `[Actor] PlayerActor` and assignment in `ComPekko4Home.kt`.
    host.open_editor(home_path, "kotlin", home_src, &[]);
    for (idx, expected_path) in [("0", player_path), ("1", home_path)] {
        host.answer_next_prompt(Some(&[idx]));
        plugin
            .run_command(
                &player_ref_marker.command,
                &host.invocation(),
                player_ref_marker.argument.as_deref(),
            )
            .unwrap();
        assert_eq!(host.invocation().editor().unwrap().path(), expected_path);
    }
    host.answer_next_prompt(Some(&["2"]));
    assert!(
        plugin
            .run_command(
                &player_ref_marker.command,
                &host.invocation(),
                player_ref_marker.argument.as_deref(),
            )
            .is_err()
    );
}

#[test]
fn actor_ref_gutter_scopes_assignments_to_declaring_owner_and_receiver() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let multi_path = "/proj/src/main/kotlin/TwoWorkers.kt";
    let multi_src = r#"package com.acme
import org.apache.pekko.actor.ActorRef
import org.apache.pekko.actor.ActorSystem

class FirstWorker {
    lateinit var ref: ActorRef

    fun assignSecond(second: SecondWorker, target: ActorRef) {
        second.ref = target
    }
}

class SecondWorker {
    lateinit var ref: ActorRef

    fun init(target: ActorRef) {
        ref = target
    }
}

class BothAssignedFirst {
    lateinit var ref: ActorRef
    fun init(a: ActorRef) {
        ref = a
    }
}

class BothAssignedSecond {
    lateinit var ref: ActorRef
    fun init(b: ActorRef) {
        ref = b
    }
}
"#;
    host.add_file(multi_path, multi_src);
    let mut plugin = AkkaPekkoPlugin::default();

    let markers = plugin.gutter_actions(&FeatureDocument {
        path: multi_path.into(),
        language: "kotlin".into(),
        version: 1,
        text: multi_src.into(),
    });
    let ref_markers: Vec<_> = markers
        .iter()
        .filter(|m| m.command == openidea_akka_pekko_plugin::navigation::CMD_SHOW_ACTOR_REF_USAGES)
        .collect();
    assert_eq!(ref_markers.len(), 4);

    let first_marker = ref_markers
        .iter()
        .find(|m| m.line == 5)
        .expect("FirstWorker.ref marker");
    let second_marker = ref_markers
        .iter()
        .find(|m| m.line == 13)
        .expect("SecondWorker.ref marker");
    let both_first_marker = ref_markers
        .iter()
        .find(|m| m.line == 21)
        .expect("BothAssignedFirst.ref marker");

    // 1. Clicking FirstWorker.ref must NOT jump to SecondWorker's `ref = target` or `second.ref = target`.
    host.open_editor(multi_path, "kotlin", multi_src, &[]);
    plugin
        .run_command(
            &first_marker.command,
            &host.invocation(),
            first_marker.argument.as_deref(),
        )
        .unwrap();
    assert!(host.invocation().editor().unwrap().selections().unwrap().is_empty());
    assert!(
        host.notifications()
            .iter()
            .any(|n| n.body.contains("No assignment or Actor class found for `ref`"))
    );

    // 2. Clicking SecondWorker.ref offers both `second.ref = target` (line 8, typed as SecondWorker)
    //    and `ref = target` (line 16, inside SecondWorker), and excludes FirstWorker.
    for (idx, expected_line) in [("0", 8u32), ("1", 16u32)] {
        host.open_editor(multi_path, "kotlin", multi_src, &[]);
        host.answer_next_prompt(Some(&[idx]));
        plugin
            .run_command(
                &second_marker.command,
                &host.invocation(),
                second_marker.argument.as_deref(),
            )
            .unwrap();
        assert_eq!(
            host.invocation().editor().unwrap().selections().unwrap()[0].start.line,
            expected_line
        );
    }

    // 3. When both BothAssignedFirst and BothAssignedSecond assign `ref`, BothAssignedFirst.ref jumps directly
    //    to line 23 without opening a picker containing BothAssignedSecond's assignment.
    let picks_before = host.pick_at_calls().len();
    host.open_editor(multi_path, "kotlin", multi_src, &[]);
    plugin
        .run_command(
            &both_first_marker.command,
            &host.invocation(),
            both_first_marker.argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().selections().unwrap()[0].start.line, 23);
    assert_eq!(host.pick_at_calls().len(), picks_before);
}

#[test]
fn actor_ref_gutter_ignores_shadowing_local_var_and_keeps_explicit_this() {
    let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
    host.set_project_root(Some("/proj"));

    let path = "/proj/src/main/kotlin/ShadowedWorker.kt";
    let src = r#"package com.acme
import org.apache.pekko.actor.ActorRef

class ShadowedOnlyWorker {
    lateinit var ref: ActorRef

    fun shadowLocal(first: ActorRef, second: ActorRef) {
        var ref = first
        ref = second
    }

    fun shadowParam(ref: ActorRef, other: ActorRef) {
        ref = other
    }
}

class ShadowedPlusThisWorker {
    lateinit var ref: ActorRef

    fun shadowThenThis(first: ActorRef, second: ActorRef) {
        var ref = first
        ref = second
        this.ref = first
    }
}

class ShadowedInOneMethodRealInAnother {
    lateinit var ref: ActorRef

    fun localOnly(first: ActorRef, second: ActorRef) {
        var ref = first
        ref = second
    }

    fun realInit(real: ActorRef) {
        ref = real
    }
}
"#;
    host.add_file(path, src);
    let mut plugin = AkkaPekkoPlugin::default();

    let markers = plugin.gutter_actions(&FeatureDocument {
        path: path.into(),
        language: "kotlin".into(),
        version: 1,
        text: src.into(),
    });
    let ref_markers: Vec<_> = markers
        .iter()
        .filter(|m| m.command == openidea_akka_pekko_plugin::navigation::CMD_SHOW_ACTOR_REF_USAGES)
        .collect();
    assert_eq!(ref_markers.len(), 3);

    // 1. Local `var ref = first; ref = second` and parameter `ref: ActorRef` must NOT match.
    host.open_editor(path, "kotlin", src, &[]);
    plugin
        .run_command(
            &ref_markers[0].command,
            &host.invocation(),
            ref_markers[0].argument.as_deref(),
        )
        .unwrap();
    assert!(host.invocation().editor().unwrap().selections().unwrap().is_empty());

    // 2. Explicit `this.ref = first` still resolves even when local `var ref` shadows `ref`.
    host.open_editor(path, "kotlin", src, &[]);
    plugin
        .run_command(
            &ref_markers[1].command,
            &host.invocation(),
            ref_markers[1].argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().selections().unwrap()[0].start.line, 22);

    // 3. Shadowing local `var ref` in `localOnly` pops at `}`, so `ref = real` in `realInit` still resolves.
    host.open_editor(path, "kotlin", src, &[]);
    plugin
        .run_command(
            &ref_markers[2].command,
            &host.invocation(),
            ref_markers[2].argument.as_deref(),
        )
        .unwrap();
    assert_eq!(host.invocation().editor().unwrap().selections().unwrap()[0].start.line, 35);
}
