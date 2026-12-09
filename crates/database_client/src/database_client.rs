//! The Database panel: a SQL client docked under the editor.

mod connections;

use connections::Connection;
use gpui::{
    Action, App, Context, EventEmitter, FocusHandle, Focusable, Pixels, Render, Subscription,
    Window, actions, px,
};
use lsp::LanguageServerName;
use project::project_settings::ProjectSettings;
use settings::{Settings, SettingsStore};
use ui::prelude::*;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(
    database_client,
    [
        /// Opens the Database panel, or moves focus to it.
        ToggleFocus
    ]
);

/// The zsql extension's language server, whose settings hold the saved connections.
const ZSQL: LanguageServerName = LanguageServerName::new_static("zsql");

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else { return };
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<DatabasePanel>(window, cx);
        });
        let panel = cx.new(DatabasePanel::new);
        workspace.add_panel(panel, window, cx);
    })
    .detach();
}

pub struct DatabasePanel {
    focus_handle: FocusHandle,
    position: DockPosition,
    connections: Vec<Result<Connection, String>>,
    _settings: Subscription,
}

impl DatabasePanel {
    fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            position: DockPosition::Bottom,
            connections: saved_connections(cx),
            _settings: cx.observe_global::<SettingsStore>(|this, cx| {
                this.connections = saved_connections(cx);
                cx.notify();
            }),
        }
    }
}

fn saved_connections(cx: &App) -> Vec<Result<Connection, String>> {
    let lsp = &ProjectSettings::get_global(cx).lsp;
    connections::parse(lsp.get(&ZSQL).and_then(|zsql| zsql.settings.as_ref()))
}

impl Render for DatabasePanel {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let body = if self.connections.is_empty() {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Label::new("No connections"))
                .child(
                    Label::new("Add them under lsp.zsql.settings.connections in your settings.")
                        .color(Color::Muted),
                )
                .child(
                    Button::new("open-settings", "Open Settings").on_click(|_, window, cx| {
                        window.dispatch_action(zed_actions::OpenSettingsFile.boxed_clone(), cx)
                    }),
                )
        } else {
            v_flex()
                .p_2()
                .gap_1()
                .children(self.connections.iter().map(|connection| {
                    match connection {
                        Ok(connection) => h_flex()
                            .gap_2()
                            .child(Icon::new(IconName::DatabaseZap).color(Color::Muted))
                            .child(Label::new(connection.alias.clone()))
                            .child(Label::new(connection.driver.label()).color(Color::Muted)),
                        Err(error) => h_flex()
                            .gap_2()
                            .child(Icon::new(IconName::Warning).color(Color::Error))
                            .child(Label::new(error.clone()).color(Color::Error)),
                    }
                }))
        };
        v_flex()
            .id("database-panel")
            .track_focus(&self.focus_handle)
            .size_full()
            .child(body)
    }
}

impl Focusable for DatabasePanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for DatabasePanel {}

impl Panel for DatabasePanel {
    fn persistent_name() -> &'static str {
        "DatabasePanel"
    }

    fn panel_key() -> &'static str {
        "DatabasePanel"
    }

    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, _position: DockPosition) -> bool {
        true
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
        px(320.)
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::DatabaseZap)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Database Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        ToggleFocus.boxed_clone()
    }

    /// Upstream panels use 0–7; a wide gap keeps a future upstream panel from colliding.
    fn activation_priority(&self) -> u32 {
        100
    }
}
