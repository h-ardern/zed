use crate::{
    Connection, ExecuteOptions, ForeignKey, Index, Namespace, Schema, Table, TableColumn,
    TableKind, Value,
};
use anyhow::{Context as _, Result};
use std::collections::HashMap;

/// Catalog queries for servers that describe their whole schema with a handful of queries.
/// Each query must return its columns in the order documented on the field, sorted so that
/// rows of one table (and of one index or foreign key) appear in their natural order.
pub(crate) struct CatalogQueries {
    /// `namespace`
    pub namespaces: String,
    /// `namespace, table, is_view`
    pub tables: String,
    /// `namespace, table, column, type, nullable, primary_key, default`
    pub columns: String,
    /// `namespace, table, index, unique, column`
    pub indexes: String,
    /// `namespace, table, constraint, column, referenced_namespace, referenced_table,
    /// referenced_column`
    pub foreign_keys: String,
}

pub(crate) async fn introspect_catalog(
    connection: &mut dyn Connection,
    queries: &CatalogQueries,
) -> Result<Schema> {
    let mut builder = SchemaBuilder::default();
    let options = ExecuteOptions::default();

    for row in fetch(connection, &queries.namespaces, options, "schemas").await? {
        builder.add_namespace(text(&row, 0)?);
    }
    for row in fetch(connection, &queries.tables, options, "tables").await? {
        let kind = if flag(&row, 2)? {
            TableKind::View
        } else {
            TableKind::Table
        };
        builder.add_table(text(&row, 0)?, text(&row, 1)?, kind);
    }
    for row in fetch(connection, &queries.columns, options, "columns").await? {
        let column = TableColumn {
            name: text(&row, 2)?,
            type_name: text(&row, 3)?,
            nullable: flag(&row, 4)?,
            primary_key: flag(&row, 5)?,
            default: optional_text(&row, 6),
        };
        if let Some(table) = builder.table_mut(&text(&row, 0)?, &text(&row, 1)?) {
            table.columns.push(column);
        }
    }
    for row in fetch(connection, &queries.indexes, options, "indexes").await? {
        let index_name = text(&row, 2)?;
        let unique = flag(&row, 3)?;
        // Expression index parts have no column name.
        let column = optional_text(&row, 4).unwrap_or_else(|| "<expression>".to_string());
        let Some(table) = builder.table_mut(&text(&row, 0)?, &text(&row, 1)?) else {
            continue;
        };
        match table.indexes.last_mut() {
            Some(index) if index.name == index_name => index.columns.push(column),
            _ => table.indexes.push(Index {
                name: index_name,
                columns: vec![column],
                unique,
            }),
        }
    }
    for row in fetch(connection, &queries.foreign_keys, options, "foreign keys").await? {
        let constraint = text(&row, 2)?;
        let column = text(&row, 3)?;
        let referenced_namespace = optional_text(&row, 4);
        let referenced_table = text(&row, 5)?;
        let referenced_column = text(&row, 6)?;
        let Some(table) = builder.table_mut(&text(&row, 0)?, &text(&row, 1)?) else {
            continue;
        };
        match table.foreign_keys.last_mut() {
            Some(foreign_key) if foreign_key.name.as_deref() == Some(constraint.as_str()) => {
                foreign_key.columns.push(column);
                foreign_key.referenced_columns.push(referenced_column);
            }
            _ => table.foreign_keys.push(ForeignKey {
                name: Some(constraint),
                columns: vec![column],
                referenced_namespace,
                referenced_table,
                referenced_columns: vec![referenced_column],
            }),
        }
    }
    Ok(builder.finish())
}

async fn fetch(
    connection: &mut dyn Connection,
    sql: &str,
    options: ExecuteOptions,
    what: &str,
) -> Result<Vec<Vec<Value>>> {
    Ok(connection
        .execute(sql, options)
        .await
        .with_context(|| format!("failed to read {what}"))?
        .rows)
}

#[derive(Default)]
struct SchemaBuilder {
    namespaces: Vec<Namespace>,
    namespace_indices: HashMap<String, usize>,
    table_indices: HashMap<(String, String), (usize, usize)>,
}

impl SchemaBuilder {
    fn add_namespace(&mut self, name: String) -> usize {
        if let Some(index) = self.namespace_indices.get(&name) {
            return *index;
        }
        let index = self.namespaces.len();
        self.namespace_indices.insert(name.clone(), index);
        self.namespaces.push(Namespace {
            name,
            tables: Vec::new(),
        });
        index
    }

    fn add_table(&mut self, namespace: String, name: String, kind: TableKind) {
        let namespace_index = self.add_namespace(namespace.clone());
        let tables = &mut self.namespaces[namespace_index].tables;
        self.table_indices
            .insert((namespace, name.clone()), (namespace_index, tables.len()));
        tables.push(Table {
            name,
            kind,
            columns: Vec::new(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
        });
    }

    fn table_mut(&mut self, namespace: &str, name: &str) -> Option<&mut Table> {
        let (namespace_index, table_index) = *self
            .table_indices
            .get(&(namespace.to_string(), name.to_string()))?;
        self.namespaces
            .get_mut(namespace_index)?
            .tables
            .get_mut(table_index)
    }

    fn finish(self) -> Schema {
        Schema {
            namespaces: self.namespaces,
        }
    }
}

fn optional_text(row: &[Value], index: usize) -> Option<String> {
    match row.get(index)? {
        Value::Null => None,
        value => Some(value.to_string()),
    }
}

fn text(row: &[Value], index: usize) -> Result<String> {
    optional_text(row, index).with_context(|| format!("catalog column {index} is empty"))
}

/// Catalog flags arrive as booleans, integers or `YES`/`NO` text depending on the server.
fn flag(row: &[Value], index: usize) -> Result<bool> {
    Ok(match row.get(index) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Int(value)) => *value != 0,
        Some(value) => matches!(
            value.to_string().to_ascii_lowercase().as_str(),
            "1" | "t" | "true" | "y" | "yes"
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_flag() {
        let row = vec![
            Value::Bool(true),
            Value::Int(0),
            Value::Text("YES".into()),
            Value::Text("f".into()),
            Value::Null,
        ];
        assert_eq!(
            (0..6)
                .map(|index| flag(&row, index).expect("flag"))
                .collect::<Vec<_>>(),
            vec![true, false, true, false, false, false]
        );
    }

    #[test]
    fn test_schema_builder_groups_tables() {
        let mut builder = SchemaBuilder::default();
        builder.add_namespace("public".into());
        builder.add_table("sales".into(), "orders".into(), TableKind::Table);
        builder.add_table("public".into(), "users".into(), TableKind::View);
        builder
            .table_mut("sales", "orders")
            .expect("orders exists")
            .columns
            .push(TableColumn {
                name: "id".into(),
                type_name: "int".into(),
                nullable: false,
                primary_key: true,
                default: None,
            });
        assert!(builder.table_mut("sales", "missing").is_none());

        let schema = builder.finish();
        let names = schema
            .tables()
            .map(|(namespace, table)| format!("{}.{}", namespace.name, table.name))
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["public.users", "sales.orders"]);
        assert_eq!(schema.namespaces[1].tables[0].columns.len(), 1);
    }
}
