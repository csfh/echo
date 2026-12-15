//! Escape analysis for boxed scalars and temporary allocations.
//!
//! Runs after representation analysis + local simplify and before a final
//! [`crate::simplify_local`]. Classifies SSA values using Echo runtime ABI
//! knowledge and elides redundant scalar `BoxValue`/`UnboxValue` pairs when
//! the box does not escape (`NoEscape`).

use std::collections::HashMap;

use crate::alias;

use crate::cfg::{MirCfg, MirOp, Terminator};
use crate::repr::MirRepr;
use crate::{CallTarget, MirExpr};

/// How far a value may escape its defining region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EscapeClass {
    /// Only local SSA uses; safe to keep native / elide scalar boxing.
    NoEscape,
    /// May be passed to a call that is not proven non-retaining.
    EscapesToCall,
    /// May be stored into heap-managed storage (list/struct/field).
    EscapesToHeap,
    /// May leave the function (return / error return).
    EscapesFromFunction,
    /// Insufficient proof.
    #[default]
    Unknown,
}

impl EscapeClass {
    fn rank(self) -> u8 {
        match self {
            Self::NoEscape => 0,
            Self::EscapesToCall => 1,
            Self::EscapesToHeap => 2,
            Self::EscapesFromFunction => 3,
            Self::Unknown => 4,
        }
    }

    #[must_use]
    pub fn meet(self, other: Self) -> Self {
        if self.rank() >= other.rank() {
            self
        } else {
            other
        }
    }
}

/// Isolated CFG entry point. Calls outside this graph remain opaque.
#[must_use]
pub fn analyze_escapes(
    mut cfg: MirCfg,
    mut reprs: HashMap<String, MirRepr>,
) -> (
    MirCfg,
    HashMap<String, MirRepr>,
    HashMap<String, EscapeClass>,
) {
    let escapes = alias::isolated(&cfg);
    elide_noescape_scalar_boxes(&mut cfg, &escapes, &mut reprs);
    (cfg, reprs, escapes)
}

pub(crate) fn finish_program(functions: Vec<crate::MirFn>) -> Vec<crate::MirFn> {
    let escapes = alias::program(&functions);
    functions
        .into_iter()
        .zip(escapes)
        .map(|(mut f, escapes)| {
            elide_noescape_scalar_boxes(&mut f.cfg, &escapes, &mut f.reprs);
            (f.cfg, f.reprs) = crate::simplify_local(f.cfg, f.reprs);
            f.escapes = escapes;
            f
        })
        .collect()
}

/// Rewrite `Unbox(Name(box), R)` → payload when `box` is NoEscape `BoxValue(_, R)`.
fn elide_noescape_scalar_boxes(
    cfg: &mut MirCfg,
    escapes: &HashMap<String, EscapeClass>,
    reprs: &mut HashMap<String, MirRepr>,
) {
    // Substitution must never re-run a call or a mutable read.
    let mut box_defs: HashMap<String, (MirExpr, MirRepr)> = HashMap::new();
    for b in &cfg.blocks {
        for op in &b.ops {
            if let MirOp::Set {
                name,
                value: MirExpr::BoxValue { value, from },
                ..
            } = op
                && escapes.get(name).copied() == Some(EscapeClass::NoEscape)
                && from.is_native_scalar()
                && crate::simplify::is_pure_conversion_or_copy(value)
            {
                box_defs.insert(name.clone(), ((**value).clone(), *from));
            }
        }
    }
    if box_defs.is_empty() {
        return;
    }

    for b in &mut cfg.blocks {
        for op in &mut b.ops {
            match op {
                MirOp::Set { value, name, .. } => {
                    *value = elide_in_expr(value.clone(), &box_defs);
                    if let Some(r) = infer_after_elide(value) {
                        reprs.insert(name.clone(), r);
                    }
                }
                MirOp::Eval(value) => {
                    *value = elide_in_expr(value.clone(), &box_defs);
                }
                MirOp::FieldSet { base, value, .. } => {
                    *base = elide_in_expr(base.clone(), &box_defs);
                    *value = elide_in_expr(value.clone(), &box_defs);
                }
                MirOp::IndexSet {
                    base, index, value, ..
                } => {
                    *base = elide_in_expr(base.clone(), &box_defs);
                    *index = elide_in_expr(index.clone(), &box_defs);
                    *value = elide_in_expr(value.clone(), &box_defs);
                }
                MirOp::ListPush { base, value, .. } => {
                    *base = elide_in_expr(base.clone(), &box_defs);
                    *value = elide_in_expr(value.clone(), &box_defs);
                }
                _ => {}
            }
        }
        b.term = elide_in_term(b.term.clone(), &box_defs);
    }

    crate::simplify::dce_pure(cfg);
}

fn elide_in_term(term: Terminator, boxes: &HashMap<String, (MirExpr, MirRepr)>) -> Terminator {
    match term {
        Terminator::Branch {
            cond,
            then_bb,
            else_bb,
        } => Terminator::Branch {
            cond: elide_in_expr(cond, boxes),
            then_bb,
            else_bb,
        },
        Terminator::MatchTagged {
            scrutinee,
            ok_bb,
            err_bb,
        } => Terminator::MatchTagged {
            scrutinee: elide_in_expr(scrutinee, boxes),
            ok_bb,
            err_bb,
        },
        Terminator::ReturnOk(e, span) => Terminator::ReturnOk(elide_in_expr(e, boxes), span),
        Terminator::ReturnErr(e) => Terminator::ReturnErr(elide_in_expr(e, boxes)),
        other => other,
    }
}

fn elide_in_expr(e: MirExpr, boxes: &HashMap<String, (MirExpr, MirRepr)>) -> MirExpr {
    match e {
        MirExpr::UnboxValue { value, to } => {
            let value = elide_in_expr(*value, boxes);
            if let MirExpr::Name(n) = &value
                && let Some((inner, from)) = boxes.get(n)
                && *from == to
            {
                return elide_in_expr(inner.clone(), boxes);
            }
            // Unbox(Box(x,R),R) structural
            if let MirExpr::BoxValue { value: inner, from } = &value
                && *from == to
            {
                return elide_in_expr(*inner.clone(), boxes);
            }
            MirExpr::UnboxValue {
                value: Box::new(value),
                to,
            }
        }
        MirExpr::BoxValue { value, from } => MirExpr::BoxValue {
            value: Box::new(elide_in_expr(*value, boxes)),
            from,
        },
        MirExpr::Unary { op, expr } => MirExpr::Unary {
            op,
            expr: Box::new(elide_in_expr(*expr, boxes)),
        },
        MirExpr::Cast { to, expr } => MirExpr::Cast {
            to,
            expr: Box::new(elide_in_expr(*expr, boxes)),
        },
        MirExpr::Binary { op, left, right } => MirExpr::Binary {
            op,
            left: Box::new(elide_in_expr(*left, boxes)),
            right: Box::new(elide_in_expr(*right, boxes)),
        },
        MirExpr::Call { target, args, ret } => {
            let target = match target {
                CallTarget::Indirect { callee } => CallTarget::Indirect {
                    callee: Box::new(elide_in_expr(*callee, boxes)),
                },
                other => other,
            };
            MirExpr::Call {
                target,
                args: args.into_iter().map(|a| elide_in_expr(a, boxes)).collect(),
                ret,
            }
        }
        MirExpr::Range { start, end } => MirExpr::Range {
            start: Box::new(elide_in_expr(*start, boxes)),
            end: Box::new(elide_in_expr(*end, boxes)),
        },
        MirExpr::PrimCall { prim, args } => MirExpr::PrimCall {
            prim,
            args: args.into_iter().map(|a| elide_in_expr(a, boxes)).collect(),
        },
        MirExpr::ListLit(xs) => {
            MirExpr::ListLit(xs.into_iter().map(|x| elide_in_expr(x, boxes)).collect())
        }
        MirExpr::StructLit { type_name, fields } => MirExpr::StructLit {
            type_name,
            fields: fields
                .into_iter()
                .map(|(k, v)| (k, elide_in_expr(v, boxes)))
                .collect(),
        },
        MirExpr::StructTypeIs { value, type_name } => MirExpr::StructTypeIs {
            value: Box::new(elide_in_expr(*value, boxes)),
            type_name,
        },
        MirExpr::Index { base, index } => MirExpr::Index {
            base: Box::new(elide_in_expr(*base, boxes)),
            index: Box::new(elide_in_expr(*index, boxes)),
        },
        MirExpr::FieldGet { base, field } => MirExpr::FieldGet {
            base: Box::new(elide_in_expr(*base, boxes)),
            field,
        },
        other => other,
    }
}

fn infer_after_elide(e: &MirExpr) -> Option<MirRepr> {
    match e {
        MirExpr::ConstI64(_) => Some(MirRepr::Int64),
        MirExpr::ConstI32(_) => Some(MirRepr::Int32),
        MirExpr::ConstInt { width, .. } => Some(match width {
            echo_ast::Width::I8 => MirRepr::Int8,
            echo_ast::Width::I16 => MirRepr::Int16,
            echo_ast::Width::I32 => MirRepr::Int32,
            echo_ast::Width::I64 => MirRepr::Int64,
            echo_ast::Width::Ui8 => MirRepr::UInt8,
            echo_ast::Width::Ui16 => MirRepr::UInt16,
            echo_ast::Width::Ui32 => MirRepr::UInt32,
            echo_ast::Width::Ui64 => MirRepr::UInt64,
            echo_ast::Width::F32 => MirRepr::Float32,
            echo_ast::Width::F64 => MirRepr::Float64,
        }),
        MirExpr::ConstBool(_) => Some(MirRepr::Bool),
        MirExpr::ConstF64(_) => Some(MirRepr::Float64),
        MirExpr::ConstF32(_) => Some(MirRepr::Float32),
        MirExpr::ConstDuration(_) => Some(MirRepr::Duration),
        MirExpr::UnboxValue { to, .. } => Some(*to),
        MirExpr::BoxValue { .. } => Some(MirRepr::Boxed),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        MirRetShape, MirStmt, analyze_reprs, construct_ssa, simplify_local, structured_to_cfg,
    };
    use echo_ast::BinaryOp;

    /// Production handoff order without the final simplify (escape still applied).
    fn pipeline(stmts: Vec<MirStmt>, params: &[&str]) -> (MirCfg, HashMap<String, EscapeClass>) {
        let params: Vec<String> = params.iter().map(|s| (*s).to_string()).collect();
        let cfg = structured_to_cfg(&stmts, MirRetShape::Plain);
        let cfg = construct_ssa(cfg, &params);
        let (cfg, reprs) = analyze_reprs(cfg, &params);
        let (cfg, reprs) = simplify_local(cfg, reprs);
        let (cfg, _reprs, escapes) = analyze_escapes(cfg, reprs);
        (cfg, escapes)
    }

    fn any_escape(escapes: &HashMap<String, EscapeClass>, class: EscapeClass) -> bool {
        escapes.values().any(|c| *c == class)
    }

    #[test]
    fn box_local_unbox_is_no_escape() {
        // box → unbox → return unboxed value: user box is NoEscape and elided.
        let stmts = vec![
            MirStmt::Set {
                name: "x".into(),
                value: MirExpr::ConstI64(42),
                span: None,
            },
            MirStmt::Set {
                name: "b".into(),
                value: MirExpr::BoxValue {
                    value: Box::new(MirExpr::Name("x".into())),
                    from: MirRepr::Int64,
                },
                span: None,
            },
            MirStmt::Set {
                name: "u".into(),
                value: MirExpr::UnboxValue {
                    value: Box::new(MirExpr::Name("b".into())),
                    to: MirRepr::Int64,
                },
                span: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("u".into()), None),
        ];
        let cfg = structured_to_cfg(&stmts, MirRetShape::Plain);
        let cfg = construct_ssa(cfg, &[]);
        let (cfg, reprs) = analyze_reprs(cfg, &[]);
        let (cfg, _reprs, escapes) = analyze_escapes(cfg, reprs);
        assert_eq!(
            escapes.get("b@0").copied().unwrap_or(EscapeClass::NoEscape),
            EscapeClass::NoEscape,
            "local box must be NoEscape; escapes={escapes:?}"
        );
        let still_has_local_box = cfg.blocks.iter().any(|b| {
            b.ops.iter().any(|op| {
                matches!(
                    op,
                    MirOp::Set {
                        name,
                        value: MirExpr::BoxValue { .. },
                        ..
                    } if name.starts_with("b@")
                )
            })
        });
        assert!(
            !still_has_local_box,
            "local NoEscape box should be elided; cfg={cfg:?}"
        );
    }

    #[test]
    fn returned_box_escapes_function() {
        let stmts = vec![
            MirStmt::Set {
                name: "b".into(),
                value: MirExpr::BoxValue {
                    value: Box::new(MirExpr::ConstI64(1)),
                    from: MirRepr::Int64,
                },
                span: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("b".into()), None),
        ];
        let cfg = structured_to_cfg(&stmts, MirRetShape::Plain);
        let cfg = construct_ssa(cfg, &[]);
        let (cfg, reprs) = analyze_reprs(cfg, &[]);
        // Keep box for return (return uses Name of box — may box at boundary in ensure_repr)
        let (_cfg, _r, escapes) = analyze_escapes(cfg, reprs);
        assert!(
            any_escape(&escapes, EscapeClass::EscapesFromFunction)
                || any_escape(&escapes, EscapeClass::Unknown),
            "returned value must escape; escapes={escapes:?}"
        );
    }

    #[test]
    fn dynamic_call_escapes_to_call() {
        let stmts = vec![
            MirStmt::Set {
                name: "b".into(),
                value: MirExpr::BoxValue {
                    value: Box::new(MirExpr::ConstI64(1)),
                    from: MirRepr::Int64,
                },
                span: None,
            },
            MirStmt::Eval(MirExpr::Call {
                target: CallTarget::Function {
                    module_path: std::path::PathBuf::from("/t.echo"),
                    name: "f".into(),
                },
                args: vec![MirExpr::Name("b".into())],
                ret: MirRetShape::Plain,
            }),
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let cfg = structured_to_cfg(&stmts, MirRetShape::Plain);
        let cfg = construct_ssa(cfg, &[]);
        let (cfg, reprs) = analyze_reprs(cfg, &[]);
        let (_cfg, _, escapes) = analyze_escapes(cfg, reprs);
        assert!(
            any_escape(&escapes, EscapeClass::EscapesToCall)
                || any_escape(&escapes, EscapeClass::EscapesFromFunction),
            "dynamic call arg escapes; escapes={escapes:?}"
        );
    }

    #[test]
    fn print_is_non_retaining() {
        let stmts = vec![
            MirStmt::Set {
                name: "b".into(),
                value: MirExpr::BoxValue {
                    value: Box::new(MirExpr::ConstI64(7)),
                    from: MirRepr::Int64,
                },
                span: None,
            },
            MirStmt::Eval(MirExpr::Call {
                target: CallTarget::Runtime {
                    export: "print".into(),
                },
                args: vec![MirExpr::Name("b".into())],
                ret: MirRetShape::Plain,
            }),
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let cfg = structured_to_cfg(&stmts, MirRetShape::Plain);
        let cfg = construct_ssa(cfg, &[]);
        let (cfg, reprs) = analyze_reprs(cfg, &[]);
        let (_cfg, _, escapes) = analyze_escapes(cfg, reprs);
        // The user box `b@*` must stay NoEscape (print is non-retaining).
        // ABI may introduce a separate return box that escapes — ignore those.
        let user_box: Vec<_> = escapes
            .iter()
            .filter(|(k, _)| k.starts_with("b@"))
            .map(|(_, c)| *c)
            .collect();
        assert!(
            !user_box.is_empty() && user_box.iter().all(|c| *c == EscapeClass::NoEscape),
            "print is non-retaining; escapes={escapes:?}"
        );
    }

    #[test]
    fn stored_to_struct_escapes_heap() {
        let stmts = vec![
            MirStmt::Set {
                name: "b".into(),
                value: MirExpr::BoxValue {
                    value: Box::new(MirExpr::ConstI64(1)),
                    from: MirRepr::Int64,
                },
                span: None,
            },
            MirStmt::Set {
                name: "s".into(),
                value: MirExpr::StructLit {
                    type_name: String::new(),
                    fields: vec![("f".into(), MirExpr::Name("b".into()))],
                },
                span: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("s".into()), None),
        ];
        let cfg = structured_to_cfg(&stmts, MirRetShape::Plain);
        let cfg = construct_ssa(cfg, &[]);
        let (cfg, reprs) = analyze_reprs(cfg, &[]);
        let (_cfg, _, escapes) = analyze_escapes(cfg, reprs);
        assert!(
            any_escape(&escapes, EscapeClass::EscapesToHeap)
                || any_escape(&escapes, EscapeClass::EscapesFromFunction),
            "stored value escapes to heap; escapes={escapes:?}"
        );
    }

    #[test]
    fn phi_and_copy_preserve_classification() {
        // Both arms box then merge — return merged → EscapesFromFunction
        let stmts = vec![
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::Set {
                        name: "b".into(),
                        value: MirExpr::BoxValue {
                            value: Box::new(MirExpr::ConstI64(1)),
                            from: MirRepr::Int64,
                        },
                        span: None,
                    }],
                )],
                else_body: Some(vec![MirStmt::Set {
                    name: "b".into(),
                    value: MirExpr::BoxValue {
                        value: Box::new(MirExpr::ConstI64(2)),
                        from: MirRepr::Int64,
                    },
                    span: None,
                }]),
            },
            MirStmt::ReturnOk(MirExpr::Name("b".into()), None),
        ];
        let (_cfg, escapes) = pipeline(stmts, &[]);
        assert!(
            any_escape(&escapes, EscapeClass::EscapesFromFunction)
                || any_escape(&escapes, EscapeClass::Unknown),
            "phi of returned boxes escapes; escapes={escapes:?}"
        );
    }

    #[test]
    fn noescape_elides_redundant_box_unbox() {
        let stmts = vec![
            MirStmt::Set {
                name: "x".into(),
                value: MirExpr::ConstI64(3),
                span: None,
            },
            MirStmt::Set {
                name: "b".into(),
                value: MirExpr::BoxValue {
                    value: Box::new(MirExpr::Name("x".into())),
                    from: MirRepr::Int64,
                },
                span: None,
            },
            MirStmt::Set {
                name: "y".into(),
                value: MirExpr::UnboxValue {
                    value: Box::new(MirExpr::Name("b".into())),
                    to: MirRepr::Int64,
                },
                span: None,
            },
            MirStmt::Set {
                name: "z".into(),
                value: MirExpr::Binary {
                    op: BinaryOp::Add,
                    left: Box::new(MirExpr::Name("y".into())),
                    right: Box::new(MirExpr::ConstI64(1)),
                },
                span: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("z".into()), None),
        ];
        let cfg = structured_to_cfg(&stmts, MirRetShape::Plain);
        let cfg = construct_ssa(cfg, &[]);
        let (cfg, reprs) = analyze_reprs(cfg, &[]);
        let (cfg, _, _) = analyze_escapes(cfg, reprs);
        // Intermediate NoEscape boxes used only via unbox should be gone; a
        // return-boundary box from ABI lower may still remain.
        let intermediate_box = cfg.blocks.iter().any(|b| {
            b.ops.iter().any(|op| {
                matches!(
                    op,
                    MirOp::Set {
                        name,
                        value: MirExpr::BoxValue { .. },
                        ..
                    } if name.starts_with("b@")
                )
            })
        });
        assert!(
            !intermediate_box,
            "NoEscape box→unbox should elide intermediate boxes; cfg={cfg:?}"
        );
    }
}
