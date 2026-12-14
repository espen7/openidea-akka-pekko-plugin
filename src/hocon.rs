//! Fast structural HOCON (`.conf`) parser and project configuration index.

use crate::framework::ALL_FRAMEWORKS;
use crate::parser::Positions;
use openidea_plugin::{Position, Project, Range};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const MAX_CONF_FILE_BYTES: usize = 512 * 1024;
const HOCON_INDEX_BUDGET: Duration = Duration::from_millis(2000);

/// Built-in default dispatchers that do not require an entry in `application.conf`.
const BUILTIN_DISPATCHERS: &[&str] = &[
    "default-dispatcher",
    "akka.actor.default-dispatcher",
    "akka.actor.default-blocking-io-dispatcher",
    "akka.actor.internal-dispatcher",
    "pekko.actor.default-dispatcher",
    "pekko.actor.default-blocking-io-dispatcher",
    "pekko.actor.internal-dispatcher",
    "io.github.espen7.tapio.actor.default-dispatcher",
    "io.github.espen7.tapio.actor.default-blocking-io-dispatcher",
];

pub fn is_hocon_document(path: &str, language: &str) -> bool {
    language == "hocon" || path.to_ascii_lowercase().ends_with(".conf")
}

pub fn is_builtin_dispatcher(key: &str) -> bool {
    BUILTIN_DISPATCHERS.contains(&key)
}

const BUILTIN_MAILBOXES: &[&str] = &[
    "default-mailbox",
    "akka.actor.default-mailbox",
    "pekko.actor.default-mailbox",
    "io.github.espen7.tapio.actor.default-mailbox",
];

pub fn is_builtin_mailbox(key: &str) -> bool {
    BUILTIN_MAILBOXES.contains(&key)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoconEntry {
    pub full_key: String,
    pub leaf_key: String,
    pub key_range: Range,
    pub value_raw: Option<String>,
    pub value_range: Option<Range>,
    pub is_object: bool,
    pub looks_like_dispatcher: bool,
    pub looks_like_mailbox: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoconClassRef {
    pub fqn: String,
    pub simple_name: String,
    pub range: Range,
    pub context: HoconRefContext,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoconRefContext {
    SerializationBinding,
    Serializer,
    Mailbox,
    Router,
    Provider,
    ClassAttr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoconDispatcherRef {
    pub key: String,
    pub range: Range,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoconRouterRef {
    pub deployment_path: String,
    pub router_type: String,
    pub range: Range,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedHocon {
    pub entries: Vec<HoconEntry>,
    pub class_refs: Vec<HoconClassRef>,
    pub dispatcher_refs: Vec<HoconDispatcherRef>,
    pub mailbox_refs: Vec<HoconDispatcherRef>,
    pub router_refs: Vec<HoconRouterRef>,
    pub allow_java_serialization_off: bool,
    pub serialization_bound_types: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokKind {
    Word,
    String { inner_start: usize, inner_end: usize },
    Punct,
}

#[derive(Clone, Copy, Debug)]
struct HTok<'a> {
    text: &'a str,
    start: usize,
    end: usize,
    kind: TokKind,
}

impl<'a> HTok<'a> {
    fn value(&self, full_text: &'a str) -> &'a str {
        match self.kind {
            TokKind::String { inner_start, inner_end } => &full_text[inner_start..inner_end],
            _ => self.text,
        }
    }

    fn value_offsets(&self) -> (usize, usize) {
        match self.kind {
            TokKind::String { inner_start, inner_end } => (inner_start, inner_end),
            _ => (self.start, self.end),
        }
    }
}

fn tokenize_hocon(text: &str) -> Vec<HTok<'_>> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let rest = &text[i..];
        let ch = rest.chars().next().unwrap();

        if ch == '\n' {
            out.push(HTok { text: "\n", start: i, end: i + 1, kind: TokKind::Punct });
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if ch == '#' || rest.starts_with("//") {
            i = rest.find('\n').map_or(text.len(), |n| i + n);
            continue;
        }
        if let Some(after) = rest.strip_prefix("\"\"\"") {
            let inner_start = i + 3;
            let (inner_end, end) = match after.find("\"\"\"") {
                Some(rel) => (inner_start + rel, inner_start + rel + 3),
                None => (text.len(), text.len()),
            };
            out.push(HTok {
                text: &text[i..end],
                start: i,
                end,
                kind: TokKind::String { inner_start, inner_end },
            });
            i = end;
            continue;
        }
        if ch == '"' {
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j += 1;
                    if j < bytes.len() {
                        j += text[j..].chars().next().unwrap().len_utf8();
                    }
                } else if bytes[j] == b'"' {
                    out.push(HTok {
                        text: &text[i..j + 1],
                        start: i,
                        end: j + 1,
                        kind: TokKind::String { inner_start: i + 1, inner_end: j },
                    });
                    i = j + 1;
                    break;
                } else if bytes[j] == b'\n' {
                    out.push(HTok {
                        text: &text[i..j],
                        start: i,
                        end: j,
                        kind: TokKind::String { inner_start: i + 1, inner_end: j },
                    });
                    i = j;
                    break;
                } else {
                    j += text[j..].chars().next().unwrap().len_utf8();
                }
            }
            if j >= bytes.len() && i < bytes.len() && bytes[i] == b'"' {
                out.push(HTok {
                    text: &text[i..],
                    start: i,
                    end: text.len(),
                    kind: TokKind::String { inner_start: i + 1, inner_end: text.len() },
                });
                i = text.len();
            }
            continue;
        }
        if matches!(ch, '{' | '}' | '[' | ']' | '=' | ':' | ',' | '+' | '$') {
            if rest.starts_with("+=") || rest.starts_with(":=") {
                out.push(HTok { text: &text[i..i + 2], start: i, end: i + 2, kind: TokKind::Punct });
                i += 2;
            } else {
                let end = i + ch.len_utf8();
                out.push(HTok { text: &text[i..end], start: i, end, kind: TokKind::Punct });
                i = end;
            }
            continue;
        }

        // Unquoted HOCON word/path token (stops before whitespace, comments, or delimiters).
        let mut j = i;
        while j < bytes.len() {
            let sub = &text[j..];
            let c = sub.chars().next().unwrap();
            if c.is_whitespace()
                || matches!(c, '#' | '{' | '}' | '[' | ']' | '=' | ':' | ',' | '"')
                || sub.starts_with("//")
                || sub.starts_with("+=")
            {
                break;
            }
            j += c.len_utf8();
        }
        if j > i {
            out.push(HTok { text: &text[i..j], start: i, end: j, kind: TokKind::Word });
            i = j;
        } else {
            let end = i + ch.len_utf8();
            out.push(HTok { text: &text[i..end], start: i, end, kind: TokKind::Punct });
            i = end;
        }
    }

    out
}

pub fn parse_hocon(text: &str) -> ParsedHocon {
    let tokens = tokenize_hocon(text);
    let mut positions = Positions::new(text);
    let mut parsed = ParsedHocon::default();

    let mut path_stack: Vec<String> = Vec::new();
    let mut array_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        if matches!(tok.text, "\n" | ",") {
            i += 1;
            continue;
        }
        if tok.text == "[" {
            array_depth += 1;
            i += 1;
            continue;
        }
        if tok.text == "]" {
            array_depth = array_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if tok.text == "}" {
            if array_depth == 0 {
                path_stack.pop();
            }
            i += 1;
            continue;
        }
        if array_depth > 0 {
            i += 1;
            continue;
        }

        // Skip `include "..."` directives cleanly.
        if tok.kind == TokKind::Word && tok.text == "include" {
            while i < tokens.len() && tokens[i].text != "\n" {
                i += 1;
            }
            continue;
        }

        if !matches!(tok.kind, TokKind::Word | TokKind::String { .. }) {
            i += 1;
            continue;
        }

        let raw_key = tok.value(text).trim().to_owned();
        if raw_key.is_empty() {
            i += 1;
            continue;
        }

        let (key_s, key_e) = tok.value_offsets();
        let key_range = positions.range(key_s, key_e);

        // Look ahead for `{` or `=` / `:` / `+=` / `:=`.
        let next = tokens.get(i + 1).map(|t| t.text);
        let full_key = build_full_key(&path_stack, &raw_key);

        if next == Some("{") || (matches!(next, Some("=") | Some(":") | Some("+=") | Some(":=")) && tokens.get(i + 2).is_some_and(|t| t.text == "{")) {
            let step = if next == Some("{") { 2 } else { 3 };
            if matches!(
                raw_key.as_str(),
                "fork-join-executor"
                    | "thread-pool-executor"
                    | "affinity-pool-executor"
                    | "instrumented-executor"
            ) && !path_stack.is_empty()
            {
                let parent_key = path_stack.join(".");
                if let Some(parent) = parsed
                    .entries
                    .iter_mut()
                    .rev()
                    .find(|e| e.is_object && e.full_key == parent_key)
                {
                    parent.looks_like_dispatcher = true;
                }
            }
            let prev_disp = parsed
                .entries
                .iter()
                .any(|e| e.full_key == full_key && e.looks_like_dispatcher);
            let prev_mbox = parsed
                .entries
                .iter()
                .any(|e| e.full_key == full_key && e.looks_like_mailbox);
            let looks_like_dispatcher = prev_disp || raw_key.contains("dispatcher");
            let looks_like_mailbox = prev_mbox || raw_key.contains("mailbox");
            parsed.entries.push(HoconEntry {
                full_key: full_key.clone(),
                leaf_key: raw_key.clone(),
                key_range,
                value_raw: None,
                value_range: None,
                is_object: true,
                looks_like_dispatcher,
                looks_like_mailbox,
            });
            path_stack.push(raw_key);
            i += step;
            continue;
        }

        if matches!(next, Some("=") | Some(":") | Some("+=") | Some(":=")) {
            // Collect scalar value tokens up to end of line / `,` / `}`.
            let val_start_idx = i + 2;
            let mut val_end_idx = val_start_idx;
            let mut bracket_bal = 0usize;
            while val_end_idx < tokens.len() {
                let t = tokens[val_end_idx];
                match t.text {
                    "[" | "{" => bracket_bal += 1,
                    "]" | "}" if bracket_bal > 0 => bracket_bal -= 1,
                    "\n" | "," | "}" if bracket_bal == 0 => break,
                    _ => {}
                }
                val_end_idx += 1;
            }

            let val_slice = &tokens[val_start_idx..val_end_idx];
            let (value_raw, value_range) = extract_scalar_value(text, val_slice, &mut positions);
            let parent_full_key = path_stack.join(".");

            // Detect dispatcher section (`type = Dispatcher` / `executor = ...`).
            if matches!(raw_key.as_str(), "type" | "executor")
                && value_raw.as_deref().is_some_and(|v| {
                    let lower = v.to_ascii_lowercase();
                    v == "Dispatcher"
                        || v == "PinnedDispatcher"
                        || lower.contains("dispatcher")
                        || lower.contains("executor")
                })
                && !parent_full_key.is_empty()
                && let Some(parent) = parsed
                    .entries
                    .iter_mut()
                    .rev()
                    .find(|e| e.is_object && e.full_key == parent_full_key)
            {
                parent.looks_like_dispatcher = true;
            }

            // Detect mailbox section (`mailbox-type` / `mailbox-capacity` / `mailbox-push-timeout-time`).
            if matches!(
                raw_key.as_str(),
                "mailbox-type" | "mailbox-capacity" | "mailbox-push-timeout-time"
            ) && !parent_full_key.is_empty()
                && let Some(parent) = parsed
                    .entries
                    .iter_mut()
                    .rev()
                    .find(|e| e.is_object && e.full_key == parent_full_key)
            {
                parent.looks_like_mailbox = true;
            }

            let subst_disp = value_raw.as_deref().is_some_and(|v| {
                v.starts_with("${") && v.to_ascii_lowercase().contains("dispatcher")
            });
            let subst_mbox = value_raw.as_deref().is_some_and(|v| {
                v.starts_with("${") && v.to_ascii_lowercase().contains("mailbox")
            });

            record_semantics(
                &path_stack,
                &full_key,
                &raw_key,
                key_range,
                value_raw.as_deref(),
                value_range,
                &mut parsed,
            );

            parsed.entries.push(HoconEntry {
                full_key,
                leaf_key: raw_key,
                key_range,
                value_raw,
                value_range,
                is_object: false,
                looks_like_dispatcher: subst_disp,
                looks_like_mailbox: subst_mbox,
            });

            i = val_end_idx;
            continue;
        }

        i += 1;
    }

    parsed
}

fn build_full_key(stack: &[String], key: &str) -> String {
    if stack.is_empty() {
        key.to_owned()
    } else {
        format!("{}.{}", stack.join("."), key)
    }
}

fn extract_scalar_value(
    text: &str,
    val_slice: &[HTok<'_>],
    positions: &mut Positions<'_>,
) -> (Option<String>, Option<Range>) {
    if val_slice.is_empty() {
        return (None, None);
    }
    if val_slice.len() == 1 {
        let t = val_slice[0];
        let (s, e) = t.value_offsets();
        return (Some(t.value(text).trim().to_owned()), Some(positions.range(s, e)));
    }
    let first = val_slice.first().unwrap();
    let last = val_slice.last().unwrap();
    let raw = text[first.start..last.end].trim().to_owned();
    (Some(raw), Some(positions.range(first.start, last.end)))
}

fn record_semantics(
    path_stack: &[String],
    full_key: &str,
    raw_key: &str,
    key_range: Range,
    value_raw: Option<&str>,
    value_range: Option<Range>,
    parsed: &mut ParsedHocon,
) {
    let parent_joined = path_stack.join(".");

    // 1. `allow-java-serialization = off`
    if full_key.ends_with(".actor.allow-java-serialization")
        && value_raw.is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "off" | "false" | "no"))
    {
        parsed.allow_java_serialization_off = true;
    }

    // 2. Keys inside `*.actor.serialization-bindings { "com.foo.Msg" = jackson-cbor }`
    if parent_joined.ends_with(".serialization-bindings") && looks_like_fqn(raw_key) {
        let simple = raw_key.rsplit('.').next().unwrap_or(raw_key).to_owned();
        parsed.serialization_bound_types.push(raw_key.to_owned());
        parsed.class_refs.push(HoconClassRef {
            fqn: raw_key.to_owned(),
            simple_name: simple,
            range: key_range,
            context: HoconRefContext::SerializationBinding,
        });
    }

    let Some(val) = value_raw else {
        return;
    };
    let Some(vrange) = value_range else {
        return;
    };

    // 3. `serializers { my-ser = "com.foo.MySerializer" }`
    if parent_joined.ends_with(".serializers") && looks_like_fqn(val) {
        parsed.class_refs.push(HoconClassRef {
            fqn: val.to_owned(),
            simple_name: val.rsplit('.').next().unwrap_or(val).to_owned(),
            range: vrange,
            context: HoconRefContext::Serializer,
        });
    }

    // 4. `mailbox-type = "com.foo.CustomMailbox"`
    if raw_key == "mailbox-type" && looks_like_fqn(val) {
        parsed.class_refs.push(HoconClassRef {
            fqn: val.to_owned(),
            simple_name: val.rsplit('.').next().unwrap_or(val).to_owned(),
            range: vrange,
            context: HoconRefContext::Mailbox,
        });
    }

    // 5. `router = round-robin-pool` / `router = "com.foo.CustomRouter"`
    if raw_key == "router" && !val.is_empty() {
        parsed.router_refs.push(HoconRouterRef {
            deployment_path: parent_joined.clone(),
            router_type: val.to_owned(),
            range: vrange,
        });
        if looks_like_fqn(val) {
            parsed.class_refs.push(HoconClassRef {
                fqn: val.to_owned(),
                simple_name: val.rsplit('.').next().unwrap_or(val).to_owned(),
                range: vrange,
                context: HoconRefContext::Router,
            });
        }
    }

    // 6. `provider = "com.foo.CustomRefProvider"` / `class = "com.foo.Foo"`
    if raw_key == "provider" && looks_like_fqn(val) {
        parsed.class_refs.push(HoconClassRef {
            fqn: val.to_owned(),
            simple_name: val.rsplit('.').next().unwrap_or(val).to_owned(),
            range: vrange,
            context: HoconRefContext::Provider,
        });
    }
    if raw_key == "class" && looks_like_fqn(val) {
        parsed.class_refs.push(HoconClassRef {
            fqn: val.to_owned(),
            simple_name: val.rsplit('.').next().unwrap_or(val).to_owned(),
            range: vrange,
            context: HoconRefContext::ClassAttr,
        });
    }

    // 7. `dispatcher = my-io-dispatcher` / `mailbox = custom-mailbox`
    if raw_key == "dispatcher" && !val.is_empty() {
        parsed.dispatcher_refs.push(HoconDispatcherRef {
            key: val.to_owned(),
            range: vrange,
        });
    }
    if raw_key == "mailbox" && !val.is_empty() {
        parsed.mailbox_refs.push(HoconDispatcherRef {
            key: val.to_owned(),
            range: vrange,
        });
    }
}

pub fn looks_like_fqn(s: &str) -> bool {
    if !s.contains('.') || s.contains(' ') || s.starts_with('/') || s.contains("://") {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() >= 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        })
        && parts
            .last()
            .is_some_and(|last| last.chars().next().is_some_and(|c| c.is_uppercase()))
}

/// Whether `fqn` belongs to framework/JVM library packages rather than project sources.
pub fn is_external_library_fqn(fqn: &str) -> bool {
    let std_prefixes = [
        "java.",
        "javax.",
        "scala.",
        "kotlin.",
        "com.typesafe.",
        "org.slf4j.",
        "ch.qos.",
        "io.netty.",
        "nl.pragmasoft.",
    ];
    if std_prefixes.iter().any(|p| fqn.starts_with(p)) {
        return true;
    }
    ALL_FRAMEWORKS.iter().any(|fw| {
        let prefix = format!("{}.", fw.base_package());
        fqn.starts_with(&prefix)
    })
}

/// Aggregated HOCON view across all `.conf` files in a project, cached by `(root, generation)`.
#[derive(Clone, Debug, Default)]
pub struct ProjectHoconIndex {
    pub root: String,
    pub generation: u64,
    pub files: BTreeMap<String, ParsedHocon>,
    pub all_keys: BTreeSet<String>,
    pub dispatchers: BTreeSet<String>,
    pub mailboxes: BTreeSet<String>,
    pub allow_java_serialization_off: bool,
    pub bound_types: BTreeSet<String>,
    pub bound_simple_names: BTreeSet<String>,
}

impl ProjectHoconIndex {
    pub fn build(project: &Project, generation: u64, root: String) -> Self {
        let mut index = Self {
            root,
            generation,
            ..Self::default()
        };

        let started = Instant::now();
        let Ok(conf_paths) = project.find_files("**/*.conf", 128) else {
            return index;
        };

        for path in conf_paths {
            if started.elapsed() >= HOCON_INDEX_BUDGET {
                break;
            }
            let Ok(text) = project.read_file(&path) else {
                continue;
            };
            if text.len() > MAX_CONF_FILE_BYTES {
                continue;
            }
            let parsed = parse_hocon(&text);
            if parsed.allow_java_serialization_off {
                index.allow_java_serialization_off = true;
            }
            for fqn in &parsed.serialization_bound_types {
                index.bound_types.insert(fqn.clone());
                if let Some(simple) = fqn.rsplit('.').next() {
                    index.bound_simple_names.insert(simple.to_owned());
                }
            }
            for entry in &parsed.entries {
                index.all_keys.insert(entry.full_key.clone());
                if entry.looks_like_dispatcher {
                    index.dispatchers.insert(entry.full_key.clone());
                    index.dispatchers.insert(entry.leaf_key.clone());
                }
                if entry.looks_like_mailbox {
                    index.mailboxes.insert(entry.full_key.clone());
                    index.mailboxes.insert(entry.leaf_key.clone());
                }
            }
            index.files.insert(path, parsed);
        }

        index
    }

    pub fn has_key(&self, key: &str) -> bool {
        self.all_keys.contains(key) || self.dispatchers.contains(key) || self.mailboxes.contains(key)
    }

    pub fn find_key_locations(&self, key: &str) -> Vec<(String, Range)> {
        let mut locs = Vec::new();
        for (path, parsed) in &self.files {
            for entry in &parsed.entries {
                if entry.full_key == key
                    || (entry.looks_like_dispatcher && entry.leaf_key == key)
                    || (entry.looks_like_mailbox && entry.leaf_key == key)
                {
                    locs.push((path.clone(), entry.key_range));
                }
            }
        }
        locs
    }

    pub fn is_type_bound(&self, fqn: &str, simple: &str) -> bool {
        self.bound_types.contains(fqn) || self.bound_simple_names.contains(simple)
    }
}

pub type CachedHelperRoles = Vec<(usize, String, crate::parser::HoconRefKind)>;

#[derive(Default)]
pub struct HoconCache {
    cached: Option<ProjectHoconIndex>,
    meta_root: String,
    meta_generation: u64,
    helper_roles: BTreeMap<(String, String), Option<CachedHelperRoles>>,
    const_values: BTreeMap<String, Option<String>>,
    class_exists: BTreeMap<String, bool>,
}

impl HoconCache {
    fn sync_meta(&mut self, root: &str, generation: u64) {
        if self.meta_root != root || self.meta_generation != generation {
            self.meta_root = root.to_owned();
            self.meta_generation = generation;
            self.helper_roles.clear();
            self.const_values.clear();
            self.class_exists.clear();
        }
    }

    pub fn get_or_refresh(&mut self, project: &Project) -> Option<&ProjectHoconIndex> {
        let root = project.root().ok()?;
        let generation = project.generation().unwrap_or(0);
        self.sync_meta(&root, generation);
        let stale = self
            .cached
            .as_ref()
            .is_none_or(|c| c.root != root || c.generation != generation);
        if stale {
            self.cached = Some(ProjectHoconIndex::build(project, generation, root));
        }
        self.cached.as_ref()
    }

    pub fn sync_project(&mut self, project: &Project) {
        if let Ok(root) = project.root() {
            let generation = project.generation().unwrap_or(0);
            self.sync_meta(&root, generation);
        }
    }

    pub fn get_helper_roles(
        &self,
        receiver: &str,
        method: &str,
    ) -> Option<&Option<CachedHelperRoles>> {
        self.helper_roles
            .get(&(receiver.to_owned(), method.to_owned()))
    }

    pub fn cache_helper_roles(
        &mut self,
        receiver: String,
        method: String,
        roles: Option<CachedHelperRoles>,
    ) {
        self.helper_roles.insert((receiver, method), roles);
    }

    pub fn get_const_value(&self, name: &str) -> Option<&Option<String>> {
        self.const_values.get(name)
    }

    pub fn cache_const_value(&mut self, name: String, value: Option<String>) {
        self.const_values.insert(name, value);
    }

    pub fn get_class_exists(&self, simple_name: &str) -> Option<bool> {
        self.class_exists.get(simple_name).copied()
    }

    pub fn cache_class_exists(&mut self, simple_name: String, exists: bool) {
        self.class_exists.insert(simple_name, exists);
    }

    pub fn invalidate(&mut self) {
        self.cached = None;
        self.helper_roles.clear();
        self.const_values.clear();
        self.class_exists.clear();
    }
}

#[allow(dead_code)]
fn _pos_helper(_: Position) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_hocon_dispatchers_and_serialization_bindings() {
        let conf = r#"
# Application configuration
pekko {
  actor {
    allow-java-serialization = off
    serialization-bindings {
      "com.acme.messages.CborSerializable" = jackson-cbor
      "com.acme.messages.OrderPlaced" = jackson-json
    }
    deployment {
      /order-service {
        dispatcher = my-io-dispatcher
      }
    }
  }
}

my-io-dispatcher {
  type = Dispatcher
  executor = "thread-pool-executor"
  thread-pool-executor {
    fixed-pool-size = 16
  }
}

custom-mailbox {
  mailbox-type = "com.acme.mailbox.PriorityMailbox"
}
"#;
        let parsed = parse_hocon(conf);
        assert!(parsed.allow_java_serialization_off);
        assert!(parsed.entries.iter().any(|e| e.full_key == "my-io-dispatcher" && e.looks_like_dispatcher));
        assert!(parsed.entries.iter().any(|e| e.full_key == "pekko.actor.allow-java-serialization"));
        assert_eq!(parsed.serialization_bound_types.len(), 2);
        assert!(parsed.class_refs.iter().any(|r| {
            r.fqn == "com.acme.messages.OrderPlaced"
                && r.context == HoconRefContext::SerializationBinding
        }));
        assert!(parsed.class_refs.iter().any(|r| {
            r.fqn == "com.acme.mailbox.PriorityMailbox" && r.context == HoconRefContext::Mailbox
        }));
        assert!(parsed.dispatcher_refs.iter().any(|d| d.key == "my-io-dispatcher"));
    }
}
