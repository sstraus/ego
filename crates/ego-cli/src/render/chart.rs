//! A `chart` fenced block, redrawn from its numbers.
//!
//! The model writes the block as aligned text: an optional title line, an
//! optional header row, then one row per label with its numbers. Columns are
//! split by two or more spaces; a bar the model drew (or a lone dot or dash
//! for zero) is a separator and carries no data. Bars are computed here from
//! the numbers, never from the model's glyphs, and the number is always
//! printed, so the chart stays readable at colour depth none.
//!
//! - `chart`: rows are items, number columns are series (1 to 4).
//! - `chart line`: rows are series (1 to 4), columns are points in time.
//!
//! Anything else is not a chart, and the caller prints the plain code block.

use super::line::{Line, Span, cells};
use super::style::{Palette, Rgb, Style};

#[cfg(test)]
#[path = "chart_tests.rs"]
mod tests;

/// The two chart forms a fence info string can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Bars,
    Line,
}

impl Kind {
    pub(super) fn of(info: &str) -> Option<Kind> {
        let words: Vec<&str> = info.split_whitespace().collect();
        match words.as_slice() {
            ["chart"] => Some(Kind::Bars),
            ["chart", "line"] => Some(Kind::Line),
            _ => None,
        }
    }
}

const MAX_SERIES: usize = 4;
const MAX_ROWS: usize = 12;
const MAX_POINTS: usize = 60;
/// A bar longer than this adds no precision, only distance to the number.
const WIDEST_BAR: usize = 40;
const NARROWEST_BAR: usize = 4;
const INDENT: &str = "  ";
const GAP: &str = "  ";
/// One colour per series, from the existing palette.
const SERIES: [Rgb; MAX_SERIES] = [
    Palette::HEADING,
    Palette::ADDED_FG,
    Palette::WARNING,
    Palette::ERROR,
];
const EIGHTHS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
const LEVELS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/// A number as the model wrote it, and its value.
#[derive(Debug)]
struct Value {
    text: String,
    number: f64,
}

#[derive(Debug)]
struct Chart {
    title: Option<String>,
    header: Vec<String>,
    rows: Vec<(String, Vec<Value>)>,
}

/// The rendered chart, or `None` when the block is not a chart or does not
/// fit `width`.
pub(super) fn render(kind: Kind, source: &[String], width: usize) -> Option<Vec<Line>> {
    let chart = parse(source)?;
    let count = chart.rows[0].1.len();
    let fits = match kind {
        Kind::Bars => count <= MAX_SERIES && chart.rows.len() <= MAX_ROWS,
        Kind::Line => (2..=MAX_POINTS).contains(&count) && chart.rows.len() <= MAX_SERIES,
    };
    if !fits {
        return None;
    }
    match kind {
        Kind::Bars => bars(&chart, width),
        Kind::Line => trends(&chart, width),
    }
}

fn parse(source: &[String]) -> Option<Chart> {
    let mut lines = source
        .iter()
        .map(|line| split(line))
        .filter(|row| !row.is_empty())
        .peekable();
    let title = lines
        .next_if(|row| row.len() == 1 && number(&row[0]).is_none())
        .map(|mut row| row.remove(0));
    let mut header = lines
        .next_if(|row| row.iter().all(|cell| number(cell).is_none()))
        .unwrap_or_default();
    let rows = lines
        .map(|row| {
            let (label, rest) = row.split_first()?;
            let values = rest
                .iter()
                .map(|cell| number(cell))
                .collect::<Option<Vec<_>>>()?;
            (!values.is_empty()).then(|| (label.clone(), values))
        })
        .collect::<Option<Vec<_>>>()?;
    let count = rows.first()?.1.len();
    if rows.iter().any(|(_, values)| values.len() != count) {
        return None;
    }
    // A header may name the label column too.
    if header.len() == count + 1 {
        header.remove(0);
    }
    if !header.is_empty() && header.len() != count {
        return None;
    }
    Some(Chart {
        title,
        header,
        rows,
    })
}

/// Cells split by two or more spaces, without the model's bar runs.
fn split(line: &str) -> Vec<String> {
    line.trim()
        .split("  ")
        .map(str::trim)
        .filter(|cell| !cell.is_empty() && !drawn(cell))
        .map(str::to_string)
        .collect()
}

/// A bar run, or a lone dot or dash drawn for zero.
fn drawn(cell: &str) -> bool {
    matches!(cell, "·" | "." | "-" | "—" | "–")
        || cell.chars().all(|c| ('▀'..='▟').contains(&c) || c == ' ')
}

/// A number with an optional currency prefix, thousands commas and a short
/// unit suffix. A decimal comma is not a number.
fn number(cell: &str) -> Option<Value> {
    let body = cell.trim_start_matches(['$', '€', '£', '¥']);
    let digits_end = body
        .rfind(|c: char| c.is_ascii_digit())
        .map_or(0, |index| index + 1);
    let (digits, unit) = body.split_at(digits_end);
    if unit.chars().count() > 3 || !unit.chars().all(|c| c.is_alphabetic() || c == '%') {
        return None;
    }
    let (integer, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let integer = integer.strip_prefix('-').unwrap_or(integer);
    let mut groups = integer.split(',');
    let first = groups.next()?;
    let grouped = integer.contains(',');
    let valid = !first.is_empty()
        && first.chars().all(|c| c.is_ascii_digit())
        && (!grouped || first.len() <= 3)
        && groups.all(|group| group.len() == 3 && group.chars().all(|c| c.is_ascii_digit()))
        && fraction.chars().all(|c| c.is_ascii_digit());
    if !valid {
        return None;
    }
    let number: f64 = digits.replace(',', "").parse().ok()?;
    number.is_finite().then(|| Value {
        text: cell.to_string(),
        number,
    })
}

fn title(chart: &Chart, suffix: Option<String>) -> Vec<Line> {
    let mut line = Line::plain(INDENT);
    if let Some(title) = &chart.title {
        line.push(Span::new(title.clone(), Style::PLAIN.bold()));
    }
    if let Some(suffix) = suffix {
        let gap = if chart.title.is_some() { GAP } else { "" };
        line.push(Span::new(
            format!("{gap}{suffix}"),
            Style::fg(Palette::QUOTE),
        ));
    }
    if line.width() > INDENT.len() {
        vec![line]
    } else {
        Vec::new()
    }
}

fn widest<'a>(texts: impl Iterator<Item = &'a str>) -> usize {
    texts.map(cells).max().unwrap_or(0)
}

fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(cells(text))))
}

fn pad_left(text: &str, width: usize) -> String {
    format!("{}{text}", " ".repeat(width.saturating_sub(cells(text))))
}

/// Items as horizontal bars: one row per item and series, on one scale.
fn bars(chart: &Chart, width: usize) -> Option<Vec<Line>> {
    if chart
        .rows
        .iter()
        .flat_map(|(_, values)| values)
        .any(|value| value.number < 0.0)
    {
        return None;
    }
    let series = chart.rows[0].1.len();
    let names: Vec<String> = if chart.header.is_empty() && series > 1 {
        (1..=series).map(|n| format!("#{n}")).collect()
    } else {
        chart.header.clone()
    };
    let label_width = widest(chart.rows.iter().map(|(label, _)| label.as_str()));
    let name_width = if series > 1 {
        widest(names.iter().map(String::as_str))
    } else {
        0
    };
    let value_width = widest(
        chart
            .rows
            .iter()
            .flat_map(|(_, values)| values)
            .map(|v| v.text.as_str()),
    );
    let fixed = INDENT.len()
        + label_width
        + GAP.len()
        + if series > 1 {
            name_width + GAP.len()
        } else {
            0
        }
        + GAP.len()
        + value_width;
    let bar_width = width.saturating_sub(fixed).min(WIDEST_BAR);
    if bar_width < NARROWEST_BAR {
        return None;
    }
    let max = chart
        .rows
        .iter()
        .flat_map(|(_, values)| values)
        .map(|value| value.number)
        .fold(0.0, f64::max);
    let mut out = title(chart, None);
    for (label, values) in &chart.rows {
        for (index, value) in values.iter().enumerate() {
            let shown = if index == 0 { label.as_str() } else { "" };
            let mut line = Line::plain(format!("{INDENT}{}{GAP}", pad(shown, label_width)));
            if series > 1 {
                line.push(Span::new(
                    format!("{}{GAP}", pad(&names[index], name_width)),
                    Style::fg(Palette::QUOTE),
                ));
            }
            let bar = bar(value.number, max, bar_width);
            let drawn = cells(&bar);
            line.push(Span::new(bar, Style::fg(SERIES[index])));
            line.push(Span::plain(format!(
                "{}{GAP}{}",
                " ".repeat(bar_width - drawn),
                pad_left(&value.text, value_width)
            )));
            out.push(line);
        }
    }
    Some(out)
}

/// A bar in eighths of a cell. A value above zero always shows a sliver.
fn bar(value: f64, max: f64, width: usize) -> String {
    if max <= 0.0 || value <= 0.0 {
        return String::new();
    }
    let eighths = ((value / max) * (width * 8) as f64).round().max(1.0) as usize;
    format!("{}{}", "█".repeat(eighths / 8), EIGHTHS[eighths % 8])
}

/// Series as sparklines on one shared scale, with the last value and the range.
fn trends(chart: &Chart, width: usize) -> Option<Vec<Line>> {
    let points = chart.rows[0].1.len();
    let all = || chart.rows.iter().flat_map(|(_, values)| values);
    let low = all().map(|v| v.number).fold(f64::INFINITY, f64::min);
    let high = all().map(|v| v.number).fold(f64::NEG_INFINITY, f64::max);
    let label_width = widest(chart.rows.iter().map(|(label, _)| label.as_str()));
    let summaries: Vec<(String, String)> = chart
        .rows
        .iter()
        .map(|(_, values)| {
            let min = values.iter().min_by(|a, b| a.number.total_cmp(&b.number));
            let max = values.iter().max_by(|a, b| a.number.total_cmp(&b.number));
            let last = values.last().map_or("", |v| v.text.as_str());
            let range = match (min, max) {
                (Some(min), Some(max)) => format!("{}–{}", min.text, max.text),
                _ => String::new(),
            };
            (last.to_string(), range)
        })
        .collect();
    let last_width = widest(summaries.iter().map(|(last, _)| last.as_str()));
    let range_width = widest(summaries.iter().map(|(_, range)| range.as_str()));
    let used = INDENT.len() + label_width + GAP.len() + points + GAP.len() + last_width;
    if used + GAP.len() + range_width + 2 > width {
        return None;
    }
    let span = match (chart.header.first(), chart.header.last()) {
        (Some(first), Some(last)) => Some(format!("{first} → {last}")),
        _ => None,
    };
    let mut out = title(chart, span);
    for (index, ((label, values), (last, range))) in chart.rows.iter().zip(&summaries).enumerate() {
        let spark: String = values.iter().map(|v| level(v.number, low, high)).collect();
        let mut line = Line::plain(format!("{INDENT}{}{GAP}", pad(label, label_width)));
        line.push(Span::new(spark, Style::fg(SERIES[index])));
        line.push(Span::plain(format!("{GAP}{}", pad_left(last, last_width))));
        line.push(Span::new(
            format!("{GAP}({range})"),
            Style::fg(Palette::QUOTE),
        ));
        out.push(line);
    }
    Some(out)
}

fn level(value: f64, low: f64, high: f64) -> &'static str {
    if high <= low {
        return LEVELS[LEVELS.len() / 2];
    }
    let step = ((value - low) / (high - low) * (LEVELS.len() - 1) as f64).round() as usize;
    LEVELS[step.min(LEVELS.len() - 1)]
}
