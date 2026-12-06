//! The preview's current page: the rendered HTML, the code its copy buttons copy, and the
//! token their links carry.
//!
//! A module of its own, like `doc_state`, so that the three are private to it: they
//! describe one render and are only ever replaced together. A page whose code blocks came
//! from one render and whose token came from another would let a copy button copy the
//! wrong block (or a stale link name a block of the new page).

use std::rc::Rc;

use crate::document;
use crate::log;
use crate::render;
use crate::settings::AppSettings;
use crate::win;

#[derive(Default)]
pub(super) struct RenderedPage {
    /// Shared, not cloned, with the preview call that follows each render (which must not
    /// hold `state` borrowed): up to a few MB per keystroke. `Rc<String>`, not `Rc<str>`:
    /// building an `Rc<str>` from the renderer's `String` would copy it all over again.
    html: Rc<String>,
    /// What the copy buttons copy, by index.
    code_blocks: Vec<String>,
    /// What the copy buttons' links carry (`render::parse_copy_link`).
    copy_token: u64,
}

/// A copy token for one render, made only by `RenderedPage::new_token`: the field is
/// private to this module, so no other code can hand `render` a token of its own choosing
/// (a fixed or guessable one would let the document forge a copy button). Neither `Copy`
/// nor `Clone`: `render` uses it up, so one token cannot go to two renders.
pub(super) struct CopyToken(u64);

impl RenderedPage {
    /// A copy token for the next render. A fresh one per render: the document cannot learn
    /// it, so it cannot forge a copy button, and a click on a page already replaced names
    /// nothing. Must be unguessable to the document (`render::to_html_document`): the
    /// system RNG, falling back to the keyed hash only if that fails.
    ///
    /// Apart from `render` so that it can be taken before `state` is borrowed for the
    /// settings: it calls the OS, and records its failure.
    pub(super) fn new_token() -> CopyToken {
        CopyToken(
            win::secure_random_u64()
                .inspect_err(|e| log::error("secure_random_u64", e))
                .unwrap_or_else(|_| document::random_u64()),
        )
    }

    /// Renders `markdown` with `copy_token` (from `new_token`). The token the page keeps is
    /// the one its links were written with: they cannot come apart.
    pub(super) fn render(markdown: &str, settings: &AppSettings, copy_token: CopyToken) -> Self {
        let CopyToken(copy_token) = copy_token;
        let rendered = render::to_html_document(markdown, settings, copy_token);
        RenderedPage { html: Rc::new(rendered.html), code_blocks: rendered.code_blocks, copy_token }
    }

    /// A second handle on the page, not a copy of it.
    pub(super) fn html(&self) -> Rc<String> {
        Rc::clone(&self.html)
    }

    /// The code a copy button's link `uri` names, if it is a link of this page.
    pub(super) fn code_for_copy_link(&self, uri: &str) -> Option<String> {
        render::parse_copy_link(uri, self.copy_token).and_then(|i| self.code_blocks.get(i).cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKDOWN: &str = "```\nfirst\n```\n\n```\nsecond\n```\n";

    fn link(token: u64, index: usize) -> String {
        format!("mymdedit-copy:{token:016x}/{index}")
    }

    #[test]
    fn a_link_of_the_page_copies_its_block() {
        let page = RenderedPage::render(MARKDOWN, &AppSettings::default(), CopyToken(0xab));
        assert!(page.html().contains(&link(0xab, 1)), "the page's links carry the page's token");
        assert_eq!(page.code_for_copy_link(&link(0xab, 0)).as_deref(), Some("first"));
        assert_eq!(page.code_for_copy_link(&link(0xab, 1)).as_deref(), Some("second"));
        assert_eq!(page.code_for_copy_link(&link(0xab, 2)), None);
    }

    /// A click on a page that has since been replaced names nothing on the new one, even
    /// where the new one has a block at that index.
    #[test]
    fn a_link_of_a_replaced_page_names_nothing() {
        let old = RenderedPage::render(MARKDOWN, &AppSettings::default(), CopyToken(0xab));
        let page = RenderedPage::render(MARKDOWN, &AppSettings::default(), CopyToken(0xcd));
        assert!(old.code_for_copy_link(&link(0xab, 0)).is_some());
        assert_eq!(page.code_for_copy_link(&link(0xab, 0)), None);
        assert_eq!(page.code_for_copy_link(&link(0xcd, 0)).as_deref(), Some("first"));
    }

    /// Before the first render there is nothing to copy, whatever the link says.
    #[test]
    fn the_empty_page_copies_nothing() {
        let page = RenderedPage::default();
        assert!(page.html().is_empty());
        assert_eq!(page.code_for_copy_link(&link(0, 0)), None);
    }

    #[test]
    fn each_render_gets_its_own_token() {
        assert_ne!(RenderedPage::new_token().0, RenderedPage::new_token().0);
    }
}
