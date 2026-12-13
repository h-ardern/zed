use crate::{Driver, Value};
use std::fmt::Write as _;

/// A value typed into the grid. Text is sent as a string literal and the server converts it to
/// the column's type, which every supported database does for literals.
pub type CellInput = Option<String>;

pub fn qualified_table_name(driver: Driver, namespace: &str, table: &str) -> String {
    format!(
        "{}.{}",
        driver.quote_identifier(namespace),
        driver.quote_identifier(table)
    )
}

pub fn string_literal(driver: Driver, text: &str) -> String {
    match driver {
        // MySQL treats backslashes in strings as escapes unless NO_BACKSLASH_ESCAPES is set.
        Driver::Mysql => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''")),
        // Without the N prefix SQL Server converts the text to the database's code page.
        Driver::SqlServer => format!("N'{}'", text.replace('\'', "''")),
        Driver::Postgres | Driver::Sqlite => format!("'{}'", text.replace('\'', "''")),
    }
}

pub fn value_literal(driver: Driver, value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Bool(value) => {
            let (true_literal, false_literal) = match driver {
                Driver::Postgres | Driver::Mysql => ("TRUE", "FALSE"),
                Driver::Sqlite | Driver::SqlServer => ("1", "0"),
            };
            String::from(if *value { true_literal } else { false_literal })
        }
        Value::Int(value) => value.to_string(),
        Value::Float(value) if value.is_finite() => format!("{value:?}"),
        Value::Float(value) => string_literal(driver, &value.to_string()),
        Value::Text(text) | Value::DateTime(text) | Value::Other(text) => {
            string_literal(driver, text)
        }
        Value::Json(value) => string_literal(driver, &value.to_string()),
        Value::Bytes(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                write!(hex, "{byte:02x}").ok();
            }
            match driver {
                Driver::Postgres => format!("'\\x{hex}'::bytea"),
                Driver::Mysql | Driver::Sqlite => format!("X'{hex}'"),
                Driver::SqlServer => format!("0x{hex}"),
            }
        }
    }
}

pub fn input_literal(driver: Driver, input: &CellInput) -> String {
    match input {
        Some(text) => string_literal(driver, text),
        None => "NULL".to_string(),
    }
}

/// `WHERE` clause matching one row by its primary key values as they were read.
fn key_condition(driver: Driver, key: &[(String, Value)]) -> String {
    key.iter()
        .map(|(column, value)| {
            let column = driver.quote_identifier(column);
            if value.is_null() {
                format!("{column} IS NULL")
            } else {
                format!("{column} = {}", value_literal(driver, value))
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

pub fn update_statement(
    driver: Driver,
    table: &str,
    changes: &[(String, CellInput)],
    key: &[(String, Value)],
) -> String {
    let assignments = changes
        .iter()
        .map(|(column, input)| {
            format!(
                "{} = {}",
                driver.quote_identifier(column),
                input_literal(driver, input)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "UPDATE {table} SET {assignments} WHERE {}",
        key_condition(driver, key)
    )
}

pub fn delete_statement(driver: Driver, table: &str, key: &[(String, Value)]) -> String {
    format!("DELETE FROM {table} WHERE {}", key_condition(driver, key))
}

/// Columns left out of `values` get their defaults.
pub fn insert_statement(driver: Driver, table: &str, values: &[(String, CellInput)]) -> String {
    if values.is_empty() {
        return match driver {
            Driver::Mysql => format!("INSERT INTO {table} () VALUES ()"),
            Driver::Postgres | Driver::Sqlite | Driver::SqlServer => {
                format!("INSERT INTO {table} DEFAULT VALUES")
            }
        };
    }
    let columns = values
        .iter()
        .map(|(column, _)| driver.quote_identifier(column))
        .collect::<Vec<_>>()
        .join(", ");
    let literals = values
        .iter()
        .map(|(_, input)| input_literal(driver, input))
        .collect::<Vec<_>>()
        .join(", ");
    format!("INSERT INTO {table} ({columns}) VALUES ({literals})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_string_literal_escaping() {
        assert_eq!(string_literal(Driver::Postgres, "it's"), "'it''s'");
        assert_eq!(string_literal(Driver::Mysql, r"a\'b"), r"'a\\''b'");
        assert_eq!(string_literal(Driver::SqlServer, "é"), "N'é'");
    }

    #[test]
    fn test_value_literal() {
        assert_eq!(value_literal(Driver::Postgres, &Value::Bool(true)), "TRUE");
        assert_eq!(value_literal(Driver::SqlServer, &Value::Bool(true)), "1");
        assert_eq!(value_literal(Driver::Sqlite, &Value::Float(1.5)), "1.5");
        assert_eq!(
            value_literal(Driver::Postgres, &Value::Bytes(vec![1, 171])),
            r"'\x01ab'::bytea"
        );
        assert_eq!(
            value_literal(Driver::SqlServer, &Value::Bytes(vec![1, 171])),
            "0x01ab"
        );
    }

    #[test]
    fn test_statements() {
        let table = qualified_table_name(Driver::Postgres, "shop", "orders");
        let key = vec![
            ("id".to_string(), Value::Int(7)),
            ("part".to_string(), Value::Null),
        ];
        assert_eq!(
            update_statement(
                Driver::Postgres,
                &table,
                &[
                    ("status".to_string(), Some("paid".to_string())),
                    ("note".to_string(), None),
                ],
                &key,
            ),
            r#"UPDATE "shop"."orders" SET "status" = 'paid', "note" = NULL WHERE "id" = 7 AND "part" IS NULL"#
        );
        assert_eq!(
            delete_statement(Driver::Postgres, &table, &key[..1]),
            r#"DELETE FROM "shop"."orders" WHERE "id" = 7"#
        );
        assert_eq!(
            insert_statement(
                Driver::Mysql,
                "`shop`.`orders`",
                &[("status".to_string(), Some("new".to_string()))]
            ),
            "INSERT INTO `shop`.`orders` (`status`) VALUES ('new')"
        );
        assert_eq!(
            insert_statement(Driver::Mysql, "`t`", &[]),
            "INSERT INTO `t` () VALUES ()"
        );
        assert_eq!(
            insert_statement(Driver::SqlServer, "[t]", &[]),
            "INSERT INTO [t] DEFAULT VALUES"
        );
    }
}
