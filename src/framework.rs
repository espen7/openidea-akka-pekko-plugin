//! Dual-ecosystem framework descriptors for Akka and Apache Pekko Classic Actors.

/// Supported Actor frameworks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ActorFramework {
    Akka,
    Pekko,
    Tapio,
}

impl ActorFramework {
    /// User-facing framework name shown in tooltips, diagnostics, and pickers.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Akka => "Akka",
            Self::Pekko | Self::Tapio => "Apache Pekko",
        }
    }

    /// Root Java/Scala/Kotlin package prefix for this framework.
    pub fn base_package(self) -> &'static str {
        match self {
            Self::Akka => "akka",
            Self::Pekko => "org.apache.pekko",
            Self::Tapio => "io.github.espen7.tapio",
        }
    }

    /// Root HOCON configuration section name.
    pub fn config_root(self) -> &'static str {
        match self {
            Self::Akka => "akka",
            Self::Pekko | Self::Tapio => "pekko",
        }
    }
}

/// Classification of Classic Actor base types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActorKind {
    ClassicActor,
    PersistentActor,
}

impl ActorKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::ClassicActor => "Classic Actor",
            Self::PersistentActor => "Persistent Actor",
        }
    }

    pub fn marker_icon(self) -> &'static str {
        match self {
            Self::ClassicActor => "icons/actor.svg",
            Self::PersistentActor => "icons/persistent_actor.svg",
        }
    }
}

/// All supported frameworks in priority order.
pub const ALL_FRAMEWORKS: [ActorFramework; 3] = [
    ActorFramework::Akka,
    ActorFramework::Pekko,
    ActorFramework::Tapio,
];

/// Simple class names of Classic Actor base classes/traits.
pub const CLASSIC_ACTOR_BASES: &[&str] = &[
    "Actor",
    "AbstractActor",
    "UntypedAbstractActor",
    "UntypedActor",
    "AbstractLoggingActor",
    "AbstractActorWithStash",
    "AbstractActorWithTimers",
    "AbstractActorWithUnboundedStash",
    "AbstractActorWithUnrestrictedStash",
];

/// Simple class names of Classic Persistence Actor base classes/traits.
pub const PERSISTENT_ACTOR_BASES: &[&str] = &[
    "PersistentActor",
    "AbstractPersistentActor",
    "AbstractPersistentActorWithTimers",
    "AbstractPersistentActorWithAtLeastOnceDelivery",
    "UntypedPersistentActor",
];

/// Actor message-handling method names across Java, Kotlin, and Scala.
pub const MESSAGE_HANDLER_METHODS: &[&str] = &[
    "createReceive",
    "createReceiveRecover",
    "onReceive",
    "receive",
    "receiveCommand",
    "receiveRecover",
];

/// Async callback/combinator method names where `sender()` / `getSender()` is unsafe.
pub const ASYNC_CALLBACK_METHODS: &[&str] = &[
    "thenApply",
    "thenApplyAsync",
    "thenAccept",
    "thenAcceptAsync",
    "thenRun",
    "thenRunAsync",
    "thenCompose",
    "thenComposeAsync",
    "whenComplete",
    "whenCompleteAsync",
    "handle",
    "handleAsync",
    "exceptionally",
    "onComplete",
    "andThen",
    "map",
    "flatMap",
    "foreach",
    "recover",
    "recoverWith",
    "transform",
    "transformWith",
];

/// Frameworks detected from imports or qualified references in a source file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DetectedFrameworks {
    pub frameworks: Vec<ActorFramework>,
}

impl DetectedFrameworks {
    pub fn is_empty(&self) -> bool {
        self.frameworks.is_empty()
    }

    pub fn primary(&self) -> Option<ActorFramework> {
        self.frameworks.first().copied()
    }

    pub fn contains(&self, fw: ActorFramework) -> bool {
        self.frameworks.contains(&fw)
    }

    /// Classifies a simple or qualified superclass/trait name into an `ActorKind`
    /// if the file references a matching framework or the base name is qualified.
    pub fn classify_actor_base(&self, raw_base: &str) -> Option<(ActorFramework, ActorKind)> {
        let base = raw_base.split('<').next().unwrap_or(raw_base).trim();
        let base = base.split('[').next().unwrap_or(base).trim();

        // Check explicit qualified name first.
        for fw in ALL_FRAMEWORKS {
            let prefix = fw.base_package();
            if let Some(rest) = base.strip_prefix(prefix).and_then(|r| r.strip_prefix('.')) {
                let simple = rest.rsplit('.').next().unwrap_or(rest);
                if let Some(kind) = classify_simple_base(simple) {
                    return Some((fw, kind));
                }
            }
        }

        // Fall back to simple name only if a matching framework is imported in this file.
        let simple = base.rsplit('.').next().unwrap_or(base);
        let fw = self.primary()?;
        classify_simple_base(simple).map(|kind| (fw, kind))
    }
}

pub fn classify_simple_base(simple: &str) -> Option<ActorKind> {
    if PERSISTENT_ACTOR_BASES.contains(&simple) {
        Some(ActorKind::PersistentActor)
    } else if CLASSIC_ACTOR_BASES.contains(&simple) {
        Some(ActorKind::ClassicActor)
    } else {
        None
    }
}

/// Detects which Actor frameworks are referenced in `imports` or `text`.
pub fn detect_frameworks(imports: &[String], text: &str) -> DetectedFrameworks {
    let mut found = Vec::new();
    for fw in ALL_FRAMEWORKS {
        let prefix = format!("{}.", fw.base_package());
        let matched = imports.iter().any(|imp| imp.starts_with(&prefix))
            || text.contains(&format!("{prefix}actor."))
            || text.contains(&format!("{prefix}persistence."))
            || text.contains(&format!("{prefix}event."))
            || text.contains(&format!("{prefix}pattern."))
            || text.contains(&format!("{prefix}cluster."));
        if matched {
            found.push(fw);
        }
    }
    DetectedFrameworks { frameworks: found }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_akka_pekko_and_tapio_prefixes() {
        let akka = detect_frameworks(&["akka.actor.AbstractActor".into()], "");
        assert_eq!(akka.primary(), Some(ActorFramework::Akka));

        let pekko = detect_frameworks(&["org.apache.pekko.actor.AbstractActor".into()], "");
        assert_eq!(pekko.primary(), Some(ActorFramework::Pekko));
        assert_eq!(pekko.primary().unwrap().display_name(), "Apache Pekko");

        let tapio = detect_frameworks(&["io.github.espen7.tapio.actor.AbstractActor".into()], "");
        assert_eq!(tapio.primary(), Some(ActorFramework::Tapio));
        assert_eq!(tapio.primary().unwrap().display_name(), "Apache Pekko");
    }

    #[test]
    fn ignores_unrelated_actor_classes_without_framework_import() {
        let none = detect_frameworks(&["com.example.other.Actor".into()], "class Foo extends Actor {}");
        assert!(none.is_empty());
        assert_eq!(none.classify_actor_base("Actor"), None);
    }

    #[test]
    fn classifies_qualified_base_even_without_import() {
        let none = DetectedFrameworks::default();
        assert_eq!(
            none.classify_actor_base("akka.actor.AbstractActor"),
            Some((ActorFramework::Akka, ActorKind::ClassicActor))
        );
        assert_eq!(
            none.classify_actor_base("io.github.espen7.tapio.persistence.AbstractPersistentActor"),
            Some((ActorFramework::Tapio, ActorKind::PersistentActor))
        );
    }
}
