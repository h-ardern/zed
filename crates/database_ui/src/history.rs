use crate::DatabaseConsole;
use anyhow::Context as _;
use database_core::DataSourceId;
use db::kvp::KeyValueStore;
use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, Focusable, Global, Task,
    TaskExt as _, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::ModalView;

const HISTORY_KEY: &str = "database_ui-query-history";
const MAX_ENTRIES: usize = 1000;
/// Saving is delayed so a burst of statements is written once.
const SAVE_DELAY: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub source_id: DataSourceId,
    pub source_name: String,
    pub sql: String,
    /// Seconds since the Unix epoch.
    pub executed_at: u64,
    pub elapsed_ms: u64,
    /// A short description such as "12 rows", "3 affected" or "error".
    pub outcome: String,
}

/// Statements run in consoles, newest first, shared by every window.
pub struct QueryHistory {
    entries: VecDeque<HistoryEntry>,
    save_task: Option<Task<()>>,
}

struct GlobalQueryHistory(Entity<QueryHistory>);

impl Global for GlobalQueryHistory {}

impl QueryHistory {
    pub fn init(cx: &mut App) {
        if cx.has_global::<GlobalQueryHistory>() {
            return;
        }
        let history = cx.new(|cx: &mut Context<Self>| {
            let kvp = KeyValueStore::global(cx);
            cx.spawn(async move |this, cx| {
                let saved = cx
                    .background_spawn(async move { kvp.read_kvp(HISTORY_KEY) })
                    .await?;
                let saved_entries: VecDeque<HistoryEntry> = match saved {
                    Some(json) => {
                        serde_json::from_str(&json).context("failed to parse query history")?
                    }
                    None => VecDeque::new(),
                };
                this.update(cx, |this, _| {
                    // Entries recorded while loading are newer than anything saved.
                    this.entries.extend(saved_entries);
                    this.entries.truncate(MAX_ENTRIES);
                })
            })
            .detach_and_log_err(cx);
            Self {
                entries: VecDeque::new(),
                save_task: None,
            }
        });
        cx.set_global(GlobalQueryHistory(history));
    }

    pub fn global(cx: &mut App) -> Entity<Self> {
        if !cx.has_global::<GlobalQueryHistory>() {
            Self::init(cx);
        }
        cx.global::<GlobalQueryHistory>().0.clone()
    }

    pub fn record(&mut self, entry: HistoryEntry, cx: &mut Context<Self>) {
        self.entries.push_front(entry);
        self.entries.truncate(MAX_ENTRIES);
        let Some(json) = serde_json::to_string(&self.entries).log_err() else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        self.save_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            kvp.write_kvp(HISTORY_KEY.to_string(), json).await.log_err();
        }));
    }

    pub fn entries(&self) -> impl Iterator<Item = &HistoryEntry> {
        self.entries.iter()
    }
}

pub(crate) fn now_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn time_ago(executed_at: u64) -> String {
    let seconds = now_timestamp().saturating_sub(executed_at);
    match seconds {
        0..60 => "just now".to_string(),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86400 => format!("{} h ago", seconds / 3600),
        _ => format!("{} days ago", seconds / 86400),
    }
}

/// Lists past statements for one data source; confirming inserts the statement into the
/// console that opened it.
pub struct HistoryPicker {
    picker: Entity<Picker<HistoryPickerDelegate>>,
}

impl ModalView for HistoryPicker {}

impl EventEmitter<DismissEvent> for HistoryPicker {}

impl Focusable for HistoryPicker {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for HistoryPicker {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(40.)).child(self.picker.clone())
    }
}

impl HistoryPicker {
    pub fn new(
        console: WeakEntity<DatabaseConsole>,
        source_id: &DataSourceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let entries = QueryHistory::global(cx)
            .read(cx)
            .entries()
            .filter(|entry| &entry.source_id == source_id)
            .cloned()
            .collect::<Vec<_>>();
        let delegate = HistoryPickerDelegate {
            picker: cx.entity().downgrade(),
            console,
            matches: all_matches(&entries),
            entries: Arc::new(entries),
            selected_index: 0,
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        Self { picker }
    }
}

fn single_line(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn all_matches(entries: &[HistoryEntry]) -> Vec<StringMatch> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| StringMatch {
            candidate_id: index,
            score: 0.0,
            positions: Vec::new(),
            string: single_line(&entry.sql),
        })
        .collect()
}

pub struct HistoryPickerDelegate {
    picker: WeakEntity<HistoryPicker>,
    console: WeakEntity<DatabaseConsole>,
    entries: Arc<Vec<HistoryEntry>>,
    matches: Vec<StringMatch>,
    selected_index: usize,
}

impl PickerDelegate for HistoryPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "database query history"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Search query history…".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some(if self.entries.is_empty() {
            "No queries have been run on this data source yet".into()
        } else {
            "No matching queries".into()
        })
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        index: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let entries = self.entries.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |picker, cx| {
            let matches = if query.is_empty() {
                all_matches(&entries)
            } else {
                let candidates = entries
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| {
                        StringMatchCandidate::new(index, &single_line(&entry.sql))
                    })
                    .collect::<Vec<_>>();
                let mut matches = match_strings(
                    &candidates,
                    &query,
                    false,
                    true,
                    200,
                    &Default::default(),
                    executor,
                )
                .await;
                // Newest first among equally good matches.
                matches.sort_by(|left, right| {
                    right
                        .score
                        .total_cmp(&left.score)
                        .then(left.candidate_id.cmp(&right.candidate_id))
                });
                matches
            };
            picker
                .update(cx, |picker, _| {
                    picker.delegate.matches = matches;
                    picker.delegate.selected_index = 0;
                })
                .log_err();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let entry = self
            .matches
            .get(self.selected_index)
            .and_then(|found| self.entries.get(found.candidate_id));
        if let Some(entry) = entry {
            let sql = entry.sql.clone();
            self.console
                .update(cx, |console, cx| console.insert_sql(&sql, window, cx))
                .log_err();
        }
        self.picker
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.picker
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let found = self.matches.get(index)?;
        let entry = self.entries.get(found.candidate_id)?;
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .child(
                            HighlightedLabel::new(found.string.clone(), found.positions.clone())
                                .single_line()
                                .truncate(),
                        )
                        .child(
                            Label::new(format!(
                                "{} · {} · {} ms",
                                time_ago(entry.executed_at),
                                entry.outcome,
                                entry.elapsed_ms
                            ))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                        ),
                ),
        )
    }
}
