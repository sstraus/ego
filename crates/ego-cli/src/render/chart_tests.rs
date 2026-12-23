//! Chart blocks through the Markdown renderer: the rendered text is the contract.

use crate::render::markdown::render;
use crate::render::{Capabilities, Depth, Line};

fn lines(source: &str, width: usize) -> Vec<Line> {
    let capabilities = Capabilities {
        width,
        ..Capabilities::plain()
    };
    render(source, capabilities, None)
}

fn text(source: &str, width: usize) -> Vec<String> {
    lines(source, width).iter().map(Line::text).collect()
}

const LATENCY: &str = "```chart
Latency p95 (ms)
claude-fable  ████████████▌         412
gpt-sol       ████████████████████  655
gemini-ultra  ████████████████▍     538
```
";

const BUILD: &str = "```chart
Build time (s)
          before  after
core         120     52
web-ui        88     61
plugins       43     40
```
";

const REQUESTS: &str = "```chart line
Requests per minute
      Mon  Tue  Wed  Thu  Fri
api   120  135  160  210  190
web    80   82   90   95  110
```
";

// Catches: bar lengths copied from the model's glyphs (412 drawn as 12.5 cells
// against 20) instead of computed from the numbers on one scale.
#[test]
fn single_series_bars_are_scaled_from_the_numbers() {
    assert_eq!(
        text(LATENCY, 80),
        [
            "  Latency p95 (ms)",
            "  claude-fable  █████████████████████████▏                412",
            "  gpt-sol       ████████████████████████████████████████  655",
            "  gemini-ultra  ████████████████████████████████▉         538",
        ]
    );
}

// Catches: a header row read as data, series sharing one row, or each series
// scaled to its own maximum.
#[test]
fn multi_series_bars_name_each_series_on_one_scale() {
    assert_eq!(
        text(BUILD, 80),
        [
            "  Build time (s)",
            "  core     before  ████████████████████████████████████████  120",
            "           after   █████████████████▍                         52",
            "  web-ui   before  █████████████████████████████▍             88",
            "           after   ████████████████████▍                      61",
            "  plugins  before  ██████████████▍                            43",
            "           after   █████████████▍                             40",
        ]
    );
}

// Catches: each trend scaled to its own range, so a flat series looks as
// steep as a rising one, or the numbers dropped from the trend row.
#[test]
fn line_charts_draw_trends_on_a_shared_scale_with_their_numbers() {
    assert_eq!(
        text(REQUESTS, 80),
        [
            "  Requests per minute  Mon → Fri",
            "  api  ▃▄▅█▇  190  (120–210)",
            "  web  ▁▁▂▂▃  110  (80–110)",
        ]
    );
}

// Catches: series colours missing at true colour, or escapes leaking at depth
// none where the glyphs and numbers must carry the chart alone.
#[test]
fn bars_are_coloured_per_series_and_plain_without_colour() {
    let rendered = lines(BUILD, 80);
    let colour = crate::render::block(&rendered, Depth::TrueColor);
    assert!(colour.contains("\x1b[38;2;155;181;204m████"), "{colour:?}");
    assert!(colour.contains("\x1b[38;2;151;207;167m████"), "{colour:?}");
    let plain = crate::render::block(&rendered, Depth::None);
    assert!(!plain.contains('\x1b'), "{plain:?}");
    assert_eq!(
        plain.lines().nth(2),
        Some("           after   █████████████████▍                         52")
    );
}

// Catches: a block that is not a chart (decimal comma, ragged rows, too many
// series, a one-point trend, a terminal too narrow) drawn as a broken chart
// or dropped, instead of staying the code block the model wrote.
#[test]
fn an_invalid_chart_stays_a_plain_code_block() {
    let cases = [
        ("```chart\nShare\na  1,5\nb  2,5\n```\n", 80),
        ("```chart\na  1  2\nb  3\n```\n", 80),
        ("```chart\na  1  2  3  4  5\n```\n", 80),
        ("```chart line\na  1\nb  2\n```\n", 80),
        ("```chart\ntitle only\n```\n", 80),
        ("```chart\nx  -3\ny  4\n```\n", 80),
        (LATENCY, 20),
    ];
    for (source, width) in cases {
        let body = source
            .lines()
            .skip(1)
            .take_while(|line| !line.starts_with("```"))
            .map(|line| format!("  {line}"));
        let label = source
            .lines()
            .next()
            .unwrap_or_default()
            .trim_start_matches('`');
        let expected: Vec<String> = std::iter::once(label.to_string()).chain(body).collect();
        assert_eq!(text(source, width), expected, "{source:?} at {width}");
    }
}
