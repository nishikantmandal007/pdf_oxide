//! Plain Python projection of Maya's read-only page trace.

use pyo3::conversion::IntoPyObjectExt;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use crate::content::Matrix;
use crate::geometry::Point;
use crate::maya::glyphs::{Color, GlyphRecord};
use crate::maya::stream::SurfaceKind;
use crate::maya::trace::*;
use crate::object::ObjectRef;

macro_rules! dict {
    ($py:expr; $($name:literal => $value:expr),* $(,)?) => {{
        let result = PyDict::new($py);
        $(result.set_item(pyo3::intern!($py, $name), $value)?;)*
        result
    }};
}

fn matrix(m: Matrix) -> Vec<f32> {
    vec![m.a, m.b, m.c, m.d, m.e, m.f]
}

fn point(p: Point) -> Vec<f32> {
    vec![p.x, p.y]
}

fn object(reference: ObjectRef) -> Vec<u32> {
    vec![reference.id, u32::from(reference.gen)]
}

fn rule(value: FillRule) -> &'static str {
    match value {
        FillRule::NonZero => "nonzero",
        FillRule::EvenOdd => "evenodd",
    }
}

fn source<'py>(py: Python<'py>, value: &TraceSource) -> PyResult<Bound<'py, PyDict>> {
    Ok(dict!(py;
        "path" => value.path.to_vec(),
        "operator" => value.operator,
        "ctm" => matrix(value.ctm),
    ))
}

fn color<'py>(py: Python<'py>, value: &Color) -> PyResult<Bound<'py, PyDict>> {
    Ok(dict!(py; "space" => &value.space, "components" => &value.components))
}

fn path<'py>(py: Python<'py>, value: &[Subpath]) -> PyResult<Vec<Bound<'py, PyDict>>> {
    value.iter().map(|subpath| {
        let rect_segments = subpath.rectangle.map(|[_, a, b, c]| [a, b, c].map(PathSegment::Line));
        let segments = rect_segments.as_ref().map(|segments| segments.as_slice()).unwrap_or(&subpath.segments);
        let segments = segments.iter().map(|segment| {
            Ok(match segment {
                PathSegment::Line(end) => dict!(py; "kind" => "line", "points" => vec![point(*end)]),
                PathSegment::Cubic(points) => dict!(py; "kind" => "cubic", "points" => points.map(point).to_vec()),
            })
        }).collect::<PyResult<Vec<_>>>()?;
        Ok(dict!(py;
            "start" => point(subpath.start),
            "segments" => segments,
            "closed" => subpath.closed,
            "rectangle" => subpath.rectangle.is_some(),
        ))
    }).collect()
}

fn optional<'py>(py: Python<'py>, value: &OptionalContent) -> PyResult<Bound<'py, PyDict>> {
    Ok(dict!(py;
        "object" => value.object.map(object),
        "name" => &value.name,
        "kind" => &value.kind,
        "default_visible" => value.default_visible,
    ))
}

fn metadata_dict<'py>(
    py: Python<'py>,
    items: &std::collections::BTreeMap<String, TraceValue>,
) -> PyResult<Bound<'py, PyDict>> {
    let result = PyDict::new(py);
    for (key, value) in items {
        result.set_item(key, metadata_value(py, value)?)?;
    }
    Ok(result)
}

fn metadata_value(py: Python<'_>, value: &TraceValue) -> PyResult<Py<PyAny>> {
    match value {
        TraceValue::Null => Ok(py.None()),
        TraceValue::Boolean(value) => value.into_py_any(py),
        TraceValue::Integer(value) => value.into_py_any(py),
        TraceValue::Real(value) => value.into_py_any(py),
        TraceValue::Name(value) => format!("/{value}").into_py_any(py),
        TraceValue::String(value) => value.into_py_any(py),
        TraceValue::Array(items) => Ok(PyList::new(py, items.iter().map(|v| metadata_value(py, v)).collect::<PyResult<Vec<_>>>()?)?.into_any().unbind()),
        TraceValue::Dictionary(items) => Ok(metadata_dict(py, items)?.into_any().unbind()),
    }
}

type DictList<'py> = Vec<Bound<'py, PyDict>>;

/// Columnar primitive lists avoid allocating Python dicts and point lists for
/// every glyph. Consecutive glyphs from one operator share a show record.
fn glyphs<'py>(py: Python<'py>, values: &[TraceGlyph]) -> PyResult<Bound<'py, PyDict>> {
    let n = values.len();
    let mut shows = Vec::new();
    let mut styles = Vec::new();
    let mut previous_style: Option<&GlyphRecord> = None;
    let adjustments = PyDict::new(py);
    let mut shows_at = vec![0];
    for (i, g) in values.iter().enumerate() {
        if i > 0 {
            let id = &values[i - 1].glyph.id;
            if id.path != g.glyph.id.path || id.operator != g.glyph.id.operator {
                shows_at.push(i);
            }
        }
        if !g.tj_before.is_empty() {
            let items = g.tj_before.iter().map(|item| {
                Ok(dict!(py;
                    "operator" => item.operator,
                    "element" => item.element,
                    "value" => item.value,
                    "displacement" => point(item.displacement),
                ))
            }).collect::<PyResult<DictList<'_>>>()?;
            adjustments.set_item(i, items)?;
        }
    }
    shows_at.push(n);
    for range in shows_at.windows(2) {
        let [start, end] = *range else { continue };
        let Some(trace) = values.get(start) else { continue };
        let g = &trace.glyph;
        let linear = |m: Matrix| vec![m.a, m.b, m.c, m.d];
        if previous_style.is_none_or(|previous| !same_style(previous, g)) {
            styles.push(dict!(py;
                "font_resource" => g.font_resource.as_deref(),
                "font_object" => g.font_object.map(object),
                "base_font" => &*g.base_font,
                "font_size" => g.font_size,
                "character_spacing" => g.character_spacing,
                "word_spacing" => g.word_spacing,
                "horizontal_scaling" => g.horizontal_scaling,
                "rise" => g.rise,
                "render_mode" => g.render_mode,
                "fill" => color(py, &g.fill)?,
                "stroke" => color(py, &g.stroke)?,
            ));
            previous_style = Some(g);
        }
        shows.push(dict!(py;
            "start" => start,
            "end" => end,
            "path" => g.id.path.to_vec(),
            "operator" => g.id.operator,
            "forms" => g.forms.iter().map(|r| r.map(object)).collect::<Vec<_>>(),
            "text_matrix_linear" => linear(g.text_matrix),
            "line_matrix" => matrix(g.line_matrix),
            "style" => styles.len() - 1,
            "rendering_matrix_linear" => linear(g.rendering_matrix),
            "ctm" => matrix(trace.ctm),
            "clip" => trace.clip,
            "marked_content" => trace.marked_content,
            "visibility" => trace.visibility,
        ));
    }
    macro_rules! column {
        ($field:ident) => {
            PyList::new(py, values.iter().map(|trace| trace.glyph.$field))?
        };
    }
    macro_rules! positions {
        ($field:ident) => {
            values.iter().flat_map(|trace| [trace.glyph.$field.e, trace.glyph.$field.f]).collect::<Vec<_>>()
        };
    }
    let flatten_quad = |q: [Point; 4]| q.map(|p| [p.x, p.y]).into_iter().flatten();
    let mut user_rects = Vec::with_capacity(n * 4);
    let user_overrides = PyDict::new(py);
    let display_overrides = PyDict::new(py);
    // The input quad and page transform recover every unmodified display quad.
    // Keep a sparse override wherever rectangular clipping changed it.
    for (i, trace) in values.iter().enumerate() {
        let [a, b, c, d] = trace.raw_user_quad;
        user_rects.extend([a.x, a.y, c.x, c.y]);
        if a.x != d.x || b.x != c.x || a.y != b.y || c.y != d.y {
            user_overrides.set_item(i, flatten_quad(trace.raw_user_quad).collect::<Vec<_>>())?;
        }
        if trace.display_quad_clipped {
            display_overrides.set_item(i, flatten_quad(trace.glyph.quad).collect::<Vec<_>>())?;
        }
    }
    Ok(dict!(py;
        "shows" => shows,
        "styles" => styles,
        "string" => PyList::new(py, values.iter().map(|trace| trace.glyph.id.string))?,
        "offset" => PyList::new(py, values.iter().map(|trace| trace.glyph.id.offset))?,
        "len" => PyList::new(py, values.iter().map(|trace| trace.glyph.id.len))?,
        "code" => column!(code),
        "cid" => column!(cid),
        "unicode" => PyList::new(py, values.iter().map(|trace| &*trace.glyph.unicode))?,
        "text_position" => positions!(text_matrix),
        "rendering_position" => positions!(rendering_matrix),
        "width" => column!(width),
        "ascent" => column!(ascent),
        "descent" => column!(descent),
        "origin" => values.iter().flat_map(|g| [g.glyph.origin.x, g.glyph.origin.y]).collect::<Vec<_>>(),
        "user_rects" => user_rects,
        "user_quad_overrides" => user_overrides,
        "display_quad_overrides" => display_overrides,
        "advance" => values.iter().flat_map(|g| [g.glyph.advance.x, g.glyph.advance.y]).collect::<Vec<_>>(),
        "effective_size" => column!(effective_size),
        "visible" => column!(visible),
        "paint_enabled" => PyList::new(py, values.iter().map(|trace| trace.paint_enabled))?,
        "order" => PyList::new(py, values.iter().map(|trace| trace.order))?,
        "tj_before" => adjustments,
        "applied_word_spacing" => PyList::new(py, values.iter().map(|trace| trace.applied_word_spacing))?,
    ))
}

fn same_style(a: &GlyphRecord, b: &GlyphRecord) -> bool {
    a.font_resource == b.font_resource
        && a.font_object == b.font_object
        && a.base_font == b.base_font
        && a.font_size.to_bits() == b.font_size.to_bits()
        && a.character_spacing.to_bits() == b.character_spacing.to_bits()
        && a.word_spacing.to_bits() == b.word_spacing.to_bits()
        && a.horizontal_scaling.to_bits() == b.horizontal_scaling.to_bits()
        && a.rise.to_bits() == b.rise.to_bits()
        && a.render_mode == b.render_mode
        && a.fill == b.fill
        && a.stroke == b.stroke
}

fn surface<'py>(py: Python<'py>, value: &TraceSurface) -> PyResult<Bound<'py, PyDict>> {
    let kind = match &value.kind {
        SurfaceKind::Form => dict!(py; "type" => "form"),
        SurfaceKind::Pattern { stroke } => dict!(py; "type" => "pattern", "stroke" => stroke),
        SurfaceKind::SoftMask { gs_name } => dict!(py; "type" => "soft_mask", "gs_name" => gs_name),
        SurfaceKind::CharProc { glyph_index, string, offset, font_object, font_resource, glyph_name } => {
            dict!(py;
                "type" => "char_proc",
                "glyph_index" => glyph_index,
                "string" => string,
                "offset" => offset,
                "font_object" => font_object.map(object),
                "font_resource" => font_resource,
                "glyph_name" => glyph_name,
            )
        },
        SurfaceKind::Annotation { annot_index, annot_object, ap_path } => dict!(py;
            "type" => "annotation",
            "annotation_index" => annot_index,
            "annotation_object" => annot_object.map(object),
            "ap_path" => ap_path,
        ),
    };
    Ok(dict!(py;
        "source" => source(py, &value.source)?,
        "path" => value.path.to_vec(),
        "object" => value.object.map(object),
        "kind" => kind,
    ))
}

fn paint<'py>(py: Python<'py>, paints: &[PaintedPath]) -> PyResult<Bound<'py, PyDict>> {
    // Pages can paint thousands of identical-style rectangles. Keep the
    // corners, operator indices and order in aligned lists under one source.
    let mut batches = Vec::new();
    let mut paths = Vec::new();
    let mut offset = 0;
    let rect = |value: &PaintedPath| match value.path.as_slice() {
        [subpath] => subpath.rectangle,
        _ => None,
    };
    while let Some(paint) = paints.get(offset) {
        if let Some(corners) = rect(paint) {
            let mut operators = vec![paint.source.operator];
            let mut orders = vec![paint.order];
            let mut coordinates: Vec<_> = corners.into_iter().flat_map(|p| [p.x, p.y]).collect();
            offset += 1;
            for next in &paints[offset..] {
                if next.source.path != paint.source.path || next.source.ctm != paint.source.ctm
                    || next.clip != paint.clip || next.visibility != paint.visibility
                    || next.fill != paint.fill || next.line_width != paint.line_width
                {
                    break;
                }
                let Some(corners) = rect(next) else { break };
                operators.push(next.source.operator);
                orders.push(next.order);
                coordinates.extend(corners.into_iter().flat_map(|p| [p.x, p.y]));
                offset += 1;
            }
            batches.push(dict!(py;
                "path" => paint.source.path.to_vec(),
                "ctm" => matrix(paint.source.ctm),
                "operators" => operators,
                "orders" => orders,
                "corners" => coordinates,
                "clip" => paint.clip,
                "visibility" => paint.visibility,
                "fill" => paint.fill.map(rule),
                "line_width" => paint.line_width,
            ));
        } else {
            paths.push(dict!(py;
                "source" => source(py, &paint.source)?,
                "order" => paint.order,
                "clip" => paint.clip,
                "visibility" => paint.visibility,
                "fill" => paint.fill.map(rule),
                "line_width" => paint.line_width,
                "path" => path(py, &paint.path)?,
                "polylines" => paint.polylines.iter().map(|line| line.iter().copied().map(point).collect::<Vec<_>>()).collect::<Vec<_>>(),
                "bounds" => paint.bounds.to_vec(),
            ));
            offset += 1;
        }
    }
    Ok(dict!(py; "rectangles" => batches, "paths" => paths))
}

pub(super) fn page<'py>(py: Python<'py>, page: PageTrace) -> PyResult<Bound<'py, PyDict>> {
    let g = page.page_geometry;
    let clips = page.clips.iter().map(|value| {
        Ok(dict!(py;
            "parent" => value.parent,
            "source" => source(py, &value.source)?,
            "rule" => rule(value.rule),
            "path" => path(py, &value.path)?,
            "implicit_bbox" => value.implicit_bbox,
        ))
    }).collect::<PyResult<DictList<'_>>>()?;
    let marked = page.marked_content.iter().map(|value| {
        let structure = value.structure.as_ref().map(|s| -> PyResult<_> {
            Ok(dict!(py;
                "object" => s.object.map(object),
                "element_type" => &s.element_type,
                "attributes" => s.attributes.iter().map(|d| metadata_dict(py, d)).collect::<PyResult<DictList<'_>>>()?,
            ))
        }).transpose()?;
        Ok(dict!(py;
            "parent" => value.parent,
            "source" => source(py, &value.source)?,
            "tag" => &value.tag,
            "mcid" => value.mcid,
            "properties_name" => &value.properties_name,
            "structure" => structure,
            "optional_content" => value.optional_content.as_ref().map(|v| optional(py, v)).transpose()?,
        ))
    }).collect::<PyResult<DictList<'_>>>()?;
    let states = page.visibility.iter().map(|value| {
        Ok(dict!(py;
            "fill_alpha" => value.fill_alpha,
            "stroke_alpha" => value.stroke_alpha,
            "soft_mask" => value.soft_mask,
            "blend_modes" => &value.blend_modes,
            "optional_content" => value.optional_content.iter().map(|v| optional(py, v)).collect::<PyResult<DictList<'_>>>()?,
            "default_visible" => value.default_visible,
        ))
    }).collect::<PyResult<DictList<'_>>>()?;
    let containers = page.containers.iter().map(|value| {
        let appearance = value.default_appearance.as_ref().map(|da| -> PyResult<_> {
            Ok(dict!(py;
                "bytes" => da.bytes.iter().copied().map(u16::from).collect::<Vec<_>>(),
                "font" => &da.font,
                "size" => da.size,
                "color" => da.color.as_ref().map(|c| color(py, c)).transpose()?,
            ))
        }).transpose()?;
        Ok(dict!(py;
            "kind" => &value.kind,
            "annotation_index" => value.annotation_index,
            "object" => value.object.map(object),
            "rect" => value.rect.to_vec(),
            "quadding" => value.quadding,
            "default_appearance" => appearance,
            "field_flags" => value.field_flags,
            "max_len" => value.max_len,
            "appearance_characteristics" => value.appearance_characteristics.as_ref().map(|d| metadata_dict(py, d)).transpose()?,
            "field_name" => &value.field_name,
        ))
    }).collect::<PyResult<DictList<'_>>>()?;
    let (x0, y0, x1, y1) = g.rect;
    Ok(dict!(py;
        "page_geometry" => dict!(py;
            "user_to_media" => matrix(g.user_to_media),
            "media_to_user" => matrix(g.media_to_user),
            "user_to_page" => matrix(g.user_to_page),
            "page_to_user" => matrix(g.page_to_user),
            "rect" => vec![x0, y0, x1, y1],
        ),
        "glyphs" => glyphs(py, &page.glyphs)?,
        "geometry" => paint(py, &page.geometry)?,
        "clips" => clips,
        "marked_content" => marked,
        "visibility" => states,
        "surfaces" => page.surfaces.iter().map(|v| surface(py, v)).collect::<PyResult<DictList<'_>>>()?,
        "containers" => containers,
    ))
}
