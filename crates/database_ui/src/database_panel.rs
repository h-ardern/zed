use crate::{
    AddDataSource, DataSourceStore, DatabaseConsole, DatabasePanelSettings, RefreshAll,
    TableDataEditor, ToggleFocus, data_source_modal::DataSourceModal, data_sources_for_project,
    delete_password, load_schema,
};
use anyhow::Result;
use collections::{HashMap, HashSet};
use database_core::{DataSource, DataSourceId, DataSourceOrigin, Schema, TableKind};
use fs::Fs;
use gpui::{
    Action, AsyncWindowContext, ClickEvent, ClipboardItem, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, MouseDownEvent, Pixels, Point, PromptLevel, Subscription, Task,
    TaskExt as _, UniformListScrollHandle, WeakEntity, anchored, deferred, uniform_list,
};
use project::Project;
use settings::{DockSide, Settings as _, SettingsStore};
use std::{ops::Range, sync::Arc};
use ui::{ContextMenu, ListItem, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

const DATABASE_PANEL_KEY: &str = "DatabasePanel";

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<DatabasePanel>(window, cx);
        });
        workspace.register_action(|workspace, _: &AddDataSource, window, cx| {
            DataSourceModal::open(workspace, None, window, cx);
        });
    })
    .detach();
}

enum SchemaState {
    Loading { _task: Task<()> },
    Loaded(Arc<Schema>),
    Failed(SharedString),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TreeKey {
    Source(DataSourceId),
    Namespace(DataSourceId, String),
    Table(DataSourceId, String, String),
    Column(DataSourceId, String, String, String),
}

impl TreeKey {
    fn source_id(&self) -> &DataSourceId {
        match self {
            TreeKey::Source(id)
            | TreeKey::Namespace(id, ..)
            | TreeKey::Table(id, ..)
            | TreeKey::Column(id, ..) => id,
        }
    }
}

struct TreeEntry {
    key: TreeKey,
    depth: usize,
    label: SharedString,
    detail: Option<SharedString>,
    error: Option<SharedString>,
    icon: IconName,
    expandable: bool,
}

/// Lists data sources and lets you browse their schemas and open SQL consoles.
///
/// The panel does not hold connections open: expanding a data source connects, reads its
/// schema and disconnects, so an idle panel costs nothing.
pub struct DatabasePanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    sources: Vec<DataSource>,
    schemas: HashMap<DataSourceId, SchemaState>,
    expanded: HashSet<TreeKey>,
    entries: Vec<TreeEntry>,
    selected_entry: Option<usize>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for DatabasePanel {}

impl Focusable for DatabasePanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl DatabasePanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, _window, cx| {
            let project = workspace.project().clone();
            let fs = workspace.app_state().fs.clone();
            let workspace = cx.entity().downgrade();
            cx.new(|cx| Self::new(workspace, project, fs, cx))
        })
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = DataSourceStore::global(cx);
        let subscriptions = vec![
            cx.observe(&store, |this, _, cx| this.refresh_sources(cx)),
            cx.observe_global::<SettingsStore>(|this, cx| this.refresh_sources(cx)),
            cx.subscribe(&project, |this, _, event, cx| {
                if matches!(
                    event,
                    project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_)
                ) {
                    this.refresh_sources(cx);
                }
            }),
        ];
        let mut this = Self {
            workspace,
            project,
            fs,
            focus_handle: cx.focus_handle(),
            scroll_handle: UniformListScrollHandle::new(),
            sources: Vec::new(),
            schemas: HashMap::default(),
            expanded: HashSet::default(),
            entries: Vec::new(),
            selected_entry: None,
            context_menu: None,
            _subscriptions: subscriptions,
        };
        this.refresh_sources(cx);
        this
    }

    fn refresh_sources(&mut self, cx: &mut Context<Self>) {
        let sources = data_sources_for_project(&self.project, cx);
        if sources == self.sources {
            return;
        }
        // A cached schema is only valid for the definition it was read with.
        self.schemas.retain(|id, _| {
            self.sources
                .iter()
                .find(|source| &source.id == id)
                .is_some_and(|old| sources.iter().any(|new| new == old))
        });
        self.expanded
            .retain(|key| sources.iter().any(|source| &source.id == key.source_id()));
        self.sources = sources;
        self.rebuild_entries();
        cx.notify();
    }

    fn refresh_all(&mut self, cx: &mut Context<Self>) {
        self.schemas.clear();
        DataSourceStore::global(cx).update(cx, |store, _| {
            for source in &self.sources {
                store.forget_schema(&source.id);
            }
        });
        let expanded_sources = self
            .expanded
            .iter()
            .filter_map(|key| match key {
                TreeKey::Source(id) => Some(id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        for id in expanded_sources {
            self.load_schema(id, cx);
        }
        self.rebuild_entries();
        cx.notify();
    }

    fn source(&self, id: &DataSourceId) -> Option<&DataSource> {
        self.sources.iter().find(|source| &source.id == id)
    }

    fn load_schema(&mut self, id: DataSourceId, cx: &mut Context<Self>) {
        let Some(source) = self.source(&id).cloned() else {
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            let result = load_schema(&source, cx).await;
            this.update(cx, |this, cx| {
                let state = match result {
                    Ok(schema) => {
                        let schema = Arc::new(schema);
                        DataSourceStore::global(cx).update(cx, |store, cx| {
                            store.set_schema(source.id.clone(), schema.clone(), cx)
                        });
                        SchemaState::Loaded(schema)
                    }
                    Err(error) => SchemaState::Failed(format!("{error:#}").into()),
                };
                this.schemas.insert(source.id.clone(), state);
                this.rebuild_entries();
                cx.notify();
            })
            .log_err();
        });
        self.schemas
            .insert(id, SchemaState::Loading { _task: task });
    }

    fn rebuild_entries(&mut self) {
        let mut entries = Vec::new();
        for source in &self.sources {
            let source_key = TreeKey::Source(source.id.clone());
            let state = self.schemas.get(&source.id);
            let (detail, error) = match state {
                Some(SchemaState::Loading { .. }) => (Some("connecting…".into()), None),
                Some(SchemaState::Failed(error)) => {
                    (Some("failed to connect".into()), Some(error.clone()))
                }
                _ => (Some(source.location().into()), None),
            };
            let source_expanded = self.expanded.contains(&source_key);
            entries.push(TreeEntry {
                key: source_key,
                depth: 0,
                label: source.name.clone().into(),
                detail,
                error,
                icon: IconName::DatabaseZap,
                expandable: true,
            });
            let (true, Some(SchemaState::Loaded(schema))) = (source_expanded, state) else {
                continue;
            };
            for namespace in &schema.namespaces {
                let namespace_key = TreeKey::Namespace(source.id.clone(), namespace.name.clone());
                let namespace_expanded = self.expanded.contains(&namespace_key);
                entries.push(TreeEntry {
                    key: namespace_key,
                    depth: 1,
                    label: namespace.name.clone().into(),
                    detail: Some(format!("{} tables", namespace.tables.len()).into()),
                    error: None,
                    icon: IconName::Folder,
                    expandable: true,
                });
                if !namespace_expanded {
                    continue;
                }
                for table in &namespace.tables {
                    let table_key = TreeKey::Table(
                        source.id.clone(),
                        namespace.name.clone(),
                        table.name.clone(),
                    );
                    let table_expanded = self.expanded.contains(&table_key);
                    entries.push(TreeEntry {
                        key: table_key,
                        depth: 2,
                        label: table.name.clone().into(),
                        detail: (table.kind == TableKind::View).then(|| "view".into()),
                        error: None,
                        icon: IconName::Table,
                        expandable: true,
                    });
                    if !table_expanded {
                        continue;
                    }
                    for column in &table.columns {
                        let mut detail = column.type_name.to_lowercase();
                        if column.primary_key {
                            detail.push_str(" · pk");
                        }
                        if !column.nullable {
                            detail.push_str(" · not null");
                        }
                        entries.push(TreeEntry {
                            key: TreeKey::Column(
                                source.id.clone(),
                                namespace.name.clone(),
                                table.name.clone(),
                                column.name.clone(),
                            ),
                            depth: 3,
                            label: column.name.clone().into(),
                            detail: Some(detail.into()),
                            error: None,
                            icon: IconName::Dash,
                            expandable: false,
                        });
                    }
                }
            }
        }
        self.selected_entry = self.selected_entry.filter(|&index| index < entries.len());
        self.entries = entries;
    }

    fn toggle_entry(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get(index).filter(|entry| entry.expandable) else {
            return;
        };
        let key = entry.key.clone();
        if !self.expanded.remove(&key) {
            if let TreeKey::Source(id) = &key
                && !matches!(
                    self.schemas.get(id),
                    Some(SchemaState::Loaded(_) | SchemaState::Loading { .. })
                )
            {
                self.load_schema(id.clone(), cx);
            }
            self.expanded.insert(key);
        }
        self.rebuild_entries();
        cx.notify();
    }

    fn click_entry(
        &mut self,
        index: usize,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_entry = Some(index);
        let is_table = self
            .entries
            .get(index)
            .is_some_and(|entry| matches!(entry.key, TreeKey::Table(..)));
        if is_table && event.click_count() == 2 {
            self.open_table_data(index, window, cx);
        } else {
            self.toggle_entry(index, cx);
        }
    }

    fn open_console(
        &mut self,
        id: &DataSourceId,
        initial_text: String,
        run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(source), Some(workspace)) = (self.source(id).cloned(), self.workspace.upgrade())
        else {
            return;
        };
        let project = self.project.clone();
        let console = cx.new(|cx| DatabaseConsole::new(source, project, initial_text, window, cx));
        workspace.update(cx, |workspace, cx| {
            workspace.add_item_to_active_pane(Box::new(console.clone()), None, true, window, cx);
        });
        if run {
            console.update(cx, |console, cx| console.run_all(window, cx));
        }
    }

    fn open_table_data(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(TreeKey::Table(id, namespace, table)) =
            self.entries.get(index).map(|entry| entry.key.clone())
        else {
            return;
        };
        let (Some(source), Some(workspace)) = (self.source(&id).cloned(), self.workspace.upgrade())
        else {
            return;
        };
        let editor = cx.new(|cx| TableDataEditor::new(source, namespace, table, window, cx));
        workspace.update(cx, |workspace, cx| {
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
        });
    }

    fn query_table(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key @ TreeKey::Table(..)) = self.entries.get(index).map(|entry| entry.key.clone())
        else {
            return;
        };
        let Some(name) = self.qualified_name(&key) else {
            return;
        };
        self.open_console(
            key.source_id(),
            format!("SELECT * FROM {name}"),
            true,
            window,
            cx,
        );
    }

    fn qualified_name(&self, key: &TreeKey) -> Option<String> {
        let driver = self.source(key.source_id())?.driver;
        match key {
            TreeKey::Source(_) => None,
            TreeKey::Namespace(_, namespace) => Some(driver.quote_identifier(namespace)),
            TreeKey::Table(_, namespace, table) => Some(format!(
                "{}.{}",
                driver.quote_identifier(namespace),
                driver.quote_identifier(table)
            )),
            TreeKey::Column(_, _, _, column) => Some(driver.quote_identifier(column)),
        }
    }

    fn add_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                DataSourceModal::open(workspace, None, window, cx)
            })
            .log_err();
    }

    fn edit_source(&mut self, id: &DataSourceId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.source(id).cloned() else {
            return;
        };
        self.workspace
            .update(cx, |workspace, cx| {
                DataSourceModal::open(workspace, Some(source), window, cx)
            })
            .log_err();
    }

    fn remove_source(&mut self, id: &DataSourceId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self
            .source(id)
            .filter(|source| source.origin == DataSourceOrigin::User)
            .cloned()
        else {
            return;
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Remove the data source \"{}\"?", source.name),
            Some("Its saved password is removed from the keychain as well."),
            &["Remove", "Cancel"],
            cx,
        );
        let store = DataSourceStore::global(cx);
        cx.spawn(async move |_, cx| {
            if answer.await != Ok(0) {
                return Ok(());
            }
            store.update(cx, |store, cx| store.remove_user_source(&source.id, cx));
            delete_password(&source, cx).await
        })
        .detach_and_log_err(cx);
    }

    fn deploy_context_menu(
        &mut self,
        position: Point<Pixels>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.entries.get(index).map(|entry| entry.key.clone()) else {
            return;
        };
        self.selected_entry = Some(index);
        let is_user_source = self
            .source(key.source_id())
            .is_some_and(|source| source.origin == DataSourceOrigin::User);
        let qualified_name = self.qualified_name(&key);
        let panel = cx.entity().downgrade();
        let focus_handle = self.focus_handle.clone();

        let context_menu = ContextMenu::build(window, cx, move |menu, _, _| {
            let id = key.source_id().clone();
            let menu = menu.context(focus_handle);
            let menu = match &key {
                TreeKey::Source(_) => {
                    let menu = menu_entry(menu, "New Console", &panel, {
                        let id = id.clone();
                        move |panel, window, cx| {
                            panel.open_console(&id, String::new(), false, window, cx)
                        }
                    });
                    let menu = menu_entry(menu, "Refresh", &panel, {
                        let id = id.clone();
                        move |panel, _, cx| {
                            panel.load_schema(id.clone(), cx);
                            panel.rebuild_entries();
                            cx.notify();
                        }
                    })
                    .separator();
                    let edit_label = if is_user_source {
                        "Edit…"
                    } else {
                        "Set Password…"
                    };
                    let menu = menu_entry(menu, edit_label, &panel, {
                        let id = id.clone();
                        move |panel, window, cx| panel.edit_source(&id, window, cx)
                    });
                    if is_user_source {
                        menu_entry(menu, "Remove", &panel, move |panel, window, cx| {
                            panel.remove_source(&id, window, cx)
                        })
                    } else {
                        menu
                    }
                }
                TreeKey::Namespace(..) => {
                    menu_entry(menu, "New Console", &panel, move |panel, window, cx| {
                        panel.open_console(&id, String::new(), false, window, cx)
                    })
                }
                TreeKey::Table(..) => {
                    let menu = menu_entry(menu, "Open Data", &panel, move |panel, window, cx| {
                        panel.open_table_data(index, window, cx)
                    });
                    let menu = menu_entry(
                        menu,
                        "Query in Console",
                        &panel,
                        move |panel, window, cx| panel.query_table(index, window, cx),
                    );
                    menu_entry(menu, "New Console", &panel, move |panel, window, cx| {
                        panel.open_console(&id, String::new(), false, window, cx)
                    })
                }
                TreeKey::Column(..) => menu,
            };
            match qualified_name {
                Some(name) => menu.separator().entry("Copy Name", None, move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
                }),
                None => menu,
            }
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe(&context_menu, |this, _, _: &DismissEvent, cx| {
            this.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    fn render_entry(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(entry) = self.entries.get(index) else {
            return div().into_any_element();
        };
        let expanded = entry.expandable.then(|| self.expanded.contains(&entry.key));
        let icon_color = if entry.error.is_some() {
            Color::Error
        } else {
            Color::Muted
        };
        let error = entry.error.clone();

        ListItem::new(index)
            .indent_level(entry.depth)
            .indent_step_size(px(12.))
            .toggle(expanded)
            .toggle_state(self.selected_entry == Some(index))
            .start_slot(
                Icon::new(entry.icon)
                    .size(IconSize::Small)
                    .color(icon_color),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .min_w_0()
                    .child(Label::new(entry.label.clone()).single_line())
                    .when_some(entry.detail.clone(), |this, detail| {
                        this.child(
                            Label::new(detail)
                                .size(LabelSize::Small)
                                .color(if error.is_some() {
                                    Color::Error
                                } else {
                                    Color::Muted
                                })
                                .single_line()
                                .truncate(),
                        )
                    }),
            )
            .when_some(error, |this, error| this.tooltip(Tooltip::text(error)))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_entry(index, event, window, cx)
            }))
            .on_toggle(cx.listener(move |this, _, _window, cx| this.toggle_entry(index, cx)))
            .on_secondary_mouse_down(cx.listener(
                move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.deploy_context_menu(event.position, index, window, cx)
                },
            ))
            .into_any_element()
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .flex_1()
            .p_4()
            .gap_2()
            .items_center()
            .justify_center()
            .child(Label::new("No data sources yet").color(Color::Muted))
            .child(
                Button::new("add-first-data-source", "Add Data Source")
                    .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                    .on_click(cx.listener(|this, _, window, cx| this.add_source(window, cx))),
            )
            .child(
                Label::new("or add \"data_sources\" to your settings")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
    }
}

fn menu_entry(
    menu: ContextMenu,
    label: &'static str,
    panel: &WeakEntity<DatabasePanel>,
    action: impl Fn(&mut DatabasePanel, &mut Window, &mut Context<DatabasePanel>) + 'static,
) -> ContextMenu {
    let panel = panel.clone();
    menu.entry(label, None, move |window, cx| {
        panel
            .update(cx, |panel, cx| action(panel, window, cx))
            .log_err();
    })
}

impl Render for DatabasePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = h_flex()
            .h(ui::Tab::container_height(cx))
            .px_2()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Label::new("Data Sources")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                h_flex()
                    .gap_0p5()
                    .child(
                        IconButton::new("add-data-source", IconName::Plus)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::for_action_title("Add Data Source", &AddDataSource))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.add_source(window, cx)),
                            ),
                    )
                    .child(
                        IconButton::new("refresh-data-sources", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::for_action_title("Refresh All", &RefreshAll))
                            .on_click(cx.listener(|this, _, _window, cx| this.refresh_all(cx))),
                    ),
            );

        let body = if self.entries.is_empty() {
            self.render_empty_state(cx).into_any_element()
        } else {
            uniform_list(
                "database-panel-entries",
                self.entries.len(),
                cx.processor(|this, range: Range<usize>, _window, cx| {
                    range
                        .map(|index| this.render_entry(index, cx))
                        .collect::<Vec<_>>()
                }),
            )
            .flex_1()
            .track_scroll(&self.scroll_handle)
            .into_any_element()
        };

        v_flex()
            .id("database-panel")
            .key_context("DatabasePanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .on_action(cx.listener(|this, _: &RefreshAll, _window, cx| this.refresh_all(cx)))
            .on_action(
                cx.listener(|this, _: &AddDataSource, window, cx| this.add_source(window, cx)),
            )
            .child(header)
            .child(body)
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl Panel for DatabasePanel {
    fn persistent_name() -> &'static str {
        "Database Panel"
    }

    fn panel_key() -> &'static str {
        DATABASE_PANEL_KEY
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        match DatabasePanelSettings::get_global(cx).dock {
            DockSide::Left => DockPosition::Left,
            DockSide::Right => DockPosition::Right,
        }
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(
        &mut self,
        position: DockPosition,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            let dock = match position {
                DockPosition::Left | DockPosition::Bottom => DockSide::Left,
                DockPosition::Right => DockSide::Right,
            };
            settings.database_panel.get_or_insert_default().dock = Some(dock);
        });
    }

    fn default_size(&self, _window: &Window, cx: &App) -> Pixels {
        DatabasePanelSettings::get_global(cx).default_width
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        DatabasePanelSettings::get_global(cx)
            .button
            .then_some(IconName::DatabaseZap)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Database Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        8
    }

    fn hide_button_setting(&self, _cx: &App) -> Option<workspace::HideStatusItem> {
        Some(workspace::HideStatusItem::new(|settings| {
            settings.database_panel.get_or_insert_default().button = Some(false);
        }))
    }
}
