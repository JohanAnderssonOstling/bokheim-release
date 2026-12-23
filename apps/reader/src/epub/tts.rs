#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, px, size};
    use html_view_gpui::HtmlView;
    use reader_speech::{MAX_CHUNK_CHARS, next_chunk_with_language};
    use skrift_column_paginator::{RendererInitialConfig, ResourceProvider};
    use std::{io, sync::Arc};

    struct PassageBook;

    impl ResourceProvider for PassageBook {
        fn read_bytes(&self, uri: &str) -> io::Result<Vec<u8>> {
            if !self.exists(uri) {
                return Err(io::ErrorKind::NotFound.into());
            }
            let rest = "The rest of this long passage continues onto later lines and pages. ".repeat(50);
            Ok(format!("<html><body><p style=\"height: 600px\">Before.</p><p>A café <em>starts</em> this passage. {rest}</p></body></html>").into_bytes())
        }

        fn exists(&self, uri: &str) -> bool {
            uri == "book.html"
        }

        fn resolve(&self, _: &str, href: &str) -> String {
            href.to_owned()
        }

        fn list_html_candidates(&self, _: &str) -> io::Result<Vec<String>> {
            Ok(vec!["book.html".into()])
        }
    }

    #[gpui::test]
    fn passage_skip_and_playback_paint_the_same_opening_highlight(cx: &mut TestAppContext) {
        let (view, visual) = cx.add_window_view(|window, cx| {
            HtmlView::from_provider(Arc::new(PassageBook), vec!["book.html".into()], 0, None, RendererInitialConfig { max_column_count: Some(1), ..Default::default() }, window, cx).expect("fixture document must load")
        });
        visual.simulate_resize(size(px(600.0), px(400.0)));
        visual.run_until_parked();
        let unhighlighted = visual.update(|window, _| window.painted_quads().into_iter().map(|quad| quad.bounds).collect::<Vec<_>>());
        let (mut session, marker, revision) = view.update(visual, |view, cx| {
            let mut session = view.reading_session(|_| true).unwrap();
            let (text, marker, next_cursor) = view.reading_chunk(&mut session, 1, 0, MAX_CHUNK_CHARS, |text| next_chunk_with_language(text, 0, MAX_CHUNK_CHARS, "en")).unwrap();
            assert_eq!(text, "A café starts this passage.");
            assert!(next_cursor.is_some(), "the passage must extend beyond the opening chunk");
            let revision = view.navigation_revision();
            let position = view.current_cfi();
            view.follow_reading_chunk(&mut session, marker, cx);
            assert_ne!(view.current_cfi(), position, "skipping must reveal a passage on a later page");
            (session, marker, revision)
        });
        visual.run_until_parked();
        let preview = visual.update(|window, _| window.painted_quads().into_iter().map(|quad| quad.bounds).collect::<Vec<_>>());
        assert_ne!(preview, unhighlighted, "skipping while paused must visibly highlight the destination");
        let position = view.update(visual, |view, cx| {
            assert_eq!(view.navigation_revision(), revision, "following speech must not count as manual navigation");
            let position = view.current_cfi();
            view.follow_reading_chunk(&mut session, marker, cx);
            position
        });
        visual.run_until_parked();
        let playing = visual.update(|window, _| window.painted_quads().into_iter().map(|quad| quad.bounds).collect::<Vec<_>>());
        assert_eq!(preview, playing, "starting audio must preserve the skip preview's highlight geometry");
        view.read_with(visual, |view, _| assert_eq!(view.current_cfi(), position, "starting audio must not jump to a different page"));
    }
}
