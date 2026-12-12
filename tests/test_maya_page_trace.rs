#[path = "common/maya.rs"]
mod fixture;

use pdf_oxide::geometry::Point;
use pdf_oxide::maya::trace::{FillRule, PageTrace, PathSegment, TraceValue};
use pdf_oxide::maya::MayaDocument;

const FONT: &str = "/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Courier >> >>";

fn stream(entries: &str, content: &str) -> Vec<u8> {
    format!("<< /Length {} {entries} >>\nstream\n{content}\nendstream", content.len()).into_bytes()
}

fn document(catalog: &str, page: &str, resources: &str, content: &str, extra: Vec<Vec<u8>>) -> MayaDocument {
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {catalog} >>").into_bytes(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [0 0 200 200] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << {resources} >> {page} >>").into_bytes(),
        stream("", content),
    ];
    objects.extend(extra);
    MayaDocument::from_bytes(fixture::pdf(&objects)).unwrap()
}

fn trace(content: &str) -> PageTrace {
    document("", "", FONT, content, vec![]).page_trace(0).unwrap()
}

fn near(value: f32, expected: f32) {
    assert!((value - expected).abs() < 0.001, "{value} != {expected}");
}

fn point(x: f32, y: f32) -> Point {
    Point { x, y }
}

#[test]
fn test_signed_advances_and_tj_operand_provenance() {
    let trace = trace("BT /F1 10 Tf 50 50 Td -100 Tz (A) Tj 100 Tz -8 Tc (B) Tj ET
        q -2 0 0 1 200 0 cm BT /F1 10 Tf 1 Tc 2 Tw 25 80 Td
        [-200 (B) 100 () -500] TJ [( ) 300 (C)] TJ ET Q");
    let glyphs = &trace.glyphs;
    assert_eq!(glyphs.len(), 5);
    for (glyph, expected) in glyphs.iter().zip([-6.0, -2.0, -14.0, -18.0, -14.0]) {
        near(glyph.glyph.advance.x, expected);
        near(glyph.glyph.advance.y, 0.0);
    }
    assert!(glyphs[0].tj_before.is_empty());
    near(glyphs[2].tj_before[0].displacement.x, -4.0);
    let space = &glyphs[3];
    assert_eq!(space.glyph.character_spacing, 1.0);
    assert_eq!(space.applied_word_spacing, 2.0);
    assert_eq!(glyphs[4].applied_word_spacing, 0.0);
    assert_eq!(space.tj_before.iter().map(|a| (a.operator, a.element, a.value)).collect::<Vec<_>>(),
        vec![(glyphs[2].glyph.id.operator, 2, 100.0), (glyphs[2].glyph.id.operator, 4, -500.0)]);
    near(space.tj_before[0].displacement.x, 2.0);
    near(space.tj_before[1].displacement.x, -10.0);
}

#[test]
fn test_signed_vertical_advance_ignores_horizontal_scale() {
    let vertical = "/Font << /F1 << /Type /Font /Subtype /Type0 /BaseFont /Synthetic /Encoding /Identity-V
        /DescendantFonts [<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Synthetic
        /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /DW 600 /DW2 [900 -1100] >>] >> >>";
    let page = document("", "", vertical, "BT /F1 10 Tf 1 Tc -50 Tz 100 100 Td [<0001> -500 <0002>] TJ ET", vec![])
        .page_trace(0).unwrap();
    let glyphs = &page.glyphs;
    near(glyphs[0].glyph.advance.x, 0.0);
    near(glyphs[0].glyph.advance.y, -10.0);
    near(glyphs[1].tj_before[0].displacement.y, 5.0);
    near(glyphs[1].glyph.rendering_matrix.f - glyphs[0].glyph.rendering_matrix.f, -5.0);
}

#[test]
fn test_clip_intersection_and_scope_inside_nested_forms() {
    let inner = stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 40 40] /Matrix [1 0 0 1 15 15] /Resources << {FONT} >>"),
        "q 0 0 25 25 re W* n BT /F1 8 Tf 5 10 Td (A) Tj ET Q
         BT /F1 8 Tf 30 10 Td (B) Tj ET",
    );
    let outer = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 48 48] /Resources << /XObject << /Inner 5 0 R >> >>",
        "q /Inner Do Q",
    );
    let page = document("", "", &format!("{FONT} /XObject << /Outer 6 0 R >>"),
        "q 0 0 35 35 re W n /Outer Do Q BT /F1 8 Tf 100 100 Td (C) Tj ET", vec![inner, outer])
        .page_trace(0).unwrap();
    assert_eq!(page.clips.len(), 4);
    assert_eq!(page.clips.iter().map(|c| c.parent).collect::<Vec<_>>(), [None, Some(0), Some(1), Some(2)]);
    assert_eq!(page.clips.iter().map(|c| c.implicit_bbox).collect::<Vec<_>>(), [false, true, true, false]);
    assert_eq!(page.clips[3].rule, FillRule::EvenOdd);
    assert_eq!(page.clips[3].path[0].rectangle_corners().unwrap()[2], point(40., 40.));
    assert_eq!(page.glyphs.iter().map(|g| (g.clip, g.paint_enabled)).collect::<Vec<_>>(),
        [(Some(3), true), (Some(2), false), (None, true)]);
    assert_eq!(page.surfaces[1].path, page.glyphs[0].glyph.id.path);
}

#[test]
fn test_filled_table_cells_and_clip_can_identify_separate_text_runs() {
    let page = trace("0 0 50 20 re f* 50 0 50 20 re f*
        q 0 0 50 20 re W n BT /F1 8 Tf 5 8 Td (AAA) Tj ET Q
        q 50 0 50 20 re W* n BT /F1 8 Tf 55 8 Td (BB) Tj ET Q");
    assert_eq!(page.geometry.len(), 2);
    assert_eq!(page.geometry[0].bounds, [0., 0., 50., 20.]);
    assert_eq!(page.geometry[1].bounds, [50., 0., 100., 20.]);
    for (i, glyph) in page.glyphs.iter().enumerate() {
        assert_eq!(glyph.order, i + 2);
        let cell = usize::from(i >= 3);
        let clip = &page.clips[glyph.clip.unwrap()];
        let matches = page.geometry.iter().enumerate().filter(|(_, paint)| {
            let [x0, y0, x1, y1] = paint.bounds;
            let origin = glyph.glyph.rendering_matrix;
            paint.fill == Some(FillRule::EvenOdd) && origin.e >= x0 && origin.e < x1
                && origin.f >= y0 && origin.f < y1
                && clip.path[0].rectangle_corners() == paint.path[0].rectangle_corners()
        }).map(|(index, _)| index).collect::<Vec<_>>();
        assert_eq!(matches, [cell]);
    }
}

#[test]
fn test_stroke_only_grid_preserves_centerlines_and_width_at_paint() {
    let page = trace("q 2 0 0 2 5 8 cm 4 w 10 10 40 30 re S 10 25 m 50 25 l S Q");
    let outer = &page.geometry[0];
    assert_eq!(outer.fill, None);
    assert_eq!(outer.line_width, Some(4.));
    assert_eq!(outer.polylines[0], [point(25., 28.), point(105., 28.), point(105., 88.), point(25., 88.), point(25., 28.)]);
    let stroke = &page.geometry[1];
    assert_eq!(stroke.polylines[0], [point(25., 58.), point(105., 58.)]);
    let half_width = stroke.line_width.unwrap() * stroke.source.ctm.d / 2.0;
    assert_eq!([stroke.bounds[1] - half_width, stroke.bounds[3] + half_width], [54., 62.]);
}

#[test]
fn test_clip_preserves_cubics_holes_and_the_previous_clip_at_paint() {
    let page = trace("0 0 100 100 re W n 0 0 40 40 re 5 5 m 5 15 15 15 15 5 c h W* f
        0 0 50 50 re f");
    assert_eq!(page.geometry[0].clip, Some(0));
    assert_eq!(page.geometry[1].clip, Some(1));
    let clip = &page.clips[1];
    assert_eq!(clip.rule, FillRule::EvenOdd);
    assert_eq!(clip.parent, Some(0));
    assert!(matches!(clip.path[1].segments[0], PathSegment::Cubic(_)));
    assert!(page.geometry[0].polylines[1].len() > 3);
}

#[test]
fn test_mcid_links_to_parent_tree_in_the_owning_stream() {
    let inner = stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 100 100] /StructParents 1 /Resources << {FONT} >>"),
        "/Span << /MCID 0 >> BDC BT /F1 8 Tf 10 20 Td (B) Tj ET EMC",
    );
    let page = document("/StructTreeRoot 6 0 R", "/StructParents 0",
        &format!("{FONT} /XObject << /Inner 5 0 R >> /Properties << /Cell << /MCID 0 >> >>"),
        "/Document BMC /TD /Cell BDC BT /F1 8 Tf 5 10 Td (A) Tj ET EMC /Inner Do EMC",
        vec![
            inner,
            b"<< /Type /StructTreeRoot /ParentTree << /Kids [7 0 R 8 0 R] >> /K [9 0 R 10 0 R] >>".to_vec(),
            b"<< /Limits [0 0] /Nums [0 [9 0 R]] >>".to_vec(),
            b"<< /Limits [1 1] /Nums [1 [10 0 R]] >>".to_vec(),
            b"<< /Type /StructElem /S /TD /P 6 0 R /Pg 3 0 R /K 0
                  /A << /O /Layout /TextAlign /End /Padding [1 2 3 4] /BBox [0 0 20 20] /ColSpan 2 >> >>".to_vec(),
            b"<< /Type /StructElem /S /Span /P 6 0 R /K << /Type /MCR /Pg 3 0 R /Stm 5 0 R /MCID 0 >> >>".to_vec(),
        ]).page_trace(0).unwrap();
    let mark = &page.marked_content[page.glyphs[0].marked_content.unwrap()];
    assert_eq!(mark.parent, Some(0));
    assert_eq!(mark.properties_name.as_deref(), Some("Cell"));
    assert_eq!(mark.mcid, Some(0));
    let element = mark.structure.as_ref().unwrap();
    assert_eq!(element.element_type, "TD");
    assert!(matches!(&element.attributes[0]["TextAlign"], TraceValue::Name(name) if name == "End"));
    assert!(matches!(&element.attributes[0]["Padding"], TraceValue::Array(items) if items.len() == 4));
    assert!(matches!(&element.attributes[0]["ColSpan"], TraceValue::Integer(2)));
    let inner_mark = &page.marked_content[page.glyphs[1].marked_content.unwrap()];
    assert_eq!(inner_mark.mcid, Some(0));
    assert_eq!(inner_mark.structure.as_ref().unwrap().element_type, "Span");
}

#[test]
fn test_visibility_tracks_opacity_ocg_identity_and_graphics_restore() {
    let page = document("/OCProperties << /OCGs [5 0 R 6 0 R] /D << /BaseState /ON /OFF [5 0 R] >> >>", "",
        &format!("{FONT} /Properties << /Off 5 0 R /On 6 0 R /Mixed 7 0 R >>
            /ExtGState << /Transparent << /ca 0 /CA 0.4 /BM [/Multiply /Normal] /SMask /None >> >>"),
        "/OC /Off BDC q BT /F1 8 Tf 2 10 Td (A) Tj ET Q EMC
         /OC /On BDC q /Transparent gs BT /F1 8 Tf 5 20 Td (B) Tj 1 Tr (C) Tj ET Q EMC
         /OC /Mixed BDC BT /F1 8 Tf 10 40 Td (D) Tj ET EMC
         BT /F1 8 Tf 5 30 Td (E) Tj ET",
        vec![
            b"<< /Type /OCG /Name (Same) >>".to_vec(),
            b"<< /Type /OCG /Name (Same) >>".to_vec(),
            b"<< /Type /OCMD /OCGs [5 0 R 6 0 R] /P /AllOn >>".to_vec(),
        ]).page_trace(0).unwrap();
    let glyphs = &page.glyphs;
    assert_eq!(glyphs.iter().map(|g| g.paint_enabled).collect::<Vec<_>>(), [false, false, true, false, true]);
    assert!(!page.visibility[glyphs[0].visibility].default_visible);
    assert!(page.visibility[glyphs[1].visibility].default_visible);
    assert_eq!(page.visibility[glyphs[1].visibility].fill_alpha, 0.);
    assert_eq!(page.visibility[glyphs[1].visibility].blend_modes, ["Multiply", "Normal"]);
    assert_eq!(page.visibility[glyphs[4].visibility].fill_alpha, 1.);
}

#[test]
fn test_widget_inheritance_default_appearance_and_free_text() {
    let page = document("/AcroForm << /Fields [5 0 R] /Q 2 /DA (/F1 0 Tf 0.2 0.3 0.4 rg) >>",
        "/Annots [6 0 R 7 0 R]", FONT, "",
        vec![
            b"<< /FT /Tx /T (Account) /Ff 16777216 /MaxLen 8 /Kids [6 0 R] >>".to_vec(),
            b"<< /Type /Annot /Subtype /Widget /Parent 5 0 R /Rect [10 20 95 35] /MK << /R 90 /BG [0.8] >> >>".to_vec(),
            b"<< /Type /Annot /Subtype /FreeText /Rect [20 60 100 90] /Q 1 /DA (/F1 11 Tf 0 g) >>".to_vec(),
        ]).page_trace(0).unwrap();
    let [widget, free] = page.containers.as_slice() else { panic!("expected widget and free text") };
    assert_eq!(widget.kind, "Widget");
    assert_eq!(widget.rect, [10., 20., 95., 35.]);
    assert_eq!(widget.field_name.as_deref(), Some("Account"));
    assert_eq!(widget.field_flags, Some(16777216));
    assert_eq!(widget.max_len, Some(8));
    assert_eq!(widget.quadding, Some(2));
    assert!(matches!(widget.appearance_characteristics.as_ref().unwrap()["R"], TraceValue::Integer(90)));
    let da = widget.default_appearance.as_ref().unwrap();
    assert_eq!(da.font.as_deref(), Some("F1"));
    assert_eq!(da.size, Some(0.));
    assert_eq!(da.color.as_ref().unwrap().components, [0.2, 0.3, 0.4]);
    assert_eq!(free.kind, "FreeText");
    assert_eq!(free.quadding, Some(1));
    assert_eq!(free.default_appearance.as_ref().unwrap().size, Some(11.));
}

#[test]
fn test_trace_rejects_malformed_execution_state() {
    for malformed in [
        "EMC",
        "/Span BMC",
        "1 1 l S",
        "-1 w",
        "/Span /Missing BDC EMC",
        "0 0 10 10 re W",
        "0 0 10 10 re W W* n",
    ] {
        let document = document("", "", FONT, malformed, vec![]);
        assert!(document.page_trace(0).is_err(), "{malformed}");
    }
}

#[test]
fn test_trace_is_deterministic() {
    let content = "0 0 30 30 re W* f /Span BMC BT /F1 8 Tf 10 10 Td [(A) 100 (B)] TJ ET EMC";
    let document = document("", "", FONT, content, vec![]);
    let one = document.page_trace(0).unwrap();
    let two = document.page_trace(0).unwrap();
    assert_eq!(format!("{one:?}"), format!("{two:?}"));
}

#[test]
fn test_soft_mask_and_form_membership_are_scoped() {
    let group = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Group << /S /Transparency /CS /DeviceGray >>",
        "0 0 100 100 re f",
    );
    let optional_form = stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 100 100] /OC 7 0 R /Resources << {FONT} >>"),
        "BT /F1 8 Tf 5 20 Td (B) Tj ET",
    );
    let page = document(
        "/OCProperties << /OCGs [7 0 R] /D << /BaseState /OFF >> >>",
        "",
        &format!("{FONT} /ExtGState << /Mask << /SMask << /S /Alpha /G 5 0 R >> >> >>
            /XObject << /Optional 6 0 R >>"),
        "q /Mask gs BT /F1 8 Tf 5 5 Td (A) Tj ET /Optional Do Q
         BT /F1 8 Tf 10 10 Td (C) Tj ET",
        vec![group, optional_form, b"<< /Type /OCG /Name (Hidden) >>".to_vec()],
    ).page_trace(0).unwrap();
    let states = page.glyphs.iter().map(|g| &page.visibility[g.visibility]).collect::<Vec<_>>();
    assert!(states[0].soft_mask && states[1].soft_mask);
    assert!(!states[2].soft_mask);
    assert!(states[0].default_visible && states[2].default_visible);
    assert!(!states[1].default_visible);
    assert_eq!(states[1].optional_content[0].object.unwrap().id, 7);
}
