//! Fast, comment- and string-aware lexical & structural scanner for Java, Kotlin, and Scala
//! Classic Actor source files.

use crate::framework::{
    ActorFramework, ActorKind, DetectedFrameworks, MESSAGE_HANDLER_METHODS, detect_frameworks,
};
use openidea_plugin::{Position, Range};
use std::sync::Arc;

/// Maximum source file size (512 KiB) parsed on the latency-sensitive edit path.
pub const MAX_EDIT_PARSE_BYTES: usize = 512 * 1024;

/// Cheap pre-filter indicating whether a JVM file can produce Akka/Pekko/HOCON results.
pub fn might_contain_akka_or_hocon(text: &str) -> bool {
    text.contains("akka")
        || text.contains("pekko")
        || text.contains("tapio")
        || text.contains("typesafe.config")
        || text.contains("Actor")
}

#[derive(Clone)]
struct CachedParseEntry {
    path: String,
    lang: SourceLang,
    hash: u64,
    text: String,
    parsed: Arc<ParsedFile>,
}

/// Small MRU cache avoiding repeated `parse_source` calls across diagnostics/gutter/code-actions/completion.
#[derive(Default)]
pub struct ParsedFileCache {
    entries: Vec<CachedParseEntry>,
    parse_count: usize,
}

impl ParsedFileCache {
    pub fn get_or_parse_if_relevant(
        &mut self,
        path: &str,
        text: &str,
        lang: SourceLang,
    ) -> Option<Arc<ParsedFile>> {
        if text.len() > MAX_EDIT_PARSE_BYTES || !might_contain_akka_or_hocon(text) {
            return None;
        }
        Some(self.get_or_parse(path, text, lang))
    }

    pub fn get_or_parse(&mut self, path: &str, text: &str, lang: SourceLang) -> Arc<ParsedFile> {
        let hash = fnv1a_64(text.as_bytes());
        if let Some(idx) = self.entries.iter().position(|e| {
            e.hash == hash && e.text.len() == text.len() && e.lang == lang && e.path == path && e.text == text
        }) {
            if idx != 0 {
                let entry = self.entries.remove(idx);
                self.entries.insert(0, entry);
            }
            return Arc::clone(&self.entries[0].parsed);
        }

        self.parse_count += 1;
        let parsed = Arc::new(parse_source(text, lang));
        if text.len() <= MAX_EDIT_PARSE_BYTES {
            self.entries.insert(
                0,
                CachedParseEntry {
                    path: path.to_owned(),
                    lang,
                    hash,
                    text: text.to_owned(),
                    parsed: Arc::clone(&parsed),
                },
            );
            if self.entries.len() > 2 {
                self.entries.truncate(2);
            }
        }
        parsed
    }

    pub fn parse_count(&self) -> usize {
        self.parse_count
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Supported JVM languages in Milestone 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceLang {
    Java,
    Kotlin,
    Scala,
}

impl SourceLang {
    pub fn from_language_id(id: &str) -> Option<Self> {
        match id {
            "java" => Some(Self::Java),
            "kotlin" => Some(Self::Kotlin),
            "scala" => Some(Self::Scala),
            _ => None,
        }
    }

    pub fn from_path(path: &str) -> Option<Self> {
        let ext = path.rsplit('.').next()?.to_ascii_lowercase();
        match ext.as_str() {
            "java" => Some(Self::Java),
            "kt" | "kts" => Some(Self::Kotlin),
            "scala" | "sc" => Some(Self::Scala),
            _ => None,
        }
    }
}

/// Indexed UTF-16 position mapper matching OpenIDEA's 0-based UTF-16 coordinates.
pub struct Positions<'a> {
    text: &'a str,
    line_starts: Vec<usize>,
    is_ascii: bool,
    last_line: usize,
}

impl<'a> Positions<'a> {
    pub fn new(text: &'a str) -> Self {
        let bytes = text.as_bytes();
        let mut line_starts = Vec::with_capacity(bytes.len() / 32 + 1);
        line_starts.push(0);
        for (idx, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            text,
            line_starts,
            is_ascii: text.is_ascii(),
            last_line: 0,
        }
    }

    pub fn of(&mut self, byte_offset: usize) -> Position {
        let target = byte_offset.min(self.text.len());
        let line_idx = if let Some(&cur_start) = self.line_starts.get(self.last_line)
            && target >= cur_start
            && self
                .line_starts
                .get(self.last_line + 1)
                .is_none_or(|&next_start| target < next_start)
        {
            self.last_line
        } else {
            let idx = self.line_starts.partition_point(|&s| s <= target).saturating_sub(1);
            self.last_line = idx;
            idx
        };
        let line_start = self.line_starts[line_idx];
        let col = if self.is_ascii {
            (target - line_start) as u32
        } else {
            let slice = &self.text[line_start..target];
            if slice.is_ascii() {
                (target - line_start) as u32
            } else {
                slice.chars().map(|c| c.len_utf16() as u32).sum()
            }
        };
        Position::new(line_idx as u32, col)
    }

    pub fn range(&mut self, start: usize, end: usize) -> Range {
        Range::new(self.of(start), self.of(end))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Ident,
    StringLit { inner_start: usize, inner_end: usize },
    Punct,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token<'a> {
    pub text: &'a str,
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

impl<'a> Token<'a> {
    pub fn is_ident(&self) -> bool {
        matches!(self.kind, TokenKind::Ident)
    }

    pub fn is_string(&self) -> bool {
        matches!(self.kind, TokenKind::StringLit { .. })
    }

    pub fn clean_ident(&self) -> &'a str {
        self.text.trim_matches('`')
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn skip_block_comment(text: &str, start: usize, nested_comments: bool) -> usize {
    let mut i = start + 2;
    let mut depth = 1usize;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        if nested_comments && text[i..].starts_with("/*") {
            depth += 1;
            i += 2;
        } else if text[i..].starts_with("*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
    }
    text.len()
}

fn scan_quoted_string(text: &str, start: usize) -> (usize, usize, usize) {
    let mut i = start + 1;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 1;
            if i < bytes.len() {
                let ch = text[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
        } else if b == b'"' {
            return (start + 1, i, i + 1);
        } else if b == b'\n' {
            // Unclosed single-line string literal; stop at newline to limit recovery blast radius.
            return (start + 1, i, i);
        } else {
            let ch = text[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
    }
    (start + 1, text.len(), text.len())
}

fn scan_char_literal(text: &str, start: usize, lang: SourceLang) -> Option<usize> {
    let mut i = start + 1;
    let bytes = text.as_bytes();
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'\\' {
        i += 1;
        if i >= bytes.len() {
            return None;
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
        // Handle multi-char escape sequences like \u0041 up to closing quote on same line.
        while i < bytes.len() && bytes[i] != b'\'' && bytes[i] != b'\n' && i - start < 10 {
            let c = text[i..].chars().next().unwrap();
            i += c.len_utf8();
        }
    } else {
        let ch = text[i..].chars().next().unwrap();
        if ch == '\n' || ch == '\'' {
            return None;
        }
        i += ch.len_utf8();
    }
    if i < bytes.len() && bytes[i] == b'\'' {
        Some(i + 1)
    } else if lang == SourceLang::Scala {
        // Scala symbol literal ('foo) is not a char literal.
        None
    } else {
        None
    }
}

pub fn tokenize(text: &str, lang: SourceLang) -> Vec<Token<'_>> {
    let mut out = Vec::new();
    let nested_comments = matches!(lang, SourceLang::Kotlin | SourceLang::Scala);
    let mut i = 0usize;
    let bytes = text.as_bytes();

    while i < bytes.len() {
        let rest = &text[i..];
        let ch = rest.chars().next().unwrap();

        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if rest.starts_with("//") {
            i = rest.find('\n').map_or(text.len(), |n| i + n + 1);
            continue;
        }
        if rest.starts_with("/*") {
            i = skip_block_comment(text, i, nested_comments);
            continue;
        }
        if let Some(after_open) = rest.strip_prefix("\"\"\"") {
            let inner_start = i + 3;
            let (inner_end, end) = match after_open.find("\"\"\"") {
                Some(rel) => (inner_start + rel, inner_start + rel + 3),
                None => (text.len(), text.len()),
            };
            out.push(Token {
                text: &text[i..end],
                start: i,
                end,
                kind: TokenKind::StringLit { inner_start, inner_end },
            });
            i = end;
            continue;
        }
        if ch == '"' {
            let (inner_start, inner_end, end) = scan_quoted_string(text, i);
            out.push(Token {
                text: &text[i..end],
                start: i,
                end,
                kind: TokenKind::StringLit { inner_start, inner_end },
            });
            i = end;
            continue;
        }
        if ch == '\''
            && let Some(end) = scan_char_literal(text, i, lang)
        {
            out.push(Token { text: &text[i..end], start: i, end, kind: TokenKind::Punct });
            i = end;
            continue;
        }
        if lang == SourceLang::Kotlin
            && ch == '`'
            && let Some(rel) = rest[1..].find('`').filter(|&r| !rest[1..1 + r].contains('\n'))
        {
            let end = i + 1 + rel + 1;
            out.push(Token { text: &text[i..end], start: i, end, kind: TokenKind::Ident });
            i = end;
            continue;
        }
        if is_ident_start(ch) {
            let len = rest.find(|c| !is_ident_continue(c)).unwrap_or(rest.len());
            let end = i + len;
            out.push(Token { text: &text[i..end], start: i, end, kind: TokenKind::Ident });
            i = end;
            continue;
        }

        let end = i + ch.len_utf8();
        out.push(Token { text: &text[i..end], start: i, end, kind: TokenKind::Punct });
        i = end;
    }

    out
}

/// Discovered Classic Actor class or object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorClass {
    pub name: String,
    pub fqn: String,
    pub kind: ActorKind,
    pub framework: ActorFramework,
    pub name_range: Range,
    pub header_line: u32,
    pub is_inner_non_static: bool,
    pub is_abstract: bool,
    pub class_keyword_pos: Position,
    pub inner_modifier_range: Option<Range>,
    pub body_start_byte: usize,
    pub body_end_byte: usize,
}

/// `sender()` / `getSender()` captured inside an async callback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SenderCapture {
    pub actor_index: usize,
    pub call_range: Range,
    pub call_text: String,
    pub stmt_insert_pos: Position,
    pub stmt_indent: String,
}

/// Blocking call inside an Actor message handler or default-dispatcher async block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockingCall {
    pub actor_index: usize,
    pub api_name: String,
    pub range: Range,
}

/// `Props` creation call (`Props.create(...)`, `Props(...)`, `Props[...]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropsCall {
    pub actor_class_name: Option<String>,
    pub target_range: Option<Range>,
    pub call_range: Range,
    pub is_anonymous_creator: bool,
    pub is_new_instance_in_class: bool,
    pub enclosing_actor_index: Option<usize>,
}

/// Akka/Pekko `LoggingAdapter` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogCall {
    pub method: String,
    pub range: Range,
    pub placeholder_mismatch: Option<PlaceholderMismatch>,
    pub concatenation_range: Option<Range>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceholderMismatch {
    pub expected: usize,
    pub actual: usize,
    pub template_range: Range,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredType {
    pub name: String,
    pub fqn: String,
    pub name_range: Range,
    pub supertypes: Vec<String>,
}

/// String constant declaration (`const val`, `static final String`, `val`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringConstant {
    pub name: String,
    pub value: String,
    pub range: Range,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoconRefKind {
    Dispatcher,
    Mailbox,
    ConfigPath,
}

/// Code string or constant identifier referencing a HOCON dispatcher, mailbox, or config key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoconCodeRef {
    pub kind: HoconRefKind,
    pub key: String,
    pub const_name: Option<String>,
    pub range: Range,
}

/// Argument passed to a custom `props(...)` / `createProps(...)` helper call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropsHelperArg {
    pub index: usize,
    pub named_param: Option<String>,
    pub key: String,
    pub const_name: Option<String>,
    pub range: Range,
    pub known_kind: Option<HoconRefKind>,
}

/// Call site of a custom `props(...)` helper that may accept dispatcher/mailbox args.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropsHelperCall {
    pub receiver_name: String,
    pub method_name: String,
    pub args: Vec<PropsHelperArg>,
}

/// Actor state method/property returning `Receive` targeted by `context.become(...)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateHandlerMethod {
    pub actor_index: usize,
    pub name: String,
    pub name_range: Range,
    pub body_start_byte: usize,
    pub body_end_byte: usize,
}

/// `context.become(...)` / `unbecome()` transition inside an Actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BehaviorTransition {
    pub actor_index: usize,
    pub target_state_name: Option<String>,
    pub target_range: Option<Range>,
    pub is_unbecome: bool,
    pub call_range: Range,
    pub line: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendKind {
    Tell,
    TellNoSender,
    Ask,
    Bang,
}

/// Message send (`tell`, `tellNoSender`, `!`, `ask`, `?`) with a statically recognizable message type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendCall {
    pub message_type: String,
    pub kind: SendKind,
    pub range: Range,
    pub call_range: Range,
    pub line: u32,
    pub enclosing_actor_index: Option<usize>,
    pub target_ref_hint: Option<String>,
}

/// Message handler branch inside an Actor (`receiveBuilder().match`, `instanceof`, `when is`, Scala `case`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageHandler {
    pub actor_index: usize,
    pub actor_name: String,
    pub message_type: String,
    pub type_range: Range,
    pub line: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventOpKind {
    Publish,
    Subscribe,
    Unsubscribe,
}

/// Akka/Pekko `EventStream` or `EventBus` publish/subscribe operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventBusOp {
    pub kind: EventOpKind,
    pub bus_kind: &'static str,
    pub event_type: String,
    pub range: Range,
    pub call_range: Range,
    pub line: u32,
    pub enclosing_actor_index: Option<usize>,
}

/// Static / companion / object factory method returning `Props`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropsFactoryDecl {
    pub owner_name: String,
    pub method_name: String,
    pub target_actor_name: Option<String>,
    pub params: Vec<String>,
    pub param_roles: Vec<(usize, String, HoconRefKind)>,
    pub name_range: Range,
    pub body_start_byte: usize,
    pub body_end_byte: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnKind {
    ContextChild,
    SystemRoot,
    ClusterSharding,
    ClusterSingleton,
    ClusterSingletonProxy,
    FactoryCall,
}

/// Spawn or sharding registration call (`actorOf`, `ClusterSharding.start`, `ClusterSingletonManager.props`, `Xxx.props(...)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorSpawnCall {
    pub kind: SpawnKind,
    pub actor_class_name: Option<String>,
    pub factory_method_name: Option<String>,
    pub target_range: Option<Range>,
    pub factory_range: Option<Range>,
    pub call_range: Range,
    pub enclosing_actor_index: Option<usize>,
    pub actor_name_arg: Option<String>,
    pub shard_type_name: Option<String>,
    pub singleton_path: Option<String>,
    pub is_proxy: bool,
}

/// Reference to a `ClusterSharding...shardRegion(typeName)` handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShardRegionRef {
    pub type_name: String,
    pub var_name: Option<String>,
    pub range: Range,
}

/// Lightweight Akka/Pekko Router declaration (`FromConfig`, `*Pool`, `*Group`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouterDecl {
    pub kind_name: String,
    pub routee_actor: Option<String>,
    pub actor_name_arg: Option<String>,
    pub range: Range,
    pub line: u32,
}

/// Class/object field or property declaring an `ActorRef` / `ActorSelection`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorRefDecl {
    pub owner_name: String,
    pub name: String,
    pub name_range: Range,
    pub line: u32,
}

/// Complete structural parse result for one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedFile {
    pub package: Option<String>,
    pub imports: Vec<String>,
    pub frameworks: DetectedFrameworks,
    pub all_types: Vec<DeclaredType>,
    pub actors: Vec<ActorClass>,
    pub string_constants: Vec<StringConstant>,
    pub sender_captures: Vec<SenderCapture>,
    pub blocking_calls: Vec<BlockingCall>,
    pub props_calls: Vec<PropsCall>,
    pub props_factories: Vec<PropsFactoryDecl>,
    pub props_helper_calls: Vec<PropsHelperCall>,
    pub spawn_calls: Vec<ActorSpawnCall>,
    pub shard_regions: Vec<ShardRegionRef>,
    pub state_handlers: Vec<StateHandlerMethod>,
    pub behavior_transitions: Vec<BehaviorTransition>,
    pub log_calls: Vec<LogCall>,
    pub hocon_refs: Vec<HoconCodeRef>,
    pub send_calls: Vec<SendCall>,
    pub message_handlers: Vec<MessageHandler>,
    pub event_bus_ops: Vec<EventBusOp>,
    pub routers: Vec<RouterDecl>,
    pub actor_refs: Vec<ActorRefDecl>,
}

/// Lightweight parse extracting only declared types (no Akka/Pekko/string/HOCON scanners).
pub fn parse_types_only(text: &str, lang: SourceLang) -> Vec<DeclaredType> {
    let tokens = tokenize(text, lang);
    let mut positions = Positions::new(text);
    let package = parse_package(&tokens);
    let frameworks = DetectedFrameworks::default();
    let (all_types, _, _) =
        parse_types_and_actors(text, &tokens, lang, package.as_deref(), &frameworks, &mut positions);
    all_types
}

pub fn parse_source(text: &str, lang: SourceLang) -> ParsedFile {
    let tokens = tokenize(text, lang);
    let mut positions = Positions::new(text);

    let package = parse_package(&tokens);
    let imports = parse_imports(&tokens, lang);
    let frameworks = detect_frameworks(&imports, text);
    let has_logging_adapter = has_logging_context(&imports, text, &frameworks);
    let has_scala_future = imports.iter().any(|i| i.starts_with("scala.concurrent.Future"));

    let (all_types, actors, static_spans) =
        parse_types_and_actors(text, &tokens, lang, package.as_deref(), &frameworks, &mut positions);
    let string_constants = if text.contains('"') {
        scan_string_constants(text, &tokens, lang, &mut positions)
    } else {
        Vec::new()
    };
    let (state_handlers, behavior_transitions) =
        scan_state_handlers_and_transitions(text, &tokens, lang, &actors, &mut positions);
    let (sender_captures, blocking_calls) = scan_actor_bodies(
        text,
        &tokens,
        lang,
        &actors,
        &state_handlers,
        has_scala_future,
        &mut positions,
    );
    let props_calls = scan_props_calls(&tokens, lang, &frameworks, &actors, &static_spans, &mut positions);
    let mut hocon_refs = scan_hocon_refs(text, &tokens, &frameworks, &string_constants, &mut positions);
    let props_factories = scan_props_factories(
        text,
        &tokens,
        lang,
        &frameworks,
        &actors,
        &string_constants,
        &mut hocon_refs,
        &mut positions,
    );
    let (spawn_calls, shard_regions) = scan_spawn_calls(
        text,
        &tokens,
        lang,
        &frameworks,
        &actors,
        &props_factories,
        &string_constants,
        &static_spans,
        &mut positions,
    );
    let props_helper_calls = scan_props_helper_calls(
        text,
        &tokens,
        &frameworks,
        &props_factories,
        &string_constants,
        &mut hocon_refs,
        &mut positions,
    );
    let log_calls = if has_logging_adapter {
        scan_log_calls(text, &tokens, &mut positions)
    } else {
        Vec::new()
    };
    let send_calls = scan_send_calls(text, &tokens, lang, &frameworks, &actors, &mut positions);
    let message_handlers =
        scan_message_handlers(&tokens, lang, &actors, &state_handlers, &mut positions);
    let event_bus_ops = scan_event_bus_ops(&tokens, lang, &frameworks, &actors, &mut positions);
    let routers = scan_routers(
        text,
        &tokens,
        lang,
        &frameworks,
        &props_factories,
        &string_constants,
        &mut positions,
    );
    let actor_refs = scan_actor_ref_decls(text, &tokens, lang, &frameworks, &mut positions);

    ParsedFile {
        package,
        imports,
        frameworks,
        all_types,
        actors,
        string_constants,
        sender_captures,
        blocking_calls,
        props_calls,
        props_factories,
        props_helper_calls,
        spawn_calls,
        shard_regions,
        state_handlers,
        behavior_transitions,
        log_calls,
        hocon_refs,
        send_calls,
        message_handlers,
        event_bus_ops,
        routers,
        actor_refs,
    }
}

fn parse_package(tokens: &[Token<'_>]) -> Option<String> {
    let idx = tokens.iter().position(|t| t.is_ident() && t.text == "package")?;
    let mut parts = Vec::new();
    let mut i = idx + 1;
    while let Some(tok) = tokens.get(i) {
        if !tok.is_ident() {
            break;
        }
        parts.push(tok.clean_ident());
        if tokens.get(i + 1).map(|t| t.text) == Some(".") {
            i += 2;
        } else {
            break;
        }
    }
    if parts.is_empty() { None } else { Some(parts.join(".")) }
}

fn parse_imports(tokens: &[Token<'_>], lang: SourceLang) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if !(tokens[i].is_ident() && tokens[i].text == "import") {
            i += 1;
            continue;
        }
        i += 1;
        if tokens.get(i).is_some_and(|t| t.is_ident() && t.text == "static") {
            i += 1;
        }
        let mut prefix = Vec::new();
        while i < tokens.len() {
            let tok = tokens[i];
            if tok.text == "{" && lang == SourceLang::Scala {
                let base = prefix.join(".");
                i += 1;
                while i < tokens.len() && tokens[i].text != "}" {
                    if tokens[i].is_ident() && tokens[i].text != "=>" {
                        let member = tokens[i].clean_ident();
                        // Skip rename target after `=>`.
                        let is_alias = i > 0 && tokens[i - 1].text == "=>";
                        if !is_alias && !base.is_empty() {
                            out.push(format!("{base}.{member}"));
                        }
                    }
                    i += 1;
                }
                i += 1;
                break;
            } else if tok.is_ident() || tok.text == "*" {
                prefix.push(tok.clean_ident());
                if tokens.get(i + 1).map(|t| t.text) == Some(".") {
                    i += 2;
                } else {
                    if !prefix.is_empty() {
                        out.push(prefix.join("."));
                    }
                    i += 1;
                    break;
                }
            } else {
                if !prefix.is_empty() {
                    out.push(prefix.join("."));
                }
                break;
            }
        }
    }
    out
}

fn has_logging_context(imports: &[String], text: &str, frameworks: &DetectedFrameworks) -> bool {
    if frameworks.is_empty() {
        return false;
    }
    imports.iter().any(|imp| {
        imp.contains(".event.")
            || imp.ends_with(".AbstractLoggingActor")
            || imp.ends_with(".ActorLogging")
            || imp.ends_with(".LoggingAdapter")
            || imp.ends_with(".DiagnosticLoggingAdapter")
            || imp.ends_with(".Logging")
    }) || text.contains("AbstractLoggingActor")
        || text.contains("ActorLogging")
        || text.contains("LoggingAdapter")
        || text.contains("DiagnosticLoggingAdapter")
        || text.contains("Logging.getLogger")
        || text.contains("Logging(")
}

#[derive(Clone)]
struct TypeScope {
    name: String,
    is_object: bool,
    brace_depth: usize,
}

pub(crate) fn matching_delimiter(tokens: &[Token<'_>], open_idx: usize, open: &str, close: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok.text == open {
            depth += 1;
        } else if tok.text == close {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

fn matching_angle_bounded(tokens: &[Token<'_>], open_idx: usize, max_tokens: usize) -> Option<usize> {
    let mut depth = 0usize;
    let limit = (open_idx + max_tokens).min(tokens.len());
    for (idx, tok) in tokens.iter().enumerate().take(limit).skip(open_idx) {
        match tok.text {
            "<" => depth += 1,
            ">" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            ";" | "{" | "}" => return None,
            _ => {}
        }
    }
    None
}

fn parse_types_and_actors(
    text: &str,
    tokens: &[Token<'_>],
    lang: SourceLang,
    package: Option<&str>,
    frameworks: &DetectedFrameworks,
    positions: &mut Positions<'_>,
) -> (Vec<DeclaredType>, Vec<ActorClass>, Vec<(usize, usize)>) {
    let mut all_types = Vec::new();
    let mut actors = Vec::new();
    let mut static_spans = Vec::new();
    let mut type_stack: Vec<TypeScope> = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        if tok.text == "{" {
            brace_depth += 1;
            i += 1;
            continue;
        }
        if tok.text == "}" {
            brace_depth = brace_depth.saturating_sub(1);
            while type_stack.last().is_some_and(|s| s.brace_depth > brace_depth) {
                type_stack.pop();
            }
            i += 1;
            continue;
        }

        // Track Kotlin `companion object { ... }` and Java `static ... { ... }` scopes for Props safety
        // only when an Actor framework is present in the file.
        if !frameworks.is_empty()
            && lang == SourceLang::Kotlin
            && tok.is_ident()
            && tok.text == "companion"
            && tokens.get(i + 1).is_some_and(|t| t.is_ident() && t.text == "object")
            && let Some(open_idx) = (i + 2..tokens.len()).find(|&k| tokens[k].text == "{")
            && let Some(close_idx) = matching_delimiter(tokens, open_idx, "{", "}")
        {
            static_spans.push((tokens[open_idx].start, tokens[close_idx].end));
        }
        if !frameworks.is_empty()
            && lang == SourceLang::Java
            && tok.is_ident()
            && tok.text == "static"
            && !tokens.get(i + 1).is_some_and(|t| t.is_ident() && matches!(t.text, "class" | "interface" | "enum"))
            && let Some(open_idx) = (i + 1..tokens.len())
                .take_while(|&k| !matches!(tokens[k].text, ";" | "}"))
                .find(|&k| tokens[k].text == "{")
            && let Some(close_idx) = matching_delimiter(tokens, open_idx, "{", "}")
        {
            static_spans.push((tokens[open_idx].start, tokens[close_idx].end));
        }

        let is_type_kw = tok.is_ident()
            && matches!(tok.text, "class" | "object" | "interface" | "trait");
        if !is_type_kw {
            i += 1;
            continue;
        }

        // Ignore `Foo.class` / `classOf` / `::class` expressions.
        if i > 0 && matches!(tokens[i - 1].text, "." | ":") {
            i += 1;
            continue;
        }

        let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident()) else {
            i += 1;
            continue;
        };
        let name = name_tok.clean_ident().to_owned();
        let is_object = tok.text == "object";

        // Collect modifiers immediately preceding this keyword (up to statement boundary).
        let mut is_static = false;
        let mut is_abstract = false;
        let mut inner_tok: Option<Token<'_>> = None;
        let mut m = i;
        while m > 0 {
            m -= 1;
            let prev = tokens[m];
            if matches!(prev.text, ";" | "{" | "}" | ")") {
                break;
            }
            if prev.is_ident() {
                match prev.text {
                    "static" => is_static = true,
                    "abstract" => is_abstract = true,
                    "inner" => inner_tok = Some(prev),
                    _ => {}
                }
            }
        }

        // Advance past type params / constructor params to look for inheritance clause and `{`.
        let mut scan = i + 2;
        if tokens.get(scan).map(|t| t.text) == Some("<")
            && let Some(end) = matching_angle_bounded(tokens, scan, 128)
        {
            scan = end + 1;
        } else if tokens.get(scan).map(|t| t.text) == Some("[")
            && let Some(end) = matching_delimiter(tokens, scan, "[", "]")
        {
            scan = end + 1;
        }
        if tokens.get(scan).map(|t| t.text) == Some("(")
            && let Some(end) = matching_delimiter(tokens, scan, "(", ")")
        {
            scan = end + 1;
        }
        // Kotlin secondary constructor / primary params can repeat `( ... )` after `constructor`.
        while tokens.get(scan).is_some_and(|t| t.is_ident() && t.text == "constructor") {
            scan += 1;
            if tokens.get(scan).map(|t| t.text) == Some("(")
                && let Some(end) = matching_delimiter(tokens, scan, "(", ")")
            {
                scan = end + 1;
            }
        }

        // Scan supertypes up to `{` or statement boundary (`;` / newline without continuation in Scala/Kotlin).
        let mut bases = Vec::new();
        let mut open_brace_idx = None;
        let mut cur = String::new();
        let mut in_bases = false;
        let mut paren_or_angle = 0usize;
        let mut j = scan;
        while j < tokens.len() {
            let t = tokens[j];
            if paren_or_angle == 0 && t.text == "{" {
                if !cur.trim().is_empty() {
                    bases.push(cur.trim().to_owned());
                }
                open_brace_idx = Some(j);
                break;
            }
            if paren_or_angle == 0 && (t.text == ";" || t.text == "}") {
                if !cur.trim().is_empty() {
                    bases.push(cur.trim().to_owned());
                }
                break;
            }
            if paren_or_angle == 0
                && t.is_ident()
                && matches!(
                    t.text,
                    "class"
                        | "object"
                        | "interface"
                        | "trait"
                        | "def"
                        | "fun"
                        | "val"
                        | "var"
                        | "case"
                        | "sealed"
                        | "data"
                        | "inner"
                        | "enum"
                        | "annotation"
                        | "companion"
                        | "package"
                        | "import"
                        | "public"
                        | "private"
                        | "protected"
                        | "internal"
                        | "override"
                        | "abstract"
                        | "final"
                        | "open"
                )
            {
                if !cur.trim().is_empty() {
                    bases.push(cur.trim().to_owned());
                }
                break;
            }
            if matches!(t.text, "(" | "<" | "[") {
                if paren_or_angle == 0 && !cur.trim().is_empty() {
                    bases.push(cur.trim().to_owned());
                    cur.clear();
                }
                paren_or_angle += 1;
                j += 1;
                continue;
            }
            if matches!(t.text, ")" | ">" | "]") {
                paren_or_angle = paren_or_angle.saturating_sub(1);
                j += 1;
                continue;
            }
            if paren_or_angle > 0 {
                j += 1;
                continue;
            }

            if t.is_ident() && matches!(t.text, "extends" | "implements" | "with") {
                if !cur.trim().is_empty() {
                    bases.push(cur.trim().to_owned());
                    cur.clear();
                }
                in_bases = true;
            } else if t.text == ":" && lang == SourceLang::Kotlin {
                in_bases = true;
            } else if !in_bases {
                // Without `extends` / `implements` / `with` / `:` or `{`, this type has no body/bases.
                break;
            } else if t.text == "," {
                if !cur.trim().is_empty() {
                    bases.push(cur.trim().to_owned());
                    cur.clear();
                }
            } else if t.is_ident() || t.text == "." {
                if t.text == "where" || t.text == "permits" {
                    if !cur.trim().is_empty() {
                        bases.push(cur.trim().to_owned());
                    }
                    break;
                }
                cur.push_str(t.clean_ident());
            } else {
                if !cur.trim().is_empty() {
                    bases.push(cur.trim().to_owned());
                }
                break;
            }
            j += 1;
        }

        let body_bounds = open_brace_idx.and_then(|open| {
            matching_delimiter(tokens, open, "{", "}").map(|close| (tokens[open].start, tokens[close].end))
        });

        let fqn = build_fqn(package, &type_stack, &name);
        let name_range = positions.range(name_tok.start, name_tok.end);
        let supertypes: Vec<String> = bases
            .iter()
            .map(|b| b.split('<').next().unwrap_or(b).split('[').next().unwrap_or(b).trim())
            .filter(|b| !b.is_empty())
            .map(|b| b.rsplit('.').next().unwrap_or(b).to_owned())
            .collect();
        all_types.push(DeclaredType {
            name: name.clone(),
            fqn: fqn.clone(),
            name_range,
            supertypes,
        });

        if is_object && let Some(bounds) = body_bounds {
            static_spans.push(bounds);
        }

        let classified = bases.iter().find_map(|b| frameworks.classify_actor_base(b)).or_else(|| {
            let fw = frameworks.primary()?;
            let (body_start, body_end) = body_bounds?;
            if bases.is_empty() || is_object {
                return None;
            }
            let base_looks_like_actor = bases.iter().any(|b| {
                let simple = b
                    .split('<')
                    .next()
                    .unwrap_or(b)
                    .split('[')
                    .next()
                    .unwrap_or(b)
                    .trim();
                let simple = simple.rsplit('.').next().unwrap_or(simple);
                simple.ends_with("Actor")
            });
            let body_has_actor_method = body_declares_actor_handler(tokens, body_start, body_end, lang);
            if base_looks_like_actor || body_has_actor_method {
                let is_persistent = bases.iter().any(|b| b.contains("Persistent"))
                    || body_declares_persistent_handler(tokens, body_start, body_end, lang);
                let kind = if is_persistent {
                    ActorKind::PersistentActor
                } else {
                    ActorKind::ClassicActor
                };
                Some((fw, kind))
            } else {
                None
            }
        });
        if let Some((framework, kind)) = classified
            && let Some((body_start_byte, body_end_byte)) = body_bounds
        {
            let is_inner_non_static = match lang {
                SourceLang::Java => !type_stack.is_empty() && !is_static && !is_object,
                SourceLang::Kotlin => !type_stack.is_empty() && inner_tok.is_some(),
                SourceLang::Scala => {
                    type_stack.last().is_some_and(|enc| !enc.is_object) && !is_object
                }
            };
            let header_line = positions.of(tok.start).line;
            let class_keyword_pos = positions.of(tok.start);
            let inner_modifier_range = inner_tok.map(|it| positions.range(it.start, it.end));

            actors.push(ActorClass {
                name: name.clone(),
                fqn,
                kind,
                framework,
                name_range,
                header_line,
                is_inner_non_static,
                is_abstract,
                class_keyword_pos,
                inner_modifier_range,
                body_start_byte,
                body_end_byte,
            });
        }

        if let Some(open_idx) = open_brace_idx {
            brace_depth += 1;
            type_stack.push(TypeScope { name, is_object, brace_depth });
            i = open_idx + 1;
        } else {
            let _ = text; // keep text parameter symmetry
            i += 2;
        }
    }

    (all_types, actors, static_spans)
}

fn body_declares_actor_handler(
    tokens: &[Token<'_>],
    body_start_byte: usize,
    body_end_byte: usize,
    lang: SourceLang,
) -> bool {
    let start_tok = tokens.partition_point(|t| t.start < body_start_byte);
    let end_tok = tokens.partition_point(|t| t.end <= body_end_byte);
    let body = &tokens[start_tok..end_tok];
    body.iter().enumerate().any(|(idx, t)| {
        t.is_ident()
            && MESSAGE_HANDLER_METHODS.contains(&t.text)
            && is_method_declaration(body, idx, lang)
    })
}

fn body_declares_persistent_handler(
    tokens: &[Token<'_>],
    body_start_byte: usize,
    body_end_byte: usize,
    lang: SourceLang,
) -> bool {
    let start_tok = tokens.partition_point(|t| t.start < body_start_byte);
    let end_tok = tokens.partition_point(|t| t.end <= body_end_byte);
    let body = &tokens[start_tok..end_tok];
    body.iter().enumerate().any(|(idx, t)| {
        t.is_ident()
            && matches!(t.text, "createReceiveRecover" | "receiveCommand" | "receiveRecover")
            && is_method_declaration(body, idx, lang)
    })
}

fn build_fqn(package: Option<&str>, enclosing: &[TypeScope], name: &str) -> String {
    let mut parts = Vec::new();
    if let Some(pkg) = package {
        parts.push(pkg.to_owned());
    }
    for scope in enclosing {
        parts.push(scope.name.clone());
    }
    parts.push(name.to_owned());
    parts.join(".")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BraceScope {
    Neutral,
    MessageHandler,
    AsyncCallback,
}

fn scan_actor_bodies(
    text: &str,
    tokens: &[Token<'_>],
    lang: SourceLang,
    actors: &[ActorClass],
    state_handlers: &[StateHandlerMethod],
    has_scala_future: bool,
    positions: &mut Positions<'_>,
) -> (Vec<SenderCapture>, Vec<BlockingCall>) {
    let mut sender_captures = Vec::new();
    let mut blocking_calls = Vec::new();

    for (actor_idx, actor) in actors.iter().enumerate() {
        let start_tok = tokens.partition_point(|t| t.start < actor.body_start_byte);
        let end_tok = tokens.partition_point(|t| t.end <= actor.body_end_byte);
        if start_tok >= end_tok {
            continue;
        }
        let body = &tokens[start_tok..end_tok];
        let actor_states: Vec<(usize, usize)> = state_handlers
            .iter()
            .filter(|s| s.actor_index == actor_idx)
            .map(|s| (s.body_start_byte, s.body_end_byte))
            .collect();

        let mut scope_stack: Vec<BraceScope> = Vec::new();
        let mut msg_handler_depth = 0usize;
        let mut async_depth = 0usize;
        // Pending scope to attach to the next `{` (method body or async lambda).
        let mut pending_brace_scope: Option<BraceScope> = None;
        // Track paren-wrapped async calls like `.thenAccept(x -> { ... })` or `.thenAccept(x -> getSender().tell(...))`.
        let mut async_paren_stack: Vec<usize> = Vec::new();
        let mut paren_depth = 0usize;
        let mut outer_async_tok: Option<usize> = None;

        let mut i = 0usize;
        while i < body.len() {
            let tok = body[i];
            let in_state_handler = actor_states
                .iter()
                .any(|&(s, e)| tok.start >= s && tok.end <= e);

            if tok.text == "(" {
                paren_depth += 1;
                i += 1;
                continue;
            }
            if tok.text == ")" {
                while async_paren_stack.last().is_some_and(|&d| d == paren_depth) {
                    async_paren_stack.pop();
                    async_depth = async_depth.saturating_sub(1);
                }
                if async_depth == 0 {
                    outer_async_tok = None;
                }
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            if tok.text == "{" {
                let kind = pending_brace_scope.take().unwrap_or(BraceScope::Neutral);
                if kind == BraceScope::MessageHandler {
                    msg_handler_depth += 1;
                } else if kind == BraceScope::AsyncCallback {
                    async_depth += 1;
                }
                scope_stack.push(kind);
                i += 1;
                continue;
            }
            if tok.text == "}" {
                if let Some(popped) = scope_stack.pop() {
                    if popped == BraceScope::MessageHandler {
                        msg_handler_depth = msg_handler_depth.saturating_sub(1);
                    } else if popped == BraceScope::AsyncCallback {
                        async_depth = async_depth.saturating_sub(1);
                    }
                }
                if async_depth == 0 {
                    outer_async_tok = None;
                }
                i += 1;
                continue;
            }
            if tok.text == ";" {
                pending_brace_scope = None;
            }

            // Detect Actor message-handler method declarations (`createReceive`, `onReceive`, `receive`, ...).
            if tok.is_ident() && MESSAGE_HANDLER_METHODS.contains(&tok.text) {
                let is_decl = is_method_declaration(body, i, lang);
                if is_decl {
                    pending_brace_scope = Some(BraceScope::MessageHandler);
                }
            }

            // Detect async callback entry (`CompletableFuture.supplyAsync(...)`, `.thenAccept(...)`, `Future { ... }`, etc.).
            if tok.is_ident() && is_async_call_site(body, i, lang, has_scala_future) {
                if body.get(i + 1).map(|t| t.text) == Some("{") {
                    if async_depth == 0 {
                        outer_async_tok = Some(i);
                    }
                    pending_brace_scope = Some(BraceScope::AsyncCallback);
                } else if body.get(i + 1).map(|t| t.text) == Some("(") {
                    // Check if a custom executor (2+ args to supplyAsync/runAsync) is supplied.
                    let custom_executor = matches!(tok.text, "supplyAsync" | "runAsync")
                        && count_call_args(body, i + 1) >= 2;
                    if !custom_executor {
                        if async_depth == 0 {
                            outer_async_tok = Some(i);
                        }
                        async_depth += 1;
                        async_paren_stack.push(paren_depth + 1);
                    }
                }
            }

            // Detect anonymous Runnable / Callable (`new Runnable() { ... }`).
            if tok.is_ident()
                && matches!(tok.text, "Runnable" | "Callable")
                && i > 0
                && body[i - 1].text == "new"
            {
                if async_depth == 0 {
                    outer_async_tok = Some(i - 1);
                }
                pending_brace_scope = Some(BraceScope::AsyncCallback);
            }

            // Check `sender()` / `getSender()` / Kotlin `sender` inside async callbacks.
            if async_depth > 0
                && let Some((start_idx, end_idx, call_text)) = match_sender_call(body, i, lang)
            {
                let call_start = body[start_idx].start;
                let call_end = body[end_idx].end;
                let anchor_idx = outer_async_tok.unwrap_or(start_idx);
                let (stmt_offset, indent) = find_async_statement_start(text, body, anchor_idx);
                sender_captures.push(SenderCapture {
                    actor_index: actor_idx,
                    call_range: positions.range(call_start, call_end),
                    call_text: call_text.to_owned(),
                    stmt_insert_pos: positions.of(stmt_offset),
                    stmt_indent: indent,
                });
                i = end_idx + 1;
                continue;
            }

            // Check blocking calls inside message handlers, state handlers, or non-custom-executor async callbacks.
            if (msg_handler_depth > 0 || in_state_handler || async_depth > 0)
                && let Some((end_idx, api_name)) = match_blocking_call(body, i)
            {
                blocking_calls.push(BlockingCall {
                    actor_index: actor_idx,
                    api_name,
                    range: positions.range(body[i].start, body[end_idx].end),
                });
                i = end_idx + 1;
                continue;
            }

            i += 1;
        }
    }

    (sender_captures, blocking_calls)
}

fn is_method_declaration(body: &[Token<'_>], idx: usize, lang: SourceLang) -> bool {
    let name = body[idx].text;
    let prev = idx.checked_sub(1).and_then(|p| body.get(p));
    if prev.is_some_and(|p| p.text == ".") {
        return false;
    }
    match lang {
        SourceLang::Java => {
            // e.g. `public Receive createReceive() {` or `public void onReceive(Object msg) {`
            body.get(idx + 1).is_some_and(|t| t.text == "(")
                && prev.is_some_and(|p| p.is_ident() && !matches!(p.text, "return" | "new"))
        }
        SourceLang::Kotlin => {
            // `override fun createReceive(): Receive {`
            prev.is_some_and(|p| p.text == "fun")
        }
        SourceLang::Scala => {
            // `override def receive: Receive = {` or `def receiveCommand: Receive = {`
            prev.is_some_and(|p| p.text == "def")
                || (name == "receive" && prev.is_some_and(|p| p.text == "val"))
        }
    }
}

fn is_async_call_site(body: &[Token<'_>], idx: usize, lang: SourceLang, has_scala_future: bool) -> bool {
    let name = body[idx].text;
    let next = body.get(idx + 1).map(|t| t.text);
    if !matches!(next, Some("(") | Some("{")) {
        return false;
    }

    if matches!(
        name,
        "thenApply"
            | "thenApplyAsync"
            | "thenAccept"
            | "thenAcceptAsync"
            | "thenRun"
            | "thenRunAsync"
            | "thenCompose"
            | "thenComposeAsync"
            | "whenComplete"
            | "whenCompleteAsync"
            | "handle"
            | "handleAsync"
            | "exceptionally"
            | "onComplete"
            | "recover"
            | "recoverWith"
            | "transform"
            | "transformWith"
            | "supplyAsync"
            | "runAsync"
    ) {
        return true;
    }

    if name == "Future" && (lang == SourceLang::Scala || has_scala_future) {
        // `Future { ... }` or `Future(...)` (not `Future.successful`).
        return next == Some("{") || next == Some("(");
    }

    if matches!(name, "map" | "flatMap" | "foreach" | "andThen") {
        // Only treat `.map`/`.flatMap`/`.foreach`/`.andThen` as async when attached to a Future/ask chain.
        let receiver = prev_receiver_ident(body, idx);
        let looks_like_future = receiver.is_some_and(|r| {
            let lower = r.to_ascii_lowercase();
            lower.contains("future")
                || lower == "fut"
                || lower.contains("ask")
                || lower.contains("promise")
                || lower == "pipe"
        });
        return looks_like_future || (has_scala_future && chained_from_future(body, idx));
    }

    false
}

fn prev_receiver_ident<'a>(body: &'a [Token<'a>], dot_method_idx: usize) -> Option<&'a str> {
    if dot_method_idx < 2 || body[dot_method_idx - 1].text != "." {
        return None;
    }
    let prev = body[dot_method_idx - 2];
    if prev.is_ident() {
        return Some(prev.clean_ident());
    }
    if prev.text == ")" {
        // Walk back past `(...)` to find call name (e.g. `ask(...)` or `Future(...)`).
        let mut depth = 0usize;
        let mut k = dot_method_idx - 2;
        loop {
            if body[k].text == ")" {
                depth += 1;
            } else if body[k].text == "(" {
                depth -= 1;
                if depth == 0 {
                    return k.checked_sub(1).and_then(|n| body.get(n)).map(|t| t.clean_ident());
                }
            }
            if k == 0 {
                break;
            }
            k -= 1;
        }
    }
    None
}

fn chained_from_future(body: &[Token<'_>], idx: usize) -> bool {
    let start = idx.saturating_sub(24);
    body[start..idx]
        .iter()
        .any(|t| t.is_ident() && (t.text == "Future" || t.text == "ask" || t.text == "onComplete"))
}

fn count_call_args(body: &[Token<'_>], open_paren_idx: usize) -> usize {
    let Some(close) = matching_delimiter(body, open_paren_idx, "(", ")") else {
        return 0;
    };
    if close == open_paren_idx + 1 {
        return 0;
    }
    let mut count = 1usize;
    let mut depth = 0usize;
    for tok in &body[open_paren_idx + 1..close] {
        match tok.text {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            "," if depth == 0 => count += 1,
            _ => {}
        }
    }
    count
}

fn match_sender_call<'a>(
    body: &'a [Token<'a>],
    idx: usize,
    lang: SourceLang,
) -> Option<(usize, usize, &'static str)> {
    let tok = body[idx];
    if !tok.is_ident() {
        return None;
    }

    // Reject method/property declarations or `.sender` on unrelated objects, and include valid receiver prefixes.
    let start_idx = if idx > 0 && body[idx - 1].text == "." {
        if idx >= 2 && matches!(body[idx - 2].text, "this" | "context" | "getContext") {
            idx - 2
        } else if idx >= 4
            && body[idx - 2].text == ")"
            && body[idx - 3].text == "("
            && matches!(body[idx - 4].text, "context" | "getContext")
        {
            idx - 4
        } else {
            return None;
        }
    } else {
        idx
    };
    if idx > 0 && matches!(body[idx - 1].text, "val" | "var" | "def" | "fun") {
        return None;
    }

    match tok.text {
        "getSender" => {
            if body.get(idx + 1).map(|t| t.text) == Some("(")
                && body.get(idx + 2).map(|t| t.text) == Some(")")
            {
                Some((start_idx, idx + 2, "getSender()"))
            } else {
                None
            }
        }
        "sender" => {
            if body.get(idx + 1).map(|t| t.text) == Some("(")
                && body.get(idx + 2).map(|t| t.text) == Some(")")
            {
                Some((start_idx, idx + 2, "sender()"))
            } else if lang == SourceLang::Kotlin
                && !matches!(body.get(idx + 1).map(|t| t.text), Some("(") | Some("=") | Some(":"))
            {
                Some((start_idx, idx, "sender"))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn find_async_statement_start(text: &str, body: &[Token<'_>], from_idx: usize) -> (usize, String) {
    // Walk backward out of the enclosing async chain to the statement start in the handler scope.
    let mut brace_bal = 0isize;
    let mut paren_bal = 0isize;
    let mut k = from_idx;
    let mut stmt_start_tok = 0usize;

    while k > 0 {
        k -= 1;
        let t = body[k].text;
        match t {
            "}" => {
                if brace_bal == 0
                    && paren_bal == 0
                    && body.get(k + 1).is_some_and(|next| next.text != ".")
                {
                    stmt_start_tok = k + 1;
                    break;
                }
                brace_bal += 1;
            }
            "{" => {
                if brace_bal > 0 {
                    brace_bal -= 1;
                } else {
                    stmt_start_tok = k + 1;
                    break;
                }
            }
            ")" => paren_bal += 1,
            "(" => paren_bal -= 1,
            ";" if brace_bal <= 0 && paren_bal <= 0 => {
                stmt_start_tok = k + 1;
                break;
            }
            _ => {
                if brace_bal == 0
                    && paren_bal == 0
                    && let Some(next) = body.get(k + 1)
                    && text[body[k].end..next.start].contains('\n')
                    && !matches!(t, "." | "=" | "(" | "," | "+" | "->" | "=>")
                    && !matches!(next.text, "." | "->")
                {
                    stmt_start_tok = k + 1;
                    break;
                }
            }
        }
    }

    let raw_byte = body.get(stmt_start_tok).map_or(0, |t| t.start);
    let line_start = text[..raw_byte].rfind('\n').map_or(0, |n| n + 1);
    let indent: String = text[line_start..raw_byte]
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect();
    let insert_byte = if text[line_start..raw_byte].trim().is_empty() {
        line_start
    } else {
        raw_byte
    };
    (insert_byte, indent)
}

fn match_blocking_call(body: &[Token<'_>], idx: usize) -> Option<(usize, String)> {
    let tok = body[idx];
    if !tok.is_ident() {
        return None;
    }

    // Qualified static-style calls: `Thread.sleep(...)`, `Await.result(...)`, `Await.ready(...)`.
    if idx + 3 < body.len() && body[idx + 1].text == "." && body[idx + 3].text == "(" {
        let method = body[idx + 2].text;
        let qualified = match (tok.text, method) {
            ("Thread", "sleep") => Some("Thread.sleep"),
            ("Await", "result") => Some("Await.result"),
            ("Await", "ready") => Some("Await.ready"),
            _ => None,
        };
        if let Some(api) = qualified {
            let end = matching_delimiter(body, idx + 3, "(", ")").unwrap_or(idx + 3);
            return Some((end, api.to_owned()));
        }
    }

    // Instance blocking calls: `future.get()`, `future.get(1, TimeUnit.SECONDS)`, `future.join()`, `latch.await()`.
    if idx >= 2 && body[idx - 1].text == "." && body.get(idx + 1).map(|t| t.text) == Some("(") {
        let open = idx + 1;
        let close = matching_delimiter(body, open, "(", ")")?;
        let arg_count = count_call_args(body, open);
        let recv = prev_receiver_ident(body, idx).unwrap_or("");
        let recv_lower = recv.to_ascii_lowercase();

        match tok.text {
            "get" => {
                let is_future_recv = recv_lower.contains("future")
                    || recv_lower == "fut"
                    || recv_lower.contains("completion")
                    || recv_lower.contains("stage")
                    || recv_lower.contains("ask")
                    || recv_lower.contains("promise");
                let has_timeunit = body[open..close].iter().any(|t| t.text == "TimeUnit");
                if (arg_count == 0 && is_future_recv) || (arg_count == 2 && has_timeunit) {
                    return Some((close, format!("{recv}.get()")));
                }
            }
            "join" => {
                let is_future_recv = recv_lower.contains("future")
                    || recv_lower == "fut"
                    || recv_lower.contains("completion")
                    || recv_lower.contains("supplyasync");
                if arg_count == 0 && is_future_recv {
                    return Some((close, format!("{recv}.join()")));
                }
            }
            "await" => {
                let is_latch = recv_lower.contains("latch") || recv_lower.contains("barrier") || recv_lower.contains("sem");
                let has_timeunit = body[open..close].iter().any(|t| t.text == "TimeUnit");
                if is_latch && (arg_count == 0 || (arg_count == 2 && has_timeunit)) {
                    return Some((close, format!("{recv}.await()")));
                }
            }
            _ => {}
        }
    }

    None
}

fn scan_props_calls(
    tokens: &[Token<'_>],
    lang: SourceLang,
    frameworks: &DetectedFrameworks,
    actors: &[ActorClass],
    static_spans: &[(usize, usize)],
    positions: &mut Positions<'_>,
) -> Vec<PropsCall> {
    if frameworks.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        if !(tokens[i].is_ident() && tokens[i].text == "Props") {
            i += 1;
            continue;
        }
        // Skip `import ...Props`.
        if i > 0 && tokens[i - 1].text == "." && i >= 2 && tokens[i - 2].text != "actor" {
            // Keep `akka.actor.Props.create` / `Props.create`, skip unrelated if any.
        }

        let in_static = static_spans
            .iter()
            .any(|&(s, e)| tokens[i].start >= s && tokens[i].end <= e);
        let enclosing_actor_index = if in_static {
            None
        } else {
            actors
                .iter()
                .position(|a| tokens[i].start >= a.body_start_byte && tokens[i].end <= a.body_end_byte)
        };

        // Pattern 1: `Props.create(TargetActor.class, ...)` or `Props.create(TargetActor::class.java, ...)` or `Props.create(TargetActor.class, () -> ...)`
        if tokens.get(i + 1).map(|t| t.text) == Some(".")
            && tokens.get(i + 2).is_some_and(|t| t.text == "create")
            && tokens.get(i + 3).map(|t| t.text) == Some("(")
            && let Some(close) = matching_delimiter(tokens, i + 3, "(", ")")
        {
            let inner = &tokens[i + 4..close];
            let (target_name, target_range) = extract_class_literal(inner, positions);
            let is_anonymous_creator = inner.iter().any(|t| t.text == "->")
                || inner.windows(2).any(|w| w[0].text == "new" && w[1].text == "Creator");
            out.push(PropsCall {
                actor_class_name: target_name,
                target_range,
                call_range: positions.range(tokens[i].start, tokens[close].end),
                is_anonymous_creator,
                is_new_instance_in_class: false,
                enclosing_actor_index,
            });
            i = close + 1;
            continue;
        }

        // Pattern 2 (Scala): `Props[TargetActor]`
        if lang == SourceLang::Scala
            && tokens.get(i + 1).map(|t| t.text) == Some("[")
            && let Some(close) = matching_delimiter(tokens, i + 1, "[", "]")
        {
            let inner = &tokens[i + 2..close];
            let target_tok = inner.iter().rev().find(|t| t.is_ident());
            let (target_name, target_range) = target_tok
                .map(|t| (Some(t.clean_ident().to_owned()), Some(positions.range(t.start, t.end))))
                .unwrap_or((None, None));
            out.push(PropsCall {
                actor_class_name: target_name,
                target_range,
                call_range: positions.range(tokens[i].start, tokens[close].end),
                is_anonymous_creator: false,
                is_new_instance_in_class: false,
                enclosing_actor_index,
            });
            i = close + 1;
            continue;
        }

        // Pattern 3 (Scala): `Props(classOf[TargetActor], ...)` or `Props(new TargetActor(...))`
        if lang == SourceLang::Scala
            && tokens.get(i + 1).map(|t| t.text) == Some("(")
            && let Some(close) = matching_delimiter(tokens, i + 1, "(", ")")
        {
            let inner = &tokens[i + 2..close];
            let is_new_in_class = inner.first().is_some_and(|t| t.text == "new")
                && enclosing_actor_index.is_some();
            let (target_name, target_range) = if let Some(co_idx) =
                inner.iter().position(|t| t.is_ident() && t.text == "classOf")
            {
                if inner.get(co_idx + 1).map(|t| t.text) == Some("[") {
                    let bracket_end = matching_delimiter(inner, co_idx + 1, "[", "]").unwrap_or(inner.len() - 1);
                    inner[co_idx + 2..bracket_end]
                        .iter()
                        .rev()
                        .find(|t| t.is_ident())
                        .map(|t| (Some(t.clean_ident().to_owned()), Some(positions.range(t.start, t.end))))
                        .unwrap_or((None, None))
                } else {
                    (None, None)
                }
            } else if inner.first().is_some_and(|t| t.text == "new") {
                inner
                    .get(1)
                    .filter(|t| t.is_ident())
                    .map(|t| (Some(t.clean_ident().to_owned()), Some(positions.range(t.start, t.end))))
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };

            if target_name.is_some() || is_new_in_class {
                out.push(PropsCall {
                    actor_class_name: target_name,
                    target_range,
                    call_range: positions.range(tokens[i].start, tokens[close].end),
                    is_anonymous_creator: false,
                    is_new_instance_in_class: is_new_in_class,
                    enclosing_actor_index,
                });
            }
            i = close + 1;
            continue;
        }

        i += 1;
    }
    out
}

fn extract_class_literal(inner: &[Token<'_>], positions: &mut Positions<'_>) -> (Option<String>, Option<Range>) {
    // Scan first argument up to first top-level `,`.
    let mut depth = 0usize;
    let first_arg_end = inner
        .iter()
        .position(|t| {
            match t.text {
                "(" | "[" | "{" | "<" => depth += 1,
                ")" | "]" | "}" | ">" => depth = depth.saturating_sub(1),
                "," if depth == 0 => return true,
                _ => {}
            }
            false
        })
        .unwrap_or(inner.len());

    let first_arg = &inner[..first_arg_end];
    // Java: `MyActor.class` or `Outer.MyActor.class`
    for w in first_arg.windows(3) {
        if w[0].is_ident() && w[1].text == "." && w[2].text == "class" {
            return (
                Some(w[0].clean_ident().to_owned()),
                Some(positions.range(w[0].start, w[0].end)),
            );
        }
    }
    // Kotlin: `MyActor::class.java`
    for w in first_arg.windows(4) {
        if w[0].is_ident() && w[1].text == ":" && w[2].text == ":" && w[3].text == "class" {
            return (
                Some(w[0].clean_ident().to_owned()),
                Some(positions.range(w[0].start, w[0].end)),
            );
        }
    }
    (None, None)
}

fn extract_scala_class_of(tokens: &[Token<'_>], positions: &mut Positions<'_>) -> (Option<String>, Option<Range>) {
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.is_ident() && tok.text == "classOf" && tokens.get(idx + 1).map(|t| t.text) == Some("[")
            && let Some(bracket_end) = matching_delimiter(tokens, idx + 1, "[", "]")
        {
            return tokens[idx + 2..bracket_end]
                .iter()
                .rev()
                .find(|t| t.is_ident())
                .map(|t| (Some(t.clean_ident().to_owned()), Some(positions.range(t.start, t.end))))
                .unwrap_or((None, None));
        }
    }
    (None, None)
}

#[allow(clippy::too_many_arguments)]
fn scan_props_factories(
    text: &str,
    tokens: &[Token<'_>],
    lang: SourceLang,
    frameworks: &DetectedFrameworks,
    actors: &[ActorClass],
    string_constants: &[StringConstant],
    hocon_refs: &mut Vec<HoconCodeRef>,
    positions: &mut Positions<'_>,
) -> Vec<PropsFactoryDecl> {
    if frameworks.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut type_stack: Vec<TypeScope> = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        if tok.text == "{" {
            brace_depth += 1;
            i += 1;
            continue;
        }
        if tok.text == "}" {
            brace_depth = brace_depth.saturating_sub(1);
            while type_stack.last().is_some_and(|s| s.brace_depth > brace_depth) {
                type_stack.pop();
            }
            i += 1;
            continue;
        }

        // Track enclosing class / object / companion object scope.
        if lang == SourceLang::Kotlin
            && tok.is_ident()
            && tok.text == "companion"
            && tokens.get(i + 1).is_some_and(|t| t.is_ident() && t.text == "object")
            && let Some(open_idx) = (i + 2..tokens.len()).find(|&k| tokens[k].text == "{")
        {
            let owner = type_stack.last().map(|s| s.name.clone()).unwrap_or_default();
            brace_depth += 1;
            type_stack.push(TypeScope { name: owner, is_object: true, brace_depth });
            i = open_idx + 1;
            continue;
        }
        if tok.is_ident()
            && matches!(tok.text, "class" | "object" | "interface" | "trait")
            && !(i > 0 && matches!(tokens[i - 1].text, "." | ":"))
            && let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident())
            && let Some(open_idx) = (i + 2..tokens.len())
                .take_while(|&k| !matches!(tokens[k].text, ";" | "}"))
                .find(|&k| tokens[k].text == "{")
        {
            brace_depth += 1;
            type_stack.push(TypeScope {
                name: name_tok.clean_ident().to_owned(),
                is_object: tok.text == "object",
                brace_depth,
            });
            i = open_idx + 1;
            continue;
        }

        // Match factory method declarations returning `Props`:
        // - Java: `Props props(...) { ... }`
        // - Kotlin: `fun props(...): Props { ... }` or `fun props(...) = Props...`
        // - Scala: `def props(...): Props = ...` or `def props(...) = Props...`
        let matched = match lang {
            SourceLang::Java => {
                if tok.is_ident()
                    && tok.text == "Props"
                    && !tokens.get(i.wrapping_sub(1)).is_some_and(|p| matches!(p.text, "new" | "."))
                    && let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident())
                    && tokens.get(i + 2).map(|t| t.text) == Some("(")
                    && let Some(close_paren) = matching_delimiter(tokens, i + 2, "(", ")")
                    && tokens.get(close_paren + 1).map(|t| t.text) == Some("{")
                    && let Some(close_brace) = matching_delimiter(tokens, close_paren + 1, "{", "}")
                {
                    Some((name_tok, i + 2, close_paren, close_paren + 1, close_brace, true))
                } else {
                    None
                }
            }
            SourceLang::Kotlin => {
                if tok.is_ident()
                    && tok.text == "fun"
                    && let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident())
                    && tokens.get(i + 2).map(|t| t.text) == Some("(")
                    && let Some(close_paren) = matching_delimiter(tokens, i + 2, "(", ")")
                {
                    let mut cur = close_paren + 1;
                    let mut explicit_props_ret = false;
                    if tokens.get(cur).map(|t| t.text) == Some(":") {
                        cur += 1;
                        while cur < tokens.len() && !matches!(tokens[cur].text, "{" | "=") {
                            if tokens[cur].is_ident() && tokens[cur].text == "Props" {
                                explicit_props_ret = true;
                            }
                            cur += 1;
                        }
                    }
                    let body_bounds = if tokens.get(cur).map(|t| t.text) == Some("{") {
                        matching_delimiter(tokens, cur, "{", "}").map(|end| (cur, end))
                    } else if tokens.get(cur).map(|t| t.text) == Some("=") {
                        find_expr_body_end(text, tokens, cur + 1).map(|end| (cur + 1, end))
                    } else {
                        None
                    };
                    let name = name_tok.clean_ident();
                    let name_hint = matches!(name, "props" | "createProps" | "actorProps");
                    if let Some((b_start, b_end)) = body_bounds
                        && (explicit_props_ret
                            || (name_hint
                                && tokens[b_start..=b_end]
                                    .iter()
                                    .any(|t| t.is_ident() && t.text == "Props")))
                    {
                        Some((name_tok, i + 2, close_paren, b_start, b_end, true))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            SourceLang::Scala => {
                if tok.is_ident()
                    && tok.text == "def"
                    && let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident())
                    && tokens.get(i + 2).map(|t| t.text) == Some("(")
                    && let Some(close_paren) = matching_delimiter(tokens, i + 2, "(", ")")
                {
                    let mut cur = close_paren + 1;
                    let mut explicit_props_ret = false;
                    if tokens.get(cur).map(|t| t.text) == Some(":") {
                        cur += 1;
                        while cur < tokens.len() && !matches!(tokens[cur].text, "=" | "{") {
                            if tokens[cur].is_ident() && tokens[cur].text == "Props" {
                                explicit_props_ret = true;
                            }
                            cur += 1;
                        }
                    }
                    if tokens.get(cur).map(|t| t.text) == Some("=") {
                        cur += 1;
                    }
                    let body_bounds = if tokens.get(cur).map(|t| t.text) == Some("{") {
                        matching_delimiter(tokens, cur, "{", "}").map(|end| (cur, end))
                    } else {
                        find_expr_body_end(text, tokens, cur).map(|end| (cur, end))
                    };
                    let name = name_tok.clean_ident();
                    let name_hint = matches!(name, "props" | "createProps" | "actorProps");
                    if let Some((b_start, b_end)) = body_bounds
                        && (explicit_props_ret
                            || (name_hint
                                && tokens[b_start..=b_end]
                                    .iter()
                                    .any(|t| t.is_ident() && t.text == "Props")))
                    {
                        Some((name_tok, i + 2, close_paren, b_start, b_end, true))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        };

        if let Some((name_tok, open_p, close_p, b_start, b_end, _)) = matched {
            let owner_name = type_stack.last().map(|s| s.name.clone()).unwrap_or_default();
            let param_slice = &tokens[open_p + 1..close_p];
            let params = extract_param_names(param_slice, lang);
            let body_toks = &tokens[b_start..=b_end];
            let param_roles = infer_param_roles(
                text,
                param_slice,
                &params,
                body_toks,
                string_constants,
                hocon_refs,
                positions,
            );
            let (mut target_actor_name, _) = extract_target_from_props_tokens(body_toks, lang, positions);
            if target_actor_name.is_none() && actors.iter().any(|a| a.name == owner_name) {
                target_actor_name = Some(owner_name.clone());
            }
            out.push(PropsFactoryDecl {
                owner_name,
                method_name: name_tok.clean_ident().to_owned(),
                target_actor_name,
                params,
                param_roles,
                name_range: positions.range(name_tok.start, name_tok.end),
                body_start_byte: tokens[b_start].start,
                body_end_byte: tokens[b_end].end,
            });
            i = b_start;
            continue;
        }

        i += 1;
    }

    out
}

fn find_expr_body_end(text: &str, tokens: &[Token<'_>], start_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut k = start_idx;
    while k < tokens.len() {
        let t = tokens[k];
        match t.text {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                if depth == 0 {
                    return (k > start_idx).then(|| k - 1);
                }
                depth -= 1;
            }
            ";" if depth == 0 => return (k > start_idx).then(|| k - 1),
            _ => {}
        }
        if depth == 0 && k > start_idx {
            let gap = &text[tokens[k - 1].end..t.start];
            if gap.contains('\n') && !matches!(tokens[k - 1].text, "." | "=" | "(" | "," | "+") && !matches!(t.text, ".") {
                return Some(k - 1);
            }
        }
        k += 1;
    }
    (start_idx < tokens.len()).then(|| tokens.len() - 1)
}

pub(crate) fn extract_param_names(param_tokens: &[Token<'_>], lang: SourceLang) -> Vec<String> {
    let mut out = Vec::new();
    for param in split_top_level_args(param_tokens) {
        // Strip default value `= ...` first.
        let before_eq = match param.iter().position(|t| t.text == "=") {
            Some(eq) => &param[..eq],
            None => param,
        };
        let name = match lang {
            SourceLang::Java => {
                // `final String name` -> last ident
                before_eq.iter().rev().find(|t| t.is_ident()).map(|t| t.clean_ident().to_owned())
            }
            SourceLang::Kotlin | SourceLang::Scala => {
                // `val name: String` / `name: String` -> ident right before `:`, or last ident
                if let Some(colon) = before_eq.iter().position(|t| t.text == ":") {
                    before_eq[..colon]
                        .iter()
                        .rev()
                        .find(|t| t.is_ident())
                        .map(|t| t.clean_ident().to_owned())
                } else {
                    before_eq.iter().rev().find(|t| t.is_ident()).map(|t| t.clean_ident().to_owned())
                }
            }
        };
        if let Some(n) = name {
            out.push(n);
        }
    }
    out
}

fn extract_target_from_props_tokens(
    tokens: &[Token<'_>],
    lang: SourceLang,
    positions: &mut Positions<'_>,
) -> (Option<String>, Option<Range>) {
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.is_ident() && tok.text == "Props" {
            if tokens.get(idx + 1).map(|t| t.text) == Some(".")
                && tokens.get(idx + 2).is_some_and(|t| t.text == "create")
                && tokens.get(idx + 3).map(|t| t.text) == Some("(")
                && let Some(close) = matching_delimiter(tokens, idx + 3, "(", ")")
            {
                let (name, range) = extract_class_literal(&tokens[idx + 4..close], positions);
                if name.is_some() {
                    return (name, range);
                }
            }
            if lang == SourceLang::Scala
                && tokens.get(idx + 1).map(|t| t.text) == Some("[")
                && let Some(close) = matching_delimiter(tokens, idx + 1, "[", "]")
                && let Some(t) = tokens[idx + 2..close].iter().rev().find(|t| t.is_ident())
            {
                return (Some(t.clean_ident().to_owned()), Some(positions.range(t.start, t.end)));
            }
            if lang == SourceLang::Scala
                && tokens.get(idx + 1).map(|t| t.text) == Some("(")
                && let Some(close) = matching_delimiter(tokens, idx + 1, "(", ")")
            {
                let inner = &tokens[idx + 2..close];
                let (name, range) = extract_scala_class_of(inner, positions);
                if name.is_some() {
                    return (name, range);
                }
                if inner.first().is_some_and(|t| t.text == "new")
                    && let Some(t) = inner.get(1).filter(|t| t.is_ident())
                {
                    return (Some(t.clean_ident().to_owned()), Some(positions.range(t.start, t.end)));
                }
            }
        }
    }
    (None, None)
}

#[allow(clippy::too_many_arguments)]
fn scan_spawn_calls(
    text: &str,
    tokens: &[Token<'_>],
    lang: SourceLang,
    frameworks: &DetectedFrameworks,
    actors: &[ActorClass],
    props_factories: &[PropsFactoryDecl],
    string_constants: &[StringConstant],
    static_spans: &[(usize, usize)],
    positions: &mut Positions<'_>,
) -> (Vec<ActorSpawnCall>, Vec<ShardRegionRef>) {
    if frameworks.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut spawns = Vec::new();
    let mut shard_regions = Vec::new();
    let mut local_props_vars: Vec<(String, String)> = Vec::new();
    let mut i = 0usize;

    let enclosing_actor = |byte_start: usize, byte_end: usize| -> Option<usize> {
        let in_static = static_spans.iter().any(|&(s, e)| byte_start >= s && byte_end <= e);
        if in_static {
            None
        } else {
            actors
                .iter()
                .position(|a| byte_start >= a.body_start_byte && byte_end <= a.body_end_byte)
        }
    };

    while i < tokens.len() {
        // 1. ClusterSharding: `ClusterSharding.get(system).start(...)` / `ClusterSharding(system).start(...)` / `startProxy(...)` / `shardRegion(...)`
        if tokens[i].is_ident() && tokens[i].text == "ClusterSharding" {
            let mut cur = i + 1;
            if tokens.get(cur).map(|t| t.text) == Some(".")
                && tokens.get(cur + 1).is_some_and(|t| t.is_ident() && t.text == "get")
                && tokens.get(cur + 2).map(|t| t.text) == Some("(")
                && let Some(c) = matching_delimiter(tokens, cur + 2, "(", ")")
            {
                cur = c + 1;
            } else if tokens.get(cur).map(|t| t.text) == Some("(")
                && let Some(c) = matching_delimiter(tokens, cur, "(", ")")
            {
                cur = c + 1;
            }

            if tokens.get(cur).map(|t| t.text) == Some(".")
                && let Some(method_tok) = tokens.get(cur + 1).filter(|t| t.is_ident())
                && tokens.get(cur + 2).map(|t| t.text) == Some("(")
                && let Some(close) = matching_delimiter(tokens, cur + 2, "(", ")")
            {
                let args = split_top_level_args(&tokens[cur + 3..close]);
                match method_tok.text {
                    "start" | "startProxy" => {
                        let is_proxy = method_tok.text == "startProxy";
                        let type_arg = find_named_or_positional_arg(&args, "typeName", 0);
                        let shard_type_name =
                            type_arg.and_then(|a| extract_string_or_const(a, text, string_constants));
                        let props_arg = if is_proxy {
                            None
                        } else {
                            find_named_or_positional_arg(&args, "entityProps", 1)
                        };
                        let (actor_class_name, target_range, factory_method_name, factory_range) = props_arg
                            .map(|a| {
                                resolve_props_expr_tokens(
                                    a,
                                    lang,
                                    props_factories,
                                    &local_props_vars,
                                    positions,
                                )
                            })
                            .unwrap_or((None, None, None, None));

                        spawns.push(ActorSpawnCall {
                            kind: SpawnKind::ClusterSharding,
                            actor_class_name,
                            factory_method_name,
                            target_range,
                            factory_range,
                            call_range: positions.range(tokens[i].start, tokens[close].end),
                            enclosing_actor_index: enclosing_actor(tokens[i].start, tokens[close].end),
                            actor_name_arg: shard_type_name.clone(),
                            shard_type_name,
                            singleton_path: None,
                            is_proxy,
                        });
                        i = close + 1;
                        continue;
                    }
                    "shardRegion" => {
                        if let Some(type_arg) = find_named_or_positional_arg(&args, "typeName", 0)
                            && let Some(type_name) = extract_string_or_const(type_arg, text, string_constants)
                        {
                            let var_name = assigned_var_name(tokens, i);
                            shard_regions.push(ShardRegionRef {
                                type_name,
                                var_name,
                                range: positions.range(tokens[i].start, tokens[close].end),
                            });
                        }
                        i = close + 1;
                        continue;
                    }
                    _ => {}
                }
            }
        }

        // 1b. Wrapper Sharding calls with entity props (`startShardRegion(typeArg, EntityActor.props(), ...)` / `registerShardRegion(...)`)
        if tokens[i].is_ident()
            && matches!(tokens[i].text, "startShardRegion" | "registerShardRegion")
            && !is_method_declaration(tokens, i, lang)
            && tokens.get(i + 1).map(|t| t.text) == Some("(")
            && let Some(close) = matching_delimiter(tokens, i + 1, "(", ")")
        {
            let args = split_top_level_args(&tokens[i + 2..close]);
            let looks_like_decl = args
                .first()
                .is_some_and(|a| a.iter().any(|t| t.text == ":"));
            if !looks_like_decl && let Some(props_arg) = args.get(1).copied() {
                let (actor_class_name, target_range, factory_method_name, factory_range) =
                    resolve_props_expr_tokens(
                        props_arg,
                        lang,
                        props_factories,
                        &local_props_vars,
                        positions,
                    );
                if actor_class_name.is_some() {
                    let shard_type_name = args
                        .first()
                        .and_then(|a| extract_string_or_const(a, text, string_constants));
                    let span_start = find_receiver_chain_start(tokens, i);
                    spawns.push(ActorSpawnCall {
                        kind: SpawnKind::ClusterSharding,
                        actor_class_name,
                        factory_method_name,
                        target_range,
                        factory_range,
                        call_range: positions.range(tokens[span_start].start, tokens[close].end),
                        enclosing_actor_index: enclosing_actor(tokens[span_start].start, tokens[close].end),
                        actor_name_arg: shard_type_name.clone(),
                        shard_type_name,
                        singleton_path: None,
                        is_proxy: false,
                    });
                    i = close + 1;
                    continue;
                }
            }
        }

        // 2. `context.actorOf(...)` / `getContext().actorOf(...)` / `system.actorOf(...)` / `actorOf(...)`
        let actor_of_match = if tokens[i].is_ident()
            && tokens[i].text == "actorOf"
            && tokens.get(i + 1).map(|t| t.text) == Some("(")
        {
            let is_dot = i > 0 && tokens[i - 1].text == ".";
            let recv = prev_receiver_ident(tokens, i);
            let enc = enclosing_actor(tokens[i].start, tokens[i + 1].end);
            let is_context = if is_dot {
                matches!(recv, Some("context" | "getContext"))
            } else {
                enc.is_some()
            };
            Some((i, i + 1, is_context, enc))
        } else {
            None
        };

        if let Some((call_start_tok, open_idx, is_context, enc)) = actor_of_match
            && let Some(close) = matching_delimiter(tokens, open_idx, "(", ")")
        {
            let args = split_top_level_args(&tokens[open_idx + 1..close]);
            let props_arg = find_named_or_positional_arg(&args, "props", 0);
            let name_arg = find_named_or_positional_arg(&args, "name", 1)
                .and_then(|a| extract_string_or_const(a, text, string_constants));

            let (mut actor_class_name, target_range, factory_method_name, factory_range) = props_arg
                .map(|a| resolve_props_expr_tokens(a, lang, props_factories, &local_props_vars, positions))
                .unwrap_or((None, None, None, None));

            let (singleton_kind, singleton_path) = props_arg
                .map(|a| detect_singleton_wrapper(a, text, string_constants))
                .unwrap_or((None, None));

            // If `actorOf(props())` calls an intra-file factory in the same Actor, fall back to factory target.
            if actor_class_name.is_none()
                && let Some(arg0) = props_arg
                && let Some(first_ident) = arg0.first().filter(|t| t.is_ident())
                && arg0.get(1).map(|t| t.text) == Some("(")
                && let Some(fdecl) = props_factories.iter().find(|f| f.method_name == first_ident.clean_ident())
            {
                actor_class_name = fdecl.target_actor_name.clone();
            }

            let kind = if let Some(sk) = singleton_kind {
                sk
            } else if is_context && enc.is_some() {
                SpawnKind::ContextChild
            } else {
                SpawnKind::SystemRoot
            };
            let is_proxy = kind == SpawnKind::ClusterSingletonProxy;
            let span_start = find_receiver_chain_start(tokens, call_start_tok);
            spawns.push(ActorSpawnCall {
                kind,
                actor_class_name,
                factory_method_name,
                target_range,
                factory_range,
                call_range: positions.range(tokens[span_start].start, tokens[close].end),
                enclosing_actor_index: enc,
                actor_name_arg: name_arg,
                shard_type_name: None,
                singleton_path,
                is_proxy,
            });
            i = close + 1;
            continue;
        }

        // 2b. Standalone `ClusterSingletonManager.props(...)` / `ClusterSingletonProxy.props(...)`
        if tokens[i].is_ident()
            && matches!(tokens[i].text, "ClusterSingletonManager" | "ClusterSingletonProxy")
            && tokens.get(i + 1).map(|t| t.text) == Some(".")
            && tokens.get(i + 2).is_some_and(|t| t.is_ident() && t.text == "props")
            && tokens.get(i + 3).map(|t| t.text) == Some("(")
            && let Some(close) = matching_delimiter(tokens, i + 3, "(", ")")
        {
            let args = split_top_level_args(&tokens[i + 4..close]);
            if tokens[i].text == "ClusterSingletonManager" {
                let props_arg = find_named_or_positional_arg(&args, "singletonProps", 0);
                let (actor_class_name, target_range, factory_method_name, factory_range) = props_arg
                    .map(|a| resolve_props_expr_tokens(a, lang, props_factories, &local_props_vars, positions))
                    .unwrap_or((None, None, None, None));
                if let (Some(actor_name), Some(var_name)) = (&actor_class_name, assigned_var_name(tokens, i)) {
                    upsert_local_var(&mut local_props_vars, var_name, actor_name.clone());
                }
                spawns.push(ActorSpawnCall {
                    kind: SpawnKind::ClusterSingleton,
                    actor_class_name,
                    factory_method_name,
                    target_range,
                    factory_range,
                    call_range: positions.range(tokens[i].start, tokens[close].end),
                    enclosing_actor_index: enclosing_actor(tokens[i].start, tokens[close].end),
                    actor_name_arg: None,
                    shard_type_name: None,
                    singleton_path: None,
                    is_proxy: false,
                });
            } else {
                let path_arg = find_named_or_positional_arg(&args, "singletonManagerPath", 0);
                let spath = path_arg.and_then(|a| extract_string_or_const(a, text, string_constants));
                spawns.push(ActorSpawnCall {
                    kind: SpawnKind::ClusterSingletonProxy,
                    actor_class_name: None,
                    factory_method_name: None,
                    target_range: None,
                    factory_range: None,
                    call_range: positions.range(tokens[i].start, tokens[close].end),
                    enclosing_actor_index: enclosing_actor(tokens[i].start, tokens[close].end),
                    actor_name_arg: None,
                    shard_type_name: None,
                    singleton_path: spath,
                    is_proxy: true,
                });
            }
            i = close + 1;
            continue;
        }

        // 3. Track `val p = Props.create(Target...)` for subsequent `actorOf(p)` resolution.
        if tokens[i].is_ident()
            && tokens[i].text == "Props"
            && let Some(var_name) = assigned_var_name(tokens, i)
        {
            let end_hint = (i + 24).min(tokens.len());
            let (name, _, _, _) =
                resolve_props_expr_tokens(&tokens[i..end_hint], lang, props_factories, &[], positions);
            if let Some(actor_name) = name {
                upsert_local_var(&mut local_props_vars, var_name, actor_name);
            }
        }

        // 4. Standalone factory call `WorkerActor.props(...)` / `WorkerActor.Companion.props(...)` / `ActorHelpers.createProps(WorkerActor.class, ...)`
        if tokens[i].is_ident()
            && is_upper_type_name(tokens[i].clean_ident())
            && !matches!(
                tokens[i].clean_ident(),
                "Props" | "System" | "Properties" | "Config" | "ClusterSingletonManager" | "ClusterSingletonProxy"
            )
            && !is_router_type_name(tokens[i].clean_ident())
            && !(i > 0 && tokens[i - 1].text == ".")
            && let Some((recv_tok, method_tok, open_idx, close_idx)) =
                match_factory_call_at(tokens, i, props_factories)
        {
            let call_inner = &tokens[open_idx + 1..close_idx];
            // Check if a class literal is passed as an argument (e.g. `ActorHelpers.props(Worker.class, ...)`).
            let (explicit_cls, explicit_range) = extract_any_class_literal(call_inner, lang, positions);
            let target_name = explicit_cls.or_else(|| {
                let rname = recv_tok.clean_ident();
                props_factories
                    .iter()
                    .find(|f| f.owner_name == rname && f.method_name == method_tok.clean_ident())
                    .and_then(|f| f.target_actor_name.clone())
                    .or_else(|| Some(rname.to_owned()))
            });
            let target_range = explicit_range.unwrap_or_else(|| positions.range(recv_tok.start, recv_tok.end));
            let factory_range = positions.range(method_tok.start, method_tok.end);
            if let (Some(actor_name), Some(var_name)) = (&target_name, assigned_var_name(tokens, i)) {
                upsert_local_var(&mut local_props_vars, var_name, actor_name.clone());
            }
            spawns.push(ActorSpawnCall {
                kind: SpawnKind::FactoryCall,
                actor_class_name: target_name,
                factory_method_name: Some(method_tok.clean_ident().to_owned()),
                target_range: Some(target_range),
                factory_range: Some(factory_range),
                call_range: positions.range(tokens[i].start, tokens[close_idx].end),
                enclosing_actor_index: enclosing_actor(tokens[i].start, tokens[close_idx].end),
                actor_name_arg: None,
                shard_type_name: None,
                singleton_path: None,
                is_proxy: false,
            });
            i = close_idx + 1;
            continue;
        }

        i += 1;
    }

    (spawns, shard_regions)
}

fn upsert_local_var(vars: &mut Vec<(String, String)>, name: String, actor: String) {
    if let Some((_, existing)) = vars.iter_mut().find(|(k, _)| *k == name) {
        *existing = actor;
    } else {
        vars.push((name, actor));
    }
}

fn assigned_var_name(tokens: &[Token<'_>], expr_start_idx: usize) -> Option<String> {
    if expr_start_idx < 2 || tokens[expr_start_idx - 1].text != "=" {
        return None;
    }
    let lhs = tokens[expr_start_idx - 2];
    if lhs.is_ident() {
        return Some(lhs.clean_ident().to_owned());
    }
    // Kotlin/Scala typed var: `val p: Props = ...`
    if expr_start_idx >= 4
        && let Some(colon) = (expr_start_idx.saturating_sub(6)..expr_start_idx - 1)
            .rev()
            .find(|&k| tokens[k].text == ":")
        && colon > 0
        && tokens[colon - 1].is_ident()
    {
        return Some(tokens[colon - 1].clean_ident().to_owned());
    }
    None
}

fn find_receiver_chain_start(tokens: &[Token<'_>], method_idx: usize) -> usize {
    if method_idx >= 2 && tokens[method_idx - 1].text == "." {
        if tokens[method_idx - 2].text == ")"
            && method_idx >= 4
            && tokens[method_idx - 3].text == "("
            && tokens[method_idx - 4].is_ident()
        {
            return method_idx - 4;
        }
        if tokens[method_idx - 2].is_ident() {
            return method_idx - 2;
        }
    }
    method_idx
}

fn find_named_or_positional_arg<'a>(
    args: &'a [&'a [Token<'a>]],
    named: &str,
    pos: usize,
) -> Option<&'a [Token<'a>]> {
    for arg in args {
        if arg.len() >= 3 && arg[0].is_ident() && arg[0].clean_ident() == named && arg[1].text == "=" {
            return Some(&arg[2..]);
        }
    }
    args.get(pos).copied()
}

fn extract_string_or_const(
    arg: &[Token<'_>],
    text: &str,
    string_constants: &[StringConstant],
) -> Option<String> {
    if arg.len() == 1
        && let TokenKind::StringLit { inner_start, inner_end } = arg[0].kind
    {
        return Some(text[inner_start..inner_end].to_owned());
    }
    if let Some(const_tok) = extract_const_ident(arg) {
        let cname = const_tok.clean_ident();
        if let Some(found) = string_constants.iter().find(|c| c.name == cname) {
            return Some(found.value.clone());
        }
    }
    None
}

fn match_factory_call_at<'a>(
    tokens: &'a [Token<'a>],
    start_idx: usize,
    props_factories: &[PropsFactoryDecl],
) -> Option<(Token<'a>, Token<'a>, usize, usize)> {
    // Match `Receiver.props(...)`, `Receiver.Companion.props(...)`, or `pkg.Receiver.props(...)`.
    let mut cur = start_idx;
    let mut recv_tok = tokens[start_idx];
    while tokens.get(cur + 1).map(|t| t.text) == Some(".")
        && let Some(next) = tokens.get(cur + 2).filter(|t| t.is_ident())
    {
        if tokens.get(cur + 3).map(|t| t.text) == Some("(") {
            let method = next.clean_ident();
            let is_factory_name = matches!(method, "props" | "createProps" | "actorProps")
                || props_factories
                    .iter()
                    .any(|f| f.method_name == method && (f.owner_name == recv_tok.clean_ident() || f.owner_name.is_empty()));
            if is_factory_name
                && let Some(close) = matching_delimiter(tokens, cur + 3, "(", ")")
            {
                return Some((recv_tok, *next, cur + 3, close));
            }
            return None;
        }
        if is_upper_type_name(next.clean_ident()) && next.clean_ident() != "Companion" {
            recv_tok = *next;
        }
        cur += 2;
    }
    None
}

fn extract_any_class_literal(
    tokens: &[Token<'_>],
    lang: SourceLang,
    positions: &mut Positions<'_>,
) -> (Option<String>, Option<Range>) {
    for arg in split_top_level_args(tokens) {
        let (name, range) = extract_class_literal(arg, positions);
        if name.is_some() {
            return (name, range);
        }
        if lang == SourceLang::Scala {
            let (sname, srange) = extract_scala_class_of(arg, positions);
            if sname.is_some() {
                return (sname, srange);
            }
        }
    }
    (None, None)
}

fn detect_singleton_wrapper(
    expr: &[Token<'_>],
    text: &str,
    string_constants: &[StringConstant],
) -> (Option<SpawnKind>, Option<String>) {
    for (idx, tok) in expr.iter().enumerate() {
        if tok.is_ident()
            && matches!(tok.text, "ClusterSingletonManager" | "ClusterSingletonProxy")
            && expr.get(idx + 1).map(|t| t.text) == Some(".")
            && expr.get(idx + 2).is_some_and(|t| t.is_ident() && t.text == "props")
            && expr.get(idx + 3).map(|t| t.text) == Some("(")
            && let Some(close) = matching_delimiter(expr, idx + 3, "(", ")")
        {
            if tok.text == "ClusterSingletonManager" {
                return (Some(SpawnKind::ClusterSingleton), None);
            }
            let args = split_top_level_args(&expr[idx + 4..close]);
            let path = find_named_or_positional_arg(&args, "singletonManagerPath", 0)
                .and_then(|a| extract_string_or_const(a, text, string_constants));
            return (Some(SpawnKind::ClusterSingletonProxy), path);
        }
    }
    (None, None)
}

fn resolve_props_expr_tokens(
    expr: &[Token<'_>],
    lang: SourceLang,
    props_factories: &[PropsFactoryDecl],
    local_props_vars: &[(String, String)],
    positions: &mut Positions<'_>,
) -> (Option<String>, Option<Range>, Option<String>, Option<Range>) {
    if expr.is_empty() {
        return (None, None, None, None);
    }

    // Unwrap `ClusterSingletonManager.props(singletonProps, ...)` or ignore `ClusterSingletonProxy.props(...)`.
    for (idx, tok) in expr.iter().enumerate() {
        if tok.is_ident()
            && matches!(tok.text, "ClusterSingletonManager" | "ClusterSingletonProxy")
            && expr.get(idx + 1).map(|t| t.text) == Some(".")
            && expr.get(idx + 2).is_some_and(|t| t.is_ident() && t.text == "props")
            && expr.get(idx + 3).map(|t| t.text) == Some("(")
            && let Some(close) = matching_delimiter(expr, idx + 3, "(", ")")
        {
            if tok.text == "ClusterSingletonProxy" {
                return (None, None, None, None);
            }
            let args = split_top_level_args(&expr[idx + 4..close]);
            if let Some(inner_props) = find_named_or_positional_arg(&args, "singletonProps", 0) {
                return resolve_props_expr_tokens(
                    inner_props,
                    lang,
                    props_factories,
                    local_props_vars,
                    positions,
                );
            }
            return (None, None, None, None);
        }
    }

    // Direct `Props.create(...)` / `Props[...]` / `Props(...)`
    let (direct_name, direct_range) = extract_target_from_props_tokens(expr, lang, positions);
    if direct_name.is_some() {
        return (direct_name, direct_range, None, None);
    }

    // Factory call `Worker.props(...)` / `Worker.Companion.props(...)`
    for idx in 0..expr.len() {
        if expr[idx].is_ident()
            && is_upper_type_name(expr[idx].clean_ident())
            && !matches!(expr[idx].clean_ident(), "Props" | "System" | "Properties" | "Config")
            && let Some((recv_tok, method_tok, open_idx, close_idx)) =
                match_factory_call_at(expr, idx, props_factories)
        {
            let inner = &expr[open_idx + 1..close_idx];
            let (explicit_cls, explicit_range) = extract_any_class_literal(inner, lang, positions);
            let target_name = explicit_cls.or_else(|| {
                let rname = recv_tok.clean_ident();
                props_factories
                    .iter()
                    .find(|f| f.owner_name == rname && f.method_name == method_tok.clean_ident())
                    .and_then(|f| f.target_actor_name.clone())
                    .or_else(|| Some(rname.to_owned()))
            });
            let target_range = explicit_range.unwrap_or_else(|| positions.range(recv_tok.start, recv_tok.end));
            return (
                target_name,
                Some(target_range),
                Some(method_tok.clean_ident().to_owned()),
                Some(positions.range(method_tok.start, method_tok.end)),
            );
        }
    }

    // Local props variable `val p = ...; actorOf(p)`
    if expr.len() == 1
        && expr[0].is_ident()
        && let Some((_, actor_name)) = local_props_vars.iter().rev().find(|(k, _)| k == expr[0].clean_ident())
    {
        return (
            Some(actor_name.clone()),
            Some(positions.range(expr[0].start, expr[0].end)),
            None,
            None,
        );
    }

    (None, None, None, None)
}

fn infer_param_roles(
    text: &str,
    param_slice: &[Token<'_>],
    params: &[String],
    body_toks: &[Token<'_>],
    string_constants: &[StringConstant],
    hocon_refs: &mut Vec<HoconCodeRef>,
    positions: &mut Positions<'_>,
) -> Vec<(usize, String, HoconRefKind)> {
    let mut roles = Vec::new();
    let arg_slices = split_top_level_args(param_slice);

    for (idx, pname) in params.iter().enumerate() {
        let mut kind = None;
        for w in body_toks.windows(5) {
            if w[0].text == "."
                && w[1].is_ident()
                && w[2].text == "("
                && w[3].is_ident()
                && w[3].clean_ident() == pname
                && w[4].text == ")"
            {
                if w[1].text == "withDispatcher" {
                    kind = Some(HoconRefKind::Dispatcher);
                    break;
                } else if w[1].text == "withMailbox" {
                    kind = Some(HoconRefKind::Mailbox);
                    break;
                }
            }
        }
        if kind.is_none() {
            let lower = pname.to_ascii_lowercase();
            if lower.contains("dispatcher") {
                kind = Some(HoconRefKind::Dispatcher);
            } else if lower.contains("mailbox") {
                kind = Some(HoconRefKind::Mailbox);
            }
        }
        if let Some(ref_kind) = kind {
            roles.push((idx, pname.clone(), ref_kind));
            // Capture default parameter values (e.g. `dispatcher: String = PLAYER_ACTOR_DISPATCHER`).
            if let Some(pslice) = arg_slices.get(idx)
                && let Some(eq) = pslice.iter().position(|t| t.text == "=")
            {
                let default_toks = &pslice[eq + 1..];
                if default_toks.len() == 1
                    && let TokenKind::StringLit { inner_start, inner_end } = default_toks[0].kind
                {
                    let range = positions.range(inner_start, inner_end);
                    if !hocon_refs.iter().any(|r| r.range == range) {
                        hocon_refs.push(HoconCodeRef {
                            kind: ref_kind,
                            key: text[inner_start..inner_end].to_owned(),
                            const_name: None,
                            range,
                        });
                    }
                } else if let Some(const_tok) = extract_const_ident(default_toks) {
                    let cname = const_tok.clean_ident();
                    let resolved = string_constants
                        .iter()
                        .find(|c| c.name == cname)
                        .map(|c| c.value.clone())
                        .unwrap_or_default();
                    let range = positions.range(const_tok.start, const_tok.end);
                    if !hocon_refs.iter().any(|r| r.range == range) {
                        hocon_refs.push(HoconCodeRef {
                            kind: ref_kind,
                            key: resolved,
                            const_name: Some(cname.to_owned()),
                            range,
                        });
                    }
                }
            }
        }
    }
    roles
}

fn scan_props_helper_calls(
    text: &str,
    tokens: &[Token<'_>],
    frameworks: &DetectedFrameworks,
    props_factories: &[PropsFactoryDecl],
    string_constants: &[StringConstant],
    hocon_refs: &mut Vec<HoconCodeRef>,
    positions: &mut Positions<'_>,
) -> Vec<PropsHelperCall> {
    if frameworks.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].is_ident()
            && is_upper_type_name(tokens[i].clean_ident())
            && !matches!(
                tokens[i].clean_ident(),
                "Props" | "System" | "Properties" | "Config" | "ClusterSingletonManager" | "ClusterSingletonProxy"
            )
            && !is_router_type_name(tokens[i].clean_ident())
            && !(i > 0 && tokens[i - 1].text == ".")
            && let Some((recv_tok, method_tok, open_idx, close_idx)) =
                match_factory_call_at(tokens, i, props_factories)
        {
            let recv_name = recv_tok.clean_ident().to_owned();
            let method_name = method_tok.clean_ident().to_owned();
            let local_factory = props_factories
                .iter()
                .find(|f| f.owner_name == recv_name && f.method_name == method_name);

            let raw_args = split_top_level_args(&tokens[open_idx + 1..close_idx]);
            let mut parsed_args = Vec::new();

            for (idx, arg) in raw_args.iter().enumerate() {
                let (named_param, val_toks) =
                    if arg.len() >= 3 && arg[0].is_ident() && arg[1].text == "=" {
                        (Some(arg[0].clean_ident().to_owned()), &arg[2..])
                    } else {
                        (None, *arg)
                    };

                let known_kind = named_param
                    .as_deref()
                    .and_then(|n| {
                        let lower = n.to_ascii_lowercase();
                        if lower.contains("dispatcher") {
                            Some(HoconRefKind::Dispatcher)
                        } else if lower.contains("mailbox") {
                            Some(HoconRefKind::Mailbox)
                        } else {
                            None
                        }
                    })
                    .or_else(|| {
                        local_factory.and_then(|f| {
                            if let Some(n) = named_param.as_deref() {
                                f.param_roles
                                    .iter()
                                    .find(|(_, pname, _)| pname == n)
                                    .map(|(_, _, k)| *k)
                            } else {
                                f.param_roles
                                    .iter()
                                    .find(|(pidx, _, _)| *pidx == idx)
                                    .map(|(_, _, k)| *k)
                            }
                        })
                    });

                if val_toks.len() == 1
                    && let TokenKind::StringLit { inner_start, inner_end } = val_toks[0].kind
                {
                    let key = text[inner_start..inner_end].to_owned();
                    let range = positions.range(inner_start, inner_end);
                    if let Some(kind) = known_kind
                        && !hocon_refs.iter().any(|r| r.range == range)
                    {
                        hocon_refs.push(HoconCodeRef {
                            kind,
                            key: key.clone(),
                            const_name: None,
                            range,
                        });
                    }
                    parsed_args.push(PropsHelperArg {
                        index: idx,
                        named_param,
                        key,
                        const_name: None,
                        range,
                        known_kind,
                    });
                } else if let Some(const_tok) = extract_const_ident(val_toks) {
                    let cname = const_tok.clean_ident();
                    if matches!(cname, "this" | "self" | "null" | "true" | "false") {
                        continue;
                    }
                    let resolved = string_constants
                        .iter()
                        .find(|c| c.name == cname)
                        .map(|c| c.value.clone())
                        .unwrap_or_default();
                    let range = positions.range(const_tok.start, const_tok.end);
                    if let Some(kind) = known_kind
                        && !hocon_refs.iter().any(|r| r.range == range)
                    {
                        hocon_refs.push(HoconCodeRef {
                            kind,
                            key: resolved.clone(),
                            const_name: Some(cname.to_owned()),
                            range,
                        });
                    }
                    parsed_args.push(PropsHelperArg {
                        index: idx,
                        named_param,
                        key: resolved,
                        const_name: Some(cname.to_owned()),
                        range,
                        known_kind,
                    });
                }
            }

            if !parsed_args.is_empty() {
                out.push(PropsHelperCall {
                    receiver_name: recv_name,
                    method_name,
                    args: parsed_args,
                });
            }

            // Advance past `Receiver.method(` (not `close_idx`) so nested calls inside args are still visited if any.
            i = open_idx + 1;
            continue;
        }
        i += 1;
    }

    out
}

fn scan_state_handlers_and_transitions(
    text: &str,
    tokens: &[Token<'_>],
    lang: SourceLang,
    actors: &[ActorClass],
    positions: &mut Positions<'_>,
) -> (Vec<StateHandlerMethod>, Vec<BehaviorTransition>) {
    let mut state_handlers = Vec::new();
    let mut transitions = Vec::new();

    for (actor_idx, actor) in actors.iter().enumerate() {
        let start_tok = tokens.partition_point(|t| t.start < actor.body_start_byte);
        let end_tok = tokens.partition_point(|t| t.end <= actor.body_end_byte);
        if start_tok >= end_tok {
            continue;
        }
        let body = &tokens[start_tok..end_tok];
        let mut brace_depth = 0usize;
        let mut i = 0usize;

        while i < body.len() {
            let tok = body[i];
            if tok.text == "{" {
                brace_depth += 1;
                i += 1;
                continue;
            }
            if tok.text == "}" {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
                continue;
            }

            // 1. StateHandlerMethod at top level of the Actor body (`brace_depth == 1`).
            if brace_depth == 1 {
                let matched_state = match lang {
                    SourceLang::Java => {
                        if tok.is_ident()
                            && tok.text == "Receive"
                            && !body.get(i.wrapping_sub(1)).is_some_and(|p| p.text == "new")
                            && let Some(name_tok) = body.get(i + 1).filter(|t| t.is_ident())
                        {
                            let after_name = body.get(i + 2).map(|t| t.text);
                            if after_name == Some("(")
                                && let Some(close_p) = matching_delimiter(body, i + 2, "(", ")")
                                && body.get(close_p + 1).map(|t| t.text) == Some("{")
                                && let Some(close_b) = matching_delimiter(body, close_p + 1, "{", "}")
                            {
                                Some((name_tok, close_p + 1, close_b))
                            } else if after_name == Some("=") {
                                find_expr_body_end(text, body, i + 3)
                                    .map(|end| (name_tok, i + 3, end))
                            } else if after_name == Some(";") {
                                Some((name_tok, i + 1, i + 1))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    SourceLang::Kotlin => {
                        if tok.is_ident()
                            && tok.text == "fun"
                            && let Some(name_tok) = body.get(i + 1).filter(|t| t.is_ident())
                            && body.get(i + 2).map(|t| t.text) == Some("(")
                            && let Some(close_p) = matching_delimiter(body, i + 2, "(", ")")
                        {
                            let mut cur = close_p + 1;
                            let mut returns_receive = false;
                            if body.get(cur).map(|t| t.text) == Some(":") {
                                cur += 1;
                                while cur < body.len() && !matches!(body[cur].text, "{" | "=") {
                                    if body[cur].is_ident() && body[cur].text == "Receive" {
                                        returns_receive = true;
                                    }
                                    cur += 1;
                                }
                            }
                            if returns_receive {
                                if body.get(cur).map(|t| t.text) == Some("{")
                                    && let Some(close_b) = matching_delimiter(body, cur, "{", "}")
                                {
                                    Some((name_tok, cur, close_b))
                                } else if body.get(cur).map(|t| t.text) == Some("=") {
                                    find_expr_body_end(text, body, cur + 1)
                                        .map(|end| (name_tok, cur + 1, end))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else if tok.is_ident()
                            && matches!(tok.text, "val" | "var")
                            && let Some(name_tok) = body.get(i + 1).filter(|t| t.is_ident())
                        {
                            let mut cur = i + 2;
                            let mut is_receive_type = false;
                            if body.get(cur).map(|t| t.text) == Some(":") {
                                cur += 1;
                                while cur < body.len() && !matches!(body[cur].text, "=" | ";" | "}") {
                                    if cur > i + 3
                                        && text[body[cur - 1].end..body[cur].start].contains('\n')
                                        && !matches!(body[cur - 1].text, ":" | "." | "<" | ",")
                                    {
                                        break;
                                    }
                                    if body[cur].is_ident() && body[cur].text == "Receive" {
                                        is_receive_type = true;
                                    }
                                    cur += 1;
                                }
                            }
                            if body.get(cur).map(|t| t.text) == Some("=")
                                && let Some(end) = find_expr_body_end(text, body, cur + 1)
                            {
                                let has_rb = body[cur + 1..=end]
                                    .iter()
                                    .any(|t| t.is_ident() && t.text == "receiveBuilder");
                                if is_receive_type || has_rb {
                                    Some((name_tok, cur + 1, end))
                                } else {
                                    None
                                }
                            } else if is_receive_type {
                                Some((name_tok, i + 1, i + 1))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    SourceLang::Scala => {
                        if tok.is_ident()
                            && matches!(tok.text, "def" | "val" | "var")
                            && let Some(name_tok) = body.get(i + 1).filter(|t| t.is_ident())
                        {
                            let mut cur = i + 2;
                            while body.get(cur).map(|t| t.text) == Some("(")
                                && let Some(cp) = matching_delimiter(body, cur, "(", ")")
                            {
                                cur = cp + 1;
                            }
                            let mut is_receive_type = false;
                            if body.get(cur).map(|t| t.text) == Some(":") {
                                cur += 1;
                                while cur < body.len() && !matches!(body[cur].text, "=" | "{" | "}") {
                                    if cur > i + 3
                                        && text[body[cur - 1].end..body[cur].start].contains('\n')
                                        && !matches!(body[cur - 1].text, ":" | "." | "[" | ",")
                                    {
                                        break;
                                    }
                                    if body[cur].is_ident()
                                        && matches!(body[cur].text, "Receive" | "PartialFunction")
                                    {
                                        is_receive_type = true;
                                    }
                                    cur += 1;
                                }
                            }
                            if body.get(cur).map(|t| t.text) == Some("=") {
                                cur += 1;
                                if is_receive_type {
                                    if body.get(cur).map(|t| t.text) == Some("{")
                                        && let Some(close_b) = matching_delimiter(body, cur, "{", "}")
                                    {
                                        Some((name_tok, cur, close_b))
                                    } else {
                                        find_expr_body_end(text, body, cur).map(|end| (name_tok, cur, end))
                                    }
                                } else {
                                    None
                                }
                            } else if is_receive_type {
                                Some((name_tok, i + 1, i + 1))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                };

                if let Some((name_tok, b_start, b_end)) = matched_state {
                    let sname = name_tok.clean_ident();
                    if !MESSAGE_HANDLER_METHODS.contains(&sname) {
                        state_handlers.push(StateHandlerMethod {
                            actor_index: actor_idx,
                            name: sname.to_owned(),
                            name_range: positions.range(name_tok.start, name_tok.end),
                            body_start_byte: body[b_start].start,
                            body_end_byte: body[b_end].end,
                        });
                    }
                }
            }

            // 2. `context.become(...)` / `getContext().become(...)` / `become(...)` / `unbecome()`.
            if tok.is_ident()
                && matches!(tok.text, "become" | "unbecome")
                && body.get(i + 1).map(|t| t.text) == Some("(")
                && let Some(close_p) = matching_delimiter(body, i + 1, "(", ")")
            {
                let ok_recv = if i > 0 && body[i - 1].text == "." {
                    matches!(prev_receiver_ident(body, i), Some("context" | "getContext" | "this"))
                } else {
                    true
                };
                if ok_recv {
                    let is_unbecome = tok.text == "unbecome";
                    let span_start = find_receiver_chain_start(body, i);
                    let call_range = positions.range(body[span_start].start, body[close_p].end);
                    let line = call_range.start.line;
                    let (target_state_name, target_range) = if is_unbecome {
                        (None, None)
                    } else {
                        let args = split_top_level_args(&body[i + 2..close_p]);
                        args.first()
                            .and_then(|first| extract_become_target(first, positions))
                            .map(|(n, r)| (Some(n), Some(r)))
                            .unwrap_or((None, None))
                    };
                    transitions.push(BehaviorTransition {
                        actor_index: actor_idx,
                        target_state_name,
                        target_range,
                        is_unbecome,
                        call_range,
                        line,
                    });
                }
            }

            i += 1;
        }
    }

    (state_handlers, transitions)
}

fn extract_become_target(
    arg: &[Token<'_>],
    positions: &mut Positions<'_>,
) -> Option<(String, Range)> {
    // Strip optional `this.` prefix.
    let slice = if arg.len() >= 3 && arg[0].text == "this" && arg[1].text == "." {
        &arg[2..]
    } else {
        arg
    };
    let head = slice.first().filter(|t| t.is_ident())?;
    let name = head.clean_ident();
    if matches!(name, "receiveBuilder" | "getReceiveBuilder" | "new") {
        return None;
    }
    // Accept `state` or `state(...)` (and disallow chained `.method` after `()`).
    if slice.len() == 1 {
        return Some((name.to_owned(), positions.range(head.start, head.end)));
    }
    if slice.get(1).map(|t| t.text) == Some("(")
        && let Some(close) = matching_delimiter(slice, 1, "(", ")")
        && close + 1 == slice.len()
    {
        return Some((name.to_owned(), positions.range(head.start, head.end)));
    }
    None
}

fn scan_log_calls(text: &str, tokens: &[Token<'_>], positions: &mut Positions<'_>) -> Vec<LogCall> {
    let mut out = Vec::new();
    let mut i = 0usize;

    while i + 3 < tokens.len() {
        let (method_idx, open_idx) = if tokens[i].is_ident()
            && matches!(tokens[i].text, "log" | "logger")
            && tokens[i + 1].text == "."
            && tokens[i + 2].is_ident()
            && matches!(tokens[i + 2].text, "error" | "warning" | "info" | "debug")
            && tokens[i + 3].text == "("
        {
            (i + 2, i + 3)
        } else if i + 5 < tokens.len()
            && tokens[i].is_ident()
            && matches!(tokens[i].text, "getLog" | "log")
            && tokens[i + 1].text == "("
            && tokens[i + 2].text == ")"
            && tokens[i + 3].text == "."
            && tokens[i + 4].is_ident()
            && matches!(tokens[i + 4].text, "error" | "warning" | "info" | "debug")
            && tokens[i + 5].text == "("
        {
            (i + 4, i + 5)
        } else {
            i += 1;
            continue;
        };
        let Some(close_idx) = matching_delimiter(tokens, open_idx, "(", ")") else {
            i += 1;
            continue;
        };

        let args = split_top_level_args(&tokens[open_idx + 1..close_idx]);
        if !args.is_empty() {
            // `error(cause, "fmt {}", arg)` / `warning(cause, "fmt {}", arg)` overload:
            let has_throwable_first = matches!(tokens[method_idx].text, "error" | "warning")
                && args.len() >= 2
                && !arg_has_string_or_concat(args[0])
                && single_string_literal(args[1]).is_some();

            let template_arg_idx = if has_throwable_first { 1 } else { 0 };
            let template_arg = args[template_arg_idx];

            let mut placeholder_mismatch = None;
            let mut concatenation_range = None;

            if let Some((inner_start, inner_end, tok_start, tok_end)) = single_string_literal(template_arg) {
                let template_str = &text[inner_start..inner_end];
                let expected = count_placeholders(template_str);
                let actual = args.len() - 1 - template_arg_idx;
                if expected != actual {
                    placeholder_mismatch = Some(PlaceholderMismatch {
                        expected,
                        actual,
                        template_range: positions.range(tok_start, tok_end),
                    });
                }
            } else if has_non_literal_concat(template_arg) {
                concatenation_range = Some(positions.range(
                    template_arg.first().unwrap().start,
                    template_arg.last().unwrap().end,
                ));
            }

            if placeholder_mismatch.is_some() || concatenation_range.is_some() {
                out.push(LogCall {
                    method: tokens[method_idx].text.to_owned(),
                    range: positions.range(tokens[i].start, tokens[close_idx].end),
                    placeholder_mismatch,
                    concatenation_range,
                });
            }
        }

        i = close_idx + 1;
    }

    out
}

fn split_top_level_args<'a>(tokens: &'a [Token<'a>]) -> Vec<&'a [Token<'a>]> {
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.text {
            "(" | "[" | "{" | "<" => depth += 1,
            ")" | "]" | "}" | ">" => depth = depth.saturating_sub(1),
            "," if depth == 0 => {
                if start < idx {
                    args.push(&tokens[start..idx]);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        args.push(&tokens[start..]);
    }
    args
}

fn single_string_literal(arg: &[Token<'_>]) -> Option<(usize, usize, usize, usize)> {
    if arg.len() != 1 {
        return None;
    }
    match arg[0].kind {
        TokenKind::StringLit { inner_start, inner_end } => {
            Some((inner_start, inner_end, arg[0].start, arg[0].end))
        }
        _ => None,
    }
}

fn arg_has_string_or_concat(arg: &[Token<'_>]) -> bool {
    let mut depth = 0usize;
    for t in arg {
        match t.text {
            "(" | "[" | "{" | "<" => depth += 1,
            ")" | "]" | "}" | ">" => depth = depth.saturating_sub(1),
            _ if depth == 0 && (t.is_string() || t.text == "+") => return true,
            _ => {}
        }
    }
    false
}

fn has_non_literal_concat(arg: &[Token<'_>]) -> bool {
    let mut depth = 0usize;
    let mut has_plus = false;
    let mut has_string = false;
    let mut has_non_string = false;
    for tok in arg {
        match tok.text {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            "+" if depth == 0 => has_plus = true,
            _ if depth == 0 => {
                if tok.is_string() {
                    has_string = true;
                } else {
                    has_non_string = true;
                }
            }
            _ => {}
        }
    }
    has_plus && has_string && has_non_string
}

fn count_placeholders(template: &str) -> usize {
    let bytes = template.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'{' && bytes[i + 1] == b'}' {
            count += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    count
}

fn scan_string_constants(
    text: &str,
    tokens: &[Token<'_>],
    lang: SourceLang,
    positions: &mut Positions<'_>,
) -> Vec<StringConstant> {
    let mut out = Vec::new();
    let mut i = 0usize;

    while i + 3 < tokens.len() {
        match lang {
            SourceLang::Kotlin | SourceLang::Scala => {
                let is_val = tokens[i].is_ident()
                    && ((lang == SourceLang::Kotlin && matches!(tokens[i].text, "val" | "var"))
                        || (lang == SourceLang::Scala && tokens[i].text == "val"));
                if is_val && tokens[i + 1].is_ident() {
                    let name_tok = tokens[i + 1];
                    let mut eq_idx = i + 2;
                    // Optional `: String` / `: kotlin.String` type annotation.
                    if tokens.get(eq_idx).map(|t| t.text) == Some(":") {
                        eq_idx += 1;
                        while eq_idx < tokens.len() && (tokens[eq_idx].is_ident() || tokens[eq_idx].text == ".") {
                            eq_idx += 1;
                        }
                    }
                    if tokens.get(eq_idx).map(|t| t.text) == Some("=")
                        && let Some(val_tok) = tokens.get(eq_idx + 1)
                        && let TokenKind::StringLit { inner_start, inner_end } = val_tok.kind
                        && !tokens.get(eq_idx + 2).is_some_and(|t| t.text == "+")
                    {
                        out.push(StringConstant {
                            name: name_tok.clean_ident().to_owned(),
                            value: text[inner_start..inner_end].to_owned(),
                            range: positions.range(name_tok.start, name_tok.end),
                        });
                        i = eq_idx + 2;
                        continue;
                    }
                }
            }
            SourceLang::Java => {
                if tokens[i].is_ident()
                    && tokens[i].text == "String"
                    && tokens[i + 1].is_ident()
                    && tokens[i + 2].text == "="
                    && let TokenKind::StringLit { inner_start, inner_end } = tokens[i + 3].kind
                    && tokens.get(i + 4).map(|t| t.text) == Some(";")
                {
                    let name_tok = tokens[i + 1];
                    out.push(StringConstant {
                        name: name_tok.clean_ident().to_owned(),
                        value: text[inner_start..inner_end].to_owned(),
                        range: positions.range(name_tok.start, name_tok.end),
                    });
                    i += 5;
                    continue;
                }
            }
        }
        i += 1;
    }

    out
}

fn scan_hocon_refs(
    text: &str,
    tokens: &[Token<'_>],
    frameworks: &DetectedFrameworks,
    string_constants: &[StringConstant],
    positions: &mut Positions<'_>,
) -> Vec<HoconCodeRef> {
    let has_config_hint = !frameworks.is_empty() || text.contains("typesafe.config");
    if !has_config_hint {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 3 < tokens.len() {
        if tokens[i].text == "." && tokens[i + 1].is_ident() && tokens[i + 2].text == "(" {
            let method = tokens[i + 1].text;
            let kind = match method {
                "withDispatcher" | "fromConfig" => Some(HoconRefKind::Dispatcher),
                "withMailbox" => Some(HoconRefKind::Mailbox),
                "lookup" if is_dispatcher_lookup(tokens, i) => Some(HoconRefKind::Dispatcher),
                "getConfig"
                | "getString"
                | "getInt"
                | "getLong"
                | "getBoolean"
                | "getDouble"
                | "getDuration"
                | "getStringList"
                | "hasPath"
                    if is_config_receiver(tokens, i) =>
                {
                    Some(HoconRefKind::ConfigPath)
                }
                _ => None,
            };

            if let Some(ref_kind) = kind
                && let Some(close) = matching_delimiter(tokens, i + 2, "(", ")")
            {
                let inner = &tokens[i + 3..close];
                if inner.len() == 1
                    && let TokenKind::StringLit { inner_start, inner_end } = inner[0].kind
                {
                    out.push(HoconCodeRef {
                        kind: ref_kind,
                        key: text[inner_start..inner_end].to_owned(),
                        const_name: None,
                        range: positions.range(inner_start, inner_end),
                    });
                    i = close + 1;
                    continue;
                } else if let Some(const_tok) = extract_const_ident(inner) {
                    let cname = const_tok.clean_ident();
                    let resolved = string_constants
                        .iter()
                        .find(|c| c.name == cname)
                        .map(|c| c.value.clone())
                        .unwrap_or_default();
                    out.push(HoconCodeRef {
                        kind: ref_kind,
                        key: resolved,
                        const_name: Some(cname.to_owned()),
                        range: positions.range(const_tok.start, const_tok.end),
                    });
                    i = close + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

fn extract_const_ident<'a>(inner: &[Token<'a>]) -> Option<Token<'a>> {
    if inner.is_empty() {
        return None;
    }
    // Accept `PLAYER_ACTOR_DISPATCHER` or `PekkoConsts.PLAYER_ACTOR_DISPATCHER`.
    if inner.iter().enumerate().all(|(idx, t)| {
        if idx % 2 == 0 {
            t.is_ident()
        } else {
            t.text == "."
        }
    }) && inner.len() % 2 == 1
    {
        return inner.last().copied();
    }
    None
}

fn is_dispatcher_lookup(tokens: &[Token<'_>], dot_idx: usize) -> bool {
    let start = dot_idx.saturating_sub(6);
    tokens[start..dot_idx]
        .iter()
        .any(|t| t.is_ident() && t.text == "dispatchers")
}

fn is_config_receiver(tokens: &[Token<'_>], dot_idx: usize) -> bool {
    let start = dot_idx.saturating_sub(8);
    tokens[start..dot_idx].iter().any(|t| {
        t.is_ident() && {
            let lower = t.text.to_ascii_lowercase();
            lower.contains("config") || lower == "cfg" || lower == "settings"
        }
    })
}

fn scan_send_calls(
    text: &str,
    tokens: &[Token<'_>],
    lang: SourceLang,
    frameworks: &DetectedFrameworks,
    actors: &[ActorClass],
    positions: &mut Positions<'_>,
) -> Vec<SendCall> {
    if frameworks.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut local_var_types: Vec<(String, String)> = Vec::new();
    let mut i = 0usize;

    let enclosing_actor = |byte_start: usize, byte_end: usize| -> Option<usize> {
        actors
            .iter()
            .position(|a| byte_start >= a.body_start_byte && byte_end <= a.body_end_byte)
    };

    while i < tokens.len() {
        // Track simple typed variable declarations (`val msg: MyMsg = ...` / `MyMsg msg = ...`) and constructor bindings (`val msg = MyMsg(...)`).
        if let Some((var_name, ty_name)) = match_typed_var_decl(tokens, i, lang) {
            upsert_local_var(&mut local_var_types, var_name, ty_name);
        }

        // `.tell(msg, sender)` or `.tellNoSender(msg)`
        if tokens[i].text == "."
            && let Some(method_tok) = tokens.get(i + 1).filter(|t| t.is_ident() && matches!(t.text, "tell" | "tellNoSender"))
            && tokens.get(i + 2).is_some_and(|t| t.text == "(")
            && let Some(close) = matching_delimiter(tokens, i + 2, "(", ")")
        {
            let args = split_top_level_args(&tokens[i + 3..close]);
            if let Some(first_arg) = args.first()
                && let Some((msg_type, range)) =
                    extract_sent_message_type(first_arg, lang, &local_var_types, positions)
            {
                let span_start = find_receiver_chain_start(tokens, i + 1);
                let call_range = positions.range(tokens[span_start].start, tokens[close].end);
                let kind = if method_tok.text == "tellNoSender" {
                    SendKind::TellNoSender
                } else {
                    SendKind::Tell
                };
                out.push(SendCall {
                    message_type: msg_type,
                    kind,
                    range,
                    line: call_range.start.line,
                    call_range,
                    enclosing_actor_index: enclosing_actor(tokens[span_start].start, tokens[close].end),
                    target_ref_hint: prev_receiver_ident(tokens, i + 1).map(str::to_owned),
                });
            }
            i = close + 1;
            continue;
        }

        // `Patterns.ask(ref, msg, ...)` or `PatternsCS.ask(ref, msg, ...)` or `ask(ref, msg, ...)`
        if tokens[i].is_ident()
            && tokens[i].text == "ask"
            && tokens.get(i + 1).is_some_and(|t| t.text == "(")
            && let Some(close) = matching_delimiter(tokens, i + 1, "(", ")")
        {
            let args = split_top_level_args(&tokens[i + 2..close]);
            if let Some(msg_arg) = args.get(1)
                && let Some((msg_type, range)) =
                    extract_sent_message_type(msg_arg, lang, &local_var_types, positions)
            {
                let span_start = find_receiver_chain_start(tokens, i);
                let call_range = positions.range(tokens[span_start].start, tokens[close].end);
                let target_ref_hint = args
                    .first()
                    .and_then(|a| a.last().filter(|t| t.is_ident()).map(|t| t.clean_ident().to_owned()));
                out.push(SendCall {
                    message_type: msg_type,
                    kind: SendKind::Ask,
                    range,
                    line: call_range.start.line,
                    call_range,
                    enclosing_actor_index: enclosing_actor(tokens[span_start].start, tokens[close].end),
                    target_ref_hint,
                });
            }
            i = close + 1;
            continue;
        }

        // Scala infix `ref ! msg` or `ref ? msg`
        if lang == SourceLang::Scala
            && matches!(tokens[i].text, "!" | "?")
            && i > 0
            && (tokens[i - 1].is_ident() || matches!(tokens[i - 1].text, ")" | "]"))
            && !tokens.get(i + 1).is_some_and(|t| matches!(t.text, "=" | "."))
        {
            let mut rhs_end = i + 1;
            let mut depth = 0usize;
            while rhs_end < tokens.len().min(i + 14) {
                let t = tokens[rhs_end];
                if depth == 0 && rhs_end > i + 1 {
                    let gap = &text[tokens[rhs_end - 1].end..t.start];
                    if gap.contains('\n') || matches!(t.text, ";" | "}" | "," | ")") {
                        break;
                    }
                }
                match t.text {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth = depth.saturating_sub(1),
                    _ => {}
                }
                rhs_end += 1;
            }
            let rhs = &tokens[i + 1..rhs_end];
            if let Some((msg_type, range)) =
                extract_sent_message_type(rhs, lang, &local_var_types, positions)
            {
                let call_range = positions.range(tokens[i - 1].start, range_end_byte_hint(rhs, tokens[i].end));
                let kind = if tokens[i].text == "?" {
                    SendKind::Ask
                } else {
                    SendKind::Bang
                };
                out.push(SendCall {
                    message_type: msg_type,
                    kind,
                    range,
                    line: call_range.start.line,
                    call_range,
                    enclosing_actor_index: enclosing_actor(tokens[i - 1].start, tokens[i].end),
                    target_ref_hint: tokens[i - 1]
                        .is_ident()
                        .then(|| tokens[i - 1].clean_ident().to_owned()),
                });
            }
        }

        i += 1;
    }
    out
}

fn range_end_byte_hint(rhs: &[Token<'_>], fallback: usize) -> usize {
    if rhs.first().is_some_and(|t| t.text == "new") {
        if let Some(open) = rhs.iter().position(|t| t.text == "(")
            && let Some(close) = matching_delimiter(rhs, open, "(", ")")
        {
            return rhs[close].end;
        }
        return rhs.get(1).map_or(fallback, |t| t.end);
    }
    if rhs.get(1).is_some_and(|t| t.text == "(")
        && let Some(close) = matching_delimiter(rhs, 1, "(", ")")
    {
        return rhs[close].end;
    }
    rhs.first().map_or(fallback, |t| t.end)
}

fn match_typed_var_decl(
    tokens: &[Token<'_>],
    idx: usize,
    lang: SourceLang,
) -> Option<(String, String)> {
    match lang {
        SourceLang::Kotlin | SourceLang::Scala => {
            if tokens[idx].is_ident()
                && matches!(tokens[idx].text, "val" | "var")
                && let Some(name_tok) = tokens.get(idx + 1).filter(|t| t.is_ident())
            {
                if tokens.get(idx + 2).map(|t| t.text) == Some(":")
                    && let Some(ty_tok) = tokens.get(idx + 3).filter(|t| t.is_ident())
                    && is_upper_type_name(ty_tok.clean_ident())
                    && !is_ignored_message_type(ty_tok.clean_ident())
                {
                    return Some((name_tok.clean_ident().to_owned(), ty_tok.clean_ident().to_owned()));
                }
                if tokens.get(idx + 2).map(|t| t.text) == Some("=")
                    && let Some(ty_tok) = tokens.get(idx + 3).filter(|t| t.is_ident())
                    && tokens.get(idx + 4).map(|t| t.text) == Some("(")
                    && is_upper_type_name(ty_tok.clean_ident())
                    && !is_ignored_message_type(ty_tok.clean_ident())
                {
                    return Some((name_tok.clean_ident().to_owned(), ty_tok.clean_ident().to_owned()));
                }
            }
        }
        SourceLang::Java => {
            if tokens[idx].is_ident()
                && is_upper_type_name(tokens[idx].clean_ident())
                && !is_ignored_message_type(tokens[idx].clean_ident())
                && let Some(name_tok) = tokens.get(idx + 1).filter(|t| t.is_ident())
                && tokens.get(idx + 2).map(|t| t.text) == Some("=")
            {
                return Some((name_tok.clean_ident().to_owned(), tokens[idx].clean_ident().to_owned()));
            }
        }
    }
    None
}

fn extract_sent_message_type(
    tokens: &[Token<'_>],
    lang: SourceLang,
    local_var_types: &[(String, String)],
    positions: &mut Positions<'_>,
) -> Option<(String, Range)> {
    if let Some((ty, range)) = extract_constructed_type(tokens, lang, positions) {
        return (!is_ignored_message_type(&ty)).then_some((ty, range));
    }
    // `Outer.Msg.INSTANCE` or `Outer.Msg` or singleton `ChannelKeepAliveTell`
    if tokens.len() == 1 && tokens[0].is_ident() {
        let name = tokens[0].clean_ident();
        if is_upper_type_name(name) && !is_ignored_message_type(name) {
            return Some((name.to_owned(), positions.range(tokens[0].start, tokens[0].end)));
        }
        if let Some((_, ty)) = local_var_types.iter().rev().find(|(v, _)| v == name) {
            return Some((ty.clone(), positions.range(tokens[0].start, tokens[0].end)));
        }
    }
    // `Msg.INSTANCE` / `Msg.getInstance()` / `Outer.Msg`
    if tokens.len() >= 3
        && tokens[0].is_ident()
        && tokens[1].text == "."
        && tokens[2].is_ident()
    {
        if matches!(tokens[2].text, "INSTANCE" | "getInstance")
            && is_upper_type_name(tokens[0].clean_ident())
            && !is_ignored_message_type(tokens[0].clean_ident())
        {
            return Some((
                tokens[0].clean_ident().to_owned(),
                positions.range(tokens[0].start, tokens[0].end),
            ));
        }
        // `Msg.create(...)`
        if tokens[2].text == "create"
            && tokens.get(3).map(|t| t.text) == Some("(")
            && is_upper_type_name(tokens[0].clean_ident())
            && !is_ignored_message_type(tokens[0].clean_ident())
        {
            return Some((
                tokens[0].clean_ident().to_owned(),
                positions.range(tokens[0].start, tokens[0].end),
            ));
        }
    }
    None
}

fn scan_message_handlers(
    tokens: &[Token<'_>],
    lang: SourceLang,
    actors: &[ActorClass],
    state_handlers: &[StateHandlerMethod],
    positions: &mut Positions<'_>,
) -> Vec<MessageHandler> {
    let mut out = Vec::new();

    for (actor_idx, actor) in actors.iter().enumerate() {
        let start_tok = tokens.partition_point(|t| t.start < actor.body_start_byte);
        let end_tok = tokens.partition_point(|t| t.end <= actor.body_end_byte);
        if start_tok >= end_tok {
            continue;
        }
        let body = &tokens[start_tok..end_tok];
        let actor_states: Vec<(usize, usize)> = state_handlers
            .iter()
            .filter(|s| s.actor_index == actor_idx)
            .map(|s| (s.body_start_byte, s.body_end_byte))
            .collect();

        let mut scope_stack: Vec<BraceScope> = Vec::new();
        let mut msg_handler_depth = 0usize;
        let mut pending_brace_scope: Option<BraceScope> = None;

        let mut i = 0usize;
        while i < body.len() {
            let tok = body[i];
            let in_state_handler = actor_states
                .iter()
                .any(|&(s, e)| tok.start >= s && tok.end <= e);

            if tok.text == "{" {
                let kind = pending_brace_scope.take().unwrap_or(BraceScope::Neutral);
                if kind == BraceScope::MessageHandler {
                    msg_handler_depth += 1;
                }
                scope_stack.push(kind);
                i += 1;
                continue;
            }
            if tok.text == "}" {
                if let Some(BraceScope::MessageHandler) = scope_stack.pop() {
                    msg_handler_depth = msg_handler_depth.saturating_sub(1);
                }
                i += 1;
                continue;
            }
            if tok.text == ";" {
                pending_brace_scope = None;
            }
            if tok.is_ident() && MESSAGE_HANDLER_METHODS.contains(&tok.text) && is_method_declaration(body, i, lang) {
                pending_brace_scope = Some(BraceScope::MessageHandler);
            }

            // 1. `receiveBuilder().match(Msg.class, ...)` / `.match(Msg::class.java, ...)` / `.matchEquals(MsgObj, ...)`
            if tok.text == "."
                && let Some(method) = body.get(i + 1).filter(|t| t.is_ident() && matches!(t.text, "match" | "matchEquals"))
                && body.get(i + 2).is_some_and(|t| t.text == "(")
                && let Some(close) = matching_delimiter(body, i + 2, "(", ")")
            {
                let args = split_top_level_args(&body[i + 3..close]);
                if let Some(first_arg) = args.first() {
                    let matched = if method.text == "match" {
                        extract_class_literal(first_arg, positions)
                    } else {
                        extract_singleton_ident(first_arg, positions)
                    };
                    if let (Some(msg_type), Some(type_range)) = matched
                        && !is_ignored_message_type(&msg_type)
                    {
                        push_handler_unique(&mut out, actor_idx, &actor.name, msg_type, type_range);
                    }
                }
            }

            // 2. Java `if (msg instanceof Msg)` inside message/state handler
            if lang == SourceLang::Java
                && (msg_handler_depth > 0 || in_state_handler)
                && tok.is_ident()
                && tok.text == "instanceof"
                && let Some(ty_tok) = body.get(i + 1).filter(|t| t.is_ident())
            {
                let msg_type = ty_tok.clean_ident();
                if is_upper_type_name(msg_type) && !is_ignored_message_type(msg_type) {
                    let type_range = positions.range(ty_tok.start, ty_tok.end);
                    push_handler_unique(&mut out, actor_idx, &actor.name, msg_type.to_owned(), type_range);
                }
            }

            // 3. Kotlin `when (msg) { is Msg -> ... }` inside message/state handler
            if lang == SourceLang::Kotlin
                && (msg_handler_depth > 0 || in_state_handler)
                && tok.is_ident()
                && tok.text == "is"
                && let Some(ty_tok) = body.get(i + 1).filter(|t| t.is_ident())
                && is_upper_type_name(ty_tok.clean_ident())
                && !is_ignored_message_type(ty_tok.clean_ident())
            {
                let type_range = positions.range(ty_tok.start, ty_tok.end);
                push_handler_unique(
                    &mut out,
                    actor_idx,
                    &actor.name,
                    ty_tok.clean_ident().to_owned(),
                    type_range,
                );
            }

            // 4. Scala `case m: Msg =>` / `case Msg(...) =>` / `case Msg =>` inside message/state handler
            if lang == SourceLang::Scala
                && (msg_handler_depth > 0 || in_state_handler)
                && tok.is_ident()
                && tok.text == "case"
                && let Some(arrow_rel) = (i + 1..body.len().min(i + 24)).find(|&k| {
                    body[k].text == "if"
                        || (body[k].text == "=" && body.get(k + 1).is_some_and(|n| n.text == ">"))
                })
            {
                let pat = &body[i + 1..arrow_rel];
                if let Some((msg_type, type_range)) = extract_scala_case_type(pat, positions)
                    && !is_ignored_message_type(&msg_type)
                {
                    push_handler_unique(&mut out, actor_idx, &actor.name, msg_type, type_range);
                }
            }

            i += 1;
        }
    }

    out
}

fn push_handler_unique(
    out: &mut Vec<MessageHandler>,
    actor_index: usize,
    actor_name: &str,
    message_type: String,
    type_range: Range,
) {
    let line = type_range.start.line;
    if !out.iter().any(|h| {
        h.actor_index == actor_index && h.message_type == message_type && h.line == line
    }) {
        out.push(MessageHandler {
            actor_index,
            actor_name: actor_name.to_owned(),
            message_type,
            type_range,
            line,
        });
    }
}

fn extract_singleton_ident(
    tokens: &[Token<'_>],
    positions: &mut Positions<'_>,
) -> (Option<String>, Option<Range>) {
    if tokens.len() == 1 && tokens[0].is_ident() && is_upper_type_name(tokens[0].clean_ident()) {
        return (
            Some(tokens[0].clean_ident().to_owned()),
            Some(positions.range(tokens[0].start, tokens[0].end)),
        );
    }
    if tokens.len() == 3
        && tokens[0].is_ident()
        && tokens[1].text == "."
        && tokens[2].text == "INSTANCE"
        && is_upper_type_name(tokens[0].clean_ident())
    {
        return (
            Some(tokens[0].clean_ident().to_owned()),
            Some(positions.range(tokens[0].start, tokens[0].end)),
        );
    }
    (None, None)
}

fn extract_scala_case_type(
    pat: &[Token<'_>],
    positions: &mut Positions<'_>,
) -> Option<(String, Range)> {
    // `case m: Msg` or `case _: Msg`
    if let Some(colon) = pat.iter().position(|t| t.text == ":")
        && let Some(ty_tok) = pat.get(colon + 1).filter(|t| t.is_ident())
        && is_upper_type_name(ty_tok.clean_ident())
    {
        return Some((
            ty_tok.clean_ident().to_owned(),
            positions.range(ty_tok.start, ty_tok.end),
        ));
    }
    // `case Msg(...)` or `case Msg`
    if let Some(head) = pat.first().filter(|t| t.is_ident())
        && is_upper_type_name(head.clean_ident())
    {
        return Some((
            head.clean_ident().to_owned(),
            positions.range(head.start, head.end),
        ));
    }
    None
}

fn scan_event_bus_ops(
    tokens: &[Token<'_>],
    lang: SourceLang,
    frameworks: &DetectedFrameworks,
    actors: &[ActorClass],
    positions: &mut Positions<'_>,
) -> Vec<EventBusOp> {
    if frameworks.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut local_var_types: Vec<(String, String)> = Vec::new();
    let mut i = 0usize;

    let enclosing_actor = |byte_start: usize, byte_end: usize| -> Option<usize> {
        actors
            .iter()
            .position(|a| byte_start >= a.body_start_byte && byte_end <= a.body_end_byte)
    };

    while i < tokens.len() {
        if let Some((var_name, ty_name)) = match_typed_var_decl(tokens, i, lang) {
            upsert_local_var(&mut local_var_types, var_name, ty_name);
        }

        if tokens[i].text == "."
            && let Some(method_tok) = tokens
                .get(i + 1)
                .filter(|t| t.is_ident() && matches!(t.text, "publish" | "subscribe" | "unsubscribe"))
            && tokens.get(i + 2).is_some_and(|t| t.text == "(")
            && let Some(close) = matching_delimiter(tokens, i + 2, "(", ")")
            && let Some(bus_kind) = detect_event_bus_receiver(tokens, i + 1)
        {
            let args = split_top_level_args(&tokens[i + 3..close]);
            let op_kind = match method_tok.text {
                "publish" => EventOpKind::Publish,
                "subscribe" => EventOpKind::Subscribe,
                _ => EventOpKind::Unsubscribe,
            };

            let extracted = match op_kind {
                EventOpKind::Publish => args
                    .first()
                    .and_then(|a| extract_sent_message_type(a, lang, &local_var_types, positions)),
                EventOpKind::Subscribe | EventOpKind::Unsubscribe => {
                    // `subscribe(subscriber, Event.class)` (2 args) or 1-arg `unsubscribe(subscriber)`
                    let target_arg = args.get(1);
                    target_arg.and_then(|a| {
                        let (cls, rng) = extract_any_class_literal(a, lang, positions);
                        if let (Some(name), Some(range)) = (cls, rng) {
                            (!is_ignored_message_type(&name)).then_some((name, range))
                        } else {
                            extract_sent_message_type(a, lang, &local_var_types, positions)
                        }
                    })
                }
            };

            if let Some((event_type, range)) = extracted {
                let chain_start = find_event_bus_chain_start(tokens, i);
                let call_range = positions.range(tokens[chain_start].start, tokens[close].end);
                out.push(EventBusOp {
                    kind: op_kind,
                    bus_kind,
                    event_type,
                    range,
                    line: call_range.start.line,
                    call_range,
                    enclosing_actor_index: enclosing_actor(tokens[chain_start].start, tokens[close].end),
                });
            }

            i = close + 1;
            continue;
        }

        i += 1;
    }

    out
}

fn detect_event_bus_receiver(tokens: &[Token<'_>], dot_idx: usize) -> Option<&'static str> {
    let recv = prev_receiver_ident(tokens, dot_idx)?;
    let lower = recv.to_ascii_lowercase();
    if lower == "eventstream" || lower == "geteventstream" {
        return Some("eventStream");
    }
    if lower.contains("eventbus") || lower == "bus" {
        return Some("eventBus");
    }
    None
}

fn find_event_bus_chain_start(tokens: &[Token<'_>], dot_idx: usize) -> usize {
    let mut k = dot_idx;
    while k >= 2 {
        if tokens[k - 1].text == "." && tokens[k - 2].is_ident() {
            k -= 2;
        } else if tokens[k - 1].text == "."
            && tokens[k - 2].text == ")"
            && let Some(open) = (0..=k - 2).rev().find(|&p| tokens[p].text == "(")
            && open > 0
            && tokens[open - 1].is_ident()
        {
            k = open - 1;
        } else {
            break;
        }
    }
    k
}

fn scan_routers(
    text: &str,
    tokens: &[Token<'_>],
    lang: SourceLang,
    frameworks: &DetectedFrameworks,
    props_factories: &[PropsFactoryDecl],
    string_constants: &[StringConstant],
    positions: &mut Positions<'_>,
) -> Vec<RouterDecl> {
    if frameworks.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        // 1. `actorOf(FromConfig.../RoundRobinPool..., "routerName")`
        if tokens[i].is_ident()
            && tokens[i].text == "actorOf"
            && tokens.get(i + 1).map(|t| t.text) == Some("(")
            && let Some(close) = matching_delimiter(tokens, i + 1, "(", ")")
        {
            let args = split_top_level_args(&tokens[i + 2..close]);
            if let Some(arg0) = args.first()
                && let Some((kind_name, routee_actor, _)) =
                    extract_router_from_expr(arg0, lang, props_factories, positions)
            {
                let name_arg = find_named_or_positional_arg(&args, "name", 1)
                    .and_then(|a| extract_string_or_const(a, text, string_constants));
                let span_start = find_receiver_chain_start(tokens, i);
                let range = positions.range(tokens[span_start].start, tokens[close].end);
                out.push(RouterDecl {
                    kind_name,
                    routee_actor,
                    actor_name_arg: name_arg,
                    line: range.start.line,
                    range,
                });
                i = close + 1;
                continue;
            }
        }

        // 2. Standalone `FromConfig.getInstance().props(...)` / `new RoundRobinPool(...)` / `RoundRobinPool(...)`
        if tokens[i].is_ident()
            && is_router_type_name(tokens[i].clean_ident())
            && !tokens.get(i.wrapping_sub(1)).is_some_and(|p| p.text == ".")
        {
            let slice_end = (i + 32).min(tokens.len());
            if let Some((kind_name, routee_actor, consumed_end)) =
                extract_router_from_expr(&tokens[i..slice_end], lang, props_factories, positions)
            {
                let range = positions.range(tokens[i].start, tokens[i + consumed_end - 1].end);
                out.push(RouterDecl {
                    kind_name,
                    routee_actor,
                    actor_name_arg: None,
                    line: range.start.line,
                    range,
                });
                i += consumed_end;
                continue;
            }
        }

        i += 1;
    }
    out
}

fn is_router_type_name(name: &str) -> bool {
    matches!(
        name,
        "FromConfig"
            | "RoundRobinPool"
            | "RandomPool"
            | "SmallestMailboxPool"
            | "BalancingPool"
            | "BroadcastPool"
            | "ScatterGatherFirstCompletedPool"
            | "TailChoppingPool"
            | "ConsistentHashingPool"
            | "RoundRobinGroup"
            | "RandomGroup"
            | "BroadcastGroup"
            | "ScatterGatherFirstCompletedGroup"
            | "TailChoppingGroup"
            | "ConsistentHashingGroup"
    )
}

fn extract_router_from_expr(
    expr: &[Token<'_>],
    lang: SourceLang,
    props_factories: &[PropsFactoryDecl],
    positions: &mut Positions<'_>,
) -> Option<(String, Option<String>, usize)> {
    for (idx, tok) in expr.iter().enumerate() {
        if !tok.is_ident() || !is_router_type_name(tok.clean_ident()) {
            continue;
        }
        let kind_name = tok.clean_ident().to_owned();
        let mut cur = idx + 1;

        if kind_name == "FromConfig" {
            // `FromConfig.getInstance()` or `FromConfig`
            if expr.get(cur).map(|t| t.text) == Some(".")
                && expr.get(cur + 1).is_some_and(|t| t.is_ident() && t.text == "getInstance")
                && expr.get(cur + 2).map(|t| t.text) == Some("(")
                && let Some(c) = matching_delimiter(expr, cur + 2, "(", ")")
            {
                cur = c + 1;
            }
        } else if expr.get(cur).map(|t| t.text) == Some("(")
            && let Some(c) = matching_delimiter(expr, cur, "(", ")")
        {
            cur = c + 1;
        } else {
            continue;
        }

        let mut routee_actor = None;
        if expr.get(cur).map(|t| t.text) == Some(".")
            && expr.get(cur + 1).is_some_and(|t| t.is_ident() && t.text == "props")
            && expr.get(cur + 2).map(|t| t.text) == Some("(")
            && let Some(c) = matching_delimiter(expr, cur + 2, "(", ")")
        {
            let inner = &expr[cur + 3..c];
            let (actor, _, _, _) = resolve_props_expr_tokens(inner, lang, props_factories, &[], positions);
            routee_actor = actor;
            cur = c + 1;
        } else if kind_name == "FromConfig" {
            // Require `.props(...)` after `FromConfig` to avoid matching `import ...FromConfig`.
            continue;
        }

        return Some((kind_name, routee_actor, cur));
    }
    None
}

fn is_ignored_message_type(name: &str) -> bool {
    matches!(
        name,
        "Props"
            | "Future"
            | "ActorRef"
            | "PoisonPill"
            | "Kill"
            | "Identify"
            | "ReceiveTimeout"
            | "Terminated"
            | "Status"
            | "String"
            | "Integer"
            | "Int"
            | "Long"
            | "Double"
            | "Float"
            | "Boolean"
            | "Object"
            | "Any"
            | "Unit"
            | "Throwable"
            | "Exception"
    )
}

fn extract_constructed_type(
    tokens: &[Token<'_>],
    lang: SourceLang,
    positions: &mut Positions<'_>,
) -> Option<(String, Range)> {
    if tokens.is_empty() {
        return None;
    }
    // `new Msg(...)`
    if tokens[0].is_ident()
        && tokens[0].text == "new"
        && let Some(ty) = tokens.get(1).filter(|t| t.is_ident())
    {
        let name = ty.clean_ident();
        if is_upper_type_name(name) {
            return Some((name.to_owned(), positions.range(ty.start, ty.end)));
        }
    }
    // Kotlin / Scala constructor or case class apply `Msg(...)`
    if matches!(lang, SourceLang::Kotlin | SourceLang::Scala)
        && tokens[0].is_ident()
        && tokens.get(1).is_some_and(|t| t.text == "(")
    {
        let name = tokens[0].clean_ident();
        if is_upper_type_name(name) && !matches!(name, "Props" | "Future") {
            return Some((name.to_owned(), positions.range(tokens[0].start, tokens[0].end)));
        }
    }
    None
}

fn is_upper_type_name(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_uppercase())
}

fn scan_actor_ref_decls(
    text: &str,
    tokens: &[Token<'_>],
    lang: SourceLang,
    frameworks: &DetectedFrameworks,
    positions: &mut Positions<'_>,
) -> Vec<ActorRefDecl> {
    if frameworks.is_empty() || !(text.contains("ActorRef") || text.contains("ActorSelection")) {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut type_stack: Vec<TypeScope> = Vec::new();
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut pending_scope: Option<(usize, String, bool)> = None;
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        match tok.text {
            "(" => {
                paren_depth += 1;
                i += 1;
                continue;
            }
            ")" => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            "{" => {
                brace_depth += 1;
                if let Some((open_idx, scope_name, is_obj)) = pending_scope.as_ref()
                    && *open_idx == i
                {
                    type_stack.push(TypeScope {
                        name: scope_name.clone(),
                        is_object: *is_obj,
                        brace_depth,
                    });
                    pending_scope = None;
                }
                i += 1;
                continue;
            }
            "}" => {
                brace_depth = brace_depth.saturating_sub(1);
                while type_stack.last().is_some_and(|s| s.brace_depth > brace_depth) {
                    type_stack.pop();
                }
                i += 1;
                continue;
            }
            _ => {}
        }

        // Track entering class/object/interface/trait bodies at paren_depth == 0.
        if paren_depth == 0
            && tok.is_ident()
            && matches!(tok.text, "class" | "object" | "interface" | "trait")
            && !tokens.get(i.wrapping_sub(1)).is_some_and(|p| matches!(p.text, "." | ":"))
        {
            let is_companion = lang == SourceLang::Kotlin
                && tok.text == "object"
                && tokens.get(i.wrapping_sub(1)).is_some_and(|p| p.is_ident() && p.text == "companion");
            let scope_name = if is_companion {
                type_stack.last().map(|s| s.name.clone()).unwrap_or_default()
            } else if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident()) {
                name_tok.clean_ident().to_owned()
            } else {
                String::new()
            };
            if !scope_name.is_empty() {
                let mut scan = if is_companion { i + 1 } else { i + 2 };
                let mut p_bal = 0usize;
                while scan < tokens.len() {
                    let t = tokens[scan];
                    if p_bal == 0
                        && t.text == "<"
                        && let Some(end) = matching_angle_bounded(tokens, scan, 128)
                    {
                        scan = end + 1;
                        continue;
                    }
                    match t.text {
                        "(" | "[" => p_bal += 1,
                        ")" | "]" => p_bal = p_bal.saturating_sub(1),
                        "{" if p_bal == 0 => {
                            pending_scope = Some((scan, scope_name, tok.text == "object"));
                            break;
                        }
                        ";" | "}" if p_bal == 0 => break,
                        _ => {}
                    }
                    scan += 1;
                }
            }
            i += 1;
            continue;
        }

        // Only match direct class/object/trait body declarations (not inside methods, lambdas, or params).
        if paren_depth == 0
            && let Some(owner) = type_stack.last()
            && owner.brace_depth == brace_depth
        {
            match lang {
                SourceLang::Kotlin | SourceLang::Scala => {
                    if tok.is_ident()
                        && matches!(tok.text, "val" | "var")
                        && let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident())
                        && tokens.get(i + 2).map(|t| t.text) == Some(":")
                    {
                        let mut cur = i + 3;
                        while cur + 1 < tokens.len()
                            && tokens[cur].is_ident()
                            && tokens[cur + 1].text == "."
                        {
                            cur += 2;
                        }
                        if let Some(ty_tok) = tokens.get(cur).filter(|t| t.is_ident())
                            && matches!(ty_tok.clean_ident(), "ActorRef" | "ActorSelection")
                        {
                            let mut after_ty = cur + 1;
                            if lang == SourceLang::Kotlin
                                && tokens.get(after_ty).map(|t| t.text) == Some("?")
                            {
                                after_ty += 1;
                            }
                            let same_line_bad = tokens.get(after_ty).is_some_and(|nt| {
                                !text[tokens[after_ty - 1].end..nt.start].contains('\n')
                                    && matches!(nt.text, "<" | ">" | "[" | "]" | "(" | "->" | "," | ".")
                            });
                            if !same_line_bad {
                                let name_range = positions.range(name_tok.start, name_tok.end);
                                let line = name_range.start.line;
                                out.push(ActorRefDecl {
                                    owner_name: owner.name.clone(),
                                    name: name_tok.clean_ident().to_owned(),
                                    name_range,
                                    line,
                                });
                                i = after_ty;
                                continue;
                            }
                        }
                    }
                }
                SourceLang::Java => {
                    if tok.is_ident()
                        && matches!(tok.clean_ident(), "ActorRef" | "ActorSelection")
                        && !tokens
                            .get(i.wrapping_sub(1))
                            .is_some_and(|p| matches!(p.text, "<" | "," | "new" | "return" | "(" | ":"))
                        && let Some(name_tok) = tokens.get(i + 1).filter(|t| t.is_ident())
                        && tokens
                            .get(i + 2)
                            .is_some_and(|t| matches!(t.text, "=" | ";"))
                    {
                        let name_range = positions.range(name_tok.start, name_tok.end);
                        let line = name_range.start.line;
                        out.push(ActorRefDecl {
                            owner_name: owner.name.clone(),
                            name: name_tok.clean_ident().to_owned(),
                            name_range,
                            line,
                        });
                        i += 2;
                        continue;
                    }
                }
            }
        }

        i += 1;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_java_classic_actor_and_sender_capture() {
        let src = r#"
package com.example;
import akka.actor.AbstractActor;
import akka.actor.ActorRef;
import java.util.concurrent.CompletableFuture;

public class OrderActor extends AbstractActor {
    @Override
    public Receive createReceive() {
        return receiveBuilder()
            .match(String.class, msg -> {
                CompletableFuture.supplyAsync(() -> msg)
                    .thenAccept(res -> getSender().tell(res, getSelf()));
            })
            .build();
    }
}
"#;
        let parsed = parse_source(src, SourceLang::Java);
        assert_eq!(parsed.actors.len(), 1);
        assert_eq!(parsed.actors[0].name, "OrderActor");
        assert_eq!(parsed.actors[0].fqn, "com.example.OrderActor");
        assert_eq!(parsed.actors[0].framework, ActorFramework::Akka);
        assert_eq!(parsed.actors[0].kind, ActorKind::ClassicActor);
        assert_eq!(parsed.sender_captures.len(), 1);
        assert_eq!(parsed.sender_captures[0].call_text, "getSender()");
    }

    #[test]
    fn parses_kotlin_pekko_actor_and_inner_class_props() {
        let src = r#"
package com.example
import org.apache.pekko.actor.AbstractActor
import org.apache.pekko.actor.Props

class Outer {
    inner class ChildActor : AbstractActor() {
        override fun createReceive(): Receive = receiveBuilder()
            .match(String::class.java) { _ ->
                Thread.sleep(50)
            }
            .build()
    }

    fun spawn() {
        Props.create(ChildActor::class.java)
    }
}
"#;
        let parsed = parse_source(src, SourceLang::Kotlin);
        assert_eq!(parsed.actors.len(), 1);
        assert!(parsed.actors[0].is_inner_non_static);
        assert_eq!(parsed.actors[0].framework, ActorFramework::Pekko);
        assert_eq!(parsed.blocking_calls.len(), 1);
        assert_eq!(parsed.blocking_calls[0].api_name, "Thread.sleep");
        assert_eq!(parsed.props_calls.len(), 1);
        assert_eq!(parsed.props_calls[0].actor_class_name.as_deref(), Some("ChildActor"));
    }

    #[test]
    fn parses_scala_tapio_persistent_actor_and_grouped_imports() {
        let src = r#"
package com.example
import io.github.espen7.tapio.actor.{ActorLogging, Props}
import io.github.espen7.tapio.persistence.PersistentActor
import scala.concurrent.Future

class LedgerActor extends PersistentActor with ActorLogging {
  override def receiveCommand: Receive = {
    case cmd: String =>
      Future {
        sender() ! cmd
      }
      log.error(new RuntimeException("boom"), "failed {} at {}", cmd)
  }
}
"#;
        let parsed = parse_source(src, SourceLang::Scala);
        assert_eq!(parsed.actors.len(), 1);
        assert_eq!(parsed.actors[0].framework, ActorFramework::Tapio);
        assert_eq!(parsed.actors[0].kind, ActorKind::PersistentActor);
        assert_eq!(parsed.sender_captures.len(), 1);
        assert_eq!(parsed.log_calls.len(), 1);
        let mismatch = parsed.log_calls[0].placeholder_mismatch.as_ref().unwrap();
        assert_eq!((mismatch.expected, mismatch.actual), (2, 1));
    }

    #[test]
    fn kotlin_bodyless_object_before_actor_places_marker_on_actor_class() {
        let src = r#"package com.acme

import org.apache.pekko.actor.AbstractActorWithTimers

/** Marker object without body */
object ChannelKeepAliveTell

/**
 * Actor docs
 */
class ChannelActor(
    val id: String,
) : AbstractActorWithTimers() {
    companion object {
        const val KEY = "k"
    }

    override fun createReceive(): Receive = receiveBuilder().build()
}
"#;
        let parsed = parse_source(src, SourceLang::Kotlin);
        assert_eq!(parsed.actors.len(), 1);
        assert_eq!(parsed.actors[0].name, "ChannelActor");
        assert_eq!(parsed.actors[0].header_line, 10);
        assert_eq!(parsed.all_types.len(), 2);
        assert_eq!(parsed.all_types[0].name, "ChannelKeepAliveTell");
        assert_eq!(parsed.all_types[1].name, "ChannelActor");
    }

    #[test]
    fn kotlin_custom_base_actor_and_companion_props_detected_cleanly() {
        let src = r#"package top.sololab.fc.home.actor.player

import org.apache.pekko.actor.ActorRef
import org.apache.pekko.actor.Props

class PlayerActor : ShardManagedActor() {
    companion object {
        fun props(): Props {
            return Props.create(PlayerActor::class.java) {
                PlayerActor()
            }.withDispatcher(PLAYER_ACTOR_DISPATCHER)
        }
    }

    override fun createReceive(): Receive {
        return state
    }
}
"#;
        let parsed = parse_source(src, SourceLang::Kotlin);
        assert_eq!(parsed.actors.len(), 1);
        assert_eq!(parsed.actors[0].name, "PlayerActor");
        assert_eq!(parsed.actors[0].framework, ActorFramework::Pekko);
        assert_eq!(parsed.actors[0].header_line, 5);
        assert_eq!(parsed.props_calls.len(), 1);
        assert_eq!(parsed.props_calls[0].actor_class_name.as_deref(), Some("PlayerActor"));
        assert_eq!(parsed.props_calls[0].enclosing_actor_index, None);
        assert_eq!(parsed.hocon_refs.len(), 1);
        assert_eq!(
            parsed.hocon_refs[0].const_name.as_deref(),
            Some("PLAYER_ACTOR_DISPATCHER")
        );
        assert_eq!(parsed.props_factories.len(), 1);
        assert_eq!(parsed.props_factories[0].owner_name, "PlayerActor");
        assert_eq!(parsed.props_factories[0].method_name, "props");
        assert_eq!(
            parsed.props_factories[0].target_actor_name.as_deref(),
            Some("PlayerActor")
        );
    }

    #[test]
    fn parses_factory_spawns_actor_of_and_cluster_sharding() {
        let src = r#"package com.acme

import org.apache.pekko.actor.{AbstractActor, ActorRef, ActorSystem, Props}
import org.apache.pekko.cluster.sharding.ClusterSharding

class SupervisorActor : AbstractActor() {
    override fun createReceive(): Receive {
        context.actorOf(WorkerActor.props("w1"), "worker-1")
        val p = AuditActor.props()
        context.actorOf(p, "audit")
        return receiveBuilder().build()
    }
}

fun boot(system: ActorSystem) {
    ClusterSharding.get(system).start("Player", PlayerActor.props(), settings, extractor)
    val region = ClusterSharding.get(system).shardRegion("Player")
}
"#;
        let parsed = parse_source(src, SourceLang::Kotlin);
        assert_eq!(parsed.spawn_calls.len(), 4);
        assert_eq!(parsed.spawn_calls[0].kind, SpawnKind::ContextChild);
        assert_eq!(parsed.spawn_calls[0].actor_class_name.as_deref(), Some("WorkerActor"));
        assert_eq!(parsed.spawn_calls[0].actor_name_arg.as_deref(), Some("worker-1"));
        assert_eq!(parsed.spawn_calls[1].kind, SpawnKind::FactoryCall);
        assert_eq!(parsed.spawn_calls[1].actor_class_name.as_deref(), Some("AuditActor"));
        assert_eq!(parsed.spawn_calls[2].kind, SpawnKind::ContextChild);
        assert_eq!(parsed.spawn_calls[2].actor_class_name.as_deref(), Some("AuditActor"));
        assert_eq!(parsed.spawn_calls[2].actor_name_arg.as_deref(), Some("audit"));
        assert_eq!(parsed.spawn_calls[3].kind, SpawnKind::ClusterSharding);
        assert_eq!(parsed.spawn_calls[3].actor_class_name.as_deref(), Some("PlayerActor"));
        assert_eq!(parsed.spawn_calls[3].shard_type_name.as_deref(), Some("Player"));
        assert_eq!(parsed.shard_regions.len(), 1);
        assert_eq!(parsed.shard_regions[0].type_name, "Player");
        assert_eq!(parsed.shard_regions[0].var_name.as_deref(), Some("region"));
    }

    #[test]
    fn parses_custom_props_helper_mailbox_and_become_state_handlers() {
        let src = r#"package com.acme

import org.apache.pekko.actor.{AbstractActor, Props}

class SessionActor : AbstractActor() {
    companion object {
        const val WORKER_DISP = "worker-disp"
        const val WORKER_MB = "worker-mb"

        fun props(name: String, disp: String, mb: String): Props {
            return Props.create(SessionActor::class.java)
                .withDispatcher(disp)
                .withMailbox(mb)
        }
    }

    override fun createReceive(): Receive = idle

    private val idle: Receive = receiveBuilder()
        .match(String::class.java) { _ ->
            context.become(authenticated())
        }
        .build()

    private fun authenticated(): Receive {
        Thread.sleep(10)
        return receiveBuilder()
            .match(Integer::class.java) { _ -> context.unbecome() }
            .build()
    }
}
"#;
        let parsed = parse_source(src, SourceLang::Kotlin);
        assert_eq!(parsed.props_factories.len(), 1);
        assert_eq!(
            parsed.props_factories[0].param_roles,
            vec![
                (1, "disp".to_owned(), HoconRefKind::Dispatcher),
                (2, "mb".to_owned(), HoconRefKind::Mailbox),
            ]
        );
        assert_eq!(parsed.state_handlers.len(), 2);
        assert_eq!(parsed.state_handlers[0].name, "idle");
        assert_eq!(parsed.state_handlers[1].name, "authenticated");
        assert_eq!(parsed.behavior_transitions.len(), 2);
        assert_eq!(
            parsed.behavior_transitions[0].target_state_name.as_deref(),
            Some("authenticated")
        );
        assert!(!parsed.behavior_transitions[0].is_unbecome);
        assert!(parsed.behavior_transitions[1].is_unbecome);
        // Blocking call inside `authenticated()` state handler is detected!
        assert_eq!(parsed.blocking_calls.len(), 1);
        assert_eq!(parsed.blocking_calls[0].api_name, "Thread.sleep");
    }

    #[test]
    fn parses_message_sends_and_handlers_across_languages() {
        let kt_src = r#"package com.acme
import org.apache.pekko.actor.{AbstractActor, ActorRef}
import org.apache.pekko.pattern.Patterns

object KeepAlive
data class PlaceOrder(val id: String)

class OrderActor(val audit: ActorRef) : AbstractActor() {
    override fun createReceive(): Receive = receiveBuilder()
        .match(PlaceOrder::class.java) { cmd ->
            val evt = OrderPlaced(cmd.id)
            audit.tellNoSender(evt)
            Patterns.ask(audit, KeepAlive, 1000)
        }
        .matchEquals(KeepAlive) { }
        .build()
}
"#;
        let kt = parse_source(kt_src, SourceLang::Kotlin);
        assert_eq!(kt.message_handlers.len(), 2);
        assert_eq!(kt.message_handlers[0].message_type, "PlaceOrder");
        assert_eq!(kt.message_handlers[1].message_type, "KeepAlive");
        assert_eq!(kt.send_calls.len(), 2);
        assert_eq!(kt.send_calls[0].message_type, "OrderPlaced");
        assert_eq!(kt.send_calls[0].kind, SendKind::TellNoSender);
        assert_eq!(kt.send_calls[1].message_type, "KeepAlive");
        assert_eq!(kt.send_calls[1].kind, SendKind::Ask);

        let scala_src = r#"package com.acme
import akka.actor.{Actor, ActorRef}

case class Ping(n: Int)
case object Pong

class PingActor(peer: ActorRef) extends Actor {
  override def receive: Receive = {
    case p: Ping => peer ! Pong
    case Pong => peer ? Ping(1)
  }
}
"#;
        let sc = parse_source(scala_src, SourceLang::Scala);
        assert_eq!(sc.message_handlers.len(), 2);
        assert_eq!(sc.message_handlers[0].message_type, "Ping");
        assert_eq!(sc.message_handlers[1].message_type, "Pong");
        assert_eq!(sc.send_calls.len(), 2);
        assert_eq!(sc.send_calls[0].message_type, "Pong");
        assert_eq!(sc.send_calls[0].kind, SendKind::Bang);
        assert_eq!(sc.send_calls[1].message_type, "Ping");
        assert_eq!(sc.send_calls[1].kind, SendKind::Ask);
    }

    #[test]
    fn parses_cluster_singleton_manager_and_proxy() {
        let src = r#"package com.acme
import org.apache.pekko.actor.{AbstractActor, ActorSystem, PoisonPill, Props}
import org.apache.pekko.cluster.singleton.{ClusterSingletonManager, ClusterSingletonProxy}

class GlobalSeqActor : AbstractActor() {
    companion object {
        fun props(): Props = Props.create(GlobalSeqActor::class.java)
    }
    override fun createReceive(): Receive = receiveBuilder().build()
}

fun bootSingleton(system: ActorSystem) {
    system.actorOf(
        ClusterSingletonManager.props(
            GlobalSeqActor.props(),
            PoisonPill.getInstance(),
            settings
        ),
        "globalSeq"
    )
    system.actorOf(
        ClusterSingletonProxy.props("/user/globalSeq", proxySettings),
        "globalSeqProxy"
    )
}
"#;
        let parsed = parse_source(src, SourceLang::Kotlin);
        assert_eq!(parsed.spawn_calls.len(), 2);
        assert_eq!(parsed.spawn_calls[0].kind, SpawnKind::ClusterSingleton);
        assert_eq!(
            parsed.spawn_calls[0].actor_class_name.as_deref(),
            Some("GlobalSeqActor")
        );
        assert_eq!(parsed.spawn_calls[0].actor_name_arg.as_deref(), Some("globalSeq"));
        assert_eq!(parsed.spawn_calls[1].kind, SpawnKind::ClusterSingletonProxy);
        assert_eq!(
            parsed.spawn_calls[1].singleton_path.as_deref(),
            Some("/user/globalSeq")
        );
        assert_eq!(
            parsed.spawn_calls[1].actor_name_arg.as_deref(),
            Some("globalSeqProxy")
        );
    }

    #[test]
    fn parses_event_stream_and_event_bus_publish_subscribe() {
        let src = r#"package com.acme
import org.apache.pekko.actor.AbstractActor

class AuditActor : AbstractActor() {
    override fun preStart() {
        context.system.eventStream.subscribe(self, OrderCreated::class.java)
    }

    override fun createReceive(): Receive = receiveBuilder()
        .match(OrderCreated::class.java) { _ ->
            eventBus.publish(AuditLogged("ok"))
        }
        .build()
}
"#;
        let parsed = parse_source(src, SourceLang::Kotlin);
        assert_eq!(parsed.event_bus_ops.len(), 2);
        assert_eq!(parsed.event_bus_ops[0].kind, EventOpKind::Subscribe);
        assert_eq!(parsed.event_bus_ops[0].bus_kind, "eventStream");
        assert_eq!(parsed.event_bus_ops[0].event_type, "OrderCreated");
        assert_eq!(parsed.event_bus_ops[1].kind, EventOpKind::Publish);
        assert_eq!(parsed.event_bus_ops[1].bus_kind, "eventBus");
        assert_eq!(parsed.event_bus_ops[1].event_type, "AuditLogged");
    }

    #[test]
    fn parses_routers_from_config_and_pools() {
        let src = r#"package com.acme
import org.apache.pekko.actor.{AbstractActor, ActorSystem, Props}
import org.apache.pekko.routing.{FromConfig, RoundRobinPool}

class WorkerActor : AbstractActor() {
    companion object { fun props(): Props = Props.create(WorkerActor::class.java) }
    override fun createReceive(): Receive = receiveBuilder().build()
}

fun boot(system: ActorSystem) {
    system.actorOf(FromConfig.getInstance().props(WorkerActor.props()), "cfgRouter")
    system.actorOf(RoundRobinPool(4).props(WorkerActor.props()), "poolRouter")
}
"#;
        let parsed = parse_source(src, SourceLang::Kotlin);
        assert_eq!(parsed.routers.len(), 2);
        assert_eq!(parsed.routers[0].kind_name, "FromConfig");
        assert_eq!(parsed.routers[0].actor_name_arg.as_deref(), Some("cfgRouter"));
        assert_eq!(parsed.routers[0].routee_actor.as_deref(), Some("WorkerActor"));
        assert_eq!(parsed.routers[1].kind_name, "RoundRobinPool");
        assert_eq!(parsed.routers[1].actor_name_arg.as_deref(), Some("poolRouter"));
        assert_eq!(parsed.routers[1].routee_actor.as_deref(), Some("WorkerActor"));
    }
}
