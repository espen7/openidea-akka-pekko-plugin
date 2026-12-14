//! Quick fixes for Classic Actor diagnostics.

use crate::framework::ActorFramework;
use crate::parser::{ActorClass, ParsedFile, ParsedFileCache, SenderCapture, SourceLang};
use openidea_plugin::providers::{CodeAction, Document};
use openidea_plugin::{Position, Range, TextEdit};

pub fn compute_code_actions(
    doc: &Document,
    selection: Range,
    parse_cache: &mut ParsedFileCache,
) -> Vec<CodeAction> {
    let Some(lang) = SourceLang::from_language_id(&doc.language).or_else(|| SourceLang::from_path(&doc.path))
    else {
        return Vec::new();
    };
    let Some(parsed) = parse_cache.get_or_parse_if_relevant(&doc.path, &doc.text, lang) else {
        return Vec::new();
    };
    let mut actions = Vec::new();

    if let Some(cap) = parsed
        .sender_captures
        .iter()
        .find(|c| ranges_overlap(c.call_range, selection))
    {
        actions.push(build_extract_sender_action(doc, &parsed, cap, lang));
    }

    for props in &parsed.props_calls {
        if !ranges_overlap(props.call_range, selection) {
            continue;
        }
        let Some(target) = &props.actor_class_name else {
            continue;
        };
        let Some(actor) = parsed
            .actors
            .iter()
            .find(|a| a.name == *target && a.is_inner_non_static)
        else {
            continue;
        };
        if let Some(action) = build_make_static_actor_action(doc, actor, lang) {
            actions.push(action);
        }
    }

    actions
}

fn build_extract_sender_action(
    doc: &Document,
    parsed: &ParsedFile,
    capture: &SenderCapture,
    lang: SourceLang,
) -> CodeAction {
    let fw = parsed
        .actors
        .get(capture.actor_index)
        .map(|a| a.framework)
        .or_else(|| parsed.frameworks.primary())
        .unwrap_or(ActorFramework::Akka);

    let declaration = match lang {
        SourceLang::Java => {
            let has_actor_ref_import = parsed.imports.iter().any(|i| {
                i == &format!("{}.actor.ActorRef", fw.base_package())
                    || i == &format!("{}.actor.*", fw.base_package())
            });
            let ty = if has_actor_ref_import {
                "ActorRef".to_owned()
            } else {
                format!("{}.actor.ActorRef", fw.base_package())
            };
            format!("final {ty} replyTo = getSender();\n{}", capture.stmt_indent)
        }
        SourceLang::Kotlin => format!("val replyTo = sender\n{}", capture.stmt_indent),
        SourceLang::Scala => format!("val replyTo = sender()\n{}", capture.stmt_indent),
    };

    let mut edits = Vec::new();
    let insert_pos = capture.stmt_insert_pos;
    edits.push(TextEdit {
        range: Range::new(insert_pos, insert_pos),
        text: declaration,
    });

    // Replace every sender() call belonging to the same async statement at once.
    for other in &parsed.sender_captures {
        if other.stmt_insert_pos == insert_pos {
            edits.push(TextEdit {
                range: other.call_range,
                text: "replyTo".to_owned(),
            });
        }
    }

    CodeAction {
        title: "Extract `replyTo` before asynchronous callback".to_owned(),
        kind: Some("quickfix".to_owned()),
        preferred: true,
        edits: vec![(doc.path.clone(), edits)],
        data: None,
    }
}

fn build_make_static_actor_action(
    doc: &Document,
    actor: &ActorClass,
    lang: SourceLang,
) -> Option<CodeAction> {
    match lang {
        SourceLang::Java => Some(CodeAction {
            title: format!("Make inner Actor `{}` static", actor.name),
            kind: Some("quickfix".to_owned()),
            preferred: true,
            edits: vec![(
                doc.path.clone(),
                vec![TextEdit {
                    range: Range::new(actor.class_keyword_pos, actor.class_keyword_pos),
                    text: "static ".to_owned(),
                }],
            )],
            data: None,
        }),
        SourceLang::Kotlin => {
            let inner_range = actor.inner_modifier_range?;
            let line_text = doc.text.lines().nth(inner_range.start.line as usize).unwrap_or("");
            let mut delete_end = inner_range.end;
            let end_col = inner_range.end.character as usize;
            if line_text.encode_utf16().nth(end_col).is_some_and(|u| u == b' ' as u16) {
                delete_end = Position::new(delete_end.line, delete_end.character + 1);
            }
            Some(CodeAction {
                title: format!("Remove `inner` modifier from `{}`", actor.name),
                kind: Some("quickfix".to_owned()),
                preferred: true,
                edits: vec![(
                    doc.path.clone(),
                    vec![TextEdit {
                        range: Range::new(inner_range.start, delete_end),
                        text: String::new(),
                    }],
                )],
                data: None,
            })
        }
        SourceLang::Scala => None,
    }
}

fn ranges_overlap(a: Range, b: Range) -> bool {
    !(pos_lt(a.end, b.start) || pos_lt(b.end, a.start))
}

fn pos_lt(a: Position, b: Position) -> bool {
    a.line < b.line || (a.line == b.line && a.character < b.character)
}
