//! Compact declaration lookup and proof adjacency. Row IDs have the same
//! meaning as in the Python reference, including for equal lower-case names.
use serde::de::IgnoredAny;
use std::collections::HashMap;

type Result<T> = std::result::Result<T, &'static str>;

/// Borrow unescaped names from the snapshot during dependency validation.
pub fn declaration_names(raw: &[u8]) -> Result<Vec<std::borrow::Cow<'_, str>>> {
    let names: Vec<crate::Text<'_>> = serde_json::from_slice(raw).map_err(|_| "invalid names")?;
    Ok(names.into_iter().map(|s| s.0).collect())
}

/// Every active source row must occur exactly once across all groups.
pub fn targets(raw: &[u8], n: usize) -> Result<HashMap<String, Vec<i32>>> {
    if n > 5_000_000 {
        return Err("too many declarations");
    }
    let groups: HashMap<String, Vec<i32>> =
        serde_json::from_slice(raw).map_err(|_| "invalid targets")?;
    let mut seen = vec![false; n];
    for &row in groups.values().flatten() {
        if row == -1 {
            continue;
        }
        let value = seen.get_mut(row as usize).ok_or("invalid target")?;
        if *value {
            return Err("duplicate target");
        }
        *value = true;
    }
    if seen.contains(&false) {
        return Err("missing target");
    }
    Ok(groups)
}

/// Recover explicit privacy from the declaration headers already stored in
/// existing snapshots. Generated fields and constructors share the parent's
/// file and start line. Read in package order, before shadowed rows are skipped.
#[derive(Default)]
pub struct Privacy {
    parent: Option<(usize, i64)>,
}

impl Privacy {
    pub fn read(&mut self, file: usize, line: i64, kind: &str, stmt: &str) -> bool {
        if matches!(kind, "constructor" | "field") {
            return self.parent == Some((file, line));
        }
        let private = private_header(stmt);
        self.parent = (private && matches!(kind, "structure" | "class" | "inductive"))
            .then_some((file, line));
        private
    }
}

fn private_header(stmt: &str) -> bool {
    if !stmt.contains("private") {
        return false;
    }
    let clean = crate::source::strip_comments(stmt);
    let mut rest = clean.trim_start();
    // Skip attributes including nested lists and quoted brackets.
    while let Some(attr) = rest.strip_prefix("@[") {
        let mut depth = 1;
        let mut chars = attr.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    while let Some(ch) = chars.next() {
                        if ch == '\\' {
                            chars.next();
                        } else if ch == '"' {
                            break;
                        }
                    }
                }
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        if depth != 0 {
            return false;
        }
        rest = chars.as_str().trim_start();
    }
    for word in rest.split_whitespace() {
        match word {
            "private" => return true,
            "protected" | "noncomputable" | "partial" | "unsafe" | "nonrec" | "scoped"
            | "local" => (),
            _ => return false,
        }
    }
    false
}

/// A dependency package can outlive many project snapshots. Decode its
/// source rows once, retaining just one UTF-8 pool and numeric columns.
#[derive(Default)]
pub struct SourceRows {
    pub files: Vec<u32>,
    pub extra: Vec<(String, String)>,
    pub kinds: Vec<String>,
    pub kind_ids: Vec<u32>,
    pub lines: Vec<i64>,
    pub lengths: Vec<f32>,
    pub flags: Vec<u8>,
    pub starts: Vec<u32>,
    pub text: String,
}

impl SourceRows {
    pub fn read(raw: &[u8], n: usize, file_count: usize) -> Result<Self> {
        type Row<'a> = (
            usize,
            crate::Text<'a>,
            i64,
            crate::Text<'a>,
            bool,
            bool,
            Option<(String, String)>,
        );
        let rows: Vec<Row> = serde_json::from_slice(raw).map_err(|_| "invalid declaration rows")?;
        if rows.len() != n {
            return Err("declaration count mismatch");
        }
        let mut out = Self {
            text: String::with_capacity(rows.iter().map(|row| row.3 .0.len()).sum()),
            ..Self::default()
        };
        let mut kinds = HashMap::new();
        out.starts.push(0);
        let mut privacy = Privacy::default();
        for (id, kind, line, statement, thm, def, extra) in rows {
            let private = privacy.read(id, line, &kind.0, &statement.0);
            if id >= file_count || line <= 0 {
                return Err("invalid source position");
            }
            let file = if let Some(location) = extra {
                let pos = file_count
                    .checked_add(out.extra.len())
                    .ok_or("too many files")?;
                out.extra.push(location);
                pos
            } else {
                id
            };
            out.files
                .push(file.try_into().map_err(|_| "too many files")?);
            let kind_id = if let Some(&k) = kinds.get(kind.0.as_ref()) {
                k
            } else {
                let k = u32::try_from(out.kinds.len()).map_err(|_| "too many declaration kinds")?;
                let kind = kind.0.into_owned();
                kinds.insert(kind.clone(), k);
                out.kinds.push(kind);
                k
            };
            out.kind_ids.push(kind_id);
            out.lines.push(line);
            out.flags
                .push(u8::from(thm) | (u8::from(def) << 1) | (u8::from(private) << 2));
            // Match Python len(str), independently of UTF-8 byte offsets.
            out.lengths.push(statement.0.chars().count() as f32);
            out.text.push_str(&statement.0);
            out.starts.push(
                out.text
                    .len()
                    .try_into()
                    .map_err(|_| "statement pool too large")?,
            );
        }
        Ok(out)
    }
}

use crate::names::Names as Keys;

pub struct Names {
    full: Keys,
    last: Keys,
}

impl Names {
    /// Lowercasing is contextual (e.g. Greek sigma). The host folds full and
    /// final components separately, exactly as for the reference search.
    pub fn new(folded: Vec<String>, suffixes: Vec<String>) -> Result<Self> {
        if folded.len() != suffixes.len() {
            return Err("inconsistent name counts");
        }
        Ok(Self {
            full: Keys::new(&folded, false)?,
            last: Keys::new(&suffixes, false)?,
        })
    }

    pub fn matches(&self, word: &str) -> (Vec<u32>, Vec<u32>) {
        self.matches_active(word, |_| true)
    }

    /// A project can hide a dependency without changing the remaining
    /// declaration order. Exclude inactive rows before applying either cap.
    pub fn matches_active(&self, word: &str, active: impl Fn(u32) -> bool) -> (Vec<u32>, Vec<u32>) {
        let exact = self
            .full
            .matches(word)
            .filter(|&i| active(i))
            .take(1)
            .collect();
        let suffix = self
            .last
            .matches(word.rsplit('.').next().unwrap_or(""))
            .filter(|&i| active(i))
            .take(20)
            .collect();
        (exact, suffix)
    }

    pub fn candidates(&self, words: &[String]) -> Vec<u32> {
        let mut out = Vec::new();
        for word in words {
            let (exact, suffix) = self.matches(word);
            out.extend(exact);
            out.extend(suffix);
        }
        out
    }
}

/// Proofs are stored in declaration order. Only references from selected
/// examples cross the language boundary during k-nearest-neighbor voting.
#[derive(Default)]
pub struct Proofs {
    pub theorems: Vec<u32>,
    offsets: Vec<usize>,
    edges: Vec<u32>,
}

/// Resolve one file at a time. Keeping a full map of owned proof and
/// premise names would duplicate the entire dependency graph at startup.
struct LinkReader<'a> {
    ids: HashMap<&'a str, u32>,
}

impl<'de> serde::de::Visitor<'de> for LinkReader<'_> {
    type Value = (Vec<Vec<u32>>, Vec<String>);

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a map from file keys to proof links")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        use serde::de::Error;
        type File<'a> = (IgnoredAny, Vec<(crate::Text<'a>, Vec<crate::Text<'a>>)>);
        let mut keys = std::collections::HashSet::new();
        let mut rows = vec![Vec::new(); self.ids.len()];
        let resolve = |name: &str| {
            self.ids
                .get(name)
                .copied()
                .ok_or_else(|| A::Error::custom("unknown declaration"))
        };
        while let Some((key, (_, examples))) = map.next_entry::<String, File>()? {
            if !keys.insert(key) {
                return Err(A::Error::custom("duplicate file"));
            }
            for (name, used) in examples {
                let row = &mut rows[resolve(&name.0)? as usize];
                if used.is_empty() || !row.is_empty() {
                    return Err(A::Error::custom("empty or duplicate proof"));
                }
                row.reserve(used.len());
                for p in used {
                    row.push(resolve(&p.0)?);
                }
                row.sort_unstable();
            }
        }
        Ok((rows, keys.into_iter().collect()))
    }
}

impl Proofs {
    pub fn read(names: &[String], json: &[u8]) -> Result<Self> {
        Self::read_with_keys(names, json).map(|(graph, _)| graph)
    }

    pub fn read_with_keys(names: &[impl AsRef<str>], json: &[u8]) -> Result<(Self, Vec<String>)> {
        use serde::Deserializer;
        let ids: HashMap<_, _> = names
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_ref(), i as u32))
            .collect();
        if ids.len() != names.len() || names.len() > 5_000_000 {
            return Err("invalid declaration names");
        }
        let mut reader = serde_json::Deserializer::from_slice(json);
        let (rows, keys) = reader
            .deserialize_map(LinkReader { ids })
            .map_err(|_| "invalid proof links")?;
        reader.end().map_err(|_| "trailing proof data")?;
        let mut out = Self {
            theorems: Vec::new(),
            offsets: vec![0],
            edges: Vec::new(),
        };
        for (i, row) in rows.into_iter().enumerate() {
            if !row.is_empty() {
                out.theorems.push(i as u32);
                out.edges.extend(row);
                out.offsets.push(out.edges.len());
            }
        }
        Ok((out, keys))
    }

    /// Decode one independently reusable file into stable slots. Global
    /// ordering and duplicate proofs are checked when merging the files.
    pub fn read_file(json: &str, mut slot: impl FnMut(&str) -> Option<u32>) -> Result<Self> {
        type File<'a> = (IgnoredAny, Vec<(crate::Text<'a>, Vec<crate::Text<'a>>)>);
        let (_, examples): File = serde_json::from_str(json).map_err(|_| "invalid proof links")?;
        let mut out = Self {
            theorems: Vec::with_capacity(examples.len()),
            offsets: vec![0],
            edges: Vec::new(),
        };
        for (name, used) in examples {
            if used.is_empty() {
                return Err("empty proof");
            }
            out.theorems
                .push(slot(&name.0).ok_or("unknown declaration")?);
            for p in used {
                out.edges.push(slot(&p.0).ok_or("unknown declaration")?);
            }
            out.offsets.push(out.edges.len());
        }
        Ok(out)
    }

    /// Remap a validated dependency graph and merge the new project
    /// examples, preserving source order even for interleaved project rows.
    pub fn rebase(&self, n: usize, ids: &[u32], local: Vec<(u32, Vec<u32>)>) -> Result<Self> {
        Self::merge(std::iter::once(self), n, ids, local)
    }

    pub fn merge<'a>(
        files: impl Iterator<Item = &'a Self>,
        n: usize,
        ids: &[u32],
        local: Vec<(u32, Vec<u32>)>,
    ) -> Result<Self> {
        if n > 5_000_000 {
            return Err("too many declarations");
        }
        let lookup = |id: u32| {
            ids.get(id as usize)
                .copied()
                .filter(|&row| (row as usize) < n)
                .ok_or("missing dependency reference")
        };
        // A dense array avoids sorting theorems from a random file order.
        // Empty slices mark unused rows. No valid example is empty.
        let mut rows: Vec<&[u32]> = vec![&[]; n];
        let mut edge_count = 0;
        for file in files {
            for (thm, used) in file.examples() {
                let row = &mut rows[lookup(thm)? as usize];
                if !row.is_empty() {
                    return Err("duplicate proof");
                }
                *row = used;
                edge_count += used.len();
            }
        }
        let mut project = vec![false; n];
        for (thm, used) in &local {
            let i = *thm as usize;
            if i >= n || used.is_empty() || used.iter().any(|&p| p as usize >= n) {
                return Err("invalid local proof");
            }
            if !rows[i].is_empty() {
                return Err("duplicate proof");
            }
            project[i] = true;
            rows[i] = used;
            edge_count += used.len();
        }
        let mut out = Self {
            theorems: Vec::new(),
            offsets: vec![0],
            edges: Vec::with_capacity(edge_count),
        };
        for (i, used) in rows.into_iter().enumerate() {
            if used.is_empty() {
                continue;
            }
            out.theorems.push(i as u32);
            let start = out.edges.len();
            if project[i] {
                out.edges.extend_from_slice(used);
            } else {
                for &p in used {
                    out.edges.push(lookup(p)?);
                }
            }
            out.edges[start..].sort_unstable();
            out.offsets.push(out.edges.len());
        }
        Ok(out)
    }

    pub fn examples(&self) -> impl Iterator<Item = (u32, &[u32])> {
        self.theorems.iter().copied().zip(
            self.offsets
                .windows(2)
                .map(|pair| &self.edges[pair[0]..pair[1]]),
        )
    }

    pub fn get(&self, i: usize) -> Option<&[u32]> {
        if i >= self.theorems.len() {
            return None;
        }
        Some(&self.edges[self.offsets[i]..self.offsets[i + 1]])
    }

    /// Count in first-use order for Counter.most_common tie parity.
    pub fn usage(&self, examples: &[u32]) -> Result<Vec<(u32, u32)>> {
        let mut positions = HashMap::new();
        let mut counts: Vec<(u32, u32)> = Vec::new();
        for &i in examples {
            for &p in self.get(i as usize).ok_or("invalid example")? {
                let pos = *positions.entry(p).or_insert_with(|| {
                    counts.push((p, 0));
                    counts.len() - 1
                });
                counts[pos].1 = counts[pos].1.checked_add(1).ok_or("too many proof uses")?;
            }
        }
        Ok(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_modifiers_and_generated_members() {
        assert!(private_header("private lemma hidden : True"));
        assert!(private_header(
            r#"@[foo [1, 2] "]"] @[simp] private noncomputable def x"#
        ));
        assert!(private_header("noncomputable /- gap -/ private def x"));
        for text in [
            "protected theorem not_private : True",
            "def x := \"private\"",
            "@[foo private] def x",
            "/- private -/ theorem x",
            "theorem x : «private»",
            "@[unfinished private def x",
        ] {
            assert!(!private_header(text), "{text}");
        }
        let mut privacy = Privacy::default();
        assert!(privacy.read(1, 2, "structure", "private structure S"));
        assert!(privacy.read(1, 2, "constructor", "S.mk"));
        assert!(privacy.read(1, 2, "field", "S.n"));
        assert!(!privacy.read(2, 2, "field", "T.n"));
        assert!(!privacy.read(1, 3, "constructor", "U.mk"));
        assert!(!privacy.read(1, 2, "structure", "structure V"));
        assert!(!privacy.read(1, 2, "field", "V.n"));
    }

    #[test]
    fn validate_global_targets() {
        assert!(targets(br#"{"a":[1,-1],"b":[0]}"#, 2).is_ok());
        for raw in [
            r#"{"a":[-2]}"#,
            r#"{"a":[0,0]}"#,
            r#"{"a":[1]}"#,
            r#"{"a":[true]}"#,
            "{}",
        ] {
            assert!(targets(raw.as_bytes(), 1).is_err());
        }
    }

    #[test]
    fn stable_suffix_cutoff_and_exact_name() {
        let mut names: Vec<_> = (0..24).map(|i| format!("n{i}.foo")).collect();
        names.push("n21.foo".to_string());
        let index = Names::new(names, vec!["foo".into(); 25]).unwrap();
        let found = index.candidates(&["n21.foo".to_string()]);
        assert_eq!(found[0], 21);
        assert_eq!(found[1..], (0..20).collect::<Vec<u32>>());
    }

    #[test]
    fn proof_order_and_usage_ties() {
        let names = ["x".into(), "y".into(), "z".into()];
        let graph = Proofs::read(&names, br#"{"a":[[],[["z",["x"]],["x",["y"]]]]}"#).unwrap();
        assert_eq!(graph.theorems, [0, 2]);
        assert_eq!(graph.get(0), Some([1].as_slice()));
        assert_eq!(graph.get(2), None);
        let next = graph.rebase(4, &[2, 1, 0], vec![(3, vec![2, 1])]).unwrap();
        assert_eq!(next.theorems, [0, 2, 3]);
        assert_eq!(next.get(0), Some([2].as_slice()));
        assert_eq!(next.get(2), Some([1, 2].as_slice()));
        assert!(graph.rebase(3, &[0, u32::MAX, 2], vec![]).is_err());
        assert!(graph.rebase(3, &[0, 1, 2], vec![(2, vec![1])]).is_err());
        assert_eq!(graph.usage(&[0, 1]).unwrap(), [(1, 1), (0, 1)]);
        assert!(Proofs::read(&names, br#"{"a":[[],[["x",["bad"]]]]}"#).is_err());
        assert!(Proofs::read(&names, br#"{"a":[[],[["x",["z"]],["x",["y"]]]]}"#).is_err());
    }
}
