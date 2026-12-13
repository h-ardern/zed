mod completion_provider;
mod console;
mod data_source_modal;
mod database_panel;
mod history;
mod sqlite_file;
mod table_editor;

pub use console::DatabaseConsole;
pub use database_panel::DatabasePanel;
pub use table_editor::TableDataEditor;

use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use database_core::{
    Connection, DataSource, DataSourceId, Driver, ExecuteOptions, ExportFormat, ResultColumn,
    Schema, Value,
};
use db::kvp::KeyValueStore;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, Global, IntoElement, Pixels, Task,
    TaskExt as _, WeakEntity,
};
use gpui_tokio::Tokio;
use project::Project;
use settings::{DockSide, IntoGpui as _, RegisterSetting, Settings, SettingsLocation};
use std::{path::PathBuf, sync::Arc};
use ui::{Button, ContextMenu, Icon, IconName, IconSize, LabelSize, PopoverMenu, SharedString};
use util::{ResultExt as _, rel_path::RelPath};

gpui::actions!(
    database_panel,
    [
        /// Toggles focus on the database panel.
        ToggleFocus,
        /// Opens a dialog to add a new database connection.
        AddDataSource,
        /// Reloads data sources and clears every cached schema.
        RefreshAll,
    ]
);

gpui::actions!(
    database_console,
    [
        /// Runs the selected SQL, or the statement under the cursor when nothing is selected.
        RunStatement,
        /// Runs every statement in the console.
        RunAll,
        /// Cancels the running query and closes the console's connection.
        CancelQuery,
        /// Commits the console's open transaction.
        Commit,
        /// Rolls back the console's open transaction.
        Rollback,
        /// Shows previously run queries to insert into the console.
        ShowHistory,
    ]
);

gpui::actions!(
    database_table_editor,
    [
        /// Saves the staged edits, inserts and deletes in one transaction.
        SubmitChanges,
        /// Discards the staged edits, inserts and deletes.
        RevertChanges,
        /// Reloads the table's rows.
        RefreshData,
    ]
);

pub fn init(cx: &mut App) {
    DataSourceStore::init(cx);
    history::QueryHistory::init(cx);
    database_panel::init(cx);
    workspace::register_project_item::<DatabaseConsole>(cx);
}

#[derive(Clone, Debug, RegisterSetting)]
pub struct DatabasePanelSettings {
    pub button: bool,
    pub default_width: Pixels,
    pub dock: DockSide,
    pub page_size: usize,
}

impl Settings for DatabasePanelSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let panel = content.database_panel.clone().unwrap();
        Self {
            button: panel.button.unwrap(),
            default_width: panel.default_width.unwrap().into_gpui(),
            dock: panel.dock.unwrap(),
            page_size: (panel.page_size.unwrap() as usize).max(1),
        }
    }
}

/// The `data_sources` defined in settings, merged per worktree like other project settings.
#[derive(Clone, Debug, RegisterSetting)]
struct DataSourcesSettings(HashMap<Arc<str>, settings::DataSourceSettingsContent>);

impl Settings for DataSourcesSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self(content.project.data_sources.clone())
    }
}

const USER_DATA_SOURCES_KEY: &str = "database_ui-user-data-sources";

/// Data sources added through the UI. They are shared by every window and saved in Ded's
/// internal database; their passwords live in the system keychain.
pub struct DataSourceStore {
    user_sources: Vec<DataSource>,
    /// Schemas read so far, shared by the panel, consoles (for completions) and table editors.
    schemas: HashMap<DataSourceId, Arc<Schema>>,
    schema_loads: HashMap<DataSourceId, Task<()>>,
}

struct GlobalDataSourceStore(Entity<DataSourceStore>);

impl Global for GlobalDataSourceStore {}

impl DataSourceStore {
    /// Returns the shared store, creating it (and loading saved sources) on first use.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(store) = Self::try_global(cx) {
            return store;
        }
        Self::init(cx);
        cx.global::<GlobalDataSourceStore>().0.clone()
    }

    fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalDataSourceStore>()
            .map(|store| store.0.clone())
    }

    fn init(cx: &mut App) {
        if cx.has_global::<GlobalDataSourceStore>() {
            return;
        }
        let store = cx.new(|cx: &mut Context<Self>| {
            let kvp = KeyValueStore::global(cx);
            cx.spawn(async move |this, cx| {
                let saved = cx
                    .background_spawn(async move { kvp.read_kvp(USER_DATA_SOURCES_KEY) })
                    .await?;
                let saved_sources: Vec<DataSource> = match saved {
                    Some(json) => {
                        serde_json::from_str(&json).context("failed to parse saved data sources")?
                    }
                    None => Vec::new(),
                };
                this.update(cx, |this, cx| {
                    // Keep anything added while the saved list was still loading.
                    let added_meanwhile = std::mem::replace(&mut this.user_sources, saved_sources);
                    for source in added_meanwhile {
                        if !this.user_sources.iter().any(|saved| saved.id == source.id) {
                            this.user_sources.push(source);
                        }
                    }
                    cx.notify();
                })
            })
            .detach_and_log_err(cx);
            Self {
                user_sources: Vec::new(),
                schemas: HashMap::default(),
                schema_loads: HashMap::default(),
            }
        });
        cx.set_global(GlobalDataSourceStore(store));
    }

    pub fn user_sources(&self) -> &[DataSource] {
        &self.user_sources
    }

    pub fn schema(&self, id: &DataSourceId) -> Option<Arc<Schema>> {
        self.schemas.get(id).cloned()
    }

    pub fn set_schema(&mut self, id: DataSourceId, schema: Arc<Schema>, cx: &mut Context<Self>) {
        self.schema_loads.remove(&id);
        self.schemas.insert(id, schema);
        cx.notify();
    }

    pub fn forget_schema(&mut self, id: &DataSourceId) {
        self.schemas.remove(id);
        self.schema_loads.remove(id);
    }

    /// Reads the schema of `source` in the background unless it is known or being read.
    pub fn ensure_schema(&mut self, source: &DataSource, cx: &mut Context<Self>) {
        if self.schemas.contains_key(&source.id) || self.schema_loads.contains_key(&source.id) {
            return;
        }
        let task = cx.spawn({
            let source = source.clone();
            async move |this, cx| {
                let result = load_schema(&source, cx).await;
                this.update(cx, |this, cx| {
                    this.schema_loads.remove(&source.id);
                    if let Some(schema) = result.log_err() {
                        this.schemas.insert(source.id.clone(), Arc::new(schema));
                        cx.notify();
                    }
                })
                .log_err();
            }
        });
        self.schema_loads.insert(source.id.clone(), task);
    }

    pub fn save_user_source(&mut self, source: DataSource, cx: &mut Context<Self>) {
        self.forget_schema(&source.id);
        match self
            .user_sources
            .iter_mut()
            .find(|existing| existing.id == source.id)
        {
            Some(existing) => *existing = source,
            None => self.user_sources.push(source),
        }
        self.persist(cx);
        cx.notify();
    }

    pub fn remove_user_source(&mut self, id: &DataSourceId, cx: &mut Context<Self>) {
        self.forget_schema(id);
        self.user_sources.retain(|source| &source.id != id);
        self.persist(cx);
        cx.notify();
    }

    fn persist(&self, cx: &mut Context<Self>) {
        let Some(json) = serde_json::to_string(&self.user_sources).log_err() else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        cx.background_spawn(
            async move { kvp.write_kvp(USER_DATA_SOURCES_KEY.to_string(), json).await },
        )
        .detach_and_log_err(cx);
    }
}

/// Every data source visible in a project: those from settings (including each worktree's
/// `.zed/settings.json`), followed by those added through the UI.
pub fn data_sources_for_project(project: &Entity<Project>, cx: &App) -> Vec<DataSource> {
    let mut sources = Vec::new();
    let mut seen_names = HashSet::default();
    let mut add_from_settings =
        |settings: &DataSourcesSettings, base_directory: Option<&std::path::Path>| {
            let mut entries = settings.0.iter().collect::<Vec<_>>();
            entries.sort_by_key(|(name, _)| *name);
            for (name, content) in entries {
                if seen_names.insert(name.clone()) {
                    sources.push(DataSource::from_settings(name, content, base_directory));
                }
            }
        };

    let worktrees = project.read(cx).visible_worktrees(cx).collect::<Vec<_>>();
    if worktrees.is_empty() {
        add_from_settings(DataSourcesSettings::get_global(cx), None);
    }
    for worktree in worktrees {
        let worktree = worktree.read(cx);
        let location = SettingsLocation {
            worktree_id: worktree.id(),
            path: RelPath::empty(),
        };
        let root = worktree.abs_path();
        add_from_settings(
            DataSourcesSettings::get(Some(location), cx),
            Some(root.as_ref()),
        );
    }

    if let Some(store) = DataSourceStore::try_global(cx) {
        sources.extend(store.read(cx).user_sources().iter().cloned());
    }
    sources
}

pub(crate) async fn read_password(source: &DataSource, cx: &AsyncApp) -> Result<Option<String>> {
    if !source.needs_password() {
        return Ok(None);
    }
    let provider = cx.update(|cx| zed_credentials_provider::global(cx));
    let Some((_, password)) = provider
        .read_credentials(&source.credentials_url(), cx)
        .await?
    else {
        return Ok(None);
    };
    Ok(Some(
        String::from_utf8(password).context("the saved password is not valid UTF-8")?,
    ))
}

pub(crate) async fn write_password(
    source: &DataSource,
    password: &str,
    cx: &AsyncApp,
) -> Result<()> {
    let provider = cx.update(|cx| zed_credentials_provider::global(cx));
    provider
        .write_credentials(
            &source.credentials_url(),
            source.user.as_deref().unwrap_or_default(),
            password.as_bytes(),
            cx,
        )
        .await
}

pub(crate) async fn delete_password(source: &DataSource, cx: &AsyncApp) -> Result<()> {
    let provider = cx.update(|cx| zed_credentials_provider::global(cx));
    provider
        .delete_credentials(&source.credentials_url(), cx)
        .await
}

/// Opens a connection using the password saved in the keychain, if any. `password_override`
/// is used instead when given, so a dialog can test credentials before saving them.
pub(crate) async fn open_connection(
    source: &DataSource,
    password_override: Option<String>,
    cx: &AsyncApp,
) -> Result<Box<dyn Connection>> {
    let password = match password_override {
        Some(password) => Some(password),
        None => read_password(source, cx).await?,
    };
    let source = source.clone();
    Tokio::spawn_result(cx, async move {
        database_core::connect(&source, password.as_deref()).await
    })
    .await
}

/// Connects, reads the whole schema and disconnects.
pub(crate) async fn load_schema(source: &DataSource, cx: &AsyncApp) -> Result<Schema> {
    let mut connection = open_connection(source, None, cx).await?;
    Tokio::spawn_result(cx, async move {
        let schema = connection.introspect().await;
        connection.close().await.log_err();
        schema
    })
    .await
}

/// Runs one statement on a fresh connection without a row limit.
pub(crate) async fn fetch_all(
    source: &DataSource,
    sql: String,
    cx: &AsyncApp,
) -> Result<database_core::QueryResult> {
    let mut connection = open_connection(source, None, cx).await?;
    Tokio::spawn_result(cx, async move {
        let result = connection.execute(&sql, ExecuteOptions::default()).await;
        connection.close().await.log_err();
        result
    })
    .await
}

/// What to export: the rows already shown, or a read-only query to run again in full.
pub(crate) enum ExportRows {
    Loaded {
        columns: Vec<ResultColumn>,
        rows: Arc<Vec<Vec<Value>>>,
    },
    Requery {
        source: DataSource,
        sql: String,
    },
}

/// Asks where to save, then writes the rows there. Resolves to the saved path and row count,
/// or `None` when the user cancels.
pub(crate) fn export_results(
    format: ExportFormat,
    driver: Driver,
    table_name: String,
    file_stem: &str,
    rows: ExportRows,
    cx: &mut App,
) -> Task<Result<Option<(PathBuf, usize)>>> {
    let path_prompt = cx.prompt_for_new_path(
        util::paths::home_dir(),
        Some(&format!("{file_stem}.{}", format.extension())),
    );
    cx.spawn(async move |cx| {
        let Some(path) = path_prompt.await?? else {
            return Ok(None);
        };
        let (columns, rows) = match rows {
            ExportRows::Loaded { columns, rows } => (columns, rows),
            ExportRows::Requery { source, sql } => {
                let result = fetch_all(&source, sql, cx).await?;
                (result.columns, Arc::new(result.rows))
            }
        };
        cx.background_spawn(async move {
            let text = database_core::export(format, driver, &table_name, &columns, &rows);
            std::fs::write(&path, text)
                .with_context(|| format!("failed to write {}", path.display()))?;
            Ok(Some((path, rows.len())))
        })
        .await
    })
}

/// An "Export" button whose menu lists the export formats.
pub(crate) fn export_menu<T: 'static>(
    id: &'static str,
    target: WeakEntity<T>,
    export: fn(&mut T, ExportFormat, &mut Context<T>),
) -> impl IntoElement {
    PopoverMenu::new(id)
        .trigger(
            Button::new(SharedString::from(format!("{id}-trigger")), "Export")
                .label_size(LabelSize::Small)
                .start_icon(Icon::new(IconName::Download).size(IconSize::Small)),
        )
        .menu(move |window, cx| {
            let target = target.clone();
            Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                for format in ExportFormat::ALL {
                    let target = target.clone();
                    menu = menu.entry(format.display_name(), None, move |_window, cx| {
                        target
                            .update(cx, |this, cx| export(this, format, cx))
                            .log_err();
                    });
                }
                menu
            }))
        })
}
