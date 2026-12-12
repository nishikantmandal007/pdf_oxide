#[path = "common/maya.rs"]
mod fixture;

use std::io::Write;

use pdf_oxide::content::{Operator, TextElement};
use pdf_oxide::maya::MayaDocument;
use pdf_oxide::object::ObjectRef;

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = format!("<< /Length {} {dict} >>\nstream\n", data.len()).into_bytes();
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(b"\nendstream");
    bytes
}

fn page(contents: &[u8], inherited_resources: &str, objects: &[Vec<u8>]) -> MayaDocument {
    let mut leaf = b"<< /Type /Page /Parent 2 0 R ".to_vec();
    if !contents.is_empty() {
        leaf.extend_from_slice(b"/Contents ");
        leaf.extend_from_slice(contents);
    }
    leaf.extend_from_slice(b" >>");
    let mut all = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [0 0 120 200] /Resources {inherited_resources} >>").into_bytes(),
        leaf,
    ];
    all.extend_from_slice(objects);
    MayaDocument::from_bytes(fixture::pdf(&all)).unwrap()
}

fn simple(content: &[u8]) -> MayaDocument {
    page(b"4 0 R", "<<>>", &[stream("", content)])
}

fn flate(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn rejects(doc: &MayaDocument, message: &str) {
    let err = doc.page_content_report(0).unwrap_err().to_string();
    assert!(err.contains(message), "expected {message:?} in {err}");
}

#[test]
fn test_contents_array_and_indirect_array_preserve_exact_offsets() {
    let first = b"q\nBT /F1 12 Tf\n[";
    let second = b"(A\\(b\\)) -20 <4 30>] TJ\nET\nQ\x00% trailing comment";
    let objects = [
        stream("", first),
        stream("/Filter /FlateDecode", &flate(second)),
        b"[4 0 R 5 0 R]".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    for contents in [b"[4 0 R 5 0 R]".as_slice(), b"6 0 R"] {
        let doc = page(contents, "<< /Font << /F1 7 0 R >> >>", &objects);
        let page = doc.page_content(0).unwrap();
        let logical = &page.stream;
        assert_eq!(logical.bytes, [first.as_slice(), b"\n", second].concat());
        let start = first.len() + 1;
        assert_eq!(logical.parts[0].object, Some(ObjectRef::new(4, 0)));
        assert_eq!(logical.parts[0].range, 0..first.len());
        assert_eq!(logical.parts[1].range, start..start + second.len());
        let tj = &logical.operators[3];
        assert_eq!(tj.range, first.len() - 1..start + 23);
        assert_eq!(&logical.bytes[tj.range.clone()], b"[\n(A\\(b\\)) -20 <4 30>] TJ");
        assert_eq!(tj.strings, [start..start + 8, start + 13..start + 19]);
        assert_eq!(&logical.bytes[tj.strings[0].clone()], b"(A\\(b\\))");
        assert_eq!(&logical.bytes[tj.strings[1].clone()], b"<4 30>");
        match &tj.operator {
            Operator::TJ { array } => {
                assert!(matches!(&array[0], TextElement::String(s) if s == b"A(b)"));
                assert!(matches!(&array[1], TextElement::Offset(n) if *n == -20.));
                assert!(matches!(&array[2], TextElement::String(s) if s == b"C\0"));
            },
            other => panic!("expected TJ, got {other:?}"),
        }
        assert_eq!(page.report.operator_count, 6);
        assert_eq!(page.report.bytes, first.len() + 1 + second.len());
        assert_eq!(page.report.bytes_consumed, logical.bytes.len());
        assert!(page.report.coverage_ok());
    }
}

#[test]
fn test_blank_page_and_direct_contents_stream() {
    let blank = page(b"", "<<>>", &[]).page_content_report(0).unwrap();
    assert_eq!(blank.operator_count, 0);
    assert_eq!(blank.bytes, 0);
    assert!(blank.coverage_ok());
    let direct = stream("", b"\nq Q\n");
    let result = page(&direct, "<<>>", &[]).page_content(0).unwrap();
    assert_eq!(result.stream.parts[0].object, None);
    assert_eq!(result.stream.bytes, b"\nq Q\n");
    assert!(result.report.coverage_ok());
}

#[test]
fn test_invalid_flate_fails_even_when_the_prefix_decodes() {
    let valid = flate(b"q Q\n");
    let mut checksum = valid.clone();
    *checksum.last_mut().unwrap() ^= 1;
    for broken in [valid[..valid.len() - 2].to_vec(), checksum, b"garbage".to_vec()] {
        let doc = page(b"[4 0 R 5 0 R]", "<<>>", &[
            stream("", b"q Q\n"),
            stream("/Filter /FlateDecode", &broken),
        ]);
        rejects(&doc, "Flate stream");
    }
    let doc = page(b"[4 0 R 5 0 R]", "<<>>", &[stream("", b"q Q\n"), b"<<>>".to_vec()]);
    rejects(&doc, "expected a PDF content stream");
}

#[test]
fn test_indirect_length_frames_data_and_rejects_truncated_declarations() {
    let content = b"BT (endobj and endstream) Tj ET";
    let length = content.len().to_string().into_bytes();
    let mut raw = b"<< /Length 5 0 R >>\nstream\n".to_vec();
    raw.extend_from_slice(content);
    raw.extend_from_slice(b"\nendstream");
    let doc = page(b"4 0 R", "<<>>", &[raw, length]);
    let result = doc.page_content(0).unwrap();
    assert_eq!(result.stream.bytes, content);
    assert!(result.report.coverage_ok());

    let doc = page(b"4 0 R", "<<>>", &[
        b"<< /Length 3 >>\nstream\nq Q\n0 garbage\nendstream".to_vec(),
    ]);
    rejects(&doc, "invalid stream or object source");
    rejects(&page(b"99 0 R", "<<>>", &[]), "Object not found");
}

#[test]
fn test_malformed_operator_bytes_and_unbalanced_state_fail() {
    for (content, message) in [
        (b"q @ Q".as_slice(), "invalid"),
        (b"q Q\x0b", "invalid"),
        (b"q Q 42", "truncated operand list"),
        (b"q 1 Q", "invalid operands"),
        (b"BT () Tj [<> true] TJ ET", "invalid operands"),
        (b"BT <1XY0> Tj ET", "invalid hexadecimal string"),
        (b"BT (unclosed", "truncated operand"),
        (b"BT [(hello) 2", "truncated operand"),
        (b"/Span << /K (text) BDC", "closing delimiter"),
        (b"q Q Q", "unbalanced Q"),
        (b"q\n", "unbalanced q/Q"),
        (b"BT BT ET ET", "unbalanced BT"),
        (b"BT", "unbalanced q/Q"),
        (b"BX Unknown EX", "unsupported operator"),
        (b"(misplaced) Tj", "outside BT/ET"),
    ] {
        rejects(&simple(content), message);
    }
}

#[test]
fn test_operator_cap_is_an_error() {
    let content = b"n ".repeat(1_000_000);
    rejects(&simple(&content), "operator cap reached");
}

#[test]
fn test_inline_image_ranges_include_binary_whitespace_and_internal_ei() {
    let mut content = b"% lead\nq BI /W 7 /H 1 /CS /Gray /BPC 8 ID ".to_vec();
    let samples = b"\n EI \0\r";
    let start = content.len();
    content.extend_from_slice(samples);
    content.extend_from_slice(b"\r\nEI Q\n");
    let doc = page(b"4 0 R", "<< /ColorSpace << /Gray /DeviceGray >> >>", &[stream("", &content)]);
    let result = doc.page_content(0).unwrap();
    let op = &result.stream.operators[1];
    let ranges = op.inline_image.as_ref().unwrap();
    assert_eq!(ranges.bi, 9..11);
    assert_eq!(ranges.id, start - 3..start - 1);
    assert_eq!(ranges.data, start..start + 7);
    assert_eq!(ranges.ei, start + 9..start + 11);
    assert_eq!(op.range, 9..start + 11);
    assert_eq!(&content[ranges.data.clone()], samples);
    assert!(matches!(&op.operator, Operator::InlineImage { data, .. } if data == samples));
    assert_eq!(result.report.operator_count, 3);
    assert_eq!(result.report.bytes_consumed, content.len());
}

#[test]
fn test_inline_flate_uses_zlib_boundary_instead_of_the_first_ei_spelling() {
    let encoded = flate(b" EI ");
    assert!(encoded.windows(4).any(|w| w == b" EI "));
    let mut content = b"BI /W 4 /H 1 /CS /G /BPC 8 /F /Fl ID ".to_vec();
    let start = content.len();
    content.extend_from_slice(&encoded);
    content.extend_from_slice(b" EI");
    let doc = simple(&content);
    let result = doc.page_content(0).unwrap();
    let op = &result.stream.operators[0];
    assert_eq!(op.inline_image.as_ref().unwrap().data, start..start + encoded.len());
    assert_eq!(op.range, 0..content.len());

    rejects(&simple(b"BI /W 5 /H 1 /CS /G /BPC 8 ID 123 EI"), "missing inline image EI");
}

#[test]
fn test_unresolved_resources_do_not_count_as_coverage() {
    for (content, category) in [
        (b"/Missing Do".as_slice(), "XObject"),
        (b"BT /Missing 9 Tf ET", "Font"),
        (b"/Missing gs", "ExtGState"),
        (b"/Missing sh", "Shading"),
        (b"BI /W 1 /H 1 /CS /Missing /BPC 8 ID x EI", "ColorSpace"),
    ] {
        rejects(&simple(content), &format!("unresolved /{category} resource /Missing"));
    }
    let doc = page(b"4 0 R", "<< /Font << /Missing 5 0 R >> >>", &[stream("", b"BT /Missing 9 Tf ET"), b"null".to_vec()]);
    rejects(&doc, "invalid /Font resource");
}

#[test]
fn test_form_invocations_are_traversed_in_their_own_resource_scope() {
    let form_data = b"BT /F1 9 Tf (text) Tj ET";
    let objects = [
        stream("", b"q /Fm Do /Fm Do Q"),
        stream("/Subtype /Form /Resources << /Font << /F1 6 0 R >> >>", form_data),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    let doc = page(b"4 0 R", "<< /XObject << /Fm 5 0 R >> >>", &objects);
    let result = doc.page_content(0).unwrap();
    assert_eq!(result.report.operator_count, 12);
    assert_eq!(result.report.bytes, 17 + 2 * form_data.len());
    assert!(result.report.coverage_ok());
    let forms = result.stream.forms;
    assert_eq!(forms.len(), 2);
    assert_eq!(forms[0].operator_index, 1);
    assert_eq!(forms[1].operator_index, 2);
    assert_eq!(forms[1].stream.parts[0].object, Some(ObjectRef::new(5, 0)));
    assert_eq!(forms[1].stream.bytes, form_data);

    let doc = page(b"4 0 R", "<< /XObject << /Fm 5 0 R >> /Font << /F1 6 0 R >> >>", &[
        stream("", b"/Fm Do"),
        stream("/Subtype /Form /Resources <<>>", form_data),
        objects[2].clone(),
    ]);
    rejects(&doc, "unresolved /Font");
}

#[test]
fn test_form_cycle_and_depth_limit_fail() {
    let doc = page(b"4 0 R", "<< /XObject << /Fm 5 0 R >> >>", &[
        stream("", b"/Fm Do"),
        stream("/Subtype /Form", b"/Fm Do"),
    ]);
    rejects(&doc, "Form cycle");

    let mut objects = vec![stream("", b"/Next Do")];
    for next in 6..=37 {
        let dict = format!("/Subtype /Form /Resources << /XObject << /Next {next} 0 R >> >>");
        objects.push(stream(&dict, b"/Next Do"));
    }
    objects.push(stream("/Subtype /Form", b"q Q"));
    let doc = page(b"4 0 R", "<< /XObject << /Next 5 0 R >> >>", &objects);
    rejects(&doc, "Form depth limit");
}
