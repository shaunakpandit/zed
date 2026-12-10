use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

use credentials_provider::CredentialsProvider;
use db::kvp::KeyValueStore;
use editor::Editor;
use gpui::{
    AbsoluteLength, Action, AnyElement, App, AsyncApp, ClickEvent, ClipboardItem, Context,
    DragMoveEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyContext, Pixels, Render,
    ScrollStrategy, SharedString, Subscription, Task, TaskExt as _, WeakEntity, Window, px,
};
use gpui_tokio::Tokio;
use language::LanguageRegistry;
use project::{LspStore, LspStoreEvent, project_settings::ProjectSettings};
use settings::{Settings, SettingsStore};
use ui::{
    ColumnWidthConfig, CommonAnimationExt as _, KeyBinding, ListItem, ResizableColumnsState, Table,
    TableInteractionState, TableResizeBehavior, UncheckedTableRow, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    ActivatePaneLeft, ActivatePaneRight, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::{
    Cancel, ClearSelection, CopyCell, MoveDown, MoveLeft, MoveRight, MoveUp, Run, SelectConnection,
    SelectDatabase, SelectSchema, ToggleConnections, ToggleFocus,
    completion::{self, ZSQL},
    connection_form::ConnectionForm,
    connections::{self, Connection, ConnectionFields, Engine},
    csv_export,
    driver::{Canceller, Outcome, ResultSet, Session, TableSchema, Target},
    json_viewer::{self, JsonPanel, JsonView},
    run_marks::{Mark, Statements},
};

pub struct DatabasePanel {
    focus_handle: FocusHandle,
    /// The results grid's, so a copy keybinding reaches it after a cell is clicked.
    grid_focus: FocusHandle,
    position: DockPosition,
    connections: Vec<Result<Connection, String>>,
    /// The alias queries run against.
    active: Option<SharedString>,
    /// The last SQL and Redis connections used, so a file of the other kind doesn't move your
    /// next run to a different connection.
    last_sql: Option<SharedString>,
    last_redis: Option<SharedString>,
    /// Open sessions by alias. A session is taken out while it runs a statement and put back
    /// when the statement ends; it's reused only while its settings and target still match.
    sessions: HashMap<SharedString, OpenSession>,
    /// The database and schema picked for each connection, by alias.
    targets: HashMap<SharedString, Target>,
    pub(crate) run: Option<QueryRun>,
    table: Entity<TableInteractionState>,
    column_widths: Entity<ResizableColumnsState>,
    /// The result cell last clicked, as (row, column).
    selected: Option<(usize, usize)>,
    /// What the last action on the result did, shown after its summary.
    notice: Option<(SharedString, Color)>,
    /// The selected JSON cell, beside the results. With `"jsonViewer": "dock"` it goes to
    /// `json_panel` instead.
    json: Option<JsonView>,
    json_in_dock: bool,
    json_panel: Entity<JsonPanel>,
    workspace: WeakEntity<Workspace>,
    /// The sub-panes' layout: the connection list's visibility and width, and the JSON pane's width.
    show_connections: bool,
    connections_width: Pixels,
    json_width: Pixels,
    languages: Arc<LanguageRegistry>,
    /// The add/edit connection form, shown in place of the results while open.
    form: Option<Entity<ConnectionForm>>,
    /// The schema explorer's tables for each expanded connection.
    explorer: HashMap<SharedString, Explored>,
    expanded_tables: HashSet<(SharedString, String)>,
    lsp_store: Entity<LspStore>,
    /// Where this project's active connection and targets are kept between sessions.
    state_key: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// What the panel remembers per project (Zed workspace).
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct SavedState {
    active: Option<String>,
    targets: HashMap<String, Target>,
    #[serde(default)]
    hide_connections: bool,
    #[serde(default)]
    connections_width: Option<f32>,
    #[serde(default)]
    json_width: Option<f32>,
}

const CONNECTIONS_WIDTH: Pixels = px(220.);
const JSON_WIDTH: Pixels = px(360.);

/// A divider between the panel's sub-panes, dragged to resize the one it belongs to.
#[derive(Clone, Copy, PartialEq)]
enum Divider {
    Connections,
    Json,
}

impl Render for Divider {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

enum Explored {
    Loading { _task: Task<()> },
    Loaded(Vec<TableSchema>),
    Failed(String),
}

struct OpenSession {
    connection: Connection,
    target: Target,
    session: Session,
    canceller: Option<Canceller>,
}

pub(crate) struct QueryRun {
    pub(crate) connection: SharedString,
    sql: SharedString,
    pub(crate) started: Instant,
    pub(crate) state: RunState,
    /// Where the SQL came from, to mark it in the gutter.
    statements: Option<Statements>,
}

pub(crate) enum RunState {
    Running {
        /// `None` while connecting, or for an engine that can't stop a command on the server
        /// (Redis); cancelling then drops the task instead.
        canceller: Option<Canceller>,
        cancel_requested: bool,
        _task: Task<()>,
        _ticker: Task<()>,
    },
    Finished {
        elapsed: Duration,
        result: Result<Outcome, String>,
    },
    Cancelled {
        elapsed: Duration,
    },
}

impl DatabasePanel {
    pub fn new(
        lsp_store: Entity<LspStore>,
        languages: Arc<LanguageRegistry>,
        state_key: Option<String>,
        workspace: WeakEntity<Workspace>,
        json_panel: Entity<JsonPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let grid_focus = cx.focus_handle();
        let mut this = Self {
            focus_handle: focus_handle.clone(),
            grid_focus: grid_focus.clone(),
            position: DockPosition::Bottom,
            connections: Vec::new(),
            active: None,
            last_sql: None,
            last_redis: None,
            sessions: HashMap::default(),
            targets: HashMap::default(),
            run: None,
            table: cx.new(|cx| TableInteractionState::new(cx)),
            column_widths: cx
                .new(|_| ResizableColumnsState::new(0, Vec::<Pixels>::new(), Vec::new())),
            selected: None,
            notice: None,
            json: None,
            json_in_dock: json_viewer::in_dock(cx),
            json_panel,
            workspace,
            show_connections: true,
            connections_width: CONNECTIONS_WIDTH,
            json_width: JSON_WIDTH,
            languages,
            form: None,
            explorer: HashMap::default(),
            expanded_tables: HashSet::default(),
            _subscriptions: vec![
                cx.observe_global::<SettingsStore>(|this, cx| {
                    let active = this.active.clone();
                    this.reload_connections(cx);
                    let json_in_dock = json_viewer::in_dock(cx);
                    if this.json_in_dock != json_in_dock {
                        this.clear_json(cx);
                        this.json_in_dock = json_in_dock;
                    }
                    // The configuration Zed sends on a settings change carries the passwords, so
                    // only a changed active connection needs a new session.
                    if this.active != active {
                        this.sync_completion(cx);
                    }
                    cx.notify();
                }),
                cx.subscribe(&lsp_store, |this, _, event, cx| {
                    if let LspStoreEvent::LanguageServerAdded(_, name, _) = event
                        && *name == ZSQL
                    {
                        this.sync_completion(cx);
                    }
                }),
                // Focusing the panel (ctrl-h/j/k/l, its toggle) lands in the results, ready for h/j/k/l.
                cx.on_focus(&focus_handle, window, |this, window, cx| {
                    if this.form.is_none() && this.result_set().is_some() {
                        window.focus(&this.grid_focus, cx);
                    }
                }),
                cx.on_focus(&grid_focus, window, |this, window, cx| {
                    if this.selected.is_none() {
                        let row = this.top_visible_row(cx);
                        this.select_cell(row, 0, window, cx);
                    }
                }),
            ],
            lsp_store,
            state_key,
        };
        this.reload_connections(cx);
        this.restore_state(cx);
        this
    }

    fn restore_state(&mut self, cx: &App) {
        let Some(key) = &self.state_key else { return };
        let saved = KeyValueStore::global(cx)
            .read_kvp(key)
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str::<SavedState>(&json).log_err())
            .unwrap_or_default();
        self.targets = saved
            .targets
            .into_iter()
            .map(|(alias, target)| (alias.into(), target))
            .collect();
        self.show_connections = !saved.hide_connections;
        self.connections_width = saved.connections_width.map_or(CONNECTIONS_WIDTH, px);
        self.json_width = saved.json_width.map_or(JSON_WIDTH, px);
        // Settings may not be loaded yet; reload_connections drops it if it no longer exists.
        if let Some(alias) = saved.active {
            self.active = Some(alias.into());
        }
    }

    fn save_state(&self, cx: &App) {
        let Some(key) = self.state_key.clone() else {
            return;
        };
        let state = SavedState {
            active: self.active.as_ref().map(|alias| alias.to_string()),
            targets: self
                .targets
                .iter()
                .map(|(alias, target)| (alias.to_string(), target.clone()))
                .collect(),
            hide_connections: !self.show_connections,
            connections_width: Some(self.connections_width.into()),
            json_width: Some(self.json_width.into()),
        };
        let Some(json) = serde_json::to_string(&state).log_err() else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        cx.background_spawn(async move { kvp.write_kvp(key, json).await })
            .detach_and_log_err(cx);
    }

    fn reload_connections(&mut self, cx: &App) {
        let lsp = &ProjectSettings::get_global(cx).lsp;
        self.connections =
            connections::parse(lsp.get(&ZSQL).and_then(|zsql| zsql.settings.as_ref()));
        let valid: Vec<&Connection> = self.connections.iter().flatten().collect();
        // Drop sessions whose connection was removed or edited.
        self.sessions.retain(|_, open| {
            valid
                .iter()
                .any(|connection| **connection == open.connection)
        });
        if !valid
            .iter()
            .any(|connection| Some(connection.alias.as_str()) == self.active.as_deref())
        {
            self.active = valid
                .first()
                .map(|connection| connection.alias.clone().into());
        }
    }

    pub fn active_connection(&self) -> Option<&Connection> {
        self.connections
            .iter()
            .flatten()
            .find(|connection| Some(connection.alias.as_str()) == self.active.as_deref())
    }

    pub fn target(&self, alias: &str) -> Target {
        self.targets.get(alias).cloned().unwrap_or_default()
    }

    pub fn connection_names(&self) -> Vec<SharedString> {
        self.connections
            .iter()
            .flatten()
            .map(|connection| connection.alias.clone().into())
            .collect()
    }

    /// Opens the connection form, for `alias` or for a new connection.
    pub fn open_form(
        &mut self,
        alias: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = alias.as_ref().and_then(|alias| {
            self.connections
                .iter()
                .flatten()
                .find(|connection| &connection.alias == alias)
        });
        let (fields, error) = match saved.map(ConnectionFields::from_connection) {
            Some(Ok(fields)) => (fields, None),
            Some(Err(error)) => (ConnectionFields::new(Engine::Postgres), Some(error)),
            None => (ConnectionFields::new(Engine::Postgres), None),
        };
        let panel = cx.weak_entity();
        let editing = alias.filter(|_| error.is_none());
        self.form = Some(cx.new(|cx| {
            let mut form = ConnectionForm::new(fields, editing, panel, window, cx);
            if let Some(error) = error {
                form.show(Err(error), cx);
            }
            form
        }));
        cx.notify();
    }

    /// Closes the form; after a save, `saved` is the connection to select.
    pub fn close_form(&mut self, saved: Option<String>, cx: &mut Context<Self>) {
        self.form = None;
        if let Some(alias) = saved {
            // Its password may have changed.
            self.sessions.remove(alias.as_str());
            // Resend even if it was already active: its password may have changed.
            self.active = None;
            self.set_active(alias.into(), cx);
        }
        cx.notify();
    }

    pub fn select_connection(&mut self, alias: SharedString, cx: &mut Context<Self>) {
        self.set_active(alias, cx);
        cx.notify();
    }

    /// Makes `alias` the active connection, remembers it as the last one of its kind (SQL or
    /// Redis), and points completion at it.
    fn set_active(&mut self, alias: SharedString, cx: &mut Context<Self>) {
        if self.active.as_ref() == Some(&alias) {
            return;
        }
        let redis = self
            .connections
            .iter()
            .flatten()
            .find(|connection| connection.alias.as_str() == alias.as_ref())
            .map(|connection| connection.driver == Engine::Redis);
        match redis {
            Some(true) => self.last_redis = Some(alias.clone()),
            Some(false) => self.last_sql = Some(alias.clone()),
            None => {}
        }
        self.active = Some(alias);
        self.sync_completion(cx);
        self.save_state(cx);
    }

    /// Points every running sqls at the active connection and database: sends the configuration
    /// with that database written in, then switches to the connection, since sqls reconnects only
    /// on a switch. Redis isn't an sqls connection, so it leaves completion where it was.
    fn sync_completion(&self, cx: &mut Context<Self>) {
        let Some(connection) = self.active_connection() else {
            return;
        };
        if connection.driver == Engine::Redis {
            return;
        }
        let servers: Vec<_> = {
            let lsp_store = self.lsp_store.read(cx);
            lsp_store
                .language_server_statuses()
                .filter(|(_, status)| status.name == ZSQL)
                .filter_map(|(id, _)| lsp_store.language_server_for_id(id))
                .collect()
        };
        if servers.is_empty() {
            return;
        }
        let alias = connection.alias.clone();
        let database = self.target(&alias).database;
        let settings = ProjectSettings::get_global(cx)
            .lsp
            .get(&ZSQL)
            .and_then(|zsql| zsql.settings.clone());
        cx.spawn(async move |_, cx| {
            let target = database
                .as_deref()
                .map(|database| (alias.as_str(), database));
            let settings = completion::configuration(settings, target, cx).await;
            for server in servers {
                server.notify::<lsp::notification::DidChangeConfiguration>(
                    lsp::DidChangeConfigurationParams {
                        settings: settings.clone(),
                    },
                )?;
                server
                    .request::<lsp::request::ExecuteCommand>(
                        lsp::ExecuteCommandParams {
                            command: "switchConnections".into(),
                            arguments: vec![alias.clone().into()],
                            ..Default::default()
                        },
                        lsp::DEFAULT_LSP_REQUEST_TIMEOUT,
                    )
                    .await
                    .into_response()?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// Picking a database clears the schema, which belongs to the previous database.
    pub fn select_database(
        &mut self,
        alias: SharedString,
        database: String,
        cx: &mut Context<Self>,
    ) {
        self.targets.insert(
            alias.clone(),
            Target {
                database: Some(database),
                schema: None,
            },
        );
        self.sync_completion(cx);
        self.refresh_explorer(&alias, cx);
        self.save_state(cx);
        cx.notify();
    }

    pub fn select_schema(&mut self, alias: SharedString, schema: String, cx: &mut Context<Self>) {
        self.targets.entry(alias.clone()).or_default().schema = Some(schema);
        self.refresh_explorer(&alias, cx);
        self.save_state(cx);
        cx.notify();
    }

    /// The active connection's databases, or its current database's schemas, from a short-lived
    /// connection so a running query isn't disturbed.
    pub fn list(
        &self,
        schemas: bool,
        cx: &mut Context<Self>,
    ) -> Option<(SharedString, Task<anyhow::Result<Vec<String>>>)> {
        let connection = self.active_connection()?.clone();
        let alias: SharedString = connection.alias.clone().into();
        let target = self.target(&alias);
        let credentials = zed_credentials_provider::global(cx);
        let task = cx.spawn(async move |_, cx| {
            let (mut session, _) = open_session(connection, target, credentials, cx).await?;
            Tokio::spawn_result(cx, async move {
                if schemas {
                    session.schemas().await
                } else {
                    session.databases().await
                }
            })
            .await
        });
        Some((alias, task))
    }

    pub fn is_running(&self) -> bool {
        matches!(
            self.run,
            Some(QueryRun {
                state: RunState::Running { .. },
                ..
            })
        )
    }

    /// Runs `sql` from a `.redis` file (`redis`) or a SQL file. A file only runs against a
    /// connection of its kind: the selected one if it fits, else the first that does.
    pub fn run(
        &mut self,
        sql: String,
        redis: bool,
        statements: Option<Statements>,
        cx: &mut Context<Self>,
    ) {
        if self.is_running() {
            return;
        }
        self.selected = None;
        self.notice = None;
        self.clear_json(cx);
        let last_of_kind = if redis {
            &self.last_redis
        } else {
            &self.last_sql
        };
        let Some(connection) = pick_connection(
            self.connections.iter().flatten(),
            self.active.as_deref(),
            last_of_kind.as_deref(),
            redis,
        )
        .cloned() else {
            if let Some(statements) = &statements {
                statements.mark(Some(Mark::Failed), cx);
            }
            self.run = Some(QueryRun {
                connection: SharedString::default(),
                sql: sql.trim().to_string().into(),
                started: Instant::now(),
                state: RunState::Finished {
                    elapsed: Duration::ZERO,
                    result: Err(if redis {
                        "No Redis connection is saved.".into()
                    } else {
                        "No SQL connection is saved.".into()
                    }),
                },
                statements,
            });
            cx.notify();
            return;
        };
        let alias: SharedString = connection.alias.clone().into();
        self.set_active(alias.clone(), cx);
        let target = self.target(&alias);
        let open = self
            .sessions
            .remove(&alias)
            .filter(|open| open.target == target && open.connection == connection);
        let canceller = open.as_ref().and_then(|open| open.canceller.clone());
        let credentials = zed_credentials_provider::global(cx);

        let task = cx.spawn({
            let alias = alias.clone();
            let sql = sql.clone();
            async move |this, cx| {
                let (session, canceller) = match open {
                    Some(open) => (open.session, open.canceller),
                    None => {
                        match open_session(connection.clone(), target.clone(), credentials, cx)
                            .await
                        {
                            Ok(opened) => {
                                let canceller = opened.1.clone();
                                this.update(cx, |this, _| this.connected(canceller)).ok();
                                opened
                            }
                            Err(error) => {
                                this.update(cx, |this, cx| this.finish(Err(error.to_string()), cx))
                                    .ok();
                                return;
                            }
                        }
                    }
                };
                let execute = Tokio::spawn_result(cx, async move {
                    let mut session = session;
                    let result = session.execute(&sql).await;
                    Ok((session, result))
                });
                let result = match execute.await {
                    Ok((session, result)) => {
                        this.update(cx, |this, _| {
                            // Keep the session only if it's still what a run would open: the
                            // settings or target may have changed while it ran, and a truncated
                            // result leaves rows on the wire the next statement would wait for.
                            let current =
                                this.connections.iter().flatten().any(|c| *c == connection)
                                    && this.target(&alias) == target;
                            let truncated =
                                matches!(&result, Ok(Outcome::Rows(set)) if set.truncated);
                            if current && !truncated {
                                this.sessions.insert(
                                    alias,
                                    OpenSession {
                                        connection,
                                        target,
                                        session,
                                        canceller,
                                    },
                                );
                            }
                        })
                        .ok();
                        result.map_err(|error| error.to_string())
                    }
                    Err(error) => Err(error.to_string()),
                };
                this.update(cx, |this, cx| this.finish(result, cx)).ok();
            }
        });
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        if let Some(statements) = &statements {
            statements.mark(Some(Mark::Running), cx);
        }
        self.run = Some(QueryRun {
            connection: alias,
            sql: sql.trim().to_string().into(),
            started: Instant::now(),
            state: RunState::Running {
                canceller,
                cancel_requested: false,
                _task: task,
                _ticker: ticker,
            },
            statements,
        });
        cx.notify();
    }

    fn connected(&mut self, connected: Option<Canceller>) {
        if let Some(QueryRun {
            state: RunState::Running { canceller, .. },
            ..
        }) = &mut self.run
        {
            *canceller = connected;
        }
    }

    fn finish(&mut self, result: Result<Outcome, String>, cx: &mut Context<Self>) {
        let Some(run) = &mut self.run else { return };
        let RunState::Running {
            cancel_requested, ..
        } = run.state
        else {
            return;
        };
        let elapsed = run.started.elapsed();
        let schema_changed =
            (result.is_ok() && changes_schema(&run.sql)).then(|| run.connection.clone());
        // A cancel that arrived too early or too late leaves the statement to finish; then its
        // real result shows, so a cancelled UPDATE that committed doesn't look like it didn't.
        run.state = if cancel_requested && result.is_err() {
            RunState::Cancelled { elapsed }
        } else {
            if let Ok(Outcome::Rows(set)) = &result {
                self.column_widths.update(cx, |widths, _| {
                    *widths = ResizableColumnsState::new(
                        set.columns.len() + 1,
                        column_widths(set),
                        vec![TableResizeBehavior::Resizable; set.columns.len() + 1],
                    );
                });
            }
            RunState::Finished { elapsed, result }
        };
        if let Some(statements) = &run.statements {
            statements.mark(
                match &run.state {
                    RunState::Finished { result: Ok(_), .. } => Some(Mark::Ran),
                    RunState::Finished { result: Err(_), .. } => Some(Mark::Failed),
                    RunState::Running { .. } | RunState::Cancelled { .. } => None,
                },
                cx,
            );
        }
        if let Some(alias) = schema_changed {
            self.refresh_explorer(&alias, cx);
            // Switching connections reconnects sqls, which is how it rebuilds the table list
            // completion reads.
            self.sync_completion(cx);
        }
        cx.notify();
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(run) = &mut self.run else { return };
        let RunState::Running {
            canceller,
            cancel_requested,
            ..
        } = &mut run.state
        else {
            return;
        };
        match canceller {
            // The statement's error arrives next and finishes the run as cancelled.
            Some(canceller) => {
                *cancel_requested = true;
                Tokio::spawn_result(cx, canceller.clone().cancel()).detach_and_log_err(cx);
            }
            // Dropping the task abandons the connection attempt, or the Redis command and its
            // connection.
            None => {
                run.state = RunState::Cancelled {
                    elapsed: run.started.elapsed(),
                };
                if let Some(statements) = &run.statements {
                    statements.mark(None, cx);
                }
            }
        }
        cx.notify();
    }

    fn render_connections(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .flex_none()
            .w(self.connections_width)
            .h_full()
            .child(
                h_flex()
                    .pl_2()
                    .pr_1()
                    .py_0p5()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Label::new("Connections")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        IconButton::new("close-connections", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(ui::Tooltip::for_action_title(
                                "Hide Connections",
                                &ToggleConnections,
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_connections(cx))),
                    ),
            )
            .child(self.render_connection_list(cx))
    }

    fn toggle_connections(&mut self, cx: &mut Context<Self>) {
        self.show_connections = !self.show_connections;
        self.save_state(cx);
        cx.notify();
    }

    fn render_connection_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("connections")
            .flex_1()
            .min_h_0()
            .p_1()
            .overflow_y_scroll()
            .children(
                self.connections.iter().enumerate().flat_map(
                    |(index, connection)| match connection {
                        Ok(connection) => self.render_connection(index, connection, cx),
                        Err(error) => vec![
                            ListItem::new(("connection", index))
                                .indent_level(1)
                                .start_slot(Icon::new(IconName::Warning).color(Color::Error))
                                .child(
                                    Label::new(error.clone())
                                        .size(LabelSize::Small)
                                        .color(Color::Error),
                                )
                                .tooltip(ui::Tooltip::text(error.clone()))
                                .into_any_element(),
                        ],
                    },
                ),
            )
            .child(
                Button::new("new-connection", "New Connection")
                    .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
            )
    }

    /// A connection's row and, when it's expanded, its tables and their columns.
    fn render_connection(
        &self,
        index: usize,
        connection: &Connection,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let alias: SharedString = connection.alias.clone().into();
        let explored = self.explorer.get(&alias);
        let mut rows = vec![
            // Indented one level: the disclosure arrow sits left of the row's content.
            ListItem::new(("connection", index))
                .indent_level(1)
                .always_show_disclosure_icon(true)
                .toggle_state(self.active.as_ref() == Some(&alias))
                .when(connection.driver != Engine::Redis, |item| {
                    item.toggle(explored.is_some()).on_toggle(cx.listener({
                        let alias = alias.clone();
                        move |this, _, _, cx| this.toggle_explorer(alias.clone(), cx)
                    }))
                })
                .start_slot(Icon::new(IconName::DatabaseZap).color(Color::Muted))
                .child(
                    h_flex().gap_2().child(Label::new(alias.clone())).child(
                        Label::new(connection.driver.label())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
                .end_slot_on_hover(
                    IconButton::new(("edit-connection", index), IconName::Pencil)
                        .icon_size(IconSize::Small)
                        .tooltip(ui::Tooltip::text("Edit Connection"))
                        .on_click(cx.listener({
                            let alias = alias.clone();
                            move |this, _, window, cx| {
                                this.open_form(Some(alias.to_string()), window, cx)
                            }
                        })),
                )
                .on_click(cx.listener({
                    let alias = alias.clone();
                    move |this, _, _, cx| this.select_connection(alias.clone(), cx)
                }))
                .into_any_element(),
        ];
        let note = |text: String, color: Color| {
            ListItem::new(SharedString::from(format!("explorer-{alias}-note")))
                .indent_level(2)
                .child(Label::new(text).size(LabelSize::Small).color(color))
                .into_any_element()
        };
        match explored {
            None => {}
            Some(Explored::Loading { .. }) => rows.push(note("Loading…".into(), Color::Muted)),
            Some(Explored::Failed(error)) => rows.push(note(error.clone(), Color::Error)),
            Some(Explored::Loaded(tables)) if tables.is_empty() => {
                rows.push(note("No tables".into(), Color::Muted))
            }
            Some(Explored::Loaded(tables)) => {
                for table in tables {
                    let key = (alias.clone(), table.name.clone());
                    let expanded = self.expanded_tables.contains(&key);
                    rows.push(
                        ListItem::new(SharedString::from(format!("table-{alias}-{}", table.name)))
                            .indent_level(2)
                            .always_show_disclosure_icon(true)
                            .toggle(expanded)
                            .on_toggle(cx.listener({
                                let key = key.clone();
                                move |this, _, _, cx| this.toggle_table(key.clone(), cx)
                            }))
                            .start_slot(Icon::new(IconName::Table).color(Color::Muted))
                            .child(Label::new(table.name.clone()).size(LabelSize::Small))
                            .tooltip(ui::Tooltip::text("Double-click to show the first 100 rows"))
                            // Like DataGrip: the arrow expands, a double-click opens the data.
                            .on_click(cx.listener({
                                let key = key.clone();
                                move |this, event: &ClickEvent, _, cx| {
                                    if event.click_count() > 1 {
                                        this.preview_table(key.0.clone(), &key.1, cx)
                                    }
                                }
                            }))
                            .into_any_element(),
                    );
                    if expanded {
                        rows.extend(table.columns.iter().map(|(name, column_type)| {
                            ListItem::new(SharedString::from(format!(
                                "column-{alias}-{}-{name}",
                                table.name
                            )))
                            .indent_level(3)
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(Label::new(name.clone()).size(LabelSize::Small))
                                    .child(
                                        Label::new(column_type.clone())
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    ),
                            )
                            .into_any_element()
                        }));
                    }
                }
            }
        }
        rows
    }

    fn toggle_explorer(&mut self, alias: SharedString, cx: &mut Context<Self>) {
        if self.explorer.remove(&alias).is_none() {
            self.load_explorer(alias, cx);
        }
        cx.notify();
    }

    fn toggle_table(&mut self, key: (SharedString, String), cx: &mut Context<Self>) {
        if !self.expanded_tables.remove(&key) {
            self.expanded_tables.insert(key);
        }
        cx.notify();
    }

    /// Loads a connection's tables for its current target, from a short-lived connection.
    fn load_explorer(&mut self, alias: SharedString, cx: &mut Context<Self>) {
        let Some(connection) = self
            .connections
            .iter()
            .flatten()
            .find(|connection| connection.alias.as_str() == alias.as_ref())
            .cloned()
        else {
            return;
        };
        let target = self.target(&alias);
        let credentials = zed_credentials_provider::global(cx);
        let task = cx.spawn({
            let alias = alias.clone();
            async move |this, cx| {
                let tables = async {
                    let (mut session, _) =
                        open_session(connection, target, credentials, cx).await?;
                    Tokio::spawn_result(cx, async move { session.tables().await }).await
                }
                .await;
                this.update(cx, |this, cx| {
                    if this.explorer.contains_key(&alias) {
                        this.explorer.insert(
                            alias,
                            match tables {
                                Ok(tables) => Explored::Loaded(tables),
                                Err(error) => Explored::Failed(format!("{error:#}")),
                            },
                        );
                        cx.notify();
                    }
                })
                .ok();
            }
        });
        self.explorer
            .insert(alias, Explored::Loading { _task: task });
    }

    /// Reloads an expanded connection's tables, after its target or schema changed.
    fn refresh_explorer(&mut self, alias: &SharedString, cx: &mut Context<Self>) {
        if self.explorer.contains_key(alias) {
            self.load_explorer(alias.clone(), cx);
        }
    }

    fn preview_table(&mut self, alias: SharedString, table: &str, cx: &mut Context<Self>) {
        let Some(connection) = self
            .connections
            .iter()
            .flatten()
            .find(|connection| connection.alias.as_str() == alias.as_ref())
        else {
            return;
        };
        let quoted = match connection.driver {
            Engine::MySql => format!("`{}`", table.replace('`', "``")),
            _ => format!("\"{}\"", table.replace('"', "\"\"")),
        };
        if self.is_running() {
            return;
        }
        self.set_active(alias, cx);
        self.run(format!("select * from {quoted} limit 100"), false, None, cx);
    }

    /// `connection ▸ database ▸ schema`, each opening its picker.
    fn render_target_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let show_connections = (!self.show_connections).then(|| {
            IconButton::new("show-connections", IconName::ThreadsSidebarLeftClosed)
                .icon_size(IconSize::Small)
                .tooltip(ui::Tooltip::for_action_title(
                    "Show Connections",
                    &ToggleConnections,
                ))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_connections(cx)))
        });
        let Some(connection) = self.active_connection() else {
            return show_connections.map(|button| {
                h_flex()
                    .px_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(button)
                    .into_any_element()
            });
        };
        let target = self.target(&connection.alias);
        let part = |id: &'static str, label: String, is_default: bool, action: Box<dyn Action>| {
            Button::new(id, label)
                .label_size(LabelSize::Small)
                .color(if is_default {
                    Color::Muted
                } else {
                    Color::Default
                })
                .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
        };
        let separator = || Label::new("▸").size(LabelSize::Small).color(Color::Muted);
        Some(
            h_flex()
                .px_1()
                .gap_1()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .children(show_connections)
                .child(part(
                    "pick-connection",
                    connection.alias.clone(),
                    false,
                    SelectConnection.boxed_clone(),
                ))
                .when(connection.driver.has_databases(), |bar| {
                    bar.child(separator()).child(part(
                        "pick-database",
                        target
                            .database
                            .clone()
                            .unwrap_or_else(|| "default database".into()),
                        target.database.is_none(),
                        SelectDatabase.boxed_clone(),
                    ))
                })
                .when(connection.driver.has_schemas(), |bar| {
                    bar.child(separator()).child(part(
                        "pick-schema",
                        target
                            .schema
                            .clone()
                            .unwrap_or_else(|| "default schema".into()),
                        target.schema.is_none(),
                        SelectSchema.boxed_clone(),
                    ))
                })
                .into_any_element(),
        )
    }

    fn render_results(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(run) = &self.run else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Label::new("Run the statement under the cursor of a .sql file with")
                                .color(Color::Muted),
                        )
                        .children(run_keystrokes(cx)),
                )
                .into_any_element();
        };
        let summary = |text: String, color: Color| {
            h_flex()
                .px_2()
                .py_1()
                .gap_2()
                .child(Label::new(run.connection.clone()).size(LabelSize::Small))
                .child(Label::new(text).size(LabelSize::Small).color(color))
                .children(self.notice.as_ref().map(|(notice, color)| {
                    Label::new(notice.clone())
                        .size(LabelSize::Small)
                        .color(*color)
                }))
        };
        match &run.state {
            RunState::Running { .. } => v_flex()
                .size_full()
                .child(summary(
                    format!("running · {:.1}s", run.started.elapsed().as_secs_f32()),
                    Color::Muted,
                ))
                .child(sql_preview(&run.sql, cx))
                .into_any_element(),
            RunState::Cancelled { elapsed } => v_flex()
                .size_full()
                .child(summary(
                    format!("cancelled after {:.1}s", elapsed.as_secs_f32()),
                    Color::Warning,
                ))
                .child(sql_preview(&run.sql, cx))
                .into_any_element(),
            RunState::Finished {
                elapsed,
                result: Err(error),
            } => v_flex()
                .size_full()
                .child(summary(
                    format!("failed · {}", duration(*elapsed)),
                    Color::Error,
                ))
                .child(
                    div()
                        .px_2()
                        .child(Label::new(error.clone()).color(Color::Error)),
                )
                .child(sql_preview(&run.sql, cx))
                .into_any_element(),
            RunState::Finished {
                elapsed,
                result: Ok(Outcome::Affected(rows)),
            } => v_flex()
                .size_full()
                .child(summary(
                    format!(
                        "{rows} {} affected · {}",
                        if *rows == 1 { "row" } else { "rows" },
                        duration(*elapsed)
                    ),
                    Color::Muted,
                ))
                .child(sql_preview(&run.sql, cx))
                .into_any_element(),
            RunState::Finished {
                elapsed,
                result: Ok(Outcome::Rows(set)),
            } => v_flex()
                .size_full()
                .child(
                    summary(
                        format!(
                            "{} {}{} · {}",
                            set.rows.len(),
                            if set.rows.len() == 1 { "row" } else { "rows" },
                            if set.truncated {
                                " (first rows only)"
                            } else {
                                ""
                            },
                            duration(*elapsed)
                        ),
                        Color::Muted,
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("export-csv", "Export CSV")
                            .start_icon(Icon::new(IconName::Download).size(IconSize::Small))
                            .label_size(LabelSize::Small)
                            .tooltip(ui::Tooltip::text(if set.truncated {
                                "Save the rows shown (the first 10,000) as CSV"
                            } else {
                                "Save the rows as CSV, with a header row"
                            }))
                            .on_click(cx.listener(|this, _, _, cx| this.export_csv(cx))),
                    ),
                )
                .child(
                    h_flex()
                        .id("results-and-json")
                        .flex_1()
                        .min_h_0()
                        .items_start()
                        .on_drag_move(cx.listener(|this, event: &DragMoveEvent<Divider>, _, cx| {
                            if *event.drag(cx) == Divider::Json {
                                let bounds = event.bounds;
                                this.json_width = (bounds.right() - event.event.position.x)
                                    .clamp(px(160.), (bounds.size.width - px(160.)).max(px(160.)));
                                cx.notify();
                            }
                        }))
                        .on_drop(cx.listener(|this, _: &Divider, _, cx| this.save_state(cx)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .key_context({
                                    let mut context = KeyContext::default();
                                    context.add("DatabaseResults");
                                    if self.selected.is_some() {
                                        context.add("selecting");
                                    }
                                    context
                                })
                                .track_focus(&self.grid_focus)
                                .on_action(
                                    cx.listener(|this, _: &CopyCell, _, cx| this.copy_cell(cx)),
                                )
                                .on_action(cx.listener(|this, _: &ClearSelection, _, cx| {
                                    this.selected = None;
                                    this.clear_json(cx);
                                }))
                                .on_action(cx.listener(
                                    |this, _: &ActivatePaneRight, window, cx| match &this.json {
                                        Some(view) => {
                                            window.focus(&view.editor.focus_handle(cx), cx)
                                        }
                                        None => cx.propagate(),
                                    },
                                ))
                                .on_action(cx.listener(|this, _: &MoveLeft, window, cx| {
                                    this.step(-1, 0, window, cx)
                                }))
                                .on_action(cx.listener(|this, _: &MoveDown, window, cx| {
                                    this.step(0, 1, window, cx)
                                }))
                                .on_action(cx.listener(|this, _: &MoveUp, window, cx| {
                                    this.step(0, -1, window, cx)
                                }))
                                .on_action(cx.listener(|this, _: &MoveRight, window, cx| {
                                    this.step(1, 0, window, cx)
                                }))
                                .child(self.render_grid(set, window, cx)),
                        )
                        .when_some(self.json.as_ref(), |results, view| {
                            let this = cx.entity().downgrade();
                            results.child(self.render_divider(Divider::Json, cx)).child(
                                div()
                                    .flex_none()
                                    .w(self.json_width)
                                    .h_full()
                                    .on_action(cx.listener(
                                        |this, _: &ActivatePaneLeft, window, cx| {
                                            window.focus(&this.grid_focus, cx)
                                        },
                                    ))
                                    .child(json_viewer::render(
                                        view,
                                        move |window, cx| {
                                            this.update(cx, |this, cx| {
                                                this.clear_json(cx);
                                                window.focus(&this.grid_focus, cx);
                                            })
                                            .ok();
                                        },
                                        cx,
                                    )),
                            )
                        }),
                )
                .into_any_element(),
        }
    }

    fn render_grid(
        &self,
        set: &ResultSet,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cols = set.columns.len() + 1;
        let mut header: Vec<AnyElement> = vec![div().into_any_element()];
        header.extend(set.columns.iter().map(|column| {
            h_flex()
                .gap_1()
                .child(Label::new(column.name.clone()).size(LabelSize::Small))
                .child(
                    Label::new(column.type_name.clone())
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .into_any_element()
        }));
        Table::new(cols)
            .interactable(&self.table)
            .width_config(ColumnWidthConfig::Resizable(self.column_widths.clone()))
            .header(header)
            .pin_cols(1)
            .striped()
            .uniform_list(
                "query-results",
                set.rows.len(),
                cx.processor(|this, range: Range<usize>, _window, cx| this.render_rows(range, cx)),
            )
            .into_any_element()
    }

    fn result_set(&self) -> Option<&ResultSet> {
        match &self.run {
            Some(QueryRun {
                state:
                    RunState::Finished {
                        result: Ok(Outcome::Rows(set)),
                        ..
                    },
                ..
            }) => Some(set),
            _ => None,
        }
    }

    /// Selects a result cell. A JSON cell also opens beside the results; any other cell closes that.
    fn select_cell(
        &mut self,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(set) = self.result_set() else { return };
        let (Some(cell), Some(column_info)) = (
            set.rows.get(row).and_then(|cells| cells.get(column)),
            set.columns.get(column),
        ) else {
            return;
        };
        let title: SharedString = format!("{} · row {}", column_info.name, row + 1).into();
        let json = cell
            .as_deref()
            .and_then(|text| formatted_json(&column_info.type_name, text));
        let view = json.map(|json| JsonView {
            title,
            editor: self.json_editor(json, window, cx),
        });
        self.set_json(view, window, cx);
        self.selected = Some((row, column));
        self.notice = None;
        window.focus(&self.grid_focus, cx);
        cx.notify();
    }

    /// Moves the selection by (columns, rows) and scrolls it into view; with no selection,
    /// scrolls the results by a column or a row.
    fn step(&mut self, dx: isize, dy: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(set) = self.result_set() else { return };
        let (rows, columns) = (set.rows.len(), set.columns.len());
        if rows == 0 || columns == 0 {
            return;
        }
        // Data column c spans edges[c]..edges[c + 1] of the strip right of the pinned row numbers.
        let edges: Vec<Pixels> = {
            let widths = self.column_widths.read(cx);
            let rem = window.rem_size();
            let pinned = widths.pinned_width(1, rem);
            (1..=columns + 1)
                .map(|t| widths.pinned_width(t, rem) - pinned)
                .collect()
        };
        let table = self.table.read(cx);
        let vertical = table.scroll_handle.clone();
        let horizontal = table.horizontal_scroll_handle.clone();
        let left = -horizontal.offset().x;
        let view = horizontal.bounds().size.width;
        let scroll_x = match self.selected {
            Some((row, column)) => {
                let row = row.saturating_add_signed(dy).min(rows - 1);
                let column = column.saturating_add_signed(dx).min(columns - 1);
                vertical.scroll_to_item(row, ScrollStrategy::Nearest);
                self.select_cell(row, column, window, cx);
                if edges[column] < left {
                    edges[column]
                } else if edges[column + 1] > left + view {
                    (edges[column + 1] - view).min(edges[column])
                } else {
                    left
                }
            }
            None => {
                if let Some(row_height) = self.row_height(cx) {
                    // The list clamps the bottom itself.
                    let table = self.table.read(cx);
                    let offset = table.scroll_offset();
                    let y = (offset.y - row_height * dy as f32).min(px(0.));
                    table.set_scroll_offset(gpui::point(offset.x, y));
                }
                match dx {
                    1 => edges[..columns]
                        .iter()
                        .copied()
                        .find(|edge| *edge > left + px(0.5))
                        .unwrap_or(left),
                    -1 => edges[..columns]
                        .iter()
                        .copied()
                        .rfind(|edge| *edge < left - px(0.5))
                        .unwrap_or(px(0.)),
                    _ => left,
                }
            }
        };
        let max = horizontal.max_offset().x;
        horizontal.set_offset(gpui::point(
            -scroll_x.clamp(px(0.), max),
            horizontal.offset().y,
        ));
        cx.notify();
    }

    /// Copies the selected cell's text (`NULL` for SQL NULL).
    fn copy_cell(&mut self, cx: &mut Context<Self>) {
        let Some((row, column)) = self.selected else {
            return;
        };
        let Some(set) = self.result_set() else { return };
        let (Some(cell), Some(column)) = (
            set.rows.get(row).and_then(|cells| cells.get(column)),
            set.columns.get(column),
        ) else {
            return;
        };
        let name = column.name.clone();
        let text = cell.as_deref().unwrap_or("NULL").to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.notice = Some((
            format!("· copied {name} of row {}", row + 1).into(),
            Color::Muted,
        ));
        cx.notify();
    }

    /// Asks where to save the result as CSV, defaulting to Downloads, and saves it there.
    fn export_csv(&mut self, cx: &mut Context<Self>) {
        let Some(set) = self.result_set() else { return };
        let csv = csv_export::to_csv(set);
        let home = std::env::home_dir().unwrap_or_default();
        let downloads = home.join("Downloads");
        let directory = if downloads.is_dir() { downloads } else { home };
        let path = cx.prompt_for_new_path(&directory, Some("results.csv"));
        cx.spawn(async move |this, cx| {
            let saved = async {
                let Some(path) = path.await?? else {
                    return anyhow::Ok(None);
                };
                cx.background_spawn({
                    let path = path.clone();
                    async move { std::fs::write(path, csv) }
                })
                .await?;
                Ok(Some(path))
            }
            .await;
            this.update(cx, |this, cx| {
                this.notice = match saved {
                    Ok(None) => return,
                    Ok(Some(path)) => {
                        Some((format!("· saved {}", path.display()).into(), Color::Muted))
                    }
                    Err(error) => Some((
                        format!("· couldn't save the CSV: {error:#}").into(),
                        Color::Error,
                    )),
                };
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    fn json_editor(
        &self,
        json: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Editor> {
        let editor = cx.new(|cx| {
            let mut editor = Editor::multi_line(window, cx);
            editor.set_text(json, window, cx);
            editor.set_read_only(true);
            editor.set_show_breakpoints(false, cx);
            editor.set_show_runnables(false, cx);
            editor.set_show_code_actions(false, cx);
            editor
        });
        let buffer = editor.read(cx).buffer().read(cx).as_singleton();
        let language = self.languages.language_for_name("JSON");
        cx.spawn(async move |_, cx| {
            let language = language.await?;
            if let Some(buffer) = buffer {
                buffer.update(cx, |buffer, cx| buffer.set_language(Some(language), cx));
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
        editor
    }

    /// Shows a JSON cell beside the results or in the JSON dock panel, or hides it with `None`.
    fn set_json(&mut self, view: Option<JsonView>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = view else {
            self.clear_json(cx);
            return;
        };
        if !self.json_in_dock {
            self.json = Some(view);
            cx.notify();
            return;
        }
        self.json_panel
            .update(cx, |panel, cx| panel.set_view(Some(view), cx));
        {
            // Deferred: opening a dock updates its panels, and this panel may share one.
            let workspace = self.workspace.clone();
            window.defer(cx, move |window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.open_panel::<JsonPanel>(window, cx)
                    })
                    .ok();
            });
        }
    }

    fn clear_json(&mut self, cx: &mut Context<Self>) {
        self.json = None;
        self.json_panel
            .update(cx, |panel, cx| panel.set_view(None, cx));
        cx.notify();
    }

    fn row_height(&self, cx: &App) -> Option<Pixels> {
        let rows = self.result_set()?.rows.len().max(1);
        let size = self
            .table
            .read(cx)
            .scroll_handle
            .0
            .borrow()
            .last_item_size?;
        Some(size.contents.height / rows as f32)
    }

    fn top_visible_row(&self, cx: &App) -> usize {
        let Some(row_height) = self.row_height(cx).filter(|height| *height > px(0.)) else {
            return 0;
        };
        let offset = -self.table.read(cx).scroll_offset().y;
        (offset / row_height).ceil() as usize
    }

    fn render_divider(&self, divider: Divider, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id(match divider {
                Divider::Connections => "connections-divider",
                Divider::Json => "json-divider",
            })
            .flex_none()
            .w(px(5.))
            .h_full()
            .cursor_col_resize()
            .flex()
            .justify_center()
            .child(
                div()
                    .w(px(1.))
                    .h_full()
                    .bg(cx.theme().colors().border_variant),
            )
            .on_drag(divider, |divider, _, _, cx| cx.new(|_| *divider))
    }

    fn render_rows(
        &self,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<UncheckedTableRow<AnyElement>> {
        let Some(set) = self.result_set() else {
            return Vec::new();
        };
        let columns = set.columns.len();
        range
            .filter_map(|index| {
                let row = set.rows.get(index)?;
                let mut cells = Vec::with_capacity(row.len() + 1);
                cells.push(
                    Label::new((index + 1).to_string())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .into_any_element(),
                );
                cells.extend(row.iter().enumerate().map(|(column, cell)| {
                    let selected = self.selected == Some((index, column));
                    div()
                        .id(("cell", index * columns + column))
                        .w_full()
                        .px_0p5()
                        .rounded_xs()
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .cursor_pointer()
                        .hover(|style| style.bg(cx.theme().colors().element_hover))
                        .when(selected, |cell| {
                            cell.bg(cx.theme().colors().element_selected)
                                .border_color(cx.theme().colors().border_focused)
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_cell(index, column, window, cx)
                        }))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(match cell {
                            Some(text) => Label::new(text.clone()).size(LabelSize::Small),
                            None => Label::new("NULL")
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .italic(),
                        })
                        .into_any_element()
                }));
                Some(cells)
            })
            .collect()
    }
}

/// The connection a file runs against: the selected one if it's the file's kind (Redis or SQL),
/// else the last one of that kind used, else the first.
fn pick_connection<'a>(
    connections: impl Iterator<Item = &'a Connection> + Clone,
    active: Option<&str>,
    last_of_kind: Option<&str>,
    redis: bool,
) -> Option<&'a Connection> {
    let fits = |connection: &&Connection| (connection.driver == Engine::Redis) == redis;
    let named = |alias: Option<&str>| {
        connections
            .clone()
            .filter(fits)
            .find(|connection| Some(connection.alias.as_str()) == alias)
    };
    named(active)
        .or_else(|| named(last_of_kind))
        .or_else(|| connections.clone().find(fits))
}

/// A JSON column's value, or any object or array, formatted for reading.
fn formatted_json(type_name: &str, text: &str) -> Option<String> {
    let json_type = type_name.to_ascii_lowercase().contains("json");
    let trimmed = text.trim_start();
    if !json_type && !trimmed.starts_with(['{', '[']) {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) if json_type || value.is_object() || value.is_array() => {
            serde_json::to_string_pretty(&value).ok()
        }
        Ok(_) => None,
        // A JSON column holding invalid JSON still opens, as it is.
        Err(_) => json_type.then(|| text.to_string()),
    }
}

/// Whether a statement may have added, changed or removed tables, so the explorer reloads.
/// shortcut: matches keywords anywhere, so a keyword inside a string reloads needlessly.
fn changes_schema(sql: &str) -> bool {
    sql.split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|word| {
            ["create", "alter", "drop", "rename"]
                .iter()
                .any(|kw| word.eq_ignore_ascii_case(kw))
        })
}

/// Connects with the password saved in the keychain for this connection, if there is one.
async fn open_session(
    connection: Connection,
    target: Target,
    credentials: Arc<dyn CredentialsProvider>,
    cx: &mut AsyncApp,
) -> anyhow::Result<(Session, Option<Canceller>)> {
    let password = credentials
        .read_credentials(&connections::credentials_url(&connection.alias), cx)
        .await?
        .map(|(_, password)| String::from_utf8(password))
        .transpose()?;
    Tokio::spawn_result(cx, async move {
        Session::connect(&connection, &target, password.as_deref()).await
    })
    .await
}

/// Widths from the header and the first rows: about 7px per character, between 60px and 400px.
fn column_widths(set: &ResultSet) -> Vec<AbsoluteLength> {
    let row_number = AbsoluteLength::Pixels(px(16. + 7. * set.rows.len().to_string().len() as f32));
    let mut widths = vec![row_number];
    widths.extend(set.columns.iter().enumerate().map(|(index, column)| {
        let longest = set
            .rows
            .iter()
            .take(100)
            .map(|row| {
                row.get(index)
                    .and_then(Option::as_ref)
                    .map_or(4, |text| text.chars().count())
            })
            .chain([column.name.chars().count() + column.type_name.chars().count() + 1])
            .max()
            .unwrap_or(4);
        AbsoluteLength::Pixels(px((24. + 7. * longest as f32).clamp(60., 400.)))
    }));
    widths
}

/// The Run binding lives in the `.sql` editor's context, so `KeyBinding::for_action` from the panel
/// finds nothing; show the most recently defined binding's keys instead.
fn run_keystrokes(cx: &App) -> Option<KeyBinding> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let binding = keymap.bindings_for_action(&Run).last()?;
    Some(KeyBinding::from_keystrokes(
        binding.keystrokes().into(),
        false,
    ))
}

fn duration(elapsed: Duration) -> String {
    if elapsed < Duration::from_secs(1) {
        format!("{} ms", elapsed.as_millis())
    } else {
        format!("{:.2} s", elapsed.as_secs_f32())
    }
}

fn sql_preview(sql: &SharedString, cx: &App) -> impl IntoElement {
    div().px_2().child(
        Label::new(sql.clone())
            .size(LabelSize::Small)
            .color(Color::Muted)
            .buffer_font(cx),
    )
}

impl Render for DatabasePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if self.connections.is_empty() && self.form.is_none() {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Label::new("No connections"))
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new("first-connection", "New Connection")
                                .style(ButtonStyle::Filled)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_form(None, window, cx)
                                })),
                        )
                        .child(Button::new("open-settings", "Open Settings").on_click(
                            |_, window, cx| {
                                window.dispatch_action(
                                    zed_actions::OpenSettingsFile.boxed_clone(),
                                    cx,
                                )
                            },
                        )),
                )
                .into_any_element()
        } else {
            let main = match &self.form {
                Some(form) => form.clone().into_any_element(),
                None => v_flex()
                    .size_full()
                    .children(self.render_target_bar(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(self.render_results(window, cx)),
                    )
                    .into_any_element(),
            };
            h_flex()
                .id("connections-and-main")
                .size_full()
                .items_start()
                .on_drag_move(cx.listener(|this, event: &DragMoveEvent<Divider>, _, cx| {
                    if *event.drag(cx) == Divider::Connections {
                        let bounds = event.bounds;
                        this.connections_width = (event.event.position.x - bounds.left())
                            .clamp(px(120.), (bounds.size.width * 0.6).max(px(120.)));
                        cx.notify();
                    }
                }))
                .on_drop(cx.listener(|this, _: &Divider, _, cx| this.save_state(cx)))
                .when(self.show_connections, |body| {
                    body.child(self.render_connections(cx))
                        .child(self.render_divider(Divider::Connections, cx))
                })
                .child(div().flex_1().min_w_0().h_full().child(main))
                .into_any_element()
        };
        v_flex()
            .id("database-panel")
            .key_context("DatabasePanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Cancel, _, cx| this.cancel(cx)))
            .on_action(
                cx.listener(|this, _: &ToggleConnections, _, cx| this.toggle_connections(cx)),
            )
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

pub(crate) fn spinner() -> Icon {
    Icon::new(IconName::LoadCircle)
        .size(IconSize::Small)
        .color(Color::Accent)
        .with_rotate_animation(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_cells_are_columns_of_a_json_type_or_objects_and_arrays() {
        assert_eq!(
            formatted_json("JSONB", r#"{"a":[1,2]}"#).as_deref(),
            Some("{\n  \"a\": [\n    1,\n    2\n  ]\n}")
        );
        assert_eq!(formatted_json("json", "3").as_deref(), Some("3"));
        assert!(formatted_json("TEXT", r#"[{"b":1}]"#).is_some());
        assert_eq!(formatted_json("TEXT", "{not json"), None);
        assert_eq!(formatted_json("TEXT", "42"), None);
    }

    #[test]
    fn a_file_of_the_other_kind_does_not_move_the_next_run() {
        let connection = |alias: &str, driver| Connection {
            alias: alias.into(),
            driver,
            data_source_name: String::new(),
            ssh_config: None,
        };
        let connections = [
            connection("first", Engine::Postgres),
            connection("picked", Engine::MySql),
            connection("cache", Engine::Redis),
        ];
        let pick = |active, last, redis| {
            pick_connection(connections.iter(), active, last, redis).map(|c| c.alias.as_str())
        };
        assert_eq!(pick(Some("picked"), None, false), Some("picked"));
        // After a .redis file made `cache` active, SQL goes back to the SQL connection last used.
        assert_eq!(pick(Some("cache"), Some("picked"), false), Some("picked"));
        assert_eq!(pick(Some("picked"), None, true), Some("cache"));
        assert_eq!(pick(None, None, false), Some("first"));
    }
}
