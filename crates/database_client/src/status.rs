use gpui::{Context, Entity, Render, Window};
use ui::{IconButton, Tooltip, prelude::*};
use workspace::{HideStatusItem, ItemHandle, StatusItemView};

use crate::{
    Cancel,
    panel::{DatabasePanel, QueryRun, RunState, spinner},
};

/// The running query in the status bar, with a button to cancel it. Hidden while nothing runs.
pub struct QueryStatus {
    panel: Entity<DatabasePanel>,
}

impl QueryStatus {
    pub fn new(panel: Entity<DatabasePanel>, cx: &mut Context<Self>) -> Self {
        cx.observe(&panel, |_, _, cx| cx.notify()).detach();
        Self { panel }
    }
}

impl Render for QueryStatus {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(QueryRun {
            connection,
            started,
            state: RunState::Running { .. },
            ..
        }) = &self.panel.read(cx).run
        else {
            return h_flex();
        };
        h_flex()
            .gap_1()
            .child(spinner())
            .child(
                Label::new(format!(
                    "{connection} · {:.1}s",
                    started.elapsed().as_secs_f32()
                ))
                .size(LabelSize::Small),
            )
            .child(
                IconButton::new("cancel-query", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(|_window, cx| Tooltip::for_action("Cancel Query", &Cancel, cx))
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(Cancel), cx)),
            )
    }
}

impl StatusItemView for QueryStatus {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Shown only while a query runs, so there's nothing to hide.
    fn hide_setting(&self, _cx: &App) -> Option<HideStatusItem> {
        None
    }
}
