//! Accessibility audit pane.
//!
//! Surfaces actionable accessibility findings derived from the live `Tree`
//! channel: interactive controls missing labels, hit targets below platform
//! minimums, duplicate interactive labels, and missing roles.

use waterui::prelude::*;
use waterui::reactive::collection::SignalCollection;
use waterui::theme::color::{Accent, MutedForeground};
use waterui::widget::condition::when;

use crate::audit::{AuditFinding, AuditSeverity};
use crate::model::Model;

use super::parts;

/// The accessibility audit pane.
pub fn view(model: Model) -> impl View {
    let filter = Binding::container(Str::from(""));
    let tree_empty = model.tree.map(|rows| rows.is_empty()).computed();
    let audit_empty = model.audit.map(|rows| rows.is_empty()).computed();

    let errors = model
        .audit
        .map(|rows| {
            let count = rows
                .iter()
                .filter(|finding| finding.severity() == AuditSeverity::Error)
                .count();
            Str::from(count.to_string())
        })
        .computed();
    let warnings = model
        .audit
        .map(|rows| {
            let count = rows
                .iter()
                .filter(|finding| finding.severity() == AuditSeverity::Warning)
                .count();
            Str::from(count.to_string())
        })
        .computed();
    let total = model
        .audit
        .map(|rows| Str::from(rows.len().to_string()))
        .computed();

    vstack((
        vstack((
            parts::section_header(
                "Accessibility audit",
                "Checks the live tree for missing labels, small hit targets, duplicate labels, and missing roles.",
            ),
            hstack((
                parts::metric("Errors", errors),
                parts::metric("Warnings", warnings),
                parts::metric("Findings", total),
                spacer(),
            ))
            .spacing(24.0),
            TextField::new("Filter findings", &filter)
                .hide_label()
                .prompt("Filter by rule, role, label, or detail"),
        ))
        .alignment(HorizontalAlignment::Leading)
        .spacing(10.0)
        .padding_with(EdgeInsets::all(16.0)),
        Divider,
        when(tree_empty, || {
            parts::empty_state(
                "No tree yet. Open the tree channel, then interact with the target.",
            )
        })
        .otherwise({
            let rows = rows(&model, &filter);
            let reveal_model = model;
            move || {
                let rows = rows.clone();
                let reveal_model = reveal_model.clone();
                when(audit_empty.clone(), || {
                    parts::empty_state("No accessibility issues found.")
                })
                .otherwise(move || {
                    let reveal_model = reveal_model.clone();
                    List::for_each(rows.clone(), move |finding: AuditFinding| {
                        finding_row(&finding, reveal_model.clone())
                    })
                })
            }
        }),
    ))
    .alignment(HorizontalAlignment::Leading)
}

/// Findings filtered reactively by query text.
fn rows(model: &Model, filter: &Binding<Str>) -> SignalCollection<Computed<Vec<AuditFinding>>> {
    SignalCollection::new(
        model
            .audit
            .clone()
            .zip(filter)
            .map(|(findings, query)| {
                if query.is_empty() {
                    return findings;
                }
                let query = query.to_lowercase();
                findings
                    .into_iter()
                    .filter(|finding| {
                        str::contains(&finding.kind().title().to_lowercase(), query.as_str())
                            || str::contains(&finding.role().to_lowercase(), query.as_str())
                            || str::contains(&finding.detail().to_lowercase(), query.as_str())
                            || finding.label().is_some_and(|label| {
                                str::contains(&label.to_lowercase(), query.as_str())
                            })
                    })
                    .collect()
            })
            .computed(),
    )
}

/// One audit finding row, with a button that reveals the offending node in the
/// View tree pane.
fn finding_row(finding: &AuditFinding, model: Model) -> impl View + use<> {
    let node_id = finding.node_id();
    let severity = finding.severity();
    let severity_color = match severity {
        AuditSeverity::Error => Color::from(Red),
        AuditSeverity::Warning => Color::from(Orange),
    };
    let rule_title = Str::from(finding.kind().title());
    let role_text = if finding.role().is_empty() {
        Str::from("(no role)")
    } else {
        finding.role().clone()
    };
    let label_text = finding
        .label()
        .cloned()
        .unwrap_or_else(|| Str::from("(no label)"));
    let node_badge = Str::from(format!("#{node_id}"));
    let detail = finding.detail().clone();

    hstack((
        vstack((
            hstack((
                text(severity.label()).caption().foreground(severity_color),
                text(rule_title).subheadline(),
                text(role_text).caption().foreground(Accent),
                text(label_text).caption(),
                text(node_badge).caption().foreground(MutedForeground),
            ))
            .spacing(8.0),
            text(detail).caption().foreground(MutedForeground),
        ))
        .alignment(HorizontalAlignment::Leading)
        .spacing(2.0),
        spacer(),
        button("Reveal").action(move || {
            model.apply_select(node_id);
        }),
    ))
    .spacing(12.0)
    .padding_with(EdgeInsets::new(8.0, 12.0, 8.0, 12.0))
}
