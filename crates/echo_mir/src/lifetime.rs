//! Scope-owned memory lowering (ADR 0016).
//!
//! Injects explicit `ScopeEnter` / `ScopeExit` / `ScopeRegister` / `ScopePromote`
//! / `ScopeDisown` into structured MIR. Values are only ever promoted outward, to
//! the scope that owns the destination bind; every exit edge (return, break,
//! continue, arm end) exits the scopes it leaves.

use std::collections::HashMap;

use crate::scalars::Place;
use crate::{BodyTypes, CallTarget, MirExpr, MirStmt, StrPart};

/// Function root scope id.
pub const ROOT_SCOPE: u32 = 0;

struct Ctx {
    open: Vec<u32>,
    loop_scopes: Vec<u32>,
    next_id: u32,
    /// A lexical region can split into several dynamic frames when lowering
    /// effects. Keep the definition as well as the region in the frame key.
    owners: HashMap<Place, u32>,
    /// Lowering temporaries and hand-built MIR have no source definition.
    synthetic: HashMap<String, u32>,
    /// Checker facts: which names never hold a heap handle.
    types: BodyTypes,
}

impl Ctx {
    /// May `e` denote a heap handle? Scalar names never do.
    fn managed(&self, e: &MirExpr) -> bool {
        match e {
            MirExpr::Name(n) if self.types.is_scalar(n) => false,
            _ => expr_is_managed(e),
        }
    }

    /// Names nested into a fresh container that need its owner, minus scalars.
    fn nested_handles<'e>(&self, e: &'e MirExpr) -> Vec<&'e str> {
        nested_owned_names_in_expr(e)
            .into_iter()
            .filter(|n| !self.types.is_scalar(n))
            .collect()
    }

    fn current(&self) -> u32 {
        *self.open.last().unwrap_or(&ROOT_SCOPE)
    }

    fn owner(&self, name: &str) -> Option<u32> {
        match self.types.places.get(name) {
            Some(Place::Borrowed(_)) => Some(ROOT_SCOPE),
            Some(place) => self.owners.get(place).copied(),
            None => self.synthetic.get(name).copied(),
        }
    }

    fn introduce(&mut self, name: &str, frame: u32) {
        if let Some(&place) = self.types.places.get(name) {
            self.owners.insert(place, frame);
        } else {
            self.synthetic.insert(name.into(), frame);
        }
    }

    fn close_scope(&mut self) {
        if let Some(id) = self.open.pop() {
            self.owners.retain(|_, frame| *frame != id);
            self.synthetic.retain(|_, frame| *frame != id);
        }
    }
}

/// Names whose handles are **stored inside** a freshly constructed value
/// (list/struct/interp/range nests). Empty for `Call` / `PrimCall`: arguments
/// are borrowed by the callee, not nested into the return value.
///
/// Promoting call-arg names into the caller's/callee's bind scope caused
/// use-after-free: `$ st = runtime.fs_create_dir_all(path)` re-homed `path`
/// into the callee frame, then `ScopeExit` freed the caller's string.
#[must_use]
pub fn nested_owned_names_in_expr(e: &MirExpr) -> Vec<&str> {
    let mut out = Vec::new();
    collect_nested_owned_names(e, &mut out);
    out
}

fn collect_managed_names<'a>(e: &'a MirExpr, out: &mut Vec<&'a str>) {
    match e {
        MirExpr::Name(n) => out.push(n.as_str()),
        MirExpr::Unary { expr, .. }
        | MirExpr::Cast { expr, .. }
        | MirExpr::BoxValue { value: expr, .. }
        | MirExpr::UnboxValue { value: expr, .. }
        | MirExpr::StructTypeIs { value: expr, .. }
        | MirExpr::FieldGet { base: expr, .. } => collect_managed_names(expr, out),
        MirExpr::Binary { left, right, .. }
        | MirExpr::Range {
            start: left,
            end: right,
        } => {
            collect_managed_names(left, out);
            collect_managed_names(right, out);
        }
        MirExpr::Index { base, index } => {
            collect_managed_names(base, out);
            collect_managed_names(index, out);
        }
        MirExpr::Call { args, .. } | MirExpr::PrimCall { args, .. } => {
            for a in args {
                collect_managed_names(a, out);
            }
        }
        MirExpr::ListLit(xs) => {
            for x in xs {
                collect_managed_names(x, out);
            }
        }
        MirExpr::StructLit { fields, .. } => {
            for (_, v) in fields {
                collect_managed_names(v, out);
            }
        }
        MirExpr::StringInterp { parts }
        | MirExpr::LocatorInterp { parts }
        | MirExpr::BytesInterp { parts } => {
            for p in parts {
                if let StrPart::Name(n) = p {
                    out.push(n.as_str());
                }
            }
        }
        // Non-embedding leaves — no managed names.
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

fn collect_nested_owned_names<'a>(e: &'a MirExpr, out: &mut Vec<&'a str>) {
    match e {
        // Call / prim results do not store arg handles; do not walk args.
        MirExpr::Call { .. } | MirExpr::PrimCall { .. } => {}
        MirExpr::ListLit(xs) => {
            for x in xs {
                collect_managed_names(x, out);
            }
        }
        MirExpr::StructLit { fields, .. } => {
            for (_, v) in fields {
                collect_managed_names(v, out);
            }
        }
        MirExpr::StringInterp { parts }
        | MirExpr::LocatorInterp { parts }
        | MirExpr::BytesInterp { parts } => {
            for p in parts {
                if let StrPart::Name(n) = p {
                    out.push(n.as_str());
                }
            }
        }
        MirExpr::Range { start, end } => {
            collect_managed_names(start, out);
            collect_managed_names(end, out);
        }
        MirExpr::BoxValue { value, .. } => collect_nested_owned_names(value, out),
        // Other forms: no nested storage into a new owner object.
        MirExpr::Name(_)
        | MirExpr::Unary { .. }
        | MirExpr::Cast { .. }
        | MirExpr::UnboxValue { .. }
        | MirExpr::StructTypeIs { .. }
        | MirExpr::FieldGet { .. }
        | MirExpr::Binary { .. }
        | MirExpr::Index { .. }
        | MirExpr::ConstI64(_)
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

/// Rewrite a function body with scope ownership ops.
#[must_use]
pub fn inject_lifetime(body: Vec<MirStmt>, types: &BodyTypes) -> Vec<MirStmt> {
    let mut ctx = Ctx {
        open: vec![ROOT_SCOPE],
        loop_scopes: Vec::new(),
        next_id: 1,
        owners: HashMap::new(),
        synthetic: HashMap::new(),
        types: types.clone(),
    };
    let mut out = Vec::with_capacity(body.len() + 4);
    out.push(MirStmt::ScopeEnter { id: ROOT_SCOPE });
    out.extend(rewrite_seq(&body, &mut ctx));
    out.push(MirStmt::ScopeExit { id: ROOT_SCOPE });
    drop_scope_if_unowned(ROOT_SCOPE, out)
}

fn rewrite_seq(stmts: &[MirStmt], ctx: &mut Ctx) -> Vec<MirStmt> {
    let mut out = Vec::new();
    for s in stmts {
        out.extend(rewrite_stmt(s, ctx));
    }
    out
}

fn rewrite_stmt(s: &MirStmt, ctx: &mut Ctx) -> Vec<MirStmt> {
    match s {
        MirStmt::Set { name, value, span } => rewrite_set(name, value, *span, ctx),
        MirStmt::FieldSet { base, field, value } => {
            let mut v = Vec::new();
            let [base, value] = promote_store(&mut v, base, None, value, ctx);
            v.push(MirStmt::FieldSet {
                base,
                field: field.clone(),
                value,
            });
            v
        }
        MirStmt::ListPush { base, value } => {
            let mut v = Vec::new();
            let [base, value] = promote_store(&mut v, base, None, value, ctx);
            v.push(MirStmt::ListPush { base, value });
            v
        }
        MirStmt::IndexSet { base, index, value } => {
            let mut v = Vec::new();
            let mut index = index.clone();
            let [base, value] = promote_store(&mut v, base, Some(&mut index), value, ctx);
            v.push(MirStmt::IndexSet { base, index, value });
            v
        }
        MirStmt::If { arms, else_body } => {
            let mut new_arms = Vec::new();
            for (cond, body) in arms {
                new_arms.push((cond.clone(), rewrite_once_block(body, ctx)));
            }
            let else_body = else_body.as_ref().map(|body| rewrite_once_block(body, ctx));
            vec![MirStmt::If {
                arms: new_arms,
                else_body,
            }]
        }
        MirStmt::Loop { cond, body } => {
            // A condition that builds a value in place (`* f(p, "\r\n") >= 0`) is
            // evaluated inside the iteration scope (`* c { … }` runs as
            // `* { ? c { } | { < } … }`), so its temporaries are freed every
            // iteration; in the loop header they piled up in the outer frame until
            // the loop ended. A condition that only calls (`* i < list.len(xs)`)
            // stays in the header: the per-iteration scope would cost it a runtime
            // enter and exit for nothing.
            if let Some(c) = cond.as_ref().filter(|c| builds_in_place(c)) {
                let test = MirStmt::If {
                    arms: vec![(c.clone(), Vec::new())],
                    else_body: Some(vec![MirStmt::Break]),
                };
                let body: Vec<MirStmt> =
                    std::iter::once(test).chain(body.iter().cloned()).collect();
                return rewrite_loop(ctx, None, &body, |body| MirStmt::Loop { cond: None, body });
            }
            // Outer once-scope for demotion; per-iteration scope inside body for break.
            rewrite_loop(ctx, None, body, |body| MirStmt::Loop {
                cond: cond.clone(),
                body,
            })
        }
        MirStmt::ForIn { item, iter, body } => {
            rewrite_loop(ctx, Some(item.as_str()), body, |body| MirStmt::ForIn {
                item: item.clone(),
                iter: iter.clone(),
                body,
            })
        }
        MirStmt::MatchTagged {
            scrutinee,
            ok_name,
            ok_body,
            err_name,
            err_body,
        } => {
            let ok_sid = ctx.next_id;
            ctx.next_id += 1;
            let err_sid = ctx.next_id;
            ctx.next_id += 1;

            ctx.open.push(ok_sid);
            let mut ok_b = Vec::new();
            ok_b.push(MirStmt::ScopeEnter { id: ok_sid });
            if let Some(n) = ok_name.as_ref().filter(|n| !ctx.types.is_scalar(n)) {
                ctx.introduce(n, ok_sid);
                ok_b.push(MirStmt::ScopeRegister {
                    value: MirExpr::Name(n.clone()),
                });
            }
            ok_b.extend(rewrite_seq(ok_body, ctx));
            ok_b.push(MirStmt::ScopeExit { id: ok_sid });
            ctx.close_scope();
            let ok_b = drop_scope_if_unowned(ok_sid, ok_b);

            ctx.open.push(err_sid);
            let mut err_b = Vec::new();
            err_b.push(MirStmt::ScopeEnter { id: err_sid });
            if let Some(n) = err_name.as_ref().filter(|n| !ctx.types.is_scalar(n)) {
                ctx.introduce(n, err_sid);
                err_b.push(MirStmt::ScopeRegister {
                    value: MirExpr::Name(n.clone()),
                });
            }
            err_b.extend(rewrite_seq(err_body, ctx));
            err_b.push(MirStmt::ScopeExit { id: err_sid });
            ctx.close_scope();
            let err_b = drop_scope_if_unowned(err_sid, err_b);

            vec![MirStmt::MatchTagged {
                scrutinee: scrutinee.clone(),
                ok_name: ok_name.clone(),
                ok_body: ok_b,
                err_name: err_name.clone(),
                err_body: err_b,
            }]
        }
        MirStmt::ReturnOk(e, span) => exit_then_return(ctx, Some(ReturnKind::Ok(e.clone(), *span))),
        MirStmt::ReturnErr(e) => exit_then_return(ctx, Some(ReturnKind::Err(e.clone()))),
        MirStmt::ReturnNone => exit_then_return(ctx, Some(ReturnKind::None)),
        MirStmt::Break => {
            let mut v = exit_scopes_to_loop(ctx);
            v.push(MirStmt::Break);
            v
        }
        MirStmt::Continue => {
            let mut v = exit_scopes_to_loop(ctx);
            v.push(MirStmt::Continue);
            v
        }
        MirStmt::TaskSpawn { bind, .. } | MirStmt::TaskSpawnFn { bind, .. } => {
            let mut v = vec![s.clone()];
            if let Some(name) = bind {
                let current = ctx.current();
                ctx.introduce(name, current);
                v.push(MirStmt::ScopeRegister {
                    value: MirExpr::Name(name.clone()),
                });
            }
            v
        }
        other => vec![other.clone()],
    }
}

fn rewrite_set(
    name: &str,
    value: &MirExpr,
    span: Option<echo_source::Span>,
    ctx: &mut Ctx,
) -> Vec<MirStmt> {
    let current = ctx.current();
    let mut v = Vec::new();

    let target = ctx.owner(name).unwrap_or_else(|| {
        ctx.introduce(name, current);
        current
    });

    if ctx.types.is_scalar(name) {
        return vec![MirStmt::Set {
            name: name.to_string(),
            value: value.clone(),
            span,
        }];
    }

    let fresh = expr_is_fresh_alloc(value);
    let managed = ctx.managed(value);
    // Promote only true nests (list/struct/interp), never call arguments.
    let nested = ctx.nested_handles(value);
    v.push(MirStmt::Set {
        name: name.to_string(),
        value: value.clone(),
        span,
    });

    if fresh {
        // Register into current frame, then promote to bind owner if nested deeper.
        v.push(MirStmt::ScopeRegister {
            value: MirExpr::Name(name.to_string()),
        });
        if managed && target != current {
            v.push(MirStmt::ScopePromote {
                value: MirExpr::Name(name.to_string()),
                target,
            });
        }
        // Nested Names stored into this value must be owned at dest's bind scope
        // (same as ListPush): otherwise a prior demote into this region + exit
        // frees them while dest (promoted outward) still holds the handles.
        // Call arguments are intentionally excluded (see nested_owned_names_in_expr).
        for n in &nested {
            if *n != name {
                v.push(MirStmt::ScopePromote {
                    value: MirExpr::Name((*n).to_string()),
                    target,
                });
            }
        }
    } else if managed && target != current {
        // Reassign outer bind from nested scope: ownership moves to bind owner.
        v.push(MirStmt::ScopePromote {
            value: MirExpr::Name(name.to_string()),
            target,
        });
        for n in &nested {
            if *n != name {
                v.push(MirStmt::ScopePromote {
                    value: MirExpr::Name((*n).to_string()),
                    target,
                });
            }
        }
    }
    v
}

fn promote_store(
    v: &mut Vec<MirStmt>,
    base: &MirExpr,
    index: Option<&mut MirExpr>,
    value: &MirExpr,
    ctx: &mut Ctx,
) -> [MirExpr; 2] {
    let target = store_promote_target(base, ctx).filter(|&t| t != ctx.current());
    if !ctx.managed(value) || target.is_none() {
        return [base.clone(), value.clone()];
    }
    // The promote and the store must see the same value, evaluated once
    // (`~ xs[0] = tick()` ran tick twice; a literal built two lists). Hoist
    // base, index and value into temps in the store's own evaluation order.
    let base = hoist(v, base, ctx);
    if let Some(index) = index {
        *index = hoist(v, index, ctx);
    }
    let fresh = expr_is_fresh_alloc(value);
    let value = hoist(v, value, ctx);
    // A fresh value is registered first, as a bind's is: the graph promote moves
    // what its frame owns, so a value the literal holds through a call
    // (`~ xs[] = [same(s)]`, `s` owned by this block) leaves with it. An unowned
    // root moved alone and left `s` to be freed with the block.
    if fresh && let MirExpr::Name(_) = &value {
        v.push(MirStmt::ScopeRegister {
            value: value.clone(),
        });
    }
    v.push(MirStmt::ScopePromote {
        value: value.clone(),
        target: target.unwrap_or(ROOT_SCOPE),
    });
    [base, value]
}

/// `e` as an expression that is free to evaluate again: names and constants
/// as they are, anything else bound to a fresh temp first.
fn hoist(v: &mut Vec<MirStmt>, e: &MirExpr, ctx: &mut Ctx) -> MirExpr {
    if matches!(
        e,
        MirExpr::Name(_)
            | MirExpr::ConstI64(_)
            | MirExpr::ConstI32(_)
            | MirExpr::ConstInt { .. }
            | MirExpr::ConstBool(_)
            | MirExpr::ConstF64(_)
            | MirExpr::ConstF32(_)
            | MirExpr::ConstDuration(_)
    ) {
        return e.clone();
    }
    let name = format!("__store_{}", ctx.next_id);
    ctx.next_id += 1;
    v.push(MirStmt::Set {
        name: name.clone(),
        value: e.clone(),
        span: None,
    });
    MirExpr::Name(name)
}

/// Scope entered at most once (if/match arm).
fn rewrite_once_block(body: &[MirStmt], ctx: &mut Ctx) -> Vec<MirStmt> {
    let sid = ctx.next_id;
    ctx.next_id += 1;
    ctx.open.push(sid);
    let mut b = Vec::new();
    b.push(MirStmt::ScopeEnter { id: sid });
    b.extend(rewrite_seq(body, ctx));
    b.push(MirStmt::ScopeExit { id: sid });
    ctx.close_scope();
    drop_scope_if_unowned(sid, b)
}

/// Loop / for-in: a wrapper scope around the whole loop, plus a per-iteration
/// body scope that break/continue exit.
fn rewrite_loop(
    ctx: &mut Ctx,
    for_item: Option<&str>,
    body: &[MirStmt],
    make: impl FnOnce(Vec<MirStmt>) -> MirStmt,
) -> Vec<MirStmt> {
    let wrap = ctx.next_id;
    ctx.next_id += 1;
    ctx.open.push(wrap);

    let mut out = Vec::new();
    out.push(MirStmt::ScopeEnter { id: wrap });

    // Per-iteration body scope (re-entered); tracks break/continue exits.
    let body_sid = ctx.next_id;
    ctx.next_id += 1;
    ctx.open.push(body_sid);
    ctx.loop_scopes.push(body_sid);
    if let Some(item) = for_item {
        ctx.introduce(item, body_sid);
    }
    let mut b = Vec::new();
    b.push(MirStmt::ScopeEnter { id: body_sid });
    b.extend(rewrite_seq(body, ctx));
    b.push(MirStmt::ScopeExit { id: body_sid });
    ctx.loop_scopes.pop();
    ctx.close_scope();

    out.push(make(drop_scope_if_unowned(body_sid, b)));
    out.push(MirStmt::ScopeExit { id: wrap });
    ctx.close_scope();
    drop_scope_if_unowned(wrap, out)
}

/// A scope nothing is registered or promoted into owns nothing when it exits,
/// so its runtime frame is pure overhead (a loop over integers paid two runtime
/// calls per iteration for it). Drop scope `sid` — its enter, and the exits that
/// break/continue/return emit for it — when `body` cannot give it ownership.
fn drop_scope_if_unowned(sid: u32, body: Vec<MirStmt>) -> Vec<MirStmt> {
    if body.iter().any(stmt_may_own) {
        return body;
    }
    strip_scope(sid, body)
}

fn strip_scope(sid: u32, body: Vec<MirStmt>) -> Vec<MirStmt> {
    body.into_iter()
        .filter(
            |s| !matches!(s, MirStmt::ScopeEnter { id } | MirStmt::ScopeExit { id } if *id == sid),
        )
        .map(|s| match s {
            MirStmt::If { arms, else_body } => MirStmt::If {
                arms: arms
                    .into_iter()
                    .map(|(c, b)| (c, strip_scope(sid, b)))
                    .collect(),
                else_body: else_body.map(|b| strip_scope(sid, b)),
            },
            MirStmt::MatchTagged {
                scrutinee,
                ok_name,
                ok_body,
                err_name,
                err_body,
            } => MirStmt::MatchTagged {
                scrutinee,
                ok_name,
                ok_body: strip_scope(sid, ok_body),
                err_name,
                err_body: strip_scope(sid, err_body),
            },
            MirStmt::Loop { cond, body } => MirStmt::Loop {
                cond,
                body: strip_scope(sid, body),
            },
            MirStmt::ForIn { item, iter, body } => MirStmt::ForIn {
                item,
                iter,
                body: strip_scope(sid, body),
            },
            other => other,
        })
        .collect()
}

/// Could running `s` leave a value owned by the enclosing frame? Ownership ops,
/// stores (the store barrier claims), tasks, and any allocating or calling
/// expression all can.
fn stmt_may_own(s: &MirStmt) -> bool {
    match s {
        MirStmt::ScopeRegister { .. }
        | MirStmt::ScopePromote { .. }
        | MirStmt::ScopeDisown { .. }
        | MirStmt::ScopeRelease { .. }
        | MirStmt::FieldSet { .. }
        | MirStmt::IndexSet { .. }
        | MirStmt::ListPush { .. }
        | MirStmt::TaskSpawn { .. }
        | MirStmt::TaskSpawnFn { .. }
        | MirStmt::TaskJoin { .. } => true,
        MirStmt::ScopeEnter { .. }
        | MirStmt::ScopeExit { .. }
        | MirStmt::ReturnNone
        | MirStmt::Break
        | MirStmt::Continue => false,
        MirStmt::Set { value: e, .. }
        | MirStmt::ReturnOk(e, _)
        | MirStmt::ReturnErr(e)
        | MirStmt::Eval(e) => expr_may_own(e),
        MirStmt::If { arms, else_body } => {
            arms.iter()
                .any(|(c, b)| expr_may_own(c) || b.iter().any(stmt_may_own))
                || else_body.iter().flatten().any(stmt_may_own)
        }
        MirStmt::MatchTagged {
            scrutinee,
            ok_body,
            err_body,
            ..
        } => {
            expr_may_own(scrutinee)
                || ok_body.iter().any(stmt_may_own)
                || err_body.iter().any(stmt_may_own)
        }
        MirStmt::Loop { cond, body } => {
            cond.as_ref().is_some_and(expr_may_own) || body.iter().any(stmt_may_own)
        }
        MirStmt::ForIn { iter, body, .. } => expr_may_own(iter) || body.iter().any(stmt_may_own),
    }
}

/// Does `e` construct a heap value itself somewhere inside (a literal, list,
/// struct, range or interpolation), as opposed to only calling?
fn builds_in_place(e: &MirExpr) -> bool {
    match e {
        MirExpr::ListLit(_)
        | MirExpr::StructLit { .. }
        | MirExpr::StringLit { .. }
        | MirExpr::StringInterp { .. }
        | MirExpr::BytesLit { .. }
        | MirExpr::BytesInterp { .. }
        | MirExpr::LocatorLit { .. }
        | MirExpr::LocatorInterp { .. }
        | MirExpr::Range { .. } => true,
        MirExpr::Call { target, args, .. } => {
            matches!(target, CallTarget::Indirect { callee } if builds_in_place(callee))
                || args.iter().any(builds_in_place)
        }
        MirExpr::PrimCall { args, .. } => args.iter().any(builds_in_place),
        MirExpr::Unary { expr, .. }
        | MirExpr::Cast { expr, .. }
        | MirExpr::UnboxValue { value: expr, .. }
        | MirExpr::BoxValue { value: expr, .. }
        | MirExpr::StructTypeIs { value: expr, .. }
        | MirExpr::FieldGet { base: expr, .. } => builds_in_place(expr),
        MirExpr::Binary { left, right, .. } => builds_in_place(left) || builds_in_place(right),
        MirExpr::Index { base, index } => builds_in_place(base) || builds_in_place(index),
        MirExpr::Name(_)
        | MirExpr::FnValue { .. }
        | MirExpr::ConstI64(_)
        | MirExpr::ConstI32(_)
        | MirExpr::ConstInt { .. }
        | MirExpr::ConstBool(_)
        | MirExpr::ConstF64(_)
        | MirExpr::ConstF32(_)
        | MirExpr::ConstDuration(_) => false,
    }
}

/// Does evaluating `e` allocate or call (and so possibly hand back a handle)?
fn expr_may_own(e: &MirExpr) -> bool {
    match e {
        MirExpr::Call { .. }
        | MirExpr::PrimCall { .. }
        | MirExpr::FnValue { .. }
        | MirExpr::Range { .. }
        | MirExpr::ListLit(_)
        | MirExpr::StructLit { .. }
        | MirExpr::StringLit { .. }
        | MirExpr::StringInterp { .. }
        | MirExpr::BytesLit { .. }
        | MirExpr::BytesInterp { .. }
        | MirExpr::LocatorLit { .. }
        | MirExpr::LocatorInterp { .. }
        | MirExpr::BoxValue { .. } => true,
        MirExpr::ConstI64(_)
        | MirExpr::ConstI32(_)
        | MirExpr::ConstInt { .. }
        | MirExpr::ConstBool(_)
        | MirExpr::ConstF64(_)
        | MirExpr::ConstF32(_)
        | MirExpr::ConstDuration(_)
        | MirExpr::Name(_) => false,
        MirExpr::Unary { expr, .. }
        | MirExpr::Cast { expr, .. }
        | MirExpr::UnboxValue { value: expr, .. }
        | MirExpr::StructTypeIs { value: expr, .. }
        | MirExpr::FieldGet { base: expr, .. } => expr_may_own(expr),
        MirExpr::Binary { left, right, .. } => expr_may_own(left) || expr_may_own(right),
        MirExpr::Index { base, index } => expr_may_own(base) || expr_may_own(index),
    }
}

/// Promote target when storing into a container: the container bind's owning scope.
fn store_promote_target(base: &MirExpr, ctx: &Ctx) -> Option<u32> {
    match base {
        MirExpr::Name(n) => Some(ctx.owner(n).unwrap_or(ROOT_SCOPE)),
        MirExpr::FieldGet { base, .. } => store_promote_target(base, ctx),
        MirExpr::Index { base, .. } => store_promote_target(base, ctx),
        _ => {
            let cur = ctx.current();
            if cur == ROOT_SCOPE {
                None
            } else if ctx.open.len() >= 2 {
                Some(ctx.open[ctx.open.len() - 2])
            } else {
                Some(ROOT_SCOPE)
            }
        }
    }
}

fn exit_scopes_to_loop(ctx: &Ctx) -> Vec<MirStmt> {
    let mut v = Vec::new();
    let Some(&loop_sid) = ctx.loop_scopes.last() else {
        return v;
    };
    for &id in ctx.open.iter().rev() {
        v.push(MirStmt::ScopeExit { id });
        if id == loop_sid {
            break;
        }
    }
    v
}

enum ReturnKind {
    Ok(MirExpr, Option<echo_source::Span>),
    Err(MirExpr),
    None,
}

fn exit_then_return(ctx: &mut Ctx, ret: Option<ReturnKind>) -> Vec<MirStmt> {
    let mut v = Vec::new();
    // Always evaluate the return expression **before** scope exits.
    // Scalars that only *use* managed names (e.g. `xs[0] + xs[2]`) are not
    // themselves `expr_is_managed`, but still read the heap — materializing
    // first prevents use-after-free when root/open scopes free on exit.
    let ret = match ret {
        Some(ReturnKind::Ok(e, span)) => {
            let scalar = ctx.types.returns_scalar();
            let managed = !scalar && ctx.managed(&e);
            let e = materialize_once(&mut v, e, &mut ctx.next_id, span, !scalar);
            if managed {
                v.push(MirStmt::ScopeDisown { value: e.clone() });
            }
            Some(ReturnKind::Ok(e, span))
        }
        Some(ReturnKind::Err(e)) => {
            let managed = ctx.managed(&e);
            let e = materialize_once(&mut v, e, &mut ctx.next_id, None, true);
            if managed {
                v.push(MirStmt::ScopeDisown { value: e.clone() });
            }
            Some(ReturnKind::Err(e))
        }
        other => other,
    };
    for &id in ctx.open.iter().rev() {
        v.push(MirStmt::ScopeExit { id });
    }
    match ret {
        Some(ReturnKind::Ok(e, span)) => v.push(MirStmt::ReturnOk(e, span)),
        Some(ReturnKind::Err(e)) => v.push(MirStmt::ReturnErr(e)),
        Some(ReturnKind::None) => v.push(MirStmt::ReturnNone),
        None => {}
    }
    v
}

fn materialize_once(
    v: &mut Vec<MirStmt>,
    e: MirExpr,
    next_id: &mut u32,
    span: Option<echo_source::Span>,
    may_hold_handle: bool,
) -> MirExpr {
    if let MirExpr::Name(_) = &e {
        return e;
    }
    let n = format!("__ret_{}", *next_id);
    *next_id += 1;
    let is_fresh = may_hold_handle && expr_is_fresh_alloc(&e);
    v.push(MirStmt::Set {
        name: n.clone(),
        value: e,
        span,
    });
    if is_fresh {
        v.push(MirStmt::ScopeRegister {
            value: MirExpr::Name(n.clone()),
        });
    }
    MirExpr::Name(n)
}

/// True for expressions that create a **new** heap allocation (register once).
#[must_use]
pub fn expr_is_fresh_alloc(e: &MirExpr) -> bool {
    match e {
        MirExpr::ListLit(_)
        | MirExpr::StringLit { .. }
        | MirExpr::BytesLit { .. }
        | MirExpr::LocatorLit { .. }
        | MirExpr::StructLit { .. }
        | MirExpr::Range { .. }
        | MirExpr::FnValue { .. }
        | MirExpr::StringInterp { .. }
        | MirExpr::LocatorInterp { .. }
        | MirExpr::BytesInterp { .. }
        | MirExpr::Call { .. }
        | MirExpr::BoxValue { .. } => true,
        _ => false,
    }
}

/// Conservative: treat heap-bearing surface forms as managed (for promote/disown).
#[must_use]
pub fn expr_is_managed(e: &MirExpr) -> bool {
    if expr_is_fresh_alloc(e) {
        return true;
    }
    match e {
        MirExpr::Name(_) => true,
        MirExpr::PrimCall { prim, .. } => matches!(prim, crate::MirPrim::ListGetChecked),
        MirExpr::FieldGet { .. } | MirExpr::Index { .. } => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MirRetShape, structured_to_cfg};

    fn walk_promotes(stmts: &[MirStmt], out: &mut Vec<(String, u32)>) {
        for s in stmts {
            match s {
                MirStmt::ScopePromote { value, target } => {
                    let n = match value {
                        MirExpr::Name(n) => n.clone(),
                        _ => "?".into(),
                    };
                    out.push((n, *target));
                }
                MirStmt::If { arms, else_body } => {
                    for (_, b) in arms {
                        walk_promotes(b, out);
                    }
                    if let Some(b) = else_body {
                        walk_promotes(b, out);
                    }
                }
                MirStmt::Loop { body, .. } | MirStmt::ForIn { body, .. } => {
                    walk_promotes(body, out);
                }
                MirStmt::MatchTagged {
                    ok_body, err_body, ..
                } => {
                    walk_promotes(ok_body, out);
                    walk_promotes(err_body, out);
                }
                _ => {}
            }
        }
    }

    fn has_inward_demote(out: &[MirStmt], name: &str) -> bool {
        let mut promotes = Vec::new();
        walk_promotes(out, &mut promotes);
        promotes.iter().any(|(n, t)| n == name && *t != ROOT_SCOPE)
    }

    /// Structural escape-surface table: each shape must refuse demotion of the
    /// nested/escaped name when the container or alias peer is used after.
    /// New MirExpr embeds must extend `managed_names_in_expr` or this table fails.
    #[test]
    fn escape_surface_refuses_demote_when_container_used_after() {
        // Common tail: if { use xs }; return holder (or peer).
        let if_use_xs = MirStmt::If {
            arms: vec![(
                MirExpr::ConstI64(1),
                vec![MirStmt::Eval(MirExpr::Name("xs".into()))],
            )],
            else_body: None,
        };
        let ret_holder = MirStmt::ReturnOk(MirExpr::Name("holder".into()), None);

        let cases: Vec<(&str, Vec<MirStmt>, &str)> = vec![
            (
                "alias_assign",
                vec![
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(1)]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::Name("holder".into()),
                        span: None,
                    },
                    if_use_xs.clone(),
                    ret_holder.clone(),
                ],
                "xs",
            ),
            (
                "list_push",
                vec![
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::ListLit(vec![]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(7)]),
                        span: None,
                    },
                    MirStmt::ListPush {
                        base: MirExpr::Name("holder".into()),
                        value: MirExpr::Name("xs".into()),
                    },
                    if_use_xs.clone(),
                    ret_holder.clone(),
                ],
                "xs",
            ),
            (
                "field_set",
                vec![
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::StructLit {
                            type_name: String::new(),
                            fields: vec![],
                        },
                        span: None,
                    },
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![]),
                        span: None,
                    },
                    MirStmt::FieldSet {
                        base: MirExpr::Name("holder".into()),
                        field: "f".into(),
                        value: MirExpr::Name("xs".into()),
                    },
                    if_use_xs.clone(),
                    ret_holder.clone(),
                ],
                "xs",
            ),
            (
                "index_set",
                vec![
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(0)]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(7)]),
                        span: None,
                    },
                    MirStmt::IndexSet {
                        base: MirExpr::Name("holder".into()),
                        index: MirExpr::ConstI64(0),
                        value: MirExpr::Name("xs".into()),
                    },
                    if_use_xs.clone(),
                    ret_holder.clone(),
                ],
                "xs",
            ),
            (
                "listlit_nest",
                vec![
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(7)]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::ListLit(vec![MirExpr::Name("xs".into())]),
                        span: None,
                    },
                    if_use_xs.clone(),
                    ret_holder.clone(),
                ],
                "xs",
            ),
            (
                "structlit_nest",
                vec![
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(7)]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::StructLit {
                            type_name: String::new(),
                            fields: vec![("f".into(), MirExpr::Name("xs".into()))],
                        },
                        span: None,
                    },
                    if_use_xs.clone(),
                    ret_holder.clone(),
                ],
                "xs",
            ),
            (
                "listlit_nested_list",
                vec![
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(7)]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ListLit(vec![MirExpr::Name(
                            "xs".into(),
                        )])]),
                        span: None,
                    },
                    if_use_xs.clone(),
                    ret_holder.clone(),
                ],
                "xs",
            ),
        ];

        for (label, body, escaped) in cases {
            let out = inject_lifetime(body, &BodyTypes::default());
            assert!(
                !has_inward_demote(&out, escaped),
                "escape shape {label}: must not demote {escaped} when holder used after\n{out:?}"
            );
        }
    }

    #[test]
    fn nested_owned_names_walks_listlit_and_structlit() {
        let e = MirExpr::ListLit(vec![
            MirExpr::Name("a".into()),
            MirExpr::StructLit {
                type_name: String::new(),
                fields: vec![("f".into(), MirExpr::Name("b".into()))],
            },
        ]);
        let names = nested_owned_names_in_expr(&e);
        assert!(names.contains(&"a"));
        assert!(names.contains(&"b"));
    }

    #[test]
    fn inject_preserves_set_and_return_spans() {
        use echo_source::{BytePos, SourceId, Span};
        let span = Span::new(SourceId::from_u32(0), BytePos(8), BytePos(12));
        let out = inject_lifetime(
            vec![
                MirStmt::Set {
                    name: "n".into(),
                    value: MirExpr::ConstI64(1),
                    span: Some(span),
                },
                MirStmt::ReturnOk(MirExpr::Name("n".into()), Some(span)),
            ],
            &BodyTypes::default(),
        );
        assert!(
            out.iter().any(|s| matches!(
                s,
                MirStmt::Set { name, span: Some(sp), .. } if name == "n" && *sp == span
            )),
            "Set span must survive inject_lifetime: {out:?}"
        );
        assert!(
            out.iter()
                .any(|s| matches!(s, MirStmt::ReturnOk(_, Some(sp)) if *sp == span)),
            "ReturnOk span must survive inject_lifetime: {out:?}"
        );
    }

    #[test]
    fn no_demote_when_body_nests_into_outer_holder() {
        // xs unique at root; if body does holder = [xs]; holder used after.
        // Pre-scan must see the in-body nest and refuse demote of xs (else
        // demote→if + exit frees xs while holder at root still holds it).
        let body = vec![
            MirStmt::Set {
                name: "xs".into(),
                value: MirExpr::ListLit(vec![MirExpr::ConstI64(7)]),
                span: None,
            },
            MirStmt::Set {
                name: "holder".into(),
                value: MirExpr::ListLit(vec![]),
                span: None,
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::ListLit(vec![MirExpr::Name("xs".into())]),
                        span: None,
                    }],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("holder".into()), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        assert!(
            !has_inward_demote(&out, "xs"),
            "in-body ListLit nest into outer holder must refuse demote of xs\n{out:?}"
        );
        // Belt: inject must promote xs toward holder/root on the nest assign path.
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            promotes.iter().any(|(n, t)| n == "xs" && *t == ROOT_SCOPE),
            "nest assign must ScopePromote xs to holder owner (root): {promotes:?}"
        );
    }

    #[test]
    fn no_demote_when_body_list_push_into_outer_holder() {
        let body = vec![
            MirStmt::Set {
                name: "xs".into(),
                value: MirExpr::ListLit(vec![MirExpr::ConstI64(7)]),
                span: None,
            },
            MirStmt::Set {
                name: "holder".into(),
                value: MirExpr::ListLit(vec![]),
                span: None,
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::ListPush {
                        base: MirExpr::Name("holder".into()),
                        value: MirExpr::Name("xs".into()),
                    }],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("holder".into()), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        assert!(
            !has_inward_demote(&out, "xs"),
            "in-body ListPush into outer holder must refuse demote of xs\n{out:?}"
        );
    }

    #[test]
    fn escape_surface_includes_in_body_nest_shapes() {
        // Table extension: nest/store happens *inside* demote region.
        let cases: Vec<(&str, Vec<MirStmt>)> = vec![
            (
                "in_body_listlit_nest",
                vec![
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(1)]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::ListLit(vec![]),
                        span: None,
                    },
                    MirStmt::If {
                        arms: vec![(
                            MirExpr::ConstI64(1),
                            vec![MirStmt::Set {
                                name: "holder".into(),
                                value: MirExpr::ListLit(vec![MirExpr::Name("xs".into())]),
                                span: None,
                            }],
                        )],
                        else_body: None,
                    },
                    MirStmt::ReturnOk(MirExpr::Name("holder".into()), None),
                ],
            ),
            (
                "in_body_structlit_nest",
                vec![
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(1)]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::StructLit {
                            type_name: String::new(),
                            fields: vec![],
                        },
                        span: None,
                    },
                    MirStmt::If {
                        arms: vec![(
                            MirExpr::ConstI64(1),
                            vec![MirStmt::Set {
                                name: "holder".into(),
                                value: MirExpr::StructLit {
                                    type_name: String::new(),
                                    fields: vec![("f".into(), MirExpr::Name("xs".into()))],
                                },
                                span: None,
                            }],
                        )],
                        else_body: None,
                    },
                    MirStmt::ReturnOk(MirExpr::Name("holder".into()), None),
                ],
            ),
            (
                "in_body_field_set",
                vec![
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::StructLit {
                            type_name: String::new(),
                            fields: vec![],
                        },
                        span: None,
                    },
                    MirStmt::If {
                        arms: vec![(
                            MirExpr::ConstI64(1),
                            vec![MirStmt::FieldSet {
                                base: MirExpr::Name("holder".into()),
                                field: "f".into(),
                                value: MirExpr::Name("xs".into()),
                            }],
                        )],
                        else_body: None,
                    },
                    MirStmt::ReturnOk(MirExpr::Name("holder".into()), None),
                ],
            ),
            (
                "in_body_index_set",
                vec![
                    MirStmt::Set {
                        name: "xs".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(9)]),
                        span: None,
                    },
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(0)]),
                        span: None,
                    },
                    MirStmt::If {
                        arms: vec![(
                            MirExpr::ConstI64(1),
                            vec![MirStmt::IndexSet {
                                base: MirExpr::Name("holder".into()),
                                index: MirExpr::ConstI64(0),
                                value: MirExpr::Name("xs".into()),
                            }],
                        )],
                        else_body: None,
                    },
                    MirStmt::ReturnOk(MirExpr::Name("holder".into()), None),
                ],
            ),
        ];
        for (label, body) in cases {
            let out = inject_lifetime(body, &BodyTypes::default());
            assert!(
                !has_inward_demote(&out, "xs"),
                "in-body escape {label}: must not demote xs\n{out:?}"
            );
        }
    }

    #[test]
    fn precise_promote_to_outer_bind_not_always_root() {
        // holder @ root; nested if assigns holder ← xs. Promote target is root (holder owner).
        let body = vec![
            MirStmt::Set {
                name: "holder".into(),
                value: MirExpr::ListLit(vec![]),
                span: None,
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![
                        MirStmt::Set {
                            name: "xs".into(),
                            value: MirExpr::ListLit(vec![MirExpr::ConstI64(1)]),
                            span: None,
                        },
                        MirStmt::Set {
                            name: "holder".into(),
                            value: MirExpr::Name("xs".into()),
                            span: None,
                        },
                    ],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("holder".into()), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            promotes
                .iter()
                .any(|(n, t)| n == "holder" && *t == ROOT_SCOPE),
            "holder reassign must promote to root: {promotes:?}\n{out:?}"
        );
    }

    #[test]
    fn nested_local_stays_registered_without_root_promote() {
        let body = vec![
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::Set {
                        name: "ys".into(),
                        value: MirExpr::ListLit(vec![]),
                        span: None,
                    }],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            promotes.iter().all(|(n, _)| n != "ys"),
            "local ys must not be promoted: {promotes:?}"
        );
    }

    #[test]
    fn loop_scopes_exist_only_when_they_can_own() {
        // Loop demote was disabled with if-arm demote: name-keyed inward
        // promote is unsound under immediate free; graph promote handles escape.
        let body = vec![
            MirStmt::Set {
                name: "xs".into(),
                value: MirExpr::ListLit(vec![MirExpr::ConstI64(1)]),
                span: None,
            },
            MirStmt::Loop {
                cond: Some(MirExpr::ConstI64(0)),
                body: vec![MirStmt::Eval(MirExpr::Name("xs".into()))],
            },
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let out = inject_lifetime(body.clone(), &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            !promotes.iter().any(|(n, t)| n == "xs" && *t != ROOT_SCOPE),
            "loop demote disabled: unexpected promote of xs: {promotes:?}\n{out:?}"
        );
        // The loop only reads `xs`: neither the wrap nor the body scope can own
        // anything, so neither is entered at run time.
        assert!(
            !out.iter()
                .any(|s| matches!(s, MirStmt::ScopeEnter { id } if *id != ROOT_SCOPE)),
            "a loop that owns nothing gets no runtime scope: {out:?}"
        );
        // A loop body that allocates keeps both scopes.
        let mut owning = body;
        if let MirStmt::Loop { body, .. } = &mut owning[1] {
            body.push(MirStmt::Set {
                name: "t".into(),
                value: MirExpr::ListLit(vec![]),
                span: None,
            });
        }
        let out = inject_lifetime(owning, &BodyTypes::default());
        assert!(
            out.iter()
                .any(|s| matches!(s, MirStmt::ScopeEnter { id: 1 })),
            "loop still wrapped in once-scope: {out:?}"
        );
    }

    /// `~ xs[] = [same(s)]` from a block: the stored literal is registered before
    /// it is promoted to `xs`'s frame, so the graph promote carries what this
    /// frame owns (`s`, reached only through the call) along with it.
    #[test]
    fn a_stored_literal_is_registered_before_its_promote() {
        let call = MirExpr::Call {
            target: CallTarget::Function {
                module_path: "t.echo".into(),
                name: "same".into(),
            },
            args: vec![MirExpr::Name("s".into())],
            ret: MirRetShape::Plain,
        };
        let out = inject_lifetime(
            vec![
                MirStmt::Set {
                    name: "xs".into(),
                    value: MirExpr::ListLit(vec![]),
                    span: None,
                },
                MirStmt::If {
                    arms: vec![(
                        MirExpr::ConstBool(true),
                        vec![MirStmt::ListPush {
                            base: MirExpr::Name("xs".into()),
                            value: MirExpr::ListLit(vec![call]),
                        }],
                    )],
                    else_body: None,
                },
            ],
            &BodyTypes::default(),
        );
        let Some(MirStmt::If { arms, .. }) = out.iter().find(|s| matches!(s, MirStmt::If { .. }))
        else {
            panic!("no if: {out:?}");
        };
        let arm = &arms[0].1;
        let reg = arm
            .iter()
            .position(|s| matches!(s, MirStmt::ScopeRegister { value: MirExpr::Name(n) } if n.starts_with("__store")));
        let promote = arm
            .iter()
            .position(|s| matches!(s, MirStmt::ScopePromote { value: MirExpr::Name(n), .. } if n.starts_with("__store")));
        assert!(
            matches!((reg, promote), (Some(r), Some(p)) if r < p),
            "register, then promote: {arm:?}"
        );
    }

    /// A condition that builds a literal is tested inside the iteration scope, so
    /// what it builds is freed each iteration; one over names or only calling
    /// stays in the header.
    #[test]
    fn an_owning_loop_condition_runs_in_the_iteration_scope() {
        let call = MirExpr::Call {
            target: CallTarget::Function {
                module_path: "t.echo".into(),
                name: "more".into(),
            },
            args: vec![MirExpr::StringLit {
                bytes: b"x".to_vec(),
            }],
            ret: MirRetShape::Plain,
        };
        let out = inject_lifetime(
            vec![MirStmt::Loop {
                cond: Some(call),
                body: vec![],
            }],
            &BodyTypes::default(),
        );
        let Some(MirStmt::Loop { cond, body }) =
            out.iter().find(|s| matches!(s, MirStmt::Loop { .. }))
        else {
            panic!("no loop: {out:?}");
        };
        assert!(cond.is_none(), "{out:?}");
        assert!(
            matches!(
                &body[..],
                [MirStmt::ScopeEnter { .. }, MirStmt::If { else_body: Some(e), .. }, ..]
                    if matches!(&e[..], [.., MirStmt::Break])
            ),
            "test first, inside the iteration scope: {body:?}"
        );

        // Over names, or only calling: the condition stays in the header.
        let only_calls = MirExpr::Call {
            target: CallTarget::Function {
                module_path: "t.echo".into(),
                name: "more".into(),
            },
            args: vec![MirExpr::Name("xs".into())],
            ret: MirRetShape::Plain,
        };
        for cond in [MirExpr::Name("go".into()), only_calls] {
            let out = inject_lifetime(
                vec![MirStmt::Loop {
                    cond: Some(cond),
                    body: vec![],
                }],
                &BodyTypes::default(),
            );
            assert!(
                out.iter()
                    .any(|s| matches!(s, MirStmt::Loop { cond: Some(_), .. })),
                "{out:?}"
            );
        }
    }

    #[test]
    fn no_demote_when_used_after_loop() {
        let body = vec![
            MirStmt::Set {
                name: "xs".into(),
                value: MirExpr::ListLit(vec![MirExpr::ConstI64(1)]),
                span: None,
            },
            MirStmt::Loop {
                cond: Some(MirExpr::ConstI64(0)),
                body: vec![MirStmt::Eval(MirExpr::Name("xs".into()))],
            },
            MirStmt::ReturnOk(MirExpr::Name("xs".into()), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            !promotes.iter().any(|(n, t)| n == "xs" && *t != ROOT_SCOPE),
            "must not demote xs when used after: {promotes:?}"
        );
    }

    #[test]
    fn no_demote_when_aliased_peer_used_after() {
        // $ a = [10, 20]; ~ b = a; if { use b }; use a after
        // Demoting b would free a's handle under immediate free → UAF.
        let body = vec![
            MirStmt::Set {
                name: "a".into(),
                value: MirExpr::ListLit(vec![MirExpr::ConstI64(10), MirExpr::ConstI64(20)]),
                span: None,
            },
            MirStmt::Set {
                name: "b".into(),
                value: MirExpr::Name("a".into()),
                span: None,
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::Eval(MirExpr::Name("b".into()))],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("a".into()), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            !promotes
                .iter()
                .any(|(n, t)| (n == "a" || n == "b") && *t != ROOT_SCOPE),
            "must not demote aliased a/b when a used after: {promotes:?}\n{out:?}"
        );
    }

    #[test]
    fn no_demote_after_list_push_into_holder() {
        // holder=[]; xs=[7]; ListPush(holder, xs); if { use xs }; return holder
        // Demoting xs would free the element while holder still holds it.
        let body = vec![
            MirStmt::Set {
                name: "holder".into(),
                value: MirExpr::ListLit(vec![]),
                span: None,
            },
            MirStmt::Set {
                name: "xs".into(),
                value: MirExpr::ListLit(vec![MirExpr::ConstI64(7)]),
                span: None,
            },
            MirStmt::ListPush {
                base: MirExpr::Name("holder".into()),
                value: MirExpr::Name("xs".into()),
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::Eval(MirExpr::Name("xs".into()))],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("holder".into()), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            !promotes.iter().any(|(n, t)| n == "xs" && *t != ROOT_SCOPE),
            "must not demote xs after ListPush into holder: {promotes:?}\n{out:?}"
        );
    }

    #[test]
    fn return_scalar_from_index_materializes_before_scope_exit() {
        // `$ xs = [7, 8, 9]; ^ xs[0] + xs[2]` — Binary is not managed, but must
        // still evaluate while `xs` is live (before root ScopeExit).
        let body = vec![
            MirStmt::Set {
                name: "xs".into(),
                value: MirExpr::ListLit(vec![
                    MirExpr::ConstI64(7),
                    MirExpr::ConstI64(8),
                    MirExpr::ConstI64(9),
                ]),
                span: None,
            },
            MirStmt::ReturnOk(
                MirExpr::Binary {
                    op: echo_ast::BinaryOp::Add,
                    left: Box::new(MirExpr::Index {
                        base: Box::new(MirExpr::Name("xs".into())),
                        index: Box::new(MirExpr::ConstI64(0)),
                    }),
                    right: Box::new(MirExpr::Index {
                        base: Box::new(MirExpr::Name("xs".into())),
                        index: Box::new(MirExpr::ConstI64(2)),
                    }),
                },
                None,
            ),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        // Find root ScopeExit then ReturnOk — a Set of the return temp must
        // appear before that exit.
        let mut saw_ret_set = false;
        let mut exit_before_eval = false;
        for s in &out {
            match s {
                MirStmt::Set { name, value, .. }
                    if name.starts_with("__ret_") && matches!(value, MirExpr::Binary { .. }) =>
                {
                    saw_ret_set = true;
                }
                MirStmt::ScopeExit { id } if *id == ROOT_SCOPE => {
                    if !saw_ret_set {
                        exit_before_eval = true;
                    }
                }
                MirStmt::ReturnOk(..) => {}
                _ => {}
            }
        }
        assert!(
            saw_ret_set && !exit_before_eval,
            "return binary must Set temp before root ScopeExit\n{out:?}"
        );
    }

    #[test]
    fn no_demote_after_field_set_escape() {
        // s = struct; xs = []; FieldSet(s, f, xs); if { use xs }; return s
        let body = vec![
            MirStmt::Set {
                name: "s".into(),
                value: MirExpr::StructLit {
                    type_name: String::new(),
                    fields: vec![],
                },
                span: None,
            },
            MirStmt::Set {
                name: "xs".into(),
                value: MirExpr::ListLit(vec![]),
                span: None,
            },
            MirStmt::FieldSet {
                base: MirExpr::Name("s".into()),
                field: "f".into(),
                value: MirExpr::Name("xs".into()),
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::Eval(MirExpr::Name("xs".into()))],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("s".into()), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            !promotes.iter().any(|(n, t)| n == "xs" && *t != ROOT_SCOPE),
            "must not demote xs after FieldSet into s: {promotes:?}\n{out:?}"
        );
    }

    #[test]
    fn no_demote_alias_even_if_peer_unused_after_name_only() {
        // b used in if, a never used after — still unsafe to demote only by name-use
        // of b without unique ownership (a remains a live name holding the handle).
        // We refuse demotion of any non-unique name.
        let body = vec![
            MirStmt::Set {
                name: "a".into(),
                value: MirExpr::ListLit(vec![MirExpr::ConstI64(1)]),
                span: None,
            },
            MirStmt::Set {
                name: "b".into(),
                value: MirExpr::Name("a".into()),
                span: None,
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::Eval(MirExpr::Name("b".into()))],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            !promotes
                .iter()
                .any(|(n, t)| (n == "a" || n == "b") && *t != ROOT_SCOPE),
            "aliased names must not demote without unique ownership: {promotes:?}"
        );
    }

    #[test]
    fn return_err_exits_all_open_scopes() {
        let body = vec![MirStmt::If {
            arms: vec![(
                MirExpr::ConstI64(1),
                vec![MirStmt::ReturnErr(MirExpr::StringLit {
                    bytes: b"e".to_vec(),
                })],
            )],
            else_body: None,
        }];
        let out = inject_lifetime(body, &BodyTypes::default());
        let arm = match &out[1] {
            MirStmt::If { arms, .. } => &arms[0].1,
            o => panic!("expected If, got {o:?}"),
        };
        let exits: Vec<u32> = arm
            .iter()
            .filter_map(|s| match s {
                MirStmt::ScopeExit { id } => Some(*id),
                _ => None,
            })
            .collect();
        assert!(
            exits.len() >= 2,
            "return err must exit if + root: arm={arm:?}"
        );
        assert!(exits.contains(&ROOT_SCOPE));
        assert!(arm.iter().any(|s| matches!(s, MirStmt::ReturnErr(_))));
    }

    #[test]
    fn break_exits_if_and_loop_scopes_in_cfg() {
        let body = vec![
            MirStmt::Loop {
                cond: None,
                body: vec![MirStmt::If {
                    arms: vec![(
                        MirExpr::ConstI64(1),
                        vec![
                            // Something the arm owns, so its scope is real.
                            MirStmt::Set {
                                name: "s".into(),
                                value: MirExpr::ListLit(vec![]),
                                span: None,
                            },
                            MirStmt::Break,
                        ],
                    )],
                    else_body: None,
                }],
            },
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let arm = {
            fn find_break_arm(stmts: &[MirStmt]) -> Option<&[MirStmt]> {
                for s in stmts {
                    match s {
                        MirStmt::If { arms, .. } => {
                            for (_, b) in arms {
                                if b.iter().any(|x| matches!(x, MirStmt::Break)) {
                                    return Some(b.as_slice());
                                }
                                if let Some(a) = find_break_arm(b) {
                                    return Some(a);
                                }
                            }
                        }
                        MirStmt::Loop { body, .. } | MirStmt::ForIn { body, .. } => {
                            if let Some(a) = find_break_arm(body) {
                                return Some(a);
                            }
                        }
                        _ => {}
                    }
                }
                None
            }
            find_break_arm(&out).expect("break arm")
        };
        assert!(
            arm.iter().any(|s| matches!(s, MirStmt::ScopeExit { .. })),
            "arm missing ScopeExit before break: {arm:?}"
        );
        assert!(arm.iter().any(|s| matches!(s, MirStmt::Break)));

        let cfg = structured_to_cfg(&out, MirRetShape::Plain);
        // Any block that enters a non-root scope and breaks must also exit that scope.
        let mut ok = false;
        for b in &cfg.blocks {
            let enters: Vec<u32> = b
                .ops
                .iter()
                .filter_map(|op| match op {
                    crate::MirOp::ScopeEnter { id } if *id != 0 => Some(*id),
                    _ => None,
                })
                .collect();
            for id in enters {
                let has_exit = b
                    .ops
                    .iter()
                    .any(|op| matches!(op, crate::MirOp::ScopeExit { id: e } if *e == id));
                if has_exit {
                    ok = true;
                }
            }
        }
        assert!(ok, "expected enter+exit of nested scope on cfg path");

        let cfg2 = crate::construct_ssa(cfg, &[]);
        let (cfg2, reprs) = crate::analyze_reprs(cfg2, &[]);
        let (cfg2, _reprs) = crate::simplify_local(cfg2, reprs);
        let mut ok2 = false;
        for b in &cfg2.blocks {
            for op in &b.ops {
                if let crate::MirOp::ScopeEnter { id } = op {
                    if *id != 0
                        && b.ops
                            .iter()
                            .any(|o| matches!(o, crate::MirOp::ScopeExit { id: e } if e == id))
                    {
                        ok2 = true;
                    }
                }
            }
        }
        assert!(ok2, "ScopeExit stripped after SSA/simplify");
    }

    #[test]
    fn inject_nested_for_in_return_versions_indices() {
        use crate::cfg::structured_to_cfg;
        use crate::ssa::construct_ssa;
        use crate::{MirExpr, MirRetShape, MirStmt, inject_lifetime};
        let body = inject_lifetime(
            vec![
                MirStmt::ForIn {
                    item: "chain".into(),
                    iter: MirExpr::Name("buckets".into()),
                    body: vec![MirStmt::ForIn {
                        item: "e".into(),
                        iter: MirExpr::Name("chain".into()),
                        body: vec![MirStmt::ReturnOk(MirExpr::ConstBool(true), None)],
                    }],
                },
                MirStmt::ReturnOk(MirExpr::ConstBool(false), None),
            ],
            &BodyTypes::default(),
        );
        let cfg = structured_to_cfg(&body, MirRetShape::Plain);
        let ssa = construct_ssa(cfg, &["buckets".into()]);
        fn walk_expr(e: &MirExpr, bad: &mut Vec<String>) {
            match e {
                MirExpr::Name(n) if n.starts_with("__i_") && !n.contains('@') => {
                    bad.push(n.clone())
                }
                MirExpr::Binary { left, right, .. } => {
                    walk_expr(left, bad);
                    walk_expr(right, bad);
                }
                MirExpr::PrimCall { args, .. } => {
                    for a in args {
                        walk_expr(a, bad);
                    }
                }
                MirExpr::Unary { expr, .. } | MirExpr::Cast { expr, .. } => walk_expr(expr, bad),
                _ => {}
            }
        }
        let mut bad = Vec::new();
        for b in &ssa.blocks {
            for op in &b.ops {
                match op {
                    crate::MirOp::Set { value, .. } => walk_expr(value, &mut bad),
                    crate::MirOp::ScopeRegister { value, .. }
                    | crate::MirOp::ScopePromote { value, .. }
                    | crate::MirOp::ScopeDisown { value }
                    | crate::MirOp::ScopeRelease { value } => walk_expr(value, &mut bad),
                    crate::MirOp::Eval(e) => walk_expr(e, &mut bad),
                    _ => {}
                }
            }
            match &b.term {
                crate::Terminator::Branch { cond, .. } => walk_expr(cond, &mut bad),
                crate::Terminator::ReturnOk(e, _) | crate::Terminator::ReturnErr(e) => {
                    walk_expr(e, &mut bad)
                }
                _ => {}
            }
        }
        assert!(
            bad.is_empty(),
            "unversioned __i_* after SSA: {bad:?}\ncfg={ssa:#?}"
        );
    }

    #[test]
    fn inject_wraps_root_and_if() {
        let body = vec![
            MirStmt::Set {
                name: "xs".into(),
                value: MirExpr::ListLit(vec![]),
                span: None,
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::Set {
                        name: "ys".into(),
                        value: MirExpr::ListLit(vec![]),
                        span: None,
                    }],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("xs".into()), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        assert!(matches!(out.first(), Some(MirStmt::ScopeEnter { id: 0 })));
        assert!(
            out.iter()
                .any(|s| matches!(s, MirStmt::ScopeRegister { .. }))
        );
        let has_arm_scope = out.iter().any(|s| match s {
            MirStmt::If { arms, .. } => arms
                .iter()
                .any(|(_, b)| b.iter().any(|x| matches!(x, MirStmt::ScopeEnter { id: 1 }))),
            _ => false,
        });
        assert!(has_arm_scope);
        assert!(out.iter().any(|s| matches!(s, MirStmt::ScopeDisown { .. })));
        assert!(
            out.iter()
                .any(|s| matches!(s, MirStmt::ScopeExit { id: 0 }))
        );
    }

    #[test]
    fn task_spawn_bind_is_scope_registered() {
        use std::path::PathBuf;
        let body = vec![
            MirStmt::TaskSpawn {
                module_path: PathBuf::from("t.echo"),
                body_symbol: "job".into(),
                bind: Some("h".into()),
            },
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        assert!(
            out.iter().any(|s| matches!(
                s,
                MirStmt::ScopeRegister {
                    value: MirExpr::Name(n)
                } if n == "h"
            )),
            "task handle must be registered: {out:?}"
        );
    }

    #[test]
    fn call_args_are_not_promoted_as_nested_into_result() {
        use crate::{CallTarget, MirExpr, MirRetShape, MirStmt};
        use std::path::PathBuf;
        // `$ st = f(path)` must register `st` but must NOT ScopePromote `path`.
        // Promoting call args re-homed the caller's string into the callee and
        // freed it on ScopeExit (fs.create_dir_all(root) wiped root).
        let body = vec![
            MirStmt::Set {
                name: "path".into(),
                value: MirExpr::StringLit {
                    bytes: b"/tmp/x".to_vec(),
                },
                span: None,
            },
            MirStmt::Set {
                name: "st".into(),
                value: MirExpr::Call {
                    target: CallTarget::Runtime {
                        export: "fs_create_dir_all".into(),
                    },
                    args: vec![MirExpr::Name("path".into())],
                    ret: MirRetShape::Plain,
                },
                span: None,
            },
            MirStmt::ReturnOk(MirExpr::Name("path".into()), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let promotes_path = out.iter().any(|s| match s {
            MirStmt::ScopePromote {
                value: MirExpr::Name(n),
                ..
            } if n == "path" => true,
            _ => false,
        });
        assert!(
            !promotes_path,
            "must not promote call-arg path into result ownership: {out:?}"
        );
        assert!(
            nested_owned_names_in_expr(&MirExpr::Call {
                target: CallTarget::Function {
                    module_path: PathBuf::from("m"),
                    name: "f".into(),
                },
                args: vec![MirExpr::Name("path".into())],
                ret: MirRetShape::Plain,
            })
            .is_empty()
        );
    }

    #[test]
    fn create_dir_all_shape_does_not_promote_path() {
        use crate::{CallTarget, MirExpr, MirRetShape, MirStmt};
        use echo_ast::BinaryOp;
        // Mirrors std/fs create_dir_all:
        //   $ st = runtime.fs_create_dir_all(path)
        //   ? st < 0 { ! "..." }
        //   ^
        let body = vec![
            MirStmt::Set {
                name: "st".into(),
                value: MirExpr::Call {
                    target: CallTarget::Runtime {
                        export: "fs_create_dir_all".into(),
                    },
                    args: vec![MirExpr::Name("path".into())],
                    ret: MirRetShape::Plain,
                },
                span: None,
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::Binary {
                        op: BinaryOp::Lt,
                        left: Box::new(MirExpr::Name("st".into())),
                        right: Box::new(MirExpr::ConstI64(0)),
                    },
                    vec![MirStmt::ReturnErr(MirExpr::StringLit {
                        bytes: b"create_dir_all failed".to_vec(),
                    })],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let promotes: Vec<_> = out
            .iter()
            .filter_map(|s| match s {
                MirStmt::ScopePromote {
                    value: MirExpr::Name(n),
                    target,
                } => Some((n.clone(), *target)),
                _ => None,
            })
            .collect();
        assert!(
            !promotes.iter().any(|(n, _)| n == "path"),
            "create_dir_all shape must not promote path: {promotes:?}\nout={out:?}"
        );
    }

    #[test]
    fn return_call_materializes_once() {
        use crate::{CallTarget, MirExpr, MirRetShape, MirStmt};
        use std::path::PathBuf;
        let body = vec![MirStmt::ReturnOk(
            MirExpr::Call {
                target: CallTarget::Function {
                    module_path: PathBuf::from("m"),
                    name: "keys".into(),
                },
                args: vec![MirExpr::Name("t".into())],
                ret: MirRetShape::Plain,
            },
            None,
        )];
        let out = inject_lifetime(body, &BodyTypes::default());
        let sets: Vec<_> = out
            .iter()
            .filter_map(|s| match s {
                MirStmt::Set { name, value, .. } => Some((name.clone(), value.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(sets.len(), 1, "expected one temp bind, got {out:?}");
        assert!(sets[0].0.starts_with("__ret_"), "{:?}", sets[0].0);
        let returns: Vec<_> = out
            .iter()
            .filter(|s| matches!(s, MirStmt::ReturnOk(..)))
            .collect();
        assert_eq!(returns.len(), 1);
        match &returns[0] {
            MirStmt::ReturnOk(MirExpr::Name(n), _) => assert_eq!(n, &sets[0].0),
            other => panic!("return should be name, got {other:?}"),
        }
        fn count_calls(e: &MirExpr) -> usize {
            match e {
                MirExpr::Call { args, .. } => 1 + args.iter().map(count_calls).sum::<usize>(),
                MirExpr::FieldGet { base, .. } => count_calls(base),
                _ => 0,
            }
        }
        let mut n_calls = 0;
        for s in &out {
            match s {
                MirStmt::Set { value, .. } => n_calls += count_calls(value),
                MirStmt::ScopeDisown { value } => n_calls += count_calls(value),
                MirStmt::ReturnOk(e, _) | MirStmt::ReturnErr(e) => n_calls += count_calls(e),
                _ => {}
            }
        }
        assert_eq!(n_calls, 1, "call must appear once, out={out:?}");
    }

    /// Two sibling blocks bind the same name to a fresh value. Each bind is new: the second
    /// must not be promoted into the first block's scope, which has already exited.
    #[test]
    fn sibling_blocks_bind_the_same_name_afresh() {
        let bind_in_block = || MirStmt::If {
            arms: vec![(
                MirExpr::ConstI64(1),
                vec![MirStmt::Set {
                    name: "x".into(),
                    value: MirExpr::ListLit(vec![MirExpr::ConstI64(1)]),
                    span: None,
                }],
            )],
            else_body: None,
        };
        let body = vec![
            bind_in_block(),
            bind_in_block(),
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            promotes.is_empty(),
            "a fresh bind in a sibling block promotes nowhere: {promotes:?}\n{out:?}"
        );
    }

    /// The same for loops (each loop body is its own scope), and a name bound in a block must
    /// not outlive it in the bind-owner table.
    #[test]
    fn closed_scope_forgets_its_names() {
        let mut ctx = Ctx {
            open: vec![ROOT_SCOPE, 1],
            loop_scopes: vec![],
            next_id: 2,
            owners: HashMap::new(),
            synthetic: HashMap::new(),
            types: BodyTypes::default(),
        };
        ctx.introduce("inner", 1);
        ctx.introduce("outer", ROOT_SCOPE);
        ctx.close_scope();
        assert_eq!(ctx.open, vec![ROOT_SCOPE]);
        assert_eq!(ctx.owner("inner"), None);
        assert_eq!(ctx.owner("outer"), Some(ROOT_SCOPE));
    }

    /// `~ xs[i()] = tick()` in a nested scope: the promote and the store share
    /// one evaluation of each operand (echo26 `run/list/013`).
    #[test]
    fn store_promote_evaluates_operands_once() {
        let call = |name: &str| MirExpr::Call {
            target: CallTarget::Function {
                module_path: "m.echo".into(),
                name: name.into(),
            },
            args: vec![],
            ret: MirRetShape::Plain,
        };
        let body = vec![
            MirStmt::Set {
                name: "xs".into(),
                value: MirExpr::ListLit(vec![MirExpr::ConstI64(0)]),
                span: None,
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstBool(true),
                    vec![MirStmt::IndexSet {
                        base: MirExpr::Name("xs".into()),
                        index: call("i"),
                        value: call("tick"),
                    }],
                )],
                else_body: None,
            },
        ];
        let out = format!("{:?}", inject_lifetime(body, &BodyTypes::default()));
        assert_eq!(out.matches("name: \"tick\"").count(), 1, "{out}");
        assert_eq!(out.matches("name: \"i\"").count(), 1, "{out}");
        assert!(out.contains("ScopePromote"), "{out}");
        let i = out.find("name: \"i\"").unwrap();
        let tick = out.find("name: \"tick\"").unwrap();
        assert!(i < tick, "index is evaluated before the value: {out}");
    }

    #[test]
    fn field_store_promotes_to_base_bind_scope() {
        let body = vec![
            MirStmt::Set {
                name: "holder".into(),
                value: MirExpr::ListLit(vec![]),
                span: None,
            },
            MirStmt::If {
                arms: vec![(
                    MirExpr::ConstI64(1),
                    vec![MirStmt::ListPush {
                        base: MirExpr::Name("holder".into()),
                        value: MirExpr::ListLit(vec![MirExpr::ConstI64(9)]),
                    }],
                )],
                else_body: None,
            },
            MirStmt::ReturnOk(MirExpr::ConstI64(0), None),
        ];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        assert!(
            promotes.iter().any(|(_, t)| *t == ROOT_SCOPE),
            "list push into root holder must promote to root: {promotes:?}\n{out:?}"
        );
    }

    #[test]
    fn mid_scope_bind_promote_not_forced_to_root() {
        // Introduce holder inside outer if (scope 1); reassign from nested if (scope 2).
        // Promote target must be scope 1, not root.
        let body = vec![MirStmt::If {
            arms: vec![(
                MirExpr::ConstI64(1),
                vec![
                    MirStmt::Set {
                        name: "holder".into(),
                        value: MirExpr::ListLit(vec![]),
                        span: None,
                    },
                    MirStmt::If {
                        arms: vec![(
                            MirExpr::ConstI64(1),
                            vec![
                                MirStmt::Set {
                                    name: "xs".into(),
                                    value: MirExpr::ListLit(vec![MirExpr::ConstI64(1)]),
                                    span: None,
                                },
                                MirStmt::Set {
                                    name: "holder".into(),
                                    value: MirExpr::Name("xs".into()),
                                    span: None,
                                },
                            ],
                        )],
                        else_body: None,
                    },
                ],
            )],
            else_body: None,
        }];
        let out = inject_lifetime(body, &BodyTypes::default());
        let mut promotes = Vec::new();
        walk_promotes(&out, &mut promotes);
        // holder introduced at scope 1; promote of holder should target 1, not 0.
        let holder_targets: Vec<u32> = promotes
            .iter()
            .filter(|(n, _)| n == "holder")
            .map(|(_, t)| *t)
            .collect();
        assert!(
            holder_targets.iter().any(|t| *t == 1),
            "holder promote must target mid scope 1, got {holder_targets:?} all={promotes:?}"
        );
        assert!(
            !holder_targets.iter().any(|t| *t == ROOT_SCOPE),
            "holder must not force-promote to root when bind lives at scope 1: {holder_targets:?}"
        );
    }
}
