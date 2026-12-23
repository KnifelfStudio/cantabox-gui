// 画应用图标与托盘图标。在仓库根目录跑：swift packaging/icon.swift
// 图形：一只盒子上面三条声波（Canta = 唱，Box = 盒子）
import AppKit

/// `margin` 是底板四周的留白（按 1024 画布算）
func render(size: Int, margin: CGFloat, to path: String) throws {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: size, pixelsHigh: size, bitsPerSample: 8,
        samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
        bytesPerRow: 0, bitsPerPixel: 0)!
    let context = NSGraphicsContext(bitmapImageRep: rep)!
    NSGraphicsContext.current = context
    let g = context.cgContext
    g.scaleBy(x: CGFloat(size) / 1024, y: CGFloat(size) / 1024)

    let side = 1024 - 2 * margin
    let board = CGRect(x: margin, y: margin, width: side, height: side)
    g.saveGState()
    g.addPath(CGPath(roundedRect: board, cornerWidth: side * 0.225, cornerHeight: side * 0.225, transform: nil))
    g.clip()
    // 与界面侧栏的品牌块同一组渐变（window.slint），左上到右下
    let colors = [0x1a5cff, 0x8e2fc4, 0x0093a8].map { (rgb: Int) in
        CGColor(
            srgbRed: CGFloat(rgb >> 16) / 255, green: CGFloat(rgb >> 8 & 0xff) / 255,
            blue: CGFloat(rgb & 0xff) / 255, alpha: 1)
    } as CFArray
    let gradient = CGGradient(colorsSpace: CGColorSpace(name: CGColorSpace.sRGB), colors: colors, locations: [0, 0.5, 1])!
    g.drawLinearGradient(gradient, start: CGPoint(x: board.minX, y: board.maxY), end: CGPoint(x: board.maxX, y: board.minY), options: [])
    g.restoreGState()

    // 图形按 824 的底板定坐标，随底板缩放
    g.translateBy(x: 512, y: 512)
    g.scaleBy(x: side / 824, y: side / 824)
    g.translateBy(x: -512, y: -512)
    g.setFillColor(CGColor(gray: 1, alpha: 1))
    func fill(_ x: CGFloat, _ y: CGFloat, _ w: CGFloat, _ h: CGFloat, _ r: CGFloat) {
        g.addPath(CGPath(roundedRect: CGRect(x: x, y: y, width: w, height: h), cornerWidth: r, cornerHeight: r, transform: nil))
        g.fillPath()
    }
    fill(292, 246, 440, 164, 40)  // 盒身
    fill(262, 428, 500, 68, 24)  // 盒盖
    fill(350, 548, 76, 150, 38)  // 三条声波
    fill(474, 548, 76, 228, 38)
    fill(598, 548, 76, 104, 38)

    try rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: path))
}

// 应用图标按 macOS 图标网格留白；菜单栏里只有二十来个点高，几乎不留
try render(size: 1024, margin: 100, to: "assets/app-icon.png")
try render(size: 64, margin: 24, to: "assets/icon.png")
