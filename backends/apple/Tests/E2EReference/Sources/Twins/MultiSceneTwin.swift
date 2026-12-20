// Twin of examples/multi_scene: the multi-scene first screen. The snackbar
// action is inert — only the settled first screen is compared.

import SwiftUI

struct MultiSceneTwin: View {
  var body: some View {
    VStack(spacing: 10) {
      Text("Multi-Scene").font(.title).bold()
      Text("Every scene builds this content fresh.")
      Button("Show snackbar") {}
      Spacer(minLength: 0)
    }
    .padding(14)
  }
}
