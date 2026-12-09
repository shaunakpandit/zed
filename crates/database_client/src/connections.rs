use serde::Deserialize;

/// A saved connection. The list lives in `lsp.zsql.settings.connections` in sqls' format, so this
/// panel and the zsql extension's completion (sqls) read the same connections.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub alias: String,
    pub driver: Engine,
    pub data_source_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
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
}
