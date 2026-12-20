// Material Design Icons as the examples draw them.
//
// `waterui_icons_material_icon` renders an icon as a `Picture` of its SVG
// path filled with the foreground colour at the 24×24 viewBox size (or the
// size the example frames it to). The twin of an example that uses one must
// draw the same path — a "closest SF Symbol" is a different glyph and shows
// up in the parity diff at every icon.
//
// `icon-paths.py` emits the `MaterialIcon`/`LucideIcon` enums with their raw
// path values at build time, from the same pinned packs the examples use.

import SwiftUI

#if os(iOS)
  import UIKit
#else
  import AppKit
#endif

extension MaterialIcon {
  private var pathData: String { rawValue }

  /// The icon as a filled shape in the current foreground style, framed to
  /// `size` points a side — `Svg` at its intrinsic 24pt, or `.size(w, h)`.
  func view(size: CGFloat = 24) -> some View {
    SvgPathShape(pathData: pathData, viewBox: 24)
      .fill(.foreground)
      .frame(width: size, height: size)
  }

  #if os(iOS)
    /// The icon rasterised as a template image `size` points a side, for the
    /// places SwiftUI accepts only an `Image` (tab items, bar buttons).
    func templateImage(size: CGFloat = 24) -> Image {
      let bounds = CGRect(x: 0, y: 0, width: size, height: size)
      let renderer = UIGraphicsImageRenderer(bounds: bounds)
      let image = renderer.image { _ in
        UIColor.black.setFill()
        UIBezierPath(cgPath: SvgPathShape(pathData: pathData, viewBox: 24).path(in: bounds).cgPath)
          .fill()
      }
      return Image(uiImage: image.withRenderingMode(.alwaysTemplate))
    }
  #else
    func templateImage(size: CGFloat = 24) -> Image {
      let bounds = CGRect(x: 0, y: 0, width: size, height: size)
      let image = NSImage(size: bounds.size, flipped: true) { _ in
        NSColor.black.setFill()
        NSBezierPath(cgPath: SvgPathShape(pathData: pathData, viewBox: 24).path(in: bounds).cgPath)
          .fill()
        return true
      }
      image.isTemplate = true
      return Image(nsImage: image)
    }
  #endif
}

extension LucideIcon {
  /// The icon as a stroked shape in the current foreground style — Lucide's
  /// glyphs are stroke-based (2-unit stroke, round caps/joins on the 24×24
  /// viewBox), unlike MDI's filled shapes.
  func view(size: CGFloat = 24) -> some View {
    SvgPathShape(pathData: rawValue, viewBox: 24)
      .stroke(.foreground, style: StrokeStyle(lineWidth: 2 * size / 24, lineCap: .round, lineJoin: .round))
      .frame(width: size, height: size)
  }
}

/// An SVG path (`d` attribute) as a SwiftUI shape, scaled from its viewBox
/// into the rect it is drawn in. Implements the SVG 1.1 path grammar: every
/// command in absolute and relative form, implicit command repetition, and
/// elliptical arcs converted through the centre parameterisation.
struct SvgPathShape: Shape {
  let pathData: String
  let viewBox: CGFloat

  func path(in rect: CGRect) -> Path {
    var builder = SvgPathBuilder()
    builder.parse(pathData)
    let scale = min(rect.width, rect.height) / viewBox
    return builder.path.applying(
      CGAffineTransform(translationX: rect.minX, y: rect.minY).scaledBy(x: scale, y: scale))
  }
}

private struct SvgPathBuilder {
  var path = Path()
  private var current = CGPoint.zero
  private var subpathStart = CGPoint.zero
  private var lastControl: CGPoint?
  private var lastCommand: Character = "M"

  mutating func parse(_ data: String) {
    var scanner = SvgScanner(data)
    var command: Character = "M"
    while let token = scanner.nextCommandOrNumber() {
      switch token {
      case .command(let c):
        command = c
      case .number(let n):
        scanner.pushBack(n)
      }
      apply(command, &scanner)
      // A repeated implicit command after `M`/`m` is `L`/`l`.
      if command == "M" { command = "L" } else if command == "m" { command = "l" }
    }
  }

  private mutating func apply(_ command: Character, _ scanner: inout SvgScanner) {
    let relative = command.isLowercase
    func point(_ x: CGFloat, _ y: CGFloat) -> CGPoint {
      relative ? CGPoint(x: current.x + x, y: current.y + y) : CGPoint(x: x, y: y)
    }
    switch command.uppercased() {
    case "M":
      let p = point(scanner.number(), scanner.number())
      path.move(to: p)
      current = p
      subpathStart = p
      lastControl = nil
    case "L":
      let p = point(scanner.number(), scanner.number())
      path.addLine(to: p)
      current = p
      lastControl = nil
    case "H":
      let x = scanner.number()
      let p = CGPoint(x: relative ? current.x + x : x, y: current.y)
      path.addLine(to: p)
      current = p
      lastControl = nil
    case "V":
      let y = scanner.number()
      let p = CGPoint(x: current.x, y: relative ? current.y + y : y)
      path.addLine(to: p)
      current = p
      lastControl = nil
    case "C":
      let c1 = point(scanner.number(), scanner.number())
      let c2 = point(scanner.number(), scanner.number())
      let p = point(scanner.number(), scanner.number())
      path.addCurve(to: p, control1: c1, control2: c2)
      current = p
      lastControl = c2
    case "S":
      let c1 = reflectedControl(for: "C")
      let c2 = point(scanner.number(), scanner.number())
      let p = point(scanner.number(), scanner.number())
      path.addCurve(to: p, control1: c1, control2: c2)
      current = p
      lastControl = c2
    case "Q":
      let c = point(scanner.number(), scanner.number())
      let p = point(scanner.number(), scanner.number())
      path.addQuadCurve(to: p, control: c)
      current = p
      lastControl = c
    case "T":
      let c = reflectedControl(for: "Q")
      let p = point(scanner.number(), scanner.number())
      path.addQuadCurve(to: p, control: c)
      current = p
      lastControl = c
    case "A":
      let rx = scanner.number()
      let ry = scanner.number()
      let rotation = scanner.number()
      let largeArc = scanner.number() != 0
      let sweep = scanner.number() != 0
      let p = point(scanner.number(), scanner.number())
      addArc(to: p, rx: rx, ry: ry, rotationDegrees: rotation, largeArc: largeArc, sweep: sweep)
      current = p
      lastControl = nil
    case "Z":
      path.closeSubpath()
      current = subpathStart
      lastControl = nil
    default:
      fatalError("SvgPathShape: unsupported path command '\(command)'")
    }
    lastCommand = Character(command.uppercased())
  }

  /// The reflection of the previous control point through the current
  /// point, or the current point when the previous command was not of the
  /// same family (SVG 1.1 §8.3.6 / §8.3.7).
  private func reflectedControl(for family: Character) -> CGPoint {
    guard let control = lastControl, lastCommand == family || lastCommand == (family == "C" ? "S" : "T")
    else { return current }
    return CGPoint(x: 2 * current.x - control.x, y: 2 * current.y - control.y)
  }

  /// SVG 1.1 implementation notes F.6.5: endpoint to centre parameterisation.
  private mutating func addArc(
    to end: CGPoint, rx: CGFloat, ry: CGFloat, rotationDegrees: CGFloat, largeArc: Bool, sweep: Bool
  ) {
    if current == end { return }
    if rx == 0 || ry == 0 {
      path.addLine(to: end)
      return
    }
    let phi = rotationDegrees * .pi / 180
    let cosPhi = cos(phi)
    let sinPhi = sin(phi)
    let dx = (current.x - end.x) / 2
    let dy = (current.y - end.y) / 2
    let x1 = cosPhi * dx + sinPhi * dy
    let y1 = -sinPhi * dx + cosPhi * dy
    var rx = abs(rx)
    var ry = abs(ry)
    let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry)
    if lambda > 1 {
      rx *= sqrt(lambda)
      ry *= sqrt(lambda)
    }
    let numerator = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1
    let denominator = rx * rx * y1 * y1 + ry * ry * x1 * x1
    var coefficient = sqrt(max(0, numerator / denominator))
    if largeArc == sweep { coefficient = -coefficient }
    let cx1 = coefficient * rx * y1 / ry
    let cy1 = -coefficient * ry * x1 / rx
    let cx = cosPhi * cx1 - sinPhi * cy1 + (current.x + end.x) / 2
    let cy = sinPhi * cx1 + cosPhi * cy1 + (current.y + end.y) / 2
    func angle(_ ux: CGFloat, _ uy: CGFloat, _ vx: CGFloat, _ vy: CGFloat) -> CGFloat {
      let dot = ux * vx + uy * vy
      let length = sqrt(ux * ux + uy * uy) * sqrt(vx * vx + vy * vy)
      var value = acos(max(-1, min(1, dot / length)))
      if ux * vy - uy * vx < 0 { value = -value }
      return value
    }
    let startAngle = angle(1, 0, (x1 - cx1) / rx, (y1 - cy1) / ry)
    var delta = angle((x1 - cx1) / rx, (y1 - cy1) / ry, (-x1 - cx1) / rx, (-y1 - cy1) / ry)
    if !sweep && delta > 0 { delta -= 2 * .pi }
    if sweep && delta < 0 { delta += 2 * .pi }
    let transform = CGAffineTransform(translationX: cx, y: cy).rotated(by: phi).scaledBy(x: rx, y: ry)
    path.addRelativeArc(
      center: .zero, radius: 1, startAngle: .radians(startAngle), delta: .radians(delta),
      transform: transform)
  }
}

/// Tokenises SVG path data: single-letter commands and numbers separated by
/// whitespace, commas, or nothing at all (`10-5`, `.5.5`, `1e-3`).
private struct SvgScanner {
  private let characters: [Character]
  private var index = 0
  private var pushedBack: CGFloat?

  enum Token {
    case command(Character)
    case number(CGFloat)
  }

  init(_ data: String) {
    characters = Array(data)
  }

  mutating func pushBack(_ value: CGFloat) {
    pushedBack = value
  }

  mutating func nextCommandOrNumber() -> Token? {
    if let value = pushedBack {
      pushedBack = nil
      return .number(value)
    }
    skipSeparators()
    guard index < characters.count else { return nil }
    let c = characters[index]
    if c.isLetter && c != "e" && c != "E" {
      index += 1
      return .command(c)
    }
    return .number(scanNumber())
  }

  mutating func number() -> CGFloat {
    if let value = pushedBack {
      pushedBack = nil
      return value
    }
    skipSeparators()
    precondition(index < characters.count, "SvgPathShape: path data ends inside a command")
    return scanNumber()
  }

  private mutating func skipSeparators() {
    while index < characters.count, characters[index] == "," || characters[index].isWhitespace {
      index += 1
    }
  }

  private mutating func scanNumber() -> CGFloat {
    var text = ""
    var seenDot = false
    var seenExponent = false
    if characters[index] == "-" || characters[index] == "+" {
      text.append(characters[index])
      index += 1
    }
    while index < characters.count {
      let c = characters[index]
      if c.isNumber {
        text.append(c)
      } else if c == "." && !seenDot && !seenExponent {
        seenDot = true
        text.append(c)
      } else if (c == "e" || c == "E") && !seenExponent {
        seenExponent = true
        text.append(c)
        if index + 1 < characters.count, characters[index + 1] == "-" || characters[index + 1] == "+" {
          index += 1
          text.append(characters[index])
        }
      } else {
        break
      }
      index += 1
    }
    guard let value = Double(text) else {
      fatalError("SvgPathShape: malformed number '\(text)' in path data")
    }
    return CGFloat(value)
  }
}
