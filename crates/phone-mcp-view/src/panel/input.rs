//! Single-line native GPUI input. Keep cursor positions in UTF-8, translating
//! only at the platform IME boundary, which uses UTF-16.
use super::Palette;
use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, KeyDownEvent, MouseButton, Pixels, Point, Render, ShapedLine,
    TextRun, UTF16Selection, Window, canvas, div, fill, point, prelude::*, px, rgb, rgba, size,
};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

pub(super) struct Field {
    pub value: String,
    hint: &'static str,
    focus: FocusHandle,
    cursor: usize,
    anchor: usize,
    marked: Option<Range<usize>>,
    layout: Option<(ShapedLine, Pixels)>,
    dragging: bool,
}

fn to_byte(s: &str, utf16: usize) -> usize {
    let mut count = 0;
    for (idx, c) in s.char_indices() {
        if count >= utf16 {
            return idx;
        }
        count += c.len_utf16();
    }
    s.len()
}

impl Field {
    pub fn create(initial: &str, hint: &'static str, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self {
            value: initial.into(),
            hint,
            focus: cx.focus_handle().tab_stop(true),
            cursor: initial.len(),
            anchor: initial.len(),
            marked: None,
            layout: None,
            dragging: false,
        })
    }

    fn selected(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub fn replace(&mut self, text: &str, cx: &mut Context<Self>) {
        self.edit(Some(0..self.value.encode_utf16().count()), text);
        cx.notify();
    }

    fn utf16(&self, r: Range<usize>) -> Range<usize> {
        self.value[..r.start].encode_utf16().count()..self.value[..r.end].encode_utf16().count()
    }

    fn bytes(&self, r: Range<usize>) -> Range<usize> {
        to_byte(&self.value, r.start)..to_byte(&self.value, r.end.max(r.start))
    }

    fn position(&self, x: Pixels) -> usize {
        self.layout
            .as_ref()
            .filter(|(line, _)| line.text.as_ref() == self.value)
            .map_or(self.value.len(), |(line, left)| {
                line.closest_index_for_x(x - *left)
            })
    }

    fn edit(&mut self, range: Option<Range<usize>>, text: &str) -> Option<Range<usize>> {
        let replacement = range
            .map(|r| self.bytes(r))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selected());
        if text.chars().any(char::is_control)
            || (self.value.len() - replacement.len()).saturating_add(text.len()) > 4096
        {
            return None;
        }
        let inserted = replacement.start..replacement.start + text.len();
        self.value.replace_range(replacement, text);
        self.cursor = inserted.end;
        self.anchor = self.cursor;
        self.marked = None;
        Some(inserted)
    }

    fn on_key(&mut self, e: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_some() {
            return;
        }
        let key = &e.keystroke;
        let cmd = key.modifiers.control || key.modifiers.platform;
        let selected = self.selected();
        let prev = self.value[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i);
        let next = self.cursor
            + self.value[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len);
        match (cmd, key.key.as_str()) {
            (true, "a") => {
                self.anchor = 0;
                self.cursor = self.value.len();
            }
            (true, "v") => {
                if let Some(text) = cx.read_from_clipboard().and_then(|it| it.text()) {
                    self.edit(None, text.trim_end_matches(['\n', '\r']));
                }
            }
            (true, "c" | "x") => {
                if !selected.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        self.value[selected].to_owned(),
                    ));
                    if key.key == "x" {
                        self.edit(None, "");
                    }
                }
            }
            (false, "backspace" | "delete") => {
                if selected.is_empty() {
                    self.anchor = if key.key == "backspace" { prev } else { next };
                }
                self.edit(None, "");
            }
            (false, "left" | "right" | "home" | "end") => {
                self.cursor = match key.key.as_str() {
                    "home" => 0,
                    "end" => self.value.len(),
                    "left" if !selected.is_empty() && !key.modifiers.shift => selected.start,
                    "right" if !selected.is_empty() && !key.modifiers.shift => selected.end,
                    "left" => prev,
                    _ => next,
                };
                if !key.modifiers.shift {
                    self.anchor = self.cursor;
                }
            }
            (false, "tab") => {
                if key.modifiers.shift {
                    w.focus_prev(cx)
                } else {
                    w.focus_next(cx)
                }
            }
            _ => return,
        }
        w.notify_text_input_changed(&self.focus);
        cx.stop_propagation();
        cx.notify();
    }
}

impl EntityInputHandler for Field {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let bytes = self.bytes(range);
        *actual = Some(self.utf16(bytes.clone()));
        Some(self.value[bytes].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.utf16(self.selected()),
            reversed: self.cursor < self.anchor,
        })
    }

    fn set_selected_text_range(&mut self, r: Range<usize>, w: &mut Window, cx: &mut Context<Self>) {
        let bytes = self.bytes(r);
        self.anchor = bytes.start;
        self.cursor = bytes.end;
        w.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.value.encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.clone().map(|r| self.utf16(r))
    }

    fn unmark_text(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        w.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        r: Option<Range<usize>>,
        text: &str,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit(r, text);
        w.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        r: Option<Range<usize>>,
        text: &str,
        new_selection: Option<Range<usize>>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(range) = self.edit(r, text)
            && !range.is_empty()
        {
            if let Some(r) = new_selection {
                self.anchor = range.start + to_byte(text, r.start);
                self.cursor = range.start + to_byte(text, r.end);
            }
            self.marked = Some(range);
        }
        w.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        r: Range<usize>,
        b: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let r = self.bytes(r);
        let (line, x) = self.layout.as_ref()?;
        Some(Bounds::from_corners(
            point(*x + line.x_for_index(r.start), b.top()),
            point(*x + line.x_for_index(r.end), b.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        p: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.value[..self.position(p.x)].encode_utf16().count())
    }
}

impl Render for Field {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Palette::new(w.appearance());
        let focused = self.focus.is_focused(w);
        let entity = cx.entity();
        let area = canvas(
            |_, _, _| (),
            move |b, _, w, cx| {
                let this = entity.read(cx);
                let focus = this.focus.clone();
                let style = w.text_style();
                let empty = this.value.is_empty();
                let text = if empty { this.hint } else { &this.value };
                let run = TextRun {
                    len: text.len(),
                    font: style.font(),
                    color: rgb(if empty { t.muted } else { t.text }).into(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let line =
                    w.text_system()
                        .shape_line(text.to_owned().into(), px(15.), &[run], None);
                let cursor = line.x_for_index(this.cursor);
                let left = b.left() - (cursor - b.size.width + px(3.)).max(px(0.));
                let bounds = |r: Range<usize>| {
                    Bounds::from_corners(
                        point(left + line.x_for_index(r.start), b.top()),
                        point(left + line.x_for_index(r.end), b.bottom()),
                    )
                };
                if focused {
                    if this.anchor != this.cursor {
                        w.paint_quad(fill(bounds(this.selected()), rgba(0x7962ef45)));
                    }
                    if let Some(mark) = this.marked.clone() {
                        w.paint_quad(fill(bounds(mark), rgb(t.soft)));
                    }
                    w.paint_quad(fill(
                        Bounds::new(point(left + cursor, b.top()), size(px(1.5), b.size.height)),
                        rgb(t.accent),
                    ));
                }
                let _ = line.paint(
                    point(left, b.top()),
                    b.size.height,
                    gpui::TextAlign::Left,
                    None,
                    w,
                    cx,
                );
                w.handle_input(&focus, ElementInputHandler::new(b, entity.clone()), cx);
                entity.update(cx, |this, _| this.layout = Some((line, left)));
            },
        )
        .size_full();
        div()
            .track_focus(&self.focus)
            .cursor(CursorStyle::IBeam)
            .h(px(42.))
            .w_full()
            .min_w_0()
            .bg(rgb(t.surface))
            .border_1()
            .rounded(px(10.))
            .border_color(rgb(if focused { t.accent } else { t.border }))
            .px(px(12.))
            .py(px(9.))
            .on_key_down(cx.listener(Self::on_key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &gpui::MouseDownEvent, w, cx| {
                    w.focus(&this.focus, cx);
                    this.dragging = true;
                    this.cursor = this.position(e.position.x);
                    if !e.modifiers.shift {
                        this.anchor = this.cursor;
                    }
                    if e.click_count > 1 {
                        this.cursor = this.value.len();
                        this.anchor = 0;
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &gpui::MouseMoveEvent, _, cx| {
                if this.dragging && e.pressed_button == Some(MouseButton::Left) {
                    this.cursor = this.position(e.position.x);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = false),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = false),
            )
            .child(div().size_full().overflow_hidden().child(area))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ime_never_splits_a_scalar_or_overruns_the_line() {
        let s = "汉😊a";
        assert_eq!(&s[..to_byte(s, 1)], "汉");
        assert_eq!(&s[..to_byte(s, 2)], "汉😊");
        assert_eq!(&s[..to_byte(s, 3)], "汉😊");
        assert_eq!(&s[..to_byte(s, 999)], s);
    }
}
