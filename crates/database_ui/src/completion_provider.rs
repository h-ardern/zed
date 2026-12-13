use crate::DataSourceStore;
use anyhow::Result;
use database_core::{
    CompletionKind, DataSource, completion_candidates, completion_word_start, statement_at,
};
use editor::{CompletionProvider, Editor};
use gpui::{AppContext as _, Context, Entity, Task, Window};
use language::{Buffer, CodeLabel, ToOffset as _};
use project::{Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource};

/// Completes keywords, schemas, tables and columns from the data source's cached schema.
pub struct SchemaCompletionProvider {
    pub source: DataSource,
}

impl CompletionProvider for SchemaCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: language::Anchor,
        _trigger: editor::CompletionContext,
        _window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        let store = DataSourceStore::global(cx);
        store.update(cx, |store, cx| store.ensure_schema(&self.source, cx));
        let schema = store.read(cx).schema(&self.source.id);

        let snapshot = buffer.read(cx).snapshot();
        let text = snapshot.text();
        let cursor = buffer_position.to_offset(&snapshot);
        let statement_range = statement_at(&text, cursor)
            .filter(|range| range.start <= cursor)
            .unwrap_or(0..text.len());
        let statement = text
            .get(statement_range.clone())
            .unwrap_or_default()
            .to_string();
        let local_cursor = cursor
            .saturating_sub(statement_range.start)
            .min(statement.len());
        let word_start = statement_range.start + completion_word_start(&statement, local_cursor);
        let replace_range = snapshot.anchor_before(word_start)..buffer_position;
        let driver = self.source.driver;
        let schema_known = schema.is_some();

        cx.background_spawn(async move {
            let completions =
                completion_candidates(driver, schema.as_deref(), &statement, local_cursor)
                    .into_iter()
                    .map(|candidate| {
                        let kind = match candidate.kind {
                            CompletionKind::Keyword => None,
                            CompletionKind::Namespace => Some("schema"),
                            CompletionKind::Table => Some("table"),
                            CompletionKind::View => Some("view"),
                            CompletionKind::Column => Some("column"),
                        };
                        let detail = [kind.map(str::to_string), candidate.detail]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let label = if detail.is_empty() {
                            CodeLabel::plain(candidate.label, None)
                        } else {
                            CodeLabel::plain(
                                format!("{}  {detail}", candidate.label),
                                Some(&candidate.label),
                            )
                        };
                        Completion {
                            replace_range: replace_range.clone(),
                            new_text: candidate.insert_text,
                            label,
                            documentation: None,
                            source: CompletionSource::Custom,
                            icon_path: None,
                            icon_color: None,
                            match_start: None,
                            snippet_deduplication_key: None,
                            insert_text_mode: None,
                            confirm: None,
                            group: None,
                        }
                    })
                    .collect();
            Ok(vec![CompletionResponse {
                completions,
                display_options: CompletionDisplayOptions::default(),
                // Ask again once the schema has been read in the background.
                is_incomplete: !schema_known,
            }])
        })
    }

    fn is_completion_trigger(
        &self,
        _buffer: &Entity<Buffer>,
        _position: language::Anchor,
        text: &str,
        _trigger_in_words: bool,
        _cx: &mut Context<Editor>,
    ) -> bool {
        text.chars().last().is_some_and(|character| {
            character.is_alphanumeric() || character == '_' || character == '.'
        })
    }
}
