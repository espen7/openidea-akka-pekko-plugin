//! Completion for HOCON dispatcher/config keys in JVM code and class/dispatcher names in `.conf`.

use crate::hocon::{HoconCache, is_hocon_document, parse_hocon};
use crate::navigation::{find_helper_arg_kind, project_of};
use crate::parser::{HoconRefKind, SourceLang, parse_source};
use openidea_plugin::providers::{CompletionItem, CompletionKind, Document};
use openidea_plugin::{Position, Project, Range};

pub fn compute_completions(
    doc: &Document,
    at: Position,
    hocon_cache: &mut HoconCache,
) -> Vec<CompletionItem> {
    let Some(project) = project_of(&doc.path) else {
        return Vec::new();
    };

    if is_hocon_document(&doc.path, &doc.language) {
        return complete_in_hocon(doc, at, &project, hocon_cache);
    }

    let Some(lang) = SourceLang::from_language_id(&doc.language).or_else(|| SourceLang::from_path(&doc.path))
    else {
        return Vec::new();
    };
    let parsed = parse_source(&doc.text, lang);
    let target = parsed
        .hocon_refs
        .iter()
        .find(|r| r.const_name.is_none() && contains_pos(r.range, at))
        .map(|r| (r.kind, r.key.clone(), r.range))
        .or_else(|| {
            let (call, arg) = parsed.props_helper_calls.iter().find_map(|c| {
                c.args
                    .iter()
                    .find(|a| a.const_name.is_none() && contains_pos(a.range, at))
                    .map(|a| (c, a))
            })?;
            let kind = find_helper_arg_kind(&project, &call.receiver_name, &call.method_name, arg)?;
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
    project: &Project,
    hocon_cache: &mut HoconCache,
) -> Vec<CompletionItem> {
    let parsed = parse_hocon(&doc.text);
    let mut items = Vec::new();

    if let Some(dref) = parsed
        .dispatcher_refs
        .iter()
        .find(|d| contains_pos(d.range, at))
        && let Some(index) = hocon_cache.get_or_refresh(project)
    {
        for key in &index.dispatchers {
            let mut item = CompletionItem::new(key, CompletionKind::Property);
            item.detail = Some("Configured dispatcher".into());
            item.replace = Some(dref.range);
            items.push(item);
        }
        return items;
    }

    if let Some(mref) = parsed
        .mailbox_refs
        .iter()
        .find(|m| contains_pos(m.range, at))
        && let Some(index) = hocon_cache.get_or_refresh(project)
    {
        for key in &index.mailboxes {
            let mut item = CompletionItem::new(key, CompletionKind::Property);
            item.detail = Some("Configured mailbox".into());
            item.replace = Some(mref.range);
            items.push(item);
        }
        return items;
    }

    // Suggest project types inside `serialization-bindings { "<caret>" = ... }`.
    if let Some(line) = doc.text.lines().nth(at.line as usize)
        && let Ok(syms) = project.symbols("", 0)
    {
        let _ = (line, syms);
    }

    if let Some(cref) = parsed
        .class_refs
        .iter()
        .find(|c| contains_pos(c.range, at))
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
