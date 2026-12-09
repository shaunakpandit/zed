//! Connection strings in the formats sqls uses: go-sql-driver's for MySQL, lib/pq's for
//! PostgreSQL and redis:// URLs, split into their parts (for the connection form) and turned
//! into connect options.

use std::str::FromStr as _;

use anyhow::{Context as _, Result, anyhow, bail};
use sqlx::{
    mysql::MySqlConnectOptions,
    postgres::{PgConnectOptions, PgSslMode},
};

/// What a connection string says, as the connection form edits it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parts {
    pub user: String,
    pub password: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    /// A MySQL unix socket path, used instead of host and port.
    pub socket: Option<String>,
    pub database: Option<String>,
    /// PostgreSQL's `sslmode=require` (or stricter).
    pub require_tls: bool,
}

/// `[user[:password]@][protocol[(address)]]/dbname[?param=value&...]`, as in
/// `zsql:pw@tcp(127.0.0.1:3306)/shop` or `root@unix(/tmp/mysql.sock)/`.
pub fn mysql_parts(dsn: &str) -> Result<Parts> {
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

    let mut parts = Parts {
        database: (!database.is_empty()).then(|| database.to_string()),
        ..Parts::default()
    };
    if let Some(credentials) = credentials {
        let (user, password) = match credentials.split_once(':') {
            Some((user, password)) => (user, Some(password.to_string())),
            None => (credentials, None),
        };
        parts.user = user.to_string();
        parts.password = password;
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
                    let (host, port) = match endpoint.rsplit_once(':') {
                        Some((host, port)) => (
                            host,
                            Some(port.parse().with_context(|| format!("port `{port}`"))?),
                        ),
                        None => (endpoint, None),
                    };
                    parts.host = host.to_string();
                    parts.port = port;
                }
            }
            "unix" => parts.socket = Some(endpoint.to_string()),
            other => bail!("unsupported MySQL protocol `{other}`"),
        }
    }
    Ok(parts)
}

/// Builds go-sql-driver's format, without the password (that lives in the keychain).
pub fn mysql_dsn(parts: &Parts) -> String {
    let user = if parts.user.is_empty() {
        String::new()
    } else {
        format!("{}@", parts.user)
    };
    let address = match &parts.socket {
        Some(socket) => format!("unix({socket})"),
        None => format!("tcp({}:{})", parts.host, parts.port.unwrap_or(3306)),
    };
    format!(
        "{user}{address}/{}",
        parts.database.as_deref().unwrap_or_default()
    )
}

pub fn mysql(dsn: &str, password: Option<&str>) -> Result<MySqlConnectOptions> {
    let parts = mysql_parts(dsn)?;
    let mut options = MySqlConnectOptions::new();
    if !parts.user.is_empty() {
        options = options.username(&parts.user);
    }
    if let Some(password) = password.or(parts.password.as_deref()) {
        options = options.password(password);
    }
    match &parts.socket {
        Some(socket) => options = options.socket(socket),
        None if !parts.host.is_empty() => {
            options = options.host(&parts.host).port(parts.port.unwrap_or(3306));
        }
        None => {}
    }
    if let Some(database) = &parts.database {
        options = options.database(database);
    }
    Ok(options)
}

/// A `postgres://` URL, or lib/pq's `key=value` pairs such as
/// `host=localhost port=5432 user=zsql password=pw dbname=shop sslmode=disable`.
pub fn postgres_parts(dsn: &str) -> Result<Parts> {
    let mut parts = Parts::default();
    if dsn.starts_with("postgres://") || dsn.starts_with("postgresql://") {
        let url = url::Url::parse(dsn)?;
        parts.user = url.username().to_string();
        parts.password = url.password().map(str::to_string);
        parts.host = url.host_str().unwrap_or_default().to_string();
        parts.port = url.port();
        let database = url.path().trim_start_matches('/');
        parts.database = (!database.is_empty()).then(|| database.to_string());
        parts.require_tls = url
            .query_pairs()
            .any(|(key, value)| key == "sslmode" && requires_tls(value.as_ref()));
        return Ok(parts);
    }
    for pair in dsn.split_whitespace() {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| anyhow!("expected `key=value`, got `{pair}`"))?;
        let value = value.trim_matches('\'').to_string();
        match key {
            "host" => parts.host = value,
            "port" => parts.port = Some(value.parse().with_context(|| format!("port `{value}`"))?),
            "user" => parts.user = value,
            "password" => parts.password = Some(value),
            "dbname" => parts.database = Some(value),
            "sslmode" => {
                PgSslMode::from_str(&value)?;
                parts.require_tls = requires_tls(&value);
            }
            // Other lib/pq keys (connect_timeout, fallback_application_name, ...) don't change
            // which database is reached.
            _ => {}
        }
    }
    Ok(parts)
}

fn requires_tls(ssl_mode: &str) -> bool {
    matches!(ssl_mode, "require" | "verify-ca" | "verify-full")
}

/// Builds lib/pq's `key=value` format, without the password.
pub fn postgres_dsn(parts: &Parts) -> String {
    let mut pairs = vec![
        format!("host={}", parts.host),
        format!("port={}", parts.port.unwrap_or(5432)),
    ];
    if !parts.user.is_empty() {
        pairs.push(format!("user={}", parts.user));
    }
    if let Some(database) = &parts.database {
        pairs.push(format!("dbname={database}"));
    }
    // lib/pq (sqls) defaults to requiring TLS, so say so either way.
    pairs.push(format!(
        "sslmode={}",
        if parts.require_tls {
            "require"
        } else {
            "disable"
        }
    ));
    pairs.join(" ")
}

pub fn postgres(dsn: &str, password: Option<&str>) -> Result<PgConnectOptions> {
    let mut options = if dsn.starts_with("postgres://") || dsn.starts_with("postgresql://") {
        PgConnectOptions::from_str(dsn)?
    } else {
        let parts = postgres_parts(dsn)?;
        // Kept as written (verify-full stays verify-full); without one, sqlx's default: prefer TLS.
        let ssl_mode = dsn
            .split_whitespace()
            .find_map(|pair| pair.strip_prefix("sslmode="))
            .map(|mode| PgSslMode::from_str(mode.trim_matches('\'')))
            .transpose()?
            .unwrap_or(PgSslMode::Prefer);
        let mut options = PgConnectOptions::new_without_pgpass()
            .host(&parts.host)
            .port(parts.port.unwrap_or(5432))
            .ssl_mode(ssl_mode);
        if !parts.user.is_empty() {
            options = options.username(&parts.user);
        }
        if let Some(password) = &parts.password {
            options = options.password(password);
        }
        if let Some(database) = &parts.database {
            options = options.database(database);
        }
        options
    };
    if let Some(password) = password {
        options = options.password(password);
    }
    Ok(options)
}

/// `redis://[user[:password]@]host[:port][/db]`.
pub fn redis_parts(dsn: &str) -> Result<Parts> {
    let url = url::Url::parse(dsn)?;
    if url.scheme() != "redis" {
        bail!("expected a redis:// URL, got `{dsn}`");
    }
    let database = url.path().trim_start_matches('/');
    Ok(Parts {
        user: url.username().to_string(),
        password: url.password().map(str::to_string),
        host: url.host_str().unwrap_or_default().to_string(),
        port: url.port(),
        socket: None,
        database: (!database.is_empty()).then(|| database.to_string()),
        require_tls: false,
    })
}

/// Builds a redis:// URL, without the password.
pub fn redis_dsn(parts: &Parts) -> String {
    let user = if parts.user.is_empty() {
        String::new()
    } else {
        format!("{}@", parts.user)
    };
    format!(
        "redis://{user}{}:{}/{}",
        parts.host,
        parts.port.unwrap_or(6379),
        parts.database.as_deref().unwrap_or("0")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_dsns() {
        let parts = mysql_parts("zsql:p@ss:w0rd@tcp(db.local:3307)/shop?parseTime=true").unwrap();
        assert_eq!(parts.user, "zsql");
        assert_eq!(parts.password.as_deref(), Some("p@ss:w0rd"));
        let options = mysql(
            "zsql:p@ss:w0rd@tcp(db.local:3307)/shop?parseTime=true",
            None,
        )
        .unwrap();
        assert_eq!(options.get_host(), "db.local");
        assert_eq!(options.get_port(), 3307);
        assert_eq!(options.get_username(), "zsql");
        assert_eq!(options.get_database(), Some("shop"));

        let options = mysql("root@unix(/tmp/mysql.sock)/", None).unwrap();
        assert_eq!(
            options.get_socket().unwrap().to_str(),
            Some("/tmp/mysql.sock")
        );
        assert_eq!(options.get_database(), None);

        let options = mysql("u@tcp(localhost)/db", None).unwrap();
        assert_eq!(options.get_port(), 3306);

        assert!(mysql("u@tcp(localhost:3306)", None).is_err());
        assert!(mysql("u@udp(localhost)/db", None).is_err());
    }

    #[test]
    fn postgres_dsns() {
        let options = postgres(
            "postgres://zsql:pw@localhost:5433/shop?sslmode=disable",
            None,
        )
        .unwrap();
        assert_eq!(options.get_port(), 5433);
        assert_eq!(options.get_database(), Some("shop"));

        let dsn = "host=db.local port=5434 user=zsql password='pw' dbname=shop sslmode=require";
        let options = postgres(dsn, None).unwrap();
        assert_eq!(options.get_host(), "db.local");
        assert_eq!(options.get_port(), 5434);
        assert_eq!(options.get_username(), "zsql");
        assert_eq!(options.get_database(), Some("shop"));
        assert!(matches!(options.get_ssl_mode(), PgSslMode::Require));
        assert_eq!(postgres_parts(dsn).unwrap().password.as_deref(), Some("pw"));

        assert!(postgres("host=localhost port=abc", None).is_err());
        assert!(postgres("nonsense", None).is_err());
    }

    /// The form's connection strings read back to the same parts, minus the password.
    #[test]
    fn built_dsns_round_trip() {
        let parts = Parts {
            user: "zsql".into(),
            password: Some("secret".into()),
            host: "db.local".into(),
            port: Some(3307),
            database: Some("shop".into()),
            require_tls: true,
            ..Parts::default()
        };
        let without_password = Parts {
            password: None,
            ..parts.clone()
        };
        assert_eq!(
            mysql_parts(&mysql_dsn(&parts)).unwrap(),
            Parts {
                require_tls: false,
                ..without_password.clone()
            }
        );
        assert_eq!(
            postgres_parts(&postgres_dsn(&parts)).unwrap(),
            without_password
        );
        assert_eq!(
            redis_parts(&redis_dsn(&parts)).unwrap(),
            Parts {
                require_tls: false,
                ..without_password
            }
        );
        assert!(!mysql_dsn(&parts).contains("secret"));
    }
}
