// Twin of examples/keyboard_panel: the chat transcript plus composer first
// screen. The draft binding keeps its initial value — only the settled
// first screen is compared.

import SwiftUI

struct KeyboardPanelTwin: View {
  @State private var draft = ""

  var body: some View {
    VStack(spacing: 10) {
      ScrollView {
        VStack(spacing: 10) {
          bubble("Are we still on for Saturday?", outgoing: false)
          bubble("Yes — trailhead at nine, right?", outgoing: true)
          bubble("Nine works. The weather is supposed to be clear.", outgoing: false)
          bubble("I'll bring coffee and the topo map.", outgoing: true)
          bubble("Can you grab me an extra water bottle?", outgoing: false)
          bubble("Done. Two litres in the side pocket.", outgoing: true)
          bubble("Perfect. See you there.", outgoing: false)
          bubble("See you. Don't forget the permits this time.", outgoing: true)
        }
        .padding(12)
      }
      HStack(spacing: 10) {
        VStack(alignment: .leading, spacing: 4) {
          Text("Message")
          TextField("", text: $draft)
        }
        Button("Send") { draft = "" }
      }
      .padding(12)
      .background(srgbHex(0xF7F7F9))
    }
  }

  private func bubble(_ message: String, outgoing: Bool) -> some View {
    HStack(spacing: 10) {
      if outgoing { Spacer(minLength: 0) }
      Text(message)
        .font(.body)
        .foregroundStyle(outgoing ? Color.white : Color.primary)
        .padding(10)
        .background(srgbHex(outgoing ? 0x0B93F6 : 0xE9E9EB))
      if !outgoing { Spacer(minLength: 0) }
    }
  }
}
