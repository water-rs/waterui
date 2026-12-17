//! Accessibility audit rules over the inspector's live [`TreeNode`] snapshot.
//!
//! Pure consumer of the existing `Tree` channel — no target-side protocol
//! changes are needed. Each rule inspects reachable, non-hidden nodes from the
//! current tree and emits actionable [`AuditFinding`] records.

use std::collections::{BTreeMap, BTreeSet};

use waterui::Identifiable;
use waterui::prelude::Str;
use waterui_inspector_protocol::{NodeId, TargetInfo, TreeNode};

/// WCAG 2.2 AA minimum target size (SC 2.5.8) for pointer/desktop targets.
pub const DESKTOP_MIN_HIT_TARGET_PT: f32 = 24.0;
/// Apple HIG minimum touch target size for iOS / iPadOS.
pub const IOS_MIN_HIT_TARGET_PT: f32 = 44.0;
/// Material 3 minimum touch target size for Android.
pub const ANDROID_MIN_HIT_TARGET_PT: f32 = 48.0;

/// Severity of an accessibility audit finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum AuditSeverity {
    /// Likely breaks assistive technology navigation or identification.
    Error,
    /// Degrades usability or disambiguation for assistive technology or touch.
    Warning,
}

impl AuditSeverity {
    /// Short lowercase label for badges.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// Which accessibility rule produced a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum AuditKind {
    /// A visible node has no role or an unknown role.
    MissingRole,
    /// An interactive node has no label or an empty/whitespace label.
    MissingLabel,
    /// An enabled interactive node's hit target is smaller than the platform minimum.
    SmallHitTarget,
    /// Multiple interactive nodes share the same label.
    DuplicateLabel,
}

impl AuditKind {
    /// Default severity for this rule.
    #[must_use]
    pub const fn severity(self) -> AuditSeverity {
        match self {
            Self::MissingRole | Self::MissingLabel => AuditSeverity::Error,
            Self::SmallHitTarget | Self::DuplicateLabel => AuditSeverity::Warning,
        }
    }

    /// Short human-readable rule name.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::MissingRole => "Missing role",
            Self::MissingLabel => "Missing label",
            Self::SmallHitTarget => "Small hit target",
            Self::DuplicateLabel => "Duplicate label",
        }
    }

    const fn discriminant(self) -> u64 {
        match self {
            Self::MissingRole => 1,
            Self::MissingLabel => 2,
            Self::SmallHitTarget => 3,
            Self::DuplicateLabel => 4,
        }
    }
}

/// One accessibility issue detected in the current tree snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Identifiable)]
#[non_exhaustive]
pub struct AuditFinding {
    /// Stable reconciliation key combining the node id and rule kind.
    #[id]
    id: u64,
    /// Offending accessibility node id.
    node_id: u64,
    /// Rule that fired.
    kind: AuditKind,
    /// Rule severity.
    severity: AuditSeverity,
    /// Node role as reported by the target (may be empty).
    role: Str,
    /// Node label, when present and non-empty.
    label: Option<Str>,
    /// Human-readable explanation of the finding.
    detail: Str,
}

impl AuditFinding {
    /// Stable reconciliation key combining the node id and rule kind.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Offending accessibility node id.
    #[must_use]
    pub const fn node_id(&self) -> u64 {
        self.node_id
    }

    /// Rule that fired.
    #[must_use]
    pub const fn kind(&self) -> AuditKind {
        self.kind
    }

    /// Rule severity.
    #[must_use]
    pub const fn severity(&self) -> AuditSeverity {
        self.severity
    }

    /// Node role as reported by the target.
    #[must_use]
    pub const fn role(&self) -> &Str {
        &self.role
    }

    /// Node label, when present and non-empty.
    #[must_use]
    pub const fn label(&self) -> Option<&Str> {
        self.label.as_ref()
    }

    /// Human-readable explanation of the finding.
    #[must_use]
    pub const fn detail(&self) -> &Str {
        &self.detail
    }

    fn new(node: &TreeNode, kind: AuditKind, detail: String) -> Self {
        // Combine node id and rule discriminant so multiple findings on the
        // same node have distinct reconciliation keys.
        let id = node.id.0.wrapping_mul(8).wrapping_add(kind.discriminant());
        let label = node
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Str::from(s.to_owned()));
        Self {
            id,
            node_id: node.id.0,
            kind,
            severity: kind.severity(),
            role: Str::from(node.role.clone()),
            label,
            detail: Str::from(detail),
        }
    }
}

/// Platform minimum hit-target dimension (in logical points/dp) for `target`.
///
/// - Android: `48.0` dp (Material 3)
/// - iOS / iPadOS: `44.0` pt (Apple HIG)
/// - Desktop / unknown: `24.0` pt (WCAG 2.2 AA SC 2.5.8)
#[must_use]
pub fn min_hit_target_pt(target: Option<&TargetInfo>) -> f32 {
    let Some(target) = target else {
        return DESKTOP_MIN_HIT_TARGET_PT;
    };
    let backend = target.backend.to_ascii_lowercase();
    if backend.contains("android") {
        ANDROID_MIN_HIT_TARGET_PT
    } else if backend.contains("ios") || backend.contains("uikit") {
        IOS_MIN_HIT_TARGET_PT
    } else {
        DESKTOP_MIN_HIT_TARGET_PT
    }
}

/// Normalizes a backend-reported role string by lowercasing, removing
/// underscores/hyphens, and stripping a leading `"ax"` prefix (AppKit/UIKit).
fn normalize_role(role: &str) -> String {
    let compact: String = role
        .trim()
        .chars()
        .filter(|ch| *ch != '_' && *ch != '-' && !ch.is_whitespace())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    compact
        .strip_prefix("ax")
        .map_or_else(|| compact.clone(), ToOwned::to_owned)
}

/// Returns whether `role` represents a missing or unmapped accessibility role.
#[must_use]
pub fn is_missing_role(role: &str) -> bool {
    let normalized = normalize_role(role);
    normalized.is_empty() || matches!(normalized.as_str(), "unknown" | "none")
}

/// Returns whether `role` represents an interactive control that users
/// activate, toggle, edit, or select.
#[must_use]
pub fn is_interactive_role(role: &str) -> bool {
    let normalized = normalize_role(role);
    matches!(
        normalized.as_str(),
        "button"
            | "defaultbutton"
            | "popupbutton"
            | "menubutton"
            | "checkbox"
            | "switch"
            | "toggle"
            | "slider"
            | "textinput"
            | "textfield"
            | "passwordinput"
            | "securetextfield"
            | "multilinetextinput"
            | "textarea"
            | "searchbox"
            | "searchfield"
            | "link"
            | "tab"
            | "combobox"
            | "option"
            | "listboxoption"
            | "radiobutton"
            | "spinbutton"
            | "stepper"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "colorwell"
            | "dateinput"
            | "timeinput"
    )
}

/// Audits all reachable, non-hidden nodes in the accessibility tree rooted at
/// `root`, returning findings ordered by severity (errors first) and tree order.
#[must_use]
pub fn audit_tree(
    nodes: &BTreeMap<NodeId, TreeNode>,
    root: Option<NodeId>,
    target: Option<&TargetInfo>,
) -> Vec<AuditFinding> {
    let Some(root) = root else {
        return Vec::new();
    };
    let min_target = min_hit_target_pt(target);

    // Collect reachable, non-hidden nodes in depth-first order (cycle-safe).
    let mut ordered: Vec<&TreeNode> = Vec::with_capacity(nodes.len());
    let mut stack = vec![root];
    let mut visited = BTreeSet::new();
    while let Some(id) = stack.pop() {
        let Some(node) = nodes.get(&id) else {
            continue;
        };
        if !visited.insert(id) {
            continue;
        }
        if node.state.hidden {
            continue;
        }
        ordered.push(node);
        for child in node.children.iter().rev() {
            stack.push(*child);
        }
    }

    // Count non-empty labels across interactive nodes for duplicate detection.
    let mut interactive_label_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for node in &ordered {
        if is_interactive_role(&node.role)
            && let Some(label) = node
                .label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            *interactive_label_counts.entry(label).or_insert(0) += 1;
        }
    }

    let mut findings = Vec::new();
    for node in &ordered {
        if is_missing_role(&node.role) {
            let reported = if node.role.trim().is_empty() {
                "empty role".to_owned()
            } else {
                format!("unmapped role `{}`", node.role.trim())
            };
            findings.push(AuditFinding::new(
                node,
                AuditKind::MissingRole,
                format!("Node #{} has an {reported}", node.id.0),
            ));
        }

        if !is_interactive_role(&node.role) {
            continue;
        }

        let trimmed_label = node
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match trimmed_label {
            None => {
                findings.push(AuditFinding::new(
                    node,
                    AuditKind::MissingLabel,
                    format!(
                        "Interactive `{}` node #{} has no accessibility label",
                        node.role, node.id.0
                    ),
                ));
            }
            Some(label) => {
                if let Some(&count) = interactive_label_counts.get(label)
                    && count > 1
                {
                    findings.push(AuditFinding::new(
                        node,
                        AuditKind::DuplicateLabel,
                        format!("{count} interactive nodes share label \"{label}\""),
                    ));
                }
            }
        }

        if node.state.enabled
            && let Some(bounds) = node.bounds
            && (bounds.width < min_target || bounds.height < min_target)
        {
            findings.push(AuditFinding::new(
                node,
                AuditKind::SmallHitTarget,
                format!(
                    "Hit target {:.0}×{:.0}pt is below {:.0}×{:.0}pt minimum",
                    bounds.width, bounds.height, min_target, min_target
                ),
            ));
        }
    }

    // Surface errors before warnings while preserving tree order within each tier.
    findings.sort_by_key(|finding| finding.severity);
    findings
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use waterui_inspector_protocol::{Bounds, NodeId, NodeState, TargetInfo, TreeNode};

    use super::{
        ANDROID_MIN_HIT_TARGET_PT, AuditKind, AuditSeverity, DESKTOP_MIN_HIT_TARGET_PT,
        IOS_MIN_HIT_TARGET_PT, audit_tree, is_interactive_role, is_missing_role, min_hit_target_pt,
    };

    fn make_node(
        id: u64,
        role: &str,
        label: Option<&str>,
        size: Option<(f32, f32)>,
        children: &[u64],
    ) -> TreeNode {
        TreeNode {
            id: NodeId(id),
            role: String::from(role),
            label: label.map(String::from),
            value: None,
            bounds: size.map(|(width, height)| Bounds {
                x: 0.0,
                y: 0.0,
                width,
                height,
            }),
            state: NodeState {
                enabled: true,
                selected: false,
                checked: None,
                expanded: None,
                hidden: false,
            },
            children: children.iter().copied().map(NodeId).collect(),
        }
    }

    fn tree_map(nodes: Vec<TreeNode>) -> BTreeMap<NodeId, TreeNode> {
        nodes.into_iter().map(|node| (node.id, node)).collect()
    }

    #[test]
    fn clean_tree_produces_no_findings() {
        let nodes = tree_map(vec![
            make_node(1, "window", Some("App"), Some((800.0, 600.0)), &[2, 3]),
            make_node(2, "button", Some("Save"), Some((80.0, 32.0)), &[]),
            make_node(3, "label", None, Some((100.0, 20.0)), &[]),
        ]);
        assert_eq!(audit_tree(&nodes, Some(NodeId(1)), None), Vec::new());
    }

    #[test]
    fn flags_missing_and_whitespace_labels_on_interactive_nodes() {
        let nodes = tree_map(vec![
            make_node(1, "window", Some("App"), Some((400.0, 300.0)), &[2, 3, 4]),
            make_node(2, "button", None, Some((40.0, 40.0)), &[]),
            make_node(3, "text_input", Some("   "), Some((120.0, 32.0)), &[]),
            // Non-interactive container without a label is valid.
            make_node(4, "group", None, Some((100.0, 100.0)), &[]),
        ]);
        let findings = audit_tree(&nodes, Some(NodeId(1)), None);
        assert_eq!(findings.len(), 2);
        assert!(
            findings.iter().all(
                |f| f.kind() == AuditKind::MissingLabel && f.severity() == AuditSeverity::Error
            )
        );
        assert_eq!(findings[0].node_id(), 2);
        assert_eq!(findings[1].node_id(), 3);
    }

    #[test]
    fn flags_hit_targets_below_platform_minimums() {
        let nodes = tree_map(vec![
            make_node(1, "window", Some("App"), Some((400.0, 300.0)), &[2, 3]),
            make_node(2, "button", Some("Tiny"), Some((18.0, 18.0)), &[]),
            make_node(3, "button", Some("Medium"), Some((40.0, 40.0)), &[]),
        ]);

        // Desktop minimum is 24pt: only "Tiny" (18x18) is flagged.
        let desktop = audit_tree(&nodes, Some(NodeId(1)), None);
        assert_eq!(desktop.len(), 1);
        assert_eq!(desktop[0].node_id(), 2);
        assert_eq!(desktop[0].kind(), AuditKind::SmallHitTarget);
        assert_eq!(desktop[0].severity(), AuditSeverity::Warning);

        // iOS minimum is 44pt: both "Tiny" and "Medium" (40x40) are flagged.
        let ios = TargetInfo {
            pid: 1,
            name: String::from("App"),
            backend: String::from("ios"),
        };
        let ios_findings = audit_tree(&nodes, Some(NodeId(1)), Some(&ios));
        assert_eq!(ios_findings.len(), 2);

        // Android minimum is 48dp.
        let android = TargetInfo {
            pid: 1,
            name: String::from("App"),
            backend: String::from("hydrolysis-android"),
        };
        assert!(
            (min_hit_target_pt(Some(&android)) - ANDROID_MIN_HIT_TARGET_PT).abs() < f32::EPSILON
        );
        assert!((min_hit_target_pt(Some(&ios)) - IOS_MIN_HIT_TARGET_PT).abs() < f32::EPSILON);
        assert!((min_hit_target_pt(None) - DESKTOP_MIN_HIT_TARGET_PT).abs() < f32::EPSILON);
    }

    #[test]
    fn disabled_interactive_nodes_skip_hit_target_check() {
        let mut disabled_btn = make_node(2, "button", Some("Disabled"), Some((12.0, 12.0)), &[]);
        disabled_btn.state.enabled = false;
        let nodes = tree_map(vec![
            make_node(1, "window", Some("App"), Some((400.0, 300.0)), &[2]),
            disabled_btn,
        ]);
        assert_eq!(audit_tree(&nodes, Some(NodeId(1)), None), Vec::new());
    }

    #[test]
    fn flags_duplicate_labels_across_interactive_nodes() {
        let nodes = tree_map(vec![
            make_node(
                1,
                "window",
                Some("App"),
                Some((400.0, 300.0)),
                &[2, 3, 4, 5],
            ),
            make_node(2, "button", Some("Delete"), Some((60.0, 32.0)), &[]),
            make_node(3, "button", Some("Delete"), Some((60.0, 32.0)), &[]),
            make_node(4, "button", Some("Cancel"), Some((60.0, 32.0)), &[]),
            // Non-interactive static text sharing a label is not flagged.
            make_node(5, "label", Some("Delete"), Some((60.0, 20.0)), &[]),
        ]);
        let findings = audit_tree(&nodes, Some(NodeId(1)), None);
        assert_eq!(findings.len(), 2);
        assert!(
            findings
                .iter()
                .all(|f| f.kind() == AuditKind::DuplicateLabel)
        );
        assert_eq!(findings[0].node_id(), 2);
        assert_eq!(findings[1].node_id(), 3);
    }

    #[test]
    fn flags_missing_and_unknown_roles() {
        let nodes = tree_map(vec![
            make_node(1, "window", Some("App"), Some((400.0, 300.0)), &[2, 3]),
            make_node(2, "", Some("Blank"), Some((40.0, 40.0)), &[]),
            make_node(3, "unknown", Some("Mystery"), Some((40.0, 40.0)), &[]),
        ]);
        let findings = audit_tree(&nodes, Some(NodeId(1)), None);
        assert_eq!(findings.len(), 2);
        assert!(
            findings
                .iter()
                .all(|f| f.kind() == AuditKind::MissingRole && f.severity() == AuditSeverity::Error)
        );
        assert!(is_missing_role(""));
        assert!(is_missing_role("unknown"));
        assert!(is_missing_role("None"));
        assert!(!is_missing_role("button"));
    }

    #[test]
    fn skips_hidden_subtrees_and_terminates_on_cycles() {
        let mut hidden = make_node(2, "button", None, Some((8.0, 8.0)), &[3]);
        hidden.state.hidden = true;
        let nodes = tree_map(vec![
            make_node(1, "window", Some("App"), Some((400.0, 300.0)), &[2, 4]),
            hidden,
            make_node(3, "button", None, Some((8.0, 8.0)), &[]),
            make_node(4, "group", None, Some((100.0, 100.0)), &[1]),
        ]);
        assert_eq!(audit_tree(&nodes, Some(NodeId(1)), None), Vec::new());
    }

    #[test]
    fn recognizes_accesskit_and_apple_interactive_role_spellings() {
        for role in [
            "button",
            "textinput",
            "text_input",
            "AXButton",
            "AXTextField",
            "checkbox",
            "check_box",
            "switch",
            "slider",
            "menuitem",
            "menu_item",
        ] {
            assert!(is_interactive_role(role), "expected interactive: {role}");
        }
        for role in ["window", "group", "label", "list", "scrollview", "image"] {
            assert!(
                !is_interactive_role(role),
                "expected non-interactive: {role}"
            );
        }
    }
}
