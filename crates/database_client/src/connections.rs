use serde::{Deserialize, Serialize};

use crate::dsn;

/// A saved connection. The list lives in `lsp.zsql.settings.connections` in sqls' format, so this
/// panel and the zsql extension's completion (sqls) read the same connections.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub alias: String,
    pub driver: Engine,
    pub data_source_name: String,
    /// sqls' SSH tunnel. The panel can't tunnel yet, so it refuses these connections rather
    /// than reach whatever database listens on the tunnel's local address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_config: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Engine {
    #[serde(rename = "sqlite3")]
    Sqlite,
    #[serde(
        rename = "mysql",
        alias = "mysql8",
        alias = "mysql57",
        alias = "mysql56"
    )]
    MySql,
    #[serde(rename = "postgresql")]
    Postgres,
    /// Not an sqls driver: sqls validates only the first connection, so a Redis entry later in the
    /// list leaves completion working for the others.
    #[serde(rename = "redis")]
    Redis,
}

impl Engine {
    pub const ALL: [Engine; 4] = [
        Engine::Postgres,
        Engine::MySql,
        Engine::Sqlite,
        Engine::Redis,
    ];

    pub fn default_port(self) -> Option<u16> {
        match self {
            Engine::Sqlite => None,
            Engine::MySql => Some(3306),
            Engine::Postgres => Some(5432),
            Engine::Redis => Some(6379),
        }
    }

    pub fn has_databases(self) -> bool {
        self != Engine::Sqlite
    }

    pub fn has_schemas(self) -> bool {
        self == Engine::Postgres
    }

    pub fn label(self) -> &'static str {
        match self {
            Engine::Sqlite => "SQLite",
            Engine::MySql => "MySQL",
            Engine::Postgres => "PostgreSQL",
            Engine::Redis => "Redis",
        }
    }
}

/// Where a connection's password is kept in the system keychain (Zed's credentials store).
pub fn credentials_url(alias: &str) -> String {
    format!("zsql://{alias}")
}

/// The connection form's fields. The password goes to the keychain unless the connection keeps
/// it in its connection string (in settings), by choice or because there's no keychain.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectionFields {
    pub alias: String,
    pub engine: Engine,
    /// SQLite's database file.
    pub path: String,
    pub host: String,
    pub port: String,
    pub user: String,
    pub password: String,
    pub database: String,
    pub require_tls: bool,
    /// The saved connection's sslmode and other parameters, kept unless the form changes them.
    pub ssl_mode: Option<String>,
    pub params: Vec<(String, String)>,
    pub ssh_config: Option<serde_json::Value>,
    /// The saved connection string holds the password, so editing keeps it there.
    pub password_in_settings: bool,
}

impl ConnectionFields {
    pub fn new(engine: Engine) -> Self {
        Self {
            alias: String::new(),
            engine,
            path: String::new(),
            host: "127.0.0.1".into(),
            port: engine
                .default_port()
                .map(|port| port.to_string())
                .unwrap_or_default(),
            user: String::new(),
            password: String::new(),
            database: String::new(),
            require_tls: false,
            ssl_mode: None,
            params: Vec::new(),
            ssh_config: None,
            password_in_settings: false,
        }
    }

    /// The fields of a saved connection, including a password written into its connection
    /// string, which saving moves to the keychain.
    pub fn from_connection(connection: &Connection) -> anyhow::Result<Self> {
        let mut fields = Self::new(connection.driver);
        fields.alias = connection.alias.clone();
        fields.ssh_config = connection.ssh_config.clone();
        let parts = match connection.driver {
            Engine::Sqlite => {
                fields.path = connection.data_source_name.clone();
                return Ok(fields);
            }
            Engine::MySql => dsn::mysql_parts(&connection.data_source_name)?,
            Engine::Postgres => dsn::postgres_parts(&connection.data_source_name)?,
            Engine::Redis => dsn::redis_parts(&connection.data_source_name)?,
        };
        if parts.socket.is_some() {
            anyhow::bail!("Unix socket connections can only be edited in settings.json");
        }
        fields.host = parts.host;
        fields.port = parts
            .port
            .map(|port| port.to_string())
            .unwrap_or(fields.port);
        fields.user = parts.user;
        fields.password_in_settings = parts.password.is_some();
        fields.password = parts.password.unwrap_or_default();
        fields.database = parts.database.unwrap_or_default();
        fields.require_tls = parts.ssl_mode.as_deref().is_some_and(requires_tls);
        fields.ssl_mode = parts.ssl_mode;
        fields.params = parts.params;
        Ok(fields)
    }

    /// The connection to save; its connection string holds the password only with
    /// `include_password` (otherwise the password belongs in the keychain).
    pub fn to_connection(&self, include_password: bool) -> anyhow::Result<Connection> {
        let alias = self.alias.trim();
        if alias.is_empty() {
            anyhow::bail!("Give the connection a name");
        }
        let data_source_name = if self.engine == Engine::Sqlite {
            if self.path.trim().is_empty() {
                anyhow::bail!("Choose the SQLite database file");
            }
            self.path.trim().to_string()
        } else {
            if self.host.trim().is_empty() {
                anyhow::bail!("Enter the host");
            }
            let port = match self.port.trim() {
                "" => None,
                port => Some(
                    port.parse::<u16>()
                        .map_err(|_| anyhow::anyhow!("The port must be a number up to 65535"))?,
                ),
            };
            let parts = dsn::Parts {
                user: self.user.trim().to_string(),
                password: (include_password && !self.password.is_empty())
                    .then(|| self.password.clone()),
                host: self.host.trim().to_string(),
                port,
                socket: None,
                database: Some(self.database.trim().to_string()).filter(|db| !db.is_empty()),
                ssl_mode: (self.engine == Engine::Postgres)
                    .then(|| ssl_mode(self.require_tls, self.ssl_mode.as_deref())),
                params: self.params.clone(),
            };
            match self.engine {
                Engine::MySql => dsn::mysql_dsn(&parts),
                Engine::Postgres => dsn::postgres_dsn(&parts),
                Engine::Redis => dsn::redis_dsn(&parts),
                Engine::Sqlite => unreachable!("handled above"),
            }
        };
        Ok(Connection {
            alias: alias.to_string(),
            driver: self.engine,
            data_source_name,
            ssh_config: self.ssh_config.clone(),
        })
    }
}

fn requires_tls(ssl_mode: &str) -> bool {
    matches!(ssl_mode, "require" | "verify-ca" | "verify-full")
}

/// The sslmode to save: the original one while it agrees with the Require TLS box (so
/// verify-full stays verify-full), else the plain mode the box asks for.
fn ssl_mode(require_tls: bool, original: Option<&str>) -> String {
    match original {
        Some(mode) if requires_tls(mode) == require_tls => mode.to_string(),
        _ if require_tls => "require".to_string(),
        _ => "disable".to_string(),
    }
}

/// Parses `lsp.zsql.settings`. An entry that isn't a valid connection comes back as an error
/// naming its index, so the panel can show it next to the valid ones.
pub fn parse(settings: Option<&serde_json::Value>) -> Vec<Result<Connection, String>> {
    let Some(entries) = settings
        .and_then(|settings| settings.get("connections"))
        .and_then(|connections| connections.as_array())
    else {
        return Vec::new();
    };
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            Connection::deserialize(entry).map_err(|error| format!("connections[{index}]: {error}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_each_engine_and_reports_bad_entries() {
        let settings = json!({
            "connections": [
                { "alias": "notes", "driver": "sqlite3", "dataSourceName": "/tmp/notes.db" },
                { "alias": "shop", "driver": "mysql8", "dataSourceName": "u:p@tcp(127.0.0.1:3306)/shop" },
                { "alias": "app", "driver": "postgresql", "dataSourceName": "postgres://u@localhost/app" },
                { "alias": "cache", "driver": "redis", "dataSourceName": "redis://localhost:6379/0" },
                { "alias": "old", "driver": "oracle", "dataSourceName": "x" },
                { "driver": "sqlite3", "dataSourceName": "/tmp/a.db" },
            ]
        });
        let parsed = parse(Some(&settings));

        let engines: Vec<_> = parsed
            .iter()
            .filter_map(|c| c.as_ref().ok().map(|c| c.driver))
            .collect();
        assert_eq!(
            engines,
            [
                Engine::Sqlite,
                Engine::MySql,
                Engine::Postgres,
                Engine::Redis
            ]
        );
        assert!(
            parsed[4]
                .as_ref()
                .unwrap_err()
                .starts_with("connections[4]: unknown variant `oracle`")
        );
        assert!(
            parsed[5]
                .as_ref()
                .unwrap_err()
                .starts_with("connections[5]: missing field `alias`")
        );
    }

    #[test]
    fn no_settings_means_no_connections() {
        assert!(parse(None).is_empty());
        assert!(parse(Some(&json!({ "lowercaseKeywords": true }))).is_empty());
    }

    #[test]
    fn form_fields_round_trip_without_the_password() {
        let saved = Connection {
            alias: "app".into(),
            driver: Engine::Postgres,
            data_source_name:
                "host=db.local port=5433 user=zsql password=secret dbname=shop sslmode=verify-full"
                    .into(),
            ssh_config: None,
        };
        let fields = ConnectionFields::from_connection(&saved).unwrap();
        assert_eq!(fields.password, "secret");
        assert_eq!(
            (fields.host.as_str(), fields.port.as_str()),
            ("db.local", "5433")
        );
        assert!(fields.require_tls);
        let resaved = fields.to_connection(false).unwrap();
        assert!(!resaved.data_source_name.contains("secret"));
        assert_eq!(
            ConnectionFields::from_connection(&resaved).unwrap(),
            ConnectionFields {
                password: String::new(),
                password_in_settings: false,
                ..fields
            }
        );

        for engine in [Engine::MySql, Engine::Redis] {
            let mut fields = ConnectionFields::new(engine);
            fields.alias = "x".into();
            fields.user = "u".into();
            fields.database = "1".into();
            let connection = fields.to_connection(false).unwrap();
            assert_eq!(
                ConnectionFields::from_connection(&connection).unwrap(),
                fields
            );
        }
    }

    #[test]
    fn form_fields_are_validated() {
        let mut fields = ConnectionFields::new(Engine::MySql);
        assert!(
            fields
                .to_connection(false)
                .unwrap_err()
                .to_string()
                .contains("name")
        );
        fields.alias = "shop".into();
        fields.port = "99999".into();
        assert!(
            fields
                .to_connection(false)
                .unwrap_err()
                .to_string()
                .contains("port")
        );
        let mut sqlite = ConnectionFields::new(Engine::Sqlite);
        sqlite.alias = "notes".into();
        assert!(
            sqlite
                .to_connection(false)
                .unwrap_err()
                .to_string()
                .contains("file")
        );
    }
}
