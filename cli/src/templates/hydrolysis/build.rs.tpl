//! Embeds the Windows icon resource when targeting Windows.
//!
//! `app-icon.ico` is staged next to this crate by the water CLI before the
//! build; the executable's taskbar and Explorer icon come from it.

fn main() {
{% include "partials/build_script_i18n.rs.tpl" %}

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // Watch the icon only where it is embedded: non-Windows builds never
    // stage it, and a missing `rerun-if-changed` path re-runs this script —
    // and recompiles the crate — on every build (#2493).
    println!("cargo:rerun-if-changed=app-icon.ico");
    assert!(
        std::path::Path::new("app-icon.ico").exists(),
        "app-icon.ico is missing; build through the water CLI so the app icon is staged first"
    );
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("app-icon.ico");
    // Declare Per-Monitor-V2 DPI awareness so Win32 receives physical-pixel
    // metrics and WM_DPICHANGED on every monitor. Common-Controls v6 remains
    // declared for the comctl32 windowing APIs the native menu/accessibility
    // layer links.
    resource.set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
          type="win32"
          name="Microsoft.Windows.Common-Controls"
          version="6.0.0.0"
          processorArchitecture="*"
          publicKeyToken="6595b64144ccf1df"
          language="*"/>
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>"#,
    );
    resource
        .compile()
        .expect("failed to embed the Windows icon resource");
}
