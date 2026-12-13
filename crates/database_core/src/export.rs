use crate::{Driver, ResultColumn, Value, editing::value_literal};
use std::fmt::Write as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
    SqlInserts,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 3] = [
        ExportFormat::Csv,
        ExportFormat::Json,
        ExportFormat::SqlInserts,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            ExportFormat::Csv => "CSV",
            ExportFormat::Json => "JSON",
            ExportFormat::SqlInserts => "SQL INSERT Statements",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Json => "json",
            ExportFormat::SqlInserts => "sql",
        }
    }
}

/// Renders rows in `format`. `table` is the already-quoted table name used by SQL inserts.
pub fn export(
    format: ExportFormat,
    driver: Driver,
    table: &str,
    columns: &[ResultColumn],
    rows: &[Vec<Value>],
) -> String {
    match format {
        ExportFormat::Csv => to_csv(columns, rows),
        ExportFormat::Json => to_json(columns, rows),
        ExportFormat::SqlInserts => to_sql_inserts(driver, table, columns, rows),
    }
}

fn to_csv(columns: &[ResultColumn], rows: &[Vec<Value>]) -> String {
    let mut output = String::new();
    let header = columns
        .iter()
        .map(|column| csv_field(&column.name))
        .collect::<Vec<_>>()
        .join(",");
    output.push_str(&header);
    output.push_str("\r\n");
    for row in rows {
        let line = row
            .iter()
            .map(|value| match value {
                Value::Null => String::new(),
                value => csv_field(&value.to_string()),
            })
            .collect::<Vec<_>>()
            .join(",");
        output.push_str(&line);
        output.push_str("\r\n");
    }
    output
}

fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// Written by hand rather than through a map so column order and duplicate names survive.
fn to_json(columns: &[ResultColumn], rows: &[Vec<Value>]) -> String {
    let keys = columns
        .iter()
        .map(|column| serde_json::Value::String(column.name.clone()).to_string())
        .collect::<Vec<_>>();
    let mut output = String::from("[");
    for (row_index, row) in rows.iter().enumerate() {
        output.push_str(if row_index == 0 { "\n  {" } else { ",\n  {" });
        for (column_index, (key, value)) in keys.iter().zip(row).enumerate() {
            if column_index > 0 {
                output.push_str(", ");
            }
            write!(output, "{key}: {}", json_value(value)).ok();
        }
        output.push('}');
    }
    output.push_str(if rows.is_empty() { "]\n" } else { "\n]\n" });
    output
}

fn json_value(value: &Value) -> serde_json::Value {
    match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(value) => serde_json::Value::Bool(*value),
        Value::Int(value) => serde_json::Value::from(*value),
        Value::Float(value) => serde_json::Number::from_f64(*value)
            .map_or_else(|| value.to_string().into(), serde_json::Value::Number),
        Value::Json(value) => value.clone(),
        Value::Text(text) | Value::DateTime(text) | Value::Other(text) => {
            serde_json::Value::String(text.clone())
        }
        Value::Bytes(_) => serde_json::Value::String(value.to_string()),
    }
}

fn to_sql_inserts(
    driver: Driver,
    table: &str,
    columns: &[ResultColumn],
    rows: &[Vec<Value>],
) -> String {
    let column_list = columns
        .iter()
        .map(|column| driver.quote_identifier(&column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let mut output = String::new();
    for row in rows {
        let values = row
            .iter()
            .map(|value| value_literal(driver, value))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            output,
            "INSERT INTO {table} ({column_list}) VALUES ({values});"
        )
        .ok();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn columns() -> Vec<ResultColumn> {
        ["id", "name"]
            .into_iter()
            .map(|name| ResultColumn {
                name: name.to_string(),
                type_name: String::new(),
            })
            .collect()
    }

    fn rows() -> Vec<Vec<Value>> {
        vec![
            vec![Value::Int(1), Value::Text("a, \"b\"".to_string())],
            vec![Value::Int(2), Value::Null],
        ]
    }

    #[test]
    fn test_csv() {
        assert_eq!(
            export(ExportFormat::Csv, Driver::Sqlite, "t", &columns(), &rows()),
            "id,name\r\n1,\"a, \"\"b\"\"\"\r\n2,\r\n"
        );
    }

    #[test]
    fn test_json() {
        let json = export(ExportFormat::Json, Driver::Sqlite, "t", &columns(), &rows());
        assert_eq!(
            json,
            "[\n  {\"id\": 1, \"name\": \"a, \\\"b\\\"\"},\n  {\"id\": 2, \"name\": null}\n]\n"
        );
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(parsed[1]["id"], serde_json::json!(2));
        assert_eq!(
            export(ExportFormat::Json, Driver::Sqlite, "t", &columns(), &[]),
            "[]\n"
        );
    }

    #[test]
    fn test_sql_inserts() {
        assert_eq!(
            export(
                ExportFormat::SqlInserts,
                Driver::Postgres,
                "\"t\"",
                &columns(),
                &rows()
            ),
            "INSERT INTO \"t\" (\"id\", \"name\") VALUES (1, 'a, \"b\"');\n\
             INSERT INTO \"t\" (\"id\", \"name\") VALUES (2, NULL);\n"
        );
    }
}
