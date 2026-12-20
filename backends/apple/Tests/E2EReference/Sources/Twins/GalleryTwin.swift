// Twin of examples/gallery with every section expanded and Buttons selected.
import SwiftUI

struct GalleryTwin: View {
  @State private var selected: Int? = 0
  @State private var compactColumn: NavigationSplitViewColumn = .detail

  var body: some View {
    NavigationSplitView(preferredCompactColumn: $compactColumn) {
      List(selection: $selected) {
        Section("Actions", isExpanded: .constant(true)) {
          row("Buttons", .gestureTapButton).tag(0)
        }
        Section("Inputs", isExpanded: .constant(true)) {
          row("Text Field", .formTextbox).tag(1)
          row("Slider", .tune).tag(2)
          row("Stepper", .numeric).tag(3)
        }
        Section("Selection", isExpanded: .constant(true)) {
          row("Toggle", .toggleSwitch).tag(4)
          row("Picker", .formatListBulleted).tag(5)
        }
        Section("Display", isExpanded: .constant(true)) {
          row("Label", .textBoxOutline).tag(6)
          row("Progress", .gauge).tag(7)
          row("Pager", .home).tag(8)
        }
      }
      .navigationSplitViewColumnWidth(min: 240, ideal: 320, max: 480)
    } detail: {
      NavigationStack {
        VStack(spacing: 10) {
          Button("Automatic") {}
          Button("Plain") {}.buttonStyle(.plain)
          Button("Bordered") {}.buttonStyle(.bordered)
          Button("Prominent") {}.buttonStyle(.borderedProminent)
          Button("保存") {}.buttonStyle(.bordered)
        }
        .padding(14)
        .padding(20)
        .navigationTitle("Buttons")
      }
    }
  }

  private func row(_ title: String, _ icon: MaterialIcon) -> some View {
    HStack(spacing: 10) {
      icon.view(size: 20)
      Text(title)
    }
  }
}
