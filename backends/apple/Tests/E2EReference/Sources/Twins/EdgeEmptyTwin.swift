// Twin of examples/edge_empty: empty containers, ForEach collections,
// empty lazy List, and empty overlay/background modifiers.

import SwiftUI

struct EdgeEmptyTwin: View {
  var body: some View {
    ScrollView {
      VStack(alignment: .leading, spacing: 10) {
        Text("Edge Empty").font(.title)
        Text("Empty containers, lists, overlays, and stacks")
          .font(.subheadline)
          .foregroundStyle(.secondary)
        wuiDivider()
        emptyStacks
        wuiDivider()
        emptyFramedContainers
        wuiDivider()
        emptyForEach
        wuiDivider()
        emptyModifiers
        wuiDivider()
        emptyLazyList
        Spacer(minLength: 16)
      }
      .padding(16)
    }
  }

  private var emptyStacks: some View {
    VStack(alignment: .leading, spacing: 8) {
      Text("Empty stacks").font(.subheadline).foregroundStyle(.secondary)
      HStack(spacing: 8) {
        Text("[before]")
        VStack(spacing: 10) {}
        Text("[after]")
      }
      VStack(alignment: .leading, spacing: 6) {
        Text("above")
        HStack(spacing: 10) {}
        Text("below")
      }
    }
  }

  private var emptyFramedContainers: some View {
    VStack(alignment: .leading, spacing: 8) {
      Text("Empty ZStack & ScrollView").font(.subheadline).foregroundStyle(.secondary)
      HStack(spacing: 10) {
        ZStack {}
          .frame(width: 80, height: 28)
          .background(srgbHex(0xE2E8F0))
        ScrollView {}
          .frame(width: 140, height: 28)
          .background(srgbHex(0xF1F5F9))
        Text("framed").font(.caption).foregroundStyle(.secondary)
      }
    }
  }

  private var emptyForEach: some View {
    VStack(alignment: .leading, spacing: 6) {
      Text("Empty ForEach stacks").font(.subheadline).foregroundStyle(.secondary)
      VStack(spacing: 10) {
        ForEach(0 ..< 0, id: \.self) { index in
          Text("\(index)")
        }
      }
      HStack(spacing: 10) {
        ForEach(0 ..< 0, id: \.self) { index in
          Text("\(index)")
        }
      }
      Text("siblings remain intact").font(.caption).foregroundStyle(.secondary)
    }
  }

  private var emptyModifiers: some View {
    VStack(alignment: .leading, spacing: 8) {
      Text("Empty overlay & background").font(.subheadline).foregroundStyle(.secondary)
      Text("annotated")
        .padding(8)
        .background(srgbHex(0xDBEAFE))
        .overlay { EmptyView() }
        .background { EmptyView() }
    }
  }

  private var emptyLazyList: some View {
    VStack(alignment: .leading, spacing: 8) {
      Text("Empty lazy List").font(.subheadline).foregroundStyle(.secondary)
      List(0 ..< 0, id: \.self) { index in
        Text("\(index)")
      }
      .frame(height: 96)
      .background(srgbHex(0xF8FAFC))
    }
  }
}
