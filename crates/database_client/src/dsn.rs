//! Connection strings in the formats sqls uses: go-sql-driver's for MySQL and lib/pq's for
//! PostgreSQL, turned into sqlx connect options.

use std::str::FromStr as _;

use anyhow::{Context as _, Result, anyhow, bail};
use sqlx::{
    mysql::MySqlConnectOptions,
    postgres::{PgConnectOptions, PgSslMode},
};

/// `[user[:password]@][protocol[(address)]]/dbname[?param=value&...]`, as in
/// `zsql:pw@tcp(127.0.0.1:3306)/shop` or `root@unix(/tmp/mysql.sock)/`.
pub fn mysql(dsn: &str) -> Result<MySqlConnectOptions> {
    // Like go-sql-driver: split at the last '/', then at the last '@' before it, so a password
    // may contain '@' or ':'.
    let slash = dsn
        .rfind('/')
        .ok_or_else(|| anyhow!("expected `/dbname` in the MySQL connection string"))?;
    let (head, database) = (&dsn[..slash], &dsn[slash + 1..]);
    let database = database.split('?').next().unwrap_or_default();
    let (credentials, address) = match head.rfind('@') {
        Some(at) => (Some(&head[..at]), &head[at + 1..]),
        None => (None, head),
    };

    let mut options = MySqlConnectOptions::new();
    if let Some(credentials) = credentials {
        let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
        options = options.username(user).password(password);
    }
    if !address.is_empty() {
        let (protocol, endpoint) = match address.split_once('(') {
            Some((protocol, endpoint)) => (
                protocol,
                endpoint
                    .strip_suffix(')')
                    .ok_or_else(|| anyhow!("unclosed `(` in `{address}`"))?,
            ),
            None => (address, ""),
        };
        match protocol {
            "tcp" | "" => {
                if !endpoint.is_empty() {
                    let (host, port) = endpoint.rsplit_once(':').unwrap_or((endpoint, "3306"));
                    options = options
                        .host(host)
                        .port(port.parse().with_context(|| format!("port `{port}`"))?);
                }
            }
            "unix" => options = options.socket(endpoint),
            other => bail!("unsupported MySQL protocol `{other}`"),
        }
    }
    if !database.is_empty() {
        options = options.database(database);
    }
    Ok(options)
}

/// A `postgres://` URL, or lib/pq's `key=value` pairs such as
/// `host=localhost port=5432 user=zsql password=pw dbname=shop sslmode=disable`.
pub fn postgres(dsn: &str) -> Result<PgConnectOptions> {
    if dsn.starts_with("postgres://") || dsn.starts_with("postgresql://") {
        return Ok(PgConnectOptions::from_str(dsn)?);
    }
    let mut options = PgConnectOptions::new_without_pgpass();
    for pair in dsn.split_whitespace() {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| anyhow!("expected `key=value`, got `{pair}`"))?;
        let value = value.trim_matches('\'');
        options = match key {
            "host" => options.host(value),
            "port" => options.port(value.parse().with_context(|| format!("port `{value}`"))?),
            "user" => options.username(value),
            "password" => options.password(value),
            "dbname" => options.database(value),
            "sslmode" => options.ssl_mode(PgSslMode::from_str(value)?),
            // Other lib/pq keys (connect_timeout, fallback_application_name, ...) don't change
            // which database is reached.
            _ => options,
        };
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_dsns() {
        let options = mysql("zsql:p@ss:w0rd@tcp(db.local:3307)/shop?parseTime=true").unwrap();
        assert_eq!(options.get_host(), "db.local");
        assert_eq!(options.get_port(), 3307);
        assert_eq!(options.get_username(), "zsql");
        assert_eq!(options.get_database(), Some("shop"));

        let options = mysql("root@unix(/tmp/mysql.sock)/").unwrap();
        assert_eq!(
            options.get_socket().unwrap().to_str(),
            Some("/tmp/mysql.sock")
        );
        assert_eq!(options.get_database(), None);

        let options = mysql("u@tcp(localhost)/db").unwrap();
        assert_eq!(options.get_port(), 3306);

        assert!(mysql("u@tcp(localhost:3306)").is_err());
        assert!(mysql("u@udp(localhost)/db").is_err());
    }

    #[test]
    fn postgres_dsns() {
        let options = postgres("postgres://zsql:pw@localhost:5433/shop?sslmode=disable").unwrap();
        assert_eq!(options.get_port(), 5433);
        assert_eq!(options.get_database(), Some("shop"));

        let options =
            postgres("host=db.local port=5434 user=zsql password='pw' dbname=shop sslmode=require")
                .unwrap();
        assert_eq!(options.get_host(), "db.local");
        assert_eq!(options.get_port(), 5434);
        assert_eq!(options.get_username(), "zsql");
        assert_eq!(options.get_database(), Some("shop"));
        assert!(matches!(options.get_ssl_mode(), PgSslMode::Require));

        assert!(postgres("host=localhost port=abc").is_err());
        assert!(postgres("nonsense").is_err());
    }
}
