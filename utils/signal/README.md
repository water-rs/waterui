# waterui-signal

Signal composition (`flatten_signal`), `f32` signal coercion (`IntoSignalF32`,
`IntoF32`), and main-thread confinement (`MainThreadBound`) helpers for WaterUI.

Builds as `no_std` with `alloc`; the default `std` feature enables owner-thread
verification in `MainThreadBound`.

Part of the [WaterUI](https://github.com/water-rs/waterui) framework.
