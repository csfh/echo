//! Names a module binds, for editor navigation (hover, go-to, completion,
//! rename). Types are not here: they live in the checker's
//! [`TypeTable`](crate::TypeTable), keyed by span.

use std::collections::HashMap;

use echo_source::Span;

use crate::BindingKind;

/// One introduced name in the module (top-level or nested; keyed by name, so
/// the last bind or assignment of a name is the one recorded).
#[derive(Debug, Clone)]
pub struct BindFact {
    pub binding: BindingKind,
    pub span: Span,
}

/// The names one module binds.
#[derive(Debug, Clone, Default)]
pub struct SemanticModel {
    /// Local / param / import name → fact.
    pub binds: HashMap<String, BindFact>,
}

impl SemanticModel {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a name; a later bind or assignment of it replaces the fact.
    pub fn introduce(&mut self, name: impl Into<String>, binding: BindingKind, span: Span) {
        self.binds.insert(name.into(), BindFact { binding, span });
    }
}
