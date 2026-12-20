// Twin of examples/anchored_overlay: the anchor grid's first screen. All
// overlay actions are inert — only the settled first screen is compared.

import SwiftUI

struct AnchoredOverlayTwin: View {
  var body: some View {
    VStack(spacing: 10) {
      Text("Anchored Overlay").font(.title).bold()
      Text("Tap an anchor; the overlay tracks it and stays inside the window.")
        .font(.caption).foregroundStyle(.secondary)
      HStack(spacing: 12) {
        Button("Top (flips)") {}
        Button("Top Start") {}
        Button("Top End") {}
      }
      Spacer(minLength: 0)
      HStack(spacing: 12) {
        Button("Leading") {}
        Button("Bottom") {}
        Button("Trailing") {}
        Button("Top (fits)") {}
        Button("Manual") {}
      }
      Spacer(minLength: 0)
      HStack(spacing: 12) {
        Button("Bottom (flips)") {}
        Button("Bottom Start") {}
        Button("Bottom End") {}
      }
    }
    .padding(14)
  }
}
