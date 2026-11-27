#!/usr/bin/env bash
# Generates a native macOS squircle mixer icon (SoundMix.icns) using CoreGraphics + iconutil.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
OUT_ICNS="${1:-${ROOT_DIR}/target/SoundMix.icns}"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT
ICONSET="${TMP_DIR}/SoundMix.iconset"
mkdir -p "${ICONSET}"

if ! command -v swift >/dev/null 2>&1; then
  echo "Error: swift (Xcode Command Line Tools) is required to generate SoundMix.icns" >&2
  exit 1
fi

swift - "${ICONSET}" <<'SWIFT'
import AppKit
import CoreGraphics
import Foundation

let outDir = CommandLine.arguments[1]

func fail(_ msg: String) -> Never {
    fputs("make_icon.sh: \(msg)\n", stderr)
    exit(1)
}

func renderIcon(px: Int, filename: String) {
    let size = CGFloat(px)
    guard let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil,
        pixelsWide: px,
        pixelsHigh: px,
        bitsPerSample: 8,
        samplesPerPixel: 4,
        hasAlpha: true,
        isPlanar: false,
        colorSpaceName: .calibratedRGB,
        bytesPerRow: 0,
        bitsPerPixel: 0
    ) else {
        fail("Failed to allocate \(px)x\(px) bitmap rep")
    }

    guard let gctx = NSGraphicsContext(bitmapImageRep: rep) else {
        fail("Failed to create NSGraphicsContext for \(filename)")
    }

    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = gctx
    let ctx = gctx.cgContext

    // Transparent margin matching macOS Big Sur / Sequoia / Tahoe squircle icon grid
    let pad = size * 0.09
    let rect = CGRect(x: pad, y: pad, width: size - pad * 2, height: size - pad * 2)
    let radius = rect.width * 0.225
    let bgPath = CGPath(roundedRect: rect, cornerWidth: radius, cornerHeight: radius, transform: nil)

    // Deep graphite-to-indigo gradient background
    ctx.saveGState()
    ctx.addPath(bgPath)
    ctx.clip()
    let cs = CGColorSpaceCreateDeviceRGB()
    let colors = [
        CGColor(red: 0.11, green: 0.13, blue: 0.20, alpha: 1.0),
        CGColor(red: 0.06, green: 0.07, blue: 0.11, alpha: 1.0),
    ] as CFArray
    if let grad = CGGradient(colorsSpace: cs, colors: colors, locations: [0.0, 1.0]) {
        ctx.drawLinearGradient(
            grad,
            start: CGPoint(x: rect.midX, y: rect.maxY),
            end: CGPoint(x: rect.midX, y: rect.minY),
            options: []
        )
    }
    ctx.restoreGState()

    // Subtle crisp border
    ctx.addPath(bgPath)
    ctx.setStrokeColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 0.14))
    ctx.setLineWidth(max(1.0, size * 0.014))
    ctx.strokePath()

    // 3 vertical audio mixer faders (cyan/teal accent + crisp white thumbs)
    let trackW = rect.width * 0.075
    let trackH = rect.height * 0.56
    let trackY = rect.minY + (rect.height - trackH) * 0.5
    let xOffsets: [CGFloat] = [0.28, 0.50, 0.72]
    let levels: [CGFloat] = [0.68, 0.34, 0.80]
    let knobR = rect.width * 0.088

    for (idx, xf) in xOffsets.enumerated() {
        let cx = rect.minX + rect.width * xf
        let tRect = CGRect(x: cx - trackW * 0.5, y: trackY, width: trackW, height: trackH)
        let tPath = CGPath(roundedRect: tRect, cornerWidth: trackW * 0.5, cornerHeight: trackW * 0.5, transform: nil)
        ctx.addPath(tPath)
        ctx.setFillColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 0.18))
        ctx.fillPath()

        let fillH = trackH * levels[idx]
        let fRect = CGRect(x: cx - trackW * 0.5, y: trackY, width: trackW, height: fillH)
        let fPath = CGPath(roundedRect: fRect, cornerWidth: trackW * 0.5, cornerHeight: trackW * 0.5, transform: nil)
        ctx.addPath(fPath)
        ctx.setFillColor(CGColor(red: 0.24, green: 0.78, blue: 0.96, alpha: 1.0))
        ctx.fillPath()

        let ky = trackY + fillH
        let kRect = CGRect(x: cx - knobR, y: ky - knobR, width: knobR * 2, height: knobR * 2)
        ctx.setFillColor(CGColor(red: 0.98, green: 0.99, blue: 1.0, alpha: 1.0))
        ctx.fillEllipse(in: kRect)
    }

    NSGraphicsContext.restoreGraphicsState()
    guard let data = rep.representation(using: .png, properties: [:]) else {
        fail("Failed to encode PNG for \(filename)")
    }
    do {
        try data.write(to: URL(fileURLWithPath: "\(outDir)/\(filename)"))
    } catch {
        fail("Failed to write \(filename): \(error)")
    }
}

let specs: [(Int, String)] = [
    (16, "icon_16x16.png"),
    (32, "icon_16x16@2x.png"),
    (32, "icon_32x32.png"),
    (64, "icon_32x32@2x.png"),
    (128, "icon_128x128.png"),
    (256, "icon_128x128@2x.png"),
    (256, "icon_256x256.png"),
    (512, "icon_256x256@2x.png"),
    (512, "icon_512x512.png"),
    (1024, "icon_512x512@2x.png"),
]
for (px, name) in specs {
    renderIcon(px: px, filename: name)
}
SWIFT

mkdir -p "$(dirname "${OUT_ICNS}")"
iconutil -c icns "${ICONSET}" -o "${OUT_ICNS}"
echo "Generated ${OUT_ICNS}"
