//! Font coverage keyed by independently observed public shows.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::editor::DocumentEditor;
use crate::fonts::{bundled, FontInfo};
use crate::object::ObjectRef;
use crate::writer::EmbeddedFont;
use crate::{Error, PdfDocument, Result};

use super::super::glyphs::GlyphRecord;
use super::super::stream::{named_resource, ContentStream};
use super::{FontChoice, Style};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Indirect(u32, u16),
    PageResource(usize, String),
}

impl Key {
    fn of(page: usize, object: Option<ObjectRef>, name: Option<&str>) -> Option<Self> {
        object.map(|reference| Self::Indirect(reference.id, reference.gen))
            .or_else(|| name.map(|name| Self::PageResource(page, name.to_owned())))
    }
}

#[derive(Clone, Copy)]
struct PublicCode {
    code: u32,
    len: usize,
    cid: u32,
    width: f32,
}

#[derive(Default)]
pub(super) struct PublicInventory(BTreeMap<Key, BTreeMap<char, PublicCode>>);

impl PublicInventory {
    pub(super) fn assignment_risk(&self, page: usize, glyph: &GlyphRecord) -> bool {
        if !crate::redaction::font_scrub::has_subset_prefix(&glyph.base_font) {
            return false;
        }
        Key::of(page, glyph.font_object, glyph.font_resource.as_deref())
            .and_then(|key| self.0.get(&key))
            .is_some_and(|codes| codes.iter().any(|(&ch, code)| {
                // Both compact CID encodings and nonstandard ASCII assignments
                // can reveal the original subset's repertoire through public IDs.
                (code.len > 1 || ch.is_ascii()) && code.code != ch as u32
            }))
    }

    pub(super) fn record<'a>(&mut self, page: usize, glyphs: impl Iterator<Item = &'a GlyphRecord>) {
        for glyph in glyphs {
            if !glyph.id.path.is_empty() && glyph.font_object.is_none() {
                continue;
            }
            let Some(key) = Key::of(page, glyph.font_object, glyph.font_resource.as_deref()) else {
                continue;
            };
            let mut chars = glyph.unicode.chars();
            let Some(ch) = chars.next() else { continue };
            if ch == '\u{fffd}' || chars.next().is_some() {
                continue;
            }
            let code = PublicCode { code: glyph.code, len: glyph.id.len, cid: glyph.cid, width: glyph.width };
            let codes = self.0.entry(key).or_default();
            let entry = codes.entry(ch).or_insert(code);
            if (code.code, code.len) < (entry.code, entry.len) {
                *entry = code;
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct EncodedGlyph {
    pub(super) byte_start: usize,
    /// Unicode scalar for a fresh font or the document's original public code.
    pub(super) code: u32,
    pub(super) len: usize,
    pub(super) advance: f32,
    pub(super) width: f32,
    pub(super) offset: [f32; 2],
    pub(super) end_space: bool,
}

#[derive(Default)]
pub(super) struct FontRun {
    pub(super) fresh: Option<usize>,
    pub(super) glyphs: Vec<EncodedGlyph>,
}

pub(in crate::maya) struct StagedFont {
    pub(super) reference: ObjectRef,
    pub(super) cids: BTreeMap<char, u16>,
}

struct Face {
    font: EmbeddedFont,
    index: u32,
    used: BTreeSet<char>,
}

type Candidate = (usize, FontChoice);

#[derive(Default)]
pub(super) struct FontCatalog {
    #[cfg(feature = "system-fonts")]
    system: crate::writer::SystemFontDb,
    fresh: Vec<Face>,
    loaded_faces: BTreeMap<(String, u32), usize>,
    candidates: BTreeMap<String, Vec<Candidate>>,
    embedded: BTreeMap<Key, Option<EmbeddedEvidence>>,
}

impl FontCatalog {
    pub(super) fn encode(
        &mut self,
        document: &PdfDocument,
        direct_page: Option<usize>,
        content: &ContentStream,
        public: &PublicInventory,
        style: &Style,
        text: &str,
    ) -> Result<Option<(FontRun, FontChoice)>> {
        if text.is_empty() {
            return Ok(None);
        }
        let key = style.object.map(|reference| Key::Indirect(reference.id, reference.gen))
            .or_else(|| Key::of(direct_page?, None, style.resource.as_deref()));
        let codes = key.as_ref().and_then(|key| public.0.get(key));
        let mut in_scope = false;
        if let (Some(key), Some(resource), Some(codes)) = (&key, &style.resource, codes) {
            let resolved = named_resource(document, &content.resources, "Font", resource);
            let scoped = if direct_page.is_none() { resolved.ok() } else { Some(resolved?) }
                .filter(|(_, reference)| *reference == style.object);
            in_scope = scoped.is_some();
            if !self.embedded.contains_key(key) {
                let object = match scoped {
                    Some((object, _)) => Some(object),
                    None => style.object.map(|reference| document.load_object(reference)).transpose()?,
                };
                if let Some(object) = object {
                    let font = FontInfo::from_dict(&object, document)?;
                    self.embedded.insert(key.clone(), EmbeddedEvidence::read(&font, codes));
                }
            }
        }
        let can_reuse = in_scope && key.as_ref().and_then(|key| self.embedded.get(key))
            .and_then(Option::as_ref).is_some_and(|evidence| {
                text.chars().all(|ch| evidence.gids.contains_key(&ch))
            });
        if !text.is_empty() && !can_reuse && !self.candidates.contains_key(&style.face) {
            let candidates = self.find_candidates(&style.face);
            self.candidates.insert(style.face.clone(), candidates);
        }
        let evidence = key.as_ref().and_then(|key| self.embedded.get(key)).and_then(Option::as_ref);
        if let Some(codes) = codes {
            if !text.is_empty() && can_reuse {
                let glyphs = text.char_indices().map(|(byte_start, ch)| {
                    let PublicCode { code, len, width, .. } = codes[&ch];
                    EncodedGlyph { byte_start, code, len, advance: width, width, offset: [0.0; 2],
                        end_space: code == 32 && len == 1 }
                }).collect();
                return Ok(Some((FontRun { fresh: None, glyphs }, FontChoice::Embedded)));
            }
        }
        for &(id, choice) in &self.candidates[&style.face] {
            let face = &self.fresh[id];
            if !text.chars().all(|ch| face.font.glyph_id(ch as u32).is_some_and(|gid| gid != 0)) {
                continue;
            }
            if choice == FontChoice::ExactSystem && evidence.is_some_and(|source| {
                !source.matches(face)
            }) {
                continue;
            }
            let glyphs = face.encode(text);
            return Ok(Some((FontRun { fresh: Some(id), glyphs }, choice)));
        }
        Ok(None)
    }

    pub(super) fn slice(
        &self,
        font: &FontRun,
        text: &str,
        range: std::ops::Range<usize>,
    ) -> FontRun {
        let glyphs = if let Some(id) = font.fresh {
            self.fresh[id].encode(&text[range])
        } else {
            font.glyphs.iter().filter(|g| range.contains(&g.byte_start)).map(|g| {
                EncodedGlyph { byte_start: g.byte_start - range.start, ..*g }
            }).collect()
        };
        FontRun { fresh: font.fresh, glyphs }
    }

    pub(super) fn retain(&mut self, run: &FontRun, text: &str) {
        if let Some(id) = run.fresh {
            self.fresh[id].used.extend(text.chars());
        }
    }

    fn find_candidates(&mut self, name: &str) -> Vec<Candidate> {
        let normalized = name.to_ascii_lowercase();
        let bold = normalized.contains("bold");
        let weight = if bold { 700 } else { 400 };
        let italic = normalized.contains("italic") || normalized.contains("oblique");
        let (alias, metric) = family(&normalized);
        let mut result = Vec::new();
        #[cfg(feature = "system-fonts")]
        {
            let exact = self.system.replacement_face(Some(name), name, weight, italic);
            self.add_candidate(&mut result, exact, FontChoice::ExactSystem);
            if let Some(alias) = alias {
                let matched = self.system.replacement_face(None, alias, weight, italic);
                self.add_candidate(&mut result, matched, FontChoice::ExactSystem);
            }
            for fallback in metric.into_iter().chain([
                if metric == Some("Liberation Serif") { "DejaVu Serif" }
                else if metric == Some("Liberation Mono") { "DejaVu Sans Mono" }
                else { "DejaVu Sans" },
                "Noto Sans",
            ]) {
                let matched = self.system.replacement_face(None, fallback, weight, italic);
                self.add_candidate(&mut result, matched, FontChoice::Substitute);
            }
        }
        #[cfg(not(feature = "system-fonts"))]
        let _ = (weight, italic, alias, metric);
        let (bytes, name) = if bold {
            (bundled::DEJAVU_SANS_BOLD, "DejaVuSans-Bold")
        } else {
            (bundled::DEJAVU_SANS, "DejaVuSans")
        };
        self.add_candidate(&mut result, Some((bytes.to_vec(), 0, name.into())), FontChoice::Substitute);
        #[cfg(any(feature = "cjk-form-fonts", feature = "cjk-render-fallback"))]
        for (fallback, name) in [
            (crate::fonts::form_fallback::Fallback::Cjk, "DroidSansFallback"),
            (crate::fonts::form_fallback::Fallback::Emoji, "NotoEmoji"),
        ] {
            let bytes = crate::fonts::form_fallback::font_bytes(fallback);
            self.add_candidate(&mut result, Some((bytes.to_vec(), 0, name.into())), FontChoice::Substitute);
        }
        result
    }

    fn add_candidate(
        &mut self,
        candidates: &mut Vec<Candidate>,
        source: Option<(Vec<u8>, u32, String)>,
        choice: FontChoice,
    ) {
        let Some((bytes, index, name)) = source else { return };
        let Ok(parsed) = ttf_parser::Face::parse(&bytes, index) else { return };
        if parsed.tables().glyf.is_none() || parsed.is_variable()
            || !parsed.is_subsetting_allowed() || !parsed.is_outline_embedding_allowed()
        {
            return;
        }

        let key = (name, index);
        let id = if let Some(&id) = self.loaded_faces.get(&key) {
            id
        } else {
            let Ok(font) = EmbeddedFont::from_index(Some(key.0.clone()), bytes, index) else { return };
            let id = self.fresh.len();
            self.fresh.push(Face { font, index, used: BTreeSet::new() });
            self.loaded_faces.insert(key, id);
            id
        };
        if !candidates.iter().any(|(existing, _)| *existing == id) {
            candidates.push((id, choice));
        }
    }

    pub(super) fn stage(&mut self, editor: &mut DocumentEditor) -> Result<Vec<Option<StagedFont>>> {
        self.fresh.iter_mut().map(|face| {
            if face.used.is_empty() {
                return Ok(None);
            }
            let text: String = face.used.iter().collect();
            let gids = face.font.encode_string(&text);
            let mapping: BTreeMap<_, _> = face.used.iter().copied().zip(gids).collect();
            let (reference, cids) = editor.stage_replacement_font(&mut face.font, face.index, &mapping)?;
            Ok(Some(StagedFont { reference, cids }))
        }).collect()
    }
}

struct EmbeddedEvidence {
    data: Arc<Vec<u8>>,
    gids: BTreeMap<char, u16>,
}

impl EmbeddedEvidence {
    fn read(font: &FontInfo, codes: &BTreeMap<char, PublicCode>) -> Option<Self> {
        let data = font.embedded_font_data.as_ref()?.clone();
        let face = ttf_parser::Face::parse(&data, 0).ok()?;
        let gids = codes.iter().filter_map(|(&ch, public)| {
            let gid = if font.subtype == "Type0" {
                let cid = u16::try_from(public.cid).ok()?;
                if let Some(map) = &font.cff_cid_to_gid {
                    *map.get(&cid)?
                } else {
                    font.cid_to_gid_map.as_ref().map_or(cid, |map| map.get_gid(cid))
                }
            } else {
                let byte = u8::try_from(public.code).ok()?;
                font.diff_glyph_names.get(&byte).and_then(|name| face.glyph_index_by_name(name))
                    .or_else(|| face.glyph_index(ch))?.0
            };
            (gid != 0 && gid < face.number_of_glyphs()).then_some((ch, gid))
        }).collect();
        Some(Self { data, gids })
    }

    fn matches(&self, candidate: &Face) -> bool {
        let (Ok(source), Ok(target)) = (
            ttf_parser::Face::parse(&self.data, 0),
            ttf_parser::Face::parse(candidate.font.font_data(), candidate.index),
        ) else { return false };
        if source.units_per_em() != target.units_per_em() {
            return false;
        }
        self.gids.iter().all(|(&ch, &gid)| {
            target.glyph_index(ch).is_some_and(|target_gid| {
                crate::redaction::font_scrub::matching_outlines(&source, ttf_parser::GlyphId(gid), &target, target_gid)
            })
        })
    }
}

impl Face {
    fn encode(&self, text: &str) -> Vec<EncodedGlyph> {
        let glyphs: Vec<_> = text.char_indices().map(|(byte_start, ch)| {
            let width = f32::from(self.font.char_width(ch as u32)) / 1000.0;
            EncodedGlyph { byte_start, code: ch as u32, len: 2, advance: width, width,
                offset: [0.0; 2], end_space: ch == ' ' }
        }).collect();

        #[cfg(feature = "system-fonts")]
        let mut glyphs = glyphs;
        #[cfg(feature = "system-fonts")]
        if let (Ok(face), Some(shaped)) = (
            ttf_parser::Face::parse(self.font.font_data(), self.index),
            crate::writer::font_shaping::shape_latin(text, self.font.font_data(), self.index),
        ) {
            if shaped.glyphs.len() == glyphs.len() && shaped.glyphs.iter().zip(&glyphs).all(|(g, code)| {
                g.cluster as usize == code.byte_start && Some(g.glyph_id) == self.font.glyph_id(code.code)
            }) {
                let em = f32::from(face.units_per_em());
                for (source, target) in shaped.glyphs.iter().zip(&mut glyphs) {
                    target.advance = source.x_advance as f32 / em;
                    target.offset = [source.x_offset as f32 / em, source.y_offset as f32 / em];
                }
            }
        }
        glyphs
    }
}

pub(super) fn base_name(name: &str) -> &str {
    if crate::redaction::font_scrub::has_subset_prefix(name) { &name[7..] } else { name }
}

fn family(name: &str) -> (Option<&'static str>, Option<&'static str>) {
    if name.starts_with("arial") {
        (Some("Arial"), Some("Liberation Sans"))
    } else if name.starts_with("helveticaneue") || name.starts_with("helvetica neue") {
        (Some("Helvetica Neue"), Some("Liberation Sans"))
    } else if name.starts_with("helvetica") {
        (Some("Helvetica"), Some("Liberation Sans"))
    } else if name.starts_with("timesnewroman") || name.starts_with("times new roman") {
        (Some("Times New Roman"), Some("Liberation Serif"))
    } else if name.starts_with("times") {
        (Some("Times"), Some("Liberation Serif"))
    } else if name.starts_with("couriernew") || name.starts_with("courier new") {
        (Some("Courier New"), Some("Liberation Mono"))
    } else if name.starts_with("courier") {
        (Some("Courier"), Some("Liberation Mono"))
    } else if name.starts_with("georgia") {
        (Some("Georgia"), None)
    } else if name.starts_with("dejavusansmono") {
        (Some("DejaVu Sans Mono"), None)
    } else if name.starts_with("dejavusans") {
        (Some("DejaVu Sans"), None)
    } else if name.starts_with("dejavuserif") {
        (Some("DejaVu Serif"), None)
    } else {
        (None, None)
    }
}

/// An invalid or missing mapping would make the emitted text unrecoverable.
pub(super) fn missing_cid() -> Error {
    Error::InvalidOperation("missing replacement CID".into())
}
