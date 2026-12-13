//! Checks files on a background thread: syntax for every language, and for
//! Python, JavaScript and TypeScript also names (see `names`) and imports
//! between files: a module that doesn't exist, or a name the other file
//! doesn't define or export.
//!
//! Open files are checked from their unsaved text. With `folder` on, every
//! Python/JS/TS file in the folder is checked too, open or not, so Problems
//! shows the whole project, and names one plain script defines count in the
//! others (as with several `<script>` tags on a page).

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::SystemTime;

use tree_sitter::Parser;

use crate::diagnostics::{self, Diagnostic, Grammar, Severity, Source};
use crate::names::{self, Lang, ModPath, Span, Summary};

/// Folder checking stops at this many files.
const MAX_FILES: usize = 5000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Files parsed between sending results, while going through the folder.
const CHUNK: usize = 150;
const SKIP_DIRS: &[&str] = &[
    "node_modules", "target", "dist", "build", "out", "coverage", "venv", "env", "site-packages", "vendor",
    "bower_components", "__pycache__", "__pypackages__",
];
const JS_EXTS: &[&str] = &["ts", "tsx", "d.ts", "js", "jsx", "mjs", "cjs", "mts", "cts"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub syntax: bool,
    /// Undefined and unused names, and imports.
    pub names: bool,
    /// Check every file in the folder, not just open ones.
    pub folder: bool,
}

pub enum Job {
    /// An open file's text; `path` is None for a new file not yet saved.
    Buffer { id: u64, version: u64, path: Option<PathBuf>, grammar: Grammar, text: String },
    Closed { id: u64 },
    /// Look through the folder for files added, changed or removed.
    Scan(PathBuf),
    Options(Options),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Buffer { id: u64, version: u64 },
    /// A file that isn't open (or no longer is). An empty list clears it.
    File(PathBuf),
}

pub struct Done {
    pub target: Target,
    pub diagnostics: Vec<Diagnostic>,
}

pub struct Project {
    jobs: Sender<Job>,
    results: Receiver<Done>,
}

impl Project {
    /// `notify` runs on the worker after results are ready (e.g. to repaint).
    pub fn new(options: Options, notify: impl Fn() + Send + 'static) -> Self {
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (done_tx, results) = mpsc::channel();
        std::thread::Builder::new()
            .name("vex-check".into())
            .spawn(move || Worker::new(options, done_tx).run(job_rx, notify))
            .expect("can start the checking thread");
        Self { jobs, results }
    }

    pub fn send(&self, job: Job) {
        let _ = self.jobs.send(job);
    }

    pub fn results(&self) -> impl Iterator<Item = Done> + '_ {
        self.results.try_iter()
    }
}

struct File {
    summary: Arc<Summary>,
    /// Open in the editor: buffer id and version.
    open: Option<(u64, u64)>,
    mtime: Option<SystemTime>,
    /// Part of the folder being checked (results are sent for it).
    in_folder: bool,
    /// What was last sent for it.
    sent: Option<Vec<Diagnostic>>,
}

#[derive(Clone, Debug, PartialEq)]
enum Resolved {
    /// A file, or a package / folder.
    Found(PathBuf),
    /// Not in the project (a library): not checked.
    External,
    Missing,
}

#[derive(Default)]
struct ExportSet {
    names: HashSet<String>,
    /// Can't tell what's there; check nothing against it.
    opaque: bool,
}

struct Worker {
    options: Options,
    root: Option<PathBuf>,
    files: HashMap<PathBuf, File>,
    /// Open buffers: id to the key they're stored under.
    buffers: HashMap<u64, PathBuf>,
    parsers: HashMap<Grammar, Parser>,
    /// Paths still to read while going through the folder.
    pending: Vec<PathBuf>,
    /// Names defined by plain scripts and `declare global`.
    globals: HashSet<String>,
    exists: HashMap<PathBuf, bool>,
    exports: HashMap<PathBuf, Arc<ExportSet>>,
    out: Sender<Done>,
}

impl Worker {
    fn new(options: Options, out: Sender<Done>) -> Self {
        Self {
            options,
            root: None,
            files: HashMap::new(),
            buffers: HashMap::new(),
            parsers: HashMap::new(),
            pending: Vec::new(),
            globals: HashSet::new(),
            exists: HashMap::new(),
            exports: HashMap::new(),
            out,
        }
    }

    fn run(mut self, jobs: Receiver<Job>, notify: impl Fn()) {
        loop {
            // Wait for work, unless the folder is still being read.
            let mut batch = Vec::new();
            if self.pending.is_empty() {
                match jobs.recv() {
                    Ok(j) => batch.push(j),
                    Err(_) => return,
                }
            }
            batch.extend(jobs.try_iter());
            // Only the newest text of each buffer matters.
            let mut newest: HashMap<u64, usize> = HashMap::new();
            for (i, j) in batch.iter().enumerate() {
                if let Job::Buffer { id, .. } = j {
                    newest.insert(*id, i);
                }
            }
            let mut changed: Vec<PathBuf> = Vec::new();
            let mut everything = false;
            for (i, job) in batch.into_iter().enumerate() {
                match job {
                    Job::Buffer { id, version, path, grammar, text } => {
                        if newest.get(&id) == Some(&i) {
                            everything |= self.buffer(id, version, path, grammar, &text, &mut changed);
                        }
                    }
                    Job::Closed { id } => everything |= self.closed(id, &mut changed),
                    Job::Scan(root) => everything |= self.scan(root),
                    Job::Options(o) => {
                        let was_folder = self.options.folder;
                        self.options = o;
                        if o.folder != was_folder {
                            if let Some(root) = self.root.clone() {
                                self.scan(root);
                            }
                        }
                        for f in self.files.values_mut() {
                            f.sent = None; // resend everything with the new options
                        }
                        everything = true;
                    }
                }
            }
            // Part of the folder, between other work.
            let take = self.pending.len().min(CHUNK);
            let finished_reading = take > 0 && take == self.pending.len();
            for path in self.pending.split_off(self.pending.len() - take) {
                if self.load_disk(&path) {
                    changed.push(path);
                }
            }
            everything |= finished_reading;
            if everything {
                self.refresh_globals();
            }
            self.exports.clear();
            let keys: Vec<PathBuf> = if everything { self.files.keys().cloned().collect() } else { changed };
            let mut sent = false;
            for key in keys {
                sent |= self.publish(&key);
            }
            if sent {
                notify();
            }
        }
    }

    fn parse(&mut self, grammar: Grammar, text: &str, path: &Path) -> Summary {
        let parser = self.parsers.entry(grammar).or_insert_with(|| grammar.parser());
        let Some(tree) = parser.parse(text, None) else { return Summary::default() };
        let syntax = diagnostics::from_tree(&tree, text);
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let mut summary = names::analyze(grammar, tree.root_node(), text, file_name).unwrap_or_default();
        summary.has_syntax_errors |= !syntax.is_empty();
        summary.local.extend(syntax);
        summary.local.sort_by_key(|d| d.start);
        summary
    }

    /// Returns true if other files may need checking again.
    fn buffer(&mut self, id: u64, version: u64, path: Option<PathBuf>, grammar: Grammar, text: &str, changed: &mut Vec<PathBuf>) -> bool {
        let key = path.unwrap_or_else(|| PathBuf::from(format!("untitled-{id}")));
        let mut everything = false;
        if let Some(old) = self.buffers.get(&id).filter(|k| **k != key).cloned() {
            // Saved under a new name.
            everything |= self.closed(id, changed);
            self.buffers.remove(&id);
            let _ = old;
        }
        self.buffers.insert(id, key.clone());
        let summary = self.parse(grammar, text, &key);
        let old_shape = self.files.get(&key).map(|f| f.summary.shape());
        everything |= old_shape != Some(summary.shape());
        let in_folder = self.in_folder(&key);
        self.files.insert(key.clone(), File { summary: Arc::new(summary), open: Some((id, version)), mtime: None, in_folder, sent: None });
        changed.push(key);
        everything
    }

    fn closed(&mut self, id: u64, changed: &mut Vec<PathBuf>) -> bool {
        let Some(key) = self.buffers.remove(&id) else { return false };
        let keep = self.options.folder && self.in_folder(&key) && key.is_file();
        if keep && self.load_disk_forced(&key) {
            changed.push(key);
        } else if let Some(f) = self.files.remove(&key) {
            // No longer shown anywhere.
            if f.open.is_none() && f.sent.as_ref().is_some_and(|d| !d.is_empty()) {
                let _ = self.out.send(Done { target: Target::File(key), diagnostics: Vec::new() });
            }
        }
        true
    }

    fn in_folder(&self, path: &Path) -> bool {
        let Some(root) = &self.root else { return false };
        self.options.folder && path.starts_with(root) && checkable(path) && {
            let rel = path.strip_prefix(root).unwrap_or(path);
            !rel.components().any(|c| matches!(c, Component::Normal(n) if skip_dir(&n.to_string_lossy())))
        }
    }

    /// Read a file that isn't open; true if its summary changed.
    fn load_disk(&mut self, path: &Path) -> bool {
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if let Some(f) = self.files.get(path) {
            if f.open.is_some() || (f.mtime.is_some() && f.mtime == mtime) {
                if let Some(f) = self.files.get_mut(path) {
                    f.in_folder = f.in_folder || self.options.folder;
                }
                return false;
            }
        }
        self.load_disk_forced(path)
    }

    fn load_disk_forced(&mut self, path: &Path) -> bool {
        let Some(grammar) = grammar_of(path) else { return false };
        let Ok(text) = std::fs::read_to_string(path) else { return false };
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let summary = self.parse(grammar, &text, path);
        let in_folder = self.in_folder(path);
        let sent = self.files.get(path).and_then(|f| f.sent.clone()).filter(|_| in_folder);
        self.files.insert(path.to_path_buf(), File { summary: Arc::new(summary), open: None, mtime, in_folder, sent });
        true
    }

    /// Start (or redo) going through the folder. Returns true if files went away.
    fn scan(&mut self, root: PathBuf) -> bool {
        self.root = Some(root.clone());
        self.exists.clear();
        let mut found = Vec::new();
        if self.options.folder {
            walk(&root, &mut found);
        }
        let found_set: HashSet<&PathBuf> = found.iter().collect();
        let gone: Vec<PathBuf> = self.files.iter().filter(|(k, f)| f.open.is_none() && !found_set.contains(k)).map(|(k, _)| k.clone()).collect();
        let any_gone = !gone.is_empty();
        for k in gone {
            if let Some(f) = self.files.remove(&k) {
                if f.sent.as_ref().is_some_and(|d| !d.is_empty()) {
                    let _ = self.out.send(Done { target: Target::File(k), diagnostics: Vec::new() });
                }
            }
        }
        for f in self.files.values_mut() {
            f.in_folder = false;
        }
        let open: Vec<PathBuf> = self.files.keys().cloned().collect();
        for k in open {
            let inf = self.in_folder(&k);
            if let Some(f) = self.files.get_mut(&k) {
                f.in_folder = inf;
            }
        }
        // Read nearest-first, so what's at the top of the folder shows up first.
        found.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        self.pending = found;
        any_gone
    }

    fn refresh_globals(&mut self) {
        self.globals = self.files.values().filter(|f| f.open.is_some() || f.in_folder).flat_map(|f| f.summary.globals.iter().cloned()).collect();
    }

    /// Work out a file's problems and send them if they changed.
    fn publish(&mut self, key: &Path) -> bool {
        let Some(f) = self.files.get(key) else { return false };
        if f.open.is_none() && !f.in_folder {
            return false;
        }
        let summary = f.summary.clone();
        let open = f.open;
        let diags = self.link(key, &summary);
        let f = self.files.get_mut(key).unwrap();
        let unchanged = f.sent.as_ref() == Some(&diags) || (f.sent.is_none() && diags.is_empty() && open.is_none());
        if unchanged && !(open.is_some() && f.sent.is_none()) {
            f.sent = Some(diags);
            return false;
        }
        f.sent = Some(diags.clone());
        let target = match open {
            Some((id, version)) => Target::Buffer { id, version },
            None => Target::File(key.to_path_buf()),
        };
        self.out.send(Done { target, diagnostics: diags }).is_ok()
    }

    fn link(&mut self, key: &Path, s: &Summary) -> Vec<Diagnostic> {
        let mut out: Vec<Diagnostic> = s
            .local
            .iter()
            .filter(|d| if d.source == Source::Syntax { self.options.syntax } else { self.options.names })
            .cloned()
            .collect();
        if !self.options.names || s.lang.is_none() {
            return out;
        }
        let python = s.lang == Some(Lang::Python);
        let cross = key.is_absolute();
        let err = |span: Span, message: String| Diagnostic { start: span.start, end: span.end, message, severity: Severity::Error, source: Source::Names };

        // Names a star import may have brought in.
        let mut star_names: HashSet<String> = HashSet::new();
        let mut star_unknown = false;
        for imp in s.imports.iter().filter(|i| i.star && !i.reexport) {
            match if cross { self.resolve(key, &imp.module) } else { Resolved::External } {
                Resolved::Found(p) => {
                    let e = self.exports_of(&p, python);
                    star_unknown |= e.opaque;
                    star_names.extend(e.names.iter().cloned());
                }
                _ => star_unknown = true,
            }
        }
        if !star_unknown {
            for (name, span) in &s.undefined {
                if star_names.contains(name) || self.globals.contains(name) {
                    continue;
                }
                let (severity, message) = if python {
                    (Severity::Error, format!("`{name}` is not defined"))
                } else {
                    (Severity::Warning, format!("`{name}` is not defined"))
                };
                out.push(Diagnostic { start: span.start, end: span.end, message, severity, source: Source::Names });
            }
        }

        if cross {
            let mut resolved = Vec::with_capacity(s.imports.len());
            for imp in &s.imports {
                if imp.optional {
                    resolved.push(Resolved::External);
                    continue;
                }
                let r = self.resolve(key, &imp.module);
                let shown = imp.module.display();
                match &r {
                    Resolved::Missing if python => out.push(err(imp.span, format!("No module named `{shown}`"))),
                    Resolved::Missing => out.push(err(imp.span, format!("Cannot find module `{shown}`"))),
                    Resolved::Found(p) if !imp.names.is_empty() => {
                        let e = self.exports_of(p, python);
                        if !e.opaque {
                            for (name, span) in &imp.names {
                                if e.names.contains(name) || (python && (is_dunder(name) || self.submodule(p, name).is_some())) {
                                    continue;
                                }
                                let message = if python {
                                    format!("cannot import name `{name}` from `{shown}`")
                                } else if name == "default" {
                                    format!("`{shown}` has no default export")
                                } else {
                                    format!("`{shown}` has no export named `{name}`")
                                };
                                out.push(err(*span, message));
                            }
                        }
                    }
                    _ => {}
                }
                resolved.push(r);
            }
            for a in &s.attr_uses {
                let (Some(imp), Some(Resolved::Found(p))) = (s.imports.get(a.import), resolved.get(a.import)) else { continue };
                let (module, shown) = match &a.member {
                    None => (p.clone(), imp.module.display()),
                    // `from pkg import sub` then `sub.x`: only checked if `sub` is a module.
                    Some(m) if python => match self.submodule(p, m) {
                        Some(sub) => (sub, format!("{}.{m}", imp.module.display())),
                        None => continue,
                    },
                    Some(_) => continue,
                };
                let e = self.exports_of(&module, python);
                if e.opaque || e.names.contains(&a.attr) || (python && (is_dunder(&a.attr) || self.submodule(&module, &a.attr).is_some())) {
                    continue;
                }
                let message = if python {
                    format!("module `{shown}` has no attribute `{}`", a.attr)
                } else {
                    format!("`{shown}` has no export named `{}`", a.attr)
                };
                out.push(err(a.span, message));
            }
        }
        out.sort_by_key(|d| (d.start, d.severity));
        out.truncate(200);
        out
    }

    fn summary_of(&mut self, path: &Path) -> Option<Arc<Summary>> {
        if !self.files.contains_key(path) {
            self.load_disk_forced(path);
        }
        self.files.get(path).map(|f| f.summary.clone())
    }

    fn exists(&mut self, p: &Path) -> bool {
        if self.files.contains_key(p) {
            return true;
        }
        *self.exists.entry(p.to_path_buf()).or_insert_with(|| p.exists())
    }

    fn is_dir(&mut self, p: &Path) -> bool {
        self.exists(p) && p.is_dir()
    }

    /// `pkg/name.py` or `pkg/name/` for a package `pkg`.
    fn submodule(&mut self, package: &Path, name: &str) -> Option<PathBuf> {
        let dir = if package.file_name().is_some_and(|n| n == "__init__.py") { package.parent()? } else { package };
        if !self.is_dir(dir) {
            return None;
        }
        let file = dir.join(format!("{name}.py"));
        if self.exists(&file) {
            return Some(file);
        }
        let sub = dir.join(name);
        let init = sub.join("__init__.py");
        if self.exists(&init) {
            return Some(init);
        }
        self.is_dir(&sub).then_some(sub)
    }

    fn resolve(&mut self, from: &Path, module: &ModPath) -> Resolved {
        match module {
            ModPath::Python { dots, parts } => self.resolve_py(from, *dots, parts),
            ModPath::Js(spec) => self.resolve_js(from, spec),
        }
    }

    fn resolve_py(&mut self, from: &Path, dots: usize, parts: &[String]) -> Resolved {
        let Some(dir) = from.parent() else { return Resolved::External };
        if dots > 0 {
            let mut base = dir.to_path_buf();
            for _ in 1..dots {
                match base.parent() {
                    Some(p) => base = p.to_path_buf(),
                    None => return Resolved::External,
                }
            }
            return self.walk_py(&base, parts, true).unwrap_or(Resolved::Missing);
        }
        // Like Python's search path: a script's own folder (not a package's:
        // modules in a package import their siblings relatively), then the project's.
        let mut bases = Vec::new();
        if !self.exists(&dir.join("__init__.py")) {
            bases.push(dir.to_path_buf());
        }
        if let Some(root) = &self.root {
            bases.push(root.clone());
            bases.push(root.join("src"));
        }
        for base in bases {
            if let Some(r) = self.walk_py(&base, parts, false) {
                return r;
            }
        }
        Resolved::External
    }

    /// Find `parts` under `base`. None if the first part isn't there at all
    /// (so the module isn't from here).
    fn walk_py(&mut self, base: &Path, parts: &[String], relative: bool) -> Option<Resolved> {
        let mut cur = base.to_path_buf();
        if parts.is_empty() {
            return Some(Resolved::Found(self.package_entry(&cur)));
        }
        for (i, part) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let file = cur.join(format!("{part}.py"));
            let dir = cur.join(part);
            if last && self.exists(&file) {
                return Some(Resolved::Found(file));
            }
            if self.is_dir(&dir) && (relative || i > 0 || self.has_python(&dir)) {
                if last {
                    return Some(Resolved::Found(self.package_entry(&dir)));
                }
                cur = dir;
                continue;
            }
            return if i == 0 && !relative { None } else { Some(Resolved::Missing) };
        }
        None
    }

    fn package_entry(&mut self, dir: &Path) -> PathBuf {
        let init = dir.join("__init__.py");
        if self.exists(&init) { init } else { dir.to_path_buf() }
    }

    fn has_python(&mut self, dir: &Path) -> bool {
        if self.exists(&dir.join("__init__.py")) {
            return true;
        }
        std::fs::read_dir(dir)
            .map(|rd| rd.flatten().any(|e| e.path().extension().is_some_and(|x| x == "py")))
            .unwrap_or(false)
    }

    fn resolve_js(&mut self, from: &Path, spec: &str) -> Resolved {
        let relative = spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../");
        if !relative {
            return Resolved::External;
        }
        let Some(dir) = from.parent() else { return Resolved::External };
        let base = normalize(&dir.join(spec));
        let ext = base.extension().and_then(|e| e.to_str()).unwrap_or("");
        let code = JS_EXTS.contains(&ext);
        // TypeScript reads `./util.js` as `util.ts` (or its declarations) when there is one.
        let from_ts = from.extension().is_some_and(|e| matches!(e.to_str(), Some("ts" | "tsx" | "mts" | "cts")));
        let ts_variants: &[&str] = match ext {
            "js" | "jsx" => &["ts", "tsx", "d.ts"],
            "mjs" => &["mts", "d.mts"],
            "cjs" => &["cts", "d.cts"],
            _ => &[],
        };
        let stem = base.with_extension("");
        if from_ts {
            for e in ts_variants {
                let p = with_ext(&stem, e);
                if self.exists(&p) {
                    return Resolved::Found(p);
                }
            }
        }
        if self.exists(&base) && !self.is_dir(&base) {
            return Resolved::Found(base);
        }
        if code {
            for e in ts_variants {
                let p = with_ext(&stem, e);
                if self.exists(&p) {
                    return Resolved::Found(p);
                }
            }
            return Resolved::Missing;
        }
        if !ext.is_empty() && !self.is_dir(&base) && !matches!(ext, "config" | "service" | "test" | "spec" | "module" | "types" | "d" | "min") {
            // Another kind of file (.css, .json, .svg...): it just has to exist.
            return Resolved::Missing;
        }
        for e in JS_EXTS {
            let p = with_ext(&base, e);
            if self.exists(&p) {
                return Resolved::Found(p);
            }
        }
        if self.is_dir(&base) {
            for e in JS_EXTS {
                let p = base.join(format!("index.{e}"));
                if self.exists(&p) {
                    return Resolved::Found(p);
                }
            }
            return Resolved::Found(base); // a folder with a package.json, perhaps
        }
        Resolved::Missing
    }

    fn exports_of(&mut self, path: &Path, python: bool) -> Arc<ExportSet> {
        if let Some(e) = self.exports.get(path) {
            return e.clone();
        }
        // Guard against import cycles while working this one out.
        self.exports.insert(path.to_path_buf(), Arc::new(ExportSet { names: HashSet::new(), opaque: true }));
        let mut set = ExportSet::default();
        let is_dir = self.is_dir(path);
        let summary = if is_dir || grammar_of(path).is_none() { None } else { self.summary_of(path) };
        match summary {
            None => set.opaque = !(python && is_dir),
            Some(s) => {
                set.opaque = s.opaque || s.has_syntax_errors;
                set.names.extend(s.exports.iter().cloned());
                for imp in s.imports.iter().filter(|i| i.star) {
                    match self.resolve(path, &imp.module) {
                        Resolved::Found(p) => {
                            let e = self.exports_of(&p, python);
                            set.opaque |= e.opaque;
                            set.names.extend(e.names.iter().cloned());
                        }
                        _ => set.opaque = true,
                    }
                }
            }
        }
        let set = Arc::new(set);
        self.exports.insert(path.to_path_buf(), set.clone());
        set
    }
}

/// `__doc__`, `__name__`...: every module has these.
fn is_dunder(name: &str) -> bool {
    name.len() > 4 && name.starts_with("__") && name.ends_with("__")
}

fn grammar_of(path: &Path) -> Option<Grammar> {
    path.extension().and_then(|e| e.to_str()).and_then(Grammar::for_extension)
}

/// A file the folder check reads: Python, JavaScript or TypeScript, not minified.
fn checkable(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    grammar_of(path).and_then(Lang::of).is_some() && !name.contains(".min.") && !name.ends_with(".bundle.js")
}

fn skip_dir(name: &str) -> bool {
    name.starts_with('.') || SKIP_DIRS.contains(&name)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if out.len() >= MAX_FILES {
            return;
        }
        let Ok(ft) = e.file_type() else { continue };
        let path = e.path();
        if ft.is_dir() {
            if !skip_dir(&e.file_name().to_string_lossy()) {
                walk(&path, out);
            }
        } else if ft.is_file() && checkable(&path) && e.metadata().is_ok_and(|m| m.len() <= MAX_FILE_BYTES) {
            out.push(path);
        }
    }
}

/// `a/./b/../c` → `a/c`, without touching the disk.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn with_ext(p: &Path, ext: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const ALL: Options = Options { syntax: true, names: true, folder: true };

    fn temp_project(files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vex-project-{}-{}", std::process::id(), files.len() * 7919 + files[0].0.len()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, text) in files {
            let p = dir.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        dir.canonicalize().unwrap()
    }

    /// Run jobs and collect results until nothing more arrives.
    fn collect(project: &Project) -> HashMap<String, Vec<String>> {
        let mut out = HashMap::new();
        let mut last = Instant::now();
        let start = Instant::now();
        while last.elapsed() < Duration::from_millis(300) && start.elapsed() < Duration::from_secs(10) {
            for done in project.results() {
                let key = match done.target {
                    Target::Buffer { id, .. } => format!("buffer {id}"),
                    Target::File(p) => p.file_name().unwrap().to_string_lossy().into_owned(),
                };
                out.insert(key, done.diagnostics.iter().filter(|d| d.severity != Severity::Hint).map(|d| d.message.clone()).collect());
                last = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        out
    }

    #[test]
    fn python_imports_across_files() {
        let root = temp_project(&[
            ("app/__init__.py", ""),
            ("app/models.py", "class User: pass\ndef load(): pass\n"),
            ("app/util/__init__.py", "from .text import *\n"),
            ("app/util/text.py", "def slug(s): return s\n"),
            ("main.py", "import os\nfrom app.models import User, Missing\nfrom app import models, nothere\nimport app.gone\nfrom app.util import slug, other\nprint(os, User, Missing, nothere, slug, other, models.load, models.nope)\ntry:\n    from app.optional import extra\nexcept ImportError:\n    extra = None\n"),
        ]);
        let project = Project::new(ALL, || {});
        project.send(Job::Scan(root.clone()));
        let got = collect(&project);
        let main = &got["main.py"];
        assert_eq!(
            main,
            &[
                "cannot import name `Missing` from `app.models`",
                "cannot import name `nothere` from `app`",
                "No module named `app.gone`",
                "cannot import name `other` from `app.util`",
                "module `app.models` has no attribute `nope`",
            ],
            "{got:?}"
        );
        assert!(!got.contains_key("models.py"), "files without problems aren't sent: {got:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn javascript_imports_and_script_globals() {
        let root = temp_project(&[
            ("src/util.ts", "export function helper() {}\nexport default 1;\nexport interface Shape { a: number }\n"),
            ("src/index.ts", "export * from './util';\nexport { helper as h } from './util';\n"),
            ("src/app.ts", "import def, { helper, Shape, nope } from './util';\nimport { h } from './index';\nimport * as all from './index';\nimport './missing';\nimport css from './style.css';\nconsole.log(def, helper, h, all.helper, all.gone, css);\nlet s: Shape;\n"),
            ("web/a.js", "function shared() {}\nvar counter = 0;\n"),
            ("web/b.js", "shared(); counter++; notDefinedAnywhere();\n"),
        ]);
        let project = Project::new(ALL, || {});
        project.send(Job::Scan(root.clone()));
        let got = collect(&project);
        assert_eq!(
            got["app.ts"],
            ["`./util` has no export named `nope`", "Cannot find module `./missing`", "Cannot find module `./style.css`", "`./index` has no export named `gone`"],
            "{got:?}"
        );
        assert_eq!(got["b.js"], ["`notDefinedAnywhere` is not defined"], "names from other scripts count");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn open_buffers_use_unsaved_text_and_update_importers() {
        let root = temp_project(&[("lib.py", "def a(): pass\n"), ("main.py", "from lib import b\n")]);
        let project = Project::new(ALL, || {});
        project.send(Job::Scan(root.clone()));
        assert_eq!(collect(&project)["main.py"], ["cannot import name `b` from `lib`"]);
        // Defining `b` in the open (unsaved) lib.py fixes main.py.
        project.send(Job::Buffer { id: 1, version: 1, path: Some(root.join("lib.py")), grammar: Grammar::Python, text: "def a(): pass\ndef b(): pass\n".into() });
        let got = collect(&project);
        assert_eq!(got["main.py"], Vec::<String>::new(), "{got:?}");
        // Closing it without saving goes back to the file on disk.
        project.send(Job::Closed { id: 1 });
        assert_eq!(collect(&project)["main.py"], ["cannot import name `b` from `lib`"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn worker_returns_only_the_latest_version() {
        let project = Project::new(Options { folder: false, ..ALL }, || {});
        project.send(Job::Buffer { id: 7, version: 1, path: None, grammar: Grammar::Rust, text: "fn main( {".into() });
        project.send(Job::Buffer { id: 7, version: 2, path: None, grammar: Grammar::Rust, text: "fn main() {}".into() });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last = None;
        while Instant::now() < deadline {
            for done in project.results() {
                if let Target::Buffer { version, .. } = done.target {
                    last = Some((version, done.diagnostics.len()));
                }
            }
            if last.is_some_and(|(v, _)| v == 2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(last, Some((2, 0)));
    }

    /// `VEX_CHECK_DIR=/some/project cargo test --release -- --ignored --nocapture check_real_folder`
    #[test]
    #[ignore]
    fn check_real_folder() {
        let Some(dir) = std::env::var_os("VEX_CHECK_DIR") else { return };
        let root = PathBuf::from(dir).canonicalize().unwrap();
        let project = Project::new(ALL, || {});
        let start = Instant::now();
        project.send(Job::Scan(root.clone()));
        let mut by_message: HashMap<String, usize> = HashMap::new();
        let mut examples: HashMap<String, String> = HashMap::new();
        let mut files = 0;
        let mut last = Instant::now();
        while last.elapsed() < Duration::from_secs(3) {
            for done in project.results() {
                last = Instant::now();
                let Target::File(p) = done.target else { continue };
                files += 1;
                let hints = std::env::var_os("VEX_CHECK_HINTS").is_some();
                for d in done.diagnostics.iter().filter(|d| (d.severity == Severity::Hint) == hints) {
                    // Group "`foo` is not defined" by its shape and name.
                    *by_message.entry(d.message.clone()).or_default() += 1;
                    examples.entry(d.message.clone()).or_insert_with(|| format!("{}:{}", p.display(), d.start.line + 1));
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut v: Vec<_> = by_message.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        println!("{files} files with problems, {:?}", start.elapsed() - Duration::from_secs(3));
        let undefined: usize = v.iter().filter(|(m, _)| m.ends_with("is not defined")).map(|(_, n)| n).sum();
        let imports: usize = v.iter().filter(|(m, _)| !m.ends_with("is not defined")).map(|(_, n)| n).sum();
        println!("undefined names: {undefined}, import problems: {imports}");
        let limit: usize = std::env::var("VEX_CHECK_TOP").ok().and_then(|n| n.parse().ok()).unwrap_or(60);
        for (m, n) in v.iter().take(limit) {
            println!("{n:5}  {m}   e.g. {}", examples[m]);
        }
    }
}
