//! `COLRv1` glyph caching and recording for the CPU backend.
//!
//! Foreground-independent [`Node`] trees come from [`cherenkov::colr`] and are
//! cached per `(glyph, coords)` on [`Font`], then recorded into font-space
//! [`Picture`]s (font units, y-up) using the run's foreground paint.

use std::sync::Arc;

use cherenkov::colr::{ColrError, Node, decode_glyph, palette, record_nodes};
use cherenkov::{Paint, Picture, RenderError};
use skrifa::raw::types::F2Dot14;

use super::font::{ColrKey, Font};
use crate::names;

fn colr_error(err: ColrError) -> RenderError {
    match err {
        ColrError::NoColorGlyph(_) | ColrError::UnsupportedCompositeMode(_) => {
            RenderError::Unsupported(names::COLOR_FONT)
        }
        ColrError::NoOutline(id) => RenderError::Font(format!("glyph {id} has no outline")),
        ColrError::Font(msg) => RenderError::Font(msg),
    }
}

/// Build the font-space [`Picture`] for a `COLRv1` glyph using `foreground`
/// as the run's paint, reusing the font's cached foreground-independent node tree.
pub fn glyph_picture(
    font: &mut Font,
    glyph_id: u32,
    coords: &[i16],
    foreground: &Paint,
) -> Result<Picture, RenderError> {
    let nodes = glyph_nodes(font, glyph_id, coords)?;
    Ok(Picture::record(|c| record_nodes(&nodes, foreground, c)))
}

fn glyph_nodes(font: &mut Font, glyph_id: u32, coords: &[i16]) -> Result<Arc<[Node]>, RenderError> {
    let key = ColrKey {
        glyph: glyph_id,
        coords: coords.into(),
    };
    if let Some(nodes) = font.colr.get(&key) {
        return Ok(Arc::clone(nodes));
    }
    let built: Arc<[Node]> = Arc::from(build_nodes(font, glyph_id, coords)?);
    font.colr.insert(key, Arc::clone(&built));
    Ok(built)
}

fn build_nodes(font: &Font, glyph_id: u32, coords: &[i16]) -> Result<Vec<Node>, RenderError> {
    let font_ref = skrifa::FontRef::from_index(&font.data.data, font.data.index)
        .map_err(|e| RenderError::Font(format!("{e}")))?;
    let location: Vec<F2Dot14> = coords.iter().map(|c| F2Dot14::from_bits(*c)).collect();
    let pal = palette(&font_ref);
    decode_glyph(&font_ref, &pal, glyph_id, &location).map_err(colr_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use skrifa::MetadataProvider as _;

    fn test_font() -> Font {
        let data = std::fs::read("../scenes/fonts/CherenkovColrTest.ttf").expect("test font");
        Font {
            data: cherenkov::FontData {
                data: data.into(),
                index: 0,
            },
            has_colr: true,
            has_bitmap: false,
            colr: rustc_hash::FxHashMap::default(),
        }
    }

    fn glyph_id(codepoint: char) -> u32 {
        let data = std::fs::read("../scenes/fonts/CherenkovColrTest.ttf").expect("test font");
        skrifa::FontRef::new(&data)
            .expect("parse")
            .charmap()
            .map(codepoint)
            .expect("colour glyph mapped")
            .to_u32()
    }

    /// The cache key is structural: different coords are different
    /// entries, and identical inputs share one node tree.
    #[test]
    fn the_colr_cache_key_is_structural() {
        let mut font = test_font();
        let gid = glyph_id('\u{E300}');
        let a = glyph_nodes(&mut font, gid, &[0]).expect("first");
        let b = glyph_nodes(&mut font, gid, &[1]).expect("second");
        assert!(!Arc::ptr_eq(&a, &b), "coords [0] and [1] are distinct keys");
        let c = glyph_nodes(&mut font, gid, &[0]).expect("third");
        assert!(Arc::ptr_eq(&a, &c), "identical inputs share the tree");
    }

    /// Lowering the same colour glyph twice reuses its node tree, and a
    /// different colour glyph gets a tree of its own.
    #[test]
    fn lowered_colr_glyphs_share_only_identical_graphs() {
        let mut font = test_font();
        let e300 = glyph_id('\u{E300}');
        let e301 = glyph_id('\u{E301}');
        let a = glyph_nodes(&mut font, e300, &[]).expect("first lower");
        let b = glyph_nodes(&mut font, e300, &[]).expect("second lower");
        assert!(
            Arc::ptr_eq(&a, &b),
            "a glyph lowered twice reuses its graph"
        );
        let other = glyph_nodes(&mut font, e301, &[]).expect("other glyph");
        assert!(
            !Arc::ptr_eq(&a, &other),
            "distinct colour glyphs do not collide"
        );
    }
}
