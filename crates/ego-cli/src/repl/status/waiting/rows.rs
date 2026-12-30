use super::*;

#[path = "child.rs"]
mod child;

use child::child_activity_row;

pub(super) fn status_row(status: &SurfaceStatus) -> String {
    let mut ephemeral = activity_or_status_row(status);
    let width = if status.width == 0 {
        status.permission_capabilities.width
    } else {
        status.width
    }
    .saturating_sub(1);
    if status.activity && status.retry.is_none() {
        if let Some(line) = &status.shell {
            let mut row = status
                .tool_started
                .map_or_else(crate::render::Line::empty, |started| {
                    crate::render::Line::plain(format!(
                        "{} · ",
                        crate::render::duration(started.elapsed())
                    ))
                });
            row.push(crate::render::line::Span::new(
                line.text(),
                Default::default(),
            ));
            ephemeral.push_str(&row.truncate_to(width).text());
            ephemeral.push('\n');
        }
        for line in &status.shell_preview {
            ephemeral.push_str(&line.truncate_to(width).text());
            ephemeral.push('\n');
        }
    }
    for child in status.children.values() {
        ephemeral.push_str(&child_activity_row(
            &child.name,
            None,
            child.profile.as_ref(),
            &child.activity,
            child.started.elapsed(),
            child.output_tokens,
            width,
            status.permission_capabilities.depth,
        ));
    }
    if let Some(alias) = status.background_children.attached_alias() {
        ephemeral.push_str(&picker_surface::truncate_cells(
            &format!("Attached to {alias} · /detach returns to parent"),
            width,
        ));
        ephemeral.push('\n');
    }
    let children = &status.background_children.rows;
    let height = crossterm::terminal::size()
        .map(|(_, height)| usize::from(height))
        .unwrap_or(24);
    // Reserve half the screen for composer/modal/status. A summary keeps hidden tasks discoverable.
    let budget = (height / 2).saturating_sub(ephemeral.lines().count() + 2);
    let visible = if children.len() > budget {
        budget.saturating_sub(1)
    } else {
        children.len()
    };
    let identities: Vec<_> = children.keys().map(ToString::to_string).collect();
    for ((id, child), identity) in children.iter().zip(&identities).take(visible) {
        let length = (8..=identity.len())
            .find(|length| {
                identities
                    .iter()
                    .filter(|other| other.ends_with(&identity[identity.len() - *length..]))
                    .count()
                    == 1
            })
            .unwrap_or(identity.len());
        ephemeral.push_str(&child_activity_row(
            &child.name,
            Some(
                status
                    .background_children
                    .alias(id)
                    .unwrap_or(&identity[identity.len() - length..]),
            ),
            child.profile.as_ref(),
            &child.activity,
            child.elapsed_before.saturating_add(child.started.elapsed()),
            child.output_tokens,
            width,
            status.permission_capabilities.depth,
        ));
    }
    if children.len() > visible {
        ephemeral.push_str(&picker_surface::truncate_cells(
            &format!(
                "… {} more background tasks · /tasks",
                children.len() - visible
            ),
            width,
        ));
        ephemeral.push('\n');
    }
    if status.activity || status.retry.is_some() || status.shell.is_some() {
        // The compact default keeps 524's single Working row. Critical state
        // still survives there; custom layouts retain all their configured rows.
        let template = if status.template.is_compact() {
            status
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.critical_values().join("\n"))
                .unwrap_or_default()
        } else {
            status
                .painter
                .current_status()
                .map(|line| line.terminal_text(&status.permission_capabilities))
                .unwrap_or_default()
        };
        if !template.is_empty() {
            return format!("{template}\n{ephemeral}");
        }
    }
    ephemeral
}

/// Leave half the terminal for the composer, notices and status. Layout uses
/// live geometry on every repaint, including resize, rather than startup width.
pub(super) fn live_plan_rows(status: &SurfaceStatus, status_rows: &str) -> String {
    let Some(plan) = &status.plan else {
        return String::new();
    };
    let geometry = crossterm::terminal::size().ok();
    let width = geometry
        .map(|(w, _)| usize::from(w))
        .unwrap_or(status.width)
        .max(1);
    let height = geometry.map(|(_, h)| usize::from(h)).unwrap_or(24);
    let reserved = status_rows.lines().count() + status_prefix(status).lines().count() + 2;
    let budget = (height / 2).min(height.saturating_sub(reserved));
    if budget == 0 {
        return String::new();
    }
    let mut caps = status.permission_capabilities;
    caps.width = width.saturating_sub(1).max(1);
    let block = crate::output::plan_block(plan, caps);
    let mut rows: Vec<_> = block.lines().map(str::to_owned).collect();
    rows[0] = crate::render::Line::plain(&rows[0])
        .truncate_to(caps.width)
        .text()
        .to_owned();
    if rows.len() > budget {
        rows.truncate(budget);
        if budget > 1 {
            rows[budget - 1] = crate::render::Line::plain("… more steps")
                .truncate_to(caps.width)
                .text()
                .to_owned();
        }
    }
    format!("{}\n", rows.join("\n"))
}

fn activity_or_status_row(status: &SurfaceStatus) -> String {
    if let Some((message, started, delay_ms)) = &status.retry {
        let width = if status.width == 0 {
            status.permission_capabilities.width
        } else {
            status.width
        }
        .saturating_sub(1);
        let remaining = delay_ms.saturating_sub(started.elapsed().as_millis() as u64);
        let message = if let Some((cause, head, rest)) = [
            " — connection problem, retrying in ",
            " — provider at capacity, retrying in ",
        ]
        .into_iter()
        .find_map(|phrase| {
            message
                .split_once(phrase)
                .map(|(cause, rest)| (cause, phrase.trim_start_matches(" — "), rest))
        }) {
            // Keep everything after the counted seconds: the next attempt's
            // clock time, when shown, and the attempt counter.
            let tail = rest.split_once('s').map_or("", |(_, tail)| tail);
            let countdown = format!("{head}{:.1}s", remaining as f64 / 1000.0);
            let countdown = if crate::render::line::cells(&countdown) > width {
                format!("retry in {:.1}s", remaining as f64 / 1000.0)
            } else {
                countdown
            };
            // The cause may be long; keep the countdown before anything that can be clipped.
            format!("{countdown} — {cause}{tail}")
        } else {
            message.clone()
        };
        let message = message.replace(['\r', '\n', '\t'], " ");
        let mut line = crate::render::line::Line::empty();
        line.push(crate::render::line::Span::new(
            message,
            crate::render::style::Style::fg(crate::render::style::Palette::ERROR),
        ));
        return format!(
            "{}\n",
            line.truncate_to(width)
                .render(status.permission_capabilities.depth)
        );
    }
    if status.activity {
        let elapsed = status
            .activity_since
            .map(|started| started.elapsed())
            .unwrap_or_default();
        let tokens = if status.activity_output_chars > 0 {
            format!(" · ↓ ~{} tokens", status.activity_output_chars.div_ceil(4))
        } else {
            String::new()
        };
        let thinking = status
            .thinking_since
            .map(|started| format!(" · thinking started {}s ago", started.elapsed().as_secs()))
            .unwrap_or_default();
        let activity = format!(
            "{} {} {}{tokens}{thinking} ",
            ACTIVITY_FRAMES[(elapsed.as_secs() as usize) % ACTIVITY_FRAMES.len()],
            status.activity_kind.label(),
            crate::render::duration(elapsed)
        );
        let width = if status.width == 0 {
            status.permission_capabilities.width
        } else {
            status.width
        }
        .saturating_sub(1);
        if let Some(quiet) = status.generation_progress.map(|at| at.elapsed())
            && quiet.as_secs() >= 30
            && status.modal_since.is_none()
        {
            let queued = status.queued_previews.iter().filter(|p| p.admitted).count();
            let message = format!(
                "No new output for {} · Esc to interrupt · {queued} queued",
                crate::render::duration(quiet)
            );
            return format!("{}\n", picker_surface::truncate_cells(&message, width));
        }
        let hint = "· Esc to interrupt";
        let line = crate::render::line::Line::plain(&activity);
        let hint_width = crate::render::line::cells(hint);
        if line.width() + hint_width <= width {
            return format!("{activity}\x1b[2m{hint}\x1b[22m\n");
        }
        return format!("{}\n", line.truncate_to(width).text());
    }
    if let Some(line) = &status.shell {
        return format!(
            "{}\n",
            line.truncate_to(status.permission_capabilities.width.saturating_sub(1))
                .render(status.permission_capabilities.depth)
        );
    }
    let text = status
        .painter
        .current_status()
        .map(|line| line.terminal_text(&status.permission_capabilities))
        .unwrap_or_default();
    if text.is_empty() {
        String::new()
    } else {
        format!("{text}\n")
    }
}
