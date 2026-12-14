//! Background document indexer publishing Actor/Type definitions, Props references, and HOCON edges.

use crate::hocon::{is_hocon_document, parse_hocon};
use crate::navigation::is_type_symbol_kind;
use crate::parser::{
    EventOpKind, SourceLang, might_contain_akka_or_hocon, parse_source, parse_types_only,
};
use openidea_plugin::indexing::{Anchor, Document, Edges};

/// Maximum file size (512 KiB) for full source/HOCON parsing during background indexing.
const MAX_INDEX_FILE_BYTES: usize = 512 * 1024;

pub fn index_document(doc: &Document) -> Edges {
    if is_hocon_document(&doc.path, "") {
        if doc.text.len() > MAX_INDEX_FILE_BYTES {
            return Edges::default();
        }
        return index_hocon_document(doc);
    }

    let Some(lang) = SourceLang::from_path(&doc.path) else {
        return Edges::default();
    };

    if doc.text.len() > MAX_INDEX_FILE_BYTES {
        return edges_from_host_symbols(doc);
    }

    if !might_contain_akka_or_hocon(&doc.text) {
        let mut edges = Edges::default();
        for decl in parse_types_only(&doc.text, lang) {
            edges.definitions.push(Anchor {
                key: format!("class#{}", decl.name),
                range: decl.name_range,
            });
            if decl.fqn != decl.name {
                edges.definitions.push(Anchor {
                    key: format!("class#{}", decl.fqn),
                    range: decl.name_range,
                });
            }
        }
        return edges;
    }

    let parsed = parse_source(&doc.text, lang);
    let mut edges = Edges::default();

    for decl in &parsed.all_types {
        edges.definitions.push(Anchor {
            key: format!("class#{}", decl.name),
            range: decl.name_range,
        });
        if decl.fqn != decl.name {
            edges.definitions.push(Anchor {
                key: format!("class#{}", decl.fqn),
                range: decl.name_range,
            });
        }
    }

    for actor in &parsed.actors {
        edges.definitions.push(Anchor {
            key: format!("actor#{}", actor.name),
            range: actor.name_range,
        });
        if actor.fqn != actor.name {
            edges.definitions.push(Anchor {
                key: format!("actor#{}", actor.fqn),
                range: actor.name_range,
            });
        }
    }

    for props in &parsed.props_calls {
        if let (Some(name), Some(range)) = (&props.actor_class_name, props.target_range) {
            edges.references.push(Anchor {
                key: format!("actor#{name}"),
                range,
            });
        }
    }

    for spawn in &parsed.spawn_calls {
        if let (Some(name), Some(range)) = (&spawn.actor_class_name, spawn.target_range)
            && !edges.references.iter().any(|r| r.range == range)
        {
            edges.references.push(Anchor {
                key: format!("actor#{name}"),
                range,
            });
        }
    }

    for href in &parsed.hocon_refs {
        edges.references.push(Anchor {
            key: format!("hocon#{}", href.key),
            range: href.range,
        });
    }

    for st in &parsed.state_handlers {
        let actor_name = parsed
            .actors
            .get(st.actor_index)
            .map_or("", |a| a.name.as_str());
        if !actor_name.is_empty() {
            edges.definitions.push(Anchor {
                key: format!("actor-state#{actor_name}#{}", st.name),
                range: st.name_range,
            });
        }
    }

    for handler in &parsed.message_handlers {
        edges.definitions.push(Anchor {
            key: format!("msg-handler#{}", handler.message_type),
            range: handler.type_range,
        });
    }

    for send in &parsed.send_calls {
        edges.definitions.push(Anchor {
            key: format!("msg-send#{}", send.message_type),
            range: send.range,
        });
    }

    for op in &parsed.event_bus_ops {
        match op.kind {
            EventOpKind::Publish => edges.definitions.push(Anchor {
                key: format!("msg-send#{}", op.event_type),
                range: op.range,
            }),
            EventOpKind::Subscribe => edges.definitions.push(Anchor {
                key: format!("msg-handler#{}", op.event_type),
                range: op.range,
            }),
            EventOpKind::Unsubscribe => {}
        }
    }

    edges
}

fn index_hocon_document(doc: &Document) -> Edges {
    let parsed = parse_hocon(&doc.text);
    let mut edges = Edges::default();

    for entry in &parsed.entries {
        edges.definitions.push(Anchor {
            key: format!("hocon#{}", entry.full_key),
            range: entry.key_range,
        });
        if entry.looks_like_dispatcher && entry.leaf_key != entry.full_key {
            edges.definitions.push(Anchor {
                key: format!("hocon#{}", entry.leaf_key),
                range: entry.key_range,
            });
        }
    }

    for cref in &parsed.class_refs {
        edges.references.push(Anchor {
            key: format!("class#{}", cref.fqn),
            range: cref.range,
        });
    }

    edges
}

fn edges_from_host_symbols(doc: &Document) -> Edges {
    let mut edges = Edges::default();
    for sym in &doc.symbols {
        if is_type_symbol_kind(&sym.kind) {
            edges.definitions.push(Anchor {
                key: format!("class#{}", sym.name),
                range: sym.range,
            });
            if let Some(container) = &sym.container
                && !container.is_empty()
            {
                edges.definitions.push(Anchor {
                    key: format!("class#{container}.{}", sym.name),
                    range: sym.range,
                });
            }
        }
    }
    edges
}
