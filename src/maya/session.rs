//! A parsed PDF and its editing generation.

use std::path::Path;

use crate::{Error, PdfDocument, Result};

use super::geometry::{PageGeometry, PageRect};
use super::glyphs::{GlyphId, GlyphRecord};
use super::stream::{PageContent, PageContentReport};
use crate::editor::{DocumentEditor, SaveOptions};
use crate::redaction::font_scrub::{FontUsage, RemovalReport};
use std::collections::HashSet;

// Match the core parser's search window for PDFs with a leading prefix.
const HEADER_SEARCH_LIMIT: usize = 8192;

/// A PDF session whose generation identifies the document state being read.
///
/// A new session starts at generation zero. Compare a read's generation with
/// [`generation`](Self::generation) before reusing the result after an edit.
#[derive(Debug)]
pub struct MayaDocument {
    document: PdfDocument,
    generation: u64,
    instance: u64,
    fonts: super::glyphs::FontCache,
}

impl MayaDocument {
    /// Open a PDF file. Returns an error if it cannot be read or parsed as a PDF.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_bytes(std::fs::read(path)?)
    }

    /// Open a PDF from bytes. Returns an error if the input is not a PDF.
    pub fn from_bytes(data: Vec<u8>) -> Result<Self> {
        Ok(Self {
            document: Self::parse(data)?,
            generation: 0,
            instance: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
            fonts: Default::default(),
        })
    }

    fn parse(data: Vec<u8>) -> Result<PdfDocument> {
        let header = b"%PDF-";
        let prefix = &data[..data.len().min(HEADER_SEARCH_LIMIT)];
        if !prefix.windows(header.len()).any(|window| window == header) {
            return Err(Error::InvalidHeader("No PDF header found".to_string()));
        }
        PdfDocument::from_bytes(data)
    }

    /// Whether this session contains a PDF. A successful open guarantees this.
    pub fn is_pdf(&self) -> bool {
        true
    }

    /// Whether this PDF is encrypted and still requires a password.
    pub fn needs_pass(&self) -> bool {
        self.document.is_encrypted() && !self.document.is_authenticated()
    }

    /// Authenticate with a password. Unlocking the document advances its generation.
    pub fn authenticate(&mut self, password: &[u8]) -> Result<bool> {
        if !self.needs_pass() {
            return self.document.authenticate(password);
        }

        let generation = self.next_generation()?;
        let authenticated = self.document.authenticate(password)?;
        if authenticated {
            self.generation = generation;
        }
        Ok(authenticated)
    }

    /// Return the number of pages in the current document.
    pub fn page_count(&self) -> Result<usize> {
        self.document.page_count()
    }

    /// Return the MediaBox as `(llx, lly, urx, ury)` in PDF user space.
    pub fn page_media_box(&self, page: usize) -> Result<(f32, f32, f32, f32)> {
        self.document.get_page_media_box(page)
    }

    /// Return the effective CropBox as `(llx, lly, urx, ury)` in PDF user space.
    pub fn page_crop_box(&self, page: usize) -> Result<(f32, f32, f32, f32)> {
        self.document.get_page_visible_box(page)
    }

    /// Return the clockwise page rotation in degrees, normalized to a quarter turn.
    pub fn page_rotation(&self, page: usize) -> Result<i32> {
        self.document.get_page_rotation(page)
    }

    /// Return transforms between PDF user space and Maya display space.
    pub fn page_geometry(&self, page: usize) -> Result<PageGeometry> {
        PageGeometry::read(&self.document, page)
    }

    /// Return the PDF user space to Maya display space affine transform.
    pub fn page_transform(&self, page: usize) -> Result<crate::content::Matrix> {
        Ok(self.page_geometry(page)?.user_to_page)
    }

    /// Return the displayed bounds in Maya page space.
    pub fn page_rect(&self, page: usize) -> Result<PageRect> {
        Ok(self.page_geometry(page)?.rect)
    }

    /// Parse page content and every invoked Form XObject without skipping bytes.
    pub fn page_content(&self, page: usize) -> Result<PageContent> {
        if self.needs_pass() {
            return Err(Error::InvalidOperation("PDF requires authentication".to_string()));
        }
        PageContent::read(&self.document, page)
    }

    /// Execute the page's strict content and return every glyph, Form glyphs included.
    pub fn page_glyphs(&self, page: usize) -> Result<Vec<super::glyphs::GlyphRecord>> {
        let content = self.page_content(page)?;
        let geometry = self.page_geometry(page)?;
        super::glyphs::page_glyphs(&self.document, self.generation, &self.fonts, &content, &geometry)
    }

    /// Return the deterministic execution trace for a zero-based page.
    pub fn page_trace(&self, page: usize) -> Result<super::trace::PageTrace> {
        let content = self.page_content(page)?;
        let geometry = self.page_geometry(page)?;
        super::glyphs::page_trace(&self.document, self.generation, &self.fonts, &content, &geometry, page)
    }

    /// Recover replacement units and public layout evidence for a zero-based page.
    /// Returns an error for invalid pages, traces or unknown glyph IDs.
    pub fn layout_slots(&self, page: usize, affected: &[GlyphId]) -> Result<Vec<super::layout::LayoutSlot>> {
        super::layout::recover(&self.page_trace(page)?, affected)
    }

    /// Return coverage for the decoded page content and invoked Forms.
    pub fn page_content_report(&self, page: usize) -> Result<PageContentReport> {
        Ok(self.page_content(page)?.report)
    }

    /// Return the generation of the current document state.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// An id unique to this session among all sessions in the process; it
    /// does not change when edited bytes are installed.
    pub fn instance(&self) -> u64 {
        self.instance
    }

    /// Install edited PDF bytes and advance the generation on success.
    ///
    /// If parsing fails, the current document and generation remain available.
    pub fn replace_bytes(&mut self, data: Vec<u8>) -> Result<()> {
        let generation = self.next_generation()?;
        self.document = Self::parse(data)?;
        self.generation = generation;
        Ok(())
    }

    /// Remove exactly the selected glyphs and return the new PDF.
    ///
    /// One transaction: every page's shows are rewritten, the document is
    /// saved as a garbage-collected full rewrite (no original content stream
    /// survives), reopened, and every surviving glyph is checked to be
    /// unchanged in text, font, size, colour and position. Any difference is
    /// an error and no bytes are returned. This session is not modified.
    pub fn remove_glyphs(&self, selection: &std::collections::BTreeMap<usize, Vec<GlyphId>>) -> Result<Vec<u8>> {
        self.remove_glyphs_report(selection).map(|(bytes, _)| bytes)
    }

    /// Remove selected glyphs and report font data retained during scrubbing.
    pub fn remove_glyphs_report(
        &self,
        selection: &std::collections::BTreeMap<usize, Vec<GlyphId>>,
    ) -> Result<(Vec<u8>, RemovalReport)> {
        let pages = self.page_count()?;
        let mut fonts = FontUsage::default();
        let mut uses = super::redact::FormUses::default();
        let mut contents = Vec::with_capacity(pages);
        for page in 0..pages {
            let content = self.page_content(page)?;
            let page_ref = self.document.get_page_ref(page)?;
            let page_dict = self.document.load_object(page_ref)?.as_dict().cloned().unwrap_or_default();
            uses.count(&self.document, &page_dict, &content.stream);
            contents.push(content);
        }
        let mut removals = Vec::with_capacity(selection.len());
        for (&page, ids) in selection {
            let content = contents.get(page).ok_or_else(|| Error::InvalidOperation(format!("no page {page}")))?;
            let glyphs = self.page_glyphs(page)?;
            let removed: HashSet<GlyphId> = ids.iter().cloned().collect();
            let known: HashSet<&GlyphId> = glyphs.iter().map(|glyph| &glyph.id).collect();
            if let Some(unknown) = removed.iter().find(|id| !known.contains(id)) {
                return Err(Error::InvalidOperation(format!("page {page} has no glyph {unknown}")));
            }
            uses.count_affected(&content.stream, &removed);
            if !removed.is_empty() {
                fonts.touch(&self.document, page, &content.stream, &super::redact::touched_paths(&removed))?;
            }
            removals.push((page, glyphs, removed));
        }
        let mut editor = DocumentEditor::from_bytes(self.document.source_bytes.clone())?;
        for (page, glyphs, removed) in &removals {
            super::redact::remove_from_page(&self.document, &mut editor, &mut uses, *page, &contents[*page].stream, glyphs, removed)?;
        }
        let mut output = Self::from_bytes(editor.save_to_bytes_with_options(SaveOptions::full_rewrite())?)?;
        let mut report = RemovalReport::default();
        if !fonts.is_empty() {
            for &(page, original, rewritten) in &uses.form_copies {
                fonts.alias_form(&self.document, &output.document, page, original, rewritten)?;
            }
            for (page, _, removed) in &removals {
                if !removed.is_empty() {
                    fonts.alias_page(&self.document, &output.document, *page)?;
                }
            }
            let mut streams = Vec::with_capacity(pages);
            for page in 0..pages {
                let stream = output.page_content(page)?.stream;
                fonts.page(&output.document, page, &stream)?;
                streams.push(stream);
            }
            fonts.side_content(&output.document, &streams)?;
            let mut editor = DocumentEditor::from_bytes(output.document.source_bytes.clone())?;
            let (changed, removal_report) = fonts.scrub(&output.document, &mut editor)?;
            report = removal_report;
            if changed {
                output = Self::from_bytes(editor.save_to_bytes_with_options(SaveOptions::full_rewrite())?)?;
            }
        }
        if output.page_count()? != pages {
            return Err(Error::InvalidOperation("glyph removal changed the page count".into()));
        }
        let mut removed_on: Vec<Option<&HashSet<GlyphId>>> = vec![None; pages];
        for (page, _, removed) in &removals {
            removed_on[*page] = Some(removed);
        }
        for (page, removed) in removed_on.into_iter().enumerate() {
            let before = self.page_glyphs(page)?;
            let mut removed_prefixes: HashSet<Vec<usize>> = HashSet::new();
            if let Some(removed) = removed {
                let mut ordinals: std::collections::HashMap<(Vec<usize>, usize), usize> = std::collections::HashMap::new();
                for glyph in &before {
                    let ord = ordinals.entry((glyph.id.path.to_vec(), glyph.id.operator)).or_default();
                    let current = *ord;
                    *ord += 1;
                    if removed.contains(&glyph.id) {
                        let mut prefix = glyph.id.path.to_vec();
                        prefix.push(glyph.id.operator);
                        prefix.push(current);
                        removed_prefixes.insert(prefix);
                    }
                }
            }
            let is_removed = |glyph: &GlyphRecord| -> bool {
                removed.is_some_and(|set| {
                    set.contains(&glyph.id)
                        || (!removed_prefixes.is_empty()
                            && (2..=glyph.id.path.len()).any(|d| removed_prefixes.contains(&glyph.id.path[..d])))
                })
            };
            let expected_survivors: Vec<&GlyphRecord> = before.iter().filter(|g| !is_removed(g)).collect();
            let actual = output.page_glyphs(page)?;
            if expected_survivors.len() != actual.len() {
                return Err(Error::InvalidOperation(format!("glyph removal changed the glyph count on page {page}")));
            }
            for (expected, actual) in expected_survivors.into_iter().zip(&actual) {
                if !unchanged(expected, actual) {
                    return Err(Error::InvalidOperation(format!("glyph removal changed glyph {} on page {page}", expected.id)));
                }
            }
        }
        Ok((output.document.source_bytes, report))
    }

    /// Rewrite side content and return a garbage-collected PDF.
    pub fn anonymize_side_content(&self, replace: &mut dyn FnMut(&str) -> String) -> Result<Vec<u8>> {
        self.try_anonymize_side_content(&mut |text| Ok(replace(text)))
    }

    /// Rewrite side content with a fallible replacement.
    pub(crate) fn try_anonymize_side_content(
        &self,
        replace: &mut dyn FnMut(&str) -> Result<String>,
    ) -> Result<Vec<u8>> {
        let mut editor = DocumentEditor::from_bytes(self.document.source_bytes.clone())?;
        editor.anonymize_side_content(replace)?;
        editor.save_to_bytes_with_options(SaveOptions {
            compress: false,
            ..SaveOptions::full_rewrite()
        })
    }

    fn next_generation(&self) -> Result<u64> {
        self.generation
            .checked_add(1)
            .ok_or_else(|| Error::InvalidOperation("PDF session generation exhausted".to_string()))
    }
}

fn same_base_font(a: &str, b: &str) -> bool {
    a == b
        || (crate::redaction::font_scrub::has_subset_prefix(a)
            && crate::redaction::font_scrub::has_subset_prefix(b)
            && a[7..] == b[7..])
}

/// Whether a surviving glyph is drawn exactly as before: same text, font,
/// size, colours, text state and rendering matrix (origin within 0.01pt).
fn unchanged(a: &GlyphRecord, b: &GlyphRecord) -> bool {
    let near = |x: f32, y: f32, tolerance: f32| (x - y).abs() <= tolerance;
    let (m, n) = (&a.rendering_matrix, &b.rendering_matrix);
    a.unicode == b.unicode
        && same_base_font(&a.base_font, &b.base_font)
        && a.fill == b.fill
        && a.stroke == b.stroke
        && a.render_mode == b.render_mode
        && a.visible == b.visible
        && near(a.font_size, b.font_size, 1e-3)
        && near(a.horizontal_scaling, b.horizontal_scaling, 1e-4)
        && near(a.rise, b.rise, 1e-3)
        && near(m.a, n.a, 1e-3) && near(m.b, n.b, 1e-3) && near(m.c, n.c, 1e-3) && near(m.d, n.d, 1e-3)
        && near(a.origin.x, b.origin.x, 0.01)
        && near(a.origin.y, b.origin.y, 0.01)
}
