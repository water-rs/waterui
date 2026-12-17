//! Application logs.
//!
//! The same records `water run --logs debug` prints, so a developer does not
//! have to choose between watching a terminal and watching the app.
//!
//! Filter queries accept free-text terms and `key=value` structured-field
//! predicates (e.g. `node=42`, `signal=7`, `task="FramePump"`, or combined
//! `node=42 timeout`).

use waterui::prelude::*;
use waterui::reactive::collection::SignalCollection;
use waterui::theme::color::{Accent, MutedForeground};
use waterui::widget::condition::when;
use waterui_inspector_protocol::LogLevel;

use crate::model::{LogRow, Model};

use super::parts;

/// The logs pane.
pub fn view(model: Model) -> impl View {
    let filter = Binding::container(Str::from(""));
    let minimum = Binding::container(LogLevel::Debug);
    let rows = visible_rows(&model, &filter, &minimum);
    let empty = rows.map(|rows| rows.is_empty()).computed();

    vstack((
        vstack((
            parts::section_header("Logs", "Records emitted by the target application."),
            hstack((
                TextField::new("Filter", &filter)
                    .hide_label()
                    .prompt("Filter (text or key=value, e.g. node=42)"),
                level_picker(&minimum),
            ))
            .spacing(12.0),
        ))
        .alignment(HorizontalAlignment::Leading)
        .spacing(8.0)
        .padding_with(EdgeInsets::all(16.0)),
        Divider,
        when(empty, || {
            parts::empty_state("Nothing logged at this level yet.")
        })
        .otherwise({
            let reveal_model = model;
            move || {
                let reveal_model = reveal_model.clone();
                List::for_each(SignalCollection::new(rows.clone()), move |row| {
                    row_view(&row, reveal_model.clone())
                })
            }
        }),
    ))
    .alignment(HorizontalAlignment::Leading)
}

/// One term parsed from a log filter query.
#[derive(Debug, Clone, PartialEq, Eq)]
enum QueryTerm {
    /// Matches a structured field `key=value` (case-insensitive). An empty
    /// `value` matches any record carrying `key`.
    Field { key: String, value: String },
    /// Matches message, target, origin, or any structured field by substring.
    Text(String),
}

/// Parses a whitespace-separated filter query into structured terms, respecting
/// double-quoted strings (`task="Frame Pump"` or `"layout pass"`).
fn parse_query(input: &str) -> Vec<QueryTerm> {
    let mut terms = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let mut token = String::new();
        let mut in_quotes = false;
        for next in chars.by_ref() {
            match next {
                '"' => in_quotes = !in_quotes,
                c if c.is_whitespace() && !in_quotes => break,
                c => token.push(c),
            }
        }
        if token.is_empty() {
            continue;
        }
        if let Some((key, value)) = token.split_once('=')
            && !key.is_empty()
        {
            terms.push(QueryTerm::Field {
                key: key.to_lowercase(),
                value: value.to_lowercase(),
            });
        } else {
            terms.push(QueryTerm::Text(token.to_lowercase()));
        }
    }
    terms
}

/// Returns whether `row` satisfies every parsed term in `terms`.
fn matches_query(row: &LogRow, terms: &[QueryTerm]) -> bool {
    terms.iter().all(|term| match term {
        QueryTerm::Field { key, value } => row.fields().iter().any(|(field_key, field_value)| {
            field_key.to_lowercase() == *key
                && (value.is_empty() || field_value.to_lowercase() == *value)
        }),
        QueryTerm::Text(needle) => {
            str::contains(&row.message().to_lowercase(), needle.as_str())
                || str::contains(&row.target().to_lowercase(), needle.as_str())
                || row
                    .origin()
                    .is_some_and(|origin| str::contains(&origin.to_lowercase(), needle.as_str()))
                || row.fields().iter().any(|(field_key, field_value)| {
                    str::contains(&field_key.to_lowercase(), needle.as_str())
                        || str::contains(&field_value.to_lowercase(), needle.as_str())
                })
        }
    })
}

/// Rows surviving the text/field filter and the minimum severity.
///
/// Both inputs are signals, so the list re-derives itself as they change rather
/// than being rebuilt by the view.
fn visible_rows(
    model: &Model,
    filter: &Binding<Str>,
    minimum: &Binding<LogLevel>,
) -> Computed<Vec<LogRow>> {
    model
        .logs
        .clone()
        .zip(&filter.clone().zip(minimum))
        .map(|(rows, (query, minimum))| {
            let terms = parse_query(&query);
            rows.into_iter()
                .filter(|row| row.level() >= minimum)
                .filter(|row| terms.is_empty() || matches_query(row, &terms))
                .collect()
        })
        .computed()
}

fn level_picker(minimum: &Binding<LogLevel>) -> impl View + use<> {
    let levels = [
        LogLevel::Trace,
        LogLevel::Debug,
        LogLevel::Info,
        LogLevel::Warn,
        LogLevel::Error,
    ];

    levels
        .iter()
        .map(|level| {
            let level = *level;
            let selected = minimum.clone().map(move |current| current == level);
            button(text(level.name()))
                .action(move |State(minimum): State<Binding<LogLevel>>| minimum.set(level))
                .state(minimum)
                .opacity(selected.select(1.0, 0.5))
        })
        .collect::<HStack<_>>()
        .spacing(4.0)
}

fn row_view(row: &LogRow, model: Model) -> impl View + use<> {
    let level = row.level();
    let target = row.target().clone();
    let message = row.message().clone();
    let origin = row.origin().cloned();
    let fields_line = format_fields(row.fields());
    let linked_node = row
        .fields()
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("node"))
        .and_then(|(_, value)| value.parse::<u64>().ok());

    hstack((
        text(level.name())
            .caption()
            .foreground(parts::level_color(level))
            .width(52.0),
        vstack((
            text(message),
            fields_line.map(|line| text(line).caption().foreground(Accent)),
            origin_view(target, origin),
        ))
        .alignment(HorizontalAlignment::Leading)
        .spacing(2.0),
        spacer(),
        linked_node.map(|node_id| {
            button(Str::from(format!("node #{node_id}"))).action(move || {
                model.apply_select(node_id);
            })
        }),
    ))
    .spacing(10.0)
    .padding_with(EdgeInsets::new(6.0, 12.0, 6.0, 12.0))
}

fn format_fields(fields: &[(Str, Str)]) -> Option<Str> {
    if fields.is_empty() {
        return None;
    }
    let joined = fields
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("  ");
    Some(Str::from(joined))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the caller has cloned owned Str handles for the view"
)]
fn origin_view(target: Str, origin: Option<Str>) -> impl View {
    let line = origin.map_or_else(
        || target.clone(),
        |origin| Str::from(format!("{target}  {origin}")),
    );

    text(line).caption().foreground(MutedForeground)
}

#[cfg(test)]
mod tests {
    use waterui::Signal as _;
    use waterui_inspector_protocol::{LogLevel, LogRecord};

    use super::{QueryTerm, matches_query, parse_query};
    use crate::model::{LogRow, Model};

    fn make_row(target: &str, message: &str, fields: &[(&str, &str)]) -> LogRow {
        let model = Model::new();
        model.apply_log(LogRecord {
            level: LogLevel::Info,
            target: target.to_owned(),
            message: message.to_owned(),
            file: Some("src/app.rs".to_owned()),
            line: Some(12),
            fields: fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        });
        model.logs.snapshot().pop().expect("one logged row")
    }

    #[test]
    fn parses_field_predicates_quoted_values_and_free_text() {
        assert_eq!(
            parse_query(r#"node=42 task="Frame Pump" timeout signal="#),
            vec![
                QueryTerm::Field {
                    key: "node".to_owned(),
                    value: "42".to_owned(),
                },
                QueryTerm::Field {
                    key: "task".to_owned(),
                    value: "frame pump".to_owned(),
                },
                QueryTerm::Text("timeout".to_owned()),
                QueryTerm::Field {
                    key: "signal".to_owned(),
                    value: String::new(),
                },
            ]
        );
    }

    #[test]
    fn filters_by_semantic_id_fields_and_combined_text() {
        let row = make_row(
            "waterui::layout",
            "Layout pass settled",
            &[("node", "42"), ("signal", "7"), ("task", "FramePump")],
        );

        assert!(matches_query(&row, &parse_query("node=42")));
        assert!(matches_query(&row, &parse_query("NODE=42 signal=7")));
        assert!(matches_query(&row, &parse_query("task=framepump settled")));
        assert!(matches_query(&row, &parse_query("signal=")));
        assert!(!matches_query(&row, &parse_query("node=4")));
        assert!(!matches_query(&row, &parse_query("node=42 signal=8")));
        assert!(!matches_query(&row, &parse_query("missing=1")));
    }

    #[test]
    fn bare_text_matches_message_target_and_fields() {
        let row = make_row("waterui::render", "Frame skipped", &[("phase", "encode")]);

        assert!(matches_query(&row, &parse_query("skipped")));
        assert!(matches_query(&row, &parse_query("render")));
        assert!(matches_query(&row, &parse_query("encode")));
        assert!(!matches_query(&row, &parse_query("unrelated")));
    }
}
