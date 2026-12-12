//! A parsed PDF and its editing generation.

use std::path::Path;

use crate::{Error, PdfDocument, Result};

use super::geometry::{PageGeometry, PageRect};
use super::stream::{PageContent, PageContentReport};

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

    /// Return coverage for the decoded page content and invoked Forms.
    pub fn page_content_report(&self, page: usize) -> Result<PageContentReport> {
        Ok(self.page_content(page)?.report)
    }

    /// Return the generation of the current document state.
    pub fn generation(&self) -> u64 {
        self.generation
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

    fn next_generation(&self) -> Result<u64> {
        self.generation
            .checked_add(1)
            .ok_or_else(|| Error::InvalidOperation("PDF session generation exhausted".to_string()))
    }
}
