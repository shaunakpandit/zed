//! SQL completion: sqls runs as the `zsql` language server for SQL files, reading the panel's
//! saved connections, and the panel points it at its connection and database.

use std::{future::Future, path::PathBuf, sync::Arc};

use anyhow::{Result, bail};
use async_trait::async_trait;
use gpui::AsyncApp;
use language::{LanguageServerName, LspAdapter, LspAdapterDelegate, LspInstaller, Toolchain};
use lsp::{LanguageServerBinary, Uri};
use project::lsp_store::language_server_settings;
use serde::Deserialize as _;
use serde_json::Value;

use crate::{
    connections::{self, Connection, Engine},
    dsn,
};

/// `lsp.zsql.settings` holds sqls' configuration, including the saved connections.
pub const ZSQL: LanguageServerName = LanguageServerName::new_static("zsql");

pub struct SqlsAdapter;

impl LspInstaller for SqlsAdapter {
    type BinaryVersion = ();

    async fn check_if_user_installed(
        &self,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: &AsyncApp,
    ) -> Option<LanguageServerBinary> {
        Some(LanguageServerBinary {
            path: delegate.which("sqls".as_ref()).await?,
            env: Some(delegate.shell_env().await),
            arguments: Vec::new(),
        })
    }

    // shortcut: no download; sqls comes from PATH or `lsp.zsql.binary.path`. Download sqls'
    // GitHub release here if the fork is used without nixus.
    async fn fetch_latest_server_version(
        &self,
        _: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<()> {
        bail!("sqls not found: install it on PATH, or set lsp.zsql.binary.path")
    }

    fn fetch_server_binary(
        &self,
        _: (),
        _: PathBuf,
        _: &Arc<dyn LspAdapterDelegate>,
    ) -> impl Send + Future<Output = Result<LanguageServerBinary>> + use<> {
        async { bail!("sqls not found") }
    }

    async fn cached_server_binary(
        &self,
        _: PathBuf,
        _: &dyn LspAdapterDelegate,
    ) -> Option<LanguageServerBinary> {
        None
    }
}

#[async_trait(?Send)]
impl LspAdapter for SqlsAdapter {
    fn name(&self) -> LanguageServerName {
        ZSQL
    }

    async fn workspace_configuration(
        self: Arc<Self>,
        delegate: &Arc<dyn LspAdapterDelegate>,
        _: Option<Toolchain>,
        _: Option<Uri>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let settings = cx.update(|cx| {
            language_server_settings(delegate.as_ref(), &ZSQL, cx)?
                .settings
                .clone()
        });
        Ok(configuration(settings, None, cx).await)
    }
}

/// sqls' workspace configuration: `settings` with each connection's keychain password, and the
/// database the panel picked for `target`'s connection, written into its dataSourceName. sqls
/// uses a dataSourceName as is, so neither the keychain nor its own switchDatabase reach it.
pub async fn configuration(
    settings: Option<Value>,
    target: Option<(&str, &str)>,
    cx: &AsyncApp,
) -> Value {
    let Some(mut settings) = settings else {
        return Value::Object(Default::default());
    };
    let credentials = cx.update(|cx| zed_credentials_provider::global(cx));
    if let Some(entries) = settings
        .get_mut("connections")
        .and_then(|connections| connections.as_array_mut())
    {
        for entry in entries {
            let Ok(connection) = Connection::deserialize(&*entry) else {
                continue;
            };
            let password = credentials
                .read_credentials(&connections::credentials_url(&connection.alias), cx)
                .await
                .ok()
                .flatten()
                .and_then(|(_, password)| String::from_utf8(password).ok());
            let database = target
                .filter(|(alias, _)| *alias == connection.alias)
                .map(|(_, database)| database);
            if let Ok(dsn) = with_session(&connection, password, database) {
                entry["dataSourceName"] = dsn.into();
            }
        }
    }
    serde_json::json!({ "sqls": settings })
}

/// Writes `password` (when the connection string has none) and `database` into `connection`'s
/// connection string.
fn with_session(
    connection: &Connection,
    password: Option<String>,
    database: Option<&str>,
) -> Result<String> {
    let (parse, build): (fn(&str) -> Result<dsn::Parts>, fn(&dsn::Parts) -> String) =
        match connection.driver {
            Engine::MySql => (dsn::mysql_parts, dsn::mysql_dsn),
            Engine::Postgres => (dsn::postgres_parts, dsn::postgres_dsn),
            Engine::Sqlite | Engine::Redis => return Ok(connection.data_source_name.clone()),
        };
    if password.is_none() && database.is_none() {
        return Ok(connection.data_source_name.clone());
    }
    let mut parts = parse(&connection.data_source_name)?;
    if parts.password.is_none() {
        parts.password = password;
    }
    if let Some(database) = database {
        parts.database = Some(database.to_string());
    }
    Ok(build(&parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(driver: Engine, dsn: &str) -> Connection {
        Connection {
            alias: "db".into(),
            driver,
            data_source_name: dsn.into(),
            ssh_config: None,
        }
    }

    #[test]
    fn writes_password_and_database() {
        let mysql = connection(
            Engine::MySql,
            "zsql@tcp(127.0.0.1:3306)/shop?parseTime=true",
        );
        assert_eq!(
            with_session(&mysql, Some("pw".into()), Some("other")).unwrap(),
            "zsql:pw@tcp(127.0.0.1:3306)/other?parseTime=true"
        );
        let postgres = connection(
            Engine::Postgres,
            "host=db user=zsql dbname=shop sslmode=require",
        );
        assert_eq!(
            with_session(&postgres, Some("p w".into()), Some("other")).unwrap(),
            "host=db port=5432 user=zsql password='p w' dbname=other sslmode=require"
        );
    }

    #[test]
    fn keeps_a_password_in_settings_and_untouched_strings() {
        let mysql = connection(Engine::MySql, "zsql:own@tcp(127.0.0.1:3306)/shop");
        assert_eq!(
            with_session(&mysql, Some("keychain".into()), None).unwrap(),
            "zsql:own@tcp(127.0.0.1:3306)/shop"
        );
        let postgres = connection(Engine::Postgres, "postgres://zsql@db/shop");
        assert_eq!(
            with_session(&postgres, None, None).unwrap(),
            "postgres://zsql@db/shop"
        );
        let sqlite = connection(Engine::Sqlite, "/tmp/shop.db");
        assert_eq!(
            with_session(&sqlite, Some("pw".into()), Some("x")).unwrap(),
            "/tmp/shop.db"
        );
    }
}
