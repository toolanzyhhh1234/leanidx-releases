//! Prepare an offline distribution from explicit, pinned, clean Git checkouts.
//! Only committed Lean blobs and licenses enter the staging directory. Project
//! indexes, ignored files, symlinks and local cache seeds are never exported.
use crate::{
    engine::{self, Groups, Sources},
    packs, writer, Settings,
};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::NamedTempFile;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

const LIMIT: u64 = 1 << 30;

#[derive(clap::Args)]
pub struct Options {
    /// Clean, trusted Mathlib git checkout.
    checkout: PathBuf,
    /// Full lowercase commit ID, which must match the checkout HEAD.
    #[arg(long)]
    revision: String,
    /// New pack filename. Existing files are never overwritten.
    #[arg(long)]
    out: PathBuf,
    /// Parse worker count (0 selects automatically).
    #[arg(long, default_value_t = 0)]
    workers: usize,
    /// Include dependencies pinned in Mathlib's lake-manifest.json.
    #[arg(long)]
    lake_packages: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Manifest {
    packages: Vec<Dependency>,
}
#[derive(Deserialize)]
struct Dependency {
    name: String,
    rev: String,
    #[serde(rename = "type")]
    kind: String,
}

fn revision(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        // Partial clones must already contain every requested blob.
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "--no-pager",
            "--no-replace-objects",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
        ]);
    cmd
}

fn check(root: &Path, rev: &str) -> Result<()> {
    ensure!(revision(rev), "expected a full lowercase Git revision");
    ensure!(
        root.symlink_metadata()?.is_dir(),
        "expected checkout directory"
    );
    let run = |args: &[&str]| -> Result<Vec<u8>> {
        let out = git(root)
            .args(args)
            .output()
            .context("pack-mathlib requires Git")?;
        ensure!(
            out.status.success(),
            "cannot inspect Git checkout {}",
            root.display()
        );
        Ok(out.stdout)
    };
    ensure!(
        run(&["rev-parse", "--show-prefix"])?
            .trim_ascii()
            .is_empty(),
        "expected a checkout root"
    );
    ensure!(
        run(&["rev-parse", "--verify", "HEAD"])?.trim_ascii() == rev.as_bytes(),
        "revision does not match HEAD in {}",
        root.display()
    );
    ensure!(
        run(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none"
        ])?
        .is_empty(),
        "expected a clean Git checkout at {}",
        root.display()
    );
    Ok(())
}

struct Input {
    name: String,
    root: PathBuf,
    rev: String,
}

fn inputs(opts: &Options) -> Result<Vec<Input>> {
    check(&opts.checkout, &opts.revision)?;
    let mut all = vec![Input {
        name: "mathlib".into(),
        root: opts.checkout.clone(),
        rev: opts.revision.clone(),
    }];
    if let Some(lake) = &opts.lake_packages {
        ensure!(
            lake.symlink_metadata()?.is_dir(),
            "expected Lake packages directory"
        );
        let raw = git(&opts.checkout)
            .args([
                "cat-file",
                "blob",
                &format!("{}:lake-manifest.json", opts.revision),
            ])
            .output()?;
        ensure!(
            raw.status.success(),
            "expected a committed lake-manifest.json"
        );
        let manifest: Manifest =
            serde_json::from_slice(&raw.stdout).context("invalid Mathlib lake-manifest.json")?;
        let mut seen = HashSet::from(["mathlib".to_string()]);
        for p in manifest.packages {
            ensure!(
                p.kind == "git"
                    && !p.name.is_empty()
                    && p.name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    && seen.insert(p.name.to_ascii_lowercase()),
                "invalid or duplicate package"
            );
            let root = lake.join(&p.name);
            check(&root, &p.rev)?;
            all.push(Input {
                name: p.name,
                root,
                rev: p.rev,
            });
        }
    }
    Ok(all)
}

fn lean_path(path: &str) -> bool {
    path.ends_with(".lean")
        && !path.split('/').any(|s| {
            matches!(
                s,
                ".lake" | "lake-packages" | ".leanidx" | ".git" | "build" | ".github"
            )
        })
}

// Use one local Git object reader per package. A checkout change after
// verification cannot change the bytes associated with this revision.
fn stage(input: &Input, repo: &Path, licenses: &mut Vec<u8>) -> Result<()> {
    let tree = git(&input.root)
        .args(["ls-tree", "--full-tree", "-rz", &input.rev])
        .output()?;
    ensure!(tree.status.success(), "cannot read pinned Git tree");
    let mut child = git(&input.root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let result = (|| -> Result<()> {
        let mut request = child.stdin.take().context("Git object input")?;
        let mut stream = BufReader::new(child.stdout.take().context("Git object output")?);
        let dest = repo.join(".lake/packages").join(&input.name);
        let mut licensed = false;
        for item in tree.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let (header, path) = std::str::from_utf8(item)?
                .split_once('\t')
                .context("invalid Git entry")?;
            let Some(oid) = header
                .strip_prefix("100644 blob ")
                .or_else(|| header.strip_prefix("100755 blob "))
            else {
                continue;
            };
            if path != "LICENSE" && !lean_path(path) {
                continue;
            }
            ensure!(
                revision(oid)
                    && !path.contains(['\\', ':'])
                    && !path.split('/').any(|s| matches!(s, "" | "." | "..")),
                "invalid Git source path"
            );
            writeln!(request, "{oid}")?;
            let mut line = String::new();
            stream.read_line(&mut line)?;
            let size: u64 = line
                .trim_end()
                .strip_prefix(&format!("{oid} blob "))
                .context("missing source blob")?
                .parse()?;
            let mut blob = stream.by_ref().take(size);
            let copied = if path == "LICENSE" {
                ensure!(size <= 1 << 20, "license too large");
                if !licenses.is_empty() {
                    licenses.extend_from_slice(b"\n\n");
                }
                writeln!(licenses, "{} at {}", input.name, input.rev)?;
                licensed = true;
                io::copy(&mut blob, licenses)?
            } else {
                let target = dest.join(path);
                fs::create_dir_all(target.parent().context("missing source directory")?)?;
                io::copy(&mut blob, &mut File::create_new(target)?)?
            };
            let mut end = [0];
            stream.read_exact(&mut end)?;
            ensure!(copied == size && end == [b'\n'], "truncated Git object");
        }
        ensure!(
            licensed && licenses.len() <= 1 << 20,
            "missing or oversized LICENSE for {}",
            input.name
        );
        Ok(())
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "Git object reader failed");
    Ok(())
}

fn archive(index: &Path, license: &[u8], rev: &str, target: &mut File) -> Result<Value> {
    let graph = index.join("index.lidx");
    let mut input = engine::Archive::open(&graph, None)?;
    let info = input.manifest()?;
    let groups: Groups = input.json("groups")?;
    let entries: Sources = input.json("files")?;
    let hp: Vec<String> = serde_json::from_value(info["hp_identity"].clone())?;
    ensure!(
        info["format"] == "leanidx-source-2"
            && info["parser"] == 2
            && info["profile"] == "baseline"
            && info["rankers"] == json!({})
            && input.0.len() == packs::GRAPH_MEMBERS.len()
            && packs::GRAPH_MEMBERS
                .iter()
                .all(|m| input.0.index_for_name(m).is_some()),
        "unexpected distribution metadata"
    );
    ensure!(
        (1..=256).contains(&groups.len()) && entries.keys().eq(groups.keys()),
        "invalid dependency groups"
    );
    let mut header = json!({"pack":"leanidx-mathlib-1","revision":rev,"source":info["source_digest"],
        "files":info["files"],"declarations":info["n"],"parser":2,"stemmer":"snowball"});
    if !hp.is_empty() {
        header["pack"] = json!("leanidx-mathlib-hp-1");
        header["hp_identity"] = json!(hp);
    }
    let mut members = BTreeMap::new();
    for (group, (key, sha)) in groups {
        let sha = sha.context("missing shard digest")?;
        ensure!(
            group.starts_with('d')
                && key == packs::package_key(&entries[&group], &hp)?
                && engine::valid_sha(&sha),
            "invalid package identity"
        );
        if let Some(old) = members.insert(key, sha.clone()) {
            ensure!(old == sha, "conflicting dependency contents");
        }
    }
    let mut pack = ZipWriter::new(target);
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(5));
    let raw = serde_json::to_vec(&header)?;
    pack.start_file("pack.json", opts)?;
    pack.write_all(&raw)?;
    pack.start_file("LICENSE", opts)?;
    pack.write_all(license)?;
    let mut total = (raw.len() + license.len()) as u64;
    let mut add = |name: &str, path: &Path| -> Result<()> {
        let mut f = engine::file(path)?;
        let n = f.metadata()?.len();
        total += n;
        ensure!(
            n <= LIMIT && total <= 4 * LIMIT,
            "pack exceeds installer limits"
        );
        pack.start_file(name, opts)?;
        ensure!(io::copy(&mut f, &mut pack)? == n, "short pack member");
        Ok(())
    };
    add("index.lidx", &graph)?;
    for (key, sha) in members {
        add(
            &format!("dep-{key}.lidx"),
            &index.join(format!("dep-{sha}.lidx")),
        )?;
    }
    pack.finish()?;
    Ok(header)
}

fn build(opts: &Options, settings: &Settings) -> Result<Value> {
    ensure!(
        !opts.out.try_exists()? && !opts.out.is_symlink(),
        "Mathlib pack output already exists"
    );
    let parent = opts
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let sources = inputs(opts)?;
    let _lock = packs::lock(parent)?;
    let temp = tempfile::tempdir_in(parent)?;
    let repo = temp.path().join("repo");
    let index = temp.path().join("index");
    fs::create_dir(&index)?;
    let mut licenses = Vec::new();
    for input in sources {
        stage(&input, &repo, &mut licenses)?;
    }
    ensure!(
        repo.join(".lake/packages/mathlib/Mathlib.lean").is_file(),
        "expected a committed Mathlib.lean"
    );
    let report = writer::build_pack(&repo, &index, settings)?;
    let mut file = NamedTempFile::new_in(parent)?;
    let mut header = archive(&index, &licenses, &opts.revision, file.as_file_mut())?;
    ensure!(
        file.as_file().metadata()?.len() <= LIMIT,
        "Mathlib pack too large"
    );
    file.as_file().sync_all()?;
    file.rewind()?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    header["sha256"] = json!(format!("{:x}", hash.finalize()));
    if settings.bundle.is_some() {
        header["embedded"] = report["embedded"].clone();
    }
    file.persist_noclobber(&opts.out)?;
    #[cfg(unix)]
    _lock.sync_all()?;
    Ok(header)
}

pub fn run(config: Options, settings: &Settings) -> Result<()> {
    ensure!(config.workers <= 256, "invalid worker count");
    let workers = if config.workers == 0 {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8)
    } else {
        config.workers
    };
    rayon::ThreadPoolBuilder::new()
        .num_threads(workers.max(settings.threads))
        .build_global()?;
    let mut header = build(&config, settings)?;
    if settings.json {
        header["ok"] = json!(true);
        header["version"] = json!(1);
        header["op"] = json!("pack-mathlib");
        println!("{header}");
    } else {
        println!(
            "Mathlib {} · {} files · SHA-256 {}",
            config.revision,
            header["files"],
            header["sha256"].as_str().unwrap_or_default()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::ZipArchive;

    fn fixture_run(path: &Path, args: &[&str]) -> Result<String> {
        let out = git(path)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    #[test]
    fn pinned_checkout_only_and_no_clobber() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let checkout = temp.path().join("mathlib");
        fs::create_dir(&checkout)?;
        fixture_run(&checkout, &["init", "--quiet", "--object-format=sha1"])?;
        for (name, text) in [
            ("LICENSE", "license"),
            (".gitignore", "ignored.lean\n"),
            (".leanidxignore", "*\n"),
            ("Mathlib.lean", "theorem fact : True := by trivial\n"),
            ("ignored.lean", "def hidden := 1\n"),
            ("model.onnx", "private"),
        ] {
            fs::write(checkout.join(name), text)?;
        }
        fixture_run(&checkout, &["add", "."])?;
        fixture_run(&checkout, &["commit", "-qm", "fixture"])?;
        let rev = fixture_run(&checkout, &["rev-parse", "HEAD"])?;
        let mut o = Options {
            checkout,
            revision: "0".repeat(40),
            out: temp.path().join("pack.zip"),
            workers: 1,
            lake_packages: None,
        };
        let settings = Settings {
            dense_backend: Default::default(),
            bundle: None,
            ort: None,
            threads: 1,
            json: false,
        };
        assert!(build(&o, &settings).is_err());
        o.revision = rev;
        let extra = o.checkout.join("Untracked.lean");
        fs::write(&extra, "")?;
        assert!(build(&o, &settings).is_err());
        assert!(!o.out.exists());
        fs::remove_file(extra)?;
        {
            let _other_writer = packs::lock(temp.path())?;
            assert!(build(&o, &settings).is_err());
            assert!(!o.out.exists());
        }
        let header = build(&o, &settings)?;
        let bytes = fs::read(&o.out)?;
        assert_eq!(header["sha256"], engine::hex(&bytes));
        assert_eq!(header["files"], 1);
        assert_eq!(header["declarations"], 1);
        let mut zip = ZipArchive::new(io::Cursor::new(&bytes))?;
        assert_eq!(zip.len(), 4);
        let mut raw = String::new();
        zip.by_name("LICENSE")?.read_to_string(&mut raw)?;
        assert_eq!(raw, format!("mathlib at {}\nlicense", o.revision));
        assert!(build(&o, &settings).is_err());
        assert_eq!(fs::read(&o.out)?, bytes);

        if let (Some(bundle), Some(ort)) = (
            std::env::var_os("LEANIDX_TEST_BUNDLE"),
            std::env::var_os("LEANIDX_ORT_LIB"),
        ) {
            o.out = temp.path().join("cite.zip");
            let dense = build(
                &o,
                &Settings {
                    bundle: Some(bundle.into()),
                    ort: Some(ort.into()),
                    ..settings
                },
            )?;
            assert_eq!(dense["hp_identity"], json!(crate::inference::CITE_IDENTITY));
            assert_eq!(dense["source"], header["source"]);
            assert_eq!(dense["embedded"], 1);
            let mut archive = ZipArchive::new(File::open(&o.out)?)?;
            let mut graph = Vec::new();
            archive.by_name("index.lidx")?.read_to_end(&mut graph)?;
            let mut graph = ZipArchive::new(io::Cursor::new(graph))?;
            let manifest: Value = serde_json::from_reader(graph.by_name("manifest")?)?;
            assert_eq!(manifest["rankers"], json!({}));
            assert_eq!(manifest["hp_identity"], dense["hp_identity"]);
        }
        Ok(())
    }
}
