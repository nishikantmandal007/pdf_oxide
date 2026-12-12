#[path = "common/maya.rs"]
mod fixture;

use std::collections::BTreeMap;
use std::io::Read;

use pdf_oxide::maya::glyphs::GlyphRecord;
use pdf_oxide::maya::MayaDocument;

const HELVETICA: &str = "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>";

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = format!("<< /Length {} {dict} >>\nstream\n", data.len()).into_bytes();
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(b"\nendstream");
    bytes
}

fn pdf(resources: &str, content: &[u8], extra: &[Vec<u8>]) -> Vec<u8> {
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [0 0 600 800] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources {resources} >>").into_bytes(),
        stream("", content),
    ];
    objects.extend_from_slice(extra);
    fixture::pdf(&objects)
}

fn text(glyphs: &[GlyphRecord]) -> String {
    glyphs.iter().map(|g| &*g.unicode).collect()
}

/// Remove the glyphs whose indices fall in `range` and return (before, after, output bytes).
fn remove(bytes: Vec<u8>, range: std::ops::Range<usize>) -> (Vec<GlyphRecord>, Vec<GlyphRecord>, Vec<u8>) {
    let doc = MayaDocument::from_bytes(bytes).unwrap();
    let before = doc.page_glyphs(0).unwrap();
    let selection = BTreeMap::from([(0, before[range.clone()].iter().map(|g| g.id.clone()).collect())]);
    let output = doc.remove_glyphs(&selection).unwrap_or_else(|e| panic!("{e}"));
    let after = MayaDocument::from_bytes(output.clone()).unwrap().page_glyphs(0).unwrap();
    let kept: Vec<GlyphRecord> = before.iter().enumerate().filter(|(i, _)| !range.contains(i)).map(|(_, g)| g.clone()).collect();
    assert_same_place(&kept, &after);
    (before, after, output)
}

fn assert_same_place(expected: &[GlyphRecord], actual: &[GlyphRecord]) {
    assert_eq!(text(expected), text(actual));
    for (a, b) in expected.iter().zip(actual) {
        assert!((a.origin.x - b.origin.x).abs() < 0.001 && (a.origin.y - b.origin.y).abs() < 0.001, "{} moved", a.unicode);
    }
}

/// Every byte of the file with each Flate stream inflated, to search for leftovers.
fn all_bytes(pdf: &[u8]) -> Vec<u8> {
    let mut out = pdf.to_vec();
    let mut at = 0;
    while let Some(start) = find(&pdf[at..], b"stream").map(|i| at + i + 6) {
        let body = start + pdf[start..].iter().take_while(|b| **b == b'\r' || **b == b'\n').count();
        let Some(end) = find(&pdf[body..], b"endstream").map(|i| body + i) else { break };
        let mut inflated = Vec::new();
        // A partly corrupt stream still counts: search whatever inflated.
        let _ = flate2::read::ZlibDecoder::new(&pdf[body..end]).read_to_end(&mut inflated);
        out.extend_from_slice(&inflated);
        at = end + b"endstream".len();
    }
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn leaks(pdf: &[u8], secret: &[u8]) -> bool {
    find(&all_bytes(pdf), secret).is_some()
}

#[test]
fn test_removes_one_word_and_keeps_every_other_glyph_in_place() {
    let source = pdf(HELVETICA, b"BT /F1 12 Tf 100 700 Td (Alpha Secret Gamma) Tj 0 -20 Td (Next line) Tj T* (Third) Tj ET", &[]);
    let (_, after, output) = remove(source, 6..12);
    assert_eq!(text(&after), "Alpha  GammaNext lineThird");
    assert!(!leaks(&output, b"Secret"));
}

#[test]
fn test_kerned_arrays_keep_their_kerning() {
    let source = pdf(HELVETICA, b"BT /F1 12 Tf 100 700 Td [(Al) -120 (pha) 50 (Secret) -300 (Tail)] TJ (Next) Tj ET", &[]);
    let (_, after, output) = remove(source, 5..11);
    assert_eq!(text(&after), "AlphaTailNext");
    assert!(!leaks(&output, b"Secret"));
}

#[test]
fn test_quote_operators_keep_their_line_moves() {
    let source = pdf(HELVETICA, b"BT /F1 12 Tf 14 TL 100 700 Td (One) Tj (Secret) ' (Three) ' 2 1 (Hidden) \" (After) Tj ET", &[]);
    let (_, after, output) = remove(source, 3..9);
    assert_eq!(text(&after), "OneThreeHiddenAfter");
    assert!(!leaks(&output, b"Secret"));
    let source = pdf(HELVETICA, b"BT /F1 12 Tf 14 TL 100 700 Td (One) Tj 2 1 (Hidden) \" (After) Tj ET", &[]);
    let (_, after, _) = remove(source, 3..9);
    assert_eq!(text(&after), "OneAfter");
}

#[test]
fn test_only_the_selected_invocation_of_a_shared_form_changes() {
    let form = stream("/Type /XObject /Subtype /Form /BBox [0 0 600 800] /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>", b"BT /F1 12 Tf 0 0 Td (Secret) Tj ET");
    let source = pdf(
        "<< /XObject << /Fm0 5 0 R >> >>",
        b"q 1 0 0 1 100 700 cm /Fm0 Do Q q 1 0 0 1 100 600 cm /Fm0 Do Q",
        &[form],
    );
    let (before, after, _) = remove(source, 0..6);
    assert_eq!(text(&after), "Secret");
    assert!((after[0].origin.y - before[6].origin.y).abs() < 0.001);
}

#[test]
fn test_alternate_text_of_removed_glyphs_is_dropped() {
    // Partial removal inside BDC..EMC strips /ActualText and preserves /MCID.
    let partial = pdf(
        HELVETICA,
        b"/Span << /ActualText (Secret Kept) /MCID 3 >> BDC BT /F1 12 Tf 100 700 Td (Secret Kept) Tj ET EMC",
        &[],
    );
    let (_, after, output) = remove(partial, 0..7);
    assert_eq!(text(&after), "Kept");
    assert!(!leaks(&output, b"Secret"));
    assert!(leaks(&output, b"/MCID 3"));

    // Full removal inside BDC..EMC drops the empty wrapper completely.
    let full = pdf(
        HELVETICA,
        b"/Span << /ActualText (Secret) /MCID 3 >> BDC BT /F1 12 Tf 100 700 Td (Secret) Tj ET EMC BT /F1 12 Tf 100 600 Td (Kept) Tj ET",
        &[],
    );
    let (_, after, output) = remove(full, 0..6);
    assert_eq!(text(&after), "Kept");
    assert!(!leaks(&output, b"Secret"));
    assert!(!leaks(&output, b"/MCID 3"));
}

#[test]
fn test_the_original_content_stream_is_not_written() {
    let source = pdf(HELVETICA, b"BT /F1 12 Tf 100 700 Td (Secret) Tj ET % Secret in a comment\n", &[]);
    let (_, after, output) = remove(source, 0..6);
    assert!(after.is_empty());
    assert!(!leaks(&output, b"Secret"));
}

#[test]
fn test_unknown_glyphs_are_refused() {
    let doc = MayaDocument::from_bytes(pdf(HELVETICA, b"BT /F1 12 Tf (AB) Tj ET", &[])).unwrap();
    let mut id = doc.page_glyphs(0).unwrap()[0].id.clone();
    id.operator += 7;
    assert!(doc.remove_glyphs(&BTreeMap::from([(0, vec![id])])).is_err());
}

#[test]
fn test_a_form_whose_only_use_was_cleaned_is_not_written() {
    let inner = stream("/Type /XObject /Subtype /Form /BBox [0 0 600 800] /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>", b"BT /F1 12 Tf 0 0 Td (Secret) Tj ET");
    let outer = stream("/Type /XObject /Subtype /Form /BBox [0 0 600 800] /Resources << /XObject << /Fm1 6 0 R >> >>", b"/Fm1 Do");
    let source = pdf("<< /XObject << /Fm0 5 0 R >> >>", b"q 1 0 0 1 100 700 cm /Fm0 Do Q", &[outer, inner]);
    let (_, after, output) = remove(source, 0..6);
    assert!(after.is_empty());
    assert!(!leaks(&output, b"Secret"));
}

const SECRET_FORM: &str = "/Type /XObject /Subtype /Form /BBox [0 0 600 800] /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>";

fn two_pages(pages: &str, page1: &str, page2: &str, extra: &[Vec<u8>]) -> Vec<u8> {
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Count 2 /Kids [3 0 R 4 0 R] /MediaBox [0 0 600 800] {pages} >>").into_bytes(),
        format!("<< /Type /Page /Parent 2 0 R {page1} >>").into_bytes(),
        format!("<< /Type /Page /Parent 2 0 R {page2} >>").into_bytes(),
    ];
    objects.extend_from_slice(extra);
    fixture::pdf(&objects)
}

fn remove_on_first_page(bytes: Vec<u8>, range: std::ops::Range<usize>) -> (MayaDocument, Vec<u8>) {
    let doc = MayaDocument::from_bytes(bytes).unwrap();
    let glyphs = doc.page_glyphs(0).unwrap();
    let output = doc.remove_glyphs(&BTreeMap::from([(0, glyphs[range].iter().map(|g| g.id.clone()).collect())])).unwrap_or_else(|e| panic!("{e}"));
    (MayaDocument::from_bytes(output.clone()).unwrap(), output)
}

#[test]
fn test_annotations_other_than_redact_stay_on_the_page() {
    let source = pdf(
        &format!("{HELVETICA} /Annots [5 0 R 6 0 R]"),
        b"BT /F1 12 Tf 100 700 Td (Secret) Tj ET",
        &[
            b"<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /A << /S /URI /URI (https://example.invalid) >> >>".to_vec(),
            b"<< /Type /Annot /Subtype /Redact /Rect [0 0 10 10] >>".to_vec(),
        ],
    );
    let (_, _, output) = remove(source, 0..6);
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("/Link") && !text.contains("/Redact"), "{text}");
}

#[test]
fn test_inherited_and_shared_resources_never_keep_the_original_form() {
    let inherited = two_pages(
        "/Resources << /XObject << /Fm0 6 0 R >> >>",
        "/Contents 5 0 R",
        "/Contents 7 0 R /Resources << >>",
        &[stream("", b"q 1 0 0 1 100 700 cm /Fm0 Do Q"), stream(SECRET_FORM, b"BT /F1 12 Tf 0 0 Td (Secret) Tj ET"), stream("", b"")],
    );
    let (_, output) = remove_on_first_page(inherited, 0..6);
    assert!(!leaks(&output, b"Secret"));

    let shared = two_pages(
        "",
        "/Contents 5 0 R /Resources 9 0 R",
        "/Contents 6 0 R /Resources 9 0 R",
        &[
            stream("", b"/Fm0 Do"),
            stream("", b"/Fm1 Do"),
            stream(SECRET_FORM, b"BT /F1 12 Tf 100 700 Td (Secret) Tj ET"),
            stream(SECRET_FORM, b"BT /F1 12 Tf 100 700 Td (Public) Tj ET"),
            b"<< /XObject << /Fm0 7 0 R /Fm1 8 0 R >> >>".to_vec(),
        ],
    );
    let (after, output) = remove_on_first_page(shared, 0..6);
    assert!(!leaks(&output, b"Secret"));
    assert_eq!(text(&after.page_glyphs(1).unwrap()), "Public");
}

#[test]
fn test_a_form_cleaned_in_every_use_leaves_no_original() {
    let form = stream(SECRET_FORM, b"BT /F1 12 Tf 0 0 Td (Secret) Tj ET");
    let source = pdf("<< /XObject << /Fm0 5 0 R >> >>", b"q 1 0 0 1 100 700 cm /Fm0 Do Q q 1 0 0 1 100 600 cm /Fm0 Do Q", &[form]);
    let (_, after, output) = remove(source, 0..12);
    assert!(after.is_empty());
    assert!(!leaks(&output, b"Secret"));
}

#[test]
fn test_a_content_stream_shared_with_another_page_is_kept_for_it() {
    let shared = two_pages(
        &format!("/Resources {HELVETICA}"),
        "/Contents 5 0 R",
        "/Contents 5 0 R",
        &[stream("", b"BT /F1 12 Tf 100 700 Td (Secret) Tj ET")],
    );
    let (after, _) = remove_on_first_page(shared, 0..6);
    assert!(after.page_glyphs(0).unwrap().is_empty());
    assert_eq!(text(&after.page_glyphs(1).unwrap()), "Secret");
}

#[test]
fn test_escaped_resource_names_survive_the_rewrite() {
    let source = pdf(
        "<< /Font << /F#2B#E91 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>",
        b"BT /F#2B#E91 12 Tf 100 700 Td (Secret Kept) Tj ET",
        &[],
    );
    let (_, after, _) = remove(source, 0..7);
    assert_eq!(text(&after), "Kept");
}

#[test]
fn test_a_kerned_array_starting_with_an_offset_after_a_removal() {
    let source = pdf(HELVETICA, b"BT /F1 12 Tf 72 700 Td (Secret) Tj [-500 (next) 200 (word)] TJ ET", &[]);
    let (_, after, _) = remove(source, 0..6);
    assert_eq!(text(&after), "nextword");
}

#[test]
fn test_a_form_also_drawn_by_an_annotation_is_copied_not_rewritten() {
    let source = pdf(
        "<< /XObject << /Fm0 5 0 R >> >> /Annots [6 0 R]",
        b"q 1 0 0 1 100 700 cm /Fm0 Do Q",
        &[
            stream(SECRET_FORM, b"BT /F1 12 Tf 0 0 Td (Secret) Tj ET"),
            b"<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /AP << /N 7 0 R >> >>".to_vec(),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /Fm0 5 0 R >> >>", b"/Fm0 Do"),
        ],
    );
    // Removing only the page's invocation (0..6) copies /Fm0 and leaves the annotation's 6 glyphs intact.
    let (before, after, output) = remove(source.clone(), 0..6);
    assert_eq!(before.len(), 12);
    assert_eq!(text(&after), "Secret");
    assert!(leaks(&output, b"Secret"), "the annotation still draws the original Form");

    // Removing both the page and annotation invocations (0..12) rewrites /Fm0 in place.
    let (_, after_all, output_all) = remove(source, 0..12);
    assert!(after_all.is_empty());
    assert!(!leaks(&output_all, b"Secret"));
}

#[test]
fn test_an_annotation_pointing_back_at_its_page_does_not_keep_the_original_form() {
    let source = pdf(
        "<< /XObject << /Fm0 5 0 R >> >> /Annots [6 0 R]",
        b"q 1 0 0 1 100 700 cm /Fm0 Do Q",
        &[
            stream(SECRET_FORM, b"BT /F1 12 Tf 0 0 Td (Secret) Tj ET"),
            b"<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] /P 3 0 R /Contents (note) >>".to_vec(),
        ],
    );
    let (_, after, output) = remove(source, 0..6);
    assert!(after.is_empty());
    assert!(!leaks(&output, b"Secret"));
}

fn decoded_content(bytes: Vec<u8>) -> Vec<u8> {
    MayaDocument::from_bytes(bytes).unwrap().page_content(0).unwrap().stream.bytes
}

#[test]
fn test_orphan_anchors_are_original_independent() {
    let redact = |value: &str, start: i32| {
        let content = format!("BT /F1 12 Tf 1 0 0 1 {start} 700 Tm ({value}) Tj 1 0 0 1 72 680 Tm (Public) Tj ET");
        let (_, _, bytes) = remove(pdf(HELVETICA, content.as_bytes(), &[]), 0..value.len());
        decoded_content(bytes)
    };
    assert_eq!(redact("Jo", 176), redact("Christopher", 122));

    let redact_suffix = |value: &str| {
        let content = format!("BT /F1 12 Tf 72 700 Td [(Public) -200 ({value})] TJ 0 -20 Td (Next) Tj ET");
        let (_, _, bytes) = remove(pdf(HELVETICA, content.as_bytes(), &[]), 6..6 + value.len());
        decoded_content(bytes)
    };
    assert_eq!(redact_suffix("Jo"), redact_suffix("Christopher"));
}

#[test]
fn test_removed_tj_prefix_has_no_anchor_of_its_own() {
    let source = pdf(HELVETICA, b"BT /F1 12 Tf 1 0 0 1 72 700 Tm [300 (Secret) -200 (Public)] TJ ET", &[]);
    let (_, _, output) = remove(source, 0..6);
    let decoded = decoded_content(output);
    assert_eq!(decoded.windows(3).filter(|bytes| *bytes == b" Tm").count(), 1);
}

#[test]
#[ignore = "segment regeneration"]
fn test_surviving_suffix_position_depends_on_removed_width() {
    let redact = |value: &str| {
        let content = format!("BT /F1 12 Tf 72 700 Td [({value}) -200 (Public)] TJ ET");
        let source = pdf(HELVETICA, content.as_bytes(), &[]);
        let (_, _, bytes) = remove(source, 0..value.len());
        decoded_content(bytes)
    };
    assert_eq!(
        redact("Jo"),
        redact("Christopher"),
        "the surviving suffix is still anchored at its original x and needs segment regeneration"
    );
}

fn subset_type3(value: char, width: u32) -> Vec<u8> {
    let mut widths = vec![0; usize::from(b'i' - b'A' + 1)];
    widths[0] = 600;
    widths[value as usize - usize::from(b'A')] = width;
    let widths = widths.iter().map(u32::to_string).collect::<Vec<_>>().join(" ");
    let code = value as u32;
    let font = format!(
        "<< /Type /Font /Subtype /Type3 /Name /F1 /FontBBox [0 0 1000 1000] /FontMatrix [.001 0 0 .001 0 0] /FirstChar 65 /LastChar 105 /Widths [{widths}] /CharProcs << /A 6 0 R /{value} 7 0 R >> /Encoding << /Type /Encoding /Differences [65 /A {code} /{value}] >> /Resources << >> /ToUnicode 8 0 R >>"
    );
    let cmap = format!(
        "/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /Synthetic def /CMapType 2 def 1 begincodespacerange <00> <FF> endcodespacerange 2 beginbfchar <41> <0041> <{code:02X}> <{code:04X}> endbfchar endcmap CMapName currentdict /CMap defineresource pop end end"
    );
    let content = format!("BT /F1 12 Tf 72 700 Td (A) Tj ({value}{value}{value}{value}) Tj ET");
    pdf("<< /Font << /F1 5 0 R >> >>", content.as_bytes(), &[
        font.into_bytes(),
        stream("", b"600 0 d0 0 0 600 600 re f"),
        stream("", format!("{width} 0 d0 0 0 {width} 600 re f").as_bytes()),
        stream("", cmap.as_bytes()),
    ])
}

fn raw_object(pdf: &[u8], id: u32) -> &[u8] {
    let marker = format!("\n{id} 0 obj\n");
    let start = find(pdf, marker.as_bytes()).unwrap() + marker.len();
    let end = start + find(&pdf[start..], b"\nendobj").unwrap();
    &pdf[start..end]
}

#[test]
fn test_font_objects_are_original_independent() {
    let (_, _, narrow) = remove(subset_type3('i', 200), 1..5);
    let (_, _, wide) = remove(subset_type3('W', 900), 1..5);
    assert_eq!(decoded_content(narrow.clone()), decoded_content(wide.clone()));
    assert_eq!(raw_object(&narrow, 5), raw_object(&wide, 5));
    let narrow = pdf_oxide::PdfDocument::from_bytes(narrow).unwrap();
    let wide = pdf_oxide::PdfDocument::from_bytes(wide).unwrap();
    let narrow_font = object(&narrow, 5);
    let wide_font = object(&wide, 5);
    assert_eq!(
        font_entry(&narrow, &narrow_font, "ToUnicode").decode_stream_data().unwrap(),
        font_entry(&wide, &wide_font, "ToUnicode").decode_stream_data().unwrap()
    );
    assert_eq!(object(&narrow, 6).decode_stream_data().unwrap(), object(&wide, 6).decode_stream_data().unwrap());
}

fn object(doc: &pdf_oxide::PdfDocument, id: u32) -> pdf_oxide::object::Object {
    doc.load_object(pdf_oxide::object::ObjectRef::new(id, 0)).unwrap()
}

fn font_entry(
    doc: &pdf_oxide::PdfDocument,
    font: &pdf_oxide::object::Object,
    key: &str,
) -> pdf_oxide::object::Object {
    let entry = &font.as_dict().unwrap()[key];
    entry.as_reference().map_or_else(|| entry.clone(), |r| doc.load_object(r).unwrap())
}

fn tiny_truetype(removed_width: u16) -> Vec<u8> {
    let outline = |width: u16| {
        let mut glyph = vec![0, 1, 0, 0, 0, 0];
        glyph.extend(width.to_be_bytes());
        glyph.extend(500u16.to_be_bytes());
        glyph.extend([0, 2, 0, 0, 0x31, 0x21, 0x11]);
        glyph.extend(width.to_be_bytes());
        glyph.extend(500u16.to_be_bytes());
        glyph.push(0);
        glyph
    };
    let mut glyf = outline(600);
    glyf.extend(outline(removed_width));
    let mut head = vec![0; 54];
    head[..4].copy_from_slice(&[0, 1, 0, 0]);
    head[12..16].copy_from_slice(&[0x5F, 0x0F, 0x3C, 0xF5]);
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    let mut hhea = vec![0; 36];
    hhea[..4].copy_from_slice(&[0, 1, 0, 0]);
    hhea[34..].copy_from_slice(&3u16.to_be_bytes());
    let hmtx: Vec<_> = [0, 600, removed_width].into_iter()
        .flat_map(|width| [width.to_be_bytes(), [0, 0]].into_iter().flatten()).collect();
    let mut maxp = vec![0; 32];
    maxp[..6].copy_from_slice(&[0, 1, 0, 0, 0, 3]);
    let tables = [
        (b"glyf", glyf),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"loca", vec![0, 0, 0, 0, 0, 11, 0, 22]),
        (b"maxp", maxp),
    ];
    let mut sfnt = vec![0, 1, 0, 0, 0, 6, 0, 64, 0, 2, 0, 32];
    sfnt.resize(12 + tables.len() * 16, 0);
    for (i, (tag, data)) in tables.into_iter().enumerate() {
        let record = 12 + i * 16;
        let offset = sfnt.len() as u32;
        sfnt[record..record + 4].copy_from_slice(tag);
        sfnt[record + 8..record + 12].copy_from_slice(&offset.to_be_bytes());
        sfnt[record + 12..record + 16].copy_from_slice(&(data.len() as u32).to_be_bytes());
        sfnt.extend(data);
        sfnt.resize(sfnt.len().next_multiple_of(4), 0);
    }
    sfnt
}

fn subset_cid_font(value: char, width: u16, program: &[u8], cff: bool) -> Vec<u8> {
    let code = value as usize;
    let mut gids = vec![0; (code + 1) * 2];
    gids[3] = 1;
    gids[2 * code + 1] = 2;
    let mut cid_set = vec![0; code / 8 + 1];
    cid_set[0] = 0x40;
    cid_set[code / 8] = 0x80 >> (code % 8);
    let (subtype, file, file_dict, mapping, cid) = if cff {
        ("CIDFontType0", "FontFile3", "/Subtype /CIDFontType0C", "", 2)
    } else {
        ("CIDFontType2", "FontFile2", "", "/CIDToGIDMap 10 0 R", code)
    };
    let descendant = format!("<< /Type /Font /Subtype /{subtype} /BaseFont /Synthetic /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 7 0 R /W [1 [600] {cid} {cid} {width}] {mapping} >>");
    let descriptor = format!("<< /Type /FontDescriptor /FontName /Synthetic /Flags 4 /FontBBox [0 0 1000 1000] /Ascent 800 /Descent -200 /CapHeight 700 /ItalicAngle 0 /StemV 80 /{file} 8 0 R /CIDSet 9 0 R >>");
    let cmap = format!("/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /Synthetic def /CMapType 2 def 1 begincodespacerange <0000> <FFFF> endcodespacerange 2 beginbfchar <0001> <0041> <{cid:04X}> <{code:04X}> endbfchar endcmap CMapName currentdict /CMap defineresource pop end end");
    let content = format!("BT /F1 12 Tf 72 700 Td <0001> Tj <{cid:04X}{cid:04X}{cid:04X}{cid:04X}> Tj ET");
    pdf("<< /Font << /F1 5 0 R >> >>", content.as_bytes(), &[
        b"<< /Type /Font /Subtype /Type0 /BaseFont /Synthetic /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 11 0 R >>".to_vec(),
        descendant.into_bytes(),
        descriptor.into_bytes(),
        stream(file_dict, program),
        stream("", &cid_set),
        stream("", &gids),
        stream("", cmap.as_bytes()),
    ])
}

fn cid_resources(doc: &pdf_oxide::PdfDocument) -> (pdf_oxide::object::Object, pdf_oxide::object::Object) {
    let font = object(doc, 5);
    let descendants = font_entry(doc, &font, "DescendantFonts");
    let descendant = doc.load_object(descendants.as_array().unwrap()[0].as_reference().unwrap()).unwrap();
    (font, descendant)
}

fn remove_with_report(bytes: Vec<u8>, range: std::ops::Range<usize>) -> (Vec<u8>, pdf_oxide::maya::RemovalReport) {
    let doc = MayaDocument::from_bytes(bytes).unwrap();
    let before = doc.page_glyphs(0).unwrap();
    let selection = BTreeMap::from([(0, before[range].iter().map(|g| g.id.clone()).collect())]);
    doc.remove_glyphs_report(&selection).unwrap()
}

#[test]
fn test_cid_font_metrics_and_truetype_outlines_are_original_independent() {
    let redact = |value, width| {
        let program = tiny_truetype(width);
        let (out, report) = remove_with_report(subset_cid_font(value, width, &program, false), 1..5);
        assert!(report.flags.is_empty(), "{report:?}");
        out
    };
    let narrow = redact('i', 200);
    let wide = redact('W', 900);
    assert_eq!(decoded_content(narrow.clone()), decoded_content(wide.clone()));
    assert_eq!(raw_object(&narrow, 5), raw_object(&wide, 5));
    let narrow = pdf_oxide::PdfDocument::from_bytes(narrow).unwrap();
    let wide = pdf_oxide::PdfDocument::from_bytes(wide).unwrap();
    let (narrow_font, narrow_cid) = cid_resources(&narrow);
    let (wide_font, wide_cid) = cid_resources(&wide);
    let program = |doc, font: &pdf_oxide::object::Object| {
        assert!(font.as_dict().unwrap()["FontDescriptor"].as_reference().is_some());
        let descriptor = font_entry(doc, font, "FontDescriptor");
        assert_eq!(font_entry(doc, &descriptor, "CIDSet").decode_stream_data().unwrap(), [0x40]);
        font_entry(doc, &descriptor, "FontFile2").decode_stream_data().unwrap()
    };
    let program_bytes = program(&narrow, &narrow_cid);
    assert_eq!(program_bytes, program(&wide, &wide_cid));
    let face = ttf_parser::Face::parse(&program_bytes, 0).unwrap();
    assert!(face.glyph_bounding_box(ttf_parser::GlyphId(1)).is_some());
    assert!(face.glyph_bounding_box(ttf_parser::GlyphId(2)).is_none());
    assert_eq!(face.glyph_hor_advance(ttf_parser::GlyphId(2)), Some(0));
    assert_eq!(narrow_cid, wide_cid);
    assert_eq!(font_entry(&narrow, &narrow_cid, "CIDToGIDMap").decode_stream_data().unwrap(), [0, 0, 0, 1]);
    assert_eq!(font_entry(&narrow, &narrow_font, "ToUnicode").decode_stream_data().unwrap(),
               font_entry(&wide, &wide_font, "ToUnicode").decode_stream_data().unwrap());
}

#[test]
fn test_an_unsupported_font_program_is_reported_without_blocking_scrubbing() {
    let program = b"unsupported-font";
    let (out, report) = remove_with_report(subset_cid_font('i', 200, program, false), 1..5);
    assert_eq!(report.flags.len(), 1);
    assert_eq!(report.flags[0].font_id, 5);
    assert!(report.flags[0].reason.contains("unrecognized embedded font format"));
    let doc = pdf_oxide::PdfDocument::from_bytes(out).unwrap();
    let (_, descendant) = cid_resources(&doc);
    let descriptor = font_entry(&doc, &descendant, "FontDescriptor");
    assert_eq!(font_entry(&doc, &descriptor, "FontFile2").decode_stream_data().unwrap(), program);
    assert_eq!(font_entry(&doc, &descendant, "W").as_array().unwrap().len(), 2);
}

#[test]
fn test_shared_font_survives_page_forms_and_all_appearance_states() {
    let form = "/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /Font << /F1 7 0 R >> >>";
    let source = two_pages(
        "",
        "/Contents 5 0 R /Resources << /Font << /F1 7 0 R /Other 13 0 R >> >> /Annots [10 0 R]",
        "/Contents 6 0 R /Resources << /Font << /F1 7 0 R >> /XObject << /Drawn 8 0 R /Dormant 9 0 R >> >>",
        &[
            stream("", b"BT /F1 12 Tf 72 700 Td (ABCDE) Tj ET"),
            stream("", b"BT /F1 12 Tf 72 700 Td (A) Tj ET /Drawn Do"),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 65 /LastChar 69 /Widths [600 610 620 630 640] /Encoding << /Differences [65 /A /B /C /D /E] >> >>".to_vec(),
            stream(form, b"BT /F1 12 Tf (B) Tj ET"),
            stream(form, b"BT /F1 12 Tf (C) Tj ET"),
            b"<< /Type /Annot /Subtype /Widget /Rect [0 0 100 100] /AP << /N 11 0 R /R << /Roll 12 0 R >> >> >>".to_vec(),
            stream(form, b"BT /F1 12 Tf (A) Tj ET"),
            stream(form, b"BT /F1 12 Tf (D) Tj ET"),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 65 /LastChar 65 /Widths [777] >>".to_vec(),
        ],
    );
    let baseline = MayaDocument::from_bytes(source.clone()).unwrap().remove_glyphs(&BTreeMap::new()).unwrap();
    let (after, output) = remove_on_first_page(source, 0..5);
    assert_eq!(text(&after.page_glyphs(1).unwrap()), "AB");
    assert_eq!(raw_object(&output, 13), raw_object(&baseline, 13));
    let font = raw_object(&output, 7);
    assert!(find(font, b"/Widths [600 610 620 630]").is_some());
    assert!(find(font, b"68 /D]").is_some());
    assert!(find(font, b"69 /E").is_none());
}

fn tiny_cff(width: u16) -> Vec<u8> {
    let outline = |width: u16| {
        let [high, low] = width.to_be_bytes();
        vec![139, 139, 21, 28, high, low, 139, 5, 139, 247, 92, 5, 14]
    };
    let kept = outline(600);
    let mut removed = outline(width);
    if width < 300 {
        removed.splice(removed.len() - 1..removed.len() - 1, [139, 140, 5]);
    }
    let mut data = vec![1, 0, 4, 4, 0, 1, 1, 1, 2, b'F', 0, 1, 1, 1, 3, 160, 17, 0, 0, 0, 0];
    data.extend([0, 3, 1, 1, 2, 2 + kept.len() as u8, 2 + kept.len() as u8 + removed.len() as u8, 14]);
    data.extend(kept);
    data.extend(removed);
    data
}

#[test]
fn test_cff_charstrings_are_original_independent_with_stable_gids() {
    let redact = |value, width| {
        let (out, report) = remove_with_report(subset_cid_font(value, width, &tiny_cff(width), true), 1..5);
        assert!(report.flags.is_empty(), "{report:?}");
        out
    };
    let narrow = redact('i', 200);
    let wide = redact('W', 900);
    assert_eq!(decoded_content(narrow.clone()), decoded_content(wide.clone()));
    let program = |bytes| {
        let doc = pdf_oxide::PdfDocument::from_bytes(bytes).unwrap();
        let (_, descendant) = cid_resources(&doc);
        let descriptor = font_entry(&doc, &descendant, "FontDescriptor");
        font_entry(&doc, &descriptor, "FontFile3").decode_stream_data().unwrap()
    };
    let cff = program(narrow);
    assert_eq!(cff, program(wide));
    let original = tiny_cff(200);
    let (before, after) = (ttf_parser::cff::Table::parse(&original).unwrap(), ttf_parser::cff::Table::parse(&cff).unwrap());
    assert_eq!(after.number_of_glyphs(), 2);
    assert_eq!(
        before.outline(ttf_parser::GlyphId(1), &mut DummyPen).unwrap(),
        after.outline(ttf_parser::GlyphId(1), &mut DummyPen).unwrap()
    );
}

#[test]
fn test_a_fully_removed_double_quote_emits_only_live_text_state() {
    let redact = |a, b, value: &str| {
        let content = format!("BT /F1 12 Tf 14 TL 72 700 Td {a} {b} ({value}) \" ET BT 72 600 Td (A) Tj ET");
        let (_, _, bytes) = remove(pdf(HELVETICA, content.as_bytes(), &[]), 0..value.len());
        decoded_content(bytes)
    };
    assert_eq!(redact(2, 3, "Jo"), redact(4, 5, "Christopher"));
}

#[test]
fn test_identical_direct_fonts_have_independent_usage() {
    let resources = "/Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 65 /LastChar 66 /Widths [600 700] >> >> >>";
    let source = two_pages(
        "",
        &format!("/Contents 5 0 R {resources}"),
        &format!("/Contents 6 0 R {resources}"),
        &[
            stream("", b"BT /F1 12 Tf (AB) Tj ET"),
            stream("", b"BT /F1 12 Tf (B) Tj ET"),
        ],
    );
    let baseline = MayaDocument::from_bytes(source.clone()).unwrap().remove_glyphs(&BTreeMap::new()).unwrap();
    let (after, output) = remove_on_first_page(source, 1..2);
    assert_eq!(text(&after.page_glyphs(0).unwrap()), "A");
    assert_eq!(text(&after.page_glyphs(1).unwrap()), "B");
    assert!(find(raw_object(&output, 3), b"/Widths [600]").is_some());
    assert_eq!(raw_object(&output, 4), raw_object(&baseline, 4));
}

#[test]
fn test_untouched_shows_and_kerned_tj_in_affected_bt_stay_verbatim() {
    let mut content = String::from("BT /F1 10 Tf 72 750 Td ");
    for i in 0..10 {
        content.push_str(&format!("[(Pre) -120 (Line{i}) 45 (End)] TJ 0 -14 Td "));
    }
    content.push_str("(Secret) Tj 0 -14 Td ");
    for i in 0..10 {
        content.push_str(&format!("[(Post) -80 (Line{i}) 30 (End)] TJ 0 -14 Td "));
    }
    content.push_str("ET");
    let doc = MayaDocument::from_bytes(pdf(HELVETICA, content.as_bytes(), &[])).unwrap();
    let before = doc.page_glyphs(0).unwrap();
    let secret_start = before
        .windows(6)
        .position(|w| w.iter().map(|g| &*g.unicode).collect::<String>() == "Secret")
        .unwrap();
    let (_, _, output) = remove(pdf(HELVETICA, content.as_bytes(), &[]), secret_start..secret_start + 6);
    let decoded = decoded_content(output);
    let decoded_str = String::from_utf8_lossy(&decoded);
    // Only the first post-removal line needs a single Tm anchor; every untouched kerned TJ stays verbatim.
    let tm_count = decoded.windows(3).filter(|w| *w == b" Tm").count();
    assert_eq!(tm_count, 1, "expected 1 Tm anchor, got {tm_count}:\n{decoded_str}");
    assert!(decoded_str.contains("[(Pre) -120 (Line0) 45 (End)] TJ"));
    assert!(decoded_str.contains("[(Post) -80 (Line0) 30 (End)] TJ"));
    assert!(decoded_str.contains("[(Post) -80 (Line9) 30 (End)] TJ"));
    assert!(!decoded_str.contains("Secret"));
}

#[test]
fn test_empty_bt_state_and_bdc_shells_are_split_independent() {
    // 1. Inside a single BT..ET: one Tj vs three BDC/MCID spans must give byte-identical decoded streams.
    let one_inline = b"BT /F1 12 Tf 72 700 Td (SecretName) Tj 0 -20 Td (Public) Tj ET";
    let three_inline = b"BT /F1 12 Tf 72 700 Td /P << /MCID 0 >> BDC (Sec) Tj EMC /P << /MCID 1 >> BDC (ret) Tj EMC /P << /MCID 2 >> BDC (Name) Tj EMC 0 -20 Td (Public) Tj ET";
    let (_, _, out_a) = remove(pdf(HELVETICA, one_inline, &[]), 0..10);
    let (_, _, out_b) = remove(pdf(HELVETICA, three_inline, &[]), 0..10);
    assert_eq!(decoded_content(out_a), decoded_content(out_b));

    // 2. Separate BT..ET blocks with standalone text-state and colour operators serving only the PII.
    let one_block = b"BT /F1 12 Tf 2 Tw 1 Tc 90 Tz 14 TL 3 Ts 1 Tr 1 0 0 rg 0 0 1 RG 72 700 Td (SecretName) Tj ET BT /F1 12 Tf 0 Tw 0 Tc 100 Tz 12 TL 0 Ts 0 Tr 0 0 0 rg 0 0 0 RG 72 680 Td (Public) Tj ET";
    let three_blocks = b"/P << /MCID 0 >> BDC BT /F1 12 Tf 2 Tw 1 Tc 90 Tz 14 TL 3 Ts 1 Tr 1 0 0 rg 0 0 1 RG 72 700 Td (Sec) Tj ET EMC /P << /MCID 1 >> BDC BT /F1 12 Tf 2 Tw 1 Tc 90 Tz 14 TL 3 Ts 1 Tr 1 0 0 rg 0 0 1 RG 92 700 Td (ret) Tj ET EMC /P << /MCID 2 >> BDC BT /F1 12 Tf 2 Tw 1 Tc 90 Tz 14 TL 3 Ts 1 Tr 1 0 0 rg 0 0 1 RG 110 700 Td (Name) Tj ET EMC BT /F1 12 Tf 0 Tw 0 Tc 100 Tz 12 TL 0 Ts 0 Tr 0 0 0 rg 0 0 0 RG 72 680 Td (Public) Tj ET";
    let (_, _, out_a) = remove(pdf(HELVETICA, one_block, &[]), 0..10);
    let (_, _, out_b) = remove(pdf(HELVETICA, three_blocks, &[]), 0..10);
    let dec_a = decoded_content(out_a);
    let dec_b = decoded_content(out_b);
    assert_eq!(dec_a, dec_b);
    let text_a = String::from_utf8_lossy(&dec_a);
    assert_eq!(text_a.matches("BT").count(), 1, "{text_a}");
    assert!(!text_a.contains("BDC") && !text_a.contains("EMC"), "{text_a}");
    assert!(!text_a.contains("1 0 0 rg"), "{text_a}");

    // 3. Leaking state (Tf + rg needed by the following BT..ET) + local q..Q balanced cleanup.
    let leak_one = b"BT /F1 12 Tf 0.2 0.3 0.4 rg 72 700 Td q 1 0 0 rg (SecretName) Tj Q ET BT 72 680 Td (Public) Tj ET";
    let leak_three = b"/P << /MCID 0 >> BDC BT /F1 12 Tf 0.2 0.3 0.4 rg 72 700 Td q 1 0 0 rg (Sec) Tj Q ET EMC /P << /MCID 1 >> BDC BT /F1 12 Tf 0.2 0.3 0.4 rg 92 700 Td (ret) Tj ET EMC /P << /MCID 2 >> BDC BT /F1 12 Tf 0.2 0.3 0.4 rg 110 700 Td (Name) Tj ET EMC BT 72 680 Td (Public) Tj ET";
    let (_, _, out_a) = remove(pdf(HELVETICA, leak_one, &[]), 0..10);
    let (_, _, out_b) = remove(pdf(HELVETICA, leak_three, &[]), 0..10);
    let dec_a = decoded_content(out_a);
    let dec_b = decoded_content(out_b);
    assert_eq!(dec_a, dec_b);
    let text_a = String::from_utf8_lossy(&dec_a);
    assert!(text_a.contains("/F1 12 Tf") && text_a.contains("0.2 0.3 0.4 rg"), "{text_a}");
    assert!(!text_a.contains("1 0 0 rg") && !text_a.contains("BDC") && !text_a.contains("\nq\n"), "{text_a}");
}

fn fingerprinted_truetype(removed_char: char, removed_width: u16, removed_height: u16, sig_byte: u8) -> Vec<u8> {
    let outline = |width: u16, height: u16| {
        let mut glyph = vec![0, 1, 0, 0, 0, 0];
        glyph.extend(width.to_be_bytes());
        glyph.extend(height.to_be_bytes());
        glyph.extend([0, 2, 0, 0, 0x31, 0x21, 0x11]);
        glyph.extend(width.to_be_bytes());
        glyph.extend(height.to_be_bytes());
        glyph.push(0);
        glyph
    };
    let mut glyf = outline(600, 500);
    glyf.extend(outline(removed_width, removed_height));

    let mut head = vec![0u8; 54];
    head[..4].copy_from_slice(&[0, 1, 0, 0]);
    head[12..16].copy_from_slice(&[0x5F, 0x0F, 0x3C, 0xF5]);
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[36..38].copy_from_slice(&(-50i16).to_be_bytes()); // stale xMin
    head[38..40].copy_from_slice(&(-100i16).to_be_bytes()); // stale yMin
    head[40..42].copy_from_slice(&(removed_width.max(600) as i16).to_be_bytes());
    head[42..44].copy_from_slice(&(removed_height.max(500) as i16).to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[..4].copy_from_slice(&[0, 1, 0, 0]);
    hhea[10..12].copy_from_slice(&removed_width.max(600).to_be_bytes());
    hhea[12..14].copy_from_slice(&(-25i16).to_be_bytes());
    hhea[14..16].copy_from_slice(&(-30i16).to_be_bytes());
    hhea[16..18].copy_from_slice(&(removed_width.max(600) as i16).to_be_bytes());
    hhea[34..36].copy_from_slice(&3u16.to_be_bytes());

    let hmtx: Vec<_> = [0, 600, removed_width]
        .into_iter()
        .flat_map(|w| [w.to_be_bytes(), [0, 0]].into_iter().flatten())
        .collect();
    let mut maxp = vec![0u8; 32];
    maxp[..6].copy_from_slice(&[0, 1, 0, 0, 0, 3]);

    // OS/2 v4 (96 bytes) with original-dependent xAvgCharWidth & usFirst/LastCharIndex.
    let mut os2 = vec![0u8; 96];
    os2[0..2].copy_from_slice(&4u16.to_be_bytes());
    os2[2..4].copy_from_slice(&(((600 + removed_width) / 2) as i16).to_be_bytes());
    os2[64..66].copy_from_slice(&(0x41u16.min(removed_char as u16)).to_be_bytes());
    os2[66..68].copy_from_slice(&(0x41u16.max(removed_char as u16)).to_be_bytes());

    // Format-4 Unicode cmap mapping 'A' -> GID 1 and removed_char -> GID 2.
    let cp_a = b'A' as u16;
    let cp_r = removed_char as u16;
    let (lo, lo_gid, hi, hi_gid) = if cp_a < cp_r { (cp_a, 1u16, cp_r, 2u16) } else { (cp_r, 2u16, cp_a, 1u16) };
    let mut cmap = vec![0, 0, 0, 1, 0, 3, 0, 1, 0, 0, 0, 12];
    let sub_len = (16 + 8 * 3) as u16;
    for v in [4u16, sub_len, 0, 6, 4, 1, 2, lo, hi, 0xFFFF, 0, lo, hi, 0xFFFF] {
        cmap.extend_from_slice(&v.to_be_bytes());
    }
    let d_lo = (lo_gid as i32 - lo as i32).rem_euclid(0x10000) as u16;
    let d_hi = (hi_gid as i32 - hi as i32).rem_euclid(0x10000) as u16;
    for v in [d_lo, d_hi, 1u16, 0, 0, 0] {
        cmap.extend_from_slice(&v.to_be_bytes());
    }

    // post v2.0 naming GID 0=.notdef (0), GID 1='A' (36), GID 2=custom name.
    let mut post = vec![0u8; 32];
    post[..4].copy_from_slice(&[0, 2, 0, 0]);
    post.extend_from_slice(&3u16.to_be_bytes());
    post.extend_from_slice(&0u16.to_be_bytes());
    post.extend_from_slice(&36u16.to_be_bytes()); // Mac standard glyph 36 = "A"
    post.extend_from_slice(&258u16.to_be_bytes());
    let custom = format!("removed_{removed_char}");
    post.push(custom.len() as u8);
    post.extend_from_slice(custom.as_bytes());

    let mut tables: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"DSIG", vec![0, 0, 0, 1, 0, 0, 0, 0, sig_byte, sig_byte, sig_byte, sig_byte]),
        (b"GPOS", vec![0, 1, 0, 0, 0, 10, 0, 10, 0, 10, sig_byte, sig_byte]),
        (b"kern", vec![0, 0, 0, 1, sig_byte, sig_byte]),
        (b"LTSH", vec![0, 0, 0, 3, 1, 2, sig_byte]),
        (b"OS/2", os2),
        (b"VDMX", vec![0, 0, 0, 0, 0, 0, sig_byte, sig_byte]),
        (b"cmap", cmap),
        (b"glyf", glyf),
        (b"hdmx", vec![0, 0, 0, 0, 0, 0, 0, sig_byte]),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"loca", vec![0, 0, 0, 0, 0, 11, 0, 22]),
        (b"maxp", maxp),
        (b"post", post),
    ];
    tables.sort_by_key(|(tag, _)| *tag);
    let n = tables.len() as u16;
    let entry_sel = (n as f64).log2().floor() as u16;
    let search_range = (1u16 << entry_sel) * 16;
    let range_shift = n * 16 - search_range;
    let mut sfnt = Vec::new();
    sfnt.extend_from_slice(&[0, 1, 0, 0]);
    for v in [n, search_range, entry_sel, range_shift] {
        sfnt.extend_from_slice(&v.to_be_bytes());
    }
    sfnt.resize(12 + tables.len() * 16, 0);
    for (i, (tag, data)) in tables.into_iter().enumerate() {
        let record = 12 + i * 16;
        let offset = sfnt.len() as u32;
        sfnt[record..record + 4].copy_from_slice(tag);
        sfnt[record + 8..record + 12].copy_from_slice(&offset.to_be_bytes());
        sfnt[record + 12..record + 16].copy_from_slice(&(data.len() as u32).to_be_bytes());
        sfnt.extend(data);
        sfnt.resize(sfnt.len().next_multiple_of(4), 0);
    }
    sfnt
}

#[test]
fn test_truetype_fingerprints_dropped_summaries_rebuilt_and_prefix_replaced() {
    let build = |prefix: &str, ch: char, w: u16, h: u16, sig: u8| {
        let code = ch as usize;
        let program = fingerprinted_truetype(ch, w, h, sig);
        let mut gids = vec![0; (code + 1) * 2];
        gids[3] = 1;
        gids[2 * code + 1] = 2;
        let mut cid_set = vec![0; code / 8 + 1];
        cid_set[0] = 0x40;
        cid_set[code / 8] = 0x80 >> (code % 8);
        let descendant = format!(
            "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{prefix}+Synth /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 7 0 R /W [1 [600] {code} {code} {w}] /CIDToGIDMap 10 0 R >>"
        );
        let descriptor = format!(
            "<< /Type /FontDescriptor /FontName /{prefix}+Synth /Flags 4 /FontBBox [-50 -100 {w} {h}] /AvgWidth {} /MaxWidth {} /CharSet (/A/removed_{ch}) /Ascent 800 /Descent -200 /CapHeight 700 /ItalicAngle 0 /StemV 80 /FontFile2 8 0 R /CIDSet 9 0 R >>",
            (600 + w) / 2,
            w.max(600)
        );
        let cmap = format!(
            "/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /Synth def /CMapType 2 def 1 begincodespacerange <0000> <FFFF> endcodespacerange 2 beginbfchar <0001> <0041> <{code:04X}> <{code:04X}> endbfchar endcmap CMapName currentdict /CMap defineresource pop end end"
        );
        let content = format!("BT /F1 12 Tf 72 700 Td <0001> Tj <{code:04X}{code:04X}> Tj ET");
        pdf("<< /Font << /F1 5 0 R >> >>", content.as_bytes(), &[
            format!("<< /Type /Font /Subtype /Type0 /BaseFont /{prefix}+Synth-Identity-H /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 11 0 R >>").into_bytes(),
            descendant.into_bytes(),
            descriptor.into_bytes(),
            stream("", &program),
            stream("", &cid_set),
            stream("", &gids),
            stream("", cmap.as_bytes()),
        ])
    };

    let (narrow, r1) = remove_with_report(build("AAAAAA", 'i', 200, 450, 0x11), 1..3);
    let (wide, r2) = remove_with_report(build("BBBBBB", 'W', 950, 820, 0x99), 1..3);
    assert!(r1.flags.is_empty() && r2.flags.is_empty(), "{r1:?} {r2:?}");

    let dn = pdf_oxide::PdfDocument::from_bytes(narrow).unwrap();
    let dw = pdf_oxide::PdfDocument::from_bytes(wide).unwrap();
    let (fn_n, cid_n) = cid_resources(&dn);
    let (fn_w, cid_w) = cid_resources(&dw);
    let desc_n = font_entry(&dn, &cid_n, "FontDescriptor");
    let desc_w = font_entry(&dw, &cid_w, "FontDescriptor");

    // Embedded SFNT bytes are identical, free of DSIG/hdmx/LTSH/VDMX, and summaries match survivors only.
    let sfnt_n = font_entry(&dn, &desc_n, "FontFile2").decode_stream_data().unwrap();
    let sfnt_w = font_entry(&dw, &desc_w, "FontFile2").decode_stream_data().unwrap();
    assert_eq!(sfnt_n, sfnt_w);
    let face = ttf_parser::Face::parse(&sfnt_n, 0).unwrap();
    let raw = face.raw_face();
    for dropped in [b"DSIG", b"hdmx", b"LTSH", b"VDMX"] {
        assert!(raw.table(ttf_parser::Tag::from_bytes(dropped)).is_none(), "table {:?} survived", std::str::from_utf8(dropped));
    }
    let head = raw.table(ttf_parser::Tag::from_bytes(b"head")).unwrap();
    assert_eq!(i16::from_be_bytes([head[36], head[37]]), 0);
    assert_eq!(i16::from_be_bytes([head[38], head[39]]), 0);
    assert_eq!(i16::from_be_bytes([head[40], head[41]]), 600);
    assert_eq!(i16::from_be_bytes([head[42], head[43]]), 500);
    // Verify head.checkSumAdjustment over whole SFNT file.
    let mut sum = 0u32;
    for chunk in sfnt_n.chunks(4) {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(word));
    }
    assert_eq!(sum, 0xB1B0_AFBA);

    let hhea = raw.table(ttf_parser::Tag::from_bytes(b"hhea")).unwrap();
    assert_eq!(u16::from_be_bytes([hhea[10], hhea[11]]), 600);
    assert_eq!(i16::from_be_bytes([hhea[12], hhea[13]]), 0);
    assert_eq!(i16::from_be_bytes([hhea[14], hhea[15]]), 0);
    assert_eq!(i16::from_be_bytes([hhea[16], hhea[17]]), 600);

    let os2 = raw.table(ttf_parser::Tag::from_bytes(b"OS/2")).unwrap();
    assert_eq!(i16::from_be_bytes([os2[2], os2[3]]), 600);
    assert_eq!(u16::from_be_bytes([os2[64], os2[65]]), b'A' as u16);
    assert_eq!(u16::from_be_bytes([os2[66], os2[67]]), b'A' as u16);

    // /FontDescriptor fields rebuilt from survivors only.
    let dd = desc_n.as_dict().unwrap();
    assert_eq!(dd["CharSet"].as_string().unwrap(), b"/A");
    let bbox: Vec<i64> = dd["FontBBox"].as_array().unwrap().iter().map(|o| o.as_integer().unwrap()).collect();
    assert_eq!(bbox, vec![0, 0, 600, 500]);
    assert_eq!(dd["AvgWidth"].as_integer(), Some(600));
    assert_eq!(dd["MaxWidth"].as_integer(), Some(600));

    // Deterministic 6-letter subset prefix replaced consistently across outer, descendant, and descriptor.
    let outer_n = fn_n.as_dict().unwrap()["BaseFont"].as_name().unwrap();
    let outer_w = fn_w.as_dict().unwrap()["BaseFont"].as_name().unwrap();
    let cid_name = cid_n.as_dict().unwrap()["BaseFont"].as_name().unwrap();
    let desc_name = dd["FontName"].as_name().unwrap();
    assert_eq!(outer_n, outer_w);
    assert!(!outer_n.starts_with("AAAAAA+") && !outer_n.starts_with("BBBBBB+"), "{outer_n}");
    assert!(outer_n.ends_with("+Synth-Identity-H"), "{outer_n}");
    let tag = &outer_n[..6];
    assert!(tag.bytes().all(|b| b.is_ascii_uppercase()));
    assert_eq!(cid_name, format!("{tag}+Synth"));
    assert_eq!(desc_name, format!("{tag}+Synth"));
    assert_eq!(desc_n, desc_w);
}

fn cff_encode_int(v: i32, out: &mut Vec<u8>) {
    match v {
        -107..=107 => out.push((v + 139) as u8),
        -32768..=32767 => {
            out.push(28);
            out.extend_from_slice(&(v as i16).to_be_bytes());
        },
        _ => {
            out.push(29);
            out.extend_from_slice(&v.to_be_bytes());
        },
    }
}

fn cff_index(items: &[&[u8]]) -> Vec<u8> {
    if items.is_empty() {
        return vec![0, 0];
    }
    let mut out = Vec::new();
    out.extend_from_slice(&(items.len() as u16).to_be_bytes());
    out.push(2); // 2-byte offsets
    let mut cur = 1u16;
    for item in items.iter().copied().chain([&[][..]]) {
        out.extend_from_slice(&cur.to_be_bytes());
        cur += item.len() as u16;
    }
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

/// Build a CFF v1 with FontBBox + trailing Private DICT + Local Subr INDEX AFTER CharStrings.
fn cff_with_trailing_private(prefix: &str, removed_width: u16, extra_segments: usize) -> Vec<u8> {
    // Local Subr 0 draws the kept rectangle (600 x 200) and returns.
    let subr0 = vec![139, 139, 21, 28, 2, 88, 139, 5, 139, 247, 92, 5, 11]; // return (11)
    let local_subrs = cff_index(&[&subr0]);
    // Kept GID 1 calls Local Subr 0 (bias for 1 subr = 107 -> operand -107 = byte 32, op 10 = callsubr).
    let kept_cs = vec![32, 10, 14];
    let mut removed_cs = vec![139, 139, 21, 28];
    removed_cs.extend_from_slice(&removed_width.to_be_bytes());
    removed_cs.extend_from_slice(&[139, 5, 139, 247, 92, 5]);
    for _ in 0..extra_segments {
        removed_cs.extend_from_slice(&[140, 139, 5]);
    }
    removed_cs.push(14);
    let cs_index = cff_index(&[&[14], &kept_cs, &removed_cs]);

    let name_bytes = format!("{prefix}+TestCFF");
    let name_index = cff_index(&[name_bytes.as_bytes()]);
    let string_index = cff_index(&[]);
    let gsubr_index = cff_index(&[]);

    // Private DICT: defaultWidthX=0, Subrs=<rel_offset> (points right after Private DICT).
    // Encode with 2-byte offset placeholder so we know exact size = 5 bytes: [28, hi, lo, 19] -> 4 bytes.
    let priv_size = 4i32;
    let mut priv_dict = Vec::new();
    priv_dict.push(28);
    priv_dict.extend_from_slice(&(priv_size as i16).to_be_bytes());
    priv_dict.push(19); // Subrs

    // Build Top DICT with fixed 5-byte offsets for CharStrings (17) and Private (18), plus FontBBox (5).
    let build_top = |cs_off: i32, priv_off: i32| {
        let mut d = Vec::new();
        for v in [0, 0, removed_width.max(600) as i32, 800] {
            cff_encode_int(v, &mut d);
        }
        d.push(5); // FontBBox
        d.push(29);
        d.extend_from_slice(&cs_off.to_be_bytes());
        d.push(17); // CharStrings
        cff_encode_int(priv_size, &mut d);
        d.push(29);
        d.extend_from_slice(&priv_off.to_be_bytes());
        d.push(18); // Private
        d
    };
    let dummy_top = cff_index(&[&build_top(0, 0)]);
    let cs_off = (4 + name_index.len() + dummy_top.len() + string_index.len() + gsubr_index.len()) as i32;
    let priv_off = cs_off + cs_index.len() as i32;
    let top_index = cff_index(&[&build_top(cs_off, priv_off)]);

    let mut out = vec![1, 0, 4, 4];
    out.extend_from_slice(&name_index);
    out.extend_from_slice(&top_index);
    out.extend_from_slice(&string_index);
    out.extend_from_slice(&gsubr_index);
    out.extend_from_slice(&cs_index);
    out.extend_from_slice(&priv_dict);
    out.extend_from_slice(&local_subrs);
    out
}

/// Build a CID-keyed CFF v1 with trailing FDSelect, FDArray, Private DICT, and Local Subrs AFTER CharStrings.
fn cff_cid_with_trailing_fdarray(removed_width: u16, extra_segments: usize) -> Vec<u8> {
    let subr0 = vec![139, 139, 21, 28, 2, 88, 139, 5, 139, 247, 92, 5, 11];
    let local_subrs = cff_index(&[&subr0]);
    let kept_cs = vec![32, 10, 14];
    let mut removed_cs = vec![139, 139, 21, 28];
    removed_cs.extend_from_slice(&removed_width.to_be_bytes());
    removed_cs.extend_from_slice(&[139, 5, 139, 247, 92, 5]);
    for _ in 0..extra_segments {
        removed_cs.extend_from_slice(&[140, 139, 5]);
    }
    removed_cs.push(14);
    let cs_index = cff_index(&[&[14], &kept_cs, &removed_cs]);

    let name_index = cff_index(&[b"CIDTest"]);
    let string_index = cff_index(&[b"Adobe", b"Identity"]); // SID 391, 392
    let gsubr_index = cff_index(&[]);
    let charset = vec![0u8, 0, 1, 0, 2]; // Format 0: GID 1 -> CID 1, GID 2 -> CID 2
    let fdselect = vec![0u8, 0, 0, 0]; // Format 0: all 3 GIDs -> FD 0

    let priv_size = 4i32;
    let mut priv_dict = vec![28];
    priv_dict.extend_from_slice(&(priv_size as i16).to_be_bytes());
    priv_dict.push(19);

    let build_fd = |priv_off: i32| {
        let mut d = Vec::new();
        cff_encode_int(priv_size, &mut d);
        d.push(29);
        d.extend_from_slice(&priv_off.to_be_bytes());
        d.push(18);
        d
    };
    let dummy_fdarray = cff_index(&[&build_fd(0)]);

    let build_top = |charset_off: i32, cs_off: i32, fdselect_off: i32, fdarray_off: i32| {
        let mut d = Vec::new();
        // ROS: SID 391, SID 392, Supplement 0 -> op 12 30
        cff_encode_int(391, &mut d);
        cff_encode_int(392, &mut d);
        cff_encode_int(0, &mut d);
        d.extend_from_slice(&[12, 30]);
        for (val, op) in [(charset_off, 15u16), (cs_off, 17u16), (fdselect_off, 0x0C25u16), (fdarray_off, 0x0C24u16)] {
            d.push(29);
            d.extend_from_slice(&val.to_be_bytes());
            if op >= 0x0C00 {
                d.push(12);
                d.push((op & 0xFF) as u8);
            } else {
                d.push(op as u8);
            }
        }
        d
    };
    let dummy_top = cff_index(&[&build_top(0, 0, 0, 0)]);
    let charset_off = (4 + name_index.len() + dummy_top.len() + string_index.len() + gsubr_index.len()) as i32;
    let cs_off = charset_off + charset.len() as i32;
    let fdselect_off = cs_off + cs_index.len() as i32;
    let fdarray_off = fdselect_off + fdselect.len() as i32;
    let priv_off = fdarray_off + dummy_fdarray.len() as i32;
    let top_index = cff_index(&[&build_top(charset_off, cs_off, fdselect_off, fdarray_off)]);
    let fdarray = cff_index(&[&build_fd(priv_off)]);

    let mut out = vec![1, 0, 4, 4];
    out.extend_from_slice(&name_index);
    out.extend_from_slice(&top_index);
    out.extend_from_slice(&string_index);
    out.extend_from_slice(&gsubr_index);
    out.extend_from_slice(&charset);
    out.extend_from_slice(&cs_index);
    out.extend_from_slice(&fdselect);
    out.extend_from_slice(&fdarray);
    out.extend_from_slice(&priv_dict);
    out.extend_from_slice(&local_subrs);
    out
}

#[test]
fn test_cff_relocates_trailing_private_and_subrs_and_recomputes_font_bbox() {
    let orig_a = cff_with_trailing_private("AAAAAA", 200, 1);
    let orig_b = cff_with_trailing_private("BBBBBB", 950, 12);
    assert!(orig_b.len() > orig_a.len() + 20);
    let (out_a, rep_a) = remove_with_report(subset_cid_font('i', 200, &orig_a, true), 1..5);
    let (out_b, rep_b) = remove_with_report(subset_cid_font('W', 950, &orig_b, true), 1..5);
    assert!(rep_a.flags.is_empty() && rep_b.flags.is_empty(), "{rep_a:?} {rep_b:?}");

    let extract_cff = |bytes| {
        let doc = pdf_oxide::PdfDocument::from_bytes(bytes).unwrap();
        let (_, desc_font) = cid_resources(&doc);
        let fd = font_entry(&doc, &desc_font, "FontDescriptor");
        (
            font_entry(&doc, &fd, "FontFile3").decode_stream_data().unwrap(),
            fd.as_dict().unwrap()["FontBBox"].clone(),
        )
    };
    let (cff_a, bbox_a) = extract_cff(out_a);
    let (cff_b, bbox_b) = extract_cff(out_b);
    assert_eq!(cff_a, cff_b, "trailing Private+Subrs relocation must eliminate original length");
    assert!(cff_a.len() < orig_a.len(), "expected shrinkage without padding: {} vs {}", cff_a.len(), orig_a.len());
    assert!(find(&cff_a, b"AAAAAA+").is_none() && find(&cff_a, b"BBBBBB+").is_none());
    assert_eq!(bbox_a, bbox_b);
    let bbox_vals: Vec<i64> = bbox_a.as_array().unwrap().iter().map(|o| o.as_integer().unwrap()).collect();
    assert_eq!(bbox_vals, vec![0, 0, 600, 200]);
    let parsed = ttf_parser::cff::Table::parse(&cff_a).unwrap();
    assert!(parsed.outline(ttf_parser::GlyphId(1), &mut DummyPen).is_ok());
}

struct DummyPen;
impl ttf_parser::OutlineBuilder for DummyPen {
    fn move_to(&mut self, _: f32, _: f32) {}
    fn line_to(&mut self, _: f32, _: f32) {}
    fn quad_to(&mut self, _: f32, _: f32, _: f32, _: f32) {}
    fn curve_to(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32) {}
    fn close(&mut self) {}
}

#[test]
fn test_cff_cid_relocates_trailing_fdarray_fdselect_and_private() {
    let orig_a = cff_cid_with_trailing_fdarray(200, 1);
    let orig_b = cff_cid_with_trailing_fdarray(900, 10);
    let (out_a, rep_a) = remove_with_report(subset_cid_font('i', 200, &orig_a, true), 1..5);
    let (out_b, rep_b) = remove_with_report(subset_cid_font('W', 900, &orig_b, true), 1..5);
    assert!(rep_a.flags.is_empty() && rep_b.flags.is_empty(), "{rep_a:?} {rep_b:?}");
    let extract = |bytes| {
        let doc = pdf_oxide::PdfDocument::from_bytes(bytes).unwrap();
        let (_, desc_font) = cid_resources(&doc);
        let fd = font_entry(&doc, &desc_font, "FontDescriptor");
        font_entry(&doc, &fd, "FontFile3").decode_stream_data().unwrap()
    };
    let cff_a = extract(out_a);
    let cff_b = extract(out_b);
    assert_eq!(cff_a, cff_b);
    assert!(cff_a.len() < orig_a.len());
    let parsed = ttf_parser::cff::Table::parse(&cff_a).unwrap();
    assert!(parsed.outline(ttf_parser::GlyphId(1), &mut DummyPen).is_ok());
}

#[test]
fn test_cff_unrelocatable_is_flagged_instead_of_padding() {
    // Inject SyntheticBase (12 20) into Top DICT so CFF relocation refuses cleanly and flags the font.
    let orig = tiny_cff(200);
    // Append SyntheticBase (0 12 20) to tiny_cff's Top DICT (length 2 -> 5, shifting CharStrings 21 -> 24).
    let mut top = vec![139, 12, 20, 163, 17]; // 0 SyntheticBase, 24 CharStrings
    let mut flagged = vec![1, 0, 4, 4, 0, 1, 1, 1, 2, b'F', 0, 1, 1, 1, 1 + top.len() as u8];
    flagged.append(&mut top);
    flagged.extend_from_slice(&orig[17..]);
    let (out, report) = remove_with_report(subset_cid_font('i', 200, &flagged, true), 1..5);
    assert_eq!(report.flags.len(), 1, "{report:?}");
    let doc = pdf_oxide::PdfDocument::from_bytes(out).unwrap();
    let (_, desc) = cid_resources(&doc);
    let fd = font_entry(&doc, &desc, "FontDescriptor");
    assert_eq!(font_entry(&doc, &fd, "FontFile3").decode_stream_data().unwrap(), flagged);
}

#[test]
fn test_tiling_pattern_text_is_extracted_and_removed_with_cow() {
    let pat_dict = format!(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 120 40] /XStep 120 /YStep 40 /Resources {HELVETICA}"
    );
    let pat = stream(&pat_dict, b"BT /F1 10 Tf 5 10 Td (Secret Kept) Tj ET");
    // Single use: rewrites pattern in place.
    let single = pdf(
        "<< /Pattern << /P1 5 0 R >> >>",
        b"/Pattern cs /P1 scn 0 0 120 40 re f",
        &[pat.clone()],
    );
    let (_, after, output) = remove(single, 0..7);
    assert_eq!(text(&after), "Kept");
    assert!(!leaks(&output, b"Secret"));

    // Shared pattern used twice: removing only the first invocation copies on write.
    let shared = pdf(
        "<< /Pattern << /P1 5 0 R >> >>",
        b"/Pattern cs /P1 scn 0 0 120 40 re f /P1 scn 0 50 120 40 re f",
        &[pat],
    );
    let (before, after_one, out_one) = remove(shared.clone(), 0..7);
    assert_eq!(before.len(), 22);
    assert_eq!(text(&after_one), "KeptSecret Kept");
    assert!(leaks(&out_one, b"Secret"));
    // Removing from both rewrites in place.
    let doc = MayaDocument::from_bytes(shared).unwrap();
    let gs = doc.page_glyphs(0).unwrap();
    let ids: Vec<_> = gs[0..7].iter().chain(&gs[11..18]).map(|g| g.id.clone()).collect();
    let out_both = doc.remove_glyphs(&BTreeMap::from([(0, ids)])).unwrap();
    assert!(!leaks(&out_both, b"Secret"));
    let after_both = MayaDocument::from_bytes(out_both).unwrap().page_glyphs(0).unwrap();
    assert_eq!(text(&after_both), "KeptKept");
}

#[test]
fn test_soft_mask_group_text_is_extracted_and_removed_with_cow() {
    let group = stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 200 50] /Group << /S /Transparency /CS /DeviceGray >> /Resources {HELVETICA}"),
        b"BT /F1 12 Tf 10 10 Td (Secret Kept) Tj ET",
    );
    let gs = b"<< /Type /ExtGState /SMask << /Type /Mask /S /Luminosity /G 5 0 R >> >>".to_vec();
    let single = pdf("<< /ExtGState << /GS1 6 0 R >> >>", b"q /GS1 gs 0 0 200 50 re f Q", &[group.clone(), gs.clone()]);
    let (_, after, output) = remove(single, 0..7);
    assert_eq!(text(&after), "Kept");
    assert!(!leaks(&output, b"Secret"));

    // Shared soft-mask group used twice: copy-on-write on partial removal.
    let shared = pdf(
        "<< /ExtGState << /GS1 6 0 R >> >>",
        b"q /GS1 gs 0 0 200 50 re f Q q 1 0 0 1 0 100 cm /GS1 gs 0 0 200 50 re f Q",
        &[group, gs],
    );
    let (before, after_one, out_one) = remove(shared.clone(), 0..7);
    assert_eq!(before.len(), 22);
    assert_eq!(text(&after_one), "KeptSecret Kept");
    assert!(leaks(&out_one, b"Secret"));
    let doc = MayaDocument::from_bytes(shared).unwrap();
    let gs_glyphs = doc.page_glyphs(0).unwrap();
    let ids: Vec<_> = gs_glyphs[0..7].iter().chain(&gs_glyphs[11..18]).map(|g| g.id.clone()).collect();
    let out_both = doc.remove_glyphs(&BTreeMap::from([(0, ids)])).unwrap();
    assert!(!leaks(&out_both, b"Secret"));
}

#[test]
fn test_type3_charprocs_text_is_extracted_and_removed_with_cow() {
    let charproc = stream("", b"600 0 d0 BT /F1 400 Tf 0 0 Td (Secret Kept) Tj ET");
    let t3_font = format!(
        "<< /Type /Font /Subtype /Type3 /Name /T3 /FontBBox [0 0 1000 1000] /FontMatrix [.001 0 0 .001 0 0] /FirstChar 65 /LastChar 65 /Widths [600] /CharProcs << /A 6 0 R >> /Encoding << /Type /Encoding /Differences [65 /A] >> /Resources {HELVETICA} >>"
    );
    // Single use of Type 3 glyph A: outer 'A' (index 0) + inner "Secret Kept" (indices 1..12).
    let single = pdf(
        "<< /Font << /T3 5 0 R >> >>",
        b"BT /T3 20 Tf 72 700 Td (A) Tj ET",
        &[t3_font.clone().into_bytes(), charproc.clone()],
    );
    let (before, after, output) = remove(single, 1..8);
    assert_eq!(text(&before), "ASecret Kept");
    assert_eq!(text(&after), "AKept");
    assert!(!leaks(&output, b"Secret"));

    // Shared CharProc drawn twice via (AA) Tj: removing inner Secret from only the first A copies on write.
    let shared = pdf(
        "<< /Font << /T3 5 0 R >> >>",
        b"BT /T3 20 Tf 72 700 Td (AA) Tj ET",
        &[t3_font.into_bytes(), charproc],
    );
    let (before, after_one, out_one) = remove(shared.clone(), 1..8);
    assert_eq!(text(&before), "ASecret KeptASecret Kept");
    assert_eq!(text(&after_one), "AKeptASecret Kept");
    assert!(leaks(&out_one, b"Secret"));
    // Removing inner Secret from both A's rewrites CharProc in place.
    let doc = MayaDocument::from_bytes(shared).unwrap();
    let gs = doc.page_glyphs(0).unwrap();
    let ids: Vec<_> = gs[1..8].iter().chain(&gs[13..20]).map(|g| g.id.clone()).collect();
    let out_both = doc.remove_glyphs(&BTreeMap::from([(0, ids)])).unwrap();
    assert!(!leaks(&out_both, b"Secret"));
    let after_both = MayaDocument::from_bytes(out_both).unwrap().page_glyphs(0).unwrap();
    assert_eq!(text(&after_both), "AKeptAKept");
}

#[test]
fn test_annotation_ap_text_is_extracted_and_removed_with_cow() {
    let ap_stream = stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 120 20] /Resources {HELVETICA}"),
        b"BT /F1 10 Tf 5 5 Td (Secret Kept) Tj ET",
    );
    let annot1 = b"<< /Type /Annot /Subtype /FreeText /Rect [100 500 220 520] /AP << /N 5 0 R >> >>".to_vec();
    let annot2 = b"<< /Type /Annot /Subtype /FreeText /Rect [100 450 220 470] /AP << /N 5 0 R >> >>".to_vec();

    // Single annotation: in-place removal and §12.5.5 coordinate mapping into /Rect.
    let single = pdf(&format!("{HELVETICA} /Annots [6 0 R]"), b"", &[ap_stream.clone(), annot1.clone()]);
    let (before, after, output) = remove(single, 0..7);
    assert_eq!(text(&before), "Secret Kept");
    assert!((before[0].origin.x - 105.0).abs() < 0.05 && (before[0].origin.y - (800.0 - 505.0)).abs() < 0.05);
    assert_eq!(text(&after), "Kept");
    assert!(!leaks(&output, b"Secret"));

    // Two annotations sharing /AP /N: copy-on-write when only the first loses glyphs.
    let shared = pdf(&format!("{HELVETICA} /Annots [6 0 R 7 0 R]"), b"", &[ap_stream, annot1, annot2]);
    let (before, after_one, out_one) = remove(shared.clone(), 0..7);
    assert_eq!(before.len(), 22);
    assert_eq!(text(&after_one), "KeptSecret Kept");
    assert!(leaks(&out_one, b"Secret"));
    // Removing from both annotations rewrites the shared /AP stream in place.
    let doc = MayaDocument::from_bytes(shared).unwrap();
    let gs = doc.page_glyphs(0).unwrap();
    let ids: Vec<_> = gs[0..7].iter().chain(&gs[11..18]).map(|g| g.id.clone()).collect();
    let out_both = doc.remove_glyphs(&BTreeMap::from([(0, ids)])).unwrap();
    assert!(!leaks(&out_both, b"Secret"));
    let after_both = MayaDocument::from_bytes(out_both).unwrap().page_glyphs(0).unwrap();
    assert_eq!(text(&after_both), "KeptKept");
}

fn named_type1c(secret_name: &str, secret_height: u16) -> Vec<u8> {
    let [high, low] = secret_height.to_be_bytes();
    let secret_subr = vec![139, 139, 21, 28, 3, 0xE7, 139, 5, 139, 28, high, low, 5, 11];
    let kept = vec![139, 139, 21, 28, 2, 88, 139, 5, 139, 247, 92, 5, 14];
    let charstrings = cff_index(&[&[14], &kept, &[32, 29, 14]]);
    let name = cff_index(&[b"ABCDEF+Synth"]);
    let strings = cff_index(&[secret_name.as_bytes()]);
    let gsubrs = cff_index(&[&secret_subr]);
    let charset = [0u8, 0, 34, 0x01, 0x87];
    let encoding = [0u8, 2, b'A', b'J'];
    let top = |charset_at: i32, encoding_at: i32, charstrings_at: i32, private_at: i32| {
        let mut d = Vec::new();
        for (value, op) in [(charset_at, 15u8), (encoding_at, 16), (charstrings_at, 17)] {
            d.push(29);
            d.extend_from_slice(&value.to_be_bytes());
            d.push(op);
        }
        d.extend_from_slice(&[139, 29]);
        d.extend_from_slice(&private_at.to_be_bytes());
        d.push(18);
        d
    };
    let top_len = cff_index(&[&top(0, 0, 0, 0)]).len();
    let charset_at = 4 + name.len() + top_len + strings.len() + gsubrs.len();
    let encoding_at = charset_at + charset.len();
    let charstrings_at = encoding_at + encoding.len();
    let private_at = charstrings_at + charstrings.len();
    let mut out = vec![1, 0, 4, 2];
    out.extend(name);
    out.extend(cff_index(&[&top(charset_at as i32, encoding_at as i32, charstrings_at as i32, private_at as i32)]));
    out.extend(strings);
    out.extend(gsubrs);
    out.extend(charset);
    out.extend(encoding);
    out.extend(charstrings);
    out
}

fn simple_type1c(program: &[u8]) -> Vec<u8> {
    pdf("<< /Font << /F1 5 0 R >> >>", b"BT /F1 12 Tf 72 700 Td (AAJJ) Tj ET", &[
        b"<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Synth /FirstChar 65 /LastChar 74 /Widths [600 0 0 0 0 0 0 0 0 600] /FontDescriptor 6 0 R >>".to_vec(),
        b"<< /Type /FontDescriptor /FontName /ABCDEF+Synth /Flags 4 /FontBBox [0 0 1000 1000] /Ascent 800 /Descent -200 /CapHeight 700 /ItalicAngle 0 /StemV 80 /FontFile3 7 0 R >>".to_vec(),
        stream("/Subtype /Type1C", program),
    ])
}

#[test]
fn test_cff_names_encoding_and_subroutines_of_removed_glyphs_are_gone() {
    let program = |bytes| {
        let doc = pdf_oxide::PdfDocument::from_bytes(bytes).unwrap();
        let descriptor = font_entry(&doc, &object(&doc, 5), "FontDescriptor");
        font_entry(&doc, &descriptor, "FontFile3").decode_stream_data().unwrap()
    };
    let redact = |name: &str, height: u16| {
        let original = named_type1c(name, height);
        let (out, report) = remove_with_report(simple_type1c(&original), 2..4);
        assert!(report.flags.is_empty(), "{report:?}");
        (original, program(out))
    };
    let (original, short) = redact("Jsecret", 500);
    let (_, long) = redact("Jlongersecretname", 900);
    assert_eq!(short, long);
    assert!(find(&short, b"secret").is_none());
    assert!(find(&short, &[28, 3, 0xE7]).is_none());
    let (before, after) = (ttf_parser::cff::Table::parse(&original).unwrap(), ttf_parser::cff::Table::parse(&short).unwrap());
    assert_eq!(after.number_of_glyphs(), 2);
    assert_eq!(after.glyph_name(ttf_parser::GlyphId(1)), Some("A"));
    assert_eq!(
        before.outline(ttf_parser::GlyphId(1), &mut DummyPen).unwrap(),
        after.outline(ttf_parser::GlyphId(1), &mut DummyPen).unwrap()
    );
    assert!(find(&short, &[0, 1, b'A']).is_some() && find(&short, &[0, 2, b'A', b'J']).is_none());
}
