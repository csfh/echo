//! Kind inference over a file (v1: widths, casts, structs, result/option).

use std::collections::HashMap;

use echo_ast::{
    BinaryOp, BindLeader, Expr, File, Ident, LoopKind, MatchArmKind, Stmt, StructStmt, UnaryOp,
    Width,
};
use echo_diagnostics::{Diagnostic, Diagnostics};
use echo_source::Span;

use crate::effect::{ReturnShape, effects_in_stmts};
use crate::types::{Subst, Type, VarId};
use crate::unify::unify;
use crate::{
    BindingKind, DefId, ExportTypes, ImportedModule, Lifetime, RegionType, Resolution,
    StructMember, StructTypes,
};

/// Data field vs method slot on a `%` / `@` shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldSlot {
    /// Data field; `has_default` when the shape provides `= expr`.
    Data {
        has_default: bool,
    },
    Method,
}

struct Env {
    resolution: Resolution,
    scopes: Vec<HashMap<DefId, Type>>,
    /// Struct name → field name → type (vars until constrained).
    structs: HashMap<String, HashMap<String, Type>>,
    /// Struct name → member name → data vs method (for lit checking).
    struct_slots: HashMap<String, HashMap<String, FieldSlot>>,
    /// module → export → type
    modules: HashMap<String, HashMap<String, Type>>,
    subst: Subst,
    next_var: u32,
    diags: Diagnostics,
    fn_depth: u32,
    /// Nested `& { … }` effect blocks — result/option use payloads.
    effect_depth: u32,
    /// Expected return type of current function (if any).
    expected_ret: Option<Type>,
    /// `% Shape` name while inferring a method body (for `.` receiver).
    method_receiver: Option<String>,
    /// Every inferred expression type, keyed by the expression's span.
    /// Substitution is applied once at the end ([`TypeTable`]).
    types: HashMap<Span, Type>,
    /// Variables known only to be numbers (`a + b` with both unknown). They
    /// stay open so a later float use or call site can settle them, and
    /// default to Int at the end of the file ([`Env::default_numeric`]).
    numeric: Vec<Type>,
    /// Variables a method was called on (`c.value()` with `c` unknown).
    /// They stay open so a call site can give them their struct; still open
    /// at the end of the file, they become `value`.
    receivers: Vec<Type>,
    /// Variables a field was read from (`s.db` with `s` unknown). Fields are
    /// looked up by name, so these take any struct: call sites only propose
    /// one (see `candidates`).
    field_bases: Vec<Type>,
    /// `x.f` read before `x`'s struct was known: (`x`, `f`, the read's type).
    /// Resolved once `x` is a struct.
    pending_fields: Vec<(Type, String, Type, Span)>,
    /// Field-read parameter → the argument types its call sites passed.
    candidates: Vec<(VarId, Type)>,
}

impl Env {
    fn new(resolution: Resolution) -> Self {
        Self {
            resolution,
            scopes: vec![HashMap::new()],
            structs: HashMap::new(),
            struct_slots: HashMap::new(),
            modules: HashMap::new(),
            subst: Subst::new(),
            next_var: 0,
            diags: Diagnostics::new(),
            fn_depth: 0,
            effect_depth: 0,
            expected_ret: None,
            method_receiver: None,
            types: HashMap::new(),
            numeric: Vec::new(),
            receivers: Vec::new(),
            field_bases: Vec::new(),
            pending_fields: Vec::new(),
            candidates: Vec::new(),
        }
    }

    /// Is `v` still waiting for a use or call site to settle it (a number, or
    /// a struct a field was read from)?
    fn is_open_var(&self, v: VarId) -> bool {
        self.numeric
            .iter()
            .chain(&self.receivers)
            .chain(&self.field_bases)
            .any(|n| matches!(self.apply(n), Type::Var(w) if w == v))
    }

    /// Is `v` read with `.f` but neither called with `.m(…)` nor used as a
    /// number? Then call sites propose its struct instead of unifying.
    fn is_field_only(&self, v: VarId) -> bool {
        let is = |list: &[Type]| {
            list.iter()
                .any(|n| matches!(self.apply(n), Type::Var(w) if w == v))
        };
        is(&self.field_bases) && !is(&self.receivers) && !is(&self.numeric)
    }

    /// Settle field-read parameters from their call sites and resolve field
    /// reads whose base became a struct, until nothing changes.
    ///
    /// A parameter every call site passes the same `%` struct to is that
    /// struct (`execute(state, …)` inside a `% store` arm makes `s.db` the
    /// `store`'s `db`). Two structs, or anything else, make it a dynamic
    /// `value`: its fields are still read by name.
    fn settle_fields(&mut self) {
        loop {
            let mut progress = false;
            let mut by_var: Vec<(VarId, Vec<Type>)> = Vec::new();
            for (v, t) in &self.candidates {
                if !matches!(self.apply(&Type::Var(*v)), Type::Var(w) if w == *v) {
                    continue;
                }
                let t = self.apply(t);
                match by_var.iter_mut().find(|(w, _)| w == v) {
                    Some((_, ts)) => ts.push(t),
                    None => by_var.push((*v, vec![t])),
                }
            }
            for (v, ts) in by_var {
                if ts.iter().any(|t| matches!(t, Type::Var(_))) {
                    continue;
                }
                let one = match ts.first() {
                    Some(Type::Named(n)) if ts.iter().all(|t| t == &ts[0]) => {
                        Type::Named(n.clone())
                    }
                    _ => Type::Value,
                };
                self.subst.insert(v, one);
                progress = true;
            }
            let pending = std::mem::take(&mut self.pending_fields);
            for (base, field, read, span) in pending {
                match self.apply(&base) {
                    Type::Var(_) => self.pending_fields.push((base, field, read, span)),
                    b @ (Type::Named(_) | Type::Anon(_)) => {
                        let t = field_type(self, &b, &field, span);
                        self.unify(&read, &t, span);
                        progress = true;
                    }
                    _ => {}
                }
            }
            if !progress {
                break;
            }
        }
    }

    /// Give each open variable in `vars` its default now (see `default_open`).
    fn close_vars(&mut self, vars: &[VarId]) {
        for v in vars {
            if !matches!(self.apply(&Type::Var(*v)), Type::Var(w) if w == *v) {
                continue;
            }
            let has = |list: &[Type]| {
                list.iter()
                    .any(|n| matches!(self.apply(n), Type::Var(w) if w == *v))
            };
            if has(&self.numeric) {
                self.subst.insert(*v, Type::Int);
            } else if has(&self.receivers) || has(&self.field_bases) {
                self.subst.insert(*v, Type::Value);
            }
        }
    }

    /// End of file: numbers nothing settled are integers (the untagged
    /// default); receivers and field bases nothing settled are dynamic
    /// `value`s.
    fn default_open(&mut self) {
        self.settle_fields();
        for (open, default) in [
            (std::mem::take(&mut self.field_bases), Type::Value),
            (std::mem::take(&mut self.numeric), Type::Int),
            (std::mem::take(&mut self.receivers), Type::Value),
        ] {
            for n in open {
                if let Type::Var(v) = self.apply(&n) {
                    self.subst.insert(v, default.clone());
                }
            }
        }
    }

    fn fresh(&mut self) -> Type {
        let id = VarId(self.next_var);
        self.next_var += 1;
        Type::Var(id)
    }

    /// A fresh copy of an imported export's type for one use. Each call of
    /// `math.min` gets its own result variable: a shared one let a float use
    /// at one call make every call a float (and MIR then unboxed an int).
    fn instantiate(&mut self, t: &Type) -> Type {
        let t = self.apply(t);
        let mut vars = Vec::new();
        collect_vars(&t, &mut vars);
        // One step per variable: an imported type is numbered elsewhere, so
        // its ids can overlap the fresh ones (`4 -> 3, 3 -> 4`), and chasing
        // a substitution would merge or loop.
        let renames: HashMap<VarId, Type> = vars.into_iter().map(|v| (v, self.fresh())).collect();
        rename_vars(&t, &renames)
    }

    fn push(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop(&mut self) {
        self.scopes.pop();
        if self.scopes.is_empty() {
            self.scopes.push(HashMap::new());
        }
    }

    fn bind(&mut self, span: Span, ty: Type) {
        if let Some(id) = self.resolution.id_at(span) {
            self.scopes.last_mut().unwrap().insert(id, ty.clone());
            // An arm may refine an existing scrutinee. Preserve the type
            // of the original occurrence outside the arm.
            if id.0 == span {
                self.types.insert(span, ty);
            }
        }
    }

    fn lookup(&self, span: Span) -> Option<Type> {
        let id = self.resolution.id_at(span)?;
        self.scopes
            .iter()
            .rev()
            .find_map(|s| s.get(&id))
            .map(|t| self.apply(t))
    }

    fn imported(&mut self, m: &Ident, field: &Ident, span: Span) -> Option<Type> {
        if self.resolution.at(m.span)?.binding != BindingKind::Module {
            return None;
        }
        let ty = self.modules.get(&m.name)?.get(&field.name)?.clone();
        let ty = self.instantiate(&ty);
        self.types.insert(m.span, Type::Module);
        self.types.insert(field.span, ty.clone());
        self.types.insert(span, ty.clone());
        Some(ty)
    }

    fn apply(&self, t: &Type) -> Type {
        self.subst.apply(t)
    }

    fn unify(&mut self, a: &Type, b: &Type, span: Span) -> Type {
        unify(&mut self.subst, a, b, span, &mut self.diags)
    }
}

/// Final inferred type of every expression in one file, keyed by span.
///
/// The single source of truth for value types after checking: lowering reads
/// it instead of re-deriving kinds from syntax or names. Keyed by the span of
/// each expression, and of each bind name and parameter where it is declared.
#[derive(Debug, Clone, Default)]
pub struct TypeTable {
    pub resolution: Resolution,
    exprs: HashMap<Span, Type>,
}

impl TypeTable {
    /// Type of the expression at `span`, if the checker saw one there.
    #[must_use]
    pub fn of(&self, span: Span) -> Option<&Type> {
        self.exprs
            .get(&span)
            .or_else(|| self.exprs.get(&self.resolution.id_at(span)?.0))
    }

    /// Resolve field tokens after inference, when receiver types have settled.
    /// A dynamic field with no known receiver has no unique definition.
    pub fn link_members(
        &mut self,
        modules: &HashMap<DefId, &HashMap<String, DefId>>,
        structs: &HashMap<String, HashMap<String, DefId>>,
        primary: &HashMap<String, DefId>,
    ) {
        for (span, name) in std::mem::take(&mut self.resolution.extensions) {
            if let Some(id) = primary.get(&name) {
                self.resolution.record(span, *id);
            }
        }
        for (field, base, name) in std::mem::take(&mut self.resolution.members) {
            let members = match self.of(base) {
                Some(Type::Named(ty)) => structs.get(ty),
                _ => self
                    .resolution
                    .id_at(base)
                    .and_then(|id| modules.get(&id).copied()),
            };
            if let Some(id) = members.and_then(|m| m.get(&name)) {
                self.resolution.record(field, *id);
            }
        }
    }

    /// Lifetime required at a typed occurrence. Actual heap ownership may be older.
    pub fn region_type(&self, span: Span) -> Option<RegionType<'_>> {
        let ty = self.of(span)?;
        let lifetime = if ty.is_plain_word() {
            Lifetime::Plain
        } else if let Some(d) = self.resolution.at(span) {
            if d.parameter {
                Lifetime::Borrowed(d.id)
            } else {
                Lifetime::Scope(d.region)
            }
        } else {
            self.resolution
                .sites
                .get(&span)
                .copied()
                .map_or(Lifetime::Dynamic, Lifetime::Scope)
        };
        Some(RegionType { ty, lifetime })
    }
}

/// Infer kinds for `file`: diagnostics plus the final type of every expression.
#[must_use]
pub fn infer_file(
    file: &File,
    modules: &[ImportedModule],
    structs: &StructTypes,
    resolution: Resolution,
) -> (Diagnostics, TypeTable, ExportTypes) {
    let mut env = setup_infer_env(file, modules, structs, resolution);
    let suites: Vec<&str> = modules
        .iter()
        .filter(|m| m.suite)
        .map(|m| m.name.as_str())
        .collect();
    let mut suite_calls = Vec::new();
    for stmt in &file.stmts {
        if registers_suite(stmt, &suites) {
            suite_calls.push(stmt);
        } else {
            infer_stmt(&mut env, stmt);
        }
    }
    // The file's own uses have settled what they can: close the types it
    // exports, then check its suites against them. Helpers only the suites
    // call stay open, so the suites settle those.
    env.settle_fields();
    let mut exported_vars = Vec::new();
    for name in exported_names(file) {
        if let Some(t) = env
            .resolution
            .root_binding(name)
            .and_then(|id| env.lookup(id.0))
        {
            collect_vars(&env.apply(&t), &mut exported_vars);
        }
        if let Some(members) = env.structs.get(name) {
            for t in members.values() {
                collect_vars(&env.apply(t), &mut exported_vars);
            }
        }
    }
    env.close_vars(&exported_vars);
    let exports = export_types(&env, file);
    for stmt in suite_calls {
        infer_stmt(&mut env, stmt);
    }
    env.default_open();
    let exprs = env
        .types
        .iter()
        .map(|(span, ty)| (*span, env.subst.apply(ty)))
        .collect();
    (
        env.diags,
        TypeTable {
            exprs,
            resolution: env.resolution,
        },
        exports,
    )
}

/// Names in the file's `\\ a, b` export lists.
fn exported_names(file: &File) -> impl Iterator<Item = &str> {
    file.stmts.iter().flat_map(|s| match s {
        Stmt::Export(e) => e.names.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
        _ => Vec::new(),
    })
}

/// A top-level call into the `std/test` module (`test.it(…)`, `test.bench(…)`).
fn registers_suite(stmt: &Stmt, suites: &[&str]) -> bool {
    let Stmt::Expr(Expr::Call { callee, .. }) = stmt else {
        return false;
    };
    let Expr::Field { base, .. } = callee.as_ref() else {
        return false;
    };
    matches!(base.as_ref(), Expr::Name(m) if suites.contains(&m.name.as_str()))
}

/// Types of the file's top-level binds and struct members, as they stand.
fn export_types(env: &Env, file: &File) -> ExportTypes {
    let mut out = ExportTypes::default();
    for stmt in &file.stmts {
        match stmt {
            Stmt::Bind(b) => {
                if let Some(t) = env.lookup(b.name.span) {
                    out.binds.insert(b.name.name.clone(), env.apply(&t));
                }
            }
            Stmt::Struct(st) | Stmt::StructExt(st) => {
                let name = &st.name.name;
                let (Some(tys), Some(slots)) = (env.structs.get(name), env.struct_slots.get(name))
                else {
                    continue;
                };
                let mut members: Vec<StructMember> = slots
                    .iter()
                    .filter_map(|(m, slot)| {
                        Some(StructMember {
                            name: m.clone(),
                            ty: env.apply(tys.get(m)?),
                            method: matches!(slot, FieldSlot::Method),
                            has_default: matches!(slot, FieldSlot::Data { has_default: true }),
                        })
                    })
                    .collect();
                members.sort_by(|a, b| a.name.cmp(&b.name));
                out.structs.insert(name.clone(), members);
            }
            _ => {}
        }
    }
    out
}

/// Infer the kind of the last top-level **expression statement** in `file`
/// (after prior statements), or `None` if the file does not end in a bare expr.
///
/// Used by the REPL eager-eval hint so previews show `i32` / `i64` correctly.
#[must_use]
pub fn infer_last_expr_type(file: &File, modules: &[ImportedModule]) -> Option<Type> {
    let (_, resolution) = crate::check::analyze(file, modules);
    let mut env = setup_infer_env(file, modules, &StructTypes::new(), resolution);
    let last = file.stmts.last()?;
    let Stmt::Expr(expr) = last else {
        return None;
    };
    for stmt in &file.stmts[..file.stmts.len() - 1] {
        infer_stmt(&mut env, stmt);
    }
    let ty = infer_expr(&mut env, expr);
    env.default_open();
    Some(env.apply(&ty))
}

fn setup_infer_env(
    file: &File,
    modules: &[ImportedModule],
    structs: &StructTypes,
    resolution: Resolution,
) -> Env {
    let mut env = Env::new(resolution);
    for (name, members) in structs {
        import_struct(&mut env, name, members);
    }

    for m in modules {
        let mut exports = HashMap::new();
        for e in &m.exports {
            let ty = match e.kind {
                BindingKind::Struct => Type::Named(e.name.clone()),
                BindingKind::Module => Type::Module,
                // The defining module's own type. Its variables are numbered
                // there: rename them into this file's numbering.
                _ if e.ty.is_some() => env.instantiate(e.ty.as_ref().unwrap()),
                _ => {
                    // Arity or return shape means this export is a function.
                    // Arity alone still builds `fn(value, …)` so a missing shape
                    // cannot monomorphize the name on the first call.
                    if e.return_shape.is_some() || e.arity.is_some() {
                        shape_to_fn_type(
                            &mut env,
                            e.return_shape.unwrap_or(ReturnShape::Plain),
                            e.arity,
                        )
                    } else {
                        env.fresh()
                    }
                }
            };
            exports.insert(e.name.clone(), ty);
        }
        env.modules.insert(m.name.clone(), exports);
        env.bind(m.span, Type::Module);
    }

    // Collect struct shapes (fields start as fresh vars).
    for stmt in &file.stmts {
        if let Stmt::Struct(s) | Stmt::StructExt(s) = stmt {
            register_struct(&mut env, s);
        }
    }

    env
}

/// Members of a struct checked in another file, so `m.put(…)` on a `map`
/// has the method's type. A local `@` extension adds to them later.
fn import_struct(env: &mut Env, name: &str, members: &[StructMember]) {
    for m in members {
        let ty = env.instantiate(&m.ty);
        env.structs
            .entry(name.to_string())
            .or_default()
            .entry(m.name.clone())
            .or_insert(ty);
        let slot = if m.method {
            FieldSlot::Method
        } else {
            FieldSlot::Data {
                has_default: m.has_default,
            }
        };
        env.struct_slots
            .entry(name.to_string())
            .or_default()
            .entry(m.name.clone())
            .or_insert(slot);
    }
}

fn register_struct(env: &mut Env, s: &StructStmt) {
    let sname = s.name.name.clone();
    for m in &s.members {
        if let Stmt::Bind(b) = m {
            let fname = b.name.name.clone();
            if let Some(Expr::Fn { params, body, .. }) = &b.init {
                let ft = infer_fn_type(env, params, body, Some(&sname));
                env.types.insert(b.name.span, ft.clone());
                env.structs
                    .entry(sname.clone())
                    .or_default()
                    .insert(fname.clone(), ft);
                env.struct_slots
                    .entry(sname.clone())
                    .or_default()
                    .entry(fname)
                    .or_insert(FieldSlot::Method);
            } else {
                // Field width/kind from default expression when present
                // (`~ v0 = <ui64> 0` → field is ui64 for loads/stores).
                let has_default = b.init.is_some();
                let ty = if let Some(init) = &b.init {
                    let t = infer_expr(env, init);
                    env.apply(&t)
                } else {
                    env.fresh()
                };
                env.structs
                    .entry(sname.clone())
                    .or_default()
                    .entry(fname.clone())
                    .or_insert(ty);
                env.struct_slots
                    .entry(sname.clone())
                    .or_default()
                    .entry(fname)
                    .or_insert(FieldSlot::Data { has_default });
            }
        }
    }
    // Do **not** pin free data fields to `value` here. Bare fields like
    // `map.table` stay open until method bodies constrain them (often to a
    // named struct). Key/value slots become `value` when method params that
    // unify with those fields are pinned after `infer_fn_type`.
    // Refresh stored field kinds after methods (subst may have pinned vars).
    if let Some(fields) = env.structs.get(&sname).cloned() {
        for (fname, ty) in fields {
            let is_data = env
                .struct_slots
                .get(&sname)
                .and_then(|m| m.get(&fname))
                .is_some_and(|s| matches!(s, FieldSlot::Data { .. }));
            if is_data {
                let applied = env.apply(&ty);
                env.structs
                    .entry(sname.clone())
                    .or_default()
                    .insert(fname, applied);
            }
        }
    }
    env.bind(s.name.span, Type::Named(sname));
}

fn shape_to_fn_type(env: &mut Env, shape: ReturnShape, arity: Option<usize>) -> Type {
    let ret = match shape {
        ReturnShape::Plain => env.fresh(),
        ReturnShape::Option => Type::option(env.fresh()),
        ReturnShape::Result => Type::result(env.fresh(), env.fresh()),
        ReturnShape::ResultOption => Type::result(Type::option(env.fresh()), env.fresh()),
    };
    Type::func_imported(arity, ret)
}

fn infer_stmt(env: &mut Env, stmt: &Stmt) {
    match stmt {
        Stmt::Bind(b) => {
            if let Some(Expr::Fn { params, body, span }) = &b.init {
                let ft = infer_fn_type(env, params, body, None);
                env.types.insert(*span, ft.clone());
                env.bind(b.name.span, ft);
            } else if let Some(init) = &b.init {
                let ty = infer_expr(env, init);
                env.types.insert(b.name.span, ty.clone());
                if b.leader == BindLeader::Tilde {
                    if let Some(old) = env.lookup(b.name.span) {
                        env.unify(&old, &ty, b.name.span);
                    } else {
                        env.bind(b.name.span, ty);
                    }
                } else {
                    env.bind(b.name.span, ty);
                }
            } else {
                // bare field in struct already registered; top-level bare rare
                let v = env.fresh();
                env.bind(b.name.span, v);
            }
        }
        Stmt::Assign(a) => {
            let vty = infer_expr(env, &a.value);
            match &a.target {
                echo_ast::AssignTarget::Name(n) => {
                    if let Some(old) = env.lookup(n.span) {
                        env.unify(&old, &vty, n.span);
                    }
                }
                echo_ast::AssignTarget::Field { base, field } => {
                    let bty = infer_expr(env, base);
                    let fty = field_type(env, &bty, &field.name, field.span);
                    env.unify(&fty, &vty, a.span);
                }
                echo_ast::AssignTarget::Index { base, index } => {
                    let bty = infer_expr(env, base);
                    if let Some(index) = index {
                        let ity = infer_expr(env, index);
                        env.unify(&ity, &Type::Int, index.span());
                    }
                    let elem = env.fresh();
                    env.unify(&bty, &Type::list(elem.clone()), base.span());
                    env.unify(&elem, &vty, a.span);
                }
            }
        }
        Stmt::Struct(s) | Stmt::StructExt(s) => {
            register_struct(env, s);
            env.push();
            for m in &s.members {
                // Methods were inferred by `register_struct` with `.` typed as
                // this struct. Inferring them again here, with no receiver,
                // overwrote their types (a float field read as Int in a method).
                if matches!(m, Stmt::Bind(b) if matches!(b.init, Some(Expr::Fn { .. }))) {
                    continue;
                }
                infer_stmt(env, m);
            }
            env.pop();
        }
        Stmt::If(s) => {
            let c = infer_expr(env, &s.cond);
            env.unify(&c, &Type::Bool, s.cond.span());
            infer_block(env, &s.body);
        }
        Stmt::ElseIf(s) => {
            let c = infer_expr(env, &s.cond);
            env.unify(&c, &Type::Bool, s.cond.span());
            infer_block(env, &s.body);
        }
        Stmt::Else(s) => infer_block(env, &s.body),
        Stmt::ErrorReturn(s) => {
            let t = infer_expr(env, &s.value);
            if let Some(ret) = env.expected_ret.clone() {
                // Result err payload
                if let Type::Result { err, .. } = env.apply(&ret) {
                    env.unify(&t, &err, s.span);
                }
            }
        }
        Stmt::Return(s) => {
            let t = match &s.value {
                Some(v) => infer_expr(env, v),
                None => Type::Unknown, // none / unit
            };
            if let Some(ret_ty) = env.expected_ret.clone() {
                let applied = env.apply(&ret_ty);
                match applied {
                    Type::Option(inner) => {
                        if s.value.is_none() {
                            // none
                        } else {
                            env.unify(&t, &inner, s.span);
                        }
                    }
                    Type::Result { ok, .. } => {
                        if s.value.is_none() {
                            // optional nesting
                        } else {
                            match env.apply(&ok) {
                                Type::Option(inner) => env.unify(&t, &inner, s.span),
                                other => env.unify(&t, &other, s.span),
                            };
                        }
                    }
                    other => {
                        if s.value.is_some() {
                            let tt = env.apply(&t);
                            // Named-struct return unions: widen return kind instead of mismatch.
                            let merged = match (other, tt) {
                                (Type::Named(a), Type::Named(b)) if a != b => {
                                    Some(Type::union_of([Type::Named(a), Type::Named(b)]))
                                }
                                (Type::Union(xs), Type::Named(b)) => Some(Type::union_of(
                                    xs.into_iter().chain(std::iter::once(Type::Named(b))),
                                )),
                                (Type::Named(a), Type::Union(ys)) => {
                                    Some(Type::union_of(std::iter::once(Type::Named(a)).chain(ys)))
                                }
                                (Type::Union(xs), Type::Union(ys)) => {
                                    Some(Type::union_of(xs.into_iter().chain(ys)))
                                }
                                (a, b) => {
                                    env.unify(&a, &b, s.span);
                                    None
                                }
                            };
                            if let Some(u) = merged {
                                if let Type::Var(v) = ret_ty {
                                    env.subst.insert(v, u.clone());
                                }
                                env.expected_ret = Some(u);
                            }
                        }
                    }
                }
            }
        }
        Stmt::Loop(s) => {
            match &s.kind {
                LoopKind::Infinite => {}
                LoopKind::While(e) => {
                    let t = infer_expr(env, e);
                    env.unify(&t, &Type::Bool, e.span());
                }
                LoopKind::For { item, iter } => {
                    let it = infer_expr(env, iter);
                    let it = env.apply(&it);
                    let elem = match it {
                        Type::Range => {
                            // Inclusive i64 range yields integers.
                            Type::Int
                        }
                        Type::List(e) => env.apply(&e),
                        other => {
                            let elem = env.fresh();
                            env.unify(&other, &Type::list(elem.clone()), iter.span());
                            elem
                        }
                    };
                    env.push();
                    env.bind(item.span, elem);
                    for st in &s.body {
                        infer_stmt(env, st);
                    }
                    env.pop();
                    return;
                }
            }
            infer_block(env, &s.body);
        }
        Stmt::Match(s) => {
            let scrut = infer_expr(env, &s.scrutinee);
            for arm in &s.arms {
                env.push();
                match &arm.kind {
                    MatchArmKind::Values(ps) => {
                        for p in ps {
                            // `lo..hi` arm: membership against an int scrutinee.
                            if matches!(p, Expr::Range { .. }) {
                                let _ = infer_expr(env, p);
                                env.unify(&scrut, &Type::Int, p.span());
                            } else {
                                let pt = infer_expr(env, p);
                                env.unify(&scrut, &pt, p.span());
                            }
                        }
                    }
                    MatchArmKind::Type { name } => {
                        // Refine name scrutinee to this struct type for the arm body.
                        if let Expr::Name(scrutinee) = &s.scrutinee {
                            env.bind(scrutinee.span, Type::Named(name.name.clone()));
                        }
                    }
                    MatchArmKind::BindOk { name } => {
                        let payload = match env.apply(&scrut) {
                            Type::Option(t) => env.apply(&t),
                            Type::Result { ok, .. } => env.apply(&ok),
                            _ => env.fresh(),
                        };
                        env.bind(name.span, payload);
                    }
                    MatchArmKind::BindErr { name } => {
                        let payload = match env.apply(&scrut) {
                            Type::Result { err, .. } => env.apply(&err),
                            _ => env.fresh(),
                        };
                        env.bind(name.span, payload);
                    }
                    MatchArmKind::Default => {}
                }
                for st in &arm.body {
                    infer_stmt(env, st);
                }
                env.pop();
            }
        }
        Stmt::Break { .. } | Stmt::Continue { .. } | Stmt::Import(_) | Stmt::Export(_) => {}
        Stmt::TaskSpawn(s) => {
            let result = match &s.body {
                echo_ast::TaskBody::Block(body) => {
                    let slot = with_own_return(env, |env| infer_block(env, body));
                    joined(slot, body)
                }
                echo_ast::TaskBody::Call(e) => match infer_expr(env, e) {
                    // A fallible call's join yields its result to match.
                    Type::Result { .. } | Type::Option(_) => Type::Value,
                    t => t,
                },
                echo_ast::TaskBody::Closure { captures, body } => {
                    // A capture is shared by reference: inside the body it has
                    // its outer type (a fresh variable let a use re-type it).
                    let outer: Vec<Type> = captures
                        .iter()
                        .map(|c| {
                            env.resolution
                                .at(c.span)
                                .and_then(|d| d.captured)
                                .and_then(|id| env.lookup(id.0))
                                .unwrap_or_else(|| env.fresh())
                        })
                        .collect();
                    env.push();
                    for (c, t) in captures.iter().zip(outer) {
                        env.bind(c.span, t);
                    }
                    let slot = with_own_return(env, |env| {
                        for st in body {
                            infer_stmt(env, st);
                        }
                    });
                    env.pop();
                    joined(slot, body)
                }
            };
            if let Some(name) = &s.bind {
                env.bind(name.span, Type::Task(Box::new(result)));
            }
        }
        Stmt::EffectBlock(s) => {
            env.push();
            env.effect_depth += 1;
            with_own_return(env, |env| {
                for st in &s.body {
                    infer_stmt(env, st);
                }
            });
            env.effect_depth -= 1;
            env.pop();
            if let Some(name) = &s.bind {
                // Outcome is dynamic value (ok payload or err payload).
                env.bind(name.span, Type::Value);
            }
        }
        Stmt::TaskJoin(s) => match &s.kind {
            echo_ast::TaskJoinKind::Block { bind, body } => {
                let slot = with_own_return(env, |env| infer_block(env, body));
                if let Some(name) = bind {
                    env.bind(name.span, joined(slot, body));
                }
            }
            echo_ast::TaskJoinKind::Handle { bind, handle } => {
                let h = infer_expr(env, handle);
                let result = env.fresh();
                env.unify(&h, &Type::Task(Box::new(result.clone())), handle.span());
                if let Some(name) = bind {
                    let result = env.apply(&result);
                    env.bind(name.span, result);
                }
            }
        },
        Stmt::MultiBind(m) => {
            for b in m.clone().into_binds() {
                infer_stmt(env, &Stmt::Bind(b));
            }
        }
        Stmt::Expr(e) => {
            let _ = infer_expr(env, e);
        }
    }
}

/// `^` inside a task body, an immediate `-` block or an `&` block ends that
/// block, not the function around it (`docs/syntax.md`), so it must not unify
/// with the function's return type. (It did: a function that spawned a task
/// returning an int and then returned the handle was typed as returning Int.)
///
/// Returns the block's own return type.
fn with_own_return(env: &mut Env, f: impl FnOnce(&mut Env)) -> Type {
    let own = env.fresh();
    let prev = env.expected_ret.replace(own.clone());
    f(env);
    env.expected_ret = prev;
    env.apply(&own)
}

/// What joining a block yields: its `^` type when the block is plain. A block
/// with `!` or bare `^` joins to a result/option to match, which `task` does
/// not model yet, so it stays dynamic (`value`).
fn joined(slot: Type, body: &[Stmt]) -> Type {
    match crate::effects_in_stmts(body).shape() {
        crate::ReturnShape::Plain => slot,
        _ => Type::Value,
    }
}

fn infer_block(env: &mut Env, body: &[Stmt]) {
    env.push();
    for st in body {
        infer_stmt(env, st);
    }
    env.pop();
}

fn infer_fn_type(
    env: &mut Env,
    params: &[echo_ast::Ident],
    body: &[Stmt],
    receiver_struct: Option<&str>,
) -> Type {
    let effects = effects_in_stmts(body);
    let shape = effects.shape();
    let param_tys: Vec<Type> = params.iter().map(|_| env.fresh()).collect();
    let ret = match shape {
        ReturnShape::Plain => env.fresh(),
        ReturnShape::Option => Type::option(env.fresh()),
        ReturnShape::Result => Type::result(env.fresh(), env.fresh()),
        ReturnShape::ResultOption => Type::result(Type::option(env.fresh()), env.fresh()),
    };

    env.push();
    env.fn_depth += 1;
    let prev = env.expected_ret.replace(ret.clone());
    let prev_recv = env.method_receiver.take();
    if let Some(sname) = receiver_struct {
        env.method_receiver = Some(sname.to_string());
    }
    for (p, t) in params.iter().zip(param_tys.iter()) {
        env.bind(p.span, t.clone());
    }
    for st in body {
        infer_stmt(env, st);
    }
    env.expected_ret = prev;
    env.method_receiver = prev_recv;
    env.fn_depth -= 1;
    env.pop();

    // Free **params** only: unconstrained after body (eq / store / passthrough)
    // become `value` so call sites stay polymorphic. Do **not** pin return vars
    // blindly — that poisoned `^ .` methods before receiver was Named.
    //
    // **Containers:** unconstrained list/option element free vars pin to
    // `unknown`, not `value`. Pinning them to `value` rewrote the caller's note
    // on the same variable after structural uses like `count(xs)` (for-in only),
    // so later `xs[i] > xs[j]` failed. A call must not change how we treat the
    // argument's values outside the callee.
    let params_applied: Vec<Type> = param_tys.iter().map(|p| env.apply(p)).collect();
    for p in &params_applied {
        pin_free_param_vars(env, p);
    }
    // Fall-off only: a plain method with no `^` / `!` returns `.` so
    // `c.inc().n` types (docs/semantics.md). Explicit `^ expr` always wins —
    // even when the expr is still a free var (an import with no known type
    // returns one; pinning those methods to the receiver broke
    // `hash_table.hash_key` → `^ hash.sip(...)`).
    if let (Some(sname), ReturnShape::Plain) = (receiver_struct, shape) {
        if !effects.has_value_return
            && !effects.has_bare_return
            && matches!(env.apply(&ret), Type::Var(_))
        {
            let span = params.first().map(|p| p.span).unwrap_or_else(|| {
                Span::new(
                    echo_source::SourceId::from_u32(0),
                    echo_source::BytePos(0),
                    echo_source::BytePos(0),
                )
            });
            env.unify(&ret, &Type::Named(sname.to_string()), span);
        }
    }
    // If ret is the same free var as a param (e.g. `id = (x) { ^ x }`), pinning
    // the param already fixed it. Re-apply params + ret for the function type.
    Type::func(
        params_applied.iter().map(|p| env.apply(p)).collect(),
        env.apply(&ret),
    )
}

/// Inside `&` effect blocks, result/option call results are payloads.
fn effect_unwrap_ret(env: &Env, t: Type) -> Type {
    if env.effect_depth == 0 {
        return t;
    }
    match env.apply(&t) {
        Type::Result { ok, .. } => env.apply(&ok),
        Type::Option(inner) => env.apply(&inner),
        other => other,
    }
}

/// Pin free type variables in a **parameter** type after body inference.
///
/// - Bare free params → [`Type::Value`] (opaque polymorphic payload).
/// - Free vars under list/option → [`Type::Unknown`] (structural “any element”;
///   must not freeze the caller's element kind to `value`).
fn pin_free_param_vars(env: &mut Env, t: &Type) {
    match env.apply(t) {
        // A parameter used in arithmetic is a number, and one used with `.f`
        // is a struct: not dynamic values. Call sites settle them.
        Type::Var(v) if env.is_open_var(v) => {}
        Type::Var(v) => {
            env.subst.insert(v, Type::Value);
        }
        Type::List(e) | Type::Option(e) => match env.apply(&e) {
            Type::Var(v) => {
                env.subst.insert(v, Type::Unknown);
            }
            other => pin_free_param_vars(env, &other),
        },
        Type::Result { ok, err } => {
            pin_free_param_vars(env, &ok);
            pin_free_param_vars(env, &err);
        }
        Type::Fn { params, ret, .. } => {
            for p in params {
                pin_free_param_vars(env, &p);
            }
            pin_free_param_vars(env, &ret);
        }
        Type::Anon(fields) => {
            for (_, ty) in fields {
                pin_free_param_vars(env, &ty);
            }
        }
        Type::Union(xs) => {
            for x in xs {
                pin_free_param_vars(env, &x);
            }
        }
        _ => {}
    }
}

fn infer_expr(env: &mut Env, expr: &Expr) -> Type {
    let ty = match expr {
        Expr::Name(n) => env.lookup(n.span).unwrap_or_else(|| env.fresh()),
        Expr::Number { text, width, .. } => match width {
            Some(Width::I8) => Type::Int8,
            Some(Width::I16) => Type::Int16,
            Some(Width::I32) => Type::Int32,
            Some(Width::I64) => Type::Int,
            Some(Width::Ui8) => Type::UInt8,
            Some(Width::Ui16) => Type::UInt16,
            Some(Width::Ui32) => Type::UInt32,
            Some(Width::Ui64) => Type::UInt64,
            Some(Width::F32) => Type::Float32,
            Some(Width::F64) => Type::Float,
            None => {
                if text.contains('.') || text.contains('e') || text.contains('E') {
                    Type::Float
                } else {
                    Type::Int
                }
            }
        },
        Expr::Duration { .. } => Type::Duration,
        Expr::String { .. } => Type::String,
        Expr::Bytes { .. } => Type::Bytes,
        Expr::Locator { .. } => Type::Named("locator".into()),
        Expr::Bool { .. } => Type::Bool,
        Expr::Receiver { .. } => env
            .method_receiver
            .as_ref()
            .map(|n| Type::Named(n.clone()))
            .unwrap_or_else(|| env.fresh()),
        Expr::WidthCast {
            width,
            tag,
            expr,
            span,
        } => {
            let from = infer_expr(env, expr);
            let Some(w) = width else {
                return Type::Error;
            };
            let from = env.apply(&from);
            if !matches!(
                from,
                Type::Unknown | Type::Value | Type::Var(_) | Type::Error
            ) && !from.is_numeric()
            {
                env.diags.push(
                    Diagnostic::error(format!(
                        "cannot cast `{from}` to `<{tag}>`; width casts apply to integers and floats"
                    ))
                    .with_code("sem-width-cast")
                    .with_span(*span),
                );
                return Type::Error;
            }
            Type::from_width(*w)
        }
        Expr::Unary { op, expr, span } => {
            let t = infer_expr(env, expr);
            match op {
                UnaryOp::Neg => {
                    // signed int or float (preserve width); unsigned has no unary `-`
                    match env.apply(&t) {
                        Type::Float => Type::Float,
                        Type::Float32 => Type::Float32,
                        Type::Int => Type::Int,
                        Type::Int8 => Type::Int8,
                        Type::Int16 => Type::Int16,
                        Type::Int32 => Type::Int32,
                        // `-x` with `x` unknown: a number, not yet which kind
                        // (pinning Int here rejected `neg(1.5)`).
                        Type::Var(_) => {
                            let t = env.apply(&t);
                            env.numeric.push(t.clone());
                            t
                        }
                        Type::Unknown => {
                            env.unify(&t, &Type::Int, *span);
                            Type::Int
                        }
                        other => {
                            env.unify(&other, &Type::Int, *span);
                            Type::Int
                        }
                    }
                }
                UnaryOp::Not => {
                    env.unify(&t, &Type::Bool, *span);
                    Type::Bool
                }
                UnaryOp::BitNot => match env.apply(&t) {
                    t if is_int_kind(&t) => t,
                    Type::Unknown | Type::Var(_) => {
                        env.unify(&t, &Type::Int, *span);
                        Type::Int
                    }
                    other => {
                        env.unify(&other, &Type::Int, *span);
                        Type::Int
                    }
                },
            }
        }
        Expr::Range { start, end, .. } => {
            let a = infer_expr(env, start);
            let b = infer_expr(env, end);
            // Inclusive i64 range; ends should be int-like.
            env.unify(&a, &Type::Int, start.span());
            env.unify(&b, &Type::Int, end.span());
            Type::Range
        }
        Expr::Binary {
            op,
            left,
            right,
            span,
        } => {
            let lt = infer_expr(env, left);
            let rt = infer_expr(env, right);
            infer_binary(env, *op, &lt, &rt, *span)
        }
        Expr::Call { callee, args, span } => {
            let cty = infer_callee(env, callee);
            let cty = env.apply(&cty);
            match cty {
                Type::Fn {
                    params,
                    ret,
                    arity_known,
                } => {
                    if arity_known && params.len() != args.len() {
                        env.diags.push(
                            Diagnostic::error(format!(
                                "expected {} argument(s), found {}",
                                params.len(),
                                args.len()
                            ))
                            .with_span(*span)
                            .with_code("sem-arity"),
                        );
                    }
                    for (i, arg) in args.iter().enumerate() {
                        let at = infer_expr(env, arg);
                        let Some(p) = params.get(i) else {
                            continue;
                        };
                        match env.apply(p) {
                            // A field-read parameter takes any struct: this
                            // call only proposes one (`settle_fields`).
                            Type::Var(v) if env.is_field_only(v) => {
                                // Forwarding an unknown (`drop(s, k)` inside
                                // `del_keys = (s, …)`) keeps it open too: its
                                // own call sites settle both.
                                if let Type::Var(_) = env.apply(&at) {
                                    env.field_bases.push(at.clone());
                                }
                                env.candidates.push((v, at));
                            }
                            _ => {
                                env.unify(p, &at, arg.span());
                            }
                        }
                    }
                    effect_unwrap_ret(env, env.apply(&ret))
                }
                Type::Var(_) | Type::Unknown => {
                    let params: Vec<Type> = args.iter().map(|a| infer_expr(env, a)).collect();
                    let ret = env.fresh();
                    let fty = Type::func(params, ret.clone());
                    env.unify(&cty, &fty, *span);
                    effect_unwrap_ret(env, ret)
                }
                other => {
                    env.diags.push(
                        Diagnostic::error(format!("not callable: `{other}`"))
                            .with_span(*span)
                            .with_code("sem-not-callable"),
                    );
                    Type::Error
                }
            }
        }
        Expr::Field { base, field, span } => {
            // module.export
            if let Expr::Name(m) = base.as_ref() {
                if let Some(t) = env.imported(m, field, *span) {
                    return t;
                }
            }
            let bty = infer_expr(env, base);
            reject_method_as_value(env, &bty, &field.name, *span);
            field_type(env, &bty, &field.name, *span)
        }
        Expr::Index { base, index, span } => {
            let bty = infer_expr(env, base);
            let ity = infer_expr(env, index);
            env.unify(&ity, &Type::Int, index.span());
            let elem = env.fresh();
            env.unify(&bty, &Type::list(elem.clone()), *span);
            elem
        }
        Expr::List { items, span } => {
            if items.is_empty() {
                Type::list(Type::Unknown)
            } else {
                let mut elem = infer_expr(env, &items[0]);
                for it in items.iter().skip(1) {
                    let t = infer_expr(env, it);
                    elem = env.unify(&elem, &t, *span);
                }
                Type::list(elem)
            }
        }
        Expr::Object { fields, .. } => {
            let mut fs = Vec::new();
            for (n, e) in fields {
                fs.push((n.name.clone(), infer_expr(env, e)));
            }
            Type::Anon(fs)
        }
        Expr::StructLit { path, fields, span } => {
            let name = path
                .last()
                .map(|i| i.name.clone())
                .unwrap_or_else(|| "anon".into());
            // Ensure struct known
            if !env.structs.contains_key(&name) {
                env.structs.insert(name.clone(), HashMap::new());
            }
            let slots = env.struct_slots.get(&name).cloned().unwrap_or_default();
            let mut provided = std::collections::HashSet::new();
            for (fname, e) in fields {
                if !provided.insert(fname.name.clone()) {
                    env.diags.push(
                        Diagnostic::error(format!(
                            "duplicate field `{}` in `{name}` literal",
                            fname.name
                        ))
                        .with_code("sem-struct-dup-field")
                        .with_span(fname.span),
                    );
                }
                match slots.get(&fname.name) {
                    Some(FieldSlot::Method) => {
                        env.diags.push(
                            Diagnostic::error(format!(
                                "cannot set method `{}` in `{name}` literal",
                                fname.name
                            ))
                            .with_code("sem-struct-method-field")
                            .with_span(fname.span),
                        );
                    }
                    Some(FieldSlot::Data { .. }) => {}
                    None if !slots.is_empty() => {
                        env.diags.push(
                            Diagnostic::error(format!(
                                "unknown field `{}` on `{name}`",
                                fname.name
                            ))
                            .with_code("sem-struct-unknown-field")
                            .with_span(fname.span),
                        );
                    }
                    None => {}
                }
                let t = infer_expr(env, e);
                let expected = env
                    .structs
                    .get(&name)
                    .and_then(|m| m.get(&fname.name).cloned())
                    .unwrap_or_else(|| env.fresh());
                let u = env.unify(&t, &expected, fname.span);
                let applied = env.apply(&u);
                env.structs
                    .entry(name.clone())
                    .or_default()
                    .insert(fname.name.clone(), applied);
            }
            // Required data fields (no default) must appear.
            if !slots.is_empty() {
                for (fname, slot) in &slots {
                    if let FieldSlot::Data { has_default: false } = slot {
                        if !provided.contains(fname) {
                            env.diags.push(
                                Diagnostic::error(format!(
                                    "missing required field `{fname}` on `{name}` literal"
                                ))
                                .with_code("sem-struct-missing-field")
                                .with_span(*span),
                            );
                        }
                    }
                }
            }
            Type::Named(name)
        }
        Expr::Fn { params, body, .. } => infer_fn_type(env, params, body, None),
        Expr::Group { expr, .. } => infer_expr(env, expr),
    };
    let ty = env.apply(&ty);
    env.types.insert(expr.span(), ty.clone());
    ty
}

fn infer_binary(env: &mut Env, op: BinaryOp, lt: &Type, rt: &Type, span: Span) -> Type {
    let lt = env.apply(lt);
    let rt = env.apply(rt);
    match op {
        BinaryOp::Add | BinaryOp::Sub
            if matches!(
                (env.apply(&lt), env.apply(&rt)),
                (Type::Duration, Type::Duration)
            ) =>
        {
            env.unify(&lt, &Type::Duration, span);
            env.unify(&rt, &Type::Duration, span);
            Type::Duration
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Rem => {
            numeric_binop(env, &lt, &rt, span, false)
        }
        BinaryOp::Div => numeric_binop(env, &lt, &rt, span, true),
        BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::EqEqEq | BinaryOp::NotEqEq => {
            env.unify(&lt, &rt, span);
            Type::Bool
        }
        BinaryOp::Lt | BinaryOp::Gt | BinaryOp::LtEq | BinaryOp::GtEq => {
            let _ = numeric_binop(env, &lt, &rt, span, false);
            Type::Bool
        }
        BinaryOp::And | BinaryOp::Or => {
            env.unify(&lt, &Type::Bool, span);
            env.unify(&rt, &Type::Bool, span);
            Type::Bool
        }
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor | BinaryOp::Shl | BinaryOp::Shr => {
            int_binop(env, &lt, &rt, span)
        }
    }
}

/// Integer-only binary ops (`& | ^ << >>`): same width, or default `i64` yields
/// to a more specific width (untagged literals adopt the other operand's lane).
fn int_binop(env: &mut Env, lt: &Type, rt: &Type, span: Span) -> Type {
    let lt = env.apply(lt);
    let rt = env.apply(rt);
    if matches!(lt, Type::Value) || matches!(rt, Type::Value) {
        env.diags.push(
            Diagnostic::error(format!(
                "cannot use dynamic `value` in integer arithmetic (`{lt}` vs `{rt}`)"
            ))
            .with_span(span)
            .with_code("sem-type-mismatch"),
        );
        return Type::Error;
    }
    match (&lt, &rt) {
        (a, b) if is_int_kind(a) && a == b => a.clone(),
        // Default untagged/`i64` yields to a specific width.
        (Type::Int, b) if is_specific_int(b) => {
            env.unify(&lt, b, span);
            b.clone()
        }
        (a, Type::Int) if is_specific_int(a) => {
            env.unify(&rt, a, span);
            a.clone()
        }
        (a, b) if is_int_kind(a) && is_int_kind(b) && a != b => {
            env.diags.push(
                Diagnostic::error(format!(
                    "cannot mix integer widths `{a}` and `{b}` (no implicit conversion)"
                ))
                .with_span(span)
                .with_code("sem-type-mismatch"),
            );
            Type::Error
        }
        (a, b) if is_int_kind(a) && matches!(b, Type::Unknown | Type::Var(_)) => {
            env.unify(&rt, a, span);
            a.clone()
        }
        (a, b) if is_int_kind(b) && matches!(a, Type::Unknown | Type::Var(_)) => {
            env.unify(&lt, b, span);
            b.clone()
        }
        (Type::Unknown | Type::Var(_), Type::Unknown | Type::Var(_)) => {
            env.unify(&lt, &Type::Int, span);
            env.unify(&rt, &Type::Int, span);
            Type::Int
        }
        _ => {
            env.unify(&lt, &Type::Int, span);
            env.unify(&rt, &Type::Int, span);
            Type::Int
        }
    }
}

fn is_specific_int(t: &Type) -> bool {
    matches!(
        t,
        Type::Int8
            | Type::Int16
            | Type::Int32
            | Type::UInt8
            | Type::UInt16
            | Type::UInt32
            | Type::UInt64
    )
}

fn is_int_kind(t: &Type) -> bool {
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
    )
}

#[allow(dead_code)]
fn is_signed_int_kind(t: &Type) -> bool {
    matches!(t, Type::Int | Type::Int8 | Type::Int16 | Type::Int32)
}

#[allow(dead_code)]
fn is_unsigned_int_kind(t: &Type) -> bool {
    matches!(t, Type::UInt8 | Type::UInt16 | Type::UInt32 | Type::UInt64)
}

fn is_float_kind(t: &Type) -> bool {
    matches!(t, Type::Float | Type::Float32)
}

fn numeric_binop(env: &mut Env, lt: &Type, rt: &Type, span: Span, _is_div: bool) -> Type {
    let lt = env.apply(lt);
    let rt = env.apply(rt);
    if matches!(lt, Type::Value) || matches!(rt, Type::Value) {
        env.diags.push(
            Diagnostic::error(format!(
                "cannot use dynamic `value` in numeric arithmetic (`{lt}` vs `{rt}`)"
            ))
            .with_span(span)
            .with_code("sem-type-mismatch"),
        );
        return Type::Error;
    }
    match (&lt, &rt) {
        (Type::Int, Type::Int) => Type::Int,
        (Type::Int8, Type::Int8) => Type::Int8,
        (Type::Int16, Type::Int16) => Type::Int16,
        (Type::Int32, Type::Int32) => Type::Int32,
        (Type::UInt8, Type::UInt8) => Type::UInt8,
        (Type::UInt16, Type::UInt16) => Type::UInt16,
        (Type::UInt32, Type::UInt32) => Type::UInt32,
        (Type::UInt64, Type::UInt64) => Type::UInt64,
        (Type::Float, Type::Float) => Type::Float,
        (Type::Float32, Type::Float32) => Type::Float32,
        // Default i64 yields to a specific integer width (literals adopt the lane).
        (Type::Int, b) if is_specific_int(b) => {
            env.unify(&lt, b, span);
            b.clone()
        }
        (a, Type::Int) if is_specific_int(a) => {
            env.unify(&rt, a, span);
            a.clone()
        }
        (a, b) if is_int_kind(a) && is_int_kind(b) && a != b => {
            env.diags.push(
                Diagnostic::error(format!(
                    "cannot mix integer widths `{a}` and `{b}` (no implicit conversion)"
                ))
                .with_span(span)
                .with_code("sem-type-mismatch"),
            );
            Type::Error
        }
        (a, b) if is_float_kind(a) && is_float_kind(b) && a != b => {
            env.diags.push(
                Diagnostic::error(format!(
                    "cannot mix float widths `{a}` and `{b}` (no implicit conversion)"
                ))
                .with_span(span)
                .with_code("sem-type-mismatch"),
            );
            Type::Error
        }
        (a, b) if is_int_kind(a) && is_float_kind(b) || is_float_kind(a) && is_int_kind(b) => {
            env.diags.push(
                Diagnostic::error("cannot mix int and float (no implicit conversion)")
                    .with_span(span)
                    .with_code("sem-type-mismatch"),
            );
            Type::Error
        }
        // Both unknown: they are the same kind of number, not yet which one.
        // Pinning them to Int here made `(a + b) / 2.0` a type error.
        (Type::Var(_), Type::Var(_)) => {
            let t = env.unify(&lt, &rt, span);
            env.numeric.push(t.clone());
            t
        }
        (Type::Var(_), _) | (_, Type::Var(_)) | (Type::Unknown, _) | (_, Type::Unknown) => {
            if is_float_kind(&lt) || is_float_kind(&rt) {
                env.unify(&lt, &Type::Float, span);
                env.unify(&rt, &Type::Float, span);
                Type::Float
            } else {
                env.unify(&lt, &Type::Int, span);
                env.unify(&rt, &Type::Int, span);
                Type::Int
            }
        }
        _ => {
            env.unify(&lt, &rt, span);
            env.apply(&lt)
        }
    }
}

fn infer_callee(env: &mut Env, expr: &Expr) -> Type {
    if let Expr::Field { base, field, span } = expr {
        if let Expr::Name(m) = base.as_ref() {
            if let Some(t) = env.imported(m, field, *span) {
                return t;
            }
        }
        let bty = infer_expr(env, base);
        // A method body is chosen at compile time, so the receiver must have
        // one struct: keep it open for a call site to give it (`read(o)` makes
        // `c` in `c.value()` an `other`). Plain field reads stay dynamic
        // (fields are looked up by name, so `x.handle` works on any struct).
        if let Type::Var(_) = env.apply(&bty) {
            env.receivers.push(bty.clone());
        }
        return field_type(env, &bty, &field.name, *span);
    }
    infer_expr(env, expr)
}

fn reject_method_as_value(env: &mut Env, base: &Type, field: &str, span: Span) {
    let base = env.apply(base);
    let Type::Named(name) = base else {
        return;
    };
    if env
        .struct_slots
        .get(&name)
        .and_then(|m| m.get(field))
        .is_some_and(|s| matches!(s, FieldSlot::Method))
    {
        env.diags.push(
            Diagnostic::error(format!(
                "method `{field}` on `{name}` is not a value; call `{name}.{field}(…)`"
            ))
            .with_span(span)
            .with_code("sem-method-value"),
        );
    }
}

fn field_type(env: &mut Env, base: &Type, field: &str, span: Span) -> Type {
    let base = env.apply(base);
    match base {
        Type::Named(ref name) => {
            if let Some(fields) = env.structs.get(name) {
                if let Some(t) = fields.get(field) {
                    return env.apply(t);
                }
            }
            // Unknown field — fresh and record
            let v = env.fresh();
            env.structs
                .entry(name.clone())
                .or_default()
                .insert(field.to_string(), v.clone());
            v
        }
        Type::Anon(ref fields) => {
            if let Some((_, t)) = fields.iter().find(|(n, _)| n == field) {
                return env.apply(t);
            }
            env.diags.push(
                Diagnostic::error(format!("no field `{field}` on anonymous struct"))
                    .with_span(span)
                    .with_code("sem-no-field"),
            );
            Type::Error
        }
        Type::Module => Type::Unknown,
        Type::Var(_) => {
            // Which struct is not known yet: read the field once it is.
            env.field_bases.push(base.clone());
            let read = env.fresh();
            env.pending_fields
                .push((base.clone(), field.to_string(), read.clone(), span));
            read
        }
        Type::Unknown => env.fresh(),
        Type::Value => {
            env.diags.push(
                Diagnostic::error(format!("no field `{field}` on `value`"))
                    .with_span(span)
                    .with_code("sem-no-field"),
            );
            Type::Error
        }
        other => {
            env.diags.push(
                Diagnostic::error(format!("no field `{field}` on `{other}`"))
                    .with_span(span)
                    .with_code("sem-no-field"),
            );
            Type::Error
        }
    }
}

/// `t` with each variable in `to` replaced once (no chasing).
fn rename_vars(t: &Type, to: &HashMap<VarId, Type>) -> Type {
    let r = |x: &Type| rename_vars(x, to);
    match t {
        Type::Var(v) => to.get(v).cloned().unwrap_or(Type::Var(*v)),
        Type::List(e) => Type::List(Box::new(r(e))),
        Type::Task(e) => Type::Task(Box::new(r(e))),
        Type::Option(e) => Type::Option(Box::new(r(e))),
        Type::Anon(fields) => Type::Anon(fields.iter().map(|(n, f)| (n.clone(), r(f))).collect()),
        Type::Fn {
            params,
            ret,
            arity_known,
        } => Type::Fn {
            params: params.iter().map(r).collect(),
            ret: Box::new(r(ret)),
            arity_known: *arity_known,
        },
        Type::Result { ok, err } => Type::Result {
            ok: Box::new(r(ok)),
            err: Box::new(r(err)),
        },
        Type::Union(xs) => Type::Union(xs.iter().map(r).collect()),
        other => other.clone(),
    }
}

/// Each type variable in `t`, once.
fn collect_vars(t: &Type, out: &mut Vec<VarId>) {
    match t {
        Type::Var(v) => {
            if !out.contains(v) {
                out.push(*v);
            }
        }
        Type::List(e) | Type::Task(e) | Type::Option(e) => collect_vars(e, out),
        Type::Anon(fields) => fields.iter().for_each(|(_, f)| collect_vars(f, out)),
        Type::Fn { params, ret, .. } => {
            params.iter().for_each(|p| collect_vars(p, out));
            collect_vars(ret, out);
        }
        Type::Result { ok, err } => {
            collect_vars(ok, out);
            collect_vars(err, out);
        }
        Type::Union(xs) => xs.iter().for_each(|x| collect_vars(x, out)),
        _ => {}
    }
}
