//! Standalone leanidx. No embedded Python interpreter or shell dispatch.
#![cfg_attr(
    not(any(
        all(target_os = "linux", target_env = "gnu"),
        all(
            any(target_os = "linux", target_os = "windows"),
            target_arch = "x86_64"
        ),
        all(target_os = "macos", target_arch = "aarch64")
    )),
    forbid(unsafe_code)
)]
#![deny(unsafe_code)]
#[cfg(all(
    any(target_os = "linux", target_os = "windows"),
    target_arch = "x86_64"
))]
mod cuda;
mod disk;
mod engine;
mod enhanced;
mod graph_delta;
mod inference;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod metal;
mod pack_build;
mod pack_rows;
mod packs;
mod pages;
mod parse;
mod protocol;
mod retrieve;
mod shared_reader;
mod tokenize;
mod writer;

use _native::symbolic;
use anyhow::{ensure, Context, Result};
use clap::{Args, Parser, Subcommand};
use engine::{Corpus, Snapshot};
use inference::Models;
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Parser)]
#[command(
    name = "leanidx",
    version,
    about = "Local Lean source retrieval (CPU by default)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Disallow downloads even during explicit Enhanced installation.
    #[arg(long, global = true)]
    offline: bool,
    #[arg(long, global = true)]
    json: bool,
    /// CPU threads for encoding, dependency loading and dense similarity (up to four workers).
    #[arg(long, global = true, default_value_t = 1)]
    threads: usize,
    /// Score dense premise vectors on CPU, Apple Silicon Metal or NVIDIA CUDA (CPU fallback).
    #[arg(
        long,
        global = true,
        value_enum,
        default_value = "cpu",
        env = "LEANIDX_DENSE_BACKEND"
    )]
    dense_backend: engine::DenseBackend,
    /// Absolute path to the trusted ONNX Runtime CPU library.
    #[arg(long, global = true, env = "LEANIDX_ORT_LIB")]
    ort_lib: Option<PathBuf>,
    /// Trusted local model bundle (absolute path for dense retrieval).
    #[arg(long, global = true)]
    premise_bundle: Option<PathBuf>,
}
#[derive(Args)]
struct ReadArgs {
    #[arg(long, default_value = ".leanidx")]
    index: PathBuf,
}
#[derive(Subcommand)]
enum Command {
    /// Install the pinned Enhanced model and CPU runtime. Only this command downloads.
    Install {
        model: enhanced::Model,
        /// Read the original model ZIP and runtime wheel from this folder instead.
        #[arg(long)]
        from: Option<PathBuf>,
        /// Cancel installation when the controlling editor closes stdin.
        #[arg(long)]
        stop_on_eof: bool,
    },
    /// Discover the managed installation or test both encoders offline.
    Models { action: enhanced::Action },
    /// Remove only the managed Enhanced installation, keeping all indexes and custom paths.
    Uninstall { model: enhanced::Model },
    /// Build or refresh a project snapshot from Lean sources.
    Index(writer::Options),
    /// Prepare a new offline pack from a trusted pinned Git checkout.
    PackMathlib(pack_build::Options),
    /// Verify and install an offline Mathlib pack in the private cache.
    InstallMathlib {
        pack: PathBuf,
        #[arg(long)]
        sha256: String,
    },
    /// Inspect installed Mathlib packs and optionally test a trusted profile without indexing.
    Setup {
        /// Compare installed catalogs with the project and its Lake sources.
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long, default_value = symbolic::PROFILE)]
        premise_profile: String,
    },
    /// Inspect a snapshot. Add --repo to check for edits.
    Status {
        #[command(flatten)]
        reader: ReadArgs,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        toolchain: Option<String>,
    },
    /// Look up one exact, case-sensitive declaration name without ranking.
    Lookup {
        #[command(flatten)]
        reader: ReadArgs,
        name: String,
        #[arg(long)]
        exclude_private: bool,
        #[arg(long, value_parser = ["compact", "standard", "full"], default_value = "full")]
        detail: String,
    },
    /// Search declarations by name or text. Accepts one query per stdin line.
    Search {
        #[command(flatten)]
        reader: ReadArgs,
        query: Option<String>,
        /// Hide private declarations.
        #[arg(long)]
        exclude_private: bool,
        /// Compact names and scores, standard signatures, or full source locations.
        #[arg(long, value_parser = ["compact", "standard", "full"])]
        detail: Option<String>,
        #[arg(short, default_value_t = 10)]
        k: usize,
    },
    /// Suggest premises for a proof state with optional file and line scope.
    Premises {
        #[command(flatten)]
        reader: ReadArgs,
        #[arg(
            long,
            required_unless_present = "state_file",
            conflicts_with = "state_file"
        )]
        state: Option<String>,
        #[arg(long)]
        state_file: Option<String>,
        #[arg(long, default_value = "")]
        file: String,
        #[arg(long, default_value_t = 1_000_000_000)]
        line: usize,
        #[arg(long, default_value = "")]
        thm: String,
        /// Hide private declarations except earlier ones in the supplied module.
        #[arg(long)]
        exclude_private: bool,
        /// Compact names and scores, standard signatures, or full source locations.
        #[arg(long, value_parser = ["compact", "standard", "full"])]
        detail: Option<String>,
        #[arg(short, default_value_t = 16)]
        k: usize,
    },
    /// Inspect disk usage and optionally prune verified duplicate copies.
    Storage {
        #[command(flatten)]
        reader: ReadArgs,
        #[arg(long)]
        prune_copies: bool,
    },
    /// Serve JSON Lines requests over stdin and stdout.
    Serve(ReadArgs),
    /// Run a read-only MCP server over stdio.
    Mcp {
        #[command(flatten)]
        reader: ReadArgs,
        #[arg(long)]
        share_reader: bool,
    },
}
#[derive(Clone)]
struct Settings {
    dense_backend: engine::DenseBackend,
    bundle: Option<PathBuf>,
    ort: Option<PathBuf>,
    threads: usize,
    json: bool,
}
impl Settings {
    fn setup(&self, profile: &str, repo: Option<&Path>) -> Result<pack_rows::Inventory> {
        let mut identity = Vec::new();
        if let Some(mut models) = self.models(profile, true)? {
            identity = models.identity();
            if !identity.is_empty() {
                // Check both sessions with fixed inputs, never project text.
                models.documents(&["theorem setup : True".into()])?;
                models.state("⊢ True")?;
            }
        }
        pack_rows::inventory(repo, &identity)
    }

    fn models(&self, profile: &str, prepare_documents: bool) -> Result<Option<Models>> {
        if profile == "baseline" {
            return Ok(None);
        }
        if profile == symbolic::PROFILE && self.bundle.is_none() {
            return Models::from_sparse(profile, symbolic::WEIGHTS.to_vec()).map(Some);
        }
        if profile == "hpsearch" && self.bundle.is_none() {
            let (bundle, ort) = enhanced::paths()?;
            return Models::load(
                profile,
                &bundle,
                Some(&ort),
                self.threads,
                prepare_documents,
            )
            .map(Some);
        }
        let bundle = self
            .bundle
            .as_deref()
            .context("this profile requires --premise-bundle")?;
        Ok(Some(Models::load(
            profile,
            bundle,
            self.ort.as_deref(),
            self.threads,
            prepare_documents,
        )?))
    }
}
/// Format the same active declaration for ranked retrieval and exact lookup.
/// Keep visibility warnings in every mode, including compact output.
fn hit(row: &engine::Row, score: Option<f64>, module: &str, detail: &str) -> Value {
    let mut result = json!({"name":row.name.as_ref()});
    if let Some(score) = score {
        result["score"] = json!(score);
    }
    if detail != "compact" {
        result["kind"] = json!(row.kind);
        result["module"] = json!(row.module);
        if !row.stmt.trim().is_empty() {
            result["signature"] = json!(row.stmt.trim());
        }
    }
    if detail == "full" {
        result["file"] = json!(row.file);
        result["line"] = json!(row.line);
    }
    if row.private {
        result["private"] = json!(true);
        if !module.is_empty() {
            result["same_module"] = json!(row.module.as_ref() == module);
        }
    }
    result
}

struct Reader<'a> {
    dir: &'a Path,
    opts: &'a Settings,
    generation: Value,
    cache: engine::Cache,
    identity: Value,
    corpus: Option<Corpus>,
    models: Option<Models>,
    loaded: [bool; 2],
    warm_both: bool,
}
impl<'a> Reader<'a> {
    fn new(r: &'a ReadArgs, opts: &'a Settings) -> Self {
        Self {
            dir: &r.index,
            opts,
            generation: Value::Null,
            cache: engine::Cache::new(opts.dense_backend),
            identity: Value::Null,
            corpus: None,
            models: None,
            loaded: [false; 2],
            warm_both: false,
        }
    }
    fn execute(&mut self, req: &Value, code: &mut &'static str) -> Result<Value> {
        let (op, k, query, module, line, thm) = protocol::validate(req)?;
        let exclude_private = req["exclude_private"] == true;
        let detail = req["detail"].as_str().unwrap_or("full");
        ensure!(op != "more", "continuations require a persistent session");
        *code = if self.dir.join("index.lidx").exists() {
            "incompatible_index"
        } else {
            "missing_index"
        };
        let mut s = Snapshot::open(self.dir)?;
        if op == "premises" && s.info["hp_dim"].as_u64().unwrap_or(0) > 0 {
            *code = "incompatible_model";
            ensure!(
                s.info["profile"] == "hpsearch"
                    && s.info["hp_identity"] == json!(inference::CITE_IDENTITY)
                    && s.info["encoder_ids"] == json!(&inference::CITE_IDENTITY[1..]),
                "incompatible dense index, rebuild with Cite or sparse-both"
            );
            *code = "incompatible_index";
        }
        if self.generation != s.info["generation"] {
            self.generation = s.info["generation"].clone();
            self.corpus = None;
            self.warm_both = self.loaded == [true, true] && s.info["premises"] == true;
            self.loaded = [false; 2];
            let model_keys = json!([s.info["profile"], s.info["rankers"], s.info["hp_identity"]]);
            if self.identity != model_keys {
                self.models = None;
                self.identity = model_keys;
            }
        }
        if op == "health" {
            s.check_assets()?;
            let m = &s.info;
            let loaded: Vec<_> = ["selector", "search_index"]
                .into_iter()
                .zip(self.loaded)
                .filter_map(|(x, on)| on.then_some(x))
                .collect();
            let mut capabilities = vec!["search"];
            if m["premises"] == true {
                capabilities.push("premises")
            }
            capabilities.extend(["lookup", "more"]);
            return Ok(
                json!({"loaded":loaded,"backend":"rust","storage":if engine::shared(m){"shared"}else{"portable"},
            "generation":self.generation,"declarations":m["n"],"files":m["files"],"profile":m["profile"],"built":m["built"],
            "dense_search":m["search_dim"]!=0,"preview":m["preview"]==true,"freshness":"unknown","capabilities":capabilities}),
            );
        }
        if op == "premises" && s.info["premises"] != true {
            *code = "missing_component";
            anyhow::bail!("no premises in index")
        }
        if op == "lookup" {
            // Cold lookups load the catalog without sparse postings, proof graph,
            // encoders or rankers. Only active rows can match after shadowing.
            if self.corpus.is_none() {
                self.corpus = Some(s.load(&mut self.cache, [false, false])?);
                self.warm_both = false;
            }
            let rows = &self.corpus.as_ref().context("load failed")?.rows;
            let found = rows
                .iter()
                .find(|r| r.name.as_ref() == query)
                .filter(|r| !(exclude_private && r.private))
                .map(|r| hit(r, None, "", detail));
            return Ok(json!({"hits":found.into_iter().collect::<Vec<_>>()}));
        }
        let needed = [
            self.loaded[0] || op == "premises" || self.warm_both,
            self.loaded[1] || op == "search" || self.warm_both,
        ];
        if self.corpus.is_none() || (!self.warm_both && needed != self.loaded) {
            self.corpus = Some(s.load(&mut self.cache, needed)?);
        }
        let c = self.corpus.as_ref().context("load failed")?;
        let matches = if op == "search" {
            self.loaded[1] = true;
            retrieve::search(c, query, k, exclude_private)?
        } else {
            *code = "unknown_module";
            ensure!(
                module.is_empty()
                    || c.imports.contains_key(&module)
                    || c.rows.iter().any(|r| r.module.as_ref() == module),
                "unknown module in file"
            );
            *code = "incompatible_model";
            if !self.loaded[0] && self.models.is_none() {
                if c.profile.starts_with("hpsearch")
                    && ((self.opts.bundle.is_none() && !enhanced::present())
                        || (self.opts.bundle.is_some() && self.opts.ort.is_none()))
                {
                    *code = "missing_component";
                    anyhow::bail!("run leanidx install enhanced or specify --premise-bundle and --ort-lib for hpsearch")
                }
                let mut models = if c.profile.starts_with("sparse-") {
                    Some(Models::from_sparse(
                        &c.profile,
                        s.archive.bytes("premise.txt", 32 << 20)?,
                    )?)
                } else {
                    self.opts.models(&c.profile, false)?
                };
                if let Some(model) = &mut models {
                    ensure!(
                        json!(model.identity()) == s.info["hp_identity"],
                        "wrong model pair"
                    );
                    let hashes: serde_json::Map<_, _> = model
                        .take_rankers()
                        .into_iter()
                        .map(|(key, data)| (key, json!(engine::hex(&data))))
                        .collect();
                    ensure!(
                        Value::Object(hashes) == s.info["rankers"],
                        "wrong pinned ranker"
                    );
                } else {
                    ensure!(
                        s.info["rankers"] == json!({}) && c.hp.is_empty(),
                        "v0.3 learned profiles require the compatibility reader"
                    )
                }
                self.models = models;
            }
            self.loaded[0] = true;
            retrieve::premises(
                c,
                self.models.as_mut(),
                query,
                &module,
                line,
                thm,
                k,
                exclude_private,
            )?
        };
        let mut hits = Vec::new();
        for (id, score) in matches {
            let r = c.rows.get(id).context("invalid result")?;
            ensure!(score.is_finite(), "invalid score");
            if op == "premises"
                && (r.name.as_ref() == thm
                    || (!module.is_empty() && r.module.as_ref() == module && r.line >= line))
            {
                continue;
            }
            hits.push(hit(r, Some(score), &module, detail));
            if hits.len() >= k {
                break;
            }
        }
        Ok(json!({"hits":hits}))
    }
    fn response(&mut self, req: &Value) -> Value {
        let start = Instant::now();
        let mut code = "invalid_request";
        let mut result = match self.execute(req, &mut code) {
            Ok(mut v) => {
                v["ok"] = json!(true);
                v
            }
            Err(err) => {
                json!({"ok":false,"error":{"code":code,"message":err.to_string(),"retryable":matches!(code,"missing_index"|"missing_component")}})
            }
        };
        result["generation"] =
            if result["ok"] == false && matches!(code, "missing_index" | "incompatible_index") {
                Value::Null
            } else {
                self.generation.clone()
            };
        if req["id"].is_string() || req["id"].is_i64() || req["id"].is_u64() || req["id"].is_null()
        {
            result["id"] = req["id"].clone();
            result["op"] = json!(req["op"].as_str());
        } else {
            result["id"] = Value::Null;
            result["op"] = Value::Null;
        }
        result["version"] = json!(1);
        result["ms"] = json!((start.elapsed().as_secs_f64() * 100000.).round() / 100.);
        result
    }
    fn print(
        &mut self,
        mut req: Value,
        repo: Option<(&Path, Option<&str>)>,
        detail: Option<&str>,
    ) -> Result<()> {
        if let Some(mode) = detail {
            req["detail"] = json!(mode);
        }
        let mut resp = self.response(&req);
        if let Some((root, tc)) = repo.filter(|_| resp["ok"] == true) {
            let snap = Snapshot::open(self.dir)?;
            ensure!(
                snap.info["generation"] == resp["generation"],
                "snapshot changed"
            );
            let root = root.canonicalize()?;
            let tc = writer::toolchain(&root, snap.info["toolchain"] == true, tc)?;
            let files = parse::scan(&root, snap.info["include_deps"] == true, tc.as_deref())?;
            resp["freshness"] = json!(
                if snap.info["source_digest"] == writer::fingerprint(&files)? {
                    "current"
                } else {
                    "stale"
                }
            );
        }
        if self.opts.json {
            println!("{resp}")
        }
        if resp["ok"] != true {
            anyhow::bail!(
                "{}",
                resp["error"]["message"]
                    .as_str()
                    .unwrap_or("request failed")
            )
        }
        if self.opts.json {
            return Ok(());
        }
        if let Some(hits) = resp["hits"].as_array() {
            for h in hits {
                let score = h["score"]
                    .as_f64()
                    .map(|s| format!("{s:8.3}  "))
                    .unwrap_or_default();
                let location = h["file"]
                    .as_str()
                    .map(|path| format!("  {path}:{}", h["line"]))
                    .unwrap_or_default();
                println!(
                    "{score}{}{}{location}",
                    h["name"].as_str().unwrap_or_default(),
                    if h["same_module"] == false {
                        " [private, other module]"
                    } else if h["private"] == true {
                        " [private]"
                    } else {
                        ""
                    },
                );
                if let (Some(_), Some(sig)) = (detail, h["signature"].as_str()) {
                    println!("    {sig}");
                }
            }
        } else {
            println!(
                "{} declarations in {} files · {} · {}",
                resp["declarations"], resp["files"], resp["profile"], resp["freshness"]
            )
        }
        Ok(())
    }
}
fn main() -> Result<()> {
    let mut args = Cli::parse();
    // Keep the on-disk and JSON protocol profile stable.
    let profile = match &mut args.command {
        Command::Index(config) => Some(&mut config.premise_profile),
        Command::Setup {
            premise_profile, ..
        } => Some(premise_profile),
        _ => None,
    };
    if let Some(name) = profile {
        if name == "enhanced" {
            *name = "hpsearch".to_owned();
        }
    }
    ensure!((1..=256).contains(&args.threads), "invalid thread count");
    let opts = Settings {
        dense_backend: args.dense_backend,
        json: args.json,
        threads: args.threads,
        bundle: args.premise_bundle,
        ort: args.ort_lib,
    };
    if !matches!(args.command, Command::Index(_) | Command::PackMathlib(_)) {
        rayon::ThreadPoolBuilder::new()
            .num_threads(opts.threads)
            .build_global()?;
    }
    match args.command {
        Command::Install {
            from, stop_on_eof, ..
        } => enhanced::manage(
            "install",
            from.as_deref(),
            args.offline,
            stop_on_eof,
            args.json,
        ),
        Command::Models { action } => enhanced::manage(
            match action {
                enhanced::Action::List => "list",
                enhanced::Action::Verify => "verify",
            },
            None,
            true,
            false,
            args.json,
        ),
        Command::Uninstall { .. } => enhanced::manage("uninstall", None, true, false, args.json),
        Command::Setup {
            repo,
            premise_profile,
        } => {
            let packs = opts
                .setup(&premise_profile, repo.as_deref())
                .inspect_err(|error| {
                    if opts.json {
                        let failure = json!({"version":1,"op":"setup","ok":false,
                        "error":{"code":"setup_failed","message":format!("{error:#}")}});
                        println!("{failure}");
                    }
                })?;
            let mut report = json!({"version":1,"ok":true,"op":"setup","profile":premise_profile,
                "cli":env!("CARGO_PKG_VERSION"),"mathlib":packs,"enhanced":enhanced::info()});
            if premise_profile == "hpsearch" {
                report["encoder_revision"] = json!(inference::CITE_REVISION);
            }
            println!("{report}");
            Ok(())
        }
        Command::InstallMathlib { pack, sha256 } => {
            let mut v = packs::install(&pack, &sha256)?;
            v["ok"] = json!(true);
            v["op"] = json!("install-mathlib");
            v["version"] = json!(1);
            println!("{v}");
            Ok(())
        }
        Command::Storage {
            reader,
            prune_copies,
        } => {
            let mut report = disk::usage(&reader.index, prune_copies)?;
            report["version"] = json!(1);
            report["ok"] = json!(true);
            report["op"] = json!("storage");
            println!("{report}");
            Ok(())
        }
        Command::Index(config) => writer::run(config, &opts),
        Command::PackMathlib(config) => pack_build::run(config, &opts),
        Command::Serve(r) => protocol::serve(
            shared_reader::Transport::new(Reader::new(&r, &opts), false)?,
            false,
        ),
        Command::Mcp {
            reader: r,
            share_reader,
        } => protocol::serve(
            shared_reader::Transport::new(Reader::new(&r, &opts), share_reader)?,
            true,
        ),
        Command::Status {
            reader,
            repo,
            toolchain,
        } => Reader::new(&reader, &opts).print(
            json!({"op":"health"}),
            repo.as_deref().map(|r| (r, toolchain.as_deref())),
            None,
        ),
        Command::Lookup {
            reader,
            name,
            exclude_private,
            detail,
        } => Reader::new(&reader, &opts).print(
            json!({"op":"lookup","name":name,"exclude_private":exclude_private}),
            None,
            Some(&detail),
        ),
        Command::Search {
            reader,
            query,
            k,
            exclude_private,
            detail,
        } => {
            let mut session = Reader::new(&reader, &opts);
            let mut search = |q: String| {
                session.print(
                    json!({"op":"search","query":q,"k":k,"exclude_private":exclude_private}),
                    None,
                    detail.as_deref(),
                )
            };
            if let Some(q) = query {
                return search(q);
            }
            for line in io::stdin().lock().lines() {
                let q = line?;
                if !q.trim().is_empty() {
                    search(q)?;
                    io::stdout().flush()?
                }
            }
            Ok(())
        }
        Command::Premises {
            reader,
            state,
            state_file,
            file,
            line,
            thm,
            exclude_private,
            detail,
            k,
        } => {
            let state = match state_file.as_deref() {
                None => state.context("missing state")?,
                Some("-") => io::read_to_string(io::stdin())?,
                Some(path) => std::fs::read_to_string(path)?,
            };
            Reader::new(&reader, &opts).print(
                json!({"op":"premises","state":state,"k":k,"file":file,"line":line,"thm":thm,"exclude_private":exclude_private}),
                None, detail.as_deref(),
            )
        }
    }
}
