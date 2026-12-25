// 从 assets/ 里的 svg 出应用图标与托盘图标。在仓库根目录跑：swift packaging/icon.swift
import AppKit

/// `margin` 是底板四周的留白（按 1024 画布算）
func render(_ svg: String = "icon", size: Int, margin: CGFloat, to path: String) throws {
    let icon = NSImage(contentsOfFile: "assets/\(svg).svg")!
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: size, pixelsHigh: size, bitsPerSample: 8,
        samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
        bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    let inset = margin * CGFloat(size) / 1024
    icon.draw(in: NSRect(x: 0, y: 0, width: size, height: size).insetBy(dx: inset, dy: inset))
    try rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: path))
}

// 应用图标按 macOS 图标网格留白；菜单栏里只有二十来个点高，几乎不留
try render(size: 1024, margin: 100, to: "assets/app-icon.png")
try render(size: 64, margin: 24, to: "assets/icon.png")
// 托盘另外两种状态；系统代理开着就用 icon.png
try render("tray-off", size: 64, margin: 24, to: "assets/tray-off.png")
try render("tray-tun", size: 64, margin: 24, to: "assets/tray-tun.png")
// Linux 的桌面图标；留白比 macOS 小
try render(size: 256, margin: 40, to: "assets/app-icon-256.png")
// Windows 的快捷方式与安装程序要 .ico：Vista 起一项里直接放 PNG 即可，头部 22 字节自己拼
let png = try Data(contentsOf: URL(fileURLWithPath: "assets/app-icon-256.png"))
var ico = Data([0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 1, 0, 32, 0])  // 一项；宽高填 0 表示 256；32 位色
for value in [UInt32(png.count), 22] {
    withUnsafeBytes(of: value.littleEndian) { ico.append(contentsOf: $0) }
}
try (ico + png).write(to: URL(fileURLWithPath: "assets/app-icon.ico"))
