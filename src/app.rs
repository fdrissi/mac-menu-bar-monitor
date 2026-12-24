//! Menu bar item, popover, and the background sampling thread.

use crate::panel::{Panel, H, W};
use crate::procs::{self, Group, Lister};
use crate::state::*;
use crate::sys::{Metrics, Sampler};
use crate::{draw, scan};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use std::cell::{Cell, OnceCell, RefCell};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const PERIOD: Duration = Duration::from_secs(2);
const HIDE_PERCENT: &str = "HidePercent";

#[derive(Default)]
struct Control {
    open: bool,
    /// Sample now instead of waiting out the period.
    wake: bool,
}

type Shared = Arc<(Mutex<Control>, Condvar)>;

struct App {
    item: Retained<NSStatusItem>,
    popover: Retained<NSPopover>,
    panel: Retained<Panel>,
    target: Retained<Target>,
    control: Shared,
    title: RefCell<String>,
}

thread_local! {
    static APP: OnceCell<App> = const { OnceCell::new() };
    static SCANNING: Cell<bool> = const { Cell::new(false) };
    static STATE: RefCell<State> = RefCell::new(State::new());
}

fn app<R>(f: impl FnOnce(&App) -> R) -> Option<R> {
    APP.with(|a| a.get().map(f))
}

pub fn with_state<R>(f: impl FnOnce(&State) -> R) -> R {
    STATE.with(|s| f(&s.borrow()))
}

fn edit<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

fn redraw() {
    app(|a| a.panel.refresh());
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MMTarget"]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    unsafe impl NSPopoverDelegate for Target {
        #[unsafe(method(popoverDidClose:))]
        fn did_close(&self, _n: &NSNotification) {
            edit(|s| {
                s.confirm = None;
                s.hold = false;
            });
            signal(false);
        }
    }

    impl Target {
        #[unsafe(method(toggle:))]
        fn toggle(&self, _s: Option<&AnyObject>) {
            toggle();
        }
        #[unsafe(method(togglePercent:))]
        fn toggle_percent(&self, _s: Option<&AnyObject>) {
            let d = NSUserDefaults::standardUserDefaults();
            let key = NSString::from_str(HIDE_PERCENT);
            d.setBool_forKey(!d.boolForKey(&key), &key);
            title();
        }
        #[unsafe(method(toggleLogin:))]
        fn toggle_login(&self, _s: Option<&AnyObject>) {
            let service = unsafe { SMAppService::mainAppService() };
            let r = unsafe {
                if service.status() == SMAppServiceStatus::Enabled {
                    service.unregisterAndReturnError()
                } else {
                    service.registerAndReturnError()
                }
            };
            if let Err(e) = r {
                notice(format!("Could not change login item: {}", e.localizedDescription()));
            }
        }
        #[unsafe(method(activityMonitor:))]
        fn activity_monitor(&self, _s: Option<&AnyObject>) {
            let url = NSURL::fileURLWithPath(&NSString::from_str(
                "/System/Applications/Utilities/Activity Monitor.app",
            ));
            NSWorkspace::sharedWorkspace().openURL(&url);
        }
    }
);

fn signal(open: bool) {
    app(|a| {
        let mut c = a.control.0.lock().unwrap();
        c.open = open;
        c.wake = open;
        a.control.1.notify_one();
    });
}

fn toggle() {
    app(|a| {
        if a.popover.isShown() {
            return a.popover.close();
        }
        let mtm = MainThreadMarker::new().unwrap();
        let Some(button) = a.item.button(mtm) else { return };
        a.popover.showRelativeToRect_ofView_preferredEdge(button.bounds(), &button, NSRectEdge::MinY);
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        if let Some(w) = a.panel.window() {
            w.makeKeyWindow();
            w.makeFirstResponder(Some(&a.panel));
        }
    });
    let open = app(|a| a.popover.isShown()) == Some(true);
    signal(open);
    if open {
        refresh_storage();
    }
}

pub fn hold(on: bool) {
    edit(|s| s.hold = on);
}

pub fn escape() {
    if edit(|s| s.confirm.take()).is_none() {
        app(|a| a.popover.close());
    }
    redraw();
}

fn notice(s: String) {
    edit(|st| st.notice = Some((s, Instant::now())));
    redraw();
}

pub fn perform(action: Action) {
    if !edit(|s| s.apply(&action)) {
        match action {
            Action::Quit => end(false),
            Action::Force => end(true),
            Action::Scan => start_scan(),
            Action::Reveal(p) => reveal(&p),
            Action::Menu => menu(),
            _ => {}
        }
    } else if matches!(action, Action::Tab(_) | Action::Disk(_)) {
        refresh_storage();
    }
    redraw();
}

fn end(force: bool) {
    let Some(g) = edit(|s| s.confirm.take()) else { return };
    let result = if force { procs::force_quit(&g) } else { procs::quit(&g, ask_app) };
    notice(match result {
        Ok(()) if force => format!("Force quit {}", g.name),
        Ok(()) => format!("Asked {} to quit", g.name),
        Err(e) => format!("Could not quit {}: {e}", g.name),
    });
    signal(true);
}

/// The normal Quit an app gets from the Dock, so it can offer to save documents.
fn ask_app(pid: i32) -> bool {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid).is_some_and(|a| a.terminate())
}

/// First time: a full scan. After that the old results stay on screen while changes are read.
fn start_scan() {
    if SCANNING.replace(true) {
        return;
    }
    let old = edit(|s| match &s.scan {
        Scan::Done(t) => Some(t.clone()),
        _ => {
            s.scan = Scan::Running;
            None
        }
    });
    let home = std::path::PathBuf::from(NSHomeDirectory().to_string());
    std::thread::spawn(move || {
        let tree = scan::scan(&home, old.as_deref());
        DispatchQueue::main().exec_async(move || {
            SCANNING.set(false);
            edit(|s| s.scanned(tree));
            redraw();
        });
    });
}

/// Folder sizes on screen are brought up to date whenever they come into view.
fn refresh_storage() {
    let showing = |s: &State| {
        s.tab == Tab::Disk && s.disk_view == DiskView::Storage && matches!(s.scan, Scan::Done(_))
    };
    if with_state(showing) {
        start_scan();
    }
}

fn reveal(p: &std::path::Path) {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()));
    NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
}

fn menu() {
    let mtm = MainThreadMarker::new().unwrap();
    let Some((target, panel)) = app(|a| (a.target.clone(), a.panel.clone())) else { return };
    let menu = NSMenu::new(mtm);
    let add = |label: &str, action, on: bool, to: Option<&AnyObject>| unsafe {
        let i = menu.addItemWithTitle_action_keyEquivalent(
            &NSString::from_str(label),
            Some(action),
            &NSString::from_str(""),
        );
        i.setTarget(to);
        i.setState(if on { NSControlStateValueOn } else { NSControlStateValueOff });
    };
    let login = unsafe { SMAppService::mainAppService().status() } == SMAppServiceStatus::Enabled;
    let t: Option<&AnyObject> = Some(&target);
    add("Show CPU % in Menu Bar", sel!(togglePercent:), percent_visible(), t);
    add("Launch at Login", sel!(toggleLogin:), login, t);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    add("Open Activity Monitor", sel!(activityMonitor:), false, t);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let ns = NSApplication::sharedApplication(mtm);
    add("Quit Mac Monitor", sel!(terminate:), false, Some(&ns));
    menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(W - 40.0, H - 8.0), Some(&panel));
}

fn percent_visible() -> bool {
    !NSUserDefaults::standardUserDefaults().boolForKey(&NSString::from_str(HIDE_PERCENT))
}

fn title() {
    let cpu = with_state(|s| s.metrics.cpu);
    let s = if percent_visible() { format!(" {cpu:.0}%") } else { String::new() };
    app(|a| {
        // An unchanged title would still make the menu bar redraw.
        if a.title.replace(s.clone()) == s {
            return;
        }
        if let Some(b) = a.item.button(a.panel.mtm()) {
            b.setAttributedTitle(&draw::attributed(&s));
        }
    });
}

fn deliver(m: Metrics, groups: Option<Vec<Group>>) {
    let open = groups.is_some();
    edit(|s| {
        s.metrics(m);
        if let Some(g) = groups {
            s.groups(g);
        }
    });
    title();
    if open {
        redraw();
    }
}

/// Runs forever. Closed, it reads only CPU and memory counters every two seconds.
fn sampling(shared: Shared) {
    let mut sampler = Sampler::new();
    let mut lister = Lister::new();
    let mut was_open = false;
    loop {
        let open = {
            let mut c = shared.0.lock().unwrap();
            c.wake = false;
            c.open
        };
        let fresh = open && !was_open;
        if fresh {
            lister.reset();
        }
        was_open = open;
        let metrics = sampler.sample(open);
        let groups = open.then(|| lister.sample());
        DispatchQueue::main().exec_async(move || deliver(metrics, groups));

        // The first process sample has no rates yet, so follow it up quickly.
        let wait = if fresh { Duration::from_millis(500) } else { PERIOD };
        let c = shared.0.lock().unwrap();
        drop(shared.1.wait_timeout_while(c, wait, |c| !c.wake).unwrap());
        // Rates over a sliver of time are noise.
        std::thread::sleep(Duration::from_millis(if fresh { 0 } else { 100 }));
    }
}

pub fn run() {
    let mtm = MainThreadMarker::new().expect("main thread");
    let ns = NSApplication::sharedApplication(mtm);
    ns.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let target: Retained<Target> = unsafe { msg_send![Target::alloc(mtm), init] };
    let panel = Panel::new(mtm);
    let controller = NSViewController::new(mtm);
    controller.setView(&panel);
    let popover = NSPopover::new(mtm);
    popover.setContentViewController(Some(&controller));
    popover.setContentSize(NSSize::new(W, H));
    popover.setBehavior(NSPopoverBehavior::Transient);
    popover.setAnimates(false);
    popover.setDelegate(Some(ProtocolObject::from_ref(&*target)));

    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(b) = item.button(mtm) {
        let label = NSString::from_str("Mac Monitor");
        let icon = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str("gauge.with.dots.needle.50percent"),
            Some(&label),
        );
        b.setImage(icon.as_deref());
        b.setImagePosition(NSCellImagePosition::ImageLeading);
        unsafe {
            b.setTarget(Some(&target));
            b.setAction(Some(sel!(toggle:)));
        }
        b.setToolTip(Some(&label));
    }

    panel.warm_up();
    let control = Shared::default();
    let shared = control.clone();
    APP.with(|a| a.set(App { item, popover, panel, target, control, title: RefCell::default() }).ok());
    std::thread::Builder::new().name("sampler".into()).spawn(move || sampling(shared)).expect("sampler thread");
    ns.run();
}

/// `mac-monitor --snapshot <dir>`: renders every screen in light and dark, with sample data so
/// that screenshots never show what someone really runs.
#[cfg(debug_assertions)]
pub fn snapshot(dir: &str) {
    let mtm = MainThreadMarker::new().unwrap();
    NSApplication::sharedApplication(mtm);
    demo();
    let panel = Panel::new(mtm);
    panel.ivars_opaque();
    let shoot = |name: &str| {
        for (mode, look) in unsafe { [("light", NSAppearanceNameAqua), ("dark", NSAppearanceNameDarkAqua)] } {
            panel.setAppearance(NSAppearance::appearanceNamed(look).as_deref());
            draw::png(&panel, &format!("{dir}/{name}-{mode}.png"));
        }
    };
    shoot("cpu");
    let key = with_state(|s| s.rows().iter().find(|g| !g.protected).map(|g| g.key.clone()));
    edit(|s| s.apply(&Action::Ask(key.unwrap())));
    shoot("confirm");
    edit(|s| s.apply(&Action::Tab(Tab::Memory)));
    shoot("memory");
    edit(|s| s.apply(&Action::Tab(Tab::Disk)));
    shoot("disk-idle");
    let f = |label: &str, gb: u64, open| scan::Folder {
        path: "/".into(),
        label: label.into(),
        bytes: gb * 1_000_000_000,
        open,
    };
    edit(|s| {
        s.scan = Scan::Done(Default::default());
        s.folders = vec![
            f("~/Movies", 212, true),
            f("~/Library/Developer", 131, true),
            f("~/projects", 96, true),
            f("Applications", 74, true),
            f("~/Downloads", 38, false),
            f("~/Library/Caches", 21, true),
            f("/opt", 9, true),
            f("~/Music", 6, false),
        ];
    });
    shoot("disk");
    edit(|s| s.apply(&Action::Disk(DiskView::Activity)));
    shoot("activity");
}

#[cfg(debug_assertions)]
fn demo() {
    use crate::procs::Ident;
    use crate::sys::{Battery, Memory};
    const GB: f64 = (1u64 << 30) as f64;
    let g = |pid: i32, name: &str, app: Option<&str>, n: i32, cpu: f64, mem: f64, disk: f64, protected| {
        let ids: Vec<Ident> = (0..n).map(|i| Ident { pid: pid + i, start: (1, 0) }).collect();
        Group {
            key: pid.to_string(),
            name: name.into(),
            app: app.map(str::to_string),
            main: ids[0],
            ids,
            cpu,
            mem: (mem * GB) as u64,
            disk: disk * 1e6,
            protected,
        }
    };
    let apple = |n: &str| format!("/System/Applications/{n}.app");
    let groups = vec![
        g(1000, "Xcode", Some("/Applications/Xcode.app"), 6, 214.3, 4.2, 38.0, false),
        g(1100, "node · vite.js", None, 1, 98.7, 1.3, 2.4, false),
        g(1200, "Safari", Some("/System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app"), 14, 41.2, 2.9, 1.1, false),
        g(1300, "WindowServer", None, 1, 22.6, 0.6, 0.0, true),
        g(1400, "Photos", Some(&apple("Photos")), 3, 17.9, 1.1, 12.0, false),
        g(1500, "mds_stores", None, 1, 9.4, 0.3, 0.0, true),
        g(1600, "Music", Some(&apple("Music")), 2, 4.8, 0.4, 0.3, false),
        g(1700, "Mail", Some(&apple("Mail")), 2, 2.1, 0.5, 0.1, false),
    ];
    let mem = |v: f64| (v * GB) as u64;
    let metrics = Metrics {
        cpu: 43.0,
        cores: vec![92.0, 84.0, 71.0, 66.0, 48.0, 35.0, 31.0, 22.0, 18.0, 12.0],
        load: 5.2,
        mem: Memory {
            total: mem(24.0),
            app: mem(10.4),
            wired: mem(2.8),
            compressed: mem(2.1),
            cached: mem(5.6),
            swap: 0,
            pressure: 1,
        },
        disk_total: 994_000_000_000,
        disk_free: 318_000_000_000,
        disk_read: 41e6,
        disk_write: 13e6,
        net_in: 3.2e6,
        net_out: 240e3,
        gpu: Some(27.0),
        battery: Some(Battery { percent: 82, charging: false, plugged: false }),
        thermal: 0,
        uptime: 3 * 86400 + 5 * 3600,
    };
    edit(|s| {
        for i in 0..HISTORY {
            let x = i as f64;
            let cpu = 28.0 + 12.0 * (x / 6.0).sin() + 7.0 * (x / 2.3).sin() + if i > 44 { 14.0 } else { 0.0 };
            s.metrics(Metrics { cpu, ..metrics.clone() });
        }
        s.history.pop_back();
        s.metrics(metrics);
        s.groups(groups);
    });
}

/// `mac-monitor --selftest`: opens the real panel, clicks through it, and ends a process that
/// it started itself.
#[cfg(debug_assertions)]
pub fn selftest() {
    fn on_main(f: impl FnOnce() + Send + 'static) {
        DispatchQueue::main().exec_sync(f);
    }
    fn click(label: &'static str) {
        on_main(move || {
            app(|a| a.panel.clone()).unwrap().click(label);
        });
        std::thread::sleep(Duration::from_millis(150));
    }
    std::thread::spawn(|| {
        let mut busy = std::process::Command::new("/usr/bin/yes")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn().unwrap();
        // Any failure must end this process and the dummy, not just this thread.
        let dummy = busy.id() as i32;
        std::panic::set_hook(Box::new(move |i| {
            eprintln!("selftest FAILED: {i}");
            unsafe { libc::kill(dummy, libc::SIGKILL) };
            std::process::exit(1);
        }));
        std::thread::sleep(Duration::from_secs(1));
        on_main(|| {
            let t = Instant::now();
            toggle();
            app(|a| {
                assert!(a.popover.isShown());
                a.panel.displayIfNeeded();
            });
            println!("panel opened and drawn in {:?}", t.elapsed());
        });
        std::thread::sleep(Duration::from_secs(3));
        click("Memory");
        with_main(|s| assert_eq!(s.tab, Tab::Memory));
        click("Disk");
        click("Activity");
        with_main(|s| assert_eq!(s.disk_view, DiskView::Activity));
        click("CPU");
        click("Quit yes,");
        with_main(|s| assert_eq!(s.confirm.as_ref().unwrap().name, "yes"));
        click("Cancel yes");
        assert!(busy.try_wait().unwrap().is_none(), "cancel must not end it");
        click("Quit yes,");
        click("Quit yes");
        println!("target ended: {}", busy.wait().unwrap());
        with_main(|s| println!("notice: {}", s.notice.as_ref().unwrap().0));
        on_main(|| {
            let t = Instant::now();
            app(|a| {
                a.panel.refresh();
                a.panel.displayIfNeeded();
            });
            println!("redraw in {:?}", t.elapsed());
            toggle();
            assert_eq!(app(|a| a.popover.isShown()), Some(false));
        });
        println!("selftest ok");
        std::process::exit(0);
    });
    fn with_main(f: impl FnOnce(&State) + Send + 'static) {
        on_main(move || with_state(f));
    }
    run();
}

/// `cargo run --profile measure -- --bench`: median time of everything that runs repeatedly.
#[cfg(debug_assertions)]
pub fn bench() {
    fn time(name: &str, n: usize, mut f: impl FnMut()) {
        let mut v: Vec<Duration> = (0..n)
            .map(|_| {
                let t = Instant::now();
                f();
                t.elapsed()
            })
            .collect();
        v.sort();
        println!("{name:<34} median {:>10.1?}  worst {:>10.1?}", v[n / 2], v[n - 1]);
    }
    std::thread::spawn(|| {
        let (mut sampler, mut lister) = (Sampler::new(), Lister::new());
        time("sample, panel closed", 200, || drop(sampler.sample(false)));
        time("sample, panel open: machine", 50, || drop(sampler.sample(true)));
        time("sample, panel open: processes", 50, || drop(lister.sample()));
        std::thread::sleep(Duration::from_secs(1));
        DispatchQueue::main().exec_sync(|| {
            let panel = app(|a| a.panel.clone()).unwrap();
            let open = || {
                toggle();
                panel.displayIfNeeded();
            };
            time("open panel, first time", 1, open);
            toggle();
            for _ in 0..10 {
                open();
                toggle();
            }
            let mut v = vec![];
            for _ in 0..20 {
                let t = Instant::now();
                open();
                v.push(t.elapsed());
                toggle();
            }
            v.sort();
            println!("{:<34} median {:>10.1?}  worst {:>10.1?}", "open panel, later", v[10], v[19]);
            toggle();
        });
        std::thread::sleep(Duration::from_secs(3));
        DispatchQueue::main().exec_sync(|| {
            let panel = app(|a| a.panel.clone()).unwrap();
            time("redraw", 100, || {
                panel.refresh();
                panel.displayIfNeeded();
            });
        });
        std::process::exit(0);
    });
    run();
}
