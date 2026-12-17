//! Native inspection gestures and accessibility-tree publication.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use cocoa_ui::{MainThreadMarker, PlatformView};
use objc2::MainThreadOnly as _;
use objc2::Message as _;
use objc2::rc::{Retained, Weak};
use objc2_core_graphics::CGColor;
use objc2_quartz_core::CALayer;
use waterui_backend_core::inspector::{
    InspectorRuntime, TreeRecorder,
    protocol::{Bounds, NodeId, NodeState, TreeNode},
};
use waterui_core::Environment;

use crate::contract::KeepAlive;
use crate::main_queue_owned::MainQueueOwned;

#[cfg(target_os = "macos")]
use cocoa_ui::appkit::HostView;
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::HostView;

struct Inspection {
    env: Environment,
    root: Weak<PlatformView>,
    highlight_layer: RefCell<Option<Retained<CALayer>>>,
    #[cfg(target_os = "ios")]
    gesture: RefCell<Option<cocoa_ui::uikit::gesture::GestureAttachment>>,
}

fn identifier(view: &PlatformView) -> NodeId {
    NodeId(core::ptr::from_ref(view).addr() as u64)
}

impl Inspection {
    fn publish(&self, root: &PlatformView) {
        let recorder = self
            .env
            .get::<TreeRecorder>()
            .expect("`waterui_backend_core::inspector::install` inserts the tree recorder with the runtime `install` checks for");
        if !recorder.is_active() {
            return;
        }
        let mut nodes = Vec::new();
        walk(root, &mut nodes);
        recorder.record_snapshot(identifier(root), None, nodes);
    }

    fn inspect(&self, view: &PlatformView, root: &PlatformView) {
        self.publish(root);
        self.env
            .get::<InspectorRuntime>()
            .expect("`install` creates an `Inspection` only when the environment has the runtime")
            .inspect_node(identifier(view));
    }

    fn apply_highlight(&self, node: Option<NodeId>) {
        if let Some(existing) = self.highlight_layer.borrow_mut().take() {
            existing.removeFromSuperlayer();
        }
        let Some(node_id) = node else {
            return;
        };
        let Some(host) = self.root.load() else {
            return;
        };
        let root = overlay_root(&host);
        let Some(target) = find_view(&root, node_id) else {
            return;
        };
        let rect = root.convertRect_fromView(target.bounds(), Some(&target));
        let Some(root_layer) = ensure_layer(&root) else {
            return;
        };

        let layer = CALayer::layer();
        layer.setFrame(rect);
        layer.setBorderWidth(2.0);
        layer.setZPosition(10_000.0);
        let stroke = CGColor::new_srgb(0.18, 0.52, 0.98, 0.95);
        let fill = CGColor::new_srgb(0.18, 0.52, 0.98, 0.16);
        layer.setBorderColor(Some(&stroke));
        layer.setBackgroundColor(Some(&fill));
        root_layer.addSublayer(&layer);
        *self.highlight_layer.borrow_mut() = Some(layer);
    }
}

#[cfg(target_os = "macos")]
fn overlay_root(host: &PlatformView) -> Retained<PlatformView> {
    host.window()
        .and_then(|window| window.contentView())
        .unwrap_or_else(|| host.retain())
}

#[cfg(target_os = "ios")]
fn overlay_root(host: &PlatformView) -> Retained<PlatformView> {
    host.retain()
}

#[cfg(target_os = "macos")]
fn ensure_layer(view: &PlatformView) -> Option<Retained<CALayer>> {
    view.setWantsLayer(true);
    view.layer()
}

#[cfg(target_os = "ios")]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the macOS ensure_layer signature where NSView::layer is optional"
)]
fn ensure_layer(view: &PlatformView) -> Option<Retained<CALayer>> {
    Some(view.layer())
}

fn find_view(view: &PlatformView, target: NodeId) -> Option<Retained<PlatformView>> {
    if let Some(host) = view.downcast_ref::<HostView>()
        && host.is_retired()
    {
        return None;
    }
    if identifier(view) == target {
        return Some(view.retain());
    }
    for child in view.subviews() {
        if let Some(found) = find_view(&child, target) {
            return Some(found);
        }
    }
    None
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "inspector bounds use f32 platform points"
)]
fn walk(view: &PlatformView, nodes: &mut Vec<TreeNode>) {
    // A retired host and its subtree are a ghost — pure visuals outside
    // semantic membership — so the published tree skips it whole.
    if let Some(host) = view.downcast_ref::<HostView>()
        && host.is_retired()
    {
        return;
    }
    let children = view.subviews();
    let frame = view.convertRect_toView(view.bounds(), None);
    let (role, label, enabled) = accessibility(view);
    nodes.push(TreeNode {
        id: identifier(view),
        role,
        label: label.filter(|label| !label.is_empty()),
        value: None,
        bounds: Some(Bounds {
            x: frame.origin.x as f32,
            y: frame.origin.y as f32,
            width: frame.size.width as f32,
            height: frame.size.height as f32,
        }),
        state: NodeState {
            enabled,
            hidden: view.isHidden(),
            ..NodeState::default()
        },
        children: children.iter().map(|child| identifier(&child)).collect(),
    });
    for child in children {
        walk(&child, nodes);
    }
}

#[cfg(target_os = "macos")]
fn accessibility(view: &PlatformView) -> (String, Option<String>, bool) {
    use cocoa_ui::objc2_app_kit::NSAccessibility;
    use objc2::runtime::ProtocolObject;
    let view = ProtocolObject::<dyn NSAccessibility>::from_ref(view);
    (
        view.accessibilityRole()
            .map_or_else(|| "group".into(), |role| role.to_string().to_lowercase()),
        view.accessibilityLabel().map(|label| label.to_string()),
        view.isAccessibilityEnabled(),
    )
}

#[cfg(target_os = "ios")]
fn accessibility(view: &PlatformView) -> (String, Option<String>, bool) {
    use cocoa_ui::objc2_ui_kit::NSObjectUIAccessibility;
    use objc2::MainThreadOnly;
    (
        "group".into(),
        view.accessibilityLabel(view.mtm())
            .map(|label| label.to_string()),
        view.isUserInteractionEnabled(),
    )
}

/// The tree `publish` would record — the walk a native trial reads
/// without driving the inspect gesture.
#[cfg(feature = "native-test")]
pub fn recordable_tree(root: &PlatformView) -> Vec<TreeNode> {
    let mut nodes = Vec::new();
    walk(root, &mut nodes);
    nodes
}

/// Installs interactions for the root's lifetime. Only an inspect action publishes
/// a tree, using the same root that supplied the selected node.
pub fn install(root: &HostView, env: &Environment, keepalive: &mut KeepAlive) {
    let Some(runtime) = env.get::<InspectorRuntime>() else {
        return;
    };
    let inspection = Rc::new(Inspection {
        env: env.clone(),
        root: Weak::new(root.as_ref()),
        highlight_layer: RefCell::new(None),
        #[cfg(target_os = "ios")]
        gesture: RefCell::default(),
    });
    let mtm = root.mtm();
    let weak_owned = Arc::new(MainQueueOwned::new(Rc::downgrade(&inspection), mtm));
    runtime.on_highlight(move |node| {
        let weak_owned = Arc::clone(&weak_owned);
        dispatch2::DispatchQueue::main().exec_async(move || {
            let mtm = MainThreadMarker::new().expect("running on the main queue");
            if let Some(inspection) = weak_owned.get(mtm).upgrade() {
                inspection.apply_highlight(node);
            }
        });
    });
    install_interaction(root, &inspection);
    keepalive.keep(inspection);
}

#[cfg(target_os = "macos")]
fn install_interaction(root: &HostView, inspection: &Rc<Inspection>) {
    use cocoa_ui::{
        appkit::ContextMenu,
        menu::{Command, MenuTreeNode},
    };
    use objc2::MainThreadOnly;
    // The inspection holds the root only weakly, so the root's handler
    // owning it forms no cycle.
    let inspection = Rc::clone(inspection);
    root.set_right_mouse_handler(move |host, event| {
        let point = event.locationInWindow();
        let action = Rc::downgrade(&inspection);
        let menu = ContextMenu::new(
            host.mtm(),
            &[MenuTreeNode::Command(
                Command {
                    label: "Inspect Element".into(),
                    enabled: true,
                    ..Command::default()
                },
                Rc::new(move || {
                    let Some(inspection) = action.upgrade() else {
                        return;
                    };
                    let Some(host) = inspection.root.load() else {
                        return;
                    };
                    let Some(root) = host.window().and_then(|window| window.contentView()) else {
                        return;
                    };
                    // SAFETY: the retained root is a live NSView accessed on
                    // AppKit's main thread for the duration of this menu action.
                    let parent = unsafe { root.superview() };
                    let point =
                        parent.map_or(point, |parent| parent.convertPoint_fromView(point, None));
                    let hit = root.hitTest(point).unwrap_or_else(|| root.clone());
                    inspection.inspect(&hit, &root);
                }),
            )],
            || {},
            || {},
        );
        menu.pop_up(host, event);
    });
}

#[cfg(target_os = "ios")]
fn install_interaction(root: &HostView, inspection: &Rc<Inspection>) {
    use cocoa_ui::{
        gesture::{ButtonMask, GestureState},
        objc2_ui_kit::{UIGestureRecognizer, UILongPressGestureRecognizer},
        uikit::gesture,
    };
    let weak = Rc::downgrade(inspection);
    let recognizer = Rc::new(std::cell::OnceCell::<Weak<UIGestureRecognizer>>::new());
    let observed = recognizer.clone();
    let gesture = gesture::long_press(root, None, ButtonMask::PRIMARY, move |state, _, _| {
        if state != GestureState::Began {
            return;
        }
        let Some(inspection) = weak.upgrade() else {
            return;
        };
        let Some(root) = inspection.root.load() else {
            return;
        };
        let Some(recognizer) = observed.get().and_then(Weak::load) else {
            return;
        };
        let hit = root
            .hitTest_withEvent(recognizer.locationInView(Some(&root)), None)
            .unwrap_or_else(|| root.clone());
        inspection.inspect(&hit, &root);
    });
    let native = gesture
        .recognizer()
        .expect("a gesture just attached to the root still holds its recognizer");
    // This touch chord has no pointer-button restriction, matching UIKit's
    // unfiltered long-press recognizer. The attachment still owns its target.
    native.setDelegate(None);
    native
        .downcast_ref::<UILongPressGestureRecognizer>()
        .expect("`gesture::long_press` installs a `UILongPressGestureRecognizer`")
        .setNumberOfTouchesRequired(2);
    native.setCancelsTouchesInView(false);
    recognizer
        .set(Weak::new(&native))
        .expect("the cell is created empty above and set only here");
    *inspection.gesture.borrow_mut() = Some(gesture);
}

impl Drop for Inspection {
    fn drop(&mut self) {
        if let Some(layer) = self.highlight_layer.borrow_mut().take() {
            layer.removeFromSuperlayer();
        }
        #[cfg(target_os = "ios")]
        if let Some(gesture) = self.gesture.get_mut().take()
            && let (Some(root), Some(recognizer)) = (self.root.load(), gesture.recognizer())
        {
            root.removeGestureRecognizer(&recognizer);
        }
    }
}
