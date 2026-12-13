//! Name checks with tree-sitter, for Python, JavaScript and TypeScript: names
//! used but never defined, and imports and variables never used. Also lists
//! what each file defines and imports, so `project` can check imports across
//! files.
//!
//! Scopes are treated the lenient way: a name defined anywhere in a scope (or
//! one around it) counts for every use in it, so code that runs later, like a
//! function calling one defined below it, is never flagged.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use tree_sitter::{Node, Point};

use crate::buffer::Pos;
use crate::diagnostics::{Diagnostic, Grammar, Severity, Source};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Python,
    /// JavaScript and TypeScript (types are told apart by node kind).
    Js,
}

impl Lang {
    pub fn of(g: Grammar) -> Option<Self> {
        match g {
            Grammar::Python => Some(Lang::Python),
            Grammar::JavaScript | Grammar::TypeScript | Grammar::Tsx => Some(Lang::Js),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: Pos,
    pub end: Pos,
}

/// The module an import names.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ModPath {
    /// `from ..a.b import c` is 2 dots and ["a", "b"].
    Python { dots: usize, parts: Vec<String> },
    /// The specifier as written: "./util", "react".
    Js(String),
}

impl ModPath {
    pub fn display(&self) -> String {
        match self {
            ModPath::Python { dots, parts } => format!("{}{}", ".".repeat(*dots), parts.join(".")),
            ModPath::Js(s) => s.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Import {
    pub module: ModPath,
    /// Where the module is written.
    pub span: Span,
    /// Names taken from it, as named there ("default" for a JS default import).
    pub names: Vec<(String, Span)>,
    /// `from m import *` or `export * from "m"`.
    pub star: bool,
    /// `export ... from`: the names become this file's exports too.
    pub reexport: bool,
    /// Inside `try` (the code copes if it's missing): not checked.
    pub optional: bool,
}

/// `module.attr` where `module` is an imported module (`import os`, `import * as ns`).
#[derive(Clone, Debug)]
pub struct AttrUse {
    pub import: usize,
    /// For `from pkg import sub`: "sub", which may be a submodule.
    pub member: Option<String>,
    pub attr: String,
    pub span: Span,
}

/// What a file defines, imports and uses, for checking it against others.
#[derive(Clone, Debug, Default)]
pub struct Summary {
    /// Problems that need no other file: syntax errors, unused names.
    pub local: Vec<Diagnostic>,
    /// Names used but not defined in the file; another file may still define
    /// them (star imports, globals from scripts).
    pub undefined: Vec<(String, Span)>,
    pub imports: Vec<Import>,
    pub attr_uses: Vec<AttrUse>,
    /// What others can import: top-level names (Python) or exports (JS).
    pub exports: HashSet<String>,
    /// The exports can't be listed (CommonJS, `export =`, `__getattr__`).
    pub opaque: bool,
    /// Names this file makes global: everything at the top of a plain script
    /// (no import or export), and `declare global` in TypeScript.
    pub globals: Vec<String>,
    pub has_syntax_errors: bool,
    pub lang: Option<Lang>,
}

impl Summary {
    /// Changes when something other files depend on changes.
    pub fn shape(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let mut e: Vec<&String> = self.exports.iter().collect();
        e.sort();
        e.hash(&mut h);
        self.globals.hash(&mut h);
        self.opaque.hash(&mut h);
        self.has_syntax_errors.hash(&mut h);
        for i in self.imports.iter().filter(|i| i.star || i.reexport) {
            i.module.hash(&mut h);
            i.star.hash(&mut h);
        }
        h.finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScopeKind {
    Module,
    Function,
    Class,
    Block,
    Comprehension,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BindKind {
    Import,
    Variable,
    Other,
}

struct Bind {
    span: Span,
    kind: BindKind,
    used: bool,
    /// Say so if it's never used.
    report_unused: bool,
    /// Bound by an import: which one, and the name taken from it.
    import: Option<(usize, Option<String>)>,
}

struct Scope {
    parent: Option<usize>,
    kind: ScopeKind,
    names: HashMap<String, Bind>,
    /// Uses `locals()`, `eval`... names can't be tracked.
    dynamic: bool,
    /// Python `global` / `nonlocal` names: assigning them doesn't define a local.
    outer_names: HashSet<String>,
}

struct Use {
    name: String,
    span: Span,
    scope: usize,
    /// Counts as a use, but is never reported (types, typeof, error regions).
    soft: bool,
    attr: Option<(String, Span)>,
}

struct Walker<'a> {
    text: &'a str,
    lines: Vec<&'a str>,
    lang: Lang,
    scopes: Vec<Scope>,
    uses: Vec<Use>,
    imports: Vec<Import>,
    exports: HashSet<String>,
    opaque: bool,
    /// Inside types, `typeof` or an error region: uses are soft.
    soft: usize,
    /// Inside a Python annotation.
    annotation: usize,
    /// Has an import or export (a module, not a plain script).
    module: bool,
    /// Uses `require` / `module.exports` (CommonJS).
    commonjs: bool,
    jsx: bool,
    /// Names from `/* global a, b */` comments and `__all__`.
    declared: HashSet<String>,
    /// From `declare global { ... }`.
    global_decls: Vec<String>,
    in_declare_global: bool,
    /// A Python package's `__init__.py`.
    is_init: bool,
    /// TypeScript: type names (interfaces, aliases) aren't tracked, so names
    /// that may be types count as uses but aren't reported.
    typescript: bool,
    /// Inside `export ...` (for forms that don't use the `declaration` field).
    exporting: bool,
    /// Inside the body of a `try`.
    in_try: usize,
}

const MAX_BYTES: usize = 1024 * 1024;
const MAX_REPORTS: usize = 200;

/// Analyze one file. `file_name` matters for Python packages (`__init__.py`).
pub fn analyze(grammar: Grammar, root: Node, text: &str, file_name: &str) -> Option<Summary> {
    let lang = Lang::of(grammar)?;
    if text.len() > MAX_BYTES {
        return None;
    }
    let mut w = Walker {
        text,
        lines: text.split('\n').collect(),
        lang,
        scopes: vec![Scope { parent: None, kind: ScopeKind::Module, names: HashMap::new(), dynamic: false, outer_names: HashSet::new() }],
        uses: Vec::new(),
        imports: Vec::new(),
        exports: HashSet::new(),
        opaque: false,
        soft: 0,
        annotation: 0,
        module: false,
        commonjs: false,
        jsx: false,
        declared: HashSet::new(),
        global_decls: Vec::new(),
        in_declare_global: false,
        is_init: file_name == "__init__.py",
        typescript: matches!(grammar, Grammar::TypeScript | Grammar::Tsx),
        exporting: false,
        in_try: 0,
    };
    match lang {
        Lang::Python => w.py_children(root, 0),
        Lang::Js => w.js_children(root, 0),
    }
    let generated = is_generated(text);
    let mut summary = w.finish(file_name, root.has_error());
    if generated {
        // Generated code: not yours to fix, and often full of run-time tricks.
        summary.undefined.clear();
        summary.local.clear();
    }
    Some(summary)
}

/// Generated files say so near the top ("DO NOT EDIT", "@generated").
fn is_generated(text: &str) -> bool {
    let mut end = text.len().min(1500);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let head = text[..end].to_ascii_lowercase();
    ["do not edit", "@generated", "generated by", "auto-generated", "autogenerated", "code generated", "/* eslint-disable */"]
        .iter()
        .any(|m| head.contains(m))
}

impl<'a> Walker<'a> {
    fn pos(&self, p: Point) -> Pos {
        let line = self.lines.get(p.row).copied().unwrap_or("");
        let col = line.get(..p.column.min(line.len())).map_or(0, |s| s.chars().count());
        Pos::new(p.row, col)
    }

    fn span(&self, n: Node) -> Span {
        Span { start: self.pos(n.start_position()), end: self.pos(n.end_position()) }
    }

    fn text_of(&self, n: Node) -> &'a str {
        self.text.get(n.byte_range()).unwrap_or("")
    }

    fn scope(&mut self, kind: ScopeKind, parent: usize) -> usize {
        self.scopes.push(Scope { parent: Some(parent), kind, names: HashMap::new(), dynamic: false, outer_names: HashSet::new() });
        self.scopes.len() - 1
    }

    /// The nearest function (or module) scope: where `var` and walrus names go.
    fn function_scope(&self, mut s: usize) -> usize {
        loop {
            let sc = &self.scopes[s];
            if matches!(sc.kind, ScopeKind::Function | ScopeKind::Module) {
                return s;
            }
            match sc.parent {
                Some(p) => s = p,
                None => return s,
            }
        }
    }

    fn bind(&mut self, n: Node, s: usize, kind: BindKind, report_unused: bool) {
        let name = self.text_of(n).to_string();
        self.bind_name(name, self.span(n), s, kind, report_unused, None);
    }

    fn bind_name(&mut self, name: String, span: Span, s: usize, kind: BindKind, report_unused: bool, import: Option<(usize, Option<String>)>) {
        if name.is_empty() {
            return;
        }
        if self.scopes[s].outer_names.contains(&name) {
            return;
        }
        if self.in_declare_global {
            self.global_decls.push(name.clone());
        }
        let report_unused = report_unused && !name.starts_with('_') && self.soft == 0;
        match self.scopes[s].names.get_mut(&name) {
            Some(b) => {
                // Defined twice: only report if every definition would be.
                b.report_unused &= report_unused;
                if b.import.is_none() {
                    b.import = import;
                }
            }
            None => {
                self.scopes[s].names.insert(name, Bind { span, kind, used: false, report_unused, import });
            }
        }
    }

    fn use_name(&mut self, n: Node, s: usize) {
        self.use_with(n, s, None);
    }

    fn use_with(&mut self, n: Node, s: usize, attr: Option<(String, Span)>) {
        let name = self.text_of(n).to_string();
        if self.lang == Lang::Python {
            match name.as_str() {
                // These can define module names at run time: `globals().update(...)`.
                "globals" | "exec" | "__dict__" | "_convert_" | "global_enum" => self.scopes[0].dynamic = true,
                "locals" | "vars" | "eval" => {
                    let f = self.function_scope(s);
                    self.scopes[f].dynamic = true;
                }
                _ => {}
            }
        }
        if self.lang == Lang::Js && matches!(name.as_str(), "require" | "module" | "exports") {
            self.commonjs = true;
        }
        let span = self.span(n);
        self.uses.push(Use { name, span, scope: s, soft: self.soft > 0, attr });
    }

    fn soft_use(&mut self, name: &str, n: Node, s: usize) {
        let span = self.span(n);
        self.uses.push(Use { name: name.to_string(), span, scope: s, soft: true, attr: None });
    }

    // ---- Python ----------------------------------------------------------

    fn py_children(&mut self, n: Node, s: usize) {
        let mut c = n.walk();
        let kids: Vec<Node> = n.named_children(&mut c).collect();
        for k in kids {
            self.py(k, s);
        }
    }

    fn py(&mut self, n: Node, s: usize) {
        match n.kind() {
            "identifier" => self.use_name(n, s),
            "comment" | "string_content" | "escape_sequence" => {}
            "ERROR" => {
                self.soft += 1;
                self.py_children(n, s);
                self.soft -= 1;
            }
            "function_definition" => {
                if let Some(name) = n.child_by_field_name("name") {
                    self.bind(name, s, BindKind::Other, false);
                }
                let f = self.scope(ScopeKind::Function, s);
                if let Some(tp) = n.child_by_field_name("type_parameters") {
                    self.py_type_params(tp, f);
                }
                if let Some(params) = n.child_by_field_name("parameters") {
                    self.py_params(params, f, s);
                }
                if let Some(r) = n.child_by_field_name("return_type") {
                    self.py_annotation(r, s);
                }
                if let Some(body) = n.child_by_field_name("body") {
                    self.py_children(body, f);
                }
            }
            "lambda" => {
                let f = self.scope(ScopeKind::Function, s);
                if let Some(params) = n.child_by_field_name("parameters") {
                    self.py_params(params, f, s);
                }
                if let Some(body) = n.child_by_field_name("body") {
                    self.py(body, f);
                }
            }
            "class_definition" => {
                if let Some(name) = n.child_by_field_name("name") {
                    self.bind(name, s, BindKind::Other, false);
                }
                let c = self.scope(ScopeKind::Class, s);
                if let Some(tp) = n.child_by_field_name("type_parameters") {
                    self.py_type_params(tp, c);
                }
                if let Some(sup) = n.child_by_field_name("superclasses") {
                    self.py(sup, s);
                }
                if let Some(body) = n.child_by_field_name("body") {
                    self.py_children(body, c);
                }
            }
            "assignment" => {
                if let Some(left) = n.child_by_field_name("left") {
                    if self.text_of(left) == "__all__" {
                        if let Some(right) = n.child_by_field_name("right") {
                            self.collect_strings(right);
                        }
                    }
                    let simple = left.kind() == "identifier";
                    self.py_target(left, s, simple);
                }
                if let Some(t) = n.child_by_field_name("type") {
                    self.py_annotation(t, s);
                }
                if let Some(right) = n.child_by_field_name("right") {
                    self.py(right, s);
                }
            }
            "for_statement" => {
                if let Some(left) = n.child_by_field_name("left") {
                    self.py_target(left, s, false);
                }
                for f in ["right", "body", "alternative"] {
                    if let Some(k) = n.child_by_field_name(f) {
                        self.py(k, s);
                    }
                }
            }
            "list_comprehension" | "set_comprehension" | "dictionary_comprehension" | "generator_expression" => {
                let c = self.scope(ScopeKind::Comprehension, s);
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    if k.kind() == "for_in_clause" {
                        if let Some(left) = k.child_by_field_name("left") {
                            self.py_target(left, c, false);
                        }
                        let mut cur = k.walk();
                        let rights: Vec<Node> = k.children_by_field_name("right", &mut cur).collect();
                        for r in rights {
                            self.py(r, c);
                        }
                    } else {
                        self.py(k, c);
                    }
                }
            }
            "as_pattern" => {
                let alias = n.child_by_field_name("alias");
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    if Some(k) == alias {
                        match k.kind() {
                            "as_pattern_target" => {
                                if let Some(t) = k.named_child(0) {
                                    self.py_target(t, s, false);
                                }
                            }
                            _ => self.py_target(k, s, false),
                        }
                    } else {
                        self.py(k, s);
                    }
                }
            }
            "named_expression" => {
                if let Some(name) = n.child_by_field_name("name") {
                    let f = self.function_scope(s);
                    self.bind(name, f, BindKind::Variable, false);
                }
                if let Some(v) = n.child_by_field_name("value") {
                    self.py(v, s);
                }
            }
            "try_statement" => {
                let body = n.child_by_field_name("body");
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    let inside = Some(k) == body;
                    self.in_try += inside as usize;
                    self.py(k, s);
                    self.in_try -= inside as usize;
                }
            }
            "import_statement" => self.py_import(n, s),
            "import_from_statement" => self.py_import_from(n, s),
            "future_import_statement" => {}
            "global_statement" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).filter(|k| k.kind() == "identifier").collect();
                let f = self.function_scope(s);
                for k in kids {
                    self.bind(k, 0, BindKind::Other, false);
                    if f != 0 {
                        let name = self.text_of(k).to_string();
                        self.scopes[f].outer_names.insert(name);
                    }
                }
            }
            "nonlocal_statement" => {
                // The names are the enclosing function's: a use of those.
                let f = self.function_scope(s);
                let outer = self.scopes[f].parent.unwrap_or(0);
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).filter(|k| k.kind() == "identifier").collect();
                for k in kids {
                    self.use_name(k, outer);
                    let name = self.text_of(k).to_string();
                    self.scopes[f].outer_names.insert(name);
                }
            }
            "augmented_assignment" => {
                if n.child_by_field_name("left").is_some_and(|l| self.text_of(l) == "__all__") {
                    if let Some(right) = n.child_by_field_name("right") {
                        self.collect_strings(right);
                    }
                }
                self.py_children(n, s);
            }
            "call" => {
                let f = n.child_by_field_name("function");
                let on_all = f.filter(|f| f.kind() == "attribute").and_then(|f| f.child_by_field_name("object")).is_some_and(|o| self.text_of(o) == "__all__");
                if on_all {
                    if let Some(args) = n.child_by_field_name("arguments") {
                        self.collect_strings(args);
                    }
                }
                self.py_children(n, s);
            }
            "keyword_argument" => {
                if let Some(v) = n.child_by_field_name("value") {
                    self.py(v, s);
                }
            }
            "attribute" => {
                if let Some(obj) = n.child_by_field_name("object") {
                    let attr = n.child_by_field_name("attribute");
                    if attr.is_some_and(|a| matches!(self.text_of(a), "_convert_" | "__dict__" | "global_enum")) {
                        self.scopes[0].dynamic = true;
                    }
                    if obj.kind() == "identifier" {
                        let attr = attr.map(|a| (self.text_of(a).to_string(), self.span(a)));
                        self.use_with(obj, s, attr);
                    } else {
                        self.py(obj, s);
                    }
                }
            }
            "dotted_name" => {
                if let Some(first) = n.named_child(0) {
                    self.use_name(first, s);
                }
            }
            "case_clause" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    if k.kind() == "case_pattern" {
                        self.py_pattern(k, s);
                    } else {
                        self.py(k, s);
                    }
                }
            }
            "type" => {
                self.annotation += 1;
                self.py_children(n, s);
                self.annotation -= 1;
            }
            "string" if self.annotation > 0 => self.py_string_annotation(n, s),
            "typed_parameter" | "typed_default_parameter" | "default_parameter" => self.py_children(n, s),
            _ => self.py_children(n, s),
        }
    }

    /// An annotation: names in it are uses; names inside string annotations
    /// ("Foo") count as uses but aren't reported.
    fn py_annotation(&mut self, n: Node, s: usize) {
        self.annotation += 1;
        self.py(n, s);
        self.annotation -= 1;
    }

    fn py_string_annotation(&mut self, n: Node, s: usize) {
        static RE: OnceLock<regex::Regex> = OnceLock::new();
        let re = RE.get_or_init(|| regex::Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").unwrap());
        let names: Vec<&str> = re.find_iter(self.text_of(n)).map(|m| m.as_str()).collect();
        for name in names {
            self.soft_use(name, n, s);
        }
    }

    fn py_type_params(&mut self, n: Node, s: usize) {
        let mut stack = vec![n];
        while let Some(k) = stack.pop() {
            if k.kind() == "identifier" {
                self.bind(k, s, BindKind::Other, false);
                continue;
            }
            let mut cur = k.walk();
            stack.extend(k.named_children(&mut cur));
        }
    }

    fn py_params(&mut self, params: Node, f: usize, outer: usize) {
        let mut cur = params.walk();
        let kids: Vec<Node> = params.named_children(&mut cur).collect();
        for p in kids {
            match p.kind() {
                "identifier" => self.bind(p, f, BindKind::Other, false),
                "default_parameter" | "typed_default_parameter" => {
                    if let Some(name) = p.child_by_field_name("name") {
                        self.py_target(name, f, false);
                    }
                    if let Some(t) = p.child_by_field_name("type") {
                        self.py_annotation(t, outer);
                    }
                    if let Some(v) = p.child_by_field_name("value") {
                        self.py(v, outer);
                    }
                }
                "typed_parameter" => {
                    let mut cur = p.walk();
                    let kids: Vec<Node> = p.named_children(&mut cur).collect();
                    for k in kids {
                        if k.kind() == "type" {
                            self.py_annotation(k, outer);
                        } else {
                            self.py_target(k, f, false);
                        }
                    }
                }
                "list_splat_pattern" | "dictionary_splat_pattern" | "tuple_pattern" => self.py_target(p, f, false),
                _ => {}
            }
        }
    }

    /// Something assigned to: names in it are defined in `s`.
    fn py_target(&mut self, n: Node, s: usize, unused_candidate: bool) {
        match n.kind() {
            "identifier" => {
                let report = unused_candidate && self.scopes[s].kind == ScopeKind::Function;
                self.bind(n, s, BindKind::Variable, report);
            }
            "pattern_list" | "tuple_pattern" | "list_pattern" | "tuple" | "list" | "parenthesized_expression"
            | "list_splat_pattern" | "list_splat" | "dictionary_splat_pattern" | "expression_list" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    self.py_target(k, s, false);
                }
            }
            _ => self.py(n, s),
        }
    }

    /// A `case` pattern: bare names capture (define), dotted names are values.
    fn py_pattern(&mut self, n: Node, s: usize) {
        match n.kind() {
            "dotted_name" => {
                if n.named_child_count() == 1 {
                    if let Some(id) = n.named_child(0) {
                        if self.text_of(id) != "_" {
                            self.bind(id, s, BindKind::Variable, false);
                        }
                    }
                } else if let Some(first) = n.named_child(0) {
                    self.use_name(first, s);
                }
            }
            "identifier" => self.bind(n, s, BindKind::Variable, false),
            "class_pattern" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for (i, k) in kids.into_iter().enumerate() {
                    if i == 0 && k.kind() == "dotted_name" {
                        if let Some(first) = k.named_child(0) {
                            self.use_name(first, s);
                        }
                    } else {
                        self.py_pattern(k, s);
                    }
                }
            }
            "keyword_pattern" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).skip(1).collect();
                for k in kids {
                    self.py_pattern(k, s);
                }
            }
            "splat_pattern" => {
                if let Some(id) = n.named_child(0).filter(|k| k.kind() == "identifier") {
                    self.bind(id, s, BindKind::Variable, false);
                }
            }
            "as_pattern" => {
                let alias = n.child_by_field_name("alias");
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    if Some(k) == alias {
                        let t = if k.kind() == "as_pattern_target" { k.named_child(0) } else { Some(k) };
                        if let Some(t) = t {
                            self.py_target(t, s, false);
                        }
                    } else {
                        self.py_pattern(k, s);
                    }
                }
            }
            "dict_pattern" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    if n.child_by_field_name("key") == Some(k) {
                        self.py(k, s);
                    } else {
                        self.py_pattern(k, s);
                    }
                }
            }
            "case_pattern" | "union_pattern" | "list_pattern" | "tuple_pattern" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    self.py_pattern(k, s);
                }
            }
            _ => self.py(n, s),
        }
    }

    fn dotted_parts(&self, n: Node) -> Vec<String> {
        let mut cur = n.walk();
        n.named_children(&mut cur).filter(|k| k.kind() == "identifier").map(|k| self.text_of(k).to_string()).collect()
    }

    fn py_import(&mut self, n: Node, s: usize) {
        let mut cur = n.walk();
        let names: Vec<Node> = n.children_by_field_name("name", &mut cur).collect();
        for name in names {
            let (path_node, alias) = match name.kind() {
                "aliased_import" => (name.child_by_field_name("name"), name.child_by_field_name("alias")),
                _ => (Some(name), None),
            };
            let Some(path_node) = path_node else { continue };
            let parts = self.dotted_parts(path_node);
            if parts.is_empty() {
                continue;
            }
            let idx = self.imports.len();
            self.imports.push(Import {
                module: ModPath::Python { dots: 0, parts: parts.clone() },
                span: self.span(path_node),
                names: Vec::new(),
                star: false,
                reexport: false,
                optional: self.in_try > 0,
            });
            match alias {
                Some(a) => {
                    let name = self.text_of(a).to_string();
                    self.bind_name(name, self.span(a), s, BindKind::Import, true, Some((idx, None)));
                }
                None => {
                    // `import a.b` defines `a`; only a plain `import a` can be checked by attribute.
                    let first = path_node.named_child(0).unwrap_or(path_node);
                    let link = (parts.len() == 1).then_some((idx, None));
                    self.bind_name(parts[0].clone(), self.span(first), s, BindKind::Import, true, link);
                }
            }
        }
    }

    fn py_import_from(&mut self, n: Node, s: usize) {
        let Some(m) = n.child_by_field_name("module_name") else { return };
        let (dots, parts) = if m.kind() == "relative_import" {
            let mut dots = 0;
            let mut parts = Vec::new();
            let mut cur = m.walk();
            for k in m.named_children(&mut cur) {
                match k.kind() {
                    "import_prefix" => dots = self.text_of(k).chars().filter(|c| *c == '.').count(),
                    "dotted_name" => parts = self.dotted_parts(k),
                    _ => {}
                }
            }
            (dots, parts)
        } else {
            (0, self.dotted_parts(m))
        };
        if dots == 0 && parts.first().is_some_and(|p| p == "__future__") {
            return;
        }
        let idx = self.imports.len();
        let parts_first = parts.first().cloned();
        let mut import = Import { module: ModPath::Python { dots, parts }, span: self.span(m), names: Vec::new(), star: false, reexport: false, optional: self.in_try > 0 };
        let mut cur = n.walk();
        let kids: Vec<Node> = n.named_children(&mut cur).collect();
        let mut binds = Vec::new();
        for k in kids {
            if k == m {
                continue;
            }
            match k.kind() {
                "wildcard_import" => import.star = true,
                "dotted_name" => {
                    let name = self.text_of(k).to_string();
                    import.names.push((name.clone(), self.span(k)));
                    binds.push((name.clone(), self.span(k), name));
                }
                "aliased_import" => {
                    if let (Some(nm), Some(al)) = (k.child_by_field_name("name"), k.child_by_field_name("alias")) {
                        let name = self.text_of(nm).to_string();
                        import.names.push((name.clone(), self.span(nm)));
                        binds.push((self.text_of(al).to_string(), self.span(al), name));
                    }
                }
                _ => {}
            }
        }
        // In a package's __init__.py, importing `.sub` also defines `sub`.
        if let (true, 1, Some(first)) = (self.is_init, dots, parts_first.as_ref()) {
            self.bind_name(first.clone(), import.span, 0, BindKind::Other, false, None);
        }
        self.imports.push(import);
        for (local, span, name) in binds {
            self.bind_name(local, span, s, BindKind::Import, true, Some((idx, Some(name))));
        }
    }

    /// Strings in `__all__ = [...]`: those names count as used.
    fn collect_strings(&mut self, n: Node) {
        let mut stack = vec![n];
        while let Some(k) = stack.pop() {
            if k.kind() == "string_content" {
                self.declared.insert(self.text_of(k).to_string());
            }
            let mut cur = k.walk();
            stack.extend(k.named_children(&mut cur));
        }
    }

    // ---- JavaScript / TypeScript ----------------------------------------

    fn js_children(&mut self, n: Node, s: usize) {
        let mut c = n.walk();
        let kids: Vec<Node> = n.named_children(&mut c).collect();
        for k in kids {
            self.js(k, s);
        }
    }

    fn js_soft(&mut self, n: Node, s: usize) {
        self.soft += 1;
        self.js(n, s);
        self.soft -= 1;
    }

    fn js(&mut self, n: Node, s: usize) {
        let kind = n.kind();
        match kind {
            "identifier" | "shorthand_property_identifier" => self.use_name(n, s),
            "type_identifier" => {
                let name = self.text_of(n).to_string();
                self.soft_use(&name, n, s);
            }
            "property_identifier" | "private_property_identifier" | "statement_identifier" | "string_fragment"
            | "escape_sequence" | "regex" | "number" | "this" | "super" | "meta_property" => {}
            "comment" => self.js_comment(n),
            "ERROR" => {
                self.soft += 1;
                self.js_children(n, s);
                self.soft -= 1;
            }
            "variable_declaration" | "lexical_declaration" => {
                let target = if kind == "variable_declaration" { self.function_scope(s) } else { s };
                let mut cur = n.walk();
                let decls: Vec<Node> = n.named_children(&mut cur).filter(|k| k.kind() == "variable_declarator").collect();
                for d in decls {
                    if let Some(name) = d.child_by_field_name("name") {
                        self.js_pattern(name, target, s, true);
                    }
                    if let Some(t) = d.child_by_field_name("type") {
                        self.js_soft(t, s);
                    }
                    if let Some(v) = d.child_by_field_name("value") {
                        self.js(v, s);
                    }
                }
            }
            "function_declaration" | "generator_function_declaration" | "function_signature" => {
                if let Some(name) = n.child_by_field_name("name") {
                    let target = self.function_scope(s);
                    self.bind(name, target, BindKind::Other, false);
                }
                self.js_function(n, s);
            }
            "function_expression" | "function" | "generator_function" | "arrow_function" | "method_definition" => {
                self.js_function(n, s)
            }
            "class_declaration" | "abstract_class_declaration" => {
                if let Some(name) = n.child_by_field_name("name") {
                    self.bind(name, s, BindKind::Other, false);
                }
                let c = self.scope(ScopeKind::Block, s);
                self.js_class_parts(n, c);
            }
            "class" => {
                let c = self.scope(ScopeKind::Block, s);
                if let Some(name) = n.child_by_field_name("name") {
                    self.bind(name, c, BindKind::Other, false);
                }
                self.js_class_parts(n, c);
            }
            "statement_block" | "switch_body" | "class_static_block" => {
                let b = self.scope(ScopeKind::Block, s);
                self.js_children(n, b);
            }
            "for_statement" => {
                let b = self.scope(ScopeKind::Block, s);
                self.js_children(n, b);
            }
            "for_in_statement" => {
                let b = self.scope(ScopeKind::Block, s);
                let declared = n.child_by_field_name("kind").map(|k| self.text_of(k));
                if let Some(left) = n.child_by_field_name("left") {
                    match declared {
                        Some("var") => {
                            let f = self.function_scope(s);
                            self.js_pattern(left, f, b, false);
                        }
                        Some(_) => self.js_pattern(left, b, b, false),
                        None => self.js(left, b),
                    }
                }
                for f in ["right", "body"] {
                    if let Some(k) = n.child_by_field_name(f) {
                        self.js(k, b);
                    }
                }
            }
            "catch_clause" => {
                let b = self.scope(ScopeKind::Block, s);
                if let Some(p) = n.child_by_field_name("parameter") {
                    self.js_pattern(p, b, b, false);
                }
                if let Some(t) = n.child_by_field_name("type") {
                    self.js_soft(t, b);
                }
                if let Some(body) = n.child_by_field_name("body") {
                    self.js_children(body, b);
                }
            }
            "try_statement" => {
                let body = n.child_by_field_name("body");
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    let inside = Some(k) == body;
                    self.in_try += inside as usize;
                    self.js(k, s);
                    self.in_try -= inside as usize;
                }
            }
            "import_statement" => self.js_import(n, s),
            "export_statement" => self.js_export(n, s),
            "call_expression" => {
                if let (Some(f), Some(args)) = (n.child_by_field_name("function"), n.child_by_field_name("arguments")) {
                    let is_require = f.kind() == "identifier" && self.text_of(f) == "require";
                    if (is_require || f.kind() == "import") && self.soft == 0 {
                        if let Some(src) = args.named_child(0).filter(|a| a.kind() == "string") {
                            self.js_module_only(src);
                        }
                    }
                }
                self.js_children(n, s);
            }
            "member_expression" => {
                if let Some(obj) = n.child_by_field_name("object") {
                    if obj.kind() == "identifier" {
                        let attr = n.child_by_field_name("property").filter(|p| p.kind() == "property_identifier");
                        let attr = attr.map(|a| (self.text_of(a).to_string(), self.span(a)));
                        self.use_with(obj, s, attr);
                    } else {
                        self.js(obj, s);
                    }
                }
            }
            "jsx_opening_element" | "jsx_self_closing_element" => {
                self.jsx = true;
                let name = n.child_by_field_name("name");
                if let Some(name) = name {
                    match name.kind() {
                        // <div> is an element; <Foo> is a component, a name in scope.
                        "identifier" => {
                            let first = self.text_of(name).chars().next();
                            if first.is_some_and(|c| c.is_uppercase()) {
                                self.use_name(name, s);
                            }
                        }
                        "member_expression" => self.js(name, s),
                        _ => {}
                    }
                }
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).filter(|k| Some(*k) != name).collect();
                for k in kids {
                    self.js(k, s);
                }
            }
            "jsx_closing_element" => {}
            // TypeScript `import A = B.C`
            "import_alias" => {
                if let Some(id) = n.named_child(0).filter(|k| k.kind() == "identifier") {
                    self.bind(id, s, BindKind::Other, false);
                    if self.exporting {
                        self.exports.insert(self.text_of(id).to_string());
                    }
                }
                let mut cur = n.walk();
                let rest: Vec<Node> = n.named_children(&mut cur).skip(1).collect();
                for k in rest {
                    self.js_soft(k, s);
                }
            }
            "jsx_attribute" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).skip(1).collect();
                for k in kids {
                    self.js(k, s);
                }
            }
            "pair" => {
                if let Some(k) = n.child_by_field_name("key").filter(|k| k.kind() == "computed_property_name") {
                    self.js(k, s);
                }
                if let Some(v) = n.child_by_field_name("value") {
                    self.js(v, s);
                }
            }
            "assignment_expression" => {
                if let Some(left) = n.child_by_field_name("left") {
                    if matches!(left.kind(), "object_pattern" | "array_pattern") {
                        self.js_assign_pattern(left, s);
                    } else {
                        self.js(left, s);
                    }
                }
                if let Some(right) = n.child_by_field_name("right") {
                    self.js(right, s);
                }
            }
            "unary_expression" => {
                let typeof_ = n.child_by_field_name("operator").is_some_and(|o| self.text_of(o) == "typeof");
                if typeof_ {
                    // `typeof x` is fine even when x doesn't exist.
                    self.soft += 1;
                    self.js_children(n, s);
                    self.soft -= 1;
                } else {
                    self.js_children(n, s);
                }
            }
            "enum_declaration" => {
                if let Some(name) = n.child_by_field_name("name") {
                    self.bind(name, s, BindKind::Other, false);
                }
                let e = self.scope(ScopeKind::Block, s);
                if let Some(body) = n.child_by_field_name("body") {
                    let mut cur = body.walk();
                    let kids: Vec<Node> = body.named_children(&mut cur).collect();
                    for k in kids {
                        match k.kind() {
                            "property_identifier" => self.bind(k, e, BindKind::Other, false),
                            "enum_assignment" => {
                                if let Some(nm) = k.child_by_field_name("name") {
                                    self.bind(nm, e, BindKind::Other, false);
                                }
                                if let Some(v) = k.child_by_field_name("value") {
                                    self.js(v, e);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "internal_module" | "module" => {
                let name = n.child_by_field_name("name");
                if let Some(name) = name.filter(|k| matches!(k.kind(), "identifier" | "nested_identifier")) {
                    let first = if name.kind() == "nested_identifier" { name.named_child(0).unwrap_or(name) } else { name };
                    self.bind(first, s, BindKind::Other, false);
                }
                if let Some(body) = n.child_by_field_name("body") {
                    if name.is_some_and(|k| k.kind() == "string") {
                        self.js_soft(body, s); // `declare module "x"`: describes another module
                    } else {
                        self.js(body, s);
                    }
                }
            }
            "ambient_declaration" => {
                let global = {
                    let mut cur = n.walk();
                    n.children(&mut cur).any(|k| self.text_of(k) == "global")
                };
                if global {
                    let mut cur = n.walk();
                    let blocks: Vec<Node> = n.named_children(&mut cur).filter(|k| k.kind() == "statement_block").collect();
                    self.in_declare_global = true;
                    for b in blocks {
                        self.js_children(b, s);
                    }
                    self.in_declare_global = false;
                } else {
                    self.js_children(n, s);
                }
            }
            "type_alias_declaration" | "interface_declaration" | "index_signature" | "type_annotation" | "type_arguments"
            | "type_parameters" | "implements_clause" | "extends_type_clause" | "asserts_annotation"
            | "type_predicate_annotation" | "opting_type_annotation" | "omitting_type_annotation" | "type_query"
            | "method_signature" | "abstract_method_signature" | "call_signature" | "construct_signature"
            | "property_signature" => {
                self.soft += 1;
                self.js_children(n, s);
                self.soft -= 1;
            }
            k if k.ends_with("_type") && k != "predefined_type" => {
                self.soft += 1;
                self.js_children(n, s);
                self.soft -= 1;
            }
            _ => self.js_children(n, s),
        }
    }

    fn js_function(&mut self, n: Node, s: usize) {
        let f = self.scope(ScopeKind::Function, s);
        if matches!(n.kind(), "function_expression" | "function" | "generator_function") {
            if let Some(name) = n.child_by_field_name("name") {
                self.bind(name, f, BindKind::Other, false);
            }
        }
        if n.kind() == "method_definition" {
            if let Some(name) = n.child_by_field_name("name").filter(|k| k.kind() == "computed_property_name") {
                self.js(name, s);
            }
        }
        let mut cur = n.walk();
        let decorators: Vec<Node> = n.named_children(&mut cur).filter(|k| k.kind() == "decorator").collect();
        for d in decorators {
            self.js(d, s);
        }
        if let Some(tp) = n.child_by_field_name("type_parameters") {
            self.js_soft(tp, f);
        }
        if let Some(p) = n.child_by_field_name("parameters") {
            let mut cur = p.walk();
            let kids: Vec<Node> = p.named_children(&mut cur).collect();
            for k in kids {
                if k.kind() == "decorator" || k.kind() == "comment" {
                    self.js(k, f);
                } else {
                    self.js_pattern(k, f, f, false);
                }
            }
        }
        if let Some(p) = n.child_by_field_name("parameter") {
            self.js_pattern(p, f, f, false);
        }
        if let Some(r) = n.child_by_field_name("return_type") {
            self.js_soft(r, f);
        }
        if let Some(body) = n.child_by_field_name("body") {
            if body.kind() == "statement_block" {
                self.js_children(body, f);
            } else {
                self.js(body, f);
            }
        }
    }

    fn js_class_parts(&mut self, n: Node, c: usize) {
        let name = n.child_by_field_name("name");
        let mut cur = n.walk();
        let kids: Vec<Node> = n.named_children(&mut cur).filter(|k| Some(*k) != name).collect();
        for k in kids {
            match k.kind() {
                "class_body" => self.js_children(k, c),
                _ => self.js(k, c),
            }
        }
    }

    /// A declaration pattern: names in it are defined in `target`; default
    /// values are uses in `s`.
    fn js_pattern(&mut self, n: Node, target: usize, s: usize, report_unused: bool) {
        match n.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => self.bind(n, target, BindKind::Variable, report_unused),
            "object_pattern" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                // `const { a, ...rest } = x` often names `a` just to leave it out of `rest`.
                let report = report_unused && !kids.iter().any(|k| k.kind() == "rest_pattern");
                for k in kids {
                    match k.kind() {
                        "pair_pattern" => {
                            if let Some(key) = k.child_by_field_name("key").filter(|k| k.kind() == "computed_property_name") {
                                self.js(key, s);
                            }
                            if let Some(v) = k.child_by_field_name("value") {
                                self.js_pattern(v, target, s, report);
                            }
                        }
                        "object_assignment_pattern" => {
                            if let Some(l) = k.child_by_field_name("left") {
                                self.js_pattern(l, target, s, report);
                            }
                            if let Some(r) = k.child_by_field_name("right") {
                                self.js(r, s);
                            }
                        }
                        _ => self.js_pattern(k, target, s, report),
                    }
                }
            }
            "array_pattern" | "rest_pattern" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    self.js_pattern(k, target, s, report_unused);
                }
            }
            "assignment_pattern" => {
                if let Some(l) = n.child_by_field_name("left") {
                    self.js_pattern(l, target, s, report_unused);
                }
                if let Some(r) = n.child_by_field_name("right") {
                    self.js(r, s);
                }
            }
            "required_parameter" | "optional_parameter" => {
                if let Some(p) = n.child_by_field_name("pattern") {
                    self.js_pattern(p, target, s, report_unused);
                }
                if let Some(t) = n.child_by_field_name("type") {
                    self.js_soft(t, s);
                }
                if let Some(v) = n.child_by_field_name("value") {
                    self.js(v, s);
                }
                let mut cur = n.walk();
                let decorators: Vec<Node> = n.named_children(&mut cur).filter(|k| k.kind() == "decorator").collect();
                for d in decorators {
                    self.js(d, s);
                }
            }
            "this" | "comment" => {}
            _ => self.js(n, s),
        }
    }

    /// `({ a, b } = obj)`: assigning to names that must already exist.
    fn js_assign_pattern(&mut self, n: Node, s: usize) {
        match n.kind() {
            "shorthand_property_identifier_pattern" | "identifier" => self.use_name(n, s),
            "object_pattern" | "array_pattern" | "rest_pattern" => {
                let mut cur = n.walk();
                let kids: Vec<Node> = n.named_children(&mut cur).collect();
                for k in kids {
                    self.js_assign_pattern(k, s);
                }
            }
            "pair_pattern" => {
                if let Some(v) = n.child_by_field_name("value") {
                    self.js_assign_pattern(v, s);
                }
            }
            "assignment_pattern" | "object_assignment_pattern" => {
                if let Some(l) = n.child_by_field_name("left") {
                    self.js_assign_pattern(l, s);
                }
                if let Some(r) = n.child_by_field_name("right") {
                    self.js(r, s);
                }
            }
            _ => self.js(n, s),
        }
    }

    fn string_value(&self, n: Node) -> String {
        let mut cur = n.walk();
        let frag: String = n.named_children(&mut cur).filter(|k| k.kind() == "string_fragment").map(|k| self.text_of(k)).collect();
        frag
    }

    /// `require("./x")`, `import("./x")`, `import "./x"`: the module must exist.
    fn js_module_only(&mut self, src: Node) {
        let spec = self.string_value(src);
        self.imports.push(Import { module: ModPath::Js(spec), span: self.span(src), names: Vec::new(), star: false, reexport: false, optional: self.in_try > 0 });
    }

    fn js_import(&mut self, n: Node, s: usize) {
        self.module = true;
        let Some(src) = n.child_by_field_name("source") else {
            // `import x = require("y")`
            let mut cur = n.walk();
            let req: Vec<Node> = n.named_children(&mut cur).filter(|k| k.kind() == "import_require_clause").collect();
            for r in req {
                if let Some(id) = r.named_child(0).filter(|k| k.kind() == "identifier") {
                    self.bind(id, s, BindKind::Import, true);
                }
                if let Some(src) = r.child_by_field_name("source") {
                    self.js_module_only(src);
                }
            }
            return;
        };
        let idx = self.imports.len();
        let mut import =
            Import { module: ModPath::Js(self.string_value(src)), span: self.span(src), names: Vec::new(), star: false, reexport: false, optional: self.in_try > 0 };
        let mut binds: Vec<(Node, Option<String>)> = Vec::new();
        let mut cur = n.walk();
        let clauses: Vec<Node> = n.named_children(&mut cur).filter(|k| k.kind() == "import_clause").collect();
        for clause in clauses {
            let mut cur = clause.walk();
            let parts: Vec<Node> = clause.named_children(&mut cur).collect();
            for part in parts {
                match part.kind() {
                    "identifier" => {
                        import.names.push(("default".into(), self.span(part)));
                        binds.push((part, Some("default".into())));
                    }
                    "namespace_import" => {
                        if let Some(id) = part.named_child(0) {
                            binds.push((id, None));
                        }
                    }
                    "named_imports" => {
                        let mut cur = part.walk();
                        let specs: Vec<Node> = part.named_children(&mut cur).filter(|k| k.kind() == "import_specifier").collect();
                        for spec in specs {
                            let Some(name) = spec.child_by_field_name("name") else { continue };
                            let imported =
                                if name.kind() == "string" { self.string_value(name) } else { self.text_of(name).to_string() };
                            import.names.push((imported.clone(), self.span(name)));
                            let local = spec.child_by_field_name("alias").unwrap_or(name);
                            binds.push((local, Some(imported)));
                        }
                    }
                    _ => {}
                }
            }
        }
        self.imports.push(import);
        for (node, member) in binds {
            let name = self.text_of(node).to_string();
            self.bind_name(name, self.span(node), s, BindKind::Import, true, Some((idx, member)));
        }
    }

    fn js_export(&mut self, n: Node, s: usize) {
        self.module = true;
        let mut cur = n.walk();
        let tokens: Vec<&str> = n.children(&mut cur).filter(|k| !k.is_named()).map(|k| k.kind()).collect();
        if tokens.contains(&"default") {
            self.exports.insert("default".into());
        }
        if tokens.contains(&"=") {
            self.opaque = true; // TypeScript `export = x`
        }
        if let Some(src) = n.child_by_field_name("source") {
            let mut import = Import {
                module: ModPath::Js(self.string_value(src)),
                span: self.span(src),
                names: Vec::new(),
                star: false,
                reexport: true,
                optional: false,
            };
            let mut cur = n.walk();
            let kids: Vec<Node> = n.named_children(&mut cur).collect();
            let mut any = false;
            for k in kids {
                match k.kind() {
                    "export_clause" => {
                        any = true;
                        let mut cur = k.walk();
                        let specs: Vec<Node> = k.named_children(&mut cur).filter(|k| k.kind() == "export_specifier").collect();
                        for spec in specs {
                            let Some(name) = spec.child_by_field_name("name") else { continue };
                            let name_text = self.text_of(name).to_string();
                            import.names.push((name_text.clone(), self.span(name)));
                            let exported = spec.child_by_field_name("alias").map_or(name_text, |a| self.text_of(a).to_string());
                            self.exports.insert(exported);
                        }
                    }
                    "namespace_export" => {
                        any = true;
                        if let Some(id) = k.named_child(0) {
                            self.exports.insert(self.text_of(id).to_string());
                        }
                    }
                    _ => {}
                }
            }
            import.star = !any;
            self.imports.push(import);
            return;
        }
        let mut cur = n.walk();
        let kids: Vec<Node> = n.named_children(&mut cur).collect();
        for k in kids {
            match k.kind() {
                "export_clause" => {
                    let mut cur = k.walk();
                    let specs: Vec<Node> = k.named_children(&mut cur).filter(|k| k.kind() == "export_specifier").collect();
                    for spec in specs {
                        let Some(name) = spec.child_by_field_name("name") else { continue };
                        if self.typescript {
                            let text = self.text_of(name).to_string();
                            self.soft_use(&text, name, s); // may be an interface or type
                        } else {
                            self.use_name(name, s);
                        }
                        let exported = spec.child_by_field_name("alias").unwrap_or(name);
                        self.exports.insert(self.text_of(exported).to_string());
                    }
                }
                _ if n.child_by_field_name("declaration") == Some(k) => {
                    let before: HashSet<String> = self.scopes[s].names.keys().cloned().collect();
                    self.js(k, s);
                    // Everything the declaration defined is exported, and so used.
                    let added: Vec<String> = self.scopes[s].names.keys().filter(|n| !before.contains(*n)).cloned().collect();
                    for name in added {
                        if let Some(b) = self.scopes[s].names.get_mut(&name) {
                            b.report_unused = false;
                        }
                        self.exports.insert(name);
                    }
                    if let Some(name) = k.child_by_field_name("name") {
                        // Interfaces and type aliases (type names aren't tracked as bindings).
                        self.exports.insert(self.text_of(name).to_string());
                    }
                }
                _ => {
                    self.exporting = true;
                    self.js(k, s);
                    self.exporting = false;
                }
            }
        }
    }

    /// `/* global a, b:writable */` (as ESLint reads it).
    fn js_comment(&mut self, n: Node) {
        let text = self.text_of(n);
        let Some(body) = text.strip_prefix("/*").and_then(|t| t.strip_suffix("*/")) else { return };
        let body = body.trim_start();
        let Some(list) = body.strip_prefix("globals").or_else(|| body.strip_prefix("global")) else { return };
        if !list.starts_with(char::is_whitespace) {
            return;
        }
        for item in list.split([',', '\n', ' ', '\t']) {
            let name = item.split(':').next().unwrap_or("").trim();
            if !name.is_empty() {
                self.declared.insert(name.to_string());
            }
        }
    }

    // ---- results ---------------------------------------------------------

    fn finish(mut self, file_name: &str, has_errors: bool) -> Summary {
        let is_js = self.lang == Lang::Js;
        let script = is_js && !self.module && !self.commonjs;
        if self.jsx {
            if let Some(b) = self.scopes[0].names.get_mut("React") {
                b.used = true;
            }
        }
        for name in &self.declared {
            if let Some(b) = self.scopes[0].names.get_mut(name) {
                b.used = true;
            }
        }

        let builtins: &HashSet<&str> = if is_js { js_globals() } else { py_builtins() };
        let mut undefined = Vec::new();
        let mut attr_uses = Vec::new();
        let uses = std::mem::take(&mut self.uses);
        for u in &uses {
            let mut s = Some(u.scope);
            let mut crossed_function = false;
            let mut found = None;
            while let Some(i) = s {
                let sc = &self.scopes[i];
                // Python: a class body's names aren't visible inside its methods.
                let visible = !(sc.kind == ScopeKind::Class && crossed_function && !is_js);
                if visible && sc.names.contains_key(&u.name) {
                    found = Some(i);
                    break;
                }
                if sc.kind == ScopeKind::Function {
                    crossed_function = true;
                }
                s = sc.parent;
            }
            match found {
                Some(i) => {
                    let b = self.scopes[i].names.get_mut(&u.name).unwrap();
                    b.used = true;
                    if let (Some((idx, member)), Some((attr, span))) = (&b.import, &u.attr) {
                        if i == 0 {
                            attr_uses.push(AttrUse { import: *idx, member: member.clone(), attr: attr.clone(), span: *span });
                        }
                    }
                }
                None if u.soft || builtins.contains(u.name.as_str()) || self.declared.contains(&u.name) => {}
                None => {
                    // `undefined` and friends sit at the top of scope chains too.
                    if undefined.len() < MAX_REPORTS {
                        undefined.push((u.name.clone(), u.span));
                    }
                }
            }
        }
        // Names a scope uses with `locals()`/`eval` can't be followed.
        let dynamic_module = self.scopes[0].dynamic;
        if has_errors || dynamic_module {
            undefined.clear();
        }

        let mut local = Vec::new();
        let is_init = file_name == "__init__.py";
        for (si, sc) in self.scopes.iter().enumerate() {
            if sc.dynamic || has_errors {
                continue;
            }
            for (name, b) in &sc.names {
                if b.used || !b.report_unused {
                    continue;
                }
                let line = self.lines.get(b.span.start.line).copied().unwrap_or("");
                if line.contains("noqa") || line.contains("eslint-disable") {
                    continue;
                }
                let message = match b.kind {
                    BindKind::Import if si == 0 && is_init => continue, // a package's __init__ imports to re-export
                    BindKind::Import => format!("`{name}` is imported but never used"),
                    // A plain script's top-level names may be used by other scripts.
                    BindKind::Variable if si == 0 && (script || !is_js) => continue,
                    BindKind::Variable if is_js => format!("`{name}` is declared but never used"),
                    BindKind::Variable => format!("`{name}` is assigned but never used"),
                    BindKind::Other => continue,
                };
                local.push(Diagnostic { start: b.span.start, end: b.span.end, message, severity: Severity::Hint, source: Source::Names });
            }
        }
        local.sort_by_key(|d| d.start);
        local.truncate(MAX_REPORTS);

        let module_names: Vec<String> = self.scopes[0].names.keys().cloned().collect();
        let mut exports = self.exports;
        let mut opaque = self.opaque || (is_js && self.commonjs && exports.is_empty());
        if !is_js {
            exports.extend(module_names.iter().cloned());
            opaque |= self.scopes[0].names.contains_key("__getattr__") || dynamic_module;
        }
        let mut globals = self.global_decls;
        if script {
            globals.extend(module_names);
        }
        globals.sort();
        globals.dedup();
        Summary {
            local,
            undefined,
            imports: self.imports,
            attr_uses,
            exports,
            opaque,
            globals,
            has_syntax_errors: has_errors,
            lang: Some(self.lang),
        }
    }
}

/// Python's built-in names.
pub fn py_builtins() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        "abs aiter all anext any ascii bin bool breakpoint bytearray bytes callable chr classmethod compile complex \
         copyright credits delattr dict dir divmod enumerate eval exec exit filter float format frozenset getattr \
         globals hasattr hash help hex id input int isinstance issubclass iter len license list locals map max \
         memoryview min next object oct open ord pow print property quit range repr reversed round set setattr \
         slice sorted staticmethod str sum super tuple type vars zip __import__ __build_class__ Ellipsis \
         NotImplemented __name__ __file__ __doc__ __package__ __spec__ __loader__ __path__ __builtins__ \
         __annotations__ __dict__ __debug__ __cached__ __class__ __module__ __qualname__ \
         BaseException BaseExceptionGroup Exception ExceptionGroup ArithmeticError AssertionError AttributeError \
         BlockingIOError BrokenPipeError BufferError BytesWarning ChildProcessError ConnectionAbortedError \
         ConnectionError ConnectionRefusedError ConnectionResetError DeprecationWarning EOFError EncodingWarning \
         EnvironmentError FileExistsError FileNotFoundError FloatingPointError FutureWarning GeneratorExit IOError \
         ImportError ImportWarning IndentationError IndexError InterruptedError IsADirectoryError KeyError \
         KeyboardInterrupt LookupError MemoryError ModuleNotFoundError NameError NotADirectoryError \
         NotImplementedError OSError OverflowError PendingDeprecationWarning PermissionError ProcessLookupError \
         PythonFinalizationError RecursionError ReferenceError ResourceWarning RuntimeError RuntimeWarning \
         StopAsyncIteration StopIteration SyntaxError SyntaxWarning SystemError SystemExit TabError TimeoutError \
         TypeError UnboundLocalError UnicodeDecodeError UnicodeEncodeError UnicodeError UnicodeTranslateError \
         UnicodeWarning UserWarning ValueError Warning WindowsError ZeroDivisionError reveal_type reveal_locals"
            .split_whitespace()
            .collect()
    })
}

/// Names JavaScript code can use without defining them: the language's own,
/// browsers', Node's and common test runners'.
pub fn js_globals() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        "undefined NaN Infinity globalThis arguments eval isFinite isNaN parseFloat parseInt decodeURI \
         decodeURIComponent encodeURI encodeURIComponent escape unescape Object Function Array Number Boolean \
         String Symbol BigInt Math JSON Date RegExp Error AggregateError EvalError RangeError ReferenceError \
         SyntaxError TypeError URIError Promise Proxy Reflect Map Set WeakMap WeakSet WeakRef \
         FinalizationRegistry ArrayBuffer SharedArrayBuffer DataView Atomics Int8Array Uint8Array \
         Uint8ClampedArray Int16Array Uint16Array Int32Array Uint32Array Float16Array Float32Array Float64Array \
         BigInt64Array BigUint64Array Intl Iterator console setTimeout clearTimeout setInterval clearInterval \
         queueMicrotask structuredClone fetch Request Response Headers FormData URL URLSearchParams AbortController \
         AbortSignal Blob File FileReader TextEncoder TextDecoder ReadableStream WritableStream TransformStream \
         crypto Crypto CryptoKey SubtleCrypto performance atob btoa Event EventTarget CustomEvent MessageChannel \
         MessagePort MessageEvent BroadcastChannel WebSocket Worker SharedWorker WebAssembly navigator \
         window self document location history screen frames parent top opener localStorage sessionStorage \
         indexedDB caches alert confirm prompt print open close focus blur postMessage requestAnimationFrame \
         cancelAnimationFrame requestIdleCallback cancelIdleCallback getComputedStyle getSelection matchMedia \
         scrollTo scrollBy scroll addEventListener removeEventListener dispatchEvent innerWidth innerHeight \
         outerWidth outerHeight scrollX scrollY pageXOffset pageYOffset devicePixelRatio origin isSecureContext \
         customElements visualViewport speechSynthesis Image Audio Option XMLHttpRequest MutationObserver \
         ResizeObserver IntersectionObserver PerformanceObserver Node Element HTMLElement SVGElement \
         HTMLInputElement HTMLCanvasElement HTMLImageElement HTMLVideoElement HTMLAudioElement HTMLDivElement \
         HTMLButtonElement HTMLFormElement HTMLSelectElement HTMLTextAreaElement HTMLAnchorElement \
         HTMLTemplateElement Document DocumentFragment ShadowRoot Text Comment Range Selection DOMParser \
         XMLSerializer NodeList HTMLCollection DOMRect DOMException KeyboardEvent MouseEvent PointerEvent \
         TouchEvent WheelEvent FocusEvent InputEvent DragEvent ClipboardEvent ErrorEvent ProgressEvent \
         AnimationEvent TransitionEvent SubmitEvent PopStateEvent HashChangeEvent StorageEvent CanvasRenderingContext2D \
         OffscreenCanvas ImageData ImageBitmap createImageBitmap Path2D WebGLRenderingContext WebGL2RenderingContext \
         AudioContext MediaStream MediaRecorder Notification ServiceWorker Clipboard ClipboardItem \
         require module exports __dirname __filename process Buffer global setImmediate clearImmediate \
         describe it test expect beforeEach afterEach beforeAll afterAll jest vi suite context define \
         before after setup teardown suiteSetup suiteTeardown specify xit xdescribe fit fdescribe \
         Deno Bun await yield async SuppressedError DisposableStack AsyncDisposableStack event name status \
         XMLDocument DOMMatrix DOMPoint CSS CSSStyleSheet FontFace SVGSVGElement HTMLIFrameElement \
         HTMLLinkElement HTMLScriptElement HTMLStyleElement HTMLTableElement HTMLSpanElement \
         HTMLParagraphElement HTMLLabelElement HTMLOptionElement HTMLMediaElement HTMLBodyElement \
         HTMLHeadingElement HTMLLIElement HTMLUListElement HTMLTableRowElement HTMLTableCellElement \
         ElementInternals ValidityState NodeFilter TreeWalker Gamepad Geolocation BeforeUnloadEvent \
         CSSRule DataTransfer SVGForeignObjectElement this hasOwnProperty isPrototypeOf \
         propertyIsEnumerable toString valueOf toLocaleString constructor"
            .split_whitespace()
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(g: Grammar, text: &str) -> Summary {
        let mut p = g.parser();
        let tree = p.parse(text, None).unwrap();
        analyze(g, tree.root_node(), text, "test").unwrap()
    }

    fn undefined(g: Grammar, text: &str) -> Vec<String> {
        summary(g, text).undefined.into_iter().map(|(n, _)| n).collect()
    }

    fn unused(g: Grammar, text: &str) -> Vec<String> {
        summary(g, text).local.into_iter().map(|d| d.message).collect()
    }

    #[test]
    fn python_undefined_names() {
        let code = "import os\nfrom a import b as c\n\ndef f(x, *args, key=1, **kw):\n    y = x + c\n    for i in range(3):\n        print(i, y, args, kw, key)\n    return [z for z in args if z] + undefined_thing\n\nclass K:\n    attr = 1\n    def m(self):\n        return attr\n\nlambda q: q + os.sep\n";
        assert_eq!(undefined(Grammar::Python, code), ["undefined_thing", "attr"]);
        // Defined later in the file, by with/except/walrus/match, or by global.
        let code = "def f():\n    return g()\n\ndef g():\n    global h\n    h = 1\n    with open('x') as fh:\n        pass\n    try:\n        pass\n    except E as err:\n        print(err, fh)\n    if (n := 3):\n        print(n)\n    match n:\n        case Point(x=px) | [px, *rest]:\n            print(px, rest)\n\nE = Exception\nprint(h, __name__, __file__)\n";
        assert_eq!(undefined(Grammar::Python, code), ["Point"]);
        assert_eq!(undefined(Grammar::Python, "print(f'{value!r:>{width}}')\nvalue = 1\n"), ["width"]);
        assert_eq!(undefined(Grammar::Python, "f(key=1)\ndef f(**k): pass\nobj = object()\nobj.attr.other = 2\n"), Vec::<String>::new());
    }

    #[test]
    fn python_unused() {
        let code = "import os, sys\nfrom typing import List\n\ndef f(a: 'List[int]'):\n    used = 1\n    unused = 2\n    _private = 3\n    return used + len(sys.argv)\n";
        assert_eq!(unused(Grammar::Python, code), ["`os` is imported but never used", "`unused` is assigned but never used"]);
        assert!(unused(Grammar::Python, "import os  # noqa\n").is_empty());
        assert!(unused(Grammar::Python, "import os\n__all__ = ['os']\n").is_empty());
        assert!(unused(Grammar::Python, "from a import x, y\n__all__ = []\n__all__ += ['x']\n__all__.extend(['y'])\n").is_empty());
        let code = "def outer():\n    full = False\n    def inner():\n        nonlocal full\n        full = True\n    return inner\n";
        assert!(unused(Grammar::Python, code).is_empty(), "{:?}", unused(Grammar::Python, code));
    }

    #[test]
    fn python_imports_and_exports() {
        let s = summary(Grammar::Python, "import a.b\nimport c as d\nfrom ..pkg import x, y as z\nfrom m import *\ndef top(): pass\nd.attr\n");
        let mods: Vec<String> = s.imports.iter().map(|i| i.module.display()).collect();
        assert_eq!(mods, ["a.b", "c", "..pkg", "m"]);
        assert_eq!(s.imports[2].names.iter().map(|n| n.0.as_str()).collect::<Vec<_>>(), ["x", "y"]);
        assert!(s.imports[3].star);
        assert!(s.exports.contains("top") && s.exports.contains("z") && s.exports.contains("a"));
        assert_eq!(s.attr_uses.len(), 1);
        assert_eq!(s.attr_uses[0].attr, "attr");
    }

    #[test]
    fn javascript_undefined_names() {
        let code = "import def, { a, b as c } from './m.js';\nimport * as ns from 'pkg';\nexport function f({ p, q: r = 1, ...s }, [t, u = 2], ...v) {\n  var w; let x = 1;\n  return p + r + s + t + u + v + w + x + typeof maybe + ns.y + def + a + c + missing;\n}\nconst o = { a, [c]: 1, m() { return this; } };\nlab: for (const [i, j] of o) { break lab; }\ntry {} catch (err) { console.log(err, window, i); }\nconst named = function inner() { return inner + arguments.length; };\nfor (let k = 0; k < 1; k++) {}\nfor (const key in o) { key; }\n({ a } = o);\n`t ${a} ${tpl}`;\n";
        assert_eq!(undefined(Grammar::JavaScript, code), ["missing", "i", "tpl"]);
        let code = "class C extends D { #p = 1; static s = C; m() { return this.#p + C; } }\nconst el = <Foo.Bar x={y}><div /></Foo.Bar>;\n";
        assert_eq!(undefined(Grammar::JavaScript, code), ["D", "Foo", "y"]);
        assert!(undefined(Grammar::JavaScript, "/* global $, jQuery */\n$('a'); jQuery.x;\n").is_empty());
    }

    #[test]
    fn typescript_types_are_not_values() {
        let code = "import type { T } from './t';\nimport { U } from './u';\ninterface I { a: T; m(x: number): Missing }\ntype A<V> = V | I;\nenum E { X, Y = X }\nnamespace N { export const z = 1 }\ndeclare const G: number;\nfunction f<V>(a: V, b?: A<V>): typeof G { return a as any; }\nclass K implements I { constructor(private p: number) {} a!: U; m(x: number) { return N.z + E.X + this.p + x; } }\nf(1);\n";
        assert_eq!(undefined(Grammar::TypeScript, code), Vec::<String>::new());
        assert!(unused(Grammar::TypeScript, code).is_empty(), "type-only uses count: {:?}", unused(Grammar::TypeScript, code));
    }

    #[test]
    fn javascript_unused_and_exports() {
        let code = "import { used, unused } from './m';\nexport const e = used;\nexport default function () {}\nexport { e as alias };\nexport * from './all';\nexport { r } from './r';\nfunction f() { const dead = 1; const { a, ...rest } = {}; return rest; }\nf();\n";
        let s = summary(Grammar::JavaScript, code);
        let msgs: Vec<String> = s.local.iter().map(|d| d.message.clone()).collect();
        assert_eq!(msgs, ["`unused` is imported but never used", "`dead` is declared but never used"]);
        let mut e: Vec<&str> = s.exports.iter().map(|s| s.as_str()).collect();
        e.sort();
        assert_eq!(e, ["alias", "default", "e", "r"]);
        assert!(s.imports.iter().any(|i| i.star && i.reexport));
        assert!(s.globals.is_empty(), "a module has no globals");
    }

    #[test]
    fn generated_files_are_left_alone() {
        assert!(undefined(Grammar::JavaScript, "// GENERATED CODE -- DO NOT EDIT!\nproto.a = 1;\n").is_empty());
        assert_eq!(undefined(Grammar::JavaScript, "proto.a = 1;\n"), ["proto"]);
    }

    #[test]
    fn scripts_share_their_top_level_names() {
        let s = summary(Grammar::JavaScript, "function helper() {}\nvar count = 0;\nconst LIMIT = 3;\n");
        assert_eq!(s.globals, ["LIMIT", "count", "helper"]);
        assert!(s.local.is_empty(), "top-level script names may be used elsewhere");
        let s = summary(Grammar::JavaScript, "const fs = require('fs');\nmodule.exports = { a: 1 };\n");
        assert!(s.globals.is_empty() && s.opaque, "CommonJS is a module");
    }
}
