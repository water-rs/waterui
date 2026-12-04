# Wide-Gamut and HDR Output

WaterUI renders in premultiplied extended linear Display P3 on `Rgba16Float`
targets. Out-of-sRGB colours and values above SDR white (`1.0`) survive the
entire rendering pipeline until presentation converts them for the active
output target.

## Working Space, Tone Mapping, and Gamut Mapping

- **Working space:** Premultiplied extended linear Display P3 (`f16` / `f32`).
  `cherenkov_gpu::Gpu` implements `cherenkov::HdrOutput` and reads the active
  display headroom from `Display::headroom` on every frame.
- **Tone mapping:** Highlights above `1.0` compress smoothly toward the
  effective headroom `h` with a per-pixel max-channel extended-Reinhard
  shoulder (`1 + d * (1 - d / (t + d))` where `d = max(h - 1, 0)` and
  `t = max_channel - 1`). Values in `[0, 1]` are unchanged, hue and saturation
  are preserved, and highlight ordering remains monotonic for all finite
  inputs.
- **Gamut mapping:** Out-of-gamut colours project toward the lightness axis in
  OKLab onto the destination cusp-triangle boundary with Halley refinement.
  In-gamut colours and colours within a single OKLab JND (`ΔE_OK < 0.02`) of
  plain channel clipping keep exact clipped values so sRGB content is not
  shifted by matrix round-trips.
- **SDR fallback:** On an SDR destination (`OutputColor::Srgb` or
  `OutputColor::DisplayP3`, or when `headroom <= 1.0`), presentation clamps
  effective headroom to `1.0`, tone-maps highlights into `[0, 1]`, and
  gamut-maps P3-only colours into the destination gamut instead of hard
  clipping. Both `cherenkov-gpu` (`present.wgsl`) and `cherenkov-cpu`
  (`present.rs`) implement the same tone-map and gamut-map curves against the
  f64 oracle.

## Window Swapchain Negotiation

Cherenkov GPU negotiates the swapchain `(TextureFormat, SurfaceColorSpace)`
pair from `wgpu` surface capabilities rather than defaulting to sRGB:

- `ColorSpaceRequest::Best` (and `Content`, which starts in SDR storage and
  upgrades when HDR content is present) picks an HDR pair
  (`ExtendedDisplayP3`, `ExtendedSrgbLinear`, `ExtendedSrgb`, `Bt2100Pq`,
  `Bt2100Hlg`) when offered, then a wide-gamut SDR pair (`DisplayP3`), and
  otherwise tone-mapped/gamut-mapped `Srgb`.
- `ColorSpaceRequest::Range(ColorRangeInterval)` restricts negotiation to an
  inclusive interval over `Standard < WideGamut < HighDynamicRange`.
- `ColorSpaceRequest::Exact(space)` pins one `wgpu::SurfaceColorSpace`.
- Unsatisfiable `Required` / `Exact` / `Range` requests fail fast with
  `SurfaceError::UnsupportedTarget` (or a contract assertion on fixed-range
  presenters) instead of silently falling back.
- Each negotiated output exposes its `OutputSelection` (`format`,
  `color_space`, `tone_map_ceiling`, `reported_headroom`, `reason`), clamping
  live headroom to the destination ceiling (`1.0` for SDR, `10000 / 203` for
  BT.2100 PQ, `1000 / 203` for BT.2100 HLG, or live EDR headroom for extended
  spaces).

## Capabilities and Limitations by Backend

| Backend / Surface | Window Swapchain | Host-Texture Output | Native-Backed Views | Video | SDR Fallback & Limitations |
|---|---|---|---|---|---|
| **Apple (`waterui-apple`, AppKit & UIKit)** | `WindowColorSpace` configures `NSWindow.colorSpace` (`sRGB` / `Display P3` on macOS) and view `DynamicRange::High` / `Standard` against screen potential EDR headroom (`Required(HighDynamicRange)` fails if `headroom <= 1.0`). | `GpuSurface` and `FilteredView` configure `CAMetalLayer` with `RGBA16Float` + `kCGColorSpaceExtendedLinearDisplayP3` + `wantsExtendedDynamicRangeContent` in High mode, reading live `maximumExtendedDynamicRangeColorComponentValue`. | Native fills, shapes, text, and colours pass straight unclamped components in `kCGColorSpaceExtendedLinearDisplayP3` (`CGColor`). | Native `AVPlayer` / `AVKit` (`AVPlayerLayer` / `AVPlayerView`); OS owns HDR decode, tone mapping, and display; `variant_is_hdr` reports HDR variants. | `GpuSurface` / `FilteredView` latch renderer dynamic range at attach (`BGRA8Unorm_sRGB` in Standard mode); a surface latched to SDR stays SDR even if moved to an HDR display. |
| **Hydrolysis — macOS / iOS (Cherenkov GPU)** | Negotiates Metal `wgpu` surface colour space + AppKit `NSWindow.colorSpace` / `DynamicRange`; live EDR headroom polled on the main thread via `DisplayProbe::tone_map_headroom` and re-applied on screen moves. | `Presenter::texture` writes `OutputColor::LinearDisplayP3` for float targets (`Rgba16Float` / `Rgba32Float`) and `OutputColor::Srgb` for 8-bit targets; headless HDR capture exports unclamped `f32` linear Display P3 (`HeadlessHdrSnapshot`). | Hosted Apple views / compositor planes preserve their native colour spaces (`CALayer` / `IOSurface`). | `ExternalFrame` decodes BT.601/709/2020 YUV & RGB with `Linear` / `Srgb` / `Bt709` (BT.1886) / `Pq` (ST 2084) / `Hlg` transfers into linear P3, or promotes eligible planes to system compositor layers. | Falls back to Display P3 SDR or gamut-/tone-mapped sRGB on SDR screens (`headroom = 1.0`). |
| **Hydrolysis — Android (Cherenkov GPU & HWUI)** | Vulkan swapchain negotiates wide-gamut / HDR `SurfaceColorSpace` and sets `Activity` `Window.colorMode` (`WIDE_COLOR_GAMUT` / HDR) when supported. `ASurfaceControl` planes tag `Dataspace` (`SRGB`, `DisplayP3`, `LinearDisplayP3`) and `HdrMetadata`. | GPU region bands (`HydrolysisGpuRegionBand`) tag `ColorSpace.Named` (`SRGB`, `DISPLAY_P3`, `EXTENDED_SRGB`, `LINEAR_EXTENDED_SRGB`). | Embedded Android `View`s and HWUI `RenderNode` trees inherit the window's Android `colorMode` and `HardwareBuffer` colour space. | GPU-surface player submits `ExternalFrame` textures into linear P3 or promotes onto `ASurfaceControl` planes with `Dataspace` and `HdrMetadata`. | Hosted GPU surfaces on Android currently report `headroom = 1.0` unless the surface/plane carries an HDR dataspace; devices without Vulkan wide-gamut/HDR surface extensions fall back to tone-/gamut-mapped sRGB. |
| **Hydrolysis — Windows (DX12 / DirectComposition)** | Negotiates DX12 `wgpu` surface colour spaces (`ExtendedSrgbLinear`, `Bt2100Pq`, `DisplayP3`, `Srgb`) via DirectComposition and reads `display_hdr_info().tone_map_headroom()`. | `Presenter::texture` supports all `OutputColor` encodings (`LinearDisplayP3` on float targets, `Srgb` on 8-bit). | No native UI views on Windows Hydrolysis; compositor content is rendered by Cherenkov. | GPU-surface player decodes `ExternalFrame` (including BT.2020 PQ/HLG) into linear P3 and tone-maps at presentation. | On SDR monitors or when Windows HDR is disabled, swapchain negotiates sRGB with OKLab gamut mapping and `headroom = 1.0` tone mapping. |
| **Hydrolysis — Linux (Vulkan)** | Negotiates Vulkan `wgpu` surface colour spaces and reads `display_hdr_info().tone_map_headroom()`. | `Presenter::texture` supports all `OutputColor` encodings (`LinearDisplayP3` on float targets, `Srgb` on 8-bit). | No native UI views on Linux Hydrolysis; compositor content is rendered by Cherenkov. | GPU-surface player decodes `ExternalFrame` (including BT.2020 PQ/HLG) into linear P3 and tone-maps at presentation. | Wide-gamut and HDR window output requires a Wayland/Vulkan compositor exposing the corresponding swapchain colour spaces (`VK_EXT_swapchain_colorspace`); otherwise falls back to gamut-/tone-mapped sRGB. |
| **Hydrolysis — Web (WebGPU / WebGL2)** | `DomTarget` negotiates `ColorSpaceRequest` per `<canvas>` (`display-p3` or `srgb` where offered by WebGPU). | Offscreen / texture targets follow `Presenter::texture` encodings supported by the browser adapter. | Hosted DOM elements inherit browser CSS colour management (root chrome uses `color(display-p3 ...)`). | Hosted `<video>` DOM plane; browser owns HDR decode and compositing; GPU effects cannot capture `<video>` pixels. | Web HDR canvas tone-mapping and extended float swapchains depend on browser support; WebGL2 compatibility path and SDR browsers fall back to tone-/gamut-mapped sRGB. |
| **Cherenkov CPU / Software Windows** | Software window presentation supports `Standard` (sRGB8) only; `WindowColorSpace::Required(WideGamut \| HighDynamicRange)` fails fast. | Offscreen `cherenkov-cpu` targets support both tone-/gamut-mapped `Srgb` (8-bit) and unclamped `LinearDisplayP3`. | N/A | N/A | Always tone-maps (`headroom = 1.0`) and OKLab gamut-maps P3 to sRGB8 for software windows. |

## Host-Texture Output (`Presenter::texture`)

Host-texture integration (`cherenkov_gpu::interop::Presenter::texture`) writes
retained engine output into a caller-supplied texture using the requested
`OutputColor` and `OutputAlpha`:

- `OutputColor::LinearDisplayP3` preserves extended linear Display P3 values
  without clamping (for example into an `Rgba16Float` `CAMetalLayer` or
  headless HDR capture), applying `tone_map(p3, headroom)` when `headroom` is
  finite.
- `OutputColor::DisplayP3`, `ExtendedDisplayP3`, `ExtendedSrgb`,
  `ExtendedSrgbLinear`, `Bt2100Pq`, and `Bt2100Hlg` apply the corresponding
  primaries conversion, headroom tone mapping, and transfer encoding.
- `OutputColor::Srgb` applies `min(headroom, 1.0)` tone mapping, P3-to-sRGB
  conversion, OKLab gamut mapping, and sRGB transfer encoding, producing the
  same premultiplied bytes on both hardware-sRGB (`*Srgb`) and shader-encoded
  (`Unorm`) targets.
