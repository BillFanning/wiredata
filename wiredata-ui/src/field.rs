//! An input field drawn as invalid: the chrome both apps give a field whose
//! value cannot be used (talker ADR-016 / listener ADR-019). What counts as
//! invalid stays with each app; both outline a box whenever the value in it
//! would be refused, except while it has the keyboard cursor (talker ADR-087 /
//! listener ADR-103).

/// "Broken value" red-box for any text-input field. Calls `add` to
/// render the field, and when `invalid` is true tints the fill pink,
/// paints a red outline [`OUTLINE_WIDTH`] wide just outside the widget rect, and
/// attaches `msg` as the hover tooltip — except while the field has the
/// keyboard cursor, so a value being typed does not flash. Returns the field's
/// [`egui::Response`] unchanged so callers can still chain `lost_focus()`,
/// `changed()`, etc.
///
/// Replaces an earlier "red error row below the field" pattern that
/// pushed surrounding controls around as the user typed.
pub fn red_bordered<F>(ui: &mut egui::Ui, invalid: bool, msg: &str, add: F) -> egui::Response
where
    F: FnOnce(&mut egui::Ui) -> egui::Response,
{
    /// How strongly an invalid field is washed with the fault red. Low enough
    /// that the text the user is fixing stays the most legible thing in it.
    const TINT_ALPHA: u8 = 36;

    // The shared fault red, so an invalid field, a faulted channel and a failed
    // recording are all the same red — this used to be its own `220,80,80`,
    // which its own comment described as "the rest of the GUI's warning red".
    let red = crate::palette::active(ui).fault;
    // Derived from the same red rather than named, so the wash cannot drift
    // away from the outline it sits inside, and it lands pale on the light
    // theme and deep on the dark one without a second constant.
    let tint = crate::palette::tint(ui, red, TINT_ALPHA);

    // The field's id is known only once it is drawn, so whether it has the
    // cursor before then comes from the id it had last frame, kept under its
    // place in the layout. The fill can lag the cursor by a frame; the
    // outline and the hover, decided after drawing, cannot.
    let key = ui.next_auto_id().with("red_bordered");
    let typing = ui
        .data(|d| d.get_temp::<egui::Id>(key))
        .is_some_and(|id| ui.memory(|m| m.has_focus(id)));

    // No `ui.scope`: a scope inherits a wrapping layout, and a field inside
    // it then shrinks to the room left on the row instead of wrapping to the
    // next one. The fill is set on the caller's own `Ui` and put back, so the
    // field's id never depends on whether it is invalid either.
    let resp = if invalid && !typing {
        let v = ui.visuals_mut();
        let saved = (v.text_edit_bg_color, v.extreme_bg_color);
        // Pink fill via the two fields TextEdit might read:
        //  - `text_edit_bg_color` is the explicit override
        //  - `extreme_bg_color` is the fallback when the former is `None`
        v.text_edit_bg_color = Some(tint);
        v.extreme_bg_color = tint;
        let resp = add(ui);
        let v = ui.visuals_mut();
        (v.text_edit_bg_color, v.extreme_bg_color) = saved;
        resp
    } else {
        add(ui)
    };
    ui.data_mut(|d| d.insert_temp(key, resp.id));
    if invalid && !resp.has_focus() {
        outline_invalid(ui, resp.rect);
        resp.on_hover_text(msg)
    } else {
        resp
    }
}

/// How wide the invalid outline is, in points: heavier than a box's own
/// border, so it reads as a mark rather than a frame, but not so heavy that it
/// crowds the controls beside it.
pub const OUTLINE_WIDTH: f32 = 4.0 / 3.0;

/// The red outline alone, for a field that is not a text box (a drop-down),
/// where [`red_bordered`]'s fill does not apply. Painted just outside
/// `rect`, so it shows whichever `Visuals` field the widget draws its own
/// border from.
pub fn outline_invalid(ui: &egui::Ui, rect: egui::Rect) {
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same(2),
        egui::Stroke::new(OUTLINE_WIDTH, crate::palette::active(ui).fault),
        egui::StrokeKind::Outside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The red-border tint is on the field and only the field: the style is
    /// put back, so the fields after it are not tinted.
    #[test]
    fn an_invalid_field_leaves_the_style_as_it_found_it() {
        egui::__run_test_ui(|ui| {
            let before = (
                ui.visuals().text_edit_bg_color,
                ui.visuals().extreme_bg_color,
            );
            let mut text = String::new();
            let mut during = None;
            red_bordered(ui, true, "bad", |ui| {
                during = Some((
                    ui.visuals().text_edit_bg_color,
                    ui.visuals().extreme_bg_color,
                ));
                ui.add(egui::TextEdit::singleline(&mut text))
            });
            assert_ne!(
                during,
                Some(before),
                "the field is tinted while it is drawn"
            );
            assert_eq!(
                (
                    ui.visuals().text_edit_bg_color,
                    ui.visuals().extreme_bg_color
                ),
                before,
                "and the tint is taken off after it"
            );
        });
    }

    /// Whether a frame painted the invalid outline: an [`OUTLINE_WIDTH`] stroke in the
    /// fault colour.
    fn outlined(output: &egui::FullOutput, fault: egui::Color32) -> bool {
        output.shapes.iter().any(|clipped| match &clipped.shape {
            egui::Shape::Rect(rect) => {
                rect.stroke.width == OUTLINE_WIDTH && rect.stroke.color == fault
            }
            _ => false,
        })
    }

    /// A refused value is not outlined while its box has the keyboard
    /// cursor, so a half-typed value does not flash, and is outlined as soon
    /// as the cursor leaves.
    #[test]
    fn an_invalid_field_is_not_outlined_while_it_is_being_typed_in() {
        let ctx = egui::Context::default();
        let mut text = "192.168.1.".to_owned();
        let mut frame = || {
            let mut seen = None;
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let fault = crate::palette::active(ui).fault;
                let resp = red_bordered(ui, true, "bad", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut text).id_salt("field"))
                });
                seen = Some((resp.id, fault));
            });
            let (id, fault) = seen.expect("the frame ran");
            (id, outlined(&output, fault))
        };
        let (id, before) = frame();
        assert!(before, "outlined while the cursor is elsewhere");
        ctx.memory_mut(|m| m.request_focus(id));
        let _ = frame();
        let (_, typing) = frame();
        assert!(!typing, "not outlined while the cursor is in it");
        ctx.memory_mut(|m| m.surrender_focus(id));
        let (_, after) = frame();
        assert!(after, "outlined again once the cursor leaves");
    }
}
