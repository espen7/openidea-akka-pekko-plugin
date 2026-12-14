//! Static Classic Actor & HOCON diagnostics for Java, Kotlin, Scala, and `.conf`.

use crate::hocon::{
    HoconCache, ProjectHoconIndex, is_builtin_dispatcher, is_builtin_mailbox,
    is_external_library_fqn, is_hocon_document, parse_hocon,
};
use crate::navigation::{
    is_type_symbol_kind, project_of, resolve_constant_value_fast, resolve_helper_arg_kind_fast,
};
use crate::parser::{HoconRefKind, ParsedFile, ParsedFileCache, SourceLang};
use openidea_plugin::diagnostics::Diagnostic;
use openidea_plugin::providers::Document;
use openidea_plugin::{Project, Severity};

pub const CODE_SENDER_IN_ASYNC: &str = "akka-pekko/sender-in-async";
pub const CODE_BLOCKING_CALL: &str = "akka-pekko/blocking-call";
pub const CODE_UNSAFE_PROPS: &str = "akka-pekko/unsafe-props";
pub const CODE_LOG_PLACEHOLDER: &str = "akka-pekko/log-placeholder-mismatch";
pub const CODE_LOG_CONCAT: &str = "akka-pekko/log-concatenation";
pub const CODE_MISSING_HOCON_KEY: &str = "akka-pekko/missing-hocon-key";
pub const CODE_UNRESOLVED_HOCON_CLASS: &str = "akka-pekko/unresolved-hocon-class";
pub const CODE_UNREGISTERED_SERIALIZATION: &str = "akka-pekko/unregistered-serialization";

pub fn analyze_document(
    doc: &Document,
    hocon_cache: &mut HoconCache,
    parse_cache: &mut ParsedFileCache,
) -> Vec<Diagnostic> {
    if is_hocon_document(&doc.path, &doc.language) {
        let parsed = parse_hocon(&doc.text);
        if parsed.dispatcher_refs.is_empty()
            && parsed.mailbox_refs.is_empty()
            && parsed.class_refs.is_empty()
        {
            return Vec::new();
        }
        let project = project_of(&doc.path);
        let hocon_index = if !parsed.dispatcher_refs.is_empty() || !parsed.mailbox_refs.is_empty() {
            project
                .as_ref()
                .and_then(|p| hocon_cache.get_or_refresh(p))
                .cloned()
        } else {
            None
        };
        return analyze_hocon_parsed(
            &parsed,
            hocon_index.as_ref(),
            project.as_ref(),
            hocon_cache,
        );
    }

    let Some(lang) = SourceLang::from_language_id(&doc.language).or_else(|| SourceLang::from_path(&doc.path))
    else {
        return Vec::new();
    };
    let Some(parsed) = parse_cache.get_or_parse_if_relevant(&doc.path, &doc.text, lang) else {
        return Vec::new();
    };
    let needs_project = !parsed.hocon_refs.is_empty()
        || !parsed.props_helper_calls.is_empty()
        || !parsed.send_calls.is_empty();
    if !needs_project {
        return collect_diagnostics_with_hocon(&parsed, None);
    }

    let project = project_of(&doc.path);
    let hocon_index = project
        .as_ref()
        .and_then(|p| hocon_cache.get_or_refresh(p))
        .cloned();
    let mut out = collect_diagnostics_with_hocon(&parsed, hocon_index.as_ref());

    if let (Some(proj), Some(hocon_idx)) = (project.as_ref(), hocon_index.as_ref())
        && !hocon_idx.files.is_empty()
    {
        for call in &parsed.props_helper_calls {
            for arg in &call.args {
                if arg.known_kind.is_some() {
                    continue;
                }
                let Some(kind) = resolve_helper_arg_kind_fast(
                    proj,
                    hocon_cache,
                    &parsed.props_factories,
                    &call.receiver_name,
                    &call.method_name,
                    arg,
                ) else {
                    continue;
                };
                let resolved_key = if !arg.key.is_empty() {
                    Some(arg.key.clone())
                } else if let Some(cname) = &arg.const_name {
                    resolve_constant_value_fast(proj, hocon_cache, &parsed.string_constants, cname)
                } else {
                    None
                };
                let Some(key) = resolved_key else {
                    continue;
                };
                if key.is_empty() || is_builtin_for_kind(kind, &key) {
                    continue;
                }
                if !hocon_idx.has_key(&key) {
                    let what = hocon_kind_label(kind);
                    out.push(
                        Diagnostic::new(
                            arg.range,
                            Severity::Warning,
                            format!("HOCON {what} `{key}` was not found in project `.conf` files"),
                        )
                        .code(CODE_MISSING_HOCON_KEY),
                    );
                }
            }
        }
    }

    out
}

pub fn collect_diagnostics(parsed: &ParsedFile) -> Vec<Diagnostic> {
    collect_diagnostics_with_hocon(parsed, None)
}

pub fn collect_diagnostics_with_hocon(
    parsed: &ParsedFile,
    hocon: Option<&ProjectHoconIndex>,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();

    // 1. sender() / getSender() captured inside async callbacks.
    for cap in &parsed.sender_captures {
        out.push(
            Diagnostic::new(
                cap.call_range,
                Severity::Error,
                format!(
                    "Do not call `{}` inside an asynchronous callback — capture `replyTo` before the async call to avoid replying to deadLetters",
                    cap.call_text
                ),
            )
            .code(CODE_SENDER_IN_ASYNC),
        );
    }

    // 2. Blocking calls inside Actor message handling / default dispatcher.
    for blk in &parsed.blocking_calls {
        out.push(
            Diagnostic::new(
                blk.range,
                Severity::Warning,
                format!(
                    "Blocking call `{}` inside Actor message handling can starve the default dispatcher; offload to a dedicated blocking dispatcher",
                    blk.api_name
                ),
            )
            .code(CODE_BLOCKING_CALL),
        );
    }

    // 3. Unsafe Props creation (non-static inner Actor class / anonymous Creator / Scala new instance).
    for props in &parsed.props_calls {
        if let Some(target_name) = &props.actor_class_name {
            let is_non_static_inner = parsed
                .actors
                .iter()
                .any(|a| a.name == *target_name && a.is_inner_non_static);
            if is_non_static_inner {
                out.push(
                    Diagnostic::new(
                        props.call_range,
                        Severity::Warning,
                        format!(
                            "Non-static inner Actor class `{target_name}` captures the enclosing instance in Props; make it static or top-level"
                        ),
                    )
                    .code(CODE_UNSAFE_PROPS),
                );
                continue;
            }
        }

        if props.is_anonymous_creator && props.enclosing_actor_index.is_some() {
            out.push(
                Diagnostic::new(
                    props.call_range,
                    Severity::Warning,
                    "Anonymous Creator/lambda in `Props.create` inside an Actor can capture `this` and break serialization or leak the Actor",
                )
                .code(CODE_UNSAFE_PROPS),
            );
        } else if props.is_new_instance_in_class {
            out.push(
                Diagnostic::new(
                    props.call_range,
                    Severity::Warning,
                    "Passing `new` instance to `Props(...)` inside an Actor class can capture enclosing state; prefer `Props(classOf[...], ...)` or a companion factory",
                )
                .code(CODE_UNSAFE_PROPS),
            );
        }
    }

    // 4. LoggingAdapter placeholder count mismatch & string concatenation.
    for log in &parsed.log_calls {
        if let Some(mm) = &log.placeholder_mismatch {
            out.push(
                Diagnostic::new(
                    mm.template_range,
                    Severity::Warning,
                    format!(
                        "`log.{}()` format string has {} `{{}}` placeholder(s), but {} argument(s) were supplied",
                        log.method, mm.expected, mm.actual
                    ),
                )
                .code(CODE_LOG_PLACEHOLDER),
            );
        }
        if let Some(concat_range) = log.concatenation_range {
            out.push(
                Diagnostic::new(
                    concat_range,
                    Severity::Info,
                    format!(
                        "Avoid string concatenation in `log.{}()`; use `{{}}` placeholders to skip formatting when the log level is disabled",
                        log.method
                    ),
                )
                .code(CODE_LOG_CONCAT),
            );
        }
    }

    // 5. Code -> HOCON key validation & serialization compliance.
    if let Some(hocon_idx) = hocon
        && !hocon_idx.files.is_empty()
    {
        for href in &parsed.hocon_refs {
            if href.key.is_empty() {
                continue;
            }
            if is_builtin_for_kind(href.kind, &href.key) {
                continue;
            }
            if !hocon_idx.has_key(&href.key) {
                let what = hocon_kind_label(href.kind);
                out.push(
                    Diagnostic::new(
                        href.range,
                        Severity::Warning,
                        format!("HOCON {what} `{}` was not found in project `.conf` files", href.key),
                    )
                    .code(CODE_MISSING_HOCON_KEY),
                );
            }
        }

        if hocon_idx.allow_java_serialization_off {
            for send in &parsed.send_calls {
                let Some(decl) = parsed.all_types.iter().find(|t| t.name == send.message_type) else {
                    continue;
                };
                let direct_bound = hocon_idx.is_type_bound(&decl.fqn, &decl.name);
                let super_bound = decl
                    .supertypes
                    .iter()
                    .any(|s| hocon_idx.is_type_bound(s, s));
                if !direct_bound && !super_bound {
                    out.push(
                        Diagnostic::new(
                            send.range,
                            Severity::Warning,
                            format!(
                                "Message `{}` is sent while `allow-java-serialization = off`, but neither it nor its supertypes are bound in `serialization-bindings`",
                                decl.name
                            ),
                        )
                        .code(CODE_UNREGISTERED_SERIALIZATION),
                    );
                }
            }
        }
    }

    out
}

pub fn analyze_hocon_document(
    doc: &Document,
    hocon_index: Option<&ProjectHoconIndex>,
    project: Option<&Project>,
) -> Vec<Diagnostic> {
    let parsed = parse_hocon(&doc.text);
    let mut cache = HoconCache::default();
    analyze_hocon_parsed(&parsed, hocon_index, project, &mut cache)
}

fn analyze_hocon_parsed(
    parsed: &crate::hocon::ParsedHocon,
    hocon_index: Option<&ProjectHoconIndex>,
    project: Option<&Project>,
    hocon_cache: &mut HoconCache,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();

    if let Some(idx) = hocon_index {
        for dref in &parsed.dispatcher_refs {
            if !is_builtin_dispatcher(&dref.key) && !idx.has_key(&dref.key) {
                out.push(
                    Diagnostic::new(
                        dref.range,
                        Severity::Warning,
                        format!(
                            "Dispatcher `{}` is not defined in project `.conf` files",
                            dref.key
                        ),
                    )
                    .code(CODE_MISSING_HOCON_KEY),
                );
            }
        }
        for mref in &parsed.mailbox_refs {
            if !is_builtin_mailbox(&mref.key) && !idx.has_key(&mref.key) {
                out.push(
                    Diagnostic::new(
                        mref.range,
                        Severity::Warning,
                        format!(
                            "Mailbox `{}` is not defined in project `.conf` files",
                            mref.key
                        ),
                    )
                    .code(CODE_MISSING_HOCON_KEY),
                );
            }
        }
    }

    if let Some(proj) = project {
        hocon_cache.sync_project(proj);
        for cref in &parsed.class_refs {
            if is_external_library_fqn(&cref.fqn) {
                continue;
            }
            if !class_exists_in_project_fast(proj, hocon_cache, &cref.simple_name) {
                out.push(
                    Diagnostic::new(
                        cref.range,
                        Severity::Warning,
                        format!("Class `{}` was not found in project sources", cref.fqn),
                    )
                    .code(CODE_UNRESOLVED_HOCON_CLASS),
                );
            }
        }
    }

    out
}

fn class_exists_in_project_fast(
    project: &Project,
    hocon_cache: &mut HoconCache,
    simple_name: &str,
) -> bool {
    if let Some(cached) = hocon_cache.get_class_exists(simple_name) {
        return cached;
    }

    // Use the in-memory symbol index only; never run full-project text search on the 500ms edit path.
    let exists = match project.symbols(simple_name, 20) {
        Ok(syms) => syms
            .iter()
            .any(|s| s.name == simple_name && is_type_symbol_kind(&s.kind)),
        Err(_) => true,
    };
    hocon_cache.cache_class_exists(simple_name.to_owned(), exists);
    exists
}

fn is_builtin_for_kind(kind: HoconRefKind, key: &str) -> bool {
    match kind {
        HoconRefKind::Dispatcher => is_builtin_dispatcher(key),
        HoconRefKind::Mailbox => is_builtin_mailbox(key),
        HoconRefKind::ConfigPath => false,
    }
}

fn hocon_kind_label(kind: HoconRefKind) -> &'static str {
    match kind {
        HoconRefKind::Dispatcher => "dispatcher",
        HoconRefKind::Mailbox => "mailbox",
        HoconRefKind::ConfigPath => "configuration key",
    }
}
