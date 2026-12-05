// Twin of examples/markdown: the example renders `include_markdown!("example.md")`
// inside a scroll view. `Text(AttributedString(markdown:))` does not style
// headings, lists, blockquotes or tables, so the twin rebuilds the document as
// the equivalent hand-written SwiftUI tree — what a SwiftUI developer would
// produce for the same content.
//
// WaterUI markdown chrome reproduced here (heading levels consume the
// framework's semantic font slots, resolved to platform text styles):
//   # -> .title bold, ## -> .headline bold, ### -> .body bold
//   Every bold here — headings, table header cells, the code block's
//   language name — is WaterUI's `.bold()`, the platform bold, which is
//   SwiftUI's `.bold()`, not `.fontWeight(.bold)`: a text style takes its
//   own bold (iOS headline bold is Semibold, macOS headline bold is Heavy),
//   and unstyled text the plain bold (Bold on macOS).
//   fenced blocks get a header row (language name + Copy) over the
//   SurfaceVariant fill, and the code text is the syntect base16-ocean.light
//   palette at Body.font_size(14).monospaced() (components/foundation/text/src/
//   code.rs `default_rendering`)

import SwiftUI

#if os(iOS)
  import UIKit
#else
  import AppKit
#endif

struct MarkdownTwin: View {
    var body: some View {
        // The example's column: `hstack((button("Find"), spacer()))` above a
        // `zstack` whose top layer is the `when`-hidden search row — the
        // Find control never overlays the document; only the open panel does.
        VStack(spacing: 10) {
            HStack {
                Button("Find") {}
                Spacer()
            }
            .padding(EdgeInsets(top: 14, leading: 14, bottom: 0, trailing: 14))

            ZStack {
                ScrollView {
            VStack(alignment: .leading, spacing: 10) {
                Text("WaterUI Markdown").font(.title).bold()
                Text("WaterUI supports rendering **Markdown** content natively across all platforms.")

                heading("Text Formatting")
                Text(inlineCodeRuns("You can use **bold**, *italic*, and `inline code` in your text. Combine them for ***bold italic*** text."))

                heading("Code Blocks")
                Text("Here's a Rust example:")
                codeBlock("Rust", [
                    ("fn", .codeKeyword),
                    (" ", .codeText),
                    ("main", .codeFunction),
                    ("() {", .codeText),
                    ("\n    println!(", .codeText),
                    ("\"", .codeText),
                    ("Hello, WaterUI!", .codeString),
                    ("\"", .codeText),
                    (");", .codeText),
                    ("\n}", .codeText),
                    ("\n", .codeText),
                ])
                Text("And some Swift code:")
                codeBlock("Swift", [
                    ("import", .codeKeyword),
                    (" SwiftUI", .codeText),
                    ("\n", .codeText),
                    ("\nstruct", .codeKeyword),
                    (" ContentView: View {", .codeText),
                    ("\n    var", .codeKeyword),
                    (" body: some View {", .codeText),
                    ("\n        Text(", .codeText),
                    ("\"Hello, World!\"", .codeString),
                    (")", .codeText),
                    ("\n    }", .codeText),
                    ("\n}", .codeText),
                    ("\n", .codeText),
                ])

                heading("Lists")
                Text("Unordered List").font(.body).bold()
                VStack(alignment: .leading, spacing: 10) {
                    bullet("First item")
                    bullet("Second item")
                    bullet("Third item")
                }
                Text("Ordered List").font(.body).bold()
                VStack(alignment: .leading, spacing: 10) {
                    numbered(1, "Step one")
                    numbered(2, "Step two")
                    numbered(3, "Step three")
                }

                heading("Blockquotes")
                HStack(spacing: 0) {
                    Rectangle().fill(Color.secondary.opacity(0.4)).frame(width: 3)
                    // The example's two quote lines are a CommonMark soft
                    // break, which renders as a space.
                    Text("WaterUI brings the power of native UI to Rust developers. Build once, run everywhere.")
                        .foregroundStyle(.secondary)
                        .padding(.leading, 10)
                }

                heading("Tables")
                Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 6) {
                    GridRow {
                        Text("Platform").bold()
                        Text("Backend").bold()
                        Text("Status").bold()
                    }
                    wuiDivider()
                    GridRow { Text("iOS"); Text("SwiftUI"); Text("Ready") }
                    GridRow { Text("macOS"); Text("AppKit"); Text("Ready") }
                    GridRow { Text("Android"); Text("View"); Text("Ready") }
                }

                wuiDivider()

                Text("Visit [WaterUI on GitHub](https://github.com/water-rs/waterui) for more information.")
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
            }

                // `vstack((when(open, search_bar), spacer())).padding()` —
                // the search row contributes nothing while the panel is
                // closed, so the overlay column is just a spacer.
                VStack {
                    Spacer()
                }
                .padding()
            }
        }
    }

    private func heading(_ s: String) -> some View {
        Text(s).font(.headline).bold()
    }

    // The example emits `hstack((text("• "), item))` / `hstack((text("{}. "),
    // item))` with the default 10pt spacing.
    private func bullet(_ s: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Text("• ")
            Text(s)
        }
    }

    private func numbered(_ n: Int, _ s: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Text("\(n). ")
            Text(s)
        }
    }

    // code.rs: native rounded surface (cornerRadius 12, Border 0.5pt) with a
    // Caption bold MutedForeground header + Borderless Caption Accent Copy
    // button over Body.monospaced() highlighted source and 14pt inner padding.
    // The highlight chunks keep the fence's trailing newline, so the rendered
    // text carries a closing empty line.
    private func codeBlock(_ lang: String, _ spans: [(String, CodeSpanColor)]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text(lang).font(.caption).bold().foregroundStyle(.secondary)
                Spacer(minLength: 0)
                Button("Copy") {}
                    .buttonStyle(.borderless)
                    .font(.caption)
                    .foregroundStyle(Color.accentColor)
            }
            Text(spans.reduce(into: AttributedString()) { result, span in
                var part = AttributedString(span.0)
                part.foregroundColor = span.1.color
                result.append(part)
            })
            .font(.body.monospaced())
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(14)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(codeSurface)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .stroke(codeBorder, lineWidth: 0.5)
        )
    }

    private var codeBorder: Color {
        #if os(iOS)
            Color(uiColor: .separator)
        #else
            Color(nsColor: .separatorColor)
        #endif
    }

    /// The example's inline code: WaterUI's `inline_code_style`
    /// monospaces the run over a `SurfaceVariant` fill
    /// (components/foundation/text/src/styled.rs), which the markdown
    /// initializer drops — paint it on the code presentation intent
    /// (water-rs/waterui#3593).
    private func inlineCodeRuns(_ source: String) -> AttributedString {
        var attributed: AttributedString
        do {
            attributed = try AttributedString(markdown: source)
        } catch {
            preconditionFailure("inline-code markdown literal failed to parse: \(error)")
        }
        for run in attributed.runs where run.inlinePresentationIntent?.contains(.code) == true {
            attributed[run.range].backgroundColor = .tertiarySystemFill
        }
        return attributed
    }

    /// `Color::surface_variant()`: the Apple backend resolves the slot
    /// to `tertiarySystemFill` on both platforms
    /// (Sources/WaterUI/WaterUI.swift `makeColorSignalEntries`).
    private var codeSurface: Color {
        #if os(iOS)
            Color(uiColor: .tertiarySystemFill)
        #else
            Color(nsColor: .tertiarySystemFill)
        #endif
    }
}

/// The syntect `base16-ocean.light` scopes `DefaultHighlighter` emits
/// (components/foundation/text/src/highlight.rs).
enum CodeSpanColor {
    /// Theme foreground (#4F5B66): punctuation, plain identifiers, whitespace.
    case codeText
    /// `keyword` / `storage` (#B48EAD).
    case codeKeyword
    /// `entity.name.function` (#8FA1B3).
    case codeFunction
    /// `string` (#A3BE8C).
    case codeString

    var color: Color {
        switch self {
        case .codeText: srgbHex(0x4F5B66)
        case .codeKeyword: srgbHex(0xB48EAD)
        case .codeFunction: srgbHex(0x8FA1B3)
        case .codeString: srgbHex(0xA3BE8C)
        }
    }
}
