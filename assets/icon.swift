// Regenerates assets/AppIcon.icns: swift assets/icon.swift
import AppKit
let set = FileManager.default.temporaryDirectory.appendingPathComponent("AppIcon-\(getpid()).iconset")
try! FileManager.default.createDirectory(at: set, withIntermediateDirectories: true)
for base in [16, 32, 128, 256, 512] {
    for scale in [1, 2] {
        let px = base * scale, s = Double(px)
        let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
            samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        let r = NSRect(x: s * 0.1, y: s * 0.1, width: s * 0.8, height: s * 0.8)
        let shape = NSBezierPath(roundedRect: r, xRadius: s * 0.18, yRadius: s * 0.18)
        NSGradient(starting: NSColor(red: 0.10, green: 0.45, blue: 1, alpha: 1),
                   ending: NSColor(red: 0.05, green: 0.16, blue: 0.48, alpha: 1))!.draw(in: shape, angle: -90)
        let conf = NSImage.SymbolConfiguration(pointSize: s * 0.42, weight: .medium)
            .applying(.init(paletteColors: [.white]))
        let g = NSImage(systemSymbolName: "gauge.with.dots.needle.50percent", accessibilityDescription: nil)!
            .withSymbolConfiguration(conf)!
        g.draw(in: NSRect(x: (s - g.size.width) / 2, y: (s - g.size.height) / 2, width: g.size.width, height: g.size.height))
        let name = "icon_\(base)x\(base)\(scale == 2 ? "@2x" : "").png"
        try! rep.representation(using: .png, properties: [:])!.write(to: set.appendingPathComponent(name))
    }
}
let p = Process()
p.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
p.arguments = ["-c", "icns", set.path, "-o", "assets/AppIcon.icns"]
try! p.run(); p.waitUntilExit()
try! FileManager.default.removeItem(at: set)
