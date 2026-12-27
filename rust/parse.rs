//! Source-only Lean parsing and proof links. This intentionally mirrors the
//! Python heuristic, including its declaration boundaries and generated names.
use _native::source::strip_comments;
use anyhow::Result;
use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

#[path = "scan.rs"]
mod scan;
pub use scan::{scan, InputIssue, Source, Watcher};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Parsed {
    pub imports: Vec<String>,
    pub implicit: bool,
    pub rows: Vec<Record>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Record {
    pub name: String,
    pub line: usize,
    pub kind: String,
    pub source_text: String,
    pub docstring: String,
    pub anon: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub twin_of: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub body_idents: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub opens: Vec<String>,
}

// Python's \w comprises letters, numbers (including subscript numbers)
// and underscores. Regex's Unicode \w additionally accepts combining marks.
macro_rules! re {
    ($pattern:expr) => {{
        static PATTERN: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($pattern).expect("constant source pattern"));
        &*PATTERN
    }};
}

const KINDS: &str =
    "theorem|lemma|def|abbrev|instance|structure|class|inductive|axiom|opaque|example";
const BODY_KEYWORDS: &str = "by fun at with using from have show let in do then else if match exact apply rw simp intro intros refine obtain rcases cases induction constructor calc this only and or not true false Type Prop Sort where at_ rfl";

fn limit(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    &s[..s
        .char_indices()
        .nth(n)
        .map_or(s.len(), |(offset, _)| offset)]
}

pub fn is_def(source: &str) -> bool {
    re!(r"^\s*(@\[[^\]]*\]\s*)*(noncomputable\s+|protected\s+|private\s+)*(def|abbrev|structure|class|inductive|instance)\b")
        .is_match(limit(source, 300))
}

pub fn is_theorem(stmt: &str) -> bool {
    re!(r"^\s*(@\[[^\]]*\]\s*)*(private\s+|protected\s+)*(theorem|lemma)\b").is_match(stmt)
}

fn identifiers(text: &str) -> impl Iterator<Item = &str> {
    re!(r"(?:^|[^\pL\pN_.'])([A-Za-z_Ͱ-Ͽἀ-῿][\pL\pN_.'!?₀-ₜͰ-Ͽ]*)")
        .captures_iter(text)
        .map(|c| c.get(1).unwrap().as_str())
}

pub fn watched(record: &Record) -> impl Iterator<Item = &str> {
    identifiers(&record.source_text)
        .chain(record.body_idents.iter().map(String::as_str))
        .map(|token| token.rsplit('.').next().unwrap())
}

fn translate_word(word: &str, out: &mut String) {
    if word.is_empty() {
        return;
    }
    let mut lower = word.to_owned();
    if let Some(c) = lower.get_mut(..1) {
        c.make_ascii_lowercase();
    }
    let replacement = match lower.as_str() {
        "mul" => "add",
        "one" => "zero",
        "inv" => "neg",
        "div" => "sub",
        "prod" => "sum",
        "pow" | "npow" => "nsmul",
        "zpow" => "zsmul",
        "monoid" => "addMonoid",
        "group" => "addGroup",
        "semigroup" => "addSemigroup",
        "smul" => "vadd",
        "units" => "addUnits",
        "unit" => "addUnit",
        "submonoid" => "addSubmonoid",
        "subgroup" => "addSubgroup",
        "commute" => "addCommute",
        "semiconj" => "addSemiconj",
        "torsor" => "addTorsor",
        "action" | "mulAction" => "addAction",
        "finprod" => "finsum",
        "mabs" => "abs",
        "mulIndicator" => "indicator",
        "lt_one" => "neg",
        "conj" => "addConj",
        "opposite" | "mulOpposite" => "addOpposite",
        "orderOf" => "addOrderOf",
        _ => {
            if matches!(word, "CommMonoid" | "CommGroup" | "CommSemigroup") {
                out.push_str("Add");
            }
            out.push_str(word);
            return;
        }
    };
    if word.as_bytes()[0].is_ascii_uppercase() {
        out.push((replacement.as_bytes()[0] as char).to_ascii_uppercase());
        out.push_str(&replacement[1..]);
    } else {
        out.push_str(replacement);
    }
}

fn additive(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut start = 0;
    let mut lower_or_digit = false;
    for (pos, c) in name.char_indices() {
        if c == '_' || c == '.' {
            translate_word(&name[start..pos], &mut out);
            out.push(c);
            start = pos + 1;
        } else if lower_or_digit && c.is_ascii_uppercase() {
            translate_word(&name[start..pos], &mut out);
            start = pos;
        }
        lower_or_digit = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    translate_word(&name[start..], &mut out);
    out
}

fn qualify(ns: &str, raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("_root_.") {
        rest.to_owned()
    } else if ns.is_empty() {
        raw.to_owned()
    } else {
        format!("{ns}.{raw}")
    }
}

fn additive_twin(ns: &str, pre: &str, full: &str) -> Option<String> {
    let m = re!(r"to_additive(?:\s+(?:\(attr\s*:=[^)]*\)\s*)?([\pL\pN_.']+))?").captures(pre)?;
    let twin = match m.get(1) {
        None => additive(full),
        Some(raw) if ns.is_empty() => raw.as_str().to_owned(),
        Some(raw) => {
            let parent = if let Some((head, tail)) = ns.rsplit_once('.') {
                format!("{head}.{}", additive(tail))
            } else {
                additive(ns)
            };
            qualify(&parent, raw.as_str())
        }
    };
    (twin != full).then_some(twin)
}

fn members(out: &mut Vec<Record>, record: &Record, body: &str) {
    let name = &record.name;
    let mut emit = |suffix: &str, kind: &str, source_text: String, docstring: &str| {
        out.push(Record {
            name: format!("{name}.{suffix}"),
            kind: kind.to_owned(),
            source_text,
            docstring: docstring.to_owned(),
            line: record.line,
            ..Default::default()
        });
    };
    if record.kind == "inductive" {
        for c in re!(r"(?m)^\s*\|\s*([\pL\pN_.']+)(.*)$").captures_iter(body) {
            emit(
                &c[1],
                "constructor",
                format!("{name}.{}{}", &c[1], &c[2]),
                "",
            );
        }
        return;
    }
    let Some(m) = re!(r"\bwhere\b").find(body) else {
        return;
    };
    let tail = &body[m.end()..];
    let ctor = re!(r"^\s*([\pL\pN_']+)\s*::")
        .captures(tail)
        .and_then(|c| c.get(1))
        .map_or("mk", |s| s.as_str());
    emit(ctor, "constructor", format!("{name}.mk"), "");
    for c in
        re!(r"(?m)^[ \t]{2,4}([\pL\pN_']+(?:\s+[\pL\pN_']+)*)\s*(\([^\n]*?\)\s*)*:\s*([^\n]*)$")
            .captures_iter(tail)
    {
        let before = tail[..c.get(0).unwrap().start()].trim_end();
        let doc = before
            .strip_suffix("-/")
            .and_then(|s| s.rsplit_once("/--"))
            .filter(|(_, doc)| doc.chars().take(1996).count() <= 1995)
            .map_or("", |(_, doc)| doc.trim());
        for field in c[1].split_whitespace() {
            if !KINDS.split('|').any(|k| k == field)
                && !matches!(field, "extends" | "deriving" | "where")
            {
                emit(field, "field", format!("{field} : {}", c[3].trim()), doc);
            }
        }
    }
}

fn body_idents(body: &str) -> Vec<String> {
    static SKIP: LazyLock<HashSet<&str>> =
        LazyLock::new(|| BODY_KEYWORDS.split_whitespace().collect());
    let cleaned = re!(r"(?s)/--.*?(?:-/|$)").replace_all(limit(body, 20_000), " ");
    identifiers(&cleaned)
        .map(|t| t.trim_matches('.'))
        .filter(|t| t.chars().nth(1).is_some() && !SKIP.contains(t))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .take(400)
        .map(str::to_owned)
        .collect()
}

fn opens(clean: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for c in re!(r"(?m)^[ \t]*open[ \t]+(?:scoped[ \t]+)?([^\n]*)").captures_iter(clean) {
        let args = c.get(1).unwrap().as_str();
        let args = re!(r"\bhiding\b|\brenaming\b|\bin\b|\(")
            .split(args)
            .next()
            .unwrap();
        for word in args.split_whitespace() {
            if re!(r"^[\pL\pN_.'«»]+$").is_match(word) && seen.insert(word) {
                out.push((c.get(0).unwrap().start(), word));
            }
        }
    }
    out
}

enum Event<'a> {
    Space(&'a str, &'a str),
    Decl {
        kind: &'a str,
        pre: &'a str,
        raw: &'a str,
    },
}

fn declarations(source: &str, clean: &str) -> Vec<Record> {
    let mut events = Vec::new();
    for c in re!(r"(?m)^\s*(namespace|section|end|noncomputable\s+section|mutual)\b[ \t]*([^\s-]*)")
        .captures_iter(clean)
    {
        if clean[c.get(1).unwrap().end()..].starts_with(char::is_numeric) {
            continue;
        }
        let pos = c.get(0).unwrap().start();
        let (_, [kw, arg]) = c.extract::<2>();
        events.push((pos, Event::Space(kw, arg)));
    }
    let pattern = re!(&format!(
        r"(?m)^[ \t]*((?:@\[(?:[^\[\]]|\[[^\[\]]*\])*\]\s*)*(?:(?:private|protected|noncomputable|partial|unsafe|nonrec|scoped|local)\s+)*)(class\s+inductive|{KINDS})\b"
    ));
    for c in pattern.captures_iter(clean) {
        let m = c.get(0).unwrap();
        let kind = c
            .get(2)
            .unwrap()
            .as_str()
            .split_whitespace()
            .last()
            .unwrap();
        let rest = &clean[m.end()..];
        // Rust regex word boundaries treat some Unicode numbers as
        // separators. In Lean a proof step such as lemma₂ is an identifier.
        if rest.starts_with(char::is_numeric) {
            continue;
        }
        let raw = re!(r"^\s*([^\s:({\[⦃⟨@,]+)")
            .captures(rest)
            .and_then(|m| m.get(1))
            .map_or("", |m| m.as_str());
        events.push((
            m.start(),
            Event::Decl {
                kind,
                pre: c.get(1).unwrap().as_str(),
                raw,
            },
        ));
    }
    events.sort_by_key(|e| e.0);
    let opens = opens(clean);
    // Clean comment spans preserve character offsets but may shrink in UTF-8.
    // All events begin on a line boundary, so map through the line numbers.
    let lines = |s: &str| {
        std::iter::once(0)
            .chain(s.match_indices('\n').map(|(i, _)| i + 1))
            .collect::<Vec<_>>()
    };
    let clean_lines = lines(clean);
    let src_lines = lines(source);
    let mut spaces = Vec::new();
    let mut out = Vec::new();
    for (i, &(pos, ref event)) in events.iter().enumerate() {
        let Event::Decl { kind, pre, raw } = *event else {
            if let Event::Space(kw, arg) = *event {
                match kw {
                    "namespace" if !arg.is_empty() => spaces.push((true, arg)),
                    "mutual" => spaces.push((false, "")),
                    "end" if arg.is_empty() => {
                        spaces.pop();
                    }
                    "end" => {
                        if let Some(k) = spaces.iter().rposition(|&(_, name)| name == arg) {
                            spaces.truncate(k);
                        }
                    }
                    _ if kw.ends_with("section") => spaces.push((false, arg)),
                    _ => {}
                }
            }
            continue;
        };
        if kind == "example" {
            continue;
        }
        let line = clean_lines.partition_point(|&p| p <= pos);
        let start = src_lines[line - 1];
        let (end, stop) = match events.get(i + 1) {
            Some((j, _)) => (*j, src_lines[clean_lines.partition_point(|p| p < j)]),
            None => (clean.len(), source.len()),
        };
        let body = &clean[pos..end];
        let anon = raw.is_empty() || (kind == "instance" && raw == "priority");
        let generated;
        let raw = if anon {
            if kind != "instance" {
                continue;
            }
            let sig = re!(r":=|\bwhere\b").split(body).next().unwrap();
            let class = re!(r":\s*([A-Z][\pL\pN_.]*)")
                .captures_iter(sig)
                .last()
                .and_then(|c| c.get(1))
                .map_or("Anon", |m| m.as_str().rsplit('.').next().unwrap());
            generated = format!("inst{class}_{line}");
            &generated
        } else {
            raw
        };
        let ns = spaces
            .iter()
            .filter_map(|&(yes, arg)| yes.then_some(arg))
            .collect::<Vec<_>>()
            .join(".");
        let name = qualify(&ns, raw);
        let before = source[..start].trim_end();
        let doc = before
            .strip_suffix("-/")
            .and_then(|s| s.rfind("/--").map(|k| (s, k)))
            .filter(|(s, k)| !s[*k..].contains("-/"));
        let (begin, docstring) = doc.map_or((start, ""), |(s, k)| (k, s[k + 3..].trim()));
        let mut record = Record {
            name,
            line,
            kind: kind.to_owned(),
            docstring: docstring.to_owned(),
            anon,
            source_text: limit(source[begin..stop].trim_end(), 4000).to_owned(),
            ..Default::default()
        };
        if matches!(kind, "theorem" | "lemma" | "def" | "abbrev" | "instance") {
            if let Some(cut) = re!(r":=|\bwhere\b|\n\s*\|").find(body) {
                record.body_idents = body_idents(&body[cut.end()..]);
                let count = opens.partition_point(|(at, _)| *at < pos);
                record.opens = opens[count.saturating_sub(40)..count]
                    .iter()
                    .map(|&(_, s)| s.to_owned())
                    .collect();
            }
        }
        let twin = additive_twin(&ns, pre, &record.name);
        out.push(record);
        if let Some(name) = twin {
            let record = out.last().unwrap();
            out.push(Record {
                name,
                twin_of: Some(record.name.clone()),
                ..record.clone()
            });
        }
        if matches!(kind, "inductive" | "structure" | "class") {
            let index = out.iter().rposition(|r| r.twin_of.is_none()).unwrap();
            let base = out[index].clone();
            members(&mut out, &base, body);
        }
    }
    out
}

fn parse_text(src: &str) -> Parsed {
    let clean = strip_comments(src);
    let header;
    let head = if src.len() > 20_000 {
        header = strip_comments(limit(src, 20_000));
        &header
    } else {
        &clean
    };
    let head = head.split("\nnamespace").next().unwrap();
    Parsed {
        imports: re!(r"(?m)^\s*(?:public\s+)?(?:meta\s+)?import\s+(?:all\s+)?([\pL\pN_.'«»]+)")
            .captures_iter(head)
            .map(|c| c[1].to_owned())
            .collect(),
        implicit: !re!(r"(?m)^\s*prelude\b").is_match(head),
        rows: declarations(src, &clean),
    }
}

pub fn parse(source: &Source) -> Result<Parsed> {
    let raw = scan::source_result(scan::read(&source.absolute))?;
    if source.hash != scan::digest(&raw) {
        return Err(
            anyhow::anyhow!("source changed during indexing: {}", source.path)
                .context(InputIssue::Changed),
        );
    }
    let decoded = String::from_utf8_lossy(&raw);
    let src = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
    if src.contains('\r') {
        Ok(parse_text(&src.replace("\r\n", "\n").replace('\r', "\n")))
    } else {
        Ok(parse_text(src))
    }
}

pub type Link = (Vec<String>, Vec<(String, Vec<String>)>);

struct Resolver<'a> {
    local: &'a [String],
    base: Option<&'a _native::incremental::Symbols>,
    exact: std::collections::HashMap<&'a str, usize>,
    suffix: std::collections::HashMap<&'a str, Option<usize>>,
}

impl<'a> Resolver<'a> {
    fn new(names: &'a [String], base: Option<&'a _native::incremental::Symbols>) -> Self {
        let mut exact = std::collections::HashMap::with_capacity(names.len());
        let mut suffix = std::collections::HashMap::new();
        for (i, name) in names.iter().enumerate() {
            exact.insert(name.as_str(), i);
            for (pos, _) in name.match_indices('.') {
                suffix
                    .entry(&name[pos + 1..])
                    .and_modify(|v| *v = None)
                    .or_insert(Some(i));
            }
        }
        Self {
            exact,
            suffix,
            local: names,
            base,
        }
    }

    fn lookup(&self, token: &str) -> Option<usize> {
        self.exact
            .get(token)
            .copied()
            .or_else(|| self.base?.id(token).map(|i| self.local.len() + i))
    }

    fn name(&self, id: usize) -> &str {
        if id < self.local.len() {
            &self.local[id]
        } else {
            self.base
                .and_then(|b| b.name(id - self.local.len()))
                .expect("resolved dependency")
        }
    }

    fn unique(&self, token: &str) -> Option<usize> {
        match (
            self.suffix.get(token),
            self.base.and_then(|b| b.suffix(token)),
        ) {
            (Some(&local), None) => local,
            (None, Some(i)) if i >= 0 => Some(self.local.len() + i as usize),
            _ => None,
        }
    }

    fn resolve(&self, token: &str, namespaces: &[&str], opens: &[String]) -> Option<usize> {
        namespaces
            .iter()
            .find_map(|pre| self.lookup(&format!("{pre}.{token}")))
            .or_else(|| self.lookup(token))
            .or_else(|| {
                opens
                    .iter()
                    .find_map(|pre| self.lookup(&format!("{pre}.{token}")))
            })
            .or_else(|| {
                if token.contains(['_', '.']) {
                    self.unique(token)
                } else {
                    None
                }
            })
    }

    fn collect(&self, record: &Record, link: &mut Link) {
        let name = &record.name;
        let chain: Vec<_> = name
            .rmatch_indices('.')
            .map(|(pos, _)| &name[..pos])
            .collect();
        let mut deps = BTreeSet::new();
        // Dependency counts use a deliberately narrower, exact-first lookup.
        for token in identifiers(&record.source_text).collect::<HashSet<_>>() {
            if let Some(id) = self.lookup(token).or_else(|| {
                chain
                    .iter()
                    .find_map(|pre| self.lookup(&format!("{pre}.{token}")))
            }) {
                if self.name(id) != name {
                    deps.insert(self.name(id));
                }
            }
        }
        link.0.extend(deps.into_iter().map(str::to_owned));
        if record.twin_of.is_some() || record.body_idents.is_empty() {
            return;
        }
        let mut used = BTreeSet::new();
        for token in &record.body_idents {
            let resolve = |s| self.resolve(s, &chain, &record.opens);
            let id = resolve(token).or_else(|| {
                let (head, tail) = token.split_once('.')?;
                if !head.starts_with(char::is_uppercase) && tail.contains('_') {
                    resolve(tail)
                } else {
                    None
                }
            });
            if let Some(i) = id {
                if self.name(i) != name {
                    used.insert(self.name(i));
                }
            }
        }
        if !used.is_empty() {
            link.1
                .push((name.clone(), used.into_iter().map(str::to_owned).collect()));
        }
    }
}

/// The first declaration with a given name wins, even for a dependency
/// shadowed by a project declaration. Preserve ordering within each file.
pub fn links(files: &[(&Source, &Parsed)], names: &[String]) -> Vec<Link> {
    linked(files, names, None)
}

/// Local rows are already filtered for shadowing. Keep a compact dependency
/// suffix table between edits, including ambiguities with local symbols.
pub fn linked(
    files: &[(&Source, &Parsed)],
    names: &[String],
    base: Option<&_native::incremental::Symbols>,
) -> Vec<Link> {
    let resolver = Resolver::new(names, base);
    let mut seen = vec![false; names.len()];
    let active: Vec<Vec<_>> = files
        .iter()
        .map(|(_, file)| {
            file.rows
                .iter()
                .filter(|record| {
                    resolver
                        .exact
                        .get(record.name.as_str())
                        .copied()
                        .is_some_and(|i| !std::mem::replace(&mut seen[i], true))
                })
                .collect()
        })
        .collect();
    active
        .into_par_iter()
        .map(|rows| {
            let mut link = Link::default();
            for record in rows {
                resolver.collect(record, &mut link);
            }
            link
        })
        .collect()
}

/// The warm writer already selected each active row in source order.
/// A local declaration replacing a dependency still resolves through the
/// dependency symbol table, so suffix lookup sees that spelling only once.
pub fn active_links(
    files: &[&Parsed],
    names: &[String],
    base: &_native::incremental::Symbols,
) -> Vec<Link> {
    let resolver = Resolver::new(names, Some(base));
    files
        .par_iter()
        .map(|file| {
            let mut link = Link::default();
            for record in &file.rows {
                resolver.collect(record, &mut link);
            }
            link
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_members_and_additive() {
        let parsed = parse_text(concat!(
            "public import Mathlib\n",
            "meta import all Demo\n",
            "-- ℤ\n",
            "namespace X.Mul\n",
            "noncomputable section\n",
            "/-- Support ℕ. -/\n",
            "@[to_additive]\n",
            "protected lemma mul_inv : True := by trivial\n",
            "end\n",
            "structure A where\n",
            "  field : ℕ\n",
            "inductive B where\n",
            " | left : B\n",
            " | right : B\n",
            "end X.Mul\n",
            "instance : X.A := by sorry\n",
        ));
        assert_eq!(parsed.imports, ["Mathlib", "Demo"]);
        assert!(parsed.implicit);
        let names: Vec<_> = parsed.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "X.Mul.mul_inv",
                "X.Add.add_neg",
                "X.Mul.A",
                "X.Mul.A.mk",
                "X.Mul.A.field",
                "X.Mul.B",
                "X.Mul.B.left",
                "X.Mul.B.right",
                "instA_16"
            ]
        );
        assert_eq!(parsed.rows[0].line, 7);
        assert_eq!(parsed.rows[0].docstring, "Support ℕ.");
        assert!(parsed.rows[0].source_text.starts_with("/-- Support"));
        assert_eq!(parsed.rows[1].twin_of.as_deref(), Some("X.Mul.mul_inv"));
        assert!(parsed.rows.last().unwrap().anon);
    }

    #[test]
    fn subscript_in_cited_name_is_not_a_decl() {
        let parsed = parse_text(
            "theorem lemma₂ : True := by trivial\ntheorem other : True := by\n  lemma₂\n",
        );
        assert_eq!(parsed.rows.len(), 2);
        assert_eq!(parsed.rows[1].body_idents, ["lemma₂"]);
    }

    #[test]
    fn source_must_still_match_the_fingerprint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("Lib.lean");
        std::fs::write(
            &file,
            "\u{feff}prelude\r\nimport Std\r\ntheorem a : True :=\r\n  by trivial\r\n",
        )?;
        let files = scan(dir.path(), false, None)?;
        let parsed = parse(&files[0])?;
        assert!(!parsed.implicit);
        assert_eq!(parsed.imports, ["Std"]);
        assert_eq!(parsed.rows[0].line, 3);
        assert_eq!(
            parsed.rows[0].source_text,
            "theorem a : True :=\n  by trivial"
        );
        std::fs::write(&file, "theorem replacement : True := by trivial")?;
        let changed = || {
            let err = parse(&files[0]).unwrap_err();
            assert_eq!(err.downcast_ref::<InputIssue>(), Some(&InputIssue::Changed));
        };
        changed();
        std::fs::remove_file(&file)?;
        changed();
        Ok(())
    }

    #[test]
    fn graph_and_unique_suffixes() {
        let parsed = parse_text(concat!(
            "open Lib\n",
            "namespace N\n",
            "theorem base : True := by trivial\n",
            "theorem local_fact : True := by exact base\n",
            "theorem _root_.check : True := by exact x.local_fact\n",
            "end N\n",
            "theorem other : True := by exact helper\n",
        ));
        let mut names: Vec<_> = parsed.rows.iter().map(|r| r.name.clone()).collect();
        names.push("Lib.helper".into());
        let source = Source {
            path: String::new(),
            module: String::new(),
            absolute: Default::default(),
            hash: String::new(),
        };
        let entries = [(&source, &parsed), (&source, &parsed)];
        let graph = links(&entries, &names);
        assert_eq!(graph[0].0, ["N.base"]);
        assert_eq!(graph[0].1.len(), 3);
        assert_eq!(graph[0].1[1].1, ["N.local_fact"]);
        assert_eq!(graph[0].1[2].1, ["Lib.helper"]);
        assert_eq!(graph[1], Link::default());
        let local = &names[..names.len() - 1];
        let base = _native::incremental::Symbols::new(vec!["Lib.helper".into()]).unwrap();
        assert_eq!(linked(&entries, local, Some(&base)), graph);
        let base = _native::incremental::Symbols::new(vec![
            "Lib.helper".into(),
            "Ambiguous.local_fact".into(),
        ])
        .unwrap();
        let warm = linked(&entries, local, Some(&base));
        names.push("Ambiguous.local_fact".into());
        assert_eq!(links(&entries, &names)[0].1.len(), 2);
        assert_eq!(warm, links(&entries, &names));
    }
}
