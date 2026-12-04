//! The native suite: real `AppKit`/`UIKit` objects exercised through the
//! crate's public API on the process's real main thread.
//!
//! `Cargo.toml` declares this target `harness = false`, so `main` here is
//! the process entry point and therefore the true main thread, and the suite
//! pins `--test-threads 1` so `libtest-mimic` runs every trial on this
//! thread rather than on a worker pool. `MainThreadMarker::new()` inside a
//! case is then a real assertion — no forged marker, no global lock, no
//! thread hopping. Under nextest each case additionally runs as its own
//! process, which is the isolation `AppKit`/`UIKit` global state wants;
//! under `cargo test` the same cases run one after another on this thread.

#[cfg(target_os = "macos")]
mod appkit;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod harness;
#[cfg(target_os = "ios")]
mod uikit;

use libtest_mimic::{Arguments, Trial};

// On Mac Catalyst the binary is spawned without a bundle: its embedded
// `Info.plist` declares `LSUIElement`, so the process arrives at the
// `Prohibited` activation policy and `UIKit`'s Mac backgrounding
// controller leaves the cases' scene-less windows alone. The iOS targets
// spawn with no `Info.plist` and keep it that way, so the section is
// emitted on Catalyst only.
#[cfg(all(target_os = "ios", target_abi = "macabi"))]
#[used]
#[unsafe(link_section = "__TEXT,__info_plist")]
static NATIVE_SPAWN_INFO_PLIST: [u8; include_bytes!("native.plist").len()] =
    *include_bytes!("native.plist");

fn main() {
    let mut arguments = Arguments::from_args();
    // The main thread is the point of this harness: with a single runner
    // `libtest-mimic` executes every trial on the calling thread — `main`'s
    // — where `pthread_main` answers true.
    arguments.test_threads = Some(1);
    // The precondition the windowed presenter and capture cases rely on:
    // an awake display — a sleeping one presents nothing (#3529).
    // `--list` mounts nothing and skips it.
    #[cfg(target_os = "macos")]
    let _display_awake = (!arguments.list).then(cocoa_ui::native_test::DisplayAwake::hold);
    // A Catalyst spawn has no `UIApplication`, no scene and no
    // `NSApplication`. A scene-less `UIWindow`'s unassociated scene reads
    // the `AppKit` delegate the moment the window is created, and its
    // `UINSApplicationDelegate` raises when no `NSApplication` exists —
    // so the process's `AppKit` side comes up at the `Prohibited` policy
    // before any case mounts a window. `--list` mounts nothing and skips
    // it.
    #[cfg(all(target_os = "ios", target_abi = "macabi"))]
    let _background_application = (!arguments.list)
        .then(|| cocoa_ui::uikit::catalyst::BackgroundApplication::bring_up(harness::marker()));
    libtest_mimic::run(&arguments, trials()).exit();
}

fn trials() -> Vec<Trial> {
    let all = {
        #[cfg(target_os = "macos")]
        {
            appkit::trials()
        }
        #[cfg(target_os = "ios")]
        {
            uikit::trials()
        }
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        {
            Vec::new()
        }
    };
    extend_optional_trials(all)
}

#[cfg(all(any(target_os = "macos", target_os = "ios"), feature = "map"))]
fn extend_optional_trials(mut all: Vec<Trial>) -> Vec<Trial> {
    all.extend(map::trials());
    all
}

#[cfg(not(all(any(target_os = "macos", target_os = "ios"), feature = "map")))]
const fn extend_optional_trials(all: Vec<Trial>) -> Vec<Trial> {
    all
}

#[cfg(all(any(target_os = "macos", target_os = "ios"), feature = "map"))]
mod map {
    use std::cell::RefCell;
    use std::rc::Rc;

    use cocoa_ui::map::{LoadStatus, MapObservation, MapView, RenderEvent};
    use libtest_mimic::Trial;

    use super::harness;

    pub fn trials() -> Vec<Trial> {
        vec![
            Trial::test("map::delegate_forwards_render_and_load_events", || {
                delegate_forwards_render_and_load_events();
                Ok(())
            }),
            Trial::test(
                "map::reentrant_observation_drop_inside_callbacks_does_not_panic",
                || {
                    reentrant_observation_drop_inside_callbacks_does_not_panic();
                    Ok(())
                },
            ),
        ]
    }

    fn delegate_forwards_render_and_load_events() {
        let map = MapView::new(harness::marker());
        let render_events = Rc::new(RefCell::new(Vec::new()));
        let load_events = Rc::new(RefCell::new(Vec::new()));

        let _render = map.on_render({
            let render_events = Rc::clone(&render_events);
            move |event| render_events.borrow_mut().push(event)
        });
        let _load = map.on_load_status({
            let load_events = Rc::clone(&load_events);
            move |status| load_events.borrow_mut().push(status)
        });

        map.notify_will_start_rendering_for_test();
        map.notify_did_finish_loading_for_test();
        map.notify_did_finish_rendering_for_test(false);
        map.notify_did_finish_rendering_for_test(true);
        map.notify_did_fail_loading_for_test("tiles unavailable");

        assert_eq!(
            *render_events.borrow(),
            vec![
                RenderEvent::Started,
                RenderEvent::Finished {
                    fully_rendered: false
                },
                RenderEvent::Finished {
                    fully_rendered: true
                },
            ]
        );
        assert_eq!(
            *load_events.borrow(),
            vec![
                LoadStatus::Ready,
                LoadStatus::Failed("tiles unavailable".to_owned()),
            ]
        );
    }

    fn reentrant_observation_drop_inside_callbacks_does_not_panic() {
        let map = MapView::new(harness::marker());
        let render_obs: Rc<RefCell<Option<MapObservation>>> = Rc::new(RefCell::new(None));
        let load_obs: Rc<RefCell<Option<MapObservation>>> = Rc::new(RefCell::new(None));

        *render_obs.borrow_mut() = Some(map.on_render({
            let render_obs = Rc::clone(&render_obs);
            move |event| {
                if matches!(
                    event,
                    RenderEvent::Finished {
                        fully_rendered: true
                    }
                ) {
                    drop(render_obs.borrow_mut().take());
                }
            }
        }));
        *load_obs.borrow_mut() = Some(map.on_load_status({
            let load_obs = Rc::clone(&load_obs);
            move |status| {
                if matches!(status, LoadStatus::Failed(_)) {
                    drop(load_obs.borrow_mut().take());
                }
            }
        }));

        map.notify_did_finish_rendering_for_test(true);
        assert!(render_obs.borrow().is_none());
        map.notify_did_fail_loading_for_test("offline");
        assert!(load_obs.borrow().is_none());
    }
}
