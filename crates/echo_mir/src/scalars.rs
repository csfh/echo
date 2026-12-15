//! Which names in one body only ever hold integers or booleans, read from the
//! checker's [`TypeTable`].
//!
//! Such values are plain machine words, never heap handles, so the lifetime
//! pass gives them no scope operations at all. HIR gives sibling definitions
//! distinct slots. A slot counts as scalar only when every value bound
//! to it and every use of it is typed scalar; missing or open types mean "maybe
//! a handle", which keeps the old conservative ownership ops.
//!
//! Floats are not scalars here: a float can still travel boxed as a heap
//! handle. The same walk records which names are always floats, so lowering can
//! unbox a float that arrives boxed (a parameter) where it is bound.

use std::collections::{HashMap, HashSet};

use echo_hir::{HirExpr, HirExprKind, HirLoopKind, HirMatchArm, HirStmt};
use echo_semantics::{DefId, Lifetime, RegionId, Type, TypeTable};

use crate::MirRepr;

/// Checker facts for one body, consumed by lowering and [`crate::inject_lifetime`].
#[derive(Debug, Clone, Default)]
pub struct BodyTypes {
    /// HIR slot → checked destination, even for a write from a nested scope.
    pub(crate) places: HashMap<String, Place>,
    scalar_names: HashSet<String>,
    /// Every valued `^` returns a scalar.
    scalar_return: bool,
    /// Names whose every value and use is typed float, with the native repr.
    float_names: HashMap<String, MirRepr>,
    /// Names whose every value and use has the same checked type.
    name_types: HashMap<String, Type>,
    /// Every name the body binds or uses.
    seen: HashSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Place {
    Local(RegionId, DefId),
    Borrowed(DefId),
}

impl BodyTypes {
    /// True when `name` never holds a heap handle in this body.
    #[must_use]
    pub fn is_scalar(&self, name: &str) -> bool {
        self.scalar_names.contains(name)
    }

    /// The native float repr of `name`, when it is always a float.
    #[must_use]
    pub fn float_repr(&self, name: &str) -> Option<MirRepr> {
        self.float_names.get(name).copied()
    }

    /// True when every value this body returns with `^` is a scalar.
    #[must_use]
    pub fn returns_scalar(&self) -> bool {
        self.scalar_return
    }

    /// True when `name` is bound or used in the body's source (not a lowering
    /// temporary).
    #[must_use]
    pub fn is_known(&self, name: &str) -> bool {
        self.seen.contains(name)
    }

    /// The one checked type of every value and use of `name`, if they agree.
    #[must_use]
    pub fn type_of(&self, name: &str) -> Option<&Type> {
        self.name_types.get(name)
    }

    /// Facts from the checker's types for `body`.
    #[must_use]
    pub fn of_body(body: &[HirStmt], types: &TypeTable) -> Self {
        let mut w = Walk {
            types,
            names: HashMap::new(),
            places: HashMap::new(),
            returns: Evidence::default(),
        };
        w.stmts(body);
        Self {
            places: w.places,
            scalar_names: w
                .names
                .iter()
                .filter(|(_, e)| e.is_scalar())
                .map(|(n, _)| n.clone())
                .collect(),
            float_names: w
                .names
                .iter()
                .filter_map(|(n, e)| Some((n.clone(), e.float_repr()?)))
                .collect(),
            name_types: w
                .names
                .iter()
                .filter_map(|(n, e)| Some((n.clone(), e.ty.clone()?)))
                .collect(),
            seen: w.names.keys().cloned().collect(),
            scalar_return: w.returns.is_scalar(),
        }
    }
}

fn float_repr_of(t: &Type) -> Option<MirRepr> {
    match t {
        Type::Float => Some(MirRepr::Float64),
        Type::Float32 => Some(MirRepr::Float32),
        _ => None,
    }
}

/// Everything known about one name: each typed value or use adds to it, and
/// a missing type (`None`) counts against every fact.
#[derive(Debug, Default, Clone)]
struct Evidence {
    seen: bool,
    all_scalar: bool,
    /// The float repr every piece agreed on; `None` once one disagrees.
    float: Option<MirRepr>,
    /// The type every piece agreed on; `None` once one disagrees.
    ty: Option<Type>,
}

impl Evidence {
    fn add(&mut self, ty: Option<&Type>) {
        let scalar = ty.is_some_and(Type::is_plain_word);
        let float = ty.and_then(float_repr_of);
        if self.seen {
            self.all_scalar &= scalar;
            if self.float != float {
                self.float = None;
            }
            if self.ty.as_ref() != ty {
                self.ty = None;
            }
        } else {
            self.all_scalar = scalar;
            self.float = float;
            self.ty = ty.cloned();
        }
        self.seen = true;
    }

    fn is_scalar(&self) -> bool {
        self.seen && self.all_scalar
    }

    fn float_repr(&self) -> Option<MirRepr> {
        self.float.filter(|_| self.seen)
    }
}

struct Walk<'a> {
    types: &'a TypeTable,
    names: HashMap<String, Evidence>,
    places: HashMap<String, Place>,
    returns: Evidence,
}

impl Walk<'_> {
    fn type_at(&self, e: &HirExpr) -> Option<Type> {
        self.types.of(e.span).cloned()
    }

    fn note_place(&mut self, name: &str, id: DefId, lifetime: Lifetime) {
        let place = match lifetime {
            Lifetime::Scope(region) => Place::Local(region, id),
            Lifetime::Borrowed(id) => Place::Borrowed(id),
            _ => return,
        };
        self.places.insert(name.to_owned(), place);
    }

    fn write(&mut self, name: &str, value: &HirExpr) {
        if let Some(t) = self.types.resolution.transfer(value.span) {
            if let Some(id) = t.place {
                self.note_place(name, id, t.to);
            }
        }
        self.note(name, self.type_at(value));
        self.expr(value);
    }

    fn note(&mut self, name: &str, ty: Option<Type>) {
        // The receiver is always a struct handle.
        let ty = ty.filter(|_| name != echo_hir::RECV_PARAM);
        self.names
            .entry(name.to_string())
            .or_default()
            .add(ty.as_ref());
    }

    fn stmts(&mut self, stmts: &[HirStmt]) {
        for s in stmts {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &HirStmt) {
        match s {
            HirStmt::Bind { name, init, .. } => {
                if let Some(e) = init {
                    self.write(name, e);
                }
            }
            HirStmt::Assign { name, value, .. } => {
                self.write(name, value);
            }
            HirStmt::FieldAssign { base, value, .. } => {
                self.expr(base);
                self.expr(value);
            }
            HirStmt::IndexAssign {
                base, index, value, ..
            } => {
                self.expr(base);
                if let Some(i) = index {
                    self.expr(i);
                }
                self.expr(value);
            }
            HirStmt::Return { value, .. } => {
                if let Some(e) = value {
                    let ty = self.type_at(e);
                    self.returns.add(ty.as_ref());
                    self.expr(e);
                }
            }
            HirStmt::ErrorReturn { value, .. } => self.expr(value),
            HirStmt::If {
                arms, else_body, ..
            } => {
                for (cond, body) in arms {
                    self.expr(cond);
                    self.stmts(body);
                }
                if let Some(b) = else_body {
                    self.stmts(b);
                }
            }
            HirStmt::Match {
                scrutinee, arms, ..
            } => {
                self.expr(scrutinee);
                let scrut = self.types.of(scrutinee.span);
                for arm in arms {
                    match arm {
                        // A payload is judged by the matched value's type. Its
                        // uses alone are not evidence: when the scrutinee is not
                        // a known option/result, the checker binds the payload
                        // to a fresh variable that a use like `str.from_int(err)`
                        // can pin to Int while the value is a string.
                        HirMatchArm::Ok { name, body } => {
                            let ty = match scrut {
                                Some(Type::Option(t) | Type::Result { ok: t, .. }) => {
                                    Some((**t).clone())
                                }
                                _ => None,
                            };
                            self.note(name, ty);
                            self.stmts(body);
                        }
                        HirMatchArm::Err { name, body } => {
                            let ty = match scrut {
                                Some(Type::Result { err, .. }) => Some((**err).clone()),
                                _ => None,
                            };
                            self.note(name, ty);
                            self.stmts(body);
                        }
                        HirMatchArm::Default { body } | HirMatchArm::Type { body, .. } => {
                            self.stmts(body)
                        }
                        HirMatchArm::Values { pats, body } => {
                            for p in pats {
                                self.expr(p);
                            }
                            self.stmts(body);
                        }
                    }
                }
            }
            HirStmt::Loop { kind, body, .. } => {
                match kind {
                    HirLoopKind::Infinite => {}
                    HirLoopKind::While(c) => self.expr(c),
                    HirLoopKind::For { item, iter } => {
                        let ty = match self.types.of(iter.span) {
                            Some(Type::Range) => Some(Type::Int),
                            Some(Type::List(elem)) => Some((**elem).clone()),
                            _ => None,
                        };
                        self.note(item, ty);
                        self.expr(iter);
                    }
                }
                self.stmts(body);
            }
            HirStmt::TaskSpawn { bind, .. } => self.opaque(bind.as_deref()),
            HirStmt::TaskSpawnFn { args, bind, .. } => {
                for a in args {
                    self.expr(a);
                }
                self.opaque(bind.as_deref());
            }
            HirStmt::TaskJoin { handle, bind, .. } => {
                if let Some(h) = handle {
                    self.expr(h);
                }
                self.opaque(bind.as_deref());
            }
            HirStmt::EffectBlock { bind, body, .. } => {
                self.stmts(body);
                self.opaque(bind.as_deref());
            }
            HirStmt::Expr(e) => self.expr(e),
            HirStmt::Break { .. } | HirStmt::Continue { .. } | HirStmt::Unsupported { .. } => {}
        }
    }

    /// Task and effect-block binds: their checker types are placeholders, so
    /// they always keep ownership ops.
    fn opaque(&mut self, bind: Option<&str>) {
        if let Some(name) = bind {
            self.note(name, None);
        }
    }

    fn expr(&mut self, e: &HirExpr) {
        match &e.kind {
            HirExprKind::Name(n) => {
                if let (Some(d), Some(qualified)) = (
                    self.types.resolution.at(e.span),
                    self.types.region_type(e.span),
                ) {
                    // A task spawn argument keeps its capture's span, which defines
                    // the task's parameter; the value read is the parent's binding.
                    let d = d
                        .captured
                        .and_then(|p| self.types.resolution.definition(p))
                        .filter(|p| p.local_name() == *n)
                        .unwrap_or(d);
                    let lifetime = match qualified.lifetime {
                        Lifetime::Plain => Lifetime::Plain,
                        _ if d.parameter => Lifetime::Borrowed(d.id),
                        _ => Lifetime::Scope(d.region),
                    };
                    self.note_place(n, d.id, lifetime);
                }
                self.note(n, self.type_at(e));
            }
            HirExprKind::Unary { expr, .. }
            | HirExprKind::WidthCast { expr, .. }
            | HirExprKind::Group(expr) => self.expr(expr),
            HirExprKind::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            HirExprKind::Range { start, end } => {
                self.expr(start);
                self.expr(end);
            }
            HirExprKind::Call { args, .. } | HirExprKind::ModuleCall { args, .. } => {
                for a in args {
                    self.expr(a);
                }
            }
            HirExprKind::CallValue { callee, args } => {
                self.expr(callee);
                for a in args {
                    self.expr(a);
                }
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                self.expr(receiver);
                for a in args {
                    self.expr(a);
                }
            }
            HirExprKind::Field { base, .. } => self.expr(base),
            HirExprKind::StructLit { fields, .. } => {
                for (_, v) in fields {
                    self.expr(v);
                }
            }
            HirExprKind::List(xs) => {
                for x in xs {
                    self.expr(x);
                }
            }
            HirExprKind::Index { base, index } => {
                self.expr(base);
                self.expr(index);
            }
            HirExprKind::Int { .. }
            | HirExprKind::Float { .. }
            | HirExprKind::Bool(_)
            | HirExprKind::StringLit { .. }
            | HirExprKind::BytesLit { .. }
            | HirExprKind::Duration { .. }
            | HirExprKind::LocatorLit { .. }
            | HirExprKind::FnRef { .. }
            | HirExprKind::ModuleField { .. }
            | HirExprKind::Unsupported { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_parser::parse;
    use echo_source::SourceMap;

    /// Facts for the last function body in `src`.
    fn facts(src: &str) -> BodyTypes {
        let mut map = SourceMap::new();
        let id = map.add("t.echo", src);
        let file = parse(map.get(id).unwrap()).file.expect("ast");
        let (_, types) = echo_semantics::check_file_typed(&file, &[]);
        let hir = echo_hir::lower_file(&file, &HashSet::new(), &types.resolution);
        let body = hir.bodies.last().expect("a body");
        BodyTypes::of_body(&body.body, &types)
    }

    fn facts_of(src: &str, symbol: &str) -> BodyTypes {
        let mut map = SourceMap::new();
        let id = map.add("t.echo", src);
        let file = parse(map.get(id).unwrap()).file.expect("ast");
        let (_, types) = echo_semantics::check_file_typed(&file, &[]);
        let hir = echo_hir::lower_file(&file, &HashSet::new(), &types.resolution);
        let body = hir
            .bodies
            .iter()
            .find(|b| b.symbol == symbol)
            .expect(symbol);
        BodyTypes::of_body(&body.body, &types)
    }

    /// A spawn argument keeps its capture's span, which defines the task's
    /// parameter. Reading it must not make the parent's binding a borrowed
    /// place: that owned the value at the root, so a loop that spawned tasks
    /// kept every iteration's capture alive (97 MB instead of 4 MB).
    #[test]
    fn task_capture_keeps_the_parent_place() {
        let f = facts_of(
            "$ f = (n) {\n    ~ i = 0\n    * i < n {\n        $ row = [i, 1]\n        + t = () [row] {\n            ^ row[0]\n        }\n        - v = t\n        ~ i = i + 1\n    }\n    ^ 0\n}\n",
            "f",
        );
        assert!(
            matches!(f.places.get("row"), Some(Place::Local(..))),
            "captured loop binding stays in its loop region: {:?}",
            f.places.get("row")
        );
    }

    #[test]
    fn int_loop_names_are_scalar() {
        let f = facts(
            "$ fib = (n) {\n    ~ a = 0\n    ~ b = 1\n    ~ i = 2\n    * i <= n {\n        ~ t = a + b\n        ~ a = b\n        ~ b = t\n        ~ i = i + 1\n    }\n    ^ b\n}\n",
        );
        for n in ["a", "b", "i", "t", "n"] {
            assert!(f.is_scalar(n), "{n} should be scalar");
        }
        assert!(f.returns_scalar());
    }

    #[test]
    fn handles_floats_and_unknowns_are_not_scalar() {
        let f = facts(
            "$ g = (x) {\n    $ s = \"hi\"\n    $ xs = [1, 2]\n    $ r = 1.5\n    $ k = 3\n    ^ s\n}\n",
        );
        assert!(!f.is_scalar("s"), "string is a handle");
        assert!(!f.is_scalar("xs"), "list is a handle");
        assert!(!f.is_scalar("r"), "floats may be boxed");
        assert!(!f.is_scalar("x"), "an unused param has no evidence");
        assert!(f.is_scalar("k"));
        assert!(!f.returns_scalar());
        assert_eq!(f.float_repr("r"), Some(MirRepr::Float64));
        assert_eq!(f.float_repr("k"), None);
        assert_eq!(f.float_repr("x"), None);
    }

    /// A parameter used with a float is a float, even though its first use is
    /// `a + b` with both sides unknown.
    #[test]
    fn float_params_are_known() {
        let f = facts("$ mid = (a, b) {\n    ^ (a + b) / 2.0\n}\n");
        assert_eq!(f.float_repr("a"), Some(MirRepr::Float64));
        assert_eq!(f.float_repr("b"), Some(MirRepr::Float64));
        assert!(!f.is_scalar("a"));
    }

    #[test]
    fn for_in_item_follows_the_list_element() {
        let f = facts(
            "$ h = () {\n    ~ sum = 0\n    * v : [1, 2, 3] {\n        ~ sum = sum + v\n    }\n    * w : [\"a\"] {\n        ~ sum = sum + 1\n    }\n    ^ sum\n}\n",
        );
        assert!(f.is_scalar("v"));
        assert!(!f.is_scalar("w"));
        assert!(f.is_scalar("sum"));
    }

    /// `examples/algos/factorial.echo` shape: the error payload is a string, but
    /// a use pins the checker's fresh payload variable to Int. Use sites alone
    /// must not make it scalar.
    #[test]
    fn payload_used_as_int_is_not_scalar() {
        // Recursive: while `r` is being inferred its own result type is still
        // open, so the payload starts as an unrelated fresh variable.
        let f = facts(
            "$ r = (n) {\n    ? n < 0 {\n        ! \"negative\"\n    }\n    ? n == 0 {\n        ^ 0\n    }\n    ~ t = 0\n    | r(n - 1) {\n        $ v {\n            ~ t = v\n        }\n        ! err {\n            ~ t = err + 1\n        }\n    }\n    ^ t\n}\n",
        );
        assert!(!f.is_scalar("err"), "string payload judged by its uses");
    }

    /// The point of these facts: a loop over integers gets no runtime scope
    /// operations at all (fib's loop paid two runtime calls per iteration).
    #[test]
    fn int_loop_gets_no_scope_ops() {
        use crate::{MirExpr, MirStmt, inject_lifetime};
        let types = BodyTypes {
            places: HashMap::new(),
            scalar_names: ["i", "n"].map(String::from).into(),
            scalar_return: true,
            float_names: HashMap::new(),
            name_types: HashMap::new(),
            seen: HashSet::new(),
        };
        let body = vec![
            MirStmt::Set {
                name: "i".into(),
                value: MirExpr::ConstI64(0),
                span: None,
            },
            MirStmt::Loop {
                cond: Some(MirExpr::Name("n".into())),
                body: vec![MirStmt::Set {
                    name: "i".into(),
                    value: MirExpr::Name("n".into()),
                    span: None,
                }],
            },
            MirStmt::ReturnOk(MirExpr::Name("i".into()), None),
        ];
        let injected = inject_lifetime(body.clone(), &types);
        let out = format!("{injected:?}");
        assert!(
            !out.contains("Scope"),
            "scalar-only body got scope ops: {out}"
        );
        // Nor does the CFG gain any, with a method-style fall-off return.
        let cfg = crate::structured_to_cfg_with_fallthrough(
            &injected,
            crate::MirRetShape::Plain,
            MirExpr::Name("i".into()),
        );
        let ops = format!("{:?}", cfg.blocks);
        assert!(!ops.contains("Scope"), "CFG of a scope-free body: {ops}");
        // Without facts the same body keeps the conservative ops.
        let out = format!("{:?}", inject_lifetime(body, &BodyTypes::default()));
        assert!(out.contains("Scope"), "unknown names must keep ops: {out}");
    }
    #[test]
    fn sibling_slots_keep_independent_types_and_return_destination() {
        let f = facts(
            "$ f = (n) {\n    ~ out = [0]\n    ? n == 0 {\n        $ x = 1\n        ~ out = [x]\n    }\n    ? n == 1 {\n        $ x = [2]\n        ~ out = x\n    }\n    ^ out\n}\n",
        );
        assert!(f.is_scalar("x"));
        let sibling = f.seen.iter().find(|name| name.starts_with("x.")).unwrap();
        assert!(!f.is_scalar(sibling));
        let Place::Local(outer, _) = f.places["out"] else {
            panic!("missing outer region")
        };
        let Place::Local(inner, _) = f.places[sibling] else {
            panic!("missing local region")
        };
        assert_ne!(outer, inner);
        assert!(!f.returns_scalar());
    }
}
