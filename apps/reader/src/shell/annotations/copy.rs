use annotation_format::annotation_markdown;
use book_model::{Annotation, AnnotationAnchor};
use gpui::{App, ClipboardItem};
use library_model::{BookLocator, ReaderLink};

pub(crate) fn copy_annotation(locator: &BookLocator, annotation: &Annotation, cx: &mut App) {
    let (quote, note) = if annotation.is_bookmark() { ("", "") } else { (annotation.exact_text.as_str(), annotation.note.as_str()) };
    let source = ReaderLink { locator: locator.clone(), annotation_id: Some(annotation.id.clone()), anchor: annotation.anchor.clone() };
    cx.write_to_clipboard(ClipboardItem::new_string(annotation_markdown(quote, note, "link", &source)));
}

/// Copy only the navigable source, without quoting the selected passage.
pub(crate) fn copy_link(locator: &BookLocator, anchor: AnnotationAnchor, cx: &mut App) {
    let source = ReaderLink { locator: locator.clone(), annotation_id: None, anchor };
    cx.write_to_clipboard(ClipboardItem::new_string(annotation_markdown("", "", "link", &source).trim_end().to_owned()));
}
