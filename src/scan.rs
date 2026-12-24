//! "What is using my disk". Reads file sizes only; never opens or changes files.
//!
//! The first scan walks everything with `getattrlistbulk`, which returns the sizes of a whole
//! folder in one system call. Later scans ask macOS which folders changed and re-read those.

use crate::events;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr};
use std::fs;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::sync::Mutex;

/// One row of the storage list.
#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    pub path: PathBuf,
    pub label: String,
    pub bytes: u64,
    /// Has folders inside that can be shown.
    pub open: bool,
}

/// Folders are remembered individually down to this depth below a root. Everything deeper is
/// summed into its ancestor at this depth.
const DEPTH: usize = 2;

/// Folder is in iCloud only; listing it would start a download.
const SF_DATALESS: u32 = 0x4000_0000;

/// Other apps' private data: macOS would show an alarming prompt for each.
const SKIP_LIBRARY: [&str; 10] = [
    "Containers", "Group Containers", "Mail", "Messages", "Safari", "Photos", "Calendars",
    "CloudStorage", "Mobile Documents", "Daemon Containers",
];
const SKIP_EXT: [&str; 4] = ["photoslibrary", "musiclibrary", "tvlibrary", "photolibrary"];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Node {
    inode: u64,
    /// Files directly inside, or the whole subtree at `DEPTH`.
    bytes: u64,
    /// Something could not be read, so change events cannot be trusted to cover it.
    partial: bool,
}

#[derive(Clone, Default)]
pub struct Tree {
    roots: Vec<(PathBuf, String)>,
    nodes: HashMap<PathBuf, Node>,
    /// Position in the system's change log just before the tree was read.
    event: u64,
}

fn roots(home: &Path) -> Vec<(PathBuf, String)> {
    let mut v: Vec<(PathBuf, String)> = [("/Applications", "Applications"), ("/Library", "/Library"), ("/opt", "/opt")]
        .map(|(p, l)| (p.into(), l.into()))
        .into();
    let children = |dir: &Path, prefix: &str, skip: &[&str]| -> Vec<(PathBuf, String)> {
        let Ok(rd) = fs::read_dir(dir) else { return vec![] };
        rd.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| (e.path(), e.file_name().to_string_lossy().into_owned()))
            .filter(|(_, n)| !skip.contains(&n.as_str()))
            .map(|(p, n)| (p, format!("{prefix}{n}")))
            .collect()
    };
    v.extend(children(home, "~/", &["Library"]));
    v.extend(children(&home.join("Library"), "~/Library/", &SKIP_LIBRARY));
    v
}

/// Scans, reusing `old` where the system vouches nothing changed. Blocks; run it on a
/// background thread.
pub fn scan(home: &Path, old: Option<&Tree>) -> Tree {
    update(roots(home), old)
}

fn update(roots: Vec<(PathBuf, String)>, old: Option<&Tree>) -> Tree {
    // Taken before reading, so a change made meanwhile is seen again next time.
    let event = events::now();
    if let Some(old) = old {
        if let Some(changed) = events::since(old.event) {
            return refresh(roots, old, &changed, event);
        }
    }
    let jobs = roots.iter().filter_map(|(p, _)| root_job(p)).collect();
    Tree { nodes: walk(jobs), roots, event }
}

fn root_job(p: &Path) -> Option<Job> {
    let m = fs::symlink_metadata(p).ok()?;
    (m.is_dir() && m.st_flags() & SF_DATALESS == 0)
        .then(|| Job { path: p.to_path_buf(), node: p.to_path_buf(), inode: m.ino(), depth: 0 })
}

fn refresh(roots: Vec<(PathBuf, String)>, old: &Tree, changed: &events::Changes, event: u64) -> Tree {
    let mut nodes = old.nodes.clone();
    let known: HashSet<&Path> = roots.iter().map(|r| r.0.as_path()).collect();
    nodes.retain(|p, _| ancestors(p).any(|a| known.contains(a)));

    let mut dirty: HashSet<PathBuf> = old.nodes.iter().filter(|(_, n)| n.partial).map(|(p, _)| p.clone()).collect();
    for p in &changed.shallow {
        if let Some((root, depth)) = locate(p, &known) {
            // Below DEPTH, the ancestor that holds the sum.
            dirty.insert(p.ancestors().nth(depth.saturating_sub(DEPTH)).unwrap_or(root).to_path_buf());
        }
    }
    let mut jobs = Vec::new();
    for p in &changed.deep {
        // Everything under `p` is suspect, and `p` may itself be above the roots.
        nodes.retain(|n, _| !n.starts_with(p));
        dirty.retain(|n| !n.starts_with(p));
        // Re-reading the parent finds the forgotten folder again. Roots are checked below.
        if let Some((_, depth)) = locate(p, &known).filter(|l| l.1 > 0) {
            dirty.extend(p.ancestors().nth(depth.saturating_sub(DEPTH).max(1)).map(Path::to_path_buf));
        }
    }
    for (r, _) in &roots {
        match root_job(r) {
            Some(j) if nodes.get(r).is_none_or(|n| n.inode != j.inode) => {
                nodes.retain(|n, _| !n.starts_with(r));
                dirty.retain(|n| !n.starts_with(r));
                jobs.push(j);
            }
            Some(_) => {}
            None => nodes.retain(|n, _| !n.starts_with(r)),
        }
    }

    let mut buf = Buffer::new();
    let mut dirty: Vec<PathBuf> = dirty.into_iter().collect();
    dirty.sort_by_key(|p| p.components().count()); // Parents first: they may drop children.
    for p in dirty {
        let Some(node) = nodes.get(&p).copied() else { continue };
        let Some((_, depth)) = locate(&p, &known) else { continue };
        if depth == DEPTH {
            jobs.push(Job { node: p.clone(), path: p, inode: node.inode, depth });
            continue;
        }
        let mut now = HashMap::new();
        let (bytes, ok) = list(&p, &mut buf, |name, inode| {
            now.insert(p.join(name), inode);
        });
        // A folder that is gone, or replaced by another of the same name, is not the one we know.
        let stale: Vec<PathBuf> = nodes
            .iter()
            .filter(|(c, n)| c.parent() == Some(&p) && now.get(*c) != Some(&n.inode))
            .map(|(c, _)| c.clone())
            .collect();
        if !stale.is_empty() {
            nodes.retain(|n, _| !ancestors(n).any(|a| stale.iter().any(|s| s == a)));
        }
        for (path, inode) in now {
            if !nodes.contains_key(&path) {
                jobs.push(Job { node: path.clone(), path, inode, depth: depth + 1 });
            }
        }
        nodes.insert(p, Node { inode: node.inode, bytes, partial: !ok });
    }
    nodes.extend(walk(jobs));
    Tree { roots, nodes, event }
}

fn ancestors(p: &Path) -> impl Iterator<Item = &Path> {
    p.ancestors().take(DEPTH + 1)
}

/// The root containing `p` and how far below it `p` is.
fn locate<'a>(p: &'a Path, roots: &HashSet<&Path>) -> Option<(&'a Path, usize)> {
    p.ancestors().enumerate().find(|(_, a)| roots.contains(a)).map(|(i, a)| (a, i))
}

impl Tree {
    /// Contents of `dir`, or of the whole scan, largest first.
    pub fn list(&self, dir: Option<&Path>) -> Vec<Folder> {
        let mut rows: HashMap<PathBuf, Folder> = HashMap::new();
        match dir {
            None => {
                for (path, label) in &self.roots {
                    let f = Folder { path: path.clone(), label: label.clone(), bytes: 0, open: false };
                    rows.insert(path.clone(), f);
                }
                for (p, n) in &self.nodes {
                    if let Some((i, a)) = p.ancestors().enumerate().take(DEPTH + 1).find(|(_, a)| rows.contains_key(*a)) {
                        let f = rows.get_mut(a).unwrap();
                        f.bytes += n.bytes;
                        f.open |= i > 0;
                    }
                }
            }
            Some(dir) => {
                for (p, n) in &self.nodes {
                    let Ok(rest) = p.strip_prefix(dir) else { continue };
                    let (path, label, inner) = match rest.components().next() {
                        None => (dir.to_path_buf(), "Files in this folder".into(), false),
                        Some(c) => {
                            let label = c.as_os_str().to_string_lossy().into_owned();
                            (dir.join(c), label, rest.components().count() > 1)
                        }
                    };
                    let f = rows.entry(path.clone()).or_insert(Folder { path, label, bytes: 0, open: false });
                    f.bytes += n.bytes;
                    f.open |= inner;
                }
            }
        }
        let mut v: Vec<Folder> = rows.into_values().filter(|f| f.bytes > 0).collect();
        v.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
        v
    }
}

// ---- Walking ----

struct Job {
    path: PathBuf,
    /// The remembered folder this one's size is added to.
    node: PathBuf,
    inode: u64,
    depth: usize,
}

fn walk(jobs: Vec<Job>) -> HashMap<PathBuf, Node> {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(threads());
    let pending = AtomicUsize::new(jobs.len());
    let queue = Mutex::new(jobs);
    let waiting = AtomicUsize::new(0);
    let done: Mutex<HashMap<PathBuf, Node>> = Mutex::default();
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let mut buf = Buffer::new();
                let mut mine: Vec<Job> = Vec::new();
                let mut sums: HashMap<PathBuf, Node> = HashMap::new();
                loop {
                    let Some(job) = mine.pop().or_else(|| queue.lock().unwrap().pop()) else {
                        if pending.load(Acquire) == 0 {
                            break;
                        }
                        waiting.fetch_add(1, Relaxed);
                        std::thread::sleep(std::time::Duration::from_micros(50));
                        waiting.fetch_sub(1, Relaxed);
                        continue;
                    };
                    let before = mine.len();
                    let (bytes, ok) = list(&job.path, &mut buf, |name, inode| {
                        let path = job.path.join(name);
                        let node = if job.depth < DEPTH { path.clone() } else { job.node.clone() };
                        mine.push(Job { path, node, inode, depth: job.depth + 1 });
                    });
                    pending.fetch_add(mine.len() - before, AcqRel);
                    // Several workers may add to the same node; only the folder itself knows
                    // the inode.
                    let inode = if job.depth <= DEPTH { job.inode } else { 0 };
                    add(&mut sums, job.node, Node { inode, bytes, partial: !ok });
                    pending.fetch_sub(1, AcqRel);
                    // Hand the oldest, usually largest, half to idle workers.
                    if mine.len() > 1 && waiting.load(Relaxed) > 0 {
                        let half = mine.len() / 2;
                        queue.lock().unwrap().extend(mine.drain(..half));
                    }
                }
                let mut all = done.lock().unwrap();
                sums.into_iter().for_each(|(k, v)| add(&mut all, k, v));
            });
        }
    });
    done.into_inner().unwrap()
}

#[cfg(not(test))]
fn threads() -> usize {
    8
}
#[cfg(test)]
fn threads() -> usize {
    std::env::var("SCAN_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(8)
}

fn add(map: &mut HashMap<PathBuf, Node>, key: PathBuf, n: Node) {
    let e = map.entry(key).or_insert(Node { inode: 0, bytes: 0, partial: false });
    e.inode |= n.inode;
    e.bytes += n.bytes;
    e.partial |= n.partial;
}

struct Buffer(Vec<u64>); // u64 for alignment.

impl Buffer {
    fn new() -> Self {
        Buffer(vec![0; 16 * 1024])
    }
}

/// Reads one folder: bytes allocated to the files directly inside, and whether all of it could
/// be read. Calls `dir` with the name and inode of each subfolder worth entering. Symlinks are
/// not followed and other volumes are not entered.
fn list(path: &Path, buf: &mut Buffer, mut dir: impl FnMut(&OsStr, u64)) -> (u64, bool) {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return (0, false) };
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c.as_ptr(), flags) };
    if fd < 0 {
        return (0, false);
    }
    const ERROR: u32 = 0x2000_0000; // ATTR_CMN_ERROR, missing from libc.
    let mut want = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS
            | ERROR
            | libc::ATTR_CMN_NAME
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_FLAGS
            | libc::ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: libc::ATTR_DIR_MOUNTSTATUS,
        fileattr: libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_ALLOCSIZE,
        forkattr: 0,
    };
    let (mut total, mut ok) = (0, true);
    loop {
        let size = buf.0.len() * 8;
        let n = unsafe {
            libc::getattrlistbulk(fd, &mut want as *mut _ as *mut _, buf.0.as_mut_ptr().cast(), size, 0)
        };
        if n <= 0 {
            ok &= n == 0;
            break;
        }
        let bytes = unsafe { std::slice::from_raw_parts(buf.0.as_ptr().cast::<u8>(), size) };
        let mut at = 0;
        for _ in 0..n {
            let Some(e) = entry(&bytes[at.min(size)..]) else {
                ok = false;
                break;
            };
            at += e.len;
            match e.kind {
                Kind::Error => ok = false,
                Kind::File(b) => total += b,
                Kind::Dir if e.flags & SF_DATALESS == 0 && !private(e.name) => dir(e.name, e.inode),
                Kind::Dir | Kind::Skip => {}
            }
        }
    }
    unsafe { libc::close(fd) };
    (total, ok)
}

fn private(name: &OsStr) -> bool {
    Path::new(name).extension().is_some_and(|x| SKIP_EXT.iter().any(|s| x == *s))
}

enum Kind {
    Error,
    File(u64),
    Dir,
    Skip,
}

struct Entry<'a> {
    len: usize,
    name: &'a OsStr,
    inode: u64,
    flags: u32,
    kind: Kind,
}

/// Decodes one record. Attributes are packed in bit order, and only those the file system
/// returned are present. Every read is bounds-checked.
fn entry(b: &[u8]) -> Option<Entry<'_>> {
    let u32_at = |i: usize| Some(u32::from_ne_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let u64_at = |i: usize| Some(u64::from_ne_bytes(b.get(i..i + 8)?.try_into().ok()?));
    let len = u32_at(0)? as usize;
    if len < 24 || len > b.len() {
        return None;
    }
    let (common, dirs, files) = (u32_at(4)?, u32_at(12)?, u32_at(16)?);
    let mut at = 24;
    let mut failed = false;
    if common & 0x2000_0000 != 0 {
        failed = u32_at(at)? != 0;
        at += 4;
    }
    let mut name = OsStr::new("");
    if common & libc::ATTR_CMN_NAME != 0 {
        let start = at.checked_add_signed(u32_at(at)? as i32 as isize)?;
        let size = u32_at(at + 4)? as usize; // Includes the trailing NUL.
        name = OsStr::from_bytes(b.get(start..start + size.checked_sub(1)?)?);
        at += 8;
    }
    let mut kind = 0;
    if common & libc::ATTR_CMN_OBJTYPE != 0 {
        kind = u32_at(at)?;
        at += 4;
    }
    let mut flags = 0;
    if common & libc::ATTR_CMN_FLAGS != 0 {
        flags = u32_at(at)?;
        at += 4;
    }
    let mut inode = 0;
    if common & libc::ATTR_CMN_FILEID != 0 {
        inode = u64_at(at)?;
        at += 8;
    }
    const VDIR: u32 = 2;
    let kind = if failed {
        Kind::Error
    } else if kind == VDIR {
        // Non-zero: another volume is mounted here, or would be on access.
        let mount = dirs & libc::ATTR_DIR_MOUNTSTATUS != 0 && u32_at(at)? != 0;
        if mount || name.is_empty() { Kind::Skip } else { Kind::Dir }
    } else {
        let mut links = 1;
        if files & libc::ATTR_FILE_LINKCOUNT != 0 {
            links = u32_at(at)?.max(1);
            at += 4;
        }
        let size = if files & libc::ATTR_FILE_ALLOCSIZE != 0 { u64_at(at)? } else { 0 };
        // Each name of a hard-linked file carries its share, so the total comes out right
        // whatever order folders are read in.
        Kind::File(size / links as u64)
    };
    Some(Entry { len, name, inode, flags, kind })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const MB: usize = 1 << 20;

    struct Temp(PathBuf);
    impl Temp {
        fn new(name: &str) -> Self {
            // Change events carry resolved paths (/private/var…).
            let base = std::env::temp_dir().canonicalize().unwrap();
            let p = base.join(format!("mac-monitor-{name}-{}", std::process::id()));
            fs::create_dir_all(&p).unwrap();
            Temp(p)
        }
        fn file(&self, path: &str, mb: usize) {
            let p = self.0.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, vec![1u8; mb * MB]).unwrap();
        }
        fn roots(&self) -> Vec<(PathBuf, String)> {
            vec![(self.0.clone(), "t".into())]
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mb(t: &Tree) -> u64 {
        (t.list(None).iter().map(|f| f.bytes).sum::<u64>() + MB as u64 / 2) / MB as u64
    }

    #[test]
    fn counts_once_and_never_leaves_the_folder() {
        let t = Temp::new("count");
        t.file("a/b/c/d/e/f", 2);
        t.file("other/g", 3);
        fs::hard_link(t.0.join("a/b/c/d/e/f"), t.0.join("a/same")).unwrap();
        std::os::unix::fs::symlink(t.0.join("other"), t.0.join("a/link")).unwrap();
        let tree = update(vec![(t.0.join("a"), "a".into()), (t.0.join("missing"), "m".into())], None);
        assert_eq!(mb(&tree), 2);
        assert_eq!(tree.list(None).len(), 1);
    }

    #[test]
    fn folders_can_be_opened() {
        let t = Temp::new("open");
        t.file("x/y/z/f", 3);
        t.file("x/f", 1);
        t.file("w/f", 2);
        let tree = update(t.roots(), None);
        let names = |d: Option<&Path>| -> Vec<(String, u64, bool)> {
            tree.list(d).into_iter().map(|f| (f.label, f.bytes >> 20, f.open)).collect()
        };
        assert_eq!(names(None), [("t".into(), 6, true)]);
        assert_eq!(names(Some(&t.0)), [("x".into(), 4, true), ("w".into(), 2, false)]);
        let x = t.0.join("x");
        assert_eq!(names(Some(&x)), [("y".into(), 3, false), ("Files in this folder".into(), 1, false)]);
    }

    #[test]
    fn rescans_match_a_full_scan_after_every_kind_of_change() {
        let t = Temp::new("rescan");
        t.file("a/b/c/d/f", 1);
        t.file("a/b2/f", 1);
        t.file("k/f", 1);
        std::thread::sleep(Duration::from_millis(300));
        let mut tree = update(t.roots(), None);
        assert_eq!(mb(&tree), 3);
        let changes: [(&str, &dyn Fn()); 7] = [
            ("deep file", &|| t.file("a/b/c/d/g", 2)),
            ("new nested folders", &|| t.file("n/o/p/q/f", 4)),
            ("delete folder", &|| fs::remove_dir_all(t.0.join("a/b2")).unwrap()),
            ("file at top", &|| t.file("top", 1)),
            ("move folder", &|| fs::rename(t.0.join("n/o"), t.0.join("k/o")).unwrap()),
            ("swap folder for another of the same name", &|| {
                fs::rename(t.0.join("a"), t.0.join("gone")).unwrap();
                fs::rename(t.0.join("k"), t.0.join("a")).unwrap();
            }),
            ("shrink", &|| fs::write(t.0.join("top"), b"x").unwrap()),
        ];
        for (what, change) in changes {
            change();
            let full = update(t.roots(), None);
            // The change log is written with a short delay.
            let start = Instant::now();
            loop {
                tree = update(t.roots(), Some(&tree));
                if tree.nodes == full.nodes {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(5), "{what}: {:#?}\n{:#?}", tree.nodes, full.nodes);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    #[test]
    fn suspect_subtrees_are_read_again() {
        let t = Temp::new("deep");
        t.file("a/b/c/d/f", 1);
        let before = update(t.roots(), None);
        t.file("a/b/c/d/g", 2);
        let full = update(t.roots(), None);
        for p in ["", "a", "a/b", "a/b/c", "a/b/c/d"] {
            let p = if p.is_empty() { t.0.parent().unwrap().to_path_buf() } else { t.0.join(p) };
            let c = events::Changes { shallow: vec![], deep: vec![p.clone()] };
            assert_eq!(refresh(t.roots(), &before, &c, 0).nodes, full.nodes, "{p:?}");
        }
    }

    #[test]
    fn malformed_records_are_rejected() {
        assert!(entry(&[]).is_none());
        assert!(entry(&[255; 64]).is_none());
        let mut b = [0u8; 40];
        b[0] = 40;
        b[4] = libc::ATTR_CMN_NAME as u8;
        b[24..28].copy_from_slice(&i32::MIN.to_ne_bytes());
        assert!(entry(&b).is_none());
    }

    /// SCAN_DIR=~/projects cargo test --release real_folder -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_folder() {
        let roots = vec![(PathBuf::from(std::env::var("SCAN_DIR").unwrap()), "x".into())];
        let t = Instant::now();
        let tree = update(roots.clone(), None);
        println!("full: {} MB, {} nodes in {:?}", mb(&tree), tree.nodes.len(), t.elapsed());
        for _ in 0..3 {
            let t = Instant::now();
            let again = update(roots.clone(), Some(&tree));
            println!("again: {} MB in {:?}", mb(&again), t.elapsed());
        }
    }
}
