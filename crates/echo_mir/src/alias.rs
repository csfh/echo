//! Whole-program may-alias analysis on SSA MIR. Values flow forward to find
//! callable targets and container allocation sites. Escape effects flow back
//! through those same edges, instantiating each callee's parameter summary at
//! the call site. Neither analysis changes dynamic ownership (ADR 0016).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use crate::{
    CallTarget, EscapeClass, MirCfg, MirExpr, MirFn, MirOp, MirPrim, StrPart, Terminator,
    match_payload_names,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Node(usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Target {
    Function(usize),
    Object(Node),
    Opaque,
}

/// Returning an argument and retaining it are independent effects. In
/// particular, discarding the result of identity(x) does not retain x.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Effect {
    retained: EscapeClass,
    returned: bool,
}

impl Effect {
    const LOCAL: Self = Self {
        retained: EscapeClass::NoEscape,
        returned: false,
    };

    fn retain(&mut self, class: EscapeClass) -> bool {
        self.merge(Self {
            retained: class,
            returned: false,
        })
    }

    fn merge(&mut self, other: Self) -> bool {
        let old = *self;
        self.retained = self.retained.meet(other.retained);
        self.returned |= other.returned;
        *self != old
    }

    fn class(self) -> EscapeClass {
        if self.returned {
            self.retained.meet(EscapeClass::EscapesFromFunction)
        } else {
            self.retained
        }
    }
}

struct Body {
    names: HashMap<String, Node>,
    params: Vec<Node>,
    result: Node,
}

/// One actual/formal pair for one possible callee.
struct Binding {
    arg: Node,
    param: Node,
    result: Node,
}

struct CallSite {
    callee: Node,
    args: Vec<Node>,
    result: Node,
}

struct Access<'a> {
    base: Node,
    // All indices of one list may overlap. Struct fields are distinct.
    field: Option<&'a str>,
    value: Node,
    store: bool,
}

#[derive(Default)]
struct Graph<'a> {
    symbols: HashMap<(&'a Path, &'a str), usize>,
    bodies: Vec<Body>,
    targets: Targets<'a>,
    effects: Vec<Effect>,
    flows: Vec<(Node, Node)>,
    bindings: Vec<Binding>,
    stores: Vec<(Node, Node)>,
    calls: Vec<CallSite>,
    accesses: Vec<Access<'a>>,
}

pub(crate) fn program(functions: &[MirFn]) -> Vec<HashMap<String, EscapeClass>> {
    let mut graph = Graph::default();
    for (i, f) in functions.iter().enumerate() {
        graph.symbols.insert((&f.module_path, &f.name), i);
    }
    for f in functions {
        graph.body(&f.cfg, &f.params);
    }
    graph.solve()
}

pub(crate) fn isolated(cfg: &MirCfg) -> HashMap<String, EscapeClass> {
    let mut graph = Graph::default();
    graph.body(cfg, &[]);
    graph.solve().pop().unwrap()
}

impl<'a> Graph<'a> {
    fn node(&mut self) -> Node {
        let node = self.targets.node();
        self.effects.resize(node.0 + 1, Effect::LOCAL);
        node
    }

    fn name(&mut self, name: &str) -> Node {
        let names = &self.bodies.last().unwrap().names;
        if let Some(&node) = names.get(name) {
            return node;
        }
        let node = self.node();
        self.bodies
            .last_mut()
            .unwrap()
            .names
            .insert(name.into(), node);
        node
    }

    fn object(&mut self) -> Node {
        let site = self.node();
        self.targets.add(site, Target::Object(site));
        site
    }

    fn symbol(&mut self, path: &Path, name: &str) -> Node {
        let node = self.node();
        let target = self
            .symbols
            .get(&(path, name))
            .map_or(Target::Opaque, |&i| Target::Function(i));
        self.targets.add(node, target);
        node
    }

    fn store(&mut self, base: Node, field: Option<&'a str>, value: &'a MirExpr) {
        let value = self.expr(value);
        self.effects[value.0].retain(EscapeClass::EscapesToHeap);
        self.accesses.push(Access {
            base,
            field,
            value,
            store: true,
        });
    }

    fn load(&mut self, base: Node, field: Option<&'a str>) -> Node {
        let value = self.node();
        self.accesses.push(Access {
            base,
            field,
            value,
            store: false,
        });
        value
    }

    fn expr(&mut self, expr: &'a MirExpr) -> Node {
        use MirExpr::*;
        match expr {
            Name(name) => return self.name(name),
            FnValue {
                module_path,
                symbol,
            } => return self.symbol(module_path, symbol),
            Call { target, args, .. } => {
                let args: Vec<_> = args.iter().map(|arg| self.expr(arg)).collect();
                let callee = match target {
                    CallTarget::Function { module_path, name } => self.symbol(module_path, name),
                    CallTarget::Indirect { callee } => self.expr(callee),
                    CallTarget::Runtime { export } => match export.as_str() {
                        "list_get" | "list_get_unchecked" if !args.is_empty() => {
                            return self.load(args[0], None);
                        }
                        "print" | "eprint" | "eq" | "ne" | "list_len" => return self.node(),
                        _ => {
                            let node = self.node();
                            self.targets.add(node, Target::Opaque);
                            node
                        }
                    },
                };
                let result = self.node();
                self.calls.push(CallSite {
                    callee,
                    args,
                    result,
                });
                return result;
            }
            ListLit(items) => {
                let site = self.object();
                for item in items {
                    self.store(site, None, item);
                }
                return site;
            }
            StructLit { fields, .. } => {
                let site = self.object();
                for (field, value) in fields {
                    self.store(site, Some(field), value);
                }
                return site;
            }
            FieldGet { base, field } => {
                let base = self.expr(base);
                return self.load(base, Some(field));
            }
            Index { base, index } => {
                let base = self.expr(base);
                self.expr(index);
                return self.load(base, None);
            }
            PrimCall { prim, args } => {
                if let Some((base, rest)) = args.split_first() {
                    let base = self.expr(base);
                    for arg in rest {
                        self.expr(arg);
                    }
                    if *prim == MirPrim::ListGetChecked {
                        return self.load(base, None);
                    }
                }
            }
            BoxValue { value, from: repr } | UnboxValue { value, to: repr } => {
                let inner = self.expr(value);
                if !repr.is_native_scalar() {
                    return inner;
                }
            }
            Unary { expr, .. } | Cast { expr, .. } | StructTypeIs { value: expr, .. } => {
                self.expr(expr);
            }
            Binary { left, right, .. }
            | Range {
                start: left,
                end: right,
            } => {
                self.expr(left);
                self.expr(right);
            }
            StringInterp { parts } | BytesInterp { parts } | LocatorInterp { parts } => {
                for part in parts {
                    if let StrPart::Name(s) = part {
                        let node = self.name(s);
                        self.effects[node.0].retain(EscapeClass::EscapesToCall);
                    }
                }
            }
            ConstI64(_)
            | ConstI32(_)
            | ConstInt { .. }
            | ConstBool(_)
            | ConstF64(_)
            | ConstF32(_)
            | ConstDuration(_)
            | StringLit { .. }
            | BytesLit { .. }
            | LocatorLit { .. } => {}
        }
        self.node()
    }

    fn body(&mut self, cfg: &'a MirCfg, params: &[String]) {
        let result = self.node();
        let mut body = Body {
            names: HashMap::new(),
            params: Vec::new(),
            result,
        };
        for param in params {
            let node = self.node();
            body.names.insert(format!("{param}@0"), node);
            body.params.push(node);
        }
        self.bodies.push(body);
        self.effects[result.0].returned = true;
        for block in &cfg.blocks {
            for op in &block.ops {
                match op {
                    MirOp::Set { name, value, .. } => {
                        let from = self.expr(value);
                        let to = self.name(name);
                        self.flows.push((from, to));
                    }
                    MirOp::Phi { name, incomings } => {
                        let to = self.name(name);
                        for (_, src) in incomings {
                            let from = self.name(src);
                            self.flows.push((from, to));
                        }
                    }
                    MirOp::FieldSet { base, field, value } => {
                        let base = self.expr(base);
                        self.store(base, Some(field), value);
                    }
                    MirOp::ListPush { base, value } | MirOp::IndexSet { base, value, .. } => {
                        let base = self.expr(base);
                        if let MirOp::IndexSet { index, .. } = op {
                            self.expr(index);
                        }
                        self.store(base, None, value);
                    }
                    MirOp::TaskSpawnFn {
                        module_path,
                        fn_symbol,
                        args,
                        ..
                    } => {
                        let task = self.symbol(module_path, fn_symbol);
                        self.targets.expose(task);
                        for arg in args {
                            let node = self.expr(arg);
                            self.effects[node.0].retain(EscapeClass::EscapesToCall);
                            self.targets.expose(node);
                        }
                    }
                    MirOp::TaskJoin { handle, bind, .. } => {
                        if let Some(handle) = handle {
                            self.expr(handle);
                        }
                        if let Some(name) = bind {
                            let node = self.name(name);
                            self.targets.add(node, Target::Opaque);
                        }
                    }
                    MirOp::Eval(value)
                    | MirOp::ScopeRegister { value, .. }
                    | MirOp::ScopePromote { value, .. }
                    | MirOp::ScopeDisown { value }
                    | MirOp::ScopeRelease { value } => {
                        self.expr(value);
                    }
                    MirOp::MatchPayload { .. }
                    | MirOp::ScopeEnter { .. }
                    | MirOp::ScopeExit { .. }
                    | MirOp::TaskSpawn { .. } => {}
                }
            }
            match &block.term {
                Terminator::ReturnOk(expr, _) | Terminator::ReturnErr(expr) => {
                    let from = self.expr(expr);
                    self.flows.push((from, result));
                }
                Terminator::Branch { cond, .. } => {
                    self.expr(cond);
                }
                Terminator::MatchTagged {
                    scrutinee,
                    ok_bb,
                    err_bb,
                } => {
                    let from = self.expr(scrutinee);
                    for bb in [ok_bb, err_bb] {
                        for name in match_payload_names(&cfg.block(*bb).ops) {
                            let to = self.name(&name);
                            self.flows.push((from, to));
                        }
                    }
                }
                Terminator::Goto(_) | Terminator::ReturnNone | Terminator::Unreachable => {}
            }
        }
    }

    fn solve(mut self) -> Vec<HashMap<String, EscapeClass>> {
        let mut targets = std::mem::take(&mut self.targets);
        for &(from, to) in &self.flows {
            targets.link(from, to);
        }
        for (i, call) in self.calls.iter().enumerate() {
            targets.uses[call.callee.0].push(Use::Call(i));
        }
        for (i, access) in self.accesses.iter().enumerate() {
            targets.uses[access.base.0].push(Use::Access(i));
        }

        // Resolve call targets and heap slots together. A call can fill a
        // slot which supplies the next callee, including on a loop backedge.
        self.resolve(&mut targets);
        // An empty target set means "pending" until the worklist drains.
        // Now widen unresolved inputs, loads and calls, including unknown
        // sources that reach a phi alongside a known function.
        for (i, points) in targets.points.iter().enumerate() {
            if points.is_empty() {
                targets.pending.push((Node(i), Target::Opaque));
            }
        }
        self.resolve(&mut targets);
        self.effects.resize(targets.points.len(), Effect::LOCAL);
        self.propagate_effects();
        self.bodies
            .into_iter()
            .map(|body| {
                body.names
                    .into_iter()
                    .map(|(name, node)| (name, self.effects[node.0].class()))
                    .collect()
            })
            .collect()
    }

    fn resolve(&mut self, targets: &mut Targets<'a>) {
        while let Some((node, target)) = targets.pending.pop() {
            if !targets.points[node.0].insert(target) {
                continue;
            }
            for i in 0..targets.uses[node.0].len() {
                match targets.uses[node.0][i] {
                    Use::Copy(to) => targets.add(to, target),
                    Use::Expose => match target {
                        Target::Object(site) => targets.expose_site(site),
                        Target::Function(f) => {
                            // Opaque code can invoke a callback with its own
                            // arguments and mutate whatever it returns.
                            for &param in &self.bodies[f].params {
                                targets.add(param, Target::Opaque);
                            }
                            targets.expose(self.bodies[f].result);
                        }
                        Target::Opaque => {}
                    },
                    Use::Call(index) => self.resolve_call(targets, index, target),
                    Use::Access(index) => self.resolve_access(targets, index, target),
                }
            }
        }
    }

    fn resolve_call(&mut self, targets: &mut Targets<'a>, index: usize, target: Target) {
        let call = &self.calls[index];
        if let Target::Function(f) = target
            && self.bodies[f].params.len() == call.args.len()
        {
            let body = &self.bodies[f];
            for (&arg, &param) in call.args.iter().zip(&body.params) {
                targets.link(arg, param);
                self.bindings.push(Binding {
                    arg,
                    param,
                    result: call.result,
                });
            }
            targets.link(body.result, call.result);
        } else {
            // Unknown code may retain, mutate or return any input.
            targets.add(call.result, Target::Opaque);
            for &arg in &call.args {
                targets.expose(arg);
                targets.link(arg, call.result);
                self.flows.push((arg, call.result));
                self.effects[arg.0].retain(EscapeClass::EscapesToCall);
            }
        }
    }

    fn resolve_access(&mut self, targets: &mut Targets<'a>, index: usize, target: Target) {
        let access = &self.accesses[index];
        let value = access.value;
        if let Target::Object(site) = target {
            let slot = targets.slot(site, access.field);
            if access.store {
                targets.link(value, slot);
                self.stores.push((value, slot));
            } else {
                targets.link(slot, value);
                self.flows.push((slot, value));
            }
        } else if access.store {
            targets.expose(value);
        } else {
            targets.add(value, Target::Opaque);
        }
    }

    fn propagate_effects(&mut self) {
        loop {
            let mut changed = false;
            for &(from, to) in self.flows.iter().rev() {
                let effect = self.effects[to.0];
                changed |= self.effects[from.0].merge(effect);
            }
            // Heap slots can cross arbitrary invocation boundaries. A
            // returned load can outlive even a setter whose result is unused.
            for &(value, slot) in &self.stores {
                let class = self.effects[slot.0].class();
                changed |= self.effects[value.0].retain(class);
            }
            for &Binding { arg, param, result } in &self.bindings {
                let summary = self.effects[param.0];
                changed |= self.effects[arg.0].retain(summary.retained);
                if summary.returned {
                    let effect = self.effects[result.0];
                    changed |= self.effects[arg.0].merge(effect);
                }
            }
            if !changed {
                break;
            }
        }
    }
}

/// Every (node, target) pair is processed once. New edges also forward the
/// facts already at their source, regardless of discovery order.
#[derive(Clone, Copy)]
enum Use {
    Copy(Node),
    Call(usize),
    Access(usize),
    Expose,
}

#[derive(Default)]
struct Targets<'a> {
    points: Vec<BTreeSet<Target>>,
    uses: Vec<Vec<Use>>,
    pending: Vec<(Node, Target)>,
    slots: HashMap<Node, HashMap<Option<&'a str>, Node>>,
    external: Option<Node>,
    exposed_sites: HashSet<Node>,
}

impl<'a> Targets<'a> {
    fn node(&mut self) -> Node {
        let node = Node(self.points.len());
        self.points.push(BTreeSet::new());
        self.uses.push(Vec::new());
        node
    }

    fn add(&mut self, node: Node, target: Target) {
        self.pending.push((node, target));
    }

    fn link(&mut self, from: Node, to: Node) {
        self.uses[from.0].push(Use::Copy(to));
        self.pending
            .extend(self.points[from.0].iter().map(|&target| (to, target)));
    }

    fn slot(&mut self, site: Node, field: Option<&'a str>) -> Node {
        if let Some(&slot) = self.slots.get(&site).and_then(|slots| slots.get(&field)) {
            return slot;
        }
        let slot = self.node();
        self.slots.entry(site).or_default().insert(field, slot);
        if self.exposed_sites.contains(&site) {
            self.add(slot, Target::Opaque);
            self.expose(slot);
        }
        slot
    }

    // Code outside the graph can mutate any reachable container, even via
    // an alias. Follow both existing contents and subsequent stores.
    fn expose(&mut self, node: Node) {
        let sink = match self.external {
            Some(sink) => sink,
            None => {
                let sink = self.node();
                self.uses[sink.0].push(Use::Expose);
                self.external = Some(sink);
                sink
            }
        };
        self.link(node, sink);
    }

    fn expose_site(&mut self, site: Node) {
        self.exposed_sites.insert(site);
        if let Some(slots) = self.slots.get(&site) {
            for slot in slots.values().copied().collect::<Vec<_>>() {
                self.add(slot, Target::Opaque);
                self.expose(slot);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockId, MirBlock, MirRetShape};
    use EscapeClass::*;
    use MirExpr::*;

    fn body(name: &str, params: &[&str], ops: Vec<MirOp>, result: MirExpr) -> MirFn {
        MirFn {
            module_path: "a.echo".into(),
            name: name.into(),
            params: params.iter().map(|s| s.to_string()).collect(),
            body: vec![],
            cfg: MirCfg {
                entry: BlockId(0),
                blocks: vec![MirBlock {
                    id: BlockId(0),
                    ops,
                    term: Terminator::ReturnOk(result, None),
                }],
            },
            reprs: HashMap::new(),
            escapes: HashMap::new(),
            ret: MirRetShape::Plain,
            debug_vars: vec![],
        }
    }

    fn name(s: &str) -> MirExpr {
        Name(format!("{s}@0"))
    }
    fn set(s: &str, value: MirExpr) -> MirOp {
        MirOp::Set {
            name: format!("{s}@0"),
            value,
            span: None,
        }
    }
    fn function(s: &str) -> MirExpr {
        FnValue {
            module_path: "a.echo".into(),
            symbol: s.into(),
        }
    }
    fn invoke(callee: MirExpr, args: Vec<MirExpr>) -> MirExpr {
        Call {
            target: CallTarget::Indirect {
                callee: Box::new(callee),
            },
            args,
            ret: MirRetShape::Plain,
        }
    }
    fn direct(s: &str, args: Vec<MirExpr>) -> MirExpr {
        Call {
            target: CallTarget::Function {
                module_path: "a.echo".into(),
                name: s.into(),
            },
            args,
            ret: MirRetShape::Plain,
        }
    }
    fn reader() -> MirFn {
        body("read", &["x"], vec![], ConstI64(1))
    }
    fn keeper() -> MirFn {
        body(
            "keep",
            &["x"],
            vec![MirOp::Eval(ListLit(vec![name("x")]))],
            ConstI64(1),
        )
    }

    #[test]
    fn returned_parameter_is_instantiated_per_call_and_module() {
        let identity = body("id", &["x"], vec![], name("x"));
        let mut other = keeper();
        other.module_path = "other.echo".into();
        other.name = "id".into();
        let apply = body(
            "apply",
            &["f", "v"],
            vec![],
            invoke(name("f"), vec![name("v")]),
        );
        let caller = body(
            "caller",
            &["a", "b"],
            vec![MirOp::Eval(direct(
                "apply",
                vec![function("id"), name("a")],
            ))],
            direct("apply", vec![function("id"), name("b")]),
        );
        let facts = program(&[caller, apply, identity, other]);
        assert_eq!(facts[0]["a@0"], NoEscape);
        assert_eq!(facts[0]["b@0"], EscapesFromFunction);
        assert_eq!(facts[1]["f@0"], NoEscape);
        assert_eq!(facts[1]["v@0"], EscapesFromFunction);
    }

    #[test]
    fn list_slots_merge_indices_across_calls_but_separate_allocation_sites() {
        let write = body(
            "write",
            &["list", "cb"],
            vec![MirOp::IndexSet {
                base: name("list"),
                index: ConstI64(1),
                value: name("cb"),
            }],
            ConstI64(0),
        );
        let load = |s| Index {
            base: Box::new(name(s)),
            index: Box::new(name("i")),
        };
        let caller = body(
            "caller",
            &["x", "y", "i"],
            vec![
                set("a", ListLit(vec![function("read"), function("read")])),
                set("copy", name("a")),
                set("b", ListLit(vec![function("read")])),
                MirOp::Eval(direct("write", vec![name("copy"), function("keep")])),
                MirOp::Eval(invoke(load("a"), vec![name("x")])),
                MirOp::Eval(invoke(load("b"), vec![name("y")])),
            ],
            ConstI64(0),
        );
        let facts = program(&[caller, write, reader(), keeper()]);
        assert_eq!(facts[0]["x@0"], EscapesToHeap);
        assert_eq!(facts[0]["y@0"], NoEscape);
        assert_eq!(facts[0]["i@0"], NoEscape);
    }

    #[test]
    fn returned_cyclic_struct_keeps_fields_separate_until_exposed() {
        let make = body(
            "make",
            &[],
            vec![
                set(
                    "obj",
                    StructLit {
                        type_name: "callbacks".into(),
                        fields: vec![("read".into(), function("read"))],
                    },
                ),
                MirOp::FieldSet {
                    base: name("obj"),
                    field: "keep".into(),
                    value: function("keep"),
                },
                MirOp::FieldSet {
                    base: name("obj"),
                    field: "next".into(),
                    value: name("obj"),
                },
            ],
            name("obj"),
        );
        let get = |base, field: &str| FieldGet {
            base: Box::new(base),
            field: field.into(),
        };
        let mut caller = body(
            "caller",
            &["x", "y"],
            vec![
                set("a", direct("make", vec![])),
                set("b", get(name("a"), "next")),
                MirOp::Eval(invoke(get(name("b"), "read"), vec![name("x")])),
                MirOp::Eval(invoke(get(name("b"), "keep"), vec![name("y")])),
            ],
            ConstI64(0),
        );
        let facts = program(&[caller.clone(), make.clone(), reader(), keeper()]);
        assert_eq!(facts[0]["x@0"], NoEscape);
        assert_eq!(facts[0]["y@0"], EscapesToHeap);
        caller.cfg.blocks[0]
            .ops
            .insert(1, MirOp::Eval(direct("opaque", vec![name("a")])));
        let exposed = program(&[caller, make, reader(), keeper()]);
        assert_eq!(exposed[0]["x@0"], EscapesToCall);
        assert_eq!(exposed[0]["y@0"], EscapesToHeap);
    }

    #[test]
    fn recursive_return_and_phi_join_all_targets() {
        let select = body(
            "select",
            &[],
            vec![
                set("again", direct("select", vec![])),
                set("read", function("read")),
                set("keep", function("keep")),
                MirOp::Phi {
                    name: "f@0".into(),
                    incomings: vec![
                        (BlockId(0), "again@0".into()),
                        (BlockId(1), "read@0".into()),
                        (BlockId(2), "keep@0".into()),
                    ],
                },
            ],
            name("f"),
        );
        let caller = body(
            "caller",
            &["x"],
            vec![],
            invoke(direct("select", vec![]), vec![name("x")]),
        );
        let facts = program(&[caller, select, reader(), keeper()]);
        assert_eq!(facts[0]["x@0"], EscapesToHeap);
    }

    #[test]
    fn unresolved_callback_may_retain_and_return_even_with_a_known_phi_input() {
        let caller = body(
            "caller",
            &["x", "y", "unknown"],
            vec![
                set("known", function("read")),
                MirOp::Phi {
                    name: "f@0".into(),
                    incomings: vec![
                        (BlockId(0), "known@0".into()),
                        (BlockId(1), "unknown@0".into()),
                    ],
                },
                MirOp::Eval(invoke(name("f"), vec![name("x")])),
            ],
            invoke(name("f"), vec![name("y")]),
        );
        let facts = program(&[caller, reader()]);
        assert_eq!(facts[0]["x@0"], EscapesToCall);
        assert_eq!(facts[0]["y@0"], EscapesFromFunction);
    }

    #[test]
    fn a_proven_reader_allows_unboxing_without_changing_the_call_abi() {
        let caller = body(
            "caller",
            &[],
            vec![
                set(
                    "b",
                    BoxValue {
                        value: Box::new(ConstI64(42)),
                        from: crate::MirRepr::Int64,
                    },
                ),
                MirOp::Eval(invoke(function("read"), vec![name("b")])),
            ],
            UnboxValue {
                value: Box::new(name("b")),
                to: crate::MirRepr::Int64,
            },
        );
        let functions = crate::escape::finish_program(vec![caller, reader()]);
        let block = &functions[0].cfg.blocks[0];
        assert_eq!(functions[0].escapes["b@0"], NoEscape);
        assert!(matches!(
            &block.ops[0],
            MirOp::Set {
                value: BoxValue { .. },
                ..
            }
        ));
        assert!(
            matches!(&block.ops[1], MirOp::Eval(Call { args, .. }) if matches!(&args[..], [Name(_)]))
        );
        assert!(matches!(block.term, Terminator::ReturnOk(ConstI64(42), _)));
    }

    #[test]
    fn call_inside_a_box_is_evaluated_once_even_with_two_unboxes() {
        let unbox = || UnboxValue {
            value: Box::new(name("b")),
            to: crate::MirRepr::Int64,
        };
        let caller = body(
            "caller",
            &[],
            vec![
                set(
                    "b",
                    BoxValue {
                        value: Box::new(direct("next", vec![])),
                        from: crate::MirRepr::Int64,
                    },
                ),
                MirOp::Eval(unbox()),
            ],
            unbox(),
        );
        let functions = crate::escape::finish_program(vec![caller]);
        let block = &functions[0].cfg.blocks[0];
        assert_eq!(functions[0].escapes["b@0"], NoEscape);
        assert!(
            matches!(&block.ops[0], MirOp::Set { value: BoxValue { value, .. }, .. } if matches!(**value, Call { .. }))
        );
        assert!(
            matches!(&block.ops[1], MirOp::Eval(UnboxValue { value, .. }) if matches!(**value, Name(_)))
        );
        assert!(
            matches!(&block.term, Terminator::ReturnOk(UnboxValue { value, .. }, _) if matches!(**value, Name(_)))
        );
    }

    #[test]
    fn task_arguments_escape_and_error_returns_forward_aliases() {
        let mut fail = body("fail", &["x"], vec![], ConstI64(0));
        fail.cfg.blocks[0].term = Terminator::ReturnErr(name("x"));
        fail.ret = MirRetShape::Result;
        let mut caller = body(
            "caller",
            &["captured", "y"],
            vec![MirOp::TaskSpawnFn {
                module_path: "a.echo".into(),
                fn_symbol: "read".into(),
                args: vec![name("captured")],
                bind: None,
            }],
            ConstI64(0),
        );
        caller.cfg.blocks[0].term = Terminator::MatchTagged {
            scrutinee: Call {
                target: CallTarget::Function {
                    module_path: "a.echo".into(),
                    name: "fail".into(),
                },
                args: vec![name("y")],
                ret: MirRetShape::Result,
            },
            ok_bb: BlockId(1),
            err_bb: BlockId(2),
        };
        caller.cfg.blocks.push(MirBlock {
            id: BlockId(1),
            ops: vec![],
            term: Terminator::ReturnOk(ConstI64(0), None),
        });
        caller.cfg.blocks.push(MirBlock {
            id: BlockId(2),
            ops: vec![MirOp::MatchPayload {
                name: "err@0".into(),
            }],
            term: Terminator::ReturnOk(name("err"), None),
        });
        let facts = program(&[caller, fail, reader()]);
        assert_eq!(facts[0]["captured@0"], EscapesToCall);
        assert_eq!(facts[0]["y@0"], EscapesFromFunction);
    }
}
