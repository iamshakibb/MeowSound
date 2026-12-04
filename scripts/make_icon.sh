#!/usr/bin/env bash
# Generates a native macOS squircle cat-face icon (MeowSound.icns) from assets/MeowSoundIcon.png.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
OUT_ICNS="${1:-${ROOT_DIR}/target/MeowSound.icns}"
SRC_PNG="${2:-${ROOT_DIR}/assets/MeowSoundIcon.png}"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT
ICONSET="${TMP_DIR}/MeowSound.iconset"
mkdir -p "${ICONSET}"

if [[ ! -f "${SRC_PNG}" ]]; then
  echo "Error: source icon artwork not found at '${SRC_PNG}'" >&2
  exit 1
fi

if ! command -v swift >/dev/null 2>&1; then
  echo "Error: swift (Xcode Command Line Tools) is required to generate MeowSound.icns" >&2
  exit 1
fi

swift - "${SRC_PNG}" "${ICONSET}" <<'SWIFT'
import AppKit
import CoreGraphics
import Foundation

let srcPath = CommandLine.arguments[1]
let outDir = CommandLine.arguments[2]

func fail(_ msg: String) -> Never {
    fputs("make_icon.sh: \(msg)\n", stderr)
    exit(1)
}

guard let srcImage = NSImage(contentsOfFile: srcPath),
      let srcCg = srcImage.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
    fail("Failed to load source PNG at \(srcPath)")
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
    ctx.interpolationQuality = .high

    // Transparent margin matching macOS Big Sur / Sequoia / Tahoe squircle icon grid
    let pad = size * 0.09
    let rect = CGRect(x: pad, y: pad, width: size - pad * 2, height: size - pad * 2)
    let radius = rect.width * 0.225
    let bgPath = CGPath(roundedRect: rect, cornerWidth: radius, cornerHeight: radius, transform: nil)

    // Subtle macOS icon drop shadow under the squircle (only visible at >= 32px)
    if px >= 32 {
        ctx.saveGState()
        ctx.setShadow(
            offset: CGSize(width: 0, height: -size * 0.015),
            blur: size * 0.028,
            color: CGColor(red: 0.0, green: 0.0, blue: 0.0, alpha: 0.35)
        )
        ctx.addPath(bgPath)
        ctx.setFillColor(CGColor(red: 0.08, green: 0.10, blue: 0.16, alpha: 1.0))
        ctx.fillPath()
        ctx.restoreGState()
    }

    // Clip to squircle and draw the cat-face artwork
    ctx.saveGState()
    ctx.addPath(bgPath)
    ctx.clip()
    ctx.draw(srcCg, in: rect)
    ctx.restoreGState()

    // Crisp subtle inner edge highlight
    ctx.addPath(bgPath)
    ctx.setStrokeColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 0.14))
    ctx.setLineWidth(max(1.0, size * 0.012))
    ctx.strokePath()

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
