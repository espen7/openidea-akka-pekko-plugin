//! Completion for HOCON dispatcher/config keys in JVM code and class/dispatcher names in `.conf`.

use crate::hocon::{HoconCache, is_hocon_document, parse_hocon};
use crate::navigation::{project_of, resolve_helper_arg_kind_fast};
use crate::parser::{HoconRefKind, ParsedFileCache, SourceLang};
use openidea_plugin::providers::{CompletionItem, CompletionKind, Document};
use openidea_plugin::{Position, Range};

pub fn compute_completions(
    doc: &Document,
    at: Position,
    hocon_cache: &mut HoconCache,
    parse_cache: &mut ParsedFileCache,
) -> Vec<CompletionItem> {
    if is_hocon_document(&doc.path, &doc.language) {
        return complete_in_hocon(doc, at, hocon_cache);
    }

    let Some(lang) = SourceLang::from_language_id(&doc.language).or_else(|| SourceLang::from_path(&doc.path))
    else {
        return Vec::new();
    };
    let Some(parsed) = parse_cache.get_or_parse_if_relevant(&doc.path, &doc.text, lang) else {
        return Vec::new();
    };

    let direct = parsed
        .hocon_refs
        .iter()
        .find(|r| r.const_name.is_none() && contains_pos(r.range, at))
        .map(|r| (r.kind, r.key.clone(), r.range));

    let helper_hit = if direct.is_none() {
        parsed.props_helper_calls.iter().find_map(|c| {
            c.args
                .iter()
                .find(|a| a.const_name.is_none() && contains_pos(a.range, at))
                .map(|a| (c, a))
        })
    } else {
        None
    };

    if direct.is_none() && helper_hit.is_none() {
        return Vec::new();
    }

    let Some(project) = project_of(&doc.path) else {
        return Vec::new();
    };

    let target = direct.or_else(|| {
        let (call, arg) = helper_hit?;
        let kind = resolve_helper_arg_kind_fast(
            &project,
            hocon_cache,
            &parsed.props_factories,
            &call.receiver_name,
            &call.method_name,
            arg,
        )?;
        Some((kind, arg.key.clone(), arg.range))
    });

    let Some((ref_kind, prefix, replace_range)) = target else {
        return Vec::new();
    };

    let Some(index) = hocon_cache.get_or_refresh(&project) else {
        return Vec::new();
    };

    let mut items = Vec::new();
    match ref_kind {
        HoconRefKind::Dispatcher => {
            for key in &index.dispatchers {
                if key.starts_with(&prefix) || prefix.is_empty() {
                    let mut item = CompletionItem::new(key, CompletionKind::Property);
                    item.detail = Some("Akka/Pekko dispatcher".into());
                    item.replace = Some(replace_range);
                    items.push(item);
                }
            }
        }
        HoconRefKind::Mailbox => {
            for key in &index.mailboxes {
                if key.starts_with(&prefix) || prefix.is_empty() {
                    let mut item = CompletionItem::new(key, CompletionKind::Property);
                    item.detail = Some("Akka/Pekko mailbox".into());
                    item.replace = Some(replace_range);
                    items.push(item);
                }
            }
        }
        HoconRefKind::ConfigPath => {
            for key in &index.all_keys {
                if key.starts_with(&prefix) || prefix.is_empty() {
                    let mut item = CompletionItem::new(key, CompletionKind::Property);
                    item.detail = Some("HOCON config key".into());
                    item.replace = Some(replace_range);
                    items.push(item);
                }
            }
        }
    }
    items
}

fn complete_in_hocon(
    doc: &Document,
    at: Position,
    hocon_cache: &mut HoconCache,
) -> Vec<CompletionItem> {
    let parsed = parse_hocon(&doc.text);
    let dref_hit = parsed
        .dispatcher_refs
        .iter()
        .find(|d| contains_pos(d.range, at));
    let mref_hit = if dref_hit.is_none() {
        parsed.mailbox_refs.iter().find(|m| contains_pos(m.range, at))
    } else {
        None
    };
    let cref_hit = if dref_hit.is_none() && mref_hit.is_none() {
        parsed.class_refs.iter().find(|c| contains_pos(c.range, at))
    } else {
        None
    };

    if dref_hit.is_none() && mref_hit.is_none() && cref_hit.is_none() {
        return Vec::new();
    }

    let Some(project) = project_of(&doc.path) else {
        return Vec::new();
    };
    let mut items = Vec::new();

    if let Some(dref) = dref_hit
        && let Some(index) = hocon_cache.get_or_refresh(&project)
    {
        for key in &index.dispatchers {
            let mut item = CompletionItem::new(key, CompletionKind::Property);
            item.detail = Some("Configured dispatcher".into());
            item.replace = Some(dref.range);
            items.push(item);
        }
        return items;
    }

    if let Some(mref) = mref_hit
        && let Some(index) = hocon_cache.get_or_refresh(&project)
    {
        for key in &index.mailboxes {
            let mut item = CompletionItem::new(key, CompletionKind::Property);
            item.detail = Some("Configured mailbox".into());
            item.replace = Some(mref.range);
            items.push(item);
        }
        return items;
    }

    if let Some(cref) = cref_hit
        && let Ok(syms) = project.symbols(&cref.simple_name, 50)
    {
        for s in syms {
            if matches!(s.kind.as_str(), "class" | "interface" | "object") {
                let fqn = match &s.container {
                    Some(c) if !c.is_empty() => format!("{c}.{}", s.name),
                    _ => s.name.clone(),
                };
                let mut item = CompletionItem::new(&fqn, CompletionKind::Class);
                item.replace = Some(cref.range);
                items.push(item);
            }
        }
    }

    items
}

fn contains_pos(r: Range, p: Position) -> bool {
    !pos_lt(p, r.start) && !pos_lt(r.end, p)
}

fn pos_lt(a: Position, b: Position) -> bool {
    a.line < b.line || (a.line == b.line && a.character < b.character)
}
