//! Liquid Glass on Apple platforms.
//!
//! Every surface here is a semantic declaration that the Apple backend projects
//! onto the platform's own glass: `Glass` becomes `UIGlassEffect` on iOS and
//! `NSGlassEffectView` on macOS. Other backends approximate or ignore it, so
//! the same views render without glass where the platform has none.
//!
//! The backdrop is deliberately loud — glass is a lens, and a lens needs
//! something to bend.

use waterui::app::{App, Windows};
use waterui::background::Glass;
use waterui::component::label::IconLabel;
use waterui::handler::ViewBuilder;
use waterui::id::SelfId;
use waterui::navigation::{TabBarMinimizeBehavior, TabRole, TabStyle};
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;
use waterui::shape::{Circle, CornerRadius, RoundedRectangle, ShapeExt};
use waterui::theme::color::Accent;
use waterui::views::ForEach;
#[cfg(target_vendor = "apple")]
use waterui_backend_core::SfSymbol;
#[cfg(not(target_vendor = "apple"))]
use waterui_icons_lucide as lucide;

#[cfg(target_vendor = "apple")]
type PlatformIcon = SfSymbol;
#[cfg(not(target_vendor = "apple"))]
type PlatformIcon = waterui::icon::Icon;

#[derive(Clone, Copy)]
enum GlassIcon {
    Surfaces,
    Controls,
    About,
    Search,
    Play,
    Share,
}

#[cfg_attr(
    target_vendor = "apple",
    expect(
        clippy::missing_const_for_fn,
        reason = "non-Apple targets construct waterui::icon::Icon at runtime"
    )
)]
fn glass_icon(icon: GlassIcon) -> PlatformIcon {
    #[cfg(target_vendor = "apple")]
    match icon {
        GlassIcon::Surfaces => SfSymbol::SQUARE_ON_SQUARE,
        GlassIcon::Controls => SfSymbol::BUTTON_HORIZONTAL,
        GlassIcon::About => SfSymbol::INFO_CIRCLE,
        GlassIcon::Search => SfSymbol::MAGNIFYINGGLASS,
        GlassIcon::Play => SfSymbol::PLAY_FILL,
        GlassIcon::Share => SfSymbol::SQUARE_AND_ARROW_UP,
    }
    #[cfg(not(target_vendor = "apple"))]
    match icon {
        GlassIcon::Surfaces => lucide::square_square(),
        GlassIcon::Controls => lucide::rectangle_horizontal(),
        GlassIcon::About => lucide::info(),
        GlassIcon::Search => lucide::search(),
        GlassIcon::Play => lucide::play(),
        GlassIcon::Share => lucide::share(),
    }
}

/// Tab identity. `Tabs` is generic over it, so no `Id` reaches app code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pane {
    Surfaces,
    Controls,
    About,
    Search,
}

/// The Liquid Glass demo: surfaces, controls, an about page and a search tab.
#[preview]
pub fn main() -> impl View {
    let pane = binding(Pane::Surfaces);
    let panes = [Pane::Surfaces, Pane::Controls, Pane::About, Pane::Search].map(SelfId::new);
    Tabs::new(
        &pane,
        ForEach::new(BindingList::from(panes.to_vec()), |pane: SelfId<Pane>| {
            pane_tab(pane.into_inner())
        }),
    )
    .style(TabStyle::Automatic)
    // iOS collapses the bar into a glass pill as the surfaces scroll, and
    // brings it back on the way up.
    .minimize_behavior(TabBarMinimizeBehavior::OnScrollDown)
    // The slot iOS keeps above the tab bar for a now-playing bar; the
    // platform gives it the glass and collapses it inline with the bar.
    .bottom_accessory(now_playing())
}

/// The tab for `pane`. Every tab shares one root builder, whose page is the
/// variant of one `OneOf4` its pane picks.
fn pane_tab(pane: Pane) -> Tab<impl ViewBuilder, IconLabel<PlatformIcon>> {
    let (title, icon) = match pane {
        Pane::Surfaces => ("Surfaces", GlassIcon::Surfaces),
        Pane::Controls => ("Controls", GlassIcon::Controls),
        Pane::About => ("About", GlassIcon::About),
        Pane::Search => ("Search", GlassIcon::Search),
    };
    let symbol = glass_icon(icon);
    let tab = Tab::new(label(title).icon(symbol), move || match pane {
        Pane::Surfaces => OneOf4::A(surfaces_page()),
        Pane::Controls => OneOf4::B(controls_page()),
        Pane::About => OneOf4::C(about_page()),
        Pane::Search => OneOf4::D(search_page()),
    });
    // The role, not a different kind of tab: iOS places it trailing as the
    // system search tab with its own glass and presentation.
    if pane == Pane::Search {
        tab.role(TabRole::Search)
    } else {
        tab
    }
}

/// A now-playing bar for the tab bar's bottom accessory slot.
///
/// The slot is one bar tall, so the content is a single row: the title and
/// its subtitle stacked at the sizes a now-playing bar uses.
fn now_playing() -> impl View {
    hstack((
        label("Play").icon(glass_icon(GlassIcon::Play)),
        vstack((
            text("Now Playing").bold(true).font_size(15.0),
            text("Liquid Glass — Surfaces").font_size(12.0),
        ))
        .spacing(1.0),
    ))
    .spacing(12.0)
    .padding_with(EdgeInsets::symmetric(6.0, 16.0))
}

/// Glass surfaces over a colorful backdrop: the four parameters glass has —
/// style, interactivity, tint, and outline — each shown on its own.
///
/// Each tab's root is a navigation stack, so the page has a bar for its
/// title and the scrolling content has chrome to run under.
fn surfaces_page() -> impl View {
    NavigationStack::new(surfaces_root())
}

fn surfaces_root() -> NavigationView<impl View> {
    zstack((
        backdrop(),
        scroll(
            vstack((
                caption(
                    "Regular glass is the default: a capsule that stays legible over anything.",
                ),
                pill("Now Playing", Glass::regular()),
                caption("Clear glass diffuses less, for surfaces over media."),
                pill("Clear", Glass::clear()),
                caption(
                    "Interactive glass answers touch and hover with the platform's own effects.",
                ),
                pill("Tap me", Glass::regular().interactive(true)),
                caption("A tint washes the glass toward a color."),
                pill("Accent", Glass::regular().tint(Accent)),
                pill("Tomato", Glass::clear().tint(Color::srgb(255, 99, 71))),
                caption("The outline belongs to the glass, not to an outer clip."),
                card(),
                caption("The capsule follows the size of what it wraps."),
                text("Small")
                    .bold(true)
                    .font_size(13.0)
                    .padding_with(EdgeInsets::all(8.0))
                    .background(Glass::regular()),
                pill("Medium", Glass::regular()),
                text("Large")
                    .bold(true)
                    .font_size(24.0)
                    .padding_with(EdgeInsets::all(20.0))
                    .background(Glass::regular()),
            ))
            .spacing(12.0)
            .padding(),
        ),
    ))
    .navigation_title("Surfaces")
    .large_title()
}

/// Glass button styles beside the bordered ones they correspond to on
/// platforms without glass.
fn controls_page() -> impl View {
    NavigationStack::new(controls_root())
}

fn controls_root() -> NavigationView<impl View> {
    zstack((
        backdrop(),
        scroll(
            vstack((
                caption("Glass: the capsule is the emphasis, the label keeps the primary color."),
                hstack((
                    button("Glass").style(ButtonStyle::Glass).action(|| {}),
                    button("Bordered")
                        .style(ButtonStyle::Bordered)
                        .action(|| {}),
                ))
                .spacing(12.0),
                caption("Prominent glass: the accent fills the capsule, for the primary action."),
                hstack((
                    button("Glass Prominent")
                        .style(ButtonStyle::GlassProminent)
                        .action(|| {}),
                    button("Bordered Prominent")
                        .style(ButtonStyle::BorderedProminent)
                        .action(|| {}),
                ))
                .spacing(12.0),
                caption("Labels with symbols get the same capsule."),
                hstack((
                    button(label("Share").icon(glass_icon(GlassIcon::Share)))
                        .style(ButtonStyle::Glass)
                        .action(|| {}),
                    button(label("Play").icon(glass_icon(GlassIcon::Play)))
                        .style(ButtonStyle::GlassProminent)
                        .action(|| {}),
                ))
                .spacing(12.0),
            ))
            .spacing(12.0)
            .padding(),
        ),
    ))
    .navigation_title("Controls")
    .large_title()
}

fn about_page() -> impl View {
    NavigationStack::new(
        vstack((
            text("Liquid Glass").font_size(24.0),
            "Glass is the chrome-layer surface of iOS 26 and macOS 26. This app declares it; the Apple backend projects it.",
        ))
        .spacing(12.0)
        .padding()
        .navigation_title("About"),
    )
}

/// The search tab's root: a stack whose bar carries the search field, so the
/// system search tab has a field to present.
fn search_page() -> impl View {
    let query: Binding<Str> = binding(Str::default());
    NavigationStack::new(
        vstack((
            text!("Results for “{query}”"),
            caption("Glass terms: regular, clear, interactive, tint, capsule, card."),
        ))
        .spacing(12.0)
        .padding()
        .navigation_title("Search")
        .searchable(&query)
        .search_prompt("Search glass"),
    )
}

fn caption(body: &'static str) -> impl View {
    text(body).font_size(15.0)
}

fn pill(title: &'static str, glass: Glass) -> impl View {
    text(title).bold(true).padding().background(glass)
}

fn card() -> impl View {
    vstack((
        text("Rounded card").bold(true),
        "Text inside glass keeps its full contrast; the glass adapts to what is behind it.",
    ))
    .spacing(6.0)
    .padding()
    .background(Glass::regular().shape(RoundedRectangle::new(CornerRadius::fraction(0.2))))
}

/// Large colored discs, so the lensing at each glass edge has edges to bend.
fn backdrop() -> impl View {
    zstack((
        Circle
            .fill(Color::srgb(255, 149, 0))
            .size(320.0, 320.0)
            .offset(-120.0, -160.0),
        Circle
            .fill(Color::srgb(48, 176, 199))
            .size(280.0, 280.0)
            .offset(140.0, 40.0),
        Circle
            .fill(Color::srgb(175, 82, 222))
            .size(360.0, 360.0)
            .offset(-60.0, 320.0),
        Circle
            .fill(Color::srgb(52, 199, 89))
            .size(220.0, 220.0)
            .offset(150.0, 560.0),
    ))
}

/// Builds the Liquid Glass example app around [`main`].
pub fn app(env: Environment) -> App<impl Windows> {
    App::new(env).window(Window::new("", main))
}
