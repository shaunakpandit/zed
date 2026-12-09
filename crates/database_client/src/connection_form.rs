use std::time::Instant;

use anyhow::{Result, anyhow};
use fs::Fs;
use gpui::{Entity, SharedString, Task, WeakEntity};
use gpui_tokio::Tokio;
use serde_json::{Value, json};
use ui::{Checkbox, ToggleState, prelude::*};
use ui_input::InputField;
use workspace::notifications::{
    NotificationId, show_app_notification, simple_message_notification::MessageNotification,
};

use crate::{
    connections::{Connection, ConnectionFields, Engine, credentials_url},
    driver::{Session, Target},
    panel::DatabasePanel,
};

/// Adds or edits a saved connection. The connection goes to `lsp.zsql.settings.connections`
/// without its password, which goes to the system keychain.
pub struct ConnectionForm {
    panel: WeakEntity<DatabasePanel>,
    /// What the form was opened with; carries the parts it has no inputs for.
    original: ConnectionFields,
    /// The alias of the connection being edited; `None` while adding one.
    editing: Option<String>,
    engine: Engine,
    require_tls: bool,
    /// Save the password in the system keychain (the default) rather than in settings.
    keep_in_keychain: bool,
    alias: Entity<InputField>,
    path: Entity<InputField>,
    host: Entity<InputField>,
    port: Entity<InputField>,
    user: Entity<InputField>,
    password: Entity<InputField>,
    database: Entity<InputField>,
    status: Option<Result<SharedString, SharedString>>,
    _task: Option<Task<()>>,
}

impl ConnectionForm {
    pub fn new(
        fields: ConnectionFields,
        editing: Option<String>,
        panel: WeakEntity<DatabasePanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |label: &str, placeholder: &str, text: &str| {
            let input =
                cx.new(|cx| InputField::new(window, cx, placeholder).label(label.to_string()));
            input.update(cx, |input, cx| input.set_text(text, window, cx));
            input
        };
        let alias = input("Name", "shop", &fields.alias);
        let path = input("Database file", "/path/to/database.db", &fields.path);
        let host = input("Host", "127.0.0.1", &fields.host);
        let port = input("Port", "", &fields.port);
        let user = input("User", "", &fields.user);
        let password = input("Password", "kept in the system keychain", &fields.password);
        let database = input("Database", "", &fields.database);
        password.update(cx, |password, cx| password.set_masked(true, window, cx));
        Self {
            panel,
            original: fields.clone(),
            editing,
            engine: fields.engine,
            require_tls: fields.require_tls,
            keep_in_keychain: !fields.password_in_settings,
            alias,
            path,
            host,
            port,
            user,
            password,
            database,
            status: None,
            _task: None,
        }
    }

    fn fields(&self, cx: &App) -> ConnectionFields {
        ConnectionFields {
            alias: self.alias.read(cx).text(cx),
            engine: self.engine,
            path: self.path.read(cx).text(cx),
            host: self.host.read(cx).text(cx),
            port: self.port.read(cx).text(cx),
            user: self.user.read(cx).text(cx),
            password: self.password.read(cx).text(cx),
            database: self.database.read(cx).text(cx),
            require_tls: self.require_tls,
            ..self.original.clone()
        }
    }

    fn set_engine(&mut self, engine: Engine, window: &mut Window, cx: &mut Context<Self>) {
        // Follow the engine's default port unless the port was changed by hand.
        let port = self.port.read(cx).text(cx);
        if port.is_empty()
            || Some(port.as_str()) == self.engine.default_port().map(|p| p.to_string()).as_deref()
        {
            let default = engine
                .default_port()
                .map(|port| port.to_string())
                .unwrap_or_default();
            self.port
                .update(cx, |port, cx| port.set_text(&default, window, cx));
        }
        self.engine = engine;
        self.status = None;
        cx.notify();
    }

    /// Connects with what the form says and runs a trivial query.
    fn test(&mut self, cx: &mut Context<Self>) {
        let fields = self.fields(cx);
        let connection = match fields.to_connection(false) {
            Ok(connection) => connection,
            Err(error) => return self.show(Err(error), cx),
        };
        // An unchanged (empty) password field means the one already in the keychain.
        let credentials = zed_credentials_provider::global(cx);
        let saved_under = self
            .editing
            .clone()
            .unwrap_or_else(|| connection.alias.clone());
        self.status = Some(Ok("Connecting…".into()));
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let password = if fields.password.is_empty() {
                    credentials
                        .read_credentials(&credentials_url(&saved_under), cx)
                        .await?
                        .map(|(_, password)| String::from_utf8(password))
                        .transpose()?
                } else {
                    Some(fields.password)
                };
                Tokio::spawn_result(cx, async move {
                    let started = Instant::now();
                    let (mut session, _) =
                        Session::connect(&connection, &Target::default(), password.as_deref())
                            .await?;
                    let check = if connection.driver == Engine::Redis {
                        "PING"
                    } else {
                        "select 1"
                    };
                    session.execute(check).await?;
                    Ok(format!("Connected in {} ms", started.elapsed().as_millis()))
                })
                .await
            }
            .await;
            this.update(cx, |this, cx| this.show(result.map(Into::into), cx))
                .ok();
        }));
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let fields = self.fields(cx);
        let connection = match fields.to_connection(false) {
            Ok(connection) => connection,
            Err(error) => return self.show(Err(error), cx),
        };
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let taken = panel.read(cx).connection_names().iter().any(|name| {
            name.as_ref() == connection.alias && self.editing.as_deref() != Some(&connection.alias)
        });
        if taken {
            return self.show(
                Err(anyhow!(
                    "A connection named {} already exists",
                    connection.alias
                )),
                cx,
            );
        }
        let keep_in_keychain = self.keep_in_keychain && fields.engine != Engine::Sqlite;
        let credentials = zed_credentials_provider::global(cx);
        let fs = <dyn Fs>::global(cx);
        let editing = self.editing.clone();
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                // The keychain entry of the connection being edited, under its old name if it's
                // being renamed. Deleting a missing entry is an error on macOS and Windows, so
                // only what this finds gets deleted.
                let saved = match &editing {
                    Some(name) => credentials
                        .read_credentials(&credentials_url(name), cx)
                        .await?
                        .map(|(_, password)| password),
                    None => None,
                };
                let password = if fields.password.is_empty() {
                    saved.clone().and_then(|password| String::from_utf8(password).ok())
                } else {
                    Some(fields.password.clone())
                };
                let with_password = |password: Option<String>| ConnectionFields {
                    password: password.unwrap_or_default(),
                    ..fields.clone()
                };

                let mut connection = connection.clone();
                let mut no_keychain = None;
                if keep_in_keychain {
                    if let Some(password) = &password {
                        let url = credentials_url(&connection.alias);
                        if let Err(error) = credentials
                            .write_credentials(&url, &fields.user, password.as_bytes(), cx)
                            .await
                        {
                            // No usable keychain (say, Linux without a Secret Service): keep the
                            // password in settings rather than lose it.
                            connection = with_password(Some(password.clone())).to_connection(true)?;
                            no_keychain = Some(error);
                        }
                    }
                } else {
                    connection = with_password(password).to_connection(true)?;
                }
                let password_in_keychain = keep_in_keychain && no_keychain.is_none();
                let renamed = editing.as_deref().is_some_and(|old| old != connection.alias);
                if let (Some(old), Some(_)) = (&editing, &saved)
                    && (renamed || !password_in_keychain)
                {
                    credentials.delete_credentials(&credentials_url(old), cx).await?;
                }

                cx.update(|cx| {
                    let connection = connection.clone();
                    settings::update_settings_file(fs, cx, move |settings, _| {
                        let replace = editing.as_deref().unwrap_or(&connection.alias).to_string();
                        edit_connections(settings, |list| upsert(list, &replace, &connection));
                    })
                });
                anyhow::Ok((connection.alias, no_keychain))
            }
            .await;
            match result {
                Ok((alias, no_keychain)) => {
                    if let Some(error) = no_keychain {
                        let message = format!(
                            "The system keychain isn't available ({error:#}), so the password for {alias} is saved in settings.json in plain text."
                        );
                        cx.update(|cx| {
                            show_app_notification(
                                NotificationId::unique::<ConnectionForm>(),
                                cx,
                                move |cx| cx.new(|cx| MessageNotification::new(message.clone(), cx)),
                            )
                        });
                    }
                    if let Some(panel) = this.update(cx, |this, _| this.panel.clone()).ok() {
                        panel
                            .update(cx, |panel, cx| panel.close_form(Some(alias), cx))
                            .ok();
                    }
                }
                Err(error) => {
                    this.update(cx, |this, cx| this.show(Err(error), cx)).ok();
                }
            }
        }));
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        let Some(alias) = self.editing.clone() else {
            return;
        };
        let credentials = zed_credentials_provider::global(cx);
        let fs = <dyn Fs>::global(cx);
        self._task = Some(cx.spawn(async move |this, cx| {
            let url = credentials_url(&alias);
            let deleted = match credentials.read_credentials(&url, cx).await {
                Ok(Some(_)) => credentials.delete_credentials(&url, cx).await,
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            cx.update(|cx| {
                settings::update_settings_file(fs, cx, move |settings, _| {
                    edit_connections(settings, |list| {
                        list.retain(|entry| {
                            entry.get("alias").and_then(Value::as_str) != Some(&alias)
                        })
                    });
                })
            });
            match deleted {
                Ok(()) => {
                    if let Some(panel) = this.update(cx, |this, _| this.panel.clone()).ok() {
                        panel
                            .update(cx, |panel, cx| panel.close_form(None, cx))
                            .ok();
                    }
                }
                Err(error) => {
                    this.update(cx, |this, cx| this.show(Err(error), cx)).ok();
                }
            }
        }));
    }

    pub(crate) fn show(
        &mut self,
        status: Result<SharedString, anyhow::Error>,
        cx: &mut Context<Self>,
    ) {
        self.status = Some(status.map_err(|error| format!("{error:#}").into()));
        cx.notify();
    }
}

/// Edits `lsp.zsql.settings.connections` in the user's settings file, creating it if needed.
fn edit_connections(settings: &mut settings::SettingsContent, edit: impl FnOnce(&mut Vec<Value>)) {
    let zsql = settings.project.lsp.0.entry("zsql".into()).or_default();
    let value = zsql.settings.get_or_insert_with(|| json!({}));
    if !value.is_object() {
        *value = json!({});
    }
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let connections = object.entry("connections").or_insert_with(|| json!([]));
    if !connections.is_array() {
        *connections = json!([]);
    }
    if let Some(list) = connections.as_array_mut() {
        edit(list);
    }
}

/// Replaces the entry named `alias`, keeping its other keys (sqls options such as sshConfig),
/// or appends a new one.
fn upsert(list: &mut Vec<Value>, alias: &str, connection: &Connection) {
    let Ok(Value::Object(fresh)) = serde_json::to_value(connection) else {
        return;
    };
    match list
        .iter_mut()
        .find(|entry| entry.get("alias").and_then(Value::as_str) == Some(alias))
        .and_then(Value::as_object_mut)
    {
        Some(entry) => {
            // sqls' alternative address keys would contradict the new dataSourceName.
            for key in [
                "proto", "user", "passwd", "host", "port", "path", "dbName", "params",
            ] {
                entry.remove(key);
            }
            entry.extend(fresh);
        }
        None => list.push(Value::Object(fresh)),
    }
}

impl Render for ConnectionForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = self.engine;
        let title = match &self.editing {
            Some(alias) => format!("Edit {alias}"),
            None => "New connection".to_string(),
        };
        v_flex()
            .id("connection-form")
            .size_full()
            .overflow_y_scroll()
            .p_2()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new(title))
                    .child(
                        h_flex()
                            .gap_1()
                            .children(Engine::ALL.into_iter().map(|choice| {
                                Button::new(choice.label(), choice.label())
                                    .toggle_state(choice == engine)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.set_engine(choice, window, cx)
                                    }))
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(self.alias.clone())
                    .when(engine == Engine::Sqlite, |row| row.child(self.path.clone()))
                    .when(engine != Engine::Sqlite, |row| {
                        row.child(self.database.clone())
                    }),
            )
            .when(engine != Engine::Sqlite, |form| {
                form.child(
                    h_flex()
                        .gap_2()
                        .child(self.host.clone())
                        .child(self.port.clone()),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(self.user.clone())
                        .child(self.password.clone()),
                )
            })
            .child(
                h_flex()
                    .gap_1()
                    .when(engine != Engine::Sqlite, |row| {
                        row.child(
                            Checkbox::new(
                                "keep-in-keychain",
                                if self.keep_in_keychain {
                                    ToggleState::Selected
                                } else {
                                    ToggleState::Unselected
                                },
                            )
                            .label("Password in keychain")
                            .on_click(cx.listener(
                                |this, state: &ToggleState, _, cx| {
                                    this.keep_in_keychain = *state == ToggleState::Selected;
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .when(engine == Engine::Postgres, |row| {
                        row.child(
                            Checkbox::new(
                                "require-tls",
                                if self.require_tls {
                                    ToggleState::Selected
                                } else {
                                    ToggleState::Unselected
                                },
                            )
                            .label("Require TLS")
                            .on_click(cx.listener(
                                |this, state: &ToggleState, _, cx| {
                                    this.require_tls = *state == ToggleState::Selected;
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .child(
                        Button::new("test", "Test")
                            .on_click(cx.listener(|this, _, _, cx| this.test(cx))),
                    )
                    .child(
                        Button::new("save", "Save")
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    )
                    .child(Button::new("cancel", "Cancel").on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(panel) = this.panel.upgrade() {
                                panel.update(cx, |panel, cx| panel.close_form(None, cx));
                            }
                        },
                    )))
                    .when(self.editing.is_some(), |buttons| {
                        buttons.child(
                            Button::new("delete", "Delete")
                                .color(Color::Error)
                                .on_click(cx.listener(|this, _, _, cx| this.delete(cx))),
                        )
                    })
                    .children(self.status.clone().map(|status| match status {
                        Ok(message) => Label::new(message).color(Color::Success),
                        Err(message) => Label::new(message).color(Color::Error),
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_replaces_by_alias_and_keeps_other_keys() {
        let mut list = vec![
            json!({ "alias": "shop", "driver": "mysql", "proto": "tcp", "user": "old", "sshConfig": { "host": "bastion" } }),
            json!({ "alias": "notes", "driver": "sqlite3", "dataSourceName": "/a.db" }),
        ];
        let renamed = Connection {
            alias: "store".into(),
            driver: Engine::MySql,
            data_source_name: "u@tcp(db:3306)/shop".into(),
            ssh_config: None,
        };
        upsert(&mut list, "shop", &renamed);
        assert_eq!(
            list[0],
            json!({ "alias": "store", "driver": "mysql", "dataSourceName": "u@tcp(db:3306)/shop", "sshConfig": { "host": "bastion" } })
        );
        let added = Connection {
            alias: "cache".into(),
            driver: Engine::Redis,
            data_source_name: "redis://127.0.0.1:6379/0".into(),
            ssh_config: None,
        };
        upsert(&mut list, "cache", &added);
        assert_eq!(list.len(), 3);
        assert_eq!(list[2]["driver"], "redis");
    }
}
