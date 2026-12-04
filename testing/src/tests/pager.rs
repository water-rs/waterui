use std::time::Duration;

use waterui::ViewExt as _;
use waterui::component::{text, vstack};
use waterui::id::SelfId;
use waterui::layout::Pager;
use waterui::reactive::{binding, collection::BindingList};
use waterui_core::Signal as _;

use crate::{Role, ui};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OnboardingStep {
    Welcome,
    Sync,
    Done,
}

#[test]
fn pager_tagged_pages_report_and_adjust_position_and_hide_indicator() {
    let selected = binding(OnboardingStep::Welcome);
    let mut app = ui().mount({
        let selected = selected.clone();
        move || {
            Pager::new(
                &selected,
                (
                    text("Welcome aboard").tag(OnboardingStep::Welcome),
                    text("Sync devices").tag(OnboardingStep::Sync),
                    text("All done").tag(OnboardingStep::Done),
                ),
            )
        }
    });

    app.query().label("Welcome aboard").assert_exists();
    app.query().label("Sync devices").assert_not_exists();
    app.query()
        .role(Role::SLIDER)
        .label("Page indicator")
        .value("Page 1 of 3")
        .assert_exists();

    // Adjusting the accessible page indicator advances the bound page identity.
    app.query()
        .role(Role::SLIDER)
        .label("Page indicator")
        .increment();
    assert_eq!(selected.snapshot(), OnboardingStep::Sync);
    app.query().label("Sync devices").assert_exists();
    app.query()
        .role(Role::SLIDER)
        .label("Page indicator")
        .value("Page 2 of 3")
        .assert_exists();

    // Programmatic binding update jumps directly to the matching tagged page.
    selected.set(OnboardingStep::Done);
    assert!(
        app.query()
            .label("All done")
            .wait_for_existence(Duration::from_secs(2))
    );
    app.query()
        .role(Role::SLIDER)
        .label("Page indicator")
        .value("Page 3 of 3")
        .assert_exists();

    // Decrementing returns to Sync.
    app.query()
        .role(Role::SLIDER)
        .label("Page indicator")
        .decrement();
    assert_eq!(selected.snapshot(), OnboardingStep::Sync);

    // `.hide_page_indicator()` omits the indicator element while keeping page content.
    let hidden_selected = binding(OnboardingStep::Welcome);
    let mut hidden_app = ui().mount(move || {
        Pager::new(
            &hidden_selected,
            (
                text("Hidden indicator page").tag(OnboardingStep::Welcome),
                text("Second page").tag(OnboardingStep::Sync),
            ),
        )
        .hide_page_indicator()
    });
    hidden_app
        .query()
        .label("Hidden indicator page")
        .assert_exists();
    hidden_app
        .query()
        .label("Page indicator")
        .assert_not_exists();
}

#[test]
fn pager_for_each_preserves_identity_across_insertions_and_relocates_on_removal() {
    let selected = binding(2_i32);
    let mut cards = BindingList::from(vec![
        SelfId::new(1_i32),
        SelfId::new(2_i32),
        SelfId::new(3_i32),
    ]);
    let mut app = ui().mount({
        let selected = selected.clone();
        let cards = cards.clone();
        move || {
            Pager::for_each(&selected, cards.clone(), |card: SelfId<i32>| {
                text(format!("Card {}", *card))
            })
        }
    });

    app.query().label("Card 2").assert_exists();
    app.query()
        .label("Page indicator")
        .value("Page 2 of 3")
        .assert_exists();

    // Prepending a page shifts index 1 -> 2 while keeping card 2 selected.
    cards.insert(0, SelfId::new(0_i32));
    assert!(
        app.query()
            .label("Page indicator")
            .value("Page 3 of 4")
            .wait_for_existence(Duration::from_secs(2))
    );
    assert_eq!(selected.snapshot(), 2);
    app.query().label("Card 2").assert_exists();

    // Removing the currently selected page relocates selection to the surviving neighbor.
    let _ = cards.remove(2);
    assert!(
        app.query()
            .label("Card 3")
            .wait_for_existence(Duration::from_secs(2))
    );
    assert_eq!(selected.snapshot(), 3);
    app.query()
        .label("Page indicator")
        .value("Page 3 of 3")
        .assert_exists();
}

#[test]
fn pager_horizontal_drag_snaps_to_adjacent_page_offscreen() {
    let selected = binding(OnboardingStep::Welcome);
    let mut app = ui()
        .theme(hydrolysis_m3::Material3::defaults())
        .viewport(320, 240)
        .mount_offscreen({
            let selected = selected.clone();
            move || {
                Pager::new(
                    &selected,
                    (
                        vstack((text("Page One"),)).tag(OnboardingStep::Welcome),
                        vstack((text("Page Two"),)).tag(OnboardingStep::Sync),
                        vstack((text("Page Three"),)).tag(OnboardingStep::Done),
                    ),
                )
            }
        });

    app.query().label("Page One").assert_exists();
    // Drag left by more than 35% of 320pt width to snap forward to Page Two.
    app.drag_from_to(260.0, 120.0, 60.0, 120.0);
    assert_eq!(selected.snapshot(), OnboardingStep::Sync);
    app.query()
        .label("Page indicator")
        .value("Page 2 of 3")
        .assert_exists();

    // Small drag below snap threshold stays on Page Two.
    app.drag_from_to(160.0, 120.0, 130.0, 120.0);
    assert_eq!(selected.snapshot(), OnboardingStep::Sync);

    // Drag right past threshold snaps back to Page One.
    app.drag_from_to(60.0, 120.0, 260.0, 120.0);
    assert_eq!(selected.snapshot(), OnboardingStep::Welcome);
}
