mod completion;
mod editing;
mod export;
mod introspection;
mod mysql;
mod postgres;
mod sqlite;
mod sqlserver;
mod statements;

pub use completion::{
    CompletionCandidate, CompletionKind, TableReference, completion_candidates,
    completion_word_start, table_references,
};
pub use editing::{
    CellInput, delete_statement, insert_statement, qualified_table_name, string_literal,
    update_statement, value_literal,
};
pub use export::{ExportFormat, export};
pub use statements::{is_read_only_query, returns_rows, split_statements, statement_at};

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Driver {
    Postgres,
    Mysql,
    Sqlite,
    SqlServer,
}

impl Driver {
    pub const ALL: [Driver; 4] = [
        Driver::Postgres,
        Driver::Mysql,
        Driver::Sqlite,
        Driver::SqlServer,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Driver::Postgres => "PostgreSQL",
            Driver::Mysql => "MySQL / MariaDB",
            Driver::Sqlite => "SQLite",
            Driver::SqlServer => "SQL Server",
        }
    }

    pub fn default_port(self) -> Option<u16> {
        match self {
            Driver::Postgres => Some(5432),
            Driver::Mysql => Some(3306),
            Driver::Sqlite => None,
            Driver::SqlServer => Some(1433),
        }
    }

    pub fn is_file_based(self) -> bool {
        self == Driver::Sqlite
    }

    pub fn quote_identifier(self, identifier: &str) -> String {
        match self {
            Driver::Mysql => format!("`{}`", identifier.replace('`', "``")),
            Driver::SqlServer => format!("[{}]", identifier.replace(']', "]]")),
            Driver::Postgres | Driver::Sqlite => {
                format!("\"{}\"", identifier.replace('"', "\"\""))
            }
        }
    }
}

impl From<settings::DatabaseDriver> for Driver {
    fn from(driver: settings::DatabaseDriver) -> Self {
        match driver {
            settings::DatabaseDriver::Postgres => Driver::Postgres,
            settings::DatabaseDriver::Mysql => Driver::Mysql,
            settings::DatabaseDriver::Sqlite => Driver::Sqlite,
            settings::DatabaseDriver::SqlServer => Driver::SqlServer,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
    VerifyFull,
}

impl SslMode {
    pub const ALL: [SslMode; 4] = [
        SslMode::Disable,
        SslMode::Prefer,
        SslMode::Require,
        SslMode::VerifyFull,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            SslMode::Disable => "Disable",
            SslMode::Prefer => "Prefer",
            SslMode::Require => "Require",
            SslMode::VerifyFull => "Verify Full",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            SslMode::Disable => "Never encrypt the connection.",
            SslMode::Prefer => {
                "Encrypt when the server supports it, without checking its certificate."
            }
            SslMode::Require => "Always encrypt, without checking the server's certificate.",
            SslMode::VerifyFull => "Always encrypt, and check the certificate and host name.",
        }
    }
}

impl From<settings::DatabaseSslMode> for SslMode {
    fn from(mode: settings::DatabaseSslMode) -> Self {
        match mode {
            settings::DatabaseSslMode::Disable => SslMode::Disable,
            settings::DatabaseSslMode::Prefer => SslMode::Prefer,
            settings::DatabaseSslMode::Require => SslMode::Require,
            settings::DatabaseSslMode::VerifyFull => SslMode::VerifyFull,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DataSourceId(pub Arc<str>);

impl fmt::Display for DataSourceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Where a data source definition came from, which decides where edits to it are saved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataSourceOrigin {
    Settings,
    #[default]
    User,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DataSource {
    pub id: DataSourceId,
    pub name: String,
    pub driver: Driver,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub database: Option<String>,
    pub user: Option<String>,
    pub file: Option<PathBuf>,
    pub ssl_mode: SslMode,
    pub read_only: bool,
    #[serde(skip)]
    pub origin: DataSourceOrigin,
}

impl DataSource {
    /// Builds a data source from a `data_sources` settings entry. Relative SQLite paths are
    /// resolved against `base_directory`, usually the first worktree of the project.
    pub fn from_settings(
        name: &str,
        content: &settings::DataSourceSettingsContent,
        base_directory: Option<&Path>,
    ) -> Self {
        let file = content.file.as_ref().map(|file| {
            let path = PathBuf::from(file);
            match base_directory {
                Some(base_directory) if path.is_relative() && file != MEMORY_DATABASE => {
                    base_directory.join(path)
                }
                _ => path,
            }
        });
        Self {
            id: DataSourceId(format!("settings:{name}").into()),
            name: name.to_string(),
            driver: content.driver.into(),
            host: content.host.clone(),
            port: content.port,
            database: content.database.clone(),
            user: content.user.clone(),
            file,
            ssl_mode: content.ssl_mode.into(),
            read_only: content.read_only,
            origin: DataSourceOrigin::Settings,
        }
    }

    pub fn credentials_url(&self) -> String {
        format!("ded-db://{}", self.id)
    }

    pub fn port_or_default(&self) -> Option<u16> {
        self.port.or(self.driver.default_port())
    }

    /// A short human-readable description of where the data source points, for tooltips.
    pub fn location(&self) -> String {
        if self.driver.is_file_based() {
            return self
                .file
                .as_ref()
                .map(|file| file.display().to_string())
                .unwrap_or_default();
        }
        let mut location = String::new();
        if let Some(user) = &self.user {
            location.push_str(user);
            location.push('@');
        }
        location.push_str(self.host.as_deref().unwrap_or("localhost"));
        if let Some(port) = self.port_or_default() {
            location.push_str(&format!(":{port}"));
        }
        if let Some(database) = &self.database {
            location.push('/');
            location.push_str(database);
        }
        location
    }

    pub fn needs_password(&self) -> bool {
        !self.driver.is_file_based()
    }
}

/// The file path that opens a private in-memory SQLite database instead of a file.
pub const MEMORY_DATABASE: &str = ":memory:";

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    Json(serde_json::Value),
    DateTime(String),
    /// Values with no lossless native representation (decimals, intervals, network addresses
    /// and so on), kept in the database's own text form.
    Other(String),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
}

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => formatter.write_str("NULL"),
            Value::Bool(value) => write!(formatter, "{value}"),
            Value::Int(value) => write!(formatter, "{value}"),
            Value::Float(value) => write!(formatter, "{value}"),
            Value::Text(value) | Value::DateTime(value) | Value::Other(value) => {
                formatter.write_str(value)
            }
            Value::Bytes(bytes) => {
                formatter.write_str("0x")?;
                for byte in bytes {
                    write!(formatter, "{byte:02x}")?;
                }
                Ok(())
            }
            Value::Json(value) => write!(formatter, "{value}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultColumn {
    pub name: String,
    pub type_name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryResult {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<Value>>,
    pub rows_affected: u64,
    /// Whether more rows were available than `ExecuteOptions::max_rows` allowed.
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecuteOptions {
    pub max_rows: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schema {
    pub namespaces: Vec<Namespace>,
}

impl Schema {
    pub fn tables(&self) -> impl Iterator<Item = (&Namespace, &Table)> {
        self.namespaces
            .iter()
            .flat_map(|namespace| namespace.tables.iter().map(move |table| (namespace, table)))
    }
}

/// A schema in Postgres and SQL Server terms, a database in MySQL terms, or an attached
/// database in SQLite terms.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Namespace {
    pub name: String,
    pub tables: Vec<Table>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    Table,
    View,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    pub name: String,
    pub kind: TableKind,
    pub columns: Vec<TableColumn>,
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
}

impl Table {
    pub fn primary_key(&self) -> Vec<&TableColumn> {
        self.columns
            .iter()
            .filter(|column| column.primary_key)
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableColumn {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub default: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKey {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub referenced_namespace: Option<String>,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
}

/// An open connection to a database.
///
/// Implementations must be driven from a Tokio runtime (in Ded, via `gpui_tokio::Tokio`).
/// Dropping an in-flight future cancels the operation.
#[async_trait]
pub trait Connection: Send {
    fn driver(&self) -> Driver;

    /// Runs a single statement. Rows beyond `options.max_rows` are not fetched.
    async fn execute(&mut self, sql: &str, options: ExecuteOptions) -> Result<QueryResult>;

    async fn introspect(&mut self) -> Result<Schema>;

    async fn begin(&mut self) -> Result<()> {
        self.execute("BEGIN", ExecuteOptions::default()).await?;
        Ok(())
    }

    async fn commit(&mut self) -> Result<()> {
        self.execute("COMMIT", ExecuteOptions::default()).await?;
        Ok(())
    }

    async fn rollback(&mut self) -> Result<()> {
        self.execute("ROLLBACK", ExecuteOptions::default()).await?;
        Ok(())
    }

    async fn close(self: Box<Self>) -> Result<()>;
}

/// Opens a connection to `source`. Must be awaited inside a Tokio runtime.
pub async fn connect(source: &DataSource, password: Option<&str>) -> Result<Box<dyn Connection>> {
    let connection: Box<dyn Connection> = match source.driver {
        Driver::Sqlite => Box::new(sqlite::SqliteConnection::connect(source).await?),
        Driver::Postgres => {
            Box::new(postgres::PostgresConnection::connect(source, password).await?)
        }
        Driver::Mysql => Box::new(mysql::MysqlConnection::connect(source, password).await?),
        Driver::SqlServer => {
            Box::new(sqlserver::SqlServerConnection::connect(source, password).await?)
        }
    };
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_quote_identifier() {
        assert_eq!(Driver::Postgres.quote_identifier("a\"b"), "\"a\"\"b\"");
        assert_eq!(Driver::Mysql.quote_identifier("a`b"), "`a``b`");
        assert_eq!(Driver::SqlServer.quote_identifier("a]b"), "[a]]b]");
    }

    #[test]
    fn test_value_display() {
        assert_eq!(Value::Null.to_string(), "NULL");
        assert_eq!(Value::Bytes(vec![0, 171]).to_string(), "0x00ab");
        assert_eq!(Value::Float(1.5).to_string(), "1.5");
    }

    #[test]
    fn test_data_source_from_settings() {
        let content: settings::DataSourceSettingsContent = serde_json::from_value(
            serde_json::json!({ "driver": "sqlite", "file": "data/app.db" }),
        )
        .expect("valid settings");
        let source = DataSource::from_settings("app", &content, Some(Path::new("/work")));
        assert_eq!(source.id, DataSourceId("settings:app".into()));
        assert_eq!(source.driver, Driver::Sqlite);
        assert_eq!(source.file, Some(PathBuf::from("/work/data/app.db")));
        assert_eq!(source.origin, DataSourceOrigin::Settings);

        let content: settings::DataSourceSettingsContent = serde_json::from_value(
            serde_json::json!({ "driver": "mariadb", "host": "db", "user": "root" }),
        )
        .expect("valid settings");
        let source = DataSource::from_settings("maria", &content, None);
        assert_eq!(source.driver, Driver::Mysql);
        assert_eq!(source.location(), "root@db:3306");
    }
}
