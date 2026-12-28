//! Files-first source discovery. Project exclusions never apply to Lake
//! packages or the toolchain. All fingerprints cover the original bytes.
#[cfg(target_os = "linux")]
#[path = "notify.rs"]
mod notify;
#[cfg(all(windows, target_arch = "x86_64"))]
#[path = "windows_notify.rs"]
mod windows_notify;
use anyhow::{ensure, Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use sha2::{Digest, Sha256};
use std::time::Duration;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub path: String,
    pub module: String,
    pub hash: String,
    pub absolute: PathBuf,
}

// Tag only repository input failures. A missing encoder or a failed
// snapshot write must never enter the watcher's source retry loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputIssue {
    Changed,
    Ignore,
}

impl std::fmt::Display for InputIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Changed => "source tree changed during indexing",
            Self::Ignore => "invalid .leanidxignore",
        })
    }
}

pub(super) fn source_result<T>(result: Result<T>) -> Result<T> {
    result.map_err(|err| {
        if err.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::IsADirectory
            )
        }) {
            err.context(InputIssue::Changed)
        } else {
            err
        }
    })
}

pub(super) fn digest(raw: &[u8]) -> String {
    format!("{:x}", Sha256::digest(raw))
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Also skip junctions on Windows.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

fn open(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let input = opts.open(path)?;
    let meta = input.metadata()?;
    ensure!(
        meta.is_file() && !is_link(&meta),
        "expected a regular file at {}",
        path.display()
    );
    Ok(input)
}

pub(super) fn read(path: &Path) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    open(path)?.read_to_end(&mut data)?;
    Ok(data)
}

fn project_rules(root: &Path) -> Result<Option<Gitignore>> {
    const MAX_BYTES: u64 = 256 * 1024;
    let file = root.join(".leanidxignore");
    let meta = match fs::symlink_metadata(&file) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(meta.is_file() && !is_link(&meta), "expected a regular file");
    let mut raw = Vec::new();
    open(&file)?.take(MAX_BYTES + 1).read_to_end(&mut raw)?;
    ensure!(raw.len() as u64 <= MAX_BYTES, "exceeds {MAX_BYTES} bytes");
    let text = std::str::from_utf8(&raw)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut builder = GitignoreBuilder::new(root);
    for line in text.lines() {
        // A bare negation is invalid under Python's GitIgnoreSpec.
        ensure!(line.trim_end_matches(' ') != "!", "empty negation pattern");
        builder.add_line(None, line)?;
    }
    Ok(Some(builder.build()?))
}

fn module(relative: &str) -> String {
    let mut parts = relative.split('/');
    let mut local = relative;
    if let (Some(prefix @ (".lake" | "lake-packages")), Some(second), Some(_), Some(_)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        let count = if prefix == ".lake" && second == "packages" {
            3
        } else {
            2
        };
        let cut = relative.match_indices('/').nth(count - 1).unwrap().0;
        local = &relative[cut + 1..];
    }
    local
        .strip_suffix(".lean")
        .unwrap_or(local)
        .replace('/', ".")
}

fn slash(path: &Path) -> Result<String> {
    let s = path.to_str().context("expected a UTF-8 source path")?;
    if cfg!(windows) {
        Ok(s.replace('\\', "/"))
    } else {
        Ok(s.to_owned())
    }
}

// On Linux the only reusable dependency hashes live in watched listings.
// A stamp can catch a moved root but cannot prove that bytes are unchanged.
#[cfg(unix)]
type Stamp = (u64, u64, u64, i64, i64, i64, i64);

#[cfg(unix)]
fn stamp(meta: &fs::Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

// Retain the existing stat optimization for non-Linux Unix polling.
#[cfg(all(unix, not(target_os = "linux")))]
type Cache = std::collections::HashMap<PathBuf, (Stamp, String)>;
#[cfg(all(unix, not(target_os = "linux")))]
thread_local! {
    static RECENT: std::cell::RefCell<Cache> = std::cell::RefCell::new(Cache::default());
}

#[derive(Default)]
struct Scan {
    files: Vec<Source>,
    #[cfg(all(unix, not(target_os = "linux")))]
    cache: Cache,
    #[cfg(target_os = "linux")]
    monitor: Option<notify::Monitor>,
    #[cfg(target_os = "linux")]
    reused: bool,
}

impl Scan {
    fn fingerprint(
        &mut self,
        file: &Path,
        _meta: &fs::Metadata,
        _dependency: bool,
    ) -> Result<String> {
        #[cfg(all(unix, not(target_os = "linux")))]
        if _dependency {
            let key = stamp(_meta);
            let previous = RECENT.with(|cache| cache.borrow_mut().remove(file));
            let hash = match previous {
                Some((prev, digest)) if prev == key => digest,
                _ => digest(&read(file)?),
            };
            self.cache.insert(file.to_owned(), (key, hash.clone()));
            return Ok(hash);
        }
        Ok(digest(&read(file)?))
    }

    fn walk(
        &mut self,
        repo: &Path,
        root: &Path,
        deps: bool,
        external: bool,
        rules: Option<&Gitignore>,
    ) -> Result<()> {
        let mut stack = vec![(root.to_owned(), !external)];
        while let Some((dir, project)) = stack.pop() {
            // Register before listing. On a cache hit we still walk through
            // the same stack to preserve files-first and interleaved order.
            #[cfg(target_os = "linux")]
            let start = self.files.len();
            #[cfg(target_os = "linux")]
            if let Some(observer) = &mut self.monitor {
                if !project {
                    if let Some(saved) = observer.directories.get(&dir) {
                        self.files.extend_from_slice(&saved.files);
                        stack.extend(saved.children.iter().rev().cloned());
                        self.reused = true;
                        continue;
                    }
                }
                let boundary = !project
                    && (dir == root
                        || dir
                            .file_name()
                            .is_some_and(|s| s == ".lake" || s == "lake-packages"));
                if (!project || !deps)
                    && ((boundary && !observer.pin(&dir))
                        || !observer.watch(&dir, true, (!project).then_some(&dir)))
                {
                    self.monitor = None;
                }
            }
            let lake = dir.file_name().is_some_and(|s| s == ".lake");
            let mut children = Vec::new();
            let mut files = Vec::new();
            for entry in
                fs::read_dir(&dir).with_context(|| format!("scanning {}", dir.display()))?
            {
                let entry = entry?;
                let path = entry.path();
                let ty = entry.file_type()?;
                if ty.is_symlink() || !(ty.is_file() || ty.is_dir()) {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if cfg!(windows) && is_link(&entry.metadata()?) {
                    continue;
                }
                let ignored =
                    |is_dir| project && rules.is_some_and(|r| r.matched(&path, is_dir).is_ignore());
                if ty.is_dir() {
                    let local = if lake {
                        if !deps || name != "packages" {
                            continue;
                        }
                        false
                    } else if matches!(name, ".lake" | "lake-packages") {
                        if !deps {
                            continue;
                        }
                        false
                    } else {
                        if matches!(name, ".leanidx" | ".git" | "build" | ".github")
                            || ignored(true)
                        {
                            continue;
                        }
                        project
                    };
                    children.push((path, local));
                } else if name.ends_with(".lean") && !ignored(false) {
                    files.push(path);
                }
            }
            children.sort_unstable();
            files.sort_unstable();
            for file in files {
                let meta = fs::symlink_metadata(&file)?;
                if !meta.is_file() || is_link(&meta) {
                    return Err(
                        anyhow::anyhow!("source changed during scan: {}", file.display())
                            .context(InputIssue::Changed),
                    );
                }
                #[cfg(target_os = "linux")]
                if !project || !deps {
                    use std::os::unix::fs::MetadataExt;
                    // A write through another hard link can bypass parent events.
                    if meta.nlink() > 1
                        && self
                            .monitor
                            .as_mut()
                            .is_some_and(|m| !m.watch(&file, false, (!project).then_some(&dir)))
                    {
                        self.monitor = None;
                    }
                }
                let rel = slash(file.strip_prefix(root)?)?;
                let path = if external {
                    slash(&pathdiff::diff_paths(&file, repo).unwrap_or_else(|| file.clone()))?
                } else {
                    rel.clone()
                };
                let hash = self
                    .fingerprint(&file, &meta, !project)
                    .with_context(|| format!("fingerprinting {}", file.display()))?;
                self.files.push(Source {
                    path,
                    module: module(&rel),
                    hash,
                    absolute: file,
                });
            }
            #[cfg(target_os = "linux")]
            if !project {
                if let Some(observer) = &mut self.monitor {
                    observer.directories.insert(
                        dir,
                        notify::Listing {
                            files: self.files[start..].to_vec(),
                            children: children.clone(),
                        },
                    );
                }
            }
            stack.extend(children.into_iter().rev());
        }
        Ok(())
    }
}

pub fn scan(root: &Path, include_deps: bool, toolchain: Option<&Path>) -> Result<Vec<Source>> {
    discover(root, include_deps, toolchain, &mut Scan::default())
}

fn discover(
    root: &Path,
    include_deps: bool,
    toolchain: Option<&Path>,
    scan: &mut Scan,
) -> Result<Vec<Source>> {
    let rules = project_rules(root).context(InputIssue::Ignore)?;
    source_result(scan.walk(root, root, include_deps, false, rules.as_ref()))?;
    if let Some(tc) = toolchain.filter(|_| include_deps) {
        source_result(scan.walk(root, tc, false, true, None))?;
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    if include_deps && !scan.cache.is_empty() {
        RECENT.with(|cache| *cache.borrow_mut() = std::mem::take(&mut scan.cache));
    }
    Ok(std::mem::take(&mut scan.files))
}

/// Each long-lived writer owns separate local and dependency queues.
/// Windows uses notifications only for idle waits. All platforms retain periodic scans.
#[derive(Default)]
pub struct Watcher {
    #[cfg(all(windows, target_arch = "x86_64"))]
    local: Option<windows_notify::Monitor>,
    #[cfg(target_os = "linux")]
    monitor: Option<notify::Monitor>,
    #[cfg(target_os = "linux")]
    scope: Option<(PathBuf, Option<PathBuf>, bool)>,
}
impl Watcher {
    pub fn scan(
        &mut self,
        root: &Path,
        deps: bool,
        tc: Option<&Path>,
        _interval: Duration,
    ) -> Result<Vec<Source>> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            self.local = if deps {
                None
            } else {
                windows_notify::Monitor::arm(root, self.local.take())
            };
        }
        #[cfg(not(target_os = "linux"))]
        return scan(root, deps, tc);
        #[cfg(target_os = "linux")]
        {
            // The same path has different module semantics inside the repo
            // and inside a toolchain. Never share listings across both walks.
            if tc.is_some_and(|tc| tc.starts_with(root) || root.starts_with(tc)) {
                self.monitor = None;
                return scan(root, deps, tc);
            }
            let scope = (root.to_owned(), tc.map(Path::to_owned), deps);
            let monitor = self
                .monitor
                .take()
                .filter(|_| self.scope.as_ref() == Some(&scope))
                .and_then(|m| m.refresh(_interval))
                .or_else(notify::Monitor::new);
            self.scope = Some(scope);
            let mut state = Scan {
                monitor,
                ..Scan::default()
            };
            let sources = discover(root, deps, tc, &mut state)?;
            self.monitor = state.monitor;
            if state.reused
                && !self
                    .monitor
                    .as_ref()
                    .is_some_and(|m| m.clean(Duration::ZERO))
            {
                self.monitor = None;
                return scan(root, deps, tc);
            }
            Ok(sources)
        }
    }

    pub fn changed(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self
            .monitor
            .as_ref()
            .is_some_and(|m| !m.clean(Duration::ZERO));
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Missing watches retain ordinary polling.
    pub fn wait_quiet(&self, timeout: Duration) -> bool {
        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Some(m) = &self.local {
            if m.quiet(timeout) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(12));
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Some(m) = &self.monitor {
            if !m.clean(timeout) {
                // Let a short write/rename burst settle before reading bytes.
                std::thread::sleep(Duration::from_millis(12));
                return false;
            }
            return true;
        }
        std::thread::sleep(timeout);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn watched_walk_matches_fresh_scan_across_tree_and_link_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        let deps = root.join("Nested/.lake/packages/lib");
        fs::create_dir_all(&deps)?;
        let link = temp.path().join("original.lean");
        fs::write(&link, "def original := 1")?;
        fs::hard_link(&link, deps.join("Lib.lean"))?;
        let mut watcher = Watcher::default();
        let read = |w: &mut Watcher| w.scan(&root, true, None, Duration::from_secs(60));
        let first = read(&mut watcher)?;
        assert_eq!(first.len(), 1);
        fs::write(root.join("Main.lean"), "import Lib")?;
        assert!(!watcher.changed());
        assert_eq!(read(&mut watcher)?, scan(&root, true, None)?);
        fs::write(&link, "def original := 2")?;
        let second = read(&mut watcher)?;
        assert_ne!(first[0].hash, second[1].hash);
        fs::create_dir(deps.join("Sub"))?;
        fs::write(deps.join("Sub/A.lean"), "def a := 1")?;
        assert_eq!(read(&mut watcher)?.len(), 3);
        fs::rename(deps.join("Sub/A.lean"), deps.join("Lib.lean"))?;
        assert_eq!(read(&mut watcher)?, scan(&root, true, None)?);
        // No direct event on .lake when its parent is moved.
        fs::rename(root.join("Nested"), temp.path().join("old"))?;
        fs::create_dir_all(&deps)?;
        fs::write(deps.join("Other.lean"), "def other := 2")?;
        assert_eq!(read(&mut watcher)?, scan(&root, true, None)?);
        fs::remove_file(deps.join("Other.lean"))?;
        assert_eq!(read(&mut watcher)?.len(), 1);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_invalidates_every_alias_but_keeps_unrelated_listings() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        let deps = root.join(".lake/packages");
        let external = temp.path().join("outside");
        fs::write(&external, "def a := 0")?;
        for name in ["lib", "other", "stable"] {
            fs::create_dir_all(deps.join(name))?;
        }
        let a = deps.join("lib/A.lean");
        let b = deps.join("other/B.lean");
        let stable = deps.join("stable/C.lean");
        fs::hard_link(&external, &a)?;
        fs::hard_link(&external, &b)?;
        fs::write(&stable, "def c := 0")?;
        let mut watcher = Watcher::default();
        let read = |w: &mut Watcher| w.scan(&root, true, None, Duration::from_secs(60));
        read(&mut watcher)?;

        // A local edit must leave the dependency listing intact.
        let stable_listing = |w: &Watcher| {
            w.monitor.as_ref().unwrap().directories[stable.parent().unwrap()]
                .files
                .as_ptr()
        };
        let original = stable_listing(&watcher);
        fs::write(root.join("Main.lean"), "import A")?;
        assert!(!watcher.changed());
        read(&mut watcher)?;
        assert_eq!(stable_listing(&watcher), original);

        for n in 1..=6 {
            let text = format!("def a := {n}");
            fs::write(&external, &text)?;
            assert!(watcher.changed());
            assert!(watcher.changed()); // polling must not consume the event
            let files = read(&mut watcher)?;
            for alias in [&a, &b] {
                let file = files.iter().find(|f| f.absolute == *alias).unwrap();
                assert_eq!(file.hash, digest(text.as_bytes()));
            }
        }
        // Consecutive writes can coalesce before the watcher runs.
        for n in 0..6 {
            fs::write(&external, format!("def a := {n}"))?;
        }
        assert_eq!(read(&mut watcher)?, scan(&root, true, None)?);

        // Replace one name and then mutate the other link again.
        let replacement = temp.path().join("replacement");
        fs::write(&replacement, "def a := 7")?;
        fs::rename(replacement, &a)?;
        assert_eq!(read(&mut watcher)?, scan(&root, true, None)?);
        fs::write(&external, "def a := 8")?;
        fs::rename(&b, deps.join("other/New.lean"))?;
        assert_eq!(read(&mut watcher)?, scan(&root, true, None)?);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_with_identical_metadata_still_rereads_dependency_bytes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let dir = root.join(".lake/packages/lib");
        fs::create_dir_all(&dir)?;
        let path = dir.join("Lib.lean");
        let actual = b"def original := 2";
        let stale = b"def original := 1";
        fs::write(&path, actual)?;
        let mut watcher = Watcher::default();
        let read = |w: &mut Watcher, timeout| w.scan(root, true, None, timeout);
        let ttl = Duration::from_secs(60);
        read(&mut watcher, ttl)?;
        // Model the exact collision deterministically: retain the old digest
        // against the current inode, length and times. A writable close
        // delivers IN_CLOSE_WRITE without altering any metadata.
        let poison = |w: &mut Watcher| {
            let monitor = w.monitor.as_mut().unwrap();
            monitor.directories.get_mut(&dir).unwrap().files[0].hash = digest(stale);
        };
        poison(&mut watcher);
        let before = stamp(&fs::metadata(&path)?);
        drop(OpenOptions::new().write(true).open(&path)?);
        assert_eq!(stamp(&fs::metadata(&path)?), before);
        assert!(watcher.changed());
        assert_eq!(read(&mut watcher, ttl)?[0].hash, digest(actual));

        // A complete rescan must also recover without any notification.
        poison(&mut watcher);
        assert!(!watcher.changed());
        assert_eq!(read(&mut watcher, Duration::ZERO)?[0].hash, digest(actual));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn changed_toolchain_and_expired_cache_force_new_walk() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("app");
        fs::create_dir(&root)?;
        let mut watcher = Watcher::default();
        for name in ["lean-a", "lean-b"] {
            let tc = temp.path().join(name);
            fs::create_dir(&tc)?;
            fs::write(tc.join("Init.lean"), name)?;
            let files = watcher.scan(&root, true, Some(&tc), Duration::from_secs(60))?;
            assert_eq!(files, scan(&root, true, Some(&tc))?);
            assert_eq!(watcher.scan(&root, true, Some(&tc), Duration::ZERO)?, files);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_idle_wait_wakes_on_rename_hard_link_and_rules() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project");
        fs::create_dir(&root)?;
        let link = temp.path().join("external");
        fs::write(&link, "def x := 1")?;
        fs::hard_link(&link, root.join("X.lean"))?;
        let mut watcher = Watcher::default();
        assert!(!watcher.wait_quiet(Duration::ZERO));
        let read = |w: &mut Watcher| w.scan(&root, false, None, Duration::from_secs(15));
        let first = read(&mut watcher)?;
        assert!(watcher.wait_quiet(Duration::ZERO));
        fs::write(&link, "def x := 2")?;
        assert!(!watcher.wait_quiet(Duration::ZERO));
        assert_ne!(first, read(&mut watcher)?);
        let edit = temp.path().join("temp");
        fs::write(&edit, "def x := 3")?;
        fs::rename(edit, root.join("X.lean"))?;
        assert!(!watcher.wait_quiet(Duration::ZERO));
        assert_eq!(read(&mut watcher)?, scan(&root, false, None)?);
        fs::write(root.join(".leanidxignore"), "X.lean")?;
        assert!(!watcher.wait_quiet(Duration::ZERO));
        assert!(read(&mut watcher)?.is_empty());
        Ok(())
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn windows_idle_wakes_and_rearms_for_nested_changes() -> Result<()> {
        use std::io::Write;

        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project Ω");
        let folder = root.join("Sub");
        fs::create_dir_all(&folder)?;
        let file = folder.join("Local.lean");
        fs::write(&file, "def x := 1")?;
        let mut watcher = Watcher::default();
        // The first enumeration on NTFS can itself signal a last-write
        // notification for Sub. Like the writer after publication, re-arm
        // and require an identical follow-up scan before testing idleness.
        let stable = |w: &mut Watcher| -> Result<Vec<Source>> {
            let files = w.scan(&root, false, None, Duration::ZERO)?;
            assert_eq!(w.scan(&root, false, None, Duration::ZERO)?, files);
            assert!(w.wait_quiet(Duration::from_millis(30)));
            Ok(files)
        };
        let initial = stable(&mut watcher)?;
        assert_eq!(initial[0].hash, digest(b"def x := 1"));
        // Overwrite in place without truncation so size notifications
        // alone cannot satisfy the wake-up assertion.
        for value in [2, 5, 7, 3, 9, 0] {
            let bytes = format!("def x := {value}");
            OpenOptions::new()
                .write(true)
                .open(&file)?
                .write_all(bytes.as_bytes())?;
        }
        assert!(!watcher.wait_quiet(Duration::from_secs(2)));
        let edited = stable(&mut watcher)?;
        assert_eq!(edited[0].hash, digest(b"def x := 0"));
        fs::rename(&file, folder.join("Moved.lean"))?;
        assert!(!watcher.wait_quiet(Duration::from_secs(2)));
        assert_eq!(stable(&mut watcher)?[0].module, "Sub.Moved");
        fs::write(root.join(".leanidxignore"), "Sub/")?;
        assert!(!watcher.wait_quiet(Duration::from_secs(2)));
        assert!(stable(&mut watcher)?.is_empty());
        Ok(())
    }

    #[test]
    fn files_first_ignore_and_dependency_boundary() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for rel in [
            "A/B.lean",
            "Z.lean",
            "Nested/T.lean",
            "Try/Keep.lean",
            "Try/Omit.lean",
            "Generated/A.lean",
            ".lake/build/T.lean",
            ".lake/packages/Lib/Util.lean",
        ] {
            let file = root.join(rel);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, "")?;
        }
        fs::write(
            root.join(".leanidxignore"),
            "\u{feff}Generated/\r\nTry/**\n!Try/Keep.lean\n/Nested/\n.lake/\n",
        )?;
        let get = |deps| -> Result<Vec<_>> {
            Ok(scan(root, deps, None)?
                .into_iter()
                .map(|s| s.module)
                .collect())
        };
        assert_eq!(get(false)?, ["Z", "A.B", "Try.Keep"]);
        assert_eq!(get(true)?, ["Z", "Util", "A.B", "Try.Keep"]);
        fs::write(root.join(".leanidxignore"), "!\n")?;
        assert!(scan(root, true, None).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn skip_external_files_and_reject_symlinked_rules() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("Input.lean");
        fs::write(&file, "")?;
        std::os::unix::fs::symlink(&file, root.path().join("Alias.lean"))?;
        assert_eq!(scan(root.path(), true, None)?.len(), 1);
        std::os::unix::fs::symlink(&file, root.path().join(".leanidxignore"))?;
        assert!(scan(root.path(), true, None).is_err());
        Ok(())
    }
}
