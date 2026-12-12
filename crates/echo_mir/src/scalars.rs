//! Which names in one body only ever hold integers or booleans, read from the
//! checker's [`TypeTable`].
//!
//! Such values are plain machine words, never heap handles, so the lifetime
//! pass gives them no scope operations at all. Echo has no shadowing, so a name
//! is one variable per body. A name counts as scalar only when every value bound
//! to it and every use of it is typed scalar; missing or open types mean "maybe
//! a handle", which keeps the old conservative ownership ops.
//!
//! Floats are not scalars here: today a float can travel boxed as a heap handle.

use std::collections::{HashMap, HashSet};

use echo_hir::{HirExpr, HirExprKind, HirLoopKind, HirMatchArm, HirStmt};
use echo_semantics::{Type, TypeTable};

/// Scalar facts for one body, consumed by [`crate::inject_lifetime`].
#[derive(Debug, Clone, Default)]
pub struct BodyTypes {
    scalar_names: HashSet<String>,
    /// Every valued `^` returns a scalar.
    scalar_return: bool,
}

impl BodyTypes {
    /// True when `name` never holds a heap handle in this body.
    #[must_use]
    pub fn is_scalar(&self, name: &str) -> bool {
        self.scalar_names.contains(name)
    }

    /// True when every value this body returns with `^` is a scalar.
    #[must_use]
    pub fn returns_scalar(&self) -> bool {
        self.scalar_return
    }

    /// Facts from the checker's types for `body`.
    #[must_use]
    pub fn of_body(body: &[HirStmt], types: &TypeTable) -> Self {
        let mut w = Walk {
            types,
            names: HashMap::new(),
            returns: Evidence::default(),
        };
        w.stmts(body);
        Self {
            scalar_names: w
                .names
                .into_iter()
                .filter(|(_, e)| e.is_scalar())
                .map(|(n, _)| n)
                .collect(),
            scalar_return: w.returns.is_scalar(),
        }
    }
}

/// Is `t` a value that is never a heap handle?
fn is_scalar_type(t: &Type) -> bool {
    matches!(
        t,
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

#[derive(Debug, Default, Clone, Copy)]
struct Evidence {
    seen: bool,
    all_scalar: bool,
}

impl Evidence {
    fn add(&mut self, scalar: bool) {
        self.all_scalar = if self.seen {
            self.all_scalar && scalar
        } else {
            scalar
        };
        self.seen = true;
    }

    fn is_scalar(self) -> bool {
        self.seen && self.all_scalar
    }
}

struct Walk<'a> {
    types: &'a TypeTable,
    names: HashMap<String, Evidence>,
    returns: Evidence,
}

impl Walk<'_> {
    fn scalar_at(&self, e: &HirExpr) -> bool {
        self.types.of(e.span).is_some_and(is_scalar_type)
    }

    fn note(&mut self, name: &str, scalar: bool) {
        // The receiver is always a struct handle.
        let scalar = scalar && name != echo_hir::RECV_PARAM;
        self.names.entry(name.to_string()).or_default().add(scalar);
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
                    let scalar = self.scalar_at(e);
                    self.note(name, scalar);
                    self.expr(e);
                }
            }
            HirStmt::Assign { name, value, .. } => {
                let scalar = self.scalar_at(value);
                self.note(name, scalar);
                self.expr(value);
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
                    let scalar = self.scalar_at(e);
                    self.returns.add(scalar);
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
                            let scalar = match scrut {
                                Some(Type::Option(t) | Type::Result { ok: t, .. }) => {
                                    is_scalar_type(t)
                                }
                                _ => false,
                            };
                            self.note(name, scalar);
                            self.stmts(body);
                        }
                        HirMatchArm::Err { name, body } => {
                            let scalar = match scrut {
                                Some(Type::Result { err, .. }) => is_scalar_type(err),
                                _ => false,
                            };
                            self.note(name, scalar);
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
                        let scalar = match self.types.of(iter.span) {
                            Some(Type::Range) => true,
                            Some(Type::List(elem)) => is_scalar_type(elem),
                            _ => false,
                        };
                        self.note(item, scalar);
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
            self.note(name, false);
        }
    }

    fn expr(&mut self, e: &HirExpr) {
        match &e.kind {
            HirExprKind::Name(n) => {
                let scalar = self.scalar_at(e);
                self.note(n, scalar);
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
        let hir = echo_hir::lower_file(&file, &HashSet::new());
        let body = hir.bodies.last().expect("a body");
        BodyTypes::of_body(&body.body, &types)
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
            scalar_names: ["i", "n"].map(String::from).into(),
            scalar_return: true,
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
}
