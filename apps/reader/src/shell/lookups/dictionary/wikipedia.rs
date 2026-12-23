//! Wikipedia search results and summaries in the selection popup.
use super::DictionaryPopup;
use gpui::prelude::*;
use gpui::{AnyElement, Context};
use language_tags::LanguageTag;
use reader_lookups::{Client as LookupClient, LookupError, WikipediaArticle, WikipediaLookup};
use ui_components as components;

#[derive(Default)]
pub(super) enum LookupState {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed(LookupError),
}

pub(super) struct LookupResult {
    pub(super) article: WikipediaArticle,
    pub(super) summary: LookupState,
    equivalent: Option<WikipediaArticle>,
}

#[derive(Default)]
pub(super) struct Lookup {
    pub(super) target: Option<LanguageTag>,
    pub(super) entries: Vec<LookupResult>,
    pub(super) selected: usize,
    pub(super) state: LookupState,
}

impl Lookup {
    pub(super) fn current(&self) -> Option<&LookupResult> {
        self.entries.get(self.selected)
    }

    pub(super) fn is_loading(&self) -> bool {
        matches!(self.state, LookupState::Loading) || self.current().is_some_and(|entry| matches!(entry.summary, LookupState::Loading))
    }

    pub(super) fn error(&self) -> Option<&LookupError> {
        match &self.state {
            LookupState::Failed(error) => Some(error),
            _ => self.current().and_then(|entry| match &entry.summary {
                LookupState::Failed(error) => Some(error),
                _ => None,
            }),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        matches!(self.state, LookupState::Ready) && self.entries.is_empty()
    }

    pub(super) fn cancel(&mut self) {
        if matches!(self.state, LookupState::Loading) {
            self.state = LookupState::Idle;
        }
        if let Some(entry) = self.entries.get_mut(self.selected)
            && matches!(entry.summary, LookupState::Loading)
        {
            entry.summary = LookupState::Idle;
        }
    }

    pub(super) fn render_equivalent(&self, cx: &mut Context<DictionaryPopup>) -> Option<AnyElement> {
        let article = self.current()?.equivalent.clone()?;
        Some(
            components::action_button("wikipedia-equivalent", article.title.clone())
                .w_full()
                .h_auto()
                .whitespace_normal()
                .justify_start()
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(article.clone());
                }))
                .into_any_element(),
        )
    }
}

pub(super) async fn lookup(client: LookupClient, query: String, languages: Vec<LanguageTag>, target: Option<LanguageTag>) -> Result<Vec<LookupResult>, LookupError> {
    let result = if target.is_some() { client.search_wikipedia_titles(query, languages).await } else { client.lookup_wikipedia(query, languages).await };
    let mut entries = match result? {
        Some(WikipediaLookup::Article(article)) => vec![LookupResult { article, summary: LookupState::Ready, equivalent: None }],
        Some(WikipediaLookup::Choices(hits)) => hits.into_iter().map(|article| LookupResult { article, summary: if target.is_some() { LookupState::Ready } else { LookupState::Idle }, equivalent: None }).collect(),
        None => Vec::new(),
    };
    // Publish the first result with its summary, rather than a brief search description.
    if target.is_none()
        && let Some(first) = entries.first_mut().filter(|entry| matches!(entry.summary, LookupState::Idle))
    {
        first.summary = match client.lookup_wikipedia(first.article.title.clone(), vec![first.article.language.clone()]).await {
            Ok(Some(WikipediaLookup::Article(article))) => {
                first.article = article;
                LookupState::Ready
            }
            Err(error) => LookupState::Failed(error),
            _ => LookupState::Ready,
        };
    }
    if let Some(target) = target
        && let Some(first) = entries.first()
    {
        let titles = entries.iter().map(|entry| entry.article.title.clone()).collect();
        let mut links = client.wikipedia_equivalents(titles, first.article.language.clone(), target).await?;
        for entry in &mut entries {
            entry.equivalent = links.remove(&entry.article.title);
        }
        entries.retain(|entry| entry.equivalent.is_some());
    }
    Ok(entries)
}
