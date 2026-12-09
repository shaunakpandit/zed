use std::sync::{Arc, atomic::AtomicBool};

use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{App, Context, SharedString, Task, Window};
use picker::{Picker, PickerDelegate};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};

/// A fuzzy-searchable list of names (connections, databases, schemas); confirming one calls
/// `on_confirm` with it.
pub struct ListPicker {
    items: Vec<SharedString>,
    current: Option<SharedString>,
    placeholder: Arc<str>,
    matches: Vec<StringMatch>,
    selected_index: usize,
    on_confirm: Box<dyn Fn(SharedString, &mut Window, &mut App)>,
}

impl ListPicker {
    pub fn new(
        items: Vec<SharedString>,
        current: Option<SharedString>,
        placeholder: &str,
        on_confirm: impl Fn(SharedString, &mut Window, &mut App) + 'static,
    ) -> Self {
        let matches = all_matches(&items);
        let selected_index = current
            .as_ref()
            .and_then(|current| items.iter().position(|item| item == current))
            .unwrap_or(0);
        Self {
            items,
            current,
            placeholder: placeholder.into(),
            matches,
            selected_index,
            on_confirm: Box::new(on_confirm),
        }
    }
}

fn all_matches(items: &[SharedString]) -> Vec<StringMatch> {
    items
        .iter()
        .enumerate()
        .map(|(index, item)| StringMatch {
            candidate_id: index,
            score: 0.,
            positions: Vec::new(),
            string: item.to_string(),
        })
        .collect()
}

impl PickerDelegate for ListPicker {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "database list picker"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        self.placeholder.clone()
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
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        if query.is_empty() {
            self.matches = all_matches(&self.items);
            return Task::ready(());
        }
        let candidates: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| StringMatchCandidate::new(index, item))
            .collect();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |picker, cx| {
            let matches = fuzzy::match_strings(
                &candidates,
                &query,
                false,
                true,
                100,
                &AtomicBool::new(false),
                executor,
            )
            .await;
            picker
                .update(cx, |picker, _| {
                    picker.delegate.matches = matches;
                    picker.delegate.selected_index = 0;
                })
                .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(item) = self
            .matches
            .get(self.selected_index)
            .and_then(|matched| self.items.get(matched.candidate_id))
        {
            (self.on_confirm)(item.clone(), window, cx);
        }
        cx.emit(gpui::DismissEvent);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(gpui::DismissEvent);
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let matched = self.matches.get(index)?;
        let item = self.items.get(matched.candidate_id)?;
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(HighlightedLabel::new(
                    item.clone(),
                    matched.positions.clone(),
                ))
                .when(self.current.as_ref() == Some(item), |list_item| {
                    list_item.end_slot(Icon::new(IconName::Check).color(Color::Muted))
                }),
        )
    }
}
