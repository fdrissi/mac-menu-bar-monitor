//! The panel: one custom-drawn view. Every clickable area is recorded while drawing, so what
//! is clicked is always exactly what is on screen.

use crate::draw::{self, *};
use crate::state::*;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

pub const W: f64 = 372.0;
pub const H: f64 = 608.0;
const PAD: f64 = 16.0;
const INNER: f64 = W - PAD * 2.0;
const LIST_Y: f64 = 236.0;
const ROW_H: f64 = 34.0;

struct Hit {
    area: NSRect,
    action: Action,
    label: String,
}

#[derive(Default)]
pub struct Ivars {
    hits: RefCell<Vec<Hit>>,
    mouse: Cell<Option<NSPoint>>,
    icons: RefCell<HashMap<String, Retained<NSImage>>>,
    pressed: RefCell<Option<Action>>,
    /// Controls VoiceOver currently knows about.
    exposed: RefCell<Vec<(NSRect, String)>>,
    /// Debug snapshots have no popover behind them.
    pub opaque: Cell<bool>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements beyond main-thread use; no Drop impl.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "MMPanel"]
    #[ivars = Ivars]
    pub struct Panel;

    impl Panel {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool {
            true
        }
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _r: NSRect) {
            crate::app::with_state(|s| self.paint(s));
        }
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, e: &NSEvent) {
            self.track(Some(self.convertPoint_fromView(e.locationInWindow(), None)));
        }
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _e: &NSEvent) {
            self.track(None);
        }
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            let p = self.convertPoint_fromView(e.locationInWindow(), None);
            *self.ivars().pressed.borrow_mut() = self.action_at(p);
        }
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, e: &NSEvent) {
            // Act only if press and release land on the same control.
            let p = self.convertPoint_fromView(e.locationInWindow(), None);
            let pressed = self.ivars().pressed.borrow_mut().take();
            if let Some(a) = pressed.filter(|a| self.action_at(p).as_ref() == Some(a)) {
                crate::app::perform(a);
            }
        }
        #[unsafe(method(keyDown:))]
        fn key_down(&self, e: &NSEvent) {
            let key = e.charactersIgnoringModifiers().map(|s| s.to_string()).unwrap_or_default();
            match key.as_str() {
                "1" => crate::app::perform(Action::Tab(Tab::Cpu)),
                "2" => crate::app::perform(Action::Tab(Tab::Memory)),
                "3" => crate::app::perform(Action::Tab(Tab::Disk)),
                "\u{1b}" => crate::app::escape(),
                _ => {}
            }
        }
    }
);

struct AxIvars {
    action: Action,
}

define_class!(
    // SAFETY: NSAccessibilityElement has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSAccessibilityElement))]
    #[thread_kind = AnyThread]
    #[name = "MMButton"]
    #[ivars = AxIvars]
    struct AxButton;

    impl AxButton {
        #[unsafe(method(accessibilityPerformPress))]
        fn press(&self) -> bool {
            crate::app::perform(self.ivars().action.clone());
            true
        }
    }
);

impl Panel {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars::default());
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: rect(0.0, 0.0, W, H)] };
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                NSTrackingAreaOptions::MouseMoved
                    | NSTrackingAreaOptions::MouseEnteredAndExited
                    | NSTrackingAreaOptions::ActiveAlways
                    | NSTrackingAreaOptions::InVisibleRect,
                Some(&this),
                None,
            )
        };
        this.addTrackingArea(&area);
        this
    }

    /// Draws once off screen, so fonts and symbols are loaded before the panel is first opened.
    pub fn warm_up(&self) {
        let b = self.bounds();
        if let Some(rep) = self.bitmapImageRepForCachingDisplayInRect(b) {
            self.cacheDisplayInRect_toBitmapImageRep(b, &rep);
        }
    }

    pub fn refresh(&self) {
        self.setNeedsDisplay(true);
    }

    fn track(&self, p: Option<NSPoint>) {
        let before = self.ivars().mouse.replace(p);
        let list = rect(0.0, LIST_Y, W, ROW_H * ROWS as f64);
        crate::app::hold(p.is_some_and(|p| inside(p, list)));
        // Redraw only when the pointer crosses the edge of something that reacts to it.
        let hits = self.ivars().hits.borrow();
        let over = |p: Option<NSPoint>, r| p.is_some_and(|p| inside(p, r));
        let mut areas = hits.iter().map(|h| h.area).chain((0..ROWS).map(row));
        if areas.any(|r| over(before, r) != over(p, r)) {
            self.refresh();
        }
    }

    fn action_at(&self, p: NSPoint) -> Option<Action> {
        // Last drawn is on top.
        self.ivars().hits.borrow().iter().rev().find(|h| inside(p, h.area)).map(|h| h.action.clone())
    }

    fn hot(&self, r: NSRect) -> bool {
        self.ivars().mouse.get().is_some_and(|p| inside(p, r))
    }

    fn hit(&self, area: NSRect, action: Action, label: impl Into<String>) {
        self.ivars().hits.borrow_mut().push(Hit { area, action, label: label.into() });
    }

    fn icon(&self, path: &str, r: NSRect) {
        let mut icons = self.ivars().icons.borrow_mut();
        if icons.len() > 200 {
            icons.clear();
        }
        draw::image(icons.entry(path.to_string()).or_insert_with(|| system_icon(path)), r);
    }

    fn paint(&self, s: &State) {
        self.ivars().hits.borrow_mut().clear();
        if self.ivars().opaque.get() {
            NSColor::windowBackgroundColor().setFill();
            NSBezierPath::fillRect(self.bounds());
        }
        self.cards(s);
        match s.tab {
            Tab::Cpu => self.cpu(s),
            Tab::Memory => self.memory(s),
            Tab::Disk => self.disk(s),
        }
        if s.tab == Tab::Disk && s.disk_view == DiskView::Storage {
            self.storage(s);
        } else {
            self.processes(s);
        }
        self.footer(s);
        self.expose();
    }

    fn cards(&self, s: &State) {
        let m = &s.metrics;
        let used = m.disk_total.saturating_sub(m.disk_free);
        let f = |a: u64, b: u64| if b == 0 { 0.0 } else { a as f64 / b as f64 };
        let mem = f(m.mem.used(), m.mem.total);
        let dsk = f(used, m.disk_total);
        let items = [
            (Tab::Cpu, "cpu", "CPU", m.cpu / 100.0, m.cpu >= 85.0),
            (Tab::Memory, "memorychip", "Memory", mem, m.mem.pressure >= 2),
            (Tab::Disk, "internaldrive", "Disk", dsk, dsk >= 0.9),
        ];
        let w = (INNER - 16.0) / 3.0;
        for (i, (tab, icon, name, v, alarm)) in items.into_iter().enumerate() {
            let x = PAD + i as f64 * (w + 8.0);
            let r = rect(x, PAD, w, 80.0);
            let on = s.tab == tab;
            let c = if alarm { NSColor::systemRedColor() } else { accent(tab) };
            let bg = if on { alpha(&accent(tab), 0.16) } else { wash(if self.hot(r) { 0.09 } else { 0.05 }) };
            fill(r, 12.0, &bg);
            symbol(icon, rect(x + 11.0, PAD + 11.0, 16.0, 16.0), 11.0, &c);
            let label = if on { primary() } else { secondary() };
            text(name, rect(x + 32.0, PAD + 10.0, w - 40.0, 18.0), 12.0, Weight::Medium, &label, Align::Left);
            let pct = format!("{:.0}%", v * 100.0);
            text(&pct, rect(x + 12.0, PAD + 30.0, w - 24.0, 30.0), 24.0, Weight::Semibold, &primary(), Align::Left);
            meter(rect(x + 12.0, PAD + 65.0, w - 24.0, 4.0), v, &c);
            self.hit(r, Action::Tab(tab), format!("{name} {pct}"));
        }
    }

    fn cpu(&self, s: &State) {
        let m = &s.metrics;
        let c = accent(Tab::Cpu);
        let y = 112.0;
        chart(rect(PAD, y, 212.0, 56.0), s.history.iter().copied(), HISTORY, &c);
        let (x, w) = (PAD + 228.0, INNER - 228.0);
        let step = w / m.cores.len().max(1) as f64;
        for (i, v) in m.cores.iter().enumerate() {
            let bw = (step - 2.0).clamp(1.0, 14.0);
            let bx = x + step * i as f64;
            fill(rect(bx, y, bw, 56.0), 2.0, &wash(0.08));
            let h = (56.0 * v / 100.0).max(2.0);
            fill(rect(bx, y + 56.0 - h, bw, h), 2.0, &c);
        }
        caption("Last 2 minutes", rect(PAD, y + 62.0, 212.0, 16.0), Align::Left);
        caption(&format!("{} cores · load {:.1}", m.cores.len(), m.load), rect(x - 12.0, y + 62.0, w + 12.0, 16.0), Align::Right);
    }

    fn memory(&self, s: &State) {
        let m = &s.metrics.mem;
        let c = accent(Tab::Memory);
        let y = 112.0;
        let parts = [
            ("Apps", m.app, c.clone()),
            ("System", m.wired, alpha(&c, 0.65)),
            ("Compressed", m.compressed, alpha(&c, 0.38)),
            ("Cached files", m.cached, wash(0.20)),
        ];
        fill(rect(PAD, y, INNER, 12.0), 4.0, &wash(0.08));
        let mut x = PAD;
        for (_, v, c) in &parts {
            let w = INNER * *v as f64 / m.total.max(1) as f64;
            if w > 2.0 && x + w <= PAD + INNER + 1.0 {
                fill(rect(x, y, w - 1.5, 12.0), 3.0, c);
            }
            x += w;
        }
        let col = INNER / 2.0;
        for (i, (name, v, c)) in parts.iter().enumerate() {
            let x = PAD + (i % 2) as f64 * (col + 8.0);
            let y = y + 20.0 + (i / 2) as f64 * 18.0;
            fill(rect(x, y + 5.0, 8.0, 8.0), 2.5, c);
            pair(name, &draw::mem(*v), rect(x + 14.0, y, col - 22.0, 18.0));
        }
        let (word, c) = match m.pressure {
            4 => ("critical", NSColor::systemRedColor()),
            2 => ("high", NSColor::systemOrangeColor()),
            _ => ("normal", secondary()),
        };
        let r = rect(PAD, y + 62.0, INNER, 16.0);
        text(&format!("Memory pressure {word}"), r, 11.0, Weight::Regular, &c, Align::Left);
        caption(&format!("{} swap · {} total", draw::mem(m.swap), draw::mem(m.total)), r, Align::Right);
    }

    fn disk(&self, s: &State) {
        let m = &s.metrics;
        let y = 112.0;
        let used = m.disk_total.saturating_sub(m.disk_free);
        let r = rect(PAD, y, INNER, 24.0);
        text(&format!("{} available", draw::disk(m.disk_free)), r, 16.0, Weight::Semibold, &primary(), Align::Left);
        caption(&format!("{} of {} used", draw::disk(used), draw::disk(m.disk_total)), r, Align::Right);
        let col = INNER / 2.0;
        for (i, (icon, name, v)) in
            [("arrow.down.doc", "Reading", m.disk_read), ("arrow.up.doc", "Writing", m.disk_write)].into_iter().enumerate()
        {
            let r = rect(PAD + i as f64 * (col + 4.0), y + 36.0, col - 4.0, 36.0);
            fill(r, 8.0, &wash(0.05));
            symbol(icon, rect(r.origin.x + 10.0, r.origin.y + 10.0, 16.0, 16.0), 12.0, &accent(Tab::Disk));
            pair(name, &rate(v), rect(r.origin.x + 32.0, r.origin.y, r.size.width - 44.0, 36.0));
        }
    }

    fn heading(&self, title: &str, right: &str) {
        let r = rect(PAD, LIST_Y - 28.0, INNER, 20.0);
        text(title, r, 13.0, Weight::Semibold, &primary(), Align::Left);
        caption(right, r, Align::Right);
    }

    /// Storage / Activity switch, in place of the heading on the Disk tab.
    fn switch(&self, s: &State) {
        let r = rect(PAD, LIST_Y - 31.0, 164.0, 24.0);
        fill(r, 7.0, &wash(0.07));
        for (i, (v, name)) in [(DiskView::Storage, "Storage"), (DiskView::Activity, "Activity")].into_iter().enumerate() {
            let b = rect(r.origin.x + 2.0 + i as f64 * 80.0, r.origin.y + 2.0, 80.0, 20.0);
            let on = s.disk_view == v;
            if on {
                fill(b, 5.0, &wash(0.14));
            }
            let c = if on { primary() } else { secondary() };
            text(name, b, 12.0, Weight::Medium, &c, Align::Center);
            self.hit(b, Action::Disk(v), name);
        }
    }

    fn processes(&self, s: &State) {
        match s.tab {
            Tab::Cpu => self.heading("Using the most CPU", "100% = one core"),
            Tab::Memory => self.heading("Using the most memory", ""),
            Tab::Disk => {
                self.switch(s);
                caption("Read + write", rect(PAD, LIST_Y - 28.0, INNER, 20.0), Align::Right);
            }
        }
        let rows = s.rows();
        if rows.is_empty() {
            return if s.groups.is_empty() || s.tab != Tab::Disk {
                message("Measuring…", "")
            } else {
                message("Disk is quiet", "No app is reading or writing right now.")
            };
        }
        let max = rows.iter().map(|g| s.value(g)).fold(1e-9, f64::max);
        for (i, g) in rows.into_iter().enumerate() {
            let r = row(i);
            if let Some(c) = s.confirm.as_ref().filter(|c| c.key == g.key) {
                self.confirm(&c.name, r);
                continue;
            }
            if self.hot(r) {
                fill(r, 8.0, &wash(0.06));
            }
            let icon = rect(r.origin.x + 8.0, r.origin.y + 7.0, 20.0, 20.0);
            match &g.app {
                Some(a) => self.icon(a, icon),
                None if g.protected => symbol("gearshape", icon, 13.0, &secondary()),
                None => symbol("terminal", icon, 13.0, &secondary()),
            }
            let value = match s.tab {
                Tab::Cpu => format!("{:.1}%", g.cpu),
                Tab::Memory => draw::mem(g.mem),
                Tab::Disk => rate(g.disk),
            };
            let right = r.origin.x + r.size.width;
            let x = icon.origin.x + 30.0;
            let w = right - 116.0 - x;
            let name = rect(x, r.origin.y + 5.0, w, 18.0);
            text(&g.name, name, 13.0, Weight::Regular, &primary(), Align::Left);
            if g.ids.len() > 1 {
                let used = draw::width(&g.name, 13.0, Weight::Regular) + 6.0;
                if used < w - 20.0 {
                    caption(&g.ids.len().to_string(), rect(x + used, name.origin.y, w - used, 18.0), Align::Left);
                }
            }
            meter(rect(x, r.origin.y + 26.0, w, 2.0), s.value(g) / max, &alpha(&accent(s.tab), 0.8));
            text(&value, rect(right - 112.0, r.origin.y, 78.0, ROW_H), 13.0, Weight::Medium, &primary(), Align::Right);
            let b = rect(right - 30.0, r.origin.y + 5.0, 24.0, 24.0);
            if g.protected {
                symbol("lock.fill", b, 9.0, &NSColor::tertiaryLabelColor());
            } else {
                let hot = self.hot(b);
                if hot {
                    fill(b, 6.0, &alpha(&NSColor::systemRedColor(), 0.16));
                }
                let c = if hot { NSColor::systemRedColor() } else { secondary() };
                symbol("xmark", b, 10.0, &c);
                self.hit(b, Action::Ask(g.key.clone()), format!("Quit {}, {value}", g.name));
            }
        }
    }

    fn confirm(&self, name: &str, r: NSRect) {
        fill(r, 8.0, &alpha(&NSColor::systemRedColor(), 0.12));
        let mut right = r.origin.x + r.size.width - 6.0;
        // Cancel sits where the ✕ was, so a double-click is harmless.
        let red = NSColor::systemRedColor();
        for (label, action, solid) in
            [("Cancel", Action::Cancel, false), ("Force", Action::Force, false), ("Quit", Action::Quit, true)]
        {
            let w = draw::width(label, 12.0, Weight::Medium) + 18.0;
            let b = rect(right - w, r.origin.y + 6.0, w, 22.0);
            let hot = self.hot(b);
            let bg = if solid { alpha(&red, if hot { 0.85 } else { 1.0 }) } else { wash(if hot { 0.18 } else { 0.10 }) };
            fill(b, 6.0, &bg);
            let fg = if solid {
                NSColor::whiteColor()
            } else if action == Action::Force {
                red.clone()
            } else {
                primary()
            };
            text(label, b, 12.0, Weight::Medium, &fg, Align::Center);
            self.hit(b, action, format!("{label} {name}"));
            right -= w + 6.0;
        }
        let x = r.origin.x + 10.0;
        text(&format!("Quit {name}?"), rect(x, r.origin.y, right - x, ROW_H), 13.0, Weight::Medium, &primary(), Align::Left);
    }

    fn storage(&self, s: &State) {
        self.switch(s);
        let again = rect(W - PAD - 84.0, LIST_Y - 31.0, 84.0, 24.0);
        match &s.scan {
            Scan::Idle => {
                message("See what is filling your disk", "Only reads file sizes. macOS may ask for folder access.");
                let b = rect(W / 2.0 - 60.0, LIST_Y + 150.0, 120.0, 30.0);
                let c = NSColor::controlAccentColor();
                fill(b, 8.0, &alpha(&c, if self.hot(b) { 0.85 } else { 1.0 }));
                text("Scan folders", b, 13.0, Weight::Semibold, &NSColor::whiteColor(), Align::Center);
                self.hit(b, Action::Scan, "Scan folders");
            }
            Scan::Running => message("Scanning…", "You can close this panel; it keeps going."),
            Scan::Done(_) => {
                match s.trail.last() {
                    Some(dir) => {
                        let c = if self.hot(again) { primary() } else { secondary() };
                        let name = dir.file_name().unwrap_or_default().to_string_lossy();
                        let wide = rect(PAD + 176.0, again.origin.y, INNER - 176.0, 24.0);
                        text(&format!("‹ {name}"), wide, 12.0, Weight::Medium, &c, Align::Right);
                        self.hit(wide, Action::Back, "Back");
                    }
                    None => {
                        let c = if self.hot(again) { primary() } else { secondary() };
                        text("Scan again", again, 12.0, Weight::Medium, &c, Align::Right);
                        self.hit(again, Action::Scan, "Scan again");
                    }
                }
                if s.folders.is_empty() {
                    return message("Nothing found", "Check folder access in System Settings.");
                }
                let max = s.folders[0].bytes as f64;
                for (i, f) in s.folders.iter().take(ROWS).enumerate() {
                    let r = row(i);
                    if self.hot(r) {
                        fill(r, 8.0, &wash(0.06));
                    }
                    let icon = rect(r.origin.x + 8.0, r.origin.y + 7.0, 20.0, 20.0);
                    let glyph = if f.open { "folder.fill" } else { "folder" };
                    symbol(glyph, icon, 13.0, &accent(Tab::Disk));
                    let right = r.origin.x + r.size.width;
                    let x = icon.origin.x + 30.0;
                    let w = right - 116.0 - x;
                    text(&f.label, rect(x, r.origin.y + 5.0, w, 18.0), 13.0, Weight::Regular, &primary(), Align::Left);
                    meter(rect(x, r.origin.y + 26.0, w, 2.0), f.bytes as f64 / max, &alpha(&accent(Tab::Disk), 0.8));
                    let size = draw::disk(f.bytes);
                    text(&size, rect(right - 112.0, r.origin.y, 78.0, ROW_H), 13.0, Weight::Medium, &primary(), Align::Right);
                    if f.open {
                        self.hit(r, Action::Open(f.path.clone()), format!("Open {}, {size}", f.label));
                    } else {
                        self.hit(r, Action::Reveal(f.path.clone()), format!("Reveal {}, {size}", f.label));
                    }
                    let b = rect(right - 30.0, r.origin.y + 5.0, 24.0, 24.0);
                    if self.hot(b) {
                        fill(b, 6.0, &wash(0.10));
                    }
                    symbol("arrow.up.forward", b, 10.0, &secondary());
                    self.hit(b, Action::Reveal(f.path.clone()), format!("Show {} in Finder", f.label));
                }
            }
        }
    }

    fn footer(&self, s: &State) {
        let m = &s.metrics;
        let y = LIST_Y + ROW_H * ROWS as f64 + 10.0;
        wash(0.08).setFill();
        NSBezierPath::fillRect(rect(PAD, y, INNER, 1.0));
        let heat = ["Normal", "Warm", "Hot", "Critical"][m.thermal.clamp(0, 3) as usize];
        let heat_color = match m.thermal {
            0 | 1 => primary(),
            2 => NSColor::systemOrangeColor(),
            _ => NSColor::systemRedColor(),
        };
        let mut items = vec![
            ("arrow.down", "Download", rate(m.net_in), primary()),
            ("arrow.up", "Upload", rate(m.net_out), primary()),
            ("display", "GPU", m.gpu.map_or("–".into(), |g| format!("{g:.0}%")), primary()),
            ("thermometer.medium", "Heat", heat.to_string(), heat_color),
        ];
        if let Some(b) = &m.battery {
            let icon = if b.charging { "battery.100percent.bolt" } else if b.plugged { "powerplug" } else { "battery.75percent" };
            let low = b.percent <= 15 && !b.plugged;
            let c = if low { NSColor::systemRedColor() } else { primary() };
            items.push((icon, "Battery", format!("{}%", b.percent), c));
        }
        let w = INNER / items.len() as f64;
        for (i, (icon, name, v, c)) in items.iter().enumerate() {
            let x = PAD + i as f64 * w;
            symbol(icon, rect(x, y + 10.0, w, 16.0), 11.0, &secondary());
            text(v, rect(x, y + 27.0, w, 16.0), 11.0, Weight::Medium, c, Align::Center);
            text(name, rect(x, y + 42.0, w, 14.0), 10.0, Weight::Regular, &secondary(), Align::Center);
        }
        let r = rect(PAD, H - 33.0, INNER - 40.0, 22.0);
        match &s.notice {
            Some((n, t)) if t.elapsed().as_secs() < 6 => {
                text(n, r, 11.0, Weight::Medium, &primary(), Align::Left);
            }
            _ => caption(&format!("Up {}", duration(m.uptime)), r, Align::Left),
        }
        let g = rect(W - PAD - 24.0, H - 34.0, 24.0, 24.0);
        if self.hot(g) {
            fill(g, 6.0, &wash(0.10));
        }
        symbol("gearshape", g, 13.0, &secondary());
        self.hit(g, Action::Menu, "Settings");
    }

    /// Gives VoiceOver the same buttons the pointer has.
    fn expose(&self) {
        let now: Vec<(NSRect, String)> =
            self.ivars().hits.borrow().iter().map(|h| (h.area, h.label.clone())).collect();
        if *self.ivars().exposed.borrow() == now {
            return;
        }
        let list: Vec<Retained<AnyObject>> = self
            .ivars()
            .hits
            .borrow()
            .iter()
            .map(|h| {
                let e = AxButton::alloc().set_ivars(AxIvars { action: h.action.clone() });
                let e: Retained<AxButton> = unsafe { msg_send![super(e), init] };
                // Accessibility measures from the bottom edge even though this view is flipped.
                let r = rect(h.area.origin.x, H - h.area.origin.y - h.area.size.height, h.area.size.width, h.area.size.height);
                unsafe {
                    e.setAccessibilityRole(Some(NSAccessibilityButtonRole));
                    e.setAccessibilityLabel(Some(&NSString::from_str(&h.label)));
                    e.setAccessibilityParent(Some(self));
                    e.setAccessibilityFrameInParentSpace(r);
                }
                e.into_super().into_super().into()
            })
            .collect();
        unsafe { self.setAccessibilityChildren(Some(&NSArray::from_retained_slice(&list))) };
        self.ivars().exposed.replace(now);
    }
}

fn accent(t: Tab) -> Color {
    match t {
        Tab::Cpu => NSColor::systemBlueColor(),
        Tab::Memory => NSColor::systemPurpleColor(),
        Tab::Disk => NSColor::systemTealColor(),
    }
}

fn row(i: usize) -> NSRect {
    // Rows bleed 8 pt into the margin so their contents line up with everything else.
    rect(PAD - 8.0, LIST_Y + i as f64 * ROW_H, INNER + 16.0, ROW_H)
}

fn inside(p: NSPoint, r: NSRect) -> bool {
    p.x >= r.origin.x && p.x < r.origin.x + r.size.width && p.y >= r.origin.y && p.y < r.origin.y + r.size.height
}

fn caption(s: &str, r: NSRect, a: Align) {
    text(s, r, 11.0, Weight::Regular, &secondary(), a);
}

fn pair(name: &str, value: &str, r: NSRect) {
    text(name, r, 12.0, Weight::Regular, &secondary(), Align::Left);
    text(value, r, 12.0, Weight::Medium, &primary(), Align::Right);
}

fn message(title: &str, detail: &str) {
    text(title, rect(PAD, LIST_Y + 92.0, INNER, 22.0), 14.0, Weight::Semibold, &primary(), Align::Center);
    caption(detail, rect(PAD, LIST_Y + 116.0, INNER, 18.0), Align::Center);
}

fn duration(s: u64) -> String {
    let (d, h, m) = (s / 86400, s / 3600 % 24, s / 60 % 60);
    if d > 0 { format!("{d}d {h}h") } else if h > 0 { format!("{h}h {m}m") } else { format!("{m}m") }
}

#[cfg(debug_assertions)]
impl Panel {
    pub fn ivars_opaque(&self) {
        self.ivars().opaque.set(true);
    }
}

/// Drives the real panel with synthetic mouse events for `--selftest`.
#[cfg(debug_assertions)]
impl Panel {
    pub fn click(&self, label: &str) {
        let hits = self.ivars().hits.borrow();
        let Some((i, h)) = hits.iter().enumerate().find(|(_, h)| h.label.starts_with(label)) else {
            let all: Vec<_> = hits.iter().map(|h| &h.label).collect();
            panic!("no control {label:?} in {all:?}");
        };
        let r = h.area;
        let window = self.window().expect("panel is open");
        assert!(window.isVisible(), "the panel closed because another app took focus; run again without switching apps");

        // VoiceOver must see the control where it is drawn.
        let want = window.convertRectToScreen(self.convertRect_toView(r, None));
        let kids = self.accessibilityChildren().unwrap();
        let got: NSRect = unsafe { msg_send![&*kids.objectAtIndex(i), accessibilityFrame] };
        assert!((got.origin.y - want.origin.y).abs() < 1.0, "accessibility frame {got:?}, drawn {want:?}");
        drop(hits);

        let mid = NSPoint::new(r.origin.x + r.size.width / 2.0, r.origin.y + r.size.height / 2.0);
        let p = self.convertPoint_toView(mid, None);
        for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
            let e = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                kind, p, NSEventModifierFlags::empty(), 0.0, window.windowNumber(), None, 0, 1, 1.0,
            );
            window.sendEvent(&e.unwrap());
        }
    }
}
