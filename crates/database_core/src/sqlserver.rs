use crate::{
    Connection, DataSource, Driver, ExecuteOptions, QueryResult, ResultColumn, Schema, SslMode,
    Value,
    introspection::{CatalogQueries, introspect_catalog},
    is_read_only_query,
};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::TryStreamExt as _;
use std::fmt;
use tiberius::{
    AuthMethod, Client, ColumnData, Config, EncryptionLevel, FromSql, QueryItem, Row,
    time::chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime},
};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt as _};

const USER_OBJECTS: &str = "o.type IN ('U', 'V') AND o.is_ms_shipped = 0";

pub(crate) struct SqlServerConnection {
    client: Client<Compat<TcpStream>>,
    /// SQL Server has no read-only session mode, so read-only sources are enforced here.
    read_only: bool,
}

impl SqlServerConnection {
    pub(crate) async fn connect(source: &DataSource, password: Option<&str>) -> Result<Self> {
        let mut config = Config::new();
        config.host(source.host.as_deref().unwrap_or("localhost"));
        if let Some(port) = source.port_or_default() {
            config.port(port);
        }
        if let Some(database) = &source.database {
            config.database(database);
        }
        config.application_name("Ded");
        config.authentication(AuthMethod::sql_server(
            source.user.as_deref().unwrap_or_default(),
            password.unwrap_or_default(),
        ));
        // Like Postgres's `prefer` and `require`, only `verify_full` checks the certificate;
        // most servers use a self-signed one.
        match source.ssl_mode {
            SslMode::Disable => config.encryption(EncryptionLevel::NotSupported),
            SslMode::Prefer => {
                config.encryption(EncryptionLevel::On);
                config.trust_cert();
            }
            SslMode::Require => {
                config.encryption(EncryptionLevel::Required);
                config.trust_cert();
            }
            SslMode::VerifyFull => config.encryption(EncryptionLevel::Required),
        }

        let client = match open_client(config.clone()).await {
            Ok(client) => Ok(client),
            // Azure SQL answers some logins by redirecting to another gateway.
            Err(tiberius::error::Error::Routing { host, port }) => {
                config.host(host);
                config.port(port);
                open_client(config).await
            }
            Err(error) => Err(error),
        }
        .with_context(|| format!("failed to connect to {}", source.location()))?;
        Ok(Self {
            client,
            read_only: source.read_only,
        })
    }
}

async fn open_client(config: Config) -> tiberius::Result<Client<Compat<TcpStream>>> {
    let tcp = TcpStream::connect(config.get_addr()).await?;
    tcp.set_nodelay(true)?;
    Client::connect(config, tcp.compat_write()).await
}

#[async_trait]
impl Connection for SqlServerConnection {
    fn driver(&self) -> Driver {
        Driver::SqlServer
    }

    async fn execute(&mut self, sql: &str, options: ExecuteOptions) -> Result<QueryResult> {
        anyhow::ensure!(
            !self.read_only || is_read_only_query(sql),
            "This data source is read-only, so only queries that read data can run"
        );

        // A batch reports no row counts, so data changes go through `sp_executesql`, which
        // does. Everything else runs as a plain batch so statements like `USE` keep their
        // effect on the session.
        if is_data_change(sql) {
            let outcome = self.client.execute(sql, &[]).await?;
            return Ok(QueryResult {
                rows_affected: outcome.rows_affected().iter().sum(),
                ..QueryResult::default()
            });
        }

        let mut result = QueryResult::default();
        let mut stream = self.client.simple_query(sql).await?;
        while let Some(item) = stream.try_next().await? {
            match item {
                // Only the first result set is shown.
                QueryItem::Metadata(metadata) if metadata.result_index() > 0 => break,
                QueryItem::Metadata(metadata) => {
                    result.columns = metadata
                        .columns()
                        .iter()
                        .map(|column| ResultColumn {
                            name: column.name().to_string(),
                            type_name: format!("{:?}", column.column_type()).to_lowercase(),
                        })
                        .collect();
                }
                QueryItem::Row(row) if row.result_index() > 0 => break,
                QueryItem::Row(row) => {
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
        Ok(result)
    }

    async fn introspect(&mut self) -> Result<Schema> {
        let type_name = "TYPE_NAME(c.user_type_id) + CASE \
             WHEN TYPE_NAME(c.user_type_id) IN ('varchar', 'char', 'varbinary', 'binary') \
                 THEN '(' + CASE WHEN c.max_length = -1 THEN 'max' \
                     ELSE CAST(c.max_length AS varchar(10)) END + ')' \
             WHEN TYPE_NAME(c.user_type_id) IN ('nvarchar', 'nchar') \
                 THEN '(' + CASE WHEN c.max_length = -1 THEN 'max' \
                     ELSE CAST(c.max_length / 2 AS varchar(10)) END + ')' \
             WHEN TYPE_NAME(c.user_type_id) IN ('decimal', 'numeric') \
                 THEN '(' + CAST(c.precision AS varchar(10)) + ', ' \
                     + CAST(c.scale AS varchar(10)) + ')' \
             ELSE '' END";
        let queries = CatalogQueries {
            // Schema ids from 16384 up belong to the fixed database roles.
            namespaces: "SELECT name FROM sys.schemas \
                 WHERE schema_id < 16384 AND name NOT IN ('guest', 'INFORMATION_SCHEMA', 'sys') \
                 ORDER BY name"
                .to_string(),
            tables: format!(
                "SELECT s.name, o.name, CASE WHEN o.type = 'V' THEN 1 ELSE 0 END \
                 FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE {USER_OBJECTS} ORDER BY s.name, o.name"
            ),
            columns: format!(
                "SELECT s.name, o.name, c.name, {type_name}, c.is_nullable, \
                 CASE WHEN pk.column_id IS NULL THEN 0 ELSE 1 END, dc.definition \
                 FROM sys.columns c \
                 JOIN sys.objects o ON o.object_id = c.object_id \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 LEFT JOIN sys.default_constraints dc ON dc.object_id = c.default_object_id \
                 LEFT JOIN (SELECT ic.object_id, ic.column_id FROM sys.indexes i \
                     JOIN sys.index_columns ic \
                         ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                     WHERE i.is_primary_key = 1) pk \
                     ON pk.object_id = c.object_id AND pk.column_id = c.column_id \
                 WHERE {USER_OBJECTS} ORDER BY s.name, o.name, c.column_id"
            ),
            indexes: format!(
                "SELECT s.name, o.name, i.name, i.is_unique, c.name \
                 FROM sys.indexes i \
                 JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
                 JOIN sys.objects o ON o.object_id = i.object_id \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE i.name IS NOT NULL AND ic.is_included_column = 0 AND {USER_OBJECTS} \
                 ORDER BY s.name, o.name, i.name, ic.key_ordinal"
            ),
            foreign_keys: format!(
                "SELECT s.name, o.name, fk.name, pc.name, rs.name, ro.name, rc.name \
                 FROM sys.foreign_keys fk \
                 JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
                 JOIN sys.objects o ON o.object_id = fk.parent_object_id \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 JOIN sys.columns pc \
                     ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id \
                 JOIN sys.objects ro ON ro.object_id = fk.referenced_object_id \
                 JOIN sys.schemas rs ON rs.schema_id = ro.schema_id \
                 JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id \
                     AND rc.column_id = fkc.referenced_column_id \
                 WHERE {USER_OBJECTS} \
                 ORDER BY s.name, o.name, fk.name, fkc.constraint_column_id"
            ),
        };
        introspect_catalog(self, &queries).await
    }

    async fn begin(&mut self) -> Result<()> {
        self.execute("BEGIN TRANSACTION", ExecuteOptions::default())
            .await?;
        Ok(())
    }

    async fn close(self: Box<Self>) -> Result<()> {
        self.client.close().await?;
        Ok(())
    }
}

fn is_data_change(statement: &str) -> bool {
    let first_word: String = statement
        .trim_start()
        .chars()
        .take_while(|character| character.is_ascii_alphabetic())
        .collect();
    matches!(
        first_word.to_ascii_lowercase().as_str(),
        "insert" | "update" | "delete" | "merge"
    )
}

fn row_values(row: &Row) -> Result<Vec<Value>> {
    row.cells().map(|(_, data)| column_value(data)).collect()
}

fn column_value(data: &ColumnData<'static>) -> Result<Value> {
    Ok(match data {
        ColumnData::U8(value) => value.map_or(Value::Null, |value| Value::Int(value.into())),
        ColumnData::I16(value) => value.map_or(Value::Null, |value| Value::Int(value.into())),
        ColumnData::I32(value) => value.map_or(Value::Null, |value| Value::Int(value.into())),
        ColumnData::I64(value) => value.map_or(Value::Null, Value::Int),
        ColumnData::F32(value) => value.map_or(Value::Null, |value| Value::Float(value.into())),
        ColumnData::F64(value) => value.map_or(Value::Null, Value::Float),
        ColumnData::Bit(value) => value.map_or(Value::Null, Value::Bool),
        ColumnData::String(value) => value
            .as_ref()
            .map_or(Value::Null, |value| Value::Text(value.to_string())),
        ColumnData::Guid(value) => value.map_or(Value::Null, |value| {
            Value::Text(value.to_string().to_uppercase())
        }),
        ColumnData::Binary(value) => value
            .as_ref()
            .map_or(Value::Null, |value| Value::Bytes(value.to_vec())),
        ColumnData::Numeric(value) => {
            value.map_or(Value::Null, |value| Value::Other(value.to_string()))
        }
        ColumnData::Xml(value) => value
            .as_ref()
            .map_or(Value::Null, |value| Value::Text(value.to_string())),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            temporal::<NaiveDateTime>(data)?
        }
        ColumnData::Date(_) => temporal::<NaiveDate>(data)?,
        ColumnData::Time(_) => temporal::<NaiveTime>(data)?,
        ColumnData::DateTimeOffset(_) => temporal::<DateTime<FixedOffset>>(data)?,
    })
}

fn temporal<'a, T>(data: &'a ColumnData<'static>) -> Result<Value>
where
    T: FromSql<'a> + fmt::Display,
{
    Ok(T::from_sql(data)?.map_or(Value::Null, |value| Value::DateTime(value.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::borrow::Cow;

    #[test]
    fn test_is_data_change() {
        assert!(is_data_change("  UPDATE t SET a = 1"));
        assert!(is_data_change("merge into t using s on 1 = 1"));
        assert!(!is_data_change("SELECT * FROM t"));
        assert!(!is_data_change("USE master"));
    }

    #[test]
    fn test_column_value() {
        assert_eq!(
            column_value(&ColumnData::I32(Some(7))).expect("int"),
            Value::Int(7)
        );
        assert_eq!(
            column_value(&ColumnData::String(None)).expect("null"),
            Value::Null
        );
        assert_eq!(
            column_value(&ColumnData::String(Some(Cow::Borrowed("hi")))).expect("text"),
            Value::Text("hi".to_string())
        );
        assert_eq!(
            column_value(&ColumnData::Bit(Some(true))).expect("bit"),
            Value::Bool(true)
        );
    }
}
