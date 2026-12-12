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
    let source = pdf(HELVETICA, b"/Span << /ActualText (Secret) /MCID 3 >> BDC BT /F1 12 Tf 100 700 Td (Secret) Tj ET EMC BT /F1 12 Tf 100 600 Td (Kept) Tj ET", &[]);
    let (_, after, output) = remove(source, 0..6);
    assert_eq!(text(&after), "Kept");
    assert!(!leaks(&output, b"Secret"));
    assert!(leaks(&output, b"/MCID 3"));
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
    let (_, after, output) = remove(source, 0..6);
    assert!(after.is_empty());
    assert!(leaks(&output, b"Secret"), "the annotation still draws the original Form");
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
