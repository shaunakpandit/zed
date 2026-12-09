use std::ops::Range;

/// The statement to run for a cursor at `cursor`: the block of lines around it, bounded by blank
/// lines. Running a block rather than the whole file keeps a stray `DELETE` elsewhere from running.
/// Returns an empty range when the cursor is on a blank line.
pub fn block_at(text: &str, cursor: usize) -> Range<usize> {
    let cursor = cursor.min(text.len());
    let mut start = text[..cursor].rfind('\n').map_or(0, |newline| newline + 1);
    let mut end = text[cursor..]
        .find('\n')
        .map_or(text.len(), |newline| cursor + newline);
    if text[start..end].trim().is_empty() {
        return cursor..cursor;
    }
    while start > 0 {
        let previous_start = text[..start - 1]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        if text[previous_start..start - 1].trim().is_empty() {
            break;
        }
        start = previous_start;
    }
    while end < text.len() {
        let next_end = text[end + 1..]
            .find('\n')
            .map_or(text.len(), |newline| end + 1 + newline);
        if text[end + 1..next_end].trim().is_empty() {
            break;
        }
        end = next_end;
    }
    start..end
}

/// Where each statement in `range` starts: the first line of each block of lines, and a line
/// after one that ends with `;`.
pub fn starts(text: &str, range: Range<usize>) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut after_end = true;
    let mut offset = range.start;
    for line in text[range].split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            after_end = true;
        } else {
            if after_end {
                starts.push(offset + line.len() - line.trim_start().len());
            }
            after_end = trimmed.ends_with(';');
        }
        offset += line.len();
    }
    starts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(text: &str, cursor: usize) -> &str {
        &text[block_at(text, cursor)]
    }

    #[test]
    fn picks_the_block_around_the_cursor() {
        let text = "select 1;\n\nselect title\nfrom notes\nwhere id = 2;\n\n  \ndelete from notes;";
        assert_eq!(block(text, 0), "select 1;");
        assert_eq!(block(text, 8), "select 1;");
        let from = text.find("from").unwrap();
        assert_eq!(block(text, from), "select title\nfrom notes\nwhere id = 2;");
        assert_eq!(
            block(text, text.find("select title").unwrap()),
            "select title\nfrom notes\nwhere id = 2;"
        );
        assert_eq!(block(text, text.len()), "delete from notes;");
    }

    #[test]
    fn finds_each_statement_start() {
        let text = "select 1;\nselect 2;\n\n  select 3\n  from t;\nselect 4";
        let lines: Vec<&str> = starts(text, 0..text.len())
            .into_iter()
            .map(|start| text[start..].lines().next().unwrap_or(""))
            .collect();
        assert_eq!(lines, ["select 1;", "select 2;", "select 3", "select 4"]);
        let from = text.find("select 2").unwrap();
        assert_eq!(starts(text, from..text.len()).first(), Some(&from));
    }

    #[test]
    fn blank_line_under_the_cursor_runs_nothing() {
        let text = "select 1;\n\nselect 2;";
        assert!(block_at(text, 10).is_empty());
        assert!(block_at("", 0).is_empty());
    }
}
