//! File-local semantics: scopes, bind rules, receiver legality, module imports.
//!
//! Authority: `docs/syntax.md`, `docs/semantics.md`, `docs/modules.md`.

#![forbid(unsafe_code)]

mod check;
mod const_eval;
mod effect;
mod infer;
mod interpolation;
mod model;
pub use interpolation::{StrPart, decode_rich_parts, interpolation_names};
mod types;
mod unify;

pub use const_eval::{
    ConstError, ConstValue, ShapeDefaults, eval_const_expr, eval_const_expr_with_shapes,
};
pub use effect::{ReturnShape, effects_in_stmts};
pub use infer::{TypeTable, infer_last_expr_type};
pub use model::{
    DefId, Definition, Lifetime, Region, RegionId, RegionKind, RegionType, Resolution, Transfer,
};
pub use types::Type;

use std::collections::HashMap;

use echo_ast::File;
use echo_diagnostics::Diagnostics;
use echo_parser::{Parsed, parse};
use echo_source::{SourceFile, Span};

/// Stable crate identity for workspace linkage checks.
pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

/// Binding kind for locals, imports, and module exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BindingKind {
    Mutable,
    Immutable,
    Const,
    /// Primary `% struct_name` type (or re-exported type).
    Struct,
    /// Module object from `/ path` (use `module.export`).
    Module,
}

/// One export available on an imported module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleExport {
    pub name: String,
    pub kind: BindingKind,
    /// If the export is a function, its `^` / `!` result shape.
    pub return_shape: Option<ReturnShape>,
    /// Parameter count when the export is a function value. `None` = unknown
    /// (runtime primitives, or a non-function export).
    pub arity: Option<usize>,
    /// Full type from the defining module's own check (`fn(i64) -> string`),
    /// closed there: its open number kinds already defaulted. `None` when the
    /// defining module was not checked first (a reported import cycle).
    pub ty: Option<Type>,
}

/// One member of an exported `%` struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructMember {
    pub name: String,
    pub ty: Type,
    /// A method (`$ m = () { }`), not a data field.
    pub method: bool,
    /// A data field with a default (`~ n = 0`).
    pub has_default: bool,
}

/// Struct name → members, from every file checked so far. Struct names are
/// unique in a program (`res-struct-dup-primary`), so one registry serves
/// every file: a `conn` met only as `listener.accept()`'s result still has
/// its methods.
pub type StructTypes = HashMap<String, Vec<StructMember>>;

/// Types a checked module offers its importers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportTypes {
    /// Top-level bind → its type.
    pub binds: HashMap<String, Type>,
    /// `%` / `@` struct in this file → its members.
    pub structs: HashMap<String, Vec<StructMember>>,
}

/// Module brought into scope by `/ path` (last path segment as name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedModule {
    pub name: String,
    pub span: Span,
    pub exports: Vec<ModuleExport>,
    /// The resolved `std/test` module: top-level calls into it register
    /// suites, which are checked after the file's export types are fixed
    /// (a test calling `min(2, 5)` must not decide `min`'s kinds).
    pub suite: bool,
}

/// Result of check through parse + local semantics.
#[derive(Debug, Clone)]
pub struct Checked {
    pub parsed: Parsed,
    pub diagnostics: Diagnostics,
}

/// Lex → parse → file-local semantic check (single-file, no imports).
#[must_use]
pub fn check_source(source: &SourceFile) -> Checked {
    let parsed = parse(source);
    let mut diagnostics = Diagnostics::new();
    for d in parsed.diagnostics.items() {
        diagnostics.push(d.clone());
    }
    if let Some(file) = &parsed.file {
        for d in check_file(file).into_iter() {
            diagnostics.push(d);
        }
    }
    Checked {
        parsed,
        diagnostics,
    }
}

/// Check with no imports.
#[must_use]
pub fn check_file(file: &File) -> Diagnostics {
    check_file_with_modules(file, &[])
}

/// Check with module-scoped imports already resolved.
#[must_use]
pub fn check_file_with_modules(file: &File, modules: &[ImportedModule]) -> Diagnostics {
    check_file_typed(file, modules).0
}

/// Check and keep the inferred types (see [`TypeTable`]).
#[must_use]
pub fn check_file_typed(file: &File, modules: &[ImportedModule]) -> (Diagnostics, TypeTable) {
    let (diagnostics, types, _) = check_file_exports(file, modules, &StructTypes::new());
    (diagnostics, types)
}

/// Check, keep the inferred types and the types this file exports.
/// `structs` holds the members of structs defined in files checked before.
#[must_use]
pub fn check_file_exports(
    file: &File,
    modules: &[ImportedModule],
    structs: &StructTypes,
) -> (Diagnostics, TypeTable, ExportTypes) {
    let (mut diagnostics, resolution) = check::analyze(file, modules);
    let (inferred, types, exports) = infer::infer_file(file, modules, structs, resolution);
    for d in inferred.into_iter() {
        diagnostics.push(d);
    }
    (diagnostics, types, exports)
}

/// Codes from this crate only (`sem-*`), one per line.
#[must_use]
pub fn format_sem_diag_codes(diagnostics: &Diagnostics) -> String {
    let mut out = String::new();
    for d in diagnostics.items() {
        if let Some(code) = d.code.as_deref() {
            if code.starts_with("sem-") {
                out.push_str(code);
                out.push('\n');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_source::SourceMap;

    fn codes(src: &str) -> Vec<String> {
        let mut map = SourceMap::new();
        let id = map.add("t.echo", src);
        let c = check_source(map.get(id).unwrap());
        c.diagnostics
            .items()
            .iter()
            .filter_map(|d| d.code.clone())
            .collect()
    }

    /// A spawned body's `^` ends the task, so returning the handle types the
    /// function as returning a `task`, not the task's Int result.
    #[test]
    fn task_handle_is_not_its_result() {
        let start = "$ start = () {\n  + t = () {\n    ^ 41\n  }\n  ^ t\n}\n";
        let joined = format!("{start}$ job = start()\n- v = job\n$ w = v + 1\n");
        assert!(codes(&joined).is_empty(), "{:?}", codes(&joined));
        let misused = format!(
            "{start}$ next = (n) {{\n  ^ n + 1\n}}\n$ job = start()\n$ w = next(job)\n- v = job\n"
        );
        let c = codes(&misused);
        assert!(c.iter().any(|x| x == "sem-type-mismatch"), "{c:?}");
    }

    /// Joining yields the task's own result type: a string result can go into
    /// a list of strings (it used to be typed Int whatever the task returned).
    #[test]
    fn join_yields_the_task_result_type() {
        let src = "$ t = () {\n  + h = () {\n    ^ \"s\"\n  }\n  ^ h\n}\n~ out = [\"\"]\n$ job = t()\n- v = job\n~ out[] = v\n";
        assert!(codes(src).is_empty(), "{:?}", codes(src));
        let bad = "$ t = () {\n  + h = () {\n    ^ \"s\"\n  }\n  ^ h\n}\n$ job = t()\n- v = job\n$ w = v + 1\n";
        let c = codes(bad);
        assert!(c.iter().any(|x| x == "sem-type-mismatch"), "{c:?}");
    }

    /// `a + b` with both unknown leaves one number kind open; a float use or a
    /// call site settles it, otherwise it defaults to Int at the end.
    #[test]
    fn arithmetic_on_unknowns_stays_numeric() {
        let mid = "$ mid = (a, b) {\n  ^ (a + b) / 2.0\n}\n$ m = mid(1.5, 2.5)\n";
        assert!(codes(mid).is_empty(), "{:?}", codes(mid));
        let add_f = "$ add = (a, b) {\n  ^ a + b\n}\n$ x = add(1.5, 2.5)\n";
        assert!(codes(add_f).is_empty(), "{:?}", codes(add_f));
        let add_i = "$ add = (a, b) {\n  ^ a + b\n}\n$ x = add(1, 2)\n$ y = x + 1\n";
        assert!(codes(add_i).is_empty(), "{:?}", codes(add_i));
        let both = "$ add = (a, b) {\n  ^ a + b\n}\n$ x = add(1.5, 2.5)\n$ y = add(1, 2)\n";
        let c = codes(both);
        assert!(c.iter().any(|x| x == "sem-type-mismatch"), "{c:?}");
    }

    /// A parameter a method is called on takes its struct from the call site;
    /// one body cannot serve two structs. Plain field reads stay dynamic.
    #[test]
    fn method_receiver_param_takes_one_struct() {
        let shapes = "% a {\n  ~ n = 1\n  $ get = () {\n    ^ .n\n  }\n}\n% b {\n  ~ n = 2\n  $ get = () {\n    ^ .n\n  }\n}\n";
        let one = format!("{shapes}$ read = (x) {{\n  ^ x.get()\n}}\n$ v = read(b {{}})\n");
        assert!(codes(&one).is_empty(), "{:?}", codes(&one));
        let two = format!(
            "{shapes}$ read = (x) {{\n  ^ x.get()\n}}\n$ v = read(a {{}})\n$ w = read(b {{}})\n"
        );
        let c = codes(&two);
        assert!(c.iter().any(|x| x == "sem-type-mismatch"), "{c:?}");
        let field = format!(
            "{shapes}$ peek = (x) {{\n  ^ x.n\n}}\n$ v = peek(a {{}})\n$ w = peek(b {{}})\n"
        );
        assert!(codes(&field).is_empty(), "{:?}", codes(&field));
    }

    /// With no float use, the open number kind defaults to Int.
    #[test]
    fn open_numbers_default_to_int() {
        let mut map = SourceMap::new();
        let src = "$ add = (a, b) {\n  ^ a + b\n}\n";
        let id = map.add("t.echo", src);
        let file = echo_parser::parse(map.get(id).unwrap()).file.expect("ast");
        let (_, types) = check_file_typed(&file, &[]);
        let at = src.find("a + b").expect("a + b") as u32;
        let span = Span::new(
            echo_source::SourceId::from_u32(0),
            echo_source::BytePos(at),
            echo_source::BytePos(at + 5),
        );
        assert_eq!(types.of(span), Some(&Type::Int));
    }

    #[test]
    fn dollar_ok() {
        assert!(codes("$ x = 1\n").is_empty());
    }

    #[test]
    fn capture_outer_mutable_rejected() {
        let c = codes("~ n = 1\n$ f = () {\n  ^ n\n}\n");
        assert!(c.iter().any(|x| x == "sem-capture"), "{c:?}");
    }

    #[test]
    fn capture_outer_param_as_callee_rejected() {
        // Nested closed body calling outer param used to skip capture (SEGV at run).
        let c = codes("$ compose = (f) {\n  $ h = (x) {\n    ^ f(x)\n  }\n  ^ h\n}\n");
        assert!(c.iter().any(|x| x == "sem-capture"), "{c:?}");
    }

    #[test]
    fn capture_outer_param_as_value_rejected() {
        let c = codes("$ wrap = (f) {\n  $ h = () {\n    ^ f\n  }\n  ^ h\n}\n");
        assert!(c.iter().any(|x| x == "sem-capture"), "{c:?}");
    }

    #[test]
    fn outer_free_fn_bind_ok_in_nested_body() {
        // Free fn bind has return shape → allowed code-ref from nested body.
        let c = codes(
            "$ double = (n) {\n  ^ n + n\n}\n$ make = () {\n  $ h = (x) {\n    ^ double(x)\n  }\n  ^ h\n}\n",
        );
        assert!(
            !c.iter().any(|x| x == "sem-capture"),
            "unexpected capture: {c:?}"
        );
    }

    #[test]
    fn struct_lit_missing_required_field() {
        let c = codes("% user {\n    $ name\n    ~ visits = 0\n}\n$ u = user { visits: 1 }\n");
        assert!(c.iter().any(|x| x == "sem-struct-missing-field"), "{c:?}");
    }

    #[test]
    fn struct_lit_omitted_default_ok() {
        let c = codes("% user {\n    $ name\n    ~ visits = 0\n}\n$ u = user { name: \"Ada\" }\n");
        assert!(!c.iter().any(|x| x.starts_with("sem-struct-")), "{c:?}");
    }

    #[test]
    fn struct_lit_unknown_field() {
        let c = codes("% user {\n    $ name\n}\n$ u = user { name: \"A\", z: 1 }\n");
        assert!(c.iter().any(|x| x == "sem-struct-unknown-field"), "{c:?}");
    }

    #[test]
    fn no_shadow_dollar() {
        let c = codes("$ x = 1\n$ x = 2\n");
        assert!(c.iter().any(|x| x == "sem-shadow"), "{c:?}");
    }

    #[test]
    fn tilde_update_ok() {
        assert!(codes("~ x = 1\n~ x = 2\n").is_empty());
    }

    #[test]
    fn tilde_cannot_update_immutable() {
        let c = codes("$ x = 1\n~ x = 2\n");
        assert!(c.iter().any(|x| x == "sem-immutable"), "{c:?}");
    }

    #[test]
    fn receiver_illegal_in_free_fn() {
        let c = codes("$ f = () {\n    ^ .n\n}\n");
        assert!(c.iter().any(|x| x == "sem-receiver"), "{c:?}");
    }

    #[test]
    fn use_before_bind_any_value() {
        let c = codes("$ a = b + 4\n$ b = 5\n");
        assert!(c.iter().any(|x| x == "sem-unbound"), "{c:?}");
    }

    #[test]
    fn use_before_bind_function_value_same_rule() {
        let c = codes("$ a = b()\n$ b = () {\n  ^ 1\n}\n");
        assert!(c.iter().any(|x| x == "sem-unbound"), "{c:?}");
    }

    #[test]
    fn bind_then_use_ok() {
        assert!(codes("$ b = 5\n$ a = b + 4\n").is_empty());
    }

    #[test]
    fn self_call_in_function_value_ok() {
        let c = codes("$ fact = (n) {\n  ? n == 0 {\n    ^ 1\n  }\n  ^ n * fact(n - 1)\n}\n");
        assert!(!c.iter().any(|x| x == "sem-unbound"), "{c:?}");
    }

    #[test]
    fn width_tag_cannot_follow_unary() {
        let c = codes("$ a = -<i32>32\n");
        assert!(
            c.iter().any(|x| x == "sem-width-unary"),
            "expected sem-width-unary, got {c:?}"
        );
        let c2 = codes("$ a = <i32> -32\n");
        assert!(
            !c2.iter().any(|x| x == "sem-width-unary"),
            "signed lit after tag is ok: {c2:?}"
        );
    }

    #[test]
    fn unknown_width_tag_is_error() {
        let c = codes("$ a = <u8> 1\n");
        assert!(
            c.iter().any(|x| x == "sem-width-unknown"),
            "expected sem-width-unknown, got {c:?}"
        );
        let c2 = codes("$ x = 1\n$ a = <int> x\n");
        assert!(
            c2.iter().any(|x| x == "sem-width-unknown"),
            "expected sem-width-unknown on cast, got {c2:?}"
        );
    }

    #[test]
    fn width_cast_rejects_non_numeric() {
        let c = codes("$ s = 'hi'\n$ a = <i32> s\n");
        assert!(
            c.iter().any(|x| x == "sem-width-cast"),
            "expected sem-width-cast, got {c:?}"
        );
    }

    #[test]
    fn imported_arity_is_checked() {
        use echo_source::BytePos;
        let mut map = SourceMap::new();
        let id = map.add("t.echo", "$ x = io.print()\n$ y = io.print(1, 2)\n");
        let p = parse(map.get(id).unwrap());
        let file = p.file.unwrap();
        let modules = [ImportedModule {
            name: "io".into(),
            suite: false,
            span: Span::new(id, BytePos(0), BytePos(1)),
            exports: vec![ModuleExport {
                name: "print".into(),
                kind: BindingKind::Immutable,
                return_shape: Some(ReturnShape::Plain),
                arity: Some(1),
                ty: None,
            }],
        }];
        let d = check_file_with_modules(&file, &modules);
        let codes: Vec<_> = d.items().iter().filter_map(|x| x.code.clone()).collect();
        assert_eq!(
            codes.iter().filter(|c| *c == "sem-arity").count(),
            2,
            "{codes:?}"
        );
    }

    fn module(name: &str, suite: bool, exports: Vec<ModuleExport>) -> ImportedModule {
        ImportedModule {
            name: name.into(),
            suite,
            span: Span::new(
                echo_source::SourceId::from_u32(0),
                echo_source::BytePos(0),
                echo_source::BytePos(1),
            ),
            exports,
        }
    }

    fn export(name: &str, kind: BindingKind, ty: Option<Type>) -> ModuleExport {
        ModuleExport {
            name: name.into(),
            kind,
            return_shape: Some(ReturnShape::Plain),
            arity: None,
            ty,
        }
    }

    fn func(params: Vec<Type>, ret: Type) -> Type {
        Type::Fn {
            params,
            ret: Box::new(ret),
            arity_known: true,
        }
    }

    fn exports_of(
        src: &str,
        modules: &[ImportedModule],
        structs: &StructTypes,
    ) -> (Vec<String>, ExportTypes) {
        let mut map = SourceMap::new();
        let id = map.add("t.echo", src);
        let file = parse(map.get(id).unwrap()).file.unwrap();
        let (d, _, x) = check_file_exports(&file, modules, structs);
        (d.items().iter().filter_map(|i| i.code.clone()).collect(), x)
    }

    /// A file's `std/test` suites are checked against its export types; they
    /// do not decide them. A helper the file does not export is settled by the
    /// suites that call it. Without the suite flag, the suite is an ordinary
    /// call site.
    #[test]
    fn suites_do_not_settle_export_types() {
        let body =
            "$ add = (a, b) {\n  ^ a + b\n}\ntest.it(\"t\", () {\n  $ n = add(1.5, 2.5)\n})\n";
        let exported = format!("{body}\\ add\n");
        let it = |suite| {
            let t = export("it", BindingKind::Immutable, None);
            module(
                "test",
                suite,
                vec![ModuleExport {
                    arity: Some(2),
                    ..t
                }],
            )
        };
        let none = StructTypes::new();
        let (codes, x) = exports_of(&exported, &[it(true)], &none);
        assert_eq!(x.binds["add"], func(vec![Type::Int, Type::Int], Type::Int));
        assert!(codes.iter().any(|c| c == "sem-type-mismatch"), "{codes:?}");
        let floats = func(vec![Type::Float, Type::Float], Type::Float);
        let (codes, _) = exports_of(body, &[it(true)], &none);
        assert!(
            codes.is_empty(),
            "an unexported helper is settled by its suite: {codes:?}"
        );
        let (codes, x) = exports_of(&exported, &[it(false)], &none);
        assert_eq!(x.binds["add"], floats);
        assert!(codes.is_empty(), "{codes:?}");
    }

    /// A parameter read only through fields takes the one struct its call
    /// sites pass (also through a forwarding function), and its field reads
    /// then have that struct's member types. Two structs make it a dynamic
    /// `value`, not an error: fields are read by name.
    #[test]
    fn field_read_params_take_their_struct_from_call_sites() {
        let shapes = "% a {\n  ~ n = 1\n}\n% b {\n  ~ n = \"x\"\n}\n";
        let none = StructTypes::new();
        let one = format!(
            "{shapes}$ peek = (x) {{\n  ^ x.n\n}}\n$ fwd = (y) {{\n  ^ peek(y)\n}}\n$ v = fwd(a {{}}) + 1.5\n"
        );
        let (codes, _) = exports_of(&one, &[], &none);
        assert!(
            codes.iter().any(|c| c == "sem-type-mismatch"),
            "x.n is a's int: {codes:?}"
        );
        let two = format!(
            "{shapes}$ peek = (x) {{\n  ^ x.n\n}}\n$ v = peek(a {{}})\n$ w = peek(b {{}})\n"
        );
        let (codes, _) = exports_of(&two, &[], &none);
        assert!(codes.is_empty(), "{codes:?}");
    }

    /// A struct checked in another file brings its members' types: a method
    /// call on a value made there is typed by that file's check.
    #[test]
    fn struct_members_from_other_files_type_method_calls() {
        let structs: StructTypes = [(
            "box".to_string(),
            vec![StructMember {
                name: "get".into(),
                ty: func(vec![], Type::Float),
                method: true,
                has_default: false,
            }],
        )]
        .into();
        let make = export(
            "make",
            BindingKind::Immutable,
            Some(func(vec![], Type::Named("box".into()))),
        );
        let m = module("m", false, vec![make]);
        let ok = "$ b = m.make()\n$ x = b.get() + 1.5\n";
        let (codes, _) = exports_of(ok, &[m.clone()], &structs);
        assert!(codes.is_empty(), "{codes:?}");
        let bad = "$ b = m.make()\n$ y = b.get() + 1\n";
        let (codes, _) = exports_of(bad, &[m], &structs);
        assert!(codes.iter().any(|c| c == "sem-type-mismatch"), "{codes:?}");
    }

    /// Each use of an import gets its own copy of the export's type: a float
    /// use of one `m.pick` call leaves another call an int.
    #[test]
    fn each_import_use_has_its_own_result_type() {
        use echo_source::BytePos;
        let src = "$ f = m.pick(1) + 1.5
$ i = m.pick(2) + 1
";
        let mut map = SourceMap::new();
        let id = map.add("t.echo", src);
        let file = parse(map.get(id).unwrap()).file.unwrap();
        let modules = [ImportedModule {
            name: "m".into(),
            suite: false,
            span: Span::new(id, BytePos(0), BytePos(1)),
            exports: vec![ModuleExport {
                name: "pick".into(),
                kind: BindingKind::Immutable,
                return_shape: Some(ReturnShape::Plain),
                arity: Some(1),
                ty: None,
            }],
        }];
        let (d, types) = check_file_typed(&file, &modules);
        assert_eq!(d.error_count(), 0, "{:?}", d.items());
        let at = |needle: &str| {
            let start = src.find(needle).unwrap() as u32;
            types
                .of(Span::new(
                    id,
                    BytePos(start),
                    BytePos(start + needle.len() as u32),
                ))
                .cloned()
        };
        assert_eq!(at("m.pick(1)"), Some(Type::Float));
        assert_eq!(at("m.pick(2)"), Some(Type::Int));
    }

    #[test]
    fn imported_arity_does_not_freeze_arg_kinds() {
        use echo_source::BytePos;
        let mut map = SourceMap::new();
        let id = map.add("t.echo", "io.print(1)\nio.print(\"a\")\n");
        let p = parse(map.get(id).unwrap());
        let file = p.file.unwrap();
        let modules = [ImportedModule {
            name: "io".into(),
            suite: false,
            span: Span::new(id, BytePos(0), BytePos(1)),
            exports: vec![ModuleExport {
                name: "print".into(),
                kind: BindingKind::Immutable,
                return_shape: Some(ReturnShape::Plain),
                arity: Some(1),
                ty: None,
            }],
        }];
        let d = check_file_with_modules(&file, &modules);
        assert_eq!(
            d.error_count(),
            0,
            "mixed-kind calls to the same import must stay open: {:?}",
            d.items()
        );
    }

    #[test]
    fn imported_return_kind_is_used_params_stay_value() {
        use echo_source::BytePos;
        let mut map = SourceMap::new();
        let id = map.add(
            "t.echo",
            "io.print(1)\nio.print(\"a\")\n$ s = str.from_int(1)\n$ x = s + 1\n",
        );
        let p = parse(map.get(id).unwrap());
        let file = p.file.unwrap();
        let modules = [
            ImportedModule {
                name: "io".into(),
                suite: false,
                span: Span::new(id, BytePos(0), BytePos(1)),
                exports: vec![ModuleExport {
                    name: "print".into(),
                    kind: BindingKind::Immutable,
                    return_shape: Some(ReturnShape::Plain),
                    arity: Some(1),
                    ty: None,
                }],
            },
            ImportedModule {
                name: "str".into(),
                suite: false,
                span: Span::new(id, BytePos(0), BytePos(1)),
                exports: vec![ModuleExport {
                    name: "from_int".into(),
                    kind: BindingKind::Immutable,
                    return_shape: Some(ReturnShape::Plain),
                    arity: Some(1),
                    ty: Some(Type::func(vec![Type::Value], Type::String)),
                }],
            },
        ];
        let d = check_file_with_modules(&file, &modules);
        let codes: Vec<_> = d.items().iter().filter_map(|x| x.code.clone()).collect();
        assert!(
            codes.iter().any(|c| c == "sem-type-mismatch"),
            "string + int should mismatch: {codes:?}"
        );
        assert!(
            !codes.iter().any(|c| c == "sem-arity"),
            "print mixed kinds must stay open: {codes:?}"
        );
    }

    #[test]
    fn value_param_does_not_poison_caller_var() {
        // `eq` pins params to `value`. Unifying the argument with `value`
        // must not freeze the caller's note (`a < 0` after `eq(a, 1)`).
        use echo_source::BytePos;
        let mut map = SourceMap::new();
        let id = map.add(
            "t.echo",
            "\
$ eq = (left, right) {
    ? left != right {
        $ n = 0
    }
}
% ht {
    $ bucket = () {
        ^ sip.sip(1)
    }
}
$ t = ht {}
$ a = t.bucket()
eq(a, 1)
? a < 0 {
    ^ 1
}
",
        );
        let p = parse(map.get(id).unwrap());
        let file = p.file.unwrap();
        let modules = [ImportedModule {
            name: "sip".into(),
            suite: false,
            span: Span::new(id, BytePos(0), BytePos(1)),
            exports: vec![ModuleExport {
                name: "sip".into(),
                kind: BindingKind::Immutable,
                return_shape: Some(ReturnShape::Plain),
                arity: Some(1),
                ty: None,
            }],
        }];
        let d = check_file_with_modules(&file, &modules);
        let codes: Vec<_> = d.items().iter().filter_map(|x| x.code.clone()).collect();
        assert!(
            !codes.iter().any(|c| c == "sem-type-mismatch"),
            "eq(a, 1) must not pin a to value: {codes:?} {:?}",
            d.items()
        );
        assert_eq!(d.error_count(), 0, "{:?}", d.items());
    }

    #[test]
    fn method_explicit_return_of_imported_int_is_not_receiver() {
        // Explicit `^ expr` wins (docs/semantics.md). An import with no known
        // type returns a free var, which must not pin the method to the
        // receiver (`hash_table.hash_key` → `hash.sip`).
        use echo_source::BytePos;
        let mut map = SourceMap::new();
        let id = map.add(
            "t.echo",
            "\
% ht {
    $ hash_key = () {
        ^ sip.sip(1)
    }
    $ bucket = () {
        $ h = .hash_key()
        ^ h + 1
    }
}
$ t = ht {}
$ n = t.bucket()
",
        );
        let p = parse(map.get(id).unwrap());
        let file = p.file.unwrap();
        let modules = [ImportedModule {
            name: "sip".into(),
            suite: false,
            span: Span::new(id, BytePos(0), BytePos(1)),
            exports: vec![ModuleExport {
                name: "sip".into(),
                kind: BindingKind::Immutable,
                return_shape: Some(ReturnShape::Plain),
                arity: Some(1),
                ty: None,
            }],
        }];
        let d = check_file_with_modules(&file, &modules);
        let codes: Vec<_> = d.items().iter().filter_map(|x| x.code.clone()).collect();
        assert!(
            !codes.iter().any(|c| c == "sem-type-mismatch"),
            "hash_key must stay an int, not the receiver: {codes:?} {:?}",
            d.items()
        );
        assert_eq!(d.error_count(), 0, "{:?}", d.items());
    }

    #[test]
    fn imported_arity_without_shape_is_still_a_function() {
        use echo_source::BytePos;
        let mut map = SourceMap::new();
        let id = map.add("t.echo", "io.print(1)\nio.print(\"a\")\n");
        let p = parse(map.get(id).unwrap());
        let file = p.file.unwrap();
        let modules = [ImportedModule {
            name: "io".into(),
            suite: false,
            span: Span::new(id, BytePos(0), BytePos(1)),
            exports: vec![ModuleExport {
                name: "print".into(),
                kind: BindingKind::Immutable,
                return_shape: None,
                arity: Some(1),
                ty: None,
            }],
        }];
        let d = check_file_with_modules(&file, &modules);
        assert_eq!(
            d.error_count(),
            0,
            "arity without shape must not monomorphize: {:?}",
            d.items()
        );
    }

    #[test]
    fn local_zero_arg_arity_is_checked() {
        let c = codes("$ f = () {\n    ^ 1\n}\n$ x = f(1)\n");
        assert!(
            c.iter().any(|x| x == "sem-arity"),
            "expected sem-arity on extra arg to zero-arg fn, got {c:?}"
        );
    }

    #[test]
    fn field_after_method_call() {
        let c = codes(
            "% counter {\n    ~ n\n    $ inc = () {\n        ~ .n = .n + 1\n    }\n}\n$ c = counter { n: 0 }\n$ x = c.inc().n\n",
        );
        assert!(c.is_empty(), "c.inc().n should type as the field: {c:?}");
    }

    #[test]
    fn method_is_not_a_value() {
        let c = codes(
            "% c {\n    ~ n = 0\n    $ inc = () {\n        ~ .n = .n + 1\n    }\n}\n$ x = c { n: 0 }\n$ f = x.inc\n",
        );
        assert!(
            c.iter().any(|x| x == "sem-method-value"),
            "expected sem-method-value, got {c:?}"
        );
    }

    #[test]
    fn hash_fn_expr_is_ok() {
        let c = codes("# F = () {\n    ^ 1\n}\n");
        assert!(
            !c.iter().any(|x| x == "sem-const" || x == "sem-hash-name"),
            "hash fn value should check: {c:?}"
        );
    }

    #[test]
    fn hash_call_still_rejected() {
        let c = codes("# A = 1\n# B = A()\n");
        assert!(
            c.iter().any(|x| x == "sem-const"),
            "expected sem-const for call in #, got {c:?}"
        );
    }

    #[test]
    fn width_cast_int_float_ok() {
        let c = codes("$ a = <f64> 3\n$ b = <i32> a\n");
        assert!(
            !c.iter()
                .any(|x| x == "sem-width-cast" || x == "sem-width-unknown"),
            "numeric casts should check: {c:?}"
        );
    }

    #[test]
    fn receiver_ok_in_method() {
        let src = "\
% c {
    ~ n = 0
    $ get = () {
        ^ .n
    }
}
";
        assert!(codes(src).is_empty(), "{:?}", codes(src));
    }

    #[test]
    fn hash_must_scream() {
        let c = codes("# max = 1\n");
        assert!(c.iter().any(|x| x == "sem-hash-name"), "{c:?}");
    }

    #[test]
    fn hash_const_eval_ok() {
        assert!(
            codes("# A = 1\n# B = A + 2\n").is_empty(),
            "{:?}",
            codes("# A = 1\n# B = A + 2\n")
        );
    }

    #[test]
    fn hash_const_duration_bytes_locator_ok() {
        let src = "# D = 5s\n# SUM = D + 10ms\n# B = b'raw'\n# P = p'/tmp'\n";
        assert!(
            !codes(src).iter().any(|x| x == "sem-const"),
            "duration/bytes/locator lits should fold in `#`: {:?}",
            codes(src)
        );
    }

    #[test]
    fn hash_const_list_and_range_ok() {
        let src = "# A = 10\n# XS = [A, A + 1]\n# R = 1..3\n# LO = 4\n# HI = 6\n# S = LO..HI\n";
        assert!(
            !codes(src).iter().any(|x| x == "sem-const"),
            "list/range lits should fold in `#`: {:?}",
            codes(src)
        );
    }

    #[test]
    fn hash_const_range_rejects_non_int() {
        let c = codes("# R = 1..5s\n");
        assert!(c.iter().any(|x| x == "sem-const"), "{c:?}");
    }

    #[test]
    fn hash_const_struct_and_anon_ok() {
        let src = "% point {\n    $ x\n    $ y\n}\n# X = 3\n# P = point { x: X, y: 4 }\n# Q = { a: 1, b: 2 }\n";
        assert!(
            !codes(src).iter().any(|x| x == "sem-const"),
            "named/anon struct lits should fold in `#`: {:?}",
            codes(src)
        );
    }

    #[test]
    fn hash_const_struct_rejects_call_field() {
        let c = codes("# Q = { a: f() }\n");
        assert!(c.iter().any(|x| x == "sem-const"), "{c:?}");
    }

    #[test]
    fn hash_const_field_and_index_ok() {
        let src = "# XS = [10, 20]\n# A = XS[0]\n# Q = { a: 1, b: 2 }\n# B = Q.a\n";
        assert!(
            !codes(src).iter().any(|x| x == "sem-const"),
            "field/index on `#` consts should fold: {:?}",
            codes(src)
        );
    }

    #[test]
    fn hash_const_index_oob() {
        let c = codes("# XS = [1]\n# A = XS[2]\n");
        assert!(c.iter().any(|x| x == "sem-const"), "{c:?}");
    }

    #[test]
    fn hash_const_missing_field() {
        let c = codes("# Q = { a: 1 }\n# B = Q.b\n");
        assert!(c.iter().any(|x| x == "sem-const"), "{c:?}");
    }

    #[test]
    fn hash_const_omitted_default_field() {
        let src = "% item {\n    $ name\n    ~ n = 0\n}\n# I = item { name: 'x' }\n# N = I.n\n";
        assert!(
            !codes(src).iter().any(|x| x == "sem-const"),
            "omitted `%` defaults should fill in `#` struct consts: {:?}",
            codes(src)
        );
    }

    #[test]
    fn hash_const_omitted_default_from_hash() {
        let src = "# BASE = 10\n% item {\n    $ name\n    ~ n = BASE\n}\n# I = item { name: 'x' }\n# N = I.n\n";
        assert!(
            !codes(src).iter().any(|x| x == "sem-const"),
            "foldable default `~ n = BASE` should fill: {:?}",
            codes(src)
        );
    }

    #[test]
    fn hash_const_rejects_call() {
        let c = codes("# A = f()\n");
        assert!(c.iter().any(|x| x == "sem-const"), "{c:?}");
    }

    #[test]
    fn hash_const_rejects_runtime_name() {
        let c = codes("$ x = 1\n# A = x\n");
        assert!(c.iter().any(|x| x == "sem-const"), "{c:?}");
    }

    #[test]
    fn break_outside_loop() {
        let c = codes("<\n");
        assert!(c.iter().any(|x| x == "sem-break"), "{c:?}");
    }

    #[test]
    fn continue_outside_loop() {
        let c = codes(">\n");
        assert!(c.iter().any(|x| x == "sem-continue"), "{c:?}");
    }

    #[test]
    fn error_return_rejected_at_top_level() {
        let c = codes("! \"x\"\n");
        assert!(
            c.iter().any(|x| x == "sem-error-return"),
            "top-level ! must be sem-error-return, got {c:?}"
        );
        let ok = codes("$ f = () {\n    ! \"x\"\n    ^ 0\n}\n");
        assert!(
            !ok.iter().any(|x| x == "sem-error-return"),
            "in-function ! is legal: {ok:?}"
        );
        let nested = codes("? | {\n    ! \"x\"\n}\n");
        assert!(
            nested.iter().any(|x| x == "sem-error-return"),
            "file-scope if is still outside a function: {nested:?}"
        );
        let task = codes("- r = {\n    ! 3\n}\n");
        assert!(
            !task.iter().any(|x| x == "sem-error-return"),
            "task block body may ! : {task:?}"
        );
    }

    /// Imported module name occupies the outer scope (same as old import-bind shadow).
    #[test]
    fn import_module_name_shadow() {
        use echo_source::BytePos;
        let mut map = SourceMap::new();
        let id = map.add("t.echo", "$ math = 1\n");
        let p = parse(map.get(id).unwrap());
        let file = p.file.unwrap();
        let modules = [ImportedModule {
            name: "math".into(),
            suite: false,
            span: Span::new(id, BytePos(0), BytePos(1)),
            exports: vec![],
        }];
        let d = check_file_with_modules(&file, &modules);
        assert!(
            d.items()
                .iter()
                .any(|x| x.code.as_deref() == Some("sem-shadow")),
            "{:?}",
            d.items()
        );
    }

    #[test]
    fn option_must_be_handled() {
        let src = "\
$ f = () {
    ^
    ^ 1
}
$ x = f()
";
        let c = codes(src);
        assert!(c.iter().any(|x| x == "sem-unhandled-option"), "{c:?}");
    }

    #[test]
    fn module_export_missing() {
        use echo_source::BytePos;
        let mut map = SourceMap::new();
        let id = map.add("t.echo", "$ x = math.missing\n");
        let p = parse(map.get(id).unwrap());
        let file = p.file.unwrap();
        let modules = [ImportedModule {
            name: "math".into(),
            suite: false,
            span: Span::new(id, BytePos(0), BytePos(1)),
            exports: vec![ModuleExport {
                name: "add".into(),
                kind: BindingKind::Immutable,
                return_shape: None,
                arity: None,
                ty: None,
            }],
        }];
        let d = check_file_with_modules(&file, &modules);
        assert!(
            d.items()
                .iter()
                .any(|x| x.code.as_deref() == Some("sem-module-export")),
            "{:?}",
            d.items()
        );
    }

    #[test]
    fn module_export_ok() {
        use echo_source::BytePos;
        let mut map = SourceMap::new();
        let id = map.add("t.echo", "$ x = math.add\n");
        let p = parse(map.get(id).unwrap());
        let file = p.file.unwrap();
        let modules = [ImportedModule {
            name: "math".into(),
            suite: false,
            span: Span::new(id, BytePos(0), BytePos(1)),
            exports: vec![ModuleExport {
                name: "add".into(),
                kind: BindingKind::Immutable,
                return_shape: None,
                arity: None,
                ty: None,
            }],
        }];
        let d = check_file_with_modules(&file, &modules);
        assert_eq!(d.error_count(), 0, "{:?}", d.items());
    }

    #[test]
    fn result_must_be_handled() {
        let src = "\
$ f = () {
    ! \"x\"
}
$ x = f()
";
        let c = codes(src);
        assert!(c.iter().any(|x| x == "sem-unhandled-result"), "{c:?}");
    }

    #[test]
    fn result_handled_in_effect_block() {
        let src = "\
$ f = () {
    ! \"x\"
}
& {
    $ y = f()
    ^ y
}
";
        let c = codes(src);
        assert!(!c.iter().any(|x| *x == "sem-unhandled-result"), "{c:?}");
    }

    #[test]
    fn effect_block_bind_ok() {
        let src = "\
$ f = () {
    ^ 1
}
& out = {
    $ y = f()
    ^ y
}
";
        let c = codes(src);
        assert!(!c.iter().any(|x| *x == "sem-unhandled-result"), "{c:?}");
    }

    #[test]
    fn result_match_ok() {
        let src = "\
$ f = () {
    ! \"x\"
    ^ 1
}
$ main = () {
    | f() {
        $ v { ^ }
        ! e { ^ }
    }
}
";
        let c = codes(src);
        assert!(!c.iter().any(|x| *x == "sem-unhandled-result"), "{c:?}");
    }

    #[test]
    fn result_match_colon_rejected() {
        // Result err arm is `! name`, not `: ` (docs/semantics.md).
        let c = codes(
            "$ f = () {\n    ! 1\n}\n| f() {\n    $ v {\n        ^ v\n    }\n    : {\n        ^ 0\n    }\n}\n",
        );
        assert!(
            c.iter().any(|x| x == "sem-match-arm"),
            "expected sem-match-arm for result `: ` err arm, got {c:?}"
        );
    }

    #[test]
    fn option_match_ok() {
        let src = "\
$ f = () {
    ^
    ^ 1
}
$ main = () {
    | f() {
        $ v { ^ }
        : { ^ }
    }
}
";
        let c = codes(src);
        assert!(!c.iter().any(|x| *x == "sem-unhandled-option"), "{c:?}");
    }

    #[test]
    fn option_match_incomplete() {
        // Option needs `$ name` some and `: ` none (docs/semantics.md).
        let c = codes("$ f = () {\n    ^\n    ^ 1\n}\n| f() {\n    $ v {\n        ^ v\n    }\n}\n");
        assert!(
            c.iter().any(|x| x == "sem-match-incomplete"),
            "expected sem-match-incomplete for option match without none, got {c:?}"
        );
    }

    #[test]
    fn option_match_mix_rejected() {
        // Cannot mix value arms with `$` / `:` on Option (docs/semantics.md).
        let c = codes(
            "$ f = () {\n    ^\n    ^ 1\n}\n| f() {\n    $ v {\n        ^ v\n    }\n    : {\n        ^ 0\n    }\n    1 {\n        ^ 0\n    }\n}\n",
        );
        assert!(
            c.iter().any(|x| x == "sem-match-arm"),
            "expected sem-match-arm for option value-arm mix, got {c:?}"
        );
    }

    #[test]
    fn option_match_bang_rejected() {
        // Option none arm is `: `, not `! name` (docs/semantics.md).
        let c = codes(
            "$ f = () {\n    ^\n    ^ 1\n}\n| f() {\n    $ v {\n        ^ v\n    }\n    ! e {\n        ^ e\n    }\n}\n",
        );
        assert!(
            c.iter().any(|x| x == "sem-match-arm"),
            "expected sem-match-arm for option `! name` none arm, got {c:?}"
        );
    }

    #[test]
    fn infer_int_add_ok() {
        let c = codes("$ x = 1 + 2\n");
        assert!(!c.iter().any(|x| *x == "sem-type-mismatch"), "{c:?}");
    }

    #[test]
    fn free_param_is_value_allows_mixed_call_sites() {
        // Unconstrained param (passthrough) pins to `value` — int and string ok.
        let c = codes(
            "\
$ id = (x) {
    ^ x
}
$ main = () {
    $ a = id(1)
    $ b = id(\"hi\")
    ^ a
}
",
        );
        assert!(
            !c.iter().any(|x| *x == "sem-type-mismatch"),
            "expected mixed id() calls to type-check, got {c:?}"
        );
    }

    #[test]
    fn list_len_helper_does_not_poison_caller_element_kind() {
        // Structural list use (for-in only) must not rewrite the caller's note
        // on `xs` to list(value) — later numeric ordering must still type-check.
        let c = codes(
            "\
$ count = (xs) {
    ~ n = 0
    * item : xs {
        ~ n = n + 1
    }
    ^ n
}
$ bubble = (xs) {
    $ n = count(xs)
    ~ j = 0
    * j < n - 1 {
        ? xs[j] > xs[j + 1] {
            ^ 1
        }
        ~ j = j + 1
    }
    ^ 0
}
$ main = () {
    ^ bubble([3, 1, 2])
}
",
        );
        assert!(
            !c.iter().any(|x| *x == "sem-type-mismatch"),
            "count(xs) must not poison xs element kind for later >, got {c:?}"
        );
    }

    #[test]
    fn dynamic_value_still_rejects_ordering() {
        // Real `value` payloads still cannot use >.
        let c = codes(
            "\
$ id = (x) {
    ^ x
}
$ main = () {
    $ a = id(1)
    $ b = id(2)
    ? a > b {
        ^ 1
    }
    ^ 0
}
",
        );
        assert!(
            c.iter().any(|x| *x == "sem-type-mismatch"),
            "expected value > value to fail, got {c:?}"
        );
    }

    #[test]
    fn value_key_field_allows_mixed_puts() {
        // Collection-shaped: free key field + eq-only method params → value.
        let c = codes(
            "\
% entry {
    $ key
    ~ value
}
% tab {
    $ put = (key, value) {
        $ e = entry { key: key, value: value }
        ? e.key == key {
            ^ .
        }
        ^ .
    }
}
$ main = () {
    $ t = tab {}
    t.put(1, 10)
    t.put(\"a\", 20)
    ^
}
",
        );
        assert!(
            !c.iter().any(|x| *x == "sem-type-mismatch"),
            "expected mixed put keys, got {c:?}"
        );
    }

    #[test]
    fn constrained_param_still_monomorphic() {
        // Arithmetic pins param to int — string call must fail.
        let c = codes(
            "\
$ add1 = (x) {
    ^ x + 1
}
$ main = () {
    $ a = add1(1)
    $ b = add1(\"no\")
    ^ a
}
",
        );
        assert!(
            c.iter().any(|x| *x == "sem-type-mismatch"),
            "expected string into int param to fail, got {c:?}"
        );
    }

    #[test]
    fn infer_int_float_mix_err() {
        let c = codes("$ x = 1 + 2.0\n");
        assert!(c.iter().any(|x| x == "sem-type-mismatch"), "{c:?}");
    }

    #[test]
    fn infer_bool_cond() {
        let c = codes("? 1 {\n    ^\n}\n");
        // 1 is not bool
        assert!(c.iter().any(|x| x == "sem-type-mismatch"), "{c:?}");
    }

    #[test]
    fn infer_not_callable() {
        let c = codes("$ x = 1\n$ y = x()\n");
        assert!(c.iter().any(|x| x == "sem-not-callable"), "{c:?}");
    }

    #[test]
    fn infer_width_mix_err() {
        // Two different non-default widths still do not mix.
        let c = codes("$ x = <i32>1 + <ui64>2\n");
        assert!(c.iter().any(|x| x == "sem-type-mismatch"), "{c:?}");
    }

    #[test]
    fn infer_width_default_ok() {
        let c = codes("$ x = <i64>1 + 2\n");
        assert!(!c.iter().any(|x| *x == "sem-type-mismatch"), "{c:?}");
    }

    #[test]
    fn infer_default_i64_yields_to_i32() {
        // Untagged / default i64 adopts a more specific width.
        let c = codes("$ x = <i32>1 + 2\n$ y = <i32>1 + <i64>2\n");
        assert!(!c.iter().any(|x| *x == "sem-type-mismatch"), "{c:?}");
    }

    #[test]
    fn field_width_from_default_allows_ops_without_cast() {
        // `~ v = <ui64> 0` → field is ui64; load/store ops need no re-tag.
        let c = codes("% s {\n    ~ v = <ui64> 0\n}\n$ t = s {}\n~ t.v = t.v + <ui64> 1\n");
        assert!(
            !c.iter().any(|x| *x == "sem-type-mismatch"),
            "expected field ui64 from default, got {c:?}"
        );
    }

    #[test]
    fn field_width_from_default_rejects_explicit_other_width_write() {
        // Untagged `1` yields to ui64; explicit non-default widths still clash.
        let c = codes("% s {\n    ~ v = <ui64> 0\n}\n$ t = s {}\n~ t.v = <i32> 1\n");
        assert!(
            c.iter().any(|x| *x == "sem-type-mismatch"),
            "expected mismatch writing i32 into ui64 field, got {c:?}"
        );
    }

    #[test]
    fn default_int_literal_yields_to_ui64_lane() {
        let c =
            codes("% s {\n    ~ v = <ui64> 0\n}\n$ t = s {}\n~ t.v = t.v + 1\n~ t.v = t.v << 3\n");
        assert!(
            !c.iter().any(|x| *x == "sem-type-mismatch"),
            "untagged lits should adopt ui64 field lane, got {c:?}"
        );
    }

    #[test]
    fn infer_duration_ok() {
        let c = codes("$ t = 5s\n$ u = 10ms\n");
        assert!(!c.iter().any(|x| *x == "sem-type-mismatch"), "{c:?}");
    }

    #[test]
    fn empty_match_is_incomplete() {
        // `| name { }` parses as a struct lit; use a non-name scrutinee.
        let c = codes("| 1 {\n}\n");
        assert!(
            c.iter().any(|x| x == "sem-match-incomplete"),
            "expected sem-match-incomplete for empty match, got {c:?}"
        );
        assert!(
            !c.iter().any(|x| x == "cg-unsupported"),
            "empty match is a check error, not codegen: {c:?}"
        );
        let call = codes("$ f = () {\n    ^ 1\n}\n| f() {\n}\n");
        assert!(
            call.iter().any(|x| x == "sem-match-incomplete"),
            "expected sem-match-incomplete for empty call match, got {call:?}"
        );
    }

    #[test]
    fn default_only_match_is_complete() {
        let c = codes("| 1 {\n    : {\n        ^\n    }\n}\n");
        assert!(
            !c.iter().any(|x| x == "sem-match-incomplete"),
            "default-only match is an arm, got {c:?}"
        );
    }
    fn checked_types(src: &str) -> TypeTable {
        let mut map = SourceMap::new();
        let id = map.add("regions.echo", src);
        let file = parse(map.get(id).unwrap()).file.unwrap();
        let (diagnostics, types) = check_file_typed(&file, &[]);
        assert!(diagnostics.is_empty(), "{:?}", diagnostics.items());
        types
    }

    #[test]
    fn disjoint_regions_and_outer_write_have_distinct_destinations() {
        let src = "~ out = [0]\n? 1 == 1 {\n    $ x = [1]\n    ~ out = x\n}\n? 2 == 2 {\n    $ x = 2\n}\n";
        let types = checked_types(src);
        let r = &types.resolution;
        let mut xs: Vec<_> = r.definitions().filter(|d| d.name == "x").collect();
        xs.sort_by_key(|d| d.id.0.start);
        assert_eq!(xs.len(), 2);
        assert_ne!(xs[0].id, xs[1].id);
        assert!(!r.outlives(xs[0].region, xs[1].region));
        assert_eq!(
            types.region_type(xs[1].id.0).unwrap().lifetime,
            Lifetime::Plain
        );
        let out = r.root_binding("out").unwrap();
        let dest = r.definition(out).unwrap().region;
        assert!(r.outlives(dest, xs[0].region));
        let (&value, transfer) = r
            .transfers
            .iter()
            .find(|(_, t)| t.place == Some(out) && t.from != dest)
            .unwrap();
        assert_eq!(r.id_at(value), Some(xs[0].id));
        assert_eq!(
            types.region_type(value).unwrap().lifetime,
            Lifetime::Scope(xs[0].region)
        );
        assert_eq!(transfer.to, Lifetime::Scope(dest));
    }

    #[test]
    fn borrowed_store_and_return_are_distinct_region_obligations() {
        let types = checked_types("$ add = (xs) {\n    ~ xs[] = [42]\n    ^ xs\n}\n");
        let r = &types.resolution;
        let param = r.definitions().find(|d| d.parameter).unwrap();
        let outer = r.definition(r.root_binding("add").unwrap()).unwrap();
        assert!(r.contains(outer.region, param.region));
        assert!(!r.outlives(outer.region, param.region));
        assert_eq!(
            types.region_type(param.id.0).unwrap().lifetime,
            Lifetime::Borrowed(param.id)
        );
        assert!(
            r.transfers
                .values()
                .any(|t| t.to == Lifetime::Borrowed(param.id))
        );
        assert!(r.transfers.values().any(|t| t.to == Lifetime::Caller));
    }

    #[test]
    fn capture_is_a_borrow_in_a_distinct_task_activation() {
        let types = checked_types("$ xs = [1]\n+ t = () [xs] {\n    ^ xs[0]\n}\n- n = t\n");
        let r = &types.resolution;
        let xs = r.root_binding("xs").unwrap();
        let param = r.definitions().find(|d| d.captured == Some(xs)).unwrap();
        assert_eq!(r.region(param.region).kind, RegionKind::Task);
        assert_ne!(param.id, xs);
        assert_eq!(r.source_binding(param.id.0), Some(xs));
        assert_eq!(
            types.region_type(param.id.0).unwrap().lifetime,
            Lifetime::Borrowed(param.id)
        );
    }

    #[test]
    fn closed_activations_reject_implicit_access_to_outer_storage() {
        for src in [
            "~ x = 1\n$ f = () {\n    ~ x = 2\n}\n",
            "$ x = 1\n$ f = () {\n    ^ \"{x}\"\n}\n",
            "$ x = 1\n+ t = {\n    ^ x\n}\n- y = t\n",
        ] {
            assert_eq!(codes(src), ["sem-capture"], "{src}");
        }
        assert_eq!(
            codes("# Q = { a: 1 }\n# B = Q.b\n"),
            ["sem-const", "sem-no-field"]
        );
    }
}
