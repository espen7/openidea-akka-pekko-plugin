//! Akka & Apache Pekko Classic Actor plugin for OpenIDEA.

pub mod code_actions;
pub mod completion;
pub mod diagnostics;
pub mod framework;
pub mod hocon;
pub mod indexing;
pub mod navigation;
pub mod overview;
pub mod parser;

use openidea_plugin::diagnostics::{Diagnostic, DiagnosticsProvider};
use openidea_plugin::indexing::{Document as IndexDocument, DocumentIndexer, Edges};
use openidea_plugin::language_features::{Document as FeatureDocument, GutterAction, LanguageFeatures};
use openidea_plugin::providers::{CodeAction, CompletionItem, Document, Providers};
use openidea_plugin::views::{View, ViewEvent, Viewport, Views};
use openidea_plugin::{Error, Invocation, Location, Plugin, Position, Range, register_plugin};

#[derive(Default)]
pub struct AkkaPekkoPlugin {
    hocon_cache: hocon::HoconCache,
    parse_cache: parser::ParsedFileCache,
    overview: overview::ActorOverviewState,
}

impl AkkaPekkoPlugin {
    pub fn parse_cache_count(&self) -> usize {
        self.parse_cache.parse_count()
    }
}

impl Plugin for AkkaPekkoPlugin {
    fn run_command(&mut self, id: &str, ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            navigation::CMD_SHOW_SPAWN_SITES => navigation::run_show_spawn_sites(ctx, arg),
            navigation::CMD_SHOW_HOCON_USAGES => navigation::run_show_hocon_usages(ctx, arg),
            navigation::CMD_SHOW_BEHAVIOR_TRANSITIONS => {
                navigation::run_show_behavior_transitions(ctx, arg)
            }
            navigation::CMD_SHOW_MESSAGE_SENDERS => navigation::run_show_message_senders(ctx, arg),
            navigation::CMD_SHOW_MESSAGE_HANDLERS => navigation::run_show_message_handlers(ctx, arg),
            navigation::CMD_SHOW_ACTOR_REF_USAGES => navigation::run_show_actor_ref_usages(ctx, arg),
            overview::CMD_OPEN_ACTOR_OVERVIEW => overview::run_open_actor_overview(ctx, arg),
            _ => Err(format!("unknown command {id}").into()),
        }
    }
}

impl DiagnosticsProvider for AkkaPekkoPlugin {
    fn diagnostics(&mut self, doc: &Document) -> Vec<Diagnostic> {
        diagnostics::analyze_document(doc, &mut self.hocon_cache, &mut self.parse_cache)
    }
}

impl Providers for AkkaPekkoPlugin {
    fn completion(&mut self, doc: &Document, at: Position, _trigger: Option<&str>) -> Vec<CompletionItem> {
        completion::compute_completions(doc, at, &mut self.hocon_cache, &mut self.parse_cache)
    }

    fn code_actions(&mut self, doc: &Document, selection: Range) -> Vec<CodeAction> {
        code_actions::compute_code_actions(doc, selection, &mut self.parse_cache)
    }

    fn definition(&mut self, doc: &Document, at: Position) -> Vec<Location> {
        navigation::compute_definitions(doc, at, &mut self.hocon_cache, &mut self.parse_cache)
    }
}

impl LanguageFeatures for AkkaPekkoPlugin {
    fn gutter_actions(&mut self, doc: &FeatureDocument) -> Vec<GutterAction> {
        navigation::compute_gutter_actions(doc, &mut self.parse_cache)
    }
}

impl DocumentIndexer for AkkaPekkoPlugin {
    fn index(&mut self, doc: &IndexDocument) -> Edges {
        indexing::index_document(doc)
    }
}

impl Views for AkkaPekkoPlugin {
    fn render(
        &mut self,
        view: &str,
        viewport: Option<Viewport>,
        ctx: &Invocation,
    ) -> Result<View, Error> {
        self.overview.render_view(view, viewport, ctx, &mut self.hocon_cache)
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        self.overview.handle_event(view, event, ctx)
    }
}

register_plugin!(
    AkkaPekkoPlugin,
    providers,
    diagnostics,
    language_features,
    indexing,
    views
);
