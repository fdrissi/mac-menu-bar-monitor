// Makes docs/*.png from the panel snapshots:
//   cargo run -- --snapshot <dir> && swift assets/screenshots.swift <dir>
import AppKit
let dir = CommandLine.arguments[1]
let w = 372.0, h = 608.0, gap = 28.0
func sheet(_ names: [String], _ out: String) {
    let W = gap + Double(names.count) * (w + gap), H = h + gap * 2
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(W * 2), pixelsHigh: Int(H * 2), bitsPerSample: 8,
        samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    rep.size = NSSize(width: W, height: H)
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    for (i, n) in names.enumerated() {
        let r = NSRect(x: gap + Double(i) * (w + gap), y: gap, width: w, height: h)
        let shape = NSBezierPath(roundedRect: r, xRadius: 14, yRadius: 14)
        NSGraphicsContext.saveGraphicsState()
        let shadow = NSShadow()
        shadow.shadowBlurRadius = 18
        shadow.shadowOffset = NSSize(width: 0, height: -4)
        shadow.shadowColor = NSColor.black.withAlphaComponent(0.3)
        shadow.set()
        NSColor.gray.setFill()
        shape.fill()
        NSGraphicsContext.restoreGraphicsState()
        NSGraphicsContext.saveGraphicsState()
        shape.addClip()
        NSImage(contentsOfFile: "\(dir)/\(n).png")!.draw(in: r)
        NSGraphicsContext.restoreGraphicsState()
        NSColor.gray.withAlphaComponent(0.35).setStroke()
        shape.stroke()
    }
    try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: "docs/\(out).png"))
}
for mode in ["light", "dark"] {
    sheet(["cpu", "memory", "disk"].map { "\($0)-\(mode)" }, "panel-\(mode)")
}
sheet(["confirm-light", "confirm-dark"], "quit")
