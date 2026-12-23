//! Keeps a directory collection current after its initial scan.
//!
//! Inotify events and the periodic pass only decide *which* directories to
//! list. Listing them with the scanner's filter rules decides what changed.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use crate::{
    app::{SourceRevision, is_supported_image},
    scan,
};

/// Event polling interval; a tick without events ends a burst.
const TICK: Duration = Duration::from_millis(200);
/// Longest time a continuous burst can postpone a listing.
const MAX_BURST: Duration = Duration::from_secs(1);
/// Listings pause for this multiple of their own duration.
const DIRTY_COST_FACTOR: u32 = 10;
const POLL_COST_FACTOR: u32 = 20;
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_PAUSE: Duration = Duration::from_secs(60);
/// Absence required before removal, so replacements keep their entry.
const REMOVAL_GRACE: Duration = Duration::from_secs(2);
const MAX_WATCHES: usize = 16_384;
const BATCH_ENTRIES: usize = 256;
const CHANNEL_BATCHES: usize = 16;

#[derive(Debug)]
pub(crate) enum CollectionChange {
    Added(Vec<(PathBuf, SourceRevision)>),
    Removed(Vec<Arc<Path>>),
}

/// Handle of the monitor thread, which stops when this is dropped.
pub(crate) struct CollectionMonitor {
    changes: mpsc::Receiver<CollectionChange>,
    _control: mpsc::Sender<()>,
}

impl CollectionMonitor {
    /// Monitors `root`; `known` are the paths the collection already contains.
    pub(crate) fn start(root: PathBuf, known: Vec<Arc<Path>>) -> Self {
        Self::start_with(root, known, Watcher::new)
    }

    fn start_with(
        root: PathBuf,
        known: Vec<Arc<Path>>,
        watcher: impl FnOnce() -> Option<Watcher> + Send + 'static,
    ) -> Self {
        let (sender, changes) = mpsc::sync_channel(CHANNEL_BATCHES);
        let (control, stop) = mpsc::channel();
        thread::Builder::new()
            .name("red-table-monitor".into())
            .spawn(move || {
                // Either a dropped receiver or a dropped control ends the run.
                let _ = Worker::new(root, known, watcher(), sender, stop).run();
            })
            .expect("collection monitor should start");
        Self {
            changes,
            _control: control,
        }
    }

    /// Next available change, without waiting.
    pub(crate) fn try_next(&self) -> Option<CollectionChange> {
        self.changes.try_recv().ok()
    }
}

/// The browser is gone and the monitor must end.
struct Stopped;

struct Worker {
    root: PathBuf,
    device: Option<u64>,
    watcher: Option<Watcher>,
    /// Every monitored directory, with its watch or `None` when it is polled.
    directories: HashMap<PathBuf, Option<i32>>,
    /// Known images by parent directory.
    files: HashMap<PathBuf, HashSet<Arc<Path>>>,
    missing: HashMap<Arc<Path>, Instant>,
    dirty: HashSet<PathBuf>,
    /// Time the current pass waited for the interface, not for the filesystem.
    waited: Duration,
    sender: mpsc::SyncSender<CollectionChange>,
    stop: mpsc::Receiver<()>,
}

impl Worker {
    fn new(
        root: PathBuf,
        known: Vec<Arc<Path>>,
        watcher: Option<Watcher>,
        sender: mpsc::SyncSender<CollectionChange>,
        stop: mpsc::Receiver<()>,
    ) -> Self {
        let mut files: HashMap<PathBuf, HashSet<Arc<Path>>> = HashMap::new();
        for path in known {
            let Some(parent) = path.parent() else {
                continue;
            };
            if let Some(siblings) = files.get_mut(parent) {
                siblings.insert(path);
            } else {
                files.insert(parent.to_path_buf(), HashSet::from([path]));
            }
        }
        Self {
            device: device(&root),
            dirty: HashSet::from([root.clone()]),
            root,
            watcher,
            directories: HashMap::new(),
            files,
            missing: HashMap::new(),
            waited: Duration::ZERO,
            sender,
            stop,
        }
    }

    fn run(mut self) -> Result<(), Stopped> {
        let cost = self.list_dirty()?;
        let mut next_listing = Instant::now();
        let mut next_poll = next_listing + poll_pause(cost);
        let mut burst_started = None;
        loop {
            match self.stop.recv_timeout(TICK) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Stopped),
            }
            let quiet = !self.read_events();
            let now = Instant::now();
            if !self.dirty.is_empty() {
                let burst = *burst_started.get_or_insert(now);
                if now >= next_listing && (quiet || now.duration_since(burst) >= MAX_BURST) {
                    burst_started = None;
                    let cost = self.list_dirty()?;
                    next_listing = Instant::now() + pause(cost, DIRTY_COST_FACTOR);
                }
            }
            if Instant::now() >= next_poll {
                let polled = self
                    .directories
                    .iter()
                    .filter(|(_, watch)| watch.is_none())
                    .map(|(directory, _)| directory.clone())
                    .collect::<Vec<_>>();
                let mut cost = Duration::ZERO;
                if !polled.is_empty() {
                    self.dirty.extend(polled);
                    cost = self.list_dirty()?;
                }
                next_poll = Instant::now() + poll_pause(cost);
            }
            self.confirm_missing()?;
        }
    }

    /// Lists every dirty directory and descends into unknown ones. Returns the
    /// time spent on it, without waiting for a busy interface.
    fn list_dirty(&mut self) -> Result<Duration, Stopped> {
        let started = Instant::now();
        self.waited = Duration::ZERO;
        let mut queue = self.dirty.drain().collect::<Vec<_>>();
        while let Some(directory) = queue.pop() {
            if matches!(self.stop.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                return Err(Stopped);
            }
            self.list(&directory, &mut queue)?;
        }
        Ok(started.elapsed().saturating_sub(self.waited))
    }

    fn list(&mut self, directory: &Path, queue: &mut Vec<PathBuf>) -> Result<(), Stopped> {
        // Watching first means a file created during the listing is not lost.
        self.watch(directory);
        let mut complete = true;
        let mut seen = HashSet::new();
        for result in scan::walker(directory).max_depth(Some(1)).build() {
            match result {
                Ok(entry) if entry.depth() == 0 => {}
                Ok(entry) => {
                    let kind = entry.file_type();
                    if kind.is_some_and(|kind| kind.is_dir()) {
                        if !self.directories.contains_key(entry.path()) {
                            queue.push(entry.into_path());
                        }
                    } else if kind.is_some_and(|kind| kind.is_file())
                        && is_supported_image(entry.path())
                    {
                        seen.insert(entry.into_path());
                    }
                }
                Err(_) => complete = false,
            }
        }
        if !complete && is_absent(directory) {
            self.forget(directory);
            complete = true;
        }

        let now = Instant::now();
        if let Some(known) = self.files.get(directory) {
            for path in known {
                if seen.remove(&**path) {
                    self.missing.remove(path);
                } else if complete {
                    self.missing.entry(Arc::clone(path)).or_insert(now);
                }
            }
        }
        // Only paths unknown so far are left; known ones need no metadata I/O.
        let mut added = Vec::new();
        for path in seen {
            let Ok(revision) = scan::revision_for(&path) else {
                continue;
            };
            self.files
                .entry(directory.to_path_buf())
                .or_default()
                .insert(Arc::from(path.as_path()));
            added.push((path, revision));
            if added.len() == BATCH_ENTRIES {
                self.send(CollectionChange::Added(std::mem::take(&mut added)))?;
            }
        }
        if !added.is_empty() {
            self.send(CollectionChange::Added(added))?;
        }
        Ok(())
    }

    fn send(&mut self, change: CollectionChange) -> Result<(), Stopped> {
        let started = Instant::now();
        let result = self.sender.send(change).map_err(|_| Stopped);
        self.waited += started.elapsed();
        result
    }

    /// Reports files that stayed absent for the whole grace period.
    fn confirm_missing(&mut self) -> Result<(), Stopped> {
        let now = Instant::now();
        let due = self
            .missing
            .iter()
            .filter(|(_, since)| now.duration_since(**since) >= REMOVAL_GRACE)
            .map(|(path, _)| Arc::clone(path))
            .collect::<Vec<_>>();
        if due.is_empty() {
            return Ok(());
        }
        // An unmounted or vanished root says nothing about its files.
        let root_device = device(&self.root);
        if root_device.is_none() || root_device != self.device {
            for path in due {
                self.missing.insert(path, now);
            }
            return Ok(());
        }
        let mut removed = Vec::new();
        for path in due {
            self.missing.remove(&path);
            if !is_absent(&path) {
                continue;
            }
            if let Some(parent) = path.parent()
                && let Some(siblings) = self.files.get_mut(parent)
            {
                siblings.remove(&path);
                if siblings.is_empty() {
                    self.files.remove(parent);
                }
            }
            removed.push(path);
        }
        if removed.is_empty() {
            return Ok(());
        }
        self.send(CollectionChange::Removed(removed))
    }

    fn watch(&mut self, directory: &Path) {
        if matches!(self.directories.get(directory), Some(Some(_))) {
            return;
        }
        let watch = self
            .watcher
            .as_mut()
            .and_then(|watcher| watcher.watch(directory));
        self.directories.insert(directory.to_path_buf(), watch);
    }

    /// Stops monitoring a directory. The root stays polled so it can return.
    fn forget(&mut self, directory: &Path) {
        if let Some(Some(watch)) = self.directories.remove(directory)
            && let Some(watcher) = &mut self.watcher
        {
            watcher.unwatch(watch);
        }
        if directory == self.root {
            self.directories.insert(self.root.clone(), None);
        }
    }

    /// Marks directories named by pending events. Returns whether any arrived.
    fn read_events(&mut self) -> bool {
        let Some(watcher) = &mut self.watcher else {
            return false;
        };
        let events = watcher.read();
        let any = !events.is_empty();
        for event in events {
            match event {
                WatchEvent::Changed(directory) => {
                    self.dirty.insert(directory);
                }
                // The watches below follow the moved inodes, so their paths
                // are wrong now. Listing the old paths finds them absent.
                WatchEvent::Detached(directory) => {
                    let below = self
                        .directories
                        .keys()
                        .filter(|path| path.starts_with(&directory))
                        .cloned()
                        .collect::<Vec<_>>();
                    for path in below {
                        self.forget(&path);
                        self.dirty.insert(path);
                    }
                }
                WatchEvent::Overflow => {
                    self.dirty.extend(self.directories.keys().cloned());
                }
            }
        }
        any
    }
}

fn pause(cost: Duration, factor: u32) -> Duration {
    cost.saturating_mul(factor).min(MAX_PAUSE)
}

/// Pause between periodic passes: slow or large trees are listed less often.
fn poll_pause(cost: Duration) -> Duration {
    pause(cost, POLL_COST_FACTOR).max(MIN_POLL_INTERVAL)
}

/// Whether `path` certainly does not exist; other failures are not evidence.
fn is_absent(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    })
}

#[cfg(unix)]
fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|metadata| metadata.dev())
}

#[cfg(not(unix))]
fn device(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|_| 0)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Eq, PartialEq)]
enum WatchEvent {
    /// The contents of a directory changed.
    Changed(PathBuf),
    /// A directory was moved away or its watch ended.
    Detached(PathBuf),
    /// The kernel dropped events.
    Overflow,
}

#[cfg(target_os = "linux")]
struct Watcher {
    inotify: rustix::fd::OwnedFd,
    paths: HashMap<i32, PathBuf>,
    limit: usize,
}

#[cfg(target_os = "linux")]
impl Watcher {
    fn new() -> Option<Self> {
        use rustix::fs::inotify::{CreateFlags, init};
        Some(Self {
            inotify: init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).ok()?,
            paths: HashMap::new(),
            limit: MAX_WATCHES,
        })
    }

    /// Watches a directory, or returns `None` when it has to be polled.
    fn watch(&mut self, directory: &Path) -> Option<i32> {
        use rustix::fs::inotify::{WatchFlags, add_watch};
        if self.paths.len() >= self.limit || !has_reliable_events(directory) {
            return None;
        }
        let watch = add_watch(
            &self.inotify,
            directory,
            WatchFlags::CREATE
                | WatchFlags::CLOSE_WRITE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR
                | WatchFlags::DONT_FOLLOW,
        )
        .ok()?;
        self.paths.insert(watch, directory.to_path_buf());
        Some(watch)
    }

    fn unwatch(&mut self, watch: i32) {
        // Fails harmlessly when the kernel already ended the watch.
        let _ = rustix::fs::inotify::remove_watch(&self.inotify, watch);
        self.paths.remove(&watch);
    }

    /// Takes the pending events, combining repeated changes of a directory.
    fn read(&mut self) -> Vec<WatchEvent> {
        use rustix::fs::inotify::{ReadFlags, Reader};
        use std::{ffi::OsStr, mem::MaybeUninit, os::unix::ffi::OsStrExt};

        let mut buffer = [MaybeUninit::uninit(); 16 * 1024];
        let mut reader = Reader::new(&self.inotify, &mut buffer);
        let mut changed = HashSet::new();
        let mut events = Vec::new();
        // Bounded, so a permanent event stream cannot hold the thread here.
        for _ in 0..65_536 {
            let Ok(event) = reader.next() else {
                break;
            };
            let flags = event.events();
            if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                events.push(WatchEvent::Overflow);
                continue;
            }
            // Watches removed by `unwatch` can still have queued events.
            let Some(directory) = self.paths.get(&event.wd()) else {
                continue;
            };
            if flags.intersects(ReadFlags::IGNORED | ReadFlags::MOVE_SELF) {
                events.push(WatchEvent::Detached(directory.clone()));
                continue;
            }
            if flags.contains(ReadFlags::MOVED_FROM | ReadFlags::ISDIR)
                && let Some(name) = event.file_name()
            {
                events.push(WatchEvent::Detached(
                    directory.join(OsStr::from_bytes(name.to_bytes())),
                ));
            }
            if changed.insert(event.wd()) {
                events.push(WatchEvent::Changed(directory.clone()));
            }
        }
        events
    }
}

/// Whether inotify sees every change below `directory`. Network and FUSE
/// filesystems can change without the local kernel noticing.
#[cfg(target_os = "linux")]
fn has_reliable_events(directory: &Path) -> bool {
    // The width and sign of `f_type` differ between targets; magic numbers are
    // 32 bits wide.
    #[allow(clippy::unnecessary_cast)]
    rustix::fs::statfs(directory).is_ok_and(|stat| !is_remote_filesystem(stat.f_type as u32))
}

#[cfg(target_os = "linux")]
const fn is_remote_filesystem(magic: u32) -> bool {
    matches!(
        magic,
        0x6969 // NFS
            | 0x517B // SMB
            | 0xFF53_4D42 // CIFS
            | 0xFE53_4D42 // SMB2
            | 0x6573_5546 // FUSE, including sshfs and rclone
            | 0x0102_1997 // 9P, including WSL and virtual machines
            | 0x00C3_6400 // Ceph
            | 0x5346_414F // AFS
            | 0x6B41_4653 // kAFS
            | 0x7375_7245 // Coda
            | 0x564C // NCP
            | 0x786F_4256 // VirtualBox shared folders
            | 0x0BD0_0BD0 // Lustre
            | 0x0116_1970 // GFS2
            | 0x7461_636F // OCFS2
    )
}

/// Other systems use periodic listings only.
#[cfg(not(target_os = "linux"))]
struct Watcher;

#[cfg(not(target_os = "linux"))]
impl Watcher {
    fn new() -> Option<Self> {
        None
    }

    fn watch(&mut self, _: &Path) -> Option<i32> {
        None
    }

    fn unwatch(&mut self, _: i32) {}

    fn read(&mut self) -> Vec<WatchEvent> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, time::SystemTime};

    use super::*;

    struct Fixture {
        base: PathBuf,
        root: PathBuf,
        monitor: Option<CollectionMonitor>,
        collection: BTreeSet<PathBuf>,
        removed: usize,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base = std::env::temp_dir().join(format!(
                "red-table-monitor-{name}-{}-{nonce}",
                std::process::id()
            ));
            let root = base.join("root");
            fs::create_dir_all(&root).unwrap();
            Self {
                base,
                root,
                monitor: None,
                collection: BTreeSet::new(),
                removed: 0,
            }
        }

        fn write(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"image").unwrap();
            path
        }

        fn start(&mut self, watcher: fn() -> Option<Watcher>) {
            let known = self.collection.iter().map(|path| Arc::from(path.as_path()));
            self.monitor = Some(CollectionMonitor::start_with(
                self.root.clone(),
                known.collect(),
                watcher,
            ));
        }

        fn drain(&mut self) {
            while let Some(change) = self.monitor.as_ref().unwrap().try_next() {
                match change {
                    CollectionChange::Added(batch) => {
                        assert!(batch.len() <= BATCH_ENTRIES);
                        for (path, _) in batch {
                            assert!(self.collection.insert(path), "a path was added twice");
                        }
                    }
                    CollectionChange::Removed(paths) => {
                        self.removed += paths.len();
                        for path in paths {
                            assert!(self.collection.remove(&*path), "unknown path removed");
                        }
                    }
                }
            }
        }

        fn wait_for(&mut self, expected: &[&Path]) {
            let expected = expected
                .iter()
                .map(|path| path.to_path_buf())
                .collect::<BTreeSet<_>>();
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                self.drain();
                if self.collection == expected {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "expected {expected:?}, found {:?}",
                    self.collection
                );
                thread::sleep(Duration::from_millis(20));
            }
        }

        fn observe(&mut self, duration: Duration) {
            let deadline = Instant::now() + duration;
            while Instant::now() < deadline {
                self.drain();
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.monitor = None;
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn follows_changes(name: &str, watcher: fn() -> Option<Watcher>) {
        let mut fixture = Fixture::new(name);
        let first = fixture.write("first.png");
        fixture.collection.insert(first.clone());
        // Created between the initial scan and the start of the monitor.
        let gap = fixture.write("album/gap.jpg");
        fixture.write("album/notes.txt");
        fixture.start(watcher);
        fixture.wait_for(&[&first, &gap]);

        let second = fixture.write("album/second.png");
        let nested = fixture.write("new/deep/tree/nested.webp");
        fixture.wait_for(&[&first, &gap, &second, &nested]);

        fs::remove_file(&second).unwrap();
        fs::remove_dir_all(fixture.root.join("new")).unwrap();
        fixture.wait_for(&[&first, &gap]);

        // A moved tree keeps being monitored at its new location.
        fs::rename(fixture.root.join("album"), fixture.root.join("moved")).unwrap();
        let moved = fixture.root.join("moved/gap.jpg");
        fixture.wait_for(&[&first, &moved]);
        let after_move = fixture.write("moved/after.png");
        let old_name = fixture.write("album/again.png");
        fixture.wait_for(&[&first, &moved, &after_move, &old_name]);
    }

    #[test]
    fn event_monitoring_follows_created_deleted_and_moved_trees() {
        follows_changes("events", Watcher::new);
    }

    #[test]
    fn periodic_monitoring_follows_created_deleted_and_moved_trees() {
        follows_changes("polling", || None);
    }

    #[test]
    fn replaced_files_and_a_lost_root_do_not_remove_entries() {
        let mut fixture = Fixture::new("retain");
        let image = fixture.write("image.png");
        fixture.collection.insert(image.clone());
        fixture.start(Watcher::new);
        fixture.observe(Duration::from_millis(400));

        fs::remove_file(&image).unwrap();
        fixture.observe(Duration::from_millis(700));
        fixture.write("image.png");
        fixture.observe(REMOVAL_GRACE + TICK * 3);
        assert_eq!(fixture.removed, 0);

        let away = fixture.base.join("away");
        fs::rename(&fixture.root, &away).unwrap();
        fixture.observe(REMOVAL_GRACE * 2 + TICK * 3);
        assert_eq!(fixture.removed, 0);

        // The returned root is monitored again.
        fs::rename(&away, &fixture.root).unwrap();
        let late = fixture.write("late.png");
        fixture.wait_for(&[&image, &late]);
        assert_eq!(fixture.removed, 0);
    }

    #[test]
    fn scanner_ignore_rules_apply_to_later_files() {
        let mut fixture = Fixture::new("ignore");
        fs::write(fixture.root.join(".ignore"), "private*\n").unwrap();
        fs::create_dir(fixture.root.join("album")).unwrap();
        fixture.start(Watcher::new);
        fixture.observe(Duration::from_millis(400));
        fixture.write("album/private.png");
        fixture.write("private/image.png");
        let public = fixture.write("album/public.png");
        fixture.wait_for(&[&public]);
        fixture.observe(Duration::from_millis(600));
        assert_eq!(fixture.collection.len(), 1);
    }

    #[test]
    fn large_directories_arrive_in_bounded_batches() {
        let mut fixture = Fixture::new("large");
        fixture.start(Watcher::new);
        fixture.observe(Duration::from_millis(400));
        let paths = (0..5_000)
            .map(|index| fixture.write(&format!("bulk/{index}.png")))
            .collect::<Vec<_>>();
        // The full channel blocks the monitor until the interface returns.
        thread::sleep(Duration::from_secs(3));
        let expected = paths.iter().map(PathBuf::as_path).collect::<Vec<_>>();
        fixture.wait_for(&expected);
    }

    #[test]
    fn a_busy_interface_does_not_lengthen_the_pause() {
        let fixture = Fixture::new("busy");
        for index in 0..=BATCH_ENTRIES {
            fixture.write(&format!("{index}.png"));
        }
        let (sender, changes) = mpsc::sync_channel(0);
        let (_control, stop) = mpsc::channel();
        let mut worker = Worker::new(fixture.root.clone(), Vec::new(), None, sender, stop);
        let delay = Duration::from_millis(1_500);
        let interface = thread::spawn(move || {
            thread::sleep(delay);
            changes.iter().count()
        });
        let started = Instant::now();
        let Ok(cost) = worker.list_dirty() else {
            panic!("the interface is still connected");
        };
        assert!(started.elapsed() >= delay);
        assert!(cost + delay <= started.elapsed() + Duration::from_millis(50));
        drop(worker);
        assert_eq!(interface.join().unwrap(), 2);
    }

    #[test]
    fn pauses_grow_with_cost_within_their_bounds() {
        assert_eq!(poll_pause(Duration::from_millis(1)), MIN_POLL_INTERVAL);
        assert_eq!(
            poll_pause(Duration::from_millis(500)),
            Duration::from_secs(10)
        );
        assert_eq!(poll_pause(Duration::from_secs(30)), MAX_PAUSE);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directories_beyond_the_watch_limit_are_polled() {
        let mut fixture = Fixture::new("limit");
        fs::create_dir(fixture.root.join("album")).unwrap();
        fixture.start(|| {
            Watcher::new().map(|watcher| Watcher {
                limit: 1,
                ..watcher
            })
        });
        fixture.observe(Duration::from_millis(400));
        let image = fixture.write("album/image.png");
        fixture.wait_for(&[&image]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn network_and_fuse_filesystems_are_polled() {
        for magic in [0x6969, 0xFF53_4D42, 0xFE53_4D42, 0x6573_5546] {
            assert!(is_remote_filesystem(magic));
        }
        // ext4, Btrfs, XFS, tmpfs, and overlayfs.
        for magic in [0xEF53, 0x9123_683E, 0x5846_5342, 0x0102_1994, 0x794C_7630] {
            assert!(!is_remote_filesystem(magic));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_event_overflow_lists_every_directory() {
        let fixture = Fixture::new("overflow");
        let (sender, _changes) = mpsc::sync_channel(CHANNEL_BATCHES);
        let (_control, stop) = mpsc::channel();
        fs::create_dir(fixture.root.join("album")).unwrap();
        let mut worker = Worker::new(
            fixture.root.clone(),
            Vec::new(),
            Watcher::new(),
            sender,
            stop,
        );
        assert!(worker.list_dirty().is_ok());
        assert!(worker.dirty.is_empty());
        // Overflow the kernel queue with alternating names, which it cannot merge.
        let limit = fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
            .unwrap()
            .trim()
            .parse::<usize>()
            .unwrap();
        if limit > 100_000 {
            return;
        }
        let path = fixture.root.join("busy.txt");
        for _ in 0..=limit / 2 {
            fs::write(&path, b"").unwrap();
            fs::remove_file(&path).unwrap();
        }
        assert!(worker.read_events());
        assert_eq!(worker.dirty.len(), 2);
    }
}
