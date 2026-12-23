//! Something small that floats at the cursor of an editor.

use gpui_kit::component::input::EditorState;
use gpui_kit::*;

const GAP: Pixels = px(4.);

/// Draws `main` under the cursor, or over it when there is more room, and
/// `side` beside it when that fits the window, on the right if it can.
///
/// The editor knows where its cursor is only once it's laid out, so this has
/// to be inside of `deferred`, which comes later.
pub struct AtCursor {
    editor: Entity<EditorState>,
    /// How far left of the cursor it starts.
    back: Pixels,
    main: Option<AnyElement>,
    side: Option<AnyElement>,
}

impl AtCursor {
    pub fn new(editor: Entity<EditorState>, back: Pixels, main: impl IntoElement) -> Self {
        Self {
            editor,
            back,
            main: Some(main.into_any_element()),
            side: None,
        }
    }

    pub fn side(mut self, side: Option<impl IntoElement>) -> Self {
        self.side = side.map(IntoElement::into_any_element);
        self
    }
}

/// Where something of a height goes: under the line, or over it if only that
/// has the room.
fn top(line: Line, height: Pixels, window: Pixels) -> Pixels {
    let below = line.end + GAP;
    let above = line.start - GAP - height;
    if below + height > window && above >= px(0.) {
        above
    } else {
        below
    }
}

/// The top and the bottom of the cursor's line.
#[derive(Debug, Clone, Copy)]
struct Line {
    start: Pixels,
    end: Pixels,
}

impl Element for AtCursor {
    type RequestLayoutState = ();
    type PrepaintState = Vec<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        // It takes no room. What is in it is laid out once its place is known.
        (window.request_layout(Style::default(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        let Some(cursor) = self.editor.read(cx).prepaint_caret_geometry() else {
            return Vec::new();
        };
        let mut placed = Vec::new();
        let room = window.viewport_size();
        let space = size(
            AvailableSpace::Definite(room.width),
            AvailableSpace::Definite(room.height),
        );
        let start = cursor.cursor_bounds().origin.y + cursor.scroll_offset().y;
        let line = Line {
            start,
            end: start + cursor.line_height(),
        };
        let Some(mut main) = self.main.take() else {
            return placed;
        };
        let main_size = main.layout_as_root(space, window, cx);
        let left = cursor.cursor_bounds().origin.x - self.back;
        let left = left.min(room.width - main_size.width - GAP).max(px(0.));
        let main_top = top(line, main_size.height, room.height);
        main.prepaint_at(point(left, main_top), window, cx);
        placed.push(main);

        if let Some(mut side) = self.side.take() {
            let side_size = side.layout_as_root(space, window, cx);
            let right = left + main_size.width + GAP;
            let before = left - GAP - side_size.width;
            let side_left = if right + side_size.width <= room.width {
                Some(right)
            } else {
                Some(before).filter(|left| *left >= px(0.))
            };
            if let Some(side_left) = side_left {
                // Level with the edge that is next to the cursor.
                let side_top = if main_top < line.start {
                    main_top + main_size.height - side_size.height
                } else {
                    main_top
                };
                side.prepaint_at(point(side_left, side_top.max(px(0.))), window, cx);
                placed.push(side);
            }
        }
        placed
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        placed: &mut Vec<AnyElement>,
        window: &mut Window,
        cx: &mut App,
    ) {
        for element in placed {
            element.paint(window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Line, px, top};

    #[test]
    fn goes_over_the_line_only_when_it_has_to() {
        let line = |start: f32| Line {
            start: px(start),
            end: px(start + 20.),
        };
        assert_eq!(top(line(100.), px(200.), px(800.)), px(124.));
        assert_eq!(top(line(700.), px(200.), px(800.)), px(496.));
        // No room on either side: under it, where typing doesn't cover it.
        assert_eq!(top(line(100.), px(200.), px(300.)), px(124.));
    }
}
