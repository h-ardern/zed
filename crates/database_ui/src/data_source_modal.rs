use crate::{DataSourceStore, open_connection, write_password};
use anyhow::{Context as _, Result, anyhow};
use database_core::{DataSource, DataSourceId, DataSourceOrigin, Driver, SslMode};
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, PathPromptOptions, Task,
    TaskExt as _,
};
use gpui_tokio::Tokio;
use std::path::PathBuf;
use ui::{Checkbox, ToggleState, Tooltip, prelude::*};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

enum Status {
    Idle,
    Testing { _task: Task<()> },
    Saving { _task: Task<()> },
    Succeeded(SharedString),
    Failed(SharedString),
}

/// Adds a data source, or edits one. Sources defined in settings can only have their password
/// changed here; their other fields are edited in the settings file.
pub struct DataSourceModal {
    existing: Option<DataSource>,
    driver: Driver,
    name: Entity<InputField>,
    host: Entity<InputField>,
    port: Entity<InputField>,
    database: Entity<InputField>,
    user: Entity<InputField>,
    password: Entity<InputField>,
    file: Entity<InputField>,
    ssl_mode: SslMode,
    read_only: bool,
    status: Status,
    focus_handle: FocusHandle,
}

impl EventEmitter<DismissEvent> for DataSourceModal {}
impl ModalView for DataSourceModal {}

impl Focusable for DataSourceModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.is_settings_source() {
            if self.driver.is_file_based() {
                self.focus_handle.clone()
            } else {
                self.password.focus_handle(cx)
            }
        } else {
            self.name.focus_handle(cx)
        }
    }
}

impl DataSourceModal {
    pub fn open(
        workspace: &mut Workspace,
        existing: Option<DataSource>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        workspace.toggle_modal(window, cx, |window, cx| Self::new(existing, window, cx));
    }

    fn new(existing: Option<DataSource>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let source = existing.as_ref();
        let name = input(
            "Name",
            "my-database",
            source.map(|s| s.name.as_str()),
            window,
            cx,
        );
        let host = input(
            "Host",
            "localhost",
            source.and_then(|s| s.host.as_deref()),
            window,
            cx,
        );
        let port_text = source.and_then(|s| s.port).map(|port| port.to_string());
        let port = input("Port", "default", port_text.as_deref(), window, cx);
        let database = input(
            "Database",
            "",
            source.and_then(|s| s.database.as_deref()),
            window,
            cx,
        );
        let user = input(
            "User",
            "",
            source.and_then(|s| s.user.as_deref()),
            window,
            cx,
        );
        let password_placeholder = if existing.is_some() {
            "leave empty to keep the saved password"
        } else {
            ""
        };
        let password = cx.new(|cx| {
            InputField::new(window, cx, password_placeholder)
                .label("Password")
                .masked(true)
        });
        let file_text = source
            .and_then(|s| s.file.as_ref())
            .map(|file| file.to_string_lossy().into_owned());
        let file = input(
            "Database File",
            "/path/to/database.sqlite",
            file_text.as_deref(),
            window,
            cx,
        );

        Self {
            driver: source.map_or(Driver::Sqlite, |s| s.driver),
            ssl_mode: source.map_or(SslMode::default(), |s| s.ssl_mode),
            read_only: source.is_some_and(|s| s.read_only),
            existing,
            name,
            host,
            port,
            database,
            user,
            password,
            file,
            status: Status::Idle,
            focus_handle: cx.focus_handle(),
        }
    }

    fn is_settings_source(&self) -> bool {
        self.existing
            .as_ref()
            .is_some_and(|source| source.origin == DataSourceOrigin::Settings)
    }

    fn is_busy(&self) -> bool {
        matches!(self.status, Status::Testing { .. } | Status::Saving { .. })
    }

    fn password_text(&self, cx: &App) -> Option<String> {
        if self.driver.is_file_based() {
            return None;
        }
        let password = self.password.read(cx).text(cx);
        (!password.is_empty()).then_some(password)
    }

    fn build_source(&self, cx: &App) -> Result<DataSource> {
        if let Some(existing) = self.existing.as_ref().filter(|_| self.is_settings_source()) {
            return Ok(existing.clone());
        }
        let text = |field: &Entity<InputField>| {
            let text = field.read(cx).text(cx).trim().to_string();
            (!text.is_empty()).then_some(text)
        };
        let name = text(&self.name).context("Enter a name for the data source")?;
        let file_based = self.driver.is_file_based();
        let file = if file_based {
            Some(PathBuf::from(
                text(&self.file).context("Choose the database file")?,
            ))
        } else {
            None
        };
        let port = if file_based {
            None
        } else {
            text(&self.port)
                .map(|port| {
                    port.parse::<u16>()
                        .map_err(|_| anyhow!("\"{port}\" is not a valid port"))
                })
                .transpose()?
        };
        let network_field =
            |field: &Entity<InputField>| if file_based { None } else { text(field) };

        Ok(DataSource {
            id: self.existing.as_ref().map_or_else(
                || DataSourceId(format!("user:{}", uuid::Uuid::new_v4()).into()),
                |existing| existing.id.clone(),
            ),
            name,
            driver: self.driver,
            host: network_field(&self.host),
            port,
            database: network_field(&self.database),
            user: network_field(&self.user),
            file,
            ssl_mode: self.ssl_mode,
            read_only: self.read_only,
            origin: DataSourceOrigin::User,
        })
    }

    fn browse_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select Database File".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = paths.await??.and_then(|paths| paths.into_iter().next()) else {
                return Ok(());
            };
            this.update_in(cx, |this, window, cx| {
                this.file.update(cx, |file, cx| {
                    file.set_text(&path.to_string_lossy(), window, cx)
                });
            })
        })
        .detach_and_log_err(cx);
    }

    fn test_connection(&mut self, cx: &mut Context<Self>) {
        let source = match self.build_source(cx) {
            Ok(source) => source,
            Err(error) => {
                self.status = Status::Failed(error.to_string().into());
                cx.notify();
                return;
            }
        };
        let password = self.password_text(cx);
        let task = cx.spawn(async move |this, cx| {
            let result = async {
                let connection = open_connection(&source, password, cx).await?;
                Tokio::spawn_result(cx, async move { connection.close().await }).await
            }
            .await;
            this.update(cx, |this, cx| {
                this.status = match result {
                    Ok(()) => Status::Succeeded("Connection succeeded".into()),
                    Err(error) => Status::Failed(format!("{error:#}").into()),
                };
                cx.notify();
            })
            .log_err();
        });
        self.status = Status::Testing { _task: task };
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let source = match self.build_source(cx) {
            Ok(source) => source,
            Err(error) => {
                self.status = Status::Failed(error.to_string().into());
                cx.notify();
                return;
            }
        };
        let password = self.password_text(cx);
        let save_definition = !self.is_settings_source();
        let task = cx.spawn(async move |this, cx| {
            let result = match &password {
                Some(password) => write_password(&source, password, cx).await,
                None => Ok(()),
            };
            this.update(cx, |this, cx| match result {
                Ok(()) => {
                    if save_definition {
                        DataSourceStore::global(cx)
                            .update(cx, |store, cx| store.save_user_source(source, cx));
                    }
                    cx.emit(DismissEvent);
                }
                Err(error) => {
                    this.status =
                        Status::Failed(format!("Could not save the password: {error:#}").into());
                    cx.notify();
                }
            })
            .log_err();
        });
        self.status = Status::Saving { _task: task };
        cx.notify();
    }

    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_busy() {
            self.save(cx);
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn render_driver_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_1()
            .flex_wrap()
            .children(Driver::ALL.into_iter().map(|driver| {
                Button::new(
                    SharedString::from(driver.display_name()),
                    driver.display_name(),
                )
                .style(ButtonStyle::Filled)
                .toggle_state(self.driver == driver)
                .on_click(cx.listener(move |this, _, _window, cx| {
                    this.driver = driver;
                    this.status = Status::Idle;
                    cx.notify();
                }))
            }))
    }

    fn render_ssl_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_1()
            .flex_wrap()
            .child(Label::new("SSL").size(LabelSize::Small).color(Color::Muted))
            .children(SslMode::ALL.into_iter().map(|ssl_mode| {
                Button::new(
                    SharedString::from(format!("ssl-{}", ssl_mode.display_name())),
                    ssl_mode.display_name(),
                )
                .style(ButtonStyle::Subtle)
                .label_size(LabelSize::Small)
                .toggle_state(self.ssl_mode == ssl_mode)
                .tooltip(Tooltip::text(ssl_mode.description()))
                .on_click(cx.listener(move |this, _, _window, cx| {
                    this.ssl_mode = ssl_mode;
                    this.status = Status::Idle;
                    cx.notify();
                }))
            }))
    }

    fn render_status(&self, cx: &App) -> Option<impl IntoElement> {
        let (message, color) = match &self.status {
            Status::Idle => return None,
            Status::Testing { .. } => (SharedString::from("Connecting…"), Color::Muted),
            Status::Saving { .. } => (SharedString::from("Saving…"), Color::Muted),
            Status::Succeeded(message) => (message.clone(), Color::Success),
            Status::Failed(message) => (message.clone(), Color::Error),
        };
        Some(
            div()
                .px_3()
                .py_2()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(Label::new(message).size(LabelSize::Small).color(color)),
        )
    }
}

fn input(
    label: &'static str,
    placeholder: &str,
    value: Option<&str>,
    window: &mut Window,
    cx: &mut Context<DataSourceModal>,
) -> Entity<InputField> {
    cx.new(|cx| {
        let field = InputField::new(window, cx, placeholder).label(label);
        if let Some(value) = value {
            field.set_text(value, window, cx);
        }
        field
    })
}

impl Render for DataSourceModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_settings_source = self.is_settings_source();
        let file_based = self.driver.is_file_based();
        let title = match &self.existing {
            Some(existing) => format!("Edit {}", existing.name),
            None => "Add Data Source".to_string(),
        };
        let is_busy = self.is_busy();

        let fields = if is_settings_source {
            let location = self
                .existing
                .as_ref()
                .map(|source| source.location())
                .unwrap_or_default();
            v_flex()
                .gap_2()
                .child(
                    Label::new(format!("{} · {location}", self.driver.display_name()))
                        .color(Color::Muted),
                )
                .child(
                    Label::new(
                        "This data source is defined in settings. Edit it in your settings file; \
                         only the password is saved from here.",
                    )
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .when(!file_based, |this| this.child(self.password.clone()))
        } else {
            v_flex()
                .gap_2()
                .child(self.render_driver_picker(cx))
                .child(self.name.clone())
                .map(|this| {
                    if file_based {
                        this.child(
                            h_flex()
                                .gap_2()
                                .items_end()
                                .child(div().flex_1().child(self.file.clone()))
                                .child(Button::new("browse-file", "Browse…").on_click(
                                    cx.listener(|this, _, window, cx| this.browse_file(window, cx)),
                                )),
                        )
                    } else {
                        this.child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(self.host.clone()))
                                .child(div().w_24().child(self.port.clone())),
                        )
                        .child(self.database.clone())
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(self.user.clone()))
                                .child(div().flex_1().child(self.password.clone())),
                        )
                        .child(self.render_ssl_picker(cx))
                    }
                })
                .child(
                    Checkbox::new("read-only", ToggleState::from(self.read_only))
                        .label("Read-only")
                        .on_click(cx.listener(|this, state: &ToggleState, _window, cx| {
                            this.read_only = state.selected();
                            cx.notify();
                        })),
                )
        };

        v_flex()
            .key_context("DataSourceModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .w(rems(34.))
            .child(
                h_flex()
                    .px_3()
                    .pt_3()
                    .pb_2()
                    .gap_2()
                    .child(Icon::new(IconName::DatabaseZap).size(IconSize::Small))
                    .child(Headline::new(title).size(HeadlineSize::Small)),
            )
            .child(div().px_3().pb_3().child(fields))
            .children(self.render_status(cx))
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .justify_end()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Button::new("test-connection", "Test Connection")
                            .disabled(is_busy)
                            .on_click(cx.listener(|this, _, _window, cx| this.test_connection(cx))),
                    )
                    .child(
                        Button::new("cancel", "Cancel")
                            .on_click(cx.listener(|_, _, _window, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("save", "Save")
                            .style(ButtonStyle::Filled)
                            .disabled(is_busy)
                            .on_click(cx.listener(|this, _, _window, cx| this.save(cx))),
                    ),
            )
    }
}
