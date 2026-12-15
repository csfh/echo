//! Temporaries own their allocation (ADR 0016, `docs/memory.md` § Temporaries).
//!
//! The lifetime pass registers a fresh value where a binding, a return or a
//! store takes it. A value built in a *borrowed* position (a call or prim
//! argument, an operator operand, a branch condition) had no owner, so no
//! frame ever freed it: `str.len("abc")` in a loop leaked one string per
//! iteration. This pass moves such a temporary into its own SSA name right
//! before the op that uses it and registers it in the frame current there,
//! whose exit frees it. The callee only borrows it. A callee that keeps it is
//! covered like any registered value: the store barrier moves what a container
//! stores, the bounded return hands a returned value to the caller, and task
//! pins hold what a task captures.
//!
//! Only pure temporaries move: literals, and lists, structs and ranges built
//! from constants, scalar names and literals. Moving them ahead of the op's
//! other sub-expressions cannot change what the program computes: a name
//! cannot be rebound inside an expression. A container over a name's heap value
//! stays unowned: registering it would adopt that value into this frame, which
//! frees it while its real holder still reads it (see [`Hoist::pure_part`]). An interpolation does read the values it
//! formats, so one that formats anything but a scalar, string, bytes or locator
//! moves only when nothing with an effect (a call) ran before it in the op.
//! Function values stay where they are: a native may keep one past the call.
//!
//! ABI boxing (repr pass) already moved most call arguments into their own
//! `__box` temp (`BoxValue` of a float, or of a literal's `StringRef`,
//! `ListRef`, …). A box temp read once, in a borrowed position, is registered
//! in place when it holds a float or a pure temporary. Floats codegen boxes
//! implicitly (outside a `BoxValue`) have no owner yet.

use std::collections::{HashMap, HashSet};

use crate::cfg::{MirCfg, MirOp, Terminator};
use crate::repr::{MirRepr, infer_expr};
use crate::{CallTarget, MirExpr, StrPart};

/// Hoist and register pure temporaries in borrowed positions (see module docs).
pub(crate) fn own_temporaries(mut cfg: MirCfg, reprs: &mut HashMap<String, MirRepr>) -> MirCfg {
    let uses = use_counts(&cfg);
    let boxes = box_temps(&cfg, reprs);
    let mut next = 0u32;
    for b in &mut cfg.blocks {
        let ops = std::mem::take(&mut b.ops);
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            let mut h = Hoist::new(reprs, &uses, &boxes, &mut next);
            let op = h.op(op);
            out.append(&mut h.pre);
            out.push(op);
        }
        let mut h = Hoist::new(reprs, &uses, &boxes, &mut next);
        let term = h.term(std::mem::replace(&mut b.term, Terminator::Unreachable));
        out.append(&mut h.pre);
        b.ops = out;
        b.term = term;
    }
    cfg
}

struct Hoist<'a> {
    reprs: &'a mut HashMap<String, MirRepr>,
    uses: &'a HashMap<String, usize>,
    /// `BoxValue` temps that hold a fresh allocation (see [`box_temps`]).
    boxes: &'a HashSet<String>,
    next: &'a mut u32,
    /// Ops to run before the rewritten op: each temp's `Set` and its register.
    pre: Vec<MirOp>,
    /// Something with an effect (a call) already ran in this op.
    effect: bool,
}

impl<'a> Hoist<'a> {
    fn new(
        reprs: &'a mut HashMap<String, MirRepr>,
        uses: &'a HashMap<String, usize>,
        boxes: &'a HashSet<String>,
        next: &'a mut u32,
    ) -> Self {
        Self {
            reprs,
            uses,
            boxes,
            next,
            pre: Vec::new(),
            effect: false,
        }
    }

    fn op(&mut self, op: MirOp) -> MirOp {
        match op {
            MirOp::Set { name, value, span } => MirOp::Set {
                name,
                value: self.owned(value),
                span,
            },
            MirOp::Eval(e) => MirOp::Eval(self.owned(e)),
            MirOp::FieldSet { base, field, value } => {
                let base = self.owned(base);
                MirOp::FieldSet {
                    base,
                    field,
                    value: self.owned(value),
                }
            }
            MirOp::IndexSet { base, index, value } => {
                let base = self.owned(base);
                let index = self.owned(index);
                MirOp::IndexSet {
                    base,
                    index,
                    value: self.owned(value),
                }
            }
            MirOp::ListPush { base, value } => {
                let base = self.owned(base);
                MirOp::ListPush {
                    base,
                    value: self.owned(value),
                }
            }
            MirOp::TaskSpawnFn {
                module_path,
                fn_symbol,
                args,
                bind,
            } => MirOp::TaskSpawnFn {
                module_path,
                fn_symbol,
                // Task arguments are pinned for the task's life: owned, not borrowed.
                args: args.into_iter().map(|a| self.owned(a)).collect(),
                bind,
            },
            other => other,
        }
    }

    fn term(&mut self, term: Terminator) -> Terminator {
        match term {
            Terminator::Branch {
                cond,
                then_bb,
                else_bb,
            } => Terminator::Branch {
                cond: self.borrowed(cond),
                then_bb,
                else_bb,
            },
            Terminator::MatchTagged {
                scrutinee,
                ok_bb,
                err_bb,
            } => Terminator::MatchTagged {
                scrutinee: self.owned(scrutinee),
                ok_bb,
                err_bb,
            },
            Terminator::ReturnOk(e, span) => Terminator::ReturnOk(self.owned(e), span),
            Terminator::ReturnErr(e) => Terminator::ReturnErr(self.owned(e)),
            other => other,
        }
    }

    /// `e` sits where its value is taken (bound, stored, returned): leave the
    /// value itself alone, rewrite what it evaluates inside.
    fn owned(&mut self, e: MirExpr) -> MirExpr {
        self.walk(e)
    }

    /// `e` is only read by its consumer.
    fn borrowed(&mut self, e: MirExpr) -> MirExpr {
        if self.is_pure_temp(&e) {
            return self.hoist(e);
        }
        if let MirExpr::Name(n) = &e
            && self.boxes.contains(n)
            && self.uses.get(n) == Some(&1)
        {
            self.pre.push(MirOp::ScopeRegister {
                value: e.clone(),
                temp: true,
            });
            return e;
        }
        self.walk(e)
    }

    fn walk(&mut self, e: MirExpr) -> MirExpr {
        match e {
            MirExpr::Call { target, args, ret } => {
                let target = match target {
                    CallTarget::Indirect { callee } => CallTarget::Indirect {
                        callee: Box::new(self.owned(*callee)),
                    },
                    other => other,
                };
                let args = args.into_iter().map(|a| self.borrowed(a)).collect();
                self.effect = true;
                MirExpr::Call { target, args, ret }
            }
            MirExpr::PrimCall { prim, args } => MirExpr::PrimCall {
                prim,
                args: args.into_iter().map(|a| self.borrowed(a)).collect(),
            },
            MirExpr::Binary { op, left, right } => {
                let left = self.borrowed(*left);
                MirExpr::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(self.borrowed(*right)),
                }
            }
            MirExpr::Unary { op, expr } => MirExpr::Unary {
                op,
                expr: Box::new(self.borrowed(*expr)),
            },
            MirExpr::ListLit(items) => {
                MirExpr::ListLit(items.into_iter().map(|x| self.owned(x)).collect())
            }
            MirExpr::StructLit { type_name, fields } => MirExpr::StructLit {
                type_name,
                fields: fields
                    .into_iter()
                    .map(|(k, v)| (k, self.owned(v)))
                    .collect(),
            },
            MirExpr::Range { start, end } => {
                let start = self.owned(*start);
                MirExpr::Range {
                    start: Box::new(start),
                    end: Box::new(self.owned(*end)),
                }
            }
            MirExpr::Index { base, index } => {
                let base = self.owned(*base);
                MirExpr::Index {
                    base: Box::new(base),
                    index: Box::new(self.owned(*index)),
                }
            }
            MirExpr::FieldGet { base, field } => MirExpr::FieldGet {
                base: Box::new(self.owned(*base)),
                field,
            },
            MirExpr::Cast { to, expr } => MirExpr::Cast {
                to,
                expr: Box::new(self.owned(*expr)),
            },
            MirExpr::StructTypeIs { value, type_name } => MirExpr::StructTypeIs {
                value: Box::new(self.owned(*value)),
                type_name,
            },
            MirExpr::BoxValue { value, from } => MirExpr::BoxValue {
                value: Box::new(self.owned(*value)),
                from,
            },
            MirExpr::UnboxValue { value, to } => MirExpr::UnboxValue {
                value: Box::new(self.owned(*value)),
                to,
            },
            leaf => leaf,
        }
    }

    fn hoist(&mut self, e: MirExpr) -> MirExpr {
        let name = format!("__tmp{}", *self.next);
        *self.next += 1;
        self.reprs.insert(name.clone(), infer_expr(&e, self.reprs));
        self.pre.push(MirOp::Set {
            name: name.clone(),
            value: e,
            span: None,
        });
        self.pre.push(MirOp::ScopeRegister {
            value: MirExpr::Name(name.clone()),
            temp: true,
        });
        MirExpr::Name(name)
    }

    /// A fresh allocation whose construction has no effect and reads nothing
    /// an earlier effect in this op could have changed.
    fn is_pure_temp(&self, e: &MirExpr) -> bool {
        match e {
            MirExpr::StringLit { .. } | MirExpr::BytesLit { .. } | MirExpr::LocatorLit { .. } => {
                true
            }
            MirExpr::StringInterp { parts }
            | MirExpr::BytesInterp { parts }
            | MirExpr::LocatorInterp { parts } => self.pure_interp(parts),
            MirExpr::ListLit(items) => items.iter().all(|x| self.pure_part(x)),
            MirExpr::StructLit { fields, .. } => fields.iter().all(|(_, v)| self.pure_part(v)),
            MirExpr::Range { start, end } => is_leaf(start) && is_leaf(end),
            _ => false,
        }
    }

    /// An element of a pure list or struct literal.
    ///
    /// Registering the container adopts every unowned value it holds, so a part
    /// that is an existing heap value (a name) would move into this frame and be
    /// freed with it while its real holder still reads it. Parts are therefore
    /// scalars or fresh literals only; `g([a, b])` over handles stays unowned.
    fn pure_part(&self, e: &MirExpr) -> bool {
        scalar_or_box(e, self.reprs) || self.is_pure_temp(e)
    }

    fn pure_interp(&self, parts: &[StrPart]) -> bool {
        !self.effect
            || parts.iter().all(|p| match p {
                StrPart::Lit(_) => true,
                StrPart::Name(n) => {
                    let r = self.reprs.get(n).copied().unwrap_or_default();
                    r.is_native_scalar()
                        || matches!(
                            r,
                            MirRepr::StringRef | MirRepr::BytesRef | MirRepr::LocatorRef
                        )
                }
            })
    }
}

fn is_leaf(e: &MirExpr) -> bool {
    matches!(
        e,
        MirExpr::Name(_)
            | MirExpr::ConstI64(_)
            | MirExpr::ConstI32(_)
            | MirExpr::ConstInt { .. }
            | MirExpr::ConstBool(_)
            | MirExpr::ConstF64(_)
            | MirExpr::ConstF32(_)
            | MirExpr::ConstDuration(_)
    )
}

/// SSA names defined as a box of a fresh allocation: a float, or a literal
/// that ABI boxing moved out of its op (`__box = BoxValue("abc", StringRef)`).
fn box_temps(cfg: &MirCfg, reprs: &HashMap<String, MirRepr>) -> HashSet<String> {
    let mut out = HashSet::new();
    for b in &cfg.blocks {
        for op in &b.ops {
            if let MirOp::Set {
                name,
                value: MirExpr::BoxValue { value, from },
                ..
            } = op
                && (matches!(from, MirRepr::Float64 | MirRepr::Float32)
                    || is_fresh_literal(value, reprs))
            {
                out.insert(name.clone());
            }
        }
    }
    out
}

/// A literal that allocates and holds only scalars and fresh literals (see
/// [`Hoist::pure_part`] for why it may not hold a name's heap value).
fn is_fresh_literal(e: &MirExpr, reprs: &HashMap<String, MirRepr>) -> bool {
    match e {
        MirExpr::StringLit { .. }
        | MirExpr::BytesLit { .. }
        | MirExpr::LocatorLit { .. }
        | MirExpr::StringInterp { .. }
        | MirExpr::BytesInterp { .. }
        | MirExpr::LocatorInterp { .. } => true,
        MirExpr::Range { start, end } => is_leaf(start) && is_leaf(end),
        MirExpr::ListLit(items) => items
            .iter()
            .all(|x| scalar_or_box(x, reprs) || is_fresh_literal(x, reprs)),
        MirExpr::StructLit { fields, .. } => fields
            .iter()
            .all(|(_, v)| scalar_or_box(v, reprs) || is_fresh_literal(v, reprs)),
        _ => false,
    }
}

/// A constant, a name holding a native scalar, or a box of one: nothing a
/// container could adopt from somewhere else.
fn scalar_or_box(e: &MirExpr, reprs: &HashMap<String, MirRepr>) -> bool {
    let scalar = |e: &MirExpr| match e {
        MirExpr::Name(n) => reprs.get(n).is_some_and(|r| r.is_native_scalar()),
        other => is_leaf(other),
    };
    match e {
        MirExpr::BoxValue { value, from } => from.is_native_scalar() && scalar(value),
        other => scalar(other),
    }
}

/// How many times each name is read anywhere in the function (φ inputs included).
fn use_counts(cfg: &MirCfg) -> HashMap<String, usize> {
    let mut n = HashMap::new();
    let mut count = |e: &MirExpr| count_expr(e, &mut n);
    for b in &cfg.blocks {
        for op in &b.ops {
            match op {
                MirOp::Phi { incomings, .. } => {
                    for (_, name) in incomings {
                        count(&MirExpr::Name(name.clone()));
                    }
                }
                MirOp::Set { value, .. }
                | MirOp::Eval(value)
                | MirOp::ScopeRegister { value, .. }
                | MirOp::ScopePromote { value, .. }
                | MirOp::ScopeDisown { value }
                | MirOp::ScopeRelease { value } => count(value),
                MirOp::FieldSet { base, value, .. } | MirOp::ListPush { base, value } => {
                    count(base);
                    count(value);
                }
                MirOp::IndexSet { base, index, value } => {
                    count(base);
                    count(index);
                    count(value);
                }
                MirOp::TaskSpawnFn { args, .. } => args.iter().for_each(&mut count),
                MirOp::TaskJoin { handle, .. } => handle.iter().for_each(&mut count),
                MirOp::MatchPayload { .. }
                | MirOp::TaskSpawn { .. }
                | MirOp::ScopeEnter { .. }
                | MirOp::ScopeExit { .. } => {}
            }
        }
        match &b.term {
            Terminator::Branch { cond: e, .. }
            | Terminator::MatchTagged { scrutinee: e, .. }
            | Terminator::ReturnOk(e, _)
            | Terminator::ReturnErr(e) => count(e),
            Terminator::Goto(_) | Terminator::ReturnNone | Terminator::Unreachable => {}
        }
    }
    n
}

fn count_expr(e: &MirExpr, n: &mut HashMap<String, usize>) {
    let mut name = |s: &str| *n.entry(s.to_string()).or_insert(0) += 1;
    match e {
        MirExpr::Name(s) => name(s),
        MirExpr::StringInterp { parts }
        | MirExpr::BytesInterp { parts }
        | MirExpr::LocatorInterp { parts } => {
            for p in parts {
                if let StrPart::Name(s) = p {
                    name(s);
                }
            }
        }
        MirExpr::Call { target, args, .. } => {
            if let CallTarget::Indirect { callee } = target {
                count_expr(callee, n);
            }
            args.iter().for_each(|a| count_expr(a, n));
        }
        MirExpr::PrimCall { args, .. } | MirExpr::ListLit(args) => {
            args.iter().for_each(|a| count_expr(a, n));
        }
        MirExpr::StructLit { fields, .. } => fields.iter().for_each(|(_, v)| count_expr(v, n)),
        MirExpr::Binary { left, right, .. }
        | MirExpr::Range {
            start: left,
            end: right,
        }
        | MirExpr::Index {
            base: left,
            index: right,
        } => {
            count_expr(left, n);
            count_expr(right, n);
        }
        MirExpr::Unary { expr, .. }
        | MirExpr::Cast { expr, .. }
        | MirExpr::FieldGet { base: expr, .. }
        | MirExpr::StructTypeIs { value: expr, .. }
        | MirExpr::BoxValue { value: expr, .. }
        | MirExpr::UnboxValue { value: expr, .. } => count_expr(expr, n),
        MirExpr::ConstI64(_)
        | MirExpr::ConstI32(_)
        | MirExpr::ConstInt { .. }
        | MirExpr::ConstBool(_)
        | MirExpr::ConstF64(_)
        | MirExpr::ConstF32(_)
        | MirExpr::ConstDuration(_)
        | MirExpr::StringLit { .. }
        | MirExpr::BytesLit { .. }
        | MirExpr::LocatorLit { .. }
        | MirExpr::FnValue { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use crate::cfg::{MirCfg, MirOp};
    use crate::{MirExpr, StrPart};

    fn cfg_of(src: &str, func: &str) -> MirCfg {
        let lowered = crate::tests::lower_checked(src);
        assert_eq!(lowered.diagnostics.error_count(), 0);
        lowered
            .program
            .functions
            .into_iter()
            .find(|f| f.name == func)
            .unwrap_or_else(|| panic!("no fn {func}"))
            .cfg
    }

    /// Names registered in `cfg`, each with the value its `Set` gave it (box peeled).
    fn registered(cfg: &MirCfg) -> Vec<MirExpr> {
        let sets: std::collections::HashMap<&str, &MirExpr> = cfg
            .blocks
            .iter()
            .flat_map(|b| &b.ops)
            .filter_map(|op| match op {
                MirOp::Set { name, value, .. } => Some((name.as_str(), value)),
                _ => None,
            })
            .collect();
        cfg.blocks
            .iter()
            .flat_map(|b| &b.ops)
            .filter_map(|op| match op {
                MirOp::ScopeRegister {
                    value: MirExpr::Name(n),
                    ..
                } => sets.get(n.as_str()).map(|v| match v {
                    MirExpr::BoxValue { value, .. } => (**value).clone(),
                    other => (*other).clone(),
                }),
                _ => None,
            })
            .collect()
    }

    fn has_string(regs: &[MirExpr], text: &[u8]) -> bool {
        regs.iter()
            .any(|e| matches!(e, MirExpr::StringLit { bytes } if bytes == text))
    }

    const G: &str = "$ g = (v) {\n    ^ 1\n}\n$ h = (a, b) {\n    ^ 1\n}\n";

    #[test]
    fn a_literal_call_argument_is_owned_by_the_calling_frame() {
        let cfg = cfg_of(&format!("{G}$ f = () {{\n    ^ g(\"abc\")\n}}\n"), "f");
        assert!(has_string(&registered(&cfg), b"abc"), "{cfg:#?}");
    }

    #[test]
    fn a_literal_argument_of_a_nested_call_is_owned() {
        let cfg = cfg_of(
            &format!("{G}$ f = () {{\n    ^ g(h(1, \"abc\"))\n}}\n"),
            "f",
        );
        assert!(has_string(&registered(&cfg), b"abc"), "{cfg:#?}");
    }

    #[test]
    fn a_compared_literal_is_owned() {
        let cfg = cfg_of(
            "$ f = (s) {\n    ? s == \"abc\" {\n        ^ 1\n    }\n    ^ 0\n}\n",
            "f",
        );
        assert!(has_string(&registered(&cfg), b"abc"), "{cfg:#?}");
    }

    #[test]
    fn a_boxed_float_argument_is_owned() {
        let cfg = cfg_of(&format!("{G}$ f = () {{\n    ^ g(1.5)\n}}\n"), "f");
        assert!(
            registered(&cfg)
                .iter()
                .any(|e| matches!(e, MirExpr::ConstF64(x) if *x == 1.5)),
            "{cfg:#?}"
        );
    }

    #[test]
    fn a_list_literal_argument_is_owned() {
        let cfg = cfg_of(&format!("{G}$ f = () {{\n    ^ g([1, 2])\n}}\n"), "f");
        assert!(
            registered(&cfg)
                .iter()
                .any(|e| matches!(e, MirExpr::ListLit(xs) if xs.len() == 2)),
            "{cfg:#?}"
        );
    }

    /// Registering a list adopts the unowned values it holds; a name's heap value
    /// belongs to someone else, so a list over one is left alone.
    #[test]
    fn a_list_over_a_named_handle_is_not_owned() {
        let cfg = cfg_of(&format!("{G}$ f = (a) {{\n    ^ g([a, \"x\"])\n}}\n"), "f");
        assert!(
            !registered(&cfg)
                .iter()
                .any(|e| matches!(e, MirExpr::ListLit(_))),
            "{cfg:#?}"
        );
    }

    /// The bound value is registered by the lifetime pass; this pass adds nothing.
    #[test]
    fn a_bound_literal_is_registered_once() {
        let cfg = cfg_of("$ f = () {\n    $ s = \"abc\"\n    ^ 0\n}\n", "f");
        let regs = registered(&cfg);
        assert_eq!(
            regs.iter()
                .filter(|e| matches!(e, MirExpr::StringLit { .. }))
                .count(),
            1,
            "{cfg:#?}"
        );
    }

    /// A temporary is registered as one (the runtime hands it back to no owner
    /// if a callee stores it into an unowned container); a bound literal is not.
    #[test]
    fn temporaries_are_registered_as_temporaries() {
        let cfg = cfg_of(
            &format!("{G}$ f = () {{\n    $ s = \"bound\"\n    ^ g(\"arg\")\n}}\n"),
            "f",
        );
        let sets: std::collections::HashMap<&str, &MirExpr> = cfg
            .blocks
            .iter()
            .flat_map(|b| &b.ops)
            .filter_map(|op| match op {
                MirOp::Set { name, value, .. } => Some((name.as_str(), value)),
                _ => None,
            })
            .collect();
        let flag = |text: &[u8]| {
            cfg.blocks
                .iter()
                .flat_map(|b| &b.ops)
                .find_map(|op| match op {
                    MirOp::ScopeRegister {
                        value: MirExpr::Name(n),
                        temp,
                    } => match sets.get(n.as_str()).map(|v| match v {
                        MirExpr::BoxValue { value, .. } => &**value,
                        other => *other,
                    }) {
                        Some(MirExpr::StringLit { bytes }) if bytes == text => Some(*temp),
                        _ => None,
                    },
                    _ => None,
                })
        };
        assert_eq!(flag(b"arg"), Some(true), "{cfg:#?}");
        assert_eq!(flag(b"bound"), Some(false), "{cfg:#?}");
    }

    /// An interpolation that formats a reference stays after a call that runs
    /// before it in the same op (the call may change what it formats).
    #[test]
    fn an_interpolation_after_a_call_stays_in_place() {
        let cfg = cfg_of(
            &format!("{G}$ f = (s) {{\n    ^ g(h(g(s), \"<{{s}}>\"))\n}}\n"),
            "f",
        );
        let hoisted = cfg.blocks.iter().flat_map(|b| &b.ops).any(|op| {
            matches!(op, MirOp::Set { name, value: MirExpr::StringInterp { parts }, .. }
                if name.starts_with("__tmp")
                    && parts.iter().any(|p| matches!(p, StrPart::Name(_))))
        });
        assert!(!hoisted, "{cfg:#?}");
    }
}
