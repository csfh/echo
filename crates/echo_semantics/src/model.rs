//! Definition and region identities for one checked source graph.
//! A span includes its SourceId. IDs survive lowering, but never a new analysis.
use std::collections::HashMap;

use echo_source::Span;

use crate::{BindingKind, Type};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DefId(pub Span);

/// Lexical region in one file. Each activation has its own dynamic frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegionId {
    source: echo_source::SourceId,
    index: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    Module,
    Struct,
    Function,
    Task,
    Block,
    Loop,
    Arm,
    Effect,
    Join,
}

#[derive(Debug, Clone)]
pub struct Region {
    pub parent: Option<RegionId>,
    pub kind: RegionKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct Definition {
    pub id: DefId,
    pub name: String,
    pub binding: BindingKind,
    pub region: RegionId,
    /// A task capture has a distinct parameter slot but shares the parent's value.
    pub captured: Option<DefId>,
    pub parameter: bool,
    /// Distinct same-spelled locals in one activation need distinct SSA bases.
    pub(crate) disambiguate: bool,
}

impl Definition {
    pub fn local_name(&self) -> String {
        if self.disambiguate {
            format!("{}.{}", self.name, self.id.0.start.0)
        } else {
            self.name.clone()
        }
    }
}

/// Required lifetime of a place, independent of the current dynamic owner of
/// its contents. In particular a borrowed handle may already outlive a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    Plain,
    Scope(RegionId),
    Borrowed(DefId),
    Caller,
    Dynamic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionType<'a> {
    pub ty: &'a Type,
    pub lifetime: Lifetime,
}

/// Outlives obligation at a write or return. The runtime implements outward
/// transfers with graph evacuation (ADR 0016), never an inward move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer {
    pub from: RegionId,
    pub to: Lifetime,
    pub place: Option<DefId>,
}

#[derive(Debug, Clone, Default)]
pub struct Resolution {
    regions: Vec<Region>,
    definitions: HashMap<DefId, Definition>,
    uses: HashMap<Span, DefId>,
    pub(crate) sites: HashMap<Span, RegionId>,
    pub(crate) transfers: HashMap<Span, Transfer>,
    pub(crate) interpolations: HashMap<Span, HashMap<String, DefId>>,
    pub(crate) extensions: Vec<(Span, String)>,
    pub(crate) members: Vec<(Span, Span, String)>,
}

impl Resolution {
    pub(crate) fn enter(
        &mut self,
        parent: Option<RegionId>,
        kind: RegionKind,
        span: Span,
    ) -> RegionId {
        let id = RegionId {
            source: span.source,
            index: self.regions.len(),
        };
        self.regions.push(Region { parent, kind, span });
        id
    }

    pub(crate) fn define(&mut self, def: Definition) {
        self.uses.insert(def.id.0, def.id);
        self.definitions.insert(def.id, def);
    }

    pub(crate) fn record(&mut self, occurrence: Span, id: DefId) {
        self.uses.insert(occurrence, id);
    }

    pub fn id_at(&self, span: Span) -> Option<DefId> {
        self.uses.get(&span).copied()
    }

    /// A capture list and its parameter uses refer back to the original name.
    pub fn source_binding(&self, span: Span) -> Option<DefId> {
        let mut id = self.id_at(span)?;
        while let Some(parent) = self.definition(id).and_then(|d| d.captured) {
            id = parent;
        }
        Some(id)
    }

    pub fn definition(&self, id: DefId) -> Option<&Definition> {
        self.definitions.get(&id)
    }

    pub fn at(&self, span: Span) -> Option<&Definition> {
        self.definition(self.id_at(span)?)
    }

    pub fn definitions(&self) -> impl Iterator<Item = &Definition> {
        self.definitions.values()
    }

    pub fn region(&self, id: RegionId) -> &Region {
        let region = &self.regions[id.index];
        assert_eq!(
            id.source, region.span.source,
            "region belongs to another file"
        );
        region
    }

    pub fn ancestors(&self, id: RegionId) -> impl Iterator<Item = RegionId> + '_ {
        std::iter::successors(Some(id), |&r| self.region(r).parent)
    }

    /// Blocks and iterations share locals with the enclosing activation.
    /// Functions and tasks are closed (docs/semantics.md, docs/syntax.md).
    pub fn activation(&self, region: RegionId) -> RegionId {
        self.ancestors(region)
            .find(|&id| {
                matches!(
                    self.region(id).kind,
                    RegionKind::Function
                        | RegionKind::Task
                        | RegionKind::Module
                        | RegionKind::Struct
                )
            })
            .expect("region tree has a module root")
    }

    pub fn contains(&self, outer: RegionId, inner: RegionId) -> bool {
        outer.source == inner.source && self.ancestors(inner).any(|r| r == outer)
    }

    /// A lexical parent across a function/task boundary need not be alive
    /// when that body runs. Only nesting within an activation proves lifetime.
    pub fn outlives(&self, outer: RegionId, inner: RegionId) -> bool {
        self.contains(outer, inner) && self.activation(outer) == self.activation(inner)
    }

    pub fn root_binding(&self, name: &str) -> Option<DefId> {
        self.definitions()
            .find(|d| d.region.index == 0 && d.name == name)
            .map(|d| d.id)
    }

    pub fn interpolation(&self, literal: Span, name: &str) -> Option<&Definition> {
        self.definition(*self.interpolations.get(&literal)?.get(name)?)
    }

    pub fn transfer(&self, value: Span) -> Option<Transfer> {
        self.transfers.get(&value).copied()
    }

    pub fn visible_at(&self, offset: u32) -> impl Iterator<Item = &Definition> {
        self.definitions().filter(move |d| {
            let r = self.region(d.region);
            (d.binding == BindingKind::Module || d.id.0.start.0 <= offset)
                && (r.kind == RegionKind::Module
                    || (r.span.start.0 <= offset && offset < r.span.end.0))
        })
    }

    pub(crate) fn write(
        &mut self,
        from: RegionId,
        value: Span,
        place: Option<DefId>,
        container: bool,
    ) {
        let to = match place.and_then(|id| self.definition(id)) {
            Some(d) if container && d.parameter => Lifetime::Borrowed(d.id),
            Some(d) if self.outlives(d.region, from) => Lifetime::Scope(d.region),
            _ => Lifetime::Dynamic,
        };
        self.transfers.insert(value, Transfer { from, to, place });
    }

    pub(crate) fn returning(&mut self, from: RegionId, value: Span) {
        // A join/effect block returns to its enclosing expression, not the caller.
        let boundary = self.ancestors(from).find(|&id| {
            matches!(
                self.region(id).kind,
                RegionKind::Function | RegionKind::Task | RegionKind::Join | RegionKind::Effect
            )
        });
        let to = match boundary.map(|id| self.region(id)) {
            Some(Region {
                kind: RegionKind::Join | RegionKind::Effect,
                parent: Some(p),
                ..
            }) => Lifetime::Scope(*p),
            _ => Lifetime::Caller,
        };
        self.transfers.insert(
            value,
            Transfer {
                from,
                to,
                place: None,
            },
        );
    }
}

impl Type {
    /// Plain words cannot carry an owning handle. Floats may travel boxed.
    pub fn is_plain_word(&self) -> bool {
        matches!(
            self,
            Type::Int
                | Type::Int8
                | Type::Int16
                | Type::Int32
                | Type::UInt8
                | Type::UInt16
                | Type::UInt32
                | Type::UInt64
                | Type::Bool
                | Type::Duration
        )
    }
}
