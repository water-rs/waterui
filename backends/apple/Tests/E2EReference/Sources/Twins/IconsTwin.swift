// Twin of examples/icons. Both SVG packs use their original 24-point view boxes.
import SwiftUI

struct IconsTwin: View {
  var body: some View {
    ScrollView {
      VStack(spacing: 10) {
        Text("WaterUI Icon Packs").font(.system(size: 28))
        Text("Icon packs: SF Symbols, MDI, Lucide")
        wuiDivider()
        row("SF Symbols (Apple)") {
          Image(systemName: "house.fill")
          Image(systemName: "person.fill")
          Image(systemName: "gearshape")
          Image(systemName: "heart.fill")
          Image(systemName: "star.fill")
        }
        wuiDivider()
        row("Material Design Icons") {
          MaterialIcon.home.view()
          MaterialIcon.account.view()
          MaterialIcon.cog.view()
          MaterialIcon.heart.view()
          MaterialIcon.star.view()
        }
        wuiDivider()
        row("Lucide Icons") {
          LucideIcon.house.view()
          LucideIcon.user.view()
          LucideIcon.settings.view()
          LucideIcon.heart.view()
          LucideIcon.star.view()
        }
        wuiDivider()
        row("Colored Icons") {
          MaterialIcon.heart.view(size: 32).foregroundStyle(srgbHex(0xEF4444))
          LucideIcon.star.view(size: 32).foregroundStyle(srgbHex(0xF59E0B))
          MaterialIcon.checkCircle.view(size: 32).foregroundStyle(srgbHex(0x10B981))
          MaterialIcon.information.view(size: 32).foregroundStyle(srgbHex(0x3B82F6))
        }
      }
      .padding(16)
    }
  }

  private func row(_ title: String, @ViewBuilder icons: () -> some View) -> some View {
    VStack(spacing: 10) {
      Text(title).font(.system(size: 18))
      HStack(spacing: 16) { icons() }
    }
    .padding(14)
  }
}
