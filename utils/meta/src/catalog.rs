//! Component catalog keys.
//!
//! `waterui-backend-core` generates one [`ComponentKey`] per entry of the
//! `NativeBackend` realization list; preview records and the `water` CLI
//! name catalog components through them.

/// The section of the realization list an entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ComponentKind {
    /// A leaf the backend realizes from its payload alone.
    Native,
    /// A component that realizes child content.
    Parent,
    /// A metadata key wrapping content.
    Metadata,
    /// A metadata key carrying a second view beside its content.
    ParentMetadata,
}

/// One catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ComponentKey {
    name: &'static str,
    kind: ComponentKind,
    renders: bool,
    enabled: bool,
}

impl ComponentKey {
    /// Creates a catalog key.
    #[must_use]
    pub const fn new(
        name: &'static str,
        kind: ComponentKind,
        renders: bool,
        enabled: bool,
    ) -> Self {
        Self {
            name,
            kind,
            renders,
            enabled,
        }
    }

    /// The entry's name in the realization list, e.g. `button`.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The list section the entry belongs to.
    #[must_use]
    pub const fn kind(&self) -> ComponentKind {
        self.kind
    }

    /// Whether the entry changes pixels, and so counts toward rendered
    /// coverage.
    #[must_use]
    pub const fn renders(&self) -> bool {
        self.renders
    }

    /// Whether the feature behind the entry was enabled for this build.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }
}
