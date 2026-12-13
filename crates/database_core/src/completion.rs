use crate::{Driver, Namespace, Schema, Table, TableKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    Keyword,
    Namespace,
    Table,
    View,
    Column,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionCandidate {
    pub label: String,
    pub insert_text: String,
    pub kind: CompletionKind,
    pub detail: Option<String>,
}

const KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "AND",
    "AS",
    "ASC",
    "AVG",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "COALESCE",
    "COLUMN",
    "COMMIT",
    "COUNT",
    "CREATE",
    "CROSS",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXISTS",
    "EXPLAIN",
    "FOREIGN",
    "FROM",
    "FULL",
    "GROUP",
    "HAVING",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MAX",
    "MIN",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "REFERENCES",
    "RIGHT",
    "ROLLBACK",
    "SELECT",
    "SET",
    "SUM",
    "TABLE",
    "THEN",
    "TRUNCATE",
    "UNION",
    "UPDATE",
    "USING",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WITH",
];

/// Words that end a table reference instead of naming its alias.
const CLAUSE_WORDS: &[&str] = &[
    "cross",
    "except",
    "fetch",
    "for",
    "from",
    "full",
    "group",
    "having",
    "inner",
    "intersect",
    "join",
    "lateral",
    "left",
    "limit",
    "natural",
    "offset",
    "on",
    "order",
    "outer",
    "returning",
    "right",
    "select",
    "set",
    "union",
    "using",
    "values",
    "where",
    "window",
    "with",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableReference {
    pub namespace: Option<String>,
    pub table: String,
    pub alias: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    QuotedIdentifier(String),
    Dot,
    Comma,
    OpenParen,
    Other,
}

impl Token {
    fn identifier(&self) -> Option<&str> {
        match self {
            Token::Word(word) | Token::QuotedIdentifier(word) => Some(word),
            _ => None,
        }
    }

    fn is_word(&self, keyword: &str) -> bool {
        matches!(self, Token::Word(word) if word.eq_ignore_ascii_case(keyword))
    }
}

fn is_identifier_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '$'
}

fn tokenize(text: &str) -> Vec<Token> {
    let characters = text.chars().collect::<Vec<_>>();
    let mut tokens = Vec::new();
    let mut index = 0;
    let closing_quote = |character: char| match character {
        '"' => Some('"'),
        '`' => Some('`'),
        '[' => Some(']'),
        _ => None,
    };
    while let Some(&character) = characters.get(index) {
        let next = characters.get(index + 1).copied();
        if character.is_whitespace() {
            index += 1;
        } else if character == '-' && next == Some('-') {
            while characters.get(index).is_some_and(|&c| c != '\n') {
                index += 1;
            }
        } else if character == '/' && next == Some('*') {
            index += 2;
            while index < characters.len()
                && !(characters[index] == '*' && characters.get(index + 1) == Some(&'/'))
            {
                index += 1;
            }
            index += 2;
        } else if character == '\'' {
            index += 1;
            while let Some(&c) = characters.get(index) {
                index += 1;
                if c == '\'' {
                    if characters.get(index) == Some(&'\'') {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            tokens.push(Token::Other);
        } else if let Some(close) = closing_quote(character) {
            let start = index + 1;
            index = start;
            while characters.get(index).is_some_and(|&c| c != close) {
                index += 1;
            }
            let name = characters[start..index.min(characters.len())]
                .iter()
                .collect();
            tokens.push(Token::QuotedIdentifier(name));
            index += 1;
        } else if is_identifier_character(character) {
            let start = index;
            while characters
                .get(index)
                .is_some_and(|&c| is_identifier_character(c))
            {
                index += 1;
            }
            tokens.push(Token::Word(characters[start..index].iter().collect()));
        } else {
            tokens.push(match character {
                '.' => Token::Dot,
                ',' => Token::Comma,
                '(' => Token::OpenParen,
                _ => Token::Other,
            });
            index += 1;
        }
    }
    tokens
}

/// The tables a statement reads or writes, with their aliases.
pub fn table_references(statement: &str) -> Vec<TableReference> {
    let tokens = tokenize(statement);
    let mut references = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        index += 1;
        let allows_list = token.is_word("from");
        if !(allows_list
            || token.is_word("join")
            || token.is_word("update")
            || token.is_word("into"))
        {
            continue;
        }
        loop {
            let mut parts = Vec::new();
            while let Some(part) = tokens.get(index).and_then(Token::identifier) {
                parts.push(part.to_string());
                index += 1;
                if tokens.get(index) == Some(&Token::Dot) {
                    index += 1;
                } else {
                    break;
                }
            }
            let Some(table) = parts.pop() else {
                break;
            };
            let namespace = parts.pop();
            if tokens.get(index).is_some_and(|token| token.is_word("as")) {
                index += 1;
            }
            let alias = match tokens.get(index) {
                Some(Token::Word(word))
                    if !CLAUSE_WORDS.contains(&word.to_ascii_lowercase().as_str()) =>
                {
                    index += 1;
                    Some(word.clone())
                }
                Some(Token::QuotedIdentifier(word)) => {
                    index += 1;
                    Some(word.clone())
                }
                _ => None,
            };
            references.push(TableReference {
                namespace,
                table,
                alias,
            });
            if allows_list && tokens.get(index) == Some(&Token::Comma) {
                index += 1;
            } else {
                break;
            }
        }
    }
    references
}

/// Byte offset where the identifier being typed at `cursor` starts.
pub fn completion_word_start(text: &str, cursor: usize) -> usize {
    let Some(before) = text.get(..cursor) else {
        return cursor;
    };
    before
        .char_indices()
        .rev()
        .take_while(|(_, character)| is_identifier_character(*character))
        .last()
        .map_or(cursor, |(index, _)| index)
}

/// The `a.b.` chain written right before `word_start`, without its quotes.
fn qualifier_before(text: &str, word_start: usize) -> Vec<String> {
    let Some(before) = text.get(..word_start) else {
        return Vec::new();
    };
    if !before.ends_with('.') {
        return Vec::new();
    }
    let tail_start = before
        .char_indices()
        .rev()
        .find(|(_, character)| character.is_whitespace() || matches!(character, ',' | '(' | '='))
        .map_or(0, |(index, character)| index + character.len_utf8());
    let mut parts = tokenize(&before[tail_start..])
        .iter()
        .filter_map(|token| token.identifier().map(str::to_string))
        .collect::<Vec<_>>();
    if parts.len() > 2 {
        parts.drain(..parts.len() - 2);
    }
    parts
}

fn find_namespace<'a>(schema: &'a Schema, name: &str) -> Option<&'a Namespace> {
    schema
        .namespaces
        .iter()
        .find(|namespace| namespace.name.eq_ignore_ascii_case(name))
}

fn find_table<'a>(schema: &'a Schema, namespace: Option<&str>, name: &str) -> Option<&'a Table> {
    match namespace {
        Some(namespace) => find_namespace(schema, namespace)?
            .tables
            .iter()
            .find(|table| table.name.eq_ignore_ascii_case(name)),
        None => schema
            .tables()
            .map(|(_, table)| table)
            .find(|table| table.name.eq_ignore_ascii_case(name)),
    }
}

/// Quotes names that would otherwise change meaning, such as mixed case in Postgres.
fn identifier_text(driver: Driver, name: &str) -> String {
    let mut characters = name.chars();
    let is_plain = characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_');
    let case_safe = driver != Driver::Postgres || !name.chars().any(|c| c.is_ascii_uppercase());
    let is_keyword = KEYWORDS
        .iter()
        .any(|keyword| keyword.eq_ignore_ascii_case(name));
    if is_plain && case_safe && !is_keyword {
        name.to_string()
    } else {
        driver.quote_identifier(name)
    }
}

fn column_candidates(driver: Driver, table: &Table, candidates: &mut Vec<CompletionCandidate>) {
    for column in &table.columns {
        candidates.push(CompletionCandidate {
            label: column.name.clone(),
            insert_text: identifier_text(driver, &column.name),
            kind: CompletionKind::Column,
            detail: Some(format!(
                "{} · {}",
                column.type_name.to_lowercase(),
                table.name
            )),
        });
    }
}

fn table_candidates(
    driver: Driver,
    namespace: &Namespace,
    candidates: &mut Vec<CompletionCandidate>,
) {
    for table in &namespace.tables {
        candidates.push(CompletionCandidate {
            label: table.name.clone(),
            insert_text: identifier_text(driver, &table.name),
            kind: match table.kind {
                TableKind::Table => CompletionKind::Table,
                TableKind::View => CompletionKind::View,
            },
            detail: Some(namespace.name.clone()),
        });
    }
}

/// Suggestions for the identifier being typed at `cursor` (a byte offset into `statement`).
/// The editor filters them by the typed prefix.
pub fn completion_candidates(
    driver: Driver,
    schema: Option<&Schema>,
    statement: &str,
    cursor: usize,
) -> Vec<CompletionCandidate> {
    let word_start = completion_word_start(statement, cursor);
    let prefix = statement.get(word_start..cursor).unwrap_or_default();
    let qualifier = qualifier_before(statement, word_start);
    let references = table_references(statement);
    let mut candidates = Vec::new();

    if !qualifier.is_empty() {
        let Some(schema) = schema else {
            return candidates;
        };
        match qualifier.as_slice() {
            [name] => {
                let referenced = references.iter().find(|reference| {
                    reference
                        .alias
                        .as_deref()
                        .unwrap_or(&reference.table)
                        .eq_ignore_ascii_case(name)
                });
                let table = match referenced {
                    Some(reference) => {
                        find_table(schema, reference.namespace.as_deref(), &reference.table)
                    }
                    None => find_table(schema, None, name),
                };
                if let Some(table) = table {
                    column_candidates(driver, table, &mut candidates);
                }
                if let Some(namespace) = find_namespace(schema, name) {
                    table_candidates(driver, namespace, &mut candidates);
                }
            }
            [namespace, table] => {
                if let Some(table) = find_table(schema, Some(namespace), table) {
                    column_candidates(driver, table, &mut candidates);
                }
            }
            _ => {}
        }
        return candidates;
    }

    let lowercase_keywords =
        !prefix.is_empty() && !prefix.chars().any(|character| character.is_uppercase());
    candidates.extend(KEYWORDS.iter().map(|keyword| {
        let text = if lowercase_keywords {
            keyword.to_lowercase()
        } else {
            keyword.to_string()
        };
        CompletionCandidate {
            label: text.clone(),
            insert_text: text,
            kind: CompletionKind::Keyword,
            detail: None,
        }
    }));

    let Some(schema) = schema else {
        return candidates;
    };
    for reference in &references {
        if let Some(table) = find_table(schema, reference.namespace.as_deref(), &reference.table) {
            column_candidates(driver, table, &mut candidates);
        }
    }
    for namespace in &schema.namespaces {
        table_candidates(driver, namespace, &mut candidates);
        candidates.push(CompletionCandidate {
            label: namespace.name.clone(),
            insert_text: identifier_text(driver, &namespace.name),
            kind: CompletionKind::Namespace,
            detail: Some("schema".to_string()),
        });
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TableColumn;
    use pretty_assertions::assert_eq;

    fn schema() -> Schema {
        let column = |name: &str| TableColumn {
            name: name.to_string(),
            type_name: "INT".to_string(),
            nullable: true,
            primary_key: false,
            default: None,
        };
        let table = |name: &str, columns: &[&str]| Table {
            name: name.to_string(),
            kind: TableKind::Table,
            columns: columns.iter().map(|name| column(name)).collect(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
        };
        Schema {
            namespaces: vec![Namespace {
                name: "shop".to_string(),
                tables: vec![
                    table("orders", &["id", "customer_id"]),
                    table("Customers", &["id", "name"]),
                ],
            }],
        }
    }

    fn labels(candidates: &[CompletionCandidate], kind: CompletionKind) -> Vec<&str> {
        candidates
            .iter()
            .filter(|candidate| candidate.kind == kind)
            .map(|candidate| candidate.label.as_str())
            .collect()
    }

    #[test]
    fn test_table_references() {
        assert_eq!(
            table_references(
                "SELECT * FROM shop.orders o JOIN \"Customers\" AS c ON c.id = o.customer_id, items WHERE 1"
            ),
            vec![
                TableReference {
                    namespace: Some("shop".to_string()),
                    table: "orders".to_string(),
                    alias: Some("o".to_string()),
                },
                TableReference {
                    namespace: None,
                    table: "Customers".to_string(),
                    alias: Some("c".to_string()),
                },
            ]
        );
        assert_eq!(
            table_references("update t set a = 1"),
            vec![TableReference {
                namespace: None,
                table: "t".to_string(),
                alias: None,
            }]
        );
        assert_eq!(table_references("select 'from x' -- from y"), Vec::new());
    }

    #[test]
    fn test_alias_columns() {
        let statement = "SELECT o. FROM shop.orders o";
        let cursor = statement.find(". ").expect("dot") + 1;
        let candidates =
            completion_candidates(Driver::Postgres, Some(&schema()), statement, cursor);
        assert_eq!(
            labels(&candidates, CompletionKind::Column),
            vec!["id", "customer_id"]
        );
        assert!(labels(&candidates, CompletionKind::Keyword).is_empty());
    }

    #[test]
    fn test_namespace_tables_and_quoting() {
        let statement = "select * from shop.";
        let candidates = completion_candidates(
            Driver::Postgres,
            Some(&schema()),
            statement,
            statement.len(),
        );
        let customers = candidates
            .iter()
            .find(|candidate| candidate.label == "Customers")
            .expect("customers table");
        assert_eq!(customers.insert_text, "\"Customers\"");
    }

    #[test]
    fn test_unqualified_candidates() {
        let statement = "select na from shop.\"Customers\"";
        let cursor = "select na".len();
        let candidates = completion_candidates(Driver::Sqlite, Some(&schema()), statement, cursor);
        assert!(labels(&candidates, CompletionKind::Keyword).contains(&"select"));
        assert_eq!(
            labels(&candidates, CompletionKind::Column),
            vec!["id", "name"]
        );
        assert_eq!(
            labels(&candidates, CompletionKind::Table),
            vec!["orders", "Customers"]
        );
        assert_eq!(labels(&candidates, CompletionKind::Namespace), vec!["shop"]);
    }

    #[test]
    fn test_completion_word_start() {
        assert_eq!(completion_word_start("select ab", 9), 7);
        assert_eq!(completion_word_start("o.", 2), 2);
    }
}
