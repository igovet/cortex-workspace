use i_slint_core::item_tree::ItemRc;
use i_slint_core::items::{FocusScope, StyledTextItem};
use i_slint_core::lengths::{LogicalPoint, ScaleFactor};
use i_slint_core::textlayout::sharedparley::{byte_offset_under_cursor, link_under_cursor};
use i_slint_core::window::WindowInner;
use slint::{ComponentHandle, Global, Model, ModelRc, SharedString, Window};
use unicode_segmentation::UnicodeSegmentation;

pub type ClipboardResult = Result<(), String>;

/// Connect the native window's clipboard writer. Nothing is reported as copied
/// unless the writer returns Ok. The owner of a desktop or phone backend can
/// inject its result-bearing clipboard without changing the renderer.
pub fn install_clipboard(
    bridge: &crate::MarkdownBridge<'_>,
    write: impl FnMut(&str) -> ClipboardResult + 'static,
) {
    bridge.on_copy_text(clipboard_handler(write));
}

/// Adapt a result-bearing host clipboard to a Slint action returning bool.
/// Shared by copy controls that must not claim success after a void write.
pub fn clipboard_handler(
    write: impl FnMut(&str) -> ClipboardResult + 'static,
) -> impl Fn(SharedString) -> bool {
    // The generated callback is Fn, while native clipboard handles often
    // require &mut self. Reentrant writes fail instead of panicking.
    let write = std::cell::RefCell::new(write);
    move |text| {
        write
            .try_borrow_mut()
            .is_ok_and(|mut write| write(text.as_str()).is_ok())
    }
}

/// Install the renderer's input and clipboard on a normal crate-built window.
pub fn attach<'a, C>(window: &'a C, write: impl FnMut(&str) -> ClipboardResult + 'static)
where
    C: ComponentHandle + 'static,
    crate::MarkdownBridge<'a>: Global<'a, C>,
{
    let bridge = window.global::<crate::MarkdownBridge>();
    install_input(window, &bridge);
    install_clipboard(&bridge, write);
}

pub fn install_input<C: ComponentHandle + 'static>(window: &C, bridge: &crate::MarkdownBridge<'_>) {
    bridge.on_render_source(|source, breaks, inert| {
        super::presentation(&source, breaks, inert).into_slint()
    });
    let weak = window.as_weak();
    bridge.on_hit_test(move |x, y, starts| {
        weak.upgrade().map_or_else(Default::default, |ui| {
            let (offset, href) = hit_test(ui.window(), x, y, &starts);
            crate::MarkdownHit { offset, href }
        })
    });
    bridge.on_move_cursor(|text, cursor, motion| move_cursor(&text, cursor, motion));
    bridge.on_selected_text(|text, anchor, cursor| selected_text(&text, anchor, cursor).into());
}

fn children(item: &ItemRc) -> impl Iterator<Item = ItemRc> {
    std::iter::successors(item.first_child(), ItemRc::next_sibling)
}

fn focused_scope(item: &ItemRc) -> Option<ItemRc> {
    if item.downcast::<FocusScope>().is_some_and(|scope| {
        FocusScope::FIELD_OFFSETS
            .has_focus()
            .apply_pin(scope.as_pin_ref())
            .get()
    }) {
        return Some(item.clone());
    }
    children(item).find_map(|child| focused_scope(&child))
}

fn styled_items(item: &ItemRc, out: &mut Vec<ItemRc>) {
    for child in children(item) {
        if child.downcast::<StyledTextItem>().is_some() {
            out.push(child);
        } else {
            styled_items(&child, out);
        }
    }
}

/// Hit test the focused Markdown renderer, not other text elsewhere in the
/// window. Slint lays out and draws the runs, so wrapped lines, glyph advances,
/// bidi and scaling use exactly the same geometry for both paint and selection.
pub fn hit_test(window: &Window, x: f32, y: f32, starts: &ModelRc<i32>) -> (i32, SharedString) {
    let inner = WindowInner::from_pub(window);
    let Some(scope) = focused_scope(&ItemRc::new_root(inner.component())) else {
        return (-1, SharedString::default());
    };
    let mut items = Vec::new();
    styled_items(&scope, &mut items);
    if items.len() != starts.row_count() {
        return (-1, SharedString::default());
    }
    let pointer = LogicalPoint::new(x, y);
    let nearest = items
        .into_iter()
        .zip(starts.iter())
        .filter_map(|(item, start)| {
            let size = item.geometry().size;
            if size.width <= 0. || size.height <= 0. {
                return None;
            }
            let origin = item.map_to_window(LogicalPoint::default());
            let delta = pointer - origin;
            let dx = (-delta.x).max(delta.x - size.width).max(0.);
            let dy = (-delta.y).max(delta.y - size.height).max(0.);
            Some((
                item,
                start,
                size,
                LogicalPoint::new(delta.x, delta.y),
                dx,
                dy,
            ))
        })
        .min_by(|a, b| {
            // Prefer the closest visual row before comparing horizontally, so
            // dragging into the margin across multiple aligned cells stays local.
            a.5.total_cmp(&b.5).then_with(|| a.4.total_cmp(&b.4))
        });
    let Some((item, start, size, local, dx, dy)) = nearest else {
        return (-1, SharedString::default());
    };
    let styled = item.downcast::<StyledTextItem>().unwrap();
    let adapter = inner.window_adapter();
    let renderer = adapter.renderer();
    if !renderer.text_has_parley_layout(styled.as_pin_ref(), &item) {
        return (-1, SharedString::default());
    }
    let scale = ScaleFactor::new(window.scale_factor());
    let cache = renderer.text_layout_cache();
    let clamped = LogicalPoint::new(
        local.x.clamp(0., (size.width - 0.01).max(0.)),
        local.y.clamp(0., (size.height - 0.01).max(0.)),
    );
    let offset = byte_offset_under_cursor(
        scale,
        styled.as_pin_ref(),
        &item,
        size,
        clamped * scale,
        window,
        cache,
    );
    let href = if dx == 0. && dy == 0. {
        link_under_cursor(
            scale,
            styled.as_pin_ref(),
            &item,
            size,
            local * scale,
            window,
            cache,
        )
    } else {
        None
    };
    let offset = offset
        .and_then(|n| i32::try_from(n).ok())
        .map_or(start, |n| start.saturating_add(n));
    (offset, href.unwrap_or_default().into())
}

fn boundary(text: &str, n: i32) -> usize {
    text.floor_char_boundary((n.max(0) as usize).min(text.len()))
}

/// Extract the ordered, UTF-8-safe byte range. Reverse drag is the same text.
pub fn selected_text(text: &str, anchor: i32, cursor: i32) -> &str {
    let anchor = boundary(text, anchor);
    let cursor = boundary(text, cursor);
    &text[anchor.min(cursor)..anchor.max(cursor)]
}

/// Move by grapheme, or by column on the next/previous logical text line.
/// Indexes 0–5 map to left, right, up, down, home, and end respectively.
pub fn move_cursor(text: &str, cursor: i32, motion: i32) -> i32 {
    let cursor = boundary(text, cursor);
    let previous = &text[..cursor];
    let following = &text[cursor..];
    let line_start = previous.rfind('\n').map_or(0, |p| p + 1);
    let line_end = following.find('\n').map_or(text.len(), |p| cursor + p);
    let result = match motion {
        0 => previous
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(p, _)| p),
        1 => following
            .grapheme_indices(true)
            .nth(1)
            .map_or(text.len(), |(p, _)| cursor + p),
        2 | 3 => {
            let column = text[line_start..cursor].graphemes(true).count();
            let (start, end) = if motion == 2 && line_start != 0 {
                let end = line_start - 1;
                (text[..end].rfind('\n').map_or(0, |p| p + 1), end)
            } else if motion == 3 && line_end < text.len() {
                let start = line_end + 1;
                (
                    start,
                    text[start..].find('\n').map_or(text.len(), |p| start + p),
                )
            } else {
                return if motion == 2 { 0 } else { text.len() as i32 };
            };
            text[start..end]
                .grapheme_indices(true)
                .nth(column)
                .map_or(end, |(p, _)| start + p)
        }
        4 => line_start,
        5 => line_end,
        _ => cursor,
    };
    i32::try_from(result).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attached_clipboard_reports_the_writer_result_without_falling_back() {
        use std::{cell::RefCell, rc::Rc};

        i_slint_backend_testing::init_no_event_loop();
        let ui = crate::ConceptEWindow::new().unwrap();
        let bridge = ui.global::<crate::MarkdownBridge>();
        assert!(!bridge.invoke_copy_text("unattached".into()));

        let seen = Rc::new(RefCell::new(Vec::new()));
        let written = seen.clone();
        attach(&ui, move |text| {
            written.borrow_mut().push(text.to_owned());
            if text == "failed" {
                Err("clipboard unavailable".into())
            } else {
                Ok(())
            }
        });
        assert!(!bridge.invoke_copy_text("failed".into()));
        assert!(bridge.invoke_copy_text("Heading\n\nBody".into()));
        assert_eq!(&*seen.borrow(), &["failed", "Heading\n\nBody"]);
        let doc = bridge.invoke_render_source("## Heading".into(), false, false);
        assert_eq!(doc.plain, "Heading");
    }

    #[test]
    fn cursor_moves_across_unicode_graphemes_and_block_separators() {
        let text = "é👩‍🔬\n\nnext";
        assert_eq!(move_cursor(text, 0, 1), 2);
        assert_eq!(move_cursor(text, 2, 1), 13);
        assert_eq!(move_cursor(text, 13, 1), 14);
        assert_eq!(move_cursor(text, 14, 3), 15);
        assert_eq!(move_cursor(text, 15, 2), 14);
        assert_eq!(selected_text(text, 15, 1), "é👩‍🔬\n\n");
        assert_eq!(selected_text(text, -3, 100), text);
    }
}
