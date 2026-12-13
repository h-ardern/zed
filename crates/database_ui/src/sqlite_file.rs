use crate::{DataSourceStore, DatabaseConsole, data_sources_for_project};
use anyhow::{Context as _, Result};
use database_core::{DataSource, DataSourceId, DataSourceOrigin, Driver, SslMode};
use gpui::{App, AppContext as _, Context, Entity, Task, Window};
use project::{Project, ProjectEntryId, ProjectPath};
use std::{io::Read as _, path::Path};
use workspace::Pane;

const SQLITE_EXTENSIONS: &[&str] = &["db", "db3", "sqlite", "sqlite3"];
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";

/// An SQLite database file in the project, opened as a console instead of a text editor.
pub struct SqliteFile {
    project_path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    source: DataSource,
}

impl project::ProjectItem for SqliteFile {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let project_state = project.read(cx);
        // The file has to be reachable by the local SQLite driver.
        if !project_state.is_local() {
            return None;
        }
        let extension = path.path.extension()?.to_lowercase();
        if !SQLITE_EXTENSIONS.contains(&extension.as_str()) {
            return None;
        }
        let abs_path = project_state.absolute_path(path, cx)?;
        let entry_id = project_state.entry_for_path(path, cx).map(|entry| entry.id);
        let project = project.clone();
        let project_path = path.clone();
        Some(cx.spawn(async move |cx| {
            cx.background_spawn({
                let abs_path = abs_path.clone();
                async move { check_sqlite_header(&abs_path) }
            })
            .await?;
            let source = cx.update(|cx| source_for_file(&project, &abs_path, cx));
            Ok(cx.new(|_| Self {
                project_path,
                entry_id,
                source,
            }))
        }))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

impl workspace::item::ProjectItem for DatabaseConsole {
    type Item = SqliteFile;

    fn for_project_item(
        project: Entity<Project>,
        _pane: Option<&Pane>,
        file: Entity<SqliteFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let source = file.read(cx).source.clone();
        Self::new(source, project, String::new(), window, cx).with_file(file)
    }
}

fn check_sqlite_header(path: &Path) -> Result<()> {
    let file =
        std::fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut header = Vec::with_capacity(SQLITE_HEADER.len());
    file.take(SQLITE_HEADER.len() as u64)
        .read_to_end(&mut header)
        .with_context(|| format!("failed to read {}", path.display()))?;
    // SQLite treats an empty file as an empty database.
    anyhow::ensure!(
        header.is_empty() || header == SQLITE_HEADER,
        "{} is not an SQLite database",
        path.display()
    );
    Ok(())
}

/// Reuses the data source that already points at this file, or adds one so the file shows
/// up in the database panel.
fn source_for_file(project: &Entity<Project>, abs_path: &Path, cx: &mut App) -> DataSource {
    let existing = data_sources_for_project(project, cx)
        .into_iter()
        .find(|source| source.driver == Driver::Sqlite && source.file.as_deref() == Some(abs_path));
    if let Some(source) = existing {
        return source;
    }
    let source = DataSource {
        id: DataSourceId(format!("user:{}", uuid::Uuid::new_v4()).into()),
        name: abs_path.file_name().map_or_else(
            || abs_path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        ),
        driver: Driver::Sqlite,
        host: None,
        port: None,
        database: None,
        user: None,
        file: Some(abs_path.to_path_buf()),
        ssl_mode: SslMode::default(),
        read_only: false,
        origin: DataSourceOrigin::User,
    };
    DataSourceStore::global(cx).update(cx, |store, cx| store.save_user_source(source.clone(), cx));
    source
}
