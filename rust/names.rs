//! Compact exact lookup for the reader and incremental linker. Chains only
//! store row numbers and byte positions, including for namespace suffixes.
//! Build backwards so ties are visited in declaration order.
use std::hash::{BuildHasher, RandomState};

type Result<T> = std::result::Result<T, &'static str>;
const END: u32 = u32::MAX;

struct Entry {
    row: u32,
    start: u32,
    next: u32,
}

struct Chains {
    hash: RandomState,
    heads: Vec<u32>,
    entries: Vec<Entry>,
}

impl Chains {
    fn new(n: usize) -> Result<Self> {
        if n > END as usize {
            return Err("too many keys");
        }
        // A small number of unrelated entries per bucket is fine. Always
        // compare the complete key, never rely on equality of hashes.
        Ok(Self {
            hash: RandomState::new(),
            heads: vec![END; n / 2 + 1],
            entries: Vec::with_capacity(n),
        })
    }

    fn bucket(&self, name: &str) -> usize {
        self.hash.hash_one(name) as usize % self.heads.len()
    }

    fn insert(&mut self, name: &str, row: u32, start: u32) {
        let bucket = self.bucket(name);
        let next = self.heads[bucket];
        self.heads[bucket] = self.entries.len() as u32;
        self.entries.push(Entry { row, start, next });
    }

    fn matches<'a>(&'a self, names: &'a Names, word: &'a str) -> impl Iterator<Item = u32> + 'a {
        let mut i = self.heads[self.bucket(word)];
        std::iter::from_fn(move || {
            while i != END {
                let entry = &self.entries[i as usize];
                i = entry.next;
                let end = names.starts[entry.row as usize + 1];
                if &names.text[entry.start as usize..end as usize] == word {
                    return Some(entry.row);
                }
            }
            None
        })
    }
}

pub(crate) struct Names {
    text: String,
    starts: Vec<u32>,
    full: Chains,
    suffix: Option<Chains>,
}

impl Names {
    pub(crate) fn new(names: &[String], linker: bool) -> Result<Self> {
        let mut full = Chains::new(names.len())?;
        let mut suffix = if linker {
            Some(Chains::new(
                names.iter().map(|s| s.matches('.').count()).sum(),
            )?)
        } else {
            None
        };
        let mut text = String::with_capacity(names.iter().map(String::len).sum());
        let mut starts = Vec::with_capacity(names.len() + 1);
        starts.push(0);
        for name in names {
            text.push_str(name);
            starts.push(u32::try_from(text.len()).map_err(|_| "name pool too large")?);
        }
        for (row, name) in names.iter().enumerate().rev() {
            let start = starts[row];
            full.insert(name, row as u32, start);
            if let Some(keys) = &mut suffix {
                for (j, _) in name.match_indices('.') {
                    keys.insert(&name[j + 1..], row as u32, start + (j + 1) as u32);
                }
            }
        }
        let table = Self {
            text,
            starts,
            full,
            suffix,
        };
        if linker
            && names
                .iter()
                .enumerate()
                .any(|(i, s)| table.matches(s).next() != Some(i as u32))
        {
            return Err("duplicate dependency name");
        }
        Ok(table)
    }

    pub(crate) fn len(&self) -> usize {
        self.starts.len() - 1
    }

    pub(crate) fn get(&self, i: usize) -> Option<&str> {
        let &start = self.starts.get(i)?;
        let &end = self.starts.get(i + 1)?;
        Some(&self.text[start as usize..end as usize])
    }

    pub(crate) fn matches<'a>(&'a self, word: &'a str) -> impl Iterator<Item = u32> + 'a {
        self.full.matches(self, word)
    }

    pub(crate) fn suffix(&self, word: &str) -> Option<isize> {
        let mut hits = self.suffix.as_ref()?.matches(self, word);
        let first = hits.next()?;
        Some(if hits.next().is_some() {
            -1
        } else {
            first as isize
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collisions_and_unicode_boundaries() {
        let keys = vec!["Ü.X.α".into(), "Ü.α".into(), "Ü.X.α".into(), "".into()];
        assert!(Names::new(&keys, true).is_err());
        let mut table = Names::new(&keys, false).unwrap();
        // Force every key into the same bucket.
        table.full = Chains::new(0).unwrap();
        for (i, s) in keys.iter().enumerate().rev() {
            table.full.insert(s, i as u32, table.starts[i]);
        }
        assert_eq!(table.matches("Ü.X.α").collect::<Vec<_>>(), [0, 2]);
        assert_eq!(table.matches("").next(), Some(3));
        assert_eq!(table.matches("Ü").next(), None);
        let linker = Names::new(&keys[..2], true).unwrap();
        assert_eq!(linker.get(0), Some("Ü.X.α"));
        assert_eq!(linker.get(usize::MAX), None);
        assert_eq!(linker.suffix("X.α"), Some(0));
        assert_eq!(linker.suffix("α"), Some(-1));
        assert_eq!(linker.suffix("Ü.α"), None);
    }
}
