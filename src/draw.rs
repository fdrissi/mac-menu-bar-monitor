//! Small drawing toolkit over AppKit: text, shapes, symbols, number formats.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, Message};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::RefCell;
use std::collections::HashMap;

type Attributes = Retained<NSDictionary<NSAttributedStringKey, AnyObject>>;

thread_local! {
    // Colors are keyed by address. Each entry keeps its color alive, so an address cannot be
    // reused while its key exists.
    static ATTRIBUTES: RefCell<HashMap<(u64, Weight, usize, Align), (Attributes, Color, f64)>> = RefCell::default();
    static SYMBOLS: RefCell<HashMap<(String, u64, usize), (Retained<NSImage>, Color)>> = RefCell::default();
}

/// Far above what the panel uses; only a guard against colors that are created per call.
const CACHE_LIMIT: usize = 256;

pub fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

pub type Color = Retained<NSColor>;

pub fn primary() -> Color {
    NSColor::labelColor()
}
pub fn secondary() -> Color {
    NSColor::secondaryLabelColor()
}
pub fn alpha(c: &NSColor, a: f64) -> Color {
    c.colorWithAlphaComponent(a)
}
/// Faint fill for tracks, cards and hover states; adapts to light and dark.
pub fn wash(a: f64) -> Color {
    NSColor::labelColor().colorWithAlphaComponent(a)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Weight {
    Regular,
    Medium,
    Semibold,
}

/// One line of text, vertically centred in `r`, truncated with an ellipsis.
pub fn text(s: &str, r: NSRect, size: f64, weight: Weight, color: &NSColor, align: Align) {
    let (a, h) = cached_attributes(size, weight, color, align);
    let s = NSString::from_str(s);
    unsafe {
        let y = r.origin.y + ((r.size.height - h) / 2.0).round();
        s.drawInRect_withAttributes(rect(r.origin.x, y, r.size.width, h), Some(&a));
    }
}

pub fn width(s: &str, size: f64, weight: Weight) -> f64 {
    let (a, _) = cached_attributes(size, weight, &primary(), Align::Left);
    unsafe { NSString::from_str(s).sizeWithAttributes(Some(&a)).width.ceil() }
}

/// Attributes and line height.
fn cached_attributes(size: f64, weight: Weight, color: &NSColor, align: Align) -> (Attributes, f64) {
    let key = (size.to_bits(), weight, color as *const _ as usize, align);
    ATTRIBUTES.with_borrow_mut(|c| {
        if c.len() > CACHE_LIMIT {
            c.clear();
        }
        let (a, _, h) = c.entry(key).or_insert_with(|| {
            let a = attributes(size, weight, color, align);
            let h = unsafe { NSString::from_str("Ag").sizeWithAttributes(Some(&a)).height };
            (a, color.retain(), h)
        });
        (a.clone(), *h)
    })
}

fn attributes(size: f64, weight: Weight, color: &NSColor, align: Align) -> Attributes {
    unsafe {
        let w = match weight {
            Weight::Regular => NSFontWeightRegular,
            Weight::Medium => NSFontWeightMedium,
            Weight::Semibold => NSFontWeightSemibold,
        };
        let font = NSFont::monospacedDigitSystemFontOfSize_weight(size, w);
        let p = NSMutableParagraphStyle::new();
        p.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        p.setAlignment(match align {
            Align::Left => NSTextAlignment::Left,
            Align::Center => NSTextAlignment::Center,
            Align::Right => NSTextAlignment::Right,
        });
        let keys = [NSFontAttributeName, NSForegroundColorAttributeName, NSParagraphStyleAttributeName];
        let vals: [&AnyObject; 3] = [&font, color, &p];
        NSDictionary::from_slices(&keys, &vals)
    }
}

pub fn fill(r: NSRect, radius: f64, c: &NSColor) {
    c.setFill();
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(r, radius, radius).fill();
}

/// Horizontal meter. `f` is 0–1.
pub fn meter(r: NSRect, f: f64, c: &NSColor) {
    let rad = r.size.height / 2.0;
    fill(r, rad, &wash(0.10));
    let w = (r.size.width * f.clamp(0.0, 1.0)).max(r.size.height);
    fill(rect(r.origin.x, r.origin.y, w, r.size.height), rad, c);
}

/// Filled line chart of values 0–100, newest at the right edge.
pub fn chart(r: NSRect, values: impl ExactSizeIterator<Item = f64>, slots: usize, c: &NSColor) {
    let (x0, y0, w, h) = (r.origin.x, r.origin.y, r.size.width, r.size.height);
    wash(0.08).setFill();
    for i in 0..3 {
        NSBezierPath::fillRect(rect(x0, y0 + (h - 1.0) * i as f64 / 2.0, w, 1.0));
    }
    let n = values.len();
    if n < 2 {
        return;
    }
    let step = w / (slots - 1) as f64;
    let first = x0 + w - step * (n - 1) as f64;
    let line = NSBezierPath::bezierPath();
    for (i, v) in values.enumerate() {
        let p = NSPoint::new(first + step * i as f64, y0 + h - h * v.clamp(0.0, 100.0) / 100.0);
        if i == 0 { line.moveToPoint(p) } else { line.lineToPoint(p) }
    }
    let area = NSBezierPath::bezierPath();
    area.appendBezierPath(&line);
    area.lineToPoint(NSPoint::new(x0 + w, y0 + h));
    area.lineToPoint(NSPoint::new(first, y0 + h));
    area.closePath();
    alpha(c, 0.18).setFill();
    area.fill();
    c.setStroke();
    line.setLineWidth(1.5);
    line.setLineJoinStyle(NSLineJoinStyle::Round);
    line.stroke();
}

/// SF Symbol centred in `r`.
pub fn symbol(name: &str, r: NSRect, size: f64, c: &NSColor) {
    let key = (name.to_string(), size.to_bits(), c as *const _ as usize);
    let img = SYMBOLS.with_borrow_mut(|m| {
        if m.len() > CACHE_LIMIT {
            m.clear();
        }
        if !m.contains_key(&key) {
            m.insert(key.clone(), (tinted(name, size, c)?, c.retain()));
        }
        m.get(&key).map(|e| e.0.clone())
    });
    if let Some(img) = img {
        let s = img.size();
        let x = r.origin.x + (r.size.width - s.width) / 2.0;
        let y = r.origin.y + (r.size.height - s.height) / 2.0;
        image(&img, rect(x, y, s.width, s.height));
    }
}

fn tinted(name: &str, size: f64, c: &NSColor) -> Option<Retained<NSImage>> {
    let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None)?;
    let conf = NSImageSymbolConfiguration::configurationWithPointSize_weight(size, unsafe { NSFontWeightMedium })
        .configurationByApplyingConfiguration(&NSImageSymbolConfiguration::configurationWithPaletteColors(
            &NSArray::from_slice(&[c]),
        ));
    img.imageWithSymbolConfiguration(&conf)
}

pub fn image(img: &NSImage, r: NSRect) {
    unsafe {
        img.drawInRect_fromRect_operation_fraction_respectFlipped_hints(
            r,
            NSRect::ZERO,
            NSCompositingOperation::SourceOver,
            1.0,
            true,
            None,
        )
    };
}

fn scaled(b: f64, base: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut v, mut u) = (b.max(0.0), 0);
    while v >= base * 0.9995 && u < 4 {
        v /= base;
        u += 1;
    }
    // Decimals only where they carry information.
    if u >= 3 && v < 99.95 { format!("{v:.1} {}", UNITS[u]) } else { format!("{v:.0} {}", UNITS[u]) }
}

/// Memory: 1024-based, like Activity Monitor.
pub fn mem(b: u64) -> String {
    scaled(b as f64, 1024.0)
}
/// Storage: 1000-based, like Finder.
pub fn disk(b: u64) -> String {
    scaled(b as f64, 1000.0)
}
pub fn rate(b: f64) -> String {
    format!("{}/s", scaled(if b < 1000.0 { 0.0 } else { b }, 1000.0).replace("0 B", "0 KB"))
}

/// App icon, rendered once at the size it is shown (20 pt, sharp on Retina). The original
/// carries every size up to 1024 px and is far slower to draw.
pub fn system_icon(path: &str) -> Retained<NSImage> {
    let full = NSWorkspace::sharedWorkspace().iconForFile(&NSString::from_str(path));
    let small = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), std::ptr::null_mut(), 40, 40, 8, 4, true, false, NSDeviceRGBColorSpace, 0, 0,
        )
    };
    let Some(rep) = small else { return full };
    let Some(context) = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep) else { return full };
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&context));
    full.drawInRect(rect(0.0, 0.0, 40.0, 40.0));
    NSGraphicsContext::restoreGraphicsState_class();
    let out = NSImage::initWithSize(NSImage::alloc(), NSSize::new(20.0, 20.0));
    rep.setSize(NSSize::new(20.0, 20.0));
    out.addRepresentation(&rep);
    out
}

#[cfg(debug_assertions)]
pub fn png(view: &NSView, path: &str) {
    let b = view.bounds();
    let rep = view.bitmapImageRepForCachingDisplayInRect(b).unwrap();
    view.cacheDisplayInRect_toBitmapImageRep(b, &rep);
    let data = unsafe {
        rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    };
    data.unwrap().writeToFile_atomically(&NSString::from_str(path), true);
}

pub fn attributed(s: &str) -> Retained<NSAttributedString> {
    let a = attributes(12.0, Weight::Medium, &primary(), Align::Left);
    unsafe {
        NSAttributedString::initWithString_attributes(NSAttributedString::alloc(), &NSString::from_str(s), Some(&a))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(mem(1536 << 20), "1.5 GB");
        assert_eq!(mem(1023 << 20), "1023 MB");
        assert_eq!(disk(432_000_000_000), "432 GB");
        assert_eq!(disk(999_999_999_999), "1.0 TB");
        assert_eq!(rate(12.0), "0 KB/s");
        assert_eq!(rate(10_000.0), "10 KB/s");
        assert_eq!(rate(2_500_000.0), "2 MB/s");
    }
}
