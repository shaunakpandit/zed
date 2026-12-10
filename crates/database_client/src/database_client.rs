//! The Database panel: a SQL client docked under the editor.

mod completion;
mod connection_form;
mod connections;
mod csv_export;
mod driver;
mod dsn;
mod json_viewer;
mod list_picker;
mod panel;
mod redis_commands;
mod run_marks;
mod statement;
mod status;

use std::sync::Arc;

use anyhow::anyhow;
use editor::{Editor, MultiBufferOffset};
use gpui::{App, AppContext as _, Context, SharedString, TaskExt as _, Window, actions};
use language::LanguageRegistry;
use picker::Picker;
use workspace::{Workspace, notifications::NotifyResultExt as _};

use list_picker::ListPicker;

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
        /// Copies the selected result cell.
        CopyCell,
        /// Clears the result cell selection, so h/j/k/l scroll the results again.
        ClearSelection,
        /// Moves the selected result cell left, or scrolls the results a column left.
        MoveLeft,
        /// Moves the selected result cell down, or scrolls the results a row down.
        MoveDown,
        /// Moves the selected result cell up, or scrolls the results a row up.
        MoveUp,
        /// Moves the selected result cell right, or scrolls the results a column right.
        MoveRight,
        /// Shows or hides the Database panel's connection list.
        ToggleConnections,
        /// Opens the JSON viewer dock panel (with `"jsonViewer": "dock"`), or moves focus to it.
        ToggleJsonPanel,
        /// Picks the connection queries run against.
        SelectConnection,
        /// Picks the database the active connection runs in.
        SelectDatabase,
        /// Picks the PostgreSQL schema (search_path) the active connection runs in.
        SelectSchema,
    ]
);

pub fn init(languages: Arc<LanguageRegistry>, cx: &mut App) {
    // SQL itself comes from the registry's sql extension; this attaches completion to it.
    languages.register_lsp_adapter("SQL".into(), Arc::new(completion::SqlsAdapter));
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else { return };
        workspace
            .register_action(|workspace, _: &ToggleFocus, window, cx| {
                workspace.toggle_panel_focus::<DatabasePanel>(window, cx);
            })
            .register_action(|workspace, _: &ToggleJsonPanel, window, cx| {
                workspace.toggle_panel_focus::<json_viewer::JsonPanel>(window, cx);
            })
            .register_action(run)
            .register_action(|workspace, _: &Cancel, _, cx| {
                if let Some(panel) = workspace.panel::<DatabasePanel>(cx) {
                    panel.update(cx, |panel, cx| panel.cancel(cx));
                }
            })
            .register_action(select_connection)
            .register_action(|workspace, _: &SelectDatabase, window, cx| {
                pick_target(workspace, false, window, cx)
            })
            .register_action(|workspace, _: &SelectSchema, window, cx| {
                pick_target(workspace, true, window, cx)
            });
        let lsp_store = workspace.project().read(cx).lsp_store();
        let languages = workspace.project().read(cx).languages().clone();
        let state_key = workspace
            .database_id()
            .map(|id| format!("DatabasePanel-{}", i64::from(id)));
        let json_panel = cx.new(|cx| json_viewer::JsonPanel::new(window, cx));
        let workspace_handle = cx.weak_entity();
        let panel = cx.new(|cx| {
            DatabasePanel::new(
                lsp_store,
                languages,
                state_key,
                workspace_handle,
                json_panel.clone(),
                window,
                cx,
            )
        });
        let status = cx.new(|cx| status::QueryStatus::new(panel.clone(), cx));
        workspace.add_panel(panel, window, cx);
        workspace.add_panel(json_panel, window, cx);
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
    let (sql, redis, starts) = editor.update(cx, |editor, cx| {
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
        let starts = statement::starts(&text, range.clone())
            .into_iter()
            .map(|start| {
                snapshot
                    .buffer_snapshot()
                    .anchor_after(MultiBufferOffset(start))
            })
            .collect();
        (text[range].to_string(), redis, starts)
    });
    if sql.trim().is_empty() {
        return;
    }
    let Some(panel) = workspace.panel::<DatabasePanel>(cx) else {
        return;
    };
    // Show the results without taking focus from the editor.
    workspace.open_panel::<DatabasePanel>(window, cx);
    let statements = run_marks::Statements {
        editor: editor.downgrade(),
        starts,
    };
    panel.update(cx, |panel, cx| panel.run(sql, redis, Some(statements), cx));
}

fn select_connection(
    workspace: &mut Workspace,
    _: &SelectConnection,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<DatabasePanel>(cx) else {
        return;
    };
    let (names, current) = {
        let panel = panel.read(cx);
        let current = panel
            .active_connection()
            .map(|connection| SharedString::from(connection.alias.clone()));
        (panel.connection_names(), current)
    };
    workspace.toggle_modal(window, cx, move |window, cx| {
        let delegate = ListPicker::new(
            names,
            current,
            "Select a connection…",
            move |alias, _, cx| {
                panel.update(cx, |panel, cx| panel.select_connection(alias, cx));
            },
        );
        Picker::uniform_list(delegate, window, cx)
    });
}

/// Lists the active connection's databases (or schemas) and opens a picker over them.
fn pick_target(
    workspace: &mut Workspace,
    schemas: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<DatabasePanel>(cx) else {
        return;
    };
    let Some((alias, list)) = panel.update(cx, |panel, cx| panel.list(schemas, cx)) else {
        Err::<(), _>(anyhow!(
            "Save a connection first: lsp.zsql.settings.connections"
        ))
        .notify_err(workspace, cx);
        return;
    };
    let target = panel.read(cx).target(&alias);
    let current = if schemas {
        target.schema
    } else {
        target.database
    };
    cx.spawn_in(window, async move |workspace, cx| {
        let names = list.await;
        workspace.update_in(cx, |workspace, window, cx| {
            let Some(names) = names.notify_err(workspace, cx) else {
                return;
            };
            let names = names.into_iter().map(SharedString::from).collect();
            let placeholder = if schemas {
                "Select a schema…"
            } else {
                "Select a database…"
            };
            workspace.toggle_modal(window, cx, move |window, cx| {
                let delegate = ListPicker::new(
                    names,
                    current.map(SharedString::from),
                    placeholder,
                    move |name, _, cx| {
                        let alias = alias.clone();
                        panel.update(cx, |panel, cx| {
                            if schemas {
                                panel.select_schema(alias, name.to_string(), cx)
                            } else {
                                panel.select_database(alias, name.to_string(), cx)
                            }
                        });
                    },
                );
                Picker::uniform_list(delegate, window, cx)
            });
        })
    })
    .detach_and_log_err(cx);
}
