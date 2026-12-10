use editor::Editor;
use gpui::{
    Action, App, Context, Entity, EventEmitter, FocusHandle, Focusable, Pixels, Render,
    SharedString, Window, px,
};
use project::project_settings::ProjectSettings;
use settings::Settings;
use ui::prelude::*;
use workspace::dock::{DockPosition, Panel, PanelEvent};

use crate::{ToggleJsonPanel, completion::ZSQL};

/// A JSON cell, formatted in a read-only editor.
#[derive(Clone)]
pub struct JsonView {
    pub title: SharedString,
    pub editor: Entity<Editor>,
}

/// Whether `lsp.zsql.settings.jsonViewer` is `"dock"`: JSON cells open in their own dock panel
/// instead of beside the results.
pub fn in_dock(cx: &App) -> bool {
    ProjectSettings::get_global(cx)
        .lsp
        .get(&ZSQL)
        .and_then(|zsql| zsql.settings.as_ref())
        .and_then(|settings| settings.get("jsonViewer"))
        .and_then(|placement| placement.as_str())
        == Some("dock")
}

/// The view's title bar, with a close button, above its editor.
pub fn render(
    view: &JsonView,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    v_flex()
        .size_full()
        .child(
            h_flex()
                .px_2()
                .py_0p5()
                .justify_between()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(Label::new(view.title.clone()).size(LabelSize::Small))
                .child(
                    IconButton::new("close-json", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(ui::Tooltip::text("Close"))
                        .on_click(move |_, window, cx| on_close(window, cx)),
                ),
        )
        .child(div().flex_1().min_h_0().child(view.editor.clone()))
}

/// The dock panel JSON cells open in when `jsonViewer` is `"dock"`, for a wider view.
pub struct JsonPanel {
    focus_handle: FocusHandle,
    position: DockPosition,
    view: Option<JsonView>,
}

impl JsonPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        // Focus the editor, so vim keys work as soon as the panel is focused.
        cx.on_focus(&focus_handle, window, |this: &mut Self, window, cx| {
            if let Some(view) = &this.view {
                window.focus(&view.editor.focus_handle(cx), cx);
            }
        })
        .detach();
        Self {
            focus_handle,
            position: DockPosition::Right,
            view: None,
        }
    }

    pub fn set_view(&mut self, view: Option<JsonView>, cx: &mut Context<Self>) {
        self.view = view;
        cx.notify();
    }
}

impl Render for JsonPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        v_flex()
            .key_context("DatabaseJsonPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .map(|panel| match &self.view {
                Some(view) => panel.child(render(
                    view,
                    move |_, cx| {
                        this.update(cx, |_, cx| cx.emit(PanelEvent::Close)).ok();
                    },
                    cx,
                )),
                None => panel.items_center().justify_center().child(
                    Label::new("Select a JSON cell in the Database panel's results")
                        .color(Color::Muted),
                ),
            })
    }
}

impl Focusable for JsonPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for JsonPanel {}

impl Panel for JsonPanel {
    fn persistent_name() -> &'static str {
        "DatabaseJsonPanel"
    }

    fn panel_key() -> &'static str {
        "DatabaseJsonPanel"
    }

    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        self.position
    }

    /// Not the bottom dock: opening it there would hide the Database panel it belongs to.
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position != DockPosition::Bottom
    }

    fn set_position(
        &mut self,
        position: DockPosition,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.position = position;
        cx.notify();
    }

    fn default_size(&self, _window: &Window, _cx: &App) -> Pixels {
        px(480.)
    }

    /// No button unless JSON cells open here.
    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        in_dock(cx).then_some(IconName::Json)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("JSON Viewer")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        ToggleJsonPanel.boxed_clone()
    }

    fn activation_priority(&self) -> u32 {
        101
    }

    fn enabled(&self, cx: &App) -> bool {
        in_dock(cx)
    }
}
