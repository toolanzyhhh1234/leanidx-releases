//! Opt-in pagination lives on the stdio side of the shared-reader boundary.
//! Each cursor always returns the same page. Clients can retry or interleave
//! requests without advancing a shared offset or retaining their query text.
use crate::{protocol, shared_reader::Transport};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(300);
const MAX_RANKINGS: usize = 8;
const MAX_BYTES: usize = 2 << 20;

struct Page {
    token: String,
    hits: Vec<u8>,
}

struct Ranking {
    expires: Instant,
    pages: Vec<Page>,
    bytes: usize,
}

#[derive(Default)]
struct Pages {
    generation: Value,
    rankings: VecDeque<Ranking>,
}

impl Pages {
    fn sync(&mut self, generation: &Value, now: Instant) {
        if generation != &self.generation {
            self.rankings.clear();
            self.generation = generation.clone();
        }
        while self.rankings.front().is_some_and(|r| r.expires <= now) {
            self.rankings.pop_front();
        }
    }

    fn first(&mut self, result: &mut Value, size: usize) -> Result<()> {
        ensure!(size > 0, "invalid page size");
        let hits = result["hits"].as_array_mut().context("missing hits")?;
        if hits.len() <= size {
            return Ok(());
        }
        // Serialize only the remaining pages, so the byte limit covers the
        // retained payload and a continuation never decodes the entire list.
        let mut pages = Vec::new();
        let mut bytes = 0;
        for chunk in hits[size..].chunks(size) {
            let encoded = serde_json::to_vec(chunk)?;
            bytes += encoded.len();
            ensure!(
                bytes <= MAX_BYTES,
                "result too large to cache, reduce k or use compact detail"
            );
            let mut token = [0; 16];
            getrandom::fill(&mut token)
                .ok()
                .context("cursor generation failed")?;
            pages.push(Page {
                token: format!("{:032x}", u128::from_le_bytes(token)),
                hits: encoded,
            });
        }
        let mut used = self.rankings.iter().map(|r| r.bytes).sum::<usize>();
        while self.rankings.len() >= MAX_RANKINGS || used + bytes > MAX_BYTES {
            used -= self
                .rankings
                .pop_front()
                .context("invalid page budget")?
                .bytes;
        }
        hits.truncate(size);
        result["next_cursor"] = json!(pages[0].token);
        self.rankings.push_back(Ranking {
            expires: Instant::now() + TTL,
            pages,
            bytes,
        });
        Ok(())
    }

    fn more(&self, token: &str) -> Option<Value> {
        for ranking in &self.rankings {
            if let Some(i) = ranking.pages.iter().position(|p| p.token == token) {
                let hits: Value = serde_json::from_slice(&ranking.pages[i].hits).ok()?;
                let mut result = json!({"hits":hits});
                if let Some(next) = ranking.pages.get(i + 1) {
                    result["next_cursor"] = json!(next.token);
                }
                return Some(result);
            }
        }
        None
    }
}

pub struct Session<'a> {
    reader: Transport<'a>,
    pages: Pages,
}

impl<'a> Session<'a> {
    pub fn new(reader: Transport<'a>) -> Self {
        Self {
            reader,
            pages: Pages::default(),
        }
    }

    pub fn response(&mut self, req: &Value) -> Value {
        let start = Instant::now();
        // Check the active generation through the same reader as the initial
        // query. No model calls or scoring are needed to continue a ranking.
        let more = req["op"] == "more" && protocol::validate(req).is_ok();
        let mut out = if more {
            let status = self
                .reader
                .response(&json!({"op":"health", "id":req["id"]}));
            let mut response = json!({"op":"more","generation":status["generation"],"id":req["id"],
                                      "version":1,"ok":status["ok"]});
            if status["ok"] != true {
                response["error"] = status["error"].clone();
            }
            response
        } else {
            self.reader.response(req)
        };
        if out["ok"] == true {
            self.pages.sync(&out["generation"], Instant::now());
            if more {
                if let Some(mut page) = self.pages.more(req["cursor"].as_str().unwrap_or_default())
                {
                    out["hits"] = page["hits"].take();
                    if page.get("next_cursor").is_some() {
                        out["next_cursor"] = page["next_cursor"].take();
                    }
                } else {
                    out["ok"] = json!(false);
                    out["error"] = json!({"code":"invalid_cursor","message":"cursor expired or unknown, repeat the original query","retryable":false});
                }
            } else if let Some(size) = req["page_size"].as_u64() {
                if let Err(e) = self.pages.first(&mut out, size as usize) {
                    if let Some(obj) = out.as_object_mut() {
                        obj.remove("hits");
                    }
                    out["ok"] = json!(false);
                    out["error"] =
                        json!({"code":"invalid_request","message":e.to_string(),"retryable":false});
                }
            }
        }
        if more || req.get("page_size").is_some() {
            out["ms"] = json!((start.elapsed().as_secs_f64() * 100000.).round() / 100.);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_replay_and_expiry() -> Result<()> {
        let mut pages = Pages::default();
        let mut result = json!({"hits":[1,2,3,4,5]});
        pages.first(&mut result, 2)?;
        let cursor = result["next_cursor"].as_str().unwrap();
        assert_eq!(result["hits"], json!([1, 2]));
        let second = pages.more(cursor).unwrap();
        assert_eq!(second["hits"], json!([3, 4]));
        assert_eq!(pages.more(cursor).unwrap(), second);
        assert_eq!(
            pages.more(second["next_cursor"].as_str().unwrap()).unwrap(),
            json!({"hits":[5]})
        );
        pages.sync(&Value::Null, Instant::now() + TTL);
        assert!(pages.more(cursor).is_none());
        let large = "x".repeat(MAX_BYTES / 2);
        let mut result = json!({"hits":[1,large]});
        pages.first(&mut result, 1)?;
        pages.first(&mut json!({"hits":[1,large]}), 1)?;
        assert!(pages
            .more(result["next_cursor"].as_str().unwrap())
            .is_none());
        assert!(pages
            .first(&mut json!({"hits":[1,large,large]}), 1)
            .is_err());
        pages.sync(&json!("new"), Instant::now());
        assert!(pages.rankings.is_empty());
        Ok(())
    }
}
