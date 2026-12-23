//! Counts handwritten Rust and weighs the items `dead_code.py` reports.
//!
//! count REPO              production, test and generated size per crate, as TSV
//! weigh REPO DEAD.json    production lines each reported item occupies, as TSV
//! unnamed REPO DEAD.json  keep only the reported items whose name appears nowhere
//!                         else, tests included, as JSON for `weigh`
//! copies REPO DEAD.json [TOKENS]
//!                         production tokens that repeat an earlier run of at
//!                         least TOKENS tokens (default 50), and the lines they
//!                         are on, alone and together with DEAD.json, as TSV
//!
//! A code line is a line with at least one token on it. Blank lines, comments
//! and doc comments do not count. Tokens are counted too, because joining or
//! moving lines changes the line count but not the token count.

use proc_macro2::{Delimiter, LineColumn, Span, TokenStream, TokenTree};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use syn::{spanned::Spanned, visit::Visit, Attribute, Item};

type Lines = BTreeSet<usize>;

#[derive(Default, Clone, Copy)]
struct Size {
    lines: usize,
    tokens: usize,
}

fn attributes(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

/// Whether a `cfg` predicate can hold in a shipped build. Everything except
/// `test` and the test-only features is assumed to be possible.
fn ships(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => !path.is_ident("test"),
        syn::Meta::NameValue(pair) => {
            let text = match &pair.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                }) => s.value(),
                _ => return true,
            };
            !(pair.path.is_ident("feature")
                && matches!(text.as_str(), "test-support" | "db-tests" | "fixture"))
        }
        syn::Meta::List(list) => {
            let parts = list
                .parse_args_with(
                    syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                )
                .unwrap_or_default();
            if list.path.is_ident("any") {
                parts.iter().any(ships)
            } else if list.path.is_ident("all") {
                parts.iter().all(ships)
            } else {
                true
            }
        }
    }
}

fn is_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let path = attr.path();
        if path.is_ident("cfg") {
            return attr
                .parse_args::<syn::Meta>()
                .is_ok_and(|meta| !ships(&meta));
        }
        path.segments
            .last()
            .is_some_and(|last| last.ident == "test")
    })
}

/// Spans that only exist in test builds.
#[derive(Default)]
struct TestSpans {
    spans: Vec<(LineColumn, LineColumn)>,
    /// Lines with a test-only attribute in a place that no visitor below handles.
    unknown: Vec<usize>,
}

impl TestSpans {
    fn add(&mut self, attrs: &[Attribute], span: Span) -> bool {
        let test = is_test(attrs);
        if test {
            let start = attrs.first().map_or(span.start(), |a| a.span().start());
            self.spans.push((start.min(span.start()), span.end()));
        }
        test
    }
    fn holds(&self, at: LineColumn) -> bool {
        self.spans
            .iter()
            .any(|(start, end)| *start <= at && at < *end)
    }
}

impl<'ast> Visit<'ast> for TestSpans {
    fn visit_item(&mut self, item: &'ast Item) {
        if !self.add(attributes(item), item.span()) {
            syn::visit::visit_item(self, item);
        }
    }
    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !self.add(&item.attrs, item.span()) {
            syn::visit::visit_impl_item_fn(self, item);
        }
    }
    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        if !self.add(&item.attrs, item.span()) {
            syn::visit::visit_impl_item_const(self, item);
        }
    }
    fn visit_field(&mut self, item: &'ast syn::Field) {
        self.add(&item.attrs, item.span());
    }
    fn visit_variant(&mut self, item: &'ast syn::Variant) {
        self.add(&item.attrs, item.span());
    }
    fn visit_local(&mut self, item: &'ast syn::Local) {
        if !self.add(&item.attrs, item.span()) {
            syn::visit::visit_local(self, item);
        }
    }
    fn visit_file(&mut self, file: &'ast syn::File) {
        if !self.add(&file.attrs, file.span()) {
            syn::visit::visit_file(self, file);
        }
    }
    fn visit_stmt_macro(&mut self, item: &'ast syn::StmtMacro) {
        if !self.add(&item.attrs, item.span()) {
            syn::visit::visit_stmt_macro(self, item);
        }
    }
    fn visit_field_value(&mut self, item: &'ast syn::FieldValue) {
        if !self.add(&item.attrs, item.span()) {
            syn::visit::visit_field_value(self, item);
        }
    }
    fn visit_arm(&mut self, item: &'ast syn::Arm) {
        if !self.add(&item.attrs, item.span()) {
            syn::visit::visit_arm(self, item);
        }
    }
    fn visit_expr(&mut self, item: &'ast syn::Expr) {
        let attrs: &[Attribute] = match item {
            syn::Expr::Assign(e) => &e.attrs,
            syn::Expr::Block(e) => &e.attrs,
            syn::Expr::Call(e) => &e.attrs,
            syn::Expr::If(e) => &e.attrs,
            syn::Expr::Macro(e) => &e.attrs,
            syn::Expr::Match(e) => &e.attrs,
            syn::Expr::MethodCall(e) => &e.attrs,
            _ => &[],
        };
        if !self.add(attrs, item.span()) {
            syn::visit::visit_expr(self, item);
        }
    }
    /// Only reached where no visitor above looked at the attribute.
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if is_test(std::slice::from_ref(attr)) {
            self.unknown.push(attr.span().start().line);
        }
    }
}

/// Every token with its position, leaving out doc comments.
fn tokens(stream: TokenStream, out: &mut Vec<(LineColumn, LineColumn)>) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut at = 0;
    while at < trees.len() {
        if let TokenTree::Punct(p) = &trees[at] {
            let bang = matches!(trees.get(at + 1), Some(TokenTree::Punct(b)) if b.as_char() == '!');
            let group = trees.get(at + 1 + usize::from(bang));
            if let (true, Some(TokenTree::Group(g))) = (p.as_char() == '#', group) {
                let first = g.stream().into_iter().next();
                if g.delimiter() == Delimiter::Bracket
                    && matches!(first, Some(TokenTree::Ident(i)) if i == "doc")
                {
                    at += 2 + usize::from(bang);
                    continue;
                }
            }
        }
        match &trees[at] {
            TokenTree::Group(g) => {
                if g.delimiter() != Delimiter::None {
                    out.push((g.span_open().start(), g.span_open().end()));
                }
                tokens(g.stream(), out);
                if g.delimiter() != Delimiter::None {
                    out.push((g.span_close().start(), g.span_close().end()));
                }
            }
            other => out.push((other.span().start(), other.span().end())),
        }
        at += 1;
    }
}

struct Source {
    file: syn::File,
    tokens: Vec<(LineColumn, LineColumn)>,
    test: TestSpans,
}

fn load(path: &Path) -> Source {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let stream: TokenStream = text
        .parse()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut found = Vec::new();
    tokens(stream, &mut found);
    // An `include!` fragment is not a whole file. Its tokens still count.
    let file = syn::parse_file(&text).unwrap_or_else(|_| syn::File {
        shebang: None,
        attrs: Vec::new(),
        items: Vec::new(),
    });
    let mut test = TestSpans::default();
    test.visit_file(&file);
    assert!(
        test.unknown.is_empty(),
        "{}: cannot tell which code the test-only attributes on lines {:?} cover",
        path.display(),
        test.unknown
    );
    Source {
        file,
        tokens: found,
        test,
    }
}

fn measure(source: &Source, whole_file_is_test: bool) -> (Size, Size, Lines) {
    let (mut live, mut test) = (Lines::new(), Lines::new());
    let (mut production, mut tests) = (Size::default(), Size::default());
    for (start, end) in &source.tokens {
        let (lines, size) = if whole_file_is_test || source.test.holds(*start) {
            (&mut test, &mut tests)
        } else {
            (&mut live, &mut production)
        };
        lines.extend(start.line..=end.line);
        size.tokens += 1;
    }
    production.lines = live.len();
    tests.lines = test.difference(&live).count();
    (production, tests, live)
}

/// Files that a shipped build compiles, found by following `mod` lines.
fn follow(path: &Path, children: &Path, seen: &mut BTreeSet<PathBuf>) {
    let path = path
        .canonicalize()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    if !seen.insert(path.clone()) {
        return;
    }
    follow_items(&load(&path).file.items, &path, children, seen);
}

fn follow_items(items: &[Item], path: &Path, children: &Path, seen: &mut BTreeSet<PathBuf>) {
    for item in items {
        let Item::Mod(module) = item else { continue };
        if is_test(&module.attrs) {
            continue;
        }
        let name = module.ident.to_string();
        if let Some((_, inner)) = &module.content {
            follow_items(inner, path, &children.join(&name), seen);
            continue;
        }
        let given = module.attrs.iter().find_map(|attr| match &attr.meta {
            syn::Meta::NameValue(pair) if pair.path.is_ident("path") => match &pair.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                }) => Some(s.value()),
                _ => None,
            },
            _ => None,
        });
        if let Some(given) = given {
            let file = path.parent().unwrap().join(given);
            let folder = file.parent().unwrap().to_path_buf();
            follow(&file, &folder, seen);
        } else if children.join(format!("{name}.rs")).is_file() {
            follow(
                &children.join(format!("{name}.rs")),
                &children.join(&name),
                seen,
            );
        } else {
            follow(
                &children.join(&name).join("mod.rs"),
                &children.join(&name),
                seen,
            );
        }
    }
}

fn rust_files(folder: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path.canonicalize().unwrap());
        }
    }
}

fn production_files(repo: &Path) -> BTreeSet<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut crates: Vec<PathBuf> = std::fs::read_dir(repo.join("crates"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    crates.push(repo.to_path_buf());
    for base in crates {
        // testsupport is a library of test fixtures. It is counted as test code.
        if base.ends_with("testsupport") {
            continue;
        }
        let src = base.join("src");
        for root in [
            src.join("lib.rs"),
            src.join("main.rs"),
            base.join("build.rs"),
        ] {
            if root.is_file() {
                follow(&root, root.parent().unwrap(), &mut seen);
            }
        }
        let mut bins = Vec::new();
        rust_files(&src.join("bin"), &mut bins);
        for bin in bins {
            follow(&bin, &src.join("bin"), &mut seen);
        }
    }
    seen
}

fn is_generated(file: &Path) -> bool {
    std::fs::read_to_string(file)
        .unwrap()
        .lines()
        .take(5)
        .any(|line| line.contains("DO NOT EDIT: generated"))
}

fn count(repo: &Path) {
    let production = production_files(repo);
    let mut files = Vec::new();
    for folder in ["crates", "src", "tests", "fuzz", "scripts"] {
        rust_files(&repo.join(folder), &mut files);
    }
    let own = repo.join("tests/experiment-3458");
    let mut totals: BTreeMap<String, [Size; 3]> = BTreeMap::new();
    for file in files.iter().filter(|file| !file.starts_with(&own)) {
        let relative = file.strip_prefix(repo).unwrap();
        let mut parts = relative.iter().map(|p| p.to_string_lossy());
        let first = parts.next().unwrap();
        let group = if first == "crates" {
            format!("crates/{}", parts.next().unwrap())
        } else {
            first.into()
        };
        let (live, test, _) = measure(&load(file), !production.contains(file));
        let sizes = if is_generated(file) {
            [Size::default(), Size::default(), live]
        } else {
            [live, test, Size::default()]
        };
        for name in [group, "total".into()] {
            for (sum, part) in totals.entry(name).or_default().iter_mut().zip(sizes) {
                sum.lines += part.lines;
                sum.tokens += part.tokens;
            }
        }
    }
    println!("part\tproduction_lines\tproduction_tokens\ttest_lines\ttest_tokens\tgenerated_lines\tgenerated_tokens");
    for (name, sizes) in &totals {
        let row: Vec<String> = sizes
            .iter()
            .flat_map(|s| [s.lines.to_string(), s.tokens.to_string()])
            .collect();
        println!("{name}\t{}", row.join("\t"));
    }
}

/// One removable piece of source and the names that identify it.
struct Piece {
    name: LineColumn,
    start: LineColumn,
    end: LineColumn,
    /// The type an impl block belongs to, or the type's own name.
    type_name: Option<String>,
    is_impl: bool,
    /// Pieces whose removal empties this impl block.
    members: Vec<LineColumn>,
}

#[derive(Default)]
struct Pieces(Vec<Piece>);

impl Pieces {
    fn add(&mut self, attrs: &[Attribute], span: Span, name: Span, type_name: Option<String>) {
        let start = attrs
            .first()
            .map_or(span.start(), |a| a.span().start())
            .min(span.start());
        self.0.push(Piece {
            name: name.start(),
            start,
            end: span.end(),
            type_name,
            is_impl: false,
            members: Vec::new(),
        });
    }
}

fn last_name(ty: &syn::Type) -> Option<String> {
    match ty {
        syn::Type::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
        syn::Type::Reference(inner) => last_name(&inner.elem),
        _ => None,
    }
}

impl<'ast> Visit<'ast> for Pieces {
    fn visit_item(&mut self, item: &'ast Item) {
        let span = item.span();
        let attrs = attributes(item);
        match item {
            Item::Const(i) => self.add(attrs, span, i.ident.span(), None),
            Item::Static(i) => self.add(attrs, span, i.ident.span(), None),
            Item::Fn(i) => self.add(attrs, span, i.sig.ident.span(), None),
            Item::Type(i) => self.add(attrs, span, i.ident.span(), Some(i.ident.to_string())),
            Item::Enum(i) => self.add(attrs, span, i.ident.span(), Some(i.ident.to_string())),
            Item::Struct(i) => self.add(attrs, span, i.ident.span(), Some(i.ident.to_string())),
            Item::Trait(i) => self.add(attrs, span, i.ident.span(), Some(i.ident.to_string())),
            Item::Impl(i) => {
                let mut members = Vec::new();
                for member in &i.items {
                    let (attrs, ident) = match member {
                        syn::ImplItem::Fn(f) => (&f.attrs, f.sig.ident.span()),
                        syn::ImplItem::Const(c) => (&c.attrs, c.ident.span()),
                        _ => continue,
                    };
                    self.add(attrs, member.span(), ident, None);
                    members.push(ident.start());
                }
                self.0.push(Piece {
                    name: span.start(),
                    start: attrs
                        .first()
                        .map_or(span.start(), |a| a.span().start())
                        .min(span.start()),
                    end: span.end(),
                    type_name: last_name(&i.self_ty),
                    is_impl: true,
                    members: if i.trait_.is_none() && members.len() == i.items.len() {
                        members
                    } else {
                        Vec::new()
                    },
                });
            }
            _ => {}
        }
        syn::visit::visit_item(self, item);
    }
    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.add(&item.attrs, item.span(), item.sig.ident.span(), None);
    }
}

type Removals = BTreeMap<PathBuf, Vec<(LineColumn, LineColumn)>>;

/// Drops an item while any code outside the removed ranges still says its name.
/// Common names such as `new` match unrelated code, so this errs towards keeping.
fn unnamed(repo: &Path, dead: &Path) {
    fn names(stream: TokenStream, out: &mut Vec<(String, LineColumn)>) {
        for tree in stream {
            match tree {
                TokenTree::Group(g) => names(g.stream(), out),
                TokenTree::Ident(i) => out.push((i.to_string(), i.span().start())),
                _ => {}
            }
        }
    }
    let mut files = Vec::new();
    for folder in ["crates", "fuzz", "src", "tests"] {
        rust_files(&repo.join(folder), &mut files);
    }
    let words: Vec<(PathBuf, Vec<(String, LineColumn)>)> = files
        .into_iter()
        .map(|file| {
            let mut found = Vec::new();
            names(
                std::fs::read_to_string(&file).unwrap().parse().unwrap(),
                &mut found,
            );
            (file, found)
        })
        .collect();
    let mut kept: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(dead).unwrap()).unwrap();
    loop {
        let ranges = ranges_of(repo, &kept);
        let mut used: HashSet<&str> = HashSet::new();
        for (file, found) in &words {
            let gone = ranges.get(file);
            for (word, at) in found {
                if !gone.is_some_and(|gone| gone.iter().any(|(a, b)| a <= at && at < b)) {
                    used.insert(word);
                }
            }
        }
        let before = kept.len();
        kept.retain(|item| !used.contains(item["name"].as_str().unwrap()));
        if kept.len() == before {
            break;
        }
    }
    println!("{}", serde_json::to_string_pretty(&kept).unwrap());
}

/// The source ranges to delete. Fields and variants are left alone: removing
/// one changes a data shape, which is a decision, not a cleanup.
fn removals(repo: &Path, dead: &Path) -> Removals {
    let text = std::fs::read_to_string(dead).unwrap();
    ranges_of(
        repo,
        &serde_json::from_str::<Vec<serde_json::Value>>(&text).unwrap(),
    )
}

fn ranges_of(repo: &Path, reported: &[serde_json::Value]) -> Removals {
    let mut wanted: BTreeMap<PathBuf, HashSet<(usize, usize)>> = BTreeMap::new();
    for item in reported {
        let file = repo.join(item["file"].as_str().unwrap());
        let at = (
            item["line"].as_u64().unwrap() as usize,
            item["column"].as_u64().unwrap() as usize - 1,
        );
        let name = item["name"].as_str().unwrap();
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(
            text.lines()
                .nth(at.0 - 1)
                .and_then(|line| line.get(at.1..))
                .is_some_and(|rest| rest.starts_with(name)),
            "{}:{}: no `{name}` here, so this list was made from another version",
            file.display(),
            at.0
        );
        wanted.entry(file).or_default().insert(at);
    }
    let mut out = Removals::new();
    for (file, spots) in wanted {
        let source = load(&file);
        let mut pieces = Pieces::default();
        pieces.visit_file(&source.file);
        let hit = |at: &LineColumn| spots.contains(&(at.line, at.column));
        let gone: HashSet<&String> = pieces
            .0
            .iter()
            .filter(|p| !p.is_impl && hit(&p.name))
            .filter_map(|p| p.type_name.as_ref())
            .collect();
        let mut ranges: Vec<_> = pieces
            .0
            .iter()
            .filter(|p| {
                if p.is_impl {
                    p.type_name.as_ref().is_some_and(|name| gone.contains(name))
                        || (!p.members.is_empty() && p.members.iter().all(&hit))
                } else {
                    hit(&p.name)
                }
            })
            .map(|p| (p.start, p.end))
            .collect();
        ranges.sort();
        let mut merged: Vec<(LineColumn, LineColumn)> = Vec::new();
        for range in ranges {
            match merged.last_mut() {
                Some(last) if range.0 < last.1 => last.1 = last.1.max(range.1),
                _ => merged.push(range),
            }
        }
        if !merged.is_empty() {
            out.insert(file, merged);
        }
    }
    out
}

fn weigh(repo: &Path, dead: &Path) {
    println!("file\tdead_lines\tproduction_lines");
    let (mut all, production) = (0, production_files(repo));
    for (file, ranges) in removals(repo, dead) {
        let source = load(&file);
        let is_test = !production.contains(&file.canonicalize().unwrap());
        let (_, _, live) = measure(&source, is_test);
        let gone: Lines = source
            .tokens
            .iter()
            .filter(|(start, _)| ranges.iter().any(|(a, b)| a <= start && start < b))
            .flat_map(|(start, end)| start.line..=end.line)
            .collect();
        let dead_lines = gone.intersection(&live).count();
        all += dead_lines;
        println!(
            "{}\t{dead_lines}\t{}",
            file.strip_prefix(repo).unwrap().display(),
            live.len()
        );
    }
    println!("total\t{all}\t");
}

/// Production lines that hold a repeated token, against the lines `dead` reports.
/// The line counts bound what deleting every later copy could save. They count
/// nothing for the call that would replace a copy.
fn copies(repo: &Path, dead: &Path, window: usize) {
    fn leaves(stream: TokenStream, shape: bool, out: &mut Vec<(String, LineColumn)>) {
        for tree in stream {
            match tree {
                TokenTree::Group(g) => {
                    out.push((format!("{:?}(", g.delimiter()), g.span_open().start()));
                    leaves(g.stream(), shape, out);
                    out.push((format!("{:?})", g.delimiter()), g.span_close().start()));
                }
                TokenTree::Ident(i) if shape => out.push(("name".into(), i.span().start())),
                TokenTree::Literal(l) if shape => out.push(("value".into(), l.span().start())),
                other => out.push((other.to_string(), other.span().start())),
            }
        }
    }
    let removals = removals(repo, dead);
    println!("match\tproduction_tokens\trepeated_tokens\tshare\tlines_only_repeated\tlines_with_any_repeated\tlines_with_any_repeated_or_unreachable");
    for (label, shape) in [("same tokens", false), ("same shape", true)] {
        let (mut seen, mut total, mut repeated) = (HashSet::new(), 0, 0);
        let (mut only, mut any, mut either) = (0, 0, 0);
        for file in production_files(repo)
            .into_iter()
            .filter(|f| !is_generated(f))
        {
            let source = load(&file);
            let text = std::fs::read_to_string(&file).unwrap();
            let mut found = Vec::new();
            leaves(text.parse().unwrap(), shape, &mut found);
            let ends: BTreeMap<LineColumn, LineColumn> = source.tokens.iter().copied().collect();
            found.retain(|(_, at)| ends.contains_key(at) && !source.test.holds(*at));
            total += found.len();
            let mut covered = vec![false; found.len()];
            let words: Vec<&str> = found.iter().map(|(word, _)| word.as_str()).collect();
            for (at, run) in words.windows(window).enumerate() {
                let mut hasher = std::hash::DefaultHasher::new();
                std::hash::Hash::hash(run, &mut hasher);
                if !seen.insert(std::hash::Hasher::finish(&hasher)) {
                    covered[at..at + window].fill(true);
                }
            }
            repeated += covered.iter().filter(|c| **c).count();
            let none = Vec::new();
            let ranges = removals.get(&file).unwrap_or(&none);
            let (mut copied, mut unique, mut dead) = (Lines::new(), Lines::new(), Lines::new());
            for ((_, start), covered) in found.iter().zip(covered) {
                let lines = start.line..=ends[start].line;
                if ranges.iter().any(|(a, b)| a <= start && start < b) {
                    dead.extend(lines.clone());
                }
                if covered { &mut copied } else { &mut unique }.extend(lines);
            }
            only += copied.difference(&unique).count();
            any += copied.len();
            either += copied.union(&dead).count();
        }
        println!(
            "{label}\t{total}\t{repeated}\t{:.1}%\t{only}\t{any}\t{either}",
            100.0 * repeated as f64 / total as f64
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let repo = |path: &str| Path::new(path).canonicalize().expect("repository folder");
    match args[..] {
        ["count", path] => count(&repo(path)),
        ["weigh", path, dead] => weigh(&repo(path), Path::new(dead)),
        ["copies", path, dead] => copies(&repo(path), Path::new(dead), 50),
        ["copies", path, dead, window] => copies(
            &repo(path),
            Path::new(dead),
            window.parse().expect("a number of tokens"),
        ),
        ["unnamed", path, dead] => unnamed(&repo(path), Path::new(dead)),
        _ => {
            eprintln!("usage: count REPO | weigh REPO DEAD.json | unnamed REPO DEAD.json | copies REPO DEAD.json [TOKENS]");
            std::process::exit(2);
        }
    }
}
