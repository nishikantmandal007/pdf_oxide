//! Lossless glyph records with immutable source identities.
//!
//! Every glyph shown by a page, including glyphs inside Form XObjects, is
//! reported once per execution. Nothing is sorted, merged or deduplicated:
//! two glyphs drawn at the same origin are two records. A glyph is identified
//! by its execution path, not by what it looks like, so the same Form drawn
//! twice yields two distinct identities; `forms` names the shared Form objects.
//!
//! Text state follows ISO 32000-1:2008 §9.3 and §9.4. Fonts whose code
//! boundaries or displacement cannot be established exactly are refused.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use super::geometry::{PageGeometry, Quad};
use super::standard_fonts;
use super::stream::{named_resource, resolve, ContentStream, PageContent};
use crate::content::{Matrix, Operator, TextElement};
use crate::fonts::FontInfo;
use crate::geometry::Point;
use crate::object::{Object, ObjectRef};
use crate::{Error, PdfDocument, Result};

/// Where a glyph's encoded bytes live.
///
/// `path` lists the operator index of each `Do` from the page stream down to
/// the stream that holds the glyph. `operator` indexes that stream's
/// operators, `string` the show string within the operator (the element index
/// for `TJ`, zero otherwise), and `offset..offset + len` the code bytes within
/// that string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlyphId {
    /// Operator index of each invoking `Do`, outermost first.
    pub path: Arc<[usize]>,
    /// Operator index within the stream that holds the glyph.
    pub operator: usize,
    /// Show-string index within the operator: the `TJ` element index, otherwise zero.
    pub string: usize,
    /// Byte offset of the code within the decoded show string.
    pub offset: usize,
    /// Number of bytes in the character code.
    pub len: usize,
}

impl fmt::Display for GlyphId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path: Vec<String> = self.path.iter().map(usize::to_string).collect();
        write!(f, "{}/{}:{}@{}+{}", path.join("."), self.operator, self.string, self.offset, self.len)
    }
}

/// A colour in effect when a glyph was shown.
#[derive(Debug, Clone, PartialEq)]
pub struct Color {
    /// Colour space name as set in the content.
    pub space: String,
    /// Colour components in that space.
    pub components: Vec<f32>,
}

impl Color {
    fn initial(space: &str) -> Self {
        let components = match space {
            "DeviceGray" | "CalGray" | "G" => vec![0.0],
            "DeviceRGB" | "CalRGB" | "Lab" | "RGB" => vec![0.0, 0.0, 0.0],
            "DeviceCMYK" | "CMYK" => vec![0.0, 0.0, 0.0, 1.0],
            _ => Vec::new(),
        };
        Self { space: space.to_string(), components }
    }
}

/// One glyph execution.
#[derive(Debug, Clone)]
pub struct GlyphRecord {
    /// Immutable source identity.
    pub id: GlyphId,
    /// Form XObject invoked by each `Do` in `id.path`; glyphs with equal
    /// entries share the same Form bytes.
    pub forms: Arc<[Option<ObjectRef>]>,
    /// Character code.
    pub code: u32,
    /// Unicode text for the code, U+FFFD when unmapped.
    pub unicode: Arc<str>,
    /// Font resource name used by `Tf`.
    pub font_resource: Arc<str>,
    /// Font object, when indirect.
    pub font_object: Option<ObjectRef>,
    /// Font /BaseFont.
    pub base_font: Arc<str>,
    /// Text font size `Tfs`.
    pub font_size: f32,
    /// Character spacing `Tc`.
    pub character_spacing: f32,
    /// Word spacing `Tw`.
    pub word_spacing: f32,
    /// Horizontal scaling `Th` as a fraction.
    pub horizontal_scaling: f32,
    /// Text rise `Ts`.
    pub rise: f32,
    /// Text rendering mode `Tr`.
    pub render_mode: u8,
    /// Fill colour in effect.
    pub fill: Arc<Color>,
    /// Stroke colour in effect, used by render modes 1, 2, 5 and 6.
    pub stroke: Arc<Color>,
    /// Horizontal displacement `w0` in glyph space units of the em.
    pub width: f32,
    /// Font ascent as a fraction of the em.
    pub ascent: f32,
    /// Font descent as a fraction of the em.
    pub descent: f32,
    /// Text rendering matrix in PDF user space (§9.4.4).
    pub rendering_matrix: Matrix,
    /// Glyph origin in Maya page space.
    pub origin: Point,
    /// Corners in Maya page space: lower-left, lower-right, upper-right, upper-left
    /// in glyph space.
    pub quad: Quad,
    /// Length in Maya page space of the pen displacement this glyph causes;
    /// unsigned, so mirrored or negative `Tz` text reports a positive length.
    pub advance: f32,
    /// Vertical em size in Maya page space after every transform.
    pub effective_size: f32,
}

impl GlyphRecord {
    /// Encoded bytes of the character code.
    pub fn bytes(&self) -> Vec<u8> {
        self.code.to_be_bytes()[4 - self.id.len..].to_vec()
    }
}

/// Fonts parsed for one document generation, shared by every page.
#[derive(Default)]
pub struct FontCache(Mutex<(u64, HashMap<ObjectRef, Arc<Font>>)>);

impl fmt::Debug for FontCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FontCache")
    }
}

/// Execute a page's strict content and return every glyph in execution order.
pub fn page_glyphs(
    document: &PdfDocument,
    generation: u64,
    fonts: &FontCache,
    content: &PageContent,
    geometry: &PageGeometry,
) -> Result<Vec<GlyphRecord>> {
    let mut cache = fonts.0.lock().unwrap_or_else(|poisoned| {
        fonts.0.clear_poison();
        let mut cache = poisoned.into_inner();
        cache.1.clear();
        cache
    });
    if cache.0 != generation {
        *cache = (generation, HashMap::new());
    }
    let mut walker = Walker {
        document,
        geometry,
        fonts: &mut cache.1,
        unicode: HashMap::new(),
        path: Arc::from([]),
        forms: Arc::from([]),
        glyphs: Vec::new(),
    };
    let state = GraphicsState::default();
    walker.stream(&content.stream, state)?;
    Ok(walker.glyphs)
}

#[derive(Clone)]
struct TextState {
    matrix: Matrix,
    line: Matrix,
    character_spacing: f32,
    word_spacing: f32,
    horizontal_scaling: f32,
    leading: f32,
    rise: f32,
    render_mode: u8,
    font: Option<(Arc<str>, Option<ObjectRef>, Arc<Font>)>,
    font_size: f32,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            matrix: Matrix::identity(),
            line: Matrix::identity(),
            character_spacing: 0.0,
            word_spacing: 0.0,
            horizontal_scaling: 1.0,
            leading: 0.0,
            rise: 0.0,
            render_mode: 0,
            font: None,
            font_size: 0.0,
        }
    }
}

#[derive(Clone)]
struct GraphicsState {
    ctm: Matrix,
    fill: Arc<Color>,
    stroke: Arc<Color>,
    text: TextState,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Matrix::identity(),
            fill: Arc::new(Color::initial("DeviceGray")),
            stroke: Arc::new(Color::initial("DeviceGray")),
            text: TextState::default(),
        }
    }
}

/// How a font's codes are split and how wide each glyph is (§9.6.2, §9.7.4).
enum Metrics {
    /// Identity-H composite font: two-byte codes, CID = code, `/W` and `/DW`.
    Composite,
    /// Simple font with `/Widths`; codes outside the range take `/MissingWidth`.
    Widths { first: u32, widths: Vec<f32>, missing: f32 },
    /// Standard-14 font without `/Widths`: Adobe AFM widths by glyph name.
    Standard { font: &'static str, base: &'static str },
}

/// A parsed font and how its codes are measured.
pub struct Font {
    info: Arc<FontInfo>,
    base_font: Arc<str>,
    metrics: Metrics,
}

struct Walker<'a> {
    document: &'a PdfDocument,
    geometry: &'a PageGeometry,
    fonts: &'a mut HashMap<ObjectRef, Arc<Font>>,
    /// Keyed by font address; each entry holds its font so the address cannot be reused.
    unicode: HashMap<(usize, u32), (Arc<Font>, Arc<str>)>,
    path: Arc<[usize]>,
    forms: Arc<[Option<ObjectRef>]>,
    glyphs: Vec<GlyphRecord>,
}

impl Walker<'_> {
    fn stream(&mut self, stream: &ContentStream, entry: GraphicsState) -> Result<()> {
        let mut state = entry;
        let mut saved: Vec<GraphicsState> = Vec::new();
        let forms: HashMap<usize, usize> =
            stream.forms.iter().enumerate().map(|(i, form)| (form.operator_index, i)).collect();
        for (index, spanned) in stream.operators.iter().enumerate() {
            let text = &mut state.text;
            match &spanned.operator {
                Operator::SaveState => saved.push(state.clone()),
                Operator::RestoreState => {
                    let (matrix, line) = (text.matrix, text.line);
                    state = saved.pop().ok_or_else(|| Error::InvalidPdf("unbalanced Q".into()))?;
                    state.text.matrix = matrix;
                    state.text.line = line;
                },
                Operator::Cm { a, b, c, d, e, f } => {
                    state.ctm = Matrix { a: *a, b: *b, c: *c, d: *d, e: *e, f: *f }.multiply(&state.ctm);
                },
                Operator::BeginText => {
                    text.matrix = Matrix::identity();
                    text.line = Matrix::identity();
                },
                Operator::EndText => {},
                Operator::Tc { char_space } => text.character_spacing = *char_space,
                Operator::Tw { word_space } => text.word_spacing = *word_space,
                Operator::Tz { scale } => text.horizontal_scaling = *scale / 100.0,
                Operator::TL { leading } => text.leading = *leading,
                Operator::Ts { rise } => text.rise = *rise,
                Operator::Tr { render } => text.render_mode = *render,
                Operator::Tf { font, size } => {
                    let (object, info) = self.font(&stream.resources, font)?;
                    text.font = Some((Arc::from(font.as_str()), object, info));
                    text.font_size = *size;
                },
                Operator::Td { tx, ty } => move_line(text, *tx, *ty),
                Operator::TD { tx, ty } => {
                    text.leading = -*ty;
                    move_line(text, *tx, *ty);
                },
                Operator::Tm { a, b, c, d, e, f } => {
                    text.line = Matrix { a: *a, b: *b, c: *c, d: *d, e: *e, f: *f };
                    text.matrix = text.line;
                },
                Operator::TStar => next_line(text),
                Operator::Tj { text: bytes } => {
                    self.show(&mut state, index, 0, bytes)?;
                },
                Operator::Quote { text: bytes } => {
                    next_line(&mut state.text);
                    self.show(&mut state, index, 0, bytes)?;
                },
                Operator::DoubleQuote { word_space, char_space, text: bytes } => {
                    state.text.word_spacing = *word_space;
                    state.text.character_spacing = *char_space;
                    next_line(&mut state.text);
                    self.show(&mut state, index, 0, bytes)?;
                },
                Operator::TJ { array } => {
                    for (element, item) in array.iter().enumerate() {
                        match item {
                            TextElement::String(bytes) => self.show(&mut state, index, element, bytes)?,
                            TextElement::Offset(amount) => {
                                let text = &mut state.text;
                                let tx = -amount / 1000.0 * text.font_size * text.horizontal_scaling;
                                text.matrix = Matrix::translation(tx, 0.0).multiply(&text.matrix);
                            },
                        }
                    }
                },
                Operator::SetFillGray { gray } => {
                    state.fill = Arc::new(Color { space: "DeviceGray".into(), components: vec![*gray] });
                },
                Operator::SetFillRgb { r, g, b } => {
                    state.fill = Arc::new(Color { space: "DeviceRGB".into(), components: vec![*r, *g, *b] });
                },
                Operator::SetFillCmyk { c, m, y, k } => {
                    state.fill = Arc::new(Color { space: "DeviceCMYK".into(), components: vec![*c, *m, *y, *k] });
                },
                Operator::SetFillColorSpace { name } => state.fill = Arc::new(Color::initial(name)),
                Operator::SetFillColor { components } | Operator::SetFillColorN { components, .. } => {
                    Arc::make_mut(&mut state.fill).components = components.clone();
                },
                Operator::SetStrokeGray { gray } => {
                    state.stroke = Arc::new(Color { space: "DeviceGray".into(), components: vec![*gray] });
                },
                Operator::SetStrokeRgb { r, g, b } => {
                    state.stroke = Arc::new(Color { space: "DeviceRGB".into(), components: vec![*r, *g, *b] });
                },
                Operator::SetStrokeCmyk { c, m, y, k } => {
                    state.stroke = Arc::new(Color { space: "DeviceCMYK".into(), components: vec![*c, *m, *y, *k] });
                },
                Operator::SetStrokeColorSpace { name } => state.stroke = Arc::new(Color::initial(name)),
                Operator::SetStrokeColor { components } | Operator::SetStrokeColorN { components, .. } => {
                    Arc::make_mut(&mut state.stroke).components = components.clone();
                },
                Operator::Do { .. } => {
                    if let Some(&form) = forms.get(&index) {
                        let invocation = &stream.forms[form];
                        let mut inner = state.clone();
                        inner.ctm = invocation.matrix.multiply(&state.ctm);
                        inner.text.matrix = Matrix::identity();
                        inner.text.line = Matrix::identity();
                        let outer = (self.path.clone(), self.forms.clone());
                        self.path = outer.0.iter().copied().chain([index]).collect();
                        self.forms = outer.1.iter().copied().chain([invocation.object]).collect();
                        let result = self.stream(&invocation.stream, inner);
                        (self.path, self.forms) = outer;
                        result?;
                    }
                },
                _ => {},
            }
        }
        Ok(())
    }

    fn font(&mut self, resources: &HashMap<String, Object>, name: &str) -> Result<(Option<ObjectRef>, Arc<Font>)> {
        let (value, object) = named_resource(self.document, resources, "Font", name)?;
        if let Some(font) = object.and_then(|reference| self.fonts.get(&reference)) {
            return Ok((object, font.clone()));
        }
        let info = Arc::new(FontInfo::from_dict(&value, self.document)?);
        let dict = value.as_dict().ok_or_else(|| Error::InvalidPdf(format!("font /{name} is not a dictionary")))?;
        let refuse = |why: &str| Error::Unsupported(format!("font /{name}: {why}"));
        if dict.contains_key("ToUnicode") && info.to_unicode.as_ref().and_then(|lazy| lazy.get()).is_none() {
            return Err(refuse("ToUnicode is present but unreadable"));
        }
        let metrics = match dict.get("Subtype").and_then(Object::as_name) {
            Some("Type0") => self.composite(dict).map_err(|why| refuse(&why))?,
            Some("Type1" | "MMType1" | "TrueType") => self.simple(dict, &info).map_err(|why| refuse(&why))?,
            Some("Type3") => return Err(refuse("Type3 glyph space is not supported yet")),
            _ => return Err(refuse("unknown /Subtype")),
        };
        let font = Arc::new(Font { base_font: Arc::from(info.base_font.as_str()), info, metrics });
        if let Some(reference) = object {
            self.fonts.insert(reference, font.clone());
        }
        Ok((object, font))
    }

    fn resolved(&self, value: Option<&Object>) -> std::result::Result<Option<Object>, String> {
        value.map(|value| resolve(self.document, value).map(|(object, _)| object).map_err(|e| e.to_string())).transpose()
    }

    fn composite(&self, dict: &HashMap<String, Object>) -> std::result::Result<Metrics, String> {
        match self.resolved(dict.get("Encoding"))? {
            Some(Object::Name(name)) if name == "Identity-H" => {},
            _ => return Err("only /Identity-H composite fonts are supported".into()),
        }
        let descendant = match self.resolved(dict.get("DescendantFonts"))? {
            Some(Object::Array(items)) if items.len() == 1 => self.resolved(items.first())?,
            _ => None,
        };
        match descendant.as_ref().and_then(Object::as_dict).and_then(|d| d.get("Subtype")).and_then(Object::as_name) {
            Some("CIDFontType0" | "CIDFontType2") => Ok(Metrics::Composite),
            _ => Err("missing or invalid descendant CIDFont".into()),
        }
    }

    fn simple(&self, dict: &HashMap<String, Object>, info: &FontInfo) -> std::result::Result<Metrics, String> {
        let number = |value: Option<Object>| match value {
            Some(Object::Integer(n)) => Ok(n as f32),
            Some(Object::Real(n)) => Ok(n as f32),
            _ => Err("expected a number".to_string()),
        };
        if let Some(items) = self.resolved(dict.get("Widths"))? {
            let Object::Array(items) = items else { return Err("/Widths is not an array".into()) };
            let first = number(self.resolved(dict.get("FirstChar"))?)? as u32;
            let widths = items.iter().map(|item| number(self.resolved(Some(item))?)).collect::<std::result::Result<_, _>>()?;
            let descriptor = self.resolved(dict.get("FontDescriptor"))?;
            let missing = match descriptor.as_ref().and_then(Object::as_dict).and_then(|d| d.get("MissingWidth")) {
                Some(value) => number(self.resolved(Some(value))?)?,
                None => 0.0,
            };
            return Ok(Metrics::Widths { first, widths, missing });
        }
        let font = standard_fonts::canonical(&info.base_font)
            .ok_or_else(|| format!("no /Widths and /{} is not a standard 14 font", info.base_font))?;
        let base = match self.resolved(dict.get("Encoding"))? {
            Some(Object::Name(name)) => Some(name),
            Some(Object::Dictionary(encoding)) => encoding.get("BaseEncoding").and_then(Object::as_name).map(str::to_string),
            None => None,
            Some(_) => return Err("invalid /Encoding".into()),
        };
        let base = match (base.as_deref(), font) {
            (_, "Symbol" | "ZapfDingbats") => font,
            (Some("WinAnsiEncoding"), _) => "WinAnsiEncoding",
            (Some("MacRomanEncoding"), _) => "MacRomanEncoding",
            (Some("StandardEncoding") | None, _) => "StandardEncoding",
            (Some(other), _) => return Err(format!("unsupported base encoding /{other}")),
        };
        Ok(Metrics::Standard { font, base })
    }

    fn show(&mut self, state: &mut GraphicsState, operator: usize, string: usize, bytes: &[u8]) -> Result<()> {
        let text = &state.text;
        let (resource, object, font) = text.font.clone()
            .ok_or_else(|| Error::InvalidPdf("text shown before Tf".into()))?;
        let info = &font.info;
        let step = if matches!(font.metrics, Metrics::Composite) { 2 } else { 1 };
        if bytes.len() % step != 0 {
            return Err(Error::InvalidPdf(format!("show string for /{resource} is not a whole number of codes")));
        }
        let mut matrix = text.matrix;
        let mut offset = 0;
        while offset < bytes.len() {
            let code = bytes[offset..offset + step].iter().fold(0u32, |acc, byte| acc << 8 | u32::from(*byte));
            let width = glyph_width(&font, code)
                .ok_or_else(|| Error::Unsupported(format!("font /{resource}: no width for code {code}")))?;
            let params = Matrix {
                a: text.font_size * text.horizontal_scaling,
                b: 0.0,
                c: 0.0,
                d: text.font_size,
                e: 0.0,
                f: text.rise,
            };
            let rendering = params.multiply(&matrix).multiply(&state.ctm);
            let word = step == 1 && code == 32;
            let tx = (width * text.font_size + text.character_spacing + if word { text.word_spacing } else { 0.0 })
                * text.horizontal_scaling;
            let next = Matrix::translation(tx, 0.0).multiply(&matrix);
            let to_page = self.geometry.user_to_page;
            let corner = |x: f32, y: f32| {
                let user = rendering.transform_point(x, y);
                to_page.transform_point(user.x, user.y)
            };
            let origin = corner(0.0, 0.0);
            let pen = Matrix { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: 0.0, f: text.rise }
                .multiply(&next)
                .multiply(&state.ctm)
                .transform_point(0.0, 0.0);
            let pen = to_page.transform_point(pen.x, pen.y);
            let vertical = corner(0.0, 1.0);
            self.glyphs.push(GlyphRecord {
                id: GlyphId { path: self.path.clone(), operator, string, offset, len: step },
                forms: self.forms.clone(),
                code,
                unicode: self.unicode.entry((Arc::as_ptr(&font) as usize, code))
                    .or_insert_with(|| (font.clone(), Arc::from(unicode(info, code))))
                    .1
                    .clone(),
                font_resource: resource.clone(),
                font_object: object,
                base_font: font.base_font.clone(),
                font_size: text.font_size,
                character_spacing: text.character_spacing,
                word_spacing: text.word_spacing,
                horizontal_scaling: text.horizontal_scaling,
                rise: text.rise,
                render_mode: text.render_mode,
                fill: state.fill.clone(),
                stroke: state.stroke.clone(),
                width,
                ascent: info.ascent,
                descent: info.descent,
                rendering_matrix: rendering,
                origin,
                quad: [
                    corner(0.0, info.descent),
                    corner(width, info.descent),
                    corner(width, info.ascent),
                    corner(0.0, info.ascent),
                ],
                advance: distance(origin, pen),
                effective_size: distance(origin, vertical),
            });
            matrix = next;
            offset += step;
        }
        state.text.matrix = matrix;
        Ok(())
    }
}

fn move_line(text: &mut TextState, tx: f32, ty: f32) {
    text.line = Matrix::translation(tx, ty).multiply(&text.line);
    text.matrix = text.line;
}

fn next_line(text: &mut TextState) {
    let leading = text.leading;
    move_line(text, 0.0, -leading);
}

/// A present ToUnicode entry is used exactly as written (§9.10.2); only codes
/// it does not map fall back to the font's other encodings.
fn unicode(info: &FontInfo, code: u32) -> String {
    let mapped = info.to_unicode.as_ref().and_then(|lazy| lazy.get())
        .and_then(|cmap| cmap.get(&code).map(|text| text.into_owned()));
    mapped.or_else(|| info.char_to_unicode(code)).unwrap_or_else(|| "\u{FFFD}".to_string())
}

fn glyph_width(font: &Font, code: u32) -> Option<f32> {
    let width = match &font.metrics {
        Metrics::Composite => {
            let info = &font.info;
            let default = if info.has_explicit_dw { info.cid_default_width } else { 1000.0 };
            info.cid_widths.as_ref().and_then(|widths| widths.get(&(code as u16)).copied()).unwrap_or(default)
        },
        Metrics::Widths { first, widths, missing } => {
            code.checked_sub(*first).and_then(|index| widths.get(index as usize)).copied().unwrap_or(*missing)
        },
        Metrics::Standard { font: name, base } => {
            let byte = u8::try_from(code).ok()?;
            let glyph = font.info.diff_glyph_names.get(&byte).map(String::as_str)
                .or_else(|| standard_fonts::encoding(base, byte))?;
            standard_fonts::width(name, glyph)?
        },
    };
    Some(width / 1000.0)
}

fn distance(a: Point, b: Point) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}
