//! Naming a category: a new one from the space menu, or a new name for one
//! from its heading's menu. The categories themselves live in
//! `im.horo.categories` (horo_core::matrix::categories).

use gpui::{AppContext as _, Context, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, StatefulInteractiveElement, Styled, Window, div};
use gpui_component::{
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use horo_core::matrix::categories::Edit;

use crate::theme::zpx;
use crate::{
    store::Store,
    theme::{Palette, space, text},
    views::{
        explore::Closed,
        modal::{accent_button, label, modal, well},
    },
};

pub struct CategoryDialog {
    store: Entity<Store>,
    space_id: String,
    /// The category being renamed; `None` makes a new one.
    category: Option<String>,
    focus: FocusHandle,
    name: Entity<InputState>,
}

impl EventEmitter<Closed> for CategoryDialog {}

impl CategoryDialog {
    pub fn create(store: Entity<Store>, space_id: String, window: &mut Window, cx: &mut Context<Self>) -> CategoryDialog {
        Self::new(store, space_id, None, String::new(), window, cx)
    }

    pub fn rename(store: Entity<Store>, space_id: String, category: String, current: String, window: &mut Window, cx: &mut Context<Self>) -> CategoryDialog {
        Self::new(store, space_id, Some(category), current, window, cx)
    }

    fn new(store: Entity<Store>, space_id: String, category: Option<String>, current: String, window: &mut Window, cx: &mut Context<Self>) -> CategoryDialog {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("voice channels").default_value(current));
        cx.subscribe_in(&name, window, |this, _, event: &InputEvent, _, cx| match event {
            InputEvent::PressEnter { .. } => this.save(cx),
            _ => cx.notify(),
        })
        .detach();
        name.update(cx, |s, cx| s.focus(window, cx));
        CategoryDialog { store, space_id, category, focus: cx.focus_handle(), name }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let edit = match self.category.clone() {
            Some(id) => Edit::Rename { id, name },
            None => Edit::Create { name },
        };
        let space_id = self.space_id.clone();
        self.store.update(cx, |s, cx| s.edit_categories(&space_id, edit, cx));
        cx.emit(Closed);
    }
}

impl Render for CategoryDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette: Palette = cx.global::<Palette>().clone();
        let can_save = !self.name.read(cx).value().trim().is_empty();
        let (title, button) = if self.category.is_some() { ("rename category", "rename") } else { ("make a category", "make it") };
        let body = v_flex()
            .child(label(&palette, "NAME"))
            .child(well(&palette).child(div().flex_1().child(Input::new(&self.name).appearance(false))))
            .child(
                div()
                    .mt(zpx(8.))
                    .text_size(text(11.5))
                    .line_height(gpui::relative(1.45))
                    .text_color(palette.text_tertiary)
                    .child("a heading in the sidebar for grouping rooms. everyone in the space sees it in horo; other matrix apps show the rooms as before."),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap(space(8.))
                    .mt(zpx(20.))
                    .child(accent_button("category-save", button, can_save, false, &palette).on_click(cx.listener(|this, _, _, cx| this.save(cx)))),
            )
            .into_any_element();
        let this = cx.weak_entity();
        modal(
            "category-dialog",
            title.to_owned(),
            400.,
            &self.focus,
            &palette,
            move |_, cx| {
                let _ = this.update(cx, |_, cx| cx.emit(Closed));
            },
            body,
        )
    }
}
