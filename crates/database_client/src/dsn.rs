//! Connection strings in the formats sqls uses: go-sql-driver's for MySQL, lib/pq's for
//! PostgreSQL and redis:// URLs, split into their parts (for the connection form) and turned
//! into connect options.

use std::str::FromStr as _;

use anyhow::{Context as _, Result, anyhow, bail};
use percent_encoding::percent_decode_str;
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
    /// PostgreSQL's sslmode, exactly as written (verify-full stays verify-full).
    pub ssl_mode: Option<String>,
    /// Every other parameter (go-sql-driver's `?parseTime=true`, lib/pq's `sslrootcert`), kept
    /// so editing a connection doesn't drop it.
    pub params: Vec<(String, String)>,
}

fn decode(text: &str) -> String {
    percent_decode_str(text).decode_utf8_lossy().into_owned()
}

/// `[user[:password]@][protocol[(address)]]/dbname[?param=value&...]`, as in
/// `zsql:pw@tcp(127.0.0.1:3306)/shop` or `root@unix(/tmp/mysql.sock)/`.
pub fn mysql_parts(dsn: &str) -> Result<Parts> {
    // Like go-sql-driver: split at the last '/', then at the last '@' before it, so a password
    // may contain '@' or ':'.
    let slash = dsn
        .rfind('/')
        .ok_or_else(|| anyhow!("expected `/dbname` in the MySQL connection string"))?;
    let (head, tail) = (&dsn[..slash], &dsn[slash + 1..]);
    let (database, query) = tail.split_once('?').unwrap_or((tail, ""));
    let (credentials, address) = match head.rfind('@') {
        Some(at) => (Some(&head[..at]), &head[at + 1..]),
        None => (None, head),
    };

    let mut parts = Parts {
        database: (!database.is_empty()).then(|| database.to_string()),
        params: query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (key.to_string(), value.to_string())
            })
            .collect(),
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

/// Builds go-sql-driver's format, with the password only if `parts` has one (it's kept out
/// when the password lives in the keychain).
pub fn mysql_dsn(parts: &Parts) -> String {
    let user = match (&parts.password, parts.user.is_empty()) {
        (Some(password), _) => format!("{}:{password}@", parts.user),
        (None, false) => format!("{}@", parts.user),
        (None, true) => String::new(),
    };
    let address = match &parts.socket {
        Some(socket) => format!("unix({socket})"),
        None => format!("tcp({}:{})", parts.host, parts.port.unwrap_or(3306)),
    };
    let mut dsn = format!(
        "{user}{address}/{}",
        parts.database.as_deref().unwrap_or_default()
    );
    if !parts.params.is_empty() {
        let params: Vec<String> = parts
            .params
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        dsn = format!("{dsn}?{}", params.join("&"));
    }
    dsn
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

fn is_postgres_url(dsn: &str) -> bool {
    dsn.starts_with("postgres://") || dsn.starts_with("postgresql://")
}

/// Splits lib/pq's `key=value` pairs. A value may be single-quoted, with `\'` and `\\` inside,
/// so it can hold spaces.
fn key_values(dsn: &str) -> Result<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    let mut chars = dsn.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Ok(pairs);
        }
        let mut key = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && !c.is_whitespace()) {
            key.push(c);
        }
        if chars.next() != Some('=') {
            bail!("expected `key=value`, got `{key}`");
        }
        let mut value = String::new();
        if chars.next_if_eq(&'\'').is_some() {
            loop {
                match chars.next() {
                    None => bail!("unclosed ' in the value of `{key}`"),
                    Some('\'') => break,
                    Some('\\') => value.extend(chars.next()),
                    Some(c) => value.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                value.push(c);
            }
        }
        pairs.push((key, value));
    }
}

fn quote_value(value: &str) -> String {
    if !value.is_empty() && !value.contains([' ', '\'', '\\']) {
        return value.to_string();
    }
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// A `postgres://` URL, or lib/pq's `key=value` pairs such as
/// `host=localhost port=5432 user=zsql password=pw dbname=shop sslmode=disable`.
pub fn postgres_parts(dsn: &str) -> Result<Parts> {
    let mut parts = Parts::default();
    if is_postgres_url(dsn) {
        let url = url::Url::parse(dsn)?;
        parts.user = decode(url.username());
        parts.password = url.password().map(decode);
        parts.host = url.host_str().unwrap_or_default().to_string();
        parts.port = url.port();
        let database = decode(url.path().trim_start_matches('/'));
        parts.database = (!database.is_empty()).then_some(database);
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "sslmode" => parts.ssl_mode = Some(value.into_owned()),
                _ => parts.params.push((key.into_owned(), value.into_owned())),
            }
        }
        return Ok(parts);
    }
    for (key, value) in key_values(dsn)? {
        match key.as_str() {
            "host" => parts.host = value,
            "port" => parts.port = Some(value.parse().with_context(|| format!("port `{value}`"))?),
            "user" => parts.user = value,
            "password" => parts.password = Some(value),
            "dbname" => parts.database = Some(value),
            "sslmode" => {
                PgSslMode::from_str(&value)?;
                parts.ssl_mode = Some(value);
            }
            _ => parts.params.push((key, value)),
        }
    }
    Ok(parts)
}

/// Builds lib/pq's `key=value` format, with the password only if `parts` has one.
pub fn postgres_dsn(parts: &Parts) -> String {
    let mut pairs = vec![
        format!("host={}", quote_value(&parts.host)),
        format!("port={}", parts.port.unwrap_or(5432)),
    ];
    if !parts.user.is_empty() {
        pairs.push(format!("user={}", quote_value(&parts.user)));
    }
    if let Some(password) = &parts.password {
        pairs.push(format!("password={}", quote_value(password)));
    }
    if let Some(database) = &parts.database {
        pairs.push(format!("dbname={}", quote_value(database)));
    }
    if let Some(ssl_mode) = &parts.ssl_mode {
        pairs.push(format!("sslmode={ssl_mode}"));
    }
    pairs.extend(
        parts
            .params
            .iter()
            .map(|(key, value)| format!("{key}={}", quote_value(value))),
    );
    pairs.join(" ")
}

pub fn postgres(dsn: &str, password: Option<&str>) -> Result<PgConnectOptions> {
    let mut options = if is_postgres_url(dsn) {
        PgConnectOptions::from_str(dsn)?
    } else {
        let parts = postgres_parts(dsn)?;
        // Without a host, lib/pq (and so sqls) connects to localhost.
        let host = if parts.host.is_empty() {
            "localhost"
        } else {
            &parts.host
        };
        let ssl_mode = match &parts.ssl_mode {
            Some(mode) => PgSslMode::from_str(mode)?,
            None => PgSslMode::Prefer,
        };
        let mut options = PgConnectOptions::new_without_pgpass()
            .host(host)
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
        for (key, value) in &parts.params {
            options = match key.as_str() {
                "sslrootcert" => options.ssl_root_cert(value.as_str()),
                "sslcert" => options.ssl_client_cert(value.as_str()),
                "sslkey" => options.ssl_client_key(value.as_str()),
                // Other lib/pq keys (connect_timeout, fallback_application_name, ...) don't
                // change which database is reached.
                _ => options,
            };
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
        user: decode(url.username()),
        password: url.password().map(decode),
        host: url.host_str().unwrap_or_default().to_string(),
        port: url.port(),
        database: (!database.is_empty()).then(|| database.to_string()),
        ..Parts::default()
    })
}

/// Builds a redis:// URL, with the password only if `parts` has one.
pub fn redis_dsn(parts: &Parts) -> String {
    let encode = |text: &str| {
        percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC).to_string()
    };
    let user = match (&parts.password, parts.user.is_empty()) {
        (Some(password), _) => format!("{}:{}@", encode(&parts.user), encode(password)),
        (None, false) => format!("{}@", encode(&parts.user)),
        (None, true) => String::new(),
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
        let dsn = "zsql:p@ss:w0rd@tcp(db.local:3307)/shop?parseTime=true";
        let parts = mysql_parts(dsn).unwrap();
        assert_eq!(parts.user, "zsql");
        assert_eq!(parts.password.as_deref(), Some("p@ss:w0rd"));
        assert_eq!(
            parts.params,
            [("parseTime".to_string(), "true".to_string())]
        );
        let options = mysql(dsn, None).unwrap();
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

    #[test]
    fn postgres_quoted_values_and_default_host() {
        let parts = postgres_parts(r"user=zsql password='a b\'c\\' dbname='my db'").unwrap();
        assert_eq!(parts.password.as_deref(), Some(r"a b'c\"));
        assert_eq!(parts.database.as_deref(), Some("my db"));
        assert_eq!(
            postgres("user=zsql dbname=shop", None).unwrap().get_host(),
            "localhost"
        );
        assert!(postgres_parts("password='open").is_err());
    }

    #[test]
    fn url_parts_are_decoded() {
        let parts = postgres_parts(
            "postgres://zsql:p%40ss%20w@db.local/my%20db?sslmode=verify-full&sslrootcert=/ca.pem",
        )
        .unwrap();
        assert_eq!(parts.password.as_deref(), Some("p@ss w"));
        assert_eq!(parts.database.as_deref(), Some("my db"));
        assert_eq!(parts.ssl_mode.as_deref(), Some("verify-full"));
        assert_eq!(
            parts.params,
            [("sslrootcert".to_string(), "/ca.pem".to_string())]
        );
        assert_eq!(
            redis_parts("redis://:s%2Fcret@cache:6380/2")
                .unwrap()
                .password
                .as_deref(),
            Some("s/cret")
        );
    }

    /// The form's connection strings read back to the same parts, minus the password.
    #[test]
    fn built_dsns_round_trip() {
        let parts = Parts {
            user: "zsql".into(),
            password: Some("secret".into()),
            host: "db.local".into(),
            port: Some(3307),
            database: Some("my shop".into()),
            ssl_mode: Some("verify-full".into()),
            params: vec![("sslrootcert".into(), "/path with space/ca.pem".into())],
            ..Parts::default()
        };
        let without_password = Parts {
            password: None,
            ..parts.clone()
        };
        assert_eq!(
            postgres_parts(&postgres_dsn(&without_password)).unwrap(),
            without_password
        );
        let mysql_parts_in = Parts {
            database: Some("shop".into()),
            ssl_mode: None,
            params: vec![("parseTime".into(), "true".into())],
            ..without_password.clone()
        };
        assert_eq!(
            mysql_parts(&mysql_dsn(&mysql_parts_in)).unwrap(),
            mysql_parts_in
        );
        let redis_parts_in = Parts {
            database: Some("2".into()),
            ssl_mode: None,
            params: Vec::new(),
            ..without_password.clone()
        };
        assert_eq!(
            redis_parts(&redis_dsn(&redis_parts_in)).unwrap(),
            redis_parts_in
        );
        assert!(!mysql_dsn(&without_password).contains("secret"));
    }

    /// Saving the password in settings instead of the keychain: it reads back unchanged.
    #[test]
    fn built_dsns_keep_a_password_they_are_given() {
        let parts = Parts {
            user: "zsql".into(),
            password: Some("p@ss w'rd:/".into()),
            host: "db.local".into(),
            port: Some(5432),
            database: Some("shop".into()),
            ..Parts::default()
        };
        assert_eq!(
            postgres_parts(&postgres_dsn(&parts)).unwrap().password,
            parts.password
        );
        assert_eq!(
            redis_parts(&redis_dsn(&parts)).unwrap().password,
            parts.password
        );
        let mysql_password = Parts {
            password: Some("p@ss:w0rd".into()),
            ..parts
        };
        assert_eq!(
            mysql_parts(&mysql_dsn(&mysql_password)).unwrap().password,
            mysql_password.password
        );
    }
}
