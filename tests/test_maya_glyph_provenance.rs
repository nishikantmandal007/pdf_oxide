#[path = "common/maya.rs"]
mod fixture;

use std::collections::HashSet;

use pdf_oxide::maya::glyphs::GlyphRecord;
use pdf_oxide::maya::MayaDocument;

const HELVETICA: &str = "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>";

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = format!("<< /Length {} {dict} >>\nstream\n", data.len()).into_bytes();
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(b"\nendstream");
    bytes
}

fn document(resources: &str, content: &[u8], extra: &[Vec<u8>]) -> MayaDocument {
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [0 0 600 800] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources {resources} >>").into_bytes(),
        stream("", content),
    ];
    objects.extend_from_slice(extra);
    MayaDocument::from_bytes(fixture::pdf(&objects)).unwrap()
}

fn glyphs(doc: &MayaDocument) -> Vec<GlyphRecord> {
    doc.page_glyphs(0).unwrap()
}

fn text(glyphs: &[GlyphRecord]) -> String {
    glyphs.iter().map(|g| &*g.unicode).collect()
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.01
}

#[test]
fn test_coincident_occurrences_are_separate_records() {
    let doc = document(
        HELVETICA,
        b"BT /F1 12 Tf 100 200 Td (Ann) Tj ET BT /F1 12 Tf 100 200 Td (Annex public) Tj ET",
        &[],
    );
    let glyphs = glyphs(&doc);
    assert_eq!(glyphs.len(), 15);
    assert_eq!(text(&glyphs), "AnnAnnex public");
    let ids: HashSet<String> = glyphs.iter().map(|g| g.id.to_string()).collect();
    assert_eq!(ids.len(), 15);
    assert!(close(glyphs[0].origin.x, glyphs[3].origin.x) && close(glyphs[0].origin.y, glyphs[3].origin.y));
    assert_ne!(glyphs[0].id, glyphs[3].id);
    assert!(close(glyphs[0].origin.x, 100.0) && close(glyphs[0].origin.y, 600.0));
}

#[test]
fn test_text_state_moves_the_pen_exactly() {
    let doc = document(
        HELVETICA,
        b"BT /F1 10 Tf 2 Tc 50 Tz 3 Ts 100 100 Td [(A) -500 (A)] TJ (A) Tj ET",
        &[],
    );
    let glyphs = glyphs(&doc);
    assert_eq!(glyphs.len(), 3);
    let step = (0.667 * 10.0 + 2.0) * 0.5;
    let kern = 0.5 * 10.0 * 0.5;
    assert!(close(glyphs[1].origin.x, 100.0 + step + kern), "{}", glyphs[1].origin.x);
    assert!(close(glyphs[2].origin.x, 100.0 + 2.0 * step + kern), "{}", glyphs[2].origin.x);
    assert!(close(glyphs[0].origin.y, 800.0 - 103.0));
    assert_eq!(glyphs[1].id.string, 2);
    assert_eq!(glyphs[2].id.operator, glyphs[1].id.operator + 1);
    assert!(close(glyphs[0].advance, step));
}

#[test]
fn test_rotated_text_has_real_advance() {
    let doc = document(HELVETICA, b"BT /F1 12 Tf 0 1 -1 0 300 300 Tm (Ann) Tj ET", &[]);
    let glyphs = glyphs(&doc);
    let unrotated = 0.667 * 12.0;
    assert!(close(glyphs[0].advance, unrotated), "{}", glyphs[0].advance);
    assert!(close(glyphs[1].origin.x, 300.0) && close(glyphs[1].origin.y, 500.0 - unrotated));
    assert!(close(glyphs[0].effective_size, 12.0));
}

#[test]
fn test_each_form_invocation_has_its_own_identity() {
    let inner = stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources {HELVETICA}"),
        b"BT /F1 10 Tf 5 5 Td (Q) Tj ET",
    );
    let outer = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Matrix [2 0 0 2 0 0] /Resources << /XObject << /In 5 0 R >> >>",
        b"q /In Do Q",
    );
    let doc = document(
        "<< /XObject << /Out 6 0 R >> >>",
        b"q 1 0 0 1 10 10 cm /Out Do Q q 1 0 0 1 300 300 cm /Out Do Q",
        &[inner, outer],
    );
    let glyphs = glyphs(&doc);
    assert_eq!(glyphs.len(), 2);
    assert_eq!(*glyphs[0].id.path, [2, 1]);
    assert_eq!(*glyphs[1].id.path, [6, 1]);
    assert_ne!(glyphs[0].id, glyphs[1].id);
    assert!(close(glyphs[0].origin.x, 20.0) && close(glyphs[1].origin.x, 310.0));
    assert!(close(glyphs[0].origin.y, 800.0 - 20.0) && close(glyphs[1].origin.y, 800.0 - 310.0));
    assert!(close(glyphs[0].effective_size, 20.0) && close(glyphs[1].effective_size, 20.0));
}

#[test]
fn test_identity_h_codes_are_two_bytes_with_cid_widths() {
    let font = b"<< /Type /Font /Subtype /Type0 /BaseFont /Demo /Encoding /Identity-H /DescendantFonts [6 0 R] >>".to_vec();
    let descendant = b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Demo /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /DW 1000 /W [36 [600 700]] >>".to_vec();
    let doc = document("<< /Font << /F0 5 0 R >> >>", b"BT /F0 10 Tf 0 0 Td <00240025> Tj ET", &[font, descendant]);
    let glyphs = glyphs(&doc);
    assert_eq!(glyphs.len(), 2);
    assert_eq!((glyphs[0].code, glyphs[1].code), (0x24, 0x25));
    assert_eq!((glyphs[1].id.offset, glyphs[1].id.len), (2, 2));
    assert!(close(glyphs[0].width, 0.6) && close(glyphs[1].width, 0.7));
    assert!(close(glyphs[1].origin.x, 6.0));
}

#[test]
fn test_unsupported_fonts_fail_closed() {
    let vertical = b"<< /Type /Font /Subtype /Type0 /BaseFont /Demo /Encoding /Identity-V /DescendantFonts [6 0 R] >>".to_vec();
    let descendant = b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Demo /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>".to_vec();
    let doc = document("<< /Font << /F0 5 0 R >> >>", b"BT /F0 10 Tf (\x00\x24) Tj ET", &[vertical, descendant]);
    assert!(doc.page_glyphs(0).is_err());

    let type3 = b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1 1] /FontMatrix [1 0 0 1 0 0] /CharProcs << >> /Encoding << /Differences [65 /a] >> /FirstChar 65 /LastChar 65 /Widths [1] >>".to_vec();
    let doc = document("<< /Font << /T3 5 0 R >> >>", b"BT /T3 10 Tf (A) Tj ET", &[type3]);
    assert!(doc.page_glyphs(0).is_err());
}

#[test]
fn test_quote_operators_move_by_leading() {
    let doc = document(HELVETICA, b"BT /F1 10 Tf 14 TL 50 700 Td (A) Tj (B) ' 1 2 (C) \" ET", &[]);
    let glyphs = glyphs(&doc);
    assert_eq!(text(&glyphs), "ABC");
    assert!(close(glyphs[1].origin.x, 50.0) && close(glyphs[1].origin.y, 800.0 - 686.0));
    assert!(close(glyphs[2].origin.y, 800.0 - 672.0));
    assert!(close(glyphs[2].character_spacing, 2.0) && close(glyphs[2].word_spacing, 1.0));
}

#[test]
fn test_form_inherits_text_state_except_the_text_matrix() {
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 600 800]",
        b"BT 100 700 Td (AAA) Tj ET",
    );
    let doc = document(
        "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> /XObject << /Fm 5 0 R >> >>",
        b"BT /F1 12 Tf 50 Tz 3 Tc 5 Ts 9 9 Td ET /Fm Do",
        &[form],
    );
    let glyphs = glyphs(&doc);
    let xs: Vec<f32> = glyphs.iter().map(|g| g.origin.x).collect();
    assert!(close(xs[0], 100.0) && close(xs[1], 105.5) && close(xs[2], 111.0), "{xs:?}");
    assert!(close(glyphs[0].origin.y, 95.0), "{}", glyphs[0].origin.y);
}

#[test]
fn test_restore_inside_text_object_keeps_the_text_matrix() {
    let doc = document(HELVETICA, b"BT /F1 12 Tf 100 700 Td q (A) Tj Q (B) Tj ET", &[]);
    let glyphs = glyphs(&doc);
    assert!(close(glyphs[1].origin.x, 100.0 + 0.667 * 12.0), "{}", glyphs[1].origin.x);
}

#[test]
fn test_embedded_cmap_streams_are_refused_until_codespaces_are_read() {
    let font = b"<< /Type /Font /Subtype /Type0 /BaseFont /Demo /Encoding 7 0 R /DescendantFonts [6 0 R] >>".to_vec();
    let descendant = b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Demo /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 6 >> >>".to_vec();
    let cmap = stream(
        "/Type /CMap /CMapName /Adobe-Japan1-6 /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 6 >>",
        b"begincmap 1 begincodespacerange <00> <FF> endcodespacerange 1 begincidrange <00> <FF> 0 endcidrange endcmap",
    );
    let doc = document("<< /Font << /F0 5 0 R >> >>", b"BT /F0 12 Tf (AB) Tj ET", &[font, descendant, cmap]);
    assert!(doc.page_glyphs(0).is_err());
}

#[test]
fn test_simple_font_widths_follow_the_spec() {
    let descriptor = b"<< /Type /FontDescriptor /FontName /Foo /Flags 32 /MissingWidth 250 >>".to_vec();
    let doc = document(
        "<< /Font << /F1 << /Type /Font /Subtype /TrueType /BaseFont /Foo /FirstChar 65 /LastChar 65 /Widths [1000] /FontDescriptor 5 0 R >> >> >>",
        b"BT /F1 12 Tf 100 100 Td (BBA) Tj ET",
        &[descriptor],
    );
    let xs: Vec<f32> = glyphs(&doc).iter().map(|g| g.origin.x).collect();
    assert!(close(xs[1], 103.0) && close(xs[2], 106.0), "{xs:?}");

    let doc = document(
        "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << /Differences [65 /W] >> >> >> >>",
        b"BT /F1 12 Tf 100 100 Td (AA) Tj ET",
        &[],
    );
    assert!(close(glyphs(&doc)[1].origin.x, 100.0 + 0.944 * 12.0));

    let doc = document(
        "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Arial,Bold /Encoding /WinAnsiEncoding >> >> >>",
        b"BT /F1 10 Tf 0 0 Td (\xe9\xe9) Tj ET",
        &[],
    );
    assert!((glyphs(&doc)[1].origin.x - 5.56).abs() < 0.0001);

    let doc = document(
        "<< /Font << /F1 << /Type /Font /Subtype /TrueType /BaseFont /Unknown >> >> >>",
        b"BT /F1 10 Tf (A) Tj ET",
        &[],
    );
    assert!(doc.page_glyphs(0).is_err());
}

#[test]
fn test_unknown_subtype_and_broken_descendant_fail_closed() {
    let doc = document("<< /Font << /F1 << /Type /Font /BaseFont /Helvetica >> >> >>", b"BT /F1 10 Tf (A) Tj ET", &[]);
    assert!(doc.page_glyphs(0).is_err());
    let font = b"<< /Type /Font /Subtype /Type0 /BaseFont /Demo /Encoding /Identity-H /DescendantFonts [6 0 R] >>".to_vec();
    let doc = document("<< /Font << /F0 5 0 R >> >>", b"BT /F0 10 Tf <0024> Tj ET", &[font, b"<< /Type /Font >>".to_vec()]);
    assert!(doc.page_glyphs(0).is_err());
}

#[test]
fn test_word_spacing_applies_only_to_single_byte_space() {
    let doc = document(HELVETICA, b"BT /F1 10 Tf 4 Tw 0 0 Td (A A) Tj ET", &[]);
    let glyphs = glyphs(&doc);
    assert!(close(glyphs[2].origin.x, 6.67 + 2.78 + 4.0), "{}", glyphs[2].origin.x);

    let font = b"<< /Type /Font /Subtype /Type0 /BaseFont /Demo /Encoding /Identity-H /DescendantFonts [6 0 R] >>".to_vec();
    let descendant = b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Demo /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /DW 500 >>".to_vec();
    let doc = document("<< /Font << /F0 5 0 R >> >>", b"BT /F0 10 Tf 4 Tw 0 0 Td <00200020> Tj ET", &[font, descendant]);
    assert!(close(doc.page_glyphs(0).unwrap()[1].origin.x, 5.0));
}

#[test]
fn test_ids_are_stable_and_shared_forms_are_named() {
    let inner = stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources {HELVETICA}"),
        b"BT /F1 10 Tf (Q) Tj ET",
    );
    let doc = document("<< /XObject << /In 5 0 R >> >>", b"/In Do q 1 0 0 1 50 50 cm /In Do Q", &[inner]);
    let first = glyphs(&doc);
    let second = glyphs(&doc);
    assert_eq!(first.iter().map(|g| g.id.clone()).collect::<Vec<_>>(), second.iter().map(|g| g.id.clone()).collect::<Vec<_>>());
    assert_ne!(first[0].id, first[1].id);
    assert_eq!(first[0].forms, first[1].forms);
    assert_eq!(first[0].forms[0].map(|r| r.id), Some(5));
    assert!(close(first[1].origin.x - first[0].origin.x, 50.0) && close(first[0].origin.y - first[1].origin.y, 50.0));
}

#[test]
fn test_contents_array_parts_keep_operator_indices_unique() {
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [0 0 600 800] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /Contents [4 0 R 5 0 R] /Resources {HELVETICA} >>").into_bytes(),
        stream("", b"BT /F1 10 Tf (A) Tj ET"),
        stream("", b"BT /F1 10 Tf (A) Tj ET"),
    ];
    let doc = MayaDocument::from_bytes(fixture::pdf(&objects)).unwrap();
    let glyphs = glyphs(&doc);
    assert_eq!(glyphs.len(), 2);
    assert_ne!(glyphs[0].id, glyphs[1].id);
}

#[test]
fn test_stroke_colour_and_initial_components() {
    let doc = document(HELVETICA, b"/DeviceRGB cs 1 0 0 RG BT /F1 10 Tf 1 Tr (A) Tj ET", &[]);
    let glyph = &glyphs(&doc)[0];
    assert_eq!(glyph.fill.components, vec![0.0, 0.0, 0.0]);
    assert_eq!((glyph.stroke.space.as_str(), glyph.stroke.components.clone()), ("DeviceRGB", vec![1.0, 0.0, 0.0]));
}

#[test]
fn test_direct_fonts_never_share_unicode_through_a_reused_address() {
    let fonts: String = (0..25)
        .map(|i| format!("/F{i} << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << /Differences [65 /{}] >> >> ", (b'B' + i as u8) as char))
        .collect();
    let content: String = (0..25).map(|i| format!("BT /F{i} 12 Tf 10 {} Td (A) Tj ET ", 10 + i * 14)).collect();
    let doc = document(&format!("<< /Font << {fonts}>> >>"), content.as_bytes(), &[]);
    assert_eq!(text(&glyphs(&doc)), "BCDEFGHIJKLMNOPQRSTUVWXYZ");
}
