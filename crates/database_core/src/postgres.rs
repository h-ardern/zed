use crate::{
    Connection, DataSource, Driver, ExecuteOptions, QueryResult, ResultColumn, Schema, SslMode,
    Value,
    introspection::{CatalogQueries, introspect_catalog},
    returns_rows,
};
use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use futures::TryStreamExt as _;
use sqlx::{
    Column as _, ConnectOptions as _, Connection as _, Either, Executor as _, Row as _,
    Statement as _, TypeInfo as _, ValueRef as _,
    postgres::{PgConnectOptions, PgRow, PgSslMode},
};

const USER_NAMESPACES: &str = "n.nspname NOT IN ('pg_catalog', 'information_schema') \
     AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp\\_%'";

/// Relations shown in the schema tree: tables, partitioned tables, views, materialized views
/// and foreign tables. Partitions are hidden because their parent already lists them.
const SHOWN_RELATIONS: &str = "c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition";

pub(crate) struct PostgresConnection {
    connection: sqlx::PgConnection,
}

impl PostgresConnection {
    pub(crate) async fn connect(source: &DataSource, password: Option<&str>) -> Result<Self> {
        let mut options = PgConnectOptions::new_without_pgpass()
            .host(source.host.as_deref().unwrap_or("localhost"))
            .ssl_mode(match source.ssl_mode {
                SslMode::Disable => PgSslMode::Disable,
                SslMode::Prefer => PgSslMode::Prefer,
                SslMode::Require => PgSslMode::Require,
                SslMode::VerifyFull => PgSslMode::VerifyFull,
            })
            .application_name("Ded");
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
        if source.read_only {
            options = options.options([("default_transaction_read_only", "on")]);
        }
        let connection = options
            .disable_statement_logging()
            .connect()
            .await
            .with_context(|| format!("failed to connect to {}", source.location()))?;
        Ok(Self { connection })
    }
}

#[async_trait]
impl Connection for PostgresConnection {
    fn driver(&self) -> Driver {
        Driver::Postgres
    }

    async fn execute(&mut self, sql: &str, options: ExecuteOptions) -> Result<QueryResult> {
        let mut result = QueryResult::default();
        let mut columns = None;
        {
            // A plain string runs through the simple query protocol, so every value arrives
            // in Postgres's own text form whatever its type.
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
                // (some utility commands) simply show no columns.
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
                "SELECT n.nspname::text FROM pg_namespace n WHERE {USER_NAMESPACES} \
                 ORDER BY n.nspname"
            ),
            tables: format!(
                "SELECT n.nspname::text, c.relname::text, c.relkind IN ('v', 'm') \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE {SHOWN_RELATIONS} AND {USER_NAMESPACES} \
                 ORDER BY n.nspname, c.relname"
            ),
            columns: format!(
                "SELECT n.nspname::text, c.relname::text, a.attname::text, \
                 format_type(a.atttypid, a.atttypmod), NOT a.attnotnull, \
                 COALESCE(a.attnum = ANY(pk.conkey), false), pg_get_expr(d.adbin, d.adrelid) \
                 FROM pg_attribute a \
                 JOIN pg_class c ON c.oid = a.attrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 LEFT JOIN pg_constraint pk ON pk.conrelid = c.oid AND pk.contype = 'p' \
                 WHERE a.attnum > 0 AND NOT a.attisdropped \
                 AND {SHOWN_RELATIONS} AND {USER_NAMESPACES} \
                 ORDER BY n.nspname, c.relname, a.attnum"
            ),
            indexes: format!(
                "SELECT n.nspname::text, c.relname::text, i.relname::text, ix.indisunique, \
                 a.attname::text \
                 FROM pg_index ix \
                 JOIN pg_class i ON i.oid = ix.indexrelid \
                 JOIN pg_class c ON c.oid = ix.indrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 CROSS JOIN LATERAL unnest(ix.indkey::int2[]) WITH ORDINALITY AS k(attnum, position) \
                 LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum \
                 WHERE {SHOWN_RELATIONS} AND {USER_NAMESPACES} \
                 ORDER BY n.nspname, c.relname, i.relname, k.position"
            ),
            foreign_keys: format!(
                "SELECT n.nspname::text, c.relname::text, con.conname::text, a.attname::text, \
                 rn.nspname::text, rc.relname::text, ra.attname::text \
                 FROM pg_constraint con \
                 JOIN pg_class c ON c.oid = con.conrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_class rc ON rc.oid = con.confrelid \
                 JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
                 CROSS JOIN LATERAL unnest(con.conkey, con.confkey) \
                     WITH ORDINALITY AS k(attnum, referenced_attnum, position) \
                 JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum \
                 JOIN pg_attribute ra \
                     ON ra.attrelid = con.confrelid AND ra.attnum = k.referenced_attnum \
                 WHERE con.contype = 'f' AND {USER_NAMESPACES} \
                 ORDER BY n.nspname, c.relname, con.conname, k.position"
            ),
        };
        introspect_catalog(self, &queries).await
    }

    async fn close(self: Box<Self>) -> Result<()> {
        self.connection.close().await?;
        Ok(())
    }
}

fn result_columns(row: &PgRow) -> Vec<ResultColumn> {
    row.columns()
        .iter()
        .map(|column| ResultColumn {
            name: column.name().to_string(),
            type_name: column.type_info().name().to_string(),
        })
        .collect()
}

fn row_values(row: &PgRow) -> Result<Vec<Value>> {
    (0..row.len())
        .map(|index| {
            let raw = row.try_get_raw(index)?;
            if raw.is_null() {
                return Ok(Value::Null);
            }
            let type_name = raw.type_info().name().to_string();
            let text = raw.as_str().map_err(|error| anyhow!(error))?;
            Ok(text_value(&type_name, text))
        })
        .collect()
}

fn text_value(type_name: &str, text: &str) -> Value {
    match type_name {
        "BOOL" => Value::Bool(text == "t"),
        "INT2" | "INT4" | "INT8" | "OID" => text
            .parse()
            .map_or_else(|_| Value::Other(text.to_string()), Value::Int),
        "FLOAT4" | "FLOAT8" => text
            .parse()
            .map_or_else(|_| Value::Other(text.to_string()), Value::Float),
        "JSON" | "JSONB" => {
            serde_json::from_str(text).map_or_else(|_| Value::Text(text.to_string()), Value::Json)
        }
        "DATE" | "TIME" | "TIMETZ" | "TIMESTAMP" | "TIMESTAMPTZ" => {
            Value::DateTime(text.to_string())
        }
        "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" | "CHAR" | "UUID" => Value::Text(text.to_string()),
        _ => Value::Other(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_text_value() {
        assert_eq!(text_value("BOOL", "t"), Value::Bool(true));
        assert_eq!(text_value("INT8", "-42"), Value::Int(-42));
        assert_eq!(text_value("FLOAT8", "1.5"), Value::Float(1.5));
        assert_eq!(
            text_value("JSONB", r#"{"a": 1}"#),
            Value::Json(serde_json::json!({ "a": 1 }))
        );
        assert_eq!(
            text_value("NUMERIC", "12.30"),
            Value::Other("12.30".to_string())
        );
        assert_eq!(text_value("TEXT", "hi"), Value::Text("hi".to_string()));
    }
}
