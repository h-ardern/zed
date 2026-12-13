use crate::{
    CancelQuery, Commit, DataSourceStore, DatabasePanelSettings, ExportRows, Rollback, RunAll,
    RunStatement, ShowHistory,
    completion_provider::SchemaCompletionProvider,
    export_menu, export_results,
    history::{HistoryEntry, HistoryPicker, QueryHistory, now_timestamp},
    open_connection,
    sqlite_file::SqliteFile,
};
use database_core::{
    Connection, DataSource, ExecuteOptions, ExportFormat, QueryResult, ResultColumn, Value,
    is_read_only_query, qualified_table_name, split_statements, statement_at, table_references,
};
use editor::Editor;
use gpui::{Entity, EntityId, EventEmitter, FocusHandle, Focusable, Task, TaskExt as _};
use gpui_tokio::Tokio;
use language::Buffer;
use project::Project;
use settings::Settings as _;
use std::{
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tabular_data_preview::{
    TableView,
    types::{TableCell, TableLikeContent},
};
use ui::{Tooltip, prelude::*, table_row::TableRow};
use util::ResultExt as _;
use workspace::{
    Workspace,
    item::{Item, ItemBufferKind},
};

/// Longest cell text shown in the grid; longer values are cut so one huge value cannot stall
/// rendering.
const MAX_CELL_CHARS: usize = 1000;

enum Outcome {
    Rows {
        table: Entity<TableView>,
        columns: Vec<ResultColumn>,
        rows: Arc<Vec<Vec<Value>>>,
        truncated: bool,
    },
    Affected(u64),
    Message(SharedString),
    Failed(SharedString),
}

struct StatementRun {
    sql: String,
    outcome: Outcome,
    elapsed: Duration,
}

/// A SQL editor bound to one data source, with the results of the last run below it.
pub struct DatabaseConsole {
    source: DataSource,
    file: Option<Entity<SqliteFile>>,
    buffer: Entity<Buffer>,
    editor: Entity<Editor>,
    /// Kept open between runs so session state (temporary tables, `SET` variables, open
    /// transactions) carries over. It is moved into the running task while a query executes.
    connection: Option<Box<dyn Connection>>,
    runs: Vec<StatementRun>,
    active_run: usize,
    running: Option<Task<()>>,
    is_running: bool,
    progress: Option<SharedString>,
    /// In manual-commit mode a transaction is opened before the first statement and stays
    /// open until committed or rolled back.
    manual_commit: bool,
    in_transaction: bool,
    notice: Option<(SharedString, Color)>,
}

impl EventEmitter<()> for DatabaseConsole {}

impl Focusable for DatabaseConsole {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

/// Whether a statement opens (`Some(true)`) or closes (`Some(false)`) a transaction.
fn transaction_effect(statement: &str) -> Option<bool> {
    let mut words = statement
        .split(|character: char| !character.is_ascii_alphabetic())
        .filter(|word| !word.is_empty())
        .map(|word| word.to_ascii_lowercase());
    let first = words.next()?;
    let second = words.next();
    match first.as_str() {
        "begin" | "start" => Some(true),
        // `ROLLBACK TO SAVEPOINT` keeps the transaction open.
        "rollback" if second.as_deref() == Some("to") => None,
        "commit" | "rollback" | "end" => Some(false),
        _ => None,
    }
}

impl DatabaseConsole {
    pub fn new(
        source: DataSource,
        project: Entity<Project>,
        initial_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let buffer = cx.new(|cx| Buffer::local(initial_text, cx));
        let languages = project.read(cx).languages().clone();
        buffer.update(cx, |buffer, _| {
            buffer.set_language_registry(languages.clone())
        });
        cx.spawn({
            let buffer = buffer.clone();
            async move |_, cx| {
                let language = languages.language_for_name("SQL").await?;
                buffer.update(cx, |buffer, cx| buffer.set_language(Some(language), cx));
                anyhow::Ok(())
            }
        })
        .detach_and_log_err(cx);

        DataSourceStore::global(cx).update(cx, |store, cx| store.ensure_schema(&source, cx));
        let editor = cx.new(|cx| {
            let mut editor = Editor::for_buffer(buffer.clone(), None, window, cx);
            editor.set_placeholder_text("SELECT …", window, cx);
            editor.set_completion_provider(Some(Rc::new(SchemaCompletionProvider {
                source: source.clone(),
            })));
            editor
        });

        Self {
            source,
            file: None,
            buffer,
            editor,
            connection: None,
            runs: Vec::new(),
            active_run: 0,
            running: None,
            is_running: false,
            progress: None,
            manual_commit: false,
            in_transaction: false,
            notice: None,
        }
    }

    pub(crate) fn with_file(mut self, file: Entity<SqliteFile>) -> Self {
        self.file = Some(file);
        self
    }

    pub fn source(&self) -> &DataSource {
        &self.source
    }

    /// Adds `sql` to the end of the console, or fills it when empty.
    pub fn insert_sql(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            if editor.text(cx).trim().is_empty() {
                editor.set_text(sql, window, cx);
            } else {
                editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
                editor.insert(&format!("\n\n{sql}"), window, cx);
            }
        });
        self.editor.focus_handle(cx).focus(window, cx);
    }

    /// Runs the selection, or the statement under the cursor when nothing is selected.
    pub fn run_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selection = self.editor.update(cx, |editor, cx| {
            editor
                .selections
                .newest_adjusted(&editor.display_snapshot(cx))
                .range()
        });
        let snapshot = self.buffer.read(cx).snapshot();
        let text = snapshot.text();
        let start = snapshot.point_to_offset(selection.start);
        let end = snapshot.point_to_offset(selection.end);

        let statements = if start < end {
            text.get(start..end)
                .map(|selected| {
                    split_statements(selected)
                        .into_iter()
                        .filter_map(|range| selected.get(range).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            statement_at(&text, start)
                .and_then(|range| text.get(range))
                .map(|statement| vec![statement.to_string()])
                .unwrap_or_default()
        };
        self.run_statements(statements, window, cx);
    }

    pub fn run_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.buffer.read(cx).text();
        let statements = split_statements(&text)
            .into_iter()
            .filter_map(|range| text.get(range).map(str::to_string))
            .collect();
        self.run_statements(statements, window, cx);
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if !self.is_running {
            return;
        }
        // Dropping the task aborts the query on the Tokio side. The connection went down with
        // it because its state is unknown after an interrupted query; the next run reconnects.
        self.running = None;
        self.is_running = false;
        self.progress = None;
        self.connection = None;
        let message = if std::mem::take(&mut self.in_transaction) {
            "Cancelled; the open transaction was rolled back"
        } else {
            "Cancelled"
        };
        self.push_run(
            String::new(),
            Outcome::Failed(message.into()),
            Duration::ZERO,
        );
        cx.notify();
    }

    fn set_manual_commit(&mut self, manual_commit: bool, cx: &mut Context<Self>) {
        if !self.in_transaction {
            self.manual_commit = manual_commit;
            cx.notify();
        }
    }

    fn end_transaction(&mut self, commit: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_running || !self.in_transaction {
            return;
        }
        let Some(mut connection) = self.connection.take() else {
            self.in_transaction = false;
            cx.notify();
            return;
        };
        let label = if commit { "COMMIT" } else { "ROLLBACK" };
        self.is_running = true;
        self.progress = Some(if commit {
            "Committing…".into()
        } else {
            "Rolling back…".into()
        });
        self.runs.clear();
        self.active_run = 0;
        cx.notify();

        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let started = Instant::now();
            let joined = Tokio::spawn_result(cx, async move {
                let result = if commit {
                    connection.commit().await
                } else {
                    connection.rollback().await
                };
                anyhow::Ok((connection, result))
            })
            .await;
            let elapsed = started.elapsed();
            this.update(cx, |this, cx| {
                let connection = match joined {
                    Ok((connection, Ok(()))) => {
                        this.in_transaction = false;
                        let message = if commit { "Committed" } else { "Rolled back" };
                        this.push_run(label.to_string(), Outcome::Message(message.into()), elapsed);
                        Some(connection)
                    }
                    Ok((connection, Err(error))) => {
                        this.push_run(
                            label.to_string(),
                            Outcome::Failed(format!("{error:#}").into()),
                            elapsed,
                        );
                        Some(connection)
                    }
                    Err(error) => {
                        this.push_run(
                            label.to_string(),
                            Outcome::Failed(format!("{error:#}").into()),
                            elapsed,
                        );
                        None
                    }
                };
                this.finish(connection, cx);
            })
            .log_err();
        }));
    }

    fn run_statements(
        &mut self,
        statements: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if statements.is_empty() || self.is_running {
            return;
        }
        self.runs.clear();
        self.active_run = 0;
        self.notice = None;
        self.execute(statements, None, window, cx);
    }

    fn load_more(&mut self, run_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = self.runs.get(run_index) else {
            return;
        };
        let Outcome::Rows { rows, .. } = &run.outcome else {
            return;
        };
        let page_size = DatabasePanelSettings::get_global(cx).page_size;
        let row_limit = rows.len() + page_size;
        let sql = run.sql.clone();
        self.execute(vec![sql], Some((run_index, row_limit)), window, cx);
    }

    /// Executes statements one after another, stopping at the first error. With `replace`, the
    /// single statement's result replaces the run at that index, fetching up to the given rows.
    fn execute(
        &mut self,
        statements: Vec<String>,
        replace: Option<(usize, usize)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page_size = DatabasePanelSettings::get_global(cx).page_size;
        let max_rows = replace.map_or(page_size, |(_, max_rows)| max_rows);
        let existing_connection = self.connection.take();
        let source = self.source.clone();
        let statement_count = statements.len();
        let begin_transaction = self.manual_commit && !self.in_transaction;
        self.is_running = true;
        self.progress = Some(if existing_connection.is_some() {
            "Running…".into()
        } else {
            "Connecting…".into()
        });
        cx.notify();

        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let mut connection = match existing_connection {
                Some(connection) => connection,
                None => match open_connection(&source, None, cx).await {
                    Ok(connection) => connection,
                    Err(error) => {
                        this.update(cx, |this, cx| {
                            this.push_run(
                                String::new(),
                                Outcome::Failed(format!("Could not connect: {error:#}").into()),
                                Duration::ZERO,
                            );
                            this.finish(None, cx);
                        })
                        .log_err();
                        return;
                    }
                },
            };

            if begin_transaction {
                let joined = Tokio::spawn_result(cx, async move {
                    let result = connection.begin().await;
                    anyhow::Ok((connection, result))
                })
                .await;
                let (returned_connection, error) = match joined {
                    Ok((returned_connection, Ok(()))) => (Some(returned_connection), None),
                    Ok((returned_connection, Err(error))) => {
                        (Some(returned_connection), Some(error))
                    }
                    Err(error) => (None, Some(error)),
                };
                match (returned_connection, error) {
                    (Some(returned_connection), None) => {
                        connection = returned_connection;
                        this.update(cx, |this, cx| {
                            this.in_transaction = true;
                            cx.notify();
                        })
                        .log_err();
                    }
                    (returned_connection, error) => {
                        let error = error.map_or_else(String::new, |error| format!("{error:#}"));
                        this.update(cx, |this, cx| {
                            this.push_run(
                                "BEGIN".to_string(),
                                Outcome::Failed(
                                    format!("Could not start a transaction: {error}").into(),
                                ),
                                Duration::ZERO,
                            );
                            this.finish(returned_connection, cx);
                        })
                        .log_err();
                        return;
                    }
                }
            }

            for (index, sql) in statements.into_iter().enumerate() {
                this.update(cx, |this, cx| {
                    this.progress = Some(if statement_count > 1 {
                        format!("Running statement {} of {statement_count}…", index + 1).into()
                    } else {
                        "Running…".into()
                    });
                    cx.notify();
                })
                .log_err();

                let started = Instant::now();
                let task_sql = sql.clone();
                let joined = Tokio::spawn_result(cx, async move {
                    let result = connection
                        .execute(
                            &task_sql,
                            ExecuteOptions {
                                max_rows: Some(max_rows),
                            },
                        )
                        .await;
                    anyhow::Ok((connection, result))
                })
                .await;
                let elapsed = started.elapsed();

                let result = match joined {
                    Ok((returned_connection, result)) => {
                        connection = returned_connection;
                        result
                    }
                    Err(error) => {
                        this.update(cx, |this, cx| {
                            this.push_run(
                                sql,
                                Outcome::Failed(format!("{error:#}").into()),
                                elapsed,
                            );
                            this.finish(None, cx);
                        })
                        .log_err();
                        return;
                    }
                };
                let failed = result.is_err();
                let pushed = this.update_in(cx, |this, window, cx| {
                    if replace.is_none() {
                        this.record_history(&sql, &result, elapsed, cx);
                    }
                    if !failed && let Some(in_transaction) = transaction_effect(&sql) {
                        this.in_transaction = in_transaction;
                    }
                    let run = StatementRun::new(sql, result, elapsed, window, cx);
                    match replace.and_then(|(run_index, _)| this.runs.get_mut(run_index)) {
                        Some(existing) => *existing = run,
                        None => this.runs.push(run),
                    }
                    if failed || replace.is_none() {
                        this.active_run = match replace {
                            Some((run_index, _)) => run_index,
                            None => this.runs.len().saturating_sub(1),
                        };
                    }
                    cx.notify();
                });
                if pushed.is_err() || failed {
                    break;
                }
            }

            this.update(cx, |this, cx| this.finish(Some(connection), cx))
                .log_err();
        }));
    }

    fn record_history(
        &self,
        sql: &str,
        result: &anyhow::Result<QueryResult>,
        elapsed: Duration,
        cx: &mut App,
    ) {
        let outcome = match result {
            Ok(result) if !result.columns.is_empty() => {
                let more = if result.truncated { "+" } else { "" };
                format!("{}{more} rows", result.rows.len())
            }
            Ok(result) => format!("{} affected", result.rows_affected),
            Err(_) => "error".to_string(),
        };
        let entry = HistoryEntry {
            source_id: self.source.id.clone(),
            source_name: self.source.name.clone(),
            sql: sql.trim().to_string(),
            executed_at: now_timestamp(),
            elapsed_ms: elapsed.as_millis().try_into().unwrap_or(u64::MAX),
            outcome,
        };
        QueryHistory::global(cx).update(cx, |history, cx| history.record(entry, cx));
    }

    fn push_run(&mut self, sql: String, outcome: Outcome, elapsed: Duration) {
        self.runs.push(StatementRun {
            sql,
            outcome,
            elapsed,
        });
        self.active_run = self.runs.len().saturating_sub(1);
    }

    /// Takes the connection back after a run. Without one, any open transaction is gone.
    fn finish(&mut self, connection: Option<Box<dyn Connection>>, cx: &mut Context<Self>) {
        if connection.is_none() {
            self.in_transaction = false;
        }
        self.connection = connection;
        self.is_running = false;
        self.progress = None;
        cx.notify();
    }

    fn show_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = Workspace::for_window(window, cx) else {
            return;
        };
        let console = cx.weak_entity();
        let source_id = self.source.id.clone();
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                HistoryPicker::new(console, &source_id, window, cx)
            });
        });
    }

    fn export(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        let Some(run) = self.runs.get(self.active_run) else {
            return;
        };
        let Outcome::Rows {
            columns,
            rows,
            truncated,
            ..
        } = &run.outcome
        else {
            return;
        };
        let driver = self.source.driver;
        let reference = table_references(&run.sql).into_iter().next();
        let file_stem = reference.as_ref().map_or_else(
            || "query_result".to_string(),
            |reference| reference.table.clone(),
        );
        let table_name = match &reference {
            Some(reference) => match &reference.namespace {
                Some(namespace) => qualified_table_name(driver, namespace, &reference.table),
                None => driver.quote_identifier(&reference.table),
            },
            None => driver.quote_identifier("query_result"),
        };
        let export_rows = if *truncated && is_read_only_query(&run.sql) {
            ExportRows::Requery {
                source: self.source.clone(),
                sql: run.sql.clone(),
            }
        } else {
            ExportRows::Loaded {
                columns: columns.clone(),
                rows: rows.clone(),
            }
        };
        let task = export_results(format, driver, table_name, &file_stem, export_rows, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.notice = match result {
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

    fn render_transaction_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_running;
        h_flex().gap_1().map(|this| {
            if self.in_transaction {
                this.child(
                    Label::new("Transaction open")
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                )
                .child(
                    Button::new("commit-transaction", "Commit")
                        .label_size(LabelSize::Small)
                        .disabled(busy)
                        .tooltip(Tooltip::for_action_title("Commit Transaction", &Commit))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.end_transaction(true, window, cx)
                        })),
                )
                .child(
                    Button::new("rollback-transaction", "Rollback")
                        .label_size(LabelSize::Small)
                        .disabled(busy)
                        .tooltip(Tooltip::for_action_title(
                            "Roll Back Transaction",
                            &Rollback,
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.end_transaction(false, window, cx)
                        })),
                )
            } else {
                this.child(
                    Button::new("auto-commit", "Auto-commit")
                        .label_size(LabelSize::Small)
                        .toggle_state(!self.manual_commit)
                        .tooltip(Tooltip::text(
                            "Each statement is committed when it finishes",
                        ))
                        .on_click(
                            cx.listener(|this, _, _window, cx| this.set_manual_commit(false, cx)),
                        ),
                )
                .child(
                    Button::new("manual-commit", "Manual")
                        .label_size(LabelSize::Small)
                        .toggle_state(self.manual_commit)
                        .tooltip(Tooltip::text(
                            "Statements run in a transaction until you commit or roll back",
                        ))
                        .on_click(
                            cx.listener(|this, _, _window, cx| this.set_manual_commit(true, cx)),
                        ),
                )
            }
        })
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px_2()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Icon::new(IconName::DatabaseZap)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(Label::new(self.source.name.clone()))
            .child(
                Label::new(self.source.location())
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .child(div().flex_1())
            .when_some(self.progress.clone(), |this, progress| {
                this.child(
                    Label::new(progress)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .child(self.render_transaction_controls(cx))
            .child(
                IconButton::new("query-history", IconName::HistoryRerun)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::for_action_title("Query History", &ShowHistory))
                    .on_click(cx.listener(|this, _, window, cx| this.show_history(window, cx))),
            )
            .map(|this| {
                if self.is_running {
                    this.child(
                        Button::new("cancel-query", "Cancel")
                            .start_icon(Icon::new(IconName::Stop).size(IconSize::Small))
                            .on_click(cx.listener(|this, _, _window, cx| this.cancel(cx))),
                    )
                } else {
                    this.child(
                        Button::new("run-statement", "Run")
                            .start_icon(
                                Icon::new(IconName::PlayFilled)
                                    .size(IconSize::Small)
                                    .color(Color::Success),
                            )
                            .tooltip(Tooltip::for_action_title(
                                "Run Selection or Statement at Cursor",
                                &RunStatement,
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.run_current(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("run-all", "Run All")
                            .on_click(cx.listener(|this, _, window, cx| this.run_all(window, cx))),
                    )
                }
            })
    }

    fn render_results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(active) = self.runs.get(self.active_run) else {
            return v_flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .child(
                    Label::new("Run a statement to see its results here")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                );
        };

        let tabs = (self.runs.len() > 1).then(|| {
            h_flex()
                .gap_1()
                .flex_wrap()
                .children(self.runs.iter().enumerate().map(|(index, run)| {
                    let (label, color) = match &run.outcome {
                        Outcome::Rows { rows, .. } => (
                            format!("{}: {} rows", index + 1, rows.len()),
                            Color::Default,
                        ),
                        Outcome::Affected(count) => {
                            (format!("{}: {count} affected", index + 1), Color::Default)
                        }
                        Outcome::Message(message) => {
                            (format!("{}: {message}", index + 1), Color::Default)
                        }
                        Outcome::Failed(_) => (format!("{}: error", index + 1), Color::Error),
                    };
                    Button::new(("statement-result", index), label)
                        .label_size(LabelSize::Small)
                        .color(color)
                        .toggle_state(index == self.active_run)
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            this.active_run = index;
                            cx.notify();
                        }))
                }))
        });

        let elapsed = format_elapsed(active.elapsed);
        let summary = match &active.outcome {
            Outcome::Rows {
                rows, truncated, ..
            } => {
                let more = if *truncated { "+" } else { "" };
                format!("{}{more} rows · {elapsed}", rows.len())
            }
            Outcome::Affected(count) => format!("{count} rows affected · {elapsed}"),
            Outcome::Message(message) => format!("{message} · {elapsed}"),
            Outcome::Failed(_) => format!("Failed · {elapsed}"),
        };
        let has_rows = matches!(active.outcome, Outcome::Rows { .. });
        let can_load_more = matches!(
            active.outcome,
            Outcome::Rows {
                truncated: true,
                ..
            }
        ) && is_read_only_query(&active.sql)
            && !self.is_running;
        let active_index = self.active_run;

        let content = match &active.outcome {
            Outcome::Rows { table, .. } => div().flex_1().min_h_0().child(table.clone()),
            Outcome::Affected(count) => div()
                .flex_1()
                .p_3()
                .child(Label::new(format!("{count} rows affected"))),
            Outcome::Message(message) => div().flex_1().p_3().child(Label::new(message.clone())),
            Outcome::Failed(message) => div().flex_1().p_3().child(
                Label::new(if message.is_empty() {
                    SharedString::from("Failed")
                } else {
                    message.clone()
                })
                .color(Color::Error),
            ),
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                v_flex()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .children(tabs)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(summary)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .when(can_load_more, |this| {
                                this.child(
                                    Button::new("load-more", "Load More")
                                        .label_size(LabelSize::Small)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.load_more(active_index, window, cx)
                                        })),
                                )
                            })
                            .child(div().min_w_0().flex_1().children(self.notice.clone().map(
                                |(notice, color)| {
                                    Label::new(notice)
                                        .size(LabelSize::Small)
                                        .color(color)
                                        .truncate()
                                },
                            )))
                            .when(has_rows, |this| {
                                this.child(export_menu(
                                    "export-console-results",
                                    cx.weak_entity(),
                                    Self::export,
                                ))
                            }),
                    ),
            )
            .child(content)
    }
}

impl StatementRun {
    fn new(
        sql: String,
        result: anyhow::Result<QueryResult>,
        elapsed: Duration,
        window: &mut Window,
        cx: &mut Context<DatabaseConsole>,
    ) -> Self {
        let outcome = match result {
            Ok(result) if !result.columns.is_empty() => {
                let truncated = result.truncated;
                let columns = result.columns;
                let rows = Arc::new(result.rows);
                let content = table_content(&columns, &rows);
                let table = cx.new(|cx| TableView::new(window, cx));
                table.update(cx, |table, cx| table.set_contents(content, cx));
                Outcome::Rows {
                    table,
                    columns,
                    rows,
                    truncated,
                }
            }
            Ok(result) => Outcome::Affected(result.rows_affected),
            Err(error) => Outcome::Failed(format!("{error:#}").into()),
        };
        Self {
            sql,
            outcome,
            elapsed,
        }
    }
}

fn table_content(columns: &[ResultColumn], rows: &[Vec<Value>]) -> TableLikeContent {
    let column_count = columns.len();
    let headers = columns
        .iter()
        .map(|column| TableCell::Generated(column.name.clone().into()))
        .collect();
    let rows = rows
        .iter()
        .filter_map(|row| {
            let cells = row
                .iter()
                .map(|value| TableCell::Generated(cell_text(value)))
                .collect();
            TableRow::try_from_vec(cells, column_count).log_err()
        })
        .collect();
    TableLikeContent {
        number_of_cols: column_count,
        headers: TableRow::from_vec(headers, column_count),
        rows,
        line_numbers: Vec::new(),
    }
}

fn cell_text(value: &Value) -> SharedString {
    let text = value.to_string();
    match text.char_indices().nth(MAX_CELL_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]).into(),
        None => text.into(),
    }
}

fn format_elapsed(elapsed: Duration) -> String {
    if elapsed < Duration::from_secs(1) {
        format!("{} ms", elapsed.as_millis())
    } else {
        format!("{:.2} s", elapsed.as_secs_f64())
    }
}

impl Render for DatabaseConsole {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DatabaseConsole")
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(
                cx.listener(|this, _: &RunStatement, window, cx| this.run_current(window, cx)),
            )
            .on_action(cx.listener(|this, _: &RunAll, window, cx| this.run_all(window, cx)))
            .on_action(cx.listener(|this, _: &CancelQuery, _window, cx| this.cancel(cx)))
            .on_action(
                cx.listener(|this, _: &Commit, window, cx| this.end_transaction(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &Rollback, window, cx| {
                    this.end_transaction(false, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ShowHistory, window, cx| this.show_history(window, cx)),
            )
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .flex_none()
                    .h(relative(0.4))
                    .w_full()
                    .child(self.editor.clone()),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(self.render_results(cx)),
            )
    }
}

impl Item for DatabaseConsole {
    type Event = ();

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.source.name.clone().into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::DatabaseZap))
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(
            format!(
                "{} console · {}",
                self.source.driver.display_name(),
                self.source.location()
            )
            .into(),
        )
    }

    fn buffer_kind(&self, _cx: &App) -> ItemBufferKind {
        if self.file.is_some() {
            ItemBufferKind::Singleton
        } else {
            ItemBufferKind::None
        }
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        callback: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        if let Some(file) = &self.file {
            callback(file.entity_id(), file.read(cx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transaction_effect() {
        assert_eq!(transaction_effect("BEGIN"), Some(true));
        assert_eq!(transaction_effect("start transaction"), Some(true));
        assert_eq!(transaction_effect("COMMIT"), Some(false));
        assert_eq!(transaction_effect("rollback to savepoint a"), None);
        assert_eq!(transaction_effect("select 1"), None);
    }
}
