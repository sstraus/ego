use ego_core::{exec_output, hook::bounded_hook_context};

// Catches: a byte cap splits a scalar, drops an extra one, or charges a marker to the wrong budget.
#[test]
fn hook_context_and_exec_excerpt_keep_maximal_utf8_slices_within_byte_budgets() {
    let text = "aé界🙂".repeat(1_000);

    for offset in 0..10 {
        let hook_budget = 8 * 1024 + offset;
        let bounded = bounded_hook_context(&text, hook_budget);
        let prefix = bounded.strip_suffix("\n[hook context truncated]").unwrap();
        assert!(text.starts_with(prefix));
        assert!(bounded.len() <= hook_budget);
        let next = text[prefix.len()..].chars().next().unwrap();
        assert!(bounded.len() + next.len_utf8() > hook_budget);

        let input = format!("{text}{}", "x".repeat(offset));
        let excerpt = exec_output::compact(input.as_bytes());
        let (head, rest) = excerpt.split_once("\n[bounded output excerpt; ").unwrap();
        let (_, tail) = rest.split_once("]\n").unwrap();
        assert!(input.starts_with(head));
        assert!(input.ends_with(tail));
        assert!(head.len() <= exec_output::HEAD_BYTES);
        assert!(tail.len() <= exec_output::TAIL_BYTES);
        let next = input[head.len()..].chars().next().unwrap();
        assert!(head.len() + next.len_utf8() > exec_output::HEAD_BYTES);
        let previous = input[..input.len() - tail.len()]
            .chars()
            .next_back()
            .unwrap();
        assert!(tail.len() + previous.len_utf8() > exec_output::TAIL_BYTES);
    }
}
