#[path = "common/maya.rs"]
mod fixture;

use std::io::Read;

use pdf_oxide::maya::MayaDocument;
use pdf_oxide::object::ObjectRef;
use pdf_oxide::optional_content::decode_pdf_text_string;
use pdf_oxide::PdfDocument;

const PAGE_TEXT: &[u8] = b"BT /F1 12 Tf 10 20 Td (Page text) Tj ET";
const FONT: &str = "/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = format!("<< /Length {} {dict} >>\nstream\n", data.len()).into_bytes();
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(b"\nendstream");
    bytes
}

fn pdf(catalog: &str, page: &str, extra: &[Vec<u8>]) -> Vec<u8> {
    let page = if page.contains("/Resources") {
        page.to_owned()
    } else {
        format!("{page} /Resources << {FONT} >>")
    };
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {catalog} >>").into_bytes(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [0 0 600 800] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R {page} >>").into_bytes(),
        stream("", PAGE_TEXT),
    ];
    objects.extend_from_slice(extra);
    fixture::pdf(&objects)
}

fn all_bytes(pdf: &[u8]) -> Vec<u8> {
    let mut out = pdf.to_vec();
    let mut at = 0;
    while let Some(start) = find(&pdf[at..], b"stream").map(|i| at + i + 6) {
        let body = start + pdf[start..].iter().take_while(|b| **b == b'\r' || **b == b'\n').count();
        let Some(end) = find(&pdf[body..], b"endstream").map(|i| body + i) else {
            break;
        };
        let mut inflated = Vec::new();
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

fn anonymize(source: Vec<u8>, removed: &[&str], replacements: &[&str]) -> Vec<u8> {
    let out = MayaDocument::from_bytes(source)
        .unwrap()
        .anonymize_side_content(&mut |s| s.replace("Secret", "Public"))
        .unwrap();
    for secret in removed {
        assert!(!leaks(&out, secret.as_bytes()), "found {secret}");
    }
    for replacement in replacements {
        assert!(leaks(&out, replacement.as_bytes()), "missing {replacement}");
    }
    out
}

fn appearance(value: &[u8]) -> Vec<u8> {
    stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 120 20] /Resources << {FONT} >>"),
        value,
    )
}

fn normal_appearance(pdf: &PdfDocument, annotation: u32) -> Vec<u8> {
    let annotation = pdf.load_object(ObjectRef::new(annotation, 0)).unwrap();
    let ap = annotation.as_dict().unwrap()["AP"].as_dict().unwrap();
    let stream = pdf.load_object(ap["N"].as_reference().unwrap()).unwrap();
    stream.decode_stream_data().unwrap()
}

#[test]
fn test_note_text_replaced_and_replies_removed() {
    let source = pdf(
        "",
        "/Annots [5 0 R 6 0 R 7 0 R 8 0 R]",
        &[
            b"<< /Type /Annot /Subtype /Text /Rect [0 0 20 20] /Contents (SecretNote) /Subj (SecretSubject) /T (SecretAuthor) /RC (SecretRich) /AP << /N 9 0 R >> >>".to_vec(),
            b"<< /Type /Annot /Subtype /Text /Rect [0 0 20 20] /IRT 5 0 R /Popup 7 0 R /Contents (SecretReply) >>".to_vec(),
            b"<< /Type /Annot /Subtype /Popup /Rect [0 0 20 20] /Parent 6 0 R /Contents (SecretPopup) >>".to_vec(),
            b"<< /Type /Annot /Subtype /Redact /Rect [0 0 20 20] /Contents (RedactMarker) >>".to_vec(),
            appearance(b"BT /F1 12 Tf [(Secret) (Note)] TJ ET"),
        ],
    );
    let out = anonymize(
        source,
        &["SecretNote", "SecretSubject", "SecretAuthor", "SecretRich", "SecretReply", "SecretPopup", "(Secret)", "/Popup"],
        &["PublicNote", "PublicSubject", "RedactMarker"],
    );
    assert!(leaks(&out, b"/Subtype /Text"));
    let doc = PdfDocument::from_bytes(out).unwrap();
    assert!(!normal_appearance(&doc, 5).is_empty());
}

#[test]
fn test_free_text_appearance_is_replaced() {
    let source = pdf(
        "",
        "/Annots [5 0 R]",
        &[
            b"<< /Type /Annot /Subtype /FreeText /Rect [0 0 120 20] /DA (/F1 12 Tf 0 g) /Contents (SecretFreeText) /AP << /N 6 0 R >> >>".to_vec(),
            appearance(b"BT /F1 12 Tf (SecretFreeText) Tj ET"),
        ],
    );
    let out = anonymize(source, &["SecretFreeText"], &["PublicFreeText", "/Subtype /FreeText"]);
    let doc = PdfDocument::from_bytes(out).unwrap();
    assert!(find(&normal_appearance(&doc, 5), b"(PublicFreeText)").is_some());
}

#[test]
fn test_annotation_appearance_text_preserves_line_breaks() {
    for (operator, drawing) in [
        ("Td", "(Jane) Tj 0 -12 Td (Doe) Tj"),
        ("TD", "[(Ja) 0 (ne)] TJ 0 -12 TD [(D) (oe)] TJ"),
        ("T*", "12 TL (Jane) Tj T* (Doe) Tj"),
        ("Tm", "1 0 0 1 0 12 Tm (Jane) Tj 1 0 0 1 0 0 Tm (Doe) Tj"),
        ("'", "12 TL (Jane) Tj (Doe) '"),
        ("\"", "12 TL (Jane) Tj 0 0 (Doe) \""),
        ("BT", "(Jane) Tj ET BT /F1 12 Tf (Doe) Tj"),
    ] {
        let source = pdf(
            "",
            "/Annots [5 0 R 6 0 R]",
            &[
                b"<< /Subtype /FreeText /Rect [0 0 120 20] /DA (/F1 12 Tf 0 g) /AP << /N 7 0 R >> >>".to_vec(),
                b"<< /Subtype /Stamp /Name /Custom /Rect [0 0 120 20] /AP << /N 7 0 R >> >>".to_vec(),
                appearance(format!("BT /F1 12 Tf {drawing} ET").as_bytes()),
            ],
        );
        let mut matches = 0;
        let out = MayaDocument::from_bytes(source)
            .unwrap()
            .anonymize_side_content(&mut |s| {
                if s == "Jane\nDoe" {
                    matches += 1;
                    "Public".to_owned()
                } else {
                    s.to_owned()
                }
            })
            .unwrap();
        let bytes = all_bytes(&out);
        for name in ["Jane", "Doe"] {
            assert!(find(&bytes, name.as_bytes()).is_none(), "{operator} leaked {name}");
        }
        assert_eq!(matches, 2, "{operator} did not reach the callback for both annotations");
    }
}

#[test]
fn test_link_uri_and_file_specs_are_replaced() {
    let source = pdf(
        "",
        "/Annots [5 0 R 6 0 R 7 0 R]",
        &[
            b"<< /Subtype /Link /Rect [0 0 10 10] /A << /S /URI /URI (mailto:Secret@example.invalid) >> /AP << /N 9 0 R >> >>".to_vec(),
            b"<< /Subtype /Link /Rect [0 0 10 10] /A << /S /GoToR /F 8 0 R /D [0 /Fit] >> >>".to_vec(),
            b"<< /Subtype /Link /Rect [0 0 10 10] /A << /S /Launch /Win << /F (SecretApp.exe) /D (SecretDirectory) /P (SecretParameter) >> >> >>".to_vec(),
            b"<< /Type /Filespec /F (SecretFile.pdf) /UF (SecretUnicode.pdf) /Desc (SecretDescription) >>".to_vec(),
            appearance(b"BT /F1 12 Tf (SecretLinkAppearance) Tj ET"),
        ],
    );
    let out = anonymize(
        source,
        &["SecretLinkAppearance", "Secret@example.invalid", "SecretFile", "SecretUnicode", "SecretApp", "SecretDirectory", "SecretParameter", "SecretDescription"],
        &["mailto:Public@example.invalid", "PublicFile.pdf", "PublicUnicode.pdf", "PublicApp.exe", "PublicDirectory", "PublicParameter", "PublicDescription"],
    );
    assert!(!leaks(&out, b"/AP"));
}

#[test]
fn test_inherited_form_values_and_widget_appearance_are_replaced() {
    let source = pdf(
        &format!("/AcroForm << /Fields [5 0 R] /DA (/F1 12 Tf 0 g) /DR << {FONT} >> >>"),
        "/Annots [6 0 R]",
        &[
            b"<< /FT /Tx /T (FieldName) /Kids [6 0 R] /V (SecretValue) /DV (SecretDefault) /TU (SecretTooltip) >>".to_vec(),
            b"<< /Type /Annot /Subtype /Widget /Parent 5 0 R /Rect [0 0 120 20] /P 3 0 R /AP << /N 7 0 R /R 7 0 R /D 7 0 R >> >>".to_vec(),
            appearance(b"BT /F1 12 Tf (SecretValue) Tj ET"),
        ],
    );
    let out = anonymize(source, &["SecretValue", "SecretDefault", "SecretTooltip"], &["PublicValue", "PublicDefault", "PublicTooltip", "FieldName"]);
    let doc = PdfDocument::from_bytes(out).unwrap();
    assert!(find(&normal_appearance(&doc, 6), b"(PublicValue)").is_some());
}

#[test]
fn test_nested_outline_titles_are_replaced() {
    let source = pdf(
        "/Outlines 5 0 R",
        "",
        &[
            b"<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 3 >>".to_vec(),
            b"<< /Title (SecretParent) /Parent 5 0 R /First 7 0 R /Last 8 0 R /Count 2 /Dest [3 0 R /Fit] >>".to_vec(),
            b"<< /Title (SecretChild) /Parent 6 0 R /Next 8 0 R /Dest [3 0 R /Fit] >>".to_vec(),
            b"<< /Title (SecretSibling) /Parent 6 0 R /Prev 7 0 R /Dest [3 0 R /Fit] >>".to_vec(),
        ],
    );
    anonymize(source, &["SecretParent", "SecretChild", "SecretSibling"], &["PublicParent", "PublicChild", "PublicSibling"]);
}

#[test]
fn test_structure_text_is_replaced() {
    let source = pdf(
        "/StructTreeRoot 5 0 R",
        "",
        &[
            b"<< /Type /StructTreeRoot /K [6 0 R] >>".to_vec(),
            b"<< /S /P /P 5 0 R /Pg 3 0 R /K << /Type /StructElem /S /Span /P 6 0 R /ActualText (SecretActual) >> /Alt (SecretAlt) /E (SecretExpansion) /T (SecretHeading) >>".to_vec(),
        ],
    );
    anonymize(source, &["SecretActual", "SecretAlt", "SecretExpansion", "SecretHeading"], &["PublicActual", "PublicAlt", "PublicExpansion", "PublicHeading"]);
}

#[test]
fn test_document_and_page_and_form_metadata_are_removed() {
    let source = pdf(
        "/Metadata 6 0 R /AF [11 0 R] /Names << /JavaScript << /Names [(script) 10 0 R] >> /EmbeddedFiles << /Names [(SecretAttachment) 11 0 R] >> >>",
        &format!("/Metadata 6 0 R /PieceInfo << /Private (SecretPagePiece) >> /Thumb 7 0 R /AA << /O 10 0 R >> /Resources << {FONT} /XObject << /Fm 9 0 R >> >>"),
        &[
            b"<< /Title (SecretInfo) >>".to_vec(),
            stream("/Type /Metadata /Subtype /XML", b"<x:xmpmeta>SecretXmp</x:xmpmeta>"),
            stream("/Type /XObject /Subtype /Image /Width 11 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray", b"SecretThumb"),
            stream("/Type /Metadata /Subtype /XML", b"<x:xmpmeta>SecretFormXmp</x:xmpmeta>"),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Metadata 8 0 R /PieceInfo << /Private (SecretFormPiece) >> /Thumb 7 0 R", b""),
            b"<< /S /JavaScript /JS (SecretScript) >>".to_vec(),
            b"<< /Type /Filespec /F (SecretAttachment) /EF << /F 12 0 R >> >>".to_vec(),
            stream("/Type /EmbeddedFile", b"SecretEmbeddedFile"),
        ],
    );
    let mut with_info = source;
    let start = find(&with_info, b"trailer\n<<").unwrap() + b"trailer\n<<".len();
    with_info.splice(start..start, b" /Info 5 0 R".iter().copied());
    anonymize(
        with_info,
        &["SecretInfo", "SecretXmp", "SecretThumb", "SecretFormXmp", "SecretPagePiece", "SecretFormPiece", "SecretAttachment", "SecretScript", "SecretEmbeddedFile", "/Metadata", "/PieceInfo", "/Thumb"],
        &["/Subtype /Form"],
    );
}

#[test]
fn test_unicode_pdf_text_string_round_trip() {
    let source = pdf(
        "",
        "/Annots [5 0 R]",
        &[b"<< /Subtype /Text /Rect [0 0 10 10] /Contents <FEFF79D85BC6> /Subj <EFBBBFE7A798E5AF86> >>".to_vec()],
    );
    let out = MayaDocument::from_bytes(source)
        .unwrap()
        .anonymize_side_content(&mut |s| {
            assert_eq!(s, "秘密");
            "置換😀".to_owned()
        })
        .unwrap();
    assert!(!leaks(&out, b"FEFF79D85BC6"));
    assert!(!leaks(&out, b"feff79d85bc6"));
    assert!(!leaks(&out, b"EFBBBFE7A798E5AF86"));
    assert!(!leaks(&out, b"efbbbfe7a798e5af86"));
    assert!(!leaks(&out, &[0xfe, 0xff, 0x79, 0xd8, 0x5b, 0xc6]));
    assert!(!leaks(&out, b"\xef\xbb\xbf\xe7\xa7\x98\xe5\xaf\x86"));
    let doc = PdfDocument::from_bytes(out).unwrap();
    let note = doc.load_object(ObjectRef::new(5, 0)).unwrap();
    for key in ["Contents", "Subj"] {
        let text = note.as_dict().unwrap()[key].as_string().unwrap();
        assert!(text.starts_with(&[0xfe, 0xff]));
        assert_eq!(decode_pdf_text_string(text), "置換😀");
    }
    let annotations = doc.get_annotations(0).unwrap();
    assert_eq!(annotations[0].contents.as_deref(), Some("置換😀"));
    assert_eq!(annotations[0].subject.as_deref(), Some("置換😀"));
}

#[test]
fn test_pdfdoc_encoding_replacements_use_single_bytes() {
    let source = pdf(
        "",
        "/Annots [5 0 R]",
        &[b"<< /Subtype /Text /Rect [0 0 10 10] /Contents (SecretPdfDoc) >>".to_vec()],
    );
    let out = MayaDocument::from_bytes(source)
        .unwrap()
        .anonymize_side_content(&mut |_| "“€—Ã©”".into())
        .unwrap();
    assert!(!leaks(&out, b"SecretPdfDoc"));
    let doc = PdfDocument::from_bytes(out).unwrap();
    let note = doc.load_object(ObjectRef::new(5, 0)).unwrap();
    assert_eq!(
        note.as_dict().unwrap()["Contents"].as_string().unwrap(),
        b"\x8d\xa0\x84\xc3\xa9\x8e"
    );
    assert_eq!(doc.get_annotations(0).unwrap()[0].contents.as_deref(), Some("“€—Ã©”"));
}

#[test]
fn test_unchanged_string_bytes_and_page_glyphs_are_preserved() {
    let source = pdf(
        "",
        "/Annots [5 0 R]",
        &[b"<< /Subtype /Text /Rect [0 0 10 10] /Contents <FEFF004B006500700074> /Subj (SecretSubject) /T (SecretAuthor) >>".to_vec()],
    );
    let before = MayaDocument::from_bytes(source.clone()).unwrap();
    let out = anonymize(source, &["SecretSubject", "SecretAuthor"], &["PublicSubject"]);
    assert!(leaks(&out, PAGE_TEXT));
    let doc = PdfDocument::from_bytes(out.clone()).unwrap();
    let note = doc.load_object(ObjectRef::new(5, 0)).unwrap();
    assert_eq!(
        note.as_dict().unwrap()["Contents"].as_string().unwrap(),
        b"\xfe\xff\0K\0e\0p\0t"
    );
    let after = MayaDocument::from_bytes(out).unwrap();
    assert_eq!(format!("{:?}", before.page_glyphs(0).unwrap()), format!("{:?}", after.page_glyphs(0).unwrap()));
}

#[test]
fn test_push_button_action_and_popup_are_rewritten() {
    let source = pdf(
        "/AcroForm << /Fields [5 0 R] >>",
        "/Annots [5 0 R]",
        &[
            b"<< /Subtype /Widget /FT /Btn /Ff 65536 /Rect [0 0 20 20] /A << /S /URI /URI (mailto:jane.doe@acme.com) >> /Popup 6 0 R >>".to_vec(),
            b"<< /Subtype /Popup /Parent 5 0 R /Contents (SecretPopup) >>".to_vec(),
        ],
    );
    let out = MayaDocument::from_bytes(source)
        .unwrap()
        .anonymize_side_content(&mut |s| {
            s.replace("jane.doe@acme.com", "masked@example.invalid")
                .replace("SecretPopup", "PublicPopup")
        })
        .unwrap();
    assert!(!leaks(&out, b"jane.doe@acme.com"));
    assert!(leaks(&out, b"mailto:masked@example.invalid"));
    assert!(!leaks(&out, b"SecretPopup"));
    assert!(leaks(&out, b"PublicPopup"));
}

#[test]
fn test_checkbox_on_and_off_appearances_are_preserved() {
    let check = b"BT /ZaDb 12 Tf (4) Tj ET";
    let blank = b"0 0 12 12 re S";
    let source = pdf(
        "/AcroForm << /Fields [5 0 R] >>",
        "/Annots [5 0 R]",
        &[
            b"<< /Subtype /Widget /Rect [0 0 12 12] /FT /Btn /T (Checked) /V /Yes /AS /Yes /AP << /N << /Yes 6 0 R /Off 7 0 R >> /D << /Yes 7 0 R /Off 6 0 R >> >> >>".to_vec(),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 12 12] /Resources << /Font << /ZaDb << /Type /Font /Subtype /Type1 /BaseFont /ZapfDingbats >> >> >>", check),
            appearance(blank),
        ],
    );
    let before = PdfDocument::from_bytes(source.clone()).unwrap();
    let out = PdfDocument::from_bytes(anonymize(source, &[], &[])).unwrap();
    let widget = out.load_object(ObjectRef::new(5, 0)).unwrap();
    let widget = widget.as_dict().unwrap();
    assert_eq!(widget["AS"].as_name(), Some("Yes"));
    let original = before.load_object(ObjectRef::new(5, 0)).unwrap();
    assert_eq!(widget.get("AP"), original.as_dict().unwrap().get("AP"));
    for (id, data) in [(6, check.as_slice()), (7, blank.as_slice())] {
        let reference = ObjectRef::new(id, 0);
        let state = out.load_object(reference).unwrap();
        assert_eq!(state, before.load_object(reference).unwrap());
        assert_eq!(state.decode_stream_data().unwrap(), data);
    }
}

#[test]
fn test_signature_field_values_are_removed() {
    let source = pdf(
        "/AcroForm << /Fields [5 0 R 8 0 R] >>",
        "/Annots [6 0 R 8 0 R]",
        &[
            b"<< /FT /Sig /T (Signature) /Kids [6 0 R] >>".to_vec(),
            b"<< /Subtype /Widget /Parent 5 0 R /Rect [0 0 20 20] /V 7 0 R >>".to_vec(),
            b"<< /Type /Sig /Name (SecretSigner) /Location (SecretLocation) /Reason (SecretReason) /ContactInfo (SecretContact) /SubFilter /adbe.pkcs7.detached /Contents (SecretCertificateSubject) >>".to_vec(),
            b"<< /Subtype /Widget /FT /Sig /T (SecondSignature) /Rect [0 0 20 20] /V << /Name (SecretDirectSigner) /Contents (SecretDirectPKCS7) >> >>".to_vec(),
        ],
    );
    let out = PdfDocument::from_bytes(anonymize(
        source,
        &["SecretSigner", "SecretLocation", "SecretReason", "SecretContact", "SecretCertificateSubject", "SecretDirectSigner", "SecretDirectPKCS7"],
        &["/FT /Sig"],
    ))
    .unwrap();
    for id in [6, 8] {
        let field = out.load_object(ObjectRef::new(id, 0)).unwrap();
        assert!(!field.as_dict().unwrap().contains_key("V"));
    }
}

#[test]
fn test_catalog_signature_data_is_removed() {
    let source = pdf(
        "/Perms << /DocMDP 5 0 R >> /DSS 6 0 R",
        "",
        &[
            b"<< /Type /Sig /Contents (SecretPermissionCertificate) >>".to_vec(),
            b"<< /Type /DSS /VRI << /Hash << /Signature 7 0 R /Cert [8 0 R] >> >> >>".to_vec(),
            b"<< /Type /Sig /Name (SecretValidationSigner) >>".to_vec(),
            stream("", b"SecretValidationCertificate"),
        ],
    );
    anonymize(
        source,
        &["SecretPermissionCertificate", "SecretValidationSigner", "SecretValidationCertificate"],
        &[],
    );
}

#[test]
fn test_text_field_value_and_default_streams_are_rewritten() {
    let source = pdf(
        "/AcroForm << /Fields [5 0 R] >>",
        "/Annots [5 0 R]",
        &[
            b"<< /Subtype /Widget /Rect [0 0 120 20] /FT /Tx /T (Field) /DA (/F1 12 Tf 0 g) /V 6 0 R /DV 7 0 R /AP << /N 8 0 R >> >>".to_vec(),
            stream("/Filter /ASCIIHexDecode", b"53656372657456616c7565>"),
            stream("", b"SecretDefault"),
            appearance(b"BT /F1 12 Tf (SecretValue) Tj ET"),
        ],
    );
    let out = PdfDocument::from_bytes(anonymize(source, &["SecretValue", "SecretDefault", "53656372657456616c7565"], &["PublicValue", "PublicDefault"])).unwrap();
    let field = out.load_object(ObjectRef::new(5, 0)).unwrap();
    for (key, expected) in [("V", "PublicValue"), ("DV", "PublicDefault")] {
        let value = &field.as_dict().unwrap()[key];
        let value = out.load_object(value.as_reference().unwrap()).unwrap();
        assert_eq!(decode_pdf_text_string(&value.decode_stream_data().unwrap()), expected);
    }
    assert!(find(&normal_appearance(&out, 5), b"(PublicValue)").is_some());
}

#[test]
fn test_bomless_utf8_in_outline_annotation_and_metadata() {
    use pdf_oxide::editor::{DocumentEditor, EditableDocument};

    let mut source = pdf(
        "/Outlines 8 0 R",
        "/Annots [6 0 R]",
        &[
            "<< /Title (José García) /Parent 8 0 R /Dest [3 0 R /Fit] >>".as_bytes().to_vec(),
            "<< /Subtype /Text /Rect [0 0 10 10] /Contents (José García) >>".as_bytes().to_vec(),
            "<< /Title (José García) >>".as_bytes().to_vec(),
            b"<< /Type /Outlines /First 5 0 R /Last 5 0 R >>".to_vec(),
        ],
    );
    let start = find(&source, b"trailer\n<<").unwrap() + b"trailer\n<<".len();
    source.splice(start..start, b" /Info 7 0 R".iter().copied());
    let mut seen = Vec::new();
    let out = MayaDocument::from_bytes(source.clone())
        .unwrap()
        .anonymize_side_content(&mut |s| {
            seen.push(s.to_owned());
            "Replacement".into()
        })
        .unwrap();
    assert_eq!(seen, ["José García", "José García"]);
    let doc = PdfDocument::from_bytes(source.clone()).unwrap();
    assert_eq!(doc.get_outline().unwrap().unwrap()[0].title, "José García");
    assert_eq!(doc.get_annotations(0).unwrap()[0].contents.as_deref(), Some("José García"));
    assert_eq!(DocumentEditor::from_bytes(source).unwrap().get_info().unwrap().title.as_deref(), Some("José García"));
    let doc = PdfDocument::from_bytes(out).unwrap();
    assert_eq!(doc.get_outline().unwrap().unwrap()[0].title, "Replacement");
}

#[test]
fn test_undefined_pdfdoc_encoding_bytes_are_preserved_as_replacements() {
    let source = pdf(
        "",
        "/Annots [5 0 R]",
        &[b"<< /Subtype /Text /Rect [0 0 10 10] /Contents <417F9FAD42> >>".to_vec()],
    );
    let out = MayaDocument::from_bytes(source)
        .unwrap()
        .anonymize_side_content(&mut |s| {
            assert_eq!(s, "A\u{fffd}\u{fffd}\u{fffd}B");
            "Ã©".to_owned()
        })
        .unwrap();
    let doc = PdfDocument::from_bytes(out).unwrap();
    assert_eq!(doc.get_annotations(0).unwrap()[0].contents.as_deref(), Some("Ã©"));
}

#[test]
fn test_unchanged_free_text_and_widget_appearances_are_preserved() {
    let text = b"q BT /F1 9 Tf 3 5 Td [(Stable) -30 ( text)] TJ ET Q";
    let source = pdf(
        "/AcroForm << /Fields [6 0 R] >>",
        "/Annots [5 0 R 6 0 R]",
        &[
            b"<< /Subtype /FreeText /Rect [0 0 120 20] /Contents (Stable text) /Subj (SecretSubject) /AP << /N 7 0 R >> >>".to_vec(),
            b"<< /Subtype /Widget /Rect [0 0 120 20] /FT /Tx /V (Stable text) /TU (SecretTooltip) /AP << /N 7 0 R >> >>".to_vec(),
            appearance(text),
        ],
    );
    let doc = PdfDocument::from_bytes(anonymize(source, &["SecretSubject", "SecretTooltip"], &["PublicSubject", "PublicTooltip"])).unwrap();
    assert_eq!(normal_appearance(&doc, 5), text);
    assert_eq!(normal_appearance(&doc, 6), text);
}

#[test]
fn test_stale_appearance_text_is_removed_when_field_value_is_unchanged() {
    let source = pdf(
        "/AcroForm << /Fields [5 0 R] >>",
        "/Annots [5 0 R]",
        &[
            b"<< /Subtype /Widget /Rect [0 0 120 20] /FT /Tx /V (Stable) /AP << /N 6 0 R >> >>".to_vec(),
            appearance(b"BT /F1 12 Tf [(Secret) (Stale)] TJ ET"),
        ],
    );
    let out = anonymize(source, &["SecretStale", "(Secret)", "(Stale)"], &["Stable"]);
    let doc = PdfDocument::from_bytes(out).unwrap();
    assert!(find(&normal_appearance(&doc, 5), b"(Stable)").is_some());
}

#[test]
fn test_markup_quads_and_image_stamp_appearances_are_preserved() {
    let markup = b"0 0 10 4 re f 12 8 8 4 re f";
    let stamp = b"/Artifact << /Subtype /Watermark >> BDC q 20 0 0 20 0 0 cm /Im Do Q EMC";
    let source = pdf(
        "",
        "/Annots [5 0 R 6 0 R 10 0 R]",
        &[
            b"<< /Subtype /Highlight /Rect [0 0 20 12] /QuadPoints [0 4 10 4 0 0 10 0 12 12 20 12 12 8 20 8] /Contents (SecretMarkup) /AP << /N 7 0 R >> >>".to_vec(),
            b"<< /Subtype /Stamp /Name /Custom /Rect [0 0 20 20] /Contents (SecretStamp) /AP << /N 8 0 R >> >>".to_vec(),
            appearance(markup),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 20 20] /Resources << /XObject << /Im 9 0 R >> >>", stamp),
            stream("/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray", b"\xff"),
            b"<< /Subtype /Highlight /Rect [0 0 20 12] /QuadPoints [0 4 10 4 0 0 10 0 12 12 20 12 12 8 20 8] /Contents (SecretMarkup) /AP << /N 11 0 R >> >>".to_vec(),
            appearance(b"BT /F1 12 Tf (SecretMarkup) Tj ET"),
        ],
    );
    let doc = PdfDocument::from_bytes(anonymize(source, &["SecretMarkup", "SecretStamp"], &["PublicMarkup", "PublicStamp"])).unwrap();
    assert_eq!(normal_appearance(&doc, 5), markup);
    assert_eq!(normal_appearance(&doc, 6), stamp);
    let rebuilt = normal_appearance(&doc, 10);
    assert!(find(&rebuilt, b"10 4 re f").is_some());
    assert!(find(&rebuilt, b"8 4 re f").is_some());
    assert!(find(&rebuilt, b"20 12 re f").is_none());
}

#[test]
fn test_highlight_appearance_with_no_quad_points_is_removed_when_text_changes() {
    let source = pdf(
        "",
        "/Annots [5 0 R]",
        &[
            b"<< /Subtype /Highlight /Rect [0 0 120 20] /AP << /N 6 0 R >> >>".to_vec(),
            appearance(b"BT /F1 12 Tf (SecretHighlight) Tj ET"),
        ],
    );
    let out = PdfDocument::from_bytes(anonymize(source, &["SecretHighlight"], &[])).unwrap();
    let highlight = out.load_object(ObjectRef::new(5, 0)).unwrap();
    assert!(!highlight.as_dict().unwrap().contains_key("AP"));
}

#[test]
fn test_grouped_annotation_is_kept_and_replies_are_removed() {
    let source = pdf(
        "",
        "/Annots [5 0 R 6 0 R 7 0 R]",
        &[
            b"<< /Subtype /Text /Rect [0 0 10 10] /Contents (Root) >>".to_vec(),
            b"<< /Subtype /Text /Rect [0 0 10 10] /IRT 5 0 R /RT /Group /Contents (SecretGroup) >>".to_vec(),
            b"<< /Subtype /Text /Rect [0 0 10 10] /IRT 5 0 R /RT /R /Contents (SecretReply) >>".to_vec(),
        ],
    );
    let out = PdfDocument::from_bytes(anonymize(source, &["SecretGroup", "SecretReply", "PublicReply"], &["PublicGroup"])).unwrap();
    assert_eq!(out.get_annotations(0).unwrap().len(), 2);
    let member = out.load_object(ObjectRef::new(6, 0)).unwrap();
    assert_eq!(member.as_dict().unwrap()["IRT"].as_reference(), Some(ObjectRef::new(5, 0)));
}

#[test]
fn test_catalog_open_action_and_page_additional_actions_are_rewritten() {
    let source = pdf(
        "/OpenAction 5 0 R",
        "/AA 6 0 R",
        &[
            b"<< /S /URI /URI (mailto:SecretOpen@example.invalid) >>".to_vec(),
            b"<< /O << /S /GoToR /F << /Type /Filespec /F (SecretRemote.pdf) /UF (SecretUnicode.pdf) /Desc (SecretRemoteDescription) >> /D [0 /Fit] >> /C << /S /Launch /F (SecretLaunch.exe) /Next [7 0 R] >> >>".to_vec(),
            b"<< /S /JavaScript /JS (SecretScript) >>".to_vec(),
        ],
    );
    anonymize(
        source,
        &["SecretOpen", "SecretRemote", "SecretUnicode", "SecretLaunch", "SecretScript", "/JavaScript"],
        &["mailto:PublicOpen@example.invalid", "PublicRemote.pdf", "PublicUnicode.pdf", "PublicRemoteDescription", "PublicLaunch.exe", "/OpenAction", "/AA"],
    );
}

#[test]
fn test_page_label_tree_prefixes_are_rewritten() {
    let source = pdf(
        "/PageLabels << /Kids [5 0 R] >>",
        "",
        &[b"<< /Limits [0 0] /Nums [0 << /S /D /St 4 /P (SecretPrefix) >>] >>".to_vec()],
    );
    anonymize(source, &["SecretPrefix"], &["PublicPrefix", "/St 4"]);
}

#[test]
fn test_optional_content_group_names_are_rewritten() {
    let source = pdf(
        "/OCProperties << /OCGs [5 0 R] /D << /Order [5 0 R] /ON [5 0 R] >> >>",
        "",
        &[b"<< /Type /OCG /Name (SecretLayer) >>".to_vec()],
    );
    anonymize(source, &["SecretLayer"], &["PublicLayer", "/Type /OCG"]);
}

#[test]
fn test_structure_attributes_and_title_are_rewritten_preserving_language() {
    let source = pdf(
        "/StructTreeRoot << /K 5 0 R /ClassMap << /TableClass 7 0 R >> >>",
        "",
        &[
            b"<< /Type /StructElem /S /Table /T (SecretTitle) /Lang (en-US) /A [6 0 R 1 << /O /Table /Summary (SecretInlineSummary) >>] /C /TableClass >>".to_vec(),
            b"<< /O /Table /Summary (SecretSummary) /Headers [(SecretHeaderId)] >>".to_vec(),
            b"<< /O /Table /Summary (SecretClassSummary) >>".to_vec(),
        ],
    );
    anonymize(
        source,
        &["SecretTitle", "SecretSummary", "SecretInlineSummary", "SecretClassSummary"],
        &["PublicTitle", "PublicSummary", "PublicInlineSummary", "PublicClassSummary", "SecretHeaderId", "(en-US)"],
    );
}

#[test]
fn test_image_xobject_metadata_is_removed() {
    let source = pdf(
        "",
        &format!("/Resources << {FONT} /XObject << /Im 5 0 R >> >>"),
        &[
            stream("/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /Metadata 6 0 R", b"\xff"),
            stream("/Type /Metadata /Subtype /XML", b"<x:xmpmeta>SecretImageXmp</x:xmpmeta>"),
        ],
    );
    anonymize(source, &["SecretImageXmp", "/Metadata"], &["/Subtype /Image"]);
}

#[test]
fn test_reachable_file_specs_are_rewritten() {
    let source = pdf(
        "/SpiderInfo << /V 5 0 R >>",
        "/Annots [6 0 R]",
        &[
            b"<< /Type /Filespec /F (SecretFilename.pdf) /UF (SecretUnicodeFilename.pdf) /Desc (SecretDescription) >>".to_vec(),
            b"<< /Subtype /Link /Rect [0 0 20 20] /A << /S /SubmitForm /F << /FS /URL /F (https://example.invalid/SecretDestination) >> >> >>".to_vec(),
        ],
    );
    anonymize(
        source,
        &["SecretFilename", "SecretUnicodeFilename", "SecretDescription", "SecretDestination"],
        &["PublicFilename.pdf", "PublicUnicodeFilename.pdf", "PublicDescription", "PublicDestination"],
    );
}

#[test]
fn test_collection_text_is_removed() {
    let source = pdf(
        "/Collection << /Type /Collection /D (SecretDefaultDocument) /Schema << /Cust << /Subtype /S /N (SecretColumnName) >> >> >>",
        "",
        &[],
    );
    anonymize(source, &["SecretDefaultDocument", "SecretColumnName", "/Collection"], &[]);
}
