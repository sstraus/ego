//! Byte budgets for UTF-8 previews. Callers own their omission markers.

/// The largest UTF-8 prefix that fits `bytes`.
pub fn prefix(text: &str, bytes: usize) -> usize {
    text.floor_char_boundary(bytes)
}

/// The end of the head and the start of the tail, without overlap.
pub fn head_tail(text: &str, head_bytes: usize, tail_bytes: usize) -> (usize, usize) {
    let head = prefix(text, head_bytes);
    let tail = text.ceil_char_boundary(text.len().saturating_sub(tail_bytes));
    (head, tail.max(head))
}
