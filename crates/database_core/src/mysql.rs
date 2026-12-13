use crate::{
    Connection, DataSource, Driver, ExecuteOptions, QueryResult, ResultColumn, Schema, SslMode,
    Value,
    introspection::{CatalogQueries, introspect_catalog},
    returns_rows,
};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::TryStreamExt as _;
use sqlx::{
    Column as _, ConnectOptions as _, Connection as _, Either, Executor as _, Row as _,
    Statement as _, TypeInfo as _, ValueRef as _,
    mysql::{MySqlConnectOptions, MySqlRow, MySqlSslMode},
};

const SYSTEM_SCHEMAS: &str = "('mysql', 'information_schema', 'performance_schema', 'sys')";

pub(crate) struct MysqlConnection {
    connection: sqlx::MySqlConnection,
    /// Limits the schema tree to the configured database; otherwise every non-system schema
    /// the user can see is shown.
    has_database: bool,
}

impl MysqlConnection {
    pub(crate) async fn connect(source: &DataSource, password: Option<&str>) -> Result<Self> {
        let mut options = MySqlConnectOptions::new()
            .host(source.host.as_deref().unwrap_or("localhost"))
            .ssl_mode(match source.ssl_mode {
                SslMode::Disable => MySqlSslMode::Disabled,
                SslMode::Prefer => MySqlSslMode::Preferred,
                SslMode::Require => MySqlSslMode::Required,
                SslMode::VerifyFull => MySqlSslMode::VerifyIdentity,
            });
        if let Some(port) = source.port_or_default() {
            options = options.port(port);
        }
        if let Some(user) = &source.user {
            options = options.username(user);
        }
        if let Some(password) = password {
            options = options.password(password);
        }
        if let Some(database) = &source.database {
            options = options.database(database);
        }
        let mut connection = options
            .disable_statement_logging()
            .connect()
            .await
            .with_context(|| format!("failed to connect to {}", source.location()))?;
        if source.read_only {
            (&mut connection)
                .execute("SET SESSION TRANSACTION READ ONLY")
                .await
                .context("failed to make the session read-only")?;
        }
        Ok(Self {
            connection,
            has_database: source.database.is_some(),
        })
    }

    fn schema_filter(&self, column: &str) -> String {
        if self.has_database {
            format!("{column} = DATABASE()")
        } else {
            format!("{column} NOT IN {SYSTEM_SCHEMAS}")
        }
    }
}

#[async_trait]
impl Connection for MysqlConnection {
    fn driver(&self) -> Driver {
        Driver::Mysql
    }

    async fn execute(&mut self, sql: &str, options: ExecuteOptions) -> Result<QueryResult> {
        let mut result = QueryResult::default();
        let mut columns = None;
        {
            // A plain string runs through the text protocol, so every value arrives as text.
            let mut stream = (&mut self.connection).fetch_many(sql);
            while let Some(item) = stream.try_next().await? {
                match item {
                    Either::Left(done) => result.rows_affected += done.rows_affected(),
                    Either::Right(row) => {
                        if columns.is_none() {
                            columns = Some(result_columns(&row));
                        }
                        if options
                            .max_rows
                            .is_some_and(|max_rows| result.rows.len() >= max_rows)
                        {
                            result.truncated = true;
                            break;
                        }
                        result.rows.push(row_values(&row)?);
                    }
                }
            }
        }
        result.columns = match columns {
            Some(columns) => columns,
            None if returns_rows(sql) => {
                // An empty result set carries no column metadata through this API, so ask
                // the server to describe the statement. Statements that cannot be prepared
                // (some SHOW commands) simply show no columns.
                match (&mut self.connection).prepare(sql).await {
                    Ok(statement) => statement
                        .columns()
                        .iter()
                        .map(|column| ResultColumn {
                            name: column.name().to_string(),
                            type_name: column.type_info().name().to_string(),
                        })
                        .collect(),
                    Err(_) => Vec::new(),
                }
            }
            None => Vec::new(),
        };
        Ok(result)
    }

    async fn introspect(&mut self) -> Result<Schema> {
        let queries = CatalogQueries {
            namespaces: format!(
                "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE {} \
                 ORDER BY SCHEMA_NAME",
                self.schema_filter("SCHEMA_NAME")
            ),
            tables: format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE LIKE '%VIEW' \
                 FROM information_schema.TABLES WHERE {} \
                 ORDER BY TABLE_SCHEMA, TABLE_NAME",
                self.schema_filter("TABLE_SCHEMA")
            ),
            columns: format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, \
                 IS_NULLABLE = 'YES', COLUMN_KEY = 'PRI', COLUMN_DEFAULT \
                 FROM information_schema.COLUMNS WHERE {} \
                 ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION",
                self.schema_filter("TABLE_SCHEMA")
            ),
            indexes: format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, INDEX_NAME, NON_UNIQUE = 0, COLUMN_NAME \
                 FROM information_schema.STATISTICS WHERE {} \
                 ORDER BY TABLE_SCHEMA, TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX",
                self.schema_filter("TABLE_SCHEMA")
            ),
            foreign_keys: format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, COLUMN_NAME, \
                 REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
                 FROM information_schema.KEY_COLUMN_USAGE \
                 WHERE REFERENCED_TABLE_NAME IS NOT NULL AND {} \
                 ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION",
                self.schema_filter("TABLE_SCHEMA")
            ),
        };
        introspect_catalog(self, &queries).await
    }

    async fn close(self: Box<Self>) -> Result<()> {
        self.connection.close().await?;
        Ok(())
    }
}

fn result_columns(row: &MySqlRow) -> Vec<ResultColumn> {
    row.columns()
        .iter()
        .map(|column| ResultColumn {
            name: column.name().to_string(),
            type_name: column.type_info().name().to_string(),
        })
        .collect()
}

fn row_values(row: &MySqlRow) -> Result<Vec<Value>> {
    (0..row.len())
        .map(|index| {
            let raw = row.try_get_raw(index)?;
            if raw.is_null() {
                return Ok(Value::Null);
            }
            let type_name = raw.type_info().name().to_string();
            let bytes: Vec<u8> = row.try_get_unchecked(index)?;
            Ok(bytes_value(&type_name, bytes))
        })
        .collect()
}

fn bytes_value(type_name: &str, bytes: Vec<u8>) -> Value {
    if is_binary_type(type_name) {
        return Value::Bytes(bytes);
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => return Value::Bytes(error.into_bytes()),
    };
    match type_name {
        "BOOLEAN" => Value::Bool(text != "0"),
        "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" | "TINYINT UNSIGNED"
        | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED" | "INT UNSIGNED" | "BIGINT UNSIGNED"
        | "YEAR" => text.parse().map_or(Value::Other(text), Value::Int),
        "FLOAT" | "DOUBLE" => text.parse().map_or(Value::Other(text), Value::Float),
        "JSON" => serde_json::from_str(&text).map_or(Value::Text(text), Value::Json),
        "DATE" | "TIME" | "DATETIME" | "TIMESTAMP" => Value::DateTime(text),
        "DECIMAL" => Value::Other(text),
        _ => Value::Text(text),
    }
}

fn is_binary_type(type_name: &str) -> bool {
    matches!(
        type_name,
        "BINARY"
            | "VARBINARY"
            | "TINYBLOB"
            | "BLOB"
            | "MEDIUMBLOB"
            | "LONGBLOB"
            | "BIT"
            | "GEOMETRY"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_bytes_value() {
        assert_eq!(bytes_value("BIGINT", b"-7".to_vec()), Value::Int(-7));
        assert_eq!(
            bytes_value("BIGINT UNSIGNED", b"18446744073709551615".to_vec()),
            Value::Other("18446744073709551615".to_string())
        );
        assert_eq!(bytes_value("BOOLEAN", b"1".to_vec()), Value::Bool(true));
        assert_eq!(bytes_value("BLOB", vec![0, 1]), Value::Bytes(vec![0, 1]));
        assert_eq!(
            bytes_value("VARCHAR", vec![0xff, 0xfe]),
            Value::Bytes(vec![0xff, 0xfe])
        );
        assert_eq!(
            bytes_value("DATETIME", b"2026-01-02 03:04:05".to_vec()),
            Value::DateTime("2026-01-02 03:04:05".to_string())
        );
    }
}
