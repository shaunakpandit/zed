//! The Database panel: a SQL client docked under the editor.

mod connections;
mod driver;
mod dsn;
mod panel;
mod redis_commands;
mod statement;
mod status;

use editor::{Editor, MultiBufferOffset};
use gpui::{App, AppContext as _, actions};
use workspace::Workspace;

pub use panel::DatabasePanel;

actions!(
    database_client,
    [
        /// Opens the Database panel, or moves focus to it.
        ToggleFocus,
        /// Runs the selection, or the statement under the cursor, against the active connection.
        Run,
        /// Cancels the running query.
        Cancel,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else { return };
        workspace
            .register_action(|workspace, _: &ToggleFocus, window, cx| {
                workspace.toggle_panel_focus::<DatabasePanel>(window, cx);
            })
            .register_action(run)
            .register_action(|workspace, _: &Cancel, _, cx| {
                if let Some(panel) = workspace.panel::<DatabasePanel>(cx) {
                    panel.update(cx, |panel, cx| panel.cancel(cx));
                }
            });
        let panel = cx.new(DatabasePanel::new);
        let status = cx.new(|cx| status::QueryStatus::new(panel.clone(), cx));
        workspace.add_panel(panel, window, cx);
        workspace.status_bar().update(cx, |status_bar, cx| {
            status_bar.add_right_item(status, window, cx)
        });
    })
    .detach();
}

fn run(
    workspace: &mut Workspace,
    _: &Run,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<Workspace>,
) {
    let Some(editor) = workspace.active_item_as::<Editor>(cx) else {
        return;
    };
    let (sql, redis) = editor.update(cx, |editor, cx| {
        let redis = editor
            .buffer()
            .read(cx)
            .as_singleton()
            .and_then(|buffer| {
                buffer
                    .read(cx)
                    .file()?
                    .full_path(cx)
                    .extension()
                    .map(|e| e.eq_ignore_ascii_case("redis"))
            })
            .unwrap_or(false);
        let snapshot = editor.display_snapshot(cx);
        let selection = editor.selections.newest::<MultiBufferOffset>(&snapshot);
        let text = snapshot.buffer_snapshot().text();
        let range = if selection.is_empty() {
            statement::block_at(&text, selection.head().0)
        } else {
            selection.start.0..selection.end.0
        };
        (text[range].to_string(), redis)
    });
    if sql.trim().is_empty() {
        return;
    }
    let Some(panel) = workspace.panel::<DatabasePanel>(cx) else {
        return;
    };
    // Show the results without taking focus from the editor.
    workspace.open_panel::<DatabasePanel>(window, cx);
    panel.update(cx, |panel, cx| panel.run(sql, redis, cx));
}
