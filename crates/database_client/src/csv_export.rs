use crate::driver::ResultSet;

/// The result as CSV (RFC 4180): a header row of column names, then the rows; NULL is empty.
pub fn to_csv(set: &ResultSet) -> String {
    let mut csv = String::new();
    let mut line = |fields: &mut dyn Iterator<Item = Option<&str>>| {
        for (index, field) in fields.enumerate() {
            if index > 0 {
                csv.push(',');
            }
            let field = field.unwrap_or_default();
            if field.contains([',', '"', '\n', '\r']) {
                csv.push('"');
                csv.push_str(&field.replace('"', "\"\""));
                csv.push('"');
            } else {
                csv.push_str(field);
            }
        }
        csv.push_str("\r\n");
    };
    line(&mut set.columns.iter().map(|column| Some(column.name.as_ref())));
    for row in &set.rows {
        line(&mut row.iter().map(|cell| cell.as_deref()));
    }
    csv
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Column;

    #[test]
    fn writes_a_header_and_quotes_only_what_needs_it() {
        let column = |name: &str| Column {
            name: name.to_string().into(),
            type_name: "TEXT".into(),
        };
        let set = ResultSet {
            columns: vec![column("id"), column("note, with comma")],
            rows: vec![
                vec![Some("1".into()), Some("say \"hi\"\nbye".into())],
                vec![Some("2".into()), None],
            ],
            truncated: false,
        };
        assert_eq!(
            to_csv(&set),
            "id,\"note, with comma\"\r\n1,\"say \"\"hi\"\"\nbye\"\r\n2,\r\n"
        );
    }
}
