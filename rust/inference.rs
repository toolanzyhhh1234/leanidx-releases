//! CPU inference for the pinned hpsearch and printed-feature rankers.
//! Use explicit host paths or the verified, pinned Enhanced installation.
//! Snapshot paths are never used to discover libraries or weights.

#[path = "trees.rs"]
mod trees;

use _native::symbolic;
use anyhow::{anyhow, bail, ensure, Context, Result};
use ort::{
    execution_providers::CPUExecutionProvider,
    session::{builder::PrepackedWeights, Session},
    value::Tensor,
};
use rayon::prelude::*;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use tokenizers::{Tokenizer, TruncationDirection, TruncationParams};

const DOC: &str = "document.onnx";
const STATE: &str = "state.onnx";
const TOKENIZER: &str = "tokenizer.json";
pub(crate) const TOKEN_SHA: &str =
    "6c8aaa9a542084f2457eab775d4eeb51f92a70c0fd9de28d5edb0ddec3c08d30";
pub(crate) const CITE_REVISION: &str = "afdd9683ab7bf64360b0ba82671e73221c3d4e66";
pub(crate) const DOC_SHA: &str = "19c9938e93cca27d3ae3d8a27bed3f1e708f0586eef58f7fd80a97074ca104f8";
pub(crate) const STATE_SHA: &str =
    "4035acfb5d23c353c4fbf369b266b8b5daddfbeb2f86428da68b1b06d48731df";
pub(crate) const RANKER_SHA: &str =
    "c99c7d61f7b8d335b2e2a2ff086a641d27afaa282bab0533e6b3c36496ce7060";
const RECIPE: &str = "hpsearch-cite-afdd968-v1:cls:256:right:pad50283:single";
pub(crate) const CITE_IDENTITY: [&str; 4] = [RECIPE, DOC_SHA, STATE_SHA, TOKEN_SHA];
const DIM: usize = 256;
const SHORTLIST: usize = 40;

struct Profile {
    file: &'static str,
    sha: &'static str,
    width: usize,
    dense: bool,
}
fn profile(name: &str) -> Result<Profile> {
    let (file, sha, width, dense) = match name {
        "hpsearch" => ("cite.txt", RANKER_SHA, 29, true),
        "hpsearch-bag" | "hpsearch-both" | "hpsearch-unified" => {
            bail!("profile unavailable for Cite, rebuild with hpsearch or sparse-both")
        }
        "sparse-bag" => (
            "A_bag.txt",
            "122eba9f141e6be87e95d952332fe3d225c2a9d4e2b07659d8da935a16ed2123",
            34,
            false,
        ),
        symbolic::PROFILE => ("A_both.txt", symbolic::SHA, symbolic::WIDTH, false),
        _ => bail!("unknown premise profile"),
    };
    Ok(Profile {
        file,
        sha,
        width,
        dense,
    })
}

// Never follow a symlink or block opening a FIFO. Bound reads even if
// a file changes after the initial stat. Hash the same bytes passed to ORT.
fn bundle_file(dir: &Path, file: &str, limit: u64) -> Result<Vec<u8>> {
    let src = crate::engine::file(&dir.join(file))
        .with_context(|| format!("cannot read premise bundle file {file}"))?;
    let size = src.metadata()?.len();
    ensure!(size > 0 && size <= limit, "invalid bundle file {file}");
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size as usize)?;
    src.take(size + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 == size, "bundle file changed: {file}");
    Ok(bytes)
}

fn verified(dir: &Path, file: &str, expected: &str) -> Result<Vec<u8>> {
    let limit = if matches!(file, DOC | STATE) {
        256 << 20
    } else {
        32 << 20
    };
    let bytes = bundle_file(dir, file, limit)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == expected,
        "incompatible bundle file {file}"
    );
    Ok(bytes)
}

// This module is linked only into the standalone native executable. ort uses
// LoadLibraryExW with default flags. Constrain dependency resolution before
// the first load, including delay loads for the remainder of the process.
#[cfg(all(windows, target_arch = "x86_64"))]
#[allow(unsafe_code)]
fn restrict_runtime_search(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        AddDllDirectory, SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LOAD_LIBRARY_SEARCH_USER_DIRS,
    };
    let parent = path.parent().context("missing ONNX Runtime directory")?;
    ensure!(parent.is_absolute(), "expected absolute runtime directory");
    let wide: Vec<_> = parent.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: The canonical directory is NUL-terminated and live throughout
    // the call. INIT selects a single trusted runtime for this process.
    unsafe {
        if SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_USER_DIRS)
            == 0
        {
            return Err(std::io::Error::last_os_error()).context("restrict DLL search path");
        }
        if AddDllDirectory(wide.as_ptr()).is_null() {
            return Err(std::io::Error::last_os_error())
                .context("register trusted ONNX Runtime directory");
        }
    }
    Ok(())
}

fn init_runtime(lib: &Path) -> Result<()> {
    // ort uses a process-global runtime. Pin it before constructing any
    // sessions, ignoring environment and workspace library search paths.
    static INIT: OnceLock<(PathBuf, Result<(), String>)> = OnceLock::new();
    ensure!(
        lib.is_absolute() && lib.is_file(),
        "expected an absolute --ort-lib path to ONNX Runtime"
    );
    let path = lib.canonicalize()?;
    let name = path.to_str().context("ONNX Runtime path must be UTF-8")?;
    let (actual, status) = INIT.get_or_init(|| {
        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Err(error) = restrict_runtime_search(&path) {
            return (path.clone(), Err(format!("{error:#}")));
        }
        // The dynamic loader in ort can panic for a malformed runtime or
        // unsupported ABI. Keep a failure sticky to prevent path fallback.
        let result = std::panic::catch_unwind(|| ort::init_from(name).commit())
            .map_err(|_| "cannot load ONNX Runtime 1.22 or newer".to_owned())
            .and_then(|r| match r {
                Ok(true) => Ok(()),
                Ok(false) => Err("ONNX Runtime was initialized outside leanidx".to_owned()),
                Err(e) => Err(e.to_string()),
            });
        (path.clone(), result)
    });
    ensure!(actual == &path, "ONNX Runtime path changed");
    status.clone().map_err(anyhow::Error::msg)
}

fn tokenizer(bundle: &Path) -> Result<Tokenizer> {
    let data = verified(bundle, TOKENIZER, TOKEN_SHA)?;
    let mut tok = Tokenizer::from_bytes(data).map_err(|e| anyhow!("tokenizer: {e}"))?;
    tok.with_padding(None);
    Ok(tok)
}

fn truncation(tok: &mut Tokenizer, state: bool) -> Result<()> {
    let (max_length, direction) = if state {
        (384, TruncationDirection::Left)
    } else {
        (256, TruncationDirection::Right)
    };
    tok.with_truncation(Some(TruncationParams {
        max_length,
        direction,
        ..Default::default()
    }))
    .map_err(|e| anyhow!("tokenizer truncation: {e}"))?;
    Ok(())
}

fn create_session(data: &[u8], weights: &PrepackedWeights) -> Result<Session> {
    let cpu = CPUExecutionProvider::default()
        .with_arena_allocator(true)
        .build()
        .error_on_failure();
    Ok(Session::builder()?
        .with_execution_providers([cpu])?
        .with_intra_threads(1)?
        .with_prepacked_weights(weights)?
        .commit_from_memory(data)?)
}

fn encode(session: &mut Session, tok: &Tokenizer, text: &str, output: &mut [f32]) -> Result<()> {
    // Dynamic int8 scales depend on batch companions. Run exactly one
    // document at a time, with no padding and a full attention mask.
    let tokens = tok
        .encode(text, true)
        .map_err(|e| anyhow!("tokenization: {e}"))?;
    let n = tokens.len();
    ensure!((1..=384).contains(&n), "invalid encoded length");
    let ids: Vec<i64> = tokens.get_ids().iter().copied().map(i64::from).collect();
    let ids = Tensor::from_array(([1, n], ids))?;
    let mask = Tensor::from_array(([1, n], vec![1i64; n]))?;
    let results = session.run(ort::inputs!["input_ids" => ids,"attention_mask" => mask])?;
    ensure!(results.len() == 1, "unexpected encoder output count");
    let (shape, values) = results[0].try_extract_tensor::<f32>()?;
    ensure!(
        shape.len() == 3
            && shape[0] == 1
            && shape[1] == 1
            && shape[2] == DIM as i64
            && values.len() == DIM,
        "incorrect hpsearch output shape"
    );
    let vector = &values[..DIM];
    // Match NumPy's float32 pairwise reduction (two 128-element blocks).
    let mut norm = 0f32;
    for block in vector.chunks_exact(128) {
        let mut sums = [0f32; 8];
        for row in block.chunks_exact(8) {
            for i in 0..8 {
                sums[i] += row[i] * row[i];
            }
        }
        norm += ((sums[0] + sums[1]) + (sums[2] + sums[3]))
            + ((sums[4] + sums[5]) + (sums[6] + sums[7]));
    }
    let norm = norm.sqrt();
    ensure!(norm.is_finite() && norm > 0., "invalid hpsearch vector");
    for (x, y) in output.iter_mut().zip(vector) {
        *x = *y / norm;
    }
    Ok(())
}

// Only a dense watcher retains the document bytes it already verified.
// An initial build may consume them directly for its whole worker pool.
// Otherwise one session can be prepared during watcher setup and idle time.
#[derive(Default)]
enum DocumentInit {
    #[default]
    Lazy,
    Verified(Vec<u8>),
    Starting(std::thread::JoinHandle<Result<Session>>),
}

impl DocumentInit {
    fn start(&mut self) {
        let Self::Verified(bytes) = self else {
            return;
        };
        let bytes = std::mem::take(bytes);
        // If the OS cannot supply a thread, use the ordinary checked path
        // on demand. A worker never owns a snapshot or a writer lock.
        *self = std::thread::Builder::new()
            .name("leanidx-document".into())
            .spawn(move || create_session(&bytes, &PrepackedWeights::new()))
            .map(Self::Starting)
            .unwrap_or_default();
    }
}

struct Dense {
    init: DocumentInit,
    tokenizer: Tokenizer,
    files: Vec<String>,
    dir: PathBuf,
    docs: Vec<Session>,
    query: Option<Session>,
    threads: usize,
}

impl Drop for Dense {
    fn drop(&mut self) {
        // Stop-on-EOF and failed publications must not leave ORT constructing
        // a session while the executable is shutting down.
        if let DocumentInit::Starting(task) = std::mem::take(&mut self.init) {
            let _ = task.join();
        }
    }
}

pub struct Models {
    rankers: Vec<(String, Vec<u8>)>,
    first: trees::Forest,
    second: Option<trees::Forest>,
    dense: Option<Dense>,
}

impl Models {
    pub fn load(
        name: &str,
        bundle: &Path,
        ort_lib: Option<&Path>,
        threads: usize,
        prepare_documents: bool,
    ) -> Result<Self> {
        let spec = profile(name)?;
        // A dense bundle is a host-provided trust root. Its manifest binds
        // the two ONNX exports, which can differ between quantization runs.
        ensure!(
            !spec.dense || bundle.is_absolute(),
            "expected an absolute --premise-bundle path for hpsearch"
        );
        let root = bundle.canonicalize()?;
        let bundle = root.as_path();
        let manifest: Value =
            serde_json::from_slice(&bundle_file(bundle, "manifest.json", 1 << 20)?)?;
        ensure!(
            manifest["schema"] == "leanidx-hpsearch-cite-afdd968-v1"
                || (!spec.dense && manifest["schema"] == "leanidx-hpsearch-902320a-v1"),
            "incompatible premise bundle schema, use the Cite beta bundle"
        );
        let files = &manifest["sha256"];
        ensure!(
            files[spec.file] == spec.sha,
            "incompatible first-stage ranker"
        );
        let data = verified(bundle, spec.file, spec.sha)?;
        let first = trees::Forest::read(&data, spec.width)?;
        let rankers = vec![("premise".into(), data)];
        let dense = if spec.dense {
            // The manifest alone cannot authorize a different export or a mixed pair.
            ensure!(
                manifest["revision"] == CITE_REVISION,
                "expected the pinned Cite revision"
            );
            for (key, expected) in [(DOC, DOC_SHA), (STATE, STATE_SHA), (TOKENIZER, TOKEN_SHA)] {
                ensure!(
                    files[key] == expected,
                    "incompatible Cite bundle file {key}"
                );
            }
            let ids = CITE_IDENTITY.map(str::to_owned).to_vec();
            // Check the query export first so the two models never have to
            // be resident as raw buffers at the same time.
            verified(bundle, STATE, &ids[2])?;
            let init = if prepare_documents {
                DocumentInit::Verified(verified(bundle, DOC, &ids[1])?)
            } else {
                verified(bundle, DOC, &ids[1])?;
                DocumentInit::Lazy
            };
            let tokenizer = tokenizer(bundle)?;
            init_runtime(ort_lib.context("supply --ort-lib for hpsearch")?)?;
            Some(Dense {
                init,
                tokenizer,
                files: ids,
                dir: bundle.to_path_buf(),
                docs: vec![],
                query: None,
                threads: threads.clamp(1, 4),
            })
        } else {
            None
        };
        Ok(Self {
            rankers,
            first,
            second: None,
            dense,
        })
    }

    pub fn from_sparse(name: &str, data: Vec<u8>) -> Result<Self> {
        let spec = profile(name)?;
        ensure!(
            !spec.dense && format!("{:x}", Sha256::digest(&data)) == spec.sha,
            "incompatible sparse ranker"
        );
        Ok(Self {
            first: trees::Forest::read(&data, spec.width)?,
            rankers: vec![("premise".into(), data)],
            second: None,
            dense: None,
        })
    }

    pub fn rankers(&self) -> &[(String, Vec<u8>)] {
        &self.rankers
    }

    // Only writers need the original snapshot members after validation.
    pub fn take_rankers(&mut self) -> Vec<(String, Vec<u8>)> {
        std::mem::take(&mut self.rankers)
    }

    pub fn threads(&self) -> usize {
        self.dense.as_ref().map_or(1, |d| d.threads)
    }

    pub fn identity(&self) -> Vec<String> {
        self.dense
            .as_ref()
            .map_or_else(Vec::new, |d| d.files.clone())
    }

    pub fn prepare_documents(&mut self) {
        if let Some(dense) = &mut self.dense {
            dense.init.start();
        }
    }

    pub fn documents(&mut self, texts: &[String]) -> Result<Vec<f32>> {
        let d = self.dense.as_mut().context("no document encoder")?;
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        truncation(&mut d.tokenizer, false)?;
        // ort requires exclusive access to each session. Reuse workers
        // across shards, amortizing model startup on full builds. Avoid
        // starting several sessions for a tiny edit.
        let workers = texts.len().div_ceil(32).min(d.threads);
        let initial = match std::mem::take(&mut d.init) {
            DocumentInit::Starting(task) => {
                let session = task
                    .join()
                    .map_err(|_| anyhow!("document encoder worker stopped"))??;
                d.docs.push(session);
                None
            }
            DocumentInit::Verified(bytes) => Some(bytes),
            DocumentInit::Lazy => None,
        };
        if d.docs.len() < workers {
            let bytes = match initial {
                Some(bytes) => bytes,
                None => verified(&d.dir, DOC, &d.files[1])?,
            };
            let weights = PrepackedWeights::new();
            while d.docs.len() < workers {
                d.docs.push(create_session(&bytes, &weights)?);
            }
        }
        let mut result = vec![0f32; texts.len().checked_mul(DIM).context("too many documents")?];
        let tok = &d.tokenizer;
        let batch = |session: &mut Session, inputs: &[String], out: &mut [f32]| -> Result<()> {
            for (text, row) in inputs.iter().zip(out.chunks_exact_mut(DIM)) {
                encode(session, tok, text, row)?;
            }
            Ok(())
        };
        if workers == 1 {
            batch(&mut d.docs[0], texts, &mut result)?;
        } else {
            // Take a small block at a time so a shard containing many long
            // declarations cannot leave the remaining workers idle.
            let block = (texts.len() / (4 * workers)).clamp(1, 32);
            let jobs = Mutex::new(texts.chunks(block).zip(result.chunks_mut(block * DIM)));
            d.docs[..workers]
                .par_iter_mut()
                .try_for_each(|session| -> Result<()> {
                    loop {
                        let job = jobs
                            .lock()
                            .map_err(|_| anyhow!("encoder worker stopped"))?
                            .next();
                        let Some((inputs, out)) = job else {
                            return Ok(());
                        };
                        batch(session, inputs, out)?;
                    }
                })?;
        }
        Ok(result)
    }

    pub fn release_workers(&mut self) {
        if let Some(d) = &mut self.dense {
            d.docs.truncate(1);
        }
    }

    pub fn state(&mut self, text: &str) -> Result<Vec<f32>> {
        let d = self.dense.as_mut().context("no state encoder")?;
        truncation(&mut d.tokenizer, true)?;
        if d.query.is_none() {
            let bytes = verified(&d.dir, STATE, &d.files[2])?;
            d.query = Some(create_session(&bytes, &PrepackedWeights::new())?);
        }
        let mut out = vec![0f32; DIM];
        encode(
            d.query.as_mut().context("missing state session")?,
            &d.tokenizer,
            text,
            &mut out,
        )?;
        Ok(out)
    }

    pub fn rank(
        &mut self,
        features: &[Vec<f32>],
        bonus: &[f64],
        k: usize,
    ) -> Result<Vec<(usize, f64)>> {
        ensure!(
            features.len() == bonus.len(),
            "package bonus lengths differ"
        );
        let mut adjusted = Vec::with_capacity(features.len());
        for (row, &adjustment) in features.iter().zip(bonus) {
            let value = self.first.score(row)? + adjustment;
            ensure!(value.is_finite(), "invalid adjusted score");
            adjusted.push(value);
        }
        let limit = if self.second.is_some() { SHORTLIST } else { k };
        let mut scores: Vec<_> = crate::retrieve::argsort(&adjusted)
            .into_iter()
            .take(limit)
            .map(|i| (i, adjusted[i]))
            .collect();
        if let (Some(second), Some(&(_, best))) = (&self.second, scores.first()) {
            // Even k=1 uses the entire research shortlist. Resolve equal
            // logits in the first stage's order and never apply bonus twice.
            for (i, (id, score)) in scores.iter_mut().enumerate() {
                let mut row = [0f32; 47];
                row[..45].copy_from_slice(&features[*id]);
                row[45] = (i + 1) as f32;
                row[46] = (best - *score) as f32;
                *score = second.score(&row)?;
            }
            scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        }
        scores.truncate(k);
        Ok(scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn stump(width: usize, feature: usize, cut: f32) -> trees::Forest {
        let model = format!("tree\nnum_class=1\nnum_tree_per_iteration=1\nmax_feature_idx={}\nTree=0\nnum_leaves=2\nnum_cat=0\nsplit_feature={feature}\nthreshold={cut}\ndecision_type=2\nleft_child=-1\nright_child=-2\nleaf_value=0 1\nend of trees\n",width-1);
        trees::Forest::read(model.as_bytes(), width).unwrap()
    }

    #[test]
    fn unified_reranks_the_entire_shortlist_and_preserves_ties() {
        let mut model = Models {
            rankers: vec![],
            dense: None,
            first: stump(45, 0, 0.),
            second: Some(stump(47, 45, 39.)),
        };
        let x = vec![vec![0.; 45]; 45];
        let b: Vec<_> = (0..45).map(f64::from).collect();
        // Rank forty becomes first, with no second application of the package bonus.
        assert_eq!(model.rank(&x, &b, 1).unwrap(), vec![(5, 1.)]);
        let top = model.rank(&x, &b, 100).unwrap();
        assert_eq!(top.len(), 40);
        assert_eq!(&top[1..3], &[(44, 0.), (43, 0.)]);
        model.second = Some(stump(47, 46, 1.5));
        assert_eq!(model.rank(&x, &b, 1).unwrap(), vec![(42, 1.)]);
        assert!(model.rank(&x, &[], 1).is_err());
        assert!(model.rank(&x, &[f64::NAN; 45], 1).is_err());
        assert!(model.rank(&[], &[], 1).unwrap().is_empty());
        model.second = None;
        assert_eq!(model.rank(&x, &b, 1).unwrap(), vec![(44, 44.)]);
    }

    #[test]
    fn repeated_preparation_keeps_the_same_task() {
        let mut init = DocumentInit::Lazy;
        init.start();
        assert!(matches!(init, DocumentInit::Lazy));
        init = DocumentInit::Starting(std::thread::spawn(|| Err(anyhow!("test failure"))));
        init.start();
        let DocumentInit::Starting(task) = init else {
            panic!("lost encoder initialization");
        };
        assert_eq!(
            task.join().unwrap().err().unwrap().to_string(),
            "test failure"
        );
    }

    #[test]
    fn document_startup_reuses_one_session_and_matches_lazy_encoding() -> Result<()> {
        let (Some(bundle), Some(lib)) = (
            std::env::var_os("LEANIDX_TEST_BUNDLE"),
            std::env::var_os("LEANIDX_ORT_LIB"),
        ) else {
            return Ok(());
        };
        let load = |prepare| {
            Models::load(
                "hpsearch",
                Path::new(&bundle),
                Some(Path::new(&lib)),
                2,
                prepare,
            )
        };
        let texts = vec![String::from("theorem a : True")];
        let expected = load(false)?.documents(&texts)?;
        let mut watcher = load(true)?;
        assert!(watcher.documents(&[])?.is_empty());
        assert!(matches!(
            watcher.dense.as_ref().unwrap().init,
            DocumentInit::Verified(_)
        ));
        watcher.prepare_documents();
        watcher.prepare_documents();
        assert!(matches!(
            watcher.dense.as_ref().unwrap().init,
            DocumentInit::Starting(_)
        ));
        assert_eq!(watcher.documents(&texts)?, expected);
        watcher.prepare_documents();
        assert_eq!(watcher.documents(&texts)?, expected);
        assert_eq!(watcher.dense.as_ref().unwrap().docs.len(), 1);
        drop(watcher);

        // A new index consumes the verified bytes directly for its worker pool.
        let mut build = load(true)?;
        assert_eq!(
            build.documents(&vec![texts[0].clone(); 33])?,
            expected.repeat(33)
        );
        build.prepare_documents();
        assert!(matches!(
            build.dense.as_ref().unwrap().init,
            DocumentInit::Lazy
        ));
        assert_eq!(build.dense.as_ref().unwrap().docs.len(), 2);
        build.release_workers();
        assert_eq!(build.dense.as_ref().unwrap().docs.len(), 1);
        Ok(())
    }

    #[test]
    fn bundled_ranker_matches_pinned_profile() {
        let mut model = Models::from_sparse(symbolic::PROFILE, symbolic::WEIGHTS.to_vec()).unwrap();
        let row = vec![0.0; symbolic::WIDTH];
        assert_eq!(model.rank(&[row], &[0.0], 1).unwrap().len(), 1);
    }

    #[test]
    fn never_discover_runtime_or_rankers_in_a_project() {
        assert!(init_runtime(Path::new("libonnxruntime.so")).is_err());
        let error = Models::load("hpsearch", Path::new("."), None, 1, false)
            .err()
            .unwrap();
        assert!(error.to_string().contains("absolute --premise-bundle"));
        assert!(profile("../hpsearch").is_err());
        assert!(Models::from_sparse("sparse-both", b"untrusted ranker".to_vec()).is_err());
        assert!(Models::from_sparse("hpsearch", vec![]).is_err());
        assert!(profile("hpsearch").unwrap().dense);
        for old in ["hpsearch-bag", "hpsearch-both", "hpsearch-unified"] {
            assert!(profile(old).is_err());
        }
        assert!(!profile("sparse-both").unwrap().dense);
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cite.txt"), b"untrusted ranker").unwrap();
        assert!(verified(dir.path(), "cite.txt", RANKER_SHA).is_err());
        assert!(bundle_file(dir.path(), "cite.txt", 2).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                dir.path().join("cite.txt"),
                dir.path().join("manifest.json"),
            )
            .unwrap();
            assert!(bundle_file(dir.path(), "manifest.json", 1024).is_err());
        }
    }
}
