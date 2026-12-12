//! Project-wide Actor Overview Tool Window (`[[contributes.views]]`).

use crate::framework::ActorKind;
use crate::hocon::{HoconCache, ProjectHoconIndex};
use crate::navigation::{find_helper_arg_kind, project_of, resolve_constant_value};
use crate::parser::{EventOpKind, HoconRefKind, SendKind, SourceLang, SpawnKind, parse_source};
use openidea_plugin::views::{Body, Button, TreeItem, View, ViewEvent, Viewport};
use openidea_plugin::{Error, Invocation, Location, PickItem, Position, Project, Range, host};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const VIEW_ACTORS: &str = "actors";
pub const CMD_OPEN_ACTOR_OVERVIEW: &str = "open-actor-overview";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum OverviewMode {
    #[default]
    Hierarchy,
    Flat,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum OverviewScope {
    #[default]
    CurrentModule,
    AllProject,
    Module(String),
}

#[derive(Clone, Debug)]
struct ConfigRefEntry {
    kind: HoconRefKind,
    key: String,
    location: Location,
}

#[derive(Clone, Debug)]
struct MessageEntry {
    message_type: String,
    detail: String,
    location: Location,
}

#[derive(Clone, Debug)]
struct StateEntry {
    name: String,
    location: Location,
}

#[derive(Clone, Debug)]
struct ChildEdge {
    child_name: String,
    actor_name_arg: Option<String>,
    call_location: Location,
}

#[derive(Clone, Debug)]
struct OverviewActor {
    id: String,
    name: String,
    fqn: String,
    kind: ActorKind,
    framework_label: &'static str,
    shard_base_hint: Option<String>,
    location: Location,
    configs: Vec<ConfigRefEntry>,
    children: Vec<ChildEdge>,
    handled_messages: Vec<MessageEntry>,
    sent_messages: Vec<MessageEntry>,
    states: Vec<StateEntry>,
}

#[derive(Clone, Debug)]
struct ShardRegionInfo {
    id: String,
    type_name: String,
    entity_actor_name: Option<String>,
    is_proxy: bool,
    registration_location: Location,
    region_senders: Vec<MessageEntry>,
}

#[derive(Clone, Debug)]
struct SingletonProxyInfo {
    singleton_path: String,
    proxy_name: Option<String>,
    location: Location,
}

#[derive(Clone, Debug)]
struct SingletonInfo {
    id: String,
    actor_name: Option<String>,
    singleton_name: Option<String>,
    location: Location,
    proxies: Vec<SingletonProxyInfo>,
}

#[derive(Clone, Debug, Default)]
struct EventChannelInfo {
    publishers: Vec<MessageEntry>,
    subscribers: Vec<MessageEntry>,
}

#[derive(Clone, Debug)]
struct RouterInfo {
    label: String,
    detail: String,
    location: Location,
}

#[derive(Clone, Debug, Default)]
pub struct ProjectActorOverview {
    root: String,
    generation: u64,
    scope_dir: Option<String>,
    actors: Vec<OverviewActor>,
    system_roots: BTreeSet<String>,
    shard_regions: Vec<ShardRegionInfo>,
    singletons: Vec<SingletonInfo>,
    singleton_proxies: Vec<SingletonProxyInfo>,
    event_channels: BTreeMap<String, EventChannelInfo>,
    routers: Vec<RouterInfo>,
}

#[derive(Default)]
pub struct ActorOverviewState {
    cached: Option<ProjectActorOverview>,
    force_refresh: bool,
    mode: OverviewMode,
    scope: OverviewScope,
    expanded_nodes: BTreeSet<String>,
    collapsed_groups: BTreeSet<String>,
    node_locations: HashMap<String, Location>,
}

impl ActorOverviewState {
    pub fn get_or_build(
        &mut self,
        project: &Project,
        hocon_cache: &mut HoconCache,
        scope_dir: Option<String>,
    ) -> &ProjectActorOverview {
        let root = project.root().unwrap_or_default();
        let generation = project.generation().unwrap_or(0);
        let stale = self.force_refresh
            || self
                .cached
                .as_ref()
                .is_none_or(|c| c.root != root || c.generation != generation || c.scope_dir != scope_dir);

        if stale {
            self.force_refresh = false;
            self.cached = Some(ProjectActorOverview::build(
                project,
                hocon_cache,
                generation,
                root,
                scope_dir,
            ));
        }

        self.cached.as_ref().expect("overview populated")
    }

    pub fn render_view(
        &mut self,
        view: &str,
        _viewport: Option<Viewport>,
        ctx: &Invocation,
        hocon_cache: &mut HoconCache,
    ) -> Result<View, Error> {
        if view != VIEW_ACTORS {
            return Err(Error::NotFound(format!("unknown view {view}")));
        }

        let Some(project) = ctx.project().or_else(|| {
            ctx.editor()
                .and_then(|e| project_of(&e.path()))
        }) else {
            return Ok(View::message("Open a project to inspect Classic Actors and Sharding."));
        };

        let root = project.root().unwrap_or_default();
        let editor_path = ctx.editor().map(|e| e.path());
        let active_scope_dir = resolve_active_scope_dir(
            &project,
            &root,
            &self.scope,
            editor_path.as_deref(),
        );

        // Ensure HOCON index is fresh before borrowing `self` for overview build.
        let _ = hocon_cache.get_or_refresh(&project);
        let overview = self
            .get_or_build(&project, hocon_cache, active_scope_dir.clone())
            .clone();

        self.node_locations.clear();
        let items = self.build_tree_items(&overview);

        let mode_label = match self.mode {
            OverviewMode::Hierarchy => "View: Hierarchy",
            OverviewMode::Flat => "View: Flat",
        };
        let scope_label = match &self.scope {
            OverviewScope::AllProject => "Scope: All".to_owned(),
            OverviewScope::CurrentModule => match &active_scope_dir {
                Some(m) => format!("Scope: {m} (Auto)"),
                None => "Scope: Current (All)".to_owned(),
            },
            OverviewScope::Module(m) => format!("Scope: {m}"),
        };

        let total = overview.actors.len();
        let persistent = overview
            .actors
            .iter()
            .filter(|a| a.kind == ActorKind::PersistentActor)
            .count();
        let shards = overview.shard_regions.len();
        let singletons = overview.singletons.len();
        let routers = overview.routers.len();
        let status = if total == 0 && shards == 0 && singletons == 0 && routers == 0 {
            "No Classic Actors, Singletons, or ShardRegions found".to_owned()
        } else {
            let mut parts = vec![
                format!("{total} Actors"),
                format!("{persistent} Persistent"),
                format!("{shards} ShardRegions"),
            ];
            if singletons > 0 {
                parts.push(format!("{singletons} Singletons"));
            }
            if routers > 0 {
                parts.push(format!("{routers} Routers"));
            }
            parts.join(" · ")
        };

        let body = if items.is_empty() {
            Body::Message("No Classic Actors or Cluster Sharding registrations found in this scope.".into())
        } else {
            Body::Tree(items)
        };

        Ok(View::new(body)
            .button(Button::new("refresh", "Refresh").icon("refresh"))
            .button(Button::new("toggle-mode", mode_label))
            .button(Button::new("scope", &scope_label))
            .status(&status))
    }

    pub fn handle_event(
        &mut self,
        view: &str,
        event: ViewEvent,
        ctx: &Invocation,
    ) -> Result<(), Error> {
        if view != VIEW_ACTORS {
            return Ok(());
        }

        match event {
            ViewEvent::Button(id) if id == "refresh" => {
                self.force_refresh = true;
                host::refresh_view(VIEW_ACTORS);
            }
            ViewEvent::Button(id) if id == "toggle-mode" => {
                self.mode = match self.mode {
                    OverviewMode::Hierarchy => OverviewMode::Flat,
                    OverviewMode::Flat => OverviewMode::Hierarchy,
                };
                host::refresh_view(VIEW_ACTORS);
            }
            ViewEvent::Button(id) if id == "scope" => {
                let Some(project) = ctx.project().or_else(|| {
                    ctx.editor()
                        .and_then(|e| project_of(&e.path()))
                }) else {
                    return Ok(());
                };
                let root = project.root().unwrap_or_default();
                let modules = discover_modules(&project, &root);
                let mut pick_items = vec![
                    PickItem::new("current", "Current File Module")
                        .description("Follow the active editor's subproject"),
                    PickItem::new("all", "All Project")
                        .description("Scan all modules in this workspace"),
                ];
                for m in &modules {
                    pick_items.push(
                        PickItem::new(&format!("mod:{m}"), m).description("Subproject directory"),
                    );
                }
                if let Some(chosen) = host::pick("Actor Overview Scope", &pick_items)? {
                    if chosen == "all" {
                        self.scope = OverviewScope::AllProject;
                    } else if chosen == "current" {
                        self.scope = OverviewScope::CurrentModule;
                    } else if let Some(m) = chosen.strip_prefix("mod:") {
                        self.scope = OverviewScope::Module(m.to_owned());
                    }
                    self.force_refresh = true;
                    host::refresh_view(VIEW_ACTORS);
                }
            }
            ViewEvent::Expand(key) => {
                if key.starts_with("group:") {
                    self.collapsed_groups.remove(&key);
                } else {
                    self.expanded_nodes.insert(key);
                }
                host::refresh_view(VIEW_ACTORS);
            }
            ViewEvent::Collapse(key) => {
                if key.starts_with("group:") {
                    self.collapsed_groups.insert(key);
                } else {
                    self.expanded_nodes.remove(&key);
                }
                host::refresh_view(VIEW_ACTORS);
            }
            ViewEvent::Activate(key) => {
                if let Some(loc) = self.node_locations.get(&key) {
                    host::open_location(&loc.path, loc.range.start.line, loc.range.start.character)?;
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn build_tree_items(&mut self, overview: &ProjectActorOverview) -> Vec<TreeItem> {
        if overview.actors.is_empty()
            && overview.shard_regions.is_empty()
            && overview.singletons.is_empty()
            && overview.singleton_proxies.is_empty()
            && overview.event_channels.is_empty()
            && overview.routers.is_empty()
        {
            return Vec::new();
        }

        let mut items = Vec::new();
        if self.mode == OverviewMode::Flat {
            let mut sorted: Vec<&OverviewActor> = overview.actors.iter().collect();
            sorted.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.fqn.cmp(&b.fqn)));
            for actor in sorted {
                let mut visited = BTreeSet::new();
                self.push_actor_subtree(overview, actor, None, "flat", None, &mut visited, &mut items);
            }
            return items;
        }

        // 1. Classify Actors into Hierarchy / Cluster Sharding / Standalone.
        let mut child_names: BTreeSet<&str> = BTreeSet::new();
        let mut parent_names: BTreeSet<&str> = BTreeSet::new();
        for a in &overview.actors {
            if !a.children.is_empty() {
                parent_names.insert(a.name.as_str());
                for ch in &a.children {
                    child_names.insert(ch.child_name.as_str());
                }
            }
        }

        let sharded_entity_names: BTreeSet<&str> = overview
            .shard_regions
            .iter()
            .filter_map(|r| r.entity_actor_name.as_deref())
            .collect();
        let singleton_actor_names: BTreeSet<&str> = overview
            .singletons
            .iter()
            .filter_map(|s| s.actor_name.as_deref())
            .collect();

        let mut hierarchy_roots: Vec<&OverviewActor> = Vec::new();
        let mut sharding_fallback_actors: Vec<&OverviewActor> = Vec::new();
        let mut standalone_actors: Vec<&OverviewActor> = Vec::new();

        for actor in &overview.actors {
            let is_root_spawn = overview.system_roots.contains(&actor.name);
            let is_parent = parent_names.contains(actor.name.as_str());
            let is_child = child_names.contains(actor.name.as_str());
            let is_explicit_sharded = sharded_entity_names.contains(actor.name.as_str());
            let is_singleton = singleton_actor_names.contains(actor.name.as_str());

            if is_singleton && !is_parent {
                // Shown under `Cluster Singletons`.
            } else if is_root_spawn || (is_parent && !is_child) {
                hierarchy_roots.push(actor);
            } else if is_explicit_sharded {
                // Shown under its ShardRegion node in `Cluster Sharding`.
            } else if actor.shard_base_hint.is_some() && !is_child {
                sharding_fallback_actors.push(actor);
            } else if !is_child {
                standalone_actors.push(actor);
            }
        }

        // Guard against cycles where every actor in a cycle is both a parent and a child.
        if hierarchy_roots.is_empty() && !parent_names.is_empty() {
            for actor in &overview.actors {
                if parent_names.contains(actor.name.as_str()) {
                    hierarchy_roots.push(actor);
                }
            }
        }

        // Group 1: Actor Hierarchy (`system.actorOf` + `context.actorOf` tree)
        if !hierarchy_roots.is_empty() {
            let gkey = "group:hierarchy";
            let expanded = !self.collapsed_groups.contains(gkey);
            items.push(
                TreeItem::new(gkey, "Actor Hierarchy")
                    .icon("hierarchy")
                    .detail(&format!("{} root(s)", hierarchy_roots.len()))
                    .expandable(expanded),
            );
            if expanded {
                for root in &hierarchy_roots {
                    let mut visited = BTreeSet::new();
                    let role = overview
                        .system_roots
                        .contains(&root.name)
                        .then_some("Root");
                    self.push_actor_subtree(
                        overview,
                        root,
                        Some(gkey),
                        "hier",
                        role,
                        &mut visited,
                        &mut items,
                    );
                }
            }
        }

        // Group 2: Cluster Sharding (`ShardRegion`s + `*Shard*` base actors)
        if !overview.shard_regions.is_empty() || !sharding_fallback_actors.is_empty() {
            let gkey = "group:sharding";
            let expanded = !self.collapsed_groups.contains(gkey);
            let count = overview.shard_regions.len() + sharding_fallback_actors.len();
            items.push(
                TreeItem::new(gkey, "Cluster Sharding")
                    .icon("layers")
                    .detail(&format!("{count} shard(s)"))
                    .expandable(expanded),
            );
            if expanded {
                for region in &overview.shard_regions {
                    let rkey = format!("shard:{}", region.id);
                    let r_expanded = self.expanded_nodes.contains(&rkey);
                    self.node_locations
                        .insert(rkey.clone(), region.registration_location.clone());

                    let detail = match (&region.entity_actor_name, region.is_proxy) {
                        (Some(ent), false) => format!("ShardRegion -> {ent}"),
                        (_, true) => "ShardRegion Proxy".to_owned(),
                        (None, false) => "ShardRegion".to_owned(),
                    };
                    let region_icon = if region.is_proxy { "symlink-mark" } else { "layers" };
                    items.push(
                        TreeItem::new(&rkey, &format!("Shard: {}", region.type_name))
                            .parent(gkey)
                            .icon(region_icon)
                            .detail(&detail)
                            .expandable(r_expanded),
                    );

                    if r_expanded {
                        if let Some(ent_name) = &region.entity_actor_name
                            && let Some(ent_actor) = overview.actors.iter().find(|a| a.name == *ent_name)
                        {
                            let mut visited = BTreeSet::new();
                            self.push_actor_subtree(
                                overview,
                                ent_actor,
                                Some(&rkey),
                                &rkey,
                                Some("Entity"),
                                &mut visited,
                                &mut items,
                            );
                        }
                        if !region.region_senders.is_empty() {
                            let skey = format!("{rkey}:senders");
                            let s_exp = self.expanded_nodes.contains(&skey);
                            items.push(
                                TreeItem::new(
                                    &skey,
                                    &format!("Region Senders ({})", region.region_senders.len()),
                                )
                                .parent(&rkey)
                                .icon("vcs-outgoing")
                                .expandable(s_exp),
                            );
                            if s_exp {
                                for (idx, msg) in region.region_senders.iter().enumerate() {
                                    let mkey = format!("{skey}:{idx}");
                                    self.node_locations.insert(mkey.clone(), msg.location.clone());
                                    items.push(
                                        TreeItem::new(&mkey, &msg.message_type)
                                            .parent(&skey)
                                            .icon("vcs-outgoing")
                                            .detail(&msg.detail),
                                    );
                                }
                            }
                        }
                    }
                }

                for actor in &sharding_fallback_actors {
                    let mut visited = BTreeSet::new();
                    self.push_actor_subtree(
                        overview,
                        actor,
                        Some(gkey),
                        "shard-base",
                        actor.shard_base_hint.as_deref(),
                        &mut visited,
                        &mut items,
                    );
                }
            }
        }

        // Group 2b: Cluster Singletons (`ClusterSingletonManager` & `ClusterSingletonProxy`)
        if !overview.singletons.is_empty() || !overview.singleton_proxies.is_empty() {
            let gkey = "group:singletons";
            let expanded = !self.collapsed_groups.contains(gkey);
            let count = overview.singletons.len() + overview.singleton_proxies.len();
            items.push(
                TreeItem::new(gkey, "Cluster Singletons")
                    .icon("star")
                    .detail(&format!("{count} item(s)"))
                    .expandable(expanded),
            );
            if expanded {
                for s in &overview.singletons {
                    let skey = format!("singleton:{}", s.id);
                    let s_exp = self.expanded_nodes.contains(&skey);
                    self.node_locations.insert(skey.clone(), s.location.clone());
                    let label = s
                        .singleton_name
                        .as_deref()
                        .or(s.actor_name.as_deref())
                        .unwrap_or("ClusterSingleton");
                    let detail = match (&s.actor_name, &s.singleton_name) {
                        (Some(act), Some(_)) => format!("Singleton -> {act}"),
                        (Some(_), None) => "ClusterSingletonManager".to_owned(),
                        _ => "ClusterSingleton".to_owned(),
                    };
                    items.push(
                        TreeItem::new(&skey, &format!("Singleton: {label}"))
                            .parent(gkey)
                            .icon("star")
                            .detail(&detail)
                            .expandable(s_exp),
                    );
                    if s_exp {
                        if let Some(act_name) = &s.actor_name
                            && let Some(act) = overview.actors.iter().find(|a| a.name == *act_name)
                        {
                            let mut visited = BTreeSet::new();
                            self.push_actor_subtree(
                                overview,
                                act,
                                Some(&skey),
                                &skey,
                                Some("Singleton"),
                                &mut visited,
                                &mut items,
                            );
                        }
                        for (idx, p) in s.proxies.iter().enumerate() {
                            let pkey = format!("{skey}:proxy:{idx}");
                            self.node_locations.insert(pkey.clone(), p.location.clone());
                            let plabel = p.proxy_name.as_deref().unwrap_or("ClusterSingletonProxy");
                            items.push(
                                TreeItem::new(&pkey, &format!("Proxy: {plabel}"))
                                    .parent(&skey)
                                    .icon("symlink-mark")
                                    .detail(&p.singleton_path),
                            );
                        }
                    }
                }
                for (idx, p) in overview.singleton_proxies.iter().enumerate() {
                    let pkey = format!("singleton-orphan-proxy:{idx}");
                    self.node_locations.insert(pkey.clone(), p.location.clone());
                    let plabel = p.proxy_name.as_deref().unwrap_or("ClusterSingletonProxy");
                    items.push(
                        TreeItem::new(&pkey, &format!("Proxy: {plabel}"))
                            .parent(gkey)
                            .icon("symlink-mark")
                            .detail(&p.singleton_path),
                    );
                }
            }
        }

        // Group 3: Standalone Actors
        if !standalone_actors.is_empty() {
            let gkey = "group:standalone";
            let expanded = !self.collapsed_groups.contains(gkey);
            items.push(
                TreeItem::new(gkey, "Standalone Actors")
                    .icon("package")
                    .detail(&format!("{} actor(s)", standalone_actors.len()))
                    .expandable(expanded),
            );
            if expanded {
                for actor in &standalone_actors {
                    let mut visited = BTreeSet::new();
                    self.push_actor_subtree(
                        overview,
                        actor,
                        Some(gkey),
                        "standalone",
                        None,
                        &mut visited,
                        &mut items,
                    );
                }
            }
        }

        // Group 4: EventStream / EventBus Channels
        if !overview.event_channels.is_empty() {
            let gkey = "group:events";
            let expanded = !self.collapsed_groups.contains(gkey);
            items.push(
                TreeItem::new(gkey, "EventStream / EventBus")
                    .icon("bell")
                    .detail(&format!("{} event(s)", overview.event_channels.len()))
                    .expandable(expanded),
            );
            if expanded {
                for (event_type, chan) in &overview.event_channels {
                    let ekey = format!("event:{event_type}");
                    let e_exp = self.expanded_nodes.contains(&ekey);
                    let detail = format!(
                        "{} pub · {} sub",
                        chan.publishers.len(),
                        chan.subscribers.len()
                    );
                    items.push(
                        TreeItem::new(&ekey, event_type)
                            .parent(gkey)
                            .icon("bell")
                            .detail(&detail)
                            .expandable(e_exp),
                    );
                    if e_exp {
                        for (idx, p) in chan.publishers.iter().enumerate() {
                            let pkey = format!("{ekey}:pub:{idx}");
                            self.node_locations.insert(pkey.clone(), p.location.clone());
                            items.push(
                                TreeItem::new(&pkey, &format!("Pub: {}", p.message_type))
                                    .parent(&ekey)
                                    .icon("vcs-outgoing")
                                    .detail(&p.detail),
                            );
                        }
                        for (idx, s) in chan.subscribers.iter().enumerate() {
                            let skey = format!("{ekey}:sub:{idx}");
                            self.node_locations.insert(skey.clone(), s.location.clone());
                            items.push(
                                TreeItem::new(&skey, &format!("Sub: {}", s.message_type))
                                    .parent(&ekey)
                                    .icon("vcs-incoming")
                                    .detail(&s.detail),
                            );
                        }
                    }
                }
            }
        }

        // Group 5: Routers (`FromConfig`, `*Pool`, `*Group`, and `.conf` deployment routers)
        if !overview.routers.is_empty() {
            let gkey = "group:routers";
            let expanded = !self.collapsed_groups.contains(gkey);
            items.push(
                TreeItem::new(gkey, "Routers")
                    .icon("stream-trace")
                    .detail(&format!("{} router(s)", overview.routers.len()))
                    .expandable(expanded),
            );
            if expanded {
                for (idx, r) in overview.routers.iter().enumerate() {
                    let rkey = format!("router:{idx}");
                    self.node_locations.insert(rkey.clone(), r.location.clone());
                    let r_icon = if r.detail.ends_with("(.conf)") {
                        "file-config"
                    } else {
                        "stream-trace"
                    };
                    items.push(
                        TreeItem::new(&rkey, &r.label)
                            .parent(gkey)
                            .icon(r_icon)
                            .detail(&r.detail),
                    );
                }
            }
        }

        items
    }

    #[allow(clippy::too_many_arguments)]
    fn push_actor_subtree(
        &mut self,
        overview: &ProjectActorOverview,
        actor: &OverviewActor,
        parent: Option<&str>,
        prefix: &str,
        badge: Option<&str>,
        visited: &mut BTreeSet<String>,
        items: &mut Vec<TreeItem>,
    ) {
        let akey = format!("{prefix}:actor:{}", actor.id);
        let has_details = !actor.children.is_empty()
            || !actor.configs.is_empty()
            || !actor.handled_messages.is_empty()
            || !actor.sent_messages.is_empty()
            || !actor.states.is_empty();
        let expanded = has_details && self.expanded_nodes.contains(&akey);

        self.node_locations.insert(akey.clone(), actor.location.clone());

        let mut detail_parts = vec![actor.framework_label.to_owned()];
        if let Some(b) = badge {
            detail_parts.push(b.to_owned());
        } else if let Some(sb) = &actor.shard_base_hint {
            detail_parts.push(sb.clone());
        }
        if let Some(cfg) = actor.configs.first() {
            detail_parts.push(cfg.key.clone());
        }

        let icon_name = actor_role_icon(actor, badge);
        let mut node = TreeItem::new(&akey, &actor.name)
            .icon(icon_name)
            .detail(&detail_parts.join(" · "));
        if let Some(p) = parent {
            node = node.parent(p);
        }
        if has_details {
            node = node.expandable(expanded);
        }
        items.push(node);

        if !expanded || !visited.insert(actor.id.clone()) {
            return;
        }

        // 1. Child Actors (`context.actorOf`)
        for (idx, edge) in actor.children.iter().enumerate() {
            if let Some(child_actor) = overview.actors.iter().find(|a| a.name == edge.child_name) {
                let child_prefix = format!("{akey}:ch{idx}");
                self.push_actor_subtree(
                    overview,
                    child_actor,
                    Some(&akey),
                    &child_prefix,
                    edge.actor_name_arg.as_deref(),
                    visited,
                    items,
                );
            } else {
                let ckey = format!("{akey}:extchild:{idx}");
                self.node_locations.insert(ckey.clone(), edge.call_location.clone());
                let detail = edge
                    .actor_name_arg
                    .as_deref()
                    .unwrap_or("context.actorOf");
                items.push(
                    TreeItem::new(&ckey, &edge.child_name)
                        .parent(&akey)
                        .icon("class")
                        .detail(detail),
                );
            }
        }

        // 2. Dispatchers & Mailboxes
        if !actor.configs.is_empty() {
            let cgroup = format!("{akey}:cfg");
            let c_exp = self.expanded_nodes.contains(&cgroup);
            items.push(
                TreeItem::new(&cgroup, &format!("Dispatchers / Mailboxes ({})", actor.configs.len()))
                    .parent(&akey)
                    .icon("settings")
                    .expandable(c_exp),
            );
            if c_exp {
                for (idx, cfg) in actor.configs.iter().enumerate() {
                    let item_key = format!("{cgroup}:{idx}");
                    self.node_locations.insert(item_key.clone(), cfg.location.clone());
                    let kind_str = match cfg.kind {
                        HoconRefKind::Dispatcher => "dispatcher",
                        HoconRefKind::Mailbox => "mailbox",
                        HoconRefKind::ConfigPath => "config",
                    };
                    items.push(
                        TreeItem::new(&item_key, &cfg.key)
                            .parent(&cgroup)
                            .icon("file-config")
                            .detail(kind_str),
                    );
                }
            }
        }

        // 3. Handled Messages
        if !actor.handled_messages.is_empty() {
            let hgroup = format!("{akey}:handles");
            let h_exp = self.expanded_nodes.contains(&hgroup);
            items.push(
                TreeItem::new(&hgroup, &format!("Handles ({})", actor.handled_messages.len()))
                    .parent(&akey)
                    .icon("vcs-incoming")
                    .expandable(h_exp),
            );
            if h_exp {
                for (idx, msg) in actor.handled_messages.iter().enumerate() {
                    let item_key = format!("{hgroup}:{idx}");
                    self.node_locations.insert(item_key.clone(), msg.location.clone());
                    items.push(
                        TreeItem::new(&item_key, &msg.message_type)
                            .parent(&hgroup)
                            .icon("vcs-incoming")
                            .detail(&msg.detail),
                    );
                }
            }
        }

        // 4. Sent Messages
        if !actor.sent_messages.is_empty() {
            let sgroup = format!("{akey}:sends");
            let s_exp = self.expanded_nodes.contains(&sgroup);
            items.push(
                TreeItem::new(&sgroup, &format!("Sends ({})", actor.sent_messages.len()))
                    .parent(&akey)
                    .icon("vcs-outgoing")
                    .expandable(s_exp),
            );
            if s_exp {
                for (idx, msg) in actor.sent_messages.iter().enumerate() {
                    let item_key = format!("{sgroup}:{idx}");
                    self.node_locations.insert(item_key.clone(), msg.location.clone());
                    items.push(
                        TreeItem::new(&item_key, &msg.message_type)
                            .parent(&sgroup)
                            .icon("vcs-outgoing")
                            .detail(&msg.detail),
                    );
                }
            }
        }

        // 5. Behavior States (`become`)
        if !actor.states.is_empty() {
            let stgroup = format!("{akey}:states");
            let st_exp = self.expanded_nodes.contains(&stgroup);
            items.push(
                TreeItem::new(&stgroup, &format!("States ({})", actor.states.len()))
                    .parent(&akey)
                    .icon("tag")
                    .expandable(st_exp),
            );
            if st_exp {
                for (idx, st) in actor.states.iter().enumerate() {
                    let item_key = format!("{stgroup}:{idx}");
                    self.node_locations.insert(item_key.clone(), st.location.clone());
                    items.push(
                        TreeItem::new(&item_key, &st.name)
                            .parent(&stgroup)
                            .icon("function")
                            .detail("become target"),
                    );
                }
            }
        }

        visited.remove(&actor.id);
    }
}

impl ProjectActorOverview {
    pub fn build(
        project: &Project,
        hocon_cache: &mut HoconCache,
        generation: u64,
        root: String,
        scope_dir: Option<String>,
    ) -> Self {
        let mut overview = Self {
            root: root.clone(),
            generation,
            scope_dir: scope_dir.clone(),
            ..Self::default()
        };

        let mut file_paths = BTreeSet::new();
        let exts = ["java", "kt", "kts", "scala"];
        for ext in exts {
            let pat = match &scope_dir {
                Some(dir) => format!("{dir}/**/*.{ext}"),
                None => format!("**/*.{ext}"),
            };
            if let Ok(found) = project.find_files(&pat, 500) {
                for p in found {
                    if let Some(dir) = &scope_dir {
                        let rel = relative_to_root(&p, &root);
                        if !(rel == *dir || rel.starts_with(&format!("{dir}/"))) {
                            continue;
                        }
                    }
                    file_paths.insert(p);
                }
            }
        }

        let hocon_index = hocon_cache.get_or_refresh(project).cloned();
        let mut shard_region_senders: BTreeMap<String, Vec<MessageEntry>> = BTreeMap::new();

        for path in file_paths {
            let Ok(text) = project.read_file(&path) else {
                continue;
            };
            let Some(lang) = SourceLang::from_path(&path) else {
                continue;
            };
            let parsed = parse_source(&text, lang);

            // Map `shardRegion("Player")` local var names -> `"Player"` within this file.
            let mut region_vars: HashMap<String, String> = HashMap::new();
            for sr in &parsed.shard_regions {
                if let Some(v) = &sr.var_name {
                    region_vars.insert(v.clone(), sr.type_name.clone());
                }
            }

            // Collect region senders from `send_calls`.
            for send in &parsed.send_calls {
                if let Some(recv) = &send.target_ref_hint
                    && let Some(shard_type) = region_vars.get(recv)
                {
                    shard_region_senders
                        .entry(shard_type.clone())
                        .or_default()
                        .push(MessageEntry {
                            message_type: send.message_type.clone(),
                            detail: format!("{} -> {recv}", send_kind_label(send.kind)),
                            location: Location {
                                path: path.clone(),
                                range: send.call_range,
                            },
                        });
                }
            }

            // Collect `EventStream` / `EventBus` publish & subscribe ops.
            for op in &parsed.event_bus_ops {
                let actor_label = op
                    .enclosing_actor_index
                    .and_then(|idx| parsed.actors.get(idx))
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| {
                        path.rsplit(['/', '\\'])
                            .next()
                            .unwrap_or(&path)
                            .to_owned()
                    });
                let channel = overview
                    .event_channels
                    .entry(op.event_type.clone())
                    .or_default();
                match op.kind {
                    EventOpKind::Publish => channel.publishers.push(MessageEntry {
                        message_type: actor_label,
                        detail: format!("{} · line {}", op.bus_kind, op.line + 1),
                        location: Location {
                            path: path.clone(),
                            range: op.call_range,
                        },
                    }),
                    EventOpKind::Subscribe => channel.subscribers.push(MessageEntry {
                        message_type: actor_label,
                        detail: format!("{} · line {}", op.bus_kind, op.line + 1),
                        location: Location {
                            path: path.clone(),
                            range: op.range,
                        },
                    }),
                    EventOpKind::Unsubscribe => {}
                }
            }

            // Collect lightweight Router declarations (`FromConfig`, `*Pool`, `*Group`).
            for r in &parsed.routers {
                let label = r
                    .actor_name_arg
                    .clone()
                    .unwrap_or_else(|| r.kind_name.clone());
                let detail = match (&r.actor_name_arg, &r.routee_actor) {
                    (Some(_), Some(act)) => format!("{} -> {act}", r.kind_name),
                    (Some(_), None) => r.kind_name.clone(),
                    (None, Some(act)) => format!("routee -> {act}"),
                    (None, None) => format!("line {}", r.line + 1),
                };
                overview.routers.push(RouterInfo {
                    label,
                    detail,
                    location: Location {
                        path: path.clone(),
                        range: r.range,
                    },
                });
            }

            // Collect `ClusterSharding.start` & `system.actorOf` registrations.
            for spawn in &parsed.spawn_calls {
                match spawn.kind {
                    SpawnKind::SystemRoot => {
                        if let Some(target) = &spawn.actor_class_name {
                            overview.system_roots.insert(target.clone());
                        }
                    }
                    SpawnKind::ClusterSharding => {
                        let type_name = spawn
                            .shard_type_name
                            .clone()
                            .unwrap_or_else(|| "ShardRegion".to_owned());
                        let id = format!("{}#{}", type_name, spawn.call_range.start.line);
                        overview.shard_regions.push(ShardRegionInfo {
                            id,
                            type_name,
                            entity_actor_name: spawn.actor_class_name.clone(),
                            is_proxy: spawn.is_proxy,
                            registration_location: Location {
                                path: path.clone(),
                                range: spawn.call_range,
                            },
                            region_senders: Vec::new(),
                        });
                    }
                    SpawnKind::ClusterSingleton => {
                        let id = format!("{path}#{}", spawn.call_range.start.line);
                        overview.singletons.push(SingletonInfo {
                            id,
                            actor_name: spawn.actor_class_name.clone(),
                            singleton_name: spawn.actor_name_arg.clone(),
                            location: Location {
                                path: path.clone(),
                                range: spawn.call_range,
                            },
                            proxies: Vec::new(),
                        });
                    }
                    SpawnKind::ClusterSingletonProxy => {
                        let spath = spawn
                            .singleton_path
                            .clone()
                            .unwrap_or_else(|| "/user/singleton".to_owned());
                        overview.singleton_proxies.push(SingletonProxyInfo {
                            singleton_path: spath,
                            proxy_name: spawn.actor_name_arg.clone(),
                            location: Location {
                                path: path.clone(),
                                range: spawn.call_range,
                            },
                        });
                    }
                    SpawnKind::ContextChild | SpawnKind::FactoryCall => {}
                }
            }

            // Collect Actors declared in this file.
            for (actor_idx, actor) in parsed.actors.iter().enumerate() {
                let id = format!("{path}#{}", actor.header_line);
                let shard_base_hint = parsed
                    .all_types
                    .iter()
                    .find(|t| t.name == actor.name)
                    .and_then(|t| {
                        t.supertypes
                            .iter()
                            .find(|s| s.to_ascii_lowercase().contains("shard"))
                            .cloned()
                    });

                let mut configs = Vec::new();
                // Associate HOCON refs inside the Actor body OR its companion `props` factory.
                let factory_line_ranges: Vec<(u32, u32)> = parsed
                    .props_factories
                    .iter()
                    .filter(|f| {
                        f.owner_name == actor.name
                            || f.target_actor_name.as_deref() == Some(actor.name.as_str())
                    })
                    .map(|f| {
                        (
                            f.name_range.start.line,
                            end_line_hint(&text, f.body_end_byte),
                        )
                    })
                    .collect();

                for href in &parsed.hocon_refs {
                    if !matches!(href.kind, HoconRefKind::Dispatcher | HoconRefKind::Mailbox) {
                        continue;
                    }
                    let in_actor = href.range.start.line >= actor.header_line
                        && href.range.start.line <= end_line_hint(&text, actor.body_end_byte);
                    let in_factory = factory_line_ranges
                        .iter()
                        .any(|&(s, e)| href.range.start.line >= s && href.range.start.line <= e);
                    if in_actor || in_factory {
                        let key = if !href.key.is_empty() {
                            href.key.clone()
                        } else if let Some(cname) = &href.const_name {
                            resolve_constant_value(project, cname).unwrap_or_else(|| cname.clone())
                        } else {
                            continue;
                        };
                        let loc = resolve_hocon_or_code_loc(
                            hocon_index.as_ref(),
                            &key,
                            &path,
                            href.range,
                        );
                        if !configs.iter().any(|c: &ConfigRefEntry| c.key == key && c.kind == href.kind) {
                            configs.push(ConfigRefEntry {
                                kind: href.kind,
                                key,
                                location: loc,
                            });
                        }
                    }
                }

                // Also resolve cross-file custom `props(...)` helper calls made from inside this Actor.
                for call in &parsed.props_helper_calls {
                    for arg in &call.args {
                        let Some(kind) = find_helper_arg_kind(project, &call.receiver_name, &call.method_name, arg) else {
                            continue;
                        };
                        let key = if !arg.key.is_empty() {
                            arg.key.clone()
                        } else if let Some(cname) = &arg.const_name {
                            resolve_constant_value(project, cname).unwrap_or_else(|| cname.clone())
                        } else {
                            continue;
                        };
                        let in_actor = arg.range.start.line >= actor.header_line
                            && arg.range.start.line <= end_line_hint(&text, actor.body_end_byte);
                        if in_actor && !key.is_empty() {
                            let loc = resolve_hocon_or_code_loc(
                                hocon_index.as_ref(),
                                &key,
                                &path,
                                arg.range,
                            );
                            if !configs.iter().any(|c: &ConfigRefEntry| c.key == key && c.kind == kind) {
                                configs.push(ConfigRefEntry { kind, key, location: loc });
                            }
                        }
                    }
                }

                let mut children = Vec::new();
                for spawn in &parsed.spawn_calls {
                    if spawn.kind == SpawnKind::ContextChild
                        && spawn.enclosing_actor_index == Some(actor_idx)
                        && let Some(child_name) = &spawn.actor_class_name
                    {
                        children.push(ChildEdge {
                            child_name: child_name.clone(),
                            actor_name_arg: spawn.actor_name_arg.clone(),
                            call_location: Location {
                                path: path.clone(),
                                range: spawn.call_range,
                            },
                        });
                    }
                }

                let mut handled_messages: Vec<MessageEntry> = parsed
                    .message_handlers
                    .iter()
                    .filter(|h| h.actor_index == actor_idx)
                    .map(|h| MessageEntry {
                        message_type: h.message_type.clone(),
                        detail: format!("line {}", h.line + 1),
                        location: Location {
                            path: path.clone(),
                            range: h.type_range,
                        },
                    })
                    .collect();

                for op in &parsed.event_bus_ops {
                    if op.kind == EventOpKind::Subscribe
                        && op.enclosing_actor_index == Some(actor_idx)
                    {
                        handled_messages.push(MessageEntry {
                            message_type: op.event_type.clone(),
                            detail: format!("subscribe ({}) · line {}", op.bus_kind, op.line + 1),
                            location: Location {
                                path: path.clone(),
                                range: op.range,
                            },
                        });
                    }
                }

                let mut sent_messages: Vec<MessageEntry> = parsed
                    .send_calls
                    .iter()
                    .filter(|s| s.enclosing_actor_index == Some(actor_idx))
                    .map(|s| {
                        let target_info = s
                            .target_ref_hint
                            .as_deref()
                            .map(|t| format!(" -> {t}"))
                            .unwrap_or_default();
                        MessageEntry {
                            message_type: s.message_type.clone(),
                            detail: format!("{}{target_info}", send_kind_label(s.kind)),
                            location: Location {
                                path: path.clone(),
                                range: s.call_range,
                            },
                        }
                    })
                    .collect();

                for op in &parsed.event_bus_ops {
                    if op.kind == EventOpKind::Publish
                        && op.enclosing_actor_index == Some(actor_idx)
                    {
                        sent_messages.push(MessageEntry {
                            message_type: op.event_type.clone(),
                            detail: format!("publish ({})", op.bus_kind),
                            location: Location {
                                path: path.clone(),
                                range: op.call_range,
                            },
                        });
                    }
                }

                let states: Vec<StateEntry> = parsed
                    .state_handlers
                    .iter()
                    .filter(|st| st.actor_index == actor_idx)
                    .map(|st| StateEntry {
                        name: st.name.clone(),
                        location: Location {
                            path: path.clone(),
                            range: st.name_range,
                        },
                    })
                    .collect();

                overview.actors.push(OverviewActor {
                    id,
                    name: actor.name.clone(),
                    fqn: actor.fqn.clone(),
                    kind: actor.kind,
                    framework_label: actor.framework.display_name(),
                    shard_base_hint,
                    location: Location {
                        path: path.clone(),
                        range: actor.name_range,
                    },
                    configs,
                    children,
                    handled_messages,
                    sent_messages,
                    states,
                });
            }
        }

        // Attach collected `shardRegion(typeName)` senders onto matching `ShardRegionInfo`.
        for region in &mut overview.shard_regions {
            if let Some(senders) = shard_region_senders.get(&region.type_name) {
                region.region_senders = senders.clone();
            }
        }

        // Attach `ClusterSingletonProxy` sites onto matching `SingletonInfo` by manager path leaf name.
        let mut unmatched_proxies = Vec::new();
        for proxy in overview.singleton_proxies.drain(..) {
            let leaf = proxy.singleton_path.rsplit('/').next().unwrap_or("");
            if let Some(target) = overview.singletons.iter_mut().find(|s| {
                s.singleton_name.as_deref() == Some(leaf)
                    || s.actor_name.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(leaf))
            }) {
                target.proxies.push(proxy);
            } else {
                unmatched_proxies.push(proxy);
            }
        }
        overview.singleton_proxies = unmatched_proxies;

        // Include HOCON deployment routers when inspecting the whole project.
        if overview.scope_dir.is_none()
            && let Some(idx) = hocon_index.as_ref()
        {
            for (hpath, parsed_conf) in &idx.files {
                for rr in &parsed_conf.router_refs {
                    let leaf = rr
                        .deployment_path
                        .rsplit('.')
                        .next()
                        .unwrap_or(&rr.deployment_path)
                        .trim_start_matches('/')
                        .to_owned();
                    let already_in_code = overview
                        .routers
                        .iter()
                        .any(|r| r.label == leaf);
                    if !already_in_code {
                        overview.routers.push(RouterInfo {
                            label: if leaf.is_empty() { rr.router_type.clone() } else { leaf },
                            detail: format!("{} (.conf)", rr.router_type),
                            location: Location {
                                path: hpath.clone(),
                                range: rr.range,
                            },
                        });
                    }
                }
            }
        }

        overview
    }
}

pub fn run_open_actor_overview(ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
    let _ = ctx.project();
    host::refresh_view(VIEW_ACTORS);
    host::reveal_view(VIEW_ACTORS)?;
    Ok(None)
}

fn actor_role_icon(actor: &OverviewActor, badge: Option<&str>) -> &'static str {
    if actor.kind == ActorKind::PersistentActor {
        return "database";
    }
    match badge {
        Some("Root") => "runnable-mark",
        Some("Entity") => "module",
        Some("Singleton") => "star",
        _ if actor.shard_base_hint.is_some() => "module",
        _ => "class",
    }
}

fn send_kind_label(kind: SendKind) -> &'static str {
    match kind {
        SendKind::Tell => "tell",
        SendKind::TellNoSender => "tellNoSender",
        SendKind::Ask => "ask",
        SendKind::Bang => "!",
    }
}

fn resolve_hocon_or_code_loc(
    hocon_index: Option<&ProjectHoconIndex>,
    key: &str,
    code_path: &str,
    code_range: Range,
) -> Location {
    if let Some(idx) = hocon_index
        && let Some((hpath, hrange)) = idx.find_key_locations(key).into_iter().next()
    {
        return Location { path: hpath, range: hrange };
    }
    Location {
        path: code_path.to_owned(),
        range: code_range,
    }
}

fn end_line_hint(text: &str, byte_offset: usize) -> u32 {
    let clamped = byte_offset.min(text.len());
    text[..clamped].bytes().filter(|&b| b == b'\n').count() as u32
}

fn relative_to_root<'a>(path: &'a str, root: &str) -> &'a str {
    path.strip_prefix(root)
        .map(|r| r.trim_start_matches(['/', '\\']))
        .unwrap_or_else(|| path.trim_start_matches(['/', '\\']))
}

fn discover_modules(project: &Project, root: &str) -> Vec<String> {
    let mut modules = BTreeSet::new();
    for pat in ["**/pom.xml", "**/build.gradle", "**/build.gradle.kts", "**/build.sbt"] {
        if let Ok(files) = project.find_files(pat, 100) {
            for f in files {
                let rel = relative_to_root(&f, root);
                if let Some((dir, _file)) = rel.rsplit_once(['/', '\\'])
                    && !dir.is_empty()
                {
                    modules.insert(dir.replace('\\', "/"));
                }
            }
        }
    }
    if modules.is_empty() {
        for pat in ["**/*.java", "**/*.kt", "**/*.scala"] {
            if let Ok(files) = project.find_files(pat, 200) {
                for f in files {
                    let rel = relative_to_root(&f, root).replace('\\', "/");
                    if let Some((prefix, _)) = rel.split_once("/src/")
                        && !prefix.is_empty()
                    {
                        modules.insert(prefix.to_owned());
                    }
                }
            }
        }
    }
    modules.into_iter().collect()
}

fn resolve_active_scope_dir(
    project: &Project,
    root: &str,
    scope: &OverviewScope,
    editor_path: Option<&str>,
) -> Option<String> {
    match scope {
        OverviewScope::AllProject => None,
        OverviewScope::Module(m) => Some(m.clone()),
        OverviewScope::CurrentModule => {
            let epath = editor_path?;
            let rel = relative_to_root(epath, root).replace('\\', "/");
            let modules = discover_modules(project, root);
            let best = modules
                .into_iter()
                .filter(|m| rel == *m || rel.starts_with(&format!("{m}/")))
                .max_by_key(|m| m.len());
            best.or_else(|| {
                rel.split_once("/src/")
                    .map(|(prefix, _)| prefix.to_owned())
                    .filter(|p| !p.is_empty())
            })
        }
    }
}

#[allow(dead_code)]
fn _unused_pos(_: Position) {}
