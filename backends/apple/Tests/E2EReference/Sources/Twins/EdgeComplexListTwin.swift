// Twin of examples/edge_complex_list: 150,000 rows mixing generated RGBA
// images, badges, multi-line cards, and compact metric rows.

import CoreGraphics
import SwiftUI

private let rowCount = 150_000

private func edgeComplexPattern(_ seed: Int, _ side: Int) -> CGImage? {
  var pixels = [UInt8](repeating: 0, count: side * side * 4)
  let phase = UInt8((seed * 37) % 128)
  for y in 0 ..< side {
    for x in 0 ..< side {
      let i = (y * side + x) * 4
      let gx = UInt8((x * 255) / max(side, 1))
      let gy = UInt8((y * 255) / max(side, 1))
      pixels[i] = gx &+ phase
      pixels[i + 1] = gy
      pixels[i + 2] = 255 &- (gx / 2)
      pixels[i + 3] = 255
    }
  }
  return pixels.withUnsafeBytes { buf in
    guard let base = buf.baseAddress else { return nil }
    let data = Data(bytes: base, count: buf.count) as CFData
    guard let provider = CGDataProvider(data: data) else { return nil }
    return CGImage(
      width: side, height: side,
      bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: side * 4,
      space: CGColorSpaceCreateDeviceRGB(),
      bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
      provider: provider, decode: nil, shouldInterpolate: false,
      intent: .defaultIntent
    )
  }
}

struct EdgeComplexListTwin: View {
  var body: some View {
    VStack(alignment: .leading, spacing: 10) {
      VStack(alignment: .leading, spacing: 10) {
        Text("150,000 mixed-content rows").font(.title)
        Text("Rows mix generated RGBA images, badges, and 1-3 text lines.")
          .font(.subheadline)
          .foregroundStyle(.secondary)
      }
      .padding(14)
      wuiDivider()
      List(0 ..< rowCount, id: \.self) { index in
        row(index)
      }
    }
  }

  private func chipColor(_ index: Int) -> Color {
    switch index % 4 {
    case 0: return srgbHex(0x3B82F6)
    case 1: return srgbHex(0x10B981)
    case 2: return srgbHex(0xF59E0B)
    default: return srgbHex(0xEF4444)
    }
  }

  @ViewBuilder
  private func thumbnail(_ seed: Int, _ side: Int) -> some View {
    if let img = edgeComplexPattern(seed, side) {
      Image(decorative: img, scale: 1)
        .resizable()
        .frame(width: CGFloat(side), height: CGFloat(side))
    } else {
      Color.clear.frame(width: CGFloat(side), height: CGFloat(side))
    }
  }

  @ViewBuilder
  private func row(_ index: Int) -> some View {
    Group {
      switch index % 4 {
      case 0:
        HStack(spacing: 10) {
          thumbnail(index, 36)
          VStack(alignment: .leading, spacing: 4) {
            Text("Asset #\(index)").font(.subheadline)
            Text("36x36 generated RGBA thumbnail")
              .font(.caption)
              .foregroundStyle(.secondary)
          }
        }
      case 1:
        VStack(alignment: .leading, spacing: 4) {
          HStack(spacing: 10) {
            Text("Release #\(index)").font(.subheadline)
            Spacer(minLength: 0)
            Text("BADGE")
              .font(.caption)
              .padding(.vertical, 2)
              .padding(.horizontal, 6)
              .background(srgbHex(0xDBEAFE))
          }
          Text("Second detail line for taller variable row height")
            .font(.caption)
            .foregroundStyle(.secondary)
          Text("Third line exercises mixed content measurement")
            .font(.caption)
            .foregroundStyle(.secondary)
        }
      case 2:
        HStack(spacing: 10) {
          thumbnail(index, 28)
          VStack(alignment: .leading, spacing: 4) {
            Text("Digest #\(index)").font(.subheadline)
            Text("28x28 image beside two summary lines")
              .font(.caption)
              .foregroundStyle(.secondary)
            Text("Mixed row variant #2")
              .font(.caption)
              .foregroundStyle(.secondary)
          }
          Spacer(minLength: 0)
          Text("MIX").font(.caption).foregroundStyle(.secondary)
        }
      default:
        HStack(spacing: 8) {
          Circle().fill(chipColor(index)).frame(width: 10, height: 10)
          Text("Metric #\(index)").font(.subheadline)
          Spacer(minLength: 0)
          Text("OK").font(.caption).foregroundStyle(.secondary)
        }
      }
    }
    .padding(.vertical, 8)
    .padding(.horizontal, 16)
  }
}
