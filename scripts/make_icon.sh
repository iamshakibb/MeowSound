#!/usr/bin/env bash
# Regenerates assets/MeowSound.icns (squircle cat-face app icon) from assets/MeowSoundIcon.png.
# Run it only after changing the artwork: scripts/bundle.sh ships the committed icon as is.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
OUT_ICNS="${ROOT_DIR}/assets/MeowSound.icns"
SRC_PNG="${ROOT_DIR}/assets/MeowSoundIcon.png"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

if [[ ! -f "${SRC_PNG}" ]]; then
  echo "Error: source icon artwork not found at '${SRC_PNG}'" >&2
  exit 1
fi

for tool in swift oxipng python3; do
  if ! command -v "${tool}" >/dev/null 2>&1; then
    echo "Error: ${tool} is required to generate MeowSound.icns (swift: Xcode Command Line Tools, oxipng: brew install oxipng)" >&2
    exit 1
  fi
done

swift -O - "${SRC_PNG}" "${TMP_DIR}" <<'SWIFT'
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

/// Nudges opaque colors by at most 2/255 so neighboring rows repeat, which halves the PNG size.
func roundTowardPreviousRow(_ rep: NSBitmapImageRep) {
    guard let pixels = rep.bitmapData else { return }
    let stride = rep.bytesPerRow
    for y in 1..<rep.pixelsHigh {
        for x in 0..<rep.pixelsWide {
            let at = y * stride + x * 4
            guard pixels[at + 3] == 255, pixels[at - stride + 3] == 255 else { continue }
            for c in at..<(at + 3) {
                let above = Int(pixels[c - stride])
                let steps = (Double(Int(pixels[c]) - above) / 5).rounded()
                pixels[c] = UInt8(clamping: above + Int(steps) * 5)
            }
        }
    }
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
    if px >= 256 {
        roundTowardPreviousRow(rep)
    }
    guard let data = rep.representation(using: .png, properties: [:]) else {
        fail("Failed to encode PNG for \(filename)")
    }
    do {
        try data.write(to: URL(fileURLWithPath: "\(outDir)/\(filename)"))
    } catch {
        fail("Failed to write \(filename): \(error)")
    }
}

for px in [16, 32, 64, 128, 256, 512, 1024] {
    renderIcon(px: px, filename: "\(px).png")
}
SWIFT

oxipng --quiet --opt max --strip safe "${TMP_DIR}"/*.png

# iconutil stores the shared 256 and 512 px images twice, so it only writes the two entries that
# are not PNG (16 and 32 px at 1x) and the rest is added here.
mkdir "${TMP_DIR}/small.iconset"
cp "${TMP_DIR}/16.png" "${TMP_DIR}/small.iconset/icon_16x16.png"
cp "${TMP_DIR}/32.png" "${TMP_DIR}/small.iconset/icon_32x32.png"
iconutil -c icns "${TMP_DIR}/small.iconset" -o "${TMP_DIR}/small.icns"
python3 - "${TMP_DIR}" "${OUT_ICNS}" <<'PY'
import struct, sys
from pathlib import Path

src, out = map(Path, sys.argv[1:])
ENTRIES = {
    b"ic11": 32, b"ic12": 64, b"ic07": 128, b"ic13": 256, b"ic14": 512, b"ic10": 1024,
}
body = (src / "small.icns").read_bytes()[8:]
for kind, px in ENTRIES.items():
    png = (src / f"{px}.png").read_bytes()
    body += kind + struct.pack(">I", len(png) + 8) + png
out.write_bytes(b"icns" + struct.pack(">I", len(body) + 8) + body)
PY
echo "Generated ${OUT_ICNS}"
