//! Opt-in Enhanced installation. Only this command may contact the network.
//! Neither workspace files nor index metadata can choose a download or library.
use crate::{engine, inference, packs};
use anyhow::{bail, ensure, Context, Result};
use clap::ValueEnum;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const MODEL: Artifact = Artifact {
    url: "https://huggingface.co/toolazyhhh123/leanidx-enhanced/resolve/afa94cb215400f59e878615f31c704156f17b0e4/leanidx-enhanced-v1.zip",
    bytes: 120841717, sha: "2e388ebf2eef7df8b174bf44b0195c4800e51c8c63641194a91c2a5b8f9044e0",
};
// Also pin the metadata and notices from the immutable MODEL archive. Discovery
// can check an existing installation without starting the runtime or using Python.
#[rustfmt::skip]
const FILES: &[(&str, &str)] = &[
    ("manifest.json", "c8ad692e7a9bab389cf24252689c43f10743cb9bf99698aaed5fc73c46b3973e"),
    ("document.onnx", inference::DOC_SHA),
    ("state.onnx", inference::STATE_SHA),
    ("cite.txt", inference::RANKER_SHA),
    ("tokenizer.json", inference::TOKEN_SHA),
    ("README.md", "393abcb7014e85eaa40950972085d98372bb1cfce1cd91a4721895af50c130e2"),
    ("LICENSE", "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30"),
    ("NOTICE", "721e0ea7f62a7b8bef5b9edf14a1f8878532d66e98a6afc4850aa93eb1f2d58b"),
    ("TRAINING-NOTICES.txt", "9c4c3d90e191ad58abf30a1623df34b5663380487babbf882660e2dfb5e6afa7"),
];
const BUSY: &str = "Cannot remove Enhanced. Close active Enhanced sessions (VS Code, MCP, servers and index watchers) and retry";
const RELEASE: &str = "enhanced-v1-ort-1.32.0";

#[derive(Clone, ValueEnum)]
pub enum Model {
    Enhanced,
}
#[derive(Clone, ValueEnum)]
pub enum Action {
    List,
    Verify,
}

#[derive(Deserialize)]
struct Artifact<'a> {
    url: &'a str,
    bytes: u64,
    sha: &'a str,
}
impl Artifact<'_> {
    fn name(&self) -> &str {
        self.url.rsplit('/').next().unwrap()
    }
}
#[derive(Deserialize)]
struct Member {
    bytes: u64,
    sha256: String,
}
#[derive(Deserialize)]
struct Runtime<'a> {
    #[serde(flatten, borrow)]
    archive: Artifact<'a>,
    library: String,
    members: BTreeMap<String, Member>,
}

fn platform() -> Result<&'static str> {
    match (std::env::consts::OS,std::env::consts::ARCH) {
        ("windows","x86_64") => Ok("win32-x64"),
        ("linux","x86_64") if cfg!(target_env="gnu") => Ok("linux-x64"),
        ("macos","aarch64") => Ok("darwin-arm64"),
        _ => bail!("no automatic Enhanced runtime for this platform, supply --premise-bundle and --ort-lib"),
    }
}

struct Install {
    root: PathBuf,
    dir: PathBuf,
    rt: Runtime<'static>,
}
impl Install {
    fn new() -> Result<Self> {
        let target = platform()?;
        let mut runtimes: BTreeMap<&str, Runtime> =
            serde_json::from_str(include_str!("runtimes.json"))?;
        let rt = runtimes.remove(target).context("missing runtime pin")?;
        let root = engine::cache_path()?.with_file_name("models");
        ensure!(
            root.is_absolute(),
            "Enhanced requires an absolute cache path"
        );
        Ok(Self {
            dir: root.join(format!("{RELEASE}-{target}")),
            root,
            rt,
        })
    }
    // Separate from the installer mutex: multiple readers and offline
    // verification may coexist. Never replace or unlink the lease file.
    fn lease(&self, exclusive: bool) -> Result<File> {
        engine::private(&self.root)?;
        let mut opts = File::options();
        opts.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Allow other leases, but not replacement or reparse traversal.
            opts.share_mode(3).custom_flags(0x0020_0000);
        }
        let f = opts.open(self.root.join(".enhanced.lock"))?;
        ensure!(f.metadata()?.is_file(), "unsafe Enhanced lock");
        if exclusive {
            fs2::FileExt::try_lock_exclusive(&f).context(BUSY)?;
        } else {
            fs2::FileExt::try_lock_shared(&f)
                .context("Enhanced removal in progress. Retry shortly")?;
        }
        Ok(f)
    }
    fn info(&self) -> Value {
        let present = self.dir.symlink_metadata().is_ok();
        if present {
            if let Err(error) = self.check_files(&self.dir) {
                let mut info = self.report(false, true);
                info["problem"] = json!(format!("{error:#}"));
                return info;
            }
        }
        self.report(present, false)
    }
    fn report(&self, installed: bool, damaged: bool) -> Value {
        json!({"installed":installed,"damaged":damaged,"directory":self.dir,"runtime":"1.32.0",
               "model_file":MODEL.name(),"runtime_file":self.rt.archive.name(),
               "bytes":MODEL.bytes+self.rt.archive.bytes})
    }
    fn paths(&self, dir: &Path) -> Result<(PathBuf, PathBuf, Vec<File>)> {
        engine::private(&self.root)?;
        engine::private(dir)?;
        let model = dir.join("model");
        let runtime = dir.join("runtime");
        engine::private(&model)?;
        engine::private(&runtime)?;
        // Never trust a cached shared library (or a sibling DLL) on name alone.
        for entry in fs::read_dir(&runtime)? {
            let entry = entry?;
            ensure!(
                self.rt
                    .members
                    .keys()
                    .any(|n| entry.file_name() == filename(n)),
                "Unexpected file {}. Move it outside the runtime folder and retry",
                entry.path().display()
            );
        }
        let mut guards = Vec::new();
        for (name, pin) in &self.rt.members {
            let path = runtime.join(filename(name));
            let mut f = runtime_file(&path).with_context(|| format!("open {}", path.display()))?;
            let mut digest = Sha256::new();
            ensure!(
                io::copy(&mut (&mut f).take(pin.bytes + 1), &mut digest)? == pin.bytes
                    && format!("{:x}", digest.finalize()) == pin.sha256,
                "corrupt runtime file {name}"
            );
            guards.push(f);
        }
        Ok((model, runtime.join(&self.rt.library), guards))
    }
    fn check_files(&self, dir: &Path) -> Result<(PathBuf, PathBuf, Vec<File>)> {
        let (bundle, lib, guards) = self.paths(dir)?;
        for &(name, sha) in FILES {
            let file = engine::file(&bundle.join(name))?;
            let mut digest = Sha256::new();
            ensure!(
                io::copy(&mut file.take((128 << 20) + 1), &mut digest)? <= 128 << 20
                    && format!("{:x}", digest.finalize()) == sha,
                "corrupt model file {name}"
            );
        }
        Ok((bundle, lib, guards))
    }
    fn verify(&self, dir: &Path) -> Result<()> {
        let (bundle, lib, _guards) = self.check_files(dir)?;
        // A child releases the DLL before the atomic rename on Windows.
        let probe = Command::new(std::env::current_exe()?)
            .args([
                "setup",
                "--offline",
                "--json",
                "--premise-profile",
                "hpsearch",
                "--premise-bundle",
            ])
            .arg(bundle)
            .arg("--ort-lib")
            .arg(lib)
            .stdin(Stdio::null())
            .output()?;
        let report: Value = serde_json::from_slice(&probe.stdout).unwrap_or_default();
        ensure!(
            probe.status.success()
                && report["ok"] == true
                && report["encoder_revision"] == crate::inference::CITE_REVISION,
            "Enhanced test failed: {}",
            report["error"]["message"]
                .as_str()
                .unwrap_or("check the host's ONNX Runtime dependencies")
        );
        Ok(())
    }
}

// Hash the actual open file. Deny writes and replacement from verification
// until the probe child exits or the managed reader process terminates.
fn runtime_file(path: &Path) -> Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        let f = File::options()
            .read(true)
            .share_mode(1)
            .custom_flags(0x0020_0000)
            .open(path)?;
        let meta = f.metadata()?;
        ensure!(
            meta.is_file() && meta.file_attributes() & 0x400 == 0,
            "unsafe runtime file"
        );
        Ok(f)
    }
    #[cfg(not(windows))]
    engine::file(path)
}

pub fn info() -> Option<Value> {
    Install::new().ok().map(|i| i.info())
}
pub fn present() -> bool {
    Install::new().is_ok_and(|i| i.dir.is_dir())
}

pub fn paths() -> Result<(PathBuf, PathBuf)> {
    // ort::init_from retains the dynamic library process-wide, even after
    // dropping Models or changing index generations. Match that lifetime.
    static READER: std::sync::OnceLock<(File, Vec<File>)> = std::sync::OnceLock::new();
    let i = Install::new()?;
    ensure!(i.dir.is_dir(), "Enhanced unavailable. Run leanidx install enhanced or specify --premise-bundle and --ort-lib");
    let lease = i.lease(false)?;
    let (model, lib, guards) = i.paths(&i.dir).context("Enhanced unavailable. Run leanidx install enhanced or specify --premise-bundle and --ort-lib")?;
    let _ = READER.set((lease, guards));
    Ok((model, lib))
}

fn filename(name: &str) -> &str {
    name.rsplit('/').next().unwrap()
}

fn allowed(url: &str) -> bool {
    let Ok(uri) = url.parse::<ureq::http::Uri>() else {
        return false;
    };
    if uri.scheme_str() != Some("https") || url.contains(['#', '\\']) {
        return false;
    }
    let Some(host) = uri.host() else { return false };
    if uri.authority().is_none_or(|a| a.as_str() != host) {
        return false;
    }
    matches!(
        host,
        "huggingface.co"
            | "cdn-lfs.huggingface.co"
            | "cdn-lfs.hf.co"
            | "cas-bridge.xethub.hf.co"
            | "files.pythonhosted.org"
    ) || host
        .strip_suffix(".aws.cdn.hf.co")
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn remote(artifact: &Artifact) -> Result<Box<dyn Read>> {
    use ureq::tls::{RootCerts, TlsConfig};
    // Use the portable ring provider for the Windows GNU and Linux
    // cross-builds. The model and runtime also have independent SHA-256 pins.
    #[allow(deprecated)]
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(rustls::crypto::ring::default_provider().into())
        .build();
    let agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(900)))
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(40)))
        .build()
        .new_agent();
    let mut url = artifact.url.to_owned();
    for _ in 0..5 {
        ensure!(allowed(&url), "unexpected download redirect");
        let response = agent.get(&url).call().map_err(|_| {
            anyhow::anyhow!(
                "HTTPS download failed for {}. Check the connection or use --from",
                artifact.name()
            )
        })?;
        if response.status().is_redirection() {
            url = response
                .headers()
                .get("Location")
                .context("missing redirect")?
                .to_str()?
                .into();
            continue;
        }
        ensure!(response.status() == 200, "unexpected download response");
        return Ok(Box::new(response.into_body().into_reader()));
    }
    bail!("too many download redirects")
}

static CANCEL: AtomicBool = AtomicBool::new(false);
fn active() -> Result<()> {
    ensure!(!CANCEL.load(Ordering::Relaxed), "installation cancelled");
    Ok(())
}

fn fetch(a: &Artifact, local: Option<&Path>, stage: &Path) -> Result<PathBuf> {
    active()?;
    let path = stage.join(a.name());
    let mut src: Box<dyn Read> = match local {
        Some(base) => Box::new(
            engine::file(&base.join(a.name())).with_context(|| format!("expected {}", a.name()))?,
        ),
        None => remote(a)?,
    };
    let mut out = File::create_new(&path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    let mut total = 0;
    let mut percent = 0;
    loop {
        active()?;
        let n = src.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(total <= a.bytes, "oversized {}", a.name());
        out.write_all(&buffer[..n])?;
        digest.update(&buffer[..n]);
        let p = total * 100 / a.bytes;
        if p > percent {
            eprintln!("{} {p}%", a.name());
            percent = p;
        }
    }
    ensure!(
        total == a.bytes && format!("{:x}", digest.finalize()) == a.sha,
        "incorrect length or SHA-256 for {}",
        a.name()
    );
    Ok(path)
}

// Both input archives have already matched their full, compiled-in digests.
// Never use a path, link or permissions supplied by a ZIP entry as output.
fn extract(path: &Path, dir: &Path, entries: &[&str]) -> Result<()> {
    packs::private_dir(dir)?;
    let mut archive = zip::ZipArchive::new(BufReader::new(engine::file(path)?))?;
    for name in entries {
        active()?;
        let mut src = archive.by_name(name)?;
        let size = src.size();
        ensure!(src.is_file() && size <= 128 << 20, "invalid member {name}");
        let mut out = File::create_new(dir.join(filename(name)))?;
        ensure!(
            io::copy(&mut (&mut src).take(size + 1), &mut out)? == size,
            "invalid file size"
        );
    }
    Ok(())
}

const STAGE_PREFIX: &str = ".install-";
const REMOVE_PREFIX: &str = ".remove-";
const OWNER: &str = ".leanidx-stage";

// The parent models directory is locked throughout staging, verification
// and publication. Bind the marker to this release and randomized basename
// so a prefix match, a copied marker or an older installer is insufficient.
fn owner(i: &Install, stage: &Path) -> Result<String> {
    let name = stage
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid stage name")?;
    ensure!(
        stage.parent() == Some(i.root.as_path())
            && (name.starts_with(STAGE_PREFIX) || name.starts_with(REMOVE_PREFIX)),
        "unexpected staging path"
    );
    Ok(format!("leanidx-v1/{RELEASE}/{}/{name}", i.rt.library))
}

fn new_stage(i: &Install, prefix: &str) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let stage = builder.tempdir_in(&i.root)?;
    File::create_new(stage.path().join(OWNER))?.write_all(owner(i, stage.path())?.as_bytes())?;
    Ok(stage)
}

fn reclaim_stage(i: &Install, stage: &Path) -> Result<()> {
    engine::private(stage)?;
    let expected = owner(i, stage)?;
    let marker = stage.join(OWNER);
    let mut actual = String::new();
    engine::file(&marker)?
        .take(expected.len() as u64 + 1)
        .read_to_string(&mut actual)?;
    ensure!(actual == expected, "unrecognized staging directory");
    let removal = stage
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(REMOVE_PREFIX);
    // Validate the entire tree before touching any entry. Only remove
    // enumerated files and empty directories, never recursively sweep a glob.
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for entry in fs::read_dir(stage)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == OWNER {
            continue;
        }
        if name == (if removal { "retired" } else { "ready" }) {
            let ready = entry.path();
            files.extend(removable_files(i, &ready)?);
            for sub in ["model", "runtime"] {
                if ready.join(sub).try_exists()? {
                    dirs.push(ready.join(sub));
                }
            }
            dirs.push(ready);
        } else {
            ensure!(
                !removal
                    && entry.file_type()?.is_file()
                    && (name == MODEL.name() || name == i.rt.archive.name()),
                "unknown staging file"
            );
            files.push(entry.path());
        }
    }
    for file in files {
        fs::remove_file(file)?;
    }
    for dir in dirs {
        fs::remove_dir(dir)?;
    }
    fs::remove_file(marker)?;
    fs::remove_dir(stage)?;
    Ok(())
}

fn reclaim_abandoned(i: &Install) -> Result<()> {
    for entry in fs::read_dir(&i.root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(STAGE_PREFIX) || name.starts_with(REMOVE_PREFIX) {
            // Foreign, ambiguous or busy stages must never block recovery.
            let _ = reclaim_stage(i, &entry.path());
        }
    }
    Ok(())
}

fn install(i: &Install, local: Option<&Path>, offline: bool) -> Result<()> {
    if i.dir.try_exists()? {
        eprintln!("Testing installed Enhanced model and runtime");
        return i.verify(&i.dir).context(
            "Enhanced verification failed. Move unexpected files aside before repair. For missing or corrupt files, run leanidx uninstall enhanced and reinstall",
        );
    }
    ensure!(
        !offline || local.is_some(),
        "offline installation requires --from DIRECTORY"
    );
    let stage = new_stage(i, STAGE_PREFIX)?;
    let dir = stage.path().join("ready");
    packs::private_dir(&dir)?;
    let wheel = fetch(&i.rt.archive, local, stage.path())?;
    let members: Vec<_> = i.rt.members.keys().map(String::as_str).collect();
    extract(&wheel, &dir.join("runtime"), &members)?;
    fs::remove_file(wheel)?;
    let model = fetch(&MODEL, local, stage.path())?;
    let names: Vec<_> = FILES
        .iter()
        .map(|(name, _)| format!("cite-afdd968-v1/{name}"))
        .collect();
    extract(
        &model,
        &dir.join("model"),
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;
    eprintln!("Testing both Enhanced encoders");
    i.verify(&dir)?;
    active()?;
    fs::rename(&dir, &i.dir)?;
    Ok(())
}

fn removable_files(i: &Install, dir: &Path) -> Result<Vec<PathBuf>> {
    engine::private(dir)?;
    let mut files = Vec::new();
    // A user may have placed files here. Never delete unfamiliar entries.
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        ensure!(
            name == "model" || name == "runtime",
            "Unexpected entry {}. Move it outside the Enhanced installation and retry",
            entry.path().display()
        );
        engine::private(&entry.path())?;
        for child in fs::read_dir(entry.path())? {
            let child = child?;
            let file = child.file_name();
            ensure!(
                child.file_type()?.is_file()
                    && if name == "model" {
                        FILES.iter().any(|(n, _)| file == *n)
                    } else {
                        i.rt.members.keys().any(|n| file == filename(n))
                    },
                "Unexpected file {}. Move it outside the Enhanced installation and retry",
                child.path().display()
            );
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // Even a mapped DLL can be renamed on NTFS. Request write
                // access without modifying it to detect legacy/external
                // loaders. Drop the probe before renaming the parent, which
                // fails with ERROR_ACCESS_DENIED even with FILE_SHARE_DELETE.
                File::options()
                    .write(true)
                    .share_mode(0)
                    .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
                    .open(child.path())
                    .map_err(|error| {
                        let path = child.path();
                        match error.raw_os_error() {
                            Some(32 | 33) => anyhow::Error::new(error).context(format!(
                                "{BUSY}. Another program may be using {}", path.display()
                            )),
                            _ => anyhow::Error::new(error).context(format!(
                                "Cannot remove {}. Check write permissions and read-only attributes", path.display()
                            )),
                        }
                    })?;
            }
            files.push(child.path());
        }
    }
    Ok(files)
}

fn uninstall(i: &Install) -> Result<()> {
    let _exclusive = i.lease(true)?;
    if !i.dir.try_exists()? {
        return Ok(());
    }
    removable_files(i, &i.dir)?;
    let retired = new_stage(i, REMOVE_PREFIX)?;
    let detached = retired.path().join("retired");
    fs::rename(&i.dir, &detached).context(BUSY)?;
    // No recursive drop after detaching. Preserve the marker until cleanup
    // finishes so a subsequent management operation can resume safely.
    let retired = retired.keep();
    // Catch an external loader or unexpected file arriving between the
    // preflight and rename. Never clean up a failed rollback.
    if let Err(error) = removable_files(i, &detached) {
        if let Err(restore) = fs::rename(&detached, &i.dir) {
            fs::remove_file(retired.join(OWNER)).with_context(|| {
                format!(
                    "Restore failed ({restore}). Could not disarm cleanup at {}",
                    retired.display()
                )
            })?;
            bail!(
                "{error:#}. Restore failed ({restore}). Files preserved at {}",
                detached.display()
            );
        }
        let _ = reclaim_stage(i, &retired);
        return Err(error);
    }
    // No fallible deletion of live files. Only detached data is disposable.
    if let Err(e) = reclaim_stage(i, &retired) {
        eprintln!("Enhanced removed, but temporary files could not be cleaned up: {e}");
    }
    Ok(())
}

pub fn manage(
    op: &str,
    local: Option<&Path>,
    offline: bool,
    stop_on_eof: bool,
    as_json: bool,
) -> Result<()> {
    let result = (|| -> Result<Value> {
        let i = Install::new()?;
        if op == "list" {
            return Ok(i.info());
        }
        packs::private_dir(&i.root)?;
        let _lock = packs::lock(&i.root).context("another Enhanced operation is in progress")?;
        if matches!(op, "install" | "uninstall") {
            reclaim_abandoned(&i)?;
        }
        match op {
            "install" => {
                if stop_on_eof {
                    std::thread::spawn(|| {
                        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
                        CANCEL.store(true, Ordering::Relaxed);
                    });
                }
                install(&i, local, offline)?;
            }
            "verify" => i.verify(&i.dir).context("Enhanced is missing or damaged")?,
            "uninstall" => uninstall(&i)?,
            _ => unreachable!(),
        }
        // Both install and verify have already checked every pinned file.
        Ok(i.report(op != "uninstall", false))
    })();
    match result {
        Ok(info) => {
            if as_json {
                println!("{}", json!({"version":1,"op":op,"ok":true,"enhanced":info}));
            } else {
                let status = if info["installed"] == true {
                    "installed"
                } else if info["damaged"] == true {
                    if let Some(problem) = info["problem"].as_str() {
                        eprintln!("{problem}");
                    }
                    "damaged. Check unexpected files before uninstalling and reinstalling Enhanced"
                } else {
                    "not installed"
                };
                println!(
                    "Enhanced v1 · ONNX Runtime 1.32.0 · {status} · {}",
                    info["directory"]
                );
            }
            Ok(())
        }
        Err(e) => {
            if as_json {
                println!(
                    "{}",
                    json!({"version":1,"op":op,"ok":false,"error":{"code":"enhanced_failed","message":format!("{e:#}")}})
                );
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restrict_download_origins() {
        assert!(allowed(MODEL.url));
        assert!(allowed("https://us.aws.cdn.hf.co/object?signature=123"));
        for url in [
            "http://huggingface.co/x",
            "https://huggingface.co.evil.org/",
            "https://evil.org@huggingface.co/x",
            "https://cdn.hf.co/",
            "https://huggingface.co:444/file",
            "https://127.0.0.1/",
            "https://files.pythonhosted.org/x#anchor",
            "file:///tmp/x",
        ] {
            assert!(!allowed(url), "{url}");
        }
    }

    #[test]
    fn runtime_catalog_has_only_pinned_platform_members() -> Result<()> {
        let all: BTreeMap<&str, Runtime> = serde_json::from_str(include_str!("runtimes.json"))?;
        assert_eq!(all.len(), 3);
        for (key, rt) in all {
            assert!(["linux-x64", "win32-x64", "darwin-arm64"].contains(&key));
            assert!(allowed(rt.archive.url) && engine::valid_sha(rt.archive.sha));
            assert!(rt
                .members
                .contains_key(&format!("onnxruntime/capi/{}", rt.library)));
            for name in ["onnxruntime/LICENSE", "onnxruntime/ThirdPartyNotices.txt"] {
                assert!(rt.members.contains_key(name));
            }
            for (name, m) in rt.members {
                assert!(engine::valid_sha(&m.sha256) && m.bytes > 0);
                assert!(!name.contains("..") && !name.contains('\\'));
            }
        }
        Ok(())
    }

    #[test]
    fn readers_exclude_removal_until_the_last_lease_closes() -> Result<()> {
        let Ok(mut i) = Install::new() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        i.root = tmp.path().join("models");
        i.dir = i.root.join("test");
        let files = i.dir.join("model");
        packs::private_dir(&files)?;
        let model = files.join("state.onnx");
        fs::write(&model, b"keep")?;
        assert_eq!(i.info()["installed"], false);
        assert_eq!(i.info()["damaged"], true);
        let first = i.lease(false)?;
        let second = i.lease(false)?;
        for reader in [first, second] {
            let err = uninstall(&i).unwrap_err();
            assert!(err.to_string().contains("Close active Enhanced sessions"));
            assert_eq!(fs::read(&model)?, b"keep");
            drop(reader);
        }
        let writer = i.lease(true)?;
        assert!(i.lease(false).is_err());
        drop(writer);
        // A late unexpected entry must also preserve the known file.
        fs::write(files.join("user"), b"keep")?;
        assert!(uninstall(&i).is_err());
        assert_eq!(fs::read(&model)?, b"keep");
        fs::remove_file(files.join("user"))?;
        uninstall(&i)?;
        assert!(!i.dir.exists());
        assert_eq!(i.info()["damaged"], false);
        Ok(())
    }

    // Run separately against a pinned Enhanced installation. Only mutate a
    // private copy, even when the caller points at their normal cache.
    #[test]
    #[ignore = "requires LEANIDX_TEST_ENHANCED and hashes the full installation repeatedly"]
    fn busy_removal_stress() -> Result<()> {
        let source =
            PathBuf::from(std::env::var_os("LEANIDX_TEST_ENHANCED").context("missing fixture")?);
        let mut i = Install::new()?;
        let tmp = tempfile::tempdir()?;
        i.root = tmp.path().join("models");
        i.dir = i.root.join("test");
        for sub in ["model", "runtime"] {
            packs::private_dir(&i.dir.join(sub))?;
        }
        for &(name, _) in FILES {
            fs::copy(
                source.join("model").join(name),
                i.dir.join("model").join(name),
            )?;
        }
        for entry in i.rt.members.keys() {
            let name = filename(entry);
            fs::copy(
                source.join("runtime").join(name),
                i.dir.join("runtime").join(name),
            )?;
        }
        i.check_files(&i.dir)?;
        let stress = || -> Result<()> {
            for _ in 0..100 {
                let _writer = packs::lock(&i.root)?;
                assert!(uninstall(&i).unwrap_err().to_string().contains(BUSY));
                i.check_files(&i.dir)?;
            }
            Ok(())
        };
        let reader = i.lease(false)?;
        stress()?;
        drop(reader);
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            // No reader lease here. Exercise an actual NTFS image mapping.
            let (_, lib, guards) = i.check_files(&i.dir)?;
            assert!(File::options().write(true).open(&lib).is_err());
            assert!(fs::rename(&lib, i.dir.join("replaced.dll")).is_err());
            drop(guards);
            let mut loader = Command::new("python")
                .args(["-I", "-c", "import ctypes,sys; dll=ctypes.WinDLL(sys.argv[1]); print('Y',flush=True); sys.stdin.read()"])
                .arg(lib)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            let mut ready = [0];
            loader.stdout.take().unwrap().read_exact(&mut ready)?;
            assert_eq!(ready, [b'Y']);
            stress()?;
            assert!(loader.wait()?.success());
        }
        uninstall(&i)?;
        assert!(!i.dir.exists());
        Ok(())
    }

    #[test]
    fn staging_cleanup_requires_ownership_and_only_known_files() -> Result<()> {
        let Ok(mut i) = Install::new() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        i.root = tmp.path().join("models");
        i.dir = i.root.join("test");
        packs::private_dir(&i.dir)?;
        let ours = new_stage(&i, STAGE_PREFIX)?.keep();
        let runtime = ours.join("ready/runtime");
        packs::private_dir(&runtime)?;
        fs::write(runtime.join(&i.rt.library), b"partial")?;
        fs::write(ours.join(MODEL.name()), b"partial")?;
        let other = i.root.join(".install-unrelated");
        packs::private_dir(&other)?;
        fs::copy(ours.join(OWNER), other.join(OWNER))?;
        let unknown = new_stage(&i, STAGE_PREFIX)?.keep();
        let user = unknown.join("ready/model/notes");
        packs::private_dir(user.parent().unwrap())?;
        fs::write(&user, b"keep")?;
        let archive = unknown.join(MODEL.name());
        fs::write(&archive, b"keep")?;
        let writer = packs::lock(&i.root)?;
        assert!(packs::lock(&i.root).is_err());
        assert!(ours.exists());
        drop(writer);
        let _next = packs::lock(&i.root)?;
        reclaim_abandoned(&i)?;
        assert!(!ours.exists());
        assert!(other.join(OWNER).exists() && i.dir.exists());
        assert_eq!(fs::read(user)?, b"keep");
        assert_eq!(fs::read(archive)?, b"keep");
        Ok(())
    }

    #[test]
    fn interrupted_removal_only_reclaims_owned_files() -> Result<()> {
        let Ok(mut i) = Install::new() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        i.root = tmp.path().join("models");
        i.dir = i.root.join("test");
        packs::private_dir(&i.dir)?;
        let _lock = packs::lock(&i.root)?;
        let owned = new_stage(&i, REMOVE_PREFIX)?.keep();
        let unknown = new_stage(&i, REMOVE_PREFIX)?.keep();
        let foreign = i.root.join(".remove-unrelated");
        for stage in [&owned, &unknown, &foreign] {
            let model = stage.join("retired/model");
            packs::private_dir(&model)?;
            fs::write(model.join("state.onnx"), b"partial")?;
        }
        let user = unknown.join("retired/model/desktop.ini");
        fs::write(&user, b"keep")?;
        reclaim_abandoned(&i)?;
        assert!(!owned.exists() && i.dir.exists());
        assert_eq!(fs::read(user)?, b"keep");
        for stage in [unknown, foreign] {
            assert_eq!(
                fs::read(stage.join("retired/model/state.onnx"))?,
                b"partial"
            );
        }
        Ok(())
    }

    #[test]
    fn offline_does_not_download_or_accept_corrupt_or_unexpected_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let stage = tmp.path().join("stage");
        fs::create_dir(&stage)?;
        let a = Artifact {
            url: "https://files.pythonhosted.org/input",
            bytes: 3,
            sha: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        for data in ["ab", "aba", "abcd", "abc"] {
            fs::write(tmp.path().join("input"), data)?;
            let dir = tempfile::tempdir_in(&stage)?;
            assert_eq!(
                fetch(&a, Some(tmp.path()), dir.path()).is_ok(),
                data == "abc"
            );
        }
        let Ok(mut i) = Install::new() else {
            return Ok(());
        };
        i.root = tmp.path().join("private");
        i.dir = i.root.join("test");
        packs::private_dir(&i.root)?;
        assert!(install(&i, None, true)
            .unwrap_err()
            .to_string()
            .contains("--from"));
        fs::write(tmp.path().join(i.rt.archive.name()), b"broken")?;
        assert!(install(&i, Some(tmp.path()), true).is_err());
        assert_eq!(fs::read_dir(&i.root)?.count(), 0);
        packs::private_dir(&i.dir)?;
        fs::write(i.dir.join("keep"), b"owned by user")?;
        assert!(uninstall(&i).is_err());
        assert!(i.dir.join("keep").exists());
        Ok(())
    }
}
