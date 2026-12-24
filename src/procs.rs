//! Per-process usage, grouped by app, plus the only code in this program that ends a process.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

/// A process instance. macOS reuses PIDs; the start time tells the old owner from the new one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Ident {
    pub pid: i32,
    pub start: (u64, u64),
}

#[derive(Clone, Debug)]
pub struct Group {
    /// Stable between samples: the app bundle path, or pid and start time.
    pub key: String,
    pub name: String,
    /// Bundle path for the icon; `None` for plain processes.
    pub app: Option<String>,
    pub ids: Vec<Ident>,
    /// The process to ask when quitting politely.
    pub main: Ident,
    /// 100 = one core fully busy.
    pub cpu: f64,
    pub mem: u64,
    /// Bytes per second, read + write.
    pub disk: f64,
    /// Belongs to macOS or another user, so it cannot be ended from here.
    pub protected: bool,
}

struct Info {
    name: String,
    path: String,
}

#[derive(Clone)]
struct Raw {
    id: Ident,
    ppid: i32,
    own: bool,
    cpu_ns: u64,
    mem: u64,
    disk: u64,
    /// Per second since the previous reading; filled in by `Counters`.
    cpu_rate: f64,
    disk_rate: f64,
}

/// Turns running totals into rates.
#[derive(Default)]
struct Counters {
    prev: HashMap<Ident, (u64, u64)>,
    at: Option<Instant>,
}

impl Counters {
    fn rate(&mut self, raws: &mut [Raw]) {
        let now = Instant::now();
        let dt = self.at.replace(now).map_or(0.0, |t| now.duration_since(t).as_secs_f64());
        for r in raws.iter_mut() {
            if let (Some((c, d)), true) = (self.prev.get(&r.id), dt > 0.0) {
                r.cpu_rate = r.cpu_ns.saturating_sub(*c) as f64 / 1e9 / dt * 100.0;
                r.disk_rate = r.disk.saturating_sub(*d) as f64 / dt;
            }
        }
        self.prev = raws.iter().map(|r| (r.id, (r.cpu_ns, r.disk))).collect();
    }
}

pub struct Lister {
    uid: u32,
    timebase: (u64, u64),
    info: HashMap<Ident, Info>,
    own: Counters,
    others: Counters,
    /// Last reading of other users' processes, shown until the next one.
    system: Vec<Raw>,
    tick: usize,
}

impl Lister {
    #[allow(deprecated)] // libc points at mach2; same definition.
    pub fn new() -> Self {
        let mut tb: libc::mach_timebase_info = unsafe { zeroed() };
        unsafe { libc::mach_timebase_info(&mut tb) };
        Lister {
            uid: unsafe { libc::geteuid() },
            timebase: (tb.numer.max(1) as u64, tb.denom.max(1) as u64),
            info: HashMap::new(),
            own: Counters::default(),
            others: Counters::default(),
            system: vec![],
            tick: 0,
        }
    }

    /// Forget the previous counters so the next rates do not average over a long pause.
    pub fn reset(&mut self) {
        self.own = Counters::default();
        self.others = Counters::default();
        self.tick = 0;
    }

    /// CPU and disk rates cover the time since the previous call, and are 0 on the first.
    pub fn sample(&mut self) -> Vec<Group> {
        // `ps` is by far the slowest part, so after the first rates are in it runs every other
        // time, alongside our own reading.
        let ps = if self.tick < 2 || self.tick % 2 == 1 { ps() } else { None };
        self.tick += 1;
        let mut raws: Vec<Raw> = pids(self.uid).into_iter().filter_map(|p| self.own(p)).collect();
        self.own.rate(&mut raws);
        if let Some(out) = ps.and_then(|p| p.wait_with_output().ok()) {
            let text = String::from_utf8_lossy(&out.stdout);
            self.system = text.lines().filter_map(|l| parse_ps(l, self.uid)).collect();
            self.others.rate(&mut self.system);
        }
        raws.extend(self.system.iter().cloned());

        let mut info = HashMap::with_capacity(raws.len());
        let mut groups: HashMap<String, (Group, bool)> = HashMap::new();
        for r in raws {
            let i = self.info.remove(&r.id).unwrap_or_else(|| describe(r.id.pid, r.own));
            let app = bundle(&i.path);
            let protected = !r.own || is_system(&i.path) || r.id.pid == std::process::id() as i32;
            let key = match app {
                Some(a) if !protected => a.to_string(),
                _ => format!("{}:{}", r.id.pid, r.id.start.0),
            };
            // The main process is the bundle's own executable, launched by launchd.
            let is_main = app.is_some_and(|a| {
                Path::new(&i.path).parent() == Some(&Path::new(a).join("Contents/MacOS"))
            }) && r.ppid == 1;
            let (g, has_main) = groups.entry(key.clone()).or_insert_with(|| {
                let name = match app {
                    Some(a) if !protected => stem(a),
                    _ => i.name.clone(),
                };
                let g = Group {
                    key,
                    name,
                    app: app.map(str::to_string),
                    ids: vec![],
                    main: r.id,
                    cpu: 0.0,
                    mem: 0,
                    disk: 0.0,
                    protected,
                };
                (g, false)
            });
            g.ids.push(r.id);
            g.cpu += r.cpu_rate;
            g.mem += r.mem;
            g.disk += r.disk_rate;
            if !*has_main && (is_main || r.id.start < g.main.start) {
                g.main = r.id;
                *has_main = is_main;
            }
            info.insert(r.id, i);
        }
        self.info = info;
        groups.into_values().map(|(g, _)| g).collect()
    }

    fn own(&self, pid: i32) -> Option<Raw> {
        let b = bsdinfo(pid)?;
        if b.pbi_uid != self.uid {
            return None;
        }
        let mut u: libc::rusage_info_v4 = unsafe { zeroed() };
        let ok = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, &mut u as *mut _ as *mut _) } == 0;
        if !ok {
            return None;
        }
        // These times are Mach ticks (41.7 ns on Apple silicon), not nanoseconds.
        let ticks = (u.ri_user_time + u.ri_system_time) as u128;
        Some(Raw {
            id: Ident { pid, start: (b.pbi_start_tvsec, b.pbi_start_tvusec) },
            ppid: b.pbi_ppid as i32,
            own: true,
            cpu_ns: (ticks * self.timebase.0 as u128 / self.timebase.1 as u128) as u64,
            mem: u.ri_phys_footprint,
            disk: u.ri_diskio_bytesread + u.ri_diskio_byteswritten,
            cpu_rate: 0.0,
            disk_rate: 0.0,
        })
    }
}

/// Other users' processes (WindowServer, Spotlight…). The kernel hides their usage from
/// unprivileged callers, so ask Apple's own `ps`, which is allowed to see it. That keeps this
/// app free of any root helper. Fixed path, fixed arguments, empty environment.
fn ps() -> Option<std::process::Child> {
    Command::new("/bin/ps")
        .args(["-Axo", "pid=,uid=,time=,rss="])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn parse_ps(line: &str, me: u32) -> Option<Raw> {
    let mut f = line.split_whitespace();
    let pid = f.next()?.parse().ok()?;
    let uid: u32 = f.next()?.parse().ok()?;
    if uid == me {
        return None;
    }
    // [hours:]minutes:seconds.hundredths
    let secs = f.next()?.split(':').try_fold(0.0, |acc, p| p.parse::<f64>().ok().map(|v| acc * 60.0 + v))?;
    let rss: u64 = f.next()?.parse().ok()?;
    Some(Raw {
        id: Ident { pid, start: (0, 0) },
        ppid: 0,
        own: false,
        cpu_ns: (secs * 1e9) as u64,
        mem: rss * 1024,
        disk: 0,
        cpu_rate: 0.0,
        disk_rate: 0.0,
    })
}

fn pids(uid: u32) -> Vec<i32> {
    const PROC_UID_ONLY: u32 = 4;
    unsafe {
        // Unlike proc_listallpids, this counts in bytes.
        let size = libc::proc_listpids(PROC_UID_ONLY, uid, std::ptr::null_mut(), 0).max(0) as usize;
        let n = size / size_of::<i32>() + 64;
        let mut v = vec![0i32; n];
        let got = libc::proc_listpids(PROC_UID_ONLY, uid, v.as_mut_ptr().cast(), (n * size_of::<i32>()) as i32);
        v.truncate(got.max(0) as usize / size_of::<i32>());
        v.retain(|p| *p > 0);
        v
    }
}

fn bsdinfo(pid: i32) -> Option<libc::proc_bsdinfo> {
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    unsafe {
        let mut b: libc::proc_bsdinfo = zeroed();
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut b as *mut _ as *mut c_void, size);
        (n == size).then_some(b)
    }
}

fn path_of(pid: i32) -> String {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    buf.truncate(n.max(0) as usize);
    String::from_utf8_lossy(&buf).into_owned()
}

fn describe(pid: i32, own: bool) -> Info {
    let mut path = path_of(pid);
    // Chrome-based browsers run their main process from a temporary clone; the launch path
    // still names the real app, so the browser and its helpers land in one row.
    if own && path.contains(".code_sign_clone/") {
        if let Some(p) = procargs(pid).as_deref().and_then(launch_path) {
            path = p;
        }
    }
    let mut name = path.rsplit('/').next().unwrap_or("").to_string();
    if name.is_empty() {
        name = format!("Process {pid}");
    }
    // "node" says little; "node · vite" says what to stop.
    const INTERPRETERS: [&str; 7] = ["node", "python", "ruby", "java", "bun", "deno", "perl"];
    if own && INTERPRETERS.iter().any(|i| name.to_lowercase().starts_with(i)) {
        if let Some(s) = procargs(pid).as_deref().and_then(script_from) {
            name = format!("{name} · {s}");
        }
    }
    Info { name, path }
}

/// Raw argument block of one of the user's own processes.
fn procargs(pid: i32) -> Option<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len = 0usize;
    let mut buf;
    unsafe {
        if libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
        buf = vec![0u8; len];
        if libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
    }
    buf.truncate(len);
    Some(buf)
}

fn launch_path(buf: &[u8]) -> Option<String> {
    let path = buf.get(4..)?.split(|b| *b == 0).next()?;
    path.starts_with(b"/").then(|| String::from_utf8_lossy(path).into_owned())
}

/// Basename of the script an interpreter runs. Other arguments may hold secrets and are
/// never shown.
fn script_from(buf: &[u8]) -> Option<String> {
    // Layout: argc, executable path, NUL padding, argv[0..argc], environment.
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?).max(0) as usize;
    let rest = &buf[4..];
    let end = rest.iter().position(|b| *b == 0)?;
    let args = end + rest[end..].iter().position(|b| *b != 0)?;
    let arg = rest[args..].split(|b| *b == 0).take(argc).nth(1)?;
    let arg = std::str::from_utf8(arg).ok()?;
    // Only a path or a script name: after a flag we cannot tell a file from a value.
    if arg.is_empty() || arg.starts_with('-') {
        return None;
    }
    Some(arg.trim_end_matches('/').rsplit('/').next()?.chars().take(40).collect())
}

/// Outermost `.app` containing the executable. Command-line tools shipped inside Xcode are
/// not part of the app: quitting Xcode must not end someone's python or git.
fn bundle(path: &str) -> Option<&str> {
    let end = path.find(".app/")? + 4;
    (!path[end..].starts_with("/Contents/Developer/")).then_some(&path[..end])
}

fn stem(app: &str) -> String {
    Path::new(app).file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

/// Parts of macOS itself. Ending these can log the user out or break the session.
fn is_system(path: &str) -> bool {
    // Safari tabs run from system paths but are ordinary, restartable content.
    if path.ends_with("/com.apple.WebKit.WebContent") {
        return false;
    }
    const DIRS: [&str; 7] = [
        "/System/Library/",
        "/System/Cryptexes/",
        "/System/Volumes/",
        "/usr/libexec/",
        "/usr/sbin/",
        "/sbin/",
        "/Library/Apple/",
    ];
    // An unreadable path cannot be judged, so it is treated as untouchable. Safari itself lives
    // on a cryptex, but is an app.
    path.is_empty()
        || (DIRS.iter().any(|d| path.starts_with(d)) && !path.contains("/Applications/Safari.app/"))
}

// ---- Ending processes ----

/// Checks, immediately before a signal, that `id` is still the same process, is owned by this
/// user, and is not part of macOS.
fn verify(id: Ident) -> io::Result<()> {
    let refuse = |m: &str| Err(io::Error::new(io::ErrorKind::PermissionDenied, m));
    // 0 and negative PIDs address whole process groups; 1 is launchd.
    if id.pid <= 1 || id.pid == std::process::id() as i32 {
        return refuse("protected process");
    }
    let Some(b) = bsdinfo(id.pid) else {
        return Err(io::Error::new(io::ErrorKind::NotFound, "already gone"));
    };
    if (b.pbi_start_tvsec, b.pbi_start_tvusec) != id.start {
        return Err(io::Error::new(io::ErrorKind::NotFound, "already gone"));
    }
    if b.pbi_uid != unsafe { libc::geteuid() } {
        return refuse("belongs to another user");
    }
    if is_system(&path_of(id.pid)) {
        return refuse("part of macOS");
    }
    Ok(())
}

fn signal(id: Ident, sig: i32) -> io::Result<()> {
    verify(id)?;
    if unsafe { libc::kill(id.pid, sig) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Asks the group to exit so it can save its work. `ask_app` sends an app a normal Quit and
/// returns false if the PID is not an app; those get SIGTERM.
pub fn quit(g: &Group, ask_app: impl Fn(i32) -> bool) -> io::Result<()> {
    check(g)?;
    verify(g.main)?;
    if g.app.is_some() && ask_app(g.main.pid) { Ok(()) } else { signal_all(g, libc::SIGTERM) }
}

/// Ends every process of the group at once, without a chance to save.
pub fn force_quit(g: &Group) -> io::Result<()> {
    check(g)?;
    signal_all(g, libc::SIGKILL)
}

fn check(g: &Group) -> io::Result<()> {
    if g.protected {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "protected process"));
    }
    Ok(())
}

/// Processes that already exited count as success.
fn signal_all(g: &Group, sig: i32) -> io::Result<()> {
    // Main first, so it cannot restart its helpers.
    let rest = g.ids.iter().copied().filter(|i| *i != g.main);
    let mut result = Ok(());
    for id in std::iter::once(g.main).chain(rest) {
        match signal(id, sig) {
            Err(e) if e.kind() != io::ErrorKind::NotFound && e.raw_os_error() != Some(libc::ESRCH) => {
                result = Err(e)
            }
            _ => {}
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn group(id: Ident) -> Group {
        Group {
            key: String::new(),
            name: String::new(),
            app: None,
            ids: vec![id],
            main: id,
            cpu: 0.0,
            mem: 0,
            disk: 0.0,
            protected: false,
        }
    }

    fn sleeper() -> (std::process::Child, Ident) {
        let c = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let b = bsdinfo(c.id() as i32).unwrap();
        let id = Ident { pid: c.id() as i32, start: (b.pbi_start_tvsec, b.pbi_start_tvusec) };
        (c, id)
    }

    #[test]
    fn quit_and_force_quit_end_the_process() {
        let (mut c, id) = sleeper();
        quit(&group(id), |_| false).unwrap();
        assert_eq!(c.wait().unwrap().signal(), Some(libc::SIGTERM));
        let (mut c, id) = sleeper();
        force_quit(&group(id)).unwrap();
        assert_eq!(c.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn reused_pid_is_left_alone() {
        let (mut c, id) = sleeper();
        let stale = Ident { start: (id.start.0 - 1, id.start.1), ..id };
        assert_eq!(quit(&group(stale), |_| true).unwrap_err().kind(), io::ErrorKind::NotFound);
        force_quit(&group(stale)).unwrap();
        assert!(c.try_wait().unwrap().is_none(), "must still be running");
        c.kill().unwrap();
        c.wait().unwrap();
    }

    #[test]
    fn dangerous_targets_are_refused() {
        for pid in [-1, 0, 1, std::process::id() as i32] {
            assert!(verify(Ident { pid, start: (0, 0) }).is_err(), "{pid}");
        }
        let (mut c, id) = sleeper();
        let g = Group { protected: true, ..group(id) };
        assert!(quit(&g, |_| true).is_err() && force_quit(&g).is_err());
        assert!(c.try_wait().unwrap().is_none());
        c.kill().unwrap();
        c.wait().unwrap();
    }

    #[test]
    fn system_paths() {
        assert!(is_system(""));
        assert!(is_system("/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder"));
        assert!(is_system("/usr/libexec/secd"));
        assert!(!is_system("/System/Applications/Mail.app/Contents/MacOS/Mail"));
        assert!(!is_system("/System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app/Contents/MacOS/Safari"));
        assert!(!is_system("/opt/homebrew/bin/node"));
    }

    #[test]
    fn bundles() {
        let helper = "/Applications/A.app/Contents/Frameworks/A Helper.app/Contents/MacOS/A Helper";
        assert_eq!(bundle(helper), Some("/Applications/A.app"));
        assert_eq!(bundle("/Applications/Xcode.app/Contents/Developer/usr/bin/git"), None);
        assert_eq!(bundle("/bin/zsh"), None);
    }

    #[test]
    fn script_names_never_leak_flag_values() {
        let args = |list: &[&str]| {
            let mut b = (list.len() as i32).to_ne_bytes().to_vec();
            b.extend(b"/usr/bin/node\0\0\0\0");
            list.iter().for_each(|a| b.extend([a.as_bytes(), b"\0"].concat()));
            b.extend(b"SECRET=1\0");
            b
        };
        assert_eq!(script_from(&args(&["node", "/x/vite.js", "--k"])).as_deref(), Some("vite.js"));
        assert_eq!(script_from(&args(&["node", "--token", "abc"])), None);
        assert_eq!(script_from(&args(&["node"])), None);
        assert_eq!(script_from(&[1, 0]), None);
        assert_eq!(launch_path(&args(&["node"])).as_deref(), Some("/usr/bin/node"));
        assert_eq!(launch_path(&[1, 0]), None);
    }

    #[test]
    fn ps_lines() {
        let r = parse_ps("  336     0  12:58.50  31152", 501).unwrap();
        assert_eq!((r.id.pid, r.cpu_ns, r.mem), (336, 778_500_000_000, 31152 * 1024));
        assert!(parse_ps("336 501 0:01.00 5", 501).is_none());
        assert!(parse_ps("garbage", 501).is_none());
    }

    #[test]
    fn a_busy_process_shows_up_with_about_one_core() {
        let mut c = Command::new("/usr/bin/yes").stdout(Stdio::null()).spawn().unwrap();
        let mut l = Lister::new();
        l.sample();
        std::thread::sleep(std::time::Duration::from_millis(700));
        let t = Instant::now();
        let all = l.sample();
        println!("sampled {} groups in {:?}", all.len(), t.elapsed());
        c.kill().unwrap();
        c.wait().unwrap();
        let g = all.iter().find(|g| g.main.pid == c.id() as i32).unwrap();
        assert!((50.0..=110.0).contains(&g.cpu), "{}", g.cpu);
        assert!(all.iter().any(|g| g.name == "WindowServer" && g.protected));
    }
}
