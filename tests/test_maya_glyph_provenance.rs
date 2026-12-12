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
    assert!(close(glyphs[0].advance.x, step));
    assert!(close(glyphs[0].advance.y, 0.0));
}

#[test]
fn test_rotated_text_has_real_advance() {
    let doc = document(HELVETICA, b"BT /F1 12 Tf 0 1 -1 0 300 300 Tm (Ann) Tj ET", &[]);
    let glyphs = glyphs(&doc);
    let unrotated = 0.667 * 12.0;
    assert!(close(glyphs[0].advance.x, 0.0));
    assert!(close(glyphs[0].advance.y, unrotated));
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

const DESCRIPTOR: &[u8] = b"<< /Type /FontDescriptor /FontName /MSGothic /Flags 4 /FontBBox [0 -140 1000 860] /ItalicAngle 0 /Ascent 860 /Descent -140 /CapHeight 700 /StemV 80 >>";

fn composite(encoding: &str, descendant: &str, content: &[u8], extra: &[Vec<u8>]) -> MayaDocument {
    let font = format!("<< /Type /Font /Subtype /Type0 /BaseFont /MSGothic /Encoding {encoding} /DescendantFonts [6 0 R] >>").into_bytes();
    let cid = format!("<< /Type /Font /Subtype /CIDFontType2 /BaseFont /MSGothic /FontDescriptor 7 0 R {descendant} >>").into_bytes();
    let mut objects = vec![font, cid, DESCRIPTOR.to_vec()];
    objects.extend_from_slice(extra);
    document("<< /Font << /F0 5 0 R >> >>", content, &objects)
}

fn positions(doc: &MayaDocument) -> Vec<(String, f32, f32)> {
    glyphs(doc).iter().map(|g| (g.unicode.to_string(), g.origin.x, g.origin.y)).collect()
}

fn assert_positions(doc: &MayaDocument, expected: &[(&str, f32, f32)]) {
    let actual = positions(doc);
    assert_eq!(actual.len(), expected.len(), "{actual:?}");
    for ((text, x, y), (want, wx, wy)) in actual.iter().zip(expected) {
        assert!(text == want && close(*x, *wx) && close(*y, *wy), "{actual:?}");
    }
}

const JAPAN1: &str = "/CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 6 >>";
const IDENTITY: &str = "/CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >>";

#[test]
fn test_embedded_cmap_with_one_byte_codespace() {
    let cmap = stream(
        "/Type /CMap /CMapName /Custom-1",
        b"begincmap 1 begincodespacerange <00> <FF> endcodespacerange 1 begincidrange <20> <7e> 1 endcidrange endcmap",
    );
    let doc = composite("8 0 R", &format!("{JAPAN1} /DW 500"), b"BT /F0 12 Tf 100 700 Td (AB) Tj ET", &[cmap]);
    assert_positions(&doc, &[("A", 100.0, 100.0), ("B", 106.0, 100.0)]);
    assert_eq!(glyphs(&doc)[1].cid, 35);
}

#[test]
fn test_embedded_cmap_with_mixed_code_lengths() {
    let cmap = stream(
        "/Type /CMap /CMapName /Custom-2",
        b"begincmap 2 begincodespacerange <00> <80> <8140> <9FFC> endcodespacerange 2 begincidrange <20> <7e> 1 <8140> <817e> 633 endcidrange endcmap",
    );
    let doc = composite("8 0 R", &format!("{JAPAN1} /DW 1000 /W [34 [500 600]]"), b"BT /F0 12 Tf 100 700 Td <41 8140 42 8141> Tj ET", &[cmap]);
    assert_positions(&doc, &[("A", 100.0, 100.0), ("\u{3000}", 106.0, 100.0), ("B", 118.0, 100.0), ("\u{3001}", 125.2, 100.0)]);
    let lens: Vec<usize> = glyphs(&doc).iter().map(|g| g.id.len).collect();
    assert_eq!(lens, [1, 2, 1, 2]);
}

#[test]
fn test_predefined_cmaps_split_and_map_codes() {
    let doc = composite("/90ms-RKSJ-H", &format!("{JAPAN1} /DW 1000 /W [231 389 500]"), b"BT /F0 12 Tf 100 700 Td <41 82A0 42> Tj ET", &[]);
    assert_positions(&doc, &[("A", 100.0, 100.0), ("\u{3042}", 106.0, 100.0), ("B", 118.0, 100.0)]);
    let doc = composite("/UniJIS-UCS2-H", JAPAN1, b"BT /F0 12 Tf 100 700 Td <30423044> Tj ET", &[]);
    assert_positions(&doc, &[("\u{3042}", 100.0, 100.0), ("\u{3044}", 112.0, 100.0)]);
}

#[test]
fn test_unknown_predefined_cmap_is_refused() {
    let doc = composite("/No-Such-CMap", JAPAN1, b"BT /F0 12 Tf (A) Tj ET", &[]);
    assert!(doc.page_glyphs(0).is_err());
}

#[test]
fn test_vertical_writing_uses_position_vectors_and_vertical_kerning() {
    let doc = composite("/Identity-V", &format!("{IDENTITY} /DW 1000"), b"BT /F0 12 Tf 300 700 Td <0001 0002 0003> Tj ET", &[]);
    let xy: Vec<(f32, f32)> = glyphs(&doc).iter().map(|g| (g.origin.x, g.origin.y)).collect();
    assert!(xy.iter().zip([110.56, 122.56, 134.56]).all(|((x, y), want)| close(*x, 294.0) && close(*y, want)), "{xy:?}");

    let doc = composite("/Identity-V", &format!("{IDENTITY} /DW 600 /DW2 [900 -1100] /W2 [2 [-800 300 850]]"), b"BT /F0 12 Tf 300 700 Td <0001 0002 0003> Tj ET", &[]);
    let xy: Vec<(f32, f32)> = glyphs(&doc).iter().map(|g| (g.origin.x, g.origin.y)).collect();
    assert!(close(xy[0].0, 296.4) && close(xy[0].1, 110.8) && close(xy[1].1, 123.4) && close(xy[2].1, 133.6), "{xy:?}");

    let doc = composite("/Identity-V", &format!("{IDENTITY} /DW 1000"), b"BT /F0 12 Tf 50 Tz 300 700 Td [<0001> -500 <0002>] TJ ET", &[]);
    let xy: Vec<(f32, f32)> = glyphs(&doc).iter().map(|g| (g.origin.x, g.origin.y)).collect();
    assert!(close(xy[0].0, 294.0) && close(xy[1].0, 294.0) && close(xy[1].1, 116.56), "{xy:?}");
}

#[test]
fn test_identity_named_tounicode_reads_codes_as_unicode() {
    let font = b"<< /Type /Font /Subtype /Type0 /BaseFont /MSGothic /Encoding /Identity-H /ToUnicode /Identity-H /DescendantFonts [6 0 R] >>".to_vec();
    let cid = format!("<< /Type /Font /Subtype /CIDFontType2 /BaseFont /MSGothic /FontDescriptor 7 0 R {IDENTITY} >>").into_bytes();
    let doc = document("<< /Font << /F0 5 0 R >> >>", b"BT /F0 12 Tf <00430068> Tj ET", &[font, cid, DESCRIPTOR.to_vec()]);
    assert_eq!(text(&glyphs(&doc)), "Ch");
}

#[test]
fn test_differences_glyph_names_win_for_simple_fonts() {
    let doc = document(
        "<< /Font << /F1 << /Type /Font /Subtype /TrueType /BaseFont /Symbol_A /FirstChar 71 /LastChar 72 /Widths [600 900] /Encoding << /BaseEncoding /StandardEncoding /Differences [71 /Ccedilla 72 /f_f_i] >> >> >> >>",
        b"BT /F1 12 Tf (GH) Tj ET",
        &[],
    );
    let texts: Vec<String> = glyphs(&doc).iter().map(|g| g.unicode.to_string()).collect();
    assert_eq!(texts, ["\u{c7}", "ffi"]);
}

#[test]
fn test_trailing_whitespace_after_filter_end_is_accepted() {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, b"BT /F1 12 Tf (A) Tj ET").unwrap();
    let mut data = encoder.finish().unwrap();
    data.extend_from_slice(b"\r\n");
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [0 0 600 800] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources {HELVETICA} >>").into_bytes(),
        stream("/Filter /FlateDecode", &data),
    ];
    let doc = MayaDocument::from_bytes(fixture::pdf(&objects)).unwrap();
    assert_eq!(text(&glyphs(&doc)), "A");
    let mut garbage = data.clone();
    garbage.extend_from_slice(b"x");
    let objects = [&objects[..3], &[stream("/Filter /FlateDecode", &garbage)]].concat();
    assert!(MayaDocument::from_bytes(fixture::pdf(&objects)).unwrap().page_glyphs(0).is_err());
}

#[test]
fn test_type3_glyphs_use_the_font_matrix() {
    let type3 = b"<< /Type /Font /Subtype /Type3 /FontBBox [0 -20 80 90] /FontMatrix [0.01 0 0 0.01 0 0] /CharProcs << >> /Encoding << /Differences [65 /A /B] >> /FirstChar 65 /LastChar 66 /Widths [50 70] >>".to_vec();
    let doc = document("<< /Font << /T3 5 0 R >> >>", b"BT /T3 10 Tf 100 700 Td (AB) Tj ET", &[type3]);
    let glyphs = glyphs(&doc);
    assert_eq!(text(&glyphs), "AB");
    assert!(close(glyphs[0].width, 0.5) && close(glyphs[1].origin.x, 105.0), "{}", glyphs[1].origin.x);
    let ys: Vec<f32> = glyphs[0].quad.iter().map(|p| p.y).collect();
    assert!(close(ys[0], 102.0) && close(ys[2], 91.0), "{ys:?}");
    assert!(close(glyphs[0].quad[1].x, 105.0));
}

#[test]
fn test_type3_without_font_matrix_is_refused() {
    let type3 = b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1 1] /CharProcs << >> /FirstChar 65 /LastChar 65 /Widths [1] >>".to_vec();
    let doc = document("<< /Font << /T3 5 0 R >> >>", b"BT /T3 10 Tf (A) Tj ET", &[type3]);
    assert!(doc.page_glyphs(0).is_err());
}

#[test]
fn test_extgstate_font_sets_font_and_size() {
    let font = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec();
    let doc = document(
        "<< /ExtGState << /GS1 << /Type /ExtGState /Font [5 0 R 20] >> >> >>",
        b"BT /GS1 gs 100 700 Td (AA) Tj ET",
        &[font],
    );
    let shown = glyphs(&doc);
    assert_eq!(text(&shown), "AA");
    assert!(close(shown[0].font_size, 20.0) && close(shown[1].origin.x, 100.0 + 0.667 * 20.0));
    assert!(shown[0].font_resource.is_none());
    assert!(document(HELVETICA, b"BT /F1 12 Tf /Missing gs (A) Tj ET", &[]).page_glyphs(0).is_err());
}

fn type3(matrix: &str, bbox: &str) -> MayaDocument {
    let font = format!("<< /Type /Font /Subtype /Type3 /FontBBox {bbox} /FontMatrix {matrix} /CharProcs << >> /Encoding << /Differences [65 /A] >> /FirstChar 65 /LastChar 65 /Widths [500] >>").into_bytes();
    document("<< /Font << /T3 5 0 R >> >>", b"BT /T3 10 Tf 100 700 Td (AA) Tj ET", &[font])
}

#[test]
fn test_type3_geometry_edge_cases() {
    assert!(type3("[0 0 0 0.001 0 0]", "[0 0 1000 1000]").page_glyphs(0).is_err());

    let shown = glyphs(&type3("[0.001 0 0 0.001 0 0]", "[0 0 0 0]"));
    let ys: Vec<f32> = shown[0].quad.iter().map(|p| p.y).collect();
    assert!(close(ys[0], 100.0) && close(ys[2], 90.0) && close(shown[0].quad[1].x, 105.0), "{:?}", shown[0].quad);

    let shown = glyphs(&type3("[0.001 0 0 -0.001 0 0]", "[0 -200 1000 800]"));
    assert!(close(shown[0].ascent, 0.2) && close(shown[0].descent, -0.8), "{} {}", shown[0].ascent, shown[0].descent);
}

#[test]
fn test_cmap_codes_are_bounded_and_complete() {
    let huge = stream("/Type /CMap", b"begincmap 1 begincodespacerange <0000> <FFFF> endcodespacerange 1 begincidrange <0000> <FFFF> 4294967295 endcidrange endcmap");
    assert!(composite("8 0 R", IDENTITY, b"BT /F0 12 Tf <0001> Tj ET", &[huge]).page_glyphs(0).is_err());
    let past = stream("/Type /CMap", b"begincmap 1 begincodespacerange <00> <FF> endcodespacerange 1 begincidrange <00> <01> 65535 endcidrange endcmap");
    assert!(composite("8 0 R", IDENTITY, b"BT /F0 12 Tf <00> Tj ET", &[past]).page_glyphs(0).is_err());
    assert!(composite("/90ms-RKSJ-H", JAPAN1, b"BT /F0 12 Tf <418A> Tj ET", &[]).page_glyphs(0).is_err());
    let wrap = stream("/Type /CMap", b"begincmap 1 begincodespacerange <0000> <FFFF> endcodespacerange 1 begincidrange <0000> <0001> 9223372036854775807 endcidrange endcmap");
    assert!(composite("8 0 R", IDENTITY, b"BT /F0 12 Tf <0001> Tj ET", &[wrap]).page_glyphs(0).is_err());
}

#[test]
fn test_embedded_cmap_inherits_codespaces_through_usecmap_entry() {
    let cmap = stream("/Type /CMap /UseCMap /90ms-RKSJ-H", b"begincmap 1 begincidchar <41> 999 endcidchar endcmap");
    let doc = composite("8 0 R", JAPAN1, b"BT /F0 12 Tf <41 82A0> Tj ET", &[cmap]);
    let shown = glyphs(&doc);
    assert_eq!(shown.iter().map(|g| (g.cid, g.id.len)).collect::<Vec<_>>(), [(999, 1), (843, 2)]);
    assert_eq!(&*shown[1].unicode, "\u{3042}");
}

#[test]
fn test_unicode_fallback_reads_codes_not_cids() {
    let font = b"<< /Type /Font /Subtype /Type0 /BaseFont /Ryumin /Encoding /90ms-RKSJ-H /DescendantFonts [6 0 R] >>".to_vec();
    let cid = format!("<< /Type /Font /Subtype /CIDFontType0 /BaseFont /Ryumin /FontDescriptor 7 0 R {IDENTITY} >>").into_bytes();
    let doc = document("<< /Font << /F0 5 0 R >> >>", b"BT /F0 12 Tf <41> Tj ET", &[font, cid, DESCRIPTOR.to_vec()]);
    assert_eq!(text(&glyphs(&doc)), "A");
}

#[test]
fn test_embedded_cmap_names_are_not_trusted_as_unicode() {
    let cmap = stream("/Type /CMap", b"/CMapName /UniFake-UCS2-H def begincmap 1 begincodespacerange <0000> <FFFF> endcodespacerange 1 begincidrange <0000> <FFFF> 0 endcidrange endcmap");
    let doc = composite("8 0 R", JAPAN1, b"BT /F0 12 Tf <0281> Tj ET", &[cmap]);
    let shown = glyphs(&doc);
    assert_eq!(shown[0].cid, 0x281);
    assert_ne!(&*shown[0].unicode, "\u{281}");
}

#[test]
fn test_form_bbox_clips_visibility_and_quads() {
    // Form /BBox [0 0 50 30] with /Matrix [2 0 0 2 100 200] maps to user space x in [100, 200], y in [200, 260].
    // Inside form space (Helvetica 10pt, 'W' width = 9.44):
    // - (A) at (5, 10): completely inside [0..50, 0..30] -> visible, unclipped.
    // - (W) at (45, 10): x in [45, 54.44] -> partially inside -> visible, right edge clipped to user x = 200.
    // - (Z) at (70, 10): x in [70, 76.11] -> completely outside -> visible = false.
    let form = stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 50 30] /Matrix [2 0 0 2 100 200] /Resources {HELVETICA}"),
        b"BT /F1 10 Tf 5 10 Td (A) Tj 40 0 Td (W) Tj 25 0 Td (Z) Tj ET",
    );
    let doc = document("<< /XObject << /Fm 5 0 R >> >>", b"/Fm Do", &[form]);
    let page_content = doc.page_content(0).unwrap();
    assert_eq!(page_content.stream.forms[0].bbox, Some([0.0, 0.0, 50.0, 30.0]));

    let shown = glyphs(&doc);
    assert_eq!(text(&shown), "AWZ");
    assert!(shown[0].visible);
    assert!(close(shown[0].quad[0].x, 110.0) && close(shown[0].quad[1].x, 110.0 + 2.0 * 6.67));

    assert!(shown[1].visible);
    assert!(close(shown[1].quad[0].x, 190.0), "{:?}", shown[1].quad);
    assert!(close(shown[1].quad[1].x, 200.0), "{:?}", shown[1].quad);
    assert!(close(shown[1].quad[2].x, 200.0), "{:?}", shown[1].quad);

    assert!(!shown[2].visible);

    // Nested Form clip: outer BBox [0 0 30 30] further clips inner BBox [0 0 100 30].
    let inner = stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 100 30] /Resources {HELVETICA}"),
        b"BT /F1 10 Tf 5 10 Td (A) Tj 40 0 Td (B) Tj ET",
    );
    let outer = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 30 30] /Resources << /XObject << /In 5 0 R >> >>",
        b"/In Do",
    );
    let nested = document("<< /XObject << /Out 6 0 R >> >>", b"/Out Do", &[inner, outer]);
    let nested_glyphs = glyphs(&nested);
    assert_eq!(text(&nested_glyphs), "AB");
    assert!(nested_glyphs[0].visible);
    assert!(!nested_glyphs[1].visible);
}
