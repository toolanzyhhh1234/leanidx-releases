//! Write the format-2 sparse members directly in column order. Documents
//! arrive in final shard order, so each term's posting list is already sorted.
use std::collections::HashMap;

pub type Tokens = Vec<String>;
/// Name, statement, documentation, informal text, optional truncated statement.
pub type Row = (Tokens, Tokens, Tokens, Tokens, Option<Tokens>);
type Members = Vec<(String, Vec<u8>)>;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Default)]
struct Field {
    ids: HashMap<String, usize>,
    columns: Vec<Vec<(i32, f32)>>,
    lengths: Vec<u8>,
}

impl Field {
    fn add(&mut self, row: i32, parts: &[(&Tokens, usize)]) -> Result<()> {
        let mut length = 0;
        for &(words, weight) in parts {
            // Counts and lengths in a snapshot must be exact float32 integers.
            if words.len() > ((1 << 24) - length) / weight {
                return Err("field too long");
            }
            length += weight * words.len();
            for token in words {
                let col = match self.ids.get(token) {
                    Some(&id) => id,
                    None => {
                        let id = self.columns.len();
                        self.ids.insert(token.clone(), id);
                        self.columns.push(Vec::new());
                        id
                    }
                };
                let postings = &mut self.columns[col];
                match postings.last_mut() {
                    Some((id, count)) if *id == row => *count += weight as f32,
                    _ => postings.push((row, weight as f32)),
                }
            }
        }
        self.lengths.extend((length as f32).to_le_bytes());
        Ok(())
    }

    fn emit(self, key: &str, out: &mut Members) -> Result<()> {
        let mut terms = vec![String::new(); self.ids.len()];
        for (term, id) in self.ids {
            terms[id] = term;
        }
        let mut ptr = vec![0; 4];
        let mut indices = Vec::new();
        let mut tf = Vec::new();
        for postings in self.columns {
            for (id, weight) in postings {
                indices.extend(id.to_le_bytes());
                tf.extend(weight.to_le_bytes());
            }
            let end = i32::try_from(indices.len() / 4).map_err(|_| "too many postings")?;
            ptr.extend(end.to_le_bytes());
        }
        for (part, bytes) in [
            (
                "terms",
                serde_json::to_vec(&terms).map_err(|_| "invalid terms")?,
            ),
            ("lengths", self.lengths),
            ("indices", indices),
            ("ptr", ptr),
            ("tf", tf),
        ] {
            out.push((format!("{key}/{part}"), bytes));
        }
        Ok(())
    }
}

pub struct Writer {
    fields: [Field; 6],
    tokens: Vec<u8>,
    rows: i32,
}

impl Default for Writer {
    fn default() -> Self {
        Self {
            fields: Default::default(),
            tokens: vec![b'['],
            rows: 0,
        }
    }
}

impl Writer {
    /// A failed batch invalidates the writer. Only publish after finish succeeds.
    pub fn add(&mut self, batch: Vec<Row>) -> Result<()> {
        let [all, name, statement, informal, premise, state] = &mut self.fields;
        for (a, b, c, d, truncated) in batch {
            let i = self.rows;
            let short = truncated.as_ref().unwrap_or(&b);
            all.add(i, &[(&a, 3), (&b, 1), (&c, 1), (&d, 1)])?;
            name.add(i, &[(&a, 1)])?;
            statement.add(i, &[(&b, 1)])?;
            informal.add(i, &[(&d, 1), (&c, 1)])?;
            premise.add(i, &[(&a, 2), (short, 1)])?;
            state.add(i, &[(short, 1)])?;
            // Preserve token sets for existing Python readers.
            let mut words: Vec<_> = a.iter().chain(short).collect();
            words.sort_unstable();
            words.dedup();
            if i != 0 {
                self.tokens.push(b',');
            }
            serde_json::to_writer(&mut self.tokens, &words).map_err(|_| "invalid tokens")?;
            self.rows = i.checked_add(1).ok_or("too many rows")?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Members> {
        self.tokens.push(b']');
        let mut out = vec![("tokens".to_string(), self.tokens)];
        let keys = ["I_all", "I_name", "I_stmt", "I_inf", "pidx", "sidx"];
        for (field, key) in self.fields.into_iter().zip(keys) {
            field.emit(key, &mut out)?;
        }
        Ok(out)
    }
}

/// Keep unchanged per-file proof data in its serialized form. Parsing the
/// enclosing map separates values safely even for escaped strings and nested
/// arrays. Only changed or removed files need to be decoded by the indexer.
pub fn split_links(json: &[u8]) -> Result<HashMap<String, &serde_json::value::RawValue>> {
    let links = link_records(json)?;
    validate_keys(links.keys())?;
    Ok(links)
}

/// Keep raw records borrowed for digest checks. A normal HashMap
/// deserializer would silently discard repeated file keys.
pub fn link_records(json: &[u8]) -> Result<HashMap<String, &serde_json::value::RawValue>> {
    use serde::de::{Error, MapAccess, Visitor};
    use serde::Deserializer;
    struct Records;
    impl<'de> Visitor<'de> for Records {
        type Value = HashMap<String, &'de serde_json::value::RawValue>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of proof links")
        }
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut records = HashMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if records.insert(key, value).is_some() {
                    return Err(A::Error::custom("duplicate file"));
                }
            }
            Ok(records)
        }
    }
    let mut de = serde_json::Deserializer::from_slice(json);
    let records = de
        .deserialize_map(Records)
        .map_err(|_| "invalid proof link map")?;
    de.end().map_err(|_| "trailing proof data")?;
    Ok(records)
}

pub fn validate_keys<'a>(mut keys: impl Iterator<Item = &'a String>) -> Result<()> {
    if keys.any(|key| key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err("invalid proof link key");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_exact_raw_values() {
        let key = "f".repeat(64);
        let value = r#"[["a,}", "b\\"], [["x",["λ"]]]]"#;
        let input = format!(r#"{{"{key}":{value}}}"#);
        assert_eq!(split_links(input.as_bytes()).unwrap()[&key].get(), value);
        assert!(split_links(br#"{"bad":[]}"#).is_err());
        assert!(split_links(&input.as_bytes()[..input.len() - 1]).is_err());
    }

    #[test]
    fn coalesces_repeated_tokens_across_fields_and_preserves_row_ids() {
        let mut writer = Writer::default();
        writer
            .add(vec![(
                vec!["z".into()],
                vec!["a".into(), "z".into()],
                vec![],
                vec![],
                None,
            )])
            .unwrap();
        writer
            .add(vec![
                Row::default(),
                (vec![], vec!["z".into()], vec![], vec![], Some(vec![])),
            ])
            .unwrap();
        let data: HashMap<_, _> = writer.finish().unwrap().into_iter().collect();
        assert_eq!(data["I_all/terms"], br#"["z","a"]"#);
        assert_eq!(data["tokens"], br#"[["a","z"],[],[]]"#);
        assert_eq!(
            data["I_all/indices"],
            [0_i32, 2, 0].map(i32::to_le_bytes).concat()
        );
        assert_eq!(
            data["I_all/ptr"],
            [0_i32, 2, 3].map(i32::to_le_bytes).concat()
        );
        assert_eq!(
            data["I_all/tf"],
            [4_f32, 1., 1.].map(f32::to_le_bytes).concat()
        );
        assert_eq!(
            data["pidx/lengths"],
            [4_f32, 0., 0.].map(f32::to_le_bytes).concat()
        );
    }
}
