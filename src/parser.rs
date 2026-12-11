//! Fast, comment- and string-aware lexical & structural scanner for Java, Kotlin, and Scala
//! Classic Actor source files.

use crate::framework::{
    ActorFramework, ActorKind, DetectedFrameworks, MESSAGE_HANDLER_METHODS, detect_frameworks,
};
use openidea_plugin::{Position, Range};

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

/// Incremental UTF-16 position mapper matching OpenIDEA's 0-based UTF-16 coordinates.
pub struct Positions<'a> {
    text: &'a str,
    at: usize,
    pos: Position,
}

impl<'a> Positions<'a> {
    pub fn new(text: &'a str) -> Self {
        Self { text, at: 0, pos: Position::new(0, 0) }
    }

    pub fn of(&mut self, byte_offset: usize) -> Position {
        let target = byte_offset.min(self.text.len());
        if target >= self.at {
            for c in self.text[self.at..target].chars() {
                if c == '\n' {
                    self.pos = Position::new(self.pos.line + 1, 0);
                } else {
                    self.pos.character += c.len_utf16() as u32;
                }
            }
        } else {
            let back = &self.text[target..self.at];
            let newlines = back.matches('\n').count() as u32;
            if newlines == 0 {
                let delta: u32 = back.chars().map(|c| c.len_utf16() as u32).sum();
                self.pos.character = self.pos.character.saturating_sub(delta);
            } else {
                let line_start = self.text[..target].rfind('\n').map_or(0, |i| i + 1);
                let col: u32 = self.text[line_start..target].chars().map(|c| c.len_utf16() as u32).sum();
                self.pos = Position::new(self.pos.line.saturating_sub(newlines), col);
            }
        }
        self.at = target;
        self.pos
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
    ConfigPath,
}

/// Code string or constant identifier referencing a HOCON dispatcher or config key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoconCodeRef {
    pub kind: HoconRefKind,
    pub key: String,
    pub const_name: Option<String>,
    pub range: Range,
}

/// Message send (`tell`, `!`, `ask`) with a statically recognizable message class name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendCall {
    pub message_type: String,
    pub range: Range,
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
    pub log_calls: Vec<LogCall>,
    pub hocon_refs: Vec<HoconCodeRef>,
    pub send_calls: Vec<SendCall>,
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
    let string_constants = scan_string_constants(text, &tokens, lang, &mut positions);
    let (sender_captures, blocking_calls) =
        scan_actor_bodies(text, &tokens, lang, &actors, has_scala_future, &mut positions);
    let props_calls = scan_props_calls(&tokens, lang, &frameworks, &actors, &static_spans, &mut positions);
    let log_calls = if has_logging_adapter {
        scan_log_calls(text, &tokens, &mut positions)
    } else {
        Vec::new()
    };
    let hocon_refs = scan_hocon_refs(text, &tokens, &frameworks, &string_constants, &mut positions);
    let send_calls = scan_send_calls(&tokens, lang, &frameworks, &mut positions);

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
        log_calls,
        hocon_refs,
        send_calls,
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

fn matching_delimiter(tokens: &[Token<'_>], open_idx: usize, open: &str, close: &str) -> Option<usize> {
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

        // Track Kotlin `companion object { ... }` and Java `static ... { ... }` scopes for Props safety.
        if lang == SourceLang::Kotlin
            && tok.is_ident()
            && tok.text == "companion"
            && tokens.get(i + 1).is_some_and(|t| t.is_ident() && t.text == "object")
            && let Some(open_idx) = (i + 2..tokens.len()).find(|&k| tokens[k].text == "{")
            && let Some(close_idx) = matching_delimiter(tokens, open_idx, "{", "}")
        {
            static_spans.push((tokens[open_idx].start, tokens[close_idx].end));
        }
        if lang == SourceLang::Java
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
            && let Some(end) = matching_delimiter(tokens, scan, "<", ">")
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

        let mut scope_stack: Vec<BraceScope> = Vec::new();
        let mut msg_handler_depth = 0usize;
        let mut async_depth = 0usize;
        // Pending scope to attach to the next `{` (method body or async lambda).
        let mut pending_brace_scope: Option<BraceScope> = None;
        // Track paren-wrapped async calls like `.thenAccept(x -> { ... })` or `.thenAccept(x -> getSender().tell(...))`.
        let mut async_paren_stack: Vec<usize> = Vec::new();
        let mut paren_depth = 0usize;

        let mut i = 0usize;
        while i < body.len() {
            let tok = body[i];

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
                    pending_brace_scope = Some(BraceScope::AsyncCallback);
                } else if body.get(i + 1).map(|t| t.text) == Some("(") {
                    // Check if a custom executor (2+ args to supplyAsync/runAsync) is supplied.
                    let custom_executor = matches!(tok.text, "supplyAsync" | "runAsync")
                        && count_call_args(body, i + 1) >= 2;
                    if !custom_executor {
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
                pending_brace_scope = Some(BraceScope::AsyncCallback);
            }

            // Check `sender()` / `getSender()` / Kotlin `sender` inside async callbacks.
            if async_depth > 0
                && let Some((end_idx, call_text)) = match_sender_call(body, i, lang)
            {
                let call_start = body[i].start;
                let call_end = body[end_idx].end;
                let (stmt_offset, indent) = find_async_statement_start(text, body, i);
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

            // Check blocking calls inside message handlers or non-custom-executor async callbacks.
            if (msg_handler_depth > 0 || async_depth > 0)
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

fn match_sender_call<'a>(body: &'a [Token<'a>], idx: usize, lang: SourceLang) -> Option<(usize, &'static str)> {
    let tok = body[idx];
    if !tok.is_ident() {
        return None;
    }

    // Reject method/property declarations or `.sender` on unrelated objects.
    if idx > 0 && body[idx - 1].text == "." {
        let ok_recv = idx >= 2
            && matches!(body[idx - 2].text, "this" | "context" | "getContext")
            || (idx >= 4
                && body[idx - 2].text == ")"
                && body[idx - 3].text == "("
                && matches!(body[idx - 4].text, "context" | "getContext"));
        if !ok_recv {
            return None;
        }
    }
    if idx > 0 && matches!(body[idx - 1].text, "val" | "var" | "def" | "fun") {
        return None;
    }

    match tok.text {
        "getSender" => {
            if body.get(idx + 1).map(|t| t.text) == Some("(")
                && body.get(idx + 2).map(|t| t.text) == Some(")")
            {
                Some((idx + 2, "getSender()"))
            } else {
                None
            }
        }
        "sender" => {
            if body.get(idx + 1).map(|t| t.text) == Some("(")
                && body.get(idx + 2).map(|t| t.text) == Some(")")
            {
                Some((idx + 2, "sender()"))
            } else if lang == SourceLang::Kotlin
                && !matches!(body.get(idx + 1).map(|t| t.text), Some("(") | Some("=") | Some(":"))
            {
                Some((idx, "sender"))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn find_async_statement_start(text: &str, body: &[Token<'_>], from_idx: usize) -> (usize, String) {
    // Walk backward out of the current `{...}` / `(...)` async chain until we hit the statement start.
    let mut brace_bal = 0isize;
    let mut paren_bal = 0isize;
    let mut k = from_idx;
    let mut stmt_start_tok = 0usize;

    while k > 0 {
        k -= 1;
        let t = body[k].text;
        match t {
            "}" => brace_bal += 1,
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
            _ => {}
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
    tokens: &[Token<'_>],
    lang: SourceLang,
    frameworks: &DetectedFrameworks,
    positions: &mut Positions<'_>,
) -> Vec<SendCall> {
    if frameworks.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        // `.tell(new Msg(...), ...)` or `.tell(Msg(...), ...)`
        if tokens[i].text == "."
            && tokens.get(i + 1).is_some_and(|t| t.is_ident() && t.text == "tell")
            && tokens.get(i + 2).is_some_and(|t| t.text == "(")
            && let Some(close) = matching_delimiter(tokens, i + 2, "(", ")")
        {
            let args = split_top_level_args(&tokens[i + 3..close]);
            if let Some(first_arg) = args.first()
                && let Some((msg_type, range)) = extract_constructed_type(first_arg, lang, positions)
            {
                out.push(SendCall { message_type: msg_type, range });
            }
            i = close + 1;
            continue;
        }

        // `Patterns.ask(ref, new Msg(...), ...)` or `ask(ref, Msg(...), ...)`
        if tokens[i].is_ident()
            && tokens[i].text == "ask"
            && tokens.get(i + 1).is_some_and(|t| t.text == "(")
            && let Some(close) = matching_delimiter(tokens, i + 1, "(", ")")
        {
            let args = split_top_level_args(&tokens[i + 2..close]);
            if let Some(msg_arg) = args.get(1)
                && let Some((msg_type, range)) = extract_constructed_type(msg_arg, lang, positions)
            {
                out.push(SendCall { message_type: msg_type, range });
            }
            i = close + 1;
            continue;
        }

        // Scala infix `ref ! new Msg(...)` or `ref ! Msg(...)`
        if lang == SourceLang::Scala && tokens[i].text == "!" {
            let rhs = &tokens[i + 1..tokens.len().min(i + 8)];
            if let Some((msg_type, range)) = extract_constructed_type(rhs, lang, positions) {
                out.push(SendCall { message_type: msg_type, range });
            }
        }

        i += 1;
    }
    out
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
    }
}
