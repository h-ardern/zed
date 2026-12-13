use crate::{
    Connection, DataSource, Driver, ExecuteOptions, ForeignKey, Index, MEMORY_DATABASE, Namespace,
    QueryResult, ResultColumn, Schema, Table, TableColumn, TableKind, Value, returns_rows,
};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::TryStreamExt as _;
use sqlx::{
    Column as _, ConnectOptions as _, Connection as _, Either, Executor as _, Row as _,
    Statement as _, TypeInfo as _, ValueRef as _,
    sqlite::{SqliteConnectOptions, SqliteRow},
};
use std::str::FromStr as _;

pub(crate) struct SqliteConnection {
    connection: sqlx::SqliteConnection,
}

impl SqliteConnection {
    pub(crate) async fn connect(source: &DataSource) -> Result<Self> {
        let path = source
            .file
            .as_ref()
            .context("SQLite data source has no database file")?;
        let options = if path.as_os_str() == MEMORY_DATABASE {
            SqliteConnectOptions::from_str("sqlite::memory:")?
        } else {
            // Opening a mistyped path must fail instead of silently creating an empty database.
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
        };
        let connection = options
            .read_only(source.read_only)
            .disable_statement_logging()
            .connect()
            .await
            .with_context(|| format!("failed to open {}", path.display()))?;
        Ok(Self { connection })
    }

    async fn result_columns_of(&mut self, sql: &str) -> Result<Vec<ResultColumn>> {
        let statement = (&mut self.connection).prepare(sql).await?;
        Ok(statement
            .columns()
            .iter()
            .map(|column| ResultColumn {
                name: column.name().to_string(),
                type_name: column.type_info().name().to_string(),
            })
            .collect())
    }

    async fn introspect_table(
        &mut self,
        namespace: &str,
        name: String,
        kind: TableKind,
    ) -> Result<Table> {
        let columns = sqlx::query(
            r#"SELECT name, type, "notnull", dflt_value, pk FROM pragma_table_info(?1, ?2) ORDER BY cid"#,
        )
        .bind(&name)
        .bind(namespace)
        .fetch_all(&mut self.connection)
        .await?
        .iter()
        .map(|row| -> Result<TableColumn> {
            Ok(TableColumn {
                name: row.try_get("name")?,
                type_name: row.try_get("type")?,
                nullable: row.try_get::<i64, _>("notnull")? == 0,
                primary_key: row.try_get::<i64, _>("pk")? > 0,
                default: row.try_get("dflt_value")?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

        let index_rows =
            sqlx::query(r#"SELECT name, "unique" FROM pragma_index_list(?1, ?2) ORDER BY seq"#)
                .bind(&name)
                .bind(namespace)
                .fetch_all(&mut self.connection)
                .await?;
        let mut indexes = Vec::with_capacity(index_rows.len());
        for row in index_rows {
            let index_name: String = row.try_get("name")?;
            let index_columns =
                sqlx::query("SELECT name FROM pragma_index_info(?1, ?2) ORDER BY seqno")
                    .bind(&index_name)
                    .bind(namespace)
                    .fetch_all(&mut self.connection)
                    .await?
                    .iter()
                    .map(|row| {
                        // Expression indexes have no column name for their expression parts.
                        Ok(row
                            .try_get::<Option<String>, _>("name")?
                            .unwrap_or_else(|| "<expression>".to_string()))
                    })
                    .collect::<Result<Vec<_>>>()?;
            indexes.push(Index {
                name: index_name,
                columns: index_columns,
                unique: row.try_get::<i64, _>("unique")? != 0,
            });
        }

        let mut foreign_keys: Vec<(i64, ForeignKey)> = Vec::new();
        for row in sqlx::query(
            r#"SELECT id, "table", "from", "to" FROM pragma_foreign_key_list(?1, ?2) ORDER BY id, seq"#,
        )
        .bind(&name)
        .bind(namespace)
        .fetch_all(&mut self.connection)
        .await?
        {
            let id: i64 = row.try_get("id")?;
            let column: String = row.try_get("from")?;
            // A missing target column means the reference points at the target's primary key.
            let referenced_column: Option<String> = row.try_get("to")?;
            match foreign_keys.last_mut() {
                Some((last_id, foreign_key)) if *last_id == id => {
                    foreign_key.columns.push(column);
                    foreign_key.referenced_columns.extend(referenced_column);
                }
                _ => foreign_keys.push((
                    id,
                    ForeignKey {
                        name: None,
                        columns: vec![column],
                        referenced_namespace: Some(namespace.to_string()),
                        referenced_table: row.try_get("table")?,
                        referenced_columns: referenced_column.into_iter().collect(),
                    },
                )),
            }
        }

        Ok(Table {
            name,
            kind,
            columns,
            indexes,
            foreign_keys: foreign_keys
                .into_iter()
                .map(|(_, foreign_key)| foreign_key)
                .collect(),
        })
    }
}

#[async_trait]
impl Connection for SqliteConnection {
    fn driver(&self) -> Driver {
        Driver::Sqlite
    }

    async fn execute(&mut self, sql: &str, options: ExecuteOptions) -> Result<QueryResult> {
        let mut result = QueryResult::default();
        let mut columns = None;
        {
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
            // An empty result set carries no column metadata, so ask the prepared statement.
            None if returns_rows(sql) => self.result_columns_of(sql).await?,
            None => Vec::new(),
        };
        Ok(result)
    }

    async fn introspect(&mut self) -> Result<Schema> {
        let namespace_names = sqlx::query("SELECT name FROM pragma_database_list ORDER BY seq")
            .fetch_all(&mut self.connection)
            .await?
            .iter()
            .map(|row| row.try_get::<String, _>("name"))
            .collect::<Result<Vec<_>, _>>()?;

        let mut namespaces = Vec::with_capacity(namespace_names.len());
        for namespace_name in namespace_names {
            let quoted_namespace = Driver::Sqlite.quote_identifier(&namespace_name);
            let table_rows = sqlx::query(&format!(
                "SELECT name, type FROM {quoted_namespace}.sqlite_schema \
                 WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
                 ORDER BY name"
            ))
            .fetch_all(&mut self.connection)
            .await?;

            let mut tables = Vec::with_capacity(table_rows.len());
            for row in table_rows {
                let name: String = row.try_get("name")?;
                let kind = if row.try_get::<String, _>("type")? == "view" {
                    TableKind::View
                } else {
                    TableKind::Table
                };
                tables.push(self.introspect_table(&namespace_name, name, kind).await?);
            }
            // The temp namespace always exists but is rarely used; hide it when empty.
            if namespace_name != "temp" || !tables.is_empty() {
                namespaces.push(Namespace {
                    name: namespace_name,
                    tables,
                });
            }
        }
        Ok(Schema { namespaces })
    }

    async fn close(self: Box<Self>) -> Result<()> {
        self.connection.close().await?;
        Ok(())
    }
}

fn result_columns(row: &SqliteRow) -> Vec<ResultColumn> {
    row.columns()
        .iter()
        .map(|column| ResultColumn {
            name: column.name().to_string(),
            type_name: column.type_info().name().to_string(),
        })
        .collect()
}

/// SQLite is dynamically typed, so each value is decoded by its own storage class rather than
/// by the column's declared type.
fn row_values(row: &SqliteRow) -> Result<Vec<Value>> {
    (0..row.len())
        .map(|index| {
            let raw = row.try_get_raw(index)?;
            if raw.is_null() {
                return Ok(Value::Null);
            }
            let value = match raw.type_info().name() {
                "INTEGER" => Value::Int(row.try_get_unchecked(index)?),
                "REAL" => Value::Float(row.try_get_unchecked(index)?),
                "BLOB" => Value::Bytes(row.try_get_unchecked(index)?),
                // Text that is not valid UTF-8 is shown as bytes rather than failing the query.
                _ => match row.try_get_unchecked::<String, _>(index) {
                    Ok(text) => Value::Text(text),
                    Err(_) => Value::Bytes(row.try_get_unchecked(index)?),
                },
            };
            Ok(value)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DataSourceId, DataSourceOrigin, SslMode, connect};
    use pretty_assertions::assert_eq;
    use std::{future::Future, path::PathBuf};

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime")
            .block_on(future)
    }

    fn memory_source() -> DataSource {
        DataSource {
            id: DataSourceId("test".into()),
            name: "test".into(),
            driver: Driver::Sqlite,
            host: None,
            port: None,
            database: None,
            user: None,
            file: Some(PathBuf::from(MEMORY_DATABASE)),
            ssl_mode: SslMode::Disable,
            read_only: false,
            origin: DataSourceOrigin::User,
        }
    }

    #[test]
    fn test_execute_and_decode_values() -> Result<()> {
        block_on(async {
            let mut connection = connect(&memory_source(), None).await?;
            connection
                .execute(
                    "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, price REAL, data BLOB)",
                    ExecuteOptions::default(),
                )
                .await?;
            let inserted = connection
                .execute(
                    "INSERT INTO items (name, price, data) VALUES ('a', 1.5, x'00ff'), (NULL, 2, NULL)",
                    ExecuteOptions::default(),
                )
                .await?;
            assert_eq!(inserted.rows_affected, 2);

            let result = connection
                .execute(
                    "SELECT id, name, price, data FROM items ORDER BY id",
                    ExecuteOptions::default(),
                )
                .await?;
            assert_eq!(
                result
                    .columns
                    .iter()
                    .map(|column| column.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["id", "name", "price", "data"]
            );
            assert_eq!(
                result.rows,
                vec![
                    vec![
                        Value::Int(1),
                        Value::Text("a".into()),
                        Value::Float(1.5),
                        Value::Bytes(vec![0, 255]),
                    ],
                    vec![Value::Int(2), Value::Null, Value::Float(2.0), Value::Null],
                ]
            );
            assert!(!result.truncated);
            connection.close().await
        })
    }

    #[test]
    fn test_max_rows_and_empty_results() -> Result<()> {
        block_on(async {
            let mut connection = connect(&memory_source(), None).await?;
            connection
                .execute(
                    "CREATE TABLE numbers AS WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 10) SELECT x FROM n",
                    ExecuteOptions::default(),
                )
                .await?;
            let result = connection
                .execute(
                    "SELECT x FROM numbers",
                    ExecuteOptions { max_rows: Some(3) },
                )
                .await?;
            assert_eq!(result.rows.len(), 3);
            assert!(result.truncated);

            let empty = connection
                .execute(
                    "SELECT x AS value FROM numbers WHERE x > 100",
                    ExecuteOptions::default(),
                )
                .await?;
            assert!(empty.rows.is_empty());
            assert_eq!(empty.columns.len(), 1);
            assert_eq!(empty.columns[0].name, "value");
            connection.close().await
        })
    }

    #[test]
    fn test_introspect() -> Result<()> {
        block_on(async {
            let mut connection = connect(&memory_source(), None).await?;
            for statement in [
                "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
                "CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER REFERENCES authors(id), title TEXT DEFAULT 'untitled')",
                "CREATE UNIQUE INDEX books_title ON books (title)",
                "CREATE VIEW titles AS SELECT title FROM books",
            ] {
                connection
                    .execute(statement, ExecuteOptions::default())
                    .await?;
            }

            let schema = connection.introspect().await?;
            assert_eq!(schema.namespaces.len(), 1);
            let main = &schema.namespaces[0];
            assert_eq!(main.name, "main");
            assert_eq!(
                main.tables
                    .iter()
                    .map(|table| (table.name.as_str(), table.kind))
                    .collect::<Vec<_>>(),
                vec![
                    ("authors", TableKind::Table),
                    ("books", TableKind::Table),
                    ("titles", TableKind::View),
                ]
            );

            let books = &main.tables[1];
            assert_eq!(
                books.columns,
                vec![
                    TableColumn {
                        name: "id".into(),
                        type_name: "INTEGER".into(),
                        nullable: true,
                        primary_key: true,
                        default: None,
                    },
                    TableColumn {
                        name: "author_id".into(),
                        type_name: "INTEGER".into(),
                        nullable: true,
                        primary_key: false,
                        default: None,
                    },
                    TableColumn {
                        name: "title".into(),
                        type_name: "TEXT".into(),
                        nullable: true,
                        primary_key: false,
                        default: Some("'untitled'".into()),
                    },
                ]
            );
            assert_eq!(
                books.indexes,
                vec![Index {
                    name: "books_title".into(),
                    columns: vec!["title".into()],
                    unique: true,
                }]
            );
            assert_eq!(
                books.foreign_keys,
                vec![ForeignKey {
                    name: None,
                    columns: vec!["author_id".into()],
                    referenced_namespace: Some("main".into()),
                    referenced_table: "authors".into(),
                    referenced_columns: vec!["id".into()],
                }]
            );
            connection.close().await
        })
    }

    #[test]
    fn test_missing_file_is_an_error() {
        let mut source = memory_source();
        source.file = Some(PathBuf::from("/nonexistent/ded/missing.db"));
        assert!(block_on(connect(&source, None)).is_err());
    }
}
