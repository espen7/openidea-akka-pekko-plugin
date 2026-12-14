//! Gutter navigation, Code <-> HOCON Go to Definition, and cross-file usage queries.

use crate::hocon::{CachedHelperRoles, HoconCache, is_hocon_document, parse_hocon};
use crate::parser::{
    EventOpKind, HoconRefKind, ParsedFileCache, PropsFactoryDecl, PropsHelperArg, SourceLang,
    StringConstant, parse_source,
};
use openidea_plugin::language_features::{Document as FeatureDocument, GutterAction};
use openidea_plugin::providers::Document;
use openidea_plugin::{
    Error, Invocation, Location, NotificationLevel, PickItem, Position, Project, Range, TextQuery, host,
};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const MAX_NAV_FILE_BYTES: usize = 512 * 1024;
const MAX_NAV_FILES_SCANNED: usize = 60;
const NAV_TIME_BUDGET: Duration = Duration::from_millis(3000);

struct NavBudget {
    started: Instant,
    files_left: usize,
}

impl NavBudget {
    fn new(max_files: usize) -> Self {
        Self {
            started: Instant::now(),
            files_left: max_files,
        }
    }

    fn take_file(&mut self) -> bool {
        if self.files_left == 0 || self.started.elapsed() >= NAV_TIME_BUDGET {
            return false;
        }
        self.files_left -= 1;
        true
    }
}

fn read_source_bounded(project: &Project, path: &str) -> Option<String> {
    let text = project.read_file(path).ok()?;
    (text.len() <= MAX_NAV_FILE_BYTES).then_some(text)
}

pub const CMD_SHOW_SPAWN_SITES: &str = "show-spawn-sites";
pub const CMD_SHOW_HOCON_USAGES: &str = "show-hocon-usages";
pub const CMD_SHOW_BEHAVIOR_TRANSITIONS: &str = "show-behavior-transitions";
pub const CMD_SHOW_MESSAGE_SENDERS: &str = "show-message-senders";
pub const CMD_SHOW_MESSAGE_HANDLERS: &str = "show-message-handlers";
pub const CMD_SHOW_ACTOR_REF_USAGES: &str = "show-actor-ref-usages";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnSite {
    pub path: String,
    pub range: Range,
    pub preview: String,
}

pub fn compute_gutter_actions(
    doc: &FeatureDocument,
    parse_cache: &mut ParsedFileCache,
) -> Vec<GutterAction> {
    if is_hocon_document(&doc.path, &doc.language) {
        return compute_hocon_gutter_actions(doc);
    }

    let Some(lang) = SourceLang::from_language_id(&doc.language).or_else(|| SourceLang::from_path(&doc.path))
    else {
        return Vec::new();
    };
    let Some(parsed) = parse_cache.get_or_parse_if_relevant(&doc.path, &doc.text, lang) else {
        return Vec::new();
    };
    let mut actions: Vec<GutterAction> = parsed
        .actors
        .iter()
        .map(|actor| GutterAction {
            line: actor.header_line,
            icon: Some(actor.kind.marker_icon().to_owned()),
            tooltip: format!(
                "{} {} `{}` — Click to find Props spawn sites",
                actor.framework.display_name(),
                actor.kind.label(),
                actor.name
            ),
            command: CMD_SHOW_SPAWN_SITES.to_owned(),
            argument: Some(format!("{}|{}|{}|{}", doc.path, actor.header_line, actor.name, actor.fqn)),
        })
        .collect();

    for st in &parsed.state_handlers {
        let actor_name = parsed
            .actors
            .get(st.actor_index)
            .map_or("", |a| a.name.as_str());
        actions.push(GutterAction {
            line: st.name_range.start.line,
            icon: Some("icons/state_handler.svg".to_owned()),
            tooltip: format!("Actor state `{}` — Click to find become() callers", st.name),
            command: CMD_SHOW_BEHAVIOR_TRANSITIONS.to_owned(),
            argument: Some(format!(
                "{}|{}|to-callers|{}|{}",
                doc.path, st.name_range.start.line, actor_name, st.name
            )),
        });
    }

    for tr in &parsed.behavior_transitions {
        if let Some(target) = &tr.target_state_name {
            let actor_name = parsed
                .actors
                .get(tr.actor_index)
                .map_or("", |a| a.name.as_str());
            actions.push(GutterAction {
                line: tr.line,
                icon: Some("icons/state_become.svg".to_owned()),
                tooltip: format!("Transition `become({target})` — Click to jump to state handler"),
                command: CMD_SHOW_BEHAVIOR_TRANSITIONS.to_owned(),
                argument: Some(format!(
                    "{}|{}|to-state|{}|{}",
                    doc.path, tr.line, actor_name, target
                )),
            });
        }
    }

    for handler in &parsed.message_handlers {
        let arg = format!("{}|{}|{}", doc.path, handler.line, handler.message_type);
        if !actions
            .iter()
            .any(|a| a.line == handler.line && a.command == CMD_SHOW_MESSAGE_SENDERS && a.argument.as_deref() == Some(&arg))
        {
            actions.push(GutterAction {
                line: handler.line,
                icon: Some("icons/msg_handle.svg".to_owned()),
                tooltip: format!(
                    "Handles `{}` — Click to find tell/ask send sites",
                    handler.message_type
                ),
                command: CMD_SHOW_MESSAGE_SENDERS.to_owned(),
                argument: Some(arg),
            });
        }
    }

    for send in &parsed.send_calls {
        let arg = format!("{}|{}|{}", doc.path, send.line, send.message_type);
        if !actions
            .iter()
            .any(|a| a.line == send.line && a.command == CMD_SHOW_MESSAGE_HANDLERS && a.argument.as_deref() == Some(&arg))
        {
            actions.push(GutterAction {
                line: send.line,
                icon: Some("icons/msg_send.svg".to_owned()),
                tooltip: format!(
                    "Sends `{}` — Click to find Actor handlers",
                    send.message_type
                ),
                command: CMD_SHOW_MESSAGE_HANDLERS.to_owned(),
                argument: Some(arg),
            });
        }
    }

    for op in &parsed.event_bus_ops {
        let arg = format!("{}|{}|{}", doc.path, op.line, op.event_type);
        match op.kind {
            EventOpKind::Publish => {
                if !actions.iter().any(|a| {
                    a.line == op.line
                        && a.command == CMD_SHOW_MESSAGE_HANDLERS
                        && a.argument.as_deref() == Some(&arg)
                }) {
                    actions.push(GutterAction {
                        line: op.line,
                        icon: Some("icons/event_publish.svg".to_owned()),
                        tooltip: format!(
                            "Publishes `{}` ({}) — Click to find subscribers & handlers",
                            op.event_type, op.bus_kind
                        ),
                        command: CMD_SHOW_MESSAGE_HANDLERS.to_owned(),
                        argument: Some(arg),
                    });
                }
            }
            EventOpKind::Subscribe => {
                if !actions.iter().any(|a| {
                    a.line == op.line
                        && a.command == CMD_SHOW_MESSAGE_SENDERS
                        && a.argument.as_deref() == Some(&arg)
                }) {
                    actions.push(GutterAction {
                        line: op.line,
                        icon: Some("icons/event_subscribe.svg".to_owned()),
                        tooltip: format!(
                            "Subscribes `{}` ({}) — Click to find publish sites",
                            op.event_type, op.bus_kind
                        ),
                        command: CMD_SHOW_MESSAGE_SENDERS.to_owned(),
                        argument: Some(arg),
                    });
                }
            }
            EventOpKind::Unsubscribe => {}
        }
    }

    for aref in &parsed.actor_refs {
        if !actions.iter().any(|a| a.line == aref.line) {
            actions.push(GutterAction {
                line: aref.line,
                icon: Some("icons/actor.svg".to_owned()),
                tooltip: format!("ActorRef `{}` — Click to jump to Actor or assignment", aref.name),
                command: CMD_SHOW_ACTOR_REF_USAGES.to_owned(),
                argument: Some(format!(
                    "{}|{}|{}|{}",
                    doc.path, aref.line, aref.owner_name, aref.name
                )),
            });
        }
    }

    actions
}

fn compute_hocon_gutter_actions(doc: &FeatureDocument) -> Vec<GutterAction> {
    let parsed = parse_hocon(&doc.text);
    let mut actions = Vec::new();
    let mut seen_keys: HashSet<(&str, String)> = HashSet::new();

    // Prefer object block declarations over preceding `${...}` substitution lines for the same key.
    let ordered = parsed
        .entries
        .iter()
        .filter(|e| e.is_object)
        .chain(parsed.entries.iter().filter(|e| !e.is_object));

    for entry in ordered {
        if entry.looks_like_dispatcher && seen_keys.insert(("dispatcher", entry.full_key.clone())) {
            actions.push(GutterAction {
                line: entry.key_range.start.line,
                icon: Some("icons/hocon_ref.svg".to_owned()),
                tooltip: format!("Dispatcher `{}` — Click to find code usages", entry.leaf_key),
                command: CMD_SHOW_HOCON_USAGES.to_owned(),
                argument: Some(format!(
                    "{}|{}|dispatcher|{}|{}",
                    doc.path, entry.key_range.start.line, entry.leaf_key, entry.full_key
                )),
            });
        } else if entry.looks_like_mailbox && seen_keys.insert(("mailbox", entry.full_key.clone())) {
            actions.push(GutterAction {
                line: entry.key_range.start.line,
                icon: Some("icons/hocon_ref.svg".to_owned()),
                tooltip: format!("Mailbox `{}` — Click to find code usages", entry.leaf_key),
                command: CMD_SHOW_HOCON_USAGES.to_owned(),
                argument: Some(format!(
                    "{}|{}|mailbox|{}|{}",
                    doc.path, entry.key_range.start.line, entry.leaf_key, entry.full_key
                )),
            });
        }
    }

    for cref in &parsed.class_refs {
        actions.push(GutterAction {
            line: cref.range.start.line,
            icon: Some("icons/hocon_ref.svg".to_owned()),
            tooltip: format!("Click to find references to `{}`", cref.simple_name),
            command: CMD_SHOW_HOCON_USAGES.to_owned(),
            argument: Some(format!(
                "{}|{}|class|{}",
                doc.path, cref.range.start.line, cref.simple_name
            )),
        });
    }

    actions
}

pub fn compute_definitions(
    doc: &Document,
    at: Position,
    hocon_cache: &mut HoconCache,
    parse_cache: &mut ParsedFileCache,
) -> Vec<Location> {
    if is_hocon_document(&doc.path, &doc.language) {
        return compute_hocon_definitions(doc, at, hocon_cache);
    }

    let Some(lang) = SourceLang::from_language_id(&doc.language).or_else(|| SourceLang::from_path(&doc.path))
    else {
        return Vec::new();
    };
    let Some(parsed) = parse_cache.get_or_parse_if_relevant(&doc.path, &doc.text, lang) else {
        return Vec::new();
    };

    // 1. Code -> HOCON key navigation (`withDispatcher`, `withMailbox`, custom `props(...)` helpers).
    if let Some(href) = parsed.hocon_refs.iter().find(|r| contains_pos(r.range, at))
        && let Some(project) = project_of(&doc.path)
        && let Some(index) = hocon_cache.get_or_refresh(&project)
    {
        let resolved_key = if !href.key.is_empty() {
            Some(href.key.clone())
        } else if let Some(const_name) = &href.const_name {
            find_local_const(&parsed.string_constants, const_name)
                .or_else(|| resolve_constant_value(&project, const_name))
        } else {
            None
        };
        if let Some(key) = resolved_key {
            return index
                .find_key_locations(&key)
                .into_iter()
                .map(|(path, range)| Location { path, range })
                .collect();
        }
        return Vec::new();
    }

    // 1b. Cross-file custom `props(...)` helper argument -> HOCON key navigation.
    if let Some((call, arg)) = parsed.props_helper_calls.iter().find_map(|c| {
        c.args
            .iter()
            .find(|a| contains_pos(a.range, at))
            .map(|a| (c, a))
    }) && let Some(project) = project_of(&doc.path)
        && find_helper_arg_kind(&project, &call.receiver_name, &call.method_name, arg).is_some()
        && let Some(index) = hocon_cache.get_or_refresh(&project)
    {
        let resolved_key = if !arg.key.is_empty() {
            Some(arg.key.clone())
        } else if let Some(const_name) = &arg.const_name {
            find_local_const(&parsed.string_constants, const_name)
                .or_else(|| resolve_constant_value(&project, const_name))
        } else {
            None
        };
        if let Some(key) = resolved_key {
            return index
                .find_key_locations(&key)
                .into_iter()
                .map(|(path, range)| Location { path, range })
                .collect();
        }
        return Vec::new();
    }

    // 1c. `context.become(state)` -> StateHandlerMethod navigation.
    if let Some(tr) = parsed
        .behavior_transitions
        .iter()
        .find(|t| t.target_range.is_some_and(|r| contains_pos(r, at)))
        && let Some(target_state) = &tr.target_state_name
    {
        let same_actor: Vec<Location> = parsed
            .state_handlers
            .iter()
            .filter(|s| s.actor_index == tr.actor_index && s.name == *target_state)
            .map(|s| Location { path: doc.path.clone(), range: s.name_range })
            .collect();
        if !same_actor.is_empty() {
            return same_actor;
        }
        let any_local: Vec<Location> = parsed
            .state_handlers
            .iter()
            .filter(|s| s.name == *target_state)
            .map(|s| Location { path: doc.path.clone(), range: s.name_range })
            .collect();
        if !any_local.is_empty() {
            return any_local;
        }
        if let Some(project) = project_of(&doc.path) {
            return find_state_handler_in_project(&project, target_state);
        }
        return Vec::new();
    }

    // 2. Props & factory-method -> Actor / factory definition navigation.
    if let Some((target_name, factory_method)) = parsed.spawn_calls.iter().find_map(|s| {
        if let Some(f_range) = s.factory_range
            && contains_pos(f_range, at)
        {
            return s
                .actor_class_name
                .clone()
                .map(|n| (n, s.factory_method_name.clone()));
        }
        if let Some(t_range) = s.target_range
            && contains_pos(t_range, at)
        {
            return s.actor_class_name.clone().map(|n| (n, None));
        }
        None
    }) {
        if let Some(method_name) = factory_method {
            let local_factory: Vec<Location> = parsed
                .props_factories
                .iter()
                .filter(|f| {
                    f.method_name == method_name
                        && (f.owner_name == target_name
                            || f.target_actor_name.as_deref() == Some(target_name.as_str()))
                })
                .map(|f| Location { path: doc.path.clone(), range: f.name_range })
                .collect();
            if !local_factory.is_empty() {
                return local_factory;
            }
            if let Some(project) = project_of(&doc.path) {
                let remote = find_factory_definitions(&project, &target_name, &method_name);
                if !remote.is_empty() {
                    return remote;
                }
            }
        }
        return resolve_actor_target_locations(&doc.path, parsed.actors.as_slice(), &target_name);
    }

    let Some(target_name) = parsed.props_calls.iter().find_map(|p| {
        let range = p.target_range?;
        contains_pos(range, at).then(|| p.actor_class_name.clone()).flatten()
    }) else {
        return Vec::new();
    };

    resolve_actor_target_locations(&doc.path, &parsed.actors, &target_name)
}

fn resolve_actor_target_locations(
    doc_path: &str,
    actors: &[crate::parser::ActorClass],
    target_name: &str,
) -> Vec<Location> {
    let local: Vec<Location> = actors
        .iter()
        .filter(|a| a.name == target_name)
        .map(|a| Location { path: doc_path.to_owned(), range: a.name_range })
        .collect();
    if !local.is_empty() {
        return local;
    }

    let Some(project) = project_of(doc_path) else {
        return Vec::new();
    };
    find_type_definitions(&project, target_name, true)
}

fn compute_hocon_definitions(
    doc: &Document,
    at: Position,
    hocon_cache: &mut HoconCache,
) -> Vec<Location> {
    let parsed = parse_hocon(&doc.text);
    let Some(project) = project_of(&doc.path) else {
        return Vec::new();
    };

    // HOCON -> JVM Class (`serialization-bindings`, `mailbox-type`, `serializers`, `router`, `provider`, `class`).
    if let Some(cref) = parsed.class_refs.iter().find(|c| contains_pos(c.range, at)) {
        return find_type_definitions(&project, &cref.simple_name, false);
    }

    // HOCON -> HOCON (`deployment { ... dispatcher = my-io-dispatcher / mailbox = custom-mailbox }`).
    if let Some(dref) = parsed
        .dispatcher_refs
        .iter()
        .chain(parsed.mailbox_refs.iter())
        .find(|d| contains_pos(d.range, at))
        && let Some(index) = hocon_cache.get_or_refresh(&project)
    {
        return index
            .find_key_locations(&dref.key)
            .into_iter()
            .map(|(path, range)| Location { path, range })
            .collect();
    }

    Vec::new()
}

pub fn run_show_spawn_sites(ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
    let parsed_arg = arg.and_then(parse_gutter_arg);
    let (source_path, anchor_line, actor_name) = if let Some((path, line, name, _fqn)) = parsed_arg {
        (path, line, name)
    } else {
        let editor = ctx.editor().ok_or("no active editor")?;
        let text = editor.document()?.text;
        let lang = SourceLang::from_language_id(&editor.language())
            .or_else(|| SourceLang::from_path(&editor.path()))
            .ok_or("active file is not Java, Kotlin, or Scala")?;
        let parsed = parse_source(&text, lang);
        let cursor_line = editor
            .selections()?
            .first()
            .map_or(0, |r| r.start.line);
        let actor = parsed
            .actors
            .iter()
            .find(|a| a.header_line == cursor_line)
            .or_else(|| parsed.actors.first())
            .ok_or("no Classic Actor class found in the current file")?;
        (editor.path(), actor.header_line, actor.name.clone())
    };

    let project = ctx
        .project()
        .or_else(|| project_of(&source_path))
        .ok_or("no project is open for this file")?;

    let sites = find_spawn_sites(&project, &actor_name)?;
    open_or_pick_sites(
        &project,
        &source_path,
        anchor_line,
        &format!("Spawn sites for {actor_name}"),
        &format!("No Props spawn sites found for `{actor_name}`"),
        &sites,
    )
}

pub fn run_show_hocon_usages(ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
    let raw = arg.ok_or("missing HOCON target")?;
    let mut parts = raw.splitn(5, '|');
    let source_path = parts.next().ok_or("missing HOCON target")?.to_owned();
    let anchor_line = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or("missing HOCON target")?;
    let kind = parts.next().ok_or("missing HOCON target")?.to_owned();
    let needle = parts.next().ok_or("missing HOCON target")?.to_owned();
    let full_key = parts.next().map(str::to_owned).filter(|s| !s.is_empty());

    let project = ctx
        .project()
        .or_else(|| project_of(&source_path))
        .ok_or("no project is open for this file")?;

    let is_conf_key = matches!(kind.as_str(), "dispatcher" | "mailbox");
    let mut include = vec![
        "**/*.java".into(),
        "**/*.kt".into(),
        "**/*.kts".into(),
        "**/*.scala".into(),
    ];
    if is_conf_key {
        include.push("**/*.conf".into());
    }
    let query = TextQuery {
        pattern: needle.clone(),
        regex: false,
        case_sensitive: true,
        whole_word: kind == "class",
        include,
        exclude: vec![],
    };
    let search = project.search_text(&query, 200)?;
    let mut sites: Vec<SpawnSite> = Vec::new();
    let mut discovered_consts: Vec<String> = Vec::new();
    let mut matched_files: Vec<String> = Vec::new();
    let leaf_suffix = format!(".{needle}");

    for m in search.matches {
        if m.location.path.ends_with(".conf") {
            if m.location.path == source_path && m.location.range.start.line == anchor_line {
                continue;
            }
            if !is_hocon_usage_line(&m.line, &needle, full_key.as_deref()) {
                continue;
            }
        } else if !matched_files.contains(&m.location.path) {
            matched_files.push(m.location.path.clone());
        }
        sites.push(SpawnSite {
            path: m.location.path,
            range: m.location.range,
            preview: m.line.trim().to_owned(),
        });
    }

    // If a dispatcher/mailbox string is bound to a constant (`const val DISP = "..."`),
    // also search for code sites referencing that constant identifier.
    if is_conf_key {
        for path in &matched_files {
            let Ok(text) = project.read_file(path) else {
                continue;
            };
            let Some(lang) = SourceLang::from_path(path) else {
                continue;
            };
            let parsed = parse_source(&text, lang);
            for sc in parsed.string_constants {
                let matches_key = sc.value == needle
                    || full_key.as_deref().is_some_and(|fk| sc.value == fk)
                    || sc.value.ends_with(&leaf_suffix);
                if matches_key && !discovered_consts.contains(&sc.name) {
                    discovered_consts.push(sc.name);
                }
            }
        }

        for cname in discovered_consts {
            let cquery = TextQuery {
                pattern: cname.clone(),
                regex: false,
                case_sensitive: true,
                whole_word: true,
                include: vec![
                    "**/*.java".into(),
                    "**/*.kt".into(),
                    "**/*.kts".into(),
                    "**/*.scala".into(),
                ],
                exclude: vec![],
            };
            if let Ok(csearch) = project.search_text(&cquery, 100) {
                for m in csearch.matches {
                    let already = sites.iter().any(|s| {
                        s.path == m.location.path && s.range.start.line == m.location.range.start.line
                    });
                    if !already {
                        sites.push(SpawnSite {
                            path: m.location.path,
                            range: m.location.range,
                            preview: m.line.trim().to_owned(),
                        });
                    }
                }
            }
        }
    }

    open_or_pick_sites(
        &project,
        &source_path,
        anchor_line,
        &format!("Usages of {needle}"),
        &format!("No code usages found for `{needle}`"),
        &sites,
    )
}

pub fn run_show_actor_ref_usages(ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
    let Some((source_path, anchor_line, owner_name, field_name)) = arg.and_then(parse_gutter_arg) else {
        return Err("missing ActorRef target".into());
    };
    let project = ctx
        .project()
        .or_else(|| project_of(&source_path))
        .ok_or("no project is open for this file")?;

    let mut sites: Vec<SpawnSite> = Vec::new();
    let mut assignment_sites: Vec<SpawnSite> = Vec::new();

    if let Some(src_text) = read_source_bounded(&project, &source_path)
        && let Some(lang) = SourceLang::from_path(&source_path)
    {
        let (actor_names, local_assigns) =
            find_actor_ref_targets_in_file(&src_text, lang, &owner_name, &field_name, anchor_line);
        for actor_name in actor_names {
            for loc in find_type_definitions(&project, &actor_name, true) {
                if !sites
                    .iter()
                    .any(|s| s.path == loc.path && s.range.start.line == loc.range.start.line)
                {
                    sites.push(SpawnSite {
                        path: loc.path,
                        range: loc.range,
                        preview: format!("[Actor] {actor_name}"),
                    });
                }
            }
        }
        for (range, preview) in local_assigns {
            assignment_sites.push(SpawnSite {
                path: source_path.clone(),
                range,
                preview,
            });
        }
    }

    for site in assignment_sites {
        if !sites
            .iter()
            .any(|s| s.path == site.path && s.range.start.line == site.range.start.line)
        {
            sites.push(site);
        }
    }

    // Fallback: if neither Actor class nor same-file assignment was found, look for
    // cross-file assignments (`field_name = ...`) for this owner.
    if sites.is_empty() {
        let query = TextQuery {
            pattern: field_name.clone(),
            regex: false,
            case_sensitive: true,
            whole_word: true,
            include: vec![
                "**/*.java".into(),
                "**/*.kt".into(),
                "**/*.kts".into(),
                "**/*.scala".into(),
            ],
            exclude: vec![],
        };
        if let Ok(search) = project.search_text(&query, 100) {
            for m in search.matches {
                if m.location.path == source_path && m.location.range.start.line == anchor_line {
                    continue;
                }
                let trimmed = m.line.trim();
                if is_other_actor_ref_decl_line(trimmed, &field_name) {
                    continue;
                }
                let is_assign = trimmed.contains(&format!("{field_name} ="))
                    || trimmed.contains(&format!("{field_name}="));
                if is_assign
                    && !trimmed.contains(&format!("{field_name} =="))
                    && matches_cross_file_owner_assign(trimmed, &owner_name, &field_name)
                    && !sites
                        .iter()
                        .any(|s| s.path == m.location.path && s.range.start.line == m.location.range.start.line)
                {
                    sites.push(SpawnSite {
                        path: m.location.path,
                        range: m.location.range,
                        preview: trimmed.to_owned(),
                    });
                }
            }
        }
    }

    open_or_pick_sites(
        &project,
        &source_path,
        anchor_line,
        &format!("ActorRef `{field_name}`"),
        &format!("No assignment or Actor class found for `{field_name}`"),
        &sites,
    )
}

pub fn run_show_behavior_transitions(ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
    let raw = arg.ok_or("missing behavior transition target")?;
    let mut parts = raw.splitn(5, '|');
    let source_path = parts.next().ok_or("invalid argument")?.to_owned();
    let anchor_line = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let mode = parts.next().ok_or("missing mode")?;
    let actor_name = parts.next().unwrap_or("");
    let state_name = parts.next().ok_or("missing state name")?;

    let project = ctx
        .project()
        .or_else(|| project_of(&source_path))
        .ok_or("no project is open for this file")?;

    let text = project.read_file(&source_path)?;
    let lang = SourceLang::from_path(&source_path).ok_or("unsupported source language")?;
    let parsed = parse_source(&text, lang);
    let lines: Vec<&str> = text.lines().collect();

    let mut sites = Vec::new();
    if mode == "to-state" {
        let preferred_actor = (!actor_name.is_empty()).then_some(actor_name);
        for pass in [0u8, 1u8] {
            for st in &parsed.state_handlers {
                if st.name != state_name {
                    continue;
                }
                let st_actor = parsed
                    .actors
                    .get(st.actor_index)
                    .map_or("", |a| a.name.as_str());
                if pass == 0 && preferred_actor.is_some_and(|name| st_actor != name) {
                    continue;
                }
                let preview = lines
                    .get(st.name_range.start.line as usize)
                    .map_or("", |l| l.trim())
                    .to_owned();
                sites.push(SpawnSite {
                    path: source_path.clone(),
                    range: st.name_range,
                    preview,
                });
            }
            if !sites.is_empty() {
                break;
            }
        }
        if sites.is_empty() {
            for loc in find_state_handler_in_project(&project, state_name) {
                let preview = project
                    .read_file(&loc.path)
                    .ok()
                    .and_then(|t| t.lines().nth(loc.range.start.line as usize).map(|l| l.trim().to_owned()))
                    .unwrap_or_else(|| state_name.to_owned());
                sites.push(SpawnSite { path: loc.path, range: loc.range, preview });
            }
        }
        return open_or_pick_sites(
            &project,
            &source_path,
            anchor_line,
            &format!("State handler `{state_name}`"),
            &format!("No state handler `{state_name}` found for `{actor_name}`"),
            &sites,
        );
    }

    for tr in &parsed.behavior_transitions {
        if tr.target_state_name.as_deref() == Some(state_name) {
            let preview = lines.get(tr.line as usize).map_or("", |l| l.trim()).to_owned();
            sites.push(SpawnSite {
                path: source_path.clone(),
                range: tr.call_range,
                preview,
            });
        }
    }
    if sites.is_empty() {
        let query = TextQuery {
            pattern: state_name.to_owned(),
            regex: false,
            case_sensitive: true,
            whole_word: true,
            include: vec!["**/*.java".into(), "**/*.kt".into(), "**/*.kts".into(), "**/*.scala".into()],
            exclude: vec![],
        };
        if let Ok(search) = project.search_text(&query, 100) {
            let mut checked = Vec::new();
            for m in search.matches {
                if !m.line.contains("become") || checked.contains(&m.location.path) {
                    continue;
                }
                checked.push(m.location.path.clone());
                let Ok(ftext) = project.read_file(&m.location.path) else {
                    continue;
                };
                let Some(flang) = SourceLang::from_path(&m.location.path) else {
                    continue;
                };
                let fparsed = parse_source(&ftext, flang);
                let flines: Vec<&str> = ftext.lines().collect();
                for tr in fparsed.behavior_transitions {
                    if tr.target_state_name.as_deref() == Some(state_name) {
                        let preview = flines.get(tr.line as usize).map_or("", |l| l.trim()).to_owned();
                        sites.push(SpawnSite {
                            path: m.location.path.clone(),
                            range: tr.call_range,
                            preview,
                        });
                    }
                }
            }
        }
    }

    open_or_pick_sites(
        &project,
        &source_path,
        anchor_line,
        &format!("become({state_name}) callers"),
        &format!("No `become({state_name})` transitions found"),
        &sites,
    )
}

pub fn run_show_message_senders(ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
    let raw = arg.ok_or("missing message target")?;
    let mut parts = raw.splitn(3, '|');
    let source_path = parts.next().ok_or("invalid argument")?.to_owned();
    let anchor_line = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let msg_type = parts.next().ok_or("missing message type")?;

    let project = ctx
        .project()
        .or_else(|| project_of(&source_path))
        .ok_or("no project is open for this file")?;

    let sites = find_message_send_sites(&project, msg_type)?;
    open_or_pick_sites(
        &project,
        &source_path,
        anchor_line,
        &format!("Send sites for `{msg_type}`"),
        &format!("No tell/ask send sites found for `{msg_type}`"),
        &sites,
    )
}

pub fn run_show_message_handlers(ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
    let raw = arg.ok_or("missing message target")?;
    let mut parts = raw.splitn(3, '|');
    let source_path = parts.next().ok_or("invalid argument")?.to_owned();
    let anchor_line = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let msg_type = parts.next().ok_or("missing message type")?;

    let project = ctx
        .project()
        .or_else(|| project_of(&source_path))
        .ok_or("no project is open for this file")?;

    let sites = find_message_handler_sites(&project, msg_type)?;
    open_or_pick_sites(
        &project,
        &source_path,
        anchor_line,
        &format!("Actors handling `{msg_type}`"),
        &format!("No Actor handlers found for `{msg_type}`"),
        &sites,
    )
}

pub fn find_message_send_sites(project: &Project, msg_type: &str) -> Result<Vec<SpawnSite>, Error> {
    let query = TextQuery {
        pattern: msg_type.to_owned(),
        regex: false,
        case_sensitive: true,
        whole_word: true,
        include: vec![
            "**/*.java".into(),
            "**/*.kt".into(),
            "**/*.kts".into(),
            "**/*.scala".into(),
        ],
        exclude: vec![],
    };
    let search = project.search_text(&query, 200)?;
    let mut seen_files = Vec::new();
    for m in search.matches {
        if !seen_files.contains(&m.location.path) {
            seen_files.push(m.location.path);
        }
    }

    let mut sites = Vec::new();
    let mut budget = NavBudget::new(MAX_NAV_FILES_SCANNED);
    for path in seen_files {
        if !budget.take_file() {
            break;
        }
        let Some(text) = read_source_bounded(project, &path) else {
            continue;
        };
        if !(text.contains("tell")
            || text.contains("ask")
            || text.contains("publish")
            || text.contains('!')
            || text.contains('?'))
        {
            continue;
        }
        let Some(lang) = SourceLang::from_path(&path) else {
            continue;
        };
        let parsed = parse_source(&text, lang);
        let lines: Vec<&str> = text.lines().collect();
        for s in parsed.send_calls {
            if s.message_type == msg_type {
                let preview = lines.get(s.line as usize).map_or("", |l| l.trim()).to_owned();
                if !sites
                    .iter()
                    .any(|existing: &SpawnSite| existing.path == path && existing.range.start.line == s.line)
                {
                    sites.push(SpawnSite {
                        path: path.clone(),
                        range: s.call_range,
                        preview,
                    });
                }
            }
        }
        for op in parsed.event_bus_ops {
            if op.kind == EventOpKind::Publish && op.event_type == msg_type {
                let preview = lines.get(op.line as usize).map_or("", |l| l.trim()).to_owned();
                if !sites
                    .iter()
                    .any(|existing: &SpawnSite| existing.path == path && existing.range.start.line == op.line)
                {
                    sites.push(SpawnSite {
                        path: path.clone(),
                        range: op.call_range,
                        preview,
                    });
                }
            }
        }
    }
    Ok(sites)
}

pub fn find_message_handler_sites(project: &Project, msg_type: &str) -> Result<Vec<SpawnSite>, Error> {
    let query = TextQuery {
        pattern: msg_type.to_owned(),
        regex: false,
        case_sensitive: true,
        whole_word: true,
        include: vec![
            "**/*.java".into(),
            "**/*.kt".into(),
            "**/*.kts".into(),
            "**/*.scala".into(),
        ],
        exclude: vec![],
    };
    let search = project.search_text(&query, 200)?;
    let mut seen_files = Vec::new();
    for m in search.matches {
        if !seen_files.contains(&m.location.path) {
            seen_files.push(m.location.path);
        }
    }

    let mut sites = Vec::new();
    let mut budget = NavBudget::new(MAX_NAV_FILES_SCANNED);
    for path in seen_files {
        if !budget.take_file() {
            break;
        }
        let Some(text) = read_source_bounded(project, &path) else {
            continue;
        };
        let Some(lang) = SourceLang::from_path(&path) else {
            continue;
        };
        let parsed = parse_source(&text, lang);
        let lines: Vec<&str> = text.lines().collect();
        for h in parsed.message_handlers {
            if h.message_type == msg_type {
                let line_text = lines.get(h.line as usize).map_or("", |l| l.trim());
                let preview = format!("{} — {}", h.actor_name, line_text);
                if !sites
                    .iter()
                    .any(|existing: &SpawnSite| existing.path == path && existing.range.start.line == h.line)
                {
                    sites.push(SpawnSite {
                        path: path.clone(),
                        range: h.type_range,
                        preview,
                    });
                }
            }
        }
        for op in parsed.event_bus_ops {
            if op.kind == EventOpKind::Subscribe && op.event_type == msg_type {
                let line_text = lines.get(op.line as usize).map_or("", |l| l.trim());
                let actor_label = op
                    .enclosing_actor_index
                    .and_then(|idx| parsed.actors.get(idx))
                    .map_or("subscribe", |a| a.name.as_str());
                let preview = format!("{actor_label} [subscribe] — {line_text}");
                if !sites
                    .iter()
                    .any(|existing: &SpawnSite| existing.path == path && existing.range.start.line == op.line)
                {
                    sites.push(SpawnSite {
                        path: path.clone(),
                        range: op.range,
                        preview,
                    });
                }
            }
        }
    }
    Ok(sites)
}

pub fn is_type_symbol_kind(kind: &str) -> bool {
    matches!(
        kind,
        "class" | "interface" | "object" | "enum" | "struct" | "trait" | "type-alias"
    )
}

fn find_local_const(consts: &[StringConstant], name: &str) -> Option<String> {
    consts.iter().find(|c| c.name == name).map(|c| c.value.clone())
}

fn match_param_role(roles: &CachedHelperRoles, arg: &PropsHelperArg) -> Option<HoconRefKind> {
    if let Some(n) = arg.named_param.as_deref() {
        roles.iter().find(|(_, pn, _)| pn == n).map(|(_, _, k)| *k)
    } else {
        roles
            .iter()
            .find(|(idx, _, _)| *idx == arg.index)
            .map(|(_, _, k)| *k)
    }
}

/// Fast edit-path helper parameter resolver (same-file + symbol index + cache, never scans text).
pub fn resolve_helper_arg_kind_fast(
    project: &Project,
    hocon_cache: &mut HoconCache,
    local_factories: &[PropsFactoryDecl],
    receiver_name: &str,
    method_name: &str,
    arg: &PropsHelperArg,
) -> Option<HoconRefKind> {
    if arg.known_kind.is_some() {
        return arg.known_kind;
    }

    for f in local_factories {
        if f.method_name == method_name
            && (f.owner_name == receiver_name
                || f.target_actor_name.as_deref() == Some(receiver_name))
            && let Some(kind) = match_param_role(&f.param_roles, arg)
        {
            return Some(kind);
        }
    }

    hocon_cache.sync_project(project);
    if let Some(cached) = hocon_cache.get_helper_roles(receiver_name, method_name) {
        return cached.as_ref().and_then(|roles| match_param_role(roles, arg));
    }

    let mut found_roles: Option<CachedHelperRoles> = None;
    if let Ok(symbols) = project.symbols(receiver_name, 20) {
        let mut checked_paths = Vec::new();
        for sym in symbols {
            if sym.name == receiver_name
                && is_type_symbol_kind(&sym.kind)
                && !checked_paths.contains(&sym.location.path)
            {
                checked_paths.push(sym.location.path);
                if checked_paths.len() >= 3 {
                    break;
                }
            }
        }
        'files: for path in checked_paths {
            let Ok(text) = project.read_file(&path) else {
                continue;
            };
            let Some(lang) = SourceLang::from_path(&path) else {
                continue;
            };
            let parsed = parse_source(&text, lang);
            for f in parsed.props_factories {
                if f.method_name == method_name
                    && (f.owner_name == receiver_name
                        || f.target_actor_name.as_deref() == Some(receiver_name))
                {
                    found_roles = Some(f.param_roles);
                    break 'files;
                }
            }
        }
    }

    let res = found_roles.as_ref().and_then(|roles| match_param_role(roles, arg));
    hocon_cache.cache_helper_roles(
        receiver_name.to_owned(),
        method_name.to_owned(),
        found_roles,
    );
    res
}

/// Fast edit-path constant resolver (same-file + symbol index + cache, never scans text).
pub fn resolve_constant_value_fast(
    project: &Project,
    hocon_cache: &mut HoconCache,
    local_consts: &[StringConstant],
    const_name: &str,
) -> Option<String> {
    if let Some(val) = find_local_const(local_consts, const_name) {
        return Some(val);
    }

    hocon_cache.sync_project(project);
    if let Some(cached) = hocon_cache.get_const_value(const_name) {
        return cached.clone();
    }

    let mut found: Option<String> = None;
    if let Ok(symbols) = project.symbols(const_name, 10) {
        let mut checked_paths = Vec::new();
        for sym in symbols {
            if sym.name == const_name && !checked_paths.contains(&sym.location.path) {
                checked_paths.push(sym.location.path);
                if checked_paths.len() >= 3 {
                    break;
                }
            }
        }
        for path in checked_paths {
            let Ok(text) = project.read_file(&path) else {
                continue;
            };
            let Some(lang) = SourceLang::from_path(&path) else {
                continue;
            };
            let parsed = parse_source(&text, lang);
            if let Some(c) = parsed.string_constants.into_iter().find(|c| c.name == const_name) {
                found = Some(c.value);
                break;
            }
        }
    }

    hocon_cache.cache_const_value(const_name.to_owned(), found.clone());
    found
}

pub fn find_helper_arg_kind(
    project: &Project,
    receiver_name: &str,
    method_name: &str,
    arg: &PropsHelperArg,
) -> Option<HoconRefKind> {
    if arg.known_kind.is_some() {
        return arg.known_kind;
    }

    let type_locs = find_type_definitions(project, receiver_name, false);
    for loc in type_locs {
        let Ok(text) = project.read_file(&loc.path) else {
            continue;
        };
        let Some(lang) = SourceLang::from_path(&loc.path) else {
            continue;
        };
        let parsed = parse_source(&text, lang);
        for f in parsed.props_factories {
            if f.method_name == method_name
                && (f.owner_name == receiver_name
                    || f.target_actor_name.as_deref() == Some(receiver_name))
                && let Some(kind) = match_param_role(&f.param_roles, arg)
            {
                return Some(kind);
            }
        }
    }
    None
}

fn find_state_handler_in_project(project: &Project, state_name: &str) -> Vec<Location> {
    let query = TextQuery {
        pattern: state_name.to_owned(),
        regex: false,
        case_sensitive: true,
        whole_word: true,
        include: vec!["**/*.java".into(), "**/*.kt".into(), "**/*.kts".into(), "**/*.scala".into()],
        exclude: vec![],
    };
    let Ok(search) = project.search_text(&query, 50) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut checked = Vec::new();
    for m in search.matches {
        if checked.contains(&m.location.path) {
            continue;
        }
        checked.push(m.location.path.clone());
        let Ok(text) = project.read_file(&m.location.path) else {
            continue;
        };
        let Some(lang) = SourceLang::from_path(&m.location.path) else {
            continue;
        };
        let parsed = parse_source(&text, lang);
        for st in parsed.state_handlers {
            if st.name == state_name {
                out.push(Location { path: m.location.path.clone(), range: st.name_range });
            }
        }
    }
    out
}

pub fn resolve_constant_value(project: &Project, const_name: &str) -> Option<String> {
    if let Ok(symbols) = project.symbols(const_name, 10) {
        let mut sym_paths = Vec::new();
        for sym in symbols {
            if sym.name == const_name && !sym_paths.contains(&sym.location.path) {
                sym_paths.push(sym.location.path);
                if sym_paths.len() >= 5 {
                    break;
                }
            }
        }
        for path in sym_paths {
            let Ok(text) = project.read_file(&path) else {
                continue;
            };
            let Some(lang) = SourceLang::from_path(&path) else {
                continue;
            };
            let parsed = parse_source(&text, lang);
            if let Some(found) = parsed.string_constants.into_iter().find(|c| c.name == const_name) {
                return Some(found.value);
            }
        }
    }

    let query = TextQuery {
        pattern: const_name.to_owned(),
        regex: false,
        case_sensitive: true,
        whole_word: true,
        include: vec![
            "**/*.java".into(),
            "**/*.kt".into(),
            "**/*.kts".into(),
            "**/*.scala".into(),
        ],
        exclude: vec![],
    };
    let search = project.search_text(&query, 20).ok()?;
    let mut checked_files = Vec::new();
    for m in search.matches {
        if checked_files.contains(&m.location.path) {
            continue;
        }
        checked_files.push(m.location.path.clone());
        if checked_files.len() > 5 {
            break;
        }
        let Ok(text) = project.read_file(&m.location.path) else {
            continue;
        };
        let Some(lang) = SourceLang::from_path(&m.location.path) else {
            continue;
        };
        let parsed = parse_source(&text, lang);
        if let Some(found) = parsed.string_constants.into_iter().find(|c| c.name == const_name) {
            return Some(found.value);
        }
    }
    None
}

fn open_or_pick_sites(
    project: &Project,
    source_path: &str,
    anchor_line: u32,
    title: &str,
    empty_msg: &str,
    sites: &[SpawnSite],
) -> Result<Option<String>, Error> {
    if sites.is_empty() {
        host::notify(NotificationLevel::Info, "Akka & Pekko", empty_msg);
        return Ok(None);
    }

    if sites.len() == 1 {
        let site = &sites[0];
        host::open_editor(&site.path, Some(site.range))?;
        return Ok(None);
    }

    let root = project.root().unwrap_or_default();
    let items: Vec<PickItem> = sites
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            let rel = s
                .path
                .strip_prefix(&root)
                .map(|r| r.trim_start_matches(['/', '\\']))
                .unwrap_or(&s.path);
            PickItem::new(
                &idx.to_string(),
                &format!("{}:{}", rel, s.range.start.line + 1),
            )
            .description(&s.preview)
        })
        .collect();

    if let Some(chosen) = host::pick_at(title, source_path, anchor_line, &items)?
        && let Ok(idx) = chosen.parse::<usize>()
        && let Some(site) = sites.get(idx)
    {
        host::open_editor(&site.path, Some(site.range))?;
    }

    Ok(None)
}

pub fn find_spawn_sites(project: &Project, actor_name: &str) -> Result<Vec<SpawnSite>, Error> {
    let query = TextQuery {
        pattern: actor_name.to_owned(),
        regex: false,
        case_sensitive: true,
        whole_word: true,
        include: vec![
            "**/*.java".into(),
            "**/*.kt".into(),
            "**/*.kts".into(),
            "**/*.scala".into(),
        ],
        exclude: vec![],
    };
    let search = project.search_text(&query, 200)?;

    let mut seen_files = Vec::new();
    for m in &search.matches {
        let looks_like_spawn = m.line.contains("Props")
            || m.line.contains(".props(")
            || m.line.contains(".createProps(")
            || m.line.contains(".actorProps(")
            || m.line.contains("actorOf")
            || m.line.contains("ClusterSharding")
            || m.line.contains("ClusterSingleton")
            || m.line.contains(".class")
            || m.line.contains("::class")
            || m.line.contains("classOf");
        if looks_like_spawn && !seen_files.contains(&m.location.path) {
            seen_files.push(m.location.path.clone());
        }
    }

    let mut sites = Vec::new();
    let mut budget = NavBudget::new(MAX_NAV_FILES_SCANNED);
    for file_path in seen_files {
        if !budget.take_file() {
            break;
        }
        let Some(text) = read_source_bounded(project, &file_path) else {
            continue;
        };
        let Some(lang) = SourceLang::from_path(&file_path) else {
            continue;
        };
        let parsed = parse_source(&text, lang);
        let lines: Vec<&str> = text.lines().collect();

        for s in parsed.spawn_calls {
            if s.actor_class_name.as_deref() == Some(actor_name) {
                let line_idx = s.call_range.start.line as usize;
                let preview = lines.get(line_idx).map_or("", |l| l.trim()).to_owned();
                if !sites
                    .iter()
                    .any(|existing: &SpawnSite| existing.path == file_path && existing.range.start.line == s.call_range.start.line)
                {
                    sites.push(SpawnSite {
                        path: file_path.clone(),
                        range: s.call_range,
                        preview,
                    });
                }
            }
        }

        for p in parsed.props_calls {
            if p.actor_class_name.as_deref() == Some(actor_name) {
                let line_idx = p.call_range.start.line as usize;
                let preview = lines.get(line_idx).map_or("", |l| l.trim()).to_owned();
                if !sites
                    .iter()
                    .any(|existing: &SpawnSite| existing.path == file_path && existing.range.start.line == p.call_range.start.line)
                {
                    sites.push(SpawnSite {
                        path: file_path.clone(),
                        range: p.call_range,
                        preview,
                    });
                }
            }
        }
    }

    Ok(sites)
}

fn find_factory_definitions(project: &Project, actor_name: &str, method_name: &str) -> Vec<Location> {
    let type_locs = find_type_definitions(project, actor_name, false);
    let mut out = Vec::new();
    for loc in type_locs {
        let Ok(text) = project.read_file(&loc.path) else {
            continue;
        };
        let Some(lang) = SourceLang::from_path(&loc.path) else {
            continue;
        };
        let parsed = parse_source(&text, lang);
        for f in parsed.props_factories {
            if f.method_name == method_name
                && (f.owner_name == actor_name
                    || f.target_actor_name.as_deref() == Some(actor_name))
            {
                out.push(Location { path: loc.path.clone(), range: f.name_range });
            }
        }
    }
    out
}

fn find_type_definitions(project: &Project, type_name: &str, actors_only: bool) -> Vec<Location> {
    let mut candidate_paths = Vec::new();
    let mut seen_candidates = HashSet::new();
    if let Ok(symbols) = project.symbols(type_name, 50) {
        for sym in symbols {
            if sym.name == type_name
                && is_type_symbol_kind(&sym.kind)
                && seen_candidates.insert(sym.location.path.clone())
            {
                candidate_paths.push(sym.location.path);
            }
        }
    }

    if candidate_paths.is_empty() {
        let query = TextQuery {
            pattern: type_name.to_owned(),
            regex: false,
            case_sensitive: true,
            whole_word: true,
            include: vec![
                "**/*.java".into(),
                "**/*.kt".into(),
                "**/*.scala".into(),
            ],
            exclude: vec![],
        };
        if let Ok(search) = project.search_text(&query, 50) {
            for m in search.matches {
                if seen_candidates.insert(m.location.path.clone()) {
                    candidate_paths.push(m.location.path);
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut budget = NavBudget::new(25);
    for path in candidate_paths {
        if !budget.take_file() {
            break;
        }
        let Some(text) = read_source_bounded(project, &path) else {
            continue;
        };
        let Some(lang) = SourceLang::from_path(&path) else {
            continue;
        };
        let parsed = parse_source(&text, lang);
        if actors_only {
            for actor in parsed.actors {
                if actor.name == type_name {
                    out.push(Location { path: path.clone(), range: actor.name_range });
                }
            }
        } else {
            for decl in parsed.all_types {
                if decl.name == type_name {
                    out.push(Location { path: path.clone(), range: decl.name_range });
                }
            }
        }
    }
    out
}

pub fn project_of(path: &str) -> Option<Project> {
    host::projects()
        .ok()?
        .into_iter()
        .filter_map(|p| {
            let root = p.root().ok()?;
            let matches = path.strip_prefix(&root).is_some_and(|rest| {
                rest.is_empty() || root.ends_with(['/', '\\']) || rest.starts_with(['/', '\\'])
            });
            matches.then_some((root.len(), p))
        })
        .min_by_key(|(len, _)| *len)
        .map(|(_, p)| p)
}

fn parse_gutter_arg(arg: &str) -> Option<(String, u32, String, String)> {
    let mut parts = arg.splitn(4, '|');
    let path = parts.next()?.to_owned();
    let line = parts.next()?.parse::<u32>().ok()?;
    let name = parts.next()?.to_owned();
    let fqn = parts.next().unwrap_or(&name).to_owned();
    Some((path, line, name, fqn))
}

fn contains_pos(r: Range, p: Position) -> bool {
    !pos_lt(p, r.start) && !pos_lt(r.end, p)
}

fn pos_lt(a: Position, b: Position) -> bool {
    a.line < b.line || (a.line == b.line && a.character < b.character)
}

fn is_hocon_usage_line(line: &str, needle: &str, full_key: Option<&str>) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
        return false;
    }
    let Some((lhs, rhs)) = trimmed.split_once('=').or_else(|| trimmed.split_once(':')) else {
        return false;
    };
    let lhs_key = lhs.trim().trim_matches('"');
    if lhs_key == needle || full_key.is_some_and(|fk| lhs_key == fk) {
        return false;
    }
    let rhs_clean = rhs.trim().trim_matches('"');
    let is_ref_attr = matches!(lhs_key, "dispatcher" | "mailbox" | "delegate")
        && (rhs_clean == needle || full_key.is_some_and(|fk| rhs_clean == fk));
    let is_subst = rhs.contains("${")
        && (rhs.contains(needle) || full_key.is_some_and(|fk| rhs.contains(fk)));
    is_ref_attr || is_subst
}

fn find_actor_ref_targets_in_file(
    text: &str,
    lang: SourceLang,
    owner_name: &str,
    field_name: &str,
    decl_line: u32,
) -> (Vec<String>, Vec<(Range, String)>) {
    let parsed = parse_source(text, lang);
    let tokens = crate::parser::tokenize(text, lang);
    let mut positions = crate::parser::Positions::new(text);
    let lines: Vec<&str> = text.lines().collect();

    let mut actor_names = Vec::new();
    let mut assign_sites = Vec::new();
    let mut type_stack: Vec<(String, usize)> = Vec::new();
    let mut var_types: Vec<(String, String, usize)> = Vec::new();
    let mut shadowed_locals: Vec<(String, usize)> = Vec::new();
    let mut pending_fn_params: Vec<String> = Vec::new();
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut pending_scope: Option<(usize, String)> = None;

    for i in 0..tokens.len() {
        let tok = tokens[i];
        match tok.text {
            "(" => {
                if paren_depth == 0
                    && pending_scope.is_none()
                    && i > 0
                    && tokens[i - 1].is_ident()
                    && ((i >= 2 && matches!(tokens[i - 2].text, "fun" | "def"))
                        || tokens[i - 1].text == "constructor"
                        || (lang == SourceLang::Java
                            && i >= 2
                            && tokens[i - 2].is_ident()
                            && !matches!(tokens[i - 2].text, "new" | "return" | "throw")))
                    && let Some(close_p) = crate::parser::matching_delimiter(&tokens, i, "(", ")")
                {
                    pending_fn_params = crate::parser::extract_param_names(&tokens[i + 1..close_p], lang);
                }
                paren_depth += 1;
                continue;
            }
            ")" => {
                paren_depth = paren_depth.saturating_sub(1);
                continue;
            }
            "{" => {
                brace_depth += 1;
                if let Some((open_idx, scope_name)) = pending_scope.as_ref()
                    && *open_idx == i
                {
                    type_stack.push((scope_name.clone(), brace_depth));
                    pending_scope = None;
                    pending_fn_params.clear();
                } else {
                    for pname in pending_fn_params.drain(..) {
                        shadowed_locals.push((pname, brace_depth));
                    }
                    // Also record Kotlin/Scala lambda parameters `{ a, b -> ... }`.
                    if matches!(lang, SourceLang::Kotlin | SourceLang::Scala) {
                        for p in extract_lambda_param_names(&tokens, i + 1) {
                            shadowed_locals.push((p, brace_depth));
                        }
                    }
                }
                continue;
            }
            "}" => {
                brace_depth = brace_depth.saturating_sub(1);
                pending_fn_params.clear();
                while type_stack.last().is_some_and(|(_, d)| *d > brace_depth) {
                    type_stack.pop();
                }
                while var_types.last().is_some_and(|(_, _, d)| *d > brace_depth) {
                    var_types.pop();
                }
                while shadowed_locals.last().is_some_and(|(_, d)| *d > brace_depth) {
                    shadowed_locals.pop();
                }
                continue;
            }
            ";" if paren_depth == 0 => {
                pending_fn_params.clear();
            }
            _ => {}
        }

        // Track entering class/object/interface/trait bodies at paren_depth == 0.
        if paren_depth == 0
            && tok.is_ident()
            && matches!(tok.text, "class" | "object" | "interface" | "trait")
            && !tokens
                .get(i.wrapping_sub(1))
                .is_some_and(|p| matches!(p.text, "." | ":"))
        {
            pending_fn_params.clear();
            let is_companion = lang == SourceLang::Kotlin
                && tok.text == "object"
                && tokens
                    .get(i.wrapping_sub(1))
                    .is_some_and(|p| p.is_ident() && p.text == "companion");
            let scope_name = if is_companion {
                type_stack.last().map(|(n, _)| n.clone()).unwrap_or_default()
            } else if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident()) {
                name_tok.clean_ident().to_owned()
            } else {
                String::new()
            };
            if !scope_name.is_empty() {
                let mut scan = if is_companion { i + 1 } else { i + 2 };
                let mut p_bal = 0usize;
                let mut a_bal = 0usize;
                while scan < tokens.len() {
                    let t = tokens[scan];
                    match t.text {
                        "(" | "[" => p_bal += 1,
                        ")" | "]" => p_bal = p_bal.saturating_sub(1),
                        "<" if p_bal == 0 => a_bal += 1,
                        ">" if p_bal == 0 => a_bal = a_bal.saturating_sub(1),
                        "{" if p_bal == 0 && a_bal == 0 => {
                            pending_scope = Some((scan, scope_name));
                            break;
                        }
                        ";" | "}" if p_bal == 0 && a_bal == 0 => break,
                        _ => {}
                    }
                    scan += 1;
                }
            }
            continue;
        }

        // Record simple local/param/property variable types (`x: Owner`, `val x = Owner(...)`, `Owner x`).
        if tok.is_ident()
            && tokens.get(i + 1).map(|t| t.text) == Some(":")
            && let Some(ty_tok) = tokens.get(i + 2).filter(|t| t.is_ident())
        {
            let mut cur = i + 2;
            while cur + 2 < tokens.len() && tokens[cur + 1].text == "." && tokens[cur + 2].is_ident() {
                cur += 2;
            }
            let _ = ty_tok;
            let ty = tokens[cur].clean_ident().to_owned();
            var_types.push((tok.clean_ident().to_owned(), ty, brace_depth));
        } else if paren_depth == 0
            && tok.is_ident()
            && matches!(tok.text, "val" | "var")
            && let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident())
            && tokens.get(i + 2).map(|t| t.text) == Some("=")
            && let Some(rhs_tok) = tokens.get(i + 3).filter(|t| t.is_ident())
            && rhs_tok.clean_ident().chars().next().is_some_and(|c| c.is_uppercase())
            && tokens.get(i + 4).map(|t| t.text) == Some("(")
        {
            var_types.push((
                name_tok.clean_ident().to_owned(),
                rhs_tok.clean_ident().to_owned(),
                brace_depth,
            ));
        } else if lang == SourceLang::Java
            && paren_depth == 0
            && tok.is_ident()
            && tok.clean_ident().chars().next().is_some_and(|c| c.is_uppercase())
            && let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident())
            && tokens.get(i + 2).is_some_and(|t| matches!(t.text, "=" | ";"))
        {
            var_types.push((
                name_tok.clean_ident().to_owned(),
                tok.clean_ident().to_owned(),
                brace_depth,
            ));
        }

        // Track local variable declarations inside method/block scopes (`brace_depth > owner_depth`)
        // so writes to a shadowing local variable do not resolve to the class field.
        let owner_depth = type_stack.last().map(|(_, d)| *d).unwrap_or(0);
        if paren_depth == 0 && brace_depth > owner_depth {
            if matches!(lang, SourceLang::Kotlin | SourceLang::Scala)
                && tok.is_ident()
                && matches!(tok.text, "val" | "var")
            {
                if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident()) {
                    shadowed_locals.push((name_tok.clean_ident().to_owned(), brace_depth));
                } else if tokens.get(i + 1).map(|t| t.text) == Some("(")
                    && let Some(close_p) = crate::parser::matching_delimiter(&tokens, i + 1, "(", ")")
                {
                    for t in &tokens[i + 2..close_p] {
                        if t.is_ident() && !matches!(t.text, "val" | "var") {
                            shadowed_locals.push((t.clean_ident().to_owned(), brace_depth));
                        }
                    }
                }
            } else if lang == SourceLang::Java
                && tok.is_ident()
                && !matches!(
                    tok.text,
                    "return" | "throw" | "new" | "else" | "case" | "package" | "import" | "this"
                )
                && let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident())
                && tokens.get(i + 2).is_some_and(|t| matches!(t.text, "=" | ";"))
                && (i == 0
                    || matches!(tokens[i - 1].text, ";" | "{" | "}" | "final")
                    || text[tokens[i - 1].end..tok.start].contains('\n'))
            {
                shadowed_locals.push((name_tok.clean_ident().to_owned(), brace_depth));
            }
        }

        if !tok.is_ident() || tok.clean_ident() != field_name || paren_depth != 0 {
            continue;
        }

        let current_owner = type_stack.last().map(|(n, _)| n.as_str()).unwrap_or("");
        let owner_matches = owner_name.is_empty() || current_owner == owner_name;
        let is_shadowed = shadowed_locals.iter().any(|(n, _)| n == field_name);

        let (assign_start_tok, eq_idx, is_decl_init) = if tokens.get(i + 1).map(|t| t.text) == Some("=") {
            if i >= 2 && tokens[i - 1].text == "." && tokens[i - 2].text == "this" {
                if !owner_matches {
                    continue;
                }
                (i - 2, i + 1, false)
            } else if i >= 4
                && tokens[i - 1].text == "."
                && tokens[i - 2].is_ident()
                && tokens[i - 3].text == "@"
                && tokens[i - 4].text == "this"
            {
                if !owner_name.is_empty() && tokens[i - 2].clean_ident() != owner_name {
                    continue;
                }
                (i - 4, i + 1, false)
            } else if i >= 2 && tokens[i - 1].text == "." && tokens[i - 2].is_ident() {
                let recv = tokens[i - 2].clean_ident();
                let at_stmt_start = i == 2
                    || matches!(tokens[i - 3].text, ";" | "{" | "}")
                    || text[tokens[i - 3].end..tokens[i - 2].start].contains('\n');
                if !at_stmt_start {
                    continue;
                }
                let known_ty = var_types
                    .iter()
                    .rev()
                    .find(|(n, _, _)| n == recv)
                    .map(|(_, ty, _)| ty.as_str());
                let recv_matches = if !owner_name.is_empty() {
                    known_ty.map_or_else(
                        || recv == owner_name || recv.to_ascii_lowercase().contains(&owner_name.to_ascii_lowercase()),
                        |ty| ty == owner_name,
                    )
                } else {
                    true
                };
                if !recv_matches {
                    continue;
                }
                (i - 2, i + 1, false)
            } else if i > 0 && tokens[i - 1].text == "." {
                continue;
            } else if i == 0
                || matches!(tokens[i - 1].text, ";" | "{" | "}")
                || text[tokens[i - 1].end..tok.start].contains('\n')
            {
                if !owner_matches || is_shadowed {
                    continue;
                }
                (i, i + 1, false)
            } else if matches!(tokens[i - 1].text, "val" | "var" | "ActorRef" | "ActorSelection") {
                if !owner_matches || brace_depth != owner_depth {
                    continue;
                }
                (i, i + 1, true)
            } else {
                continue;
            }
        } else if i > 0
            && matches!(tokens[i - 1].text, "val" | "var")
            && tokens.get(i + 1).map(|t| t.text) == Some(":")
        {
            if !owner_matches || brace_depth != owner_depth {
                continue;
            }
            let mut k = i + 2;
            while k < tokens.len()
                && !matches!(tokens[k].text, "=" | ";" | "{" | "}")
                && !text[tokens[k - 1].end..tokens[k].start].contains('\n')
            {
                k += 1;
            }
            if tokens.get(k).map(|t| t.text) == Some("=") {
                (i, k, true)
            } else {
                continue;
            }
        } else {
            continue;
        };

        let mut rhs_end = eq_idx + 1;
        let mut p_depth = 0usize;
        let mut b_depth = 0usize;
        while rhs_end < tokens.len() {
            let t = tokens[rhs_end];
            match t.text {
                "(" | "[" => p_depth += 1,
                ")" | "]" => p_depth = p_depth.saturating_sub(1),
                "{" => b_depth += 1,
                "}" if b_depth > 0 => b_depth -= 1,
                ";" | "}" if p_depth == 0 && b_depth == 0 => break,
                _ => {}
            }
            if p_depth == 0 && b_depth == 0 && rhs_end > eq_idx + 1 {
                let gap = &text[tokens[rhs_end - 1].end..t.start];
                if gap.contains('\n')
                    && !matches!(tokens[rhs_end - 1].text, "." | "=" | "(" | "," | "+")
                    && !matches!(t.text, ".")
                {
                    break;
                }
            }
            rhs_end += 1;
        }

        let rhs_end_byte = tokens[rhs_end.saturating_sub(1)].end;
        let stmt_start_line = positions.of(tokens[assign_start_tok].start).line;
        let rhs_end_line = positions.of(rhs_end_byte).line;

        for s in &parsed.spawn_calls {
            if let Some(name) = s.actor_class_name.as_deref()
                && s.call_range.start.line >= stmt_start_line
                && s.call_range.start.line <= rhs_end_line
                && !actor_names.iter().any(|a| a == name)
            {
                actor_names.push(name.to_owned());
            }
        }
        for p in &parsed.props_calls {
            if let Some(name) = p.actor_class_name.as_deref()
                && p.call_range.start.line >= stmt_start_line
                && p.call_range.start.line <= rhs_end_line
                && !actor_names.iter().any(|a| a == name)
            {
                actor_names.push(name.to_owned());
            }
        }

        let assign_range = positions.range(tokens[assign_start_tok].start, tok.end);
        if !is_decl_init && assign_range.start.line != decl_line {
            let preview = lines
                .get(assign_range.start.line as usize)
                .map_or("", |l| l.trim())
                .to_owned();
            assign_sites.push((assign_range, preview));
        }
    }

    (actor_names, assign_sites)
}

fn extract_lambda_param_names(tokens: &[crate::parser::Token<'_>], start_idx: usize) -> Vec<String> {
    let mut names = Vec::new();
    let mut k = start_idx;
    let limit = (start_idx + 24).min(tokens.len());
    while k + 1 < limit {
        let t = tokens[k];
        if (t.text == "-" || t.text == "=") && tokens[k + 1].text == ">" {
            return names;
        }
        if matches!(t.text, ";" | "{" | "}" | "(" | ")" | "val" | "var" | "return") {
            return Vec::new();
        }
        if t.is_ident() && !tokens.get(k.wrapping_sub(1)).is_some_and(|p| p.text == ":") {
            names.push(t.clean_ident().to_owned());
        }
        k += 1;
    }
    Vec::new()
}

fn is_other_actor_ref_decl_line(trimmed: &str, field_name: &str) -> bool {
    trimmed.contains(&format!("{field_name}: ActorRef"))
        || trimmed.contains(&format!("{field_name} : ActorRef"))
        || trimmed.contains(&format!("{field_name}: ActorSelection"))
        || trimmed.contains(&format!("ActorRef {field_name}"))
        || trimmed.contains(&format!("ActorSelection {field_name}"))
}

fn matches_cross_file_owner_assign(trimmed: &str, owner_name: &str, field_name: &str) -> bool {
    if owner_name.is_empty() {
        return true;
    }
    let owner_lower = owner_name.to_ascii_lowercase();
    let needle = format!(".{field_name}");
    let Some(pos) = trimmed.find(&needle) else {
        return false;
    };
    let before = trimmed[..pos].trim_end();
    let recv: String = before
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    !recv.is_empty() && recv != "this" && recv.to_ascii_lowercase().contains(&owner_lower)
}
