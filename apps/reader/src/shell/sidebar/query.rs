//! Shared sidebar query fields. Each panel retains its own input entity;
//! the panel submits query changes to the search worker. The field sits in
//! the sidebar header in place of the panel's title.

use crate::settings::ListTab;
use gpui::prelude::*;
use gpui::{App, Div, Entity, FontWeight, Window};
use gpui_component::input::{Input, InputState};
use ui_components as components;
use ui_text::text;

impl ListTab {
    pub(crate) fn query_input(self, window: &mut Window, cx: &mut App) -> Entity<InputState> {
        cx.new(|cx| {
            let input = InputState::new(window, cx);
            match self {
                Self::Search => input,
                Self::Contents => input.placeholder(text!(reader::filter_contents)),
                Self::Notes => input.placeholder(text!(reader::filter_annotations)),
                Self::Bookmarks => input.placeholder(text!(reader::filter_bookmarks)),
            }
        })
    }

    pub(crate) fn render_query(self, input: &Entity<InputState>, theme: components::BrowserTheme) -> Div {
        let selector = match self {
            Self::Search => "reader-search-query",
            Self::Contents => "reader-toc-filter",
            Self::Notes => "reader-annotation-filter",
            Self::Bookmarks => "reader-bookmark-filter",
        };
        let field = Input::new(input).appearance(false).cleanable(true).size_full().font_weight(FontWeight::NORMAL);
        components::reader_search_box(theme).debug_selector(move || selector.into()).when(self == Self::Search, |query| query.key_context("ReaderSearch")).child(field)
    }
}
