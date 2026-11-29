//! The `tooltip` metadata: `Metadata<Tooltip>` attached to a realized view.
//!
//! On `AppKit` this binds the view's `toolTip` property; on `UIKit` it installs
//! a `UIToolTipInteraction` for pointer and Apple Pencil hover. Empty strings
//! clear the tooltip so conditional reactive strings hide cleanly.

#[cfg(target_os = "ios")]
use alloc::rc::Rc;

use waterui_controls::tooltip::Tooltip;
use waterui_core::Metadata;

use crate::contract::{Held, NativeLeaf, RenderContext};

/// Realizes `Metadata<Tooltip>` on the child's native view without introducing
/// an extra layout wrapper.
pub fn realize_tooltip_metadata(
    metadata: Metadata<Tooltip, Held>,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    let mut leaf = ctx.realize(metadata.content);
    let content = metadata.value.text().resolve(ctx.env()).content();

    #[cfg(target_os = "macos")]
    {
        let target = cocoa_ui::view::retain_base(leaf.view());
        leaf.bind(&content, move |styled| {
            let plain = styled.to_plain();
            let tip = (!plain.is_empty()).then_some(plain.as_str());
            cocoa_ui::view::set_tooltip(&target, tip);
        });
    }

    #[cfg(target_os = "ios")]
    {
        let interaction = Rc::new(cocoa_ui::uikit::ToolTipInteraction::install(leaf.view()));
        leaf.bind(&content, {
            let interaction = Rc::clone(&interaction);
            move |styled| {
                let plain = styled.to_plain();
                let tip = (!plain.is_empty()).then_some(plain.as_str());
                interaction.set(tip);
            }
        });
        leaf.keep(interaction);
    }

    leaf
}
