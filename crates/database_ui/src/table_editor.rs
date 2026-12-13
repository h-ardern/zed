use crate::{
    DataSourceStore, DatabasePanelSettings, ExportRows, RefreshData, RevertChanges, SubmitChanges,
    export_menu, export_results, open_connection,
};
use anyhow::{Result, anyhow};
use collections::HashMap;
use database_core::{
    CellInput, Connection, DataSource, ExecuteOptions, ExportFormat, QueryResult, ResultColumn,
    Table, TableKind, Value, delete_statement, insert_statement, qualified_table_name,
    update_statement,
};
use editor::Editor;
use gpui::{
    AsyncApp, ClickEvent, ElementId, Entity, EventEmitter, FocusHandle, Focusable, Subscription,
    Task, TaskExt as _,
};
use gpui_tokio::Tokio;
use settings::Settings as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::Arc,
};
use ui::{
    AbsoluteLength, ColumnWidthConfig, ResizableColumnsState, Table as DataTable,
    TableInteractionState, TableResizeBehavior, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::item::Item;

const ROW_NUMBER_WIDTH: f32 = 56.;
const COLUMN_WIDTH: f32 = 160.;
const MAX_CELL_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct CellId {
    row: usize,
    column: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Idle,
    Loading,
    Saving,
}

/// A table's rows in an editable grid. Edits, inserts and deletes are staged and highlighted,
/// then saved together in one transaction.
pub struct TableDataEditor {
    source: DataSource,
    namespace: String,
    table_name: String,
    qualified_name: String,
    table: Option<Table>,
    columns: Vec<ResultColumn>,
    rows: Arc<Vec<Vec<Value>>>,
    truncated: bool,
    row_limit: usize,
    filter_editor: Entity<Editor>,
    applied_filter: String,
    /// Kept between loads; moved into the running task while a query executes.
    connection: Option<Box<dyn Connection>>,
    activity: Activity,
    running: Option<Task<()>>,
    message: Option<(SharedString, Color)>,
    selected: Option<CellId>,
    editing: Option<CellId>,
    cell_editor: Entity<Editor>,
    edits: HashMap<CellId, CellInput>,
    deleted_rows: BTreeSet<usize>,
    /// Rows to insert, shown after the loaded rows. `None` cells take the column default.
    new_rows: Vec<Vec<Option<CellInput>>>,
    focus_handle: FocusHandle,
    interaction_state: Entity<TableInteractionState>,
    column_widths: Entity<ResizableColumnsState>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<()> for TableDataEditor {}

impl Focusable for TableDataEditor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn find_table(
    store: &DataSourceStore,
    source: &DataSource,
    namespace: &str,
    name: &str,
) -> Option<Table> {
    store
        .schema(&source.id)?
        .namespaces
        .iter()
        .find(|candidate| candidate.name == namespace)?
        .tables
        .iter()
        .find(|table| table.name == name)
        .cloned()
}

async fn connected(
    connection: Option<Box<dyn Connection>>,
    source: &DataSource,
    cx: &AsyncApp,
) -> Result<Box<dyn Connection>> {
    match connection {
        Some(connection) => Ok(connection),
        None => open_connection(source, None, cx).await,
    }
}

/// Runs the statements in one transaction, rolling back on the first failure. Updates and
/// deletes must touch exactly one row, otherwise the row changed since it was read.
async fn apply_in_transaction(
    connection: &mut dyn Connection,
    statements: &[(String, bool)],
) -> Result<()> {
    connection.begin().await?;
    for (sql, expects_one_row) in statements {
        let outcome = match connection.execute(sql, ExecuteOptions::default()).await {
            Ok(result) if *expects_one_row && result.rows_affected != 1 => Err(anyhow!(
                "Expected to change 1 row but changed {}. The row may have been changed or \
                 deleted since it was loaded; nothing was saved.",
                result.rows_affected
            )),
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = outcome {
            connection.rollback().await.log_err();
            return Err(error.context(sql.clone()));
        }
    }
    connection.commit().await
}

fn display_text(text: &str) -> SharedString {
    let single_line = text.replace(['\n', '\r'], " ");
    match single_line.char_indices().nth(MAX_CELL_CHARS) {
        Some((cut, _)) => format!("{}…", &single_line[..cut]).into(),
        None => single_line.into(),
    }
}

impl TableDataEditor {
    pub fn new(
        source: DataSource,
        namespace: String,
        table_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = DataSourceStore::global(cx);
        store.update(cx, |store, cx| store.ensure_schema(&source, cx));
        let table = find_table(store.read(cx), &source, &namespace, &table_name);
        let subscriptions = vec![cx.observe(&store, |this: &mut Self, store, cx| {
            let table = find_table(
                store.read(cx),
                &this.source,
                &this.namespace,
                &this.table_name,
            );
            if table.is_some() && table != this.table {
                this.table = table;
                cx.notify();
            }
        })];

        let filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("WHERE …  (Enter to apply)", window, cx);
            editor
        });
        let cell_editor = cx.new(|cx| Editor::single_line(window, cx));
        let qualified_name = qualified_table_name(source.driver, &namespace, &table_name);

        let mut this = Self {
            row_limit: DatabasePanelSettings::get_global(cx).page_size,
            source,
            namespace,
            table_name,
            qualified_name,
            table,
            columns: Vec::new(),
            rows: Arc::default(),
            truncated: false,
            filter_editor,
            applied_filter: String::new(),
            connection: None,
            activity: Activity::Idle,
            running: None,
            message: None,
            selected: None,
            editing: None,
            cell_editor,
            edits: HashMap::default(),
            deleted_rows: BTreeSet::new(),
            new_rows: Vec::new(),
            focus_handle: cx.focus_handle(),
            interaction_state: cx.new(|cx| TableInteractionState::new(cx)),
            column_widths: cx.new(|_| {
                ResizableColumnsState::new(
                    1,
                    vec![AbsoluteLength::Pixels(px(ROW_NUMBER_WIDTH))],
                    vec![TableResizeBehavior::None],
                )
            }),
            _subscriptions: subscriptions,
        };
        this.load(false, cx);
        this
    }

    fn primary_key_columns(&self) -> Vec<String> {
        self.table
            .as_ref()
            .map(|table| {
                table
                    .primary_key()
                    .into_iter()
                    .map(|column| column.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column.name == name)
    }

    fn select_sql(&self) -> String {
        let mut sql = format!("SELECT * FROM {}", self.qualified_name);
        let filter = self.applied_filter.trim();
        if !filter.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(filter);
        }
        // A stable order keeps rows in place when more are loaded.
        let key = self.primary_key_columns();
        if !key.is_empty() {
            let order = key
                .iter()
                .map(|column| self.source.driver.quote_identifier(column))
                .collect::<Vec<_>>()
                .join(", ");
            sql.push_str(" ORDER BY ");
            sql.push_str(&order);
        }
        sql
    }

    /// Why the grid can't be edited, if it can't.
    fn edit_blocker(&self) -> Option<&'static str> {
        if self.source.read_only {
            return Some("This data source is read-only");
        }
        let Some(table) = &self.table else {
            return Some("Still reading the table's structure; try again in a moment");
        };
        if table.kind == TableKind::View {
            return Some("Views can't be edited");
        }
        let key = table.primary_key();
        if key.is_empty() {
            return Some("Tables without a primary key can't be edited");
        }
        if key
            .iter()
            .any(|column| self.column_index(&column.name).is_none())
        {
            return Some("The primary key is missing from the loaded columns");
        }
        None
    }

    fn is_busy(&self) -> bool {
        self.activity != Activity::Idle
    }

    fn pending_change_count(&self) -> usize {
        let edited_rows = self
            .edits
            .keys()
            .map(|cell| cell.row)
            .filter(|row| !self.deleted_rows.contains(row))
            .collect::<BTreeSet<_>>();
        edited_rows.len() + self.deleted_rows.len() + self.new_rows.len()
    }

    fn total_rows(&self) -> usize {
        self.rows.len() + self.new_rows.len()
    }

    fn clear_changes(&mut self) {
        self.edits.clear();
        self.deleted_rows.clear();
        self.new_rows.clear();
        self.editing = None;
    }

    fn load(&mut self, keep_changes: bool, cx: &mut Context<Self>) {
        let sql = self.select_sql();
        let connection = self.connection.take();
        let source = self.source.clone();
        let options = ExecuteOptions {
            max_rows: Some(self.row_limit),
        };
        self.activity = Activity::Loading;
        self.message = None;
        cx.notify();

        self.running = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let mut connection = connected(connection, &source, cx).await?;
                Tokio::spawn_result(cx, async move {
                    let result = connection.execute(&sql, options).await;
                    anyhow::Ok((connection, result))
                })
                .await
            }
            .await;
            this.update(cx, |this, cx| {
                this.activity = Activity::Idle;
                match result {
                    Ok((connection, result)) => {
                        this.connection = Some(connection);
                        match result {
                            Ok(result) => this.show_rows(result, keep_changes, cx),
                            Err(error) => {
                                this.message = Some((format!("{error:#}").into(), Color::Error))
                            }
                        }
                    }
                    Err(error) => this.message = Some((format!("{error:#}").into(), Color::Error)),
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn show_rows(&mut self, result: QueryResult, keep_changes: bool, cx: &mut Context<Self>) {
        if keep_changes && result.columns == self.columns {
            let row_count = result.rows.len();
            self.edits.retain(|cell, _| cell.row < row_count);
            self.deleted_rows.retain(|row| *row < row_count);
        } else {
            self.clear_changes();
        }
        // New rows follow the loaded ones, so their positions move when the row count does.
        self.selected = None;
        self.editing = None;
        let columns_changed = result.columns.len() != self.columns.len();
        self.columns = result.columns;
        self.rows = Arc::new(result.rows);
        self.truncated = result.truncated;
        if columns_changed {
            let column_count = self.columns.len() + 1;
            let mut widths = vec![AbsoluteLength::Pixels(px(COLUMN_WIDTH)); column_count];
            widths[0] = AbsoluteLength::Pixels(px(ROW_NUMBER_WIDTH));
            let mut behaviors = vec![TableResizeBehavior::Resizable; column_count];
            behaviors[0] = TableResizeBehavior::None;
            self.column_widths.update(cx, |state, _| {
                *state = ResizableColumnsState::new(column_count, widths, behaviors);
            });
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.applied_filter = self.filter_editor.read(cx).text(cx);
        self.row_limit = DatabasePanelSettings::get_global(cx).page_size;
        self.focus_handle.focus(window, cx);
        self.load(false, cx);
    }

    fn load_more(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.row_limit += DatabasePanelSettings::get_global(cx).page_size;
        self.load(true, cx);
    }

    fn block_edit(&mut self, cx: &mut Context<Self>) -> bool {
        match self.edit_blocker() {
            Some(reason) => {
                self.message = Some((reason.into(), Color::Warning));
                cx.notify();
                true
            }
            None => false,
        }
    }

    fn cell_input(&self, cell: CellId) -> Option<&Option<CellInput>> {
        if cell.row < self.rows.len() {
            None
        } else {
            self.new_rows
                .get(cell.row - self.rows.len())
                .and_then(|row| row.get(cell.column))
        }
    }

    /// Text for a cell, whether it is null, and whether it has a staged change.
    fn cell_text(&self, cell: CellId) -> (SharedString, bool, bool) {
        if let Some(input) = self.edits.get(&cell) {
            return match input {
                Some(text) => (display_text(text), false, true),
                None => ("NULL".into(), true, true),
            };
        }
        if cell.row >= self.rows.len() {
            return match self.cell_input(cell) {
                Some(Some(Some(text))) => (display_text(text), false, true),
                Some(Some(None)) => ("NULL".into(), true, true),
                _ => ("default".into(), true, false),
            };
        }
        match self.rows.get(cell.row).and_then(|row| row.get(cell.column)) {
            Some(Value::Null) | None => ("NULL".into(), true, false),
            Some(value) => (display_text(&value.to_string()), false, false),
        }
    }

    fn editable_text(&self, cell: CellId) -> String {
        if let Some(input) = self.edits.get(&cell) {
            return input.clone().unwrap_or_default();
        }
        if cell.row >= self.rows.len() {
            return match self.cell_input(cell) {
                Some(Some(Some(text))) => text.clone(),
                _ => String::new(),
            };
        }
        match self.rows.get(cell.row).and_then(|row| row.get(cell.column)) {
            Some(Value::Null) | None => String::new(),
            Some(value) => value.to_string(),
        }
    }

    fn stage(&mut self, cell: CellId, input: CellInput) {
        if cell.row < self.rows.len() {
            let original = self.rows.get(cell.row).and_then(|row| row.get(cell.column));
            let unchanged = match (original, &input) {
                (Some(Value::Null), None) => true,
                (Some(value), Some(text)) => !value.is_null() && value.to_string() == *text,
                _ => false,
            };
            if unchanged {
                self.edits.remove(&cell);
            } else {
                self.edits.insert(cell, input);
            }
        } else if let Some(slot) = self
            .new_rows
            .get_mut(cell.row - self.rows.len())
            .and_then(|row| row.get_mut(cell.column))
        {
            *slot = Some(input);
        }
    }

    fn select_cell(&mut self, cell: CellId, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some_and(|editing| editing != cell) {
            self.commit_edit(window, cx);
        }
        self.selected = Some(cell);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn click_cell(
        &mut self,
        cell: CellId,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing == Some(cell) {
            return;
        }
        self.select_cell(cell, window, cx);
        if event.click_count() == 2 {
            self.start_edit(window, cx);
        }
    }

    fn start_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell) = self.selected else {
            return;
        };
        if self.block_edit(cx) || self.deleted_rows.contains(&cell.row) {
            return;
        }
        let text = self.editable_text(cell);
        self.cell_editor
            .update(cx, |editor, cx| editor.set_text(text, window, cx));
        self.editing = Some(cell);
        self.cell_editor.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn commit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell) = self.editing.take() else {
            return;
        };
        let text = self.cell_editor.read(cx).text(cx);
        self.stage(cell, Some(text));
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            self.focus_handle.focus(window, cx);
            cx.notify();
        }
    }

    fn set_null(&mut self, cx: &mut Context<Self>) {
        let Some(cell) = self.selected else {
            return;
        };
        if self.block_edit(cx) || self.deleted_rows.contains(&cell.row) {
            return;
        }
        self.editing = None;
        self.stage(cell, None);
        cx.notify();
    }

    fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.block_edit(cx) {
            return;
        }
        self.commit_edit(window, cx);
        self.new_rows.push(vec![None; self.columns.len()]);
        self.selected = Some(CellId {
            row: self.total_rows() - 1,
            column: 0,
        });
        cx.notify();
    }

    fn delete_row(&mut self, cx: &mut Context<Self>) {
        let Some(cell) = self.selected else {
            return;
        };
        if self.block_edit(cx) {
            return;
        }
        self.editing = None;
        if cell.row >= self.rows.len() {
            let index = cell.row - self.rows.len();
            if index < self.new_rows.len() {
                self.new_rows.remove(index);
            }
            self.selected = None;
        } else if !self.deleted_rows.remove(&cell.row) {
            self.deleted_rows.insert(cell.row);
        }
        cx.notify();
    }

    fn revert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_changes();
        self.selected = None;
        self.message = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn move_selection(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            self.commit_edit(window, cx);
        }
        let row_count = self.total_rows();
        if row_count == 0 {
            return;
        }
        let cell = match self.selected {
            Some(cell) if down => CellId {
                row: (cell.row + 1).min(row_count - 1),
                column: cell.column,
            },
            Some(cell) => CellId {
                row: cell.row.saturating_sub(1),
                column: cell.column,
            },
            None => CellId { row: 0, column: 0 },
        };
        self.selected = Some(cell);
        cx.notify();
    }

    fn pending_statements(&self) -> Vec<(String, bool)> {
        let driver = self.source.driver;
        let key = self
            .primary_key_columns()
            .into_iter()
            .filter_map(|name| Some((self.column_index(&name)?, name)))
            .collect::<Vec<_>>();
        let key_of = |row: usize| {
            key.iter()
                .map(|(index, name)| {
                    let value = self
                        .rows
                        .get(row)
                        .and_then(|values| values.get(*index))
                        .cloned()
                        .unwrap_or(Value::Null);
                    (name.clone(), value)
                })
                .collect::<Vec<_>>()
        };
        let column_name = |index: usize| {
            self.columns
                .get(index)
                .map(|column| column.name.clone())
                .unwrap_or_default()
        };

        let mut changes_by_row: BTreeMap<usize, Vec<(usize, CellInput)>> = BTreeMap::new();
        for (cell, input) in &self.edits {
            if !self.deleted_rows.contains(&cell.row) {
                changes_by_row
                    .entry(cell.row)
                    .or_default()
                    .push((cell.column, input.clone()));
            }
        }

        let mut statements = Vec::new();
        for (row, mut changes) in changes_by_row {
            changes.sort_by_key(|(column, _)| *column);
            let changes = changes
                .into_iter()
                .map(|(column, input)| (column_name(column), input))
                .collect::<Vec<_>>();
            statements.push((
                update_statement(driver, &self.qualified_name, &changes, &key_of(row)),
                true,
            ));
        }
        for row in &self.deleted_rows {
            statements.push((
                delete_statement(driver, &self.qualified_name, &key_of(*row)),
                true,
            ));
        }
        for new_row in &self.new_rows {
            let values = new_row
                .iter()
                .enumerate()
                .filter_map(|(column, input)| Some((column_name(column), input.clone()?)))
                .collect::<Vec<_>>();
            statements.push((
                insert_statement(driver, &self.qualified_name, &values),
                false,
            ));
        }
        statements
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_edit(window, cx);
        if self.is_busy() || self.pending_change_count() == 0 || self.block_edit(cx) {
            return;
        }
        let statements = self.pending_statements();
        let change_count = self.pending_change_count();
        let connection = self.connection.take();
        let source = self.source.clone();
        self.activity = Activity::Saving;
        self.message = None;
        cx.notify();

        self.running = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let mut connection = connected(connection, &source, cx).await?;
                Tokio::spawn_result(cx, async move {
                    let outcome = apply_in_transaction(connection.as_mut(), &statements).await;
                    anyhow::Ok((connection, outcome))
                })
                .await
            }
            .await;
            this.update(cx, |this, cx| {
                this.activity = Activity::Idle;
                match result {
                    Ok((connection, outcome)) => {
                        this.connection = Some(connection);
                        match outcome {
                            Ok(()) => {
                                this.load(false, cx);
                                let noun = if change_count == 1 {
                                    "change"
                                } else {
                                    "changes"
                                };
                                this.message = Some((
                                    format!("Saved {change_count} {noun}").into(),
                                    Color::Success,
                                ));
                            }
                            Err(error) => {
                                this.message = Some((format!("{error:#}").into(), Color::Error))
                            }
                        }
                    }
                    Err(error) => this.message = Some((format!("{error:#}").into(), Color::Error)),
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn export(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        let rows = if self.truncated {
            ExportRows::Requery {
                source: self.source.clone(),
                sql: self.select_sql(),
            }
        } else {
            ExportRows::Loaded {
                columns: self.columns.clone(),
                rows: self.rows.clone(),
            }
        };
        let task = export_results(
            format,
            self.source.driver,
            self.qualified_name.clone(),
            &self.table_name,
            rows,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.message = match result {
                    Ok(Some((path, row_count))) => Some((
                        format!("Exported {row_count} rows to {}", path.display()).into(),
                        Color::Success,
                    )),
                    Ok(None) => None,
                    Err(error) => Some((format!("Export failed: {error:#}").into(), Color::Error)),
                };
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pending = self.pending_change_count();
        let busy = self.is_busy();
        let can_edit = self.edit_blocker().is_none();
        let has_selection = self.selected.is_some();
        h_flex()
            .px_2()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Icon::new(IconName::Table)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(Label::new(format!(
                "{}.{}",
                self.namespace, self.table_name
            )))
            .child(
                Label::new(self.source.name.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(rems(10.))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .child(self.filter_editor.clone()),
            )
            .child(
                IconButton::new("refresh-table-data", IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .disabled(busy)
                    .tooltip(Tooltip::text("Reload (discards staged changes)"))
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
            )
            .child(
                IconButton::new("add-table-row", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .disabled(busy || !can_edit)
                    .tooltip(Tooltip::text("Add Row"))
                    .on_click(cx.listener(|this, _, window, cx| this.add_row(window, cx))),
            )
            .child(
                IconButton::new("delete-table-row", IconName::Trash)
                    .icon_size(IconSize::Small)
                    .disabled(busy || !can_edit || !has_selection)
                    .tooltip(Tooltip::text("Delete Selected Row (again to restore)"))
                    .on_click(cx.listener(|this, _, _window, cx| this.delete_row(cx))),
            )
            .child(
                Button::new("set-cell-null", "NULL")
                    .label_size(LabelSize::Small)
                    .disabled(busy || !can_edit || !has_selection)
                    .tooltip(Tooltip::text("Set the Selected Cell to NULL"))
                    .on_click(cx.listener(|this, _, _window, cx| this.set_null(cx))),
            )
            .when(pending > 0, |this| {
                this.child(
                    Label::new(format!("{pending} pending"))
                        .size(LabelSize::Small)
                        .color(Color::Modified),
                )
                .child(
                    Button::new("revert-table-changes", "Revert")
                        .label_size(LabelSize::Small)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| this.revert(window, cx))),
                )
                .child(
                    Button::new("submit-table-changes", "Submit")
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Filled)
                        .disabled(busy)
                        .tooltip(Tooltip::for_action_title("Save Changes", &SubmitChanges))
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                )
            })
            .child(export_menu(
                "export-table-data",
                cx.weak_entity(),
                Self::export,
            ))
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let summary = match self.activity {
            Activity::Loading => "Loading…".to_string(),
            Activity::Saving => "Saving…".to_string(),
            Activity::Idle => {
                let more = if self.truncated { "+" } else { "" };
                format!("{}{more} rows", self.rows.len())
            }
        };
        h_flex()
            .px_2()
            .py_0p5()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Label::new(summary)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .when(self.truncated && !self.is_busy(), |this| {
                this.child(
                    Button::new("load-more-table-data", "Load More")
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, _window, cx| this.load_more(cx))),
                )
            })
            .when_some(self.message.clone(), |this, (message, color)| {
                this.child(
                    div().min_w_0().flex_1().child(
                        Label::new(message)
                            .size(LabelSize::Small)
                            .color(color)
                            .truncate(),
                    ),
                )
            })
    }

    fn render_row(&self, row: usize, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.theme().colors();
        let status = cx.theme().status();
        let is_new = row >= self.rows.len();
        let is_deleted = self.deleted_rows.contains(&row);
        let row_background = if is_deleted {
            Some(status.deleted_background)
        } else if is_new {
            Some(status.created_background)
        } else {
            None
        };
        let column_count = self.columns.len();

        let mut cells = Vec::with_capacity(column_count + 1);
        cells.push(
            div()
                .size_full()
                .px_1()
                .when_some(row_background, |this, color| this.bg(color))
                .child(
                    Label::new(if is_new {
                        "+".to_string()
                    } else {
                        (row + 1).to_string()
                    })
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .into_any_element(),
        );
        for column in 0..column_count {
            let cell = CellId { row, column };
            if self.editing == Some(cell) {
                cells.push(
                    div()
                        .size_full()
                        .px_1()
                        .border_1()
                        .border_color(colors.border_focused)
                        .child(self.cell_editor.clone())
                        .into_any_element(),
                );
                continue;
            }
            let (text, is_null, is_edited) = self.cell_text(cell);
            let background = if self.selected == Some(cell) {
                Some(colors.element_selected)
            } else if is_edited && !is_new {
                Some(status.modified_background)
            } else {
                row_background
            };
            let text_color = if is_null {
                colors.text_muted
            } else {
                colors.text
            };
            cells.push(
                div()
                    .id(ElementId::NamedInteger(
                        "table-data-cell".into(),
                        (row * column_count + column) as u64,
                    ))
                    .size_full()
                    .px_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_buffer(cx)
                    .text_color(text_color)
                    .when(is_null, |this| this.italic())
                    .when_some(background, |this, color| this.bg(color))
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        this.click_cell(cell, event, window, cx)
                    }))
                    .child(text)
                    .into_any_element(),
            );
        }
        cells
    }

    fn render_grid(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.columns.is_empty() {
            let text = match self.activity {
                Activity::Idle => "No columns to show",
                Activity::Loading | Activity::Saving => "Loading…",
            };
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(Label::new(text).color(Color::Muted))
                .into_any_element();
        }
        let key = self.primary_key_columns();
        let mut headers = Vec::with_capacity(self.columns.len() + 1);
        headers.push(div().into_any_element());
        for column in &self.columns {
            let mut detail = column.type_name.to_lowercase();
            if key.contains(&column.name) {
                detail = if detail.is_empty() {
                    "pk".to_string()
                } else {
                    format!("{detail} · pk")
                };
            }
            headers.push(
                h_flex()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        Label::new(column.name.clone())
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .when(!detail.is_empty(), |this| {
                        this.child(
                            Label::new(detail)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .into_any_element(),
            );
        }
        DataTable::new(self.columns.len() + 1)
            .interactable(&self.interaction_state)
            .width_config(ColumnWidthConfig::Resizable(self.column_widths.clone()))
            .header(headers)
            .pin_cols(1)
            .uniform_list(
                "table-data-rows",
                self.total_rows(),
                cx.processor(|this, range: Range<usize>, _window, cx| {
                    range.map(|row| this.render_row(row, cx)).collect()
                }),
            )
            .into_any_element()
    }
}

impl Render for TableDataEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DatabaseTableEditor")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this.editing.is_some() {
                    this.commit_edit(window, cx);
                } else if this.filter_editor.focus_handle(cx).is_focused(window) {
                    this.refresh(window, cx);
                } else {
                    this.start_edit(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                if this.editing.is_some() {
                    this.cancel_edit(window, cx);
                } else {
                    this.focus_handle.focus(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                this.move_selection(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.move_selection(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SubmitChanges, window, cx| this.submit(window, cx)))
            .on_action(cx.listener(|this, _: &RevertChanges, window, cx| this.revert(window, cx)))
            .on_action(cx.listener(|this, _: &RefreshData, window, cx| this.refresh(window, cx)))
            .child(self.render_toolbar(cx))
            .child(self.render_status(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(self.render_grid(cx)),
            )
    }
}

impl Item for TableDataEditor {
    type Event = ();

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.table_name.clone().into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Table))
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(
            format!(
                "{}.{} · {}",
                self.namespace, self.table_name, self.source.name
            )
            .into(),
        )
    }
}
