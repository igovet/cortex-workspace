//! Rust helpers for navigation and overlays in `ui/kit/overlays/`.

#[path = "../copy.rs"]
pub mod copy;

use slint::SharedString;

/// Search the live menu model in display order, wrapping once. A missing label
/// means the row is hidden, inert, or disappeared. Disabled-but-visible items
/// still provide their reason via focus, so their label should be returned.
pub fn find_menu_item(
    count: usize,
    start: i32,
    direction: i32,
    prefix: &str,
    mut label_at: impl FnMut(usize) -> Option<SharedString>,
) -> i32 {
    let len = match i64::try_from(count) {
        Ok(n) if (1..=i64::from(i32::MAX)).contains(&n) => n,
        _ => return -1,
    };
    let step = if direction < 0 { -1 } else { 1 };
    let mut index = i64::from(start).rem_euclid(len);
    let prefix = prefix.to_lowercase();
    for _ in 0..len {
        if let Some(label) = label_at(index as usize) {
            if prefix.is_empty() || label.to_lowercase().starts_with(&prefix) {
                return index as i32;
            }
        }
        index = (index + step).rem_euclid(len);
    }
    -1
}
