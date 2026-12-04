//! Verifies `const fn` compatibility for glyph-backed directional icons.

use waterui_icons_fontawesome7::{Icon, IconGlyph};

const fn directional_const_glyph_icon() -> Icon {
    Icon::from_glyph(IconGlyph::new('\u{f060}', "Font Awesome 7 Free Solid").with_auto_mirror(true))
}

#[test]
fn directional_glyph_icon_supports_const_construction() {
    let _icon = directional_const_glyph_icon().auto_mirror(false);
}
