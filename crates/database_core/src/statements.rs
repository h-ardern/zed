use std::ops::Range;

/// Splits SQL text into statements on top-level semicolons.
///
/// Returned ranges are byte offsets into `text`. They exclude the terminating `;`, surrounding
/// whitespace and leading or trailing comments. Semicolons inside string literals, quoted
/// identifiers, comments and Postgres dollar-quoted bodies do not split.
pub fn split_statements(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut statements = Vec::new();
    let mut content: Option<Range<usize>> = None;
    let mut index = 0;

    while index < bytes.len() {
        let next = bytes.get(index + 1).copied();
        let token_end = match bytes[index] {
            b'-' if next == Some(b'-') => {
                index = find_from(bytes, index, b"\n").unwrap_or(bytes.len());
                continue;
            }
            b'/' if next == Some(b'*') => {
                index = find_from(bytes, index + 2, b"*/")
                    .map(|end| end + 2)
                    .unwrap_or(bytes.len());
                continue;
            }
            b';' => {
                statements.extend(content.take());
                index += 1;
                continue;
            }
            byte if byte.is_ascii_whitespace() => {
                index += 1;
                continue;
            }
            quote @ (b'\'' | b'"' | b'`') => skip_quoted(bytes, index, quote),
            b'$' => match dollar_quote_tag(bytes, index) {
                Some(tag) => find_from(bytes, index + tag.len(), tag)
                    .map(|end| end + tag.len())
                    .unwrap_or(bytes.len()),
                None => index + 1,
            },
            _ => index + 1,
        };
        match &mut content {
            Some(range) => range.end = token_end,
            None => content = Some(index..token_end),
        }
        index = token_end;
    }
    statements.extend(content);
    statements
}

/// Returns the statement the cursor at `offset` belongs to: the one containing it, otherwise
/// the closest one before it, otherwise the first one after it.
pub fn statement_at(text: &str, offset: usize) -> Option<Range<usize>> {
    let statements = split_statements(text);
    statements
        .iter()
        .find(|range| range.start <= offset && offset <= range.end)
        .or_else(|| statements.iter().rev().find(|range| range.end <= offset))
        .or_else(|| statements.first())
        .cloned()
}

/// Whether a statement is expected to produce a result set, judged by its first keyword.
pub fn returns_rows(statement: &str) -> bool {
    let first_word: String = statement
        .trim_start()
        .chars()
        .take_while(|character| character.is_ascii_alphabetic())
        .collect();
    matches!(
        first_word.to_ascii_lowercase().as_str(),
        "select"
            | "with"
            | "values"
            | "table"
            | "pragma"
            | "explain"
            | "show"
            | "describe"
            | "desc"
    )
}

/// Whether re-running `statement` is safe because it only reads data. Used before
/// re-executing a query to fetch more rows. Errs on the side of `false`.
pub fn is_read_only_query(statement: &str) -> bool {
    let words = statement
        .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .filter(|word| !word.is_empty())
        .map(|word| word.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let Some(first) = words.first() else {
        return false;
    };
    let writes = |word: &String| {
        matches!(
            word.as_str(),
            "insert"
                | "update"
                | "delete"
                | "merge"
                | "into"
                | "create"
                | "drop"
                | "alter"
                | "truncate"
                | "call"
                | "exec"
                | "execute"
                | "analyze"
                | "nextval"
                | "setval"
        )
    };
    match first.as_str() {
        "select" | "with" | "values" | "table" | "show" | "describe" | "desc" | "explain" => {
            !words.iter().any(writes)
        }
        "pragma" => !statement.contains('='),
        _ => false,
    }
}

fn find_from(bytes: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(start..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|position| start + position)
}

/// Returns the offset just past the closing quote. A doubled quote is an escaped quote.
fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

/// Recognizes a Postgres dollar-quote opener such as `$$` or `$body$`. Positional parameters
/// like `$1` are not tags because a tag cannot start with a digit.
fn dollar_quote_tag(bytes: &[u8], start: usize) -> Option<&[u8]> {
    if start > 0 {
        let previous = bytes[start - 1];
        if previous.is_ascii_alphanumeric() || previous == b'_' {
            return None;
        }
    }
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'$' {
            return bytes.get(start..=index);
        }
        let valid = byte == b'_'
            || byte.is_ascii_alphabetic()
            || (index > start + 1 && byte.is_ascii_digit());
        if !valid {
            return None;
        }
        index += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn split(text: &str) -> Vec<&str> {
        split_statements(text)
            .into_iter()
            .map(|range| &text[range])
            .collect()
    }

    #[test]
    fn test_split_simple() {
        assert_eq!(
            split("select 1;\n  select 2 ;select 3"),
            vec!["select 1", "select 2", "select 3"]
        );
        assert_eq!(split(" ; ;\n"), Vec::<&str>::new());
    }

    #[test]
    fn test_split_ignores_semicolons_in_strings_and_comments() {
        assert_eq!(
            split("select 'a;b', \"c;d\", `e;f`; -- x;y\nselect 'it''s;';"),
            vec!["select 'a;b', \"c;d\", `e;f`", "select 'it''s;'"]
        );
        assert_eq!(
            split("/* lead; */ select 1 /* mid; */ + 2; -- only a comment;"),
            vec!["select 1 /* mid; */ + 2"]
        );
    }

    #[test]
    fn test_split_dollar_quotes() {
        let text =
            "create function f() returns int as $body$ select 1; $body$ language sql; select $1;";
        assert_eq!(
            split(text),
            vec![
                "create function f() returns int as $body$ select 1; $body$ language sql",
                "select $1",
            ]
        );
        assert_eq!(
            split("select $$a;b$$; select 2"),
            vec!["select $$a;b$$", "select 2"]
        );
    }

    #[test]
    fn test_split_handles_multibyte_text() {
        assert_eq!(
            split("select 'héllo;'; select 'ü'"),
            vec!["select 'héllo;'", "select 'ü'"]
        );
    }

    #[test]
    fn test_statement_at() {
        let text = "select 1;\n\nselect 2;\n";
        let at = |offset| statement_at(text, offset).map(|range| &text[range]);
        assert_eq!(at(0), Some("select 1"));
        assert_eq!(at(8), Some("select 1"));
        assert_eq!(at(10), Some("select 1"));
        assert_eq!(at(12), Some("select 2"));
        assert_eq!(at(text.len()), Some("select 2"));
        assert_eq!(statement_at("  ", 0), None);
    }

    #[test]
    fn test_is_read_only_query() {
        assert!(is_read_only_query("select * from users where id = 1"));
        assert!(is_read_only_query("WITH t AS (SELECT 1) SELECT * FROM t"));
        assert!(is_read_only_query("pragma table_info(users)"));
        assert!(!is_read_only_query("pragma journal_mode = wal"));
        assert!(!is_read_only_query("select * into backup from users"));
        assert!(!is_read_only_query(
            "with moved as (delete from a returning *) select * from moved"
        ));
        assert!(!is_read_only_query("insert into t values (1) returning id"));
        assert!(!is_read_only_query("explain analyze select 1"));
    }

    #[test]
    fn test_returns_rows() {
        assert!(returns_rows("  SELECT 1"));
        assert!(returns_rows("with x as (select 1) select * from x"));
        assert!(!returns_rows("insert into t values (1)"));
        assert!(!returns_rows("create table t (id int)"));
    }
}
