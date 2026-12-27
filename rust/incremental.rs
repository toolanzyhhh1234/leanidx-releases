//! Reusable dependency metadata for local edits. No on-disk format changes.
//! Store UTF-8 names once and use byte ranges to splice local contributions
//! into the saved JSON. All offsets are computed here, never read from disk.
use std::collections::HashMap;

type Result<T> = std::result::Result<T, &'static str>;

pub struct Symbols {
    names: crate::names::Names,
    data: Option<NameJson>,
}

impl Symbols {
    pub fn new(names: Vec<String>) -> Result<Self> {
        Ok(Self {
            names: crate::names::Names::new(&names, true)?,
            data: Some(NameJson::new(&names)?),
        })
    }

    /// Compact writers pin one external name table. They only need lookup
    /// and numeric totals in memory, never the full JSON splice buffers.
    pub fn compact(names: &[String]) -> Result<Self> {
        Ok(Self {
            names: crate::names::Names::new(names, true)?,
            data: None,
        })
    }

    pub fn name(&self, i: usize) -> Option<&str> {
        self.names.get(i)
    }

    pub fn id(&self, name: &str) -> Option<usize> {
        self.names.matches(name).next().map(|id| id as usize)
    }

    /// None means no match, -1 means more than one dependency matched.
    pub fn suffix(&self, name: &str) -> Option<isize> {
        self.names.suffix(name)
    }

    pub fn render(&self, insertions: Vec<(usize, String)>) -> Result<Vec<u8>> {
        self.data
            .as_ref()
            .ok_or("no name splice buffer")?
            .render(insertions)
    }
}

/// Canonical JSON used both by the writer and by the live reader when
/// checking an unchanged dependency name sequence with project insertions.
pub struct NameJson {
    json: Vec<u8>,
    starts: Vec<usize>,
}

impl NameJson {
    pub fn count(&self) -> usize {
        self.starts.len() - 1
    }

    pub fn new(names: &[impl AsRef<str>]) -> Result<Self> {
        let mut json = Vec::new();
        let mut starts = Vec::with_capacity(names.len() + 1);
        for name in names {
            starts.push(json.len());
            serde_json::to_writer(&mut json, name.as_ref()).map_err(|_| "invalid name")?;
            json.push(b',');
        }
        starts.push(json.len());
        Ok(Self { json, starts })
    }

    pub fn render(&self, insertions: Vec<(usize, String)>) -> Result<Vec<u8>> {
        self.render_masked(insertions, &[])
    }

    /// Hidden ordinals refer to the immutable table. Insertion positions
    /// count visible dependencies, so merge both sorted event lists once.
    pub fn render_masked(
        &self,
        insertions: Vec<(usize, String)>,
        hidden: &[usize],
    ) -> Result<Vec<u8>> {
        if hidden.last().is_some_and(|&i| i >= self.count())
            || hidden.windows(2).any(|w| w[0] >= w[1])
        {
            return Err("invalid name mask");
        }
        let mut out = Vec::with_capacity(self.json.len() + 2 + insertions.len() * 32);
        out.push(b'[');
        let mut start = 0;
        let mut skipped = 0;
        let mut copy = |position: usize, out: &mut Vec<u8>| -> Result<()> {
            if position > self.count() - hidden.len() {
                return Err("invalid name position");
            }
            while let Some(&i) = hidden.get(skipped) {
                if i > position + skipped {
                    break;
                }
                out.extend_from_slice(
                    self.json
                        .get(start..self.starts[i])
                        .ok_or("unordered names")?,
                );
                start = self.starts[i + 1];
                skipped += 1;
            }
            let end = self.starts[position + skipped];
            out.extend_from_slice(self.json.get(start..end).ok_or("unordered names")?);
            start = end;
            Ok(())
        };
        for (position, name) in insertions {
            copy(position, &mut out)?;
            serde_json::to_writer(&mut out, &name).map_err(|_| "invalid local name")?;
            out.push(b',');
        }
        copy(self.count() - hidden.len(), &mut out)?;
        if out.len() > 1 {
            out.pop();
        }
        out.push(b']');
        Ok(out)
    }
}

/// The writer only needs the imports, sizes and shadowed names after
/// collecting identifiers whose resolution depends on project edits.
#[derive(Default)]
pub struct WatchNames(std::collections::HashSet<Box<str>>);
pub type Headers = Vec<(Vec<String>, bool, usize, Vec<String>)>;

impl WatchNames {
    pub fn add(&mut self, raw: &[u8], active: &[u8]) -> Result<Headers> {
        type Header<'a> = (
            Vec<String>,
            bool,
            Vec<crate::Text<'a>>,
            Vec<crate::Text<'a>>,
        );
        let files: Vec<Header> =
            serde_json::from_slice(raw).map_err(|_| "invalid package catalog")?;
        let mut headers = Vec::with_capacity(files.len());
        let mut mask = active;
        for (imports, init, names, watched) in files {
            let n = names.len();
            let (flags, rest) = mask.split_at_checked(n).ok_or("short package mask")?;
            mask = rest;
            let hidden = names
                .into_iter()
                .zip(flags)
                .filter_map(|(s, &flag)| (flag == 0).then(|| s.0.into_owned()))
                .collect();
            for word in watched {
                if !self.0.contains(word.0.as_ref()) {
                    self.0.insert(word.0.into_owned().into_boxed_str());
                }
            }
            headers.push((imports, init, n, hidden));
        }
        if !mask.is_empty() {
            return Err("long package mask");
        }
        Ok(headers)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.0.contains(key)
    }
}

// Counts are indexed by stable dependency row. Only references to local
// names require a separate map. Count zero denotes a missing contribution.
type Position = (u32, u32, u64);
pub struct Counts {
    json: Option<Vec<u8>>,
    rows: Vec<Position>,
    external: HashMap<String, Position>,
}

impl Counts {
    pub fn new(symbols: &Symbols, entries: Vec<(String, u64)>) -> Result<Self> {
        let mut json = symbols.data.as_ref().map(|_| vec![b'{']);
        let mut rows = vec![(0, 0, 0); symbols.names.len()];
        let mut external = HashMap::new();
        for (name, n) in entries {
            if n == 0 {
                continue;
            }
            let pos = if let Some(out) = &mut json {
                if out.len() > 1 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, &name).map_err(|_| "invalid key")?;
                out.push(b':');
                let start = out.len();
                out.extend(n.to_string().as_bytes());
                let end = u32::try_from(out.len()).map_err(|_| "count table too large")?;
                (start as u32, end, n)
            } else {
                (0, 0, n)
            };
            let duplicate = if let Some(id) = symbols.id(&name) {
                std::mem::replace(&mut rows[id], pos).2 != 0
            } else {
                external.insert(name, pos).is_some()
            };
            if duplicate {
                return Err("duplicate count");
            }
        }
        Ok(Self {
            json,
            rows,
            external,
        })
    }

    pub fn values(&self) -> Vec<u64> {
        self.rows.iter().map(|v| v.2).collect()
    }
    /// Compact publication needs updated log values only. The full counts
    /// remain derivable from the dependency graph and local proof links.
    pub fn total(&self, symbols: &Symbols, name: &str, add: u64) -> Result<u64> {
        let base = match symbols.id(name) {
            Some(i) => self.rows.get(i),
            None => self.external.get(name),
        };
        base.map_or(0, |p| p.2)
            .checked_add(add)
            .ok_or("count overflow")
    }

    /// Copy untouched spans and replace each changed number exactly once.
    /// Return totals in input order for NumPy's float32 log1p.
    pub fn render(
        &self,
        symbols: &Symbols,
        delta: Vec<(String, u64)>,
    ) -> Result<(Vec<u8>, Vec<u64>)> {
        self.adjusted(symbols, delta, &HashMap::new())
    }

    /// Remove old file contributions before adding replacements. An exact
    /// cancellation removes the entire JSON entry, including its separator.
    pub fn adjusted(
        &self,
        symbols: &Symbols,
        delta: Vec<(String, u64)>,
        removed: &HashMap<String, u64>,
    ) -> Result<(Vec<u8>, Vec<u64>)> {
        let json = self.json.as_ref().ok_or("no count splice buffer")?;
        let mut edits = Vec::new();
        let mut append = Vec::new();
        let mut totals = Vec::with_capacity(delta.len());
        for (name, n) in delta {
            let pos = match symbols.id(&name) {
                Some(i) => self.rows.get(i).filter(|v| v.2 != 0),
                None => self.external.get(&name),
            };
            let sub = removed.get(&name).copied().unwrap_or(0);
            let sum = pos
                .map_or(0, |p| p.2)
                .checked_sub(sub)
                .ok_or("count underflow")?
                .checked_add(n)
                .ok_or("count overflow")?;
            totals.push(sum);
            if let Some(&(lo, hi, _)) = pos {
                let mut start = lo as usize;
                if sum == 0 {
                    let key = serde_json::to_vec(&name).map_err(|_| "invalid key")?;
                    start = start
                        .checked_sub(key.len() + 1)
                        .ok_or("invalid count offset")?;
                }
                edits.push((start, hi as usize, sum));
            } else if sum > 0 {
                append.push((name, sum));
            }
        }
        edits.sort_unstable();
        let mut out = Vec::with_capacity(json.len() + 64);
        let mut start = 0;
        for (lo, hi, sum) in edits {
            out.extend_from_slice(json.get(start..lo).ok_or("duplicate count")?);
            start = hi;
            if sum != 0 {
                out.extend(sum.to_string().as_bytes());
            } else if json.get(hi) == Some(&b',') {
                start += 1;
            } else if out.last() == Some(&b',') {
                out.pop();
            }
        }
        out.extend_from_slice(&json[start..]);
        for (name, n) in append {
            if out.len() > 1 {
                out.push(b',');
            }
            serde_json::to_writer(&mut out, &name).map_err(|_| "invalid key")?;
            out.push(b':');
            out.extend(n.to_string().as_bytes());
        }
        out.push(b'}');
        Ok((out, totals))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtracting_file_counts_preserves_json_and_removes_zeroes() {
        let names = vec!["a".to_string(), "β\"".into(), "c".into()];
        let symbols = Symbols::new(names.clone()).unwrap();
        let base = Counts::new(&symbols, names.iter().map(|k| (k.clone(), 2)).collect()).unwrap();
        for mask in 0..8 {
            let (removed, expected): (HashMap<_, _>, HashMap<_, _>) = names
                .iter()
                .map(|k| (k.clone(), 2))
                .partition(|(k, _)| mask & (1 << symbols.id(k).unwrap()) != 0);
            let edits = removed.keys().map(|k| (k.clone(), 0)).collect();
            let (raw, _) = base.adjusted(&symbols, edits, &removed).unwrap();
            assert_eq!(
                serde_json::from_slice::<HashMap<String, u64>>(&raw).unwrap(),
                expected
            );
        }
        assert!(base
            .adjusted(
                &symbols,
                vec![("a".into(), 2)],
                &HashMap::from([("a".into(), 3)])
            )
            .is_err());
    }

    #[test]
    fn masked_names_use_visible_positions_and_reject_invalid_masks() {
        let names = NameJson::new(&["α", "β", "γ", "δ", "ε", "ζ"]).unwrap();
        let edits = vec![
            (0, "x".into()),
            (1, "y".into()),
            (1, "z".into()),
            (2, "end".into()),
        ];
        assert_eq!(
            names.render_masked(edits, &[0, 2, 3, 5]).unwrap(),
            r#"["x","β","y","z","ε","end"]"#.as_bytes()
        );
        for mask in [&[6, 7], &[0, 0], &[1, 0]] {
            assert!(names.render_masked(vec![], mask).is_err());
        }
        assert!(names.render_masked(vec![(6, "bad".into())], &[0]).is_err());
        assert!(names
            .render_masked(vec![(1, "x".into()), (0, "y".into())], &[0])
            .is_err());
    }

    #[test]
    fn compact_keeps_lookup_and_totals_without_splice_buffers() {
        let names = vec!["A.β".to_owned(), "C.x".to_owned()];
        let symbols = Symbols::compact(&names).unwrap();
        assert!(symbols.data.is_none());
        assert_eq!(symbols.suffix("β"), Some(0));
        assert!(symbols.render(vec![]).is_err());
        let entries = vec![("A.β".to_owned(), 4), ("project".to_owned(), 7)];
        let counts = Counts::new(&symbols, entries.clone()).unwrap();
        assert!(counts.json.is_none());
        assert!(counts.render(&symbols, vec![]).is_err());
        assert_eq!(counts.values(), vec![4, 0]);
        assert_eq!(counts.total(&symbols, "project", 2).unwrap(), 9);
        assert_eq!(counts.total(&symbols, "A.β", 5).unwrap(), 9);
        assert!(counts.total(&symbols, "A.β", u64::MAX).is_err());
        assert!(Counts::new(&symbols, entries.iter().chain(&entries).cloned().collect()).is_err());
    }

    #[test]
    fn watch_hidden_and_empty_files() {
        let mut watch = WatchNames::default();
        let data = br#"[[["A"],true,["a","b"],["x"]],[[],false,[],["y","x"]]]"#;
        let header = watch.add(data, &[0, 1]).unwrap();
        assert_eq!(header[0], (vec!["A".into()], true, 2, vec!["a".into()]));
        assert_eq!(header[1], (vec![], false, 0, vec![]));
        assert!(watch.contains("x") && watch.contains("y") && !watch.contains("a"));
        assert!(watch.add(data, &[1]).is_err());
        assert!(watch.add(data, &[1, 1, 1]).is_err());
    }

    #[test]
    fn interleaved_and_ambiguous() {
        let index = Symbols::new(vec!["A.a.b".into(), "C.b".into()]).unwrap();
        assert_eq!(index.suffix("b"), Some(-1));
        assert_eq!(index.suffix("a.b"), Some(0));
        let bytes = index
            .render(vec![
                (0, "λ".into()),
                (1, "x".into()),
                (1, "y".into()),
                (2, "z".into()),
            ])
            .unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            r#"["λ","A.a.b","x","y","C.b","z"]"#
        );
        assert!(index
            .render(vec![(2, "x".into()), (1, "y".into())])
            .is_err());
        assert_eq!(Symbols::new(vec![]).unwrap().render(vec![]).unwrap(), b"[]");
    }

    #[test]
    fn patch_out_of_order_counts_without_mutating_base() {
        let symbols = Symbols::new(vec!["β".into(), "x".into()]).unwrap();
        let counts = Counts::new(&symbols, vec![("a".into(), 9), ("β".into(), 3)]).unwrap();
        let (bytes, totals) = counts
            .render(
                &symbols,
                vec![("β".into(), 4), ("z".into(), 2), ("a".into(), 1)],
            )
            .unwrap();
        assert_eq!(totals, vec![7, 2, 10]);
        assert_eq!(counts.values(), [3, 0]);
        assert_eq!(String::from_utf8(bytes).unwrap(), r#"{"a":10,"β":7,"z":2}"#);
        assert_eq!(
            String::from_utf8(counts.render(&symbols, vec![]).unwrap().0).unwrap(),
            r#"{"a":9,"β":3}"#
        );
    }
}
