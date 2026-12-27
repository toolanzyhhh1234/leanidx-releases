//! Linux watcher hints. Local events only shorten the normal polling delay.
//! A dependency write invalidates the listing and hashes for every known
//! parent of the watch. Any uncertainty discards the entire cached walk.
use super::{stamp, Source, Stamp};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    fd::OwnedFd,
    fs::inotify::{add_watch, init, CreateFlags, ReadFlags, Reader, WatchFlags as Flags},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(super) struct Listing {
    pub files: Vec<Source>,
    pub children: Vec<(PathBuf, bool)>,
}

pub(super) struct Monitor {
    fd: OwnedFd,
    pub directories: HashMap<PathBuf, Listing>,
    roots: HashMap<PathBuf, Stamp>,
    // inotify shares one watch descriptor across all links to an inode.
    parents: HashMap<i32, Vec<PathBuf>>,
    started: Instant,
}

impl Monitor {
    pub fn new() -> Option<Self> {
        Some(Self {
            fd: init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).ok()?,
            directories: HashMap::new(),
            roots: HashMap::new(),
            parents: HashMap::new(),
            started: Instant::now(),
        })
    }

    pub fn watch(&mut self, path: &Path, directory: bool, listing: Option<&Path>) -> bool {
        let mut flags = Flags::DONT_FOLLOW
            | Flags::MODIFY
            | Flags::CLOSE_WRITE
            | Flags::ATTRIB
            | Flags::MOVE_SELF
            | Flags::DELETE_SELF;
        if directory {
            flags |= Flags::ONLYDIR | Flags::CREATE | Flags::DELETE | Flags::MOVE;
        }
        let Ok(wd) = add_watch(&self.fd, path, flags) else {
            return false;
        };
        if let Some(dir) = listing {
            let parents = self.parents.entry(wd).or_default();
            if !parents.iter().any(|p| p == dir) {
                parents.push(dir.to_owned());
            }
        }
        true
    }

    // A move of an ancestor outside the watched tree need not trigger
    // MOVE_SELF on the dependency root itself.
    pub fn pin(&mut self, dir: &Path) -> bool {
        match dir.symlink_metadata() {
            Ok(m) if m.is_dir() => {
                self.roots.insert(dir.to_owned(), stamp(&m));
                true
            }
            _ => false,
        }
    }

    pub fn clean(&self, timeout: Duration) -> bool {
        let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
        let Ok(time) = Timespec::try_from(timeout) else {
            return false;
        };
        matches!(poll(&mut fds, Some(&time)), Ok(0)) && self.roots_intact()
    }

    fn roots_intact(&self) -> bool {
        self.roots.iter().all(|(p, id)| {
            p.symlink_metadata()
                .is_ok_and(|m| m.is_dir() && stamp(&m) == *id)
        })
    }

    // Consume only when starting a walk. changed() and wait_quiet() must
    // leave events pending. Dropping self on errors also drops all hashes.
    pub fn refresh(mut self, interval: Duration) -> Option<Self> {
        if self.started.elapsed() >= interval || !self.roots_intact() {
            return None;
        }
        let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
        let mut reader = Reader::new(&self.fd, &mut buf);
        // Bound the work even if another process is continuously writing.
        let dirty = dirty_watches(|| reader.next().map(|event| (event.wd(), event.events())))?;
        for wd in dirty {
            for parent in self.parents.get(&wd)? {
                self.directories.remove(parent);
            }
        }
        Some(self)
    }
}

// Only simple writes preserve the directory topology and watch identities.
// Moves, lost watches, queue overflow and read errors require fresh bytes.
fn dirty_watches(
    mut next: impl FnMut() -> rustix::io::Result<(i32, ReadFlags)>,
) -> Option<Vec<i32>> {
    let mut dirty = Vec::new();
    for _ in 0..4096 {
        match next() {
            Err(rustix::io::Errno::AGAIN) => return Some(dirty),
            Ok((wd, flags)) if (ReadFlags::MODIFY | ReadFlags::CLOSE_WRITE).contains(flags) => {
                dirty.push(wd);
            }
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::Errno;

    #[test]
    fn incomplete_queue_discards_even_known_changes() {
        for loss in [
            Ok((-1, ReadFlags::QUEUE_OVERFLOW)),
            Ok((2, ReadFlags::IGNORED)),
            Ok((2, ReadFlags::UNMOUNT)),
            Err(Errno::IO),
        ] {
            let mut events = [Ok((1, ReadFlags::MODIFY)), loss].into_iter();
            assert!(dirty_watches(|| events.next().unwrap_or(Err(Errno::AGAIN))).is_none());
        }
        assert!(dirty_watches(|| Ok((1, ReadFlags::MODIFY))).is_none());
    }
}
