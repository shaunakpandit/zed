//! Redis commands typed one per line, redis-cli style, and their replies as result grids.

use anyhow::{Result, bail};
use gpui::SharedString;
use redis::Value;

use crate::driver::{Column, ResultSet};

/// Splits a line the way redis-cli does: whitespace between arguments, with single or double
/// quotes around an argument that contains spaces. Double quotes understand `\"`, `\\`, `\n`,
/// `\r` and `\t`.
pub fn split_command(line: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let Some(&first) = chars.peek() else { break };
        let mut arg = String::new();
        if first == '"' || first == '\'' {
            chars.next();
            loop {
                match chars.next() {
                    None => bail!("unclosed {first} in `{line}`"),
                    Some(c) if c == first => break,
                    Some('\\') if first == '"' => match chars.next() {
                        Some('n') => arg.push('\n'),
                        Some('r') => arg.push('\r'),
                        Some('t') => arg.push('\t'),
                        Some(other) => arg.push(other),
                        None => bail!("unclosed \" in `{line}`"),
                    },
                    Some(c) => arg.push(c),
                }
            }
            if chars.peek().is_some_and(|c| !c.is_whitespace()) {
                bail!("expected a space after the closing {first} in `{line}`");
            }
        } else {
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                arg.push(c);
            }
        }
        args.push(arg);
    }
    Ok(args)
}

/// The lines of a block that are commands: not blank, not `#` or `--` comments.
pub fn command_lines(block: &str) -> impl Iterator<Item = &str> {
    block
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("--"))
}

/// Lays out a reply as a grid, by what the command returns: SCAN-family replies show their items
/// (the next cursor goes in the column's type), and commands that reply with pairs get two columns.
pub fn reply_grid(args: &[String], reply: Value) -> ResultSet {
    let command = args
        .first()
        .map(|name| name.to_ascii_uppercase())
        .unwrap_or_default();
    let with_scores = args
        .iter()
        .any(|arg| arg.eq_ignore_ascii_case("WITHSCORES"));
    let pair_columns = match command.as_str() {
        "HGETALL" | "HSCAN" => Some(("field", "value")),
        "ZSCAN" => Some(("member", "score")),
        "ZRANGE" | "ZREVRANGE" | "ZRANGEBYSCORE" | "ZREVRANGEBYSCORE" if with_scores => {
            Some(("member", "score"))
        }
        "CONFIG" => Some(("parameter", "value")),
        _ => None,
    };
    let (items, cursor) = match (command.ends_with("SCAN"), reply) {
        (true, Value::Array(mut parts)) if parts.len() == 2 => {
            let items = parts.pop().unwrap_or(Value::Nil);
            (items, parts.pop().and_then(|cursor| cell(&cursor)))
        }
        (_, reply) => (reply, None),
    };
    let type_name: SharedString = cursor
        .map(|cursor| format!("next cursor {cursor}").into())
        .unwrap_or_default();

    let grid = |names: &[&str], rows: Vec<Vec<Option<SharedString>>>| ResultSet {
        columns: names
            .iter()
            .map(|name| Column {
                name: (*name).into(),
                type_name: type_name.clone(),
            })
            .collect(),
        rows,
        truncated: false,
    };
    match items {
        Value::Map(pairs) => {
            let (key, value) = pair_columns.unwrap_or(("key", "value"));
            grid(
                &[key, value],
                pairs.iter().map(|(k, v)| vec![cell(k), cell(v)]).collect(),
            )
        }
        Value::Array(values) | Value::Set(values) => match pair_columns {
            Some((key, value)) => grid(
                &[key, value],
                values
                    .chunks(2)
                    // An odd count (CONFIG HELP, HSCAN ... NOVALUES) leaves a last item alone;
                    // the grid needs every row as wide as its columns.
                    .map(|pair| vec![pair.first().and_then(cell), pair.get(1).and_then(cell)])
                    .collect(),
            ),
            None => grid(
                &["value"],
                values.iter().map(|value| vec![cell(value)]).collect(),
            ),
        },
        reply => grid(&["value"], vec![vec![cell(&reply)]]),
    }
}

/// One value as text; `None` is a nil reply, shown as NULL.
fn cell(value: &Value) -> Option<SharedString> {
    let text = match value {
        Value::Nil => return None,
        Value::Int(number) => number.to_string(),
        Value::Double(number) => number.to_string(),
        Value::Boolean(value) => value.to_string(),
        Value::Okay => "OK".to_string(),
        Value::SimpleString(text) | Value::VerbatimString { text, .. } => text.clone(),
        Value::BulkString(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => text.to_string(),
            Err(_) => format!("<{} bytes>", bytes.len()),
        },
        Value::Array(values) | Value::Set(values) | Value::Push { data: values, .. } => {
            let items: Vec<String> = values
                .iter()
                .map(|value| cell(value).map_or("nil".into(), |text| text.to_string()))
                .collect();
            format!("[{}]", items.join(", "))
        }
        Value::ServerError(error) => format!("{error:?}"),
        other => format!("{other:?}"),
    };
    Some(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        split_command(line).unwrap()
    }

    #[test]
    fn splits_like_redis_cli() {
        assert_eq!(
            args("  SET  greeting  hello "),
            ["SET", "greeting", "hello"]
        );
        assert_eq!(
            args(r#"SET "a key" 'single quoted' "line\nbreak \"q\"""#),
            ["SET", "a key", "single quoted", "line\nbreak \"q\""]
        );
        assert!(args("").is_empty());
        assert!(split_command("GET \"open").is_err());
        assert!(split_command("GET \"a\"b").is_err());
    }

    #[test]
    fn skips_blank_and_comment_lines() {
        let lines: Vec<_> = command_lines("# setup\nSET a 1\n\n-- read\nGET a\n").collect();
        assert_eq!(lines, ["SET a 1", "GET a"]);
    }

    fn texts(set: &ResultSet) -> Vec<Vec<Option<&str>>> {
        set.rows
            .iter()
            .map(|row| row.iter().map(|cell| cell.as_deref()).collect())
            .collect()
    }

    #[test]
    fn lays_out_replies_by_command() {
        let bulk = |text: &str| Value::BulkString(text.as_bytes().to_vec());

        let set = reply_grid(&args("GET missing"), Value::Nil);
        assert_eq!(texts(&set), [[None]]);

        let set = reply_grid(
            &args("hgetall user:1"),
            Value::Array(vec![bulk("name"), bulk("Ada"), bulk("age"), Value::Int(36)]),
        );
        assert_eq!(
            set.columns
                .iter()
                .map(|c| c.name.as_ref())
                .collect::<Vec<_>>(),
            ["field", "value"]
        );
        assert_eq!(
            texts(&set),
            [[Some("name"), Some("Ada")], [Some("age"), Some("36")]]
        );

        let set = reply_grid(
            &args("SCAN 0 MATCH user:*"),
            Value::Array(vec![
                bulk("17"),
                Value::Array(vec![bulk("user:1"), bulk("user:2")]),
            ]),
        );
        assert_eq!(texts(&set), [[Some("user:1")], [Some("user:2")]]);
        assert_eq!(set.columns[0].type_name.as_ref(), "next cursor 17");

        let set = reply_grid(
            &args("LRANGE l 0 -1"),
            Value::Array(vec![bulk("a"), Value::BulkString(vec![0xff, 0xfe])]),
        );
        assert_eq!(texts(&set), [[Some("a")], [Some("<2 bytes>")]]);

        let set = reply_grid(&args("SET a 1"), Value::Okay);
        assert_eq!(texts(&set), [[Some("OK")]]);
    }

    #[test]
    fn odd_pair_replies_fill_every_row() {
        let bulk = |text: &str| Value::BulkString(text.as_bytes().to_vec());
        let set = reply_grid(
            &args("CONFIG HELP"),
            Value::Array(vec![bulk("a"), bulk("b"), bulk("c")]),
        );
        assert!(set.rows.iter().all(|row| row.len() == set.columns.len()));
        assert_eq!(texts(&set), [[Some("a"), Some("b")], [Some("c"), None]]);
    }
}
