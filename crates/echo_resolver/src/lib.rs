//! Closed compilation graph: module-scoped imports, `%` / `@` merge (ADR 0006).

#![forbid(unsafe_code)]

mod merge;
mod package_cache;
mod resolve;
mod virtual_fs;

pub use merge::{MergedMember, MergedStruct};
pub use package_cache::{
    LOCAL_VERSION, PackageSpec, VersionPick, XO_HOME_ENV, XoToml, encode_package_id, install_git,
    install_local_dir, is_host_path, list_echo_files, list_versions, match_installed_version,
    package_version_dir, packages_root, resolve_file_or_dir_module, resolve_host_import,
    select_version, split_host_import, with_xo_home_for_test, xo_home,
};
pub use resolve::{
    ModuleUnit, ResolveParseCacheStats, ResolvedGraph, SearchPaths, resolve_entry,
    resolve_entry_virtual, resolve_entry_with_cache, resolve_entry_with_overlays,
};
pub use virtual_fs::VirtualSources;

use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};

use echo_ast::Expr;
use echo_cache::ArtifactStore;
use echo_diagnostics::{Diagnostic, Diagnostics};
use echo_index::{ExportKind, PathSeg};
use echo_semantics::{
    BindingKind, DefId, ExportTypes, ImportedModule, ModuleExport, ReturnShape, StructTypes, Type,
    TypeTable, check_file_exports, effects_in_stmts,
};

/// Stable crate identity for workspace linkage checks.
pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

/// Multi-file check from an entry path.
#[derive(Debug)]
pub struct ProjectChecked {
    pub graph: ResolvedGraph,
    pub diagnostics: Diagnostics,
    /// Inferred types per module path (see [`TypeTable`]).
    pub types: HashMap<PathBuf, TypeTable>,
    /// Per-file parse cache stats during resolve.
    pub parse_cache: ResolveParseCacheStats,
}

/// Load entry, closed graph, merge structs, bind **modules**, check each file.
///
/// Does not use the artifact cache.
#[must_use]
pub fn check_entry(entry: &Path) -> ProjectChecked {
    check_entry_with_cache(entry, None)
}

/// Like [`check_entry`]; `store` only feeds the per-file **parse** cache.
///
/// Semantics always runs: it produces the [`TypeTable`]s lowering needs, and
/// it costs a few milliseconds next to linking.
#[must_use]
pub fn check_entry_with_cache(entry: &Path, store: Option<&ArtifactStore>) -> ProjectChecked {
    check_entry_with_overlays(entry, store, &HashMap::new())
}

/// Check with editor buffer overlays (dirty open files).
#[must_use]
pub fn check_entry_with_overlays(
    entry: &Path,
    store: Option<&ArtifactStore>,
    overlays: &HashMap<PathBuf, String>,
) -> ProjectChecked {
    let (graph, mut diagnostics, parse_cache) =
        resolve_entry_with_overlays(entry, &SearchPaths::default_for(entry), store, overlays);
    let types = run_semantic_checks(&graph, &mut diagnostics);
    ProjectChecked {
        graph,
        diagnostics,
        types,
        parse_cache,
    }
}

/// Check an in-memory source set (browser playground, tests without disk).
///
/// `entry` must be a key in `sources`. `search.package_roots` should match the
/// virtual layout those keys use (for example `/echo` with `/echo/std/…`).
#[must_use]
pub fn check_entry_virtual(
    entry: &Path,
    search: &SearchPaths,
    sources: &VirtualSources,
) -> ProjectChecked {
    let (graph, mut diagnostics, parse_cache) = resolve_entry_virtual(entry, search, sources);
    let types = run_semantic_checks(&graph, &mut diagnostics);
    ProjectChecked {
        graph,
        diagnostics,
        types,
        parse_cache,
    }
}

fn run_semantic_checks(
    graph: &ResolvedGraph,
    diagnostics: &mut Diagnostics,
) -> HashMap<PathBuf, TypeTable> {
    let mut tables = HashMap::new();
    // Each file's export types, from its own check. Dependencies are checked
    // first, so an importer sees them.
    let mut exported: HashMap<PathBuf, ExportTypes> = HashMap::new();
    let mut structs = StructTypes::new();
    for unit in dependency_order(graph) {
        let Some(file) = &unit.parsed.file else {
            continue;
        };

        let mut modules = Vec::new();
        let mut seen_names: HashMap<String, PathBuf> = HashMap::new();

        for (imp, target_root) in &unit.import_targets {
            let Some(mod_name) = module_bind_name(&imp.segments) else {
                diagnostics.push(
                    Diagnostic::error("import path has no module name segment")
                        .with_span(imp.span)
                        .with_code("res-import"),
                );
                continue;
            };

            if let Some(prev) = seen_names.get(&mod_name) {
                diagnostics.push(
                    Diagnostic::error(format!(
                        "import name conflict: `{mod_name}` from both {} and {}",
                        prev.display(),
                        target_root.display()
                    ))
                    .with_span(imp.span)
                    .with_code("res-import-name-conflict"),
                );
                continue;
            }
            seen_names.insert(mod_name.clone(), target_root.clone());

            // Union exports from all files that share this module root.
            let mut exports = Vec::new();
            let mut seen_export: HashSet<String> = HashSet::new();
            for target in graph
                .modules
                .iter()
                .filter(|m| m.module_root == *target_root)
            {
                for exp in &target.facts.exports {
                    let Some(kind) = exp.kind else {
                        continue;
                    };
                    if !seen_export.insert(exp.name.clone()) {
                        continue;
                    }
                    let return_shape = fn_return_shape(target, &exp.name);
                    let kind = map_export_kind(kind);
                    let ty = exported
                        .get(&target.path)
                        .and_then(|x| x.binds.get(&exp.name))
                        .cloned()
                        .or_else(|| runtime_fn_type(target, &exp.name));
                    exports.push(ModuleExport {
                        name: exp.name.clone(),
                        kind,
                        return_shape,
                        arity: folder_fn_arity(graph, target_root, &exp.name),
                        ty,
                    });
                }
            }

            modules.push(ImportedModule {
                name: mod_name,
                span: imp.span,
                exports,
                suite: target_root.ends_with("std/test.echo"),
            });
        }

        let (checked, types, exports) = check_file_exports(file, &modules, &structs);
        for (name, members) in &exports.structs {
            let known = structs.entry(name.clone()).or_default();
            for m in members {
                if !known.iter().any(|k| k.name == m.name) {
                    known.push(m.clone());
                }
            }
        }
        exported.insert(unit.path.clone(), exports);
        for d in checked.into_iter() {
            diagnostics.push(d);
        }
        tables.insert(unit.path.clone(), types);
    }
    // Link qualified names through the exact import edge, including exports
    // supplied by a sibling file of a folder module. Structs are graph-wide.
    let mut members = HashMap::new();
    let mut primary = HashMap::new();
    let mut exports = HashMap::new();
    for unit in &graph.modules {
        let Some(table) = tables.get(&unit.path) else {
            continue;
        };
        let names = exports
            .entry(&unit.module_root)
            .or_insert_with(HashMap::new);
        for exp in &unit.facts.exports {
            if let Some(id) = table.resolution.root_binding(&exp.name) {
                names.insert(exp.name.clone(), id);
            }
        }
        for st in &unit.facts.structs {
            if st.is_primary {
                if let Some(id) = table.resolution.root_binding(&st.name) {
                    primary.insert(st.name.clone(), id);
                }
            }
            let fields = members.entry(st.name.clone()).or_insert_with(HashMap::new);
            for field in &st.members {
                fields.insert(field.name.clone(), DefId(field.span));
            }
        }
    }
    for unit in &graph.modules {
        let Some(table) = tables.get_mut(&unit.path) else {
            continue;
        };
        let modules = unit
            .import_targets
            .iter()
            .filter_map(|(imp, root)| Some((DefId(imp.span), exports.get(root)?)))
            .collect();
        table.link_members(&modules, &members, &primary);
    }
    tables
}

/// Last `Name` segment: `std/net/http` → `http`, `./math` → `math`.
#[must_use]
pub fn module_bind_name(segments: &[PathSeg]) -> Option<String> {
    segments.iter().rev().find_map(|s| match s {
        PathSeg::Name(n) => Some(n.clone()),
        PathSeg::Dot | PathSeg::DotDot => None,
    })
}

fn map_export_kind(k: ExportKind) -> BindingKind {
    match k {
        ExportKind::Mutable => BindingKind::Mutable,
        ExportKind::Immutable => BindingKind::Immutable,
        ExportKind::Const => BindingKind::Const,
        ExportKind::Struct => BindingKind::Struct,
    }
}

/// Param count of a top-level function bind anywhere in the folder module.
fn folder_fn_arity(graph: &ResolvedGraph, root: &Path, name: &str) -> Option<usize> {
    for unit in &graph.modules {
        if unit.module_root == *root {
            if let Some(&n) = unit.facts.fn_arities.get(name) {
                return Some(n);
            }
        }
    }
    None
}

fn type_from_ret_label(label: &str) -> Option<Type> {
    match label {
        "string" => Some(Type::String),
        "i64" => Some(Type::Int),
        "bool" => Some(Type::Bool),
        "bytes" => Some(Type::Bytes),
        "f64" => Some(Type::Float),
        "duration" => Some(Type::Duration),
        _ => None,
    }
}

/// Type of a runtime primitive from `echo_std`'s signature table.
///
/// A `value` parameter takes anything. A `value` result is `Unknown`: it fits
/// every use without being settled by one. std reads such results as records
/// (`r.ok`) and checks sentinels (`? r == 0`); an open variable there would let
/// the sentinel check export a list or a handle as an `i64`.
fn runtime_fn_type(unit: &ModuleUnit, name: &str) -> Option<Type> {
    if !echo_std::is_runtime_module_path(&unit.path) {
        return None;
    }
    let (params, ret) = echo_std::runtime_signature(name)?;
    let params = params
        .iter()
        .map(|p| type_from_ret_label(p).unwrap_or(Type::Value))
        .collect();
    Some(Type::func(
        params,
        type_from_ret_label(ret).unwrap_or(Type::Unknown),
    ))
}

/// Files with every file they import before them (post-order over import
/// edges). Import cycles are reported by the resolver; a back edge is skipped.
fn dependency_order(graph: &ResolvedGraph) -> Vec<&ModuleUnit> {
    fn visit<'g>(
        graph: &'g ResolvedGraph,
        i: usize,
        seen: &mut Vec<bool>,
        out: &mut Vec<&'g ModuleUnit>,
    ) {
        if seen[i] {
            return;
        }
        seen[i] = true;
        for (_, target_root) in &graph.modules[i].import_targets {
            for (j, dep) in graph.modules.iter().enumerate() {
                if dep.module_root == *target_root {
                    visit(graph, j, seen, out);
                }
            }
        }
        out.push(&graph.modules[i]);
    }
    let mut seen = vec![false; graph.modules.len()];
    let mut out = Vec::with_capacity(graph.modules.len());
    for i in 0..graph.modules.len() {
        visit(graph, i, &mut seen, &mut out);
    }
    out
}

/// If `name` is a top-level `$ name = ( ) { }` in the module, compute return shape.
fn fn_return_shape(unit: &ModuleUnit, name: &str) -> Option<ReturnShape> {
    if echo_std::is_runtime_module_path(&unit.path) {
        // Runtime primitives are plain-valued for check (print, …).
        return Some(ReturnShape::Plain);
    }
    let file = unit.parsed.file.as_ref()?;
    for stmt in &file.stmts {
        if let echo_ast::Stmt::Bind(b) = stmt {
            if b.name.name == name {
                if let Some(Expr::Fn { body, .. }) = &b.init {
                    return Some(effects_in_stmts(body).shape());
                }
            }
        }
    }
    None
}

/// Codes for e26 `.check`: `sem-*` / `res-*`.
#[must_use]
pub fn format_check_diag_codes(diagnostics: &Diagnostics) -> String {
    let mut out = String::new();
    for d in diagnostics.items() {
        if let Some(code) = d.code.as_deref() {
            if code.starts_with("sem-") || code.starts_with("res-") {
                out.push_str(code);
                out.push('\n');
            }
        }
    }
    out
}

#[must_use]
pub fn graph_paths(graph: &ResolvedGraph) -> Vec<PathBuf> {
    graph.modules.iter().map(|m| m.path.clone()).collect()
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use echo_cache::CacheLayout;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root() -> PathBuf {
        let mut p = std::env::temp_dir();
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!("echo-check-cache-{t}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn second_check_hits_the_parse_cache_and_keeps_types() {
        let root = temp_root();
        let src = root.join("prog.echo");
        fs::write(&src, "$ x = 1.5\n").unwrap();
        let layout = CacheLayout::for_project(&root);
        let store = ArtifactStore::new(layout);

        let first = check_entry_with_cache(&src, Some(&store));
        assert!(first.parse_cache.misses >= 1);
        assert_eq!(first.diagnostics.error_count(), 0);

        let second = check_entry_with_cache(&src, Some(&store));
        assert!(second.parse_cache.hits >= 1, "{:?}", second.parse_cache);
        let unit = &second.graph.modules[0];
        let file = unit.parsed.file.as_ref().expect("parsed");
        let echo_ast::Stmt::Bind(bind) = &file.stmts[0] else {
            panic!("expected a bind");
        };
        let init = bind.init.as_ref().expect("init").span();
        assert_eq!(
            second.types[&unit.path].of(init),
            Some(&Type::Float),
            "types are produced even when parsing hit the cache"
        );

        store.layout().clean().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    fn tempfile_dir() -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut p = std::env::temp_dir();
        p.push(format!("echo-import-ret-{t}"));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn defining_module_string_return_is_used_at_importer() {
        let dir = tempfile_dir();
        fs::write(
            dir.join("lib.echo"),
            "$ greet = () {\n    ^ \"hi\"\n}\n\\ greet\n",
        )
        .unwrap();
        let entry = dir.join("main.echo");
        fs::write(&entry, "/ ./lib\n$ x = lib.greet() + 1\n").unwrap();
        let checked = check_entry(&entry);
        let codes: Vec<_> = checked
            .diagnostics
            .items()
            .iter()
            .filter_map(|d| d.code.clone())
            .collect();
        assert!(
            codes.iter().any(|c| c == "sem-type-mismatch"),
            "string + int at importer: {codes:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imported_params_stay_value_when_return_kind_known() {
        let dir = tempfile_dir();
        fs::write(
            dir.join("lib.echo"),
            "$ show = (x) {\n    ^ \"ok\"\n}\n\\ show\n",
        )
        .unwrap();
        let entry = dir.join("main.echo");
        fs::write(
            &entry,
            "/ ./lib\n$ a = lib.show(1)\n$ b = lib.show(\"hi\")\n",
        )
        .unwrap();
        let checked = check_entry(&entry);
        assert_eq!(
            checked.diagnostics.error_count(),
            0,
            "known string return must not freeze params: {:?}",
            checked.diagnostics.items()
        );
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn same_spelled_exports_link_to_their_own_declarations() {
        let dir = tempfile_dir();
        for name in ["one", "two"] {
            fs::write(
                dir.join(format!("{name}.echo")),
                "$ f = () {\n    ^ 1\n}\n\\ f\n",
            )
            .unwrap();
        }
        let entry = dir.join("main.echo");
        fs::write(&entry, "/ ./one\n/ ./two\n^ one.f() + two.f()\n").unwrap();
        let checked = check_entry(&entry);
        assert!(
            checked.diagnostics.is_empty(),
            "{:?}",
            checked.diagnostics.items()
        );
        let one = checked.types[&dir.join("one.echo")]
            .resolution
            .root_binding("f")
            .unwrap();
        let two = checked.types[&dir.join("two.echo")]
            .resolution
            .root_binding("f")
            .unwrap();
        assert_ne!(one, two);
        let file = checked
            .graph
            .modules
            .iter()
            .find(|u| u.path == entry)
            .unwrap()
            .parsed
            .file
            .as_ref()
            .unwrap();
        let echo_ast::Stmt::Return(ret) = file.stmts.last().unwrap() else {
            panic!()
        };
        let Some(Expr::Binary { left, right, .. }) = &ret.value else {
            panic!()
        };
        for (e, id) in [(left, one), (right, two)] {
            let Expr::Call { callee, .. } = e.as_ref() else {
                panic!()
            };
            let Expr::Field { field, .. } = callee.as_ref() else {
                panic!()
            };
            assert_eq!(checked.types[&entry].resolution.id_at(field.span), Some(id));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
