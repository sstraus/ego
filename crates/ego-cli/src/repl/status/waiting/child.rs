use super::*;

#[expect(
    clippy::too_many_arguments,
    reason = "one row keeps identity, execution facts, counters and terminal geometry explicit"
)]
pub(super) fn child_activity_row(
    name: &str,
    identity: Option<&str>,
    profile: Option<&ego_core::model_catalogue::ExecutionProfile>,
    activity: &str,
    elapsed: Duration,
    output_tokens: u64,
    width: usize,
    depth: crate::render::Depth,
) -> String {
    let mut rendered = String::new();
    let clean =
        |text: &str| ego_core::permit::terminal_safe(&text.replace(['\r', '\n', '\t'], " "));
    let elapsed = crate::render::duration(elapsed);
    let tokens = if output_tokens >= 1000 {
        format!("{:.1}k", output_tokens as f64 / 1000.0)
    } else {
        output_tokens.to_string()
    };
    let right = format!("{elapsed} · ↓ {tokens} tokens");
    let right_width = crate::render::Line::plain(&right).width();
    let left_budget = width.saturating_sub(right_width + 2);
    if let Some(profile) = profile {
        // Execution facts outrank optional activity and counters at narrow widths.
        let label = identity.map(|id| format!(" [{id}]")).unwrap_or_default();
        let full = format!(
            "○ {}{label} · {} · {} · {}",
            clean(name),
            clean(&profile.model.0),
            profile.effort.as_str(),
            clean(activity)
        );
        let compact = format!(
            "○ {} {}{label}",
            profile.effort.as_str(),
            clean(&profile.model.0)
        );
        let compact_with_activity = format!("{compact} · {}", clean(activity));
        let content = if crate::render::Line::plain(&full).width() <= left_budget {
            full
        } else if crate::render::Line::plain(&compact_with_activity).width() <= left_budget {
            compact_with_activity
        } else {
            compact
        };
        let text = if right_width + 2 <= width {
            let content = picker_surface::truncate_cells(&content, left_budget);
            format!(
                "{content}{}{right}",
                " ".repeat(width - crate::render::Line::plain(&content).width() - right_width)
            )
        } else {
            picker_surface::truncate_cells(&content, width)
        };
        return format!(
            "{}\n",
            crate::render::Line::styled(
                text,
                crate::render::Style::fg(crate::render::Rgb(0, 255, 255))
            )
            .render(depth)
        );
    }
    let activity = format!("{} · resolving", clean(activity));
    let display_name = if let Some(identity) = identity {
        let suffix = format!(" [{identity}]");
        let budget = left_budget.saturating_sub(2 + suffix.len());
        format!(
            "{}{suffix}",
            picker_surface::truncate_cells(&clean(name), budget.min(28))
        )
    } else {
        picker_surface::truncate_cells(&clean(name), left_budget.saturating_sub(4).min(28))
    };
    let left = picker_surface::truncate_cells(
        &format!("○ {display_name}  {}", clean(&activity)),
        left_budget,
    );
    let left_width = crate::render::Line::plain(&left).width();
    let text = if let Some(identity) = identity
        && left_budget < identity.len() + 5
    {
        // At narrow widths identity outranks the optional name/activity and numeric suffix.
        picker_surface::truncate_cells(&format!("○ [{identity}] {right}"), width)
    } else if right_width + 2 <= width {
        format!(
            "{left}{}{right}",
            " ".repeat(width - left_width - right_width)
        )
    } else {
        picker_surface::truncate_cells(&format!("○ {} {right}", clean(name)), width)
    };
    rendered.push_str(
        &crate::render::Line::styled(
            text,
            crate::render::Style::fg(crate::render::Rgb(0, 255, 255)),
        )
        .render(depth),
    );
    rendered.push('\n');
    rendered
}

#[cfg(test)]
mod task_profile_row_tests {
    use super::*;

    // Catches: the elapsed counter hiding the state label at a minute-width boundary.
    #[test]
    fn child_working_label_survives_elapsed_width_changes() {
        let profile = ego_core::model_catalogue::ExecutionProfile {
            model: ego_core::config::ModelRef("provider/actual-model".into()),
            effort: ego_core::generator::types::ThinkingLevel::High,
        };
        for (seconds, elapsed) in [
            (69, "1m 9s"),
            (70, "1m 10s"),
            (119, "1m 59s"),
            (120, "2m 0s"),
        ] {
            let row = child_activity_row(
                "worker",
                Some("t1"),
                Some(&profile),
                "Working",
                Duration::from_secs(seconds),
                17,
                75,
                crate::render::Depth::None,
            );
            for part in [
                "Working",
                "provider/actual-model",
                "high",
                "[t1]",
                elapsed,
                "↓ 17 tokens",
            ] {
                assert!(row.contains(part), "missing {part} in {row:?}");
            }
            assert!(crate::render::Line::plain(row.trim_end()).width() <= 75);
        }
    }

    // Catches: requested/default model labels replacing the observed profile,
    // profile updates not reaching cyan rows, and narrow rows losing effort or counters.
    #[test]
    fn task_profile_row_shows_observed_identity_effort_and_bounded_cyan_output() {
        let profile = ego_core::model_catalogue::ExecutionProfile {
            model: ego_core::config::ModelRef("provider/actual-model".into()),
            effort: ego_core::generator::types::ThinkingLevel::High,
        };
        let row = child_activity_row(
            "worker",
            Some("t1"),
            Some(&profile),
            "Thinking",
            Duration::from_secs(3),
            17,
            120,
            crate::render::Depth::None,
        );
        assert!(row.contains("provider/actual-model · high"), "{row}");
        assert!(
            row.contains("[t1]") && row.contains("3s · ↓ 17 tokens"),
            "{row}"
        );
        let cyan = child_activity_row(
            "worker",
            Some("t1"),
            Some(&profile),
            "Thinking",
            Duration::ZERO,
            0,
            120,
            crate::render::Depth::TrueColor,
        );
        assert!(cyan.contains("\x1b[38;2;0;255;255m"), "{cyan:?}");
        let unknown = child_activity_row(
            "worker",
            None,
            None,
            "Starting",
            Duration::ZERO,
            0,
            120,
            crate::render::Depth::None,
        );
        assert!(unknown.contains("resolving") && !unknown.contains("actual-model"));
        for (width, seconds, tokens, suffix) in [
            (12, 0, 0, None),
            (24, 0, 0, Some("0s · ↓ 0 tokens")),
            (40, 3, 17, Some("3s · ↓ 17 tokens")),
            (80, 86, 51_200, Some("1m 26s · ↓ 51.2k tokens")),
        ] {
            let row = child_activity_row(
                "worker",
                Some("t1"),
                Some(&profile),
                "Thinking",
                Duration::from_secs(seconds),
                tokens,
                width,
                crate::render::Depth::None,
            );
            assert!(row.contains("high"), "{width}: {row}");
            if let Some(suffix) = suffix {
                assert!(row.contains(suffix), "{width}: {row}");
            }
            assert!(
                crate::render::Line::plain(row.trim_end()).width() <= width,
                "{width}: {row}"
            );
        }
    }
}
